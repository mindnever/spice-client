//! The inputs channel: keyboard and mouse, with motion flow control.

use std::sync::Arc;

use spice_proto::consts::INPUT_MOTION_ACK_BUNCH;
use spice_proto::msg::inputs::{ClientMsg, MouseButton, ServerMsg, key_code};
use tracing::{debug, warn};

use crate::channel::{self, Sender};
use crate::link::LinkedChannel;
use crate::session::Shared;

/// Motion messages allowed in flight before we start coalescing.
const MAX_MOTION_IN_FLIGHT: u32 = INPUT_MOTION_ACK_BUNCH * 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InputCommand {
    Key { scancode: u16, pressed: bool },
    Position { display: u8, x: u32, y: u32, buttons: u16 },
    Motion { dx: i32, dy: i32, buttons: u16 },
    Button { button: MouseButton, pressed: bool, buttons: u16 },
}

pub(crate) async fn run(shared: Arc<Shared>, linked: LinkedChannel) {
    let Some(mut commands) = shared.inputs_rx.lock().expect("inputs lock").take() else {
        warn!("inputs channel opened twice; ignoring the second one");
        return;
    };
    let (tx, mut rx) = channel::spawn(linked, shared.shutdown.clone());
    let mut motion = MotionControl::new(tx.clone());
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { return };
                match ServerMsg::decode(msg.msg_type, &msg.body) {
                    Ok(ServerMsg::MouseMotionAck) => motion.ack(),
                    Ok(ServerMsg::Init { modifiers } | ServerMsg::KeyModifiers { modifiers }) => {
                        debug!(modifiers, "guest keyboard modifiers");
                    }
                    Ok(ServerMsg::Other(ty)) => debug!(ty, "ignoring inputs message"),
                    Err(e) => warn!("malformed inputs message: {e}"),
                }
            }
            cmd = commands.recv() => {
                let Some(cmd) = cmd else { return };
                match cmd {
                    InputCommand::Key { scancode, pressed } => {
                        let code = key_code(scancode, !pressed);
                        tx.send(&if pressed { ClientMsg::KeyDown(code) } else { ClientMsg::KeyUp(code) });
                    }
                    InputCommand::Position { .. } | InputCommand::Motion { .. } => motion.push(cmd),
                    InputCommand::Button { button, pressed, buttons } => {
                        // Deliver pending motion first so the click lands where the pointer is.
                        motion.flush_pending();
                        tx.send(&if pressed {
                            ClientMsg::MousePress { button, buttons }
                        } else {
                            ClientMsg::MouseRelease { button, buttons }
                        });
                    }
                }
            }
        }
    }
}

/// The server acks every [`INPUT_MOTION_ACK_BUNCH`] motion messages; while
/// too many are unacknowledged, positions are coalesced (latest wins) and
/// relative motions are accumulated.
#[derive(Debug)]
struct MotionControl {
    tx: Sender,
    in_flight: u32,
    pending: Option<InputCommand>,
}

impl MotionControl {
    fn new(tx: Sender) -> Self {
        Self { tx, in_flight: 0, pending: None }
    }

    fn push(&mut self, cmd: InputCommand) {
        self.pending = Some(match (self.pending.take(), cmd) {
            (Some(InputCommand::Motion { dx: pdx, dy: pdy, .. }), InputCommand::Motion { dx, dy, buttons }) => {
                InputCommand::Motion { dx: pdx.saturating_add(dx), dy: pdy.saturating_add(dy), buttons }
            }
            (_, cmd) => cmd,
        });
        if self.in_flight < MAX_MOTION_IN_FLIGHT {
            self.flush_pending();
        }
    }

    fn ack(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(INPUT_MOTION_ACK_BUNCH);
        self.flush_pending();
    }

    fn flush_pending(&mut self) {
        let msg = match self.pending.take() {
            Some(InputCommand::Position { display, x, y, buttons }) => {
                ClientMsg::MousePosition { x, y, buttons, display_id: display }
            }
            Some(InputCommand::Motion { dx, dy, buttons }) => ClientMsg::MouseMotion { dx, dy, buttons },
            _ => return,
        };
        self.tx.send(&msg);
        self.in_flight += 1;
    }
}
