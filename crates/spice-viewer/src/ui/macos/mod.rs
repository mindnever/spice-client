//! Native macOS user interface: the password sheet and the connection manager.

mod editor;
mod manager;
mod password;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSApplication, NSWindow};
use objc2_foundation::{NSPoint, NSRect, NSSize};

pub use manager::Manager;
pub use password::ask_password;

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

/// The `NSWindow` behind a winit window id (winit uses the window's address).
fn ns_window(mtm: MainThreadMarker, id: u64) -> Option<Retained<NSWindow>> {
    NSApplication::sharedApplication(mtm).windows().into_iter().find(|w| Retained::as_ptr(w) as usize as u64 == id)
}
