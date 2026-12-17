//! Minimal software-drawn UI used before the guest display is available.

mod canvas;
#[cfg(target_os = "macos")]
mod macos;
mod prompt;

pub use canvas::{Canvas, Text};
#[cfg(target_os = "macos")]
pub use macos::{Manager, ask_password, show_usb_error};
pub use prompt::{Prompt, PromptAction};

/// Without a native dialog the log has to do.
#[cfg(not(target_os = "macos"))]
pub fn show_usb_error(_window: winit::window::WindowId, _message: &str) {}

/// The user's answer to a password request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswordReply {
    pub password: String,
    pub remember: bool,
}

pub const BACKGROUND: u32 = 0x1e1f22;
const PANEL: u32 = 0x2b2d31;
const BORDER: u32 = 0x45474e;
const TEXT: u32 = 0xe8e8ea;
const MUTED: u32 = 0x9aa0a6;
const ACCENT: u32 = 0x3b82f6;
const ERROR: u32 = 0xf28b82;

/// Draws a centred status line (e.g. "Connecting…") on the background.
pub fn draw_status(canvas: &mut Canvas<'_>, text: &mut Text, scale: f32, message: &str) {
    canvas.fill(BACKGROUND);
    let size = 15.0 * scale;
    let width = text.width(message, size);
    let x = (canvas.width() as f32 - width) / 2.0;
    let y = canvas.height() as f32 / 2.0;
    text.draw(canvas, x, y, message, size, MUTED);
}
