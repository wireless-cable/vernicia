//! The locked pictures in the window (section 21 of the requirements): the dialog that locks pictures and asks for a
//! password, the locked view in place of the library, its close, and the clean of the backups in the background. The
//! texts and the rules with no widget are in `vernicia_viewmodel::vault`.
//!
//! The dialog has one state: the page that shows. Each slow step runs on a worker thread (`run`), and the dialog shows
//! the page *working* with a cancel in this time. No total shows: it would tell how many files the other locks have.

use std::cell::{Cell, RefCell};
use std::os::fd::AsFd;
use std::rc::{Rc, Weak};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::db::Db;
use vernicia_core::grid::{Entry, FileRef};
use vernicia_core::log::{Level, log};
use vernicia_core::pool::lowest_priority;
use vernicia_core::thumbs::Thumbs;
use vernicia_core::vault::clean::{Cleaned, clean_backups};
use vernicia_core::vault::moves::{self, Note, Stop};
use vernicia_core::vault::slots::{FreePassword, new_lock, prepare_library};
use vernicia_core::vault::view::{Found, View};
use vernicia_core::vault::{self as store, Error, ExposeSecret, Key, Kind, SecretString};
use vernicia_platform::sandbox::end_now;
use vernicia_viewmodel as vm;
use vernicia_viewmodel::ErrorMessage;
use vernicia_viewmodel::grid::{GridModel, Source, ThumbReply};
use vernicia_viewmodel::library as lib;
use vernicia_viewmodel::vault::{self as text, Page};

use crate::desktop::{self, Guard, Signal};
use crate::grid::{Files, Library, helper_path};
use crate::locked::{Handle, Locked, erase};
use crate::{
    App, RESOURCES, close, current, library_row, object, preferences, selected, set_actions,
    set_model, show,
};

/// The commands exist only with this feature. The recovery and the clean of the backups always run: with no store, they do
/// nothing.
const ON: bool = cfg!(feature = "locked-pictures");
/// How long the program waits for a read of a closed view that hangs. Then it ends, because this read has the key.
const HANG: Duration = Duration::from_secs(20);
/// The same for an unlock for good that runs at the close. Its last step can flush a large file. The journal covers an end
/// of the program in it.
const UNLOCK_HANG: Duration = Duration::from_secs(40);

/// What the dialog works on.
#[derive(Default)]
struct Flow {
    /// The items to lock. `None`: the dialog opens the locked view.
    lock: Option<Vec<i64>>,
    /// The items of the locked view that go into the library.
    unlock: Vec<i64>,
    /// The new password is for the lock of the open view.
    password: bool,
    /// The checked password and the key of a new lock.
    free: Option<FreePassword>,
    key: Option<Key>,
    /// The new lock is the first one: the limits show before the recovery key.
    first: bool,
    /// The key is in a file.
    saved: bool,
    /// The number of the save of the key that runs: the file dialog is open, or vernicia writes the file.
    saving: Option<u32>,
    /// Closes the file dialog for the key.
    chooser: Option<gio::Cancellable>,
}

struct Widgets {
    dialog: adw::Window,
    stack: gtk::Stack,
    password_text: gtk::Label,
    password: gtk::PasswordEntry,
    password_error: gtk::Label,
    password_next: gtk::Button,
    new_lock: gtk::Button,
    new_text: gtk::Label,
    new_password: gtk::PasswordEntry,
    new_again: gtk::PasswordEntry,
    new_error: gtk::Label,
    new_next: gtk::Button,
    limits: gtk::ListBox,
    recovery_on: gtk::CheckButton,
    recovery_key: gtk::Label,
    recovery_save: gtk::Button,
    recovery_icon: gtk::Image,
    recovery_saved: gtk::Label,
    recovery_wrote: gtk::CheckButton,
    recovery_off: gtk::CheckButton,
    recovery_next: gtk::Button,
    working_text: gtk::Label,
    working_bar: gtk::ProgressBar,
    working_cancel: gtk::Button,
    report_text: gtk::Label,
    report_next: gtk::Button,
    confirm_text: gtk::Label,
    confirm_cancel: gtk::Button,
    confirm_next: gtk::Button,
    both_text: gtk::Label,
    both_later: gtk::Button,
    /// The top of the main window: the page switcher of the library, or the title and the button of the locked view.
    header: adw::HeaderBar,
    main_bar: gtk::Box,
    locked_top: gtk::Box,
    /// The view does not close by itself (VLT-022).
    warning: gtk::Label,
    menu_button: gtk::MenuButton,
    main_menu: gio::MenuModel,
    locked_menu: gio::MenuModel,
    /// The menu on a picture of the locked view.
    grid_menu: gio::MenuModel,
}

/// The state of the locked pictures of one window.
pub struct Vault {
    ui: Widgets,
    page: Cell<Page>,
    flow: RefCell<Flow>,
    /// The two ways to stop the work of the page *working*. `None`: no work runs.
    work: RefCell<Option<Stop>>,
    /// The work goes on when the screen locks: it moves pictures out of the library, or ends an unfinished work.
    goes_on: Cell<bool>,
    /// A suspend stopped the last work that goes on: the user must hear it.
    stopped: Cell<bool>,
    /// The dialog shows. Each of its pages counts as one with a secret.
    asks: RefCell<Option<Guard>>,
    /// The view shows.
    shows: RefCell<Option<Guard>>,
    /// The open library. The grid model of the locked view does not have it.
    library: RefCell<Option<Rc<Library>>>,
    view: RefCell<Option<Arc<Locked>>>,
    /// The view closed, and its last work did not end yet.
    closing: Cell<bool>,
    clean: Clean,
    /// The number of the last save of a key.
    saves: Cell<u32>,
}

/// The clean of the backups of the open library.
#[derive(Default)]
struct Clean {
    /// True ends the clean of this library.
    stop: RefCell<Arc<AtomicBool>>,
    runs: Cell<bool>,
    /// A lock ended during the clean: one more clean follows.
    again: Cell<bool>,
}

thread_local! {
    static WINDOWS: RefCell<Vec<Weak<App>>> = RefCell::default();
}

/// The windows of the program. A window whose view still ends is one of them.
fn windows() -> Vec<Rc<App>> {
    WINDOWS.with_borrow_mut(|w| {
        w.retain(|a| a.strong_count() > 0);
        w.iter().filter_map(Weak::upgrade).collect()
    })
}

