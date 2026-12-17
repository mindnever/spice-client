//! The redirection host: executes the guest's requests on a device.
//!
//! [`Host`] is a state machine driven by [`Event`]s and runs on one thread (see
//! [`run`]). Transfers complete on other threads, which only queue an event.

use std::any::Any;
use std::collections::VecDeque;
use std::sync::mpsc;

use tracing::{debug, info, warn};

use crate::device::{
    Buffer, Completion, Configuration, Endpoint, IsoBuffer, IsoCompletion, Setup, Speed, UsbDevice, UsbError,
};
use crate::proto::{
    Bulk, Codec, Control, DeviceConnect, EndpointEntry, InterfaceEntry, MAX_ENDPOINTS, MAX_INTERFACES, MAX_PACKET,
    Packet, Periodic, Side, Status,
};

const CONTROL: u8 = 0;
const ISOCHRONOUS: u8 = 1;
const BULK: u8 = 2;
const INTERRUPT: u8 = 3;

/// Transfers a guest may have outstanding, and their total size.
const MAX_TRANSFERS: usize = 1024;
const MAX_TRANSFER_BYTES: usize = 64 * 1024 * 1024;
/// Transfers kept queued on an interrupt IN endpoint.
const INTERRUPT_TRANSFERS: usize = 5;
/// Limits for isochronous streams (from the reference implementation).
const MAX_ISO_REQUESTS: usize = 16;
const MAX_ISO_PACKETS: usize = 32;
/// A stream that fails this often in a row is stopped.
const MAX_STREAM_ERRORS: u32 = 8;
/// Incoming stream data is dropped while this much output is waiting.
const MAX_BACKLOG: usize = 4 * 1024 * 1024;

/// Something for the host to handle.
#[derive(Debug)]
pub enum Event {
    /// Bytes from the guest. The second value is dropped once they were
    /// processed, so that callers can limit what they queue.
    Guest(Vec<u8>, Option<Box<dyn Any + Send>>),
    /// The device was unplugged.
    Unplugged,
    /// End the redirection.
    Stop,
    #[doc(hidden)]
    Done { token: u64, completion: Completion },
    #[doc(hidden)]
    IsoDone { token: u64, completion: IsoCompletion },
}

/// Where the host sends bytes for the guest.
pub trait Output: Send {
    fn send(&self, bytes: Vec<u8>);

    /// Bytes accepted by `send` but not yet on their way.
    fn backlog(&self) -> usize {
        0
    }
}

/// Why a redirection ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum End {
    /// `Event::Stop` was received, or all event senders are gone.
    Stopped,
    Unplugged,
    /// The virtual machine does not accept this device.
    Rejected,
    Failed(String),
}

/// Redirects `device` until the redirection ends; blocks the calling thread.
///
/// The device is released, and the guest told about it, before this returns.
pub fn run(
    device: Box<dyn UsbDevice>,
    output: Box<dyn Output>,
    events: mpsc::Sender<Event>,
    incoming: &mpsc::Receiver<Event>,
) -> End {
    let mut host = Host::new(device, output, events);
    let end = loop {
        // The host itself holds an event sender, so this never fails.
        let Ok(event) = incoming.recv() else { break End::Stopped };
        if let Err(end) = host.handle(event) {
            break end;
        }
    };
    host.finish(&end);
    end
}

/// A transfer requested by the guest.
#[derive(Debug)]
struct Transfer {
    token: u64,
    id: u64,
    request: Request,
    /// OUT data not yet transferred, kept to resume after an abort.
    out: Vec<u8>,
    /// Bytes transferred before an abort.
    before: usize,
    /// The guest cancelled it and was told so; ignore the result.
    cancelled: bool,
}

#[derive(Debug, Clone, Copy)]
enum Request {
    Control(Control),
    Bulk(Bulk),
    Interrupt(Periodic),
}

impl Request {
    fn endpoint(&self) -> u8 {
        match self {
            Self::Control(_) => 0,
            Self::Bulk(b) => b.endpoint,
            Self::Interrupt(p) => p.endpoint,
        }
    }

    fn is_in(&self) -> bool {
        match self {
            Self::Control(c) => c.is_in(),
            other => other.endpoint() & 0x80 != 0,
        }
    }

