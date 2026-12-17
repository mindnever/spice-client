//! One viewer window: connects to a server, renders the guest display and
//! forwards input. The [`crate::app::App`] owns any number of these.

use std::collections::{BTreeSet, HashSet};
use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};

use spice_session::usb_devices::DeviceId;
use spice_session::{CursorShape, MouseButton, MouseMode, Session, SessionEvent, SessionHandle, SharedSurface};
use tracing::{info, warn};
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::{DeviceEvent, ElementState, KeyEvent, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, CustomCursor, Fullscreen, Window, WindowId};

use crate::app::AppEvent;
use crate::bookmarks::Connection;
use crate::clipboard::ClipboardSync;
use crate::render::{self, Area, Viewport};
use crate::ui::{self, Canvas, PasswordReply, Prompt, PromptAction, Text};
use crate::usb::{UsbMenu, UsbState};
use crate::{keychain, keymap, locks};

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

/// How long the guest display must stay unchanged before startup sizing ends.
const SETTLE_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

/// Pixels of trackpad scrolling that make one wheel "click".
const PIXELS_PER_WHEEL_STEP: f64 = 40.0;

/// Cursor size differences below this are not worth a new cursor image.
const CURSOR_FACTOR_TOLERANCE: f64 = 0.05;

/// Smallest window (in logical pixels) that HiDPI mode picks by itself.
const MIN_HIDPI_WINDOW: LogicalSize<f64> = LogicalSize::new(640.0, 480.0);

/// The guest display size to request for a window.
fn guest_size(window: PhysicalSize<u32>, scale_factor: f64, hidpi: bool) -> (u32, u32) {
    if hidpi {
        // Guests often round mode widths to a multiple of 8; asking for one
        // keeps guest and window pixels 1:1.
        return (window.width & !7, window.height);
    }
    let size: LogicalSize<f64> = window.to_logical(scale_factor);
    (size.width.round() as u32, size.height.round() as u32)
}

/// The window size for a guest display: one guest pixel per physical pixel in
/// HiDPI mode (unless the window would be tiny, as with boot screens), else
/// one per logical pixel.
fn window_size(area: Area, scale_factor: f64, hidpi: bool) -> PhysicalSize<u32> {
    let physical = PhysicalSize::new(area.width, area.height);
    let logical: LogicalSize<f64> = physical.to_logical(scale_factor);
    if hidpi && logical.width >= MIN_HIDPI_WINDOW.width && logical.height >= MIN_HIDPI_WINDOW.height {
        return physical;
    }
    LogicalSize::new(f64::from(area.width), f64::from(area.height)).to_physical(scale_factor)
}

/// Addresses an event to one connection attempt of one viewer window.
///
/// Reconnecting a window bumps its generation, so late events from the
/// replaced session are recognised and dropped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ViewerKey {
    pub window: WindowId,
    pub generation: u64,
}

/// Events for one viewer, delivered on the UI thread.
#[derive(Debug)]
pub enum ViewerEvent {
    Session(SessionEvent),
    /// Outcome of a connection attempt.
    Connected(Result<SessionHandle, spice_session::Error>),
    /// The guest display stopped changing during startup (see `Viewer::settle`).
    Settle(u64),
    /// Answer from the native password dialog (`None` if cancelled).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Password(Option<PasswordReply>),
}

/// Why a viewer window wants to close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Close {
    /// The user closed it, cancelled the password dialog or the guest shut down.
    Quiet,
    /// The connection failed or broke.
    Error(String),
}

/// What every viewer needs from the application.
#[derive(Debug, Clone)]
pub struct Shared {
    pub runtime: tokio::runtime::Handle,
    pub proxy: EventLoopProxy<AppEvent>,
    pub clipboard_sync: ClipboardSync,
}

