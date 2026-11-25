//! The viewer window: renders the guest display and forwards input.

use std::collections::HashSet;
use std::num::NonZeroU32;
use std::sync::Arc;

use std::sync::Mutex;

use spice_session::{Config, CursorShape, MouseButton, MouseMode, Session, SessionEvent, SessionHandle, SharedSurface};
use tracing::{info, warn};
use winit::application::ApplicationHandler;
use winit::dpi::{LogicalSize, PhysicalPosition, PhysicalSize};
use winit::event::KeyEvent;
use winit::event::{DeviceEvent, DeviceId, ElementState, MouseScrollDelta, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoopProxy};
use winit::keyboard::{KeyCode, ModifiersState, PhysicalKey};
use winit::window::{CursorGrabMode, CustomCursor, Fullscreen, Window, WindowId};

use crate::render::{self, Area, Viewport};
use crate::ui::{self, Canvas, PasswordReply, Prompt, PromptAction, Text};
use crate::{keychain, keymap, locks};

type Surface = softbuffer::Surface<Arc<Window>, Arc<Window>>;

/// How long the guest display must stay unchanged before startup sizing ends.
const SETTLE_DELAY: std::time::Duration = std::time::Duration::from_millis(400);

/// Pixels of trackpad scrolling that make one wheel "click".
const PIXELS_PER_WHEEL_STEP: f64 = 40.0;

/// Events delivered to the UI thread.
#[derive(Debug)]
pub enum AppEvent {
    Session(SessionEvent),
    /// Outcome of a connection attempt.
    Connected(Result<SessionHandle, spice_session::Error>),
    /// The guest display stopped changing during startup (see `App::settle`).
    Settle(u64),
    /// Answer from the native password dialog (`None` if cancelled).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    Password(Option<PasswordReply>),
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

/// Starts connection attempts on the async runtime.
pub struct Connector {
    pub runtime: tokio::runtime::Handle,
    pub proxy: EventLoopProxy<AppEvent>,
    pub config: Config,
}

impl Connector {
    fn connect(&self, password: Option<String>) {
        let mut config = self.config.clone();
        config.password = password;
        let proxy = Mutex::new(self.proxy.clone());
        let result_proxy = self.proxy.clone();
        let sink = Arc::new(move |event| {
            let _ = proxy.lock().expect("proxy lock").send_event(AppEvent::Session(event));
        });
        self.runtime.spawn(async move {
            let result = Session::connect(config, sink).await;
            let _ = result_proxy.send_event(AppEvent::Connected(result));
        });
    }
}

pub struct App {
    connector: Connector,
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
    /// Startup phase: the window adopts the guest's display size. It ends
    /// once the display has been stable for `SETTLE_DELAY`.
    startup: bool,
    /// Identifies the latest scheduled `Settle` event; older ones are stale.
    settle_generation: u64,
    /// Size we asked the window manager for; the matching `Resized` event is
    /// ours, not the user's, and must not be sent back to the guest.
    pending_window_size: Option<PhysicalSize<u32>>,
    clipboard: Option<arboard::Clipboard>,
    clipboard_last: Option<String>,

