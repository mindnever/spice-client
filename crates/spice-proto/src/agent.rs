//! The `VDAgent` protocol, spoken with the guest agent through the main
//! channel's `AGENT_DATA` messages.
//!
//! Each agent message is a 20-byte [`VDAgentMessage`] header followed by its
//! payload. The serialised stream is cut into chunks of at most
//! [`MAX_DATA_SIZE`] bytes, one chunk per `AGENT_DATA` message; use
//! [`chunks`] to split outgoing messages and [`Reassembler`] to rebuild
//! incoming ones.

use crate::caps::Caps;
use crate::{ProtoError, Reader, Result, Writer};

pub const PROTOCOL: u32 = 1;
pub const MAX_DATA_SIZE: usize = 2048;
pub const HEADER_SIZE: usize = 20;
/// Refuse agent messages larger than this (protects against hostile peers).
pub const MAX_MESSAGE_SIZE: usize = 64 * 1024 * 1024;

/// `VD_AGENT_*` message types.
pub mod msg_type {
    pub const MOUSE_STATE: u32 = 1;
    pub const MONITORS_CONFIG: u32 = 2;
    pub const REPLY: u32 = 3;
    pub const CLIPBOARD: u32 = 4;
    pub const DISPLAY_CONFIG: u32 = 5;
    pub const ANNOUNCE_CAPABILITIES: u32 = 6;
    pub const CLIPBOARD_GRAB: u32 = 7;
    pub const CLIPBOARD_REQUEST: u32 = 8;
    pub const CLIPBOARD_RELEASE: u32 = 9;
    pub const CLIENT_DISCONNECTED: u32 = 13;
    pub const MAX_CLIPBOARD: u32 = 14;
}

/// `VD_AGENT_CAP_*` bits.
pub mod cap {
    pub const MOUSE_STATE: u32 = 0;
    pub const MONITORS_CONFIG: u32 = 1;
    pub const REPLY: u32 = 2;
    pub const CLIPBOARD: u32 = 3;
    pub const DISPLAY_CONFIG: u32 = 4;
    pub const CLIPBOARD_BY_DEMAND: u32 = 5;
    pub const CLIPBOARD_SELECTION: u32 = 6;
    pub const SPARSE_MONITORS_CONFIG: u32 = 7;
    pub const GUEST_LINEEND_LF: u32 = 8;
    pub const GUEST_LINEEND_CRLF: u32 = 9;
    pub const MAX_CLIPBOARD: u32 = 10;
    pub const MONITORS_CONFIG_POSITION: u32 = 12;
}

/// `VD_AGENT_CLIPBOARD_*` data types.
pub mod clipboard_type {
    pub const NONE: u32 = 0;
    pub const UTF8_TEXT: u32 = 1;
    pub const IMAGE_PNG: u32 = 2;
    pub const IMAGE_BMP: u32 = 3;
}

/// `VD_AGENT_CLIPBOARD_SELECTION_*`.
pub mod selection {
    pub const CLIPBOARD: u8 = 0;
    pub const PRIMARY: u8 = 1;
}

/// One monitor in a `MONITORS_CONFIG` request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MonConfig {
    pub width: u32,
    pub height: u32,
    pub depth: u32,
    pub x: i32,
    pub y: i32,
}

/// Whether the clipboard messages carry the 4-byte selection prefix
/// (both sides announced `CLIPBOARD_SELECTION`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Encoding {
    pub selection: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentMessage {
    AnnounceCapabilities { request: bool, caps: Caps },
    MonitorsConfig { flags: u32, monitors: Vec<MonConfig> },
    Reply { msg_type: u32, error: u32 },
    ClipboardGrab { selection: u8, types: Vec<u32> },
    ClipboardRequest { selection: u8, data_type: u32 },
    Clipboard { selection: u8, data_type: u32, data: Vec<u8> },
    ClipboardRelease { selection: u8 },
    MaxClipboard(i32),
    Other(u32),
}

