//! Drives the host with a scripted device and plays the guest's side.

use std::sync::{Arc, Mutex};

use super::*;
use crate::device::{DeviceId, DeviceInfo, Done, IsoDone};

/// Configuration 1: interface 0 with bulk IN 0x81, bulk OUT 0x02 and interrupt
/// IN 0x83; interface 1 is empty in alt 0 and has isochronous IN 0x84 and OUT
/// 0x05 in alt 1.
const DESCRIPTOR: &[u8] = &[
    9, 2, 0, 0, 2, 1, 0, 0x80, 50, //
    9, 4, 0, 0, 3, 0xff, 0, 0, 0, //
    7, 5, 0x81, 2, 0, 2, 0, //
    7, 5, 0x02, 2, 0, 2, 0, //
    7, 5, 0x83, 3, 8, 0, 4, //
    9, 4, 1, 0, 0, 1, 2, 0, 0, //
    9, 4, 1, 1, 2, 1, 2, 0, 0, //
    7, 5, 0x84, 1, 0x00, 0x14, 1, //
    7, 5, 0x05, 1, 0x40, 0x00, 1, //
];

#[derive(Default)]
struct State {
    /// What was asked of the device, as text.
    log: Vec<String>,
    /// Submitted, unfinished transfers in order.
    transfers: Vec<(u8, Buffer, Done)>,
    iso: Vec<(u8, IsoBuffer, IsoDone)>,
    fail_reset: bool,
    fail_clear_halt: bool,
}

struct Fake {
    info: DeviceInfo,
    config: Configuration,
    state: Arc<Mutex<State>>,
}

impl Fake {
    fn log(&self, text: String) {
        self.state.lock().unwrap().log.push(text);
    }
}

impl UsbDevice for Fake {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }
    fn configuration(&self) -> Option<&Configuration> {
        Some(&self.config)
    }
    fn set_configuration(&mut self, value: u8) -> Result<(), Status> {
        self.log(format!("configuration {value}"));
        if value != 2 {
            return Err(Status::Stall);
        }
        self.config = Configuration { value, settings: vec![] };
        Ok(())
    }
    fn set_alt_setting(&mut self, interface: u8, alt: u8) -> Result<(), Status> {
        self.log(format!("alt {interface} {alt}"));
        Ok(())
    }
    fn control(&mut self, setup: Setup, buffer: Buffer, done: Done) {
        self.log(format!("control {:02x} {:02x}", setup.request_type, setup.request));
        self.state.lock().unwrap().transfers.push((0, buffer, done));
    }
    fn abort_control(&mut self) {
        self.log("abort control".into());
    }
    fn submit(&mut self, endpoint: u8, buffer: Buffer, done: Done) {
        self.state.lock().unwrap().transfers.push((endpoint, buffer, done));
    }
    fn submit_iso(&mut self, endpoint: u8, buffer: IsoBuffer, done: IsoDone) {
        self.state.lock().unwrap().iso.push((endpoint, buffer, done));
    }
    fn abort(&mut self, endpoint: u8) {
        self.log(format!("abort {endpoint:02x}"));
    }
    fn clear_halt(&mut self, endpoint: u8) -> Result<(), Status> {
        self.log(format!("clear halt {endpoint:02x}"));
        if self.state.lock().unwrap().fail_clear_halt { Err(Status::IoError) } else { Ok(()) }
    }
    fn reset(&mut self) -> Result<(), UsbError> {
        self.log("reset".into());
        if self.state.lock().unwrap().fail_reset { Err(UsbError::NotFound) } else { Ok(()) }
    }
}

#[derive(Clone, Default)]
struct Wire {
    bytes: Arc<Mutex<Vec<u8>>>,
    backlog: Arc<Mutex<usize>>,
}

impl Output for Wire {
    fn send(&self, bytes: Vec<u8>) {
        self.bytes.lock().unwrap().extend(bytes);
    }
    fn backlog(&self) -> usize {
        *self.backlog.lock().unwrap()
    }
}

