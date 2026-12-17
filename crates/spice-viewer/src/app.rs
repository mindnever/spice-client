//! The application: any number of viewer windows plus, on macOS, the native
//! connection manager.

use std::collections::HashMap;

use spice_session::usb_devices::DeviceId as UsbDeviceId;
use tracing::{info, warn};
use winit::application::ApplicationHandler;
use winit::event::{DeviceEvent, DeviceId, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::window::WindowId;

use crate::bookmarks::Connection;
use crate::viewer::{Close, Shared, Viewer, ViewerEvent, ViewerKey};

/// Events delivered to the UI thread.
#[derive(Debug)]
pub enum AppEvent {
    /// Something for one viewer window (session events, connection results…).
    Viewer(ViewerKey, ViewerEvent),
    /// A request from the connection manager.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Manager(ManagerRequest),
}

#[derive(Debug)]
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub enum ManagerRequest {
    /// Connect, replacing the session of the current viewer window or in a new one.
    Open { connection: Connection, new_window: bool },
    /// Start or stop forwarding a USB device to the current viewer window's guest.
    Usb { device: UsbDeviceId, forward: bool },
    /// The manager window was closed.
    Closed,
}

pub struct App {
    shared: Shared,
    /// Connection given on the command line, opened at startup.
    initial: Option<Connection>,
    started: bool,
    viewers: HashMap<WindowId, Viewer>,
    /// The viewer that had focus last: "the current view".
    focused: Option<WindowId>,
    #[cfg(target_os = "macos")]
    manager: Option<crate::ui::Manager>,
    exit_error: Option<String>,
}

impl App {
    pub fn new(shared: Shared, initial: Option<Connection>) -> Self {
        Self {
            shared,
            initial,
            started: false,
            viewers: HashMap::new(),
            focused: None,
            #[cfg(target_os = "macos")]
            manager: None,
            exit_error: None,
        }
    }

    pub fn exit_error(&self) -> Option<&str> {
        self.exit_error.as_deref()
    }

    fn open_new(&mut self, event_loop: &ActiveEventLoop, connection: Connection) {
        match Viewer::open(event_loop, self.shared.clone(), connection) {
            Ok(viewer) => {
                self.focused = Some(viewer.id());
                self.viewers.insert(viewer.id(), viewer);
            }
            Err(e) => self.report(event_loop, e),
        }
    }

    /// Opens `connection` in the current viewer window (or a new one if there is none).
    fn open_here(&mut self, event_loop: &ActiveEventLoop, connection: Connection) {
        let target =
            self.focused.filter(|id| self.viewers.contains_key(id)).or_else(|| self.viewers.keys().next().copied());
        let Some(viewer) = target.and_then(|id| self.viewers.remove(&id)) else {
            self.open_new(event_loop, connection);
            return;
        };
        let viewer = viewer.reconnect(connection);
        viewer.focus();
        self.focused = Some(viewer.id());
        self.viewers.insert(viewer.id(), viewer);
    }

    /// Shows an error: in the connection manager when it has been used in
    /// this run, otherwise it becomes the program's exit error.
    fn report(&mut self, event_loop: &ActiveEventLoop, error: String) {
        warn!("{error}");
        #[cfg(target_os = "macos")]
        if let Some(manager) = self.manager.as_ref().filter(|m| m.was_shown()) {
            manager.show(false);
            manager.alert(&error);
            return;
        }
        self.exit_error = Some(error);
        self.exit_if_idle(event_loop);
    }

    /// Acts on a viewer's request to close.
    fn reap(&mut self, event_loop: &ActiveEventLoop, id: WindowId) {
        let Some(close) = self.viewers.get_mut(&id).and_then(|v| v.close.take()) else { return };
        if let Some(viewer) = self.viewers.remove(&id) {
            viewer.end_session();
        }
        if self.focused == Some(id) {
            self.focused = None;
        }
        match close {
            Close::Quiet => self.exit_if_idle(event_loop),
            Close::Error(e) => self.report(event_loop, e),
        }
    }

    fn manager_visible(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.manager.as_ref().is_some_and(|m| m.is_visible())
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Quits once no window is left.
    fn exit_if_idle(&self, event_loop: &ActiveEventLoop) {
        if self.viewers.is_empty() && !self.manager_visible() {
            info!("no windows left");
            event_loop.exit();
        }
    }

    /// Tells the "USB" menu about the current window and its devices.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    fn update_usb(&self) {
        #[cfg(target_os = "macos")]
        if let Some(manager) = &self.manager {
            let current = self.focused.and_then(|id| self.viewers.get(&id));
            let mut menu = current.map(Viewer::usb_menu).unwrap_or_default();
            let others = self.viewers.iter().filter(|(id, _)| Some(**id) != self.focused);
            menu.elsewhere = others.flat_map(|(_, v)| v.usb_devices().iter().copied()).collect();
            manager.set_usb_menu(menu);
        }
    }

    fn manager_request(&mut self, event_loop: &ActiveEventLoop, request: ManagerRequest) {
        match request {
            ManagerRequest::Open { connection, new_window: true } => self.open_new(event_loop, connection),
            ManagerRequest::Open { connection, new_window: false } => self.open_here(event_loop, connection),
            ManagerRequest::Usb { device, forward } => {
                if let Some(viewer) = self.focused.and_then(|id| self.viewers.get_mut(&id)) {
                    viewer.set_usb_forwarded(device, forward);
                }
            }
            ManagerRequest::Closed => self.exit_if_idle(event_loop),
        }
    }
}

impl ApplicationHandler<AppEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if std::mem::replace(&mut self.started, true) {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            self.manager = crate::ui::Manager::new(self.shared.proxy.clone());
        }
        match self.initial.take() {
            Some(connection) => self.open_new(event_loop, connection),
            None => {
                #[cfg(target_os = "macos")]
                if let Some(manager) = &self.manager {
                    manager.show(false);
                    return;
                }
                self.exit_error = Some("nothing to connect to".into());
                event_loop.exit();
            }
        }
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Viewer(key, event) => {
                let Some(viewer) = self.viewers.get_mut(&key.window) else { return };
                if viewer.key() != key {
                    return; // from a session this window no longer shows
                }
                viewer.handle(event_loop, event);
                if let Some(error) = viewer.take_usb_error() {
                    crate::ui::show_usb_error(key.window, &error);
                }
                self.reap(event_loop, key.window);
            }
            AppEvent::Manager(request) => self.manager_request(event_loop, request),
        }
        self.update_usb();
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let Some(viewer) = self.viewers.get_mut(&id) else { return };
        let focused = matches!(event, WindowEvent::Focused(true));
        if focused {
            self.focused = Some(id);
        }
        viewer.window_event(event_loop, event);
        self.reap(event_loop, id);
        if focused || !self.viewers.contains_key(&id) {
            self.update_usb();
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let Some(viewer) = self.focused.and_then(|id| self.viewers.get_mut(&id)) {
            viewer.device_event(event);
        }
    }
}
