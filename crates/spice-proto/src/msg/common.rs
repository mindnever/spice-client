//! Messages shared by every channel (`BaseChannel` in spice.proto).

use crate::consts::LinkError;
use crate::{ClientMessage, Reader, Result, Writer};

/// Server messages common to all channels.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMsg<'a> {
    Migrate,
    MigrateData,
    SetAck { generation: u32, window: u32 },
    Ping { id: u32, timestamp: u64 },
    WaitForChannels,
    Disconnecting { reason: LinkError },
    Notify { severity: u32, what: u32, message: &'a [u8] },
    List,
    Unknown(u16),
}

impl<'a> ServerMsg<'a> {
    /// Decodes a common message, or returns `None` if `ty` is channel-specific.
    pub fn decode(ty: u16, body: &'a [u8]) -> Option<Result<Self>> {
        (ty < super::FIRST_CHANNEL_MSG).then(|| Self::decode_body(ty, &mut Reader::new(body)))
    }

    fn decode_body(ty: u16, r: &mut Reader<'a>) -> Result<Self> {
        Ok(match ty {
            1 => Self::Migrate,
            2 => Self::MigrateData,
            3 => Self::SetAck { generation: r.u32()?, window: r.u32()? },
            4 => Self::Ping { id: r.u32()?, timestamp: r.u64()? },
            5 => Self::WaitForChannels,
            6 => {
                let _time_stamp = r.u64()?;
                Self::Disconnecting { reason: LinkError::from_u32(r.u32()?) }
            }
            7 => {
                let _time_stamp = r.u64()?;
                let severity = r.u32()?;
                let _visibility = r.u32()?;
                let what = r.u32()?;
                let len = r.u32()? as usize;
                let message = r.bytes(len.min(r.remaining()))?;
                Self::Notify { severity, what, message: message.strip_suffix(&[0]).unwrap_or(message) }
            }
            8 => Self::List,
            other => Self::Unknown(other),
        })
    }
}

/// Client messages common to all channels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClientMsg {
    AckSync { generation: u32 },
    Ack,
    Pong { id: u32, timestamp: u64 },
    Disconnecting { reason: LinkError },
}

impl ClientMessage for ClientMsg {
    fn msg_type(&self) -> u16 {
        match self {
            Self::AckSync { .. } => 1,
            Self::Ack => 2,
            Self::Pong { .. } => 3,
            Self::Disconnecting { .. } => 6,
        }
    }

    fn encode_body(&self, w: &mut Writer) {
        match *self {
            Self::AckSync { generation } => {
                w.u32(generation);
            }
            Self::Ack => {}
            Self::Pong { id, timestamp } => {
                w.u32(id).u64(timestamp);
            }
            Self::Disconnecting { reason } => {
                w.u64(0).u32(reason.as_u32());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MiniHeader;

    #[test]
    fn ping_pong() {
        let mut w = Writer::new();
        w.u32(9).u64(1234).bytes(&[0; 16]);
        let body = w.into_inner();
        assert_eq!(ServerMsg::decode(4, &body), Some(Ok(ServerMsg::Ping { id: 9, timestamp: 1234 })));
        let pong = ClientMsg::Pong { id: 9, timestamp: 1234 }.to_bytes();
        let hdr = MiniHeader::decode(pong[..6].try_into().unwrap());
        assert_eq!((hdr.msg_type, hdr.size), (3, 12));
        assert!(ServerMsg::decode(101, &body).is_none());
        assert!(ServerMsg::decode(3, &[1]).unwrap().is_err());
    }
}
