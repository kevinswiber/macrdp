//! An explicit top-edge tap brings just the focused window to the remote
//! desktop. Never fall back to an app's main window or walk its other windows.
use super::{
    ax_copy_attr, ax_focused_application_pid, ax_string_attr, queue_ax_action,
    AXUIElementCreateApplication, AXUIElementGetPid, AXUIElementSetAttributeValue, AXValueCreate,
    AXValueGetValue, AxAction, AX_ACTION_WAIT, AX_ERROR_SUCCESS,
};
use super::{return_windows, selective::Selection};
use core_foundation::{
    base::{CFType, CFTypeID, TCFType},
    boolean::CFBoolean,
    string::CFString,
};
use core_graphics::{display::CGDisplay, geometry::CGPoint};
use objc2_app_kit::{NSApplicationActivationPolicy, NSRunningApplication};
use std::sync::Arc;
use std::{
    ffi::c_void,
    time::{Duration, Instant},
};

type Rect = (f64, f64, f64, f64);

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    pub(super) fn AXUIElementGetTypeID() -> CFTypeID;
    fn AXValueGetTypeID() -> CFTypeID;
}

#[derive(Clone)]
pub(super) struct Request {
    selection: Option<Arc<Selection>>,
    display: u32,
    bounds: Rect,
    pid: libc::pid_t,
    started: Instant,
}

impl std::fmt::Debug for Request {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("focused window")
    }
}

// NSWorkspace.frontmostApplication can stay pinned to the first app for
// the lifetime of the server. Read the live front process at the tap and
// again on the AX worker. Never guess a window from the MRU or the Dock.
pub(super) fn front_pid() -> Option<libc::pid_t> {
    #[repr(C)]
    struct Psn {
        high: u32,
        low: u32,
    }
    // SAFETY: Processes.h defines GetFrontProcess as returning OSErr (i16)
    // and GetProcessPID as returning OSStatus (i32). Resolve these deprecated
    // HIServices functions at runtime so a missing symbol disables just this
    // gesture. Both output buffers live through their respective calls.
    unsafe {
        let front = libc::dlsym(libc::RTLD_DEFAULT, c"GetFrontProcess".as_ptr());
        let pid_for = libc::dlsym(libc::RTLD_DEFAULT, c"GetProcessPID".as_ptr());
        if front.is_null() || pid_for.is_null() {
            return None;
        }
        let front: unsafe extern "C" fn(*mut Psn) -> i16 = std::mem::transmute(front);
        let pid_for: unsafe extern "C" fn(*const Psn, *mut libc::pid_t) -> i32 =
            std::mem::transmute(pid_for);
        let mut psn = Psn { high: 0, low: 0 };
        let mut pid = 0;
        if front(&mut psn) != 0 || pid_for(&psn, &mut pid) != 0 || pid <= 0 {
            return None;
        }
        let app = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        (app.activationPolicy() == NSApplicationActivationPolicy::Regular
            && !app.isTerminated()
            && !app.isHidden())
        .then_some(pid)
    }
}

pub(super) fn request(id: u32, bounds: Rect, selection: Option<Arc<Selection>>) {
    if !super::on_console() {
        return;
    }
    let display = crate::virtual_display::current_id(id);
    if CGDisplay::new(display).is_main() != selection.is_some() {
        tracing::info!("RDPEI skipped window move on unexpected display");
        return;
    }
    if let Some(pid) = front_pid() {
        queue_ax_action(AxAction::BringWindow(Request {
            selection,
            display,
            bounds,
            pid,
            started: Instant::now(),
        }));
    } else {
        tracing::info!("RDPEI skipped window move without a foreground app");
    }
}

fn landing((x, y, w, h): Rect, (left, top, width, height): Rect) -> Option<CGPoint> {
    if ![x, y, w, h, left, top, width, height]
        .iter()
        .all(|v| v.is_finite())
        || w <= 0.
        || h <= 0.
        || width < 100.
        || height < 100.
    {
        return None;
    }
    let center = (x + w / 2., y + h / 2.);
    if (left..left + width).contains(&center.0) && (top..top + height).contains(&center.1) {
        return None;
    }
    // Keep oversized windows reachable without resizing them. Leave room for
    // the menu bar, even on a display whose global origin is negative.
    let point = CGPoint::new(
        left + ((width - w) / 2.).floor().max(0.),
        top + ((height - h) / 2.).floor().max(40.),
    );
    (point.x != x || point.y != y).then_some(point)
}

