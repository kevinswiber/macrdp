//! A change of primary display can leave Safari's hit tests vertically
//! displaced while its AX frames still match the desktop. This affects
//! read-only keyboard hints. Never translate the point sent to macOS.
use super::{
    attribute, ax_string_attr, contains, frame, hit_test, prepare, role_of, web_area, Bounds,
};
use core_foundation::base::{CFType, TCFType};
use core_graphics::display::CGDisplay;
use std::{ffi::c_void, sync::Mutex};

fn primary_height() -> f64 {
    CGDisplay::main().bounds().size.height
}

/// Remember only the last two distinct main heights seen by this server, in
/// points. A process starting after the change has no basis for a retry.
pub(crate) struct ScreenHeights(Mutex<(f64, f64)>);

impl Default for ScreenHeights {
    fn default() -> Self {
        let h = primary_height();
        Self(Mutex::new((h, h)))
    }
}

impl ScreenHeights {
    fn observe(&self, height: f64) -> Option<f64> {
        if !height.is_finite() || height <= 0. {
            return None;
        }
        let mut pair = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if pair.1 != height {
            *pair = (pair.1, height);
        }
        (pair.0.is_finite() && pair.0 > 0. && pair.0 != height).then_some(pair.0 - height)
    }
}

// The candidate's own geometry must contradict a normal hit at the
// alternate position. Otherwise this could just be the next control.
fn displaced(rect: Bounds, (x, y): (f64, f64), dy: f64) -> bool {
    dy.is_finite() && contains(rect, x, y) && !contains(rect, x, y + dy)
}

struct Shift {
    pid: libc::pid_t,
    dy: f64,
    page: CFType,
    window: CFType,
}

pub(super) struct Hits<'a> {
    system: *mut c_void,
    shift: Option<Shift>,
    current: &'a dyn Fn() -> bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Container {
    Page,
    Dialog,
}

fn container(role: &str, subrole: Option<&str>) -> Option<Container> {
    match (role, subrole) {
        ("AXWebArea", _) => Some(Container::Page),
        ("AXGroup", Some("AXApplicationDialog")) => Some(Container::Dialog),
        _ => None,
    }
}

unsafe fn container_of(e: &CFType) -> Option<Container> {
    let role = role_of(e)?;
    let subrole = if role == "AXGroup" {
        ax_string_attr(e.as_CFTypeRef().cast_mut(), "AXSubrole")
    } else {
        None
    };
    container(&role, subrole.as_deref())
}

impl<'a> Hits<'a> {
    pub(super) fn new(system: *mut c_void, current: &'a dyn Fn() -> bool) -> Self {
        Self {
            system,
            shift: None,
            current,
        }
    }

    // SAFETY: the caller holds the system element and the press hit live
    // on this worker. Never consult a different window or follow a link
    // from a later click. Only a matching, timely release reaches here.
    pub(super) unsafe fn press(
        &mut self,
        raw: &CFType,
        pid: libc::pid_t,
        point: (f64, f64),
        heights: &ScreenHeights,
        timely: &impl Fn() -> bool,
    ) -> Option<CFType> {
        let dy = heights.observe(primary_height())?;
        if !timely()
            || !prepare(raw, pid)
            || container_of(raw).is_none()
            || super::super::bundle_identifier_for_pid(pid).as_deref() != Some("com.apple.Safari")
        {
            return None;
        }
        let window = attribute(raw.as_CFTypeRef().cast_mut(), "AXWindow")?;
        if !prepare(&window, pid) {
            return None;
        }
        let page = web_area(raw, pid, timely)?;
        let shift = Shift {
            pid,
            dy,
            page,
            window,
        };
        let corrected = shift.lookup(self.system, raw, point, timely)?;
        if !matches!(
            role_of(&corrected)?.as_str(),
            "AXLink" | "AXButton" | "AXStaticText" | "AXTextField" | "AXTextArea" | "AXComboBox"
        ) || !timely()
        {
            return None;
        }
        self.shift = Some(shift);
        Some(corrected)
    }

