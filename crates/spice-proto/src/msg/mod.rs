//! Per-channel message definitions.
//!
//! Each channel module exposes a `ServerMsg` enum decoded from
//! `(msg_type, body)` and one or more client message types implementing
//! [`ClientMessage`](crate::ClientMessage). Message types below 101 are common
//! to every channel and live in [`common`].

pub mod common;
pub mod cursor;
pub mod display;
pub mod inputs;
pub mod main;
pub mod spicevmc;

/// First message type number specific to a channel.
pub const FIRST_CHANNEL_MSG: u16 = 101;
