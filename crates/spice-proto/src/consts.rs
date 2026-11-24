//! Protocol constants: magic, versions, channel types and enumerations.

/// `"REDQ"` read as a little-endian u32.
pub const SPICE_MAGIC: u32 = u32::from_le_bytes(*b"REDQ");
pub const VERSION_MAJOR: u32 = 2;
pub const VERSION_MINOR: u32 = 2;
pub const MAX_PASSWORD_LENGTH: usize = 60;
/// Size of the DER-encoded RSA-1024 public key sent in the link reply.
pub const TICKET_PUBKEY_BYTES: usize = 1024 / 8 + 34;
/// Size of the RSA-encrypted ticket sent by the client.
pub const TICKET_ENCRYPTED_BYTES: usize = 1024 / 8;
/// The server acks every this many mouse-motion messages.
pub const INPUT_MOTION_ACK_BUNCH: u32 = 4;

/// SPICE channel types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u8)]
pub enum ChannelType {
    Main = 1,
    Display = 2,
    Inputs = 3,
    Cursor = 4,
    Playback = 5,
    Record = 6,
    Tunnel = 7,
    Smartcard = 8,
    UsbRedir = 9,
    Port = 10,
    Webdav = 11,
}

impl ChannelType {
    pub fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            1 => Self::Main,
            2 => Self::Display,
            3 => Self::Inputs,
            4 => Self::Cursor,
            5 => Self::Playback,
            6 => Self::Record,
            7 => Self::Tunnel,
            8 => Self::Smartcard,
            9 => Self::UsbRedir,
            10 => Self::Port,
            11 => Self::Webdav,
            _ => return None,
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Display => "display",
            Self::Inputs => "inputs",
            Self::Cursor => "cursor",
            Self::Playback => "playback",
            Self::Record => "record",
            Self::Tunnel => "tunnel",
            Self::Smartcard => "smartcard",
            Self::UsbRedir => "usbredir",
            Self::Port => "port",
            Self::Webdav => "webdav",
        }
    }
}

impl std::fmt::Display for ChannelType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// `SpiceLinkErr` codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkError {
    Ok,
    Error,
    InvalidMagic,
    InvalidData,
    VersionMismatch,
    NeedSecured,
    NeedUnsecured,
    PermissionDenied,
    BadConnectionId,
    ChannelNotAvailable,
    Unknown(u32),
}

impl LinkError {
    pub fn from_u32(v: u32) -> Self {
        match v {
            0 => Self::Ok,
            1 => Self::Error,
            2 => Self::InvalidMagic,
            3 => Self::InvalidData,
            4 => Self::VersionMismatch,
            5 => Self::NeedSecured,
            6 => Self::NeedUnsecured,
            7 => Self::PermissionDenied,
            8 => Self::BadConnectionId,
            9 => Self::ChannelNotAvailable,
            other => Self::Unknown(other),
        }
    }

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Ok => 0,
            Self::Error => 1,
            Self::InvalidMagic => 2,
            Self::InvalidData => 3,
            Self::VersionMismatch => 4,
            Self::NeedSecured => 5,
            Self::NeedUnsecured => 6,
            Self::PermissionDenied => 7,
            Self::BadConnectionId => 8,
            Self::ChannelNotAvailable => 9,
            Self::Unknown(v) => v,
        }
    }
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Ok => "ok",
            Self::Error => "generic error",
            Self::InvalidMagic => "invalid magic",
            Self::InvalidData => "invalid data",
            Self::VersionMismatch => "protocol version mismatch",
            Self::NeedSecured => "server requires a TLS connection",
            Self::NeedUnsecured => "server requires a plain (non-TLS) connection",
            Self::PermissionDenied => "permission denied (wrong password?)",
            Self::BadConnectionId => "bad connection id",
            Self::ChannelNotAvailable => "channel not available",
            Self::Unknown(v) => return write!(f, "unknown link error {v}"),
        };
        f.write_str(s)
    }
}

/// Mouse modes (`flags16 mouse_mode`).
pub mod mouse_mode {
    pub const SERVER: u16 = 1;
    pub const CLIENT: u16 = 2;
}
