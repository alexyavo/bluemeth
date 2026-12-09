//! CoreGraphics input simulation with a hardcoded choice of a zero-delta
//! mouse move or an F20 press-and-release pair.
//! Only the menu action may request permission; background checks never do.

use std::ffi::c_void;
use std::ptr::{self, NonNull};

use objc2_core_foundation::{CFRetained, CFType, CGPoint};
use objc2_foundation::NSProcessInfo;

use crate::simulation::IDLE_THRESHOLD;

pub const ACCESS_ERROR: &str = "Simulate Activity: input permission required";

// Implementation choice only: no preference, menu item, or runtime fallback.
const SIMULATION_METHOD: SimulationMethod = SimulationMethod::MouseMove;

enum SimulationMethod {
    MouseMove,
    #[allow(dead_code, reason = "Retained as an alternative simulation method")]
    F20,
}

impl SimulationMethod {
    fn post(self) -> Result<(), &'static str> {
        match self {
            Self::MouseMove => post_mouse_move(),
            Self::F20 => post_f20_keypress(),
        }
    }
}

/// macOS 27 renamed the privacy pane, but kept its Accessibility APIs and URL.
pub fn permission_pane_name() -> &'static str {
    if NSProcessInfo::processInfo()
        .operatingSystemVersion()
        .majorVersion
        >= 27
    {
        "Device Control and Data Access"
    } else {
        "Accessibility"
    }
}

pub fn access_instructions() -> String {
    format!(
        "Enable bluemeth in {} to allow simulated input. Then turn Simulate Activity on again.",
        permission_pane_name()
    )
}

const COMBINED_SESSION_STATE: i32 = 0;
const ANY_INPUT_EVENT: u32 = u32::MAX;
// kVK_F20 from HIToolbox/Events.h.
const F20_KEY_CODE: u16 = 0x5A;
const HID_EVENT_TAP: u32 = 0;
// kCGEventMouseMoved, kCGMouseButtonLeft and CGEventField values from CoreGraphics.
const MOUSE_MOVED: u32 = 5;
const LEFT_MOUSE_BUTTON: u32 = 0;
const MOUSE_EVENT_DELTA_X: u32 = 4;
const MOUSE_EVENT_DELTA_Y: u32 = 5;
// Shift, Control, Option, Command and Fn. Caps Lock is a toggle, not a held key.
const HELD_MODIFIERS: u64 = (1 << 17) | (1 << 18) | (1 << 19) | (1 << 20) | (1 << 23);

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGPreflightPostEventAccess() -> bool;
    fn CGRequestPostEventAccess() -> bool;
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    fn CGEventSourceFlagsState(state: i32) -> u64;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
    fn CGEventSourceKeyState(state: i32, key: u16) -> bool;
    fn CGEventCreate(source: *const c_void) -> *mut CFType;
    fn CGEventGetLocation(event: &CFType) -> CGPoint;
    fn CGEventCreateMouseEvent(
        source: *const c_void,
        event_type: u32,
        position: CGPoint,
        button: u32,
    ) -> *mut CFType;
    fn CGEventSetIntegerValueField(event: &CFType, field: u32, value: i64);
    fn CGEventCreateKeyboardEvent(source: *const c_void, key: u16, key_down: bool) -> *mut CFType;
    fn CGEventPost(tap: u32, event: &CFType);
}

pub fn has_access() -> bool {
    // SAFETY: no arguments; only queries the current process's TCC access.
    unsafe { CGPreflightPostEventAccess() }
}

pub fn request_access() -> bool {
    // SAFETY: no arguments; called only after the user selects the option.
    has_access() || unsafe { CGRequestPostEventAccess() }
}

fn idle_seconds() -> f64 {
    // SAFETY: documented state and event constants; no borrowed resources.
    unsafe { CGEventSourceSecondsSinceLastEventType(COMBINED_SESSION_STATE, ANY_INPUT_EVENT) }
}

fn input_is_held() -> bool {
    // SAFETY: valid session state, virtual key code and supported button indices.
    unsafe {
        CGEventSourceFlagsState(COMBINED_SESSION_STATE) & HELD_MODIFIERS != 0
            || CGEventSourceKeyState(COMBINED_SESSION_STATE, F20_KEY_CODE)
            || (0..32).any(|button| CGEventSourceButtonState(COMBINED_SESSION_STATE, button))
    }
}

/// Returns whether the selected simulation method posted input. Real activity,
/// held mouse buttons, modifiers or F20 postpone simulation.
pub fn pulse_if_idle() -> Result<bool, &'static str> {
    if !has_access() {
        return Err(ACCESS_ERROR);
    }
    if !idle_enough(idle_seconds()) || input_is_held() {
        return Ok(false);
    }
    SIMULATION_METHOD.post()?;
    Ok(true)
}

fn idle_enough(seconds: f64) -> bool {
    seconds.is_finite() && seconds >= IDLE_THRESHOLD.as_secs_f64()
}

fn current_mouse_position() -> Result<CGPoint, &'static str> {
    // SAFETY: a null source requests a snapshot of the current event state.
    // Adopt the +1 object exactly once and keep it alive while reading its
    // location in CoreGraphics global coordinates (including other displays).
    unsafe {
        let snapshot = CFRetained::from_raw(
            NonNull::new(CGEventCreate(ptr::null()))
                .ok_or("Could not read the current mouse position")?,
        );
        Ok(CGEventGetLocation(&snapshot))
    }
}

