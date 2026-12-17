//! The usbredir wire protocol, version 0.7.
//!
//! [`Codec`] turns a byte stream into [`Packet`]s and back. Some fields are
//! only present when both sides announced a capability in their hello packet,
//! so the codec remembers the peer's capabilities.

use spice_proto::{Reader, Writer};
use thiserror::Error;

/// Number of endpoints in an `ep_info` packet: 16 OUT, then 16 IN.
pub const MAX_ENDPOINTS: usize = 32;
/// Number of interfaces in an `interface_info` packet.
pub const MAX_INTERFACES: usize = 32;
/// Largest accepted packet body (protects against hostile or corrupt streams).
pub const MAX_PACKET: usize = 16 * 1024 * 1024;

const VERSION: &str = concat!("spice-client usbredir host ", env!("CARGO_PKG_VERSION"));

/// Capability bits announced in the hello packet.
pub mod caps {
    pub const BULK_STREAMS: u32 = 1 << 0;
    pub const CONNECT_DEVICE_VERSION: u32 = 1 << 1;
    pub const FILTER: u32 = 1 << 2;
    pub const DEVICE_DISCONNECT_ACK: u32 = 1 << 3;
    pub const EP_INFO_MAX_PACKET_SIZE: u32 = 1 << 4;
    pub const IDS_64BIT: u32 = 1 << 5;
    pub const BULK_LENGTH_32BIT: u32 = 1 << 6;
    pub const BULK_RECEIVING: u32 = 1 << 7;

    /// What this implementation supports.
    pub const OURS: u32 = CONNECT_DEVICE_VERSION
        | FILTER
        | DEVICE_DISCONNECT_ACK
        | EP_INFO_MAX_PACKET_SIZE
        | IDS_64BIT
        | BULK_LENGTH_32BIT;
}

/// Why a peer's stream cannot be decoded any further.
#[derive(Debug, Error, PartialEq, Eq)]
pub enum Error {
    #[error("malformed usbredir packet of type {0}")]
    Malformed(u32),
    #[error("usbredir packet of {0} bytes is too large")]
    TooLarge(u32),
    #[error("the first usbredir packet is not a hello")]
    NoHello,
}

/// Outcome of a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Status {
    Success = 0,
    Cancelled = 1,
    Invalid = 2,
    IoError = 3,
    Stall = 4,
    Timeout = 5,
    Babble = 6,
}

