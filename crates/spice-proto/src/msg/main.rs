//! Main channel messages.

use crate::consts::ChannelType;
use crate::{ClientMessage, Reader, Result, Writer};

/// `SpiceMsgMainInit`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Init {
    pub session_id: u32,
    pub display_channels_hint: u32,
    pub supported_mouse_modes: u32,
    pub current_mouse_mode: u32,
    pub agent_connected: bool,
    pub agent_tokens: u32,
    pub multi_media_time: u32,
    pub ram_hint: u32,
}

/// A channel advertised by the server in `CHANNELS_LIST`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChannelId {
    /// Raw channel type; may be a type this client does not know.
    pub channel_type: u8,
    pub id: u8,
}

impl ChannelId {
    pub fn known_type(&self) -> Option<ChannelType> {
        ChannelType::from_u8(self.channel_type)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerMsg<'a> {
    Init(Init),
    ChannelsList(Vec<ChannelId>),
    MouseMode {
        supported: u16,
        current: u16,
    },
    MultiMediaTime(u32),
    AgentConnected,
    AgentDisconnected {
        error: u32,
    },
    AgentData(&'a [u8]),
    AgentToken(u32),
    Name(&'a [u8]),
    Uuid([u8; 16]),
    AgentConnectedTokens(u32),
    /// Migration and other messages this client ignores.
    Other(u16),
}

impl<'a> ServerMsg<'a> {
    pub fn decode(ty: u16, body: &'a [u8]) -> Result<Self> {
        let mut r = Reader::new(body);
        Ok(match ty {
            103 => Self::Init(Init {
                session_id: r.u32()?,
                display_channels_hint: r.u32()?,
                supported_mouse_modes: r.u32()?,
                current_mouse_mode: r.u32()?,
                agent_connected: r.u32()? != 0,
                agent_tokens: r.u32()?,
                multi_media_time: r.u32()?,
                ram_hint: r.u32()?,
            }),
            104 => {
                let n = r.u32()? as usize;
                Self::ChannelsList(r.array(n, 2, |r| Ok(ChannelId { channel_type: r.u8()?, id: r.u8()? }))?)
            }
            105 => Self::MouseMode { supported: r.u16()?, current: r.u16()? },
            106 => Self::MultiMediaTime(r.u32()?),
            107 => Self::AgentConnected,
            108 => Self::AgentDisconnected { error: r.u32()? },
            109 => Self::AgentData(r.rest()),
            110 => Self::AgentToken(r.u32()?),
            113 => {
                let len = r.u32()? as usize;
                let name = r.bytes(len)?;
                Self::Name(name.strip_suffix(&[0]).unwrap_or(name))
            }
            114 => Self::Uuid(r.bytes(16)?.try_into().expect("16 bytes")),
            115 => Self::AgentConnectedTokens(r.u32()?),
            other => Self::Other(other),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientMsg {
    AttachChannels,
    MouseModeRequest(u16),
    AgentStart { num_tokens: u32 },
    AgentData(Vec<u8>),
    AgentToken(u32),
}

impl ClientMessage for ClientMsg {
    fn msg_type(&self) -> u16 {
        match self {
            Self::AttachChannels => 104,
            Self::MouseModeRequest(_) => 105,
            Self::AgentStart { .. } => 106,
            Self::AgentData(_) => 107,
            Self::AgentToken(_) => 108,
        }
    }

    fn encode_body(&self, w: &mut Writer) {
        match self {
            Self::AttachChannels => {}
            Self::MouseModeRequest(mode) => {
                w.u16(*mode);
            }
            Self::AgentStart { num_tokens } | Self::AgentToken(num_tokens) => {
                w.u32(*num_tokens);
            }
            Self::AgentData(data) => {
                w.bytes(data);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn channels_list() {
        let body = [3, 0, 0, 0, 2, 0, 3, 0, 99, 1];
        let ServerMsg::ChannelsList(list) = ServerMsg::decode(104, &body).unwrap() else { panic!() };
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].known_type(), Some(ChannelType::Display));
        assert_eq!(list[2].known_type(), None);
        assert!(ServerMsg::decode(104, &[200, 0, 0, 0]).is_err());
    }
}
