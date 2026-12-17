//! USB devices as the redirection host sees them, independent of the platform.

use std::fmt;
use std::str::FromStr;

use thiserror::Error;

use crate::proto::Status;

/// Identifies a device by the port it is plugged into and its model.
///
/// This stays the same when the device is reset (the operating system then
/// treats it as a new device).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DeviceId {
    /// Position in the USB topology.
    pub location: u32,
    pub vendor_id: u16,
    pub product_id: u16,
}

/// USB connection speed, numbered as in the usbredir protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Speed {
    Low = 0,
    Full = 1,
    High = 2,
    Super = 3,
    Unknown = 255,
}

/// What is known about a device without opening it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: DeviceId,
    pub manufacturer: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub speed: Speed,
    pub version_bcd: u16,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    /// Classes of the interfaces in the active configuration.
    pub interface_classes: Vec<u8>,
}

impl DeviceInfo {
    /// A name for menus and messages.
    pub fn name(&self) -> String {
        match (&self.manufacturer, &self.product) {
            (Some(m), Some(p)) if !p.starts_with(m.as_str()) => format!("{m} {p}"),
            (_, Some(p)) => p.clone(),
            (Some(m), None) => format!("{m} device"),
            (None, None) => format!("USB device {:04x}:{:04x}", self.id.vendor_id, self.id.product_id),
        }
    }

    fn has_class(&self, class: u8) -> bool {
        self.class == class || self.interface_classes.contains(&class)
    }

    /// Keyboards, mice and similar.
    pub fn is_input(&self) -> bool {
        self.has_class(0x03)
    }

    pub fn is_storage(&self) -> bool {
        self.has_class(0x08)
    }
}

/// Selects devices on the command line: `VID:PID` or `VID:PID:SERIAL` (hexadecimal ids).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceSelector {
    pub vendor_id: u16,
    pub product_id: u16,
    pub serial: Option<String>,
}

impl DeviceSelector {
    pub fn matches(&self, device: &DeviceInfo) -> bool {
        (self.vendor_id, self.product_id) == (device.id.vendor_id, device.id.product_id)
            && (self.serial.is_none() || self.serial == device.serial)
    }

    /// The one device of `devices` this selects.
    pub fn select<'a>(&self, devices: &'a [DeviceInfo]) -> Result<&'a DeviceInfo, UsbError> {
        let mut matching = devices.iter().filter(|d| self.matches(d));
        match (matching.next(), matching.next()) {
            (None, _) => Err(UsbError::Other(format!("no USB device {self} is connected"))),
            (Some(device), None) => Ok(device),
            (Some(_), Some(_)) => Err(UsbError::Other(format!(
                "several USB devices match {self}; add the serial number (VID:PID:SERIAL)"
            ))),
        }
    }
}

impl fmt::Display for DeviceSelector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04x}:{:04x}", self.vendor_id, self.product_id)?;
        self.serial.iter().try_for_each(|s| write!(f, ":{s}"))
    }
}

impl FromStr for DeviceSelector {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, String> {
        let mut parts = s.splitn(3, ':');
        let mut id = || {
            let part = parts.next()?;
            // `from_str_radix` would also accept a sign.
            let valid = (1..=4).contains(&part.len()) && part.bytes().all(|b| b.is_ascii_hexdigit());
            valid.then(|| u16::from_str_radix(part, 16).ok()).flatten()
        };
        let (Some(vendor_id), Some(product_id)) = (id(), id()) else {
            return Err(format!("{s:?} is not VID:PID or VID:PID:SERIAL with hexadecimal ids"));
        };
        Ok(Self { vendor_id, product_id, serial: parts.next().filter(|s| !s.is_empty()).map(str::to_owned) })
    }
}