    pub(super) unsafe fn at(&self, pid: libc::pid_t, x: f64, y: f64) -> Option<CFType> {
        let raw = hit_test(self.system, pid, x, y)?;
        let Some(shift) = &self.shift else {
            return Some(raw);
        };
        // A button or another control can cover this point by the time
        // focus settles. Never let a previous correction override it.
        if pid != shift.pid
            || attribute(raw.as_CFTypeRef().cast_mut(), "AXWindow")? != shift.window
            || (raw != shift.page
                && (container_of(&raw)? != Container::Dialog
                    || web_area(&raw, pid, &self.current)? != shift.page))
        {
            return None;
        }
        shift.lookup(self.system, &raw, (x, y), &self.current)
    }
}

impl Shift {
    unsafe fn lookup(
        &self,
        system: *mut c_void,
        raw: &CFType,
        point: (f64, f64),
        current: &impl Fn() -> bool,
    ) -> Option<CFType> {
        if !current() {
            return None;
        }
        let (x, y) = point;
        let bounds = frame(self.window.as_CFTypeRef().cast_mut())?;
        if !contains(bounds, x, y) || !contains(bounds, x, y + self.dy) {
            return None;
        }
        let hit = hit_test(system, self.pid, x, y + self.dy)?;
        let elem = hit.as_CFTypeRef().cast_mut();
        if !current()
            || attribute(elem, "AXWindow")? != self.window
            || web_area(&hit, self.pid, current)? != self.page
        {
            return None;
        }
        // During a dialog handoff the original point can be on the
        // backdrop. linked_search still has to prove the exact dialog,
        // the search landmark and a separate match at the field center.
        if container_of(&hit) == Some(Container::Dialog) {
            return (*raw == self.page || *raw == hit).then_some(hit);
        }
        if !displaced(frame(elem)?, point, self.dy) {
            return None;
        }
        if *raw != self.page {
            let mut node = hit.clone();
            for _ in 0..5 {
                if !current() {
                    return None;
                }
                node = super::parent(&node, self.pid)?;
                if node == *raw {
                    return Some(hit);
                }
                if node == self.page {
                    break;
                }
            }
            return None;
        }
        Some(hit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_last_distinct_primary_height_provides_a_candidate() {
        let history = ScreenHeights(Mutex::new((1152., 1152.)));
        assert_eq!(history.observe(1152.), None);
        assert_eq!(history.observe(982.), Some(170.));
        assert_eq!(history.observe(982.), Some(170.));
        assert_eq!(history.observe(790.), Some(192.));
        assert_eq!(history.observe(1152.), Some(-362.));
    }

    #[test]
    fn bad_display_samples_cannot_supply_a_correction() {
        let history = ScreenHeights(Mutex::new((0., 0.)));
        for h in [0., -1., f64::NAN, f64::INFINITY, 820., 820.] {
            assert_eq!(history.observe(h), None);
        }
        assert_eq!(history.observe(1080.), Some(-260.));
        assert_eq!(history.observe(f64::NAN), None);
        assert_eq!(history.observe(1080.), Some(-260.));
    }

    #[test]
    fn a_covering_control_vetoes_a_previous_correction() {
        assert_eq!(container("AXWebArea", None), Some(Container::Page));
        assert_eq!(
            container("AXGroup", Some("AXApplicationDialog")),
            Some(Container::Dialog)
        );
        // A subsequent hit on a sibling or an overlay at the original
        // point vetoes even a geometrically convincing alternate hit.
        for role in [
            "AXButton",
            "AXLink",
            "AXTextField",
            "AXStaticText",
            "AXGroup",
        ] {
            assert_eq!(container(role, None), None);
        }
        assert_eq!(container("AXGroup", Some("AXLandmarkSearch")), None);
        assert_eq!(container("AXButton", Some("AXApplicationDialog")), None);
    }

    #[test]
    fn displaced_hit_requires_a_match_at_the_real_tap_only() {
        let p = (100., 100.);
        let field = (50., 85., 130., 30.);
        assert!(displaced(field, p, 170.));
        assert!(displaced(field, p, -25.));
        assert!(!displaced(field, p, 8.));
        assert!(!displaced(field, p, 0.));
        assert!(!displaced(field, p, f64::NAN));
        assert!(!displaced((50., 255., 130., 30.), p, 170.));
        assert!(!displaced((50., 10., 130., 300.), p, 170.));
        assert!(!displaced(field, (200., 100.), 170.));
    }
}