impl Status {
    /// Unknown values are future error codes.
    fn from_u8(v: u8) -> Self {
        match v {
            0 => Self::Success,
            1 => Self::Cancelled,
            2 => Self::Invalid,
            4 => Self::Stall,
            5 => Self::Timeout,
            6 => Self::Babble,
            _ => Self::IoError,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceConnect {
    /// 0 low, 1 full, 2 high, 3 super, 255 unknown.
    pub speed: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub vendor_id: u16,
    pub product_id: u16,
    pub version_bcd: u16,
}

/// One entry of an `interface_info` packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InterfaceEntry {
    pub number: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
}

/// One entry of an `ep_info` packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EndpointEntry {
    /// USB transfer type (0 control, 1 isochronous, 2 bulk, 3 interrupt) or 255.
    pub kind: u8,
    pub interval: u8,
    pub interface: u8,
    pub max_packet_size: u16,
}

impl EndpointEntry {
    pub const INVALID: Self = Self { kind: 255, interval: 0, interface: 0, max_packet_size: 0 };
}

/// The fixed fields of a control transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Control {
    pub endpoint: u8,
    pub request: u8,
    pub request_type: u8,
    pub status: Status,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

impl Control {
    pub fn is_in(&self) -> bool {
        self.request_type & 0x80 != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bulk {
    pub endpoint: u8,
    pub status: Status,
    pub length: u32,
    pub stream_id: u32,
}

/// Header of isochronous and interrupt packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Periodic {
    pub endpoint: u8,
    pub status: Status,
    pub length: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Hello {
        version: String,
        caps: u32,
    },
    DeviceConnect(DeviceConnect),
    DeviceDisconnect,
    Reset,
    InterfaceInfo(Vec<InterfaceEntry>),
    EpInfo(Box<[EndpointEntry; MAX_ENDPOINTS]>),
    SetConfiguration(u8),
    GetConfiguration,
    ConfigurationStatus {
        status: Status,
        configuration: u8,
    },
    SetAltSetting {
        interface: u8,
        alt: u8,
    },
    GetAltSetting {
        interface: u8,
    },
    AltSettingStatus {
        status: Status,
        interface: u8,
        alt: u8,
    },
    StartIsoStream {
        endpoint: u8,
        packets_per_urb: u8,
        urbs: u8,
    },
    StopIsoStream {
        endpoint: u8,
    },
    IsoStreamStatus {
        status: Status,
        endpoint: u8,
    },
    StartInterruptReceiving {
        endpoint: u8,
    },
    StopInterruptReceiving {
        endpoint: u8,
    },
    InterruptReceivingStatus {
        status: Status,
        endpoint: u8,
    },
    /// Cancels the data packet with the same id.
    CancelDataPacket,
    FilterReject,
    FilterFilter(String),
    DeviceDisconnectAck,
    Control(Control, Vec<u8>),
    Bulk(Bulk, Vec<u8>),
    Iso(Periodic, Vec<u8>),
    Interrupt(Periodic, Vec<u8>),
    /// A packet for a capability we do not announce, or an unknown one.
    Other(u32),
}

impl Packet {
    fn type_number(&self) -> u32 {
        match self {
            Self::Hello { .. } => 0,
            Self::DeviceConnect(_) => 1,
            Self::DeviceDisconnect => 2,
            Self::Reset => 3,
            Self::InterfaceInfo(_) => 4,
            Self::EpInfo(_) => 5,
            Self::SetConfiguration(_) => 6,
            Self::GetConfiguration => 7,
            Self::ConfigurationStatus { .. } => 8,
            Self::SetAltSetting { .. } => 9,
            Self::GetAltSetting { .. } => 10,
            Self::AltSettingStatus { .. } => 11,
            Self::StartIsoStream { .. } => 12,
            Self::StopIsoStream { .. } => 13,
            Self::IsoStreamStatus { .. } => 14,
            Self::StartInterruptReceiving { .. } => 15,
            Self::StopInterruptReceiving { .. } => 16,
            Self::InterruptReceivingStatus { .. } => 17,
            Self::CancelDataPacket => 21,
            Self::FilterReject => 22,
            Self::FilterFilter(_) => 23,
            Self::DeviceDisconnectAck => 24,
            Self::Control(..) => 100,
            Self::Bulk(..) => 101,
            Self::Iso(..) => 102,
            Self::Interrupt(..) => 103,
            Self::Other(t) => *t,
        }
    }
}

/// Which side of the connection sent a packet. Transfers carry data only in
/// the direction of the endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// The side with the device (us).
    Host,
    /// The virtual machine.
    Guest,
}

/// Encoder and incremental decoder for one connection.
#[derive(Debug)]
pub struct Codec {
    /// Who sends the packets that are decoded.
    peer: Side,
    /// Capabilities both sides have; `None` until the peer's hello arrived.
    common: Option<u32>,
    buffer: Vec<u8>,
    /// Bytes at the start of `buffer` that were already decoded.
    consumed: usize,
}

impl Codec {
    pub fn new(peer: Side) -> Self {
        Self { peer, common: None, buffer: Vec::new(), consumed: 0 }
    }

    /// Whether both sides have a capability.
    fn has(&self, cap: u32) -> bool {
        self.common.unwrap_or(0) & cap != 0
    }

    /// The hello packet to send first.
    pub fn hello() -> Packet {
        Packet::Hello { version: VERSION.to_owned(), caps: caps::OURS }
    }

    /// Adds received bytes.
    pub fn push(&mut self, bytes: &[u8]) {
        if self.consumed > 0 {
            self.buffer.drain(..self.consumed);
            self.consumed = 0;
        }
        self.buffer.extend_from_slice(bytes);
    }

    /// Decodes the next complete packet. After an error the stream is unusable.
    pub fn next_packet(&mut self) -> Result<Option<(u64, Packet)>, Error> {
        let wide = self.has(caps::IDS_64BIT);
        let header = if wide { 16 } else { 12 };
        let pending = &self.buffer[self.consumed..];
        if pending.len() < header {
            return Ok(None);
        }
        let mut r = Reader::new(&pending[..header]);
        let (ty, length) = (r.u32().expect("header"), r.u32().expect("header"));
        let id = if wide { r.u64().expect("header") } else { u64::from(r.u32().expect("header")) };
        if length as usize > MAX_PACKET {
            return Err(Error::TooLarge(length));
        }
        if self.common.is_none() && ty != 0 {
            return Err(Error::NoHello);
        }
        let end = header + length as usize;
        if pending.len() < end {
            return Ok(None);
        }
        let packet = self.decode(ty, &pending[header..end])?;
        self.consumed += end;
        if let Packet::Hello { caps, .. } = &packet {
            self.common = Some(caps & caps::OURS);
        }
        Ok(Some((id, packet)))
    }