impl Vault {
    /// `b` is the builder of `window.blp`.
    pub fn new(b: gtk::Builder, window: &adw::ApplicationWindow) -> Self {
        let vb = gtk::Builder::from_resource(&format!("{RESOURCES}/vault.ui"));
        let warning: gtk::Label = object(&b, "locked_warning");
        let menu_button: gtk::MenuButton = object(&b, "main_menu_button");
        let dialog: adw::Window = object(&vb, "dialog");
        dialog.set_transient_for(Some(window));
        let limits: gtk::ListBox = object(&vb, "limits");
        for (heading, facts) in text::LIMITS {
            limits.append(&limit_row(heading, true));
            for fact in facts {
                limits.append(&limit_row(fact, false));
            }
        }
        // A hyphen at the end of a line would look like a part of the key or of a path.
        let plain = gtk::pango::AttrList::new();
        plain.insert(gtk::pango::AttrInt::new_insert_hyphens(false));
        for id in ["recovery_key", "report_text", "both_text"] {
            object::<gtk::Label>(&vb, id).set_attributes(Some(&plain));
        }
        Self {
            ui: Widgets {
                dialog,
                stack: object(&vb, "stack"),
                password_text: object(&vb, "password_text"),
                password: object(&vb, "password"),
                password_error: object(&vb, "password_error"),
                password_next: object(&vb, "password_next"),
                new_lock: object(&vb, "new_lock"),
                new_text: object(&vb, "new_text"),
                new_password: object(&vb, "new_password"),
                new_again: object(&vb, "new_again"),
                new_error: object(&vb, "new_error"),
                new_next: object(&vb, "new_next"),
                limits,
                recovery_on: object(&vb, "recovery_on"),
                recovery_key: object(&vb, "recovery_key"),
                recovery_save: object(&vb, "recovery_save"),
                recovery_icon: object(&vb, "recovery_icon"),
                recovery_saved: object(&vb, "recovery_saved"),
                recovery_wrote: object(&vb, "recovery_wrote"),
                recovery_off: object(&vb, "recovery_off"),
                recovery_next: object(&vb, "recovery_next"),
                working_text: object(&vb, "working_text"),
                working_bar: object(&vb, "working_bar"),
                working_cancel: object(&vb, "working_cancel"),
                report_text: object(&vb, "report_text"),
                report_next: object(&vb, "report_next"),
                confirm_text: object(&vb, "confirm_text"),
                confirm_cancel: object(&vb, "confirm_cancel"),
                confirm_next: object(&vb, "confirm_next"),
                both_text: object(&vb, "both_text"),
                both_later: object(&vb, "both_later"),
                header: object(&b, "header"),
                main_bar: object(&b, "main_bar"),
                locked_top: object(&vb, "locked_top"),
                warning,
                main_menu: menu_button.menu_model().expect("window.blp has the menu"),
                menu_button,
                locked_menu: object(&vb, "locked_menu"),
                grid_menu: object(&vb, "locked_grid_menu"),
            },
            page: Cell::new(Page::Password),
            flow: RefCell::default(),
            work: RefCell::default(),
            goes_on: Cell::new(false),
            stopped: Cell::new(false),
            asks: RefCell::default(),
            shows: RefCell::default(),
            library: RefCell::default(),
            view: RefCell::default(),
            closing: Cell::new(false),
            clean: Clean::default(),
            saves: Cell::new(0),
        }
    }

    pub fn dialog_open(&self) -> bool {
        self.ui.dialog.is_visible()
    }

    /// The locked view shows, or its last work did not end. The window then has no command of the library.
    pub fn in_view(&self) -> bool {
        self.closing.get() || self.view.borrow().is_some()
    }

    /// The memory for a copy of a shown picture. The close of the locked view erases the copies of its pictures.
    pub fn bytes(&self, px: Vec<u8>) -> glib::Bytes {
        match &*self.view.borrow() {
            Some(l) => crate::locked::bytes(&l.pixels, px),
            None => glib::Bytes::from_owned(px),
        }
    }

    /// The menu on a picture while the locked view shows, in place of the one of the library.
    pub fn grid_menu(&self) -> Option<gio::MenuModel> {
        self.in_view().then(|| self.ui.grid_menu.clone())
    }

    /// The view that shows has no known password: a recovery key opened it.
    fn by_key(&self) -> bool {
        self.view
            .borrow()
            .as_ref()
            .is_some_and(|l| !l.view.has_password())
    }

    pub fn closing(&self) -> bool {
        self.closing.get()
    }

    /// No import can start: the window shows or moves locked pictures.
    pub fn busy(&self) -> bool {
        self.in_view() || self.work.borrow().is_some()
    }

    /// The message when no import can start now.
    pub fn import_refused(&self) -> Option<ErrorMessage> {
        self.busy().then(text::import_refused)
    }

    fn files(&self) -> Option<Files> {
        self.library.borrow().as_ref().map(|l| l.files())
    }
}

/// A row of the limits page: a heading, or a fact with a dot. The arrow keys go from row to row, and a screen reader reads
/// the row that has the focus.
fn limit_row(text: &str, heading: bool) -> gtk::ListBoxRow {
    let line = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    let label = gtk::Label::builder().label(text).wrap(true);
    let label = label.max_width_chars(60).xalign(0.0).hexpand(true).build();
    if heading {
        label.add_css_class("heading");
    } else {
        let dot = gtk::Label::builder()
            .label("•")
            .valign(gtk::Align::Start)
            .accessible_role(gtk::AccessibleRole::Presentation);
        line.append(&dot.build());
    }
    line.append(&label);
    let row = gtk::ListBoxRow::builder().child(&line).activatable(false);
    let row = row.build();
    if heading {
        row.add_css_class("limits-heading");
    }
    row.update_property(&[gtk::accessible::Property::Label(text)]);
    row
}

/// Adds the window actions and connects the dialog.
pub fn bind(app: &Rc<App>) {
    WINDOWS.with_borrow_mut(|w| w.push(Rc::downgrade(app)));
    type Do = fn(&Rc<App>);
    let window: [(&str, Do); 5] = [
        (text::LOCK, ask_to_lock),
        (text::OPEN, ask_to_open),
        (text::CLOSE, close_view),
        (text::UNLOCK, ask_to_unlock),
        (text::PASSWORD, ask_for_password),
    ];
    let action = |name: &str, f: Do| {
        let a = Rc::downgrade(app);
        let action = gio::SimpleAction::new(name, None);
        action.connect_activate(move |_, _| {
            if let Some(app) = a.upgrade() {
                f(&app);
            }
        });
        action
    };
    if ON {
        desktop::start();
        for (name, f) in window {
            app.ui.window.add_action(&action(name, f));
        }
    }
    let group = gio::SimpleActionGroup::new();
    let dialog: [(&str, Do); 5] = [
        (text::NEXT, next),
        (text::NEW, |app| show_page(app, Page::New)),
        (text::CANCEL, cancel),
        (text::BACK, back),
        (text::SAVE, save_key),
    ];
    for (name, f) in dialog {
        group.add_action(&action(name, f));
    }
    let ui = &app.vault.ui;
    for c in [&ui.recovery_on, &ui.recovery_off, &ui.recovery_wrote] {
        let a = Rc::downgrade(app);
        c.connect_toggled(move |_| {
            if let Some(app) = a.upgrade() {
                update_recovery(&app);
            }
        });
    }
    ui.dialog.insert_action_group(text::GROUP, Some(&group));
    let a = Rc::downgrade(app);
    ui.dialog.connect_close_request(move |_| {
        if let Some(app) = a.upgrade() {
            cancel(&app);
        }
        glib::Propagation::Stop
    });
    let a = Rc::downgrade(app);
    ui.dialog.connect_visible_notify(move |_| {
        if let Some(app) = a.upgrade() {
            set_actions(&app);
        }
    });
}

/// Which window actions work. `shown`: the grid or the viewer shows, with no dialog over it.
pub fn update_actions(app: &App, shown: bool) {
    let in_view = app.vault.in_view();
    let moves = app
        .open
        .borrow()
        .as_ref()
        .is_some_and(GridModel::trash_runs)
        || app.trash.busy();
    let open = matches!(app.library.borrow().page(), lib::Page::Open(_));
    let dialog = app.vault.dialog_open() || app.import_ui.is_open() || preferences::is_open(app);
    // `set_actions` has the other ones.
    let library = [vm::PREFERENCES, vm::ABOUT, lib::CHOOSE_LIBRARY];
    // A slideshow can change the picture right before the command.
    let still = shown && !app.full.moves();
    let own = [
        (text::LOCK, still && !in_view && !moves),
        (text::OPEN, open && !dialog && !in_view && !moves),
        (text::CLOSE, app.vault.view.borrow().is_some()),
        (text::UNLOCK, still && in_view),
        (text::PASSWORD, !dialog && app.vault.view.borrow().is_some()),
    ];
    for (name, on) in library.map(|n| (n, !in_view)).into_iter().chain(own) {
        let action = app.ui.window.lookup_action(name);
        if let Some(a) = action.and_downcast::<gio::SimpleAction>() {
            a.set_enabled(on);
        }
    }
}

