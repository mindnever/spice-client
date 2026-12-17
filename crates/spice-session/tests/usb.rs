//! USB redirection end to end: a mock SPICE server plays the virtual machine
//! for a fake USB device.

mod common;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{MockServer, PASSWORD, config, recv, send};
use spice_proto::{ChannelType, Writer};
use spice_session::usb_devices::device::*;
use spice_session::usb_devices::proto::{Bulk, Codec, Packet, Side, Status};
use spice_session::usb_devices::{DeviceId, UsbDevice, UsbError};
use spice_session::{Session, SessionEvent, SessionHandle, UsbEvent};
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);

fn id(product_id: u16) -> DeviceId {
    DeviceId { location: 1, vendor_id: 0x1234, product_id }
}

/// Echoes the length of every bulk request back; counts open devices.
struct Echo(DeviceInfo, Configuration, Arc<Mutex<usize>>);

impl Drop for Echo {
    fn drop(&mut self) {
        *self.2.lock().unwrap() -= 1;
    }
}

impl UsbDevice for Echo {
    fn info(&self) -> &DeviceInfo {
        &self.0
    }
    fn configuration(&self) -> Option<&Configuration> {
        Some(&self.1)
    }
    fn set_configuration(&mut self, _: u8) -> Result<(), Status> {
        Ok(())
    }
    fn set_alt_setting(&mut self, _: u8, _: u8) -> Result<(), Status> {
        Ok(())
    }
    fn control(&mut self, _: Setup, _: Buffer, done: Done) {
        done(Completion::failed(Status::Stall));
    }
    fn abort_control(&mut self) {}
    fn submit(&mut self, _: u8, buffer: Buffer, done: Done) {
        let Buffer::In(n) = buffer else { return done(Completion::failed(Status::Stall)) };
        done(Completion { status: Status::Success, data: vec![7; n], actual: n });
    }
    fn submit_iso(&mut self, _: u8, _: IsoBuffer, _: IsoDone) {}
    fn abort(&mut self, _: u8) {}
    fn clear_halt(&mut self, _: u8) -> Result<(), Status> {
        Ok(())
    }
    fn reset(&mut self) -> Result<(), UsbError> {
        Ok(())
    }
}

struct Bench {
    mock: MockServer,
    listener: TcpListener,
    /// Keeps the main channel open.
    _main: TcpStream,
    handle: SessionHandle,
    events: mpsc::UnboundedReceiver<UsbEvent>,
    open: Arc<Mutex<usize>>,
}

impl Bench {
    /// Connects a session to a server with the given usbredir channels.
    async fn new(channels: &[u8]) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mock = MockServer::new();
        let (tx, events) = mpsc::unbounded_channel();
        let sink = Arc::new(move |e| {
            if let SessionEvent::Usb(e) = e {
                let _ = tx.send(e);
            }
        });
        let open = Arc::new(Mutex::new(0));
        let count = open.clone();
        let open_device = Arc::new(move |id: DeviceId, _: Arc<dyn Fn() + Send + Sync>| {
            if id.product_id == 0xdead {
                return Err(UsbError::Busy(""));
            }
            *count.lock().unwrap() += 1;
            let info = DeviceInfo {
                id,
                manufacturer: None,
                product: None,
                serial: None,
                speed: Speed::High,
                version_bcd: 0,
                class: 0,
                subclass: 0,
                protocol: 0,
                interface_classes: vec![],
            };
            let endpoint = Endpoint { address: 0x81, kind: 2, raw_max_packet_size: 512, interval: 0 };
            let setting =
                AltSetting { interface: 0, alt: 0, class: 255, subclass: 0, protocol: 0, endpoints: vec![endpoint] };
            let config = Configuration { value: 1, settings: vec![setting] };
            Ok(Box::new(Echo(info, config, count.clone())) as Box<dyn UsbDevice>)
        });
        let server = async {
            let (mut sock, _) = listener.accept().await.unwrap();
            mock.link(&mut sock).await;
            let mut w = Writer::new();
            w.u32(42).u32(1).u32(3).u32(1).u32(0).u32(10).u32(0).u32(0);
            send(&mut sock, 103, w).await;
            let mut w = Writer::new();
            w.u32(channels.len() as u32);
            for id in channels {
                w.u8(9).u8(*id);
            }
            send(&mut sock, 104, w).await;
            sock
        };
        let client = Session::connect_with_usb(config(port, PASSWORD), sink, open_device);
        let (main, handle) = tokio::join!(server, client);
        let mut bench = Self { mock, _main: main, handle: handle.unwrap(), events, open, listener };
        assert_eq!(bench.event().await, UsbEvent::Channels { total: channels.len() });
        bench
    }

    async fn event(&mut self) -> UsbEvent {
        timeout(LIMIT, self.events.recv()).await.expect("a USB event").unwrap()
    }

    /// Accepts the next usbredir channel.
    async fn accept(&self) -> Guest {
        let (mut sock, _) = timeout(LIMIT, self.listener.accept()).await.expect("a connection").unwrap();
        let (mess, _) = self.mock.link(&mut sock).await;
        assert_eq!((mess.channel_type, mess.connection_id), (ChannelType::UsbRedir, 42));
        Guest { sock, codec: Codec::new(Side::Host), channel: mess.channel_id }
    }
}

