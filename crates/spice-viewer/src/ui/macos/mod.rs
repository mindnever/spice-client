//! Native macOS user interface: the password sheet and the connection manager.

mod editor;
mod manager;
mod password;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{NSAlert, NSAlertStyle, NSApplication, NSWindow};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use winit::window::WindowId;

pub use manager::Manager;
pub use password::ask_password;

/// Shows a problem with a USB device as a sheet on a viewer window.
pub fn show_usb_error(window: WindowId, message: &str) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(window) = ns_window(mtm, window.into()) else { return };
    let alert = NSAlert::new(mtm);
    alert.setAlertStyle(NSAlertStyle::Warning);
    alert.setMessageText(&NSString::from_str("USB"));
    alert.setInformativeText(&NSString::from_str(message));
    alert.beginSheetModalForWindow_completionHandler(&window, None);
}

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

/// The `NSWindow` behind a winit window id (winit uses the window's address).
fn ns_window(mtm: MainThreadMarker, id: u64) -> Option<Retained<NSWindow>> {
    NSApplication::sharedApplication(mtm).windows().into_iter().find(|w| Retained::as_ptr(w) as usize as u64 == id)
}