struct Bench {
    host: Host,
    incoming: mpsc::Receiver<Event>,
    state: Arc<Mutex<State>>,
    wire: Wire,
    guest: Codec,
}

impl Bench {
    /// A host that has not heard from the guest yet.
    fn unconnected() -> Self {
        let state = Arc::<Mutex<State>>::default();
        let info = DeviceInfo {
            id: DeviceId { location: 1, vendor_id: 0x1234, product_id: 0x5678 },
            manufacturer: None,
            product: Some("Fake".into()),
            serial: None,
            speed: Speed::High,
            version_bcd: 0x0102,
            class: 0,
            subclass: 0,
            protocol: 0,
            interface_classes: vec![],
        };
        let config = Configuration::parse(DESCRIPTOR).unwrap();
        let wire = Wire::default();
        let (events, incoming) = mpsc::channel();
        let device = Box::new(Fake { info, config, state: state.clone() });
        let host = Host::new(device, Box::new(wire.clone()), events);
        Self { host, incoming, state, wire, guest: Codec::new(Side::Host) }
    }

    fn new() -> Self {
        let mut b = Self::unconnected();
        b.received();
        b.send(0, Codec::hello());
        b.received();
        b
    }

    fn try_send(&mut self, id: u64, packet: &Packet) -> Flow {
        let bytes = self.guest.encode(id, packet);
        self.host.handle(Event::Guest(bytes, None))
    }

    fn send(&mut self, id: u64, packet: Packet) {
        self.try_send(id, &packet).unwrap();
    }

    /// Packets the guest got since the last call.
    fn received(&mut self) -> Vec<(u64, Packet)> {
        let bytes = std::mem::take(&mut *self.wire.bytes.lock().unwrap());
        self.guest.push(&bytes);
        std::iter::from_fn(|| self.guest.next_packet().unwrap()).collect()
    }

    fn log(&self) -> Vec<String> {
        std::mem::take(&mut self.state.lock().unwrap().log)
    }

    fn pending(&self) -> Vec<(u8, Buffer)> {
        self.state.lock().unwrap().transfers.iter().map(|(e, b, _)| (*e, b.clone())).collect()
    }

    fn deliver(&mut self) {
        while let Ok(event) = self.incoming.try_recv() {
            self.host.handle(event).unwrap();
        }
    }

    /// Finishes the oldest transfer of `endpoint`.
    fn finish(&mut self, endpoint: u8, status: Status, data: &[u8], actual: usize) {
        let done = {
            let mut s = self.state.lock().unwrap();
            let i = s.transfers.iter().position(|t| t.0 == endpoint).expect("a pending transfer");
            s.transfers.remove(i).2
        };
        done(Completion { status, data: data.to_vec(), actual });
        self.deliver();
    }
}

fn bulk(endpoint: u8, length: u32) -> Bulk {
    Bulk { endpoint, status: Status::Success, length, stream_id: 0 }
}

fn bulk_in(length: u32) -> Packet {
    Packet::Bulk(bulk(0x81, length), vec![])
}

fn bulk_out(data: &[u8]) -> Packet {
    Packet::Bulk(bulk(0x02, data.len() as u32), data.to_vec())
}

fn control(request_type: u8, request: u8, index: u16, length: u16) -> Control {
    Control { endpoint: request_type & 0x80, request, request_type, status: Status::Success, value: 0, index, length }
}

#[test]
fn announces_the_device_after_the_hello() {
    let mut b = Bench::unconnected();
    assert!(matches!(&b.received()[..], [(0, Packet::Hello { .. })]));
    b.send(0, Codec::hello());
    let packets = b.received();
    let [(0, Packet::EpInfo(eps)), (0, Packet::InterfaceInfo(ifs)), (0, Packet::DeviceConnect(d))] = &packets[..]
    else {
        panic!("{packets:?}");
    };
    assert_eq!((eps[0].kind, eps[16].kind, eps[1].kind), (CONTROL, CONTROL, 255));
    assert_eq!((eps[17].kind, eps[17].max_packet_size), (BULK, 512));
    assert_eq!((eps[19].kind, eps[19].max_packet_size, eps[19].interval), (INTERRUPT, 8, 4));
    assert_eq!(eps[20].kind, 255, "only in alternate setting 1");
    assert_eq!(ifs.iter().map(|i| i.number).collect::<Vec<_>>(), [0, 1]);
    assert_eq!((d.speed, d.vendor_id, d.version_bcd), (2, 0x1234, 0x0102));
}