impl AgentMessage {
    pub fn msg_type(&self) -> u32 {
        use msg_type as t;
        match self {
            Self::AnnounceCapabilities { .. } => t::ANNOUNCE_CAPABILITIES,
            Self::MonitorsConfig { .. } => t::MONITORS_CONFIG,
            Self::Reply { .. } => t::REPLY,
            Self::ClipboardGrab { .. } => t::CLIPBOARD_GRAB,
            Self::ClipboardRequest { .. } => t::CLIPBOARD_REQUEST,
            Self::Clipboard { .. } => t::CLIPBOARD,
            Self::ClipboardRelease { .. } => t::CLIPBOARD_RELEASE,
            Self::MaxClipboard(_) => t::MAX_CLIPBOARD,
            Self::Other(ty) => *ty,
        }
    }

    /// Serialises header + payload.
    pub fn encode(&self, enc: Encoding) -> Vec<u8> {
        let mut body = Writer::new();
        let sel = |w: &mut Writer, s: u8| {
            if enc.selection {
                w.u8(s).bytes(&[0; 3]);
            }
        };
        match self {
            Self::AnnounceCapabilities { request, caps } => {
                body.u32(u32::from(*request));
                for &c in caps.words() {
                    body.u32(c);
                }
            }
            Self::MonitorsConfig { flags, monitors } => {
                body.u32(monitors.len() as u32).u32(*flags);
                for m in monitors {
                    body.u32(m.height).u32(m.width).u32(m.depth).i32(m.x).i32(m.y);
                }
            }
            Self::Reply { msg_type, error } => {
                body.u32(*msg_type).u32(*error);
            }
            Self::ClipboardGrab { selection, types } => {
                sel(&mut body, *selection);
                for &t in types {
                    body.u32(t);
                }
            }
            Self::ClipboardRequest { selection, data_type } => {
                sel(&mut body, *selection);
                body.u32(*data_type);
            }
            Self::Clipboard { selection, data_type, data } => {
                sel(&mut body, *selection);
                body.u32(*data_type).bytes(data);
            }
            Self::ClipboardRelease { selection } => sel(&mut body, *selection),
            Self::MaxClipboard(max) => {
                body.i32(*max);
            }
            Self::Other(_) => {}
        }
        let body = body.into_inner();
        let mut w = Writer::with_capacity(HEADER_SIZE + body.len());
        w.u32(PROTOCOL).u32(self.msg_type()).u64(0).u32(body.len() as u32).bytes(&body);
        w.into_inner()
    }

    /// Decodes a payload of the given agent message type.
    pub fn decode(ty: u32, body: &[u8], enc: Encoding) -> Result<Self> {
        let mut r = Reader::new(body);
        let sel = |r: &mut Reader<'_>| -> Result<u8> {
            if enc.selection {
                let s = r.u8()?;
                r.bytes(3)?;
                Ok(s)
            } else {
                Ok(selection::CLIPBOARD)
            }
        };
        let rest_u32 = |r: &mut Reader<'_>| -> Result<Vec<u32>> {
            let n = r.remaining() / 4;
            r.array(n, 4, Reader::u32)
        };
        use msg_type as t;
        Ok(match ty {
            t::ANNOUNCE_CAPABILITIES => {
                let request = r.u32()? != 0;
                Self::AnnounceCapabilities { request, caps: Caps::from_words(rest_u32(&mut r)?) }
            }
            t::REPLY => Self::Reply { msg_type: r.u32()?, error: r.u32()? },
            t::CLIPBOARD_GRAB => {
                let selection = sel(&mut r)?;
                Self::ClipboardGrab { selection, types: rest_u32(&mut r)? }
            }
            t::CLIPBOARD_REQUEST => {
                let selection = sel(&mut r)?;
                Self::ClipboardRequest { selection, data_type: r.u32()? }
            }
            t::CLIPBOARD => {
                let selection = sel(&mut r)?;
                let data_type = r.u32()?;
                Self::Clipboard { selection, data_type, data: r.rest().to_vec() }
            }
            t::CLIPBOARD_RELEASE => Self::ClipboardRelease { selection: sel(&mut r)? },
            t::MAX_CLIPBOARD => Self::MaxClipboard(r.i32()?),
            t::MONITORS_CONFIG => {
                let n = r.u32()? as usize;
                let flags = r.u32()?;
                let monitors = r.array(n, 20, |r| {
                    let (height, width, depth) = (r.u32()?, r.u32()?, r.u32()?);
                    Ok(MonConfig { width, height, depth, x: r.i32()?, y: r.i32()? })
                })?;
                Self::MonitorsConfig { flags, monitors }
            }
            other => Self::Other(other),
        })
    }
}

