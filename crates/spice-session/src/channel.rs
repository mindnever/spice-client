//! Per-channel message I/O.
//!
//! Every linked channel gets a reader task and a writer task. The reader
//! handles the messages common to all channels (acks, pings, notifications)
//! itself and forwards channel-specific messages over a bounded queue, which
//! gives natural back-pressure towards the server.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use spice_proto::msg::common::{ClientMsg, ServerMsg};
use spice_proto::{ClientMessage, MiniHeader};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf};
use tokio::sync::{mpsc, watch};
use tracing::{Instrument, debug, info, warn};

use crate::link::LinkedChannel;
use crate::session::shutdown_signal;
use crate::transport::Stream;

/// Largest message we accept (protects against hostile or corrupt streams).
const MAX_MESSAGE_SIZE: u32 = 128 * 1024 * 1024;
/// Channel-specific messages buffered before the reader stops reading.
const QUEUE_DEPTH: usize = 64;

/// A channel-specific message received from the server.
#[derive(Debug)]
pub(crate) struct Incoming {
    pub msg_type: u16,
    pub body: Vec<u8>,
}

/// Cloneable handle for sending client messages on one channel.
#[derive(Debug, Clone)]
pub(crate) struct Sender {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    /// Bytes queued but not yet written.
    queued: Arc<AtomicUsize>,
}

impl Sender {
    /// Queues a message; returns `false` if the channel is closed.
    pub(crate) fn send(&self, msg: &impl ClientMessage) -> bool {
        let bytes = msg.to_bytes();
        self.queued.fetch_add(bytes.len(), Ordering::Relaxed);
        self.tx.send(bytes).is_ok()
    }

    /// Bytes waiting to be written to the connection.
    pub(crate) fn backlog(&self) -> usize {
        self.queued.load(Ordering::Relaxed)
    }
}

/// Starts the reader and writer tasks of a linked channel.
pub(crate) fn spawn(linked: LinkedChannel, shutdown: watch::Receiver<bool>) -> (Sender, mpsc::Receiver<Incoming>) {
    let span = tracing::info_span!("channel", kind = %linked.channel_type, id = linked.channel_id);
    span.in_scope(|| debug!(server_caps = ?linked.server_caps.words(), "linked"));
    let (reader, mut writer) = tokio::io::split(linked.stream);
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Vec<u8>>();
    let (in_tx, in_rx) = mpsc::channel(QUEUE_DEPTH);
    let queued = Arc::new(AtomicUsize::new(0));
    let sender = Sender { tx: out_tx, queued: queued.clone() };

    tokio::spawn(
        async move {
            while let Some(buf) = out_rx.recv().await {
                if let Err(e) = writer.write_all(&buf).await {
                    debug!("write failed: {e}");
                    break;
                }
                queued.fetch_sub(buf.len(), Ordering::Relaxed);
            }
            let _ = writer.shutdown().await;
        }
        .instrument(span.clone()),
    );

    let reader_sender = sender.clone();
    tokio::spawn(
        async move {
            tokio::select! {
                result = read_loop(reader, reader_sender, in_tx) => match result {
                    Ok(()) => debug!("closed"),
                    Err(e) => info!("connection lost: {e}"),
                },
                () = shutdown_signal(shutdown) => debug!("shutting down"),
            }
        }
        .instrument(span),
    );
    (sender, in_rx)
}

async fn read_loop(mut reader: ReadHalf<Stream>, sender: Sender, queue: mpsc::Sender<Incoming>) -> std::io::Result<()> {
    let mut ack_window = 0u32;
    let mut until_ack = 0u32;
    loop {
        let mut header = [0u8; MiniHeader::SIZE];
        match reader.read_exact(&mut header).await {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(e) => return Err(e),
        }
        let header = MiniHeader::decode(&header);
        if header.size > MAX_MESSAGE_SIZE {
            return Err(std::io::Error::other(format!("message of {} bytes is too large", header.size)));
        }
        let mut body = vec![0u8; header.size as usize];
        reader.read_exact(&mut body).await?;

        match ServerMsg::decode(header.msg_type, &body) {
            None => {
                let incoming = Incoming { msg_type: header.msg_type, body };
                if queue.send(incoming).await.is_err() {
                    return Ok(()); // the channel handler went away
                }
            }
            Some(Ok(ServerMsg::SetAck { generation, window })) => {
                ack_window = window;
                until_ack = window;
                sender.send(&ClientMsg::AckSync { generation });
                continue; // SET_ACK itself is not counted
            }
            Some(Ok(ServerMsg::Ping { id, timestamp })) => {
                sender.send(&ClientMsg::Pong { id, timestamp });
            }
            Some(Ok(ServerMsg::Notify { severity, message, .. })) => {
                let text = String::from_utf8_lossy(message);
                if severity >= 1 { warn!("server: {text}") } else { info!("server: {text}") }
            }
            Some(Ok(ServerMsg::Disconnecting { reason })) => {
                info!("server is disconnecting: {reason}");
                return Ok(());
            }
            Some(Ok(other)) => debug!(?other, "ignoring common message"),
            Some(Err(e)) => warn!(msg_type = header.msg_type, "malformed common message: {e}"),
        }

        if ack_window != 0 {
            until_ack -= 1;
            if until_ack == 0 {
                sender.send(&ClientMsg::Ack);
                until_ack = ack_window;
            }
        }
    }
}
