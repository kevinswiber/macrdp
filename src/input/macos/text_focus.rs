//! Read-only hint for a completed tap. Run on the AX worker and expire the
//! result against the original tap time. An AX timeout bounds one message.
use super::{
    ax_string_attr,
    focused_window::{attribute, flag, front_pid, AXUIElementGetTypeID},
    return_windows::{frame, AXUIElementIsAttributeSettable},
    AXUIElementCopyAttributeValue, AXUIElementCopyElementAtPosition, AXUIElementCreateApplication,
    AXUIElementCreateSystemWide, AXUIElementGetPid, AXUIElementSetMessagingTimeout,
    AX_ERROR_SUCCESS,
};
use core_foundation::{
    base::{CFType, TCFType},
    boolean::CFBoolean,
    string::CFString,
    ConcreteCFType,
};
use std::{
    ffi::c_void,
    ptr,
    time::{Duration, Instant},
};

const MESSAGE_TIMEOUT: f32 = 0.12;

fn active_session() -> bool {
    super::on_console() && crate::virtual_display::screen_is_locked() == Some(false)
}

fn contains((left, top, w, h): (f64, f64, f64, f64), x: f64, y: f64) -> bool {
    [left, top, left + w, top + h].iter().all(|n| n.is_finite())
        && (left..left + w).contains(&x)
        && (top..top + h).contains(&y)
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Field {
    Text,
    Secure,
    Area,
    Combo,
}

// AppKit text views can omit AXEnabled. A secure field gets the same
// Direct keyboard hint. No field type or content crosses the channel.
fn field_type(role: &str, subrole: Option<&str>, enabled: Option<bool>) -> Option<Field> {
    match (role, subrole, enabled) {
        ("AXTextField", None | Some("AXSearchField"), Some(true)) => Some(Field::Text),
        ("AXTextField", Some("AXSecureTextField"), Some(true)) => Some(Field::Secure),
        ("AXTextArea", None, None | Some(true)) => Some(Field::Area),
        ("AXComboBox", None | Some("AXSearchField"), Some(true)) => Some(Field::Combo),
        _ => None,
    }
}

// SAFETY: element must be live. Query capabilities only, never values or selections.
unsafe fn settable(element: *mut c_void, name: &'static str) -> bool {
    let key = CFString::from_static_string(name);
    let mut writable = 0;
    AXUIElementIsAttributeSettable(element, key.as_CFTypeRef(), &mut writable) == AX_ERROR_SUCCESS
        && writable != 0
}

type Bounds = (f64, f64, f64, f64);

// Keep the extra hit area inside the editable line horizontally. Some
// web editors expose just the line of text, e.g. 24 pt in a 48 pt box.
fn in_line_padding(rect: Bounds, x: f64, y: f64) -> bool {
    let (left, top, width, height) = rect;
    let margin = ((48.0 - height) / 2.0).clamp(0.0, 12.0);
    height > 0.0 && contains((left, top - margin, width, height + 2.0 * margin), x, y)
}

// SAFETY: callers keep every AX reference alive for the duration of these
// reads. An AX parent or hit must be an element in the same process.
unsafe fn prepare(element: &CFType, pid: libc::pid_t) -> bool {
    let mut owner = 0;
    element.type_of() == AXUIElementGetTypeID()
        && AXUIElementGetPid(element.as_CFTypeRef().cast_mut(), &mut owner) == AX_ERROR_SUCCESS
        && owner == pid
        && AXUIElementSetMessagingTimeout(element.as_CFTypeRef().cast_mut(), MESSAGE_TIMEOUT)
            == AX_ERROR_SUCCESS
}

unsafe fn hit_test(system: *mut c_void, pid: libc::pid_t, x: f64, y: f64) -> Option<CFType> {
    if !(x as f32).is_finite() || !(y as f32).is_finite() {
        return None;
    }
    let mut hit = ptr::null_mut();
    if AXUIElementCopyElementAtPosition(system, x as f32, y as f32, &mut hit) != AX_ERROR_SUCCESS
        || hit.is_null()
    {
        return None;
    }
    let hit = CFType::wrap_under_create_rule(hit.cast());
    prepare(&hit, pid).then_some(hit)
}

unsafe fn parent(element: &CFType, pid: libc::pid_t) -> Option<CFType> {
    let parent = attribute(element.as_CFTypeRef().cast_mut(), "AXParent")?;
    prepare(&parent, pid).then_some(parent)
}

unsafe fn role_of(element: &CFType) -> Option<String> {
    ax_string_attr(element.as_CFTypeRef().cast_mut(), "AXRole")
}

unsafe fn web_area(
    element: &CFType,
    pid: libc::pid_t,
    current: &impl Fn() -> bool,
) -> Option<CFType> {
    let mut node = element.clone();
    for _ in 0..6 {
        if !current() {
            return None;
        }
        match role_of(&node)?.as_str() {
            "AXWebArea" => return Some(node),
            "AXWindow" | "AXToolbar" | "AXApplication" => break,
            _ => node = parent(&node, pid)?,
        }
    }
    None
}

// Some web search buttons replace themselves with an editor after a
// transition. Only wait for that button, on the same page and window.
// Keep the normal 50 ms path for controls which are already focused.
unsafe fn resolve_focus(
    app: *mut c_void,
    system: *mut c_void,
    pid: libc::pid_t,
    point: (f64, f64),
    at: Instant,
    current: &impl Fn() -> bool,
) -> Option<CFType> {
    let focus = || {
        let e = attribute(app, "AXFocusedUIElement")?;
        prepare(&e, pid).then_some(e)
    };
    let initial = focus()?;
    if !matches!(role_of(&initial)?.as_str(), "AXWebArea" | "AXButton") {
        return Some(initial);
    }
    if !current() {
        return None;
    }
    let button = hit_test(system, pid, point.0, point.1)?;
    if role_of(&button)? != "AXButton" {
        return None;
    }
    let page = web_area(&button, pid, current)?;
    if initial != page && initial != button {
        return None;
    }
    let window = attribute(app, "AXFocusedWindow")?;
    if !prepare(&window, pid) {
        return None;
    }
    let mut candidate = None;
    for ms in [145, 260, 395] {
        // Release the worker promptly when a later tap supersedes us.
        let delay = Duration::from_millis(ms);
        while at.elapsed() < delay {
            if !current() {
                return None;
            }
            std::thread::sleep(
                delay
                    .saturating_sub(at.elapsed())
                    .min(Duration::from_millis(12)),
            );
        }
        if !current()
            || !active_session()
            || front_pid()? != pid
            || attribute(app, "AXFocusedWindow")? != window
        {
            return None;
        }
        let next = focus()?;
        if candidate.as_ref().is_some_and(|e| e != &next) {
            return None;
        }
        if next == page || next == button {
            continue;
        }
        if !matches!(
            role_of(&next)?.as_str(),
            "AXComboBox" | "AXTextField" | "AXTextArea"
        ) {
            return None;
        }
        if web_area(&next, pid, current)? != page || !current() {
            return None;
        }
        let hit = hit_test(system, pid, point.0, point.1)?;
        if hit == next {
            return Some(next);
        }
        // A browser may move focus before updating the hit target.
        if hit != button && (role_of(&hit)? != "AXGroup" || parent(&next, pid)? != hit) {
            return None;
        }
        candidate = Some(next);
    }
    None
}

// Safari sometimes returns the enclosing group instead of the focused
// element. Never accept arbitrary ancestors, siblings, buttons or links.
unsafe fn group_hit(
    system: *mut c_void,
    pid: libc::pid_t,
    focused: &CFType,
    hit: &CFType,
    kind: Field,
    rect: Bounds,
    inside: bool,
) -> Option<bool> {
    let field = focused.as_CFTypeRef().cast_mut();
    if !matches!(kind, Field::Text | Field::Area)
        || role_of(hit)? != "AXGroup"
        || parent(focused, pid)? != *hit
        || !settable(field, "AXSelectedTextRange")
    {
        return None;
    }
    let container = parent(hit, pid)?;
    if kind == Field::Text {
        // During Safari's address-bar animation hit testing returns the
        // toolbar's group for several hundred milliseconds.
        return Some(inside && role_of(&container)? == "AXToolbar");
    }
    // Limit padding to web editors. A sibling control in the group has
    // its own hit and must not reopen the keyboard.
    let web = match role_of(&container)?.as_str() {
        "AXWebArea" => true,
        "AXGroup" => role_of(&parent(&container, pid)?)? == "AXWebArea",
        _ => false,
    };
    let (left, top, width, height) = rect;
    Some(web && hit_test(system, pid, left + width / 2., top + height / 2.)? == *focused)
}

// Distinguish an absent optional attribute from a timeout or malformed reply.
// SAFETY: the caller keeps the AX element alive for the copy.
unsafe fn optional<T: ConcreteCFType>(
    element: *mut c_void,
    name: &'static str,
) -> Result<Option<T>, ()> {
    const ATTRIBUTE_UNSUPPORTED: i32 = -25205;
    const NO_VALUE: i32 = -25212;
    let key = CFString::from_static_string(name);
    let mut value = ptr::null();
    match AXUIElementCopyAttributeValue(element, key.as_CFTypeRef(), &mut value) {
        ATTRIBUTE_UNSUPPORTED | NO_VALUE => Ok(None),
        AX_ERROR_SUCCESS if !value.is_null() => CFType::wrap_under_create_rule(value)
            .downcast_into::<T>()
            .map(Some)
            .ok_or(()),
        _ => Err(()),
    }
}

fn sample(x: f64, y: f64, at: Instant, current: &impl Fn() -> bool) -> Option<bool> {
    if !(x as f32).is_finite()
        || !(y as f32).is_finite()
        || !active_session()
        || !crate::input::accessibility_access(false)
    {
        return None;
    }
    let pid = front_pid()?;
    // SAFETY: Create/Copy return retained references. Keep each owner alive
    // across all uses of its raw pointer and type-check AX attributes.
    unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            return None;
        }
        let _app = CFType::wrap_under_create_rule(app.cast());
        if AXUIElementSetMessagingTimeout(app, MESSAGE_TIMEOUT) != AX_ERROR_SUCCESS
            || !flag(app, "AXFrontmost")?
        {
            return None;
        }
        // Hit-test globally using the server's existing bound_ax_calls
        // timeout. Setting it here would affect every AX client in macrdp.
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return None;
        }
        let _system = CFType::wrap_under_create_rule(system.cast());
        let focused = resolve_focus(app, system, pid, (x, y), at, current)?;
        let field = focused.as_CFTypeRef().cast_mut();
        if !flag(field, "AXFocused")? {
            return None;
        }
        let role = ax_string_attr(field, "AXRole")?;
        let subrole = optional::<CFString>(field, "AXSubrole")
            .ok()?
            .map(|s| s.to_string());
        let enabled = optional::<CFBoolean>(field, "AXEnabled")
            .ok()?
            .map(bool::from);
        let kind = field_type(&role, subrole.as_deref(), enabled)?;
        // An editable search box and a list-only selector can both have
        // a settable value. Require a text selection API for a combo box.
        let rect = frame(field)?;
        let inside = contains(rect, x, y);
        if !(inside || (kind == Field::Area && in_line_padding(rect, x, y)))
            || !settable(field, "AXValue")
            || (kind == Field::Combo && !settable(field, "AXSelectedTextRange"))
        {
            return None;
        }

        if !current() || !active_session() {
            return None;
        }
        let hit = hit_test(system, pid, x, y)?;
        let matches = if hit == focused {
            inside
        } else {
            group_hit(system, pid, &focused, &hit, kind, rect, inside)?
        };
        Some(
            matches
                && attribute(app, "AXFocusedUIElement")? == focused
                && flag(app, "AXFrontmost")?
                && front_pid()? == pid
                && active_session(),
        )
    }
}