// SAFETY: callers pass live AX elements. Copy returns a retained object.
pub(super) unsafe fn attribute(element: *mut c_void, name: &'static str) -> Option<CFType> {
    ax_copy_attr(element, name).map(|v| CFType::wrap_under_create_rule(v))
}

pub(super) unsafe fn pair(
    element: *mut c_void,
    name: &'static str,
    tag: u32,
) -> Option<(f64, f64)> {
    let value = attribute(element, name)?;
    if value.type_of() != AXValueGetTypeID() {
        return None;
    }
    let mut out = [0f64; 2];
    (AXValueGetValue(value.as_CFTypeRef(), tag, out.as_mut_ptr().cast()) != 0)
        .then_some((out[0], out[1]))
}

pub(super) unsafe fn flag(element: *mut c_void, name: &'static str) -> Option<bool> {
    attribute(element, name)?
        .downcast::<CFBoolean>()
        .map(bool::from)
}

// The system-wide AX query can fail with kAXErrorCannotComplete even when
// the foreground app answers directly. Treat a conflicting PID as a veto.
// Require the app and window to confirm focus on both sides of the reads.
unsafe fn focused_window(app: *mut c_void, pid: libc::pid_t) -> Option<CFType> {
    if ax_focused_application_pid().is_some_and(|other| other != pid) || !flag(app, "AXFrontmost")?
    {
        return None;
    }
    let window = attribute(app, "AXFocusedWindow")?;
    if window.type_of() != AXUIElementGetTypeID() {
        return None;
    }
    // With a text field active, AXFocused belongs to the control, while
    // AXFocusedWindow still identifies its containing window. Require the
    // control to corroborate that exact window in the same process.
    if flag(window.as_CFTypeRef().cast_mut(), "AXFocused") != Some(true) {
        let control = attribute(app, "AXFocusedUIElement")?;
        if control.type_of() != AXUIElementGetTypeID() {
            return None;
        }
        let element = control.as_CFTypeRef().cast_mut();
        let mut owner = 0;
        if AXUIElementGetPid(element, &mut owner) != AX_ERROR_SUCCESS
            || owner != pid
            || !flag(element, "AXFocused")?
            || attribute(element, "AXWindow")? != window
        {
            return None;
        }
    }
    Some(window)
}

// Keep the input thread wait and the maximum queue delay unchanged.
// On a newly promoted primary the two AX focus checks and the additional
// geometry checks took 251 ms even when the same window stayed focused.
const SELECTIVE_WRITE_DEADLINE: Duration = Duration::from_millis(400);

fn timely(elapsed: Duration, selective_write: bool) -> bool {
    elapsed
        < if selective_write {
            SELECTIVE_WRITE_DEADLINE
        } else {
            AX_ACTION_WAIT
        }
}

impl Request {
    fn current(&self, final_check: bool) -> bool {
        // Fast user switching can happen while the AX request is queued.
        if !super::on_console() {
            return false;
        }
        let screen = CGDisplay::new(self.display);
        let b = screen.bounds();
        screen.is_active()
            && screen.is_main() == self.selection.is_some()
            && self
                .selection
                .as_ref()
                .is_none_or(|s| s.current(self.display, self.started))
            && !screen.is_in_mirror_set()
            && self.bounds == (b.origin.x, b.origin.y, b.size.width, b.size.height)
            && front_pid() == Some(self.pid)
            && timely(
                self.started.elapsed(),
                final_check && self.selection.is_some(),
            )
    }

    pub(super) fn run(self) {
        // AX accepting a position is not proof of what the client rendered.
        // Keep application identity, window titles and coordinates out of the log.
        let outcome = self.try_move().unwrap_or("window attributes unavailable");
        tracing::info!(outcome, "RDPEI focused window request");
    }