#[test]
fn control_transfers() {
    let mut b = Bench::new();
    let get = control(0x80, 6, 0, 18);
    b.send(5, Packet::Control(get, vec![]));
    assert_eq!(b.pending(), [(0, Buffer::In(18))]);
    b.finish(0, Status::Success, &[1, 2, 3], 3);
    assert_eq!(b.received(), [(5, Packet::Control(Control { length: 3, ..get }, vec![1, 2, 3]))]);

    let set = control(0x40, 9, 0, 2);
    b.send(6, Packet::Control(set, vec![7, 8]));
    assert_eq!(b.pending(), [(0, Buffer::Out(vec![7, 8]))]);
    b.finish(0, Status::Stall, &[], 0);
    assert_eq!(b.received(), [(6, Packet::Control(Control { length: 0, status: Status::Stall, ..set }, vec![]))]);

    // SET_CONFIGURATION must use its own packet
    b.send(7, Packet::Control(control(0x00, 9, 0, 0), vec![]));
    assert!(matches!(b.received()[..], [(7, Packet::Control(Control { status: Status::Invalid, .. }, _))]));
    assert!(b.pending().is_empty());
}

#[test]
fn bulk_transfers() {
    let mut b = Bench::new();
    b.send(1, bulk_in(512));
    b.send(2, bulk_out(&[9; 600]));
    b.finish(0x02, Status::Success, &[], 600);
    b.finish(0x81, Status::Success, &[4; 10], 10);
    assert_eq!(
        b.received(),
        [(2, Packet::Bulk(bulk(0x02, 600), vec![])), (1, Packet::Bulk(bulk(0x81, 10), vec![4; 10]))]
    );
    // wrong kind of endpoint, unknown endpoint, too large
    b.send(3, Packet::Bulk(bulk(0x83, 8), vec![]));
    b.send(4, Packet::Bulk(bulk(0x8f, 8), vec![]));
    b.send(5, bulk_in(MAX_PACKET as u32 + 1));
    for (_, p) in b.received() {
        assert!(matches!(p, Packet::Bulk(Bulk { status: Status::Invalid, length: 0, .. }, _)), "{p:?}");
    }
    assert!(b.pending().is_empty());
}

#[test]
fn outstanding_transfers_are_limited() {
    let mut b = Bench::new();
    for id in 0..6 {
        b.send(id, bulk_in(MAX_PACKET as u32));
    }
    assert_eq!(b.pending().len(), 4);
    assert!(matches!(b.received()[..], [(4, Packet::Bulk(Bulk { status: Status::IoError, .. }, _)), (5, _)]));
}

#[test]
fn cancelling_one_transfer_resumes_the_others() {
    let mut b = Bench::new();
    for id in 1..=3u8 {
        b.send(id.into(), bulk_out(&[id; 1024]));
    }
    b.send(2, Packet::CancelDataPacket);
    assert_eq!(b.log(), ["abort 02"]);
    let cancelled = Packet::Bulk(Bulk { status: Status::Cancelled, ..bulk(0x02, 0) }, vec![]);
    assert_eq!(b.received(), [(2, cancelled)], "answered at once");
    b.send(4, bulk_out(&[4; 10]));
    assert_eq!(b.pending().len(), 3, "held back during the abort");
    // The first one was half done.
    b.finish(0x02, Status::Cancelled, &[], 512);
    b.finish(0x02, Status::Cancelled, &[], 0);
    b.finish(0x02, Status::Cancelled, &[], 0);
    assert_eq!(b.received(), []);
    let expected = [vec![1; 512], vec![3; 1024], vec![4; 10]].map(|d| (2u8, Buffer::Out(d)));
    assert_eq!(b.pending(), expected);
    b.finish(0x02, Status::Success, &[], 512);
    assert_eq!(b.received(), [(1, Packet::Bulk(bulk(0x02, 1024), vec![]))], "reports the whole length");
}