/// Splits a serialised agent message into `AGENT_DATA`-sized chunks.
pub fn chunks(message: &[u8]) -> impl Iterator<Item = &[u8]> {
    message.chunks(MAX_DATA_SIZE)
}

/// Rebuilds agent messages from a stream of `AGENT_DATA` chunks.
#[derive(Debug, Default)]
pub struct Reassembler {
    buf: Vec<u8>,
}

impl Reassembler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Appends a chunk and returns every complete `(type, payload)` pair.
    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<(u32, Vec<u8>)>> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(header) = self.buf.get(..HEADER_SIZE) {
            let mut r = Reader::new(header);
            let protocol = r.u32()?;
            let ty = r.u32()?;
            let _opaque = r.u64()?;
            let size = r.u32()? as usize;
            if protocol != PROTOCOL {
                self.buf.clear();
                return Err(ProtoError::Invalid("agent protocol version"));
            }
            if size > MAX_MESSAGE_SIZE {
                self.buf.clear();
                return Err(ProtoError::Invalid("agent message too large"));
            }
            if self.buf.len() < HEADER_SIZE + size {
                break;
            }
            let payload = self.buf[HEADER_SIZE..HEADER_SIZE + size].to_vec();
            self.buf.drain(..HEADER_SIZE + size);
            out.push((ty, payload));
        }
        Ok(out)
    }

    pub fn reset(&mut self) {
        self.buf.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_roundtrip_through_chunks() {
        let enc = Encoding { selection: true };
        let msg =
            AgentMessage::Clipboard { selection: 0, data_type: clipboard_type::UTF8_TEXT, data: vec![b'x'; 5000] };
        let bytes = msg.encode(enc);
        let parts: Vec<_> = chunks(&bytes).collect();
        assert_eq!(parts.len(), 3);

        let mut re = Reassembler::new();
        let mut got = Vec::new();
        for p in parts {
            got.extend(re.push(p).unwrap());
        }
        assert_eq!(got.len(), 1);
        let (ty, payload) = &got[0];
        assert_eq!(AgentMessage::decode(*ty, payload, enc).unwrap(), msg);
    }

    #[test]
    fn monitors_config_layout_is_height_first() {
        let msg = AgentMessage::MonitorsConfig {
            flags: 0,
            monitors: vec![MonConfig { width: 1920, height: 1080, depth: 32, x: 0, y: 0 }],
        };
        let bytes = msg.encode(Encoding::default());
        assert_eq!(&bytes[HEADER_SIZE + 8..HEADER_SIZE + 12], &1080u32.to_le_bytes());
        assert_eq!(
            AgentMessage::decode(msg_type::MONITORS_CONFIG, &bytes[HEADER_SIZE..], Encoding::default()).unwrap(),
            msg
        );
    }

    #[test]
    fn two_messages_in_one_chunk() {
        let enc = Encoding::default();
        let mut bytes = AgentMessage::ClipboardRelease { selection: 0 }.encode(enc);
        bytes.extend(AgentMessage::MaxClipboard(-1).encode(enc));
        let got = Reassembler::new().push(&bytes).unwrap();
        assert_eq!(got.len(), 2);
        assert_eq!(got[1].0, msg_type::MAX_CLIPBOARD);
    }
}
