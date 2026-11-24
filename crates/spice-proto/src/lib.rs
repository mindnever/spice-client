//! Wire format of the SPICE remote-display protocol (version 2.2).
//!
//! This crate performs no I/O. It turns bytes into typed messages and back:
//!
//! * [`link`] — the per-channel handshake (`SpiceLinkMess` / `SpiceLinkReply`).
//! * [`MiniHeader`] — the 6-byte data header used once `MINI_HEADER` is negotiated.
//! * [`msg`] — per-channel server and client messages.
//! * [`agent`] — the `VDAgent` protocol tunnelled through the main channel.
//!
//! Server messages borrow from the received buffer (`ServerMsg<'a>`), so large
//! payloads such as compressed images are never copied.

pub mod agent;
pub mod caps;
pub mod consts;
pub mod link;
pub mod msg;
mod wire;

pub use consts::ChannelType;
pub use wire::{Reader, Writer};

use thiserror::Error;

/// Errors produced while decoding protocol data.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProtoError {
    #[error("message truncated")]
    Truncated,
    #[error("pointer offset {0} outside message")]
    BadPointer(u32),
    #[error("invalid {0}")]
    Invalid(&'static str),
}

pub type Result<T, E = ProtoError> = std::result::Result<T, E>;

/// The data header used after `SPICE_COMMON_CAP_MINI_HEADER` was negotiated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MiniHeader {
    pub msg_type: u16,
    pub size: u32,
}

impl MiniHeader {
    pub const SIZE: usize = 6;

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Self {
        Self {
            msg_type: u16::from_le_bytes([bytes[0], bytes[1]]),
            size: u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]),
        }
    }

    pub fn encode(&self) -> [u8; Self::SIZE] {
        let mut out = [0u8; Self::SIZE];
        out[..2].copy_from_slice(&self.msg_type.to_le_bytes());
        out[2..].copy_from_slice(&self.size.to_le_bytes());
        out
    }
}

/// A message the client can send on some channel.
pub trait ClientMessage {
    /// The message type number on the wire.
    fn msg_type(&self) -> u16;
    /// Writes the message body (without header).
    fn encode_body(&self, w: &mut Writer);

    /// Serialises header + body, ready to be written to the socket.
    fn to_bytes(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(32);
        w.bytes(&[0; MiniHeader::SIZE]);
        self.encode_body(&mut w);
        let mut buf = w.into_inner();
        let size = u32::try_from(buf.len() - MiniHeader::SIZE).expect("message larger than 4 GiB");
        buf[..MiniHeader::SIZE].copy_from_slice(&MiniHeader { msg_type: self.msg_type(), size }.encode());
        buf
    }
}