/// Where the password for the current connection attempt came from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PasswordSource {
    /// Command line, environment, URI or `.vv` file.
    Given,
    /// The credential store.
    Saved,
    /// No password (the server may not need one).
    Empty,
    /// Typed into the password dialog.
    Typed { password: String, remember: bool },
}

pub struct Viewer {
    shared: Shared,
    generation: u64,
    connection: Connection,
    /// Credential-store account of this server.
    account: String,
    password_source: PasswordSource,
    session: Option<SessionHandle>,
    /// The drawn password dialog (platforms without a native one).
    prompt: Option<Prompt>,
    /// Shown while there is no guest display yet.
    status: String,
    text: Option<Text>,
    /// Last pointer position in window pixels (for dialog clicks).
    pointer: (f64, f64),
    title: String,

    window: Arc<Window>,
    surface: Surface,
    guest: Option<SharedSurface>,
    /// Visible part of the guest surface (the guest's monitor).
    area: Area,
    viewport: Viewport,

    mouse_mode: MouseMode,
    grabbed: bool,
    buttons: u16,
    wheel_accum: f64,
    cursor_shape: Option<Arc<CursorShape>>,
    /// Factor the current system cursor image was resized by.
    cursor_factor: f64,
    guest_cursor_pos: (i32, i32),
    modifiers: ModifiersState,
    pressed_keys: HashSet<u16>,

    usb: UsbState,
    agent_connected: bool,
    /// Startup phase: the window adopts the guest's display size. It ends
    /// once the display has been stable for `SETTLE_DELAY`.
    startup: bool,
    /// Identifies the latest scheduled `Settle` event; older ones are stale.
    settle_generation: u64,
    /// Size we asked the window manager for; the matching `Resized` event is
    /// ours, not the user's, and must not be sent back to the guest.
    pending_window_size: Option<PhysicalSize<u32>>,
    /// Used synchronously only for pasting into the drawn password dialog.
    clipboard: Option<arboard::Clipboard>,

    /// Set when the window should be closed; the app acts on it.
    pub close: Option<Close>,
}

impl std::fmt::Debug for Viewer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Viewer").field("account", &self.account).field("generation", &self.generation).finish()
    }
}

fn title_for(connection: &Connection) -> String {
    let config = &connection.config;
    config.title.clone().unwrap_or_else(|| format!("{} - SPICE", config.host))
}

impl Viewer {
    /// Opens a new window and starts connecting.
    pub fn open(event_loop: &ActiveEventLoop, shared: Shared, connection: Connection) -> Result<Self, String> {
        let attrs = Window::default_attributes()
            .with_title(title_for(&connection))
            .with_inner_size(LogicalSize::new(1024.0, 768.0));
        let window = Arc::new(event_loop.create_window(attrs).map_err(|e| format!("cannot create window: {e}"))?);
        let surface = softbuffer::Context::new(window.clone())
            .and_then(|ctx| Surface::new(&ctx, window.clone()))
            .map_err(|e| format!("cannot create drawing surface: {e}"))?;
        let mut viewer = Self::build(shared, window, surface, connection, 0);
        viewer.start();
        Ok(viewer)
    }

    fn build(shared: Shared, window: Arc<Window>, surface: Surface, connection: Connection, generation: u64) -> Self {
        let config = &connection.config;
        let account = keychain::account(config);
        let password_source = if config.password.is_some() { PasswordSource::Given } else { PasswordSource::Empty };
        let title = title_for(&connection);
        let usb = UsbState::new(connection.usb.clone());
        Self {
            shared,
            generation,
            connection,
            account,
            password_source,
            session: None,
            prompt: None,
            status: String::new(),
            text: None,
            pointer: (0.0, 0.0),
            title,
            window,
            surface,
            guest: None,
            area: Area::default(),
            viewport: Viewport::fit(0, 0, 0, 0),
            mouse_mode: MouseMode::Client,
            grabbed: false,
            buttons: 0,
            wheel_accum: 0.0,
            cursor_shape: None,
            cursor_factor: 1.0,
            guest_cursor_pos: (0, 0),
            modifiers: ModifiersState::empty(),
            pressed_keys: HashSet::new(),
            usb,
            agent_connected: false,
            startup: true,
            settle_generation: 0,
            pending_window_size: None,
            clipboard: None,
            close: None,
        }
    }

