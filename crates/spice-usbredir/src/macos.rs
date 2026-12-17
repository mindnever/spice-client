//! USB device access through Apple's `IOUSBHost` framework.
//!
//! The framework and IOKit can only be called with `unsafe`; this is the only
//! file in the crate that allows it. Rules the code relies on:
//!
//! * IOKit hands out service handles that must be released once: [`Service`].
//! * A transfer's buffer belongs to the system from submission to completion.
//!   The completion block owns the buffer and is the only code that reads it.
//! * Completion blocks run on queues owned by the framework. They only copy
//!   data and call the (`Send`) callback.
#![allow(unsafe_code)]

use std::ffi::{CStr, c_void};
use std::ptr::{self, NonNull};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use block2::RcBlock;
use objc2::AnyThread;
use objc2::rc::Retained;
use objc2_core_foundation::{CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType};
use objc2_foundation::{NSError, NSMutableData};
use objc2_io_kit::{
    IOIteratorNext, IOObjectConformsTo, IOObjectRelease, IORegistryEntryCreateCFProperty,
    IORegistryEntryGetChildIterator, IOReturn, IOServiceAuthorize, IOServiceGetMatchingServices, IOServiceMatching,
    IOUSBConfigurationDescriptor, IOUSBDeviceRequest, io_iterator_t, io_service_t, kIOMessageServiceIsTerminated,
    kIOReturnAborted, kIOReturnBadArgument, kIOReturnExclusiveAccess, kIOReturnInternalError, kIOReturnOverrun,
    kIOReturnSuccess, kIOReturnTimeout, kIOReturnUnderrun, kIOServiceInteractionAllowed, kIOUSBPipeStalled,
};
use objc2_io_usb_host::{
    IOUSBHostAbortOption, IOUSBHostDevice, IOUSBHostInterface, IOUSBHostIsochronousTransaction,
    IOUSBHostIsochronousTransactionOptions, IOUSBHostIsochronousTransferOptions, IOUSBHostObject,
    IOUSBHostObjectInitOptions, IOUSBHostPipe,
};
use tracing::{debug, info, warn};

use crate::device::{
    Buffer, Completion, Configuration, DeviceId, DeviceInfo, Done, IsoBuffer, IsoCompletion, IsoDone, Setup, Speed,
    UsbDevice, UsbError,
};
use crate::proto::Status;

/// `kUSBHostReturnPipeStalled`, missing from the bindings.
const PIPE_STALLED: u32 = 0xe000_5000;
/// `kIOUSBTransactionTimeout`.
const TRANSACTION_TIMEOUT: u32 = 0xe000_4051;
/// The USB specification's limit for control transfers, in seconds.
const CONTROL_TIMEOUT: f64 = 5.0;
/// How long a device may take to come back after a reset.
const RESET_TIMEOUT: Duration = Duration::from_secs(5);
/// How long interfaces may take to appear after a configuration change.
const INTERFACE_TIMEOUT: Duration = Duration::from_secs(2);
const POLL_INTERVAL: Duration = Duration::from_millis(10);

const HINT: &str = " (taking it over needs root or the com.apple.vm.device-access entitlement)";

/// Called when the device is unplugged.
type OnUnplug = Arc<dyn Fn() + Send + Sync>;

// ----- IOKit registry --------------------------------------------------------

/// An owned IOKit service handle.
#[derive(Debug)]
struct Service(io_service_t);

impl Drop for Service {
    fn drop(&mut self) {
        IOObjectRelease(self.0);
    }
}

impl Service {
    fn property(&self, key: &str) -> Option<CFRetained<CFType>> {
        // SAFETY: the handle is valid; the function returns an owned object or null.
        unsafe { IORegistryEntryCreateCFProperty(self.0, Some(&CFString::from_str(key)), None, 0) }
    }

    fn number(&self, key: &str) -> Option<i64> {
        self.property(key)?.downcast_ref::<CFNumber>()?.as_i64()
    }

    fn text(&self, keys: &[&str]) -> Option<String> {
        let text = keys.iter().find_map(|k| Some(self.property(k)?.downcast_ref::<CFString>()?.to_string()))?;
        Some(text.trim().to_owned()).filter(|t| !t.is_empty())
    }

