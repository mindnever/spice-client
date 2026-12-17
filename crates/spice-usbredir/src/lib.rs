//! USB redirection: makes a local USB device available to a virtual machine
//! through the [usbredir] protocol.
//!
//! * [`proto`]: the wire format (no I/O).
//! * [`host`]: executes the guest's requests on a [`UsbDevice`].
//! * [`list_devices`] and [`open`]: access to the devices of this computer,
//!   currently on macOS only.
//!
//! The transport is up to the caller; SPICE carries the protocol in `usbredir`
//! channels.
//!
//! [usbredir]: https://gitlab.freedesktop.org/spice/usbredir

pub mod device;
pub mod host;
#[cfg(target_os = "macos")]
mod macos;
pub mod proto;

use std::sync::Arc;

pub use device::{DeviceId, DeviceInfo, DeviceSelector, UsbDevice, UsbError};

/// Whether this platform can redirect USB devices.
pub const SUPPORTED: bool = cfg!(target_os = "macos");

/// The USB devices connected to this computer, without hubs.
pub fn list_devices() -> Vec<DeviceInfo> {
    #[cfg(target_os = "macos")]
    return macos::list_devices();
    #[cfg(not(target_os = "macos"))]
    Vec::new()
}

/// Whether devices can be taken away from the system's drivers. Otherwise only
/// devices that no driver or program uses can be opened.
pub fn can_capture() -> bool {
    #[cfg(target_os = "macos")]
    return macos::can_capture();
    #[cfg(not(target_os = "macos"))]
    false
}

/// Opens a device for exclusive use. `on_unplug` is called, on any thread, when
/// the device goes away on its own. Blocks while the device is being opened.
pub fn open(id: DeviceId, on_unplug: Arc<dyn Fn() + Send + Sync>) -> Result<Box<dyn UsbDevice>, UsbError> {
    #[cfg(target_os = "macos")]
    return macos::open(id, on_unplug);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (id, on_unplug);
        Err(UsbError::Unsupported)
    }
}
