//! Only the opt-in, primary session display may borrow a window from
//! the Mac. Keep its AX identity and screen-relative position in memory
//! until the display goes away. No window titles or persistent identifiers.
use super::{
    list_all_pids,
    return_windows::{self, Screens},
    AxRef, CFEqual,
};
use crate::virtual_display::VirtualDisplay;
use core_graphics::{
    display::CGDisplay,
    geometry::{CGPoint, CGRect},
};
use std::{
    ffi::c_void,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

type Frame = (f64, f64, f64, f64);

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Origin {
    x: f64,
    y: f64,
}

impl Origin {
    fn capture((x, y, w, h): Frame, home: CGRect) -> Option<Self> {
        let (x, y) = (x - home.origin.x, y - home.origin.y);
        if !(0.0..home.size.width).contains(&(x + w / 2.))
            || !(0.0..home.size.height).contains(&(y + h / 2.))
        {
            return None;
        }
        Some(Self { x, y })
    }

    fn correction(self, home: CGRect, frame: Frame) -> Option<CGPoint> {
        let (x, y, w, h) = frame;
        if ![x, y, w, h].into_iter().all(f64::is_finite) || w <= 0. || h <= 0. {
            return None;
        }
        let pos = self.restore(home, frame);
        ((x - pos.x).abs() > 1. || (y - pos.y).abs() > 1.).then_some(pos)
    }

    pub(super) fn restore(self, home: CGRect, frame: Frame) -> CGPoint {
        // Keep the original offset when reachable. A resized window
        // still needs part of its title bar inside the local display.
        let (_, _, w, _) = frame;
        let grip = w.min(100.);
        CGPoint::new(
            home.origin.x + self.x.clamp(grip - w, home.size.width - grip),
            home.origin.y + self.y.clamp(0., home.size.height - 40.),
        )
    }
}

struct Saved {
    pid: libc::pid_t,
    window: AxRef,
    origin: Origin,
}

impl Saved {
    fn matches(&self, pid: libc::pid_t, window: *const c_void) -> bool {
        // SAFETY: the saved reference is retained. The caller holds the
        // live AXWindow throughout the comparison.
        self.pid == pid && unsafe { CFEqual(self.window.0, window) != 0 }
    }
}

// macOS can swap existing windows onto the remote display as soon as
// it becomes main, before macrdp has issued a single AX write. Keep a
// short-lived snapshot only across that first layout change.
pub(crate) struct LocalPlacement {
    home: u32,
    windows: Vec<Saved>,
}

impl LocalPlacement {
    pub(crate) fn capture(home: u32) -> Option<Self> {
        let local = CGDisplay::new(home);
        if !local.is_main()
            || local.is_in_mirror_set()
            || crate::virtual_display::screen_is_locked() != Some(false)
        {
            return None;
        }
        let bounds = local.bounds();
        let started = Instant::now();
        let mut windows = Vec::new();
        objc2::rc::autoreleasepool(|_| {
            return_windows::visit_windows(
                list_all_pids(),
                &|| started.elapsed() < Duration::from_millis(500),
                |pid, window, frame| {
                    if let Some(origin) = Origin::capture(frame, bounds) {
                        windows.push(Saved {
                            pid,
                            window: AxRef::retain(window),
                            origin,
                        });
                    }
                },
            );
        });
        (!windows.is_empty()
            && local.is_main()
            && return_windows::same_rect(local.bounds(), bounds))
        .then_some(Self { home, windows })
    }

    pub(crate) fn put_back(self, remote: u32) {
        let Some(screens) = Screens::read(remote, self.home, true) else {
            return;
        };
        let start = Instant::now();
        let current = || {
            start.elapsed() < Duration::from_millis(650)
                && Screens::read(remote, self.home, true).is_some_and(|s| s.matches(screens))
        };
        let mut accepted = 0;
        for saved in self.windows {
            if !current() {
                break;
            }
            if !return_windows::eligible_app(saved.pid) {
                continue;
            }
            let win = saved.window.0.cast_mut();
            // SAFETY: the original element is retained, with no lookup
            // by title, app name or window order. Only touch windows whose
            // centers actually crossed to this particular virtual display.
            unsafe {
                let Some(frame) = return_windows::frame(win) else {
                    continue;
                };
                if screens.position(frame).is_none() {
                    continue;
                }
                let pos = saved.origin.restore(screens.destination, frame);
                if return_windows::move_window(win, saved.pid, frame, pos, current).is_some() {
                    accepted += 1;
                }
            }
        }
        tracing::info!(
            accepted,
            "session display: restored local positions after promotion"
        );
    }
}

// Only windows that were still on the remote display and accepted a
// return request participate. A window the user put back stays untouched.
#[derive(Default)]
pub(super) struct Returned(Vec<Saved>);

impl Returned {
    pub(super) fn record(&mut self, pid: libc::pid_t, window: *const c_void, origin: Origin) {
        self.0.push(Saved {
            pid,
            window: AxRef::retain(window),
            origin,
        });
    }

    pub(super) fn finish(self, home: u32, current: &impl Fn() -> bool) {
        if self.0.is_empty() || !current() {
            return;
        }
        // AX success doesn't mean an app has settled. In particular macOS
        // can shift a window a second time after the screen has disappeared.
        let start = Instant::now();
        for _ in 0..9 {
            std::thread::sleep(Duration::from_millis(100));
            if !current() || !idle_since(start) {
                return;
            }
        }
        let local = CGDisplay::new(home);
        let bounds = local.bounds();
        let safe = || {
            current()
                && idle_since(start)
                && start.elapsed() < Duration::from_millis(1600)
                && crate::virtual_display::online_display_ids() == [home]
                && local.is_main()
                && local.is_active()
                && !local.is_in_mirror_set()
                && bounds.size.width >= 100.
                && bounds.size.height >= 100.
                && return_windows::same_rect(local.bounds(), bounds)
                && crate::virtual_display::screen_is_locked() == Some(false)
        };
        for saved in self.0 {
            if !safe() {
                break;
            }
            if !return_windows::eligible_app(saved.pid) {
                continue;
            }
            let win = saved.window.0.cast_mut();
            // SAFETY: retain the exact accepted window until the last
            // write. move_window rechecks owner, role, flags and frame.
            unsafe {
                let Some(frame) = return_windows::frame(win) else {
                    continue;
                };
                let Some(pos) = saved.origin.correction(bounds, frame) else {
                    continue;
                };
                return_windows::move_window(win, saved.pid, frame, pos, safe);
            }
        }
    }
}

fn idle_since(start: Instant) -> bool {
    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event: u32) -> f64;
    }
    // SAFETY: kCGEventSourceStateHIDSystemState, kCGAnyInputEventType.
    // Only compare elapsed durations. No event data is requested.
    let seconds = unsafe { CGEventSourceSecondsSinceLastEventType(1, u32::MAX) };
    seconds.is_finite() && seconds > start.elapsed().as_secs_f64()
}

