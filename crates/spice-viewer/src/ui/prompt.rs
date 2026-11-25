//! The password dialog: masked text field, "Remember password" checkbox,
//! Connect / Cancel buttons and an error line.

use winit::keyboard::{Key, NamedKey};

use super::canvas::{Canvas, Rect, Text};
use super::{ACCENT, BACKGROUND, BORDER, ERROR, MUTED, PANEL, TEXT};

/// Dialog size in logical pixels.
const WIDTH: f32 = 380.0;
const HEIGHT: f32 = 236.0;
const MAX_PASSWORD_LEN: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptAction {
    None,
    /// Connect with the entered password.
    Submit,
    Cancel,
}

/// Clickable regions from the last draw, in physical pixels.
#[derive(Debug, Default, Clone, Copy)]
struct Layout {
    checkbox: Rect,
    connect: Rect,
    cancel: Rect,
}

#[derive(Debug)]
pub struct Prompt {
    /// Server shown in the dialog (`host:port`).
    pub server: String,
    pub password: String,
    pub remember: bool,
    /// Shown in red under the field (e.g. "Wrong password").
    pub error: Option<String>,
    /// A connection attempt is in progress; input is ignored.
    pub busy: bool,
    layout: Layout,
}

impl Prompt {
    #[cfg_attr(target_os = "macos", allow(dead_code))] // macOS uses the native dialog
    pub fn new(server: String, remember: bool, error: Option<String>) -> Self {
        Self { server, password: String::new(), remember, error, busy: false, layout: Layout::default() }
    }

    /// Handles a key press. `text` is the character(s) the key produced.
    pub fn key(&mut self, key: &Key, text: Option<&str>) -> PromptAction {
        if self.busy {
            return PromptAction::None;
        }
        match key {
            Key::Named(NamedKey::Enter) => return self.submit(),
            Key::Named(NamedKey::Escape) => return PromptAction::Cancel,
            Key::Named(NamedKey::Backspace) => {
                self.password.pop();
            }
            _ => {
                if let Some(text) = text {
                    self.insert(text);
                }
            }
        }
        PromptAction::None
    }

    /// Inserts typed or pasted text (control characters are dropped).
    pub fn insert(&mut self, text: &str) {
        for c in text.chars().filter(|c| !c.is_control()) {
            if self.password.len() + c.len_utf8() <= MAX_PASSWORD_LEN {
                self.password.push(c);
            }
        }
        self.error = None;
    }

    /// Handles a click at physical position `(x, y)`.
    pub fn click(&mut self, x: f32, y: f32) -> PromptAction {
        if self.busy {
            return PromptAction::None;
        }
        if self.layout.checkbox.contains(x, y) {
            self.remember = !self.remember;
        } else if self.layout.connect.contains(x, y) {
            return self.submit();
        } else if self.layout.cancel.contains(x, y) {
            return PromptAction::Cancel;
        }
        PromptAction::None
    }

    fn submit(&mut self) -> PromptAction {
        self.busy = true;
        self.error = None;
        PromptAction::Submit
    }