    fn device_id(&self) -> Option<DeviceId> {
        Some(DeviceId {
            location: self.number("locationID")? as u32,
            vendor_id: self.number("idVendor")? as u16,
            product_id: self.number("idProduct")? as u16,
        })
    }

    /// The interfaces of a device and their numbers.
    fn interfaces(&self) -> Vec<(u8, Service)> {
        let mut iterator: io_iterator_t = 0;
        // SAFETY: `IOService` is a valid plane name and `iterator` receives an owned handle.
        let result = unsafe { IORegistryEntryGetChildIterator(self.0, &mut name(c"IOService"), &mut iterator) };
        if result != 0 {
            return Vec::new();
        }
        collect(iterator)
            .into_iter()
            // SAFETY: the handle and the class name are valid.
            .filter(|s| unsafe { IOObjectConformsTo(s.0, &mut name(c"IOUSBHostInterface")) })
            .filter_map(|s| Some((s.number("bInterfaceNumber")? as u8, s)))
            .collect()
    }

    fn info(&self) -> Option<DeviceInfo> {
        let byte = |key| self.number(key).unwrap_or(0) as u8;
        Some(DeviceInfo {
            id: self.device_id()?,
            manufacturer: self.text(&["USB Vendor Name", "kUSBVendorString"]),
            product: self.text(&["USB Product Name", "kUSBProductString"]),
            serial: self.text(&["USB Serial Number", "kUSBSerialNumberString"]),
            speed: match self.number("Device Speed") {
                Some(0) => Speed::Low,
                Some(1) => Speed::Full,
                Some(2) => Speed::High,
                Some(3..) => Speed::Super,
                _ => Speed::Unknown,
            },
            version_bcd: self.number("bcdDevice").unwrap_or(0) as u16,
            class: byte("bDeviceClass"),
            subclass: byte("bDeviceSubClass"),
            protocol: byte("bDeviceProtocol"),
            interface_classes: self
                .interfaces()
                .iter()
                .filter_map(|(_, s)| s.number("bInterfaceClass"))
                .map(|c| c as u8)
                .collect(),
        })
    }
}

/// An `io_name_t`: a NUL-terminated name in a fixed-size array.
fn name(text: &CStr) -> [std::ffi::c_char; 128] {
    let mut out = [0; 128];
    for (o, b) in out.iter_mut().zip(text.to_bytes()) {
        *o = *b as std::ffi::c_char;
    }
    out
}

/// Takes all services out of an iterator and releases it.
fn collect(iterator: io_iterator_t) -> Vec<Service> {
    let list = std::iter::from_fn(|| Some(IOIteratorNext(iterator)).filter(|s| *s != 0).map(Service)).collect();
    IOObjectRelease(iterator);
    list
}

fn devices() -> Vec<Service> {
    // SAFETY: the class name is a valid C string.
    let Some(matching) = (unsafe { IOServiceMatching(c"IOUSBHostDevice".as_ptr()) }) else { return Vec::new() };
    // SAFETY: a mutable dictionary is a dictionary.
    let matching: CFRetained<CFDictionary> = unsafe { CFRetained::cast_unchecked(matching) };
    let mut iterator: io_iterator_t = 0;
    // SAFETY: port 0 is the default port; `iterator` receives an owned handle.
    let result = unsafe { IOServiceGetMatchingServices(0, Some(matching), &mut iterator) };
    if result == 0 { collect(iterator) } else { Vec::new() }
}

fn find(id: DeviceId) -> Option<Service> {
    devices().into_iter().find(|s| s.device_id() == Some(id))
}

/// The connected devices, without hubs.
pub(crate) fn list_devices() -> Vec<DeviceInfo> {
    let mut list: Vec<_> = devices().iter().filter_map(Service::info).filter(|d| d.class != 9).collect();
    list.sort_by_key(|d| d.id);
    list
}

// ----- permission to take devices from their drivers ---------------------------

#[link(name = "Security", kind = "framework")]
unsafe extern "C" {
    fn SecTaskCreateFromSelf(allocator: *const c_void) -> Option<NonNull<CFType>>;
    fn SecTaskCopyValueForEntitlement(
        task: &CFType,
        entitlement: &CFString,
        error: *mut *mut c_void,
    ) -> Option<NonNull<CFType>>;
}

unsafe extern "C" {
    safe fn geteuid() -> u32;
}