pub(crate) fn editable_at(x: f64, y: f64, at: Instant, current: &impl Fn() -> bool) -> bool {
    objc2::rc::autoreleasepool(|_| sample(x, y, at, current) == Some(true))
}

#[cfg(test)]
pub(crate) fn test_front_pid() -> Option<i32> {
    objc2::rc::autoreleasepool(|_| front_pid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allow_only_known_fields_and_appkit_text_views() {
        let classify = |role, subrole| field_type(role, subrole, Some(true));
        assert_eq!(classify("AXTextField", None), Some(Field::Text));
        assert_eq!(
            classify("AXTextField", Some("AXSearchField")),
            Some(Field::Text)
        );
        assert_eq!(
            classify("AXTextField", Some("AXSecureTextField")),
            Some(Field::Secure)
        );
        assert_eq!(classify("AXComboBox", None), Some(Field::Combo));
        assert_eq!(classify("AXTextArea", None), Some(Field::Area));
        assert_eq!(field_type("AXTextArea", None, None), Some(Field::Area));
        assert_eq!(field_type("AXTextField", None, None), None);
        assert_eq!(field_type("AXComboBox", None, None), None);
        for role in ["AXTextField", "AXTextArea", "AXComboBox"] {
            assert_eq!(field_type(role, None, Some(false)), None);
            assert_eq!(
                field_type(role, Some("AXSecureTextField"), Some(false)),
                None
            );
            assert_eq!(classify(role, Some("unknown")), None);
        }
        for role in ["AXButton", "AXPopUpButton", "AXStaticText", "AXWebArea"] {
            assert_eq!(classify(role, None), None);
        }
    }

    #[test]
    fn line_padding_is_vertical_limited_and_excludes_invalid_geometry() {
        let rect = (-50., 10., 100., 24.);
        assert!(in_line_padding(rect, 0., -2.));
        assert!(in_line_padding(rect, 0., 45.99));
        assert!(!in_line_padding(rect, 0., 46.));
        assert!(!in_line_padding(rect, -51., 22.));
        assert!(!in_line_padding(rect, 50., 22.));
        assert!(!in_line_padding((0., 0., 80., 70.), 10., 71.));
        assert!(!in_line_padding((0., 0., 80., 4.), 10., 17.));
        assert!(!in_line_padding((0., 0., 80., 0.), 10., 1.));
        assert!(!in_line_padding((0., 0., 80., f64::NAN), 10., 1.));
    }

    #[test]
    fn require_a_valid_screen_point_inside_nonempty_bounds() {
        let rect = (-100., -30., 80., 50.);
        assert!(contains(rect, -100., -30.));
        assert!(!contains(rect, -20., 0.));
        assert!(!contains(rect, -50., 20.));
        assert!(!contains(rect, f64::NAN, 0.));
        for width in [0., -1., f64::NAN, f64::INFINITY] {
            assert!(!contains((0., 0., width, 15.), 0., 0.));
        }
    }
}
