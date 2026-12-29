//! Return windows and release a session virtual display on a real disconnect.
//! A display resize replaces the update stream, but does not end the connection.
use super::focused_window::{attribute, flag, pair, AXUIElementGetTypeID};
use super::{
    ax_string_attr, list_all_pids, AXUIElementCreateApplication, AXUIElementGetPid,
    AXUIElementSetAttributeValue, AXUIElementSetMessagingTimeout, AXValueCreate, AX_ERROR_SUCCESS,
};
use crate::lock_activity::{ActivityHook, ConnectionActivity, LockDecision};
use crate::{capture::SessionTracker, virtual_display::VirtualDisplay};
use core_foundation::{
    array::CFArray,
    base::{CFType, TCFType},
    string::CFString,
};
use core_graphics::{
    display::CGDisplay,
    geometry::{CGPoint, CGRect},
};
use ironrdp_server::{ConnectionHandler, ConnectionInfo, PostConnectionAction, ServerError};
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use std::{
    ffi::c_void,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::watch;

const GRACE_MS: u64 = 5000;

pub(crate) fn install(
    hooks: &mut Vec<Box<dyn ConnectionHandler>>,
    display: Arc<Mutex<VirtualDisplay>>,
    home: u32,
    tracker: SessionTracker,
) {
    let activity = Arc::new(ConnectionActivity::default());
    let (change, rx) = watch::channel(None);
    hooks.push(Box::new(ActivityHook(activity.clone())));
    hooks.push(Box::new(ReturnHook {
        active: false,
        change,
        activity: activity.clone(),
    }));
    tokio::spawn(watch_disconnect(rx, activity, display, home, tracker));
}

struct ReturnHook {
    active: bool,
    change: watch::Sender<Option<u64>>,
    activity: Arc<ConnectionActivity>,
}

impl ConnectionHandler for ReturnHook {
    fn on_connection_info(&mut self, _: &ConnectionInfo) {
        // macrdp serves one desktop at a time. Invalidate even a sweep that
        // is already waiting for an application to respond to Accessibility.
        self.active = true;
        self.change.send_replace(None);
    }

    fn on_disconnected(
        &mut self,
        _: SocketAddr,
        _: Duration,
        _: Option<&ServerError>,
    ) -> PostConnectionAction {
        // Failed handshakes can report a disconnect too.
        if std::mem::take(&mut self.active) {
            self.change.send_replace(Some(self.activity.now_ms()));
        }
        PostConnectionAction::Continue
    }
}

async fn watch_disconnect(
    mut rx: watch::Receiver<Option<u64>>,
    activity: Arc<ConnectionActivity>,
    display: Arc<Mutex<VirtualDisplay>>,
    home: u32,
    tracker: SessionTracker,
) {
    while rx.changed().await.is_ok() {
        let Some(left) = *rx.borrow_and_update() else {
            continue;
        };
        let due = left.saturating_add(GRACE_MS);
        // Keep one worker, never accumulate timers after rapid reconnects.
        tokio::time::sleep(Duration::from_millis(due.saturating_sub(activity.now_ms()))).await;
        loop {
            if rx.has_changed().unwrap_or(true) {
                break;
            }
            // Share the disconnect lock's bounded handshake grace. This hook
            // does not lock the screen or change the existing lock settings.
            if activity.decide(false, left, due) == LockDecision::Hold {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
            let Some(lease) = tracker.try_idle() else {
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            };
            let display = display.clone();
            let ticket = rx.clone();
            let recent = activity.clone();
            let task = tokio::task::spawn_blocking(move || {
                let _lease = lease;
                objc2::rc::autoreleasepool(|_| {
                    let current = || {
                        !ticket.has_changed().unwrap_or(true)
                            && recent.decide(false, left, due) == LockDecision::Lock
                    };
                    let mut vd = display.lock().unwrap_or_else(|e| e.into_inner());
                    if !current() {
                        return false;
                    }
                    // A slow or unresponsive app must not keep a screen
                    // attached indefinitely. Each AX call also has a timeout.
                    let start = Instant::now();
                    let count = vd.attached_id().map_or(0, |remote| {
                        let can_move = || {
                            start.elapsed() < Duration::from_secs(4)
                                && current()
                                && vd.attached_id() == Some(remote)
                        };
                        return_windows(remote, home, &can_move, list_all_pids())
                    });
                    if count != 0 {
                        // Give applications a turn to process their new frames
                        // before WindowServer records the disappearing layout.
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    if !current() {
                        return false;
                    }
                    tracing::info!(count, "session display: window position requests accepted");
                    vd.park();
                    true
                })
            });
            // A handshake during the scan may have paused it. Resume only
            // for this same disconnect if the handshake did not succeed.
            match task.await {
                Ok(true) => break,
                Ok(false) => continue,
                Err(e) => {
                    tracing::warn!(%e, "return-windows: worker stopped");
                    break;
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Screens {
    source: CGRect,
    destination: CGRect,
}

impl Screens {
    fn matches(self, other: Self) -> bool {
        let rect = |r: CGRect| (r.origin.x, r.origin.y, r.size.width, r.size.height);
        rect(self.source) == rect(other.source) && rect(self.destination) == rect(other.destination)
    }

    fn read(remote: u32, home: u32) -> Option<Self> {
        let source = CGDisplay::new(remote);
        let destination = CGDisplay::new(home);
        if !source.is_active()
            || source.is_main()
            || source.is_in_mirror_set()
            || !destination.is_active()
            || !destination.is_main()
            || destination.is_in_mirror_set()
            || crate::virtual_display::screen_is_locked() != Some(false)
        {
            return None;
        }
        Some(Self {
            source: source.bounds(),
            destination: destination.bounds(),
        })
    }

    fn position(self, (x, y, w, h): (f64, f64, f64, f64)) -> Option<CGPoint> {
        let src = self.source;
        let dst = self.destination;
        if ![
            x,
            y,
            w,
            h,
            src.origin.x,
            src.origin.y,
            src.size.width,
            src.size.height,
            dst.origin.x,
            dst.origin.y,
            dst.size.width,
            dst.size.height,
        ]
        .iter()
        .all(|v| v.is_finite())
            || w <= 0.
            || h <= 0.
            || src.size.width < 100.
            || src.size.height < 100.
            || dst.size.width < 100.
            || dst.size.height < 100.
        {
            return None;
        }
        // A window that merely overlaps the secondary display stays put.
        let center = (x + w / 2., y + h / 2.);
        if !(src.origin.x..src.origin.x + src.size.width).contains(&center.0)
            || !(src.origin.y..src.origin.y + src.size.height).contains(&center.1)
        {
            return None;
        }
        // Map the window center proportionally, then keep the title bar
        // reachable even when the window exceeds the destination's bounds.
        let map = |c: f64, s: f64, d: f64, span: f64, inset: f64| {
            (c / s * d - span / 2.)
                .round()
                .clamp(inset, (d - span).max(inset))
        };
        Some(CGPoint::new(
            dst.origin.x
                + map(
                    center.0 - src.origin.x,
                    src.size.width,
                    dst.size.width,
                    w,
                    0.,
                ),
            dst.origin.y
                + map(
                    center.1 - src.origin.y,
                    src.size.height,
                    dst.size.height,
                    h,
                    40.,
                ),
        ))
    }
}

fn excluded(bundle: &str) -> bool {
    let id = bundle.to_ascii_lowercase();
    id.is_empty()
        || [
            "com.parallels.",
            "com.vmware.",
            "org.virtualbox.",
            "com.utmapp.",
            "app.fullstackio.utm",
            "com.microsoft.rdc",
            "com.microsoft.windowsapp",
            "com.apple.screensharing",
            "com.apple.remotedesktop",
            "org.qemu.",
        ]
        .iter()
        .any(|prefix| id.starts_with(prefix))
}

fn return_windows(
    remote: u32,
    home: u32,
    current: &impl Fn() -> bool,
    pids: impl IntoIterator<Item = libc::pid_t>,
) -> usize {
    let Some(screens) = Screens::read(remote, home) else {
        return 0;
    };
    let mut count = 0;
    for pid in pids {
        if !current() {
            break;
        }
        // SAFETY: only read metadata for live apps. All the AX objects stay
        // on this thread and each window is borrowed from the retained array.
        unsafe {
            let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)
            else {
                continue;
            };
            if app.activationPolicy() != NSApplicationActivationPolicy::Regular
                || app.isHidden()
                || app.isTerminated()
                || app
                    .bundleIdentifier()
                    .is_none_or(|s| excluded(&s.to_string()))
            {
                continue;
            }
            let raw = AXUIElementCreateApplication(pid);
            if raw.is_null() {
                continue;
            }
            let _app = CFType::wrap_under_create_rule(raw.cast());
            AXUIElementSetMessagingTimeout(raw, 0.25);
            let Some(windows) = attribute(raw, "AXWindows").and_then(|v| v.downcast::<CFArray>())
            else {
                continue;
            };
            for value in windows.iter() {
                if !current() {
                    return count;
                }
                let raw = *value;
                if raw.is_null() {
                    continue;
                }
                let window = CFType::wrap_under_get_rule(raw);
                if window.type_of() != AXUIElementGetTypeID() {
                    continue;
                }
                let win = raw.cast_mut();
                AXUIElementSetMessagingTimeout(win, 0.25);
                let Some(frame) = frame(win) else { continue };
                let Some(point) = screens.position(frame) else {
                    continue;
                };
                if move_window(win, pid, frame, point, || {
                    Screens::read(remote, home).is_some_and(|live| live.matches(screens))
                        && current()
                })
                .is_some()
                {
                    count += 1;
                }
            }
        }
    }
    count
}

unsafe fn frame(win: *mut c_void) -> Option<(f64, f64, f64, f64)> {
    let (x, y) = pair(win, "AXPosition", 1)?;
    let (w, h) = pair(win, "AXSize", 2)?;
    Some((x, y, w, h))
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXUIElementIsAttributeSettable(
        element: *mut c_void,
        attribute: *const c_void,
        settable: *mut u8,
    ) -> i32;
}

unsafe fn move_window(
    win: *mut c_void,
    pid: libc::pid_t,
    original: (f64, f64, f64, f64),
    point: CGPoint,
    current: impl FnOnce() -> bool,
) -> Option<()> {
    let mut owner = 0;
    let mut writable = 0;
    let key = CFString::from_static_string("AXPosition");
    if AXUIElementGetPid(win, &mut owner) != AX_ERROR_SUCCESS
        || owner != pid
        || ax_string_attr(win, "AXRole").as_deref() != Some("AXWindow")
        || ax_string_attr(win, "AXSubrole").as_deref() != Some("AXStandardWindow")
        || flag(win, "AXFullScreen")?
        || flag(win, "AXMinimized")?
        || AXUIElementIsAttributeSettable(win, key.as_CFTypeRef(), &mut writable)
            != AX_ERROR_SUCCESS
        || writable == 0
    {
        return None;
    }
    let raw = AXValueCreate(1, (&point as *const CGPoint).cast());
    if raw.is_null() {
        return None;
    }
    let position = CFType::wrap_under_create_rule(raw);
    if frame(win)? != original || !current() {
        return None;
    }
    (AXUIElementSetAttributeValue(win, key.as_CFTypeRef(), position.as_CFTypeRef())
        == AX_ERROR_SUCCESS)
        .then_some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::geometry::CGSize;
    fn screens() -> Screens {
        Screens {
            source: CGRect::new(&CGPoint::new(-1000., -100.), &CGSize::new(1000., 800.)),
            destination: CGRect::new(&CGPoint::new(0., 0.), &CGSize::new(1600., 1000.)),
        }
    }

    #[test]
    fn returns_only_windows_centered_on_the_remote_display() {
        let pos = |frame| screens().position(frame).map(|p| (p.x, p.y));
        assert_eq!(pos((-600., 200., 200., 200.)), Some((700., 400.)));
        assert_eq!(pos((-100., 150., 200., 200.)), None);
        assert_eq!(pos((-900., 650., 200., 150.)), None);
        assert_eq!(pos((-1500., -400., 2000., 1300.)), Some((0., 40.)));
        assert_eq!(pos((-750., 100., f64::NAN, 200.)), None);
        assert_eq!(pos((-750., 100., 0., 200.)), None);
    }

    #[test]
    fn skips_vm_and_remote_desktop_apps() {
        for id in [
            "",
            "com.parallels.desktop.console",
            "com.microsoft.rdc.macos",
            "com.vmware.fusion",
            "com.apple.ScreenSharing",
            "com.utmapp.UTM",
            "app.fullstackio.UTM",
        ] {
            assert!(excluded(id), "{id}");
        }
        assert!(!excluded("com.apple.finder"));
    }

    #[test]
    fn only_a_served_session_arms_cleanup_and_reconnect_cancels_it() {
        let (change, mut rx) = watch::channel(None);
        let mut hook = ReturnHook {
            active: false,
            change,
            activity: Arc::default(),
        };
        let peer = "127.0.0.1:1234".parse().unwrap();
        let info = ConnectionInfo::new(
            0x409,
            ironrdp_pdu::gcc::KeyboardType::IBM_ENHANCED,
            String::new(),
        );
        hook.on_disconnected(peer, Duration::ZERO, None);
        assert!(!rx.has_changed().unwrap());
        hook.on_connection_info(&info);
        hook.on_disconnected(peer, Duration::ZERO, None);
        assert!(rx.borrow_and_update().is_some());
        let ticket = rx.clone();
        hook.on_disconnected(peer, Duration::ZERO, None);
        assert!(!ticket.has_changed().unwrap());
        hook.on_connection_info(&info);
        assert!(ticket.has_changed().unwrap());
        assert!(rx.borrow_and_update().is_none());
        hook.on_disconnected(peer, Duration::ZERO, None);
        assert!(ticket.has_changed().unwrap());
        assert!(rx.borrow_and_update().is_some());
    }

    #[test]
    fn cleanup_waits_for_capture_and_layout_work() {
        use std::sync::atomic::Ordering;
        let tracker = SessionTracker::new(true);
        let pending = tracker.overlay_work.try_read().unwrap();
        assert!(tracker.try_idle().is_none());
        tracker.count.store(1, Ordering::SeqCst);
        drop(pending);
        assert!(tracker.try_idle().is_none());
        tracker.count.store(0, Ordering::SeqCst);
        let cleanup = tracker.try_idle().unwrap();
        assert!(tracker.overlay_work.try_read().is_err());
        drop(cleanup);
        assert!(tracker.overlay_work.try_read().is_ok());
    }

    #[test]
    fn negotiation_needs_no_display() {
        let mut vd = VirtualDisplay::parked(2388, 1580, true);
        let alias = vd.display_id();
        assert_eq!(vd.attached_id(), None);
        assert_eq!(vd.size_pts(), (1194., 790.));
        assert_eq!(vd.mode_px(), (2388, 1580));
        vd.park();
        assert_eq!(crate::virtual_display::current_id(alias), alias);
    }
}