/// The text of `entry`. The own buffer of the entry never goes to the swap. GTK gives a normal copy, and GLib frees it
/// with no overwrite. Only the copies after it are overwritten.
fn read(entry: &gtk::PasswordEntry) -> SecretString {
    store::secret(entry.text().into_bytes())
}

/// [`read`], and then the entry is empty.
fn typed(entry: &gtk::PasswordEntry) -> SecretString {
    let t = read(entry);
    entry.set_text("");
    t
}

fn show_error(label: &gtk::Label, text: Option<&str>) {
    label.set_text(text.unwrap_or_default());
    label.set_visible(text.is_some());
}

/// Shows dots in place of each password: a password that shows is also on the accessibility bus.
fn mask(ui: &Widgets) {
    for e in [&ui.password, &ui.new_password, &ui.new_again] {
        if let Some(t) = e.delegate().and_downcast::<gtk::Text>() {
            t.set_visibility(false);
        }
    }
}

/// Shows `page` with the focus on its first field, or on the button that changes nothing.
fn show_page(app: &Rc<App>, page: Page) {
    if app.has_left() {
        return;
    }
    let v = &app.vault;
    let ui = &v.ui;
    if v.asks.borrow().is_none() {
        v.asks.replace(Some(Guard::new(false)));
    }
    v.page.set(page);
    if page != Page::Working {
        // The work ended, and this page tells its result.
        v.stopped.set(false);
    }
    mask(ui);
    let (lock, unlock, password) = {
        let f = v.flow.borrow();
        (f.lock.as_ref().map(Vec::len), f.unlock.len(), f.password)
    };
    if page == Page::Password {
        ui.password_text.set_text(&text::password_text(lock));
        let label = if lock.is_some() { "Lock" } else { "Open" };
        ui.password_next.set_label(label);
        ui.new_lock.set_visible(lock.is_some());
    }
    if page == Page::New {
        ui.new_text
            .set_text(&text::new_text(password.then(|| v.by_key())));
        let label = if password { "Set the Password" } else { "Next" };
        ui.new_next.set_label(label);
    }
    if page == Page::Confirm {
        ui.confirm_text.set_text(&text::confirm_text(unlock));
    }
    ui.stack.set_visible_child_name(page.child());
    ui.dialog.set_title(Some(match page {
        Page::KeepBoth => "Unfinished Work",
        Page::Confirm => "Unlock for Good",
        _ if password => "New Password",
        Page::New | Page::Limits | Page::Recovery => "New Lock",
        _ if lock.is_some() => "Lock Pictures",
        _ if unlock > 0 => "Unlock for Good",
        _ => "Locked Pictures",
    }));
    let first_limit = ui.limits.first_child();
    let (focus, default): (&gtk::Widget, Option<&gtk::Button>) = match page {
        Page::Password => (ui.password.upcast_ref(), Some(&ui.password_next)),
        Page::New => (ui.new_password.upcast_ref(), Some(&ui.new_next)),
        // The key Enter must not skip the text.
        Page::Limits => (first_limit.as_ref().unwrap_or(ui.limits.upcast_ref()), None),
        Page::Recovery => (ui.recovery_on.upcast_ref(), Some(&ui.recovery_next)),
        Page::Working => (ui.working_cancel.upcast_ref(), None),
        Page::Report => (ui.report_next.upcast_ref(), Some(&ui.report_next)),
        Page::Confirm => (ui.confirm_cancel.upcast_ref(), Some(&ui.confirm_next)),
        Page::KeepBoth => (ui.both_later.upcast_ref(), None),
    };
    ui.dialog.set_default_widget(default);
    ui.dialog.present();
    focus.grab_focus();
}

fn report(app: &Rc<App>, text: &str) {
    app.vault.ui.report_text.set_text(text);
    show_page(app, Page::Report);
}

/// VLT-003: the user closes the report `text`. The messages about changed files in it go out of the database. Without
/// this, the next start shows them again: a report on a locked screen has no reader.
async fn told(f: Files, text: String) {
    let work = move || {
        let mut all = moves::staying(&f.db)?;
        all.retain(|s| text::shows(&text, &s.note));
        moves::told(&f.db, all)
    };
    if let Ok(Err(e)) = gio::spawn_blocking(work).await {
        let what = format!("the messages about changed files stay: {:?}", e.kind);
        log(Level::Warn, "vault", &what);
    }
}

/// Hides the dialog with its file dialog, and forgets each password and key in it.
fn hide(app: &App) {
    let v = &app.vault;
    let ui = &v.ui;
    ui.dialog.set_visible(false);
    if let Some(c) = v.flow.take().chooser {
        c.cancel();
    }
    for e in [&ui.password, &ui.new_password, &ui.new_again] {
        e.set_text("");
    }
    for l in [&ui.password_error, &ui.new_error, &ui.recovery_saved] {
        show_error(l, None);
    }
    mask(ui);
    ui.password.remove_css_class("error");
    ui.recovery_on.set_active(true);
    ui.recovery_wrote.set_active(false);
    ui.recovery_key.set_text("");
    ui.report_text.set_text("");
    v.asks.take();
}

/// VLT-022: the screen locks or the computer suspends. The view and each page with a secret close. A lock of pictures goes
/// on while the screen is locked, and it stops before a suspend.
pub fn signal(s: Signal) {
    for app in windows() {
        // The close of the window did the same.
        if app.has_left() {
            continue;
        }
        close_view(&app);
        let v = &app.vault;
        let work = v.work.borrow().clone();
        if let Some(stop) = work {
            let goes_on = v.goes_on.get();
            if !goes_on || s == Signal::Suspend {
                stop.after_entry.store(true, Ordering::Relaxed);
                stop.now.store(true, Ordering::Relaxed);
                v.ui.working_cancel.set_sensitive(false);
            }
            if !goes_on {
                clear_new(&v.ui);
            } else if s == Signal::Suspend {
                // A screen lock after it does not start the work again.
                v.stopped.set(true);
            }
        } else if v.dialog_open() && !matches!(v.page.get(), Page::Report | Page::KeepBoth) {
            give_up(&app);
        }
    }
}

/// Shows or hides the warning of the locked view in each window.
pub fn signals_changed() {
    for app in windows() {
        let fails = desktop::fails().filter(|_| app.vault.view.borrow().is_some());
        show_error(&app.vault.ui.warning, fails);
    }
}

/// The owner saved the recovery key, or wrote it down.
fn has_key(app: &App) -> bool {
    app.vault.flow.borrow().saved || app.vault.ui.recovery_wrote.is_active()
}

/// Ends a try with no lock. A recovery key that the owner has from it opens nothing, and the owner must know it.
fn give_up(app: &Rc<App>) {
    let has_key = has_key(app);
    hide(app);
    if has_key {
        report(app, text::KEY_UNUSED);
    } else if app.vault.stopped.take() {
        report(app, text::STOPPED);
    }
}

/// The cancel button, the key Escape and the close button of the dialog. While a work runs, it only stops the work: a lock
/// ends after the current entry of the grid.
fn cancel(app: &Rc<App>) {
    let v = &app.vault;
    let Some(stop) = v.work.borrow().clone() else {
        if let (Page::Report, true, Some(f)) = (v.page.get(), v.dialog_open(), v.files()) {
            // The open of another library closes the dialog, so the report is of this one.
            glib::spawn_future_local(told(f, v.ui.report_text.text().into()));
        }
        give_up(app);
        return;
    };
    stop.after_entry.store(true, Ordering::Relaxed);
    if v.page.get() == Page::Working {
        v.ui.working_cancel.set_sensitive(false);
    }
}