/// Why a device cannot be used.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
pub enum UsbError {
    #[error("the device is not connected")]
    NotFound,
    #[error("the device is in use by the system or another program{0}")]
    Busy(&'static str),
    #[error("USB redirection is not supported on this platform")]
    Unsupported,
    #[error("{0}")]
    Other(String),
}

/// The active configuration, parsed from its descriptor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Configuration {
    pub value: u8,
    /// Every alternate setting of every interface.
    pub settings: Vec<AltSetting>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AltSetting {
    pub interface: u8,
    pub alt: u8,
    pub class: u8,
    pub subclass: u8,
    pub protocol: u8,
    pub endpoints: Vec<Endpoint>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Endpoint {
    pub address: u8,
    /// USB transfer type: 1 isochronous, 2 bulk, 3 interrupt.
    pub kind: u8,
    /// `wMaxPacketSize` as in the descriptor.
    pub raw_max_packet_size: u16,
    pub interval: u8,
}

impl Configuration {
    /// Parses a configuration descriptor with everything that follows it.
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        let mut config = Self { value: *bytes.get(5)?, settings: Vec::new() };
        let mut rest = bytes;
        while let [length, kind, ..] = *rest {
            let length = usize::from(length);
            if length < 2 || length > rest.len() {
                break;
            }
            let (d, tail) = rest.split_at(length);
            rest = tail;
            match kind {
                4 if length >= 9 => config.settings.push(AltSetting {
                    interface: d[2],
                    alt: d[3],
                    class: d[5],
                    subclass: d[6],
                    protocol: d[7],
                    endpoints: Vec::new(),
                }),
                5 if length >= 7 => {
                    if let Some(setting) = config.settings.last_mut() {
                        setting.endpoints.push(Endpoint {
                            address: d[2],
                            kind: d[3] & 3,
                            raw_max_packet_size: u16::from_le_bytes([d[4], d[5]]),
                            interval: d[6],
                        });
                    }
                }
                _ => {}
            }
        }
        Some(config)
    }

    /// The interface numbers, in descriptor order.
    pub fn interfaces(&self) -> Vec<u8> {
        let mut list = Vec::new();
        for s in &self.settings {
            if !list.contains(&s.interface) {
                list.push(s.interface);
            }
        }
        list
    }

    pub fn setting(&self, interface: u8, alt: u8) -> Option<&AltSetting> {
        self.settings.iter().find(|s| (s.interface, s.alt) == (interface, alt))
    }
}

/// A control transfer's setup packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup {
    pub request_type: u8,
    pub request: u8,
    pub value: u16,
    pub index: u16,
    pub length: u16,
}

/// Data for a bulk, interrupt or control transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Buffer {
    /// Read up to this many bytes.
    In(usize),
    Out(Vec<u8>),
}

/// Result of a bulk, interrupt or control transfer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completion {
    pub status: Status,
    /// Bytes received (IN transfers).
    pub data: Vec<u8>,
    /// Bytes transferred in either direction.
    pub actual: usize,
}

impl Completion {
    pub fn failed(status: Status) -> Self {
        Self { status, data: Vec::new(), actual: 0 }
    }
}

/// Consecutive packets for an isochronous endpoint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IsoBuffer {
    /// Read `packets` packets of up to `size` bytes.
    In {
        packets: usize,
        size: usize,
    },
    Out(Vec<Vec<u8>>),
}

/// Result of an isochronous request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IsoCompletion {
    pub status: Status,
    /// Status and received data of each packet.
    pub packets: Vec<(Status, Vec<u8>)>,
}

/// Called once with a transfer's result, on any thread.
pub type Done = Box<dyn FnOnce(Completion) + Send>;
/// Called once with an isochronous request's result, on any thread.
pub type IsoDone = Box<dyn FnOnce(IsoCompletion) + Send>;

/// An opened device. Dropping it gives the device back to the system.
///
/// Transfers complete through callbacks; transfers of one endpoint complete in
/// the order they were submitted. The other methods block until done.
pub trait UsbDevice: Send {
    fn info(&self) -> &DeviceInfo;

    /// The active configuration, if the device is configured.
    fn configuration(&self) -> Option<&Configuration>;

    fn set_configuration(&mut self, value: u8) -> Result<(), Status>;

    /// Selects an alternate setting. Transfers on the interface are aborted.
    fn set_alt_setting(&mut self, interface: u8, alt: u8) -> Result<(), Status>;

