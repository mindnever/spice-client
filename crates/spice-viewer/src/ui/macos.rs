//! Native macOS password dialog: an `NSAlert` sheet on the viewer window with
//! a secure text field and a "Remember password" checkbox.

use std::cell::Cell;

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSApplication, NSButton, NSButtonType, NSControlStateValueOff,
    NSControlStateValueOn, NSModalResponse, NSResponder, NSSecureTextField, NSView,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};

use super::PasswordReply;

const WIDTH: f64 = 280.0;

fn rect(x: f64, y: f64, w: f64, h: f64) -> NSRect {
    NSRect::new(NSPoint::new(x, y), NSSize::new(w, h))
}

/// Shows the dialog and returns immediately; `done` is called on the main
/// thread with the user's answer (`None` if cancelled).
pub fn ask_password(
    server: &str,
    error: Option<&str>,
    remember: bool,
    done: impl FnOnce(Option<PasswordReply>) + 'static,
) {
    let Some(mtm) = MainThreadMarker::new() else {
        tracing::error!("password dialog requested off the main thread");
        done(None);
        return;
    };

    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("Password required"));
    let mut info = format!("Enter the password for the SPICE server {server}.");
    if let Some(error) = error {
        info = format!("{error}\n\n{info}");
    }
    alert.setInformativeText(&NSString::from_str(&info));
    // The first button is the default (Return); "Cancel" also answers Escape.
    alert.addButtonWithTitle(&NSString::from_str("Connect"));
    alert.addButtonWithTitle(&NSString::from_str("Cancel"));

    let field = NSSecureTextField::initWithFrame(mtm.alloc(), rect(0.0, 30.0, WIDTH, 24.0));
    field.setPlaceholderString(Some(&NSString::from_str("Password")));
    let checkbox = NSButton::initWithFrame(mtm.alloc(), rect(0.0, 0.0, WIDTH, 20.0));
    checkbox.setButtonType(NSButtonType::Switch);
    checkbox.setTitle(&NSString::from_str("Remember password in Keychain"));
    checkbox.setState(if remember { NSControlStateValueOn } else { NSControlStateValueOff });
    let accessory = NSView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, WIDTH, 56.0));
    accessory.addSubview(&field);
    accessory.addSubview(&checkbox);
    alert.setAccessoryView(Some(&accessory));
    alert.layout();
    alert.window().setInitialFirstResponder(Some(&field));

    let focus: Retained<NSSecureTextField> = field.clone();
    let done = Cell::new(Some(done));
    let finish = move |response: NSModalResponse| {
        let reply = (response == NSAlertFirstButtonReturn).then(|| PasswordReply {
            password: field.stringValue().to_string(),
            remember: checkbox.state() == NSControlStateValueOn,
        });
        if let Some(done) = done.take() {
            done(reply);
        }
    };

    let app = NSApplication::sharedApplication(mtm);
    #[allow(deprecated)] // `activate()` needs macOS 14; this works everywhere.
    app.activateIgnoringOtherApps(true);
    match app.keyWindow().or_else(|| app.mainWindow()) {
        Some(window) => {
            let handler = RcBlock::new(finish);
            alert.beginSheetModalForWindow_completionHandler(&window, Some(&handler));
            let responder: &NSResponder = focus.as_ref();
            alert.window().makeFirstResponder(Some(responder));
        }
        None => {
            let response = alert.runModal();
            finish(response);
        }
    }
}