    fn decode(&self, ty: u32, body: &[u8]) -> Result<Packet, Error> {
        let mut r = Reader::new(body);
        let packet = self.decode_body(ty, &mut r).map_err(|_| Error::Malformed(ty))?;
        if r.remaining() != 0 && !matches!(packet, Packet::Other(_)) {
            return Err(Error::Malformed(ty));
        }
        Ok(packet)
    }

    /// Reads the data of a transfer. It is present only if the sender is the
    /// side the data comes from, and must then have the announced length.
    fn data(&self, r: &mut Reader<'_>, is_in: bool, length: usize) -> spice_proto::Result<Vec<u8>> {
        let sender_has_data = is_in == (self.peer == Side::Host);
        Ok(if sender_has_data { r.bytes(length)?.to_vec() } else { Vec::new() })
    }

    fn decode_body(&self, ty: u32, r: &mut Reader<'_>) -> spice_proto::Result<Packet> {
        Ok(match ty {
            0 => {
                let version = text(r.bytes(64)?);
                let caps = if r.remaining() >= 4 { r.u32()? } else { 0 };
                r.rest(); // capability words from newer versions
                Packet::Hello { version, caps }
            }
            1 => Packet::DeviceConnect(DeviceConnect {
                speed: r.u8()?,
                class: r.u8()?,
                subclass: r.u8()?,
                protocol: r.u8()?,
                vendor_id: r.u16()?,
                product_id: r.u16()?,
                version_bcd: if self.has(caps::CONNECT_DEVICE_VERSION) { r.u16()? } else { 0 },
            }),
            2 => Packet::DeviceDisconnect,
            3 => Packet::Reset,
            4 => {
                let count = r.u32()? as usize;
                if count > MAX_INTERFACES {
                    return Err(spice_proto::ProtoError::Invalid("interface count"));
                }
                let columns: [&[u8]; 4] = [
                    r.bytes(MAX_INTERFACES)?,
                    r.bytes(MAX_INTERFACES)?,
                    r.bytes(MAX_INTERFACES)?,
                    r.bytes(MAX_INTERFACES)?,
                ];
                let entry = |i: usize| InterfaceEntry {
                    number: columns[0][i],
                    class: columns[1][i],
                    subclass: columns[2][i],
                    protocol: columns[3][i],
                };
                Packet::InterfaceInfo((0..count).map(entry).collect())
            }
            5 => {
                let mut entries = Box::new([EndpointEntry::INVALID; MAX_ENDPOINTS]);
                for e in entries.iter_mut() {
                    e.kind = r.u8()?;
                }
                for e in entries.iter_mut() {
                    e.interval = r.u8()?;
                }
                for e in entries.iter_mut() {
                    e.interface = r.u8()?;
                }
                if self.has(caps::EP_INFO_MAX_PACKET_SIZE) {
                    for e in entries.iter_mut() {
                        e.max_packet_size = r.u16()?;
                    }
                }
                Packet::EpInfo(entries)
            }
            6 => Packet::SetConfiguration(r.u8()?),
            7 => Packet::GetConfiguration,
            8 => Packet::ConfigurationStatus { status: status(r)?, configuration: r.u8()? },
            9 => Packet::SetAltSetting { interface: r.u8()?, alt: r.u8()? },
            10 => Packet::GetAltSetting { interface: r.u8()? },
            11 => Packet::AltSettingStatus { status: status(r)?, interface: r.u8()?, alt: r.u8()? },
            12 => Packet::StartIsoStream { endpoint: r.u8()?, packets_per_urb: r.u8()?, urbs: r.u8()? },
            13 => Packet::StopIsoStream { endpoint: r.u8()? },
            14 => Packet::IsoStreamStatus { status: status(r)?, endpoint: r.u8()? },
            15 => Packet::StartInterruptReceiving { endpoint: r.u8()? },
            16 => Packet::StopInterruptReceiving { endpoint: r.u8()? },
            17 => Packet::InterruptReceivingStatus { status: status(r)?, endpoint: r.u8()? },
            21 => Packet::CancelDataPacket,
            22 => Packet::FilterReject,
            23 => Packet::FilterFilter(text(r.rest())),
            24 => Packet::DeviceDisconnectAck,
            100 => {
                let c = Control {
                    endpoint: r.u8()?,
                    request: r.u8()?,
                    request_type: r.u8()?,
                    status: status(r)?,
                    value: r.u16()?,
                    index: r.u16()?,
                    length: r.u16()?,
                };
                let data = self.data(r, c.is_in(), usize::from(c.length))?;
                Packet::Control(c, data)
            }
            101 => {
                let (endpoint, status, low, stream_id) = (r.u8()?, status(r)?, r.u16()?, r.u32()?);
                let high = if self.has(caps::BULK_LENGTH_32BIT) { r.u16()? } else { 0 };
                let length = u32::from(high) << 16 | u32::from(low);
                let data = self.data(r, endpoint & 0x80 != 0, length as usize)?;
                Packet::Bulk(Bulk { endpoint, status, length, stream_id }, data)
            }
            102 | 103 => {
                let p = Periodic { endpoint: r.u8()?, status: status(r)?, length: r.u16()? };
                let data = self.data(r, p.endpoint & 0x80 != 0, usize::from(p.length))?;
                if ty == 102 { Packet::Iso(p, data) } else { Packet::Interrupt(p, data) }
            }
            other => Packet::Other(other),
        })
    }

