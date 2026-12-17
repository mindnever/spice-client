//! USB forwarding as seen by the user interface.

use std::collections::BTreeSet;

use spice_session::usb_devices::{DeviceId, DeviceInfo, DeviceSelector, list_devices};
use spice_session::{SessionHandle, UsbEvent};
use tracing::{info, warn};

/// USB state of one viewer window.
#[derive(Debug, Default)]
pub struct UsbState {
    /// Devices from the command line that are not forwarded yet.
    requested: Vec<DeviceSelector>,
    /// Devices the virtual machine can take (`None`: not known yet).
    channels: Option<usize>,
    /// Devices being forwarded, or about to be.
    devices: BTreeSet<DeviceId>,
    /// Problems to show to the user.
    errors: Vec<String>,
}

impl UsbState {
    pub fn new(requested: Vec<DeviceSelector>) -> Self {
        Self { requested, ..Default::default() }
    }

    /// Forwards the devices from the command line once the session is ready.
    pub fn attach_requested(&mut self, session: Option<&SessionHandle>) {
        if let (Some(session), Some(_)) = (session, self.channels)
            && !self.requested.is_empty()
        {
            let available = list_devices();
            for device in self.take_requested(&available) {
                session.usb_attach(device);
            }
        }
    }

    fn take_requested(&mut self, available: &[DeviceInfo]) -> Vec<DeviceId> {
        let mut found = Vec::new();
        for selector in std::mem::take(&mut self.requested) {
            match selector.select(available) {
                Ok(device) if self.devices.insert(device.id) => found.push(device.id),
                Ok(_) => {}
                Err(e) => self.errors.push(e.to_string()),
            }
        }
        found
    }

    /// Starts or stops forwarding a device.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn set_forwarded(&mut self, session: &SessionHandle, device: DeviceId, forward: bool) {
        if !forward {
            session.usb_detach(device); // `Detached` follows
        } else if self.devices.insert(device) {
            session.usb_attach(device);
        }
    }

    pub fn event(&mut self, event: UsbEvent) {
        match event {
            UsbEvent::Channels { total } => {
                info!(total, "USB redirection channels");
                self.channels = Some(total);
            }
            UsbEvent::Attached(device) => info!(?device, "USB device forwarded"),
            UsbEvent::Detached { device, error } => {
                info!(?device, "USB device no longer forwarded");
                self.devices.remove(&device);
                if let Some(error) = error {
                    let name = list_devices().iter().find(|d| d.id == device).map(DeviceInfo::name);
                    let name = name.unwrap_or_else(|| "the USB device".into());
                    self.errors.push(format!("Cannot use {name} in the virtual machine: {error}."));
                }
            }
        }
    }

    /// The problems since the last call, as one text.
    pub fn take_error(&mut self) -> Option<String> {
        let errors = std::mem::take(&mut self.errors);
        for e in &errors {
            warn!("USB: {e}");
        }
        (!errors.is_empty()).then(|| errors.join("\n"))
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn devices(&self) -> &BTreeSet<DeviceId> {
        &self.devices
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn channels(&self) -> Option<usize> {
        self.channels
    }
}

/// What the "USB" menu shows besides the list of devices.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct UsbMenu {
    /// Title of the window the devices go to, if it has a running session.
    pub window: Option<String>,
    pub channels: usize,
    /// Devices forwarded by that window.
    pub here: BTreeSet<DeviceId>,
    /// Devices forwarded by other windows.
    pub elsewhere: BTreeSet<DeviceId>,
}

/// How a device appears in the "USB" menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub struct MenuState {
    pub checked: bool,
    pub enabled: bool,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl UsbMenu {
    /// A line that explains the menu's state, shown above the devices.
    pub fn heading(&self, devices: usize) -> String {
        match &self.window {
            None => "Not Connected".into(),
            Some(_) if self.channels == 0 => "The Virtual Machine Has No USB Redirection".into(),
            Some(_) if devices == 0 => "No USB Devices".into(),
            Some(window) if self.here.len() >= self.channels => {
                format!("“{window}” – {} of {} Devices in Use", self.here.len(), self.channels)
            }
            Some(window) => format!("Forward to “{window}”"),
        }
    }

    /// The state of one device; `None` hides the list.
    pub fn device(&self, id: DeviceId) -> Option<MenuState> {
        if self.window.is_none() || self.channels == 0 {
            return None;
        }
        let checked = self.here.contains(&id);
        let free = self.here.len() < self.channels && !self.elsewhere.contains(&id);
        Some(MenuState { checked, enabled: checked || free })
    }
}

/// The device list for `--list-usb`.
pub fn describe_devices(devices: &[DeviceInfo]) -> String {
    let mut out = String::new();
    for d in devices {
        let selector =
            DeviceSelector { vendor_id: d.id.vendor_id, product_id: d.id.product_id, serial: d.serial.clone() };
        out += &format!("{selector}  {}\n", d.name());
    }
    if out.is_empty() { "no USB devices found\n".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spice_session::usb_devices::device::Speed;

    fn device(product_id: u16) -> DeviceInfo {
        DeviceInfo {
            id: DeviceId { location: product_id.into(), vendor_id: 0x1234, product_id },
            manufacturer: None,
            product: Some("Thing".into()),
            serial: Some("S1".into()),
            speed: Speed::High,
            version_bcd: 0,
            class: 0,
            subclass: 0,
            protocol: 0,
            interface_classes: vec![],
        }
    }

    #[test]
    fn requested_devices() {
        let selectors = ["1234:1", "1234:1:S1", "1234:9"].map(|s| s.parse().unwrap());
        let mut usb = UsbState::new(selectors.to_vec());
        let list = [device(1), device(2)];
        assert_eq!(usb.take_requested(&list), [list[0].id], "once, although selected twice");
        assert!(usb.take_error().unwrap().contains("1234:0009"));
        assert_eq!(usb.take_error(), None);
        assert!(usb.take_requested(&list).is_empty());
        usb.event(UsbEvent::Detached { device: list[0].id, error: None });
        assert!(usb.devices().is_empty());
        assert_eq!(usb.take_error(), None);
    }

    #[test]
    fn menu() {
        let (a, b, c) = (device(1).id, device(2).id, device(3).id);
        let mut menu = UsbMenu::default();
        assert_eq!((menu.heading(3).as_str(), menu.device(a)), ("Not Connected", None));
        menu.window = Some("VM".into());
        assert_eq!(menu.device(a), None);
        menu.channels = 2;
        menu.here.insert(a);
        menu.elsewhere.insert(b);
        assert_eq!(menu.device(a), Some(MenuState { checked: true, enabled: true }));
        assert_eq!(menu.device(b), Some(MenuState { checked: false, enabled: false }));
        assert_eq!(menu.device(c), Some(MenuState { checked: false, enabled: true }));
        menu.channels = 1;
        assert_eq!(menu.device(c), Some(MenuState { checked: false, enabled: false }));
        assert_eq!(menu.device(a), Some(MenuState { checked: true, enabled: true }));
        assert!(menu.heading(3).contains("1 of 1"));
    }

    #[test]
    fn device_list() {
        assert_eq!(describe_devices(&[device(1)]), "1234:0001:S1  Thing\n");
    }
}
