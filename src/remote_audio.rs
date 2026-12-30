//! Optional local output suppression for Desk. MACRDP_REMOTE_AUDIO_ONLY=1
//! allows an authenticated client to silence the Mac's global output. A
//! hostname or ordinary RDPSND negotiation alone grants no such request.
//!
//! The private deskout SVC accepts exactly [1, 1] (ready, every 500 ms) or
//! [1, 0] (release). Anything else revokes the lease. Each reply is [1, 1]
//! while the reader is active and [1, 0] otherwise, including pending setup.
//! This reports HAL startup, not audibility at the client. Renewals expire
//! after 1800 ms. SCK must independently supply valid buffers within 1 s,
//! including digital silence, so an idle desktop can keep the same route.
//!
//! A single worker owns the tap. No HAL call holds the state lock or runs on
//! the server or capture thread. A blocked permission request cannot start a
//! superseded tap. A release racing AudioDeviceStart is serviced when that
//! call returns. The timeout bounds our decision, not macOS call duration.

use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ironrdp_acceptor::Acceptor;
use ironrdp_pdu::{gcc::ChannelName, PduResult};
use ironrdp_server::StaticChannelFactory;
use ironrdp_svc::{SvcMessage, SvcProcessor, SvcServerProcessor};

use crate::capture::SuppressedFlag;

const LEASE: Duration = Duration::from_millis(1800);
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Default)]
struct State {
    owner: Option<Arc<()>>,
    ready_until: Option<Instant>,
    capture_until: Option<Instant>,
    revision: u64,
    active: bool,
    failed: bool,
}

impl State {
    fn revoke(&mut self) {
        if self.ready_until.take().is_some() {
            self.revision = self.revision.wrapping_add(1);
        }
        self.active = false;
    }

    fn wanted(&mut self, now: Instant, suppressed: bool) -> Option<u64> {
        if self.capture_until.is_some_and(|t| t <= now) {
            self.capture_until = None;
            self.revoke();
        }
        if suppressed || self.ready_until.is_some_and(|t| t <= now) {
            self.revoke();
        }
        (self.owner.is_some()
            && self.ready_until.is_some()
            && self.capture_until.is_some()
            && !self.failed)
            .then_some(self.revision)
    }
}

#[derive(Clone, Debug)]
struct Control {
    state: Arc<Mutex<State>>,
    suppressed: SuppressedFlag,
    wake: mpsc::SyncSender<()>,
}

#[derive(Clone, Debug)]
pub struct Factory {
    control: Control,
    pending: Arc<Mutex<Vec<Weak<()>>>>,
}

impl Factory {
    pub fn from_env(suppressed: SuppressedFlag) -> Option<Self> {
        #[cfg(target_os = "macos")]
        if std::env::var("MACRDP_REMOTE_AUDIO_ONLY").as_deref() == Ok("1") {
            let (factory, rx) = Self::new(suppressed.clone());
            let state = factory.control.state.clone();
            match std::thread::Builder::new()
                .name("macrdp-output".into())
                .spawn(move || monitor(state, suppressed, rx, native::prepare))
            {
                Ok(_) => return Some(factory),
                Err(e) => tracing::warn!("Cannot monitor local output, leaving it enabled: {e}"),
            }
        }
        None
    }

    fn new(suppressed: SuppressedFlag) -> (Self, mpsc::Receiver<()>) {
        // Only a wakeup is queued, never commands that can go stale during TCC.
        let (wake, rx) = mpsc::sync_channel(1);
        let control = Control {
            state: Arc::default(),
            suppressed,
            wake,
        };
        (
            Self {
                control,
                pending: Arc::default(),
            },
            rx,
        )
    }

    // IronRDP 85e4fa1 attach_channels constructs RDPSND first, then awaits
    // the display lock before attaching custom SVCs. Reject ambiguous
    // handoffs and let cancelled acceptors' tokens expire with their backend.
    pub fn build_session(&self) -> Session {
        let session = Session {
            id: Arc::new(()),
            control: self.control.clone(),
        };
        self.pending
            .lock()
            .unwrap()
            .push(Arc::downgrade(&session.id));
        session
    }

    fn take_channel(&self) -> Option<DeskOutput> {
        let mut pending = self.pending.lock().unwrap();
        pending.retain(|id| id.strong_count() > 0);
        if pending.len() != 1 {
            return None;
        }
        Some(DeskOutput(Session {
            id: pending.pop()?.upgrade()?,
            control: self.control.clone(),
        }))
    }
}

