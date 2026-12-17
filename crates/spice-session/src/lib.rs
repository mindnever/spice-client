//! An asynchronous SPICE client session.
//!
//! [`Session::connect`] links the main channel, then spawns the display,
//! inputs and cursor channels announced by the server. The session reports
//! what the UI needs to know through a [`SessionEvent`] callback and accepts
//! user input through the returned [`SessionHandle`].
//!
//! Rendering is done in software: every display surface is a
//! [`spice_codecs::Pixmap`] behind a mutex ([`SharedSurface`]); the UI reads
//! the primary surface whenever it receives [`SessionEvent::Invalidate`].

mod agent;
mod channel;
mod config;
mod cursor;
mod display;
mod error;
mod events;
mod inputs;
mod link;
mod main_channel;
mod session;
mod tls;
mod transport;
mod usb;

pub use config::{Config, TlsOptions};
pub use error::{Error, Result};
pub use events::{ClipboardContent, CursorShape, EventSink, MouseMode, SessionEvent, SharedSurface, UsbEvent};
pub use inputs::LockKeys;
pub use session::{Session, SessionHandle};
pub use spice_codecs::{PixelFormat, Pixmap};
pub use spice_proto::msg::display::Rect;
pub use spice_proto::msg::inputs::MouseButton;
/// USB devices of this computer.
pub use spice_usbredir as usb_devices;