pub(crate) fn can_capture() -> bool {
    geteuid() == 0 || has_capture_entitlement()
}

fn has_capture_entitlement() -> bool {
    // SAFETY: both functions follow the Create/Copy rule, so the results are owned.
    let value = unsafe {
        SecTaskCreateFromSelf(ptr::null()).map(|t| CFRetained::from_raw(t)).and_then(|task| {
            let key = CFString::from_static_str("com.apple.vm.device-access");
            SecTaskCopyValueForEntitlement(&task, &key, ptr::null_mut()).map(|v| CFRetained::from_raw(v))
        })
    };
    value.is_some_and(|v| v.downcast_ref::<CFBoolean>().is_some_and(CFBoolean::as_bool))
}

// ----- errors ------------------------------------------------------------------

fn status_of(code: u32) -> Status {
    #[allow(non_upper_case_globals)]
    match code {
        0 | kIOReturnUnderrun => Status::Success,
        kIOReturnAborted => Status::Cancelled,
        PIPE_STALLED | kIOUSBPipeStalled => Status::Stall,
        kIOReturnTimeout | TRANSACTION_TIMEOUT => Status::Timeout,
        kIOReturnOverrun => Status::Babble,
        kIOReturnBadArgument => Status::Invalid,
        _ => Status::IoError,
    }
}

fn code_of(error: Option<&NSError>) -> u32 {
    error.map_or(kIOReturnInternalError, |e| e.code() as u32)
}

fn result_of(result: Result<(), Retained<NSError>>) -> Result<(), Status> {
    result.map_err(|e| match status_of(code_of(Some(&e))) {
        Status::Success => Status::IoError,
        status => status,
    })
}

fn open_error(what: &str, code: u32) -> UsbError {
    // Interfaces held by a driver fail with an internal error.
    if code == kIOReturnExclusiveAccess || code == kIOReturnInternalError {
        UsbError::Busy(HINT)
    } else {
        UsbError::Other(format!("cannot open the {what} (error {code:#x})"))
    }
}

// ----- opening --------------------------------------------------------------------

/// The framework objects of an opened device.
struct Handles {
    /// Missing if a system driver keeps it but leaves the interfaces free.
    device: Option<Retained<IOUSBHostDevice>>,
    interfaces: Vec<(u8, Retained<IOUSBHostInterface>)>,
    pipes: Vec<(u8, Retained<IOUSBHostPipe>)>,
    captured: bool,
    /// Cleared before we end the device object ourselves.
    watching: Arc<AtomicBool>,
}

// SAFETY: the framework's objects may be used from any thread (it serialises
// access with its own queues), and `Handles` has a single owner.
unsafe impl Send for Handles {}

impl Drop for Handles {
    fn drop(&mut self) {
        self.watching.store(false, Ordering::Relaxed);
        self.pipes.clear();
        // SAFETY: `destroy` may be called at any time; nothing uses the objects afterwards.
        unsafe {
            for (_, interface) in &self.interfaces {
                interface.destroy();
            }
            if let Some(device) = &self.device {
                device.destroy();
            }
        }
    }
}

type InterestBlock = RcBlock<dyn Fn(NonNull<IOUSBHostObject>, u32, *mut c_void)>;

/// A block that reports the end of a device object, unless `watching` is cleared.
fn interest_block(watching: &Arc<AtomicBool>, on_unplug: &OnUnplug) -> InterestBlock {
    let (watching, on_unplug) = (watching.clone(), on_unplug.clone());
    RcBlock::new(move |_: NonNull<IOUSBHostObject>, message: u32, _: *mut c_void| {
        if message == kIOMessageServiceIsTerminated && watching.swap(false, Ordering::Relaxed) {
            on_unplug();
        }
    })
}

fn open_device(
    service: &Service,
    options: IOUSBHostObjectInitOptions,
    interest: &InterestBlock,
) -> Result<Retained<IOUSBHostDevice>, u32> {
    let mut error = None;
    // SAFETY: the handle is valid during the call (the object takes its own
    // reference) and the block is copied by the framework.
    let device = unsafe {
        IOUSBHostDevice::initWithIOService_options_queue_error_interestHandler(
            IOUSBHostDevice::alloc(),
            service.0,
            options,
            None,
            Some(&mut error),
            RcBlock::as_ptr(interest),
        )
    };
    device.ok_or_else(|| code_of(error.as_deref()))
}

