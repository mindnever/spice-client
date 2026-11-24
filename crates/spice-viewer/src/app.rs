//! The viewer window: renders the guest display and forwards input.

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::Arc;

use spice_session::{CursorShape, MouseButton, MouseMode, SessionEvent, SessionHandle, SharedSurface};
use tracing::{info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::ActiveEventLoop;
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, CustomCursor, Fullscreen, Window, WindowId};

use crate::keymap;
use crate::render::{self, Area, Viewport};

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

/// Pixels of trackpad scrolling that make one wheel "click".
const PIXELS_PER_WHEEL_STEP: f64 = 40.0;

pub struct App {
    session: SessionHandle,
    title: String,
    resize_guest: bool,

    window: Option<Arc<Window>>,
    surface: Option<Surface>,
    guest: Option<SharedSurface>,
    /// Visible part of the guest surface (the guest's monitor).
    area: Area,
    viewport: Viewport,

    mouse_mode: MouseMode,
    grabbed: bool,
    buttons: u16,
    wheel_accum: f64,
    cursor_shape: Option<Arc<CursorShape>>,
    guest_cursor_pos: (i32, i32),
    modifiers: ModifiersState,
    pressed_keys: HashSet<u16>,

    agent_connected: bool,
    /// The window has been sized to the guest display at least once.
    window_sized: bool,
    /// Size we asked the window manager for; the matching `Resized` event is
    /// ours, not the user's, and must not be sent back to the guest.
    pending_window_size: Option<PhysicalSize<u32>>,
    clipboard: Option<arboard::Clipboard>,
    clipboard_last: Option<String>,

    exit_error: Option<String>,
}

impl App {
    pub fn new(session: SessionHandle, title: String, resize_guest: bool) -> Self {
        let clipboard = arboard::Clipboard::new().map_err(|e| warn!("clipboard unavailable: {e}")).ok();
        Self {
            session,
            title,
            resize_guest,
            window: None,
            surface: None,
            guest: None,
            area: Area::default(),
            viewport: Viewport::fit(0, 0, 0, 0),
            mouse_mode: MouseMode::Client,
            grabbed: false,
            buttons: 0,
            wheel_accum: 0.0,
            cursor_shape: None,
            guest_cursor_pos: (0, 0),
            modifiers: ModifiersState::empty(),
            pressed_keys: HashSet::new(),
            agent_connected: false,
            window_sized: false,
            pending_window_size: None,
            clipboard,
            clipboard_last: None,
            exit_error: None,
        }
    }

    pub fn exit_error(&self) -> Option<&str> {
        self.exit_error.as_deref()
    }

    fn window(&self) -> Option<&Arc<Window>> {
        self.window.as_ref()
    }

    fn update_title(&self) {
        if let Some(w) = self.window() {
            let hint = if self.grabbed { " (Ctrl+Alt releases the pointer)" } else { "" };
            w.set_title(&format!("{}{hint}", self.title));
        }
    }

    /// The window size in logical pixels, which is what we ask the guest for.
    fn logical_window_size(&self) -> Option<(u32, u32)> {
        let w = self.window()?;
        let size: LogicalSize<f64> = w.inner_size().to_logical(w.scale_factor());
        Some((size.width.round() as u32, size.height.round() as u32))
    }

    fn guest_follows_window(&self) -> bool {
        self.resize_guest && self.agent_connected
    }

    fn request_guest_resize(&self) {
        if self.guest_follows_window()
            && let Some((w, h)) = self.logical_window_size()
            && w >= 320
            && h >= 200
        {
            self.session.resize(w, h);
        }
    }

    // ----- rendering -----------------------------------------------------

