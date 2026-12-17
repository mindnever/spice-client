//! End-to-end protocol test against a minimal in-process SPICE server:
//! link handshake with real RSA ticket authentication, then the main
//! channel's common message handling (ack, ping) and initialisation.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockServer, PASSWORD, config, recv, send};
use spice_proto::consts::LinkError;
use spice_proto::{ChannelType, Writer};
use spice_session::{Error, MouseMode, Session, SessionEvent};
use tokio::net::TcpListener;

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