fn open_interface(service: &Service, interest: &InterestBlock) -> Result<Retained<IOUSBHostInterface>, u32> {
    let mut error = None;
    // SAFETY: as in `open_device`.
    let interface = unsafe {
        IOUSBHostInterface::initWithIOService_options_queue_error_interestHandler(
            IOUSBHostInterface::alloc(),
            service.0,
            IOUSBHostObjectInitOptions::None,
            None,
            Some(&mut error),
            RcBlock::as_ptr(interest),
        )
    };
    interface.ok_or_else(|| code_of(error.as_deref()))
}

impl Handles {
    fn open(service: &Service, capture: bool, on_unplug: &OnUnplug) -> Result<Self, UsbError> {
        let watching = Arc::new(AtomicBool::new(true));
        let options =
            if capture { IOUSBHostObjectInitOptions::DeviceCapture } else { IOUSBHostObjectInitOptions::None };
        let device = match open_device(service, options, &interest_block(&watching, on_unplug)) {
            Ok(device) => Some(device),
            // The interfaces decide whether the device is really in use.
            Err(code) if code == kIOReturnExclusiveAccess && !capture => None,
            Err(code) => return Err(open_error("device", code)),
        };
        let mut handles = Self { device, interfaces: Vec::new(), pipes: Vec::new(), captured: capture, watching };
        // The system leaves devices without a driver for the whole device (or
        // whose driver was just removed) unconfigured.
        if let Some(value) = handles.missing_configuration() {
            debug!(value, "configuring the device");
            handles.configure(value).map_err(|s| UsbError::Other(format!("cannot configure it: {s:?}")))?;
        }
        handles.open_interfaces(service, on_unplug)?;
        if handles.device.is_none() && handles.interfaces.is_empty() {
            return Err(UsbError::Busy(HINT));
        }
        Ok(handles)
    }

    fn configure(&self, value: u8) -> Result<(), Status> {
        let Some(device) = &self.device else { return Err(Status::IoError) };
        // No drivers should start for the new interfaces: they are ours.
        // SAFETY: plain method call on a valid object.
        result_of(unsafe { device.configureWithValue_matchInterfaces_error(value.into(), false) })
    }

    /// The first configuration's value if no configuration is active.
    fn missing_configuration(&self) -> Option<u8> {
        let device = self.device.as_ref().filter(|_| self.configuration_bytes().is_none())?;
        // SAFETY: the result is null or a valid descriptor owned by the device object.
        unsafe { device.configurationDescriptorWithIndex_error(0, None).as_ref().map(|d| d.bConfigurationValue) }
    }

    /// A copy of the active configuration's descriptors.
    fn configuration_bytes(&self) -> Option<Vec<u8>> {
        // SAFETY: plain method calls on valid objects.
        let descriptor: *const IOUSBConfigurationDescriptor = match (&self.device, self.interfaces.first()) {
            (Some(device), _) => unsafe { device.configurationDescriptor() },
            (None, Some((_, interface))) => unsafe { interface.configurationDescriptor() }.as_ptr(),
            (None, None) => return None,
        };
        let descriptor = NonNull::new(descriptor.cast_mut())?;
        // SAFETY: the framework returns a complete, validated descriptor of
        // `wTotalLength` bytes that lives as long as the object.
        unsafe {
            let length = u16::from_le((&raw const (*descriptor.as_ptr()).wTotalLength).read_unaligned());
            Some(std::slice::from_raw_parts(descriptor.as_ptr().cast::<u8>(), length.into()).to_vec())
        }
    }