    fn length(&self) -> usize {
        match self {
            Self::Control(c) => usize::from(c.length),
            Self::Bulk(b) => b.length as usize,
            Self::Interrupt(p) => usize::from(p.length),
        }
    }

    fn response(&self, status: Status, length: usize, data: Vec<u8>) -> Packet {
        match *self {
            Self::Control(c) => Packet::Control(Control { status, length: length as u16, ..c }, data),
            Self::Bulk(b) => Packet::Bulk(Bulk { status, length: length as u32, ..b }, data),
            Self::Interrupt(p) => Packet::Interrupt(Periodic { status, length: length as u16, ..p }, data),
        }
    }
}

/// Data the host moves on its own between start and stop requests.
#[derive(Debug)]
struct Stream {
    kind: StreamKind,
    /// Tokens of the submitted requests.
    in_flight: VecDeque<u64>,
    /// Id of the next packet to the guest.
    next_id: u64,
    errors: u32,
}

#[derive(Debug)]
enum StreamKind {
    Interrupt,
    Iso {
        packets: usize,
        requests: usize,
        /// Received from the guest but not yet submitted (OUT).
        queue: VecDeque<Vec<u8>>,
        /// Enough data was buffered to start (OUT).
        running: bool,
    },
}

#[derive(Debug)]
struct EndpointState {
    kind: u8,
    interval: u8,
    interface: u8,
    max_packet_size: u16,
    /// Submitted to the device, oldest first.
    in_flight: VecDeque<Transfer>,
    /// Held back until an abort has finished.
    waiting: VecDeque<Transfer>,
    aborting: bool,
    stream: Option<Stream>,
}

impl EndpointState {
    fn new(kind: u8) -> Self {
        Self {
            kind,
            interval: 0,
            interface: 0,
            max_packet_size: 0,
            in_flight: VecDeque::new(),
            waiting: VecDeque::new(),
            aborting: false,
            stream: None,
        }
    }

    fn transfers(&self) -> impl Iterator<Item = &Transfer> {
        self.in_flight.iter().chain(&self.waiting)
    }
}

/// Position of an endpoint in `ep_info`.
fn index(address: u8) -> usize {
    usize::from((address & 0x80) >> 3 | address & 0x0f)
}

fn address(index: usize) -> u8 {
    ((index & 0x10) << 3 | index & 0x0f) as u8
}

/// Bytes per service interval. High-speed periodic endpoints can transfer up
/// to three packets.
fn max_packet_size(endpoint: &Endpoint, speed: Speed) -> u16 {
    let raw = endpoint.raw_max_packet_size;
    let packets = match raw >> 11 & 3 {
        extra @ 1..=2 if speed == Speed::High && endpoint.kind != BULK => extra + 1,
        _ => 1,
    };
    (raw & 0x7ff) * packets
}

struct Host {
    device: Box<dyn UsbDevice>,
    output: Box<dyn Output>,
    events: mpsc::Sender<Event>,
    codec: Codec,
    endpoints: Vec<EndpointState>,
    /// Active alternate settings that are not 0.
    alt_settings: Vec<(u8, u8)>,
    next_token: u64,
    /// The guest was told about the device.
    connected: bool,
    /// The device was used since it was opened or reset.
    dirty: bool,
}

type Flow = Result<(), End>;

impl Host {
    fn new(device: Box<dyn UsbDevice>, output: Box<dyn Output>, events: mpsc::Sender<Event>) -> Self {
        let mut host = Self {
            device,
            output,
            events,
            codec: Codec::new(Side::Guest),
            endpoints: Vec::new(),
            alt_settings: Vec::new(),
            next_token: 0,
            connected: false,
            dirty: false,
        };
        host.load_endpoints();
        host.send(0, &Codec::hello());
        host
    }

    fn send(&self, id: u64, packet: &Packet) {
        self.output.send(self.codec.encode(id, packet));
    }

    fn handle(&mut self, event: Event) -> Flow {
        match event {
            Event::Guest(bytes, _queued) => {
                self.codec.push(&bytes);
                loop {
                    match self.codec.next_packet() {
                        Ok(Some((id, packet))) => self.packet(id, packet)?,
                        Ok(None) => return Ok(()),
                        Err(e) => return Err(End::Failed(e.to_string())),
                    }
                }
            }
            Event::Done { token, completion } => self.transfer_done(token, completion),
            Event::IsoDone { token, completion } => self.iso_done(token, completion),
            Event::Unplugged => return Err(End::Unplugged),
            Event::Stop => return Err(End::Stopped),
        }
        Ok(())
    }