/// VLT-010: the page before, with the password and the key of this try. A key that the owner saved stays the right one.
fn back(app: &Rc<App>) {
    let v = &app.vault;
    let first = v.flow.borrow().first;
    match v.page.get() {
        Page::Recovery if first => show_page(app, Page::Limits),
        Page::Recovery | Page::Limits => show_page(app, Page::New),
        _ => cancel(app),
    }
}

/// VLT-014: the lock starts only when the owner has the key or goes on without one.
fn update_recovery(app: &App) {
    let ui = &app.vault.ui;
    let (saved, saving) = {
        let f = app.vault.flow.borrow();
        (f.saved, f.saving.is_some())
    };
    let ready = saved || ui.recovery_wrote.is_active() || ui.recovery_off.is_active();
    ui.recovery_next.set_sensitive(ready && !saving);
    ui.recovery_save.set_sensitive(!saving);
    let icon = if saved {
        ui.recovery_save.remove_css_class("suggested-action");
        "object-select-symbolic"
    } else {
        ui.recovery_save.add_css_class("suggested-action");
        "dialog-error-symbolic"
    };
    ui.recovery_icon.set_icon_name(Some(icon));
    let shown = !ui.recovery_saved.text().is_empty();
    ui.recovery_icon.set_visible(shown);
}

fn ask_to_lock(app: &Rc<App>) {
    let model = current(app);
    let ids = model.map(|m| m.ids(&selected(app))).unwrap_or_default();
    if refused(app) {
        return;
    }
    if ids.is_empty() {
        report(app, text::NOTHING_SELECTED);
        return;
    }
    app.vault.flow.borrow_mut().lock = Some(ids);
    show_page(app, Page::Password);
}

fn ask_to_open(app: &Rc<App>) {
    if !refused(app) {
        show_page(app, Page::Password);
    }
}

fn ask_to_unlock(app: &Rc<App>) {
    let model = current(app);
    let ids = model.map(|m| m.ids(&selected(app))).unwrap_or_default();
    if ids.is_empty() {
        report(app, text::NOTHING_SELECTED);
        return;
    }
    app.vault.flow.borrow_mut().unlock = ids;
    show_page(app, Page::Confirm);
}

fn ask_for_password(app: &Rc<App>) {
    app.vault.flow.borrow_mut().password = true;
    show_page(app, Page::New);
}

/// An import has the locks of the library, and its end changes the grid.
fn refused(app: &Rc<App>) -> bool {
    let busy = app.importer.borrow().busy();
    if busy {
        report(app, text::NOT_NOW);
    }
    busy
}

/// The main button of the page.
fn next(app: &Rc<App>) {
    let v = &app.vault;
    if v.work.borrow().is_some() {
        return;
    }
    // An import can start while the dialog shows.
    if refused(app) {
        return;
    }
    let app = app.clone();
    match v.page.get() {
        Page::Password => {
            let typed = typed(&v.ui.password);
            show_error(&v.ui.password_error, None);
            v.ui.password.remove_css_class("error");
            let lock = v.flow.borrow().lock.clone();
            glib::spawn_future_local(async move {
                match lock {
                    Some(ids) => lock_with(&app, typed, ids).await,
                    None => open_view(&app, typed).await,
                }
            });
        }
        Page::New if v.flow.borrow().password => {
            glib::spawn_future_local(async move { set_password(&app).await });
        }
        Page::New => {
            glib::spawn_future_local(async move { check_new(&app).await });
        }
        Page::Limits => show_page(&app, Page::Recovery),
        Page::Recovery if !v.ui.recovery_next.is_sensitive() => {}
        Page::Recovery => {
            glib::spawn_future_local(async move { make_lock(&app).await });
        }
        Page::Confirm => {
            glib::spawn_future_local(async move { unlock(&app).await });
        }
        Page::KeepBoth => {
            glib::spawn_future_local(async move {
                let work = |f: Files, _: Stop| moves::keep_both(&f.db, &f.thumbs);
                match run(&app, true, "vernicia ends the unfinished work…", work).await {
                    Some(Ok(notes)) if notes.is_empty() => hide(&app),
                    Some(Ok(notes)) => report(&app, &text::notes_text(&notes)),
                    Some(Err(e)) => report(&app, &e.text),
                    None => {}
                }
                reload(&app).await;
                // The recovery in it can end a lock.
                clean(&app);
            });
        }
        Page::Working | Page::Report => {}
    }
}

/// Runs `f` on a worker thread while the page *working* shows. `goes_on`: see [`Vault`]. `None`: the window closed, or no
/// library is open, or `f` stopped by an error in the code. The dialog then shows it.
async fn run<T: Send + 'static>(
    app: &Rc<App>,
    goes_on: bool,
    what: &str,
    f: impl FnOnce(Files, Stop) -> T + Send + 'static,
) -> Option<T> {
    run_until(app, goes_on, what, async {}, f).await
}

/// [`run`] that also waits for `and`.
async fn run_until<T: Send + 'static>(
    app: &Rc<App>,
    goes_on: bool,
    what: &str,
    and: impl Future<Output = ()>,
    f: impl FnOnce(Files, Stop) -> T + Send + 'static,
) -> Option<T> {
    let v = &app.vault;
    let Some(files) = v.files() else {
        report(app, text::NO_LIBRARY);
        return None;
    };
    // A lock deletes files of the library: no neighbour picture reads one.
    let neighbours = app.open.borrow().clone().filter(|_| goes_on);
    if let Some(m) = &neighbours {
        m.hold_neighbours(true);
        crate::prepare(&app.ui.viewer_picture, &app.ui.motion, m);
    }
    let _guard = Guard::new(true);
    let stop = Stop::default();
    v.goes_on.set(goes_on);
    v.stopped.set(false);
    v.work.replace(Some(stop.clone()));
    v.ui.working_text.set_text(what);
    v.ui.working_cancel.set_sensitive(true);
    show_page(app, Page::Working);
    let a = Rc::downgrade(app);
    glib::timeout_add_local(Duration::from_millis(100), move || match a.upgrade() {
        Some(app) if app.vault.work.borrow().is_some() => {
            app.vault.ui.working_bar.pulse();
            glib::ControlFlow::Continue
        }
        _ => glib::ControlFlow::Break,
    });
    let r = {
        // The program does not end during a step of a lock.
        let _work = close::Work::new();
        let r = gio::spawn_blocking(move || f(files, stop)).await;
        and.await;
        r
    };
    v.work.take();
    if let Some(m) = neighbours {
        m.hold_neighbours(false);
    }
    if app.has_left() {
        return None;
    }
    if r.is_err() {
        report(app, text::INTERNAL);
    }
    r.ok()
}

/// Goes back to the password page with the reason. A cancel closes the dialog.
fn again(app: &Rc<App>, page: Page, e: &Error) {
    if e.kind == Kind::Cancelled {
        give_up(app);
        return;
    }
    let ui = &app.vault.ui;
    show_page(app, page);
    let label = if page == Page::New {
        &ui.new_error
    } else {
        ui.password.add_css_class("error");
        &ui.password_error
    };
    show_error(label, Some(&e.text));
}