impl StaticChannelFactory for Factory {
    fn attach(&self, acceptor: &mut Acceptor) {
        if let Some(channel) = self.take_channel() {
            acceptor.attach_static_channel(channel);
        }
    }
}

#[derive(Clone, Debug)]
pub struct Session {
    id: Arc<()>,
    control: Control,
}

impl Session {
    pub fn start(&self) -> Capture {
        let mut state = self.control.state.lock().unwrap();
        state.revoke();
        state.owner = Some(self.id.clone());
        state.capture_until = None;
        state.failed = false;
        let _ = self.control.wake.try_send(());
        Capture(self.clone())
    }

    pub fn stop(&self) {
        self.update(|s, _| {
            s.owner = None;
            s.capture_until = None;
            s.revoke();
        });
    }

    fn request(&self, ready: bool) -> bool {
        self.update(|s, now| {
            if ready {
                s.ready_until = Some(now + LEASE);
            } else {
                s.revoke();
            }
        })
    }

    fn update(&self, change: impl FnOnce(&mut State, Instant)) -> bool {
        let mut s = self.control.state.lock().unwrap();
        if !s.owner.as_ref().is_some_and(|id| Arc::ptr_eq(id, &self.id)) {
            return false;
        }
        let now = Instant::now();
        let suppressed = self.control.suppressed.load();
        // Account for an expired lease even if a new renewal wins the race
        // with the monitor. Never splice two leases across a gap.
        let revision = s.revision;
        let before = s.wanted(now, suppressed);
        change(&mut s, now);
        if before != s.wanted(now, suppressed) || revision != s.revision {
            let _ = self.control.wake.try_send(());
        }
        s.active
    }
}

/// Lives on the capture worker. Dropping it also covers early errors.
pub struct Capture(Session);

impl Capture {
    /// A busy output device does not imply audible samples during a private
    /// playback request. Rebuilding a healthy stream also tears down the tap
    /// and could make the next sound play locally before the peer knows.
    pub fn allow_silence_probe(&self) -> bool {
        let state = self.0.control.state.lock().unwrap();
        state
            .owner
            .as_ref()
            .is_some_and(|id| Arc::ptr_eq(id, &self.0.id))
            && (state.failed || state.ready_until.is_none())
    }

    pub fn buffer(&self, valid: bool) {
        self.0.update(|s, now| {
            s.capture_until = valid.then_some(now + CAPTURE_TIMEOUT);
            if !valid {
                s.revoke();
            }
        });
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.0.stop();
    }
}

#[derive(Debug)]
struct DeskOutput(Session);

ironrdp_core::impl_as_any!(DeskOutput);
impl SvcServerProcessor for DeskOutput {}

impl SvcProcessor for DeskOutput {
    fn channel_name(&self) -> ChannelName {
        ChannelName::from_static(b"deskout\0")
    }

    fn process(&mut self, payload: &[u8]) -> PduResult<Vec<SvcMessage>> {
        let active = self.0.request(payload == [1, 1]);
        Ok(vec![SvcMessage::from(vec![1, u8::from(active)])])
    }
}

impl Drop for DeskOutput {
    fn drop(&mut self) {
        self.0.request(false);
    }
}

trait Tap {
    fn start(&mut self) -> bool;
}

fn monitor<T: Tap>(
    shared: Arc<Mutex<State>>,
    suppressed: SuppressedFlag,
    wake: mpsc::Receiver<()>,
    mut prepare: impl FnMut() -> Option<T>,
) {
    let mut running: Option<(u64, T)> = None;
    let wanted = || {
        shared
            .lock()
            .unwrap()
            .wanted(Instant::now(), suppressed.load())
    };
    loop {
        let target = wanted();
        if running.as_ref().map(|(revision, _)| *revision) != target {
            // Destroy before preparing a replacement, even on rapid takeover.
            if running.take().is_some() {
                tracing::info!("Desk local output tap released");
                continue;
            }
            if let Some(revision) = target {
                let mut tap = prepare();
                if wanted() != target {
                    continue;
                }
                let started = tap.as_mut().is_some_and(Tap::start);
                let mut state = shared.lock().unwrap();
                if state.wanted(Instant::now(), suppressed.load()) != target {
                    continue;
                }
                if started {
                    running = Some((revision, tap.unwrap()));
                    state.active = true;
                    tracing::info!("Desk requested iPad-only audio, local output tap started");
                } else {
                    // Do not repeat a failed permission request on every renewal.
                    state.failed = true;
                    tracing::warn!("Cannot suppress local output, keeping Mac playback enabled");
                }
                continue;
            }
        }
        if running.is_some() {
            // Also sample SuppressOutput independently of the SCK reader.
            if matches!(
                wake.recv_timeout(Duration::from_millis(50)),
                Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                return;
            }
        } else if wake.recv().is_err() {
            return;
        }
    }
}