    /// Tells the guest that the device is gone.
    fn finish(&mut self, end: &End) {
        info!(device = self.device.info().name(), ?end, "USB redirection ended");
        if self.connected {
            self.send(0, &Packet::DeviceDisconnect);
        }
    }

    fn packet(&mut self, id: u64, packet: Packet) -> Flow {
        match packet {
            Packet::Hello { version, caps } => {
                if !self.connected {
                    debug!(version, caps, "usbredir peer");
                    self.connect();
                }
            }
            Packet::Reset => self.reset()?,
            Packet::SetConfiguration(value) => self.set_configuration(id, value),
            Packet::GetConfiguration => self.send_configuration(id, Status::Success),
            Packet::SetAltSetting { interface, alt } => self.set_alt_setting(id, interface, alt),
            Packet::GetAltSetting { interface } => {
                let known = self.configuration().is_some_and(|c| c.interfaces().contains(&interface));
                let status = if known { Status::Success } else { Status::Invalid };
                let alt = if known { self.alt_setting(interface) } else { 255 };
                self.send(id, &Packet::AltSettingStatus { status, interface, alt });
            }
            Packet::Control(control, data) => self.control(id, control, data),
            Packet::Bulk(bulk, data) => {
                if bulk.stream_id == 0 {
                    self.request(id, Request::Bulk(bulk), data, BULK);
                } else {
                    self.send(id, &Request::Bulk(bulk).response(Status::Invalid, 0, vec![]));
                }
            }
            Packet::Interrupt(p, data) if p.endpoint & 0x80 == 0 => {
                self.request(id, Request::Interrupt(p), data, INTERRUPT);
            }
            Packet::Interrupt(p, _) => warn!(endpoint = p.endpoint, "unexpected interrupt IN packet"),
            Packet::CancelDataPacket => self.cancel(id),
            Packet::StartInterruptReceiving { endpoint } => {
                let valid = endpoint & 0x80 != 0 && self.endpoint(endpoint).kind == INTERRUPT;
                let status = if valid { Status::Success } else { Status::Invalid };
                if valid {
                    self.start_stream(endpoint, StreamKind::Interrupt);
                }
                self.send(id, &Packet::InterruptReceivingStatus { status, endpoint });
            }
            Packet::StopInterruptReceiving { endpoint } => {
                self.stop_stream(endpoint);
                self.send(id, &Packet::InterruptReceivingStatus { status: Status::Success, endpoint });
            }
            Packet::StartIsoStream { endpoint, packets_per_urb, urbs } => {
                let (packets, requests) = (usize::from(packets_per_urb), usize::from(urbs));
                let valid = self.endpoint(endpoint).kind == ISOCHRONOUS
                    && (1..=MAX_ISO_PACKETS).contains(&packets)
                    && (1..=MAX_ISO_REQUESTS).contains(&requests);
                let status = if valid { Status::Success } else { Status::Invalid };
                self.send(id, &Packet::IsoStreamStatus { status, endpoint });
                if valid {
                    let queue = VecDeque::new();
                    self.start_stream(endpoint, StreamKind::Iso { packets, requests, queue, running: false });
                }
            }
            Packet::StopIsoStream { endpoint } => {
                self.stop_stream(endpoint);
                self.send(id, &Packet::IsoStreamStatus { status: Status::Success, endpoint });
            }
            Packet::Iso(p, data) => self.iso_out(id, p.endpoint, data),
            Packet::FilterReject => return Err(End::Rejected),
            Packet::FilterFilter(filter) => debug!(filter, "guest device filter"),
            Packet::DeviceDisconnectAck => {}
            Packet::DeviceConnect(_)
            | Packet::DeviceDisconnect
            | Packet::InterfaceInfo(_)
            | Packet::EpInfo(_)
            | Packet::ConfigurationStatus { .. }
            | Packet::AltSettingStatus { .. }
            | Packet::IsoStreamStatus { .. }
            | Packet::InterruptReceivingStatus { .. }
            | Packet::Other(_) => warn!(?packet, "unexpected usbredir packet"),
        }
        Ok(())
    }

    // ----- device, configuration and alternate settings ------------------------

