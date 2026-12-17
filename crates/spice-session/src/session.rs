//! Session setup and the public handle used by the UI.

use std::sync::{Arc, Mutex};

use spice_proto::caps::{self, Caps};
use spice_proto::consts::ChannelType;
use spice_proto::msg::inputs::MouseButton;
use spice_usbredir::DeviceId;
use tokio::sync::{mpsc, watch};

use crate::display::DisplayShared;
use crate::inputs::{InputCommand, LockKeys};
use crate::link::LinkParams;
use crate::main_channel::{self, MainCommand};
use crate::transport::Connector;
use crate::usb::{self, OpenDevice, UsbCommand};
use crate::{ClipboardContent, Config, EventSink, Result};

/// State shared by all channel tasks of a session.
pub(crate) struct Shared {
    /// Offer composite drawing on display channels (experimental).
    pub composite: bool,
    pub link: LinkParams,
    pub events: EventSink,
    pub display: Arc<DisplayShared>,
    pub shutdown: watch::Receiver<bool>,
    /// Handed to the inputs channel once it is linked.
    pub inputs_rx: Mutex<Option<mpsc::UnboundedReceiver<InputCommand>>>,
    pub usb: mpsc::UnboundedSender<UsbCommand>,
}

impl Shared {
    pub(crate) fn emit(&self, event: crate::SessionEvent) {
        (self.events)(event);
    }
}

/// Resolves once the session is shutting down.
pub(crate) async fn shutdown_signal(mut rx: watch::Receiver<bool>) {
    let _ = rx.wait_for(|stop| *stop).await;
}

/// Entry point for connecting to a SPICE server.
#[derive(Debug)]
pub struct Session;

impl Session {
    /// Links the main channel and starts the session in the background.
    ///
    /// Must be called within a Tokio runtime. Errors that prevent the session
    /// from starting (unreachable host, wrong password, TLS failure) are
    /// returned here; later failures are reported as
    /// [`SessionEvent::Disconnected`](crate::SessionEvent::Disconnected).
    pub async fn connect(config: Config, events: EventSink) -> Result<SessionHandle> {
        Self::connect_with_usb(config, events, Arc::new(spice_usbredir::open)).await
    }

    /// Like [`connect`](Self::connect), with another source of USB devices (for tests).
    #[doc(hidden)]
    pub async fn connect_with_usb(config: Config, events: EventSink, open_usb: OpenDevice) -> Result<SessionHandle> {
        config.validate()?;
        let link =
            LinkParams { connector: Connector::new(&config)?, password: config.password.clone().unwrap_or_default() };
        let main_caps = Caps::with(&[caps::main::AGENT_CONNECTED_TOKENS, caps::main::NAME_AND_UUID]);
        let main = link.open(0, ChannelType::Main, 0, main_caps).await?;

        let (main_tx, main_rx) = mpsc::unbounded_channel();
        let (inputs_tx, inputs_rx) = mpsc::unbounded_channel();
        let (usb_tx, usb_rx) = mpsc::unbounded_channel();
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let shared = Arc::new(Shared {
            composite: config.composite,
            link,
            events,
            display: Arc::new(DisplayShared::new()),
            shutdown: shutdown_rx,
            inputs_rx: Mutex::new(Some(inputs_rx)),
            usb: usb_tx.clone(),
        });
        tokio::spawn(usb::run(shared.clone(), open_usb, usb_rx));
        tokio::spawn(main_channel::run(shared, main, main_rx, shutdown_tx));
        Ok(SessionHandle { main: main_tx, inputs: inputs_tx, usb: usb_tx })
    }
}

/// Sends user input and requests into a running session. Cheap to clone;
/// all methods are non-blocking and silently ignored once the session ended.
#[derive(Debug, Clone)]
pub struct SessionHandle {
    main: mpsc::UnboundedSender<MainCommand>,
    inputs: mpsc::UnboundedSender<InputCommand>,
    usb: mpsc::UnboundedSender<UsbCommand>,
}

impl SessionHandle {
    /// Presses or releases a key given as a PC/XT set-1 scancode
    /// (`0x100 | code` for `0xE0`-prefixed keys).
    pub fn key(&self, scancode: u16, pressed: bool) {
        let _ = self.inputs.send(InputCommand::Key { scancode, pressed });
    }

    /// Absolute pointer position on `display` (client mouse mode).
    pub fn mouse_position(&self, display: u8, x: u32, y: u32, buttons: u16) {
        let _ = self.inputs.send(InputCommand::Position { display, x, y, buttons });
    }

    /// Relative pointer motion (server mouse mode).
    pub fn mouse_motion(&self, dx: i32, dy: i32, buttons: u16) {
        let _ = self.inputs.send(InputCommand::Motion { dx, dy, buttons });
    }

    /// Button press/release; `buttons` is the state mask *after* the change.
    pub fn mouse_button(&self, button: MouseButton, pressed: bool, buttons: u16) {
        let _ = self.inputs.send(InputCommand::Button { button, pressed, buttons });
    }

    /// Makes the guest's Caps/Num/Scroll Lock match the client's (`None`
    /// leaves a key alone). Call on connect and whenever the window gains
    /// focus, since lock keys may have been toggled in other applications.
    pub fn sync_lock_keys(&self, keys: LockKeys) {
        let _ = self.inputs.send(InputCommand::SyncLocks(keys));
    }

    /// Asks the guest (through its agent) to use this display resolution.
    pub fn resize(&self, width: u32, height: u32) {
        let _ = self.main.send(MainCommand::Resize { width, height });
    }

    /// Makes `content` the guest's clipboard content (the guest fetches the
    /// format it wants when something is pasted).
    pub fn clipboard_offer(&self, content: ClipboardContent) {
        if !content.is_empty() {
            let _ = self.main.send(MainCommand::ClipboardOffer(content));
        }
    }

    /// Makes a local USB device available to the guest. Answered by
    /// [`UsbEvent::Attached`](crate::UsbEvent::Attached) or
    /// [`UsbEvent::Detached`](crate::UsbEvent::Detached).
    pub fn usb_attach(&self, device: DeviceId) {
        let _ = self.usb.send(UsbCommand::Attach(device));
    }

    /// Takes a forwarded USB device back.
    pub fn usb_detach(&self, device: DeviceId) {
        let _ = self.usb.send(UsbCommand::Detach(device));
    }

    /// Ends the session.
    pub fn disconnect(&self) {
        let _ = self.main.send(MainCommand::Disconnect);
    }
}