/// The lock that `password` opens. Without a store, each password is wrong.
fn try_password(
    f: &Files,
    password: &SecretString,
    stop: &Stop,
) -> Result<store::slots::Opened, Error> {
    let wrong = || Error::new(Kind::NotOurs, text::WRONG);
    let vault = store::Vault::open(store::folder(&f.db)?.as_fd())?.ok_or_else(wrong)?;
    let tries = vault.try_password(password, &stop.after_entry)?;
    tries.opened.ok_or_else(wrong)
}

fn entries(f: &Files) -> Option<Vec<Entry>> {
    if fails("order") {
        return None;
    }
    let r = f.db.reader().and_then(|r| vernicia_core::grid::entries(&r));
    r.map_err(|e| log(Level::Error, "grid", &format!("the grid order: {e}")))
        .ok()
}

/// VLT-001: locks `ids` with the lock of `password`.
async fn lock_with(app: &Rc<App>, password: SecretString, ids: Vec<i64>) {
    let chosen = ids.clone();
    let work = move |f: Files, stop: Stop| {
        hold("check");
        let opened = try_password(&f, &password, &stop)?;
        hold("work");
        let moved = moves::lock(&f.db, &f.thumbs, &f.media(&stop.now), &opened, &ids, &stop);
        let mut t = text::moved_text(true, &moved);
        if opened.second {
            t = format!("{t}\n\n{}", text::SECOND);
        }
        Ok::<_, Error>((t, entries(&f)))
    };
    let library = library_of(app);
    let what = "vernicia checks the password and locks the pictures…";
    match run(app, true, what, work).await {
        Some(Ok((t, entries))) => locked(app, &library, &t, entries, &chosen),
        Some(Err(e)) if is_open(app, &library) => again(app, Page::Password, &e),
        _ => {}
    }
}

/// The password that the user typed two times. `None`: the two entries differ, and the page tells it.
fn new_password(app: &App) -> Option<SecretString> {
    let ui = &app.vault.ui;
    show_error(&ui.new_error, None);
    // The entries keep the password for the way back, until the lock or the end of the dialog.
    let (one, two) = (read(&ui.new_password), read(&ui.new_again));
    if one.expose_secret() != two.expose_secret() {
        clear_new(ui);
        show_error(&ui.new_error, Some(text::DIFFERENT));
        ui.new_password.grab_focus();
        return None;
    }
    Some(one)
}

/// VLT-010: the new password is not empty, is typed two times the same, and opens no lock.
async fn check_new(app: &Rc<App>) {
    let Some(one) = new_password(app) else {
        return;
    };
    let work = move |f: Files, stop: Stop| {
        hold("work");
        let vault = store::Vault::open(store::folder(&f.db)?.as_fd())?;
        let free = FreePassword::check(vault.as_ref(), one, &stop.after_entry)?;
        Ok::<_, Error>((free, Key::generate(), vault.is_none()))
    };
    let work = move |f: Files, stop: Stop| (work(f, stop.clone()), stop);
    let library = library_of(app);
    let r = run(app, false, "vernicia checks the new password…", work).await;
    match r.filter(|_| is_open(app, &library)) {
        // The cancel or a signal of the desktop came right before the end.
        Some((_, stop)) if stop.after_entry.load(Ordering::Relaxed) => give_up(app),
        Some((r, _)) => checked(app, r),
        None => {}
    }
}

fn checked(app: &Rc<App>, r: Result<(FreePassword, Key, bool), Error>) {
    let ui = &app.vault.ui;
    match r {
        Ok((free, key, first)) => {
            {
                let mut f = app.vault.flow.borrow_mut();
                f.free = Some(free);
                f.first = first;
                // After a way back, the key stays: the owner can have it in a file.
                f.key.get_or_insert(key);
            }
            show_key(app);
            show_page(app, if first { Page::Limits } else { Page::Recovery });
        }
        Err(e) => {
            clear_new(ui);
            again(app, Page::New, &e);
        }
    }
}

/// VLT-014: gives the lock of the open view a new password.
async fn set_password(app: &Rc<App>) {
    let Some(locked) = app.vault.view.borrow().clone() else {
        hide(app);
        return;
    };
    let Some(new) = new_password(app) else {
        return;
    };
    clear_new(&app.vault.ui);
    let work = move |f: Files, stop: Stop| {
        hold("work");
        let view = &locked.view;
        view.set_password(&f.db, &f.thumbs, new, &stop.after_entry)
    };
    let library = library_of(app);
    let r = run(app, false, "vernicia sets the new password…", work).await;
    let view = app.vault.view.borrow().is_some();
    match r {
        // The view can be closed. The owner must know which password opens the lock now.
        Some(Ok((how, sync))) => {
            tell(app, &library, &text::password_set(how, sync.is_ok()));
        }
        Some(Err(e)) if view => again(app, Page::New, &e),
        Some(Err(e)) => push(app, text::not_changed(e.kind)),
        None => {}
    }
}

fn clear_new(ui: &Widgets) {
    ui.new_password.set_text("");
    ui.new_again.set_text("");
}

/// VLT-014: puts the key on its page.
fn show_key(app: &App) {
    let key = app.vault.flow.borrow().key.as_ref().map(Key::recovery);
    let key = key.as_ref().map_or("", |k| k.expose_secret());
    let label = &app.vault.ui.recovery_key;
    label.set_text(key);
    // A new text of a label also becomes its accessible name.
    label.update_property(&[gtk::accessible::Property::Label("Recovery key")]);
    update_recovery(app);
}

/// The file dialog for the recovery key.
fn save_key(app: &Rc<App>) {
    let (Some(files), None) = (app.vault.files(), app.vault.flow.borrow().saving) else {
        return;
    };
    let dialog = gtk::FileDialog::builder()
        .title("Save the Recovery Key")
        .initial_name("vernicia-recovery-key.txt")
        .modal(true)
        .build();
    let a = app.clone();
    let parent = app.vault.ui.dialog.clone();
    let n = app.vault.saves.get().wrapping_add(1);
    app.vault.saves.set(n);
    let chooser = gio::Cancellable::new();
    {
        let mut f = app.vault.flow.borrow_mut();
        f.saving = Some(n);
        f.chooser = Some(chooser.clone());
    }
    update_recovery(app);
    glib::spawn_future_local(async move {
        let v = &a.vault;
        // The close of the dialog takes the key: its flow is over, also when another one started.
        let open = || v.dialog_open() && v.flow.borrow().saving == Some(n);
        let path = if desktop::portal_takes_calls().await {
            if !open() {
                return;
            }
            let save = gio::CancellableFuture::new(dialog.save_future(Some(&parent)), chooser);
            match save.await {
                Ok(Ok(f)) => Ok(f.path()),
                Ok(Err(e))
                    if !e.matches(gtk::DialogError::Dismissed)
                        && !e.matches(gtk::DialogError::Cancelled) =>
                {
                    Err(text::NO_FILE_DIALOG.to_owned())
                }
                _ => Ok(None),
            }
        } else {
            Err(text::NO_FILE_DIALOG.to_owned())
        };
        let key = v.flow.borrow().key.as_ref().map(Key::recovery);
        let saved = match (path, key.filter(|_| open())) {
            (Err(_), None) | (Ok(None), _) => None,
            (Err(e), Some(_)) => Some(Err(e)),
            (Ok(Some(_)), None) => Some(Err(text::KEY_NOT_SAVED.to_owned())),
            (Ok(Some(path)), Some(key)) => {
                let db = files.db.clone();
                let save = move || {
                    hold("save");
                    text::save_key(&path, db.library(), &key)
                };
                let r = gio::spawn_blocking(save).await;
                Some(r.unwrap_or_else(|_| Err(text::INTERNAL.into())))
            }
        };
        drop(files);
        if open() {
            let mut f = v.flow.borrow_mut();
            f.saving = None;
            // After an error, an older file with this key is still good.
            f.saved |= matches!(saved, Some(Ok(())));
            drop(f);
            if let Some(r) = saved {
                let t = r.err().unwrap_or_else(|| text::KEY_SAVED.into());
                show_error(&v.ui.recovery_saved, Some(&t));
            }
            update_recovery(&a);
        } else if let Some(r) = saved {
            push(&a, r.err().unwrap_or_else(|| text::KEY_UNUSED.into()));
        }
    });
}

