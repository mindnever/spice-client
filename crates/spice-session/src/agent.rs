//! Guest-agent (vdagent) state: flow-control tokens, capabilities, clipboard
//! and monitor configuration. Pure state machine; the main channel performs
//! the actual I/O with the messages it returns.

use std::collections::VecDeque;

use spice_proto::agent::{self, AgentMessage, Encoding, MonConfig, Reassembler, cap, clipboard_type, selection};
use spice_proto::caps::Caps;
use spice_proto::msg::main::ClientMsg;
use tracing::{debug, warn};

use crate::ClipboardContent;

/// How many agent messages we allow the server to send us without a token
/// refill (spice-gtk grants an effectively unlimited amount too).
pub(crate) const CLIENT_TOKENS: u32 = u32::MAX;

/// What the agent wants the rest of the session to know.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AgentOutput {
    Clipboard(ClipboardContent),
}

#[derive(Debug)]
pub(crate) struct Agent {
    connected: bool,
    /// Messages the server lets us send (one per AGENT_DATA chunk).
    tokens: u32,
    /// Serialised chunks waiting for tokens.
    outbox: VecDeque<Vec<u8>>,
    reassembler: Reassembler,
    /// Capabilities announced by the guest agent.
    guest_caps: Option<Caps>,
    /// What we offered to the guest (answered on CLIPBOARD_REQUEST).
    offered: Option<ClipboardContent>,
    /// Largest clipboard payload the guest accepts (`MAX_CLIPBOARD`).
    guest_max_clipboard: Option<usize>,
    /// Requested guest display size, sent once the agent can take it.
    pending_resize: Option<(u32, u32)>,
}

impl Agent {
    pub(crate) fn new() -> Self {
        Self {
            connected: false,
            tokens: 0,
            outbox: VecDeque::new(),
            reassembler: Reassembler::new(),
            guest_caps: None,
            offered: None,
            guest_max_clipboard: None,
            pending_resize: None,
        }
    }

    fn our_caps() -> Caps {
        Caps::with(&[
            cap::MONITORS_CONFIG,
            cap::REPLY,
            cap::CLIPBOARD_BY_DEMAND,
            cap::CLIPBOARD_SELECTION,
            cap::SPARSE_MONITORS_CONFIG,
        ])
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.connected
    }

    fn has(&self, bit: u32) -> bool {
        self.guest_caps.as_ref().is_some_and(|c| c.has(bit))
    }

    fn encoding(&self) -> Encoding {
        Encoding { selection: self.has(cap::CLIPBOARD_SELECTION) }
    }

    /// The agent connected (or was already connected at session start).
    pub(crate) fn on_connected(&mut self, tokens: u32) -> Vec<ClientMsg> {
        self.connected = true;
        self.tokens = tokens;
        self.outbox.clear();
        self.reassembler.reset();
        self.guest_caps = None;
        let mut out = vec![ClientMsg::AgentStart { num_tokens: CLIENT_TOKENS }];
        self.queue(&AgentMessage::AnnounceCapabilities { request: true, caps: Self::our_caps() });
        out.extend(self.flush());
        out
    }

    pub(crate) fn on_disconnected(&mut self) {
        self.connected = false;
        self.guest_caps = None;
        self.outbox.clear();
        self.reassembler.reset();
    }

    pub(crate) fn on_tokens(&mut self, tokens: u32) -> Vec<ClientMsg> {
        self.tokens = self.tokens.saturating_add(tokens);
        self.flush()
    }

    /// Handles an AGENT_DATA chunk from the server.
    pub(crate) fn on_data(&mut self, chunk: &[u8]) -> (Vec<ClientMsg>, Vec<AgentOutput>) {
        let mut outputs = Vec::new();
        let messages = match self.reassembler.push(chunk) {
            Ok(m) => m,
            Err(e) => {
                warn!("dropping agent data: {e}");
                return (Vec::new(), outputs);
            }
        };
        for (ty, payload) in messages {
            match AgentMessage::decode(ty, &payload, self.encoding()) {
                Ok(msg) => self.handle(msg, &mut outputs),
                Err(e) => warn!(ty, "malformed agent message: {e}"),
            }
        }
        (self.flush(), outputs)
    }