    fn redraw(&mut self) {
        let (Some(window), Some(surface)) = (self.window.clone(), self.surface.as_mut()) else { return };
        let PhysicalSize { width, height } = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) else { return };
        if let Err(e) = surface.resize(w, h) {
            warn!("resizing buffer: {e}");
            return;
        }
        let mut buffer = match surface.buffer_mut() {
            Ok(b) => b,
            Err(e) => {
                warn!("acquiring buffer: {e}");
                return;
            }
        };
        match &self.guest {
            Some(guest) => {
                let pixmap = guest.lock().expect("surface lock");
                let area = self.area.clamped(pixmap.width, pixmap.height);
                self.viewport = Viewport::fit(area.width, area.height, width, height);
                render::blit(&pixmap, area, &mut buffer, width, &self.viewport);
            }
            None => buffer.fill(0x0020_2020),
        }
        // In server mouse mode the local pointer is hidden; draw the guest's.
        if self.grabbed
            && let Some(shape) = &self.cursor_shape
        {
            let (gx, gy) = self.guest_cursor_pos;
            render::draw_cursor(&mut buffer, width, height, &self.viewport, self.area, shape, gx, gy);
        }
        if let Err(e) = buffer.present() {
            warn!("presenting frame: {e}");
        }
    }

    /// Changes the visible guest area. Unless the guest follows the window,
    /// the window follows the guest.
    fn set_area(&mut self, area: Area) {
        if area == self.area {
            return;
        }
        self.area = area;
        let Some(win) = self.window.clone() else { return };
        // The window takes the guest's size when the session starts, and
        // whenever the guest (not the window) decides the resolution.
        if !self.window_sized || !self.guest_follows_window() {
            let size = LogicalSize::new(f64::from(area.width), f64::from(area.height));
            let physical = size.to_physical(win.scale_factor());
            if win.inner_size() != physical {
                self.pending_window_size = Some(physical);
                if let Some(applied) = win.request_inner_size(size) {
                    self.window_resized(applied);
                }
            }
            self.window_sized = true;
        }
        win.request_redraw();
    }

    /// Handles a window size change: ours (requested in `set_area`) or the user's.
    fn window_resized(&mut self, size: PhysicalSize<u32>) {
        if self.pending_window_size.take_if(|p| *p == size).is_some() {
            return;
        }
        if self.window_sized {
            self.request_guest_resize();
        }
    }

    // ----- pointer -------------------------------------------------------

    fn grab(&mut self, grab: bool) {
        let Some(window) = self.window.clone() else { return };
        if grab == self.grabbed {
            return;
        }
        if grab {
            let ok = window
                .set_cursor_grab(CursorGrabMode::Locked)
                .or_else(|_| window.set_cursor_grab(CursorGrabMode::Confined))
                .is_ok();
            if !ok {
                warn!("could not grab the pointer");
                return;
            }
            window.set_cursor_visible(false);
        } else {
            let _ = window.set_cursor_grab(CursorGrabMode::None);
            window.set_cursor_visible(true);
        }
        self.grabbed = grab;
        self.update_title();
        window.request_redraw();
    }

    fn mouse_button(&mut self, button: winit::event::MouseButton, state: ElementState) {
        if self.mouse_mode == MouseMode::Server && !self.grabbed {
            if state == ElementState::Pressed {
                self.grab(true);
            }
            return;
        }
        let button = match button {
            winit::event::MouseButton::Left => MouseButton::Left,
            winit::event::MouseButton::Right => MouseButton::Right,
            winit::event::MouseButton::Middle => MouseButton::Middle,
            winit::event::MouseButton::Back => MouseButton::Side,
            winit::event::MouseButton::Forward => MouseButton::Extra,
            winit::event::MouseButton::Other(_) => return,
        };
        let pressed = state == ElementState::Pressed;
        if pressed {
            self.buttons |= button.mask();
        } else {
            self.buttons &= !button.mask();
        }
        self.session.mouse_button(button, pressed, self.buttons);
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        let steps = match delta {
            MouseScrollDelta::LineDelta(_, y) => f64::from(y),
            MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => {
                let scale = self.window().map_or(1.0, |w| w.scale_factor());
                self.wheel_accum += y / (PIXELS_PER_WHEEL_STEP * scale);
                let whole = self.wheel_accum.trunc();
                self.wheel_accum -= whole;
                whole
            }
        };
        let button = if steps > 0.0 { MouseButton::Up } else { MouseButton::Down };
        for _ in 0..(steps.abs() as u32).min(10) {
            self.session.mouse_button(button, true, self.buttons | button.mask());
            self.session.mouse_button(button, false, self.buttons);
        }
    }

    // ----- keyboard ------------------------------------------------------

    fn key(&mut self, code: KeyCode, state: ElementState) {
        let ctrl_alt = self.modifiers.control_key() && self.modifiers.alt_key();
        if state == ElementState::Pressed && ctrl_alt {
            match code {
                // Ctrl+Alt+F toggles full screen locally.
                KeyCode::KeyF => {
                    if let Some(w) = self.window() {
                        let fs = if w.fullscreen().is_some() { None } else { Some(Fullscreen::Borderless(None)) };
                        w.set_fullscreen(fs);
                    }
                    return;
                }
                KeyCode::ControlLeft | KeyCode::ControlRight | KeyCode::AltLeft | KeyCode::AltRight if self.grabbed => {
                    self.grab(false);
                }
                _ => {}
            }
        }
        let Some(scancode) = keymap::scancode(code) else { return };
        let pressed = state == ElementState::Pressed;
        if pressed {
            self.pressed_keys.insert(scancode);
        } else if !self.pressed_keys.remove(&scancode) {
            return; // release of a key pressed before we had focus
        }
        self.session.key(scancode, pressed);
    }

    /// Releases every key held in the guest (e.g. when focus is lost).
    fn release_all_keys(&mut self) {
        for sc in self.pressed_keys.drain() {
            self.session.key(sc, false);
        }
    }

    // ----- clipboard -----------------------------------------------------

    fn offer_local_clipboard(&mut self) {
        if !self.agent_connected {
            return;
        }
        let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) else { return };
        if self.clipboard_last.as_deref() != Some(&text) {
            self.clipboard_last = Some(text.clone());
            self.session.clipboard_offer(text);
        }
    }

    fn set_local_clipboard(&mut self, text: String) {
        if let Some(c) = self.clipboard.as_mut()
            && let Err(e) = c.set_text(text.clone())
        {
            warn!("setting clipboard: {e}");
        }
        self.clipboard_last = Some(text);
    }

    // ----- cursor shape --------------------------------------------------

    fn set_cursor(&mut self, event_loop: &ActiveEventLoop, shape: Option<Arc<CursorShape>>) {
        self.cursor_shape = shape.clone();
        let Some(window) = self.window.clone() else { return };
        if self.mouse_mode == MouseMode::Server {
            window.request_redraw();
            return;
        }
        match shape {
            Some(s) => {
                match CustomCursor::from_rgba(s.rgba.clone(), s.width, s.height, s.hot_x, s.hot_y) {
                    Ok(source) => window.set_cursor(event_loop.create_custom_cursor(source)),
                    Err(e) => warn!("unusable cursor image: {e}"),
                }
                window.set_cursor_visible(true);
            }
            None => window.set_cursor_visible(false),
        }
    }
}