    fn configuration(&self) -> Option<&Configuration> {
        self.device.configuration()
    }

    fn alt_setting(&self, interface: u8) -> u8 {
        self.alt_settings.iter().find(|(i, _)| *i == interface).map_or(0, |(_, alt)| *alt)
    }

    fn endpoint(&mut self, address: u8) -> &mut EndpointState {
        &mut self.endpoints[index(address)]
    }

    /// Rebuilds the endpoint table for the active settings. Transfers that were
    /// still in it are forgotten.
    fn load_endpoints(&mut self) {
        let mut table: Vec<_> =
            (0..MAX_ENDPOINTS).map(|i| EndpointState::new(if i & 15 == 0 { CONTROL } else { 255 })).collect();
        let speed = self.device.info().speed;
        if let Some(config) = self.configuration() {
            for interface in config.interfaces() {
                let Some(setting) = config.setting(interface, self.alt_setting(interface)) else { continue };
                for e in setting.endpoints.iter().filter(|e| e.address & 0x0f != 0) {
                    let state = &mut table[index(e.address)];
                    state.kind = e.kind;
                    state.interval = e.interval;
                    state.interface = interface;
                    state.max_packet_size = max_packet_size(e, speed);
                }
            }
        }
        // Control transfers do not depend on the configuration.
        if let Some(old) = self.endpoints.first_mut() {
            table[0] = std::mem::replace(old, EndpointState::new(CONTROL));
        }
        self.endpoints = table;
    }

    fn connect(&mut self) {
        self.send_interfaces_and_endpoints();
        let info = self.device.info();
        self.send(
            0,
            &Packet::DeviceConnect(DeviceConnect {
                speed: info.speed as u8,
                class: info.class,
                subclass: info.subclass,
                protocol: info.protocol,
                vendor_id: info.id.vendor_id,
                product_id: info.id.product_id,
                version_bcd: info.version_bcd,
            }),
        );
        self.connected = true;
    }

    fn send_interfaces_and_endpoints(&self) {
        let mut entries = Box::new([EndpointEntry::INVALID; MAX_ENDPOINTS]);
        for (entry, e) in entries.iter_mut().zip(&self.endpoints) {
            *entry = EndpointEntry {
                kind: e.kind,
                interval: e.interval,
                interface: e.interface,
                max_packet_size: e.max_packet_size,
            };
        }
        self.send(0, &Packet::EpInfo(entries));
        let mut list = Vec::new();
        if let Some(config) = self.configuration() {
            for number in config.interfaces().into_iter().take(MAX_INTERFACES) {
                if let Some(s) = config.setting(number, self.alt_setting(number)) {
                    let (class, subclass, protocol) = (s.class, s.subclass, s.protocol);
                    list.push(InterfaceEntry { number, class, subclass, protocol });
                }
            }
        }
        self.send(0, &Packet::InterfaceInfo(list));
    }

    /// Ends everything on an endpoint whose pipe is about to go away.
    fn clear_endpoint(&mut self, i: usize) {
        if self.endpoints[i].stream.is_some() {
            self.fail_stream(address(i), Status::Stall);
        }
        let e = &mut self.endpoints[i];
        if e.in_flight.is_empty() && e.waiting.is_empty() {
            return;
        }
        let transfers: Vec<_> = e.in_flight.drain(..).chain(e.waiting.drain(..)).collect();
        e.aborting = false;
        if address(i) == 0 {
            self.device.abort_control();
        } else {
            self.device.abort(address(i));
        }
        for t in transfers.iter().filter(|t| !t.cancelled) {
            self.send(t.id, &t.request.response(Status::Cancelled, 0, vec![]));
        }
    }

    fn reset(&mut self) -> Flow {
        // Guests reset a device when it is attached and often several times in
        // a row; a fresh device does not need it.
        if !self.dirty {
            debug!("skipping reset of an unused device");
            return Ok(());
        }
        for i in 0..MAX_ENDPOINTS {
            self.clear_endpoint(i);
        }
        debug!("resetting device");
        self.device.reset().map_err(|e| End::Failed(format!("the device was lost during a reset: {e}")))?;
        self.alt_settings.clear();
        self.load_endpoints();
        self.dirty = false;
        Ok(())
    }