    fn handle(&mut self, msg: AgentMessage, outputs: &mut Vec<AgentOutput>) {
        match &msg {
            AgentMessage::Clipboard { selection, data_type, data } => {
                debug!(selection, data_type, len = data.len(), "agent: clipboard data");
            }
            other => debug!(?other, "agent message"),
        }
        match msg {
            AgentMessage::AnnounceCapabilities { request, caps } => {
                debug!(?caps, "guest agent capabilities");
                self.guest_caps = Some(caps);
                if request {
                    self.queue(&AgentMessage::AnnounceCapabilities { request: false, caps: Self::our_caps() });
                }
                if let Some((w, h)) = self.pending_resize.take() {
                    self.request_resize(w, h);
                }
            }
            AgentMessage::ClipboardGrab { selection: sel, types } => {
                if sel != selection::CLIPBOARD {
                    return; // the primary selection has no equivalent on the client
                }
                self.offered = None;
                // Prefer text: rich content usually offers it alongside images.
                let wanted =
                    [clipboard_type::UTF8_TEXT, clipboard_type::IMAGE_PNG].into_iter().find(|t| types.contains(t));
                if let Some(data_type) = wanted {
                    self.queue(&AgentMessage::ClipboardRequest { selection: sel, data_type });
                }
            }
            AgentMessage::Clipboard { selection: sel, data_type, data } => {
                if sel != selection::CLIPBOARD || data.is_empty() {
                    return;
                }
                let content = match data_type {
                    clipboard_type::UTF8_TEXT => {
                        let text = String::from_utf8_lossy(&data);
                        let text = text.trim_end_matches('\0');
                        let text =
                            if self.has(cap::GUEST_LINEEND_CRLF) { text.replace("\r\n", "\n") } else { text.into() };
                        ClipboardContent { text: Some(text), png: None }
                    }
                    clipboard_type::IMAGE_PNG => ClipboardContent { text: None, png: Some(data) },
                    other => {
                        debug!(data_type = other, "ignoring clipboard data of unsupported type");
                        return;
                    }
                };
                outputs.push(AgentOutput::Clipboard(content));
            }
            AgentMessage::ClipboardRequest { selection: sel, data_type } => {
                let offered = self.offered.as_ref().filter(|_| sel == selection::CLIPBOARD);
                let mut data = match (offered, data_type) {
                    (Some(ClipboardContent { text: Some(text), .. }), clipboard_type::UTF8_TEXT) => {
                        let text =
                            if self.has(cap::GUEST_LINEEND_CRLF) { text.replace('\n', "\r\n") } else { text.clone() };
                        text.into_bytes()
                    }
                    (Some(ClipboardContent { png: Some(png), .. }), clipboard_type::IMAGE_PNG) => png.clone(),
                    _ => Vec::new(),
                };
                if self.guest_max_clipboard.is_some_and(|max| data.len() > max) {
                    warn!(len = data.len(), "clipboard content exceeds the guest's limit; not sent");
                    data.clear();
                }
                self.queue(&AgentMessage::Clipboard { selection: sel, data_type, data });
            }
            AgentMessage::MaxClipboard(max) => {
                // Negative means "no limit".
                self.guest_max_clipboard = usize::try_from(max).ok();
            }
            AgentMessage::ClipboardRelease { .. } => {}
            AgentMessage::Reply { msg_type, error } => {
                if error != 1 {
                    debug!(msg_type, error, "agent reported an error");
                }
            }
            other => debug!(?other, "ignoring agent message"),
        }
    }