    /// Opens all interfaces of the active configuration, waiting for them to appear.
    fn open_interfaces(&mut self, service: &Service, on_unplug: &OnUnplug) -> Result<(), UsbError> {
        // Without the device object the descriptor is only known once an interface is open.
        let wanted = self.configuration_bytes().and_then(|b| Configuration::parse(&b)).map(|c| c.interfaces());
        let deadline = Instant::now() + INTERFACE_TIMEOUT;
        let available = loop {
            let available = service.interfaces();
            let complete = |w: &Vec<u8>| w.iter().all(|n| available.iter().any(|(a, _)| a == n));
            if wanted.as_ref().is_none_or(complete) {
                break available;
            }
            if Instant::now() > deadline {
                return Err(UsbError::Other("the device's interfaces did not appear".into()));
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        // Normally the device object reports that the device is gone.
        let watching = if self.device.is_none() { self.watching.clone() } else { Arc::default() };
        let interest = interest_block(&watching, on_unplug);
        for (number, service) in available {
            let interface =
                open_interface(&service, &interest).map_err(|c| open_error(&format!("interface {number}"), c))?;
            self.interfaces.push((number, interface));
        }
        Ok(())
    }

    fn close_interfaces(&mut self) {
        self.pipes.clear();
        for (_, interface) in self.interfaces.drain(..) {
            // SAFETY: the object is not used afterwards.
            unsafe { interface.destroy() };
        }
    }

    /// The object for control requests.
    fn control_object(&self) -> Option<&IOUSBHostObject> {
        match (&self.device, self.interfaces.first()) {
            (Some(device), _) => Some(device),
            (None, Some((_, interface))) => Some(interface),
            (None, None) => None,
        }
    }

    fn pipe(&mut self, address: u8) -> Result<Retained<IOUSBHostPipe>, Status> {
        if let Some((_, pipe)) = self.pipes.iter().find(|(a, _)| *a == address) {
            return Ok(pipe.clone());
        }
        for (_, interface) in &self.interfaces {
            // SAFETY: plain method call on a valid object.
            if let Ok(pipe) = unsafe { interface.copyPipeWithAddress_error(address.into()) } {
                self.pipes.push((address, pipe.clone()));
                return Ok(pipe);
            }
        }
        Err(Status::Invalid)
    }
}

// ----- transfers -------------------------------------------------------------------

/// A callback that is used by whichever comes first: completion or a failed submission.
struct Once<T>(Arc<Mutex<Option<T>>>);

impl<T> Clone for Once<T> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<T> Once<T> {
    fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(Some(value))))
    }

    fn take(&self) -> Option<T> {
        self.0.lock().expect("callback lock").take()
    }
}

/// Copies the first `n` bytes out of a buffer whose transfer has completed.
fn received(data: &NSMutableData, n: usize) -> Vec<u8> {
    let mut bytes = data.to_vec();
    bytes.truncate(n);
    bytes
}

/// The buffer for a transfer (none if empty) and whether it receives data.
fn allocate(buffer: Buffer) -> Result<(Option<Retained<NSMutableData>>, bool), Status> {
    match buffer {
        Buffer::In(0) => Ok((None, true)),
        Buffer::In(n) => Ok((Some(NSMutableData::dataWithLength(n).ok_or(Status::IoError)?), true)),
        Buffer::Out(v) if v.is_empty() => Ok((None, false)),
        Buffer::Out(v) => Ok((Some(NSMutableData::from_vec(v)), false)),
    }
}

/// Submits a transfer: `enqueue` gets the buffer, a place for an error and the
/// completion block, and returns whether the transfer was accepted.
fn transfer(
    buffer: Buffer,
    done: Done,
    enqueue: impl FnOnce(Option<&NSMutableData>, &mut Option<Retained<NSError>>, &RcBlock<dyn Fn(IOReturn, usize)>) -> bool,
) {
    let (data, is_in) = match allocate(buffer) {
        Ok(b) => b,
        Err(status) => return done(Completion::failed(status)),
    };
    let done = Once::new(done);
    let block: RcBlock<dyn Fn(IOReturn, usize)> = {
        let (done, data) = (done.clone(), data.clone());
        RcBlock::new(move |code: IOReturn, actual: usize| {
            let Some(done) = done.take() else { return };
            if status_of(code as u32) == Status::IoError {
                debug!("USB transfer failed: {code:#x}");
            }
            let bytes = data.as_deref().filter(|_| is_in).map_or_else(Vec::new, |d| received(d, actual));
            done(Completion { status: status_of(code as u32), data: bytes, actual });
        })
    };
    let mut error = None;
    if !enqueue(data.as_deref(), &mut error, &block)
        && let Some(done) = done.take()
    {
        let code = code_of(error.as_deref());
        debug!("USB transfer not accepted: {code:#x}");
        done(Completion::failed(result_of_code(code)));
    }
}