    /// Serialises a packet with its header.
    pub fn encode(&self, id: u64, packet: &Packet) -> Vec<u8> {
        let mut body = Writer::new();
        self.encode_body(packet, &mut body);
        let body = body.into_inner();
        let mut w = Writer::with_capacity(16 + body.len());
        w.u32(packet.type_number()).u32(body.len() as u32);
        // The hello packet always has a 32-bit id.
        if self.has(caps::IDS_64BIT) && !matches!(packet, Packet::Hello { .. }) {
            w.u64(id);
        } else {
            w.u32(id as u32);
        }
        w.bytes(&body);
        w.into_inner()
    }

    fn encode_body(&self, packet: &Packet, w: &mut Writer) {
        match packet {
            Packet::Hello { version, caps } => {
                let mut field = [0u8; 64];
                let n = version.len().min(63);
                field[..n].copy_from_slice(&version.as_bytes()[..n]);
                w.bytes(&field).u32(*caps);
            }
            Packet::DeviceConnect(d) => {
                w.u8(d.speed).u8(d.class).u8(d.subclass).u8(d.protocol).u16(d.vendor_id).u16(d.product_id);
                if self.has(caps::CONNECT_DEVICE_VERSION) {
                    w.u16(d.version_bcd);
                }
            }
            Packet::InterfaceInfo(list) => {
                let mut columns = [[0u8; MAX_INTERFACES]; 4];
                for (i, e) in list.iter().enumerate().take(MAX_INTERFACES) {
                    columns[0][i] = e.number;
                    columns[1][i] = e.class;
                    columns[2][i] = e.subclass;
                    columns[3][i] = e.protocol;
                }
                w.u32(list.len().min(MAX_INTERFACES) as u32);
                for c in &columns {
                    w.bytes(c);
                }
            }
            Packet::EpInfo(entries) => {
                w.bytes(&entries.map(|e| e.kind)).bytes(&entries.map(|e| e.interval));
                w.bytes(&entries.map(|e| e.interface));
                if self.has(caps::EP_INFO_MAX_PACKET_SIZE) {
                    for e in entries.iter() {
                        w.u16(e.max_packet_size);
                    }
                }
            }
            Packet::SetConfiguration(v) | Packet::GetAltSetting { interface: v } => {
                w.u8(*v);
            }
            Packet::ConfigurationStatus { status, configuration } => {
                w.u8(*status as u8).u8(*configuration);
            }
            Packet::SetAltSetting { interface, alt } => {
                w.u8(*interface).u8(*alt);
            }
            Packet::AltSettingStatus { status, interface, alt } => {
                w.u8(*status as u8).u8(*interface).u8(*alt);
            }
            Packet::StartIsoStream { endpoint, packets_per_urb, urbs } => {
                w.u8(*endpoint).u8(*packets_per_urb).u8(*urbs);
            }
            Packet::StopIsoStream { endpoint }
            | Packet::StartInterruptReceiving { endpoint }
            | Packet::StopInterruptReceiving { endpoint } => {
                w.u8(*endpoint);
            }
            Packet::IsoStreamStatus { status, endpoint } | Packet::InterruptReceivingStatus { status, endpoint } => {
                w.u8(*status as u8).u8(*endpoint);
            }
            Packet::FilterFilter(filter) => {
                w.bytes(filter.as_bytes()).u8(0);
            }
            Packet::Control(c, data) => {
                w.u8(c.endpoint).u8(c.request).u8(c.request_type).u8(c.status as u8);
                w.u16(c.value).u16(c.index).u16(c.length).bytes(data);
            }
            Packet::Bulk(b, data) => {
                w.u8(b.endpoint).u8(b.status as u8).u16(b.length as u16).u32(b.stream_id);
                if self.has(caps::BULK_LENGTH_32BIT) {
                    w.u16((b.length >> 16) as u16);
                }
                w.bytes(data);
            }
            Packet::Iso(p, data) | Packet::Interrupt(p, data) => {
                w.u8(p.endpoint).u8(p.status as u8).u16(p.length).bytes(data);
            }
            Packet::DeviceDisconnect
            | Packet::Reset
            | Packet::GetConfiguration
            | Packet::CancelDataPacket
            | Packet::FilterReject
            | Packet::DeviceDisconnectAck
            | Packet::Other(_) => {}
        }
    }
}

fn status(r: &mut Reader<'_>) -> spice_proto::Result<Status> {
    r.u8().map(Status::from_u8)
}

/// Text up to the first NUL.
fn text(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A codec that decodes packets from `peer` and already knows its capabilities.
    fn codec(peer: Side, caps: u32) -> Codec {
        Codec { common: Some(caps & caps::OURS), ..Codec::new(peer) }
    }

    fn samples(sender: Side) -> Vec<Packet> {
        let data = vec![1, 2, 3, 4, 5];
        let data_if = |is_in: bool| if is_in == (sender == Side::Host) { data.clone() } else { vec![] };
        let mut entries = Box::new([EndpointEntry::INVALID; MAX_ENDPOINTS]);
        entries[17] = EndpointEntry { kind: 2, interval: 0, interface: 1, max_packet_size: 512 };
        let mut all = vec![
            Packet::DeviceConnect(DeviceConnect {
                speed: 2,
                class: 0xff,
                subclass: 1,
                protocol: 2,
                vendor_id: 0x1366,
                product_id: 0x0101,
                version_bcd: 0x0100,
            }),
            Packet::DeviceDisconnect,
            Packet::Reset,
            Packet::InterfaceInfo(vec![InterfaceEntry { number: 3, class: 0xff, subclass: 4, protocol: 5 }]),
            Packet::EpInfo(entries),
            Packet::SetConfiguration(1),
            Packet::GetConfiguration,
            Packet::ConfigurationStatus { status: Status::Success, configuration: 1 },
            Packet::SetAltSetting { interface: 1, alt: 2 },
            Packet::GetAltSetting { interface: 1 },
            Packet::AltSettingStatus { status: Status::Stall, interface: 1, alt: 2 },
            Packet::StartIsoStream { endpoint: 0x83, packets_per_urb: 8, urbs: 4 },
            Packet::StopIsoStream { endpoint: 0x83 },
            Packet::IsoStreamStatus { status: Status::Success, endpoint: 0x83 },
            Packet::StartInterruptReceiving { endpoint: 0x84 },
            Packet::StopInterruptReceiving { endpoint: 0x84 },
            Packet::InterruptReceivingStatus { status: Status::Invalid, endpoint: 0x84 },
            Packet::CancelDataPacket,
            Packet::FilterReject,
            Packet::FilterFilter("0x08,-1,-1,-1,0|-1,-1,-1,-1,1".into()),
            Packet::DeviceDisconnectAck,
        ];
        for dir in [0u8, 0x80] {
            let control = Control {
                endpoint: dir,
                request: 6,
                request_type: dir,
                status: Status::Success,
                value: 0x100,
                index: 0,
                length: 5,
            };
            let bulk = Bulk { endpoint: dir | 1, status: Status::Success, length: 5, stream_id: 0 };
            let periodic = Periodic { endpoint: dir | 2, status: Status::Success, length: 5 };
            all.push(Packet::Control(control, data_if(dir != 0)));
            all.push(Packet::Bulk(bulk, data_if(dir != 0)));
            all.push(Packet::Iso(periodic, data_if(dir != 0)));
            all.push(Packet::Interrupt(periodic, data_if(dir != 0)));
        }
        all
    }

    #[test]
    fn round_trip_with_all_capabilities() {
        for sender in [Side::Host, Side::Guest] {
            let mut c = codec(sender, u32::MAX);
            for (id, packet) in samples(sender).into_iter().enumerate() {
                let id = id as u64 | 1 << 40;
                let bytes = c.encode(id, &packet);
                c.push(&bytes);
                assert_eq!(c.next_packet(), Ok(Some((id, packet))));
                assert_eq!(c.next_packet(), Ok(None));
            }
        }
    }

    #[test]
    fn optional_fields_are_left_out() {
        let mut c = codec(Side::Host, 0);
        let sizes = [(1u32, 8usize), (5, 96), (101, 8 + 5)];
        for packet in samples(Side::Host) {
            let bytes = c.encode(7, &packet);
            if let Some((_, size)) = sizes.iter().find(|s| s.0 == packet.type_number())
                && !matches!(&packet, Packet::Bulk(b, _) if b.endpoint & 0x80 == 0)
            {
                assert_eq!(bytes.len(), 12 + size, "{packet:?}");
            }
            c.push(&bytes);
            let (id, decoded) = c.next_packet().unwrap().unwrap();
            assert_eq!((id, decoded.type_number()), (7, packet.type_number()));
        }
    }

    #[test]
    fn wire_format_of_a_control_request() {
        let control = Control {
            endpoint: 0x80,
            request: 6,
            request_type: 0x80,
            status: Status::Success,
            value: 0x0100,
            index: 0,
            length: 18,
        };
        let bytes = codec(Side::Guest, u32::MAX).encode(2, &Packet::Control(control, vec![]));
        let expected = [
            100, 0, 0, 0, 10, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, // header with 64-bit id
            0x80, 6, 0x80, 0, 0, 1, 0, 0, 18, 0,
        ];
        assert_eq!(bytes, expected);
    }

    #[test]
    fn hello_switches_to_wide_ids_at_any_split() {
        let mut stream = Codec::new(Side::Host).encode(0, &Codec::hello());
        assert_eq!(stream.len(), 12 + 64 + 4, "the hello has a 32-bit id");
        stream.extend(codec(Side::Host, u32::MAX).encode(1 << 33, &Packet::Reset));
        for split in 0..=stream.len() {
            let mut c = Codec::new(Side::Guest);
            let mut seen = Vec::new();
            for part in [&stream[..split], &stream[split..]] {
                c.push(part);
                while let Some(p) = c.next_packet().unwrap() {
                    seen.push(p);
                }
            }
            assert_eq!(seen, [(0, Codec::hello()), (1 << 33, Packet::Reset)], "split at {split}");
        }
    }

    #[test]
    fn bad_streams_are_rejected() {
        let mut c = Codec::new(Side::Guest);
        c.push(&[3, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(c.next_packet(), Err(Error::NoHello));

        let mut c = codec(Side::Guest, 0);
        c.push(&[101, 0, 0, 0, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0]);
        assert_eq!(c.next_packet(), Err(Error::TooLarge(u32::MAX)));

        // Every truncated or padded body is an error, never a panic.
        for packet in samples(Side::Guest) {
            let good = codec(Side::Guest, 0).encode(0, &packet);
            let body = &good[12..];
            let has_free_text = matches!(packet, Packet::FilterFilter(_));
            for len in (0..body.len()).filter(|_| !has_free_text) {
                let mut c = codec(Side::Guest, 0);
                assert!(c.decode(packet.type_number(), &body[..len]).is_err(), "{packet:?} cut to {len}");
                c.push(&good[..12 + len]);
                assert_eq!(c.next_packet(), Ok(None));
            }
            if !has_free_text {
                let padded = [body, &[0]].concat();
                assert!(codec(Side::Guest, 0).decode(packet.type_number(), &padded).is_err(), "{packet:?} padded");
            }
        }
    }

    #[test]
    fn large_bulk_lengths() {
        let bulk = Bulk { endpoint: 0x81, status: Status::Success, length: 0x0012_3456, stream_id: 0 };
        let mut c = codec(Side::Guest, u32::MAX);
        let bytes = c.encode(1, &Packet::Bulk(bulk, vec![]));
        c.push(&bytes);
        assert_eq!(c.next_packet(), Ok(Some((1, Packet::Bulk(bulk, vec![])))));
    }
}
