//! Inputs channel messages.

use crate::{ClientMessage, Reader, Result, Writer};

/// `keyboard_modifier_flags`.
pub mod modifiers {
    pub const SCROLL_LOCK: u16 = 1 << 0;
    pub const NUM_LOCK: u16 = 1 << 1;
    pub const CAPS_LOCK: u16 = 1 << 2;
}

/// Mouse buttons (`mouse_button`) and their state-mask bits (`mouse_button_mask`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MouseButton {
    Left = 1,
    Middle = 2,
    Right = 3,
    Up = 4,
    Down = 5,
    Side = 6,
    Extra = 7,
}

impl MouseButton {
    /// Bit in the `buttons_state` mask.
    pub fn mask(self) -> u16 {
        1 << (self as u8 - 1)
    }
}

/// Encodes a PC/XT set-1 scancode for `KEY_DOWN`/`KEY_UP`.
///
/// `scancode` uses the convention `0x100 | code` for `0xE0`-prefixed keys.
pub fn key_code(scancode: u16, release: bool) -> u32 {
    let mut sc = u32::from(scancode) & 0x37f;
    if release {
        sc |= 0x80;
    }
    if sc < 0x100 { sc } else { ((sc - 0x100) << 8) | 0xe0 }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerMsg {
    Init { modifiers: u16 },
    KeyModifiers { modifiers: u16 },
    MouseMotionAck,
    Other(u16),
}

impl ServerMsg {
    pub fn decode(ty: u16, body: &[u8]) -> Result<Self> {
        let mut r = Reader::new(body);
        Ok(match ty {
            101 => Self::Init { modifiers: r.u16()? },
            102 => Self::KeyModifiers { modifiers: r.u16()? },
            111 => Self::MouseMotionAck,
            other => Self::Other(other),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMsg {
    KeyDown(u32),
    KeyUp(u32),
    KeyModifiers(u16),
    MouseMotion { dx: i32, dy: i32, buttons: u16 },
    MousePosition { x: u32, y: u32, buttons: u16, display_id: u8 },
    MousePress { button: MouseButton, buttons: u16 },
    MouseRelease { button: MouseButton, buttons: u16 },
}

impl ClientMessage for ClientMsg {
    fn msg_type(&self) -> u16 {
        match self {
            Self::KeyDown(_) => 101,
            Self::KeyUp(_) => 102,
            Self::KeyModifiers(_) => 103,
            Self::MouseMotion { .. } => 111,
            Self::MousePosition { .. } => 112,
            Self::MousePress { .. } => 113,
            Self::MouseRelease { .. } => 114,
        }
    }

    fn encode_body(&self, w: &mut Writer) {
        match *self {
            Self::KeyDown(code) | Self::KeyUp(code) => {
                w.u32(code);
            }
            Self::KeyModifiers(m) => {
                w.u16(m);
            }
            Self::MouseMotion { dx, dy, buttons } => {
                w.i32(dx).i32(dy).u16(buttons);
            }
            Self::MousePosition { x, y, buttons, display_id } => {
                w.u32(x).u32(y).u16(buttons).u8(display_id);
            }
            Self::MousePress { button, buttons } | Self::MouseRelease { button, buttons } => {
                w.u8(button as u8).u16(buttons);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scancodes() {
        assert_eq!(key_code(0x1e, false), 0x1e); // 'A' make
        assert_eq!(key_code(0x1e, true), 0x9e); // 'A' break
        assert_eq!(key_code(0x148, false), 0x48e0); // Up arrow (E0 48)
        assert_eq!(key_code(0x148, true), 0xc8e0); // Up arrow break (E0 C8)
    }

    #[test]
    fn position_layout() {
        let bytes = ClientMsg::MousePosition { x: 1, y: 2, buttons: 4, display_id: 0 }.to_bytes();
        assert_eq!(&bytes[6..], &[1, 0, 0, 0, 2, 0, 0, 0, 4, 0, 0]);
        assert_eq!(MouseButton::Right.mask(), 4);
    }
}
