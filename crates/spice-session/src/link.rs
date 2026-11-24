//! Channel link handshake, including RSA-OAEP ticket authentication.

use rsa::pkcs8::DecodePublicKey;
use spice_proto::caps::{self, Caps};
use spice_proto::consts::{ChannelType, LinkError, TICKET_ENCRYPTED_BYTES};
use spice_proto::link::{LinkHeader, LinkMess, LinkReply};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::transport::{Connector, Stream};
use crate::{Error, Result};

/// A channel connection that completed the link handshake.
#[derive(Debug)]
pub(crate) struct LinkedChannel {
    pub stream: Stream,
    pub channel_type: ChannelType,
    pub channel_id: u8,
    /// Channel capabilities announced by the server.
    pub server_caps: Caps,
}

/// Parameters shared by every channel of a session.
#[derive(Debug, Clone)]
pub(crate) struct LinkParams {
    pub connector: Connector,
    pub password: String,
}

impl LinkParams {
    /// Connects and links one channel. Falls back between plain and TLS
    /// transports when the server demands the other one.
    pub(crate) async fn open(
        &self,
        connection_id: u32,
        channel_type: ChannelType,
        channel_id: u8,
        channel_caps: Caps,
    ) -> Result<LinkedChannel> {
        let mut secure = self.connector.prefers_tls();
        let mut retried = false;
        loop {
            let stream = self.connector.connect(secure).await?;
            match link(stream, connection_id, channel_type, channel_id, channel_caps.clone(), &self.password).await {
                Err(Error::Link { error: LinkError::NeedSecured, .. }) if !retried && self.connector.can(true) => {
                    secure = true;
                }
                Err(Error::Link { error: LinkError::NeedUnsecured, .. }) if !retried && self.connector.can(false) => {
                    secure = false;
                }
                result => return result,
            }
            tracing::debug!(%channel_type, secure, "retrying link with other transport");
            retried = true;
        }
    }
}

async fn link(
    mut stream: Stream,
    connection_id: u32,
    channel_type: ChannelType,
    channel_id: u8,
    channel_caps: Caps,
    password: &str,
) -> Result<LinkedChannel> {
    let mess = LinkMess {
        connection_id,
        channel_type,
        channel_id,
        common_caps: Caps::with(&[
            caps::common::PROTOCOL_AUTH_SELECTION,
            caps::common::AUTH_SPICE,
            caps::common::MINI_HEADER,
        ]),
        channel_caps,
    };
    stream.write_all(&mess.encode()).await?;

    let mut header = [0u8; LinkHeader::SIZE];
    stream.read_exact(&mut header).await?;
    let header = LinkHeader::decode(&header)?;
    if header.size > 4096 {
        return Err(spice_proto::ProtoError::Invalid("link reply too large").into());
    }
    let mut body = vec![0u8; header.size as usize];
    stream.read_exact(&mut body).await?;
    let reply = LinkReply::decode(&body)?;
    if reply.error != LinkError::Ok {
        return Err(Error::Link { channel: channel_type, error: reply.error });
    }
    if !reply.common_caps.has(caps::common::MINI_HEADER) {
        return Err(Error::Config("server does not support the mini data header (too old)".into()));
    }

    if reply.common_caps.has(caps::common::PROTOCOL_AUTH_SELECTION) {
        if !reply.common_caps.has(caps::common::AUTH_SPICE) {
            return Err(Error::Auth("server only offers SASL authentication, which is not supported".into()));
        }
        stream.write_all(&caps::common::AUTH_SPICE.to_le_bytes()).await?;
    }
    stream.write_all(&encrypt_ticket(&reply.pub_key, password)?).await?;
    stream.flush().await?;

    let mut result = [0u8; 4];
    stream.read_exact(&mut result).await?;
    match LinkError::from_u32(u32::from_le_bytes(result)) {
        LinkError::Ok => Ok(LinkedChannel { stream, channel_type, channel_id, server_caps: reply.channel_caps }),
        error => Err(Error::Link { channel: channel_type, error }),
    }
}

/// Encrypts the NUL-terminated password with the server's RSA key (OAEP/SHA-1).
pub(crate) fn encrypt_ticket(pub_key_der: &[u8], password: &str) -> Result<Vec<u8>> {
    let key = rsa::PublicKey::from_public_key_der(pub_key_der)
        .map_err(|e| Error::Auth(format!("invalid server public key: {e}")))?;
    let mut plain = password.as_bytes().to_vec();
    plain.push(0);
    let ticket =
        key.oaep_encrypt::<sha1::Sha1>(&plain).map_err(|e| Error::Auth(format!("RSA encryption failed: {e}")))?;
    if ticket.len() != TICKET_ENCRYPTED_BYTES {
        return Err(Error::Auth(format!("unexpected server key size ({} byte ticket)", ticket.len())));
    }
    Ok(ticket)
}