/// VLT-010: makes the new lock, and locks the pictures with it.
async fn make_lock(app: &Rc<App>) {
    app.vault.ui.recovery_key.set_text("");
    clear_new(&app.vault.ui);
    let (free, key, ids) = {
        let mut f = app.vault.flow.borrow_mut();
        (f.free.take(), f.key.take(), f.lock.clone())
    };
    let (Some(free), Some(key), Some(ids)) = (free, key, ids) else {
        hide(app);
        return;
    };
    let (has_key, chosen) = (has_key(app), ids.clone());
    let library = library_of(app);
    let work = move |f: Files, stop: Stop| {
        hold("work");
        let folder = store::folder(&f.db)?;
        let prepare = || prepare_library(&f.db, &f.thumbs, &stop.after_entry);
        let added = new_lock(folder.as_fd(), &key, free, &prepare, &stop.after_entry)?;
        drop(key);
        let moved = moves::lock(
            &f.db,
            &f.thumbs,
            &f.media(&stop.now),
            &added.opened,
            &ids,
            &stop,
        );
        let mut t = format!("{}\n\n{}", text::NEW_LOCK, text::moved_text(true, &moved));
        if added.sync.is_err() {
            t = format!("{t}\n\n{}", text::NOT_FLUSHED);
        }
        Ok::<_, Error>((t, entries(&f)))
    };
    let what = "vernicia makes the lock and moves the pictures into it…";
    let r = run(app, true, what, work).await;
    // A cancel of the next report is not about the key.
    if is_open(app, &library) {
        app.vault.flow.take();
        app.vault.ui.recovery_wrote.set_active(false);
    }
    match r {
        Some(Ok((t, entries))) => locked(app, &library, &t, entries, &chosen),
        Some(Err(e)) if e.kind != Kind::Cancelled => {
            tell(
                app,
                &library,
                &format!("{}\n\n{}", text::NO_NEW_LOCK, e.text),
            );
        }
        Some(Err(_)) if has_key => tell(app, &library, text::KEY_UNUSED),
        Some(Err(_)) if is_open(app, &library) => give_up(app),
        _ => {}
    }
}

