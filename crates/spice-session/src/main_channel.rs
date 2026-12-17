//! The main channel: session initialisation, sub-channel discovery, mouse
//! mode and the guest agent.

use std::sync::Arc;
use std::time::Duration;

use spice_proto::caps::Caps;
use spice_proto::consts::{ChannelType, LinkError, mouse_mode};
use spice_proto::msg::common;
use spice_proto::msg::main::{ChannelId, ClientMsg, ServerMsg};
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tracing::{Instrument, debug, info, warn};

use crate::agent::{Agent, AgentOutput};
use crate::channel::{self, Sender};
use crate::link::LinkedChannel;
use crate::session::{Shared, shutdown_signal};
use crate::usb::UsbCommand;
use crate::{ClipboardContent, Error, MouseMode, Result, SessionEvent, cursor, display, inputs};

/// Window resizes are coalesced for this long before reconfiguring the guest.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(300);

#[derive(Debug)]
pub(crate) enum MainCommand {
    Resize { width: u32, height: u32 },
    ClipboardOffer(ClipboardContent),
    Disconnect,
}

pub(crate) async fn run(
    shared: Arc<Shared>,
    linked: LinkedChannel,
    commands: mpsc::UnboundedReceiver<MainCommand>,
    shutdown: watch::Sender<bool>,
) {
    let span = tracing::info_span!("main");
    let result = MainChannel::new(shared.clone(), linked).drive(commands).instrument(span).await;
    let _ = shutdown.send(true);
    if let Err(e) = &result {
        warn!("session ended: {e}");
    }
    shared.emit(SessionEvent::Disconnected(result.err().map(|e| e.to_string())));
}

struct MainChannel {
    shared: Arc<Shared>,
    tx: Sender,
    rx: mpsc::Receiver<channel::Incoming>,
    agent: Agent,
    agent_tokens: u32,
    session_id: Option<u32>,
    pending_resize: Option<(Instant, u32, u32)>,
}

impl MainChannel {
    fn new(shared: Arc<Shared>, linked: LinkedChannel) -> Self {
        let (tx, rx) = channel::spawn(linked, shared.shutdown.clone());
        Self { shared, tx, rx, agent: Agent::new(), agent_tokens: 0, session_id: None, pending_resize: None }
    }

    async fn drive(mut self, mut commands: mpsc::UnboundedReceiver<MainCommand>) -> Result<()> {
        loop {
            let resize_at = self.pending_resize.map(|(at, ..)| at);
            tokio::select! {
                msg = self.rx.recv() => {
                    let msg = msg.ok_or(Error::Closed)?;
                    match ServerMsg::decode(msg.msg_type, &msg.body) {
                        Ok(m) => self.handle(m),
                        Err(e) => warn!(msg_type = msg.msg_type, "malformed main message: {e}"),
                    }
                }
                cmd = commands.recv() => match cmd {
                    Some(MainCommand::Resize { width, height }) => {
                        self.pending_resize = Some((Instant::now() + RESIZE_DEBOUNCE, width, height));
                    }
                    Some(MainCommand::ClipboardOffer(text)) => {
                        let out = self.agent.offer_clipboard(text);
                        self.send_all(out);
                    }
                    Some(MainCommand::Disconnect) | None => {
                        self.tx.send(&common::ClientMsg::Disconnecting { reason: LinkError::Ok });
                        return Ok(());
                    }
                },
                () = sleep_until(resize_at), if resize_at.is_some() => {
                    if let Some((_, w, h)) = self.pending_resize.take() {
                        let out = self.agent.resize(w, h);
                        self.send_all(out);
                    }
                }
            }
        }
    }

    fn send_all(&self, msgs: Vec<ClientMsg>) {
        for m in &msgs {
            self.tx.send(m);
        }
    }