pub(super) struct Selection {
    home: u32,
    display: Arc<Mutex<VirtualDisplay>>,
    active_since: Mutex<Option<Instant>>,
    saved: Mutex<Vec<Saved>>,
}

impl Selection {
    pub(super) fn new(home: u32, display: Arc<Mutex<VirtualDisplay>>) -> Self {
        Self {
            home,
            display,
            active_since: Mutex::new(None),
            saved: Mutex::new(Vec::new()),
        }
    }

    pub(super) fn connection(&self, since: Option<Instant>) {
        // Reject queued taps from an earlier connection, but keep saved
        // offsets through reconnects until the actual release.
        *self.active_since.lock().unwrap_or_else(|e| e.into_inner()) = since;
    }

    fn active_at(&self, started: Instant) -> bool {
        self.active_since
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| started >= at)
    }

    pub(super) fn current(&self, id: u32, started: Instant) -> bool {
        self.active_at(started)
            && self
                .display
                .try_lock()
                .is_ok_and(|vd| vd.attached_id() == Some(id))
    }

    pub(super) fn origin(&self, frame: Frame) -> Option<Origin> {
        let home = CGDisplay::new(self.home);
        if !home.is_active()
            || home.is_main()
            || home.is_in_mirror_set()
            || crate::virtual_display::screen_is_locked() != Some(false)
        {
            return None;
        }
        Origin::capture(frame, home.bounds())
    }

    pub(super) fn remember(&self, pid: libc::pid_t, window: *const c_void, origin: Origin) {
        let mut list = self.saved.lock().unwrap_or_else(|e| e.into_inner());
        list.retain(|w| !w.matches(pid, window));
        // Closed windows may remain in the table for a long connection.
        if list.len() >= 128 {
            list.remove(0);
        }
        list.push(Saved {
            pid,
            window: AxRef::retain(window),
            origin,
        });
    }

    pub(super) fn lookup(&self, pid: libc::pid_t, window: *const c_void) -> Option<Origin> {
        self.saved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|w| w.matches(pid, window))
            .map(|w| w.origin)
    }

    pub(super) fn prioritize(&self, pids: &mut [libc::pid_t]) {
        let list = self.saved.lock().unwrap_or_else(|e| e.into_inner());
        if !list.is_empty() {
            pids.sort_by_key(|pid| !list.iter().any(|w| w.pid == *pid));
        }
    }

    pub(super) fn clear(&self) {
        self.saved.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::geometry::CGSize;
    fn home(x: f64, y: f64) -> CGRect {
        CGRect::new(&CGPoint::new(x, y), &CGSize::new(1512., 982.))
    }
    #[test]
    fn reconnect_rejects_old_taps_but_keeps_window_identity_until_release() {
        use core_foundation::{base::TCFType, string::CFString};
        use std::time::Duration;
        let selection = Selection::new(
            1,
            Arc::new(Mutex::new(VirtualDisplay::parked(2000, 1400, true))),
        );
        let start = Instant::now();
        assert!(!selection.active_at(start));
        selection.connection(Some(start));
        assert!(selection.active_at(start));
        // Real Core Foundation references exercise CFEqual and retain/release
        // without requiring a running window server or Accessibility access.
        let a = CFString::new("one");
        let b = CFString::new("two");
        let saved = Origin { x: 42., y: 50. };
        selection.remember(1, a.as_CFTypeRef(), saved);
        assert_eq!(selection.lookup(1, b.as_CFTypeRef()), None);
        assert_eq!(selection.lookup(2, a.as_CFTypeRef()), None);
        selection.connection(None);
        assert!(!selection.active_at(start));
        selection.connection(Some(start + Duration::from_millis(1)));
        assert!(!selection.active_at(start));
        assert_eq!(selection.lookup(1, a.as_CFTypeRef()), Some(saved));
        let mut apps = [2, 3, 1];
        selection.prioritize(&mut apps);
        assert_eq!(apps, [1, 2, 3]);
        selection.clear();
        assert_eq!(selection.lookup(1, a.as_CFTypeRef()), None);
    }

    #[test]
    fn corrects_a_second_relayout_but_skips_a_settled_or_invalid_frame() {
        let local = home(0., 0.);
        let original = (640., 408., 342., 198.);
        let origin = Origin::capture(original, local).unwrap();
        assert!(origin.correction(local, original).is_none());
        assert!(origin
            .correction(local, (641., 407.5, 342., 198.))
            .is_none());
        assert!(origin
            .correction(local, (f64::NAN, 600., 342., 198.))
            .is_none());
        let point = origin.correction(local, (1472., 600., 342., 198.)).unwrap();
        assert_eq!((point.x, point.y), (640., 408.));
    }

    #[test]
    fn offset_survives_rotation_and_layout_restore() {
        let frame = (1434., 90., 520., 340.);
        let o = Origin::capture(frame, home(1194., 0.)).unwrap();
        let p = o.restore(home(834., -100.), frame);
        assert_eq!((p.x, p.y), (1074., -10.));
        let p = o.restore(home(0., 0.), frame);
        assert_eq!((p.x, p.y), (240., 90.));
    }
    #[test]
    fn refuses_other_screens_and_keeps_resized_title_bar_reachable() {
        assert!(Origin::capture((743., 42., 200., 300.), home(1194., 0.)).is_none());
        let o = Origin::capture((-500., 42., 1200., 300.), home(0., 0.)).unwrap();
        assert_eq!(o.restore(home(0., 0.), (20., 0., 250., 250.)).x, -150.);
    }
}
