//! The bookmark editor form, shown as the accessory view of an `NSAlert` sheet.

use std::path::PathBuf;

use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::{
    NSBezelStyle, NSButton, NSButtonType, NSControlStateValueOff, NSControlStateValueOn, NSSecureTextField,
    NSTextAlignment, NSTextField, NSView,
};
use objc2_foundation::NSString;

use super::rect;
use crate::bookmarks::Bookmark;

const LABEL_W: f64 = 120.0;
const FIELD_W: f64 = 280.0;
const GAP: f64 = 8.0;
const ROW: f64 = 30.0;
const CHOOSE_W: f64 = 90.0;
const WIDTH: f64 = LABEL_W + GAP + FIELD_W;

/// What the user typed in the password row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PasswordEdit {
    /// Empty means "keep the saved one" (if remembering).
    pub password: String,
    pub remember: bool,
}

#[derive(Debug)]
pub struct Form {
    pub view: Retained<NSView>,
    name: Retained<NSTextField>,
    host: Retained<NSTextField>,
    port: Retained<NSTextField>,
    tls_port: Retained<NSTextField>,
    pub ca_file: Retained<NSTextField>,
    /// "Choose…" next to the CA field; the manager wires its action.
    pub choose_ca: Retained<NSButton>,
    host_subject: Retained<NSTextField>,
    verify: Retained<NSButton>,
    resize: Retained<NSButton>,
    hidpi: Retained<NSButton>,
    composite: Retained<NSButton>,
    password: Retained<NSSecureTextField>,
    remember: Retained<NSButton>,
}

fn on_off(on: bool) -> isize {
    if on { NSControlStateValueOn } else { NSControlStateValueOff }
}

fn text(field: &NSTextField) -> String {
    field.stringValue().to_string().trim().to_owned()
}

fn optional(field: &NSTextField) -> Option<String> {
    Some(text(field)).filter(|s| !s.is_empty())
}

fn port(field: &NSTextField, what: &str) -> Result<Option<u16>, String> {
    match optional(field) {
        None => Ok(None),
        Some(s) => match s.parse::<u16>() {
            Ok(p) if p > 0 => Ok(Some(p)),
            _ => Err(format!("The {what} must be a number from 1 to 65535.")),
        },
    }
}