    /// Drops the current session and connects this window to `connection`.
    pub fn reconnect(self, connection: Connection) -> Self {
        self.end_session();
        let Self { shared, window, surface, text, generation, .. } = self;
        window.set_cursor_visible(true);
        window.set_title(&title_for(&connection));
        let mut viewer = Self::build(shared, window, surface, connection, generation + 1);
        viewer.text = text;
        viewer.start();
        viewer.redraw_later();
        viewer
    }

    pub fn id(&self) -> WindowId {
        self.window.id()
    }

    pub fn key(&self) -> ViewerKey {
        ViewerKey { window: self.window.id(), generation: self.generation }
    }

    pub fn focus(&self) {
        self.window.focus_window();
    }

    /// Releases the pointer and keys and disconnects.
    pub fn end_session(&self) {
        let _ = self.window.set_cursor_grab(CursorGrabMode::None);
        if let Some(session) = &self.session {
            for &sc in &self.pressed_keys {
                session.key(sc, false);
            }
            session.disconnect();
        }
    }

    fn redraw_later(&self) {
        self.window.request_redraw();
    }

    // ----- connecting and authentication ------------------------------------

    fn connect(&self, password: Option<String>) {
        let mut config = self.connection.config.clone();
        config.password = password;
        let key = self.key();
        let proxy = Mutex::new(self.shared.proxy.clone());
        let result_proxy = self.shared.proxy.clone();
        let sink = Arc::new(move |event| {
            let _ = proxy.lock().expect("proxy lock").send_event(AppEvent::Viewer(key, ViewerEvent::Session(event)));
        });
        self.shared.runtime.spawn(async move {
            let result = Session::connect(config, sink).await;
            let _ = result_proxy.send_event(AppEvent::Viewer(key, ViewerEvent::Connected(result)));
        });
    }

    /// First connection attempt: an explicit password, else a saved one, else none.
    fn start(&mut self) {
        let password = match self.connection.config.password.clone() {
            Some(pw) => Some(pw),
            None => {
                let saved = keychain::load(&self.account);
                if saved.is_some() {
                    self.password_source = PasswordSource::Saved;
                }
                saved
            }
        };
        self.status = format!("Connecting to {}…", self.account);
        self.connect(password);
    }

    /// Asks the user for a password: a native dialog where available,
    /// otherwise one drawn in the window.
    fn ask_password(&mut self, error: Option<String>, remember: bool) {
        self.status = "Password required".to_owned();
        #[cfg(target_os = "macos")]
        {
            let (proxy, key) = (self.shared.proxy.clone(), self.key());
            ui::ask_password(u64::from(self.id()), &self.account, error.as_deref(), remember, move |reply| {
                let _ = proxy.send_event(AppEvent::Viewer(key, ViewerEvent::Password(reply)));
            });
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.prompt = Some(Prompt::new(self.account.clone(), remember, error));
        }
        self.redraw_later();
    }

    /// Connects with the password the user entered, or closes if cancelled.
    fn password_entered(&mut self, reply: Option<PasswordReply>) {
        let Some(PasswordReply { password, remember }) = reply else {
            self.close = Some(Close::Quiet);
            return;
        };
        self.status = format!("Connecting to {}…", self.account);
        self.password_source = PasswordSource::Typed { password: password.clone(), remember };
        self.connect(Some(password));
        self.redraw_later();
    }

