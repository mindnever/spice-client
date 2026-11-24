use spice_proto::ChannelType;
use spice_proto::consts::LinkError;
use thiserror::Error;

/// Errors returned by the session.
#[derive(Debug, Error)]
pub enum Error {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("TLS: {0}")]
    Tls(String),
    #[error("protocol error: {0}")]
    Proto(#[from] spice_proto::ProtoError),
    #[error("{channel} channel: {error}")]
    Link { channel: ChannelType, error: LinkError },
    #[error("authentication: {0}")]
    Auth(String),
    #[error("configuration: {0}")]
    Config(String),
    #[error("connection closed by server")]
    Closed,
}

pub type Result<T, E = Error> = std::result::Result<T, E>;