    fn send_configuration(&self, id: u64, status: Status) {
        let configuration = self.configuration().map_or(0, |c| c.value);
        self.send(id, &Packet::ConfigurationStatus { status, configuration });
    }

    fn set_configuration(&mut self, id: u64, value: u8) {
        if self.configuration().map_or(0, |c| c.value) == value {
            self.send_configuration(id, Status::Success);
            return;
        }
        self.dirty = true;
        for i in 1..MAX_ENDPOINTS {
            self.clear_endpoint(i);
        }
        let result = self.device.set_configuration(value);
        self.alt_settings.clear();
        self.load_endpoints();
        self.send_interfaces_and_endpoints();
        if let Err(status) = result {
            warn!(value, ?status, "could not select the USB configuration");
        }
        self.send_configuration(id, result.err().unwrap_or(Status::Success));
    }

    fn set_alt_setting(&mut self, id: u64, interface: u8, alt: u8) {
        if self.configuration().and_then(|c| c.setting(interface, alt)).is_none() {
            let alt = self.alt_setting(interface);
            self.send(id, &Packet::AltSettingStatus { status: Status::Invalid, interface, alt });
            return;
        }
        self.dirty = true;
        for i in 1..MAX_ENDPOINTS {
            if self.endpoints[i].kind != 255 && self.endpoints[i].interface == interface {
                self.clear_endpoint(i);
            }
        }
        let status = match self.device.set_alt_setting(interface, alt) {
            Ok(()) => {
                self.alt_settings.retain(|(i, _)| *i != interface);
                self.alt_settings.push((interface, alt));
                self.reload_interface(interface);
                self.send_interfaces_and_endpoints();
                Status::Success
            }
            Err(status) => {
                warn!(interface, alt, ?status, "could not select the alternate setting");
                status
            }
        };
        let alt = self.alt_setting(interface);
        self.send(id, &Packet::AltSettingStatus { status, interface, alt });
    }

    /// Like `load_endpoints`, but keeps the state of other interfaces.
    fn reload_interface(&mut self, interface: u8) {
        let mut old = std::mem::take(&mut self.endpoints);
        self.load_endpoints();
        for (new, old) in self.endpoints.iter_mut().zip(&mut old) {
            if new.kind == CONTROL
                || (new.kind == old.kind && new.interface == old.interface && new.interface != interface)
            {
                std::mem::swap(new, old);
            }
        }
    }

    // ----- guest transfers -------------------------------------------------------

    fn control(&mut self, id: u64, control: Control, data: Vec<u8>) {
        let reject = |host: &Self, status| host.send(id, &Request::Control(control).response(status, 0, vec![]));
        // Only the default control endpoint is supported. Configurations and
        // alternate settings have their own packets.
        let sets_state = matches!((control.request_type, control.request), (0x00, 9) | (0x01, 11) | (0x00, 5));
        if control.endpoint & 0x7f != 0 || sets_state {
            return reject(self, Status::Invalid);
        }
        // CLEAR_FEATURE(ENDPOINT_HALT) must also reset our side's data toggle.
        if (control.request_type, control.request, control.value) == (0x02, 1, 0) {
            let endpoint = control.index as u8;
            if endpoint & 0x0f != 0 {
                if self.endpoint(endpoint).kind == 255 {
                    return reject(self, Status::Invalid);
                }
                self.dirty = true;
                let status = self.clear_halt(endpoint).err().unwrap_or(Status::Success);
                return reject(self, status);
            }
        }
        self.request(id, Request::Control(control), data, CONTROL);
    }

    /// Clears a halt. That aborts the endpoint's transfers, so they are
    /// cancelled first; the guest should not have any.
    fn clear_halt(&mut self, endpoint: u8) -> Result<(), Status> {
        let i = index(endpoint);
        if !self.endpoints[i].in_flight.is_empty() || !self.endpoints[i].waiting.is_empty() {
            self.clear_endpoint(i);
        }
        self.device.clear_halt(endpoint)
    }