#[cfg(target_os = "macos")]
mod native {
    use std::ffi::c_void;
    use std::ptr::NonNull;

    unsafe extern "C" {
        fn macrdp_output_prepare() -> *mut c_void;
        fn macrdp_output_start(tap: *mut c_void) -> i32;
        fn macrdp_output_destroy(tap: *mut c_void);
    }

    pub(super) struct Output(NonNull<c_void>);

    pub(super) fn prepare() -> Option<Output> {
        // SAFETY: a non-null result transfers sole ownership to this worker.
        NonNull::new(unsafe { macrdp_output_prepare() }).map(Output)
    }

    impl super::Tap for Output {
        fn start(&mut self) -> bool {
            // SAFETY: called once on this live, prepared handle.
            unsafe { macrdp_output_start(self.0.as_ptr()) == 0 }
        }
    }

    impl Drop for Output {
        fn drop(&mut self) {
            // SAFETY: the shim consumes either a prepared or started handle.
            unsafe { macrdp_output_destroy(self.0.as_ptr()) }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(channel: &mut DeskOutput, payload: &[u8]) -> Vec<u8> {
        let replies = channel.process(payload).unwrap();
        assert_eq!(replies.len(), 1);
        replies[0].encode_unframed_pdu().unwrap()
    }

    #[test]
    fn only_exact_renewals_on_the_started_session_keep_a_lease() {
        let (factory, _rx) = Factory::new(SuppressedFlag::default());
        let session = factory.build_session();
        let mut channel = factory.take_channel().unwrap();
        assert!(factory.take_channel().is_none());
        assert_eq!(
            channel.channel_name(),
            ChannelName::from_static(b"deskout\0")
        );
        assert_eq!(reply(&mut channel, &[1, 1]), [1, 0]);
        let capture = session.start();
        let state = &factory.control.state;
        assert!(state.lock().unwrap().ready_until.is_none());
        assert_eq!(reply(&mut channel, &[1, 1]), [1, 0]);
        assert!(state
            .lock()
            .unwrap()
            .wanted(Instant::now(), false)
            .is_none());
        capture.buffer(true);
        for frame in [&[1, 0][..], &[], &[1], &[2, 1], &[1, 2], &[1, 1, 0]] {
            assert_eq!(reply(&mut channel, &[1, 1]), [1, 0]);
            assert!(state
                .lock()
                .unwrap()
                .wanted(Instant::now(), false)
                .is_some());
            state.lock().unwrap().active = true;
            assert_eq!(reply(&mut channel, &[1, 1]), [1, 1]);
            assert_eq!(reply(&mut channel, frame), [1, 0]);
            assert!(state.lock().unwrap().ready_until.is_none());
        }
        session.request(true);
        drop(channel);
        assert!(state.lock().unwrap().ready_until.is_none());
    }

    #[test]
    fn idle_output_cannot_release_a_pending_or_running_tap() {
        use crate::audio_stale::StaleSilence;
        let (factory, _rx) = Factory::new(SuppressedFlag::default());
        let session = factory.build_session();
        let mut channel = factory.take_channel().unwrap();
        let capture = session.start();
        capture.buffer(true);
        assert!(capture.allow_silence_probe());
        let mut stale = StaleSilence::default();
        let start = Instant::now();
        // Busy output observed once before the first client renewal.
        assert!(!stale.observe(start, true, || Some(true)));
        for tick in 1..=80 {
            let running = tick > 30;
            factory.control.state.lock().unwrap().active = running;
            capture.buffer(true);
            assert_eq!(reply(&mut channel, &[1, 1]), [1, u8::from(running)]);
            assert!(!capture.allow_silence_probe());
            assert!(
                !stale.observe(start + Duration::from_millis(500 * tick), true, || {
                    capture.allow_silence_probe().then_some(true)
                })
            );
        }
        assert_eq!(stale.rebuilds(), 0);
        assert_eq!(reply(&mut channel, &[1, 0]), [1, 0]);
        assert!(capture.allow_silence_probe());
        session.request(true);
        factory.control.state.lock().unwrap().failed = true;
        assert!(capture.allow_silence_probe());
    }

    #[test]
    fn ambiguous_construction_does_not_pair_another_clients_channel() {
        let (factory, _rx) = Factory::new(SuppressedFlag::default());
        let cancelled = factory.build_session();
        let live = factory.build_session();
        assert!(factory.take_channel().is_none());
        drop(cancelled);
        let channel = factory.take_channel().unwrap();
        assert!(Arc::ptr_eq(&live.id, &channel.0.id));
    }

    #[test]
    fn replacement_and_stale_callbacks_cannot_transfer_or_revoke_consent() {
        let (factory, _rx) = Factory::new(SuppressedFlag::default());
        let first = factory.build_session();
        let old_channel = factory.take_channel().unwrap();
        let old = first.start();
        old.buffer(true);
        first.request(true);
        let next = factory.build_session();
        let _channel = factory.take_channel().unwrap();
        let current = next.start();
        let state = &factory.control.state;
        old.buffer(true);
        first.request(true);
        assert!(state.lock().unwrap().ready_until.is_none());
        assert!(state.lock().unwrap().capture_until.is_none());
        current.buffer(true);
        next.request(true);
        drop(old_channel);
        drop(old);
        assert!(state
            .lock()
            .unwrap()
            .wanted(Instant::now(), false)
            .is_some());
        current.buffer(false);
        assert!(state.lock().unwrap().ready_until.is_none());
        current.buffer(true);
        next.request(true);
        next.stop();
        current.buffer(true);
        next.request(true);
        assert!(state.lock().unwrap().owner.is_none());
    }

    #[test]
    fn expiry_and_suppression_revoke_even_without_more_samples_or_packets() {
        let now = Instant::now();
        for (deadline, suppressed) in [
            (LEASE, false),
            (CAPTURE_TIMEOUT, false),
            (Duration::ZERO, true),
        ] {
            let mut state = State {
                owner: Some(Arc::new(())),
                ready_until: Some(now + LEASE),
                capture_until: Some(
                    now + if deadline == LEASE {
                        LEASE * 2
                    } else {
                        CAPTURE_TIMEOUT
                    },
                ),
                active: true,
                ..State::default()
            };
            assert_eq!(state.wanted(now, false), Some(0));
            assert_eq!(state.wanted(now + deadline, suppressed), None);
            assert!(!state.active);
            assert!(state.ready_until.is_none());
        }
    }

    struct FakeTap(mpsc::Sender<&'static str>);

    impl Tap for FakeTap {
        fn start(&mut self) -> bool {
            self.0.send("start").is_ok()
        }
    }

    impl Drop for FakeTap {
        fn drop(&mut self) {
            let _ = self.0.send("destroy");
        }
    }

    #[test]
    fn permission_delay_cannot_start_a_revoked_tap_or_overlap_its_successor() {
        let (factory, wake) = Factory::new(SuppressedFlag::default());
        let state = factory.control.state.clone();
        let (events, observed) = mpsc::channel();
        let (permit, blocked) = mpsc::channel();
        let monitor = std::thread::spawn(move || {
            monitor(state, SuppressedFlag::default(), wake, || {
                events.send("prepare").unwrap();
                blocked.recv().ok()?;
                Some(FakeTap(events.clone()))
            });
        });
        let event = || observed.recv_timeout(Duration::from_secs(2)).unwrap();
        let session = factory.build_session();
        let mut channel = factory.take_channel().unwrap();
        let capture = session.start();
        capture.buffer(true);
        assert_eq!(reply(&mut channel, &[1, 1]), [1, 0]);
        assert_eq!(event(), "prepare");
        assert_eq!(reply(&mut channel, &[1, 0]), [1, 0]);
        assert_eq!(reply(&mut channel, &[1, 1]), [1, 0]);
        permit.send(()).unwrap();
        assert_eq!(event(), "destroy");
        assert_eq!(event(), "prepare");
        permit.send(()).unwrap();
        assert_eq!(event(), "start");
        // No further SCK activity is needed to release a running reader.
        drop(capture);
        assert_eq!(event(), "destroy");
        drop((factory, session, channel));
        monitor.join().unwrap();
    }
}