    /// Draws the dialog centred on the canvas. `scale` is the window's DPI scale.
    pub fn draw(&mut self, canvas: &mut Canvas<'_>, text: &mut Text, scale: f32) {
        let s = |v: f32| v * scale;
        canvas.fill(BACKGROUND);
        let (cw, ch) = (canvas.width() as f32, canvas.height() as f32);
        let (w, h) = (s(WIDTH).min(cw), s(HEIGHT).min(ch));
        let (ox, oy) = (((cw - w) / 2.0).floor(), ((ch - h) / 2.0).floor());
        let at = |x: f32, y: f32| (ox + s(x), oy + s(y));

        canvas.frame(Rect::new(ox, oy, w, h), s(1.0), PANEL, BORDER);

        let (x, y) = at(24.0, 42.0);
        text.draw(canvas, x, y, "Password required", s(19.0), TEXT);
        let (x, y) = at(24.0, 64.0);
        text.draw(canvas, x, y, &self.server, s(13.0), MUTED);

        // Password field with masked content and a caret.
        let (fx, fy) = at(24.0, 80.0);
        let field = Rect::new(fx, fy, s(WIDTH - 48.0), s(36.0));
        let border = if self.busy { BORDER } else { ACCENT };
        canvas.frame(field, s(1.0), BACKGROUND, border);
        let bullet = if text.has_glyph('•') { '•' } else { '*' };
        let masked: String = std::iter::repeat_n(bullet, self.password.chars().count()).collect();
        let baseline = fy + s(24.0);
        let end = text.draw(canvas, fx + s(10.0), baseline, &masked, s(16.0), TEXT);
        if !self.busy {
            canvas.fill_rect(Rect::new(end + s(1.0), fy + s(9.0), s(1.5), s(18.0)), TEXT);
        }

        // Status / error line.
        let (x, y) = at(24.0, 138.0);
        if self.busy {
            text.draw(canvas, x, y, "Connecting…", s(13.0), MUTED);
        } else if let Some(error) = &self.error {
            text.draw(canvas, x, y, error, s(13.0), ERROR);
        }

        // "Remember password" checkbox.
        let (bx, by) = at(24.0, 152.0);
        let box_rect = Rect::new(bx, by, s(16.0), s(16.0));
        if self.remember {
            canvas.fill_rect(box_rect, ACCENT);
            let p = |dx: f32, dy: f32| (bx + s(dx), by + s(dy));
            canvas.line(p(3.5, 8.5), p(6.5, 11.5), s(2.0), TEXT);
            canvas.line(p(6.5, 11.5), p(12.5, 4.5), s(2.0), TEXT);
        } else {
            canvas.frame(box_rect, s(1.5), BACKGROUND, MUTED);
        }
        let label_end = text.draw(canvas, bx + s(26.0), by + s(13.0), "Remember password", s(14.0), TEXT);
        // The label is clickable too.
        self.layout.checkbox = Rect::new(bx, by - s(4.0), label_end - bx, s(24.0));

        // Buttons, right-aligned.
        let (bw, bh) = (s(96.0), s(32.0));
        let by = oy + s(HEIGHT - 52.0);
        let connect = Rect::new(ox + w - s(24.0) - bw, by, bw, bh);
        let cancel = Rect::new(connect.x - s(10.0) - bw, by, bw, bh);
        let connect_color = if self.busy { BORDER } else { ACCENT };
        canvas.fill_rect(connect, connect_color);
        canvas.fill_rect(cancel, BORDER);
        for (rect, label) in [(connect, "Connect"), (cancel, "Cancel")] {
            let tw = text.width(label, s(14.0));
            text.draw(canvas, rect.x + (rect.w - tw) / 2.0, rect.y + s(21.0), label, s(14.0), TEXT);
        }
        self.layout.connect = connect;
        self.layout.cancel = cancel;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drawn(prompt: &mut Prompt) {
        let mut buf = vec![0; 800 * 600];
        prompt.draw(&mut Canvas::new(&mut buf, 800, 600), &mut Text::new(), 1.0);
    }

    #[test]
    fn typing_and_submit() {
        let mut p = Prompt::new("host:5900".into(), false, Some("Wrong password".into()));
        p.key(&Key::Character("a".into()), Some("a"));
        p.insert("bc\n");
        assert_eq!(p.password, "abc");
        assert_eq!(p.error, None, "typing clears the error");
        p.key(&Key::Named(NamedKey::Backspace), None);
        assert_eq!(p.password, "ab");
        assert_eq!(p.key(&Key::Named(NamedKey::Enter), Some("\r")), PromptAction::Submit);
        assert!(p.busy);
        // input is ignored while connecting
        p.insert("x");
        assert_eq!(p.key(&Key::Named(NamedKey::Escape), None), PromptAction::None);
    }

    #[test]
    fn clicks_hit_widgets() {
        let mut p = Prompt::new("host:5900".into(), false, None);
        drawn(&mut p);
        let cb = p.layout.checkbox;
        assert_eq!(p.click(cb.x + 2.0, cb.y + cb.h / 2.0), PromptAction::None);
        assert!(p.remember);
        let cancel = p.layout.cancel;
        assert_eq!(p.click(cancel.x + 5.0, cancel.y + 5.0), PromptAction::Cancel);
        let connect = p.layout.connect;
        assert_eq!(p.click(connect.x + 5.0, connect.y + 5.0), PromptAction::Submit);
        assert_eq!(p.click(1.0, 1.0), PromptAction::None);
    }

    #[test]
    fn password_length_is_limited() {
        let mut p = Prompt::new(String::new(), false, None);
        p.insert(&"x".repeat(100));
        assert_eq!(p.password.len(), MAX_PASSWORD_LEN);
    }

    /// Renders the dialog to `$SPICE_UI_SNAPSHOT` (PPM) for visual inspection.
    #[test]
    fn snapshot() {
        let Some(path) = std::env::var_os("SPICE_UI_SNAPSHOT") else { return };
        let (w, h) = (900u32, 600u32);
        let mut buf = vec![0; (w * h) as usize];
        let mut p = Prompt::new("10.0.4.125:5906".into(), true, None);
        p.insert("secret");
        p.error = Some("Wrong password, try again".into());
        p.draw(&mut Canvas::new(&mut buf, w, h), &mut Text::new(), 2.0);
        let mut out = format!("P6\n{w} {h}\n255\n").into_bytes();
        for px in buf {
            out.extend_from_slice(&[(px >> 16) as u8, (px >> 8) as u8, px as u8]);
        }
        std::fs::write(path, out).unwrap();
    }
}