#[test]
fn data_received_before_an_abort_is_delivered() {
    let mut b = Bench::new();
    b.send(1, bulk_in(1024));
    b.send(2, bulk_in(1024));
    b.send(2, Packet::CancelDataPacket);
    b.received();
    b.finish(0x81, Status::Cancelled, &[5; 512], 512);
    b.finish(0x81, Status::Cancelled, &[], 0);
    assert_eq!(b.received(), [(1, Packet::Bulk(bulk(0x81, 512), vec![5; 512]))]);
    assert!(b.pending().is_empty());
    // unknown and repeated ids are ignored
    b.send(2, Packet::CancelDataPacket);
    assert_eq!(b.received(), []);
}

#[test]
fn clearing_a_halt_uses_the_device_method() {
    let mut b = Bench::new();
    let clear = control(0x02, 1, 0x81, 0);
    b.send(1, Packet::Control(clear, vec![]));
    assert_eq!(b.log(), ["clear halt 81"]);
    assert_eq!(b.received(), [(1, Packet::Control(clear, vec![]))]);
}

#[test]
fn interrupt_stream() {
    let mut b = Bench::new();
    b.send(1, Packet::StartInterruptReceiving { endpoint: 0x83 });
    assert_eq!(b.received(), [(1, Packet::InterruptReceivingStatus { status: Status::Success, endpoint: 0x83 })]);
    assert_eq!(b.pending(), vec![(0x83, Buffer::In(8)); INTERRUPT_TRANSFERS]);
    for id in 0..2u8 {
        b.finish(0x83, Status::Success, &[id, id], 2);
        let p = Periodic { endpoint: 0x83, status: Status::Success, length: 2 };
        assert_eq!(b.received(), [(id.into(), Packet::Interrupt(p, vec![id, id]))]);
        assert_eq!(b.pending().len(), INTERRUPT_TRANSFERS, "keeps reading");
    }
    b.send(2, Packet::StopInterruptReceiving { endpoint: 0x83 });
    assert_eq!(b.log(), ["abort 83"]);
    b.received();
    b.finish(0x83, Status::Cancelled, &[], 0);
    assert_eq!(b.received(), []);
    // not an interrupt endpoint
    b.send(3, Packet::StartInterruptReceiving { endpoint: 0x81 });
    assert_eq!(b.received(), [(3, Packet::InterruptReceivingStatus { status: Status::Invalid, endpoint: 0x81 })]);
}

#[test]
fn stalled_interrupt_stream_restarts_or_fails() {
    let mut b = Bench::new();
    b.send(1, Packet::StartInterruptReceiving { endpoint: 0x83 });
    b.finish(0x83, Status::Success, &[1], 1);
    b.received();
    b.finish(0x83, Status::Stall, &[], 0);
    assert_eq!(b.log(), ["abort 83", "clear halt 83"]);
    for _ in 1..INTERRUPT_TRANSFERS {
        b.finish(0x83, Status::Cancelled, &[], 0); // leftovers of the old stream
    }
    b.finish(0x83, Status::Success, &[2], 1);
    let packets = b.received();
    assert!(matches!(&packets[..], [(0, Packet::Interrupt(_, d))] if d[..] == [2]), "ids restart: {packets:?}");

    b.state.lock().unwrap().fail_clear_halt = true;
    b.finish(0x83, Status::Stall, &[], 0);
    assert_eq!(b.received(), [(0, Packet::InterruptReceivingStatus { status: Status::Stall, endpoint: 0x83 })]);
}

