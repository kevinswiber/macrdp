//! Optional positive-only hint after a client tap. The client echoes the
//! just-posted left release in desktop pixels. Only the input handler can
//! supply the corresponding global point. Never accept a standalone AX query.
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc, Mutex, OnceLock, Weak,
};
use std::time::{Duration, Instant};

use ironrdp_acceptor::Acceptor;
use ironrdp_pdu::{gcc::ChannelName, PduResult};
use ironrdp_server::{ServerEvent, StaticChannelFactory};
use ironrdp_svc::{SvcMessage, SvcProcessor, SvcServerProcessor};
use tokio::sync::{mpsc::UnboundedSender, oneshot, OwnedSemaphorePermit, Semaphore};

use crate::{
    capture::{PendingResize, SuppressedFlag},
    input::{MacInputHandler, Press, Probe},
};

const NAME: ChannelName = ChannelName::from_static(b"deskkey\0");
// Start close to the click. Only an observed transition on the same
// web page may keep searching after this point.
pub(crate) const MAX_AGE: Duration = Duration::from_millis(120);
// Leave time for the reply on the client's 600 ms timer.
const REPLY_LIMIT: Duration = Duration::from_millis(500);

pub(crate) struct Tap {
    press: Press,
    display: u64,
    raster: (u16, u16),
    point: (f64, f64),
    at: Instant,
}

#[derive(Clone, Default)]
pub(crate) struct Taps {
    heights: Arc<crate::input::ScreenHeights>,
    resize: PendingResize,
    last: Arc<Mutex<Option<Tap>>>,
    generation: Arc<AtomicU64>,
}

impl Taps {
    pub(crate) fn from_env() -> Option<Self> {
        (std::env::var("MACRDP_AUTO_KEYBOARD").as_deref() == Ok("1")).then(Self::default)
    }

    pub(crate) fn cancel(&self) {
        self.generation.fetch_add(1, Ordering::Relaxed);
        self.last.lock().unwrap().take();
    }

    pub(crate) fn pressed(&self, raster: (u16, u16), point: (f64, f64)) -> Option<(Probe, Tap)> {
        let display = self.resize.settled_generation()?;
        let (probe, press) = Press::start();
        Some((
            probe,
            Tap {
                press,
                display,
                raster,
                point,
                at: Instant::now(),
            },
        ))
    }

    pub(crate) fn posted(&self, mut tap: Tap, raster: (u16, u16), point: (f64, f64)) {
        if tap.raster != raster
            || tap.point != point
            || tap.at.elapsed() >= MAX_AGE
            || self.resize.settled_generation() != Some(tap.display)
        {
            return;
        }
        tap.at = Instant::now();
        *self.last.lock().unwrap() = Some(tap);
    }

    fn take(&self, request: &[u8], joined: Instant) -> Option<(Tap, u32)> {
        let &[1, a, b, c, d, x0, x1, y0, y1] = request else {
            return None;
        };
        let token = u32::from_le_bytes([a, b, c, d]);
        let raster = (u16::from_le_bytes([x0, x1]), u16::from_le_bytes([y0, y1]));
        let tap = self.last.lock().unwrap().take()?;
        (token != 0 && tap.raster == raster && tap.at >= joined && tap.at.elapsed() < MAX_AGE)
            .then_some((tap, token))
    }
}

#[derive(Clone)]
pub(crate) struct Factory {
    taps: Taps,
    events: Arc<OnceLock<UnboundedSender<ServerEvent>>>,
    available: Arc<Semaphore>,
    suppressed: SuppressedFlag,
}

impl Taps {
    pub(crate) fn install(
        mut self,
        input: &MacInputHandler,
        suppressed: SuppressedFlag,
        resize: PendingResize,
    ) -> Factory {
        self.resize = resize;
        input.track_taps(self.clone());
        Factory {
            taps: self,
            events: Arc::default(),
            available: Arc::new(Semaphore::new(1)),
            suppressed,
        }
    }
}

impl Factory {
    pub(crate) fn connect(self, events: UnboundedSender<ServerEvent>) {
        let _ = self.events.set(events);
    }
}