impl ApplicationHandler<SessionEvent> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attrs =
            Window::default_attributes().with_title(&self.title).with_inner_size(LogicalSize::new(1024.0, 768.0));
        let window = match event_loop.create_window(attrs) {
            Ok(w) => Arc::new(w),
            Err(e) => {
                self.exit_error = Some(format!("cannot create window: {e}"));
                event_loop.exit();
                return;
            }
        };
        let surface = softbuffer::Context::new(window.clone()).and_then(|ctx| Surface::new(&ctx, window.clone()));
        match surface {
            Ok(s) => self.surface = Some(s),
            Err(e) => {
                self.exit_error = Some(format!("cannot create drawing surface: {e}"));
                event_loop.exit();
                return;
            }
        }
        self.window = Some(window);
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        match event {
            SessionEvent::Connected { .. } => info!("connected"),
            SessionEvent::PrimarySurface { display: 0, surface } => {
                let (w, h) = {
                    let p = surface.lock().expect("surface lock");
                    (p.width, p.height)
                };
                self.guest = Some(surface);
                self.set_area(Area::whole(w, h));
            }
            SessionEvent::DisplayArea { display: 0, rect } => {
                let area = Area {
                    x: rect.left as u32,
                    y: rect.top as u32,
                    width: rect.width() as u32,
                    height: rect.height() as u32,
                };
                self.set_area(area);
            }
            SessionEvent::PrimaryDestroyed { display: 0 } => self.guest = None,
            SessionEvent::Invalidate { display: 0, .. } => {
                if let Some(w) = self.window() {
                    w.request_redraw();
                }
            }
            SessionEvent::PrimarySurface { .. }
            | SessionEvent::PrimaryDestroyed { .. }
            | SessionEvent::DisplayArea { .. }
            | SessionEvent::Invalidate { .. } => {
                // Additional displays are not shown (single-window viewer).
            }
            SessionEvent::MouseMode(mode) => {
                info!(?mode, "mouse mode");
                self.mouse_mode = mode;
                if mode == MouseMode::Client {
                    self.grab(false);
                }
                let shape = self.cursor_shape.clone();
                self.set_cursor(event_loop, shape);
            }
            SessionEvent::Cursor(shape) => self.set_cursor(event_loop, shape),
            SessionEvent::CursorPosition { x, y } => {
                self.guest_cursor_pos = (x, y);
                if self.grabbed
                    && let Some(w) = self.window()
                {
                    w.request_redraw();
                }
            }
            SessionEvent::AgentConnected(connected) => {
                self.agent_connected = connected;
                if connected {
                    self.offer_local_clipboard();
                }
            }
            SessionEvent::ClipboardText(text) => self.set_local_clipboard(text),
            SessionEvent::Disconnected(error) => {
                if let Some(e) = &error {
                    warn!("disconnected: {e}");
                } else {
                    info!("disconnected");
                }
                self.exit_error = error;
                event_loop.exit();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.session.disconnect();
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(size) => {
                self.window_resized(size);
                if let Some(w) = self.window() {
                    w.request_redraw();
                }
            }
            WindowEvent::Focused(true) => self.offer_local_clipboard(),
            WindowEvent::Focused(false) => {
                self.release_all_keys();
                self.grab(false);
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.key(code, event.state);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.mouse_mode == MouseMode::Client && self.guest.is_some() {
                    let (x, y) = self.viewport.to_guest(position.x, position.y, self.area);
                    self.session.mouse_position(0, x, y, self.buttons);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => self.mouse_button(button, state),
            WindowEvent::MouseWheel { delta, .. } => self.wheel(delta),
            _ => {}
        }
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && self.grabbed
            && self.mouse_mode == MouseMode::Server
        {
            self.session.mouse_motion(dx.round() as i32, dy.round() as i32, self.buttons);
        }
    }
}