#[test]
fn persistent_stream_errors_do_not_spin() {
    let mut b = Bench::new();
    b.send(1, Packet::StartInterruptReceiving { endpoint: 0x83 });
    for _ in 0..MAX_STREAM_ERRORS {
        b.finish(0x83, Status::IoError, &[], 0);
    }
    let last = b.received().pop();
    assert_eq!(last, Some((0, Packet::InterruptReceivingStatus { status: Status::Stall, endpoint: 0x83 })));
}

#[test]
fn alternate_setting_changes_the_endpoints() {
    let mut b = Bench::new();
    b.send(1, bulk_in(64));
    b.send(2, Packet::SetAltSetting { interface: 1, alt: 1 });
    assert_eq!(b.log(), ["alt 1 1"], "interface 0 is left alone");
    let packets = b.received();
    let [(0, Packet::EpInfo(eps)), (0, Packet::InterfaceInfo(_)), (2, status)] = &packets[..] else {
        panic!("{packets:?}");
    };
    assert_eq!((eps[20].kind, eps[20].interface, eps[20].max_packet_size), (ISOCHRONOUS, 1, 3 * 1024));
    assert_eq!(*status, Packet::AltSettingStatus { status: Status::Success, interface: 1, alt: 1 });
    b.finish(0x81, Status::Success, &[1], 1);
    assert!(matches!(b.received()[..], [(1, Packet::Bulk(..))]), "transfer on interface 0 survives");

    b.send(3, Packet::GetAltSetting { interface: 1 });
    b.send(4, Packet::SetAltSetting { interface: 1, alt: 9 });
    let status = |status| Packet::AltSettingStatus { status, interface: 1, alt: 1 };
    assert_eq!(b.received(), [(3, status(Status::Success)), (4, status(Status::Invalid))]);
}

#[test]
fn configuration() {
    let mut b = Bench::new();
    b.send(1, Packet::SetConfiguration(1));
    assert!(b.log().is_empty(), "already active");
    assert_eq!(b.received(), [(1, Packet::ConfigurationStatus { status: Status::Success, configuration: 1 })]);
    b.send(2, bulk_in(64));
    b.send(3, Packet::SetConfiguration(2));
    assert_eq!(b.log(), ["abort 81", "configuration 2"]);
    let packets = b.received();
    assert!(
        matches!(
            packets[..],
            [
                (2, Packet::Bulk(Bulk { status: Status::Cancelled, .. }, _)),
                (0, Packet::EpInfo(_)),
                (0, Packet::InterfaceInfo(_)),
                (3, Packet::ConfigurationStatus { status: Status::Success, configuration: 2 }),
            ]
        ),
        "{packets:?}"
    );
}

#[test]
fn reset_only_when_the_device_was_used() {
    let mut b = Bench::new();
    b.send(0, Packet::Reset);
    b.send(1, Packet::Control(control(0x80, 6, 0, 8), vec![]));
    b.finish(0, Status::Success, &[], 0);
    b.log();
    b.send(0, Packet::Reset);
    assert!(b.log().is_empty(), "reading descriptors changes nothing");

    b.send(2, Packet::StartInterruptReceiving { endpoint: 0x83 });
    b.received();
    b.send(0, Packet::Reset);
    assert_eq!(b.log(), ["abort 83", "reset"]);
    assert_eq!(b.received(), [(0, Packet::InterruptReceivingStatus { status: Status::Stall, endpoint: 0x83 })]);
    b.send(0, Packet::Reset);
    assert!(b.log().is_empty());

    b.state.lock().unwrap().fail_reset = true;
    b.send(3, bulk_in(64));
    assert!(matches!(b.try_send(0, &Packet::Reset), Err(End::Failed(_))));
}

fn iso_bench() -> Bench {
    let mut b = Bench::new();
    b.send(1, Packet::SetAltSetting { interface: 1, alt: 1 });
    b.received();
    b
}

impl Bench {
    fn finish_iso(&mut self, packets: Vec<(Status, Vec<u8>)>) {
        let done = self.state.lock().unwrap().iso.remove(0).2;
        done(IsoCompletion { status: Status::Success, packets });
        self.deliver();
    }
}

