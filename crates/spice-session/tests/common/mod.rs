//! A minimal in-process SPICE server.

use rsa::pkcs8::EncodePublicKey;
use spice_proto::caps::{Caps, common};
use spice_proto::consts::LinkError;
use spice_proto::link::{LinkHeader, LinkMess, LinkReply};
use spice_proto::{MiniHeader, Writer};
use spice_session::Config;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

pub const PASSWORD: &str = "s3cret";

pub struct MockServer {
    key: rsa::PrivateKey,
}

impl MockServer {
    pub fn new() -> Self {
        let key = rsa::PrivateKey::new(&mut getrandom::SysRng, 1024).expect("key generation");
        Self { key }
    }

    /// Runs the link handshake; returns the client's request and whether the
    /// password was accepted.
    pub async fn link(&self, sock: &mut TcpStream) -> (LinkMess, bool) {
        let mut header = [0u8; LinkHeader::SIZE];
        sock.read_exact(&mut header).await.unwrap();
        let header = LinkHeader::decode(&header).unwrap();
        let mut body = vec![0; header.size as usize];
        sock.read_exact(&mut body).await.unwrap();
        let mess = LinkMess::decode(&body).unwrap();
        assert!(mess.common_caps.has(common::MINI_HEADER));

        let reply = LinkReply {
            error: LinkError::Ok,
            pub_key: self.key.to_public_key().to_public_key_der().unwrap().as_bytes().to_vec(),
            common_caps: Caps::with(&[common::PROTOCOL_AUTH_SELECTION, common::AUTH_SPICE, common::MINI_HEADER]),
            channel_caps: Caps::new(),
        };
        assert_eq!(reply.pub_key.len(), 162);
        sock.write_all(&reply.encode()).await.unwrap();

        let mut mechanism = [0u8; 4];
        sock.read_exact(&mut mechanism).await.unwrap();
        assert_eq!(u32::from_le_bytes(mechanism), common::AUTH_SPICE);
        let mut ticket = [0u8; 128];
        sock.read_exact(&mut ticket).await.unwrap();
        let plain = self.key.oaep_decrypt::<sha1::Sha1>(&ticket).unwrap();
        let ok = plain == format!("{PASSWORD}\0").as_bytes();
        let result = if ok { LinkError::Ok } else { LinkError::PermissionDenied };
        sock.write_all(&result.as_u32().to_le_bytes()).await.unwrap();
        (mess, ok)
    }
}

pub async fn send(sock: &mut TcpStream, msg_type: u16, body: Writer) {
    let body = body.into_inner();
    sock.write_all(&MiniHeader { msg_type, size: body.len() as u32 }.encode()).await.unwrap();
    sock.write_all(&body).await.unwrap();
}

pub async fn recv(sock: &mut TcpStream) -> (u16, Vec<u8>) {
    let mut header = [0u8; MiniHeader::SIZE];
    sock.read_exact(&mut header).await.unwrap();
    let header = MiniHeader::decode(&header);
    let mut body = vec![0; header.size as usize];
    sock.read_exact(&mut body).await.unwrap();
    (header.msg_type, body)
}

pub fn config(port: u16, password: &str) -> Config {
    Config { host: "127.0.0.1".into(), port: Some(port), password: Some(password.into()), ..Default::default() }
}