    fn control(&mut self, setup: Setup, buffer: Buffer, done: Done);

    /// Starts aborting all control transfers.
    fn abort_control(&mut self);

    /// Submits a bulk or interrupt transfer.
    fn submit(&mut self, endpoint: u8, buffer: Buffer, done: Done);

    /// Submits an isochronous request that directly follows the previous one.
    fn submit_iso(&mut self, endpoint: u8, buffer: IsoBuffer, done: IsoDone);

    /// Starts aborting all transfers of an endpoint. They complete as
    /// [`Status::Cancelled`] (unless they finished before).
    fn abort(&mut self, endpoint: u8);

    fn clear_halt(&mut self, endpoint: u8) -> Result<(), Status>;

    /// Resets the device and opens it again in the same configuration. After
    /// an error the device is lost.
    fn reset(&mut self) -> Result<(), UsbError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn info(serial: &str) -> DeviceInfo {
        DeviceInfo {
            id: DeviceId { location: 1, vendor_id: 0x1366, product_id: 0x0101 },
            manufacturer: Some("SEGGER".into()),
            product: Some("J-Link".into()),
            serial: Some(serial.into()),
            speed: Speed::Full,
            version_bcd: 0x100,
            class: 0,
            subclass: 0,
            protocol: 0,
            interface_classes: vec![0xff],
        }
    }

    #[test]
    fn selectors() {
        let s: DeviceSelector = "1366:0101".parse().unwrap();
        assert_eq!((s.vendor_id, s.product_id, s.serial.as_deref()), (0x1366, 0x0101, None));
        let s: DeviceSelector = "1366:101:AB:12".parse().unwrap();
        assert_eq!(s.serial.as_deref(), Some("AB:12"));
        assert_eq!(s.to_string(), "1366:0101:AB:12");
        for bad in ["", "1366", "1366:", "xyz:1", "+1:2", "12345:1"] {
            assert!(bad.parse::<DeviceSelector>().is_err(), "{bad:?}");
        }
        let two = [info("1"), info("2")];
        assert!("1366:0101".parse::<DeviceSelector>().unwrap().select(&two).is_err());
        assert_eq!("1366:0101:2".parse::<DeviceSelector>().unwrap().select(&two), Ok(&two[1]));
        assert!("1366:0102".parse::<DeviceSelector>().unwrap().select(&two).is_err());
    }

    #[test]
    fn names() {
        let mut d = info("1");
        assert_eq!(d.name(), "SEGGER J-Link");
        d.product = Some("SEGGER J-Link".into());
        assert_eq!(d.name(), "SEGGER J-Link");
        (d.manufacturer, d.product) = (None, None);
        assert_eq!(d.name(), "USB device 1366:0101");
    }

    #[test]
    fn configuration_descriptor() {
        let bytes = [
            9, 2, 48, 0, 1, 1, 0, 0x80, 50, // configuration 1
            9, 4, 0, 0, 1, 0xff, 1, 2, 0, // interface 0 alt 0
            7, 5, 0x81, 2, 0x00, 0x02, 0, // bulk IN, 512
            5, 0x24, 0, 0, 0, // class-specific
            9, 4, 0, 1, 1, 0xff, 1, 2, 0, // interface 0 alt 1
            7, 5, 0x83, 1, 0x00, 0x14, 1, // isochronous IN, 3 x 1024
        ];
        let c = Configuration::parse(&bytes).unwrap();
        assert_eq!((c.value, c.interfaces()), (1, vec![0]));
        assert_eq!(c.setting(0, 0).unwrap().endpoints[0].raw_max_packet_size, 512);
        let iso = c.setting(0, 1).unwrap().endpoints[0];
        assert_eq!((iso.address, iso.kind, iso.raw_max_packet_size), (0x83, 1, 0x1400));
        assert!(c.setting(1, 0).is_none());
        for cut in 0..bytes.len() {
            let _ = Configuration::parse(&bytes[..cut]); // must not panic
        }
    }
}
