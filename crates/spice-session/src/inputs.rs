//! The inputs channel: keyboard and mouse, with motion flow control.

use std::sync::Arc;

use spice_proto::consts::INPUT_MOTION_ACK_BUNCH;
use spice_proto::msg::inputs::{ClientMsg, MouseButton, ServerMsg, key_code, modifiers};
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
    SyncLocks(LockKeys),
}

/// Desired state of the keyboard lock keys; `None` leaves a key as it is
/// in the guest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct LockKeys {
    pub caps_lock: Option<bool>,
    pub num_lock: Option<bool>,
    pub scroll_lock: Option<bool>,
}

impl LockKeys {
    /// The guest modifier mask with the requested keys applied.
    fn apply_to(self, mut mask: u16) -> u16 {
        for (wanted, bit) in [
            (self.caps_lock, modifiers::CAPS_LOCK),
            (self.num_lock, modifiers::NUM_LOCK),
            (self.scroll_lock, modifiers::SCROLL_LOCK),
        ] {
            match wanted {
                Some(true) => mask |= bit,
                Some(false) => mask &= !bit,
                None => {}
            }
        }
        mask
    }
}

/// Keeps the guest's lock keys in line with the client's. The guest's state
/// is reported by the server (inputs `INIT` and `KEY_MODIFIERS`); a request
/// made before that is kept until the state is known.
#[derive(Debug, Default)]
struct LockSync {
    guest: Option<u16>,
    wanted: Option<LockKeys>,
}

impl LockSync {
    /// Records the guest's state; returns a `KEY_MODIFIERS` mask to send, if any.
    fn guest_state(&mut self, mask: u16) -> Option<u16> {
        self.guest = Some(mask);
        self.apply()
    }

    fn request(&mut self, keys: LockKeys) -> Option<u16> {
        self.wanted = Some(keys);
        self.apply()
    }

    fn apply(&mut self) -> Option<u16> {
        let guest = self.guest?;
        let target = self.wanted.take()?.apply_to(guest);
        (target != guest).then_some(target)
    }
}

pub(crate) async fn run(shared: Arc<Shared>, linked: LinkedChannel) {
    let Some(mut commands) = shared.inputs_rx.lock().expect("inputs lock").take() else {
        warn!("inputs channel opened twice; ignoring the second one");
        return;
    };
    let (tx, mut rx) = channel::spawn(linked, shared.shutdown.clone());
    let mut motion = MotionControl::new(tx.clone());
    let mut locks = LockSync::default();
    loop {
        tokio::select! {
            msg = rx.recv() => {
                let Some(msg) = msg else { return };
                match ServerMsg::decode(msg.msg_type, &msg.body) {
                    Ok(ServerMsg::MouseMotionAck) => motion.ack(),
                    Ok(ServerMsg::Init { modifiers } | ServerMsg::KeyModifiers { modifiers }) => {
                        debug!(modifiers, "guest keyboard modifiers");
                        if let Some(mask) = locks.guest_state(modifiers) {
                            tx.send(&ClientMsg::KeyModifiers(mask));
                        }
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
                    InputCommand::SyncLocks(keys) => {
                        if let Some(mask) = locks.request(keys) {
                            debug!(mask, "syncing guest lock keys");
                            tx.send(&ClientMsg::KeyModifiers(mask));
                        }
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
        tracing::trace!(in_flight = self.in_flight, "motion ack");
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

#[cfg(test)]
mod tests {
    use super::*;

    const CAPS: u16 = modifiers::CAPS_LOCK;
    const NUM: u16 = modifiers::NUM_LOCK;

    #[test]
    fn request_waits_for_guest_state() {
        let mut sync = LockSync::default();
        assert_eq!(sync.request(LockKeys { caps_lock: Some(true), ..Default::default() }), None);
        // guest reports caps off, num on: caps gets turned on, num untouched
        assert_eq!(sync.guest_state(NUM), Some(NUM | CAPS));
        // the server echoes the new state; nothing more to send
        assert_eq!(sync.guest_state(NUM | CAPS), None);
    }

    #[test]
    fn nothing_sent_when_already_in_sync() {
        let mut sync = LockSync::default();
        sync.guest_state(CAPS);
        let keys = LockKeys { caps_lock: Some(true), num_lock: Some(false), scroll_lock: None };
        assert_eq!(sync.request(keys), None);
        assert_eq!(sync.request(LockKeys { num_lock: Some(true), ..keys }), Some(CAPS | NUM));
    }
}