    fn handle(&mut self, msg: ServerMsg<'_>) {
        match msg {
            ServerMsg::Init(init) => {
                info!(session_id = init.session_id, agent = init.agent_connected, "session initialised");
                self.session_id = Some(init.session_id);
                self.agent_tokens = init.agent_tokens;
                let supported = init.supported_mouse_modes as u16;
                if supported & mouse_mode::CLIENT != 0 && init.current_mouse_mode as u16 != mouse_mode::CLIENT {
                    self.tx.send(&ClientMsg::MouseModeRequest(mouse_mode::CLIENT));
                }
                self.emit_mouse_mode(init.current_mouse_mode as u16);
                if init.agent_connected {
                    self.agent_connected(init.agent_tokens);
                }
                self.tx.send(&ClientMsg::AttachChannels);
                self.shared.emit(SessionEvent::Connected { name: None });
            }
            ServerMsg::ChannelsList(list) => {
                let Some(session_id) = self.session_id else {
                    warn!("channel list before init");
                    return;
                };
                for ch in list {
                    if ch.known_type() == Some(ChannelType::UsbRedir) {
                        let _ = self.shared.usb.send(UsbCommand::Channel { session_id, id: ch.id });
                    } else {
                        spawn_channel(self.shared.clone(), session_id, ch);
                    }
                }
                let _ = self.shared.usb.send(UsbCommand::Announced);
            }
            ServerMsg::MouseMode { current, .. } => self.emit_mouse_mode(current),
            ServerMsg::AgentConnected => self.agent_connected(self.agent_tokens),
            ServerMsg::AgentConnectedTokens(tokens) => self.agent_connected(tokens),
            ServerMsg::AgentDisconnected { .. } => {
                info!("guest agent disconnected");
                self.agent.on_disconnected();
                self.shared.emit(SessionEvent::AgentConnected(false));
            }
            ServerMsg::AgentToken(n) => {
                let out = self.agent.on_tokens(n);
                self.send_all(out);
            }
            ServerMsg::AgentData(data) => {
                let (out, outputs) = self.agent.on_data(data);
                self.send_all(out);
                for o in outputs {
                    match o {
                        AgentOutput::Clipboard(content) => self.shared.emit(SessionEvent::Clipboard(content)),
                    }
                }
            }
            ServerMsg::Name(name) => info!(name = %String::from_utf8_lossy(name), "guest name"),
            ServerMsg::Uuid(_) | ServerMsg::MultiMediaTime(_) => {}
            ServerMsg::Other(ty) => debug!(ty, "ignoring main message"),
        }
    }

    fn agent_connected(&mut self, tokens: u32) {
        info!("guest agent connected");
        let out = self.agent.on_connected(tokens);
        self.send_all(out);
        self.shared.emit(SessionEvent::AgentConnected(true));
        debug_assert!(self.agent.is_connected());
    }

    fn emit_mouse_mode(&self, mode: u16) {
        let mode = if mode == mouse_mode::CLIENT { MouseMode::Client } else { MouseMode::Server };
        self.shared.emit(SessionEvent::MouseMode(mode));
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Links and runs one of the sub-channels announced in `CHANNELS_LIST`.
fn spawn_channel(shared: Arc<Shared>, session_id: u32, ch: ChannelId) {
    let Some(kind) = ch.known_type() else {
        debug!(channel_type = ch.channel_type, "ignoring unknown channel type");
        return;
    };
    let channel_caps = match kind {
        ChannelType::Display => display::channel_caps(shared.composite),
        ChannelType::Inputs | ChannelType::Cursor => Caps::new(),
        _ => {
            debug!(%kind, id = ch.id, "channel type not supported, not connecting");
            return;
        }
    };
    tokio::spawn(async move {
        let linked = match shared.link.open(session_id, kind, ch.id, channel_caps).await {
            Ok(l) => l,
            Err(e) => {
                warn!("could not open {kind} channel {}: {e}", ch.id);
                return;
            }
        };
        info!(%kind, id = ch.id, "channel linked");
        let stop = shutdown_signal(shared.shutdown.clone());
        let work = async {
            match kind {
                ChannelType::Display => display::run(shared.clone(), linked).await,
                ChannelType::Inputs => inputs::run(shared.clone(), linked).await,
                ChannelType::Cursor => cursor::run(shared.clone(), linked).await,
                _ => unreachable!(),
            }
        };
        tokio::select! {
            () = stop => {}
            () = work => {}
        }
    });
}
