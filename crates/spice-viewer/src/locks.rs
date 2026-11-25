//! The local keyboard's lock-key state, used to keep the guest in sync.

use spice_session::LockKeys;

/// Current Caps/Num Lock state of this machine, as far as it is known.
#[cfg(target_os = "macos")]
pub fn local() -> LockKeys {
    use objc2_app_kit::{NSEvent, NSEventModifierFlags};
    let flags = NSEvent::modifierFlags_class();
    LockKeys {
        caps_lock: Some(flags.contains(NSEventModifierFlags::CapsLock)),
        // Mac keyboards have no Num Lock; the keypad always types digits.
        num_lock: Some(true),
        scroll_lock: None,
    }
}

/// winit does not expose lock-key state on this platform: leave the guest's
/// lock keys as they are (the keys themselves are still forwarded).
#[cfg(not(target_os = "macos"))]
pub fn local() -> LockKeys {
    LockKeys::default()
}

/// Whether lock-key presses must be translated into state syncs rather than
/// forwarded: macOS reports Caps Lock as "pressed" when it turns on and
/// "released" when it turns off, not as a key tap.
pub const SYNC_CAPS_LOCK_BY_STATE: bool = cfg!(target_os = "macos");