/// The status for an error code that must not count as success.
fn result_of_code(code: u32) -> Status {
    match status_of(code) {
        Status::Success => Status::IoError,
        status => status,
    }
}

/// The transaction list of an isochronous request. The system writes to it
/// until the request completes, so it is only accessed through raw pointers.
struct Transactions(*mut [IOUSBHostIsochronousTransaction]);

// SAFETY: a plain heap allocation with a single owner.
unsafe impl Send for Transactions {}

impl Transactions {
    fn new(list: Vec<IOUSBHostIsochronousTransaction>) -> Self {
        Self(Box::into_raw(list.into_boxed_slice()))
    }

    fn first(&self) -> NonNull<IOUSBHostIsochronousTransaction> {
        NonNull::new(self.0.cast()).expect("boxes are not null")
    }

    /// The outcome of the transactions. Must only be called after completion.
    fn results(&self) -> Vec<IOUSBHostIsochronousTransaction> {
        // SAFETY: the allocation is valid and the system no longer writes to it.
        unsafe { (*self.0).to_vec() }
    }
}

impl Drop for Transactions {
    fn drop(&mut self) {
        // SAFETY: created by `Box::into_raw` and dropped once.
        drop(unsafe { Box::from_raw(self.0) });
    }
}

// ----- the device -------------------------------------------------------------------

struct MacDevice {
    info: DeviceInfo,
    service: Service,
    handles: Option<Handles>,
    configuration: Option<Configuration>,
    on_unplug: OnUnplug,
}

/// Opens a device for exclusive use, taking it from its driver if permitted.
pub(crate) fn open(id: DeviceId, on_unplug: OnUnplug) -> Result<Box<dyn UsbDevice>, UsbError> {
    let service = find(id).ok_or(UsbError::NotFound)?;
    let info = service.info().ok_or(UsbError::NotFound)?;
    let handles = match Handles::open(&service, false, &on_unplug) {
        Err(UsbError::Busy(_)) if geteuid() == 0 => Handles::open(&service, true, &on_unplug)?,
        Err(UsbError::Busy(_)) if has_capture_entitlement() => {
            let result = IOServiceAuthorize(service.0, kIOServiceInteractionAllowed);
            if result != kIOReturnSuccess {
                return Err(UsbError::Other(format!("access to the device was not authorised ({:#x})", result as u32)));
            }
            // The authorisation only applies to handles obtained afterwards.
            let service = find(id).ok_or(UsbError::NotFound)?;
            Handles::open(&service, true, &on_unplug)?
        }
        result => result?,
    };
    info!(name = info.name(), captured = handles.captured, "opened USB device");
    let mut device = MacDevice { info, service, handles: Some(handles), configuration: None, on_unplug };
    device.load_configuration();
    Ok(Box::new(device))
}

impl MacDevice {
    fn load_configuration(&mut self) {
        let bytes = self.handles.as_ref().and_then(Handles::configuration_bytes);
        self.configuration = bytes.and_then(|b| Configuration::parse(&b));
    }

    fn handles(&mut self) -> Result<&mut Handles, Status> {
        self.handles.as_mut().ok_or(Status::IoError)
    }

    fn pipe(&mut self, endpoint: u8) -> Result<Retained<IOUSBHostPipe>, Status> {
        self.handles()?.pipe(endpoint)
    }
}

impl UsbDevice for MacDevice {
    fn info(&self) -> &DeviceInfo {
        &self.info
    }

    fn configuration(&self) -> Option<&Configuration> {
        self.configuration.as_ref()
    }

    fn set_configuration(&mut self, value: u8) -> Result<(), Status> {
        let on_unplug = self.on_unplug.clone();
        let handles = self.handles.as_mut().ok_or(Status::IoError)?;
        if handles.device.is_none() {
            return Err(Status::IoError); // the system's driver decides
        }
        handles.close_interfaces();
        let result = handles.configure(value);
        let opened = handles.open_interfaces(&self.service, &on_unplug);
        self.load_configuration();
        result?;
        opened.map_err(|e| {
            warn!("after a configuration change: {e}");
            Status::IoError
        })
    }

