//! The connection manager window: bookmarks, ad-hoc addresses and the
//! "Connection" and "USB" menus.
//!
//! AppKit reports button clicks, table data requests and window events to an
//! Objective-C object, so this file declares one (`Controller`) with objc2's
//! `define_class!`. That macro, and handing the object to AppKit as a
//! target, can only be written with `unsafe`; this is the only file in the
//! workspace that allows it. Each `unsafe` states why it is sound.
#![allow(unsafe_code)]

use std::cell::{Cell, OnceCell, RefCell};
use std::path::PathBuf;

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSAlertStyle, NSApplication, NSAutoresizingMaskOptions, NSBackingStoreType,
    NSBezelStyle, NSBorderType, NSButton, NSControlStateValueOff, NSControlStateValueOn, NSControlTextEditingDelegate,
    NSEventModifierFlags, NSFont, NSMenu, NSMenuDelegate, NSMenuItem, NSModalResponse, NSModalResponseOK, NSOpenPanel,
    NSResponder, NSScrollView, NSTableColumn, NSTableView, NSTableViewDataSource, NSTableViewDelegate, NSTextField,
    NSView, NSWindow, NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{NSInteger, NSNotification, NSString};
use spice_session::usb_devices::{DeviceInfo, can_capture, list_devices};
use tracing::warn;
use winit::event_loop::EventLoopProxy;

use super::editor::{Form, PasswordEdit};
use super::rect;
use crate::app::{AppEvent, ManagerRequest};
use crate::bookmarks::{self, Bookmark, Connection};
use crate::keychain;
use crate::usb::{MenuState, UsbMenu};

const WIDTH: f64 = 600.0;
const HEIGHT: f64 = 480.0;
const MARGIN: f64 = 20.0;

struct Widgets {
    window: Retained<NSWindow>,
    table: Retained<NSTableView>,
    address: Retained<NSTextField>,
    /// Buttons that act on the selected bookmark.
    need_selection: Vec<Retained<NSButton>>,
}

struct Ivars {
    proxy: EventLoopProxy<AppEvent>,
    /// The bookmarks file (`None` if there is no home directory).
    path: Option<PathBuf>,
    bookmarks: RefCell<Vec<Bookmark>>,
    widgets: OnceCell<Widgets>,
    /// The window is on screen.
    open: Cell<bool>,
    /// The window has been on screen at some point.
    shown: Cell<bool>,
    /// CA path field of the editor sheet currently shown (for "Choose…").
    ca_field: RefCell<Option<Retained<NSTextField>>>,
    usb: RefCell<UsbMenu>,
    /// The devices in the "USB" menu; items refer to them by their tag.
    usb_devices: RefCell<Vec<DeviceInfo>>,
}