/// A UI test holds a work at `point`: the work waits while the file `point` is in the folder of the variable
/// `VERNICIA_TEST_HOLD`. The file `<point>.reached` tells the test that the work waits.
#[cfg_attr(not(feature = "uitest"), expect(unused_variables))]
pub(crate) fn hold(point: &str) {
    #[cfg(feature = "uitest")]
    if let Some(dir) = std::env::var_os("VERNICIA_TEST_HOLD") {
        let file = std::path::Path::new(&dir).join(point);
        if file.exists() {
            std::fs::write(file.with_extension("reached"), "").expect("the folder of the test");
        }
        while file.exists() {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

/// A UI test lets the read at `point` fail: the file `<point>.fails` is in the folder of [`hold`].
#[cfg_attr(not(feature = "uitest"), expect(unused_variables))]
pub(crate) fn fails(point: &str) -> bool {
    #[cfg(feature = "uitest")]
    if let Some(dir) = std::env::var_os("VERNICIA_TEST_HOLD") {
        let file = std::path::Path::new(&dir).join(point);
        return file.with_extension("fails").exists();
    }
    false
}

/// The open library, to compare it after a work: another library has other items with the same ids.
fn library_of(app: &App) -> Weak<Library> {
    let l = app.vault.library.borrow();
    l.as_ref().map(Rc::downgrade).unwrap_or_default()
}

fn is_open(app: &App, library: &Weak<Library>) -> bool {
    library_of(app).ptr_eq(library)
}

/// The report of a work in `library`. The dialog does not show it when another library is open.
fn tell(app: &Rc<App>, library: &Weak<Library>, t: &str) {
    if is_open(app, library) {
        report(app, t);
    } else {
        push(app, t.to_owned());
    }
}

/// Shows `what` in the message bar of the window.
fn push(app: &Rc<App>, what: String) {
    let action = String::new();
    let e = ErrorMessage { what, action };
    app.main.borrow_mut().push_error(e);
    show(app);
}

/// A lock of `ids` ended: the grid shows the rest, and the backups get their clean. With no new order, no picture of `ids`
/// stays, also one that is not in the lock.
fn locked(
    app: &Rc<App>,
    library: &Weak<Library>,
    t: &str,
    entries: Option<Vec<Entry>>,
    ids: &[i64],
) {
    if !is_open(app, library) {
        tell(app, library, t);
        return;
    }
    let model = app.open.borrow().clone();
    match (model, entries) {
        (Some(m), Some(e)) => m.reload(e),
        (Some(m), None) => m.leave_out(ids),
        (None, _) => {}
    }
    show(app);
    // The grid has the focus again when the dialog goes: the locked picture had it.
    crate::shown_pane(app).view.grab_focus();
    report(app, t);
    clean(app);
}

/// Loads the grid order of the library again.
async fn reload(app: &Rc<App>) {
    let Some(f) = app.vault.files() else { return };
    let library = library_of(app);
    let entries = gio::spawn_blocking(move || entries(&f)).await;
    if !is_open(app, &library) {
        return;
    }
    let model = app.open.borrow().clone().filter(|_| !app.vault.in_view());
    let Some(m) = model else { return };
    match entries {
        Ok(Some(e)) => m.reload(e),
        // The recovery can end a lock, and nothing tells its pictures.
        _ => {
            m.clear();
            push(app, text::NO_ORDER.to_owned());
        }
    }
    show(app);
}

/// An open view with its grid order.
struct Opened {
    locked: Locked,
    entries: Vec<Entry>,
    found: Found,
    second: bool,
    slot_gone: bool,
}

/// VLT-011, VLT-014: opens the view of the lock that `typed` opens. A recovery key needs no slot file.
fn open_locked(f: &Files, typed: &SecretString, stop: &Stop) -> Result<Opened, Error> {
    let none = || Error::new(Kind::NotOurs, text::NO_PICTURE);
    let from_key = Key::from_recovery(typed.expose_secret());
    let recovery = from_key.is_some();
    let (key, slot, second) = match from_key {
        Some(k) => (k, None, false),
        None => {
            let o = try_password(f, typed, stop)?;
            (o.key, Some(o.slot), o.second)
        }
    };
    // One flag for the open and for the view after it.
    let (view, found) = match View::open(&f.db, key, stop.after_entry.clone()) {
        Err(e) if recovery && e.kind == Kind::Missing => return Err(none()),
        r => r?,
    };
    if recovery && found.items == 0 && found.bad == 0 {
        // The drop of the view sets `stop`, so the caller cannot see a cancel after it.
        store::check_cancel(&stop.after_entry)?;
        return Err(none());
    }
    if let Some(slot) = slot {
        view.by_password(slot);
    }
    let entries = view.entries()?;
    // The view can have the last key of the pictures: the owner must know it before the close.
    let slot_gone = view.slot_gone();
    let locked = helper_path()
        .and_then(|h| Locked::new(view, &h))
        .map_err(|e| Error::new(Kind::Io, format!("The decoder does not start: {e}.")))?;
    Ok(Opened {
        locked,
        entries,
        found,
        second,
        slot_gone,
    })
}

async fn open_view(app: &Rc<App>, typed: SecretString) {
    let work = move |f: Files, stop: Stop| {
        let r = open_locked(&f, &typed, &stop);
        (r, stop)
    };
    let what = "vernicia checks the password and opens the pictures…";
    let library = library_of(app);
    // The view shows only when the desktop can close it.
    let Some((r, stop)) = run_until(app, false, what, desktop::ready(), work).await else {
        return;
    };
    let open = is_open(app, &library);
    let stopped = stop.after_entry.load(Ordering::Relaxed);
    match r {
        // The cancel came right before the end. The drop of the view closes it.
        Ok(o) if !open || stopped => {
            let _guard = Guard::new(true);
            if open {
                hide(app);
            }
            let _ = gio::spawn_blocking(move || o.locked.close()).await;
        }
        Ok(o) => {
            app.vault.shows.replace(Some(Guard::new(true)));
            hide(app);
            let locked = Arc::new(o.locked);
            app.vault.view.replace(Some(locked.clone()));
            let model = GridModel::new(o.entries, Handle::new(&locked));
            let library = app.open.borrow().clone();
            app.undo
                .replace(library.map(|m| m.undo_state()).unwrap_or_default());
            model.set_private();
            // It would be over the button that closes the view.
            preferences::close(app);
            let ui = &app.vault.ui;
            ui.header.set_title_widget(Some(&ui.locked_top));
            ui.menu_button.set_menu_model(Some(&ui.locked_menu));
            app.ui.stack.set_visible_child_name(vm::PAGES[0]);
            set_model(app, &model);
            signals_changed();
            let found = text::found_text(&o.found, o.second, o.slot_gone);
            // With no picture, nothing shows that the key belongs to a lock.
            if app.vault.by_key() && o.found.items > 0 {
                ask_for_password(app);
                if let Some(t) = found {
                    let label = &app.vault.ui.new_text;
                    label.set_text(&format!("{t}\n\n{}", label.text()));
                }
            } else if let Some(t) = found {
                report(app, &t);
            }
        }
        // `stopped` says nothing here: the drop of a view sets it. `again` knows a cancel by its kind.
        Err(e) if open => again(app, Page::Password, &e),
        Err(_) => {}
    }
}

/// VLT-004: moves the selected pictures of the view into the library.
async fn unlock(app: &Rc<App>) {
    let ids = app.vault.flow.borrow().unlock.clone();
    let Some(locked) = app.vault.view.borrow().clone() else {
        hide(app);
        return;
    };
    let l = locked.clone();
    let work = move |f: Files, stop: Stop| {
        hold("work");
        let r = l.view.unlock(&f.db, &f.thumbs, &ids, &stop.after_entry);
        r.map(|m| (m, l.view.entries().ok()))
    };
    let r = run(
        app,
        false,
        "vernicia moves the pictures into the library…",
        work,
    )
    .await;
    let same = |v: &Option<Arc<Locked>>| v.as_ref().is_some_and(|v| Arc::ptr_eq(v, &locked));
    if !same(&app.vault.view.borrow()) {
        // The view closed during the work.
        if let Some(Ok((m, _))) = r {
            push(app, text::closed_text(&m));
        }
        return;
    }
    match r {
        Some(Ok((m, entries))) => {
            let t = text::moved_text(false, &m);
            let model = app.open.borrow().clone();
            if let (Some(m), Some(e)) = (model, entries) {
                m.reload(e);
            }
            show(app);
            report(app, &t);
        }
        Some(Err(e)) => report(app, &e.text),
        None => {}
    }
}

/// A model with no item takes the place of the model of the view, so that no widget keeps a picture.
struct Nothing;

impl Source for Nothing {
    fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}

    fn thumb(&self, _: &FileRef, _: u32, _: ThumbReply) -> Box<dyn FnOnce()> {
        Box::new(|| {})
    }
}

/// Takes each picture and text of the locked view out of the window, and stops its work. It does not wait.
fn clear(app: &Rc<App>) -> Option<(Arc<Locked>, Guard)> {
    let v = &app.vault;
    if v.view.borrow().is_none() {
        return None;
    }
    // Its end can show the picture that waited for it. The copy of that picture must come into the list of the view.
    app.ui.motion.end();
    let locked = v.view.take()?;
    let guard = Guard::new(true);
    v.shows.take();
    v.closing.set(true);
    locked.stop();
    if let Some(stop) = &*v.work.borrow() {
        stop.after_entry.store(true, Ordering::Relaxed);
    }
    hide(app);
    app.ui.pane.area.end_drags();
    set_model(app, &GridModel::new(Vec::new(), Rc::new(Nothing)));
    let picture = &app.ui.viewer_picture;
    picture.set_paintable(gtk::gdk::Paintable::NONE);
    picture.update_property(&[gtk::accessible::Property::Label("")]);
    app.shown.set(0);
    signals_changed();
    Some((locked, guard))
}

/// Waits for the end of all work of the view. When a read hangs for [`HANG`], or an unlock for good for [`UNLOCK_HANG`],
/// the program ends: they have the key. `false` in this case. Before a suspend, it ends at once: a hibernate would write
/// the key to the disk. The journal covers an unlock for good in each step. The process stays protected as long as a read
/// has the key.
async fn wait_for_end(app: &Rc<App>, locked: Arc<Locked>, guard: Guard) -> bool {
    let l = locked.clone();
    if matches!(gio::spawn_blocking(move || l.close()).await, Ok(true)) {
        // A picture that a helper gave during the close.
        erase(&locked.pixels);
        return true;
    }
    let step = Duration::from_millis(100);
    let steps = |t: Duration| t.as_millis() / step.as_millis();
    let (mut read, mut unlock) = (steps(HANG), steps(UNLOCK_HANG));
    #[cfg(feature = "uitest")]
    if std::env::var_os("VERNICIA_TEST_UNLOCK_HANGS").is_some() {
        unlock = 10;
    }
    while read > 0 && unlock > 0 {
        if locked.view.ended() {
            erase(&locked.pixels);
            return true;
        }
        if desktop::suspends() {
            log(
                Level::Error,
                "window",
                "the computer suspends, and a read or an unlock hangs: the program ends now",
            );
            end_now();
        }
        if app.vault.work.borrow().is_none() {
            read -= 1;
        } else {
            unlock -= 1;
        }
        glib::timeout_future(step).await;
    }
    log(
        Level::Error,
        "window",
        "a read or an unlock hangs: the program ends",
    );
    guard.keep();
    erase(&locked.pixels);
    if let Some(a) = app.ui.window.application().and_downcast() {
        close::end(&a);
    }
    false
}

/// Waits until the window drew two frames, at most 200 ms: a window that nobody sees draws none. The second frame starts
/// after the compositor took the first one.
async fn drawn(window: gtk::Window) {
    let Some(clock) = window.frame_clock() else {
        return;
    };
    let frames = Rc::new(Cell::new(0));
    let n = frames.clone();
    let id = clock.connect_after_paint(move |_| n.set(n.get() + 1));
    // ponytail: a poll, for at most 40 steps of 5 ms.
    for _ in 0..40 {
        if frames.get() >= 2 {
            break;
        }
        window.queue_draw();
        glib::timeout_future(Duration::from_millis(5)).await;
    }
    clock.disconnect(id);
}

/// VLT-021: closes the locked view and shows the library. The pictures go at once. The commands of the library come back
/// when no work of the view has the key.
pub fn close_view(app: &Rc<App>) {
    let Some((locked, guard)) = clear(app) else {
        return;
    };
    show(app);
    let pixels = locked.pixels.clone();
    // A suspend waits until the screen has no picture of the view. The end of the key does not wait for this.
    let (window, on_screen) = (app.ui.window.clone().upcast(), Guard::new(true));
    glib::spawn_future_local(async move {
        drawn(window).await;
        // Before a suspend goes on: GTK can hold a picture of an old frame for a long time.
        erase(&pixels);
        drop(on_screen);
    });
    let app = app.clone();
    glib::spawn_future_local(async move {
        let work = close::Work::new();
        if !wait_for_end(&app, locked, guard).await || app.has_left() {
            return;
        }
        let library = app.vault.library.borrow().clone();
        let Some(library) = library else { return };
        let files = library.files();
        let new = library_row::has_filter(&app);
        let read = move || {
            let unseen = new.then(|| crate::grid::unseen(&files.db)).flatten();
            entries(&files).map(|e| (e, unseen))
        };
        let e = gio::spawn_blocking(read).await;
        drop(work);
        if app.has_left() {
            return;
        }
        let (e, unseen) = e.ok().flatten().unwrap_or_else(|| {
            app.main.borrow_mut().push_error(lib::internal_error());
            Default::default()
        });
        app.vault.closing.set(false);
        let ui = &app.vault.ui;
        ui.header.set_title_widget(Some(&ui.main_bar));
        ui.menu_button.set_menu_model(Some(&ui.main_menu));
        let model = GridModel::new(e, library);
        // The Undo of the last trash is still right (LIB-012).
        model.set_undo(app.undo.take());
        library_row::prepare(&app, &model, unseen);
        set_model(&app, &model);
        scan(&app);
    });
}

/// The window closed: stops a lock, an unlock, the clean and the view. The program ends after them.
pub fn leave(app: &Rc<App>) {
    let v = &app.vault;
    if let Some(stop) = v.work.borrow().as_ref() {
        stop.after_entry.store(true, Ordering::Relaxed);
        stop.now.store(true, Ordering::Relaxed);
    }
    v.clean.stop.borrow().store(true, Ordering::Relaxed);
    let locked = clear(app);
    hide(app);
    v.library.take();
    v.ui.dialog.destroy();
    if let Some((l, guard)) = locked {
        erase(&l.pixels);
        let app = app.clone();
        glib::spawn_future_local(async move {
            let _work = close::Work::new();
            wait_for_end(&app, l, guard).await;
        });
    }
}

/// The messages of the recovery of the locks. After an error, only the messages about changed files.
pub type Recovered = Result<Vec<Note>, (moves::Failure, Vec<Note>)>;

/// The recovery of the locks and unlocks at the open of a library (VLT-003). Call it on a worker thread.
pub fn recover(db: &Db, thumbs: &Thumbs, stop: &AtomicBool) -> Recovered {
    moves::recover(db, thumbs, stop).map_err(|e| {
        let stay = moves::staying(db).unwrap_or_default();
        (e, stay.into_iter().map(|s| s.note).collect())
    })
}

/// A library opened. `moves` is the result of its recovery (VLT-003).
pub fn opened(app: &Rc<App>, library: &Rc<Library>, moves: Option<Recovered>) {
    let v = &app.vault;
    // The items of a dialog are of the library before this one.
    if let Some(stop) = &*v.work.borrow() {
        stop.after_entry.store(true, Ordering::Relaxed);
    }
    hide(app);
    v.library.replace(Some(library.clone()));
    v.clean
        .stop
        .replace(Arc::default())
        .store(true, Ordering::Relaxed);
    match moves {
        Some(Ok(notes)) if !notes.is_empty() => report(app, &text::notes_text(&notes)),
        // The rows of `stay` wait for a report: *Keep Both* or the next start shows it.
        Some(Err((e, stay))) if e.kind == Kind::Waits => {
            v.ui.both_text.set_text(&text::keep_both_text(&e, &stay));
            show_page(app, Page::KeepBoth);
        }
        Some(Err((e, stay))) => {
            let what = format!("the recovery did not run: {:?}", e.kind);
            log(Level::Warn, "vault", &what);
            if !stay.is_empty() {
                report(app, &text::notes_text(&stay));
            }
        }
        _ => {}
    }
    clean(app);
    scan(app);
}

/// VIEW-016: looks for the files of the library that another program changed. Not in the locked view.
pub fn scan(app: &Rc<App>) {
    let (library, model) = (
        app.vault.library.borrow().clone(),
        app.open.borrow().clone(),
    );
    if let (Some(l), Some(m), false) = (library, model, app.vault.in_view()) {
        crate::scan_later(app, l.scan(&m));
    }
}

/// VLT-030: deletes the rows of the locked pictures from the backups, on its own thread with the lowest class. It shows no
/// progress. With nothing to clean, it ends at once.
fn clean(app: &Rc<App>) {
    let c = &app.vault.clean;
    if c.runs.replace(true) {
        c.again.set(true);
        return;
    }
    let app = app.clone();
    glib::spawn_future_local(async move {
        let c = &app.vault.clean;
        loop {
            c.again.set(false);
            let stop = c.stop.borrow().clone();
            if let Some(files) = app.vault.files() {
                clean_one(&app, files, stop).await;
            }
            if app.has_left() || !c.again.get() {
                break;
            }
        }
        c.runs.set(false);
    });
}

/// Runs `f` on a new thread with the lowest class. The threads of `gio::spawn_blocking` also do other work, so one of them
/// only waits here.
async fn low<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let work = move || {
        lowest_priority();
        f()
    };
    let thread = std::thread::Builder::new()
        .name("clean-backups".into())
        .spawn(work)
        .ok()?;
    gio::spawn_blocking(move || thread.join().ok())
        .await
        .ok()
        .flatten()
}

async fn clean_one(app: &Rc<App>, files: Files, stop: Arc<AtomicBool>) {
    let (f, s) = (files.clone(), stop.clone());
    let work = move || {
        hold("clean");
        clean_backups(&f.db, &f.thumbs, &s)
    };
    let mut done = low(work).await;
    while let Some((now, note)) = done.take().and_then(|d: Cleaned| {
        let n = d.note()?;
        Some((d, n))
    }) {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let e = text::backup_message(&note);
        app.main.borrow_mut().push_first(&e);
        show(app);
        // VLT-031: the hashes stay in the database until the message is on the screen.
        while !has_shown(app, &e) {
            // A new lock does not wait: its clean starts now, and it finds this backup again.
            let again = app.vault.clean.again.get();
            if stop.load(Ordering::Relaxed) || app.has_left() || again {
                return;
            }
            glib::timeout_future(Duration::from_millis(200)).await;
        }
        let (f, s) = (files.clone(), stop.clone());
        done = low(move || now.confirm(&f.db, &f.thumbs, &s)).await;
    }
}

/// True while the window shows the message `e` and is not hidden, or after the user dismissed it.
fn has_shown(app: &App, e: &ErrorMessage) -> bool {
    let main = app.main.borrow();
    let shown = main.error().is_some_and(|s| s.is(e)) && app.ui.error_revealer.is_child_revealed();
    !hidden() && (!main.has_error(e) || (shown && on_screen(&app.ui.window)))
}

/// True while the desktop does not hide the window.
fn on_screen(w: &impl IsA<gtk::Window>) -> bool {
    let w = w.upcast_ref();
    !hidden() && w.is_mapped() && !w.is_suspended()
}

/// The UI tests hide the windows with this variable: their X server has no window manager.
fn hidden() -> bool {
    cfg!(feature = "uitest") && std::env::var_os("VERNICIA_TEST_HIDDEN").is_some()
}