#[test]
fn isochronous_input() {
    let mut b = iso_bench();
    b.send(2, Packet::StartIsoStream { endpoint: 0x84, packets_per_urb: 2, urbs: 3 });
    assert_eq!(b.received(), [(2, Packet::IsoStreamStatus { status: Status::Success, endpoint: 0x84 })]);
    assert_eq!(b.state.lock().unwrap().iso.len(), 3);
    b.finish_iso(vec![(Status::Success, vec![1; 100]), (Status::IoError, vec![])]);
    let p = |status, length| Periodic { endpoint: 0x84, status, length };
    assert_eq!(
        b.received(),
        [(0, Packet::Iso(p(Status::Success, 100), vec![1; 100])), (1, Packet::Iso(p(Status::IoError, 0), vec![]))]
    );
    assert_eq!(b.state.lock().unwrap().iso.len(), 3);

    *b.wire.backlog.lock().unwrap() = MAX_BACKLOG + 1;
    b.finish_iso(vec![(Status::Success, vec![1]), (Status::Success, vec![2])]);
    assert_eq!(b.received(), [], "dropped while the connection is too slow");
    *b.wire.backlog.lock().unwrap() = 0;
    b.finish_iso(vec![(Status::Success, vec![3])]);
    assert!(matches!(b.received()[..], [(4, Packet::Iso(..))]), "ids show the gap");

    b.send(3, Packet::StartIsoStream { endpoint: 0x84, packets_per_urb: 0, urbs: 3 });
    assert_eq!(b.received(), [(3, Packet::IsoStreamStatus { status: Status::Invalid, endpoint: 0x84 })]);
}

#[test]
fn isochronous_output_buffers_first() {
    let mut b = iso_bench();
    b.send(2, Packet::StartIsoStream { endpoint: 0x05, packets_per_urb: 2, urbs: 4 });
    b.received();
    let packet = |n: u8| Packet::Iso(Periodic { endpoint: 0x05, status: Status::Success, length: 4 }, vec![n; 4]);
    for n in 0..3 {
        b.send(n.into(), packet(n));
    }
    assert!(b.state.lock().unwrap().iso.is_empty(), "waits for half of 8 packets");
    b.send(3, packet(3));
    let submitted: Vec<_> = b.state.lock().unwrap().iso.iter().map(|i| i.1.clone()).collect();
    assert_eq!(submitted, [IsoBuffer::Out(vec![vec![0; 4], vec![1; 4]]), IsoBuffer::Out(vec![vec![2; 4], vec![3; 4]])]);
    // Runs dry: buffers again before it continues.
    b.finish_iso(vec![]);
    b.finish_iso(vec![]);
    b.send(4, packet(4));
    b.send(5, packet(5));
    assert!(b.state.lock().unwrap().iso.is_empty());
    // A guest that is too fast cannot queue without limit.
    for n in 0..100u8 {
        b.send(n.into(), packet(0));
    }
    assert_eq!(b.state.lock().unwrap().iso.len(), 4);
    assert_eq!(b.received(), []);
    // no stream, or too large a packet
    b.send(6, Packet::StopIsoStream { endpoint: 0x05 });
    b.send(7, packet(1));
    assert_eq!(b.received()[1], (7, Packet::IsoStreamStatus { status: Status::Invalid, endpoint: 0x05 }));
}

#[test]
fn redirection_ends() {
    for (event, end) in [(Event::Stop, End::Stopped), (Event::Unplugged, End::Unplugged)] {
        let mut b = Bench::new();
        assert_eq!(b.host.handle(event), Err(end.clone()));
        b.host.finish(&end);
        assert_eq!(b.received(), [(0, Packet::DeviceDisconnect)]);
    }
    let mut b = Bench::new();
    assert_eq!(b.try_send(0, &Packet::FilterReject), Err(End::Rejected));
    let mut b = Bench::unconnected();
    b.received();
    assert!(matches!(b.host.handle(Event::Guest(vec![1; 12], None)), Err(End::Failed(_))));
    b.host.finish(&End::Stopped);
    assert_eq!(b.received(), [], "the guest never saw the device");
}