    fn set_alt_setting(&mut self, interface: u8, alt: u8) -> Result<(), Status> {
        let endpoints: Vec<u8> = self
            .configuration
            .iter()
            .flat_map(|c| &c.settings)
            .filter(|s| s.interface == interface)
            .flat_map(|s| s.endpoints.iter().map(|e| e.address))
            .collect();
        let handles = self.handles()?;
        // The existing pipe objects become invalid.
        handles.pipes.retain(|(address, _)| !endpoints.contains(address));
        let (_, object) = handles.interfaces.iter().find(|(n, _)| *n == interface).ok_or(Status::Invalid)?;
        // SAFETY: plain method call on a valid object.
        result_of(unsafe { object.selectAlternateSetting_error(alt.into()) })
    }

    fn control(&mut self, setup: Setup, buffer: Buffer, done: Done) {
        let Some(object) = self.handles.as_ref().and_then(Handles::control_object) else {
            return done(Completion::failed(Status::IoError));
        };
        let request = IOUSBDeviceRequest {
            bmRequestType: setup.request_type,
            bRequest: setup.request,
            wValue: setup.value,
            wIndex: setup.index,
            wLength: setup.length,
        };
        transfer(buffer, done, |data, error, block| {
            // SAFETY: `data` holds `wLength` bytes (the host checks this) and is
            // kept alive by the block, which the framework copies.
            unsafe {
                object.enqueueDeviceRequest_data_completionTimeout_error_completionHandler(
                    request,
                    data,
                    CONTROL_TIMEOUT,
                    Some(error),
                    RcBlock::as_ptr(block),
                )
            }
        });
    }

    fn abort_control(&mut self) {
        if let Some(object) = self.handles.as_ref().and_then(Handles::control_object) {
            // SAFETY: plain method call on a valid object.
            let _ = unsafe { object.abortDeviceRequestsWithOption_error(IOUSBHostAbortOption::Asynchronous) };
        }
    }

    fn submit(&mut self, endpoint: u8, buffer: Buffer, done: Done) {
        let pipe = match self.pipe(endpoint) {
            Ok(pipe) => pipe,
            Err(status) => return done(Completion::failed(status)),
        };
        transfer(buffer, done, |data, error, block| {
            // SAFETY: `data` is kept alive by the block, which the framework
            // copies. Timeout 0 means none (required for interrupt pipes).
            unsafe {
                pipe.enqueueIORequestWithData_completionTimeout_error_completionHandler(
                    data,
                    0.0,
                    Some(error),
                    RcBlock::as_ptr(block),
                )
            }
        });
    }

    fn submit_iso(&mut self, endpoint: u8, buffer: IsoBuffer, done: IsoDone) {
        let failed = |status| IsoCompletion { status, packets: Vec::new() };
        let pipe = match self.pipe(endpoint) {
            Ok(pipe) => pipe,
            Err(status) => return done(failed(status)),
        };
        let (sizes, bytes, is_in) = match buffer {
            IsoBuffer::In { packets, size } => (vec![size; packets], vec![0; packets * size], true),
            IsoBuffer::Out(list) => (list.iter().map(Vec::len).collect(), list.concat(), false),
        };
        let mut offset = 0;
        let transactions = sizes.iter().map(|&size| {
            let t = IOUSBHostIsochronousTransaction {
                status: kIOReturnInternalError as IOReturn,
                requestCount: size as u32,
                offset,
                completeCount: 0,
                timeStamp: 0,
                options: IOUSBHostIsochronousTransactionOptions::None,
            };
            offset += size as u32;
            t
        });
        let transactions = Transactions::new(transactions.collect());
        let (count, first) = (sizes.len(), transactions.first());
        // An empty buffer is not allowed, even if all packets are empty.
        let data = NSMutableData::from_vec(if bytes.is_empty() { vec![0] } else { bytes });
        let done = Once::new(done);
        let block = {
            let (done, data) = (done.clone(), data.clone());
            // The block owns the list, so it stays valid until completion.
            RcBlock::new(move |code: IOReturn, _: NonNull<IOUSBHostIsochronousTransaction>| {
                let Some(done) = done.take() else { return };
                let bytes = if is_in { data.to_vec() } else { Vec::new() };
                let packets = transactions.results().into_iter().map(|t| {
                    let (start, length) = (t.offset as usize, t.completeCount as usize);
                    let data = bytes.get(start..start + length).unwrap_or_default().to_vec();
                    (status_of(t.status as u32), data)
                });
                let packets = packets.collect();
                done(IsoCompletion { status: status_of(code as u32), packets });
            })
        };
        let mut error = None;
        // SAFETY: the block, which the framework copies, keeps the buffer and
        // the transaction list alive; every transaction lies inside the buffer.
        // Frame number 0 schedules the request right after the previous one.
        let accepted = unsafe {
            pipe.enqueueIORequestWithData_transactionList_transactionListCount_firstFrameNumber_options_error_completionHandler(
                &data,
                first,
                count,
                0,
                IOUSBHostIsochronousTransferOptions::None,
                Some(&mut error),
                RcBlock::as_ptr(&block),
            )
        };
        if !accepted && let Some(done) = done.take() {
            let code = code_of(error.as_deref());
            debug!("isochronous USB request not accepted: {code:#x}");
            done(failed(result_of_code(code)));
        }
    }