define_class!(
    // SAFETY: NSObject has no subclassing requirements, and `Controller`
    // does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = Ivars]
    struct Controller;

    // SAFETY (all methods below): the selectors and signatures match what
    // AppKit sends: actions take the sender object; the delegate and data
    // source methods match their protocol declarations.
    impl Controller {
        #[unsafe(method(showManager:))]
        fn show_manager_action(&self, _sender: Option<&AnyObject>) {
            self.show(false);
        }

        #[unsafe(method(connectToAddress:))]
        fn connect_to_address_action(&self, _sender: Option<&AnyObject>) {
            self.show(true);
        }

        #[unsafe(method(connectAddress:))]
        fn connect_address_action(&self, _sender: Option<&AnyObject>) {
            self.open_address(false);
        }

        #[unsafe(method(connectAddressNewWindow:))]
        fn connect_address_new_window_action(&self, _sender: Option<&AnyObject>) {
            self.open_address(true);
        }

        #[unsafe(method(saveAddress:))]
        fn save_address_action(&self, _sender: Option<&AnyObject>) {
            let address = self.widgets().address.stringValue().to_string();
            match bookmarks::parse_address(&address) {
                Ok(config) => {
                    let password = config.password.clone().unwrap_or_default();
                    let remember = !password.is_empty();
                    self.edit(Bookmark::from_config(&config), password, remember, None);
                }
                Err(e) => self.alert("Invalid address", &format!("{e:#}")),
            }
        }

        #[unsafe(method(openSelected:))]
        fn open_selected_action(&self, _sender: Option<&AnyObject>) {
            self.open_selected(false);
        }

        #[unsafe(method(openSelectedNewWindow:))]
        fn open_selected_new_window_action(&self, _sender: Option<&AnyObject>) {
            self.open_selected(true);
        }

        #[unsafe(method(addBookmark:))]
        fn add_action(&self, _sender: Option<&AnyObject>) {
            self.edit(Bookmark::new(), String::new(), false, None);
        }

        #[unsafe(method(editBookmark:))]
        fn edit_action(&self, _sender: Option<&AnyObject>) {
            if let Some(bookmark) = self.selected() {
                self.edit(bookmark, String::new(), false, None);
            }
        }

        #[unsafe(method(removeBookmark:))]
        fn remove_action(&self, _sender: Option<&AnyObject>) {
            if let Some(bookmark) = self.selected() {
                self.confirm_remove(bookmark);
            }
        }

        #[unsafe(method(chooseCertificate:))]
        fn choose_certificate_action(&self, _sender: Option<&AnyObject>) {
            self.choose_certificate();
        }

        #[unsafe(method(toggleUsbDevice:))]
        fn toggle_usb_device_action(&self, item: &NSMenuItem) {
            self.toggle_usb_device(item.tag());
        }
    }

    unsafe impl NSObjectProtocol for Controller {}

    unsafe impl NSMenuDelegate for Controller {
        // Sent before the "USB" menu opens.
        #[unsafe(method(menuNeedsUpdate:))]
        fn menu_needs_update(&self, menu: &NSMenu) {
            self.fill_usb_menu(menu);
        }
    }

    unsafe impl NSWindowDelegate for Controller {
        #[unsafe(method(windowWillClose:))]
        fn window_will_close(&self, _notification: &NSNotification) {
            self.ivars().open.set(false);
            self.send(ManagerRequest::Closed);
        }
    }

    unsafe impl NSControlTextEditingDelegate for Controller {}

    unsafe impl NSTableViewDataSource for Controller {
        #[unsafe(method(numberOfRowsInTableView:))]
        fn number_of_rows(&self, _table: &NSTableView) -> NSInteger {
            self.ivars().bookmarks.borrow().len() as NSInteger
        }

        #[unsafe(method_id(tableView:objectValueForTableColumn:row:))]
        fn object_value(
            &self,
            _table: &NSTableView,
            column: Option<&NSTableColumn>,
            row: NSInteger,
        ) -> Option<Retained<AnyObject>> {
            self.cell_text(column, row).map(|text| NSString::from_str(&text).into())
        }
    }

    unsafe impl NSTableViewDelegate for Controller {
        #[unsafe(method(tableViewSelectionDidChange:))]
        fn selection_did_change(&self, _notification: &NSNotification) {
            self.update_buttons();
        }
    }
);

impl Controller {
    fn new(mtm: MainThreadMarker, proxy: EventLoopProxy<AppEvent>) -> Retained<Self> {
        let path = bookmarks::default_path();
        let mut list = path.as_deref().map(bookmarks::load).unwrap_or_default();
        sort(&mut list);
        let this = Self::alloc(mtm).set_ivars(Ivars {
            proxy,
            path,
            bookmarks: RefCell::new(list),
            widgets: OnceCell::new(),
            open: Cell::new(false),
            shown: Cell::new(false),
            ca_field: RefCell::new(None),
            usb: RefCell::default(),
            usb_devices: RefCell::default(),
        });
        // SAFETY: `init` is NSObject's designated initialiser.
        unsafe { msg_send![super(this), init] }
    }

    fn cell_text(&self, column: Option<&NSTableColumn>, row: NSInteger) -> Option<String> {
        let bookmarks = self.ivars().bookmarks.borrow();
        let bookmark = bookmarks.get(usize::try_from(row).ok()?)?;
        Some(match column?.identifier().to_string().as_str() {
            "address" => bookmark.address(),
            _ => bookmark.display_name().to_owned(),
        })
    }

    fn target(&self) -> &AnyObject {
        self.as_ref()
    }