    /// Announces local clipboard content to the guest; the data itself is
    /// sent when the guest requests a format.
    pub(crate) fn offer_clipboard(&mut self, content: ClipboardContent) -> Vec<ClientMsg> {
        if !self.connected || !self.has(cap::CLIPBOARD_BY_DEMAND) || content.is_empty() {
            return Vec::new();
        }
        let mut types = Vec::new();
        if content.text.is_some() {
            types.push(clipboard_type::UTF8_TEXT);
        }
        if content.png.is_some() {
            types.push(clipboard_type::IMAGE_PNG);
        }
        self.offered = Some(content);
        self.queue(&AgentMessage::ClipboardGrab { selection: selection::CLIPBOARD, types });
        self.flush()
    }

    /// Asks the guest to change its resolution.
    pub(crate) fn resize(&mut self, width: u32, height: u32) -> Vec<ClientMsg> {
        if !self.connected || self.guest_caps.is_none() {
            self.pending_resize = Some((width, height));
            return Vec::new();
        }
        self.request_resize(width, height);
        self.flush()
    }

    fn request_resize(&mut self, width: u32, height: u32) {
        if !self.has(cap::MONITORS_CONFIG) {
            debug!("guest agent cannot change monitor configuration");
            return;
        }
        let monitors = vec![MonConfig { width, height, depth: 32, x: 0, y: 0 }];
        self.queue(&AgentMessage::MonitorsConfig { flags: 0, monitors });
    }

    fn queue(&mut self, msg: &AgentMessage) {
        let bytes = msg.encode(self.encoding());
        self.outbox.extend(agent::chunks(&bytes).map(<[u8]>::to_vec));
    }