    fn connected(&mut self, result: Result<SessionHandle, spice_session::Error>) {
        match result {
            Ok(session) => {
                info!(account = self.account, "connected");
                session.sync_lock_keys(locks::local());
                self.session = Some(session);
                self.usb.attach_requested(self.session.as_ref());
                self.prompt = None;
                if let PasswordSource::Typed { password, remember } = &self.password_source {
                    let (account, password, remember) = (self.account.clone(), password.clone(), *remember);
                    // Credential stores may block (e.g. a Keychain access dialog).
                    self.shared.runtime.spawn_blocking(move || {
                        if remember {
                            keychain::store(&account, &password);
                        } else {
                            keychain::forget(&account);
                        }
                    });
                }
            }
            Err(e) if e.is_auth_failure() => {
                let (remember, error) = match &self.password_source {
                    PasswordSource::Empty => (false, None),
                    PasswordSource::Saved => (true, Some("The saved password was not accepted".to_owned())),
                    PasswordSource::Given => (false, Some("Wrong password, try again".to_owned())),
                    PasswordSource::Typed { remember, .. } => (*remember, Some("Wrong password, try again".to_owned())),
                };
                info!("server requires a password");
                self.ask_password(error, remember);
            }
            // After the user typed a password, let them retry other failures too.
            Err(e) if matches!(self.password_source, PasswordSource::Typed { .. }) => {
                let PasswordSource::Typed { remember, .. } = self.password_source else { unreachable!() };
                warn!("connection failed: {e}");
                self.ask_password(Some(e.to_string()), remember);
            }
            Err(e) => self.close = Some(Close::Error(format!("Cannot connect to {}: {e}", self.account))),
        }
        self.redraw_later();
    }

    fn prompt_action(&mut self, action: PromptAction) {
        match action {
            PromptAction::None => {}
            PromptAction::Cancel => self.password_entered(None),
            PromptAction::Submit => {
                let Some(prompt) = &self.prompt else { return };
                let reply = PasswordReply { password: prompt.password.clone(), remember: prompt.remember };
                self.password_entered(Some(reply));
            }
        }
        self.redraw_later();
    }