impl StaticChannelFactory for Factory {
    fn attach(&self, acceptor: &mut Acceptor) {
        acceptor.attach_static_channel(DeskKey {
            factory: self.clone(),
            waiting: None,
            live: Arc::new(()),
            joined: Instant::now(),
        });
    }
}

struct DeskKey {
    factory: Factory,
    waiting: Option<tokio::task::AbortHandle>,
    live: Arc<()>,
    joined: Instant,
}

impl Drop for DeskKey {
    fn drop(&mut self) {
        if let Some(queued) = self.waiting.take() {
            queued.abort();
        }
    }
}

impl std::fmt::Debug for DeskKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeskKey")
    }
}

fn fresh(live: &Weak<()>, current: &AtomicU64, generation: u64, at: Instant) -> bool {
    live.strong_count() != 0
        && current.load(Ordering::Relaxed) == generation
        && at.elapsed() < REPLY_LIMIT
}

// Only the latest tap may wait for a busy worker. A tap on a web button
// can still be settling when the user goes straight to a text field.
fn schedule(
    waiting: &mut Option<tokio::task::AbortHandle>,
    available: Arc<Semaphore>,
    work: impl FnOnce(OwnedSemaphorePermit) + Send + 'static,
) {
    if let Some(queued) = waiting.take() {
        queued.abort();
    }
    if let Ok(permit) = available.clone().try_acquire_owned() {
        work(permit);
    } else {
        *waiting = Some(
            tokio::spawn(async move {
                if let Ok(Ok(permit)) =
                    tokio::time::timeout(MAX_AGE, available.acquire_owned()).await
                {
                    work(permit);
                }
            })
            .abort_handle(),
        );
    }
}

ironrdp_core::impl_as_any!(DeskKey);
impl SvcServerProcessor for DeskKey {}