    /// Checks a transfer and passes it to the device.
    fn request(&mut self, id: u64, request: Request, out: Vec<u8>, kind: u8) {
        let length = request.length();
        let (mut count, mut bytes) = (1, length);
        for t in self.endpoints.iter().flat_map(EndpointState::transfers) {
            count += 1;
            bytes += t.request.length();
        }
        let status = if self.endpoint(request.endpoint()).kind != kind || length > MAX_PACKET {
            Status::Invalid
        } else if count > MAX_TRANSFERS || bytes > MAX_TRANSFER_BYTES {
            warn!(count, bytes, "too many outstanding USB transfers");
            Status::IoError
        } else {
            Status::Success
        };
        if status != Status::Success {
            self.send(id, &request.response(status, 0, vec![]));
            return;
        }
        // Reading descriptors does not change the device.
        self.dirty |= !matches!(request, Request::Control(c) if c.request_type & 0xe0 == 0x80);
        let transfer = Transfer { token: 0, id, request, out, before: 0, cancelled: false };
        let e = self.endpoint(request.endpoint());
        if e.aborting {
            e.waiting.push_back(transfer);
        } else {
            self.submit(transfer);
        }
    }

    fn token(&mut self) -> u64 {
        self.next_token += 1;
        self.next_token
    }

    fn submit(&mut self, mut transfer: Transfer) {
        let token = self.token();
        transfer.token = token;
        let request = transfer.request;
        let buffer = if request.is_in() { Buffer::In(request.length()) } else { Buffer::Out(transfer.out.clone()) };
        // Queue it first: the device may report a failure immediately.
        self.endpoint(request.endpoint()).in_flight.push_back(transfer);
        let events = self.events.clone();
        let done = Box::new(move |completion| {
            let _ = events.send(Event::Done { token, completion });
        });
        match request {
            Request::Control(c) => {
                let (request_type, request) = (c.request_type, c.request);
                let setup = Setup { request_type, request, value: c.value, index: c.index, length: c.length };
                self.device.control(setup, buffer, done);
            }
            _ => self.device.submit(request.endpoint(), buffer, done),
        }
    }

    /// Cancels the transfer with this id, if it has not finished yet.
    ///
    /// Devices can only abort all transfers of an endpoint, so the others are
    /// submitted again once the abort is complete.
    fn cancel(&mut self, id: u64) {
        let matches = |t: &Transfer| t.id == id && !t.cancelled;
        let Some(i) = self.endpoints.iter().position(|e| e.transfers().any(matches)) else { return };
        let e = &mut self.endpoints[i];
        let request = if let Some(p) = e.waiting.iter().position(matches) {
            e.waiting.remove(p).expect("position is valid").request
        } else {
            let alone = e.in_flight.len() == 1;
            let t = e.in_flight.iter_mut().find(|t| matches(t)).expect("found above");
            t.cancelled = true;
            let request = t.request;
            if i != 0 {
                if !e.aborting {
                    e.aborting = true;
                    self.device.abort(address(i));
                }
            } else if alone {
                // Repeating other control requests could have side effects,
                // so they are never aborted; this one then just finishes.
                self.device.abort_control();
            }
            request
        };
        self.send(id, &request.response(Status::Cancelled, 0, vec![]));
    }

    fn transfer_done(&mut self, token: u64, completion: Completion) {
        let find = |e: &EndpointState| e.in_flight.iter().position(|t| t.token == token);
        if let Some((i, p)) = self.endpoints.iter().enumerate().find_map(|(i, e)| Some((i, find(e)?))) {
            let transfer = self.endpoints[i].in_flight.remove(p).expect("position is valid");
            self.guest_transfer_done(i, transfer, completion);
        } else if let Some(i) = self.stream_of(token) {
            self.interrupt_received(address(i), token, completion);
        }
        // Otherwise the transfer was forgotten by `clear_endpoint` or `stop_stream`.
    }

    fn guest_transfer_done(&mut self, i: usize, mut t: Transfer, completion: Completion) {
        let e = &mut self.endpoints[i];
        if t.cancelled {
            // The guest already has its answer.
        } else if e.aborting && completion.status == Status::Cancelled && (completion.actual == 0 || !t.request.is_in())
        {
            // Only aborted because of another transfer; resume it. Received
            // data, however, is delivered as a short transfer.
            t.out.drain(..completion.actual.min(t.out.len()));
            t.before += completion.actual;
            // Survivors complete in order, and belong before newer requests.
            let resumed = e.waiting.iter().take_while(|w| w.token != 0).count();
            e.waiting.insert(resumed, t);
        } else {
            let status = match completion.status {
                Status::Cancelled if e.aborting => Status::Success,
                status => status,
            };
            let length = (t.before + completion.actual).min(t.request.length());
            let mut data = completion.data;
            data.truncate(length);
            let length = if t.request.is_in() { data.len() } else { length };
            self.send(t.id, &t.request.response(status, length, data));
        }
        let e = &mut self.endpoints[i];
        if e.aborting && e.in_flight.is_empty() {
            e.aborting = false;
            for transfer in std::mem::take(&mut e.waiting) {
                self.submit(transfer);
            }
        }
    }