fn post_mouse_move() -> Result<(), &'static str> {
    let event = mouse_move_event(current_mouse_position()?)?;
    // SAFETY: event is a live CGEvent; the caller checked posting access and
    // held input. A move event does not press or release any mouse button.
    unsafe { CGEventPost(HID_EVENT_TAP, &event) };
    Ok(())
}

fn mouse_move_event(position: CGPoint) -> Result<CFRetained<CFType>, &'static str> {
    // SAFETY: a null source requests the default source; the type and field
    // constants are documented CoreGraphics values. The button argument is
    // ignored for mouse-moved events. Adopt the +1 object exactly once and
    // explicitly clear both deltas while retaining the current cursor position.
    unsafe {
        let event = CFRetained::from_raw(
            NonNull::new(CGEventCreateMouseEvent(
                ptr::null(),
                MOUSE_MOVED,
                position,
                LEFT_MOUSE_BUTTON,
            ))
            .ok_or("Could not create a mouse activity event")?,
        );
        CGEventSetIntegerValueField(&event, MOUSE_EVENT_DELTA_X, 0);
        CGEventSetIntegerValueField(&event, MOUSE_EVENT_DELTA_Y, 0);
        Ok(event)
    }
}

fn post_f20_keypress() -> Result<(), &'static str> {
    // Allocate both events before posting either: allocation failure must
    // never leave a key-down in the event stream without its matching key-up.
    let down = f20_event(true)?;
    let up = f20_event(false)?;
    // SAFETY: both objects are live CGEvents; the caller checked posting
    // access and that F20/modifiers are not held. Release immediately, with
    // no fallible operation between the two posts.
    unsafe {
        CGEventPost(HID_EVENT_TAP, &down);
        CGEventPost(HID_EVENT_TAP, &up);
    }
    Ok(())
}

fn f20_event(key_down: bool) -> Result<CFRetained<CFType>, &'static str> {
    // SAFETY: a null source requests the default source; F20 is a valid macOS
    // virtual key code. The +1 CF object is adopted exactly once and released
    // by CFRetained, including if allocation of the matching event fails.
    unsafe {
        Ok(CFRetained::from_raw(
            NonNull::new(CGEventCreateKeyboardEvent(
                ptr::null(),
                F20_KEY_CODE,
                key_down,
            ))
            .ok_or("Could not create an F20 activity event")?,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventGetType(event: &CFType) -> u32;
        fn CGEventGetIntegerValueField(event: &CFType, field: u32) -> i64;
    }

    #[test]
    fn recent_or_invalid_idle_readings_do_not_trigger_input() {
        assert!(!idle_enough(0.0));
        assert!(!idle_enough(59.9));
        assert!(!idle_enough(-1.0));
        assert!(!idle_enough(f64::NAN));
        assert!(!idle_enough(f64::INFINITY));
        assert!(idle_enough(60.0));
        assert!(idle_enough(600.0));
    }

    #[test]
    fn mouse_event_preserves_global_position_with_zero_deltas_and_no_click() {
        // Negative and fractional coordinates cover displays left of/above
        // the primary display without moving the real pointer or posting input.
        for position in [CGPoint::new(0.0, 0.0), CGPoint::new(-1400.5, -300.25)] {
            let event = mouse_move_event(position).unwrap();
            // SAFETY: event is a live CGEvent and both fields are mouse deltas.
            unsafe {
                assert_eq!(CGEventGetType(&event), MOUSE_MOVED);
                assert_eq!(CGEventGetLocation(&event), position);
                assert_eq!(CGEventGetIntegerValueField(&event, MOUSE_EVENT_DELTA_X), 0);
                assert_eq!(CGEventGetIntegerValueField(&event, MOUSE_EVENT_DELTA_Y), 0);
            }
        }
    }

    fn wait_for_idle_desktop() -> f64 {
        assert!(has_access(), "{}", access_instructions());
        // Wait briefly for an idle interval instead of racing ongoing input.
        for _ in 0..100 {
            if idle_seconds() >= 1.0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let before = idle_seconds();
        assert!(
            before >= 1.0,
            "leave the mouse and keyboard idle during this test"
        );
        assert!(!input_is_held());
        before
    }

    fn assert_idle_reset(before: f64) {
        std::thread::sleep(std::time::Duration::from_millis(100));
        let after = idle_seconds();
        eprintln!("Input idle seconds: {before:.3} → {after:.3}");
        assert!(
            after < 0.5,
            "idle timer did not reset: {before:.3} → {after:.3}"
        );
    }

    #[test]
    #[ignore = "posts a mouse move; needs Accessibility access and an idle desktop"]
    fn mouse_move_resets_input_idle_time_without_moving_pointer() {
        let before = wait_for_idle_desktop();
        let position = current_mouse_position().unwrap();
        SimulationMethod::MouseMove.post().unwrap();
        assert_idle_reset(before);
        assert_eq!(current_mouse_position().unwrap(), position);
        assert!(!input_is_held());
    }

    #[test]
    #[ignore = "presses and releases F20; needs Accessibility access and an idle desktop"]
    fn f20_resets_input_idle_time_and_releases_key() {
        let before = wait_for_idle_desktop();
        SimulationMethod::F20.post().unwrap();
        assert_idle_reset(before);
        // SAFETY: valid session state and F20 virtual key code.
        assert!(!unsafe { CGEventSourceKeyState(COMBINED_SESSION_STATE, F20_KEY_CODE) });
    }
}