    exit_error: Option<String>,
}

impl App {
    pub fn new(connector: Connector, resize_guest: bool) -> Self {
        let clipboard = arboard::Clipboard::new().map_err(|e| warn!("clipboard unavailable: {e}")).ok();
        let config = &connector.config;
        let title = config.title.clone().unwrap_or_else(|| format!("{} - SPICE", config.host));
        let account = keychain::account(config);
        let password_source = if config.password.is_some() { PasswordSource::Given } else { PasswordSource::Empty };
        Self {
            connector,
            account,
            password_source,
            session: None,
            prompt: None,
            status: String::new(),
            text: None,
            pointer: (0.0, 0.0),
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
            startup: true,
            settle_generation: 0,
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

    fn redraw_later(&self) {
        if let Some(w) = self.window() {
            w.request_redraw();
        }
    }

    // ----- connecting and authentication ------------------------------------

    /// First connection attempt: an explicit password, else a saved one, else none.
    fn start(&mut self) {
        let given = self.connector.config.password.clone();
        let password = match given {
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
        self.connector.connect(password);
    }

    /// Asks the user for a password: a native dialog where available,
    /// otherwise one drawn in the window.
    fn ask_password(&mut self, error: Option<String>, remember: bool) {
        self.status = "Password required".to_owned();
        #[cfg(target_os = "macos")]
        {
            let proxy = self.connector.proxy.clone();
            ui::ask_password(&self.account, error.as_deref(), remember, move |reply| {
                let _ = proxy.send_event(AppEvent::Password(reply));
            });
        }
        #[cfg(not(target_os = "macos"))]
        {
            self.prompt = Some(Prompt::new(self.account.clone(), remember, error));
        }
        self.redraw_later();
    }

    /// Connects with the password the user entered, or quits if cancelled.
    fn password_entered(&mut self, event_loop: &ActiveEventLoop, reply: Option<PasswordReply>) {
        let Some(PasswordReply { password, remember }) = reply else {
            event_loop.exit();
            return;
        };
        self.status = format!("Connecting to {}…", self.account);
        self.password_source = PasswordSource::Typed { password: password.clone(), remember };
        self.connector.connect(Some(password));
        self.redraw_later();
    }

    fn connected(&mut self, event_loop: &ActiveEventLoop, result: Result<SessionHandle, spice_session::Error>) {
        match result {
            Ok(session) => {
                info!("connected");
                session.sync_lock_keys(locks::local());
                self.session = Some(session);
                self.prompt = None;
                if let PasswordSource::Typed { password, remember } = &self.password_source {
                    let (account, password, remember) = (self.account.clone(), password.clone(), *remember);
                    // Credential stores may block (e.g. a Keychain access dialog).
                    self.connector.runtime.spawn_blocking(move || {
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
            Err(e) => {
                self.exit_error = Some(format!("cannot connect: {e}"));
                event_loop.exit();
            }
        }
        self.redraw_later();
    }

    fn prompt_action(&mut self, event_loop: &ActiveEventLoop, action: PromptAction) {
        match action {
            PromptAction::None => {}
            PromptAction::Cancel => self.password_entered(event_loop, None),
            PromptAction::Submit => {
                let Some(prompt) = &self.prompt else { return };
                let reply = PasswordReply { password: prompt.password.clone(), remember: prompt.remember };
                self.password_entered(event_loop, Some(reply));
            }
        }
        self.redraw_later();
    }

    fn prompt_key(&mut self, event_loop: &ActiveEventLoop, event: &KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        let paste = event.physical_key == PhysicalKey::Code(KeyCode::KeyV)
            && (self.modifiers.super_key() || self.modifiers.control_key());
        let Some(prompt) = self.prompt.as_mut() else { return };
        let action = if paste {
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
        self.prompt_action(event_loop, action);
        self.redraw_later();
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
            && let Some(session) = &self.session
        {
            tracing::debug!(w, h, "asking the guest for the window size");
            session.resize(w, h);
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
        let t_start = std::time::Instant::now();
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
        let Some(win) = self.window.clone() else { return };
        if self.startup || !self.guest_follows_window() {
            self.fit_window_to(area, &win);
        }
        if self.startup {
            self.schedule_settle();
        }
        win.request_redraw();
    }

    /// Asks the window manager for a window exactly the size of `area`.
    fn fit_window_to(&mut self, area: Area, win: &Window) {
        let size = LogicalSize::new(f64::from(area.width), f64::from(area.height));
        let physical: PhysicalSize<u32> = size.to_physical(win.scale_factor());
        if win.inner_size() != physical {
            self.pending_window_size = Some(physical);
            if let Some(applied) = win.request_inner_size(size) {
                self.window_resized(applied);
            }
        }
    }

    /// (Re)starts the startup settle timer.
    fn schedule_settle(&mut self) {
        self.settle_generation += 1;
        let generation = self.settle_generation;
        let proxy = self.connector.proxy.clone();
        self.connector.runtime.spawn(async move {
            tokio::time::sleep(SETTLE_DELAY).await;
            let _ = proxy.send_event(AppEvent::Settle(generation));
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
        if let Some(session) = &self.session {
            session.mouse_button(button, pressed, self.buttons);
        }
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
        let Some(session) = &self.session else { return };
        for _ in 0..(steps.abs() as u32).min(10) {
            session.mouse_button(button, true, self.buttons | button.mask());
            session.mouse_button(button, false, self.buttons);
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

    fn offer_local_clipboard(&mut self) {
        if !self.agent_connected || self.session.is_none() {
            return;
        }
        let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) else { return };
        if self.clipboard_last.as_deref() != Some(&text) {
            self.clipboard_last = Some(text.clone());
            if let Some(session) = &self.session {
                session.clipboard_offer(text);
            }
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

impl ApplicationHandler<AppEvent> for App {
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
        self.start();
    }

    fn user_event(&mut self, event_loop: &ActiveEventLoop, event: AppEvent) {
        match event {
            AppEvent::Connected(result) => self.connected(event_loop, result),
            AppEvent::Password(reply) => self.password_entered(event_loop, reply),
            AppEvent::Settle(generation) => self.settle(generation),
            AppEvent::Session(event) => self.session_event(event_loop, event),
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        // Before the session exists only the password dialog takes input.
        if self.session.is_none() {
            match event {
                WindowEvent::CloseRequested => event_loop.exit(),
                WindowEvent::RedrawRequested => self.redraw(),
                WindowEvent::Resized(_) => self.redraw_later(),
                WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
                WindowEvent::KeyboardInput { event, is_synthetic: false, .. } => self.prompt_key(event_loop, &event),
                WindowEvent::CursorMoved { position, .. } => self.pointer = (position.x, position.y),
                WindowEvent::MouseInput {
                    state: ElementState::Pressed,
                    button: winit::event::MouseButton::Left,
                    ..
                } => {
                    let (x, y) = self.pointer;
                    if let Some(prompt) = self.prompt.as_mut() {
                        let action = prompt.click(x as f32, y as f32);
                        self.prompt_action(event_loop, action);
                    }
                }
                _ => {}
            }
            return;
        }
        self.session_window_event(event_loop, event);
    }

    fn device_event(&mut self, _event_loop: &ActiveEventLoop, _id: DeviceId, event: DeviceEvent) {
        if let DeviceEvent::MouseMotion { delta: (dx, dy) } = event
            && self.grabbed
            && self.mouse_mode == MouseMode::Server
            && let Some(session) = &self.session
        {
            session.mouse_motion(dx.round() as i32, dy.round() as i32, self.buttons);
        }
    }
}

impl App {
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
                let area = match self.logical_window_size() {
                    Some((ww, wh)) if !self.startup && self.guest_follows_window() => {
                        Area { x: 0, y: 0, width: ww.min(w), height: wh.min(h) }
                    }
                    _ => Area::whole(w, h),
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
                    // An agent arriving after startup gets the window size now.
                    if !self.startup {
                        self.request_guest_resize();
                    }
                }
            }
            SessionEvent::ClipboardText(text) => self.set_local_clipboard(text),
            SessionEvent::Disconnected(error) => {
                if let Some(e) = &error {
                    warn!("disconnected: {e}");
                } else {
                    info!("disconnected");
                }
                self.exit_error = error.map(|e| format!("disconnected: {e}"));
                event_loop.exit();
            }
        }
    }

    fn session_window_event(&mut self, event_loop: &ActiveEventLoop, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => {
                if let Some(session) = &self.session {
                    session.disconnect();
                }
                event_loop.exit();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            WindowEvent::Resized(size) => {
                self.window_resized(size);
                if let Some(w) = self.window() {
                    w.request_redraw();
                }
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
                    self.key(code, event.state);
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