    // ----- streams ---------------------------------------------------------------

    fn stream_of(&self, token: u64) -> Option<usize> {
        self.endpoints.iter().position(|e| e.stream.as_ref().is_some_and(|s| s.in_flight.contains(&token)))
    }

    fn start_stream(&mut self, endpoint: u8, kind: StreamKind) {
        self.stop_stream(endpoint);
        self.dirty = true;
        let count = match &kind {
            StreamKind::Interrupt => INTERRUPT_TRANSFERS,
            StreamKind::Iso { requests, .. } if endpoint & 0x80 != 0 => *requests,
            StreamKind::Iso { .. } => 0, // starts once enough data arrived
        };
        self.endpoint(endpoint).stream = Some(Stream { kind, in_flight: VecDeque::new(), next_id: 0, errors: 0 });
        for _ in 0..count {
            self.receive(endpoint);
        }
    }

    /// Stops a stream; its outstanding requests are forgotten.
    fn stop_stream(&mut self, endpoint: u8) {
        if self.endpoint(endpoint).stream.take().is_some_and(|s| !s.in_flight.is_empty()) {
            self.device.abort(endpoint);
        }
    }

    /// Stops a stream and tells the guest that this was not its doing.
    fn fail_stream(&mut self, endpoint: u8, status: Status) {
        let is_iso = self.endpoint(endpoint).kind == ISOCHRONOUS;
        self.stop_stream(endpoint);
        self.send(
            0,
            &if is_iso {
                Packet::IsoStreamStatus { status, endpoint }
            } else {
                Packet::InterruptReceivingStatus { status, endpoint }
            },
        );
    }

    /// Submits the next request of an IN stream.
    fn receive(&mut self, endpoint: u8) {
        let token = self.token();
        let events = self.events.clone();
        let e = self.endpoint(endpoint);
        let size = usize::from(e.max_packet_size);
        let Some(stream) = &mut e.stream else { return };
        stream.in_flight.push_back(token);
        match stream.kind {
            StreamKind::Interrupt => {
                let done = Box::new(move |completion| {
                    let _ = events.send(Event::Done { token, completion });
                });
                self.device.submit(endpoint, Buffer::In(size), done);
            }
            StreamKind::Iso { packets, .. } => {
                let done = Box::new(move |completion| {
                    let _ = events.send(Event::IsoDone { token, completion });
                });
                self.device.submit_iso(endpoint, IsoBuffer::In { packets, size }, done);
            }
        }
    }

    /// Sends one received stream packet, unless the connection cannot keep up.
    fn send_stream_packet(&mut self, endpoint: u8, status: Status, data: Vec<u8>) {
        let backlog = self.output.backlog();
        let e = self.endpoint(endpoint);
        let is_iso = e.kind == ISOCHRONOUS;
        let Some(stream) = &mut e.stream else { return };
        let id = stream.next_id;
        stream.next_id += 1;
        if backlog > MAX_BACKLOG {
            debug!(endpoint, id, backlog, "connection too slow, dropping USB data");
            return;
        }
        let header = Periodic { endpoint, status, length: data.len() as u16 };
        self.send(id, &if is_iso { Packet::Iso(header, data) } else { Packet::Interrupt(header, data) });
    }

