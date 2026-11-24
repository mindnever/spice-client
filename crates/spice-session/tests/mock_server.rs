//! End-to-end protocol test against a minimal in-process SPICE server:
//! link handshake with real RSA ticket authentication, then the main
//! channel's common message handling (ack, ping) and initialisation.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use rsa::pkcs8::EncodePublicKey;
use spice_proto::caps::{Caps, common};
use spice_proto::consts::LinkError;
use spice_proto::link::{LinkHeader, LinkMess, LinkReply};
use spice_proto::{ChannelType, MiniHeader, Writer};
use spice_session::{Config, Error, MouseMode, Session, SessionEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

const PASSWORD: &str = "s3cret";

struct MockServer {
    key: rsa::PrivateKey,
}

impl MockServer {
    fn new() -> Self {
        let key = rsa::PrivateKey::new(&mut getrandom::SysRng, 1024).expect("key generation");
        Self { key }
    }

    /// Runs the link handshake; returns the client's request and whether the
    /// password was accepted.
    async fn link(&self, sock: &mut TcpStream) -> (LinkMess, bool) {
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

async fn send(sock: &mut TcpStream, msg_type: u16, body: Writer) {
    let body = body.into_inner();
    sock.write_all(&MiniHeader { msg_type, size: body.len() as u32 }.encode()).await.unwrap();
    sock.write_all(&body).await.unwrap();
}

async fn recv(sock: &mut TcpStream) -> (u16, Vec<u8>) {
    let mut header = [0u8; MiniHeader::SIZE];
    sock.read_exact(&mut header).await.unwrap();
    let header = MiniHeader::decode(&header);
    let mut body = vec![0; header.size as usize];
    sock.read_exact(&mut body).await.unwrap();
    (header.msg_type, body)
}

fn config(port: u16, password: &str) -> Config {
    Config { host: "127.0.0.1".into(), port: Some(port), password: Some(password.into()), ..Default::default() }
}

#[tokio::test]
async fn main_channel_handshake_and_init() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server = tokio::spawn(async move {
        let mock = MockServer::new();
        let (mut sock, _) = listener.accept().await.unwrap();
        let (mess, ok) = mock.link(&mut sock).await;
        assert!(ok, "password rejected");
        assert_eq!((mess.channel_type, mess.connection_id), (ChannelType::Main, 0));

        let mut w = Writer::new();
        w.u32(7).u32(1); // SET_ACK generation 7, window 1
        send(&mut sock, 3, w).await;
        let mut w = Writer::new();
        w.u32(5).u64(99); // PING id 5
        send(&mut sock, 4, w).await;
        let mut w = Writer::new();
        // MAIN_INIT: session 42, 1 display, modes server|client, current server, no agent
        w.u32(42).u32(1).u32(3).u32(1).u32(0).u32(10).u32(0).u32(0);
        send(&mut sock, 103, w).await;

        // Collect what the client sends until it disconnects.
        let mut seen = Vec::new();
        loop {
            let (ty, body) = recv(&mut sock).await;
            seen.push((ty, body));
            if ty == 6 {
                break; // DISCONNECTING
            }
        }
        seen
    });

    let events: Arc<Mutex<Vec<SessionEvent>>> = Arc::default();
    let sink = {
        let events = events.clone();
        Arc::new(move |e| events.lock().unwrap().push(e))
    };
    let handle = Session::connect(config(port, PASSWORD), sink).await.expect("connect");
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle.disconnect();

    let seen = tokio::time::timeout(Duration::from_secs(5), server).await.unwrap().unwrap();
    let types: Vec<u16> = seen.iter().map(|(t, _)| *t).collect();
    let body = |ty: u16| seen.iter().find(|(t, _)| *t == ty).map(|(_, b)| b.clone()).unwrap_or_default();
    assert_eq!(body(1), 7u32.to_le_bytes(), "ACK_SYNC with generation"); // ACK_SYNC
    assert!(types.contains(&2), "ACK after window of 1 message: {types:?}");
    assert_eq!(body(3)[..4], 5u32.to_le_bytes(), "PONG echoes the ping id");
    assert_eq!(body(105), 2u16.to_le_bytes(), "requests client mouse mode");
    assert!(types.contains(&104), "ATTACH_CHANNELS: {types:?}");

    tokio::time::sleep(Duration::from_millis(100)).await;
    let events = events.lock().unwrap();
    assert!(events.iter().any(|e| matches!(e, SessionEvent::Connected { .. })));
    assert!(events.iter().any(|e| matches!(e, SessionEvent::MouseMode(MouseMode::Server))));
    assert!(events.iter().any(|e| matches!(e, SessionEvent::Disconnected(None))), "{events:?}");
}

#[tokio::test]
async fn wrong_password_is_reported() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mock = MockServer::new();
        let (mut sock, _) = listener.accept().await.unwrap();
        mock.link(&mut sock).await;
    });
    let result = Session::connect(config(port, "wrong"), Arc::new(|_| {})).await;
    match result {
        Err(Error::Link { error: LinkError::PermissionDenied, .. }) => {}
        other => panic!("expected permission denied, got {other:?}"),
    }
}