    fn send(&self, request: ManagerRequest) {
        let _ = self.ivars().proxy.send_event(AppEvent::Manager(request));
    }

    /// A push button that sends `action` to this controller.
    fn button(&self, title: &str, action: Sel) -> Retained<NSButton> {
        // SAFETY: the controller implements `action`, and outlives the
        // window's buttons (the `Manager` keeps it alive for the whole run).
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &NSString::from_str(title),
                Some(self.target()),
                Some(action),
                self.mtm(),
            )
        };
        button.sizeToFit();
        let mut frame = button.frame();
        frame.size.width = frame.size.width.max(80.0);
        button.setFrame(frame);
        button
    }

    // ----- window ------------------------------------------------------------

    fn widgets(&self) -> &Widgets {
        self.ivars().widgets.get_or_init(|| self.build())
    }

    fn build(&self) -> Widgets {
        let mtm = self.mtm();
        let style = NSWindowStyleMask::Titled
            | NSWindowStyleMask::Closable
            | NSWindowStyleMask::Miniaturizable
            | NSWindowStyleMask::Resizable;
        // SAFETY: a plain window; released-when-closed is turned off right
        // away so the `Retained` we keep stays the only owner.
        let window = unsafe {
            NSWindow::initWithContentRect_styleMask_backing_defer(
                mtm.alloc(),
                rect(0.0, 0.0, WIDTH, HEIGHT),
                style,
                NSBackingStoreType::Buffered,
                false,
            )
        };
        // SAFETY: see above.
        unsafe { window.setReleasedWhenClosed(false) };
        window.setTitle(&NSString::from_str("SPICE Connections"));
        window.setContentMinSize(objc2_foundation::NSSize::new(480.0, 360.0));
        window.center();
        window.setFrameAutosaveName(&NSString::from_str("SpiceConnections"));
        window.setDelegate(Some(ProtocolObject::from_ref(self)));
        let content = window.contentView().expect("window has a content view");

        let top = NSAutoresizingMaskOptions::ViewMinYMargin;
        let bottom = NSAutoresizingMaskOptions::ViewMaxYMargin;
        let right = NSAutoresizingMaskOptions::ViewMinXMargin;
        let add = |view: &NSView, mask: NSAutoresizingMaskOptions| {
            view.setAutoresizingMask(mask);
            content.addSubview(view);
        };
        // Lays buttons out right to left, ending at `right_edge`.
        let row_right = |buttons: &[&NSButton], y: f64, mask: NSAutoresizingMaskOptions| {
            let mut x = WIDTH - MARGIN + 6.0; // push buttons have a 6pt inset
            for b in buttons {
                let mut f = b.frame();
                x -= f.size.width;
                f.origin = objc2_foundation::NSPoint::new(x, y);
                b.setFrame(f);
                add(b, mask | right);
                x -= 4.0;
            }
        };

        // Quick connect.
        let heading = |title: &str, y: f64| {
            let label = NSTextField::labelWithString(&NSString::from_str(title), mtm);
            label.setFont(Some(&NSFont::boldSystemFontOfSize(13.0)));
            label.setFrame(rect(MARGIN, y, WIDTH - 2.0 * MARGIN, 18.0));
            add(&label, top | NSAutoresizingMaskOptions::ViewWidthSizable);
        };
        heading("Connect to address", HEIGHT - 38.0);
        let address = NSTextField::initWithFrame(mtm.alloc(), rect(MARGIN, HEIGHT - 70.0, WIDTH - 2.0 * MARGIN, 24.0));
        address.setPlaceholderString(Some(&NSString::from_str("host:port, spice://host:port or a .vv file")));
        // SAFETY: as for `button`; Return in the field sends `connectAddress:`.
        unsafe {
            address.setTarget(Some(self.target()));
            address.setAction(Some(sel!(connectAddress:)));
        }
        add(&address, top | NSAutoresizingMaskOptions::ViewWidthSizable);
        let connect = self.button("Connect", sel!(connectAddress:));
        let connect_new = self.button("Connect in New Window", sel!(connectAddressNewWindow:));
        let save = self.button("Save as Bookmark…", sel!(saveAddress:));
        row_right(&[&connect, &connect_new, &save], HEIGHT - 108.0, top);

        // Bookmarks.
        heading("Bookmarks", HEIGHT - 142.0);
        let table = NSTableView::initWithFrame(mtm.alloc(), rect(0.0, 0.0, WIDTH - 2.0 * MARGIN, 200.0));
        for (id, title, width) in [("name", "Name", 220.0), ("address", "Address", 320.0)] {
            let column = NSTableColumn::initWithIdentifier(mtm.alloc(), &NSString::from_str(id));
            column.setTitle(&NSString::from_str(title));
            column.setWidth(width);
            column.setEditable(false);
            table.addTableColumn(&column);
        }
        table.setUsesAlternatingRowBackgroundColors(true);
        // SAFETY: the controller implements the data source and delegate
        // methods it declares and outlives the table; double-click sends
        // `openSelected:`, which it implements.
        unsafe {
            table.setDataSource(Some(ProtocolObject::from_ref(self)));
            table.setDelegate(Some(ProtocolObject::from_ref(self)));
            table.setTarget(Some(self.target()));
            table.setDoubleAction(Some(sel!(openSelected:)));
        }
        let scroll =
            NSScrollView::initWithFrame(mtm.alloc(), rect(MARGIN, 56.0, WIDTH - 2.0 * MARGIN, HEIGHT - 56.0 - 150.0));
        scroll.setDocumentView(Some(&table));
        scroll.setHasVerticalScroller(true);
        scroll.setBorderType(NSBorderType::BezelBorder);
        add(&scroll, NSAutoresizingMaskOptions::ViewWidthSizable | NSAutoresizingMaskOptions::ViewHeightSizable);

        let small = |title: &str, action: Sel, x: f64| {
            let b = self.button(title, action);
            b.setBezelStyle(NSBezelStyle::Push);
            let mut f = b.frame();
            f.origin = objc2_foundation::NSPoint::new(x, 14.0);
            if title.chars().count() == 1 {
                f.size.width = 40.0;
            }
            b.setFrame(f);
            add(&b, bottom);
            b
        };
        let plus = small("+", sel!(addBookmark:), MARGIN - 6.0);
        let minus = small("−", sel!(removeBookmark:), plus.frame().origin.x + 40.0);
        let edit = small("Edit…", sel!(editBookmark:), minus.frame().origin.x + 40.0);
        let _ = plus;
        let open = self.button("Open", sel!(openSelected:));
        open.setKeyEquivalent(&NSString::from_str("\r"));
        let open_new = self.button("Open in New Window", sel!(openSelectedNewWindow:));
        row_right(&[&open, &open_new], 14.0, bottom);

        window.setInitialFirstResponder(Some(&address));
        let widgets = Widgets { window, table, address, need_selection: vec![minus, edit, open, open_new] };
        for b in &widgets.need_selection {
            b.setEnabled(false);
        }
        widgets
    }

    fn show(&self, focus_address: bool) {
        let w = self.widgets();
        let app = NSApplication::sharedApplication(self.mtm());
        #[allow(deprecated)] // `activate()` needs macOS 14; this works everywhere.
        app.activateIgnoringOtherApps(true);
        w.window.makeKeyAndOrderFront(None);
        self.ivars().open.set(true);
        self.ivars().shown.set(true);
        if focus_address || self.ivars().bookmarks.borrow().is_empty() {
            let responder: &NSResponder = w.address.as_ref();
            w.window.makeFirstResponder(Some(responder));
        } else {
            let responder: &NSResponder = w.table.as_ref();
            w.window.makeFirstResponder(Some(responder));
            if w.table.selectedRow() < 0 {
                w.table
                    .selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(0), false);
            }
        }
    }

    fn update_buttons(&self) {
        let Some(w) = self.ivars().widgets.get() else { return };
        let selected = w.table.selectedRow() >= 0;
        for b in &w.need_selection {
            b.setEnabled(selected);
        }
    }

    /// Shows a warning sheet on the manager window.
    fn alert(&self, title: &str, message: &str) {
        let alert = NSAlert::new(self.mtm());
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.setMessageText(&NSString::from_str(title));
        alert.setInformativeText(&NSString::from_str(message));
        alert.beginSheetModalForWindow_completionHandler(&self.widgets().window, None);
    }

    // ----- connecting ----------------------------------------------------------

    fn selected(&self) -> Option<Bookmark> {
        let row = usize::try_from(self.ivars().widgets.get()?.table.selectedRow()).ok()?;
        self.ivars().bookmarks.borrow().get(row).cloned()
    }

    fn open_selected(&self, new_window: bool) {
        let Some(bookmark) = self.selected() else { return };
        match bookmark.connection() {
            Ok(connection) => self.send(ManagerRequest::Open { connection, new_window }),
            Err(e) => self.alert(&format!("Cannot open “{}”", bookmark.display_name()), &format!("{e:#}")),
        }
    }

    fn open_address(&self, new_window: bool) {
        let address = self.widgets().address.stringValue().to_string();
        match bookmarks::parse_address(&address) {
            Ok(config) => {
                let connection = Connection { config, resize_guest: true, hidpi: false, usb: Vec::new() };
                self.send(ManagerRequest::Open { connection, new_window })
            }
            Err(e) => self.alert("Invalid address", &format!("{e:#}")),
        }
    }

    // ----- editing ---------------------------------------------------------------

    /// Changes the bookmark list, saves it and refreshes the table, keeping
    /// `select` (a bookmark id) selected.
    fn update(&self, select: Option<u64>, change: impl FnOnce(&mut Vec<Bookmark>)) {
        let row = {
            let mut list = self.ivars().bookmarks.borrow_mut();
            change(&mut list);
            sort(&mut list);
            if let Some(path) = &self.ivars().path
                && let Err(e) = bookmarks::save(path, &list)
            {
                warn!("{e:#}");
                drop(list);
                self.alert("Cannot save bookmarks", &format!("{e:#}"));
                return;
            }
            select.and_then(|id| list.iter().position(|b| b.id == id))
        };
        let table = &self.widgets().table;
        table.reloadData();
        if let Some(row) = row {
            table.selectRowIndexes_byExtendingSelection(&objc2_foundation::NSIndexSet::indexSetWithIndex(row), false);
            table.scrollRowToVisible(row as NSInteger);
        }
        self.update_buttons();
    }

    fn confirm_remove(&self, bookmark: Bookmark) {
        let alert = NSAlert::new(self.mtm());
        alert.setMessageText(&NSString::from_str(&format!("Delete “{}”?", bookmark.display_name())));
        alert.setInformativeText(&NSString::from_str("The saved password, if any, stays in the Keychain."));
        alert.addButtonWithTitle(&NSString::from_str("Delete"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        let this = self.retain();
        let handler = RcBlock::new(move |response: NSModalResponse| {
            if response == NSAlertFirstButtonReturn {
                this.update(None, |list| list.retain(|b| b.id != bookmark.id));
            }
        });
        alert.beginSheetModalForWindow_completionHandler(&self.widgets().window, Some(&handler));
    }

    /// Shows the editor sheet for `bookmark` (id 0 = new).
    fn edit(&self, bookmark: Bookmark, password: String, remember: bool, error: Option<String>) {
        let mtm = self.mtm();
        let account = keychain_account(&bookmark);
        let has_saved = account.as_deref().and_then(keychain::load).is_some();
        let form = Form::new(mtm, &bookmark, &password, remember || has_saved, has_saved);
        // SAFETY: as for `button`.
        unsafe {
            form.choose_ca.setTarget(Some(self.target()));
            form.choose_ca.setAction(Some(sel!(chooseCertificate:)));
        }
        *self.ivars().ca_field.borrow_mut() = Some(form.ca_file.clone());

        let alert = NSAlert::new(mtm);
        let title = if bookmark.id == 0 { "New Bookmark" } else { "Edit Bookmark" };
        alert.setMessageText(&NSString::from_str(title));
        if let Some(error) = &error {
            alert.setAlertStyle(NSAlertStyle::Warning);
            alert.setInformativeText(&NSString::from_str(error));
        }
        alert.addButtonWithTitle(&NSString::from_str("Save"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        alert.setAccessoryView(Some(&form.view));
        alert.layout();
        let sheet = alert.window();
        sheet.setAutorecalculatesKeyViewLoop(true);
        sheet.setInitialFirstResponder(Some(form.first_field()));

        let this = self.retain();
        let id = bookmark.id;
        let form = std::rc::Rc::new(form);
        let form_for_handler = form.clone();
        let handler = RcBlock::new(move |response: NSModalResponse| {
            *this.ivars().ca_field.borrow_mut() = None;
            if response != NSAlertFirstButtonReturn {
                return;
            }
            let form = &form_for_handler;
            match form.bookmark(id) {
                Ok(mut saved) => {
                    if saved.id == 0 {
                        saved.id = bookmarks::next_id(&this.ivars().bookmarks.borrow());
                    }
                    apply_password(&saved, &form.password());
                    let select = saved.id;
                    this.update(Some(select), move |list| match list.iter_mut().find(|b| b.id == saved.id) {
                        Some(existing) => *existing = saved,
                        None => list.push(saved),
                    });
                }
                Err(error) => {
                    let PasswordEdit { password, remember } = form.password();
                    this.edit(form.lenient(id), password, remember, Some(error));
                }
            }
        });
        alert.beginSheetModalForWindow_completionHandler(&self.widgets().window, Some(&handler));
        let responder: &NSResponder = form.first_field().as_ref();
        sheet.makeFirstResponder(Some(responder));
    }

    fn choose_certificate(&self) {
        let Some(field) = self.ivars().ca_field.borrow().clone() else { return };
        let panel = NSOpenPanel::openPanel(self.mtm());
        panel.setCanChooseDirectories(false);
        panel.setCanChooseFiles(true);
        panel.setAllowsMultipleSelection(false);
        panel.setMessage(Some(&NSString::from_str(
            "Choose the CA certificate (PEM) that signed the server's certificate",
        )));
        if panel.runModal() == NSModalResponseOK
            && let Some(path) = panel.URL().and_then(|url| url.path())
        {
            field.setStringValue(&path);
        }
    }

    fn install_menu(&self) {
        let mtm = self.mtm();
        let Some(main) = NSApplication::sharedApplication(mtm).mainMenu() else {
            warn!("no main menu; the Connection menu is not available");
            return;
        };
        let menu = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("Connection"));
        for (title, action, key) in
            [("Connections…", sel!(showManager:), "o"), ("Connect to Address…", sel!(connectToAddress:), "k")]
        {
            // SAFETY: the controller implements `action` and lives for the
            // whole run (owned by the app's `Manager`).
            let item = unsafe {
                let item = NSMenuItem::initWithTitle_action_keyEquivalent(
                    mtm.alloc(),
                    &NSString::from_str(title),
                    Some(action),
                    &NSString::from_str(key),
                );
                item.setTarget(Some(self.target()));
                item
            };
            item.setKeyEquivalentModifierMask(NSEventModifierFlags::Command);
            menu.addItem(&item);
        }
        let top = NSMenuItem::new(mtm);
        top.setSubmenu(Some(&menu));
        // After the application menu.
        main.insertItem_atIndex(&top, 1.min(main.numberOfItems()));

        let usb = NSMenu::initWithTitle(mtm.alloc(), &NSString::from_str("USB"));
        usb.setAutoenablesItems(false);
        usb.setDelegate(Some(ProtocolObject::from_ref(self)));
        let top = NSMenuItem::new(mtm);
        top.setSubmenu(Some(&usb));
        main.insertItem_atIndex(&top, 2.min(main.numberOfItems()));
    }

    // ----- USB menu ----------------------------------------------------------------

    fn fill_usb_menu(&self, menu: &NSMenu) {
        let mtm = self.mtm();
        let devices = list_devices();
        let state = self.ivars().usb.borrow();
        menu.removeAllItems();
        let heading = NSMenuItem::new(mtm);
        heading.setTitle(&NSString::from_str(&state.heading(devices.len())));
        heading.setEnabled(false);
        menu.addItem(&heading);
        for (tag, device) in devices.iter().enumerate() {
            let Some(MenuState { checked, enabled }) = state.device(device.id) else { continue };
            let item = NSMenuItem::new(mtm);
            item.setTitle(&NSString::from_str(&device.name()));
            item.setTag(tag as NSInteger);
            item.setState(if checked { NSControlStateValueOn } else { NSControlStateValueOff });
            item.setEnabled(enabled);
            // SAFETY: the controller implements the action, which takes the
            // menu item, and lives for the whole run.
            unsafe {
                item.setTarget(Some(self.target()));
                item.setAction(Some(sel!(toggleUsbDevice:)));
            }
            menu.addItem(&item);
        }
        drop(state);
        *self.ivars().usb_devices.borrow_mut() = devices;
    }

    fn toggle_usb_device(&self, tag: NSInteger) {
        let device = usize::try_from(tag).ok().and_then(|i| self.ivars().usb_devices.borrow().get(i).cloned());
        let Some(device) = device else { return };
        let forward = !self.ivars().usb.borrow().here.contains(&device.id);
        // Without permission to capture, such devices only give an error.
        if forward && can_capture() && (device.is_input() || device.is_storage()) && !self.confirm_capture(&device) {
            return;
        }
        self.send(ManagerRequest::Usb { device: device.id, forward });
    }

    /// Asks before taking a device away that the Mac itself is likely to need.
    fn confirm_capture(&self, device: &DeviceInfo) -> bool {
        let alert = NSAlert::new(self.mtm());
        alert.setAlertStyle(NSAlertStyle::Warning);
        alert.setMessageText(&NSString::from_str(&format!("Forward “{}”?", device.name())));
        alert.setInformativeText(&NSString::from_str(if device.is_storage() {
            "This Mac cannot use the disk while it is forwarded. Eject it first, or data may be lost."
        } else {
            "This Mac cannot use the keyboard, mouse or other input device while it is forwarded."
        }));
        alert.addButtonWithTitle(&NSString::from_str("Forward"));
        alert.addButtonWithTitle(&NSString::from_str("Cancel"));
        alert.runModal() == NSAlertFirstButtonReturn
    }
}

fn sort(list: &mut [Bookmark]) {
    list.sort_by_cached_key(|b| (b.display_name().to_lowercase(), b.id));
}

/// The Keychain account a bookmark's password is stored under.
fn keychain_account(bookmark: &Bookmark) -> Option<String> {
    if bookmark.validate().is_err() {
        return None;
    }
    let mut config = spice_session::Config {
        host: bookmark.host.trim().to_owned(),
        port: bookmark.port,
        tls_port: bookmark.tls_port,
        ..Default::default()
    };
    bookmarks::default_port(&mut config);
    Some(keychain::account(&config))
}

/// Stores or forgets the bookmark's password as the editor says.
fn apply_password(bookmark: &Bookmark, edit: &PasswordEdit) {
    let Some(account) = keychain_account(bookmark) else { return };
    if !edit.remember {
        keychain::forget(&account);
    } else if !edit.password.is_empty() {
        keychain::store(&account, &edit.password);
    }
}

/// The connection manager window and the "Connection" and "USB" menus.
pub struct Manager(Retained<Controller>);

impl std::fmt::Debug for Manager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Manager").field("open", &self.is_visible()).finish()
    }
}

impl Manager {
    /// Loads the bookmarks and adds the menus. Must run on the
    /// main thread after the application finished launching.
    pub fn new(proxy: EventLoopProxy<AppEvent>) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let controller = Controller::new(mtm, proxy);
        controller.install_menu();
        Some(Self(controller))
    }

    /// Brings the window to the front; `focus_address` puts the cursor in the address field.
    pub fn show(&self, focus_address: bool) {
        self.0.show(focus_address);
    }

    pub fn is_visible(&self) -> bool {
        self.0.ivars().open.get()
    }

    /// Whether the window has been shown in this run.
    pub fn was_shown(&self) -> bool {
        self.0.ivars().shown.get()
    }

    /// Sets what the "USB" menu shows when it is opened next.
    pub fn set_usb_menu(&self, menu: UsbMenu) {
        *self.0.ivars().usb.borrow_mut() = menu;
    }

    /// Shows an error as a sheet on the manager window.
    pub fn alert(&self, message: &str) {
        self.0.alert("Connection failed", message);
    }
}