    fn prompt_key(&mut self, event: &KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        let paste = event.physical_key == PhysicalKey::Code(KeyCode::KeyV)
            && (self.modifiers.super_key() || self.modifiers.control_key());
        let Some(prompt) = self.prompt.as_mut() else { return };
        let action = if paste {
            if self.clipboard.is_none() {
                self.clipboard = arboard::Clipboard::new().map_err(|e| warn!("clipboard unavailable: {e}")).ok();
            }
            if let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok())
                && !prompt.busy
            {
                prompt.insert(&text);
            }
            PromptAction::None
        } else if self.modifiers.super_key() || self.modifiers.control_key() {
            PromptAction::None // other shortcuts are not text
        } else {
            prompt.key(&event.logical_key, event.text.as_deref())
        };
        self.prompt_action(action);
        self.redraw_later();
    }

    fn update_title(&self) {
        let hint = if self.grabbed { " (Ctrl+Alt releases the pointer)" } else { "" };
        self.window.set_title(&format!("{}{hint}", self.title));
    }

    /// The guest display size that suits the window.
    fn guest_size_for_window(&self) -> (u32, u32) {
        guest_size(self.window.inner_size(), self.window.scale_factor(), self.connection.hidpi)
    }

    /// Switches between logical and physical guest resolution for this session.
    fn toggle_hidpi(&mut self) {
        self.connection.hidpi = !self.connection.hidpi;
        info!(hidpi = self.connection.hidpi, "HiDPI mode");
        if self.guest_follows_window() {
            // During startup `settle` sends the size.
            if !self.startup {
                self.request_guest_resize();
            }
        } else if self.guest.is_some() && self.window.fullscreen().is_none() {
            self.fit_window_to(self.area);
        }
        self.redraw_later();
    }

    fn guest_follows_window(&self) -> bool {
        self.connection.resize_guest && self.agent_connected
    }

    fn request_guest_resize(&self) {
        let (w, h) = self.guest_size_for_window();
        if self.guest_follows_window()
            && w >= 320
            && h >= 200
            && let Some(session) = &self.session
        {
            tracing::debug!(w, h, "asking the guest for the window size");
            session.resize(w, h);
        }
    }

    // ----- rendering -----------------------------------------------------

    fn redraw(&mut self) {
        let window = self.window.clone();
        let PhysicalSize { width, height } = window.inner_size();
        let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) else { return };
        if let Err(e) = self.surface.resize(w, h) {
            warn!("resizing buffer: {e}");
            return;
        }
        let t_start = std::time::Instant::now();
        let mut buffer = match self.surface.buffer_mut() {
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
            None => {
                let scale = window.scale_factor() as f32;
                let text = self.text.get_or_insert_with(Text::new);
                let mut canvas = Canvas::new(&mut buffer, width, height);
                match self.prompt.as_mut() {
                    Some(prompt) => prompt.draw(&mut canvas, text, scale),
                    None if self.session.is_none() => ui::draw_status(&mut canvas, text, scale, &self.status),
                    None => canvas.fill(ui::BACKGROUND),
                }
            }
        }
        // In server mouse mode the local pointer is hidden; draw the guest's.
        if self.grabbed
            && let Some(shape) = &self.cursor_shape
        {
            let (gx, gy) = self.guest_cursor_pos;
            render::draw_cursor(&mut buffer, width, height, &self.viewport, self.area, shape, gx, gy);
        }
        let t_drawn = std::time::Instant::now();
        if let Err(e) = buffer.present() {
            warn!("presenting frame: {e}");
        }
        tracing::trace!(
            draw_ms = (t_drawn - t_start).as_secs_f64() * 1e3,
            present_ms = t_drawn.elapsed().as_secs_f64() * 1e3,
            width,
            height,
            "frame"
        );
    }

    /// Changes the visible guest area.
    ///
    /// During startup the window takes the guest's size. Afterwards it does so
    /// only when the guest decides its resolution itself (no agent, or
    /// resizing disabled); otherwise the guest follows the window.
    fn set_area(&mut self, area: Area) {
        if area == self.area {
            return;
        }
        self.area = area;
        if self.startup || !self.guest_follows_window() {
            self.fit_window_to(area);
        }
        if self.startup {
            self.schedule_settle();
        }
        self.redraw_later();
    }

    /// Asks the window manager for a window that shows `area` unscaled (see `window_size`).
    fn fit_window_to(&mut self, area: Area) {
        let win = self.window.clone();
        let physical = window_size(area, win.scale_factor(), self.connection.hidpi);
        if win.inner_size() != physical {
            self.pending_window_size = Some(physical);
            if let Some(applied) = win.request_inner_size(physical) {
                self.window_resized(applied);
            }
        }
    }

    /// (Re)starts the startup settle timer.
    fn schedule_settle(&mut self) {
        self.settle_generation += 1;
        let (generation, key) = (self.settle_generation, self.key());
        let proxy = self.shared.proxy.clone();
        self.shared.runtime.spawn(async move {
            tokio::time::sleep(SETTLE_DELAY).await;
            let _ = proxy.send_event(AppEvent::Viewer(key, ViewerEvent::Settle(generation)));
        });
    }

    /// Ends startup once the guest display and the window stopped changing.
    ///
    /// The window may not have the exact size we asked for (the screen can be
    /// smaller than the guest), and the server may not have told us the real
    /// monitor area. Sending the window's actual size to the guest makes both
    /// sides agree, exactly as a manual resize would.
    fn settle(&mut self, generation: u64) {
        if !self.startup || generation != self.settle_generation || self.guest.is_none() {
            return;
        }
        self.startup = false;
        self.pending_window_size = None;
        self.request_guest_resize();
    }

    /// Handles a window size change: ours (from `fit_window_to`) or the user's.
    fn window_resized(&mut self, size: PhysicalSize<u32>) {
        if self.pending_window_size.take_if(|p| *p == size).is_some() {
            return;
        }
        if self.startup {
            if self.guest.is_some() {
                self.schedule_settle();
            }
            return;
        }
        self.request_guest_resize();
    }

    // ----- pointer -------------------------------------------------------

    fn grab(&mut self, grab: bool) {
        if grab == self.grabbed {
            return;
        }
        let window = self.window.clone();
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
        if let Some(session) = &self.session {
            session.mouse_button(button, pressed, self.buttons);
        }
    }

    fn wheel(&mut self, delta: MouseScrollDelta) {
        let steps = match delta {
            MouseScrollDelta::LineDelta(_, y) => f64::from(y),
            MouseScrollDelta::PixelDelta(PhysicalPosition { y, .. }) => {
                self.wheel_accum += y / (PIXELS_PER_WHEEL_STEP * self.window.scale_factor());
                let whole = self.wheel_accum.trunc();
                self.wheel_accum -= whole;
                whole
            }
        };
        let button = if steps > 0.0 { MouseButton::Up } else { MouseButton::Down };
        let Some(session) = &self.session else { return };
        for _ in 0..(steps.abs() as u32).min(10) {
            session.mouse_button(button, true, self.buttons | button.mask());
            session.mouse_button(button, false, self.buttons);
        }
    }

    // ----- keyboard ------------------------------------------------------

    fn key_input(&mut self, code: KeyCode, state: ElementState) {
        let ctrl_alt = self.modifiers.control_key() && self.modifiers.alt_key();
        if state == ElementState::Pressed && ctrl_alt {
            match code {
                // Ctrl+Alt+F toggles full screen locally.
                KeyCode::KeyF => {
                    let w = &self.window;
                    let fs = if w.fullscreen().is_some() { None } else { Some(Fullscreen::Borderless(None)) };
                    w.set_fullscreen(fs);
                    return;
                }
                // Ctrl+Alt+H toggles full HiDPI resolution.
                KeyCode::KeyH => {
                    self.toggle_hidpi();
                    return;
                }
                KeyCode::ControlLeft | KeyCode::ControlRight | KeyCode::AltLeft | KeyCode::AltRight if self.grabbed => {
                    self.grab(false);
                }
                _ => {}
            }
        }
        let Some(session) = self.session.clone() else { return };
        if code == KeyCode::CapsLock && locks::SYNC_CAPS_LOCK_BY_STATE {
            session.sync_lock_keys(locks::local());
            return;
        }
        let Some(scancode) = keymap::scancode(code) else { return };
        let pressed = state == ElementState::Pressed;
        if pressed {
            self.pressed_keys.insert(scancode);
        } else if !self.pressed_keys.remove(&scancode) {
            return; // release of a key pressed before we had focus
        }
        session.key(scancode, pressed);
    }

    /// Releases every key held in the guest (e.g. when focus is lost).
    fn release_all_keys(&mut self) {
        let keys: Vec<u16> = self.pressed_keys.drain().collect();
        if let Some(session) = &self.session {
            for sc in keys {
                session.key(sc, false);
            }
        }
    }

    // ----- clipboard -----------------------------------------------------

    /// Offers the local clipboard (text and/or image) to the guest if it changed.
    fn offer_local_clipboard(&self) {
        if self.agent_connected
            && let Some(session) = &self.session
        {
            self.shared.clipboard_sync.offer_local(session.clone());
        }
    }

    // ----- USB -----------------------------------------------------------

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn set_usb_forwarded(&mut self, device: DeviceId, forward: bool) {
        if let Some(session) = &self.session {
            self.usb.set_forwarded(session, device, forward);
        }
    }

    /// USB problems to show to the user.
    pub fn take_usb_error(&mut self) -> Option<String> {
        self.usb.take_error()
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn usb_devices(&self) -> &BTreeSet<DeviceId> {
        self.usb.devices()
    }

    /// The "USB" menu while this is the current window.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn usb_menu(&self) -> UsbMenu {
        // The channels are known shortly after the session has started.
        let channels = self.session.as_ref().and(self.usb.channels());
        UsbMenu {
            window: channels.map(|_| self.title.clone()),
            channels: channels.unwrap_or(0),
            here: self.usb.devices().clone(),
            elsewhere: BTreeSet::new(),
        }
    }

    // ----- cursor shape --------------------------------------------------

    /// How much to resize the guest cursor so that it matches the picture.
    fn wanted_cursor_factor(&self) -> f64 {
        if self.guest.is_none() || self.viewport.width == 0 {
            return 1.0;
        }
        // Cursor image pixels are points on macOS and physical pixels elsewhere.
        let unit = if cfg!(target_os = "macos") { self.window.scale_factor() } else { 1.0 };
        let factor = (self.viewport.scale / unit).clamp(0.25, 4.0);
        if (factor - 1.0).abs() < CURSOR_FACTOR_TOLERANCE { 1.0 } else { factor }
    }

    /// Resizes the system cursor after the picture scale changed.
    fn refresh_cursor_size(&mut self, event_loop: &ActiveEventLoop) {
        if self.mouse_mode == MouseMode::Client
            && self.cursor_shape.is_some()
            && (self.wanted_cursor_factor() - self.cursor_factor).abs() >= CURSOR_FACTOR_TOLERANCE
        {
            self.set_cursor(event_loop, self.cursor_shape.clone());
        }
    }

    fn set_cursor(&mut self, event_loop: &ActiveEventLoop, shape: Option<Arc<CursorShape>>) {
        self.cursor_shape = shape.clone();
        self.cursor_factor = self.wanted_cursor_factor();
        let window = &self.window;
        if self.mouse_mode == MouseMode::Server {
            window.request_redraw();
            return;
        }
        match shape {
            Some(s) => {
                let s = render::resize_cursor(&s, self.cursor_factor);
                match CustomCursor::from_rgba(s.rgba, s.width, s.height, s.hot_x, s.hot_y) {
                    Ok(source) => window.set_cursor(event_loop.create_custom_cursor(source)),
                    Err(e) => warn!("unusable cursor image: {e}"),
                }
                window.set_cursor_visible(true);
            }
            None => window.set_cursor_visible(false),
        }
    }

    // ----- event dispatch ----------------------------------------------------

    pub fn handle(&mut self, event_loop: &ActiveEventLoop, event: ViewerEvent) {
        match event {
            ViewerEvent::Connected(result) => self.connected(result),
            ViewerEvent::Password(reply) => self.password_entered(reply),
            ViewerEvent::Settle(generation) => self.settle(generation),
            ViewerEvent::Session(event) => self.session_event(event_loop, event),
        }
    }

    pub fn device_event(&mut self, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && self.grabbed
            && self.mouse_mode == MouseMode::Server
            && let Some(session) = &self.session
        {
            session.mouse_motion(dx.round() as i32, dy.round() as i32, self.buttons);
        }
    }

    pub fn window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        // Before the session exists only the password dialog takes input.
        if self.session.is_none() {
            match event {
                WindowEvent::CloseRequested => self.close = Some(Close::Quiet),
                WindowEvent::RedrawRequested => self.redraw(),
                WindowEvent::Resized(_) => self.redraw_later(),
                WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
                WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => self.prompt_key(&event),
                WindowEvent::CursorMoved { position, .. } => self.pointer = (position.x, position.y),
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: winit::event::MouseButton::Left,
                    ..
                } => {
                    let (x, y) = self.pointer;
                    if let Some(prompt) = self.prompt.as_mut() {
                        let action = prompt.click(x as f32, y as f32);
                        self.prompt_action(action);
                    }
                }
                _ => {}
            }
            return;
        }
        let redrawn = matches!(event, WindowEvent::RedrawRequested);
        self.session_window_event(event);
        if redrawn {
            self.refresh_cursor_size(event_loop);
        }
    }

    fn session_event(&mut self, event_loop: &ActiveEventLoop, event: SessionEvent) {
        match event {
            SessionEvent::Connected { .. } => {}
            SessionEvent::PrimarySurface { display: 0, surface } => {
                let (w, h) = {
                    let p = surface.lock().expect("surface lock");
                    (p.width, p.height)
                };
                self.guest = Some(surface);
                // The real monitor area follows in a `DisplayArea` event. When
                // the guest follows the window, the monitor is (almost
                // certainly) window-sized, which avoids a flash of the padding.
                let area = if !self.startup && self.guest_follows_window() {
                    let (ww, wh) = self.guest_size_for_window();
                    Area { x: 0, y: 0, width: ww.min(w), height: wh.min(h) }
                } else {
                    Area::whole(w, h)
                };
                self.set_area(area);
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
            SessionEvent::Invalidate { display: 0, .. } => self.redraw_later(),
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
                if self.grabbed {
                    self.redraw_later();
                }
            }
            SessionEvent::AgentConnected(connected) => {
                self.agent_connected = connected;
                if connected {
                    self.offer_local_clipboard();
                    // An agent arriving after startup gets the window size now.
                    if !self.startup {
                        self.request_guest_resize();
                    }
                }
            }
            SessionEvent::Usb(event) => {
                self.usb.event(event);
                self.usb.attach_requested(self.session.as_ref());
            }
            SessionEvent::Clipboard(content) => self.shared.clipboard_sync.set_local(content),
            SessionEvent::Disconnected(error) => {
                if let Some(e) = &error {
                    warn!("disconnected: {e}");
                } else {
                    info!("disconnected");
                }
                self.close = Some(match error {
                    Some(e) => Close::Error(format!("Disconnected from {}: {e}", self.account)),
                    None => Close::Quiet,
                });
            }
        }
    }

    fn session_window_event(&mut self, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                self.end_session();
                self.close = Some(Close::Quiet);
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(size) => {
                self.window_resized(size);
                self.redraw_later();
            }
            WindowEvent::Focused(true) => {
                // Lock keys may have been toggled while another app had focus.
                if let Some(session) = &self.session {
                    session.sync_lock_keys(locks::local());
                }
                self.offer_local_clipboard();
            }
            WindowEvent::Focused(false) => {
                self.release_all_keys();
                self.grab(false);
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => {
                if let PhysicalKey::Code(code) = event.physical_key {
                    self.key_input(code, event.state);
                }
            }
            WindowEvent::CursorMoved { position, .. } => {
                if self.mouse_mode == MouseMode::Client
                    && self.guest.is_some()
                    && let Some(session) = &self.session
                {
                    let (x, y) = self.viewport.to_guest(position.x, position.y, self.area);
                    session.mouse_position(0, x, y, self.buttons);
                }
            }
            WindowEvent::MouseInput { state, button, .. } => self.mouse_button(button, state),
            WindowEvent::MouseWheel { delta, .. } => self.wheel(delta),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_size_per_mode() {
        let window = PhysicalSize::new(3846, 2161);
        assert_eq!(guest_size(window, 2.0, false), (1923, 1081));
        assert_eq!(guest_size(window, 2.0, true), (3840, 2161));
    }

    #[test]
    fn window_size_per_mode() {
        let area = Area::whole(3840, 2160);
        assert_eq!(window_size(area, 2.0, true), PhysicalSize::new(3840, 2160));
        assert_eq!(window_size(area, 2.0, false), PhysicalSize::new(7680, 4320));
        // a boot screen would be tiny at one physical pixel per guest pixel
        let boot = Area::whole(1024, 768);
        assert_eq!(window_size(boot, 2.0, true), PhysicalSize::new(2048, 1536));
        assert_eq!(window_size(boot, 1.0, true), PhysicalSize::new(1024, 768));
    }
}
