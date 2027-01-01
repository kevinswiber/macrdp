//! Return windows and release a session virtual display on a real disconnect.
//! A display resize replaces the update stream, but does not end the connection.
use super::focused_window::{attribute, flag, pair, AXUIElementGetTypeID};
use super::selective::{Returned, Selection};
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
    selective: Option<&crate::input::MacInputHandler>,
) {
    let selection = selective.map(|handler| {
        let selection = Arc::new(Selection::new(home, display.clone()));
        crate::input::lock_inner(&handler.inner).selection = Some(selection.clone());
        selection
    });
    let activity = Arc::new(ConnectionActivity::default());
    let (change, rx) = watch::channel(None);
    hooks.push(Box::new(ActivityHook(activity.clone())));
    hooks.push(Box::new(ReturnHook {
        selection: selection.clone(),
        active: false,
        change,
        activity: activity.clone(),
    }));
    tokio::spawn(watch_disconnect(
        rx, activity, display, home, tracker, selection,
    ));
}

struct ReturnHook {
    selection: Option<Arc<Selection>>,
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
        if let Some(s) = &self.selection {
            s.connection(Some(Instant::now()));
        }
    }

    fn on_disconnected(
        &mut self,
        _: SocketAddr,
        _: Duration,
        _: Option<&ServerError>,
    ) -> PostConnectionAction {
        // Failed handshakes can report a disconnect too.
        if std::mem::take(&mut self.active) {
            if let Some(s) = &self.selection {
                s.connection(None);
            }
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
    selection: Option<Arc<Selection>>,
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
            let selection = selection.clone();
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
                    let (count, returned) =
                        vd.attached_id().map_or_else(Default::default, |remote| {
                            let can_move = || {
                                start.elapsed() < Duration::from_secs(4)
                                    && current()
                                    && vd.attached_id() == Some(remote)
                            };
                            let mut pids = list_all_pids();
                            if let Some(s) = &selection {
                                s.prioritize(&mut pids);
                            }
                            return_windows(remote, home, &can_move, pids, selection.as_deref())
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
                    // In selective mode the session owns the entire layout
                    // transition. Return windows while the old coordinate
                    // system still tells us which ones are on the remote screen.
                    if let Some(s) = &selection {
                        if vd
                            .attached_id()
                            .is_some_and(|id| CGDisplay::new(id).is_main())
                        {
                            crate::main_display::restore();
                        }
                        if !current() {
                            return false;
                        }
                        s.clear();
                    }
                    vd.park();
                    drop(vd);
                    // The final WindowServer relayout can undo a successful
                    // AX write. Never rescan unrelated windows after release.
                    returned.finish(home, &current);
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
pub(super) struct Screens {
    source: CGRect,
    pub(super) destination: CGRect,
}

pub(super) fn same_rect(a: CGRect, b: CGRect) -> bool {
    let rect = |r: CGRect| (r.origin.x, r.origin.y, r.size.width, r.size.height);
    rect(a) == rect(b)
}

impl Screens {
    pub(super) fn matches(self, other: Self) -> bool {
        same_rect(self.source, other.source) && same_rect(self.destination, other.destination)
    }

    pub(super) fn read(remote: u32, home: u32, remote_main: bool) -> Option<Self> {
        let source = CGDisplay::new(remote);
        let destination = CGDisplay::new(home);
        if !source.is_active()
            || source.is_main() != remote_main
            || source.is_in_mirror_set()
            || !destination.is_active()
            || destination.is_main() == remote_main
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

    pub(super) fn position(self, (x, y, w, h): (f64, f64, f64, f64)) -> Option<CGPoint> {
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
    selection: Option<&Selection>,
) -> (usize, Returned) {
    let Some(screens) = Screens::read(remote, home, selection.is_some()) else {
        return Default::default();
    };
    let mut returned = Returned::default();
    let mut count = 0;
    visit_windows(pids, current, |pid, win, frame| {
        // SAFETY: visit_windows keeps the window alive through this call.
        unsafe {
            let Some(point) = screens.position(frame) else {
                return;
            };
            // Membership above wins over history: if the user already
            // moved it back we must not overwrite their local placement.
            let saved = selection.and_then(|s| s.lookup(pid, win));
            let point = saved.map_or(point, |origin| origin.restore(screens.destination, frame));
            if move_window(win, pid, frame, point, || {
                Screens::read(remote, home, selection.is_some())
                    .is_some_and(|live| live.matches(screens))
                    && current()
            })
            .is_some()
            {
                count += 1;
                if let Some(origin) = saved {
                    returned.record(pid, win, origin);
                }
            }
        }
    });
    (count, returned)
}

pub(super) fn eligible_app(pid: libc::pid_t) -> bool {
    // SAFETY: read process metadata from the retained running application.
    // Missing or terminated processes are ineligible.
    unsafe {
        NSRunningApplication::runningApplicationWithProcessIdentifier(pid).is_some_and(|app| {
            app.activationPolicy() == NSApplicationActivationPolicy::Regular
                && !app.isHidden()
                && !app.isTerminated()
                && app
                    .bundleIdentifier()
                    .is_some_and(|s| !excluded(&s.to_string()))
        })
    }
}

// Borrow each AX element only for the callback. All callers revalidate
// identity and geometry before writing a position.
pub(super) fn visit_windows(
    pids: impl IntoIterator<Item = libc::pid_t>,
    current: &impl Fn() -> bool,
    mut visit: impl FnMut(libc::pid_t, *mut c_void, (f64, f64, f64, f64)),
) {
    for pid in pids {
        if !current() {
            break;
        }
        // SAFETY: only read metadata for live apps. All the AX objects stay
        // on this thread and each window is borrowed from the retained array.
        unsafe {
            if !eligible_app(pid) {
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
                    return;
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
                visit(pid, win, frame);
            }
        }
    }
}

pub(super) unsafe fn frame(win: *mut c_void) -> Option<(f64, f64, f64, f64)> {
    let (x, y) = pair(win, "AXPosition", 1)?;
    let (w, h) = pair(win, "AXSize", 2)?;
    Some((x, y, w, h))
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub(super) fn AXUIElementIsAttributeSettable(
        element: *mut c_void,
        attribute: *const c_void,
        settable: *mut u8,
    ) -> i32;
}

pub(super) unsafe fn move_window(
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
            selection: None,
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
