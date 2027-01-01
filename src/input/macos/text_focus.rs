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
use std::{ffi::c_void, ptr};

const MESSAGE_TIMEOUT: f32 = 0.12;

fn active_session() -> bool {
    super::on_console() && crate::virtual_display::screen_is_locked() == Some(false)
}

fn contains((left, top, w, h): (f64, f64, f64, f64), x: f64, y: f64) -> bool {
    [left, top, left + w, top + h].iter().all(|n| n.is_finite())
        && (left..left + w).contains(&x)
        && (top..top + h).contains(&y)
}

// AppKit text views can omit AXEnabled. Require positive focus and
// writability in every case. Unknown subroles (including secure) stay manual.
fn supported(role: &str, subrole: Option<&str>, enabled: Option<bool>) -> bool {
    matches!(
        (role, subrole, enabled),
        ("AXTextField", None | Some("AXSearchField"), Some(true))
            | ("AXTextArea", None, None | Some(true))
    )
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

fn sample(x: f64, y: f64) -> Option<bool> {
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
        let focused = attribute(app, "AXFocusedUIElement")?;
        let field = focused.as_CFTypeRef().cast_mut();
        let mut owner = 0;
        if focused.type_of() != AXUIElementGetTypeID()
            || AXUIElementGetPid(field, &mut owner) != AX_ERROR_SUCCESS
            || owner != pid
            || AXUIElementSetMessagingTimeout(field, MESSAGE_TIMEOUT) != AX_ERROR_SUCCESS
            || !flag(field, "AXFocused")?
        {
            return None;
        }
        let role = ax_string_attr(field, "AXRole")?;
        let subrole = optional::<CFString>(field, "AXSubrole")
            .ok()?
            .map(|s| s.to_string());
        let enabled = optional::<CFBoolean>(field, "AXEnabled")
            .ok()?
            .map(bool::from);
        if !supported(&role, subrole.as_deref(), enabled) || !contains(frame(field)?, x, y) {
            return None;
        }
        // Only ask whether AXValue is settable. Never fetch its contents.
        let key = CFString::from_static_string("AXValue");
        let mut writable = 0;
        if AXUIElementIsAttributeSettable(field, key.as_CFTypeRef(), &mut writable)
            != AX_ERROR_SUCCESS
            || writable == 0
        {
            return None;
        }

        // A different app could cover this field. Hit-test globally using
        // the existing bound_ax_calls timeout. Setting it here would change
        // the timeout of every AX client in the server.
        if !active_session() {
            return None;
        }
        let system = AXUIElementCreateSystemWide();
        if system.is_null() {
            return None;
        }
        let _system = CFType::wrap_under_create_rule(system.cast());
        let mut hit = ptr::null_mut();
        if AXUIElementCopyElementAtPosition(system, x as f32, y as f32, &mut hit)
            != AX_ERROR_SUCCESS
            || hit.is_null()
        {
            return None;
        }
        let hit = CFType::wrap_under_create_rule(hit.cast());
        Some(
            hit == focused
                && AXUIElementGetPid(hit.as_CFTypeRef().cast_mut(), &mut owner) == AX_ERROR_SUCCESS
                && owner == pid
                && attribute(app, "AXFocusedUIElement")? == focused
                && flag(app, "AXFrontmost")?
                && front_pid()? == pid
                && active_session(),
        )
    }
}

pub(crate) fn editable_at(x: f64, y: f64) -> bool {
    objc2::rc::autoreleasepool(|_| sample(x, y) == Some(true))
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
        assert!(supported("AXTextField", None, Some(true)));
        assert!(supported("AXTextField", Some("AXSearchField"), Some(true)));
        assert!(supported("AXTextArea", None, None));
        assert!(supported("AXTextArea", None, Some(true)));
        assert!(!supported("AXTextField", None, None));
        for role in ["AXTextField", "AXTextArea"] {
            assert!(!supported(role, None, Some(false)));
            assert!(!supported(role, Some("AXSecureTextField"), Some(true)));
            assert!(!supported(role, Some("unknown"), Some(true)));
        }
        for role in ["AXButton", "AXComboBox", "AXStaticText", "AXWebArea"] {
            assert!(!supported(role, None, Some(true)));
        }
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
