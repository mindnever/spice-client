//! Messages of channels that tunnel a byte stream to a character device of the
//! virtual machine (`usbredir`, `port`, `webdav`).

use crate::{ClientMessage, Writer};

/// Channel-specific server messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerMsg<'a> {
    Data(&'a [u8]),
    /// Includes compressed data, which is only sent to clients that announce support.
    Other(u16),
}

impl<'a> ServerMsg<'a> {
    pub fn decode(msg_type: u16, body: &'a [u8]) -> Self {
        match msg_type {
            101 => Self::Data(body),
            other => Self::Other(other),
        }
    }
}

/// Bytes for the character device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Data<'a>(pub &'a [u8]);

impl ClientMessage for Data<'_> {
    fn msg_type(&self) -> u16 {
        101
    }

    fn encode_body(&self, w: &mut Writer) {
        w.bytes(self.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn data_messages() {
        assert_eq!(ServerMsg::decode(101, b"ab"), ServerMsg::Data(b"ab"));
        assert_eq!(ServerMsg::decode(102, b"ab"), ServerMsg::Other(102));
        assert_eq!(Data(b"ab").to_bytes(), [101, 0, 2, 0, 0, 0, b'a', b'b']);
    }
}