struct Guest {
    sock: TcpStream,
    codec: Codec,
    channel: u8,
}

impl Guest {
    async fn send(&mut self, id: u64, packet: &Packet) {
        let mut w = Writer::new();
        w.bytes(&self.codec.encode(id, packet));
        send(&mut self.sock, 101, w).await;
    }

    async fn receive(&mut self) -> (u64, Packet) {
        loop {
            if let Some(packet) = self.codec.next_packet().unwrap() {
                return packet;
            }
            let (ty, body) = timeout(LIMIT, recv(&mut self.sock)).await.expect("data");
            assert_eq!(ty, 101);
            self.codec.push(&body);
        }
    }

    /// Exchanges hellos and waits for the device.
    async fn connect(&mut self) {
        self.send(0, &Codec::hello()).await;
        while !matches!(self.receive().await.1, Packet::DeviceConnect(_)) {}
    }

    async fn expect_goodbye(&mut self) {
        assert_eq!(self.receive().await.1, Packet::DeviceDisconnect);
        let end = timeout(LIMIT, self.sock.read(&mut [0])).await.expect("the channel is closed").unwrap();
        assert_eq!(end, 0);
    }
}

#[tokio::test]
async fn attach_transfer_detach() {
    let mut b = Bench::new(&[0, 1]).await;
    let idle = timeout(Duration::from_millis(200), b.listener.accept()).await;
    assert!(idle.is_err(), "channels are only opened on demand");

    for round in 0..3 {
        b.handle.usb_attach(id(1));
        b.handle.usb_attach(id(1)); // ignored
        let mut guest = b.accept().await;
        assert_eq!(guest.channel, round % 2, "least recently used channel");
        assert_eq!(b.event().await, UsbEvent::Attached(id(1)));
        guest.connect().await;
        let bulk = Bulk { endpoint: 0x81, status: Status::Success, length: 3, stream_id: 0 };
        guest.send(9, &Packet::Bulk(bulk, vec![])).await;
        assert_eq!(guest.receive().await, (9, Packet::Bulk(bulk, vec![7; 3])));

        b.handle.usb_detach(id(1));
        guest.expect_goodbye().await;
        assert_eq!(b.event().await, UsbEvent::Detached { device: id(1), error: None });
        assert_eq!(*b.open.lock().unwrap(), 0);
    }
}

#[tokio::test]
async fn failures_are_reported_and_free_the_channel() {
    let mut b = Bench::new(&[3]).await;
    b.handle.usb_attach(id(0xdead));
    let UsbEvent::Detached { error: Some(error), .. } = b.event().await else { panic!("expected an error") };
    assert!(error.contains("in use"), "{error}");

    b.handle.usb_attach(id(1));
    let mut guest = b.accept().await;
    b.event().await;
    b.handle.usb_attach(id(2));
    let UsbEvent::Detached { device, error: Some(error) } = b.event().await else { panic!("expected an error") };
    assert_eq!(device, id(2));
    assert!(error.contains("all USB redirection channels"), "{error}");

    // The virtual machine refuses the device.
    guest.connect().await;
    guest.send(0, &Packet::FilterReject).await;
    guest.expect_goodbye().await;
    assert!(matches!(b.event().await, UsbEvent::Detached { error: Some(_), .. }));

    // The server closes the channel.
    b.handle.usb_attach(id(1));
    let guest = b.accept().await;
    b.event().await;
    drop(guest);
    assert!(matches!(b.event().await, UsbEvent::Detached { error: Some(_), .. }));
    assert_eq!(*b.open.lock().unwrap(), 0);
}

#[tokio::test]
async fn ending_the_session_releases_devices() {
    let mut b = Bench::new(&[0]).await;
    b.handle.usb_attach(id(1));
    let mut guest = b.accept().await;
    b.event().await;
    guest.connect().await;
    b.handle.disconnect();
    guest.expect_goodbye().await;
    assert_eq!(*b.open.lock().unwrap(), 0);
}

#[tokio::test]
async fn no_channels() {
    let mut b = Bench::new(&[]).await;
    b.handle.usb_attach(id(1));
    assert!(matches!(b.event().await, UsbEvent::Detached { error: Some(e), .. } if e.contains("no USB")));
}