impl SvcProcessor for DeskKey {
    fn channel_name(&self) -> ChannelName {
        NAME
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let f = &self.factory;
        let current = f.taps.generation.clone();
        let generation = current.load(Ordering::Relaxed);
        let Some((tap, token)) = f.taps.take(payload, self.joined) else {
            return Ok(vec![]);
        };
        let Some(events) = f.events.get().cloned() else {
            return Ok(vec![]);
        };
        let live = Arc::downgrade(&self.live);
        let suppressed = f.suppressed.snapshot();
        let heights = f.taps.heights.clone();
        let resize = f.taps.resize.clone();
        let at = tap.at;
        let is_current = move || {
            fresh(&live, &current, generation, at)
                && !suppressed.load(Ordering::Relaxed)
                && resize.settled_generation() == Some(tap.display)
        };
        // A busy AX server costs at most one blocking worker. Never wait for it
        // on the input or graphics path, and never queue a backlog of lookups.
        schedule(&mut self.waiting, f.available.clone(), move |permit| {
            if !is_current() || at.elapsed() >= MAX_AGE {
                return;
            }
            tokio::task::spawn_blocking(move || {
                if at.elapsed() >= MAX_AGE
                    || !is_current()
                    || !crate::input::editable_at(
                        tap.point.0,
                        tap.point.1,
                        at,
                        tap.press,
                        &heights,
                        &is_current,
                    )
                    || !is_current()
                {
                    return;
                }
                let mut reply = vec![1];
                reply.extend_from_slice(&token.to_le_bytes());
                let (completion, done) = oneshot::channel();
                if events
                    .send(ServerEvent::StaticChannelWithCompletion {
                        name: NAME,
                        payload: reply,
                        completion,
                        permit,
                        is_current: Box::new(is_current),
                    })
                    .is_ok()
                {
                    // Dropping the receiver cancels a queued write.
                    tokio::spawn(async move {
                        let _ =
                            tokio::time::timeout(REPLY_LIMIT.saturating_sub(at.elapsed()), done)
                                .await;
                    });
                }
            });
        });
        Ok(vec![])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const QUERY: [u8; 9] = [1, 0x12, 0, 0xab, 0xff, 3, 1, 4, 2];

    fn test_channel(events: UnboundedSender<ServerEvent>) -> DeskKey {
        DeskKey {
            waiting: None,
            live: Arc::new(()),
            joined: Instant::now(),
            factory: Factory {
                events: Arc::new(OnceLock::from(events)),
                taps: Taps::default(),
                available: Arc::new(Semaphore::new(1)),
                suppressed: SuppressedFlag::default(),
            },
        }
    }

    fn post(taps: &Taps, point: (f64, f64)) {
        let (_, tap) = taps.pressed((259, 516), point).unwrap();
        taps.posted(tap, (259, 516), point);
    }

    #[tokio::test]
    async fn disconnect_aborts_a_lookup_even_before_the_worker_is_free() {
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut channel = test_channel(events);
        let busy = channel
            .factory
            .available
            .clone()
            .try_acquire_owned()
            .unwrap();
        post(&channel.factory.taps, (5., 4.));
        assert!(channel.process(&QUERY).unwrap().is_empty());
        let queued = channel.waiting.clone().unwrap();
        tokio::task::yield_now().await;
        assert!(!queued.is_finished());
        drop(channel);
        tokio::task::yield_now().await;
        assert!(queued.is_finished());
        assert!(received.recv().await.is_none());
        drop(busy);
    }

    #[tokio::test]
    async fn newer_tap_replaces_the_only_waiter_while_a_lookup_is_busy() {
        let mut waiting = None;
        let available = Arc::new(Semaphore::new(1));
        let busy = available.clone().try_acquire_owned().unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        for n in 0..4 {
            let tx = tx.clone();
            schedule(&mut waiting, available.clone(), move |_permit| {
                tx.send(n).unwrap();
            });
            tokio::task::yield_now().await;
        }
        drop(tx);
        assert!(rx.try_recv().is_err());
        drop(busy);
        assert_eq!(rx.recv().await, Some(3));
        assert!(rx.recv().await.is_none());
        assert_eq!(available.available_permits(), 1);
    }

    #[test]
    fn resizing_invalidates_points_even_after_a_same_size_request_settles() {
        let taps = Taps::default();
        let before = taps.resize.settled_generation().unwrap();
        for _ in 0..2 {
            let joined = Instant::now();
            let (_, tap) = taps.pressed((259, 516), (20., 20.)).unwrap();
            taps.resize.request(1200, 800);
            assert!(taps.pressed((259, 516), (20., 20.)).is_none());
            assert_eq!(taps.resize.take_settled(Duration::ZERO), Some((1200, 800)));
            assert_ne!(taps.resize.settled_generation(), Some(before));
            taps.posted(tap, (259, 516), (20., 20.));
            assert!(taps.take(&QUERY, joined).is_none());
        }
    }

    #[test]
    fn a_press_must_still_match_the_release_in_both_coordinate_spaces() {
        let taps = Taps::default();
        let joined = Instant::now();
        let down = || taps.pressed((259, 516), (20., 20.)).unwrap().1;
        taps.posted(down(), (260, 516), (20., 20.));
        assert!(taps.last.lock().unwrap().is_none());
        taps.posted(down(), (259, 516), (20., 21.));
        assert!(taps.take(&QUERY, joined).is_none());
        let mut old = down();
        old.at -= MAX_AGE;
        taps.posted(old, (259, 516), (20., 20.));
        assert!(taps.take(&QUERY, joined).is_none());
        taps.posted(down(), (259, 516), (20., 20.));
        assert!(taps.take(&QUERY, joined).is_some());
    }

    #[tokio::test]
    #[ignore = "requires a foreground native fixture and existing Accessibility permission"]
    async fn native_point() {
        use std::env::var;
        let pid = var("MACRDP_FOCUS_PID").unwrap().parse::<i32>().unwrap();
        let x = var("MACRDP_FOCUS_X").unwrap().parse().unwrap();
        let y = var("MACRDP_FOCUS_Y").unwrap().parse().unwrap();
        let expected = var("MACRDP_FOCUS_EXPECT").unwrap().parse::<bool>().unwrap();
        crate::input::bound_ax_calls();
        assert!(crate::input::accessibility_access(false));
        assert_eq!(crate::input::test_front_pid(), Some(pid));
        let (events, mut out) = tokio::sync::mpsc::unbounded_channel();
        let mut channel = test_channel(events);
        let start = || {
            let (probe, tap) = channel.factory.taps.pressed((259, 516), (x, y)).unwrap();
            crate::input::test_press((x, y), probe);
            tap
        };
        let tap = if var("MACRDP_FOCUS_WAIT").as_deref() == Ok("1") {
            // The external fixture can synchronize a real click with
            // this synthetic receipt without counting process startup.
            use std::io::{Read, Write};
            println!("ready for test tap");
            std::io::stdout().flush().unwrap();
            let mut signal = [0; 1];
            std::io::stdin().read_exact(&mut signal).unwrap();
            assert_eq!(signal, [1]);
            let press = start();
            std::io::stdin().read_exact(&mut signal).unwrap();
            assert_eq!(signal, [2]);
            press
        } else {
            start()
        };
        channel.factory.taps.posted(tap, (259, 516), (x, y));
        assert!(channel.process(&QUERY).unwrap().is_empty());
        // Await either the queued response or the worker releasing its permit.
        let received = tokio::time::timeout(REPLY_LIMIT, async {
            tokio::select! {
                value = out.recv() => value,
                _ = channel.factory.available.acquire() => None,
            }
        })
        .await
        .unwrap();
        assert_eq!(crate::input::test_front_pid(), Some(pid));
        assert_eq!(received.is_some(), expected);
        if let Some(event) = received {
            let ServerEvent::StaticChannelWithCompletion {
                name,
                payload,
                completion,
                is_current,
                ..
            } = event
            else {
                panic!("unexpected event")
            };
            assert_eq!(name, NAME);
            assert_eq!(payload, QUERY[..5]);
            assert!(!completion.is_closed());
            assert!(is_current());
            let flag = channel.factory.suppressed.snapshot();
            flag.store(true, Ordering::Relaxed);
            assert!(!is_current());
            flag.store(false, Ordering::Relaxed);
            assert!(is_current());
            channel.factory.taps.resize.request(1200, 800);
            assert!(!is_current());
        }
    }

    #[test]
    fn request_requires_a_single_matching_release_on_this_connection() {
        let taps = Taps::default();
        let joined = Instant::now();
        assert!(taps.take(&QUERY, joined).is_none());
        let post = || post(&taps, (134.5, -89.0));
        post();
        let (tap, token) = taps.take(&QUERY, joined).unwrap();
        assert_eq!((tap.point, token), ((134.5, -89.0), 0xffab0012));
        assert!(taps.take(&QUERY, joined).is_none());
        post();
        assert!(taps.take(&QUERY, Instant::now() + MAX_AGE).is_none());
        post();
        taps.cancel();
        assert!(taps.take(&QUERY, joined).is_none());
        post();
        taps.last.lock().unwrap().as_mut().unwrap().at -= MAX_AGE;
        assert!(taps.take(&QUERY, joined - MAX_AGE).is_none());
        for invalid in [
            &QUERY[..8],
            &[2, 1, 0, 0, 0, 3, 1, 4, 2],
            &[1, 0, 0, 0, 0, 3, 1, 4, 2],
            &[1, 3, 0, 0, 0, 3, 1, 4, 0],
        ] {
            post();
            assert!(taps.take(invalid, joined).is_none());
        }
    }

    #[test]
    fn a_new_input_disconnect_or_expired_hint_invalidates_a_queued_write() {
        let live = Arc::new(());
        let current = AtomicU64::new(2);
        let now = Instant::now();
        let weak = Arc::downgrade(&live);
        assert!(fresh(&weak, &current, 2, now));
        assert!(!fresh(&weak, &current, 1, now));
        assert!(!fresh(&weak, &current, 2, now - REPLY_LIMIT));
        drop(live);
        assert!(!fresh(&weak, &current, 2, now));
    }
}
