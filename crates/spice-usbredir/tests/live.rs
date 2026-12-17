//! Redirects a real device to a guest played by the test.
//!
//! ```text
//! USB_TEST=1366:0101 cargo test -p spice-usbredir --test live -- --ignored --nocapture
//! ```
//!
//! Any device that no driver uses will do; a J-Link is also asked for its
//! firmware version. The device is reset.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use spice_usbredir::DeviceSelector;
use spice_usbredir::host::{self, End, Event, Output};
use spice_usbredir::proto::{Bulk, Codec, Control, Packet, Side, Status};

struct Pipe(mpsc::Sender<Vec<u8>>);

impl Output for Pipe {
    fn send(&self, bytes: Vec<u8>) {
        let _ = self.0.send(bytes);
    }
}

struct Guest {
    codec: Codec,
    events: mpsc::Sender<Event>,
    incoming: mpsc::Receiver<Vec<u8>>,
    next_id: u64,
}

impl Guest {
    fn send(&mut self, packet: &Packet) -> u64 {
        self.next_id += 1;
        self.events.send(Event::Guest(self.codec.encode(self.next_id, packet), None)).unwrap();
        self.next_id
    }

    fn receive(&mut self) -> (u64, Packet) {
        loop {
            if let Some(packet) = self.codec.next_packet().unwrap() {
                return packet;
            }
            self.codec.push(&self.incoming.recv_timeout(Duration::from_secs(10)).expect("a packet from the host"));
        }
    }

    fn device_descriptor(&mut self) -> Vec<u8> {
        let get = Control {
            endpoint: 0x80,
            request: 6,
            request_type: 0x80,
            status: Status::Success,
            value: 0x0100,
            index: 0,
            length: 18,
        };
        let id = self.send(&Packet::Control(get, vec![]));
        match self.receive() {
            (i, Packet::Control(c, data)) if i == id && c.status == Status::Success => data,
            other => panic!("{other:?}"),
        }
    }

    fn bulk(endpoint: u8, length: usize, data: &[u8]) -> Packet {
        Packet::Bulk(Bulk { endpoint, status: Status::Success, length: length as u32, stream_id: 0 }, data.to_vec())
    }

    /// The J-Link command "get firmware version".
    fn jlink_version(&mut self) -> String {
        let read_length = self.send(&Self::bulk(0x81, 2, &[]));
        self.send(&Self::bulk(0x02, 1, &[1]));
        let mut length = 0;
        for _ in 0..2 {
            let (id, packet) = self.receive();
            let Packet::Bulk(Bulk { status: Status::Success, .. }, data) = packet else { panic!("{packet:?}") };
            if id == read_length {
                length = usize::from(u16::from_le_bytes([data[0], data[1]]));
            }
        }
        self.send(&Self::bulk(0x81, length, &[]));
        match self.receive() {
            (_, Packet::Bulk(_, data)) => String::from_utf8_lossy(&data).trim_end_matches('\0').to_owned(),
            other => panic!("{other:?}"),
        }
    }
}

#[test]
#[ignore = "needs a USB device"]
fn redirect_a_real_device() {
    let _ = tracing_subscriber::fmt().with_max_level(tracing::Level::DEBUG).try_init();
    let selector: DeviceSelector = std::env::var("USB_TEST").expect("USB_TEST=VID:PID").parse().unwrap();
    let devices = spice_usbredir::list_devices();
    let info = selector.select(&devices).unwrap().clone();
    let is_jlink = (info.id.vendor_id, info.id.product_id) == (0x1366, 0x0101);

    let (events, host_incoming) = mpsc::channel();
    let (output, incoming) = mpsc::channel();
    let unplugged = events.clone();
    let device = spice_usbredir::open(info.id, Arc::new(move || drop(unplugged.send(Event::Unplugged)))).unwrap();
    assert!(spice_usbredir::open(info.id, Arc::new(|| ())).is_err(), "only one user at a time");
    let host_events = events.clone();
    let thread = std::thread::spawn(move || host::run(device, Box::new(Pipe(output)), host_events, &host_incoming));

    let mut guest = Guest { codec: Codec::new(Side::Host), events: events.clone(), incoming, next_id: 0 };
    guest.send(&Codec::hello());
    for _ in 0..4 {
        println!("{:?}", guest.receive().1); // hello, endpoints, interfaces, connect
    }
    let descriptor = guest.device_descriptor();
    assert_eq!(descriptor[8..10], info.id.vendor_id.to_le_bytes());

    for round in 0..3 {
        if is_jlink {
            println!("firmware: {}", guest.jlink_version());
            // Cancel one of two reads; the other must survive.
            let keep = guest.send(&Guest::bulk(0x81, 2, &[]));
            let cancel = guest.send(&Guest::bulk(0x81, 64, &[]));
            guest.events.send(Event::Guest(guest.codec.encode(cancel, &Packet::CancelDataPacket), None)).unwrap();
            let (id, packet) = guest.receive();
            assert!(matches!(packet, Packet::Bulk(Bulk { status: Status::Cancelled, .. }, _)) && id == cancel);
            guest.send(&Guest::bulk(0x02, 1, &[1]));
            let mut answers = [guest.receive(), guest.receive()];
            answers.sort_by_key(|a| a.0);
            let (id, Packet::Bulk(b, data)) = &answers[0] else { panic!("{answers:?}") };
            assert_eq!((*id, b.status, data.len()), (keep, Status::Success, 2));
            guest.send(&Guest::bulk(0x81, 512, &[]));
            guest.receive();
        } else {
            // Any request that is not a plain read makes the next reset a real one.
            let alt = guest.send(&Packet::SetAltSetting { interface: 0, alt: 0 });
            while guest.receive().0 != alt {}
        }
        guest.send(&Packet::Reset);
        assert_eq!(guest.device_descriptor(), descriptor, "works after reset {round}");
    }

    events.send(Event::Stop).unwrap();
    assert_eq!(thread.join().unwrap(), End::Stopped);
    assert_eq!(guest.receive().1, Packet::DeviceDisconnect);
    // The device is free again.
    drop(spice_usbredir::open(info.id, Arc::new(|| ())).unwrap());
}