impl Form {
    /// Builds the form filled from `bookmark`. `password` pre-fills the
    /// password field (when re-showing after a validation error);
    /// `has_saved_password` says whether the Keychain already has one.
    pub fn new(
        mtm: MainThreadMarker,
        bookmark: &Bookmark,
        password: &str,
        remember: bool,
        has_saved_password: bool,
    ) -> Self {
        let rows = 12.0;
        let view = NSView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, WIDTH, rows * ROW));
        // Row 0 is the top one.
        let y = |row: f64| (rows - 1.0 - row) * ROW + 3.0;
        let label = |row: f64, title: &str| {
            let l = NSTextField::labelWithString(&NSString::from_str(title), mtm);
            l.setAlignment(NSTextAlignment::Right);
            l.setFrame(rect(0.0, y(row) + 3.0, LABEL_W, 18.0));
            view.addSubview(&l);
        };
        let field = |row: f64, title: &str, value: &str, placeholder: &str, width: f64| {
            label(row, title);
            let f = NSTextField::initWithFrame(mtm.alloc(), rect(LABEL_W + GAP, y(row), width, 24.0));
            f.setStringValue(&NSString::from_str(value));
            f.setPlaceholderString(Some(&NSString::from_str(placeholder)));
            view.addSubview(&f);
            f
        };
        let checkbox = |row: f64, title: &str, on: bool| {
            let b = NSButton::initWithFrame(mtm.alloc(), rect(LABEL_W + GAP, y(row) + 2.0, FIELD_W, 20.0));
            b.setButtonType(NSButtonType::Switch);
            b.setTitle(&NSString::from_str(title));
            b.setState(on_off(on));
            view.addSubview(&b);
            b
        };
        let port_text = |p: Option<u16>| p.map(|p| p.to_string()).unwrap_or_default();

        let name = field(0.0, "Name:", &bookmark.name, "Optional", FIELD_W);
        let host = field(1.0, "Host:", &bookmark.host, "host name or IP address", FIELD_W);
        let port = field(2.0, "Port:", &port_text(bookmark.port), "5900", 90.0);
        let tls_port = field(3.0, "TLS port:", &port_text(bookmark.tls_port), "none", 90.0);
        let ca = bookmark.ca_file.as_ref().map(|p| p.display().to_string()).unwrap_or_default();
        let ca_file = field(4.0, "CA certificate:", &ca, "system roots", FIELD_W - CHOOSE_W - GAP);
        let choose_ca = NSButton::initWithFrame(mtm.alloc(), rect(WIDTH - CHOOSE_W, y(4.0) - 2.0, CHOOSE_W, 28.0));
        choose_ca.setTitle(&NSString::from_str("Choose…"));
        choose_ca.setBezelStyle(NSBezelStyle::Push);
        view.addSubview(&choose_ca);
        let host_subject =
            field(5.0, "Host subject:", bookmark.host_subject.as_deref().unwrap_or(""), "Optional", FIELD_W);
        let verify = checkbox(6.0, "Verify server certificate", !bookmark.insecure);
        let resize = checkbox(7.0, "Resize guest display to window", bookmark.resize_guest);
        let hidpi = checkbox(8.0, "Use full display resolution (HiDPI)", bookmark.hidpi);
        let composite = checkbox(9.0, "Composite drawing (experimental)", bookmark.experimental_composite);

        label(10.0, "Password:");
        let password_field = NSSecureTextField::initWithFrame(mtm.alloc(), rect(LABEL_W + GAP, y(10.0), FIELD_W, 24.0));
        password_field.setStringValue(&NSString::from_str(password));
        let placeholder = if has_saved_password { "Saved in Keychain (unchanged)" } else { "Ask when connecting" };
        password_field.setPlaceholderString(Some(&NSString::from_str(placeholder)));
        view.addSubview(&password_field);
        let remember = checkbox(11.0, "Remember password in Keychain", remember);

        Self {
            view,
            name,
            host,
            port,
            tls_port,
            ca_file,
            choose_ca,
            host_subject,
            verify,
            resize,
            hidpi,
            composite,
            password: password_field,
            remember,
        }
    }

    /// The first field to focus.
    pub fn first_field(&self) -> &NSView {
        if text(&self.host).is_empty() { &self.host } else { &self.name }
    }

    /// Reads the form back into a bookmark with the given id.
    pub fn bookmark(&self, id: u64) -> Result<Bookmark, String> {
        let bookmark = Bookmark {
            id,
            name: text(&self.name),
            host: text(&self.host),
            port: port(&self.port, "port")?,
            tls_port: port(&self.tls_port, "TLS port")?,
            ca_file: optional(&self.ca_file).map(PathBuf::from),
            host_subject: optional(&self.host_subject),
            insecure: self.verify.state() != NSControlStateValueOn,
            resize_guest: self.resize.state() == NSControlStateValueOn,
            hidpi: self.hidpi.state() == NSControlStateValueOn,
            experimental_composite: self.composite.state() == NSControlStateValueOn,
        };
        bookmark.validate().map_err(|e| e.to_string())?;
        if let Some(ca) = &bookmark.ca_file
            && !ca.is_file()
        {
            return Err(format!("The CA certificate {} does not exist.", ca.display()));
        }
        Ok(bookmark)
    }

    /// Reads the form without validating (to re-show it after an error);
    /// unparsable ports are dropped.
    pub fn lenient(&self, id: u64) -> Bookmark {
        Bookmark {
            id,
            name: text(&self.name),
            host: text(&self.host),
            port: port(&self.port, "").ok().flatten(),
            tls_port: port(&self.tls_port, "").ok().flatten(),
            ca_file: optional(&self.ca_file).map(PathBuf::from),
            host_subject: optional(&self.host_subject),
            insecure: self.verify.state() != NSControlStateValueOn,
            resize_guest: self.resize.state() == NSControlStateValueOn,
            hidpi: self.hidpi.state() == NSControlStateValueOn,
            experimental_composite: self.composite.state() == NSControlStateValueOn,
        }
    }

    pub fn password(&self) -> PasswordEdit {
        PasswordEdit {
            password: self.password.stringValue().to_string(),
            remember: self.remember.state() == NSControlStateValueOn,
        }
    }
}
