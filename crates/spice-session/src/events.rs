//! Types exchanged between the session and the user interface.

use std::sync::{Arc, Mutex};

use spice_codecs::Pixmap;
use spice_proto::msg::display::Rect;

/// A display surface shared between the display channel (writer) and the UI (reader).
pub type SharedSurface = Arc<Mutex<Pixmap>>;

/// Callback through which the session reports events. It is invoked from
/// session threads and must not block for long.
pub type EventSink = Arc<dyn Fn(SessionEvent) + Send + Sync>;

/// How pointer input must be sent to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseMode {
    /// Absolute positions; the guest draws no cursor of its own.
    Client,
    /// Relative motion; the UI should grab the pointer.
    Server,
}

/// A decoded cursor image (straight-alpha RGBA).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    pub width: u16,
    pub height: u16,
    pub hot_x: u16,
    pub hot_y: u16,
    pub rgba: Vec<u8>,
}

/// Notifications from the session to the UI.
#[derive(Debug, Clone)]
pub enum SessionEvent {
    /// The main channel is linked and the session is initialised.
    Connected {
        name: Option<String>,
    },
    /// A (new) primary surface for display channel `display`.
    PrimarySurface {
        display: u8,
        surface: SharedSurface,
    },
    /// The primary surface was destroyed (e.g. before a resolution change).
    PrimaryDestroyed {
        display: u8,
    },
    /// The part of the primary surface that is actually shown on the guest's
    /// monitor (from the server's monitor configuration). Surfaces are often
    /// larger than the monitor; pixels outside this rectangle are not part of
    /// the desktop. Until this arrives the whole surface is the display area.
    DisplayArea {
        display: u8,
        rect: Rect,
    },
    /// Part of the primary surface changed and should be repainted.
    Invalidate {
        display: u8,
        rect: Rect,
    },
    MouseMode(MouseMode),
    /// New cursor shape; `None` hides the cursor.
    Cursor(Option<Arc<CursorShape>>),
    /// Guest-side pointer position (meaningful in server mouse mode).
    CursorPosition {
        x: i32,
        y: i32,
    },
    /// The guest agent (vdagent) connected or disconnected.
    AgentConnected(bool),
    /// The guest copied text to its clipboard.
    ClipboardText(String),
    /// The session ended; `None` for a clean disconnect.
    Disconnected(Option<String>),
}