    fn abort(&mut self, endpoint: u8) {
        if let Ok(pipe) = self.pipe(endpoint) {
            // SAFETY: plain method call on a valid object.
            let _ = unsafe { pipe.abortWithOption_error(IOUSBHostAbortOption::Asynchronous) };
        }
    }

    fn clear_halt(&mut self, endpoint: u8) -> Result<(), Status> {
        let pipe = self.pipe(endpoint)?;
        // SAFETY: plain method call on a valid object.
        result_of(unsafe { pipe.clearStallWithError() })
    }

    fn reset(&mut self) -> Result<(), UsbError> {
        let Some(handles) = self.handles.take() else { return Err(UsbError::NotFound) };
        let Some(device) = &handles.device else {
            // Only the interfaces are ours, so the device cannot be reset.
            debug!("cannot reset a device whose driver is active");
            self.handles = Some(handles);
            return Ok(());
        };
        let previous = self.configuration.as_ref().map(|c| c.value);
        let old = registry_id(&self.service);
        handles.watching.store(false, Ordering::Relaxed);
        // SAFETY: plain method call on a valid object.
        unsafe { device.resetWithError() }
            .map_err(|e| UsbError::Other(format!("reset failed ({:#x})", code_of(Some(&e)))))?;
        let captured = handles.captured;
        drop(handles);

        // The system now sees a new device on the same port.
        let deadline = Instant::now() + RESET_TIMEOUT;
        let mut last = UsbError::NotFound;
        while Instant::now() < deadline {
            std::thread::sleep(POLL_INTERVAL);
            let Some(service) = find(self.info.id).filter(|s| registry_id(s) != old) else { continue };
            if service.info().is_none_or(|i| i.serial != self.info.serial) {
                continue;
            }
            // This can fail at first, while the system looks for drivers.
            match Handles::open(&service, captured, &self.on_unplug) {
                Ok(handles) => {
                    self.service = service;
                    self.handles = Some(handles);
                    self.load_configuration();
                    if let Some(value) = previous
                        && self.configuration.as_ref().map(|c| c.value) != Some(value)
                        && let Err(status) = self.set_configuration(value)
                    {
                        return Err(UsbError::Other(format!("cannot restore the configuration: {status:?}")));
                    }
                    return Ok(());
                }
                Err(e) => last = e,
            }
        }
        Err(last)
    }
}

fn registry_id(service: &Service) -> u64 {
    let mut id = 0;
    // SAFETY: the handle is valid and `id` receives the result.
    unsafe { objc2_io_kit::IORegistryEntryGetRegistryEntryID(service.0, &mut id) };
    id
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs a free device: `USB_TEST=VID:PID cargo test -p spice-usbredir -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a USB device"]
    fn handles_stay_balanced() {
        let selector: crate::DeviceSelector = std::env::var("USB_TEST").unwrap().parse().unwrap();
        let list = list_devices();
        let service = find(selector.select(&list).unwrap().id).unwrap();
        let references = || objc2_io_kit::IOObjectGetUserRetainCount(service.0);
        let before = references();
        for _ in 0..3 {
            let handles =
                objc2::rc::autoreleasepool(|_| Handles::open(&service, false, &(Arc::new(|| ()) as OnUnplug)));
            println!("while open: {}", references());
            drop(handles.unwrap());
            std::thread::sleep(Duration::from_millis(100));
            println!("after closing: {} (before: {before})", references());
        }
        assert_eq!(references(), before);
    }
}
