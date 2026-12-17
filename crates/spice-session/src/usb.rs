//! USB redirection: runs a [`spice_usbredir::host`] for every forwarded device.
//!
//! The server announces one `usbredir` channel per device the virtual machine
//! can take. A channel is only linked while it is used; closing it makes the
//! virtual machine remove the device.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, mpsc as std_mpsc};
use std::time::Duration;

use spice_proto::caps::Caps;
use spice_proto::consts::ChannelType;
use spice_proto::msg::spicevmc::{Data, ServerMsg};
use spice_usbredir::host::{self, End, Event, Output};
use spice_usbredir::{DeviceId, UsbDevice, UsbError};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::JoinSet;
use tracing::{debug, info, warn};

use crate::channel::{self, Sender};
use crate::session::{Shared, shutdown_signal};
use crate::{SessionEvent, UsbEvent};

/// Messages from the server the host may have queued before we stop reading.
const MAX_QUEUED: usize = 16;
/// Time the server gets to notice that a channel was closed before we use it again.
const CHANNEL_REUSE_DELAY: Duration = Duration::from_millis(300);

/// Opens a local device; the callback is called when it is unplugged.
pub type OpenDevice =
    Arc<dyn Fn(DeviceId, Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn UsbDevice>, UsbError> + Send + Sync>;

#[derive(Debug)]
pub(crate) enum UsbCommand {
    /// The server announced this usbredir channel.
    Channel {
        session_id: u32,
        id: u8,
    },
    /// All channels were announced.
    Announced,
    Attach(DeviceId),
    Detach(DeviceId),
}

/// Handles USB requests until the session ends.
pub(crate) async fn run(shared: Arc<Shared>, open: OpenDevice, mut commands: mpsc::UnboundedReceiver<UsbCommand>) {
    let mut channels: Vec<u8> = Vec::new();
    // Least recently used first.
    let mut free: VecDeque<(u32, u8)> = VecDeque::new();
    let mut forwards: JoinSet<(DeviceId, (u32, u8), Option<String>)> = JoinSet::new();
    let mut stops: HashMap<DeviceId, watch::Sender<bool>> = HashMap::new();
    let shutdown = shutdown_signal(shared.shutdown.clone());
    tokio::pin!(shutdown);
    let emit = |event| shared.emit(SessionEvent::Usb(event));
    loop {
        let command = tokio::select! {
            () = &mut shutdown => break,
            Some(ended) = forwards.join_next() => {
                match ended {
                    Ok((device, channel, error)) => {
                        stops.remove(&device);
                        free.push_back(channel);
                        emit(UsbEvent::Detached { device, error });
                    }
                    Err(e) => warn!("USB redirection task failed: {e}"),
                }
                continue;
            }
            command = commands.recv() => command,
        };
        match command {
            Some(UsbCommand::Channel { session_id, id }) => {
                if !channels.contains(&id) {
                    channels.push(id);
                    free.push_back((session_id, id));
                }
            }
            Some(UsbCommand::Announced) => emit(UsbEvent::Channels { total: channels.len() }),
            Some(UsbCommand::Attach(device)) => {
                if stops.contains_key(&device) {
                    continue;
                }
                let Some(channel) = free.pop_front() else {
                    let error = if channels.is_empty() {
                        "the virtual machine has no USB redirection channels"
                    } else {
                        "all USB redirection channels of the virtual machine are in use"
                    };
                    emit(UsbEvent::Detached { device, error: Some(error.into()) });
                    continue;
                };
                let (stop, stopped) = watch::channel(false);
                stops.insert(device, stop);
                let (shared, open) = (shared.clone(), open.clone());
                forwards.spawn(async move {
                    let result = forward(&shared, open, device, channel, stopped).await;
                    (device, channel, result.err())
                });
            }
            Some(UsbCommand::Detach(device)) => {
                if let Some(stop) = stops.get(&device) {
                    let _ = stop.send(true);
                }
            }
            // The session handle is gone, but the session may still run.
            None => {
                shutdown.await;
                break;
            }
        }
    }
    for stop in stops.values() {
        let _ = stop.send(true);
    }
    while forwards.join_next().await.is_some() {}
}

/// Ends the host even if its task is cancelled (when the program quits).
struct StopOnDrop(std_mpsc::Sender<Event>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        let _ = self.0.send(Event::Stop);
    }
}

struct ChannelOutput(Sender);

impl Output for ChannelOutput {
    fn send(&self, bytes: Vec<u8>) {
        self.0.send(&Data(&bytes));
    }

    fn backlog(&self) -> usize {
        self.0.backlog()
    }
}

/// Forwards one device until it is stopped (`Ok`) or fails.
async fn forward(
    shared: &Arc<Shared>,
    open: OpenDevice,
    device: DeviceId,
    (session_id, channel): (u32, u8),
    stopped: watch::Receiver<bool>,
) -> Result<(), String> {
    let (events, host_events) = std_mpsc::channel();
    // Open the device first, so that the virtual machine never sees one that is in use.
    let unplugged = events.clone();
    let on_unplug = Arc::new(move || drop(unplugged.send(Event::Unplugged)));
    let opened = tokio::task::spawn_blocking(move || open(device, on_unplug))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    let linked = tokio::select! {
        () = shutdown_signal(stopped.clone()) => return Ok(()),
        linked = shared.link.open(session_id, ChannelType::UsbRedir, channel, Caps::new()) => {
            linked.map_err(|e| format!("could not open the USB channel: {e}"))?
        }
    };
    info!(id = channel, "usbredir channel linked");
    // Closes the channel once the host has sent everything.
    let (close, closed) = watch::channel(false);
    let (sender, mut incoming) = channel::spawn(linked, closed);
    let output = Box::new(ChannelOutput(sender));
    let completions = events.clone();
    let _stop = StopOnDrop(events.clone());
    let mut host = tokio::task::spawn_blocking(move || host::run(opened, output, completions, &host_events));
    shared.emit(SessionEvent::Usb(UsbEvent::Attached(device)));

    let queue = Arc::new(Semaphore::new(MAX_QUEUED));
    let receive = async {
        while let Some(message) = incoming.recv().await {
            let ServerMsg::Data(_) = ServerMsg::decode(message.msg_type, &message.body) else {
                return format!("unexpected message {} on the USB channel", message.msg_type);
            };
            let permit = queue.clone().acquire_owned().await.expect("the semaphore is never closed");
            if events.send(Event::Guest(message.body, Some(Box::new(permit)))).is_err() {
                // The host ended; its result tells why.
                std::future::pending::<()>().await;
            }
        }
        "the server closed the USB channel".to_owned()
    };
    let mut error = None;
    let end = tokio::select! {
        end = &mut host => Some(end),
        () = shutdown_signal(stopped) => None,
        e = receive => {
            error = Some(e);
            None
        }
    };
    let end = match end {
        Some(end) => end,
        None => {
            let _ = events.send(Event::Stop);
            host.await
        }
    };
    let _ = close.send(true);
    debug!(id = channel, ?end, "closing usbredir channel");
    if !*shared.shutdown.borrow() {
        tokio::time::sleep(CHANNEL_REUSE_DELAY).await;
    }
    match (end, error) {
        (_, Some(error)) => Err(error),
        (Ok(End::Stopped | End::Unplugged), None) => Ok(()),
        (Ok(End::Rejected), None) => Err("the virtual machine does not accept this device".into()),
        (Ok(End::Failed(error)), None) => Err(error),
        (Err(e), None) => Err(e.to_string()),
    }
}