    /// Sends as many queued chunks as we have tokens for.
    fn flush(&mut self) -> Vec<ClientMsg> {
        let mut out = Vec::new();
        while self.connected && self.tokens > 0 {
            let Some(chunk) = self.outbox.pop_front() else { break };
            self.tokens -= 1;
            out.push(ClientMsg::AgentData(chunk));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent_data(msg: &ClientMsg) -> AgentMessage {
        let ClientMsg::AgentData(bytes) = msg else { panic!("expected agent data, got {msg:?}") };
        let mut re = Reassembler::new();
        let (ty, payload) = re.push(bytes).unwrap().remove(0);
        AgentMessage::decode(ty, &payload, Encoding { selection: true }).unwrap()
    }

    fn guest_caps(agent: &mut Agent, caps: &[u32]) {
        let announce = AgentMessage::AnnounceCapabilities { request: false, caps: Caps::with(caps) };
        agent.on_data(&announce.encode(Encoding::default()));
    }

    #[test]
    fn startup_and_token_flow() {
        let mut a = Agent::new();
        let out = a.on_connected(1);
        assert!(matches!(out[0], ClientMsg::AgentStart { .. }));
        assert!(matches!(agent_data(&out[1]), AgentMessage::AnnounceCapabilities { request: true, .. }));
        // no tokens left: the resize stays queued until the server grants more
        guest_caps(&mut a, &[cap::MONITORS_CONFIG, cap::CLIPBOARD_SELECTION]);
        assert!(a.resize(800, 600).is_empty());
        let out = a.on_tokens(5);
        assert_eq!(out.len(), 1);
        let AgentMessage::MonitorsConfig { monitors, .. } = agent_data(&out[0]) else { panic!() };
        assert_eq!((monitors[0].width, monitors[0].height), (800, 600));
    }

    #[test]
    fn resize_before_caps_is_deferred() {
        let mut a = Agent::new();
        a.on_connected(10);
        assert!(a.resize(1024, 768).is_empty());
        let announce = AgentMessage::AnnounceCapabilities { request: false, caps: Caps::with(&[cap::MONITORS_CONFIG]) };
        let (out, _) = a.on_data(&announce.encode(Encoding::default()));
        assert_eq!(out.len(), 1);
    }

    #[test]
    fn guest_clipboard_text_with_crlf() {
        let mut a = Agent::new();
        a.on_connected(10);
        guest_caps(&mut a, &[cap::CLIPBOARD_BY_DEMAND, cap::CLIPBOARD_SELECTION, cap::GUEST_LINEEND_CRLF]);
        let enc = Encoding { selection: true };
        let grab = AgentMessage::ClipboardGrab { selection: 0, types: vec![clipboard_type::UTF8_TEXT] };
        let (out, _) = a.on_data(&grab.encode(enc));
        assert!(matches!(agent_data(&out[0]), AgentMessage::ClipboardRequest { data_type: 1, .. }));
        let data = AgentMessage::Clipboard { selection: 0, data_type: 1, data: b"a\r\nb".to_vec() };
        let (_, outputs) = a.on_data(&data.encode(enc));
        let text = ClipboardContent { text: Some("a\nb".into()), png: None };
        assert_eq!(outputs, vec![AgentOutput::Clipboard(text)]);

        // local -> guest: offer, then answer the request with CRLF line ends
        let out = a.offer_clipboard(ClipboardContent { text: Some("x\ny".into()), png: None });
        assert!(matches!(agent_data(&out[0]), AgentMessage::ClipboardGrab { .. }));
        let req = AgentMessage::ClipboardRequest { selection: 0, data_type: 1 };
        let (out, _) = a.on_data(&req.encode(enc));
        let AgentMessage::Clipboard { data, .. } = agent_data(&out[0]) else { panic!() };
        assert_eq!(data, b"x\r\ny");
    }

    #[test]
    fn images_both_ways() {
        let mut a = Agent::new();
        a.on_connected(100);
        guest_caps(&mut a, &[cap::CLIPBOARD_BY_DEMAND, cap::CLIPBOARD_SELECTION]);
        let enc = Encoding { selection: true };

        // guest offers only an image: we ask for PNG and pass it on
        let grab = AgentMessage::ClipboardGrab { selection: 0, types: vec![clipboard_type::IMAGE_PNG] };
        let (out, _) = a.on_data(&grab.encode(enc));
        assert!(matches!(agent_data(&out[0]), AgentMessage::ClipboardRequest { data_type: 2, .. }));
        let png = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
        let data = AgentMessage::Clipboard { selection: 0, data_type: 2, data: png.clone() };
        let (_, outputs) = a.on_data(&data.encode(enc));
        assert_eq!(outputs, vec![AgentOutput::Clipboard(ClipboardContent { text: None, png: Some(png.clone()) })]);

        // guest offers text and image: text wins
        let grab = AgentMessage::ClipboardGrab { selection: 0, types: vec![2, 1] };
        let (out, _) = a.on_data(&grab.encode(enc));
        assert!(matches!(agent_data(&out[0]), AgentMessage::ClipboardRequest { data_type: 1, .. }));

        // we offer both; the guest picks the image
        let both = ClipboardContent { text: Some("t".into()), png: Some(png.clone()) };
        let out = a.offer_clipboard(both);
        let AgentMessage::ClipboardGrab { types, .. } = agent_data(&out[0]) else { panic!() };
        assert_eq!(types, vec![1, 2]);
        let req = AgentMessage::ClipboardRequest { selection: 0, data_type: 2 };
        let (out, _) = a.on_data(&req.encode(enc));
        let AgentMessage::Clipboard { data_type: 2, data, .. } = agent_data(&out[0]) else { panic!() };
        assert_eq!(data, png);
    }

    #[test]
    fn respects_guest_clipboard_limit() {
        let mut a = Agent::new();
        a.on_connected(100);
        guest_caps(&mut a, &[cap::CLIPBOARD_BY_DEMAND]);
        a.on_data(&AgentMessage::MaxClipboard(3).encode(Encoding::default()));
        a.offer_clipboard(ClipboardContent { text: Some("too long".into()), png: None });
        let req = AgentMessage::ClipboardRequest { selection: 0, data_type: 1 };
        let (out, _) = a.on_data(&req.encode(Encoding::default()));
        let ClientMsg::AgentData(bytes) = &out[0] else { panic!() };
        let (_, payload) = Reassembler::new().push(bytes).unwrap().remove(0);
        let AgentMessage::Clipboard { data, .. } = AgentMessage::decode(4, &payload, Encoding::default()).unwrap()
        else {
            panic!()
        };
        assert!(data.is_empty());
    }
}