    /// Records a request's outcome. Returns whether the stream goes on; after
    /// a stall it was restarted from scratch.
    fn stream_continues(&mut self, endpoint: u8, status: Status) -> bool {
        let Some(stream) = &mut self.endpoint(endpoint).stream else { return false };
        if status == Status::Success {
            stream.errors = 0;
            return true;
        }
        stream.errors += 1;
        let errors = stream.errors;
        if errors >= MAX_STREAM_ERRORS {
            warn!(endpoint, ?status, "stopping USB stream after repeated errors");
            self.fail_stream(endpoint, Status::Stall);
            return false;
        }
        if status != Status::Stall {
            return true;
        }
        let Some(stream) = self.endpoint(endpoint).stream.take() else { return false };
        self.device.abort(endpoint);
        if self.device.clear_halt(endpoint).is_err() {
            self.endpoint(endpoint).stream = Some(stream);
            self.fail_stream(endpoint, Status::Stall);
            return false;
        }
        let kind = match stream.kind {
            StreamKind::Iso { packets, requests, .. } => {
                StreamKind::Iso { packets, requests, queue: VecDeque::new(), running: false }
            }
            StreamKind::Interrupt => StreamKind::Interrupt,
        };
        self.start_stream(endpoint, kind);
        if let Some(stream) = &mut self.endpoint(endpoint).stream {
            stream.errors = errors;
        }
        false
    }

    fn remove_token(&mut self, endpoint: u8, token: u64) {
        if let Some(stream) = &mut self.endpoint(endpoint).stream {
            stream.in_flight.retain(|t| *t != token);
        }
    }

    fn interrupt_received(&mut self, endpoint: u8, token: u64, completion: Completion) {
        self.remove_token(endpoint, token);
        if !self.stream_continues(endpoint, completion.status) {
            return;
        }
        let data = if completion.status == Status::Success { completion.data } else { vec![] };
        self.send_stream_packet(endpoint, completion.status, data);
        self.receive(endpoint);
    }

    fn iso_done(&mut self, token: u64, completion: IsoCompletion) {
        let Some(i) = self.stream_of(token) else { return };
        let endpoint = address(i);
        self.remove_token(endpoint, token);
        if !self.stream_continues(endpoint, completion.status) {
            return;
        }
        if endpoint & 0x80 != 0 {
            for (status, data) in completion.packets {
                // Lost packets are normal; the guest sees an empty one.
                self.send_stream_packet(endpoint, status, data);
            }
            self.receive(endpoint);
            return;
        }
        let Some(Stream { kind: StreamKind::Iso { running, .. }, in_flight, .. }) = &mut self.endpoint(endpoint).stream
        else {
            return;
        };
        if in_flight.is_empty() {
            debug!(endpoint, "isochronous output ran dry, buffering again");
            *running = false;
        }
        self.submit_iso_out(endpoint);
    }

    /// Buffers a packet for an isochronous OUT stream.
    fn iso_out(&mut self, id: u64, endpoint: u8, data: Vec<u8>) {
        let e = self.endpoint(endpoint);
        let fits = data.len() <= usize::from(e.max_packet_size);
        match &mut e.stream {
            Some(Stream { kind: StreamKind::Iso { packets, requests, queue, .. }, in_flight, .. })
                if endpoint & 0x80 == 0 && fits =>
            {
                let capacity = *packets * *requests;
                if queue.len() + in_flight.len() * *packets >= capacity {
                    // The guest sends faster than the device plays: go back to
                    // a half-full buffer instead of dropping single packets.
                    debug!(endpoint, "isochronous output buffer is full, dropping data");
                    queue.truncate((capacity / 2).saturating_sub(in_flight.len() * *packets));
                }
                queue.push_back(data);
                self.submit_iso_out(endpoint);
            }
            _ => self.send(id, &Packet::IsoStreamStatus { status: Status::Invalid, endpoint }),
        }
    }

    /// Submits the complete requests in an OUT stream's buffer. The stream
    /// starts when the buffer is half full.
    fn submit_iso_out(&mut self, endpoint: u8) {
        loop {
            let token = self.token();
            let events = self.events.clone();
            let Some(Stream { kind: StreamKind::Iso { packets, requests, queue, running }, in_flight, .. }) =
                &mut self.endpoint(endpoint).stream
            else {
                return;
            };
            *running |= queue.len() >= (*packets * *requests / 2).max(*packets);
            if !*running || queue.len() < *packets || in_flight.len() >= *requests {
                return;
            }
            let data = queue.drain(..*packets).collect();
            in_flight.push_back(token);
            let done = Box::new(move |completion| {
                let _ = events.send(Event::IsoDone { token, completion });
            });
            self.device.submit_iso(endpoint, IsoBuffer::Out(data), done);
        }
    }
}

impl From<UsbError> for End {
    fn from(e: UsbError) -> Self {
        Self::Failed(e.to_string())
    }
}

#[cfg(test)]
mod tests;