    fn try_move(self) -> Option<&'static str> {
        if !self.current(false) {
            return Some("stale request");
        }
        // SAFETY: retain the app and window for the entire operation. AX
        // positions and sizes are pairs of CGFloat (f64 on supported Macs).
        unsafe {
            let raw = AXUIElementCreateApplication(self.pid);
            if raw.is_null() {
                return Some("application unavailable");
            }
            let app = CFType::wrap_under_create_rule(raw.cast());
            let application = app.as_CFTypeRef().cast_mut();
            let Some(window) = focused_window(application, self.pid) else {
                return Some("focus unconfirmed");
            };
            let win = window.as_CFTypeRef().cast_mut();
            let mut pid = 0;
            if AXUIElementGetPid(win, &mut pid) != AX_ERROR_SUCCESS
                || pid != self.pid
                || ax_string_attr(win, "AXRole").as_deref() != Some("AXWindow")
                || ax_string_attr(win, "AXSubrole").as_deref() != Some("AXStandardWindow")
            {
                return Some("unsupported window");
            }
            for key in ["AXFullScreen", "AXMinimized"] {
                if flag(win, key)? {
                    return Some("full-screen or minimized");
                }
            }
            let (x, y) = pair(win, "AXPosition", 1)?;
            let (w, h) = pair(win, "AXSize", 2)?;
            let Some(point) = landing((x, y, w, h), self.bounds) else {
                return Some("already on display or invalid geometry");
            };
            if let Some(selection) = &self.selection {
                if !return_windows::eligible_app(pid) {
                    return Some("excluded application");
                }
                let frame = (x, y, w, h);
                let Some(origin) = selection.origin(frame) else {
                    return Some("window outside local display");
                };
                // Reject an oversized window whose center would never enter
                // the remote display: disconnect cleanup uses that center.
                if point.x + w / 2. >= self.bounds.0 + self.bounds.2
                    || point.y + h / 2. >= self.bounds.1 + self.bounds.3
                {
                    return Some("window too large for remote display");
                }
                super::AXUIElementSetMessagingTimeout(win, 0.15);
                let moved = return_windows::move_window(win, pid, frame, point, || {
                    focused_window(application, pid).as_ref() == Some(&window)
                        && selection.origin(frame) == Some(origin)
                        && return_windows::frame(win) == Some(frame)
                        && self.current(true)
                });
                if moved.is_some() {
                    selection.remember(pid, win, origin);
                    return Some("position accepted");
                }
                return Some("position rejected or stale");
            }
            let value = AXValueCreate(1, (&point as *const CGPoint).cast());
            if value.is_null() {
                return Some("position unavailable");
            }
            let position = CFType::wrap_under_create_rule(value);
            // Focus can change while an app services AX calls. Refuse stale
            // work before the sole write, including after a display resize.
            if focused_window(application, pid).as_ref() != Some(&window) || !self.current(true) {
                return Some("focus or display changed");
            }
            let key = CFString::from_static_string("AXPosition");
            let status =
                AXUIElementSetAttributeValue(win, key.as_CFTypeRef(), position.as_CFTypeRef());
            Some(if status == AX_ERROR_SUCCESS {
                "position accepted"
            } else {
                "position rejected"
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const REMOTE: Rect = (1512., 0., 1194., 790.);

    #[test]
    fn extra_time_only_for_an_in_progress_selective_write() {
        assert!(timely(Duration::ZERO, false));
        assert!(!timely(AX_ACTION_WAIT, false));
        assert!(!timely(Duration::from_millis(251), false));
        assert!(timely(Duration::from_millis(251), true));
        assert!(!timely(SELECTIVE_WRITE_DEADLINE, true));
    }

    #[test]
    fn centers_one_window_and_skips_a_window_already_there() {
        let p = landing((40., 50., 680., 490.), REMOTE).unwrap();
        assert_eq!((p.x, p.y), (1769., 150.));
        assert!(landing((p.x, p.y, 680., 490.), REMOTE).is_none());
        assert!(landing((1500., 100., 450., 250.), REMOTE).is_none());
    }

    #[test]
    fn a_large_window_keeps_its_title_bar_in_reach() {
        let target = (-834., -100., 834., 1150.);
        let p = landing((100., 90., 1300., 1180.), target).unwrap();
        assert_eq!((p.x, p.y), (-834., -60.));
        assert!(landing((p.x, p.y, 1300., 1180.), target).is_none());
    }

    #[test]
    fn ignore_empty_or_unavailable_geometry() {
        for window in [(0., 0., 0., 100.), (0., 0., 250., f64::NAN)] {
            assert!(landing(window, REMOTE).is_none());
        }
        assert!(landing((10., 10., 500., 300.), (0., 0., 0., 0.)).is_none());
    }
}
