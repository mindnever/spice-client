//! The link handshake performed at the start of every channel connection.
//!
//! ```text
//! client -> server   SpiceLinkHeader + SpiceLinkMess (+ caps)
//! server -> client   SpiceLinkHeader + SpiceLinkReply (+ caps)
//! client -> server   [u32 auth mechanism, if AUTH_SELECTION]  + RSA-encrypted ticket
//! server -> client   u32 SpiceLinkErr
//! ```

use crate::caps::Caps;
use crate::consts::{ChannelType, LinkError, SPICE_MAGIC, TICKET_PUBKEY_BYTES, VERSION_MAJOR, VERSION_MINOR};
use crate::{ProtoError, Reader, Result, Writer};

/// `SpiceLinkHeader`: magic, version and size of the following body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkHeader {
    pub major_version: u32,
    pub minor_version: u32,
    pub size: u32,
}

impl LinkHeader {
    pub const SIZE: usize = 16;

    pub fn decode(bytes: &[u8; Self::SIZE]) -> Result<Self> {
        let mut r = Reader::new(bytes);
        if r.u32()? != SPICE_MAGIC {
            return Err(ProtoError::Invalid("link magic"));
        }
        let header = Self { major_version: r.u32()?, minor_version: r.u32()?, size: r.u32()? };
        if header.major_version != VERSION_MAJOR {
            return Err(ProtoError::Invalid("protocol major version"));
        }
        Ok(header)
    }

    fn encode(size: u32, w: &mut Writer) {
        w.u32(SPICE_MAGIC).u32(VERSION_MAJOR).u32(VERSION_MINOR).u32(size);
    }
}

/// `SpiceLinkMess`: the client's request to open a channel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkMess {
    pub connection_id: u32,
    pub channel_type: ChannelType,
    pub channel_id: u8,
    pub common_caps: Caps,
    pub channel_caps: Caps,
}

impl LinkMess {
    const FIXED_SIZE: u32 = 18;

    /// Encodes header + body.
    pub fn encode(&self) -> Vec<u8> {
        let common = self.common_caps.words();
        let channel = self.channel_caps.words();
        let size = Self::FIXED_SIZE + 4 * (common.len() + channel.len()) as u32;
        let mut w = Writer::with_capacity(LinkHeader::SIZE + size as usize);
        LinkHeader::encode(size, &mut w);
        w.u32(self.connection_id)
            .u8(self.channel_type as u8)
            .u8(self.channel_id)
            .u32(common.len() as u32)
            .u32(channel.len() as u32)
            .u32(Self::FIXED_SIZE);
        for &c in common.iter().chain(channel) {
            w.u32(c);
        }
        w.into_inner()
    }

    /// Decodes a link message body (used by test servers).
    pub fn decode(body: &[u8]) -> Result<Self> {
        let mut r = Reader::new(body);
        let connection_id = r.u32()?;
        let channel_type = ChannelType::from_u8(r.u8()?).ok_or(ProtoError::Invalid("channel type"))?;
        let channel_id = r.u8()?;
        let (common_caps, channel_caps) = read_caps(&mut r)?;
        Ok(Self { connection_id, channel_type, channel_id, common_caps, channel_caps })
    }
}

/// `SpiceLinkReply`: the server's answer, carrying its RSA public key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkReply {
    pub error: LinkError,
    /// DER `SubjectPublicKeyInfo` of a 1024-bit RSA key.
    pub pub_key: Vec<u8>,
    pub common_caps: Caps,
    pub channel_caps: Caps,
}

impl LinkReply {
    pub fn decode(body: &[u8]) -> Result<Self> {
        let mut r = Reader::new(body);
        let error = LinkError::from_u32(r.u32()?);
        let pub_key = r.bytes(TICKET_PUBKEY_BYTES)?.to_vec();
        let (common_caps, channel_caps) = read_caps(&mut r)?;
        Ok(Self { error, pub_key, common_caps, channel_caps })
    }

    /// Encodes header + body (used by test servers).
    pub fn encode(&self) -> Vec<u8> {
        let fixed = 4 + TICKET_PUBKEY_BYTES as u32 + 12;
        let common = self.common_caps.words();
        let channel = self.channel_caps.words();
        let size = fixed + 4 * (common.len() + channel.len()) as u32;
        let mut w = Writer::new();
        LinkHeader::encode(size, &mut w);
        let mut key = self.pub_key.clone();
        key.resize(TICKET_PUBKEY_BYTES, 0);
        w.u32(self.error.as_u32()).bytes(&key).u32(common.len() as u32).u32(channel.len() as u32).u32(fixed);
        for &c in common.iter().chain(channel) {
            w.u32(c);
        }
        w.into_inner()
    }
}

fn read_caps(r: &mut Reader<'_>) -> Result<(Caps, Caps)> {
    let num_common = r.u32()? as usize;
    let num_channel = r.u32()? as usize;
    let caps_offset = r.u32()?;
    let mut caps = r.at(caps_offset)?;
    let common = caps.array(num_common, 4, Reader::u32)?;
    let channel = caps.array(num_channel, 4, Reader::u32)?;
    Ok((Caps::from_words(common), Caps::from_words(channel)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::common;

    #[test]
    fn link_mess_roundtrip() {
        let mess = LinkMess {
            connection_id: 42,
            channel_type: ChannelType::Display,
            channel_id: 1,
            common_caps: Caps::with(&[common::MINI_HEADER, common::AUTH_SPICE]),
            channel_caps: Caps::with(&[5]),
        };
        let bytes = mess.encode();
        let header = LinkHeader::decode(bytes[..16].try_into().unwrap()).unwrap();
        assert_eq!(header.size as usize, bytes.len() - 16);
        assert_eq!(LinkMess::decode(&bytes[16..]).unwrap(), mess);
    }

    #[test]
    fn link_reply_roundtrip() {
        let reply = LinkReply {
            error: LinkError::Ok,
            pub_key: vec![7; TICKET_PUBKEY_BYTES],
            common_caps: Caps::with(&[0, 1, 3]),
            channel_caps: Caps::new(),
        };
        let bytes = reply.encode();
        assert_eq!(LinkReply::decode(&bytes[16..]).unwrap(), reply);
        assert!(LinkHeader::decode(&[0; 16]).is_err());
    }
}
