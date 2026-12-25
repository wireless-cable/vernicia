//! The GTK app. It loads the templates from the GResource, adds one page for each id of
//! `vernicia_viewmodel::PAGES`, connects the named actions and shows the state of the view models in the widgets.
//! The logic is in `vernicia_viewmodel`. This file only binds. A `RefCell` borrow of the state never stays open
//! during a GTK call, because a GTK call can emit a signal whose handler borrows the state again.

mod area;
mod close;
mod desktop;
mod glide;
mod grid;
mod import;
mod locked;
mod motion;
#[cfg(feature = "perf")]
mod perf;
mod preferences;
mod ruler;
mod thumb;
mod vault;

use std::cell::{Cell as StdCell, OnceCell, RefCell};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use adw::prelude::*;
use grid::Library as Source;
use gtk::{gdk, gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use thumb::Thumb;
use vernicia_core::log::{Level, log};
use vernicia_core::settings;
use vernicia_viewmodel::grid::{self as vgrid, GridItem, GridModel, selection_text};
use vernicia_viewmodel::import::{IMPORT_PATHS, Importer};
use vernicia_viewmodel::library::{self as lib, Library};
use vernicia_viewmodel::viewer;

use motion::{Motion, Way};
use vernicia_viewmodel::{self as vm, MainWindow, PAGES};

/// The application ID: GTK, D-Bus, the settings path of GLib and the Flatpak use it. A change after a release breaks
/// the settings path and the Flatpak update path of the users. tools/build-distro.sh reads it from this line.
const APP_ID: &str = "io.github.wireless_cable.Vernicia";
/// The GResource prefix of build.rs: the path form of `APP_ID`, the default resource path of GTK. libadwaita loads
/// `style.css` from here.
const RESOURCES: &str = "/io/github/wireless_cable/Vernicia";

/// The look of each page: (id, title key, icon name). The order of the pages is `vm::PAGES`. The template of a page is
/// `src/ui/pages/<id>.blp`.
#[rustfmt::skip]
const PAGE_LOOK: &[(&str, &str, &str)] = &[
    ("library", "Library", "folder-pictures-symbolic"),
    ("events",  "Events",  "x-office-calendar-symbolic"),
    ("map",     "Map",     "mark-location-symbolic"),
    ("people",  "People",  "avatar-default-symbolic"),
    ("search",  "Search",  "system-search-symbolic"),
];

/// The widgets that show the state of `MainWindow` and of the library page.
struct Ui {
    window: adw::ApplicationWindow,
    toast_overlay: adw::ToastOverlay,
    stack: adw::ViewStack,
    error_revealer: gtk::Revealer,
    error_what: gtk::Label,
    error_action: gtk::Label,
    status_revealer: gtk::Revealer,
    status_label: gtk::Label,
    status_progress: gtk::ProgressBar,
    library: gtk::Stack,
    use_default: gtk::Button,
    opening: adw::StatusPage,
    lost_page: adw::StatusPage,
    lost_rebuild: gtk::Button,
    lost_finish: gtk::Button,
    lost_decline: gtk::Button,
    grid_scroll: gtk::ScrolledWindow,
    grid_area: area::GridArea,
    grid_view: gtk::GridView,
    selection_label: gtk::Label,
    viewer_message: gtk::Label,
    viewer_scroll: gtk::ScrolledWindow,
    viewer_picture: gtk::Picture,
    viewer_panel_scroll: gtk::ScrolledWindow,
    viewer_panel: gtk::Label,
    /// Over the library page.
    motion: Motion,
}

/// The state of the window: the view models, the settings and the grid model of the open library.
struct App {
    ui: Ui,
    main: RefCell<MainWindow>,
    library: RefCell<Library>,
    /// A new window has the same ones as a window whose save still runs, and also the next two fields.
    settings: Rc<RefCell<settings::Settings>>,
    /// The save of the settings on its worker thread.
    saving: Rc<StdCell<preferences::Saving>>,
    /// The settings file at the start gave no value: the next save keeps this file under another name.
    lost_settings: Rc<StdCell<bool>>,
    preferences: glib::WeakRef<adw::PreferencesWindow>,
    open: RefCell<Option<GridModel>>,
    /// The image number (`GridModel::viewer_image_generation`) of the texture of the viewer picture.
    shown: StdCell<u64>,
    /// The position of the item that the viewer opened with. A new order closes the viewer.
    opened: StdCell<u32>,
    /// The last key event is a repeat of a key that stays down.
    repeats: StdCell<bool>,
    /// A report of the view waits in the main loop ([`report_view_soon`]).
    reporting: StdCell<bool>,
    /// The toasts since the last trash that moved an item. A new one takes them away, so that the only button Undo is the
    /// one of the last trash.
    toasts: RefCell<Vec<adw::Toast>>,
    importer: RefCell<Importer>,
    import_ui: import::Widgets,
    /// The database and the pool helpers of the open library, for an import.
    import_to: RefCell<Option<import::Target>>,
    /// The locked pictures.
    vault: vault::Vault,
    /// The window closed ([`leave`]): nothing shows any more, and no library opens. Each helper request of the
    /// libraries of this window ends.
    left: Arc<AtomicBool>,
}

impl App {
    fn has_left(&self) -> bool {
        self.left.load(Ordering::Relaxed)
    }
}

fn object<T: IsA<glib::Object>>(builder: &gtk::Builder, id: &str) -> T {
    builder
        .object(id)
        .unwrap_or_else(|| panic!("the template has no object {id}"))
}

/// Selects the GL renderer of GTK when the user did not set `GSK_RENDERER`: the Vulkan renderer, the default of GTK on
/// Wayland, misses more refreshes in a scroll (PERF-001). GTK has no function for this. The name `opengl` gives no
/// warning, but `gl` gives one in GTK 4.18 and `ngl` in 4.20 and later. Before 4.18, `opengl` is the old GL renderer.
/// When GL does not work, GTK uses the next renderer of its own list, at last cairo.
fn prefer_gl() {
    if std::env::var_os("GSK_RENDERER").is_none() {
        // SAFETY: `main` calls this first, so the process has one thread, and nothing else reads the environment.
        #[expect(unsafe_code)]
        unsafe {
            std::env::set_var("GSK_RENDERER", "opengl");
        }
    }
}

fn main() -> glib::ExitCode {
    prefer_gl();
    if let Err(e) = vernicia_platform::sandbox::no_core_file() {
        log(Level::Error, "window", &format!("RLIMIT_CORE: {e}"));
    }
    gio::resources_register_include!("vernicia.gresource").expect("the GResource is in the binary");
    let app = adw::Application::builder()
        .application_id(APP_ID)
        .resource_base_path(RESOURCES)
        .flags(gio::ApplicationFlags::HANDLES_OPEN)
        .build();
    let quit = gio::ActionEntry::builder(vm::QUIT)
        .activate(|app: &adw::Application, _, _| close::quit(app))
        .build();
    app.add_action_entries([quit]);
    for (action, accel) in vm::shortcuts() {
        app.set_accels_for_action(&action, &[&accel]);
    }
    for (action, accels) in viewer::shortcuts() {
        let accels: Vec<&str> = accels.iter().map(String::as_str).collect();
        app.set_accels_for_action(&action, &accels);
    }
    app.connect_activate(activate);
    app.connect_shutdown(close::at_shutdown);
    // The files of the command line import like a drop on the window (IMP-001). A file with no local path, for
    // example a web URL, goes as an empty path: the import ignores it and shows a message.
    app.connect_open(|app, files, _| {
        app.activate();
        let paths: Vec<Vec<u8>> = files
            .iter()
            .map(|f| {
                f.path()
                    .map(|p| p.into_os_string().into_vec())
                    .unwrap_or_default()
            })
            .collect();
        if let Some(w) = app.active_window() {
            let _ = w.activate_action(&format!("win.{IMPORT_PATHS}"), Some(&paths.to_variant()));
        }
    });
    app.run()
}

fn activate(gapp: &adw::Application) {
    if close::ends() {
        return;
    }
    if let Some(window) = gapp.active_window() {
        window.present();
        return;
    }
    new_window(gapp);
}

/// Makes the main window and shows it.
fn new_window(gapp: &adw::Application) -> Rc<App> {
    vernicia_core::db::mark_ui_thread();
    // The template of the library page names this type.
    area::GridArea::ensure_type();
    let b = gtk::Builder::from_resource(&format!("{RESOURCES}/window.ui"));
    let window: adw::ApplicationWindow = object(&b, "window");
    window.set_application(Some(gapp));
    let stack: adw::ViewStack = object(&b, "stack");
    let mut library_page = None;
    let motion = Motion::new();
    for &id in PAGES {
        let &(_, title, icon) = PAGE_LOOK
            .iter()
            .find(|l| l.0 == id)
            .unwrap_or_else(|| panic!("PAGE_LOOK has no row for the page {id}"));
        let pb = gtk::Builder::from_resource(&format!("{RESOURCES}/pages/{id}.ui"));
        let mut page: gtk::Widget = object(&pb, "page");
        if id == "library" {
            let overlay = gtk::Overlay::builder().child(&page).build();
            overlay.add_overlay(&motion);
            page = overlay.upcast();
        }
        stack
            .add_titled(&page, Some(id), title)
            .set_icon_name(Some(icon));
        if id == "library" {
            library_page = Some(pb);
        }
    }
    let lb = library_page.expect("PAGES has the library page");
    let ui = Ui {
        window: window.clone(),
        toast_overlay: object(&b, "toast_overlay"),
        stack,
        error_revealer: object(&b, "error_revealer"),
        error_what: object(&b, "error_what"),
        error_action: object(&b, "error_action"),
        status_revealer: object(&b, "status_revealer"),
        status_label: object(&b, "status_label"),
        status_progress: object(&b, "status_progress"),
        library: object(&lb, "page"),
        use_default: object(&lb, "use_default"),
        opening: object(&lb, "opening"),
        lost_page: object(&lb, "lost_page"),
        lost_rebuild: object(&lb, "lost_rebuild"),
        lost_finish: object(&lb, "lost_finish"),
        lost_decline: object(&lb, "lost_decline"),
        grid_scroll: object(&lb, "grid_scroll"),
        grid_area: object(&lb, "grid_area"),
        grid_view: object(&lb, "grid_view"),
        selection_label: object(&lb, "selection_label"),
        viewer_message: object(&lb, "viewer_message"),
        viewer_scroll: object(&lb, "viewer_scroll"),
        viewer_picture: object(&lb, "viewer_picture"),
        viewer_panel_scroll: object(&lb, "viewer_panel_scroll"),
        viewer_panel: object(&lb, "viewer_panel"),
        motion,
    };

    let saves = preferences::saves();
    let loaded = settings::path().filter(|_| saves.is_none());
    let loaded = loaded.map(|p| settings::load(&p));
    let mut main_state = MainWindow::default();
    for m in loaded.iter().flat_map(|l| &l.messages) {
        main_state.push_error(m.into());
    }
    // The helpers refuse to work below the minimum Landlock ABI. The owner sees why at the start.
    if let Some(e) = vm::old_kernel(vernicia_platform::sandbox::kernel_abi()) {
        main_state.push_error(e);
    }
    let lost = loaded.as_ref().is_some_and(settings::Loaded::lost);
    let settings = loaded.map(|l| l.settings).unwrap_or_default();
    let (settings, saving, lost_settings) = match saves {
        Some(a) => (
            a.settings.clone(),
            a.saving.clone(),
            a.lost_settings.clone(),
        ),
        None => (
            Rc::new(RefCell::new(settings)),
            Rc::default(),
            Rc::new(StdCell::new(lost)),
        ),
    };
    let folder = settings.borrow().library_folder.clone();
    let (library, first) = Library::start(folder);
    let default = lib::default_folder(std::env::var_os("HOME"));
    match &default {
        Some(d) => ui.use_default.set_label(&lib::use_default_label(d)),
        None => ui.use_default.set_visible(false),
    }
    let app = Rc::new(App {
        ui,
        main: RefCell::new(main_state),
        library: RefCell::new(library),
        settings,
        saving,
        lost_settings,
        preferences: glib::WeakRef::default(),
        opened: StdCell::default(),
        open: RefCell::new(None),
        shown: StdCell::new(0),
        repeats: StdCell::new(false),
        reporting: StdCell::new(false),
        toasts: RefCell::default(),
        importer: RefCell::default(),
        import_ui: import::Widgets::new(&window),
        import_to: RefCell::new(None),
        vault: vault::Vault::new(b.clone(), &window),
        left: Arc::default(),
    });
    preferences::take_over(&app);
    close::on_signals(gapp);
    // The handler stays on the application, so it gives its `App` away at the end of the window.
    let a = RefCell::new(Some(app.clone()));
    gapp.connect_window_removed(move |_, w| {
        let left = a
            .borrow_mut()
            .take_if(|a| w == a.ui.window.upcast_ref::<gtk::Window>());
        if let Some(a) = left {
            leave(&a);
        }
    });

    // The view model holds the current page. The stack shows it. A click in the view switcher changes the stack
    // first, and this handler copies the change into the view model.
    let current = app.main.borrow().current();
    app.ui.stack.set_visible_child_name(current);
    let a = app.clone();
    app.ui
        .stack
        .connect_visible_child_name_notify(move |stack| {
            if let Some(name) = stack.visible_child_name() {
                a.main.borrow_mut().show_page(&name);
            }
            set_actions(&a);
        });

    let a = app.clone();
    let show_page = gio::ActionEntry::builder(vm::SHOW_PAGE)
        .parameter_type(Some(glib::VariantTy::STRING))
        .activate(move |_: &adw::ApplicationWindow, _, param| {
            let id = param.and_then(|v| v.str()).unwrap_or_default();
            let known = a.main.borrow_mut().show_page(id);
            if known {
                a.ui.stack.set_visible_child_name(id);
            }
        })
        .build();
    let a = app.clone();
    let cancel = gio::ActionEntry::builder(vm::CANCEL)
        .activate(move |_: &adw::ApplicationWindow, _, _| a.main.borrow().cancel())
        .build();
    let a = app.clone();
    let dismiss = gio::ActionEntry::builder(vm::DISMISS_ERROR)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            a.main.borrow_mut().dismiss_error();
            show(&a);
        })
        .build();
    let a = app.clone();
    let use_default = gio::ActionEntry::builder(lib::USE_DEFAULT_LIBRARY)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            if let Some(d) = default.clone() {
                open_library(&a, d, lib::How::Create);
            }
        })
        .build();
    let a = app.clone();
    let choose = gio::ActionEntry::builder(lib::CHOOSE_LIBRARY)
        .activate(move |_: &adw::ApplicationWindow, _, _| choose_folder(&a))
        .build();
    let a = app.clone();
    let trash = gio::ActionEntry::builder(vgrid::TRASH)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            let selected = selected(&a);
            if let Some(m) = a.open.borrow().clone() {
                m.trash(&selected);
                set_actions(&a);
            }
        })
        .build();
    let a = app.clone();
    let undo = gio::ActionEntry::builder(vgrid::UNDO_TRASH)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            if let Some(m) = a.open.borrow().clone() {
                m.undo_trash();
                set_actions(&a);
            }
        })
        .build();
    window.add_action_entries([show_page, cancel, dismiss, use_default, choose, trash, undo]);
    for (what, name, _) in viewer::ACTIONS {
        let a = app.clone();
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(false);
        action.connect_activate(move |_, _| {
            let model = a.open.borrow().clone();
            if let Some(m) = model {
                act_in_viewer(&a, &m, what);
            }
        });
        window.add_action(&action);
    }
    // Each time the menu shows: GTK sets the wrong relation again when a property of an item changes.
    let menu_button: gtk::MenuButton = object(&b, "main_menu_button");
    name_menu(&menu_button);
    // The menu of the locked view is a new popover.
    menu_button.connect_popover_notify(name_menu);
    preferences::bind(&app);
    preferences::apply(&app);
    bind_lost(&app);
    bind_motion(&app);
    bind_zoom(&app);
    bind_view(&app);
    bind_touch(&app.ui.grid_area);
    let ui = &app.ui;
    for scrolled in [&ui.grid_scroll, &ui.viewer_scroll, &ui.viewer_panel_scroll] {
        glide::bind(&window, scrolled);
    }
    import::bind(&app);
    vault::bind(&app);

    if let Some(folder) = first {
        start_open(&app, folder, lib::How::Saved);
    }
    show(&app);
    #[cfg(feature = "perf")]
    perf::start(&window, &app.ui.grid_view);
    window.present();
    app
}

/// The main window closed, by its button, the quit action or the end of the session: stops the import and closes the
/// library. The program ends after that (`close`).
fn leave(app: &Rc<App>) {
    if app.left.swap(true, Ordering::Relaxed) {
        return;
    }
    app.import_ui.destroy();
    vault::leave(app);
    // The timer of the import gives the cancel to it. The close waits for its end.
    app.main.borrow().cancel();
    if let Some(m) = app.open.take() {
        m.stop();
    }
    if let Some(t) = app.import_to.take() {
        close::library(t);
    }
    close::limit();
}

fn name_menu(button: &gtk::MenuButton) {
    if let Some(menu) = button.popover() {
        menu.connect_map(|m| name_menu_items(m.upcast_ref()));
    }
}

/// Gives each menu item below `w` its text as the accessible name (UI-004). Before 4.24.2, GTK names an item by a label
/// with the role `presentation`, and the name of that role is empty.
// ponytail: remove it when the minimum version of GTK is 4.24.2.
fn name_menu_items(w: &gtk::Widget) {
    if w.css_name() == "modelbutton" {
        let text: Option<String> = w.property("text");
        w.reset_relation(gtk::AccessibleRelation::LabelledBy);
        w.update_property(&[gtk::accessible::Property::Label(&text.unwrap_or_default())]);
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        name_menu_items(&c);
        child = c.next_sibling();
    }
}

/// The folder dialog of LIB-001. GTK uses the portal when it has one.
fn choose_folder(app: &Rc<App>) {
    let dialog = gtk::FileDialog::builder()
        .title("Choose the Library Folder")
        .modal(true)
        .build();
    let a = app.clone();
    dialog.select_folder(Some(&app.ui.window), gio::Cancellable::NONE, move |r| {
        if let Some(path) = r.ok().and_then(|f| f.path()) {
            open_library(&a, path, lib::How::Chosen);
        }
    });
}

fn open_library(app: &Rc<App>, folder: PathBuf, how: lib::How) {
    // The dialog of the locked pictures has items of the open library.
    let vault = app.vault.busy() || app.vault.dialog_open();
    if !vault && app.library.borrow_mut().choose(folder.clone()) {
        start_open(app, folder, how);
        show(app);
    }
}

/// Runs `lib::open` and the start of the thumbnails on a worker thread. The page tells when a migration runs.
fn start_open(app: &Rc<App>, folder: PathBuf, how: lib::How) {
    let env = lib::Env::new(
        |k| std::env::var_os(k),
        app.settings.borrow().cache_limit_mib,
    );
    app.ui.opening.set_description(None);
    let page: glib::SendWeakRef<adw::StatusPage> = app.ui.opening.downgrade().into();
    let migrates = move || {
        let page = page.clone();
        glib::MainContext::default().invoke(move || {
            if let Some(p) = page.upgrade() {
                p.set_description(Some(lib::MIGRATION_TEXT));
            }
        });
    };
    let a = app.clone();
    glib::spawn_future_local(async move {
        // The library of the window before this one: two connections at a time would cost the next start a full check.
        while close::running() {
            glib::timeout_future(Duration::from_millis(20)).await;
        }
        if a.has_left() {
            return;
        }
        let _work = close::Work::new();
        let stop = Arc::clone(&a.left);
        let start = move |db, cache: &Path, cap| Source::start(db, cache, cap, &stop);
        let open = move || lib::open(&folder, how, &env, &migrates, start);
        let opened = gio::spawn_blocking(open)
            .await
            .unwrap_or_else(|_| Err(lib::internal_error().into()));
        if a.has_left() {
            if let Ok(o) = opened {
                close::library(o.library.import_target());
            }
            return;
        }
        opened_library(&a, opened);
    });
}

/// The three actions of the page of a lost database (LIB-048).
fn bind_lost(app: &Rc<App>) {
    let group = gio::SimpleActionGroup::new();
    let accept = |name, how| {
        let a = app.clone();
        gio::ActionEntry::<gio::SimpleActionGroup>::builder(name)
            .activate(move |_, _, _| {
                // An import into the open library runs: the owner sees its end and its report first.
                if a.importer.borrow().busy() {
                    let e = vm::import::not_now_message(true);
                    a.main.borrow_mut().push_error(e);
                    show(&a);
                    return;
                }
                let folder = a.library.borrow_mut().accept();
                if let Some(f) = folder {
                    start_open(&a, f, how);
                    show(&a);
                }
            })
            .build()
    };
    let a = app.clone();
    let decline = gio::ActionEntry::<gio::SimpleActionGroup>::builder(lib::LOST_DECLINE)
        .activate(move |_, _, _| {
            a.library.borrow_mut().decline();
            show(&a);
        })
        .build();
    group.add_action_entries([
        accept(lib::LOST_REBUILD, lib::How::Rebuild),
        accept(lib::LOST_FINISH, lib::How::Finish),
        decline,
    ]);
    app.ui
        .lost_page
        .insert_action_group(lib::LOST_GROUP, Some(&group));
}

/// Shows the offer of a lost database. The focus goes to the button that changes nothing, and a screen reader reads the
/// text of the offer with each button.
fn show_lost(app: &App, lost: &lib::Lost) {
    let (ui, text) = (&app.ui, lost.text());
    ui.lost_page.set_title(lost.title());
    // The description is markup: a path can have `<` or `&`.
    ui.lost_page
        .set_description(Some(&glib::markup_escape_text(&text)));
    ui.lost_rebuild.set_label(lost.rebuild_label());
    ui.lost_finish.set_label(lib::FINISH_LABEL);
    ui.lost_finish.set_visible(lost.can_finish());
    ui.lost_decline.set_label(lost.decline_label());
    for b in [&ui.lost_rebuild, &ui.lost_finish, &ui.lost_decline] {
        b.update_property(&[gtk::accessible::Property::Description(&text)]);
    }
    show(app);
    ui.lost_decline.grab_focus();
}

fn opened_library(app: &Rc<App>, opened: Result<lib::Opened<Source>, lib::OpenError>) {
    let o = match opened {
        Ok(o) => o,
        Err(lib::OpenError::Lost(l)) => {
            app.library.borrow_mut().lost(l.clone());
            show_lost(app, &l);
            return;
        }
        Err(lib::OpenError::Message(e)) => {
            app.library.borrow_mut().failed();
            app.main.borrow_mut().push_error(e);
            show(app);
            return;
        }
    };
    if let Some(w) = o.warning {
        app.main.borrow_mut().push_error(w);
    }
    let current = app.settings.borrow().clone();
    let adopt = o.adopt.map(|id| (o.folder.clone(), id));
    let save = app.library.borrow_mut().opened(o.folder, &current);
    if let Some(s) = save {
        *app.settings.borrow_mut() = s;
        preferences::save(app);
    }
    let mut library = o.library;
    if let Some(e) = library.recovery.take() {
        app.main.borrow_mut().push_error(e);
    }
    if let Some(old) = app.import_to.replace(Some(library.import_target())) {
        close::library(old);
    }
    let moves = library.moves.take();
    let library = Rc::new(library);
    // `Vault` has the other reference of the old library.
    set_model(app, &GridModel::new(o.entries, library.clone()));
    vault::opened(app, &library, moves);
    // LIB-048, IMP-050: the new database gets its rows from the files of the library folder.
    if let Some((folder, id)) = adopt {
        app.importer.borrow_mut().adopt(folder, id);
        import::run_next(app);
    }
    // The files of the command line at the start waited for the library (IMP-001).
    let waiting = app.importer.borrow_mut().take_waiting();
    if let Some(s) = waiting {
        import::propose(app, s);
    }
}

/// The positions of the selected items of the grid.
fn selected(app: &App) -> Vec<u32> {
    let model = app.ui.grid_view.model();
    let positions = |s: gtk::SelectionModel| {
        let b = s.selection();
        (0..b.size()).map(|i| b.nth(i as u32)).collect()
    };
    model.map(positions).unwrap_or_default()
}

/// Shows the items of `model` in the grid, in place of the model before it.
fn set_model(app: &Rc<App>, model: &GridModel) {
    // The stop drops the source of the old model: the drop of `grid::Library` closes it.
    let old = app.open.replace(Some(model.clone()));
    if let Some(old) = old {
        old.stop();
        // The Undo of the old library.
        app.toasts.take().iter().for_each(adw::Toast::dismiss);
    }
    bind_grid(app, model);
    let a = app.clone();
    model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
    let a = app.clone();
    model.connect_toast_notify(move |m| show_toast(&a, m));
    // The new model has a closed viewer: the viewer actions go off and the old picture goes.
    show_viewer(app, model);
}

/// Connects the grid view to `model`: the selection (VIEW-002) and the cell template.
fn bind_grid(app: &Rc<App>, model: &GridModel) {
    let selection = gtk::MultiSelection::new(Some(model.clone()));
    let label = app.ui.selection_label.clone();
    label.set_text(&selection_text(0));
    selection.connect_selection_changed(move |s, _, _| {
        label.set_text(&selection_text(s.selection().size()));
    });
    let factory = gtk::SignalListItemFactory::new();
    let app_weak = Rc::downgrade(app);
    factory.connect_setup(move |_, obj| {
        let Some(li) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let cell = Rc::new(Cell::new());
        cell.picture.set_item(li);
        let bound: RefCell<Option<(GridItem, glib::SignalHandlerId)>> = RefCell::default();
        let app = app_weak.clone();
        li.connect_item_notify(move |li| {
            if let Some((old, h)) = bound.take() {
                old.disconnect(h);
            }
            let Some(item) = li.item().and_downcast::<GridItem>() else {
                return;
            };
            cell.show(li, &item);
            // A new library with the same size changes no adjustment.
            if let Some(app) = app.upgrade() {
                report_view_soon(&app);
            }
            let (c, l) = (cell.clone(), li.downgrade());
            let h = item.connect_label_notify(move |i| {
                if let Some(li) = l.upgrade() {
                    c.show(&li, i);
                }
            });
            *bound.borrow_mut() = Some((item, h));
        });
    });
    app.ui.grid_view.set_factory(Some(&factory));
    app.ui.grid_view.set_model(Some(&selection));
    app.ui.grid_area.set_model(model);
    fit_columns(app);
    // After the handler of the grid view, so its new cells exist.
    let app_weak = Rc::downgrade(app);
    model.connect_items_changed(move |m, _, _, _| {
        if let Some(app) = app_weak.upgrade().filter(|_| !m.changing()) {
            app.ui.motion.end();
            fit_columns(&app);
            app.ui.grid_area.move_to(m.place());
        }
    });
    let selection = selection.downgrade();
    let area = app.ui.grid_area.downgrade();
    model.set_keep_selection(Box::new(move |new_pos, select, change| {
        let Some(s) = selection.upgrade() else {
            return change();
        };
        let keep = gtk::Bitset::new_empty();
        let old = s.selection();
        if let Some((all, first)) = gtk::BitsetIter::init_first(&old).filter(|_| select) {
            for pos in std::iter::once(first).chain(all).filter_map(new_pos) {
                keep.add(pos);
            }
        }
        let (len, area) = (s.n_items(), area.upgrade());
        let focus = area.as_ref().and_then(|a| a.focus_before());
        s.unselect_all();
        change();
        if let (Some(area), Some((pos, inside))) = (area, focus) {
            // The next item that is still there, or the last one.
            let new = (pos..len).find_map(new_pos);
            let new = new.or(s.n_items().checked_sub(1));
            area.keep_focus(new, inside, new_pos(pos).is_none());
        }
        s.set_selection(&keep, &gtk::Bitset::new_range(0, s.n_items()));
    }));
    let (weak, app_weak) = (model.downgrade(), Rc::downgrade(app));
    app.ui.grid_view.connect_activate(move |_, pos| {
        if let (Some(app), Some(m)) = (app_weak.upgrade(), weak.upgrade()) {
            let motion = &app.ui.motion;
            motion.end();
            let (before, cell) = (motion.before(), motion.cell(&app.ui.grid_area, pos));
            m.open_viewer(pos);
            app.opened.set(pos);
            let ms = app.settings.borrow().transition_ms;
            motion.start(before, Way::Open(cell), ms);
        }
    });
}

/// Runs an action of the viewer with its transition (VIEW-024, VIEW-025). A new action ends the transition before it.
/// While a key stays down, the picture changes at once.
fn act_in_viewer(app: &App, model: &GridModel, what: viewer::Action) {
    let (motion, area) = (&app.ui.motion, &app.ui.grid_area);
    motion.end();
    let (before, pos) = (motion.before(), model.viewer_pos());
    model.viewer_action(what, view_size(&app.ui));
    let (ms, kind) = {
        let s = app.settings.borrow();
        (s.transition_ms, s.transition)
    };
    let way = match what {
        viewer::Action::Close => pos.map(|pos| {
            // The grid shows the cell before the picture goes to it.
            area.focus_item(pos);
            // The grid can show a view far from its old selection, and the next Delete must take no item out of view.
            // The keys can also open an item that is not selected.
            let s = app.ui.grid_view.model();
            if pos != app.opened.get() || s.is_some_and(|s| !s.is_selected(pos)) {
                area.select_only(pos);
            }
            Way::Close(area.clone(), pos)
        }),
        viewer::Action::Next => Some(Way::Change(kind, 1.0)),
        viewer::Action::Previous => Some(Way::Change(kind, -1.0)),
        _ => None,
    };
    let still = app.repeats.get() || model.viewer_pos() == pos;
    if let Some(way) = way.filter(|_| !still) {
        motion.start(before, way, ms);
    }
}

/// Connects the transitions, and finds the repeats of a key that stays down.
fn bind_motion(app: &Rc<App>) {
    let a = Rc::downgrade(app);
    let ui = &app.ui;
    let page: &gtk::Widget = ui.library.upcast_ref();
    ui.motion.bind(page, &ui.viewer_picture, move || {
        // The full image can wait for the end.
        if let Some((app, m)) = a.upgrade().and_then(|a| current(&a).map(|m| (a, m))) {
            show_picture(&app, &m);
        }
    });
    let keys = gtk::EventControllerKey::new();
    // Before the shortcuts of the window: GTK asks the last controller first.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let held = Rc::new(StdCell::new(None));
    let (a, h) = (Rc::downgrade(app), held.clone());
    keys.connect_key_pressed(move |_, _, code, _| {
        if let Some(a) = a.upgrade() {
            a.repeats.set(h.replace(Some(code)) == Some(code));
        }
        glib::Propagation::Proceed
    });
    let a = Rc::downgrade(app);
    let release = move || {
        held.set(None);
        if let Some(a) = a.upgrade() {
            a.repeats.set(false);
        }
    };
    let r = release.clone();
    keys.connect_key_released(move |_, _, _, _| r());
    ui.window.add_controller(keys);
    // Another window can get the release.
    ui.window.connect_is_active_notify(move |_| release());
}

/// Gives the model what the grid view shows, and draws the ruler for it.
fn report_view(app: &App) {
    let grid = &app.ui.grid_view;
    let v = app.ui.grid_scroll.vadjustment();
    let (Some(model), Some(cell)) = (current(app), grid.first_child()) else {
        return;
    };
    let view = vgrid::View {
        width: grid.width(),
        cell: cell.measure(gtk::Orientation::Horizontal, -1).0,
        value: app.ui.grid_area.next_value(&v),
        page: v.page_size(),
        upper: v.upper(),
        scale: grid.scale_factor(),
        time: Duration::from_micros(grid.frame_clock().map_or(0, |c| c.frame_time() as u64)),
    };
    model.set_view(&view);
    app.ui.grid_area.ruler().queue_draw();
    // The lines of the dates.
    app.ui.grid_area.queue_draw();
}

/// Reports the view one time when the main loop is idle. A scroll gives a full row of new cells in one frame: the
/// measure of a cell computes its style, so a report for each new cell makes this frame long.
fn report_view_soon(app: &Rc<App>) {
    if app.reporting.replace(true) {
        return;
    }
    let app = app.clone();
    glib::idle_add_local_once(move || {
        app.reporting.set(false);
        report_view(&app);
    });
}

/// `max-columns` when the window has no width yet: the default of GTK.
const COLUMNS_NO_WIDTH: u32 = 32;

/// Sets `max-columns` for new items, before the first frame that shows them (PERF-007). The first cells exist as soon
/// as the grid view has items, so their width is known. When the grid view has no width yet, the
/// width of the window applies: the window is at least as wide, so this never gives too few columns. A value that is
/// too large shows the same columns and only makes more cells. A value that is too small shows a frame with too few
/// columns.
fn fit_columns(app: &App) {
    let grid = &app.ui.grid_view;
    if grid.first_child().is_some() {
        let n = app.ui.grid_area.columns_in(app.ui.window.width());
        grid.set_max_columns(n.unwrap_or(COLUMNS_NO_WIDTH));
    }
}

/// Reports the view of the grid after each scroll and each layout that changes its size. The width is the page size of
/// the horizontal adjustment. A new scale factor of the display also counts.
fn bind_view(app: &Rc<App>) {
    let grid = &app.ui.grid_view;
    let scroll = &app.ui.grid_scroll;
    for adj in [scroll.hadjustment(), scroll.vadjustment()] {
        let a = app.clone();
        adj.connect_changed(move |_| report_view(&a));
        let a = app.clone();
        adj.connect_value_changed(move |_| report_view(&a));
    }
    let a = app.clone();
    grid.connect_scale_factor_notify(move |_| report_view(&a));
    let area = app.ui.grid_area.downgrade();
    app.ui.window.connect_focus_widget_notify(move |_| {
        if let Some(area) = area.upgrade() {
            area.focus_moved();
        }
    });
}

/// Keeps a finger from the selection of the grid. A drag that starts up or down goes to the scrolled window. This gesture
/// takes each other one: else it draws the rubber band of the pointer or selects the photo at its end. GTK asks the last
/// gesture first, so this one comes before the rubber band.
fn bind_touch(area: &area::GridArea) {
    let sideways = gtk::GestureDrag::new();
    sideways.set_touch_only(true);
    sideways.connect_drag_update(|g, dx, dy| {
        let (dx, dy) = (dx as i32, dy as i32);
        if g.widget()
            .is_some_and(|w| w.drag_check_threshold(0, 0, dx, dy))
        {
            g.set_state(gtk::EventSequenceState::Claimed);
        }
    });
    area.add_touch(sideways);
}

/// The size of the view of the viewer picture.
fn view_size(ui: &Ui) -> (f64, f64) {
    (
        f64::from(ui.viewer_scroll.width()),
        f64::from(ui.viewer_scroll.height()),
    )
}

/// The model of the open library when it is `model`: the handlers of an old model do nothing.
fn current(app: &App) -> Option<GridModel> {
    app.open.borrow().clone()
}

/// Connects the zoom and the pan of the viewer (VIEW-020): Ctrl+scroll, a drag of the picture, and the scroll values
/// that keep the zoom center when the picture size changes. The view model decides each value.
fn bind_zoom(app: &Rc<App>) {
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
    let a = app.clone();
    scroll.connect_scroll(move |c, _, dy| {
        let ctrl = c
            .current_event_state()
            .contains(gdk::ModifierType::CONTROL_MASK);
        if current(&a).is_some_and(|m| m.viewer_scroll(dy, ctrl, view_size(&a.ui))) {
            a.ui.motion.end();
            glib::Propagation::Stop
        } else {
            glib::Propagation::Proceed
        }
    });
    app.ui.viewer_scroll.add_controller(scroll);
    let drag = gtk::GestureDrag::new();
    let start = Rc::new(StdCell::new((0.0, 0.0)));
    let (a, s) = (app.clone(), start.clone());
    drag.connect_drag_begin(move |_, _, _| {
        let (h, v) = adjustments(&a.ui);
        s.set((h.value(), v.value()));
    });
    let a = app.clone();
    drag.connect_drag_update(move |_, dx, dy| {
        if !current(&a).is_some_and(|m| m.viewer_pans()) {
            return;
        }
        let (h, v) = adjustments(&a.ui);
        let (sx, sy) = start.get();
        for (adj, s, d) in [(h, sx, dx), (v, sy, dy)] {
            adj.set_value(viewer::Zoom::drag(s, d, adj.upper(), adj.page_size()));
        }
    });
    app.ui.viewer_scroll.add_controller(drag);
    let (h, v) = adjustments(&app.ui);
    for (axis, adj) in [(0, h), (1, v)] {
        let a = app.clone();
        // A new picture size: the view model gives the value that keeps the center.
        adj.connect_changed(move |adj| {
            if let Some(m) = current(&a) {
                adj.set_value(m.viewer_scroll_value(axis, adj.upper(), adj.page_size()));
            }
        });
        let a = app.clone();
        adj.connect_value_changed(move |adj| {
            if let Some(m) = current(&a) {
                m.viewer_moved(axis, adj.value(), adj.upper(), adj.page_size());
            }
        });
    }
}

fn adjustments(ui: &Ui) -> (gtk::Adjustment, gtk::Adjustment) {
    (
        ui.viewer_scroll.hadjustment(),
        ui.viewer_scroll.vadjustment(),
    )
}

/// Copies the viewer state of `model` into the viewer widgets.
fn show_viewer(app: &App, model: &GridModel) {
    if current(app).as_ref() != Some(model) {
        // The handler of an old model after a library change: the new model owns the widgets.
        return;
    }
    let (open, panel, label, size) = (
        model.viewer_open(),
        model.viewer_panel(),
        model.viewer_label(),
        model.viewer_zoom_size(view_size(&app.ui)),
    );
    if !open {
        app.ui.motion.end();
    }
    show_picture(app, model);
    let picture = &app.ui.viewer_picture;
    match size {
        Some((w, h)) => picture.set_size_request(w.round() as i32, h.round() as i32),
        None => picture.set_size_request(-1, -1),
    }
    picture.update_property(&[gtk::accessible::Property::Label(&label)]);
    app.ui.viewer_panel.set_text(&panel);
    let message = model.viewer_message();
    app.ui.viewer_message.set_text(&message);
    app.ui.viewer_message.set_visible(!message.is_empty());
    show(app);
    if open {
        picture.grab_focus();
    } else {
        app.ui.grid_view.grab_focus();
    }
}

/// Gives the image of the viewer to its picture. Only a new image gets a new texture: a zoom keeps the texture, so the
/// GPU gets no second upload. In a transition, a picture that has an image keeps it until the end, because the upload of
/// a full image can take more than one frame.
fn show_picture(app: &App, model: &GridModel) {
    let (picture, generation) = (&app.ui.viewer_picture, model.viewer_image_generation());
    let waits = app.ui.motion.runs() && picture.paintable().is_some();
    if generation == app.shown.get() || waits {
        return;
    }
    let texture = model.viewer_image().map(|t| {
        gdk::MemoryTexture::new(
            t.width as i32,
            t.height as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &t.pixels,
            t.width as usize * 4,
        )
    });
    picture.set_paintable(texture.as_ref());
    app.shown.set(generation);
}

/// Shows the toast of a trash or a restore (LIB-012), with the Undo button when the view model gives one. The toast
/// shows text, not markup: a file name can have `<` or `&`.
fn show_toast(app: &App, model: &GridModel) {
    if current(app).as_ref() != Some(model) {
        return;
    }
    let toast = adw::Toast::new(&glib::markup_escape_text(&model.toast()));
    toast.set_timeout(10);
    if !model.toast_has_undo() && model.can_undo() {
        // The toast before has the Undo, and its Undo is still right. It shows again after this one.
        toast.set_priority(adw::ToastPriority::High);
    } else {
        app.toasts.take().iter().for_each(adw::Toast::dismiss);
    }
    if model.toast_has_undo() {
        toast.set_button_label(Some(vgrid::UNDO));
        toast.set_action_name(Some(&format!("win.{}", vgrid::UNDO_TRASH)));
    }
    app.toasts.borrow_mut().push(toast.clone());
    app.ui.toast_overlay.add_toast(toast);
    show(app);
}

/// The widgets of one cell of the library grid. Each live cell costs time in each layout, so a plain cell has only the
/// picture. A cell with a mark puts the picture into an overlay. The first layout makes hundreds of cells in one step
/// (PERF-007), and a `GtkBuilder` for each cell takes most of that time. Thus only the rare marks come from a template.
struct Cell {
    picture: Thumb,
    /// The accessible label of the picture.
    label: RefCell<String>,
    marks: OnceCell<Marks>,
}

/// The widgets of `grid-marks.blp`: the marks of a stack (VIEW-003) and of the cover of a burst (LIB-046).
struct Marks {
    /// Holds the picture and the marks while the cell has a mark.
    root: gtk::Overlay,
    stack: gtk::Image,
    burst: gtk::Image,
}

impl Marks {
    fn new() -> Self {
        let mb = gtk::Builder::from_resource(&format!("{RESOURCES}/grid-marks.ui"));
        let root = gtk::Overlay::new();
        let marks: gtk::Box = object(&mb, "marks");
        root.add_overlay(&marks);
        Self {
            root,
            stack: object(&mb, "stack_mark"),
            burst: object(&mb, "burst_mark"),
        }
    }
}

impl Cell {
    fn new() -> Self {
        Self {
            picture: Thumb::new(),
            label: RefCell::default(),
            marks: OnceCell::new(),
        }
    }

    /// Copies the values of `item` into the widgets of `li`.
    fn show(&self, li: &gtk::ListItem, item: &GridItem) {
        if item.stacked() || item.burst() {
            let m = self.marks.get_or_init(Marks::new);
            m.stack.set_visible(item.stacked());
            m.burst.set_visible(item.burst());
            if m.root.child().is_none() {
                li.set_child(gtk::Widget::NONE);
                m.root.set_child(Some(&self.picture));
                li.set_child(Some(&m.root));
            }
        } else {
            if let Some(m) = self.marks.get() {
                m.root.set_child(gtk::Widget::NONE);
            }
            if self.picture.parent().is_none() {
                li.set_child(Some(&self.picture));
            }
        }
        self.picture.show(item.thumb().as_ref());
        let label = item.label();
        if *self.label.borrow() != label {
            self.picture
                .update_property(&[gtk::accessible::Property::Label(&label)]);
            self.label.replace(label);
        }
    }
}

/// Copies the error, the operation and the library page into the widgets. The values are copied out before the
/// first GTK call.
fn show(app: &App) {
    let (error, operation) = {
        let w = app.main.borrow();
        let op = w.operation().map(|o| (o.label().to_owned(), o.fraction()));
        (w.error().cloned(), op)
    };
    let ui = &app.ui;
    ui.error_revealer.set_reveal_child(error.is_some());
    if let Some(e) = error {
        ui.error_what.set_text(&e.what);
        ui.error_action.set_text(&e.action);
        ui.error_action.set_visible(!e.action.is_empty());
    }
    ui.status_revealer.set_reveal_child(operation.is_some());
    if let Some((label, fraction)) = operation {
        ui.status_label.set_text(&label);
        match fraction {
            Some(f) => ui.status_progress.set_fraction(f),
            None => ui.status_progress.pulse(),
        }
    }
    let (items, viewing) = app
        .open
        .borrow()
        .as_ref()
        .map_or((0, false), |m| (m.n_items() as usize, m.viewer_open()));
    let child = match app.vault.closing() {
        true => "closing",
        false if app.vault.in_view() && items == 0 => "empty-lock",
        false => app.library.borrow().page().child(items, viewing),
    };
    ui.library.set_visible_child_name(child);
    set_actions(app);
}

/// Sets which actions on photos work. They work only on what the window shows: the grid or the viewer, with no dialog
/// over it. A key of an action that is off goes to the widget with the focus.
fn set_actions(app: &App) {
    let ui = &app.ui;
    let library = ui.stack.visible_child_name();
    let shows = |child| ui.library.visible_child_name().is_some_and(|c| c == child);
    let preferences = preferences::is_open(app);
    let shown = library.is_some_and(|p| p == vm::PAGES[0])
        && (shows("grid") || shows("viewer"))
        && !app.import_ui.is_open()
        && !app.vault.dialog_open()
        && !preferences;
    let model = current(app);
    let set = |name, on: &dyn Fn(&GridModel) -> bool| {
        let action = ui.window.lookup_action(name);
        if let Some(a) = action.and_downcast::<gio::SimpleAction>() {
            a.set_enabled(model.as_ref().is_some_and(on));
        }
    };
    let library = !app.vault.in_view();
    set(vgrid::TRASH, &|m| shown && library && !m.trash_runs());
    // The toast is over each page.
    set(vgrid::UNDO_TRASH, &|m| !preferences && m.can_undo());
    for (_, name, _) in viewer::ACTIONS {
        set(name, &|m| shown && m.viewer_actions_enabled());
    }
    vault::update_actions(app, shown);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    const UI: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/ui");

    /// The start check of the view model uses the minimum of the helpers.
    #[test]
    fn view_model_has_the_minimum_landlock_abi() {
        assert_eq!(vm::MIN_LANDLOCK_ABI, vernicia_proto::MIN_LANDLOCK_ABI);
    }

    #[test]
    fn app_id_is_valid_and_sets_the_resource_prefix() {
        assert!(gio::Application::id_is_valid(APP_ID), "{APP_ID}");
        assert_eq!(RESOURCES, format!("/{}", APP_ID.replace('.', "/")));
        let build = include_str!("../build.rs");
        assert!(
            build.contains(&format!("prefix=\\\"{RESOURCES}\\\"")),
            "build.rs does not use the prefix {RESOURCES}"
        );
    }

    #[test]
    fn page_look_has_the_ids_of_the_view_model() {
        let mut look: Vec<_> = PAGE_LOOK.iter().map(|l| l.0).collect();
        let mut ids = PAGES.to_vec();
        look.sort_unstable();
        ids.sort_unstable();
        assert_eq!(look, ids);
    }

    #[test]
    fn each_page_has_a_template() {
        for id in PAGES {
            let path = Path::new(UI).join(format!("pages/{id}.blp"));
            assert!(path.is_file(), "no template for {id}");
        }
    }

    /// Text scan of the Blueprint files: Blueprint writes an object as `Type id {`.
    fn has_object(blp: &str, id: &str) -> bool {
        blp.contains(&format!(" {id} {{"))
    }

    /// The ids that the glue reads from the builder `var` of `template`. Each must be an object of the template.
    fn check_ids(var: &str, template: &str, at_least: usize) {
        check_ids_in(include_str!("main.rs"), var, template, at_least);
    }

    fn check_ids_in(glue: &str, var: &str, template: &str, at_least: usize) {
        let ids: Vec<_> = glue
            .split(&format!("object(&{var}, \""))
            .skip(1)
            .map(|rest| &rest[..rest.find('"').expect("a closing quote")])
            .collect();
        assert!(ids.len() >= at_least, "the scan found only {ids:?}");
        for id in ids {
            assert!(
                has_object(template, id),
                "the template of {var} has no object {id}"
            );
        }
    }

    #[test]
    fn each_template_has_each_id_that_the_glue_reads() {
        check_ids("b", include_str!("ui/window.blp"), 8);
        check_ids("lb", include_str!("ui/pages/library.blp"), 6);
        check_ids("mb", include_str!("ui/grid-marks.blp"), 3);
        check_ids_in(
            include_str!("preferences.rs"),
            "pb",
            include_str!("ui/preferences.blp"),
            5,
        );
        check_ids_in(
            include_str!("vault.rs"),
            "vb",
            include_str!("ui/vault.blp"),
            32,
        );
        check_ids_in(
            include_str!("vault.rs"),
            "b",
            include_str!("ui/window.blp"),
            3,
        );
        check_ids_in(
            include_str!("import.rs"),
            "ib",
            include_str!("ui/import.blp"),
            4,
        );
        check_ids_in(
            include_str!("import.rs"),
            "rb",
            include_str!("ui/import-row.blp"),
            3,
        );
    }

    #[test]
    fn each_page_template_has_the_object_page_and_a_label() {
        let mut count = 0;
        for entry in std::fs::read_dir(Path::new(UI).join("pages")).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "blp") {
                let blp = std::fs::read_to_string(&path).unwrap();
                assert!(
                    has_object(&blp, "page"),
                    "{} has no object page",
                    path.display()
                );
                assert!(
                    blp.contains("accessibility {"),
                    "{} has no accessible label",
                    path.display()
                );
                count += 1;
            }
        }
        assert_eq!(count, PAGES.len());
    }

    /// A source that gives no data.
    #[cfg(feature = "uitest")]
    struct NoFiles;

    #[cfg(feature = "uitest")]
    impl vgrid::Source for NoFiles {
        fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
        fn thumb(
            &self,
            _: &vernicia_core::grid::FileRef,
            _: u32,
            _: vgrid::ThumbReply,
        ) -> Box<dyn FnOnce()> {
            Box::new(|| {})
        }
    }

    #[cfg(feature = "uitest")]
    use vernicia_viewmodel::{layout::Move, ruler::Kind};

    /// The three views of the grid (VIEW-008).
    #[cfg(feature = "uitest")]
    const VIEWS: [Option<Kind>; 3] = [None, Some(Kind::Month), Some(Kind::Day)];

    /// `n` items, 48 each day.
    #[cfg(feature = "uitest")]
    fn entries(n: i64) -> Vec<vernicia_core::grid::Entry> {
        let entry = |id| vernicia_core::grid::Entry {
            id,
            capture_ts: -id * 1800,
        };
        (0..n).map(entry).collect()
    }

    /// Runs the main loop until `done`.
    #[cfg(feature = "uitest")]
    fn wait(what: &str, done: &dyn Fn() -> bool) {
        let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while !done() {
            assert!(std::time::Instant::now() < end, "no {what}");
            glib::MainContext::default().iteration(false);
        }
    }

    /// IT-PERF-007, with no time: the first layout of the grid makes only the cells of the columns that fit, and the
    /// first frame has the right number of columns. GtkGridView makes 32 rows of `max-columns` cells in one step. The
    /// cases are an open library, and a first import into an empty library, each in a small and in a wide window. Run it
    /// with tools/test-ui.sh. The controls: the grid shows more than one column, and the wide window shows more.
    ///
    /// Then a live cell shows and loses its marks (VIEW-003, LIB-046). The other parts have their own functions. They are
    /// one test, because GTK runs in one thread only.
    #[cfg(feature = "uitest")]
    #[test]
    fn the_grid_widgets_lay_out_and_scroll() {
        assert!(
            std::env::var_os("VERNICIA_TEST_RUN").is_some(),
            "run this test through tools/test-ui.sh"
        );
        gio::resources_register_include!("vernicia.gresource").unwrap();
        let gapp = adw::Application::builder()
            .application_id(APP_ID)
            .resource_base_path(RESOURCES)
            .flags(gio::ApplicationFlags::NON_UNIQUE)
            .build();
        gapp.register(gio::Cancellable::NONE).unwrap();
        let mut columns = Vec::new();
        for (width, import) in [(960, false), (960, true), (1260, false), (1260, true)] {
            let app = new_window(&gapp);
            app.ui.window.set_default_size(width, 640);
            wait("window", &|| app.ui.window.width() >= width - 100);
            let grid = &app.ui.grid_view;
            let cells = || std::iter::successors(grid.first_child(), |c| c.next_sibling()).count();
            let model = GridModel::new(entries(if import { 0 } else { 3000 }), Rc::new(NoFiles));
            app.open.replace(Some(model.clone()));
            bind_grid(&app, &model);
            if import {
                assert_eq!(cells(), 0);
                model.reload(entries(3000));
            }
            let (made, max) = (cells(), grid.max_columns());
            app.ui.library.set_visible_child_name("grid");
            let frame = Rc::new(StdCell::new(false));
            let (f, g) = (frame.clone(), grid.clone());
            let clock = app.ui.window.frame_clock().unwrap();
            clock.connect_after_paint(move |_| f.set(f.get() || g.width() > 0));
            wait("frame with the grid", &|| frame.get());
            let cell = grid.first_child().unwrap();
            let cell = cell.measure(gtk::Orientation::Horizontal, -1).0;
            let fit = vgrid::columns(grid.width(), cell).unwrap() as u32;
            // The width of the window can give one column more than the grid view.
            assert!(
                (fit..=fit + 1).contains(&max),
                "{fit} columns fit, max-columns is {max} (width {width}, import {import})"
            );
            assert!(
                made <= (max * 32 + 1) as usize,
                "{made} cells for {max} columns (width {width}, import {import})"
            );
            assert_eq!(cells(), made, "the first layout changed the cells");
            // A live cell gets the marks of a stack and of a burst, and loses them.
            for (versions, frames, marks) in [(2, 3, 2), (1, 3, 1), (2, 0, 1), (1, 0, 0)] {
                let row = |id| vernicia_core::grid::Row {
                    id,
                    video: false,
                    versions,
                    frames,
                    file: None,
                };
                model.page_loaded(0, Some((0..128).map(row).collect()));
                let first = grid.first_child().unwrap();
                assert_eq!(shown::<gtk::Image>(&first), marks);
            }
            columns.push(fit);
            app.ui.window.destroy();
        }
        assert!(
            columns[0] > 1 && columns[0] == columns[1],
            "control: {columns:?} columns"
        );
        assert!(
            columns[2] > columns[0] && columns[2] == columns[3],
            "control: {columns:?} columns"
        );
        println!("columns {columns:?}");
        long_names_keep_the_width(&gapp);
        the_gaps_stay_equal_at_a_resize(&gapp);
        a_permanent_scrollbar_leaves_the_grid_at_rest(&gapp);
        the_wheel_glides(&gapp);
        the_ruler_scrolls(&gapp);
        a_new_order_keeps_the_place(&gapp);
        for split in [Kind::Month, Kind::Day] {
            a_view_with_sections_has_each_cell_in_its_place(&gapp, split);
        }
        a_picture_moves_between_its_cell_and_the_viewer(&gapp);
        the_view_changes_behind_the_viewer(&gapp);
        shift_goes_from_what_the_window_shows(&gapp);
        a_change_of_the_settings_is_safe(&gapp);
        // The next tests have the same X server. It has no window manager, so the place of the pointer can decide which
        // window has the focus. Xvfb starts with the pointer in the middle.
        input(640, 512, "abs");
    }

    /// A window that shows the grid with 3,000 items.
    #[cfg(feature = "uitest")]
    fn shown_grid(gapp: &adw::Application, width: i32) -> Rc<App> {
        shown_items(gapp, width, 3000)
    }

    #[cfg(feature = "uitest")]
    fn shown_items(gapp: &adw::Application, width: i32, items: i64) -> Rc<App> {
        shown_from(gapp, width, items, Rc::new(NoFiles))
    }

    #[cfg(feature = "uitest")]
    fn shown_from(
        gapp: &adw::Application,
        width: i32,
        items: i64,
        source: Rc<dyn vgrid::Source>,
    ) -> Rc<App> {
        let app = new_window(gapp);
        app.ui.window.set_default_size(width, 640);
        let model = GridModel::new(entries(items), source);
        app.open.replace(Some(model.clone()));
        bind_grid(&app, &model);
        app.ui.library.set_visible_child_name("grid");
        wait("grid", &|| {
            let v = app.ui.grid_scroll.vadjustment();
            app.ui.grid_view.width() > 0 && v.upper() > v.page_size()
        });
        app
    }

    /// VIEW-006: a library that just fits, with a scrollbar that takes room from the grid. GTK tries both widths in one
    /// layout, and one more column fits without the scrollbar. The columns stay the same then.
    #[cfg(feature = "uitest")]
    fn a_permanent_scrollbar_leaves_the_grid_at_rest(gapp: &adw::Application) {
        let settings = gtk::Settings::default().unwrap();
        settings.set_gtk_overlay_scrolling(false);
        for split in VIEWS {
            let app = shown_grid(gapp, 700);
            let (window, area, grid) = (&app.ui.window, &app.ui.grid_area, &app.ui.grid_view);
            let cell = grid.first_child().unwrap().height();
            area.set_split(split);
            let model = app.open.borrow().clone().unwrap();
            model.reload(entries(28));
            // The rows of 7 columns and the rows of 6 columns fit in the height. 6 columns have one row more.
            let rows = |columns| model.layout(columns, f64::from(cell)).height() as i32;
            assert_eq!(rows(6), rows(7) + cell, "control: {split:?}");
            let width = area.ruler().width() + 7 * cell + 4;
            let around = window.height() - area.height();
            let height = around + rows(6) + 4;
            // Without a window manager, the window is a little smaller than its default size.
            let (dw, dh) = window.default_size();
            let (dw, dh) = (dw - window.width(), dh - window.height());
            window.set_default_size(width + dw, height + dh);
            wait("size", &|| {
                (window.width(), window.height()) == (width, height)
            });
            wait("columns", &|| {
                grid.max_columns() == 7 && grid.width() == 7 * cell
            });
            assert_eq!(area.width(), width, "control: no scrollbar");
            let (frames, changes) = (Rc::new(StdCell::new(0)), Rc::new(StdCell::new(0)));
            let c = changes.clone();
            grid.connect_max_columns_notify(move |_| c.set(c.get() + 1));
            let f = frames.clone();
            window.add_tick_callback(move |w, _| {
                // Each frame has a layout of the area.
                f.set(f.get() + 1);
                w.queue_draw();
                glib::ControlFlow::Continue
            });
            for n in 1..=20 {
                area.queue_allocate();
                wait("frame", &|| frames.get() >= n * 2);
            }
            assert_eq!(changes.get(), 0, "changes of the columns at rest");
            window.destroy();
        }
        settings.set_gtk_overlay_scrolling(true);
    }

    /// VIEW-006: in each frame of a resize, each cell has its own fixed width and the two borders are equal.
    #[cfg(feature = "uitest")]
    fn the_gaps_stay_equal_at_a_resize(gapp: &adw::Application) {
        let app = shown_grid(gapp, 700);
        let (area, grid) = (app.ui.grid_area.clone(), app.ui.grid_view.clone());
        let ruler = area.ruler().width();
        assert!(ruler > 0);
        // The columns and the free width of each frame.
        let frames: Rc<RefCell<Vec<(i32, i32)>>> = Rc::default();
        let (f, a, g) = (frames.clone(), area.clone(), grid.clone());
        let clock = app.ui.window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| {
            let first = g.first_child().unwrap();
            let cell = first.measure(gtk::Orientation::Horizontal, -1).0;
            assert_eq!((first.width(), first.height()), (cell, cell));
            assert_eq!(g.width() % cell, 0, "a gap is wider");
            // The view model takes the height of a row from the size of a cell.
            let rows = 3000_u32.div_ceil((g.width() / cell) as u32);
            let upper = g.vadjustment().unwrap().upper();
            assert_eq!(upper, f64::from(rows * cell as u32), "the height of a row");
            let left = g.compute_bounds(&a).unwrap().x() as i32 - ruler;
            let right = a.width() - ruler - left - g.width();
            assert!((0..=1).contains(&(right - left)), "{left} and {right}");
            f.borrow_mut().push((g.width() / cell, left + right));
        });
        for width in (700..1200).step_by(37).chain((640..1200).rev().step_by(41)) {
            app.ui.window.set_default_size(width, 640);
            wait("resize", &|| (app.ui.window.width() - width).abs() < 40);
            // The columns come after the layout.
            wait("columns", &|| {
                Some(grid.max_columns()) == area.columns_in(area.width())
                    && frames
                        .borrow()
                        .last()
                        .is_some_and(|f| f.0 == grid.max_columns() as i32)
            });
        }
        let frames = frames.borrow();
        let most = |f: fn(&(i32, i32)) -> i32| frames.iter().map(f).max().unwrap();
        let least = frames.iter().map(|f| f.0).min().unwrap();
        assert!(most(|f| f.0) > least + 1, "control: other columns");
        assert!(most(|f| f.1) > 50, "control: the borders grow");
        app.ui.window.destroy();
    }

    /// VIEW-005: one notch of the wheel moves the grid over many frames by the step of GTK. Another scroll
    /// stops the glide. With no animations, the wheel moves at once.
    #[cfg(feature = "uitest")]
    fn the_wheel_glides(gapp: &adw::Application) {
        let app = shown_grid(gapp, 960);
        let adj = app.ui.grid_scroll.vadjustment();
        // The position in each frame that shows another one.
        let path: Rc<RefCell<Vec<i32>>> = Rc::default();
        let (p, a, last) = (path.clone(), adj.clone(), StdCell::new(0));
        let clock = app.ui.window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| {
            let v = a.value().round() as i32;
            if last.replace(v) != v {
                p.borrow_mut().push(v);
            }
        });
        let still = |frames: i32| {
            let left = Rc::new(StdCell::new(frames));
            let l = left.clone();
            app.ui.grid_view.add_tick_callback(move |_, _| {
                l.set(l.get() - 1);
                glib::ControlFlow::from(l.get() > 0)
            });
            wait("frames", &|| left.get() <= 0);
        };
        let step = adj.page_size().powf(2.0 / 3.0).round() as i32;
        notch_down();
        wait("notch", &|| adj.value().round() as i32 >= step - 2);
        still(5);
        let seen = path.take();
        assert!(seen.is_sorted() && seen.len() > 5, "{seen:?}");
        assert!(
            (seen[seen.len() - 1] - step).abs() <= 2,
            "{seen:?} to {step}"
        );

        notch_down();
        wait("glide", &|| path.borrow().len() > 1);
        adj.set_value(2000.0);
        still(10);
        assert!((adj.value() - 2000.0).abs() <= 2.0, "{}", adj.value());

        path.take();
        let settings = app.ui.window.settings();
        settings.set_gtk_enable_animations(false);
        notch_down();
        wait("step", &|| !path.borrow().is_empty());
        still(5);
        assert_eq!(path.borrow().len(), 1, "{:?}", path.borrow());
        settings.set_gtk_enable_animations(true);
        app.ui.window.destroy();
    }

    /// VIEW-007: a press of the ruler moves nothing. A drag to a label moves the grid to the date of the label, and the
    /// grid stays there after the release.
    #[cfg(feature = "uitest")]
    fn the_ruler_scrolls(gapp: &adw::Application) {
        let app = shown_grid(gapp, 960);
        let adj = app.ui.grid_scroll.vadjustment();
        let model = app.open.borrow().clone().unwrap();
        let area = app.ui.grid_area.clone();
        let ruler = area.ruler().clone();
        adj.set_value(4000.0);
        wait("position", &|| {
            model.ruler().is_some_and(|r| r.value > 3900.0)
        });
        let window = &app.ui.window;
        let zero = gtk::graphene::Point::new(0.0, 0.0);
        let at = ruler.compute_point(window, &zero).unwrap();
        let (dx, dy) = window.surface_transform();
        let (x, top) = (f64::from(at.x()) + dx + 10.0, f64::from(at.y()) + dy);
        let mouse = |y: f64, event: &'static str| input(x as i32, (top + y) as i32, event);
        let start = f64::from(ruler.height() / 2);
        let before = adj.value();

        mouse(start, "abs");
        mouse(start, "b1p");
        wait("axis", &|| ruler.marks().len() > 3);
        assert!(area.date_shown().is_some());
        mouse(start, "b1r");
        wait("rest", &|| ruler.marks().is_empty());
        assert_eq!(adj.value(), before, "a press alone");

        for up in [false, true] {
            mouse(start, "abs");
            mouse(start, "b1p");
            wait("axis", &|| ruler.marks().len() > 3);
            let marks = ruler.marks();
            let to = if up { marks[1] } else { marks[marks.len() - 2] };
            assert!((to.y - start).abs() > 30.0, "control: {marks:?}");
            let from = adj.value();
            mouse(to.y, "abs");
            wait("scroll", &|| (adj.value() - from).abs() > 200.0);
            let day = |d: vernicia_viewmodel::ruler::Date| (d.year, d.month, d.day);
            wait("date", &|| {
                model.ruler().is_some_and(|r| day(r.now) == day(to.date))
            });
            let (value, text) = (adj.value(), area.date_shown().unwrap());
            mouse(to.y, "b1r");
            wait("rest", &|| ruler.marks().is_empty());
            assert!(area.date_shown().is_none());
            assert_eq!(adj.value(), value, "the release moves nothing");
            let now = model.ruler().unwrap().now;
            let time = format!("{:02}:{:02}", now.hour, now.minute);
            assert!(text.contains(&time), "{text} and {now:?}");
        }
        app.ui.window.destroy();
    }

    /// VIEW-001, VIEW-002: after a trash, an undo and an import, the first full row in view stays at its place from the next
    /// frame on. The selection and the focus stay with their items. The library is so large that the product of a position
    /// and the count of items has more than 32 bits. Control: the items have other positions.
    #[cfg(feature = "uitest")]
    fn a_new_order_keeps_the_place(gapp: &adw::Application) {
        use vernicia_core::grid::Entry;
        const ITEMS: i64 = 500_000;
        let app = shown_items(gapp, 960, ITEMS);
        let (grid, adj) = (&app.ui.grid_view, app.ui.grid_scroll.vadjustment());
        let model = app.open.borrow().clone().unwrap();
        let selection = grid.model().and_downcast::<gtk::MultiSelection>();
        let selection = selection.unwrap();
        let cell = f64::from(grid.first_child().unwrap().height());
        let columns = (f64::from(grid.width()) / cell).round() as usize;
        assert!((2..20).contains(&columns), "{columns} columns");
        let frames = Rc::new(StdCell::new(0));
        // The scroll positions of the frames since the last new order.
        let path: Rc<RefCell<Vec<f64>>> = Rc::default();
        let (f, p, a) = (frames.clone(), path.clone(), adj.clone());
        let clock = app.ui.window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| {
            f.set(f.get() + 1);
            p.borrow_mut().push(a.value());
        });
        let still = || {
            let end = frames.get() + 5;
            wait("frames", &|| {
                grid.queue_draw();
                frames.get() >= end
            });
        };
        // The numbers below are for full rows.
        app.ui.grid_area.set_split(None);
        still();
        let first = |value: f64| (value / cell).ceil() as usize * columns;
        let focus = || {
            let cell_of = gtk::prelude::RootExt::focus(&app.ui.window)?;
            let at = cell_of.compute_bounds(grid)?;
            let row = ((f64::from(at.y()) + adj.value()) / cell).round() as usize;
            Some(row * columns + (f64::from(at.x()) / cell).round() as usize)
        };
        let all = entries(ITEMS);
        let without = |gone: &dyn Fn(usize) -> bool| -> Vec<Entry> {
            let left = all.iter().enumerate().filter(|(i, _)| !gone(*i));
            left.map(|(_, e)| *e).collect()
        };
        // `n` new items with an own id, `step` items from each other, from the position `from` on.
        let with = |from: usize, step: usize, n: usize| -> Vec<Entry> {
            let more = (0..n).map(|i| Entry {
                id: ITEMS + i as i64,
                capture_ts: all[from + i * step].capture_ts + 1,
            });
            let mut list: Vec<Entry> = all.iter().copied().chain(more).collect();
            list.sort_by_key(|e| (-e.capture_ts, e.id));
            list
        };
        let middle = 250_000 / columns * columns;
        let row = middle..middle + columns;
        let cases: [(&str, Vec<Entry>); 10] = [
            ("a trash far before", without(&|i| i == 0)),
            ("a trash of the first row", without(&|i| row.contains(&i))),
            ("a trash in the view", without(&|i| i == middle + 1)),
            (
                "a trash of rows in the view",
                without(&|i| (middle + 2 * columns..middle + 40 * columns).contains(&i)),
            ),
            ("a trash after the view", without(&|i| i > 499_000)),
            ("a trash at many places", without(&|i| i % 97 == 5)),
            ("an import before the view", with(100, 7, 1000)),
            ("an import after the view", with(400_000, 7, 1000)),
            ("an import between all items", with(0, 5, 99_999)),
            ("other covers of bursts", {
                let mut list = with(middle - 50, 9, 20);
                list.retain(|e| e.id % 1009 != 0);
                list
            }),
        ];
        for (what, other) in &cases {
            // The other order, and the first order again as after an undo.
            for (from, to) in [(&all, other), (other, &all)] {
                let what = format!("{what}, {} to {} items", from.len(), to.len());
                let start = from.partition_point(|e| e.capture_ts > all[middle].capture_ts);
                let start = start.div_ceil(columns) * columns;
                adj.set_value((start / columns) as f64 * cell - 50.0);
                still();
                assert_eq!(first(adj.value()), start, "{what}");
                // One item in view, and one that has no cell.
                let picked = [from[start + columns + 2], from[start + 5000]];
                selection.unselect_all();
                for e in picked {
                    let pos = from.iter().position(|f| *f == e).unwrap();
                    selection.select_item(pos as u32, false);
                }
                let focused = from[start + 2 * columns - 1];
                let at = (start + 2 * columns - 1) as u32;
                grid.scroll_to(at, gtk::ListScrollFlags::FOCUS, None);
                grid.grab_focus();
                still();
                assert_eq!(focus(), Some(at as usize), "{what}");
                assert_eq!(first(adj.value()), start, "{what}");

                path.take();
                model.reload(to.clone());
                still();
                let pos = |e: &Entry| to.iter().position(|t| t == e);
                // The first item of the row that is still there, or the next one.
                let kept = from[start..].iter().find_map(pos).unwrap();
                let now = kept / columns * columns;
                let path = path.take();
                assert!(
                    path.iter().all(|&v| first(v) == now),
                    "{what}: the first row is {}, not {now}. The frames: {path:?}",
                    first(adj.value())
                );
                let mut want: Vec<u32> = picked.iter().filter_map(pos).map(|p| p as u32).collect();
                want.sort_unstable();
                let selected = selection.selection();
                let have: Vec<u32> = (0..selected.size() as u32)
                    .map(|i| selected.nth(i))
                    .collect();
                assert_eq!(have, want, "{what}: the selection");
                assert_eq!(
                    app.ui.selection_label.text(),
                    selection_text(want.len() as u64)
                );
                if let Some(p) = pos(&focused) {
                    assert_eq!(focus(), Some(p), "{what}: the focus");
                }
            }
        }

        // Two orders before one layout, with a report of the view between them: both count.
        let start = 1000.0 * cell - 50.0;
        adj.set_value(start);
        still();
        let less = |n: usize| without(&|i| i < n * columns);
        model.reload(less(100));
        report_view(&app);
        model.reload(less(300));
        still();
        assert_eq!(adj.value(), start - 300.0 * cell, "two new orders");
        model.reload(all.clone());
        still();
        assert_eq!(adj.value(), start);

        // The viewer closes at a new order, also when nothing changed. The next Delete must find no item.
        for new in [all.clone(), less(1)] {
            selection.select_range(5, 10, true);
            model.open_viewer(20);
            model.reload(new);
            assert!(!model.viewer_open() && selection.selection().is_empty());
        }
        model.reload(all.clone());
        still();

        // The same order again: nothing changes.
        let before = (adj.value(), focus(), selection.selection().size());
        model.reload(all.clone());
        still();
        assert_eq!((adj.value(), focus(), selection.selection().size()), before);
        // The top stays the top: new photos show.
        adj.set_value(0.0);
        still();
        model.reload(with(0, 1, 30));
        still();
        assert_eq!(adj.value(), 0.0);
        model.reload(all.clone());
        still();

        // A glide ends near its place in the new order, and a pressed ruler lets the grid go.
        let ten_rows = without(&|i| i < 10 * columns);
        let start = 1000.0 * cell;
        let moved = start - 10.0 * cell;
        adj.set_value(start);
        still();
        notch_down();
        wait("glide", &|| adj.value() > start);
        model.reload(ten_rows.clone());
        still();
        let step = adj.page_size().powf(2.0 / 3.0);
        let range = moved..=moved + step + 2.0;
        assert!(
            range.contains(&adj.value()),
            "{} not in {range:?}",
            adj.value()
        );
        model.reload(all.clone());
        still();
        adj.set_value(start);
        still();
        let ruler = app.ui.grid_area.ruler();
        let zero = gtk::graphene::Point::new(0.0, 0.0);
        let at = ruler.compute_point(&app.ui.window, &zero).unwrap();
        let (dx, dy) = app.ui.window.surface_transform();
        let x = (f64::from(at.x()) + dx) as i32 + 10;
        let y = (f64::from(at.y()) + dy) as i32 + ruler.height() / 2;
        input(x, y, "abs");
        input(x, y, "b1p");
        wait("axis", &|| ruler.marks().len() > 3);
        model.reload(ten_rows);
        still();
        assert_eq!(adj.value(), moved);
        input(x, y + 60, "abs");
        wait("rest", &|| ruler.marks().is_empty());
        input(x, y + 60, "b1r");
        assert_eq!(adj.value(), moved, "the old axis moves nothing");
        app.ui.window.destroy();
        a_permanent_scrollbar_keeps_the_place(gapp);
    }

    /// VIEW-001: a new order keeps the place also with a scrollbar that takes the room of a column from the grid. GTK starts
    /// each layout with this scrollbar, so the first width of a layout already has the right columns.
    #[cfg(feature = "uitest")]
    fn a_permanent_scrollbar_keeps_the_place(gapp: &adw::Application) {
        let settings = gtk::Settings::default().unwrap();
        settings.set_gtk_overlay_scrolling(false);
        let app = shown_items(gapp, 700, 3000);
        let (window, area, grid) = (&app.ui.window, &app.ui.grid_area, &app.ui.grid_view);
        let model = app.open.borrow().clone().unwrap();
        let adj = app.ui.grid_scroll.vadjustment();
        let cell = grid.first_child().unwrap().height();
        let bar = app.ui.grid_scroll.width() - area.width();
        assert!(bar > 0, "control: the scrollbar takes no room");
        // Without the scrollbar, 7 columns fit. With it, 6 columns fit.
        let width = area.ruler().width() + 7 * cell + bar / 2;
        window.set_default_size(width + window.default_width() - window.width(), 640);
        let columns = || grid.width() / cell;
        wait("6 columns", &|| {
            app.ui.grid_scroll.width() == width && columns() == 6 && grid.max_columns() == 6
        });
        let frames = Rc::new(StdCell::new(0));
        let f = frames.clone();
        let clock = window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| f.set(f.get() + 1));
        let still = || {
            let end = frames.get() + 5;
            wait("frames", &|| {
                grid.queue_draw();
                frames.get() >= end
            });
        };
        // The numbers below are for full rows.
        app.ui.grid_area.set_split(None);
        still();
        let start = f64::from(200 * cell);
        for (less, value) in [(60, start - f64::from(10 * cell)), (0, start)] {
            if less > 0 {
                adj.set_value(start);
                still();
            }
            model.reload(entries(3000).split_off(less));
            still();
            assert_eq!(adj.value(), value, "without {less} items");
        }
        window.destroy();
        settings.set_gtk_overlay_scrolling(true);
    }

    /// VIEW-008: in a view with sections, each frame has each cell of the view in its place, with a large library: at rest, in a
    /// scroll, after a jump, a resize, a new order, a new view and a key. Only the cells near the view exist. The place
    /// of the first full row stays. Then the keys and the rubber band select the items at their places. Control: the
    /// places have gaps, and the frames show other places.
    #[cfg(feature = "uitest")]
    fn a_view_with_sections_has_each_cell_in_its_place(gapp: &adw::Application, split: Kind) {
        use vernicia_viewmodel::layout::Layout;
        const ITEMS: i64 = 500_000;
        let app = shown_items(gapp, 960, ITEMS);
        let (window, area) = (app.ui.window.clone(), app.ui.grid_area.clone());
        let (grid, adj) = (app.ui.grid_view.clone(), app.ui.grid_scroll.vadjustment());
        let model = app.open.borrow().clone().unwrap();
        let selection = grid.model().and_downcast::<gtk::MultiSelection>().unwrap();
        // The cells of the grid view that show: the position and the place from the top of the view.
        let shown = {
            let (grid, area) = (grid.clone(), area.clone());
            move || -> std::collections::HashMap<usize, (f32, f32)> {
                std::iter::successors(grid.first_child(), |c| c.next_sibling())
                    .filter(|c| c.is_child_visible())
                    .filter_map(|c| {
                        let pos = Thumb::of_cell(&c)?.position()? as usize;
                        let at = c.compute_bounds(&area)?;
                        Some((pos, (at.x(), at.y())))
                    })
                    .collect()
            }
        };
        let layout = move |m: &GridModel, g: &gtk::GridView| -> Layout {
            let cell = g.first_child().unwrap();
            let cell = cell.measure(gtk::Orientation::Horizontal, -1).0;
            m.layout((g.width() / cell) as usize, f64::from(cell))
        };
        // The scroll positions of the checked frames.
        let frames: Rc<RefCell<Vec<f64>>> = Rc::default();
        let check = Rc::new(StdCell::new(false));
        let (f, on, a, g, m) = (
            frames.clone(),
            check.clone(),
            adj.clone(),
            grid.clone(),
            model.clone(),
        );
        let (shown_now, left) = (shown.clone(), area.clone());
        let clock = window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| {
            f.borrow_mut().push(a.value());
            if !on.get() {
                return;
            }
            let (l, cells) = (layout(&m, &g), shown_now());
            let start = g.compute_bounds(&left).unwrap().x();
            for pos in l.between(a.value(), a.value() + a.page_size()) {
                let (y, column) = l.place(pos);
                let want = (
                    start + (column as f64 * l.row) as f32,
                    (y - a.value().trunc()) as f32,
                );
                assert_eq!(cells.get(&pos), Some(&want), "{pos} at {}", a.value());
            }
            let live = std::iter::successors(g.first_child(), |c| c.next_sibling()).count();
            // GTK keeps 30 rows of the most columns, which can be the ones of the frame before.
            assert!(live <= 34 * 6, "{live} live cells");
        });
        let still = |n: usize| {
            let end = frames.borrow().len() + n;
            wait("frames", &|| {
                grid.queue_draw();
                frames.borrow().len() >= end
            });
        };
        let places = layout;
        let layout = || places(&model, &grid);
        let top = || {
            let l = layout();
            l.first_full(adj.value())
        };

        assert!(!area.ruler().a_cut_text_stays_cut("2024"));

        // The first full row stays at a new view, and it comes back.
        area.set_split(None);
        still(3);
        adj.set_value(1_000_000.0);
        still(3);
        let before = top();
        area.set_split(Some(split));
        still(3);
        check.set(true);
        let l = layout();
        assert!(
            l.split == Some(split) && l.height() > ITEMS as f64 / l.columns as f64 * l.row + 1000.0
        );
        assert!(before.abs_diff(top()) < l.columns, "{before} {}", top());
        assert_eq!(adj.upper(), l.height());
        check.set(false);
        let before = top();
        let other = VIEWS[if split == Kind::Day { 1 } else { 2 }];
        let mut before = before;
        for view in [None, other, Some(split)] {
            area.set_split(view);
            still(3);
            assert!(
                before.abs_diff(top()) < l.columns,
                "{view:?} {before} {}",
                top()
            );
            before = top();
        }
        check.set(true);

        // The two ends, places between them, and small steps over the rows.
        for part in [0.0, 1.0, 0.31, 0.77] {
            adj.set_value(((adj.upper() - adj.page_size()) * part).round());
            still(2);
            let back = if part == 1.0 { -1.0 } else { 1.0 };
            for _ in 0..40 {
                adj.set_value(adj.value() + 23.4 * back);
                still(1);
            }
        }
        frames.take();
        notch_down();
        wait("glide", &|| frames.borrow().len() > 20);
        let path = frames.take();
        assert!(
            path.is_sorted() && path[0] < path[path.len() - 1],
            "{path:?}"
        );
        still(20);

        // A resize there and back keeps the first full row.
        let before = top();
        let width = window.width();
        for w in (width - 300..width).rev().step_by(43).chain([width]) {
            window.set_default_size(w, 640);
            wait("resize", &|| (window.width() - w).abs() < 40);
            wait("columns", &|| {
                Some(grid.max_columns()) == area.columns_in(area.width())
            });
            still(3);
            let l = layout();
            let now = l.first_full(adj.value());
            assert!(before.abs_diff(now) <= l.columns, "{before} {now} at {w}");
        }
        assert_eq!(top(), before);

        // The focus and the keys. GTK selects the first cell, and Shift takes all items up to the next one.
        let l = layout();
        let at = before + 2 * l.columns;
        let start = l.place(at).1;
        let at = at - start;
        area.focus_item(at as u32);
        grid.grab_focus();
        still(2);
        assert_eq!(area.focused(), Some(at as u32));
        let picked = || selection.selection();
        // The key codes of X: Down 116, Up 111, Next 117, End 115, Home 110, Shift 50.
        key(116, "click");
        wait("selection", &|| picked().size() == 1);
        assert_eq!(picked().nth(0), at as u32, "the first key selects the cell");
        let mut pos = at;
        for (code, to) in [(116, Move::Down), (117, Move::PageDown), (111, Move::Up)] {
            let next = l.go(pos, to, f64::from(area.height()));
            assert_ne!(next, pos);
            key(code, "click");
            wait("focus", &|| area.focused() == Some(next as u32));
            still(2);
            assert_eq!((picked().size(), picked().nth(0)), (1, next as u32));
            let y = l.place(next).0 - adj.value();
            assert!(y >= 0.0 && y + l.row <= adj.page_size(), "{to:?}: {y}");
            pos = next;
        }
        key(50, "press");
        key(116, "click");
        key(116, "click");
        key(50, "release");
        let end = l.go(l.go(pos, Move::Down, 0.0), Move::Down, 0.0);
        wait("three rows", &|| picked().size() == (end - pos + 1) as u64);
        for (code, end) in [(115, ITEMS as u32 - 1), (110, 0)] {
            key(code, "click");
            wait("end", &|| area.focused() == Some(end));
            still(2);
            assert!(shown().contains_key(&(end as usize)));
        }

        // The rubber band from the gap before a date to the second column of a row below.
        adj.set_value(3_000.0);
        still(3);
        let first = l.row_from(3_000.0 + 80.0);
        let below = l.row_from(l.place(first).0 + l.row);
        let zero = gtk::graphene::Point::new(0.0, 0.0);
        let zero = grid.compute_point(&window, &zero).unwrap();
        let (dx, dy) = window.surface_transform();
        let point = |x: f64, y: f64| {
            let x = f64::from(zero.x()) + dx + x;
            let y = f64::from(zero.y()) + dy + y - adj.value();
            (x as i32, y as i32)
        };
        let from = point(0.3 * l.row, l.place(first).0 + 0.5 * l.row);
        let to = point(1.5 * l.row, l.place(below).0 + 0.5 * l.row);
        let before = adj.value();
        input(from.0, from.1, "abs");
        input(from.0, from.1, "b1p");
        input(from.0 + 30, from.1 + 20, "abs");
        input(to.0, to.1, "abs");
        input(to.0, to.1, "b1r");
        let want = [first, first + 1, below, below + 1].map(|p| p as u32);
        let have = || {
            let s = picked();
            (0..s.size().min(9) as u32)
                .map(|i| s.nth(i))
                .collect::<Vec<_>>()
        };
        wait("band", &|| have() == want);
        assert_eq!(adj.value(), before);
        // A new order ends a rubber band: the pointer with its button down makes no new one.
        input(from.0, from.1, "abs");
        input(from.0, from.1, "b1p");
        input(from.0 + 30, from.1 + 20, "abs");
        wait("band", &|| area.has_band());
        model.reload(entries(ITEMS - 1));
        assert!(!area.has_band());
        input(to.0, to.1, "abs");
        still(3);
        assert!(!area.has_band());
        input(to.0, to.1, "b1r");
        still(3);
        assert_eq!(have(), want);

        // The ruler and a new order.
        let (value, kept) = (adj.value(), top());
        model.reload(entries(ITEMS).split_off(48));
        still(3);
        let less = l.place(kept).0 - layout().place(kept - 48).0;
        assert!(less >= 8.0 * l.row, "control: {less}");
        assert!(
            (value - adj.value() - less).abs() <= 1.0,
            "{value} {}",
            adj.value()
        );
        assert_eq!(have(), want.map(|p| p - 48));
        // Other columns and a new order before the same layout: the first full row stays.
        for view in [None, Some(split)] {
            area.set_split(view);
            check.set(view.is_some());
            model.reload(entries(ITEMS));
            still(3);
            adj.set_value(1_000_000.0);
            still(3);
            let item = top();
            let from = window.default_size().0;
            let columns = layout().columns;
            app.ui.library.set_visible_child_name("viewer");
            window.set_default_size(from - 300, 640);
            wait("resize", &|| window.width() < from - 200);
            // The order of a reload that closes the viewer. The photo with the focus goes too, far from the view.
            app.ui.library.set_visible_child_name("grid");
            grid.grab_focus();
            model.reload(entries(ITEMS).split_off(480));
            wait("columns", &|| {
                Some(grid.max_columns()) == area.columns_in(area.width())
            });
            still(3);
            let l = layout();
            assert!(l.columns < columns, "control: {} columns", l.columns);
            assert!(
                (item - 480).abs_diff(top()) <= columns,
                "{view:?}: {item} {}",
                top()
            );
            window.set_default_size(from, 640);
            wait("resize", &|| window.width() > from - 40);
            still(3);
        }
        area.set_split(Some(split));
        still(3);
        check.set(false);
        model.reload(Vec::new());
        still(3);
        model.reload(entries(100));
        check.set(true);
        still(3);
        assert_eq!(adj.value(), 0.0);
        assert!(top() == 0 && shown().contains_key(&0));
        window.destroy();
    }

    /// A source with a wide thumbnail for each item at once. It keeps the replies of the full images.
    #[cfg(feature = "uitest")]
    #[derive(Default)]
    struct Pictures(RefCell<Vec<vgrid::ThumbReply>>);

    #[cfg(feature = "uitest")]
    fn file_of(id: i64) -> Option<vernicia_core::grid::FileRef> {
        Some(vernicia_core::grid::FileRef {
            rel_path: format!("{id}.jpg").into(),
            sha256: [0; 32],
            size: 1,
            mtime_ns: 0,
        })
    }

    #[cfg(feature = "uitest")]
    impl vgrid::Source for Pictures {
        fn rows(&self, model: &GridModel, page: usize, ids: Vec<i64>) {
            let row = |id| vernicia_core::grid::Row {
                id,
                video: false,
                versions: 1,
                frames: 0,
                file: file_of(id),
            };
            let (model, rows) = (model.clone(), ids.into_iter().map(row).collect());
            glib::idle_add_local_once(move || model.page_loaded(page, Some(rows)));
        }
        fn thumb(
            &self,
            _: &vernicia_core::grid::FileRef,
            _: u32,
            reply: vgrid::ThumbReply,
        ) -> Box<dyn FnOnce()> {
            reply.send(Ok(vgrid::Thumb::new(30, 20, vec![200; 30 * 20 * 4])));
            Box::new(|| {})
        }
        fn details(&self, model: &GridModel, request: u64, id: i64) {
            let model = model.clone();
            let details = vernicia_core::item::Details {
                id,
                file: file_of(id),
                ..Default::default()
            };
            glib::idle_add_local_once(move || model.details_done(request, Some(details)));
        }
        fn full(
            &self,
            _: &vernicia_core::grid::FileRef,
            reply: vgrid::ThumbReply,
        ) -> Box<dyn FnOnce()> {
            self.0.borrow_mut().push(reply);
            Box::new(|| {})
        }
    }

    /// VIEW-024 and VIEW-025, in the three views of the grid: the page changes at once, and the picture moves in the frames
    /// after it: from its cell to the viewer, to the next one, and back to its cell, which the grid shows first. A new
    /// action ends the transition. A full image waits for the end. A key that stays down, the speed 0 and a desktop with
    /// no animations give no transition.
    #[cfg(feature = "uitest")]
    fn a_picture_moves_between_its_cell_and_the_viewer(gapp: &adw::Application) {
        use vernicia_core::settings::Transition;
        for split in VIEWS {
            let source = Rc::new(Pictures::default());
            let app = shown_from(gapp, 960, 100_000, source.clone());
            let (ui, motion) = (&app.ui, &app.ui.motion);
            let (adj, area) = (ui.grid_scroll.vadjustment(), &ui.grid_area);
            let model = app.open.borrow().clone().unwrap();
            // Longer than each choice, so that a slow machine also draws some frames of it.
            app.settings.borrow_mut().transition_ms = 1000;
            // The page of an open library.
            let settings = app.settings.borrow().clone();
            let _ = app.library.borrow_mut().opened("/".into(), &settings);
            let a = app.clone();
            model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
            area.set_split(split);
            // The place of the moving picture in each frame, and the count of all frames.
            let (path, frames) = (Rc::new(RefCell::new(Vec::new())), Rc::new(StdCell::new(0)));
            let (p, f, m) = (path.clone(), frames.clone(), motion.clone());
            let clock = ui.window.frame_clock().unwrap();
            clock.connect_after_paint(move |_| {
                f.set(f.get() + 1);
                p.borrow_mut().extend(m.drawn());
            });
            let still = |n: usize| {
                let end = frames.get() + n;
                wait("frames", &|| {
                    ui.window.queue_draw();
                    frames.get() >= end
                });
            };
            let ready = |pos: u32| {
                wait("thumbnail", &|| {
                    let item = model.item(pos).and_downcast::<GridItem>().unwrap();
                    !item.label().contains("loading")
                });
            };
            let act = |name: &str| ui.window.lookup_action(name).unwrap().activate(None);
            let open = |pos: u32| ui.grid_view.emit_by_name::<()>("activate", &[&pos]);
            let page = || ui.library.visible_child_name().unwrap();
            let near = |a: &gtk::graphene::Rect, b: &gtk::graphene::Rect, by: f32| {
                (a.x() - b.x()).abs() <= by
                    && (a.y() - b.y()).abs() <= by
                    && (a.width() - b.width()).abs() <= by
                    && (a.height() - b.height()).abs() <= by
            };
            let end = || {
                wait("end", &|| !motion.runs());
                assert_eq!(ui.viewer_picture.opacity(), 1.0);
                path.take()
            };

            // Open.
            let pos = 9;
            still(3);
            ready(pos);
            let cell = motion.cell(area, pos).unwrap();
            // As after a click: the next frame of the cell has another look.
            ui.grid_view.queue_draw();
            ui.grid_view.first_child().unwrap().queue_draw();
            open(pos);
            assert!(motion.has_page());
            assert!(page() == "viewer" && motion.runs());
            assert_eq!(ui.viewer_picture.opacity(), 0.0);
            wait("full image", &|| !source.0.borrow().is_empty());
            let full = vgrid::Thumb::new(60, 40, vec![100; 60 * 40 * 4]);
            source.0.take().pop().unwrap().send(Ok(full));
            wait("label", &|| model.viewer_label().contains("full image"));
            let width = || ui.viewer_picture.paintable().unwrap().intrinsic_width();
            assert_eq!((width(), motion.runs()), (30, true));
            let way = end();
            assert_eq!(width(), 60);
            assert!(way.len() >= 3, "{way:?}");
            let (first, last) = (&way[0], &way[way.len() - 1]);
            assert!(first.width() >= cell.width() && last.width() > 2.0 * first.width().min(200.0));
            assert!(way.is_sorted_by(|a, b| a.width() <= b.width()), "{way:?}");
            let shape = last.width() / last.height();
            assert!((shape - 1.5).abs() < 0.05, "{shape}");
            let place = *last;

            // Between two pictures, the grid does not show, so one of its views is enough.
            if split.is_none() {
                // The next picture comes from the right side, and the one before from the left side.
                for (name, side) in [("viewer-next", 1.0), ("viewer-previous", -1.0)] {
                    act(name);
                    assert!(motion.runs());
                    let way = end();
                    let from = side * (way[0].x() - place.x());
                    assert!(from > 5.0 && way.len() >= 3, "{name}: {way:?}");
                    assert!(near(&way[way.len() - 1], &place, 2.0), "{way:?} {place:?}");
                }
                app.settings.borrow_mut().transition = Transition::Fade;
                act("viewer-next");
                let way = end();
                assert!(
                    way.len() >= 3 && way.iter().all(|r| near(r, &place, 0.5)),
                    "{way:?}"
                );

                // Each action works at once, also in a transition.
                act("viewer-next");
                act("viewer-next");
                assert_eq!(model.viewer_pos(), Some(pos + 3));
                assert!(motion.runs());
                act("viewer-previous");
                act("viewer-close");
                assert!(page() == "grid" && motion.runs());
                open(pos);
                assert!(page() == "viewer" && motion.runs());
                end();

                // A key that stays down (the X server repeats it).
                gapp.set_accels_for_action("win.viewer-next", &["Right"]);
                key(114, "press");
                wait("repeat", &|| app.repeats.get());
                let from = model.viewer_pos();
                wait("steps", &|| {
                    assert!(!app.repeats.get() || !motion.runs());
                    model.viewer_pos() > from.map(|p| p + 3)
                });
                key(114, "release");
                wait("release", &|| !app.repeats.get());
                key(114, "click");
                wait("transition", &|| motion.runs());
                end();
            }

            // The cell is far from the view of the grid.
            act("viewer-close");
            end();
            open(pos);
            end();
            adj.set_value(400_000.0);
            act("viewer-close");
            assert!(page() == "grid" && motion.runs());
            let way = end();
            let cell = motion.cell(area, pos).unwrap();
            let view = area.compute_bounds(motion).unwrap();
            assert!(view.contains_rect(&cell), "{view:?} {cell:?}");
            assert!(
                way.len() >= 3 && near(&way[way.len() - 1], &cell, 12.0),
                "{way:?} {cell:?}"
            );
            assert!(way[0].width() > cell.width() + 20.0, "{way:?}");
            still(3);
            assert_eq!(area.focused(), Some(pos));

            // A new order ends it, and no transition starts with speed 0 and with no animations.
            open(pos);
            model.reload(entries(100_000).split_off(1));
            assert!(page() == "grid" && !motion.runs());
            still(3);
            let settings = gtk::Settings::default().unwrap();
            for (ms, animations) in [(0, true), (1000, false)] {
                app.settings.borrow_mut().transition_ms = ms;
                settings.set_gtk_enable_animations(animations);
                open(pos);
                assert!(page() == "viewer" && !motion.runs());
                act("viewer-next");
                assert!(!motion.runs());
                act("viewer-close");
                assert!(page() == "grid" && !motion.runs());
                assert_eq!(ui.viewer_picture.opacity(), 1.0);
            }
            settings.set_gtk_enable_animations(true);
            ui.window.destroy();
        }
    }

    /// VIEW-008 and VIEW-024: the view, or the width of the window, changes while the viewer is open. After the close, the
    /// full cell of the last picture is in view, with the new columns. Control: it was out of view.
    #[cfg(feature = "uitest")]
    fn the_view_changes_behind_the_viewer(gapp: &adw::Application) {
        let app = shown_from(gapp, 960, 100_000, Rc::new(Pictures::default()));
        let (ui, area) = (&app.ui, &app.ui.grid_area);
        let model = app.open.borrow().clone().unwrap();
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        app.settings.borrow_mut().transition_ms = 0;
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        let frames = Rc::new(StdCell::new(0));
        let f = frames.clone();
        let clock = ui.window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| f.set(f.get() + 1));
        let still = || {
            let end = frames.get() + 5;
            wait("frames", &|| {
                ui.window.queue_draw();
                frames.get() >= end
            });
        };
        let act = |name: &str| ui.window.lookup_action(name).unwrap().activate(None);
        let adj = ui.grid_scroll.vadjustment();
        let wide = ui.window.default_size().0;
        let [all, month, day] = VIEWS;
        for (before, after, narrow) in [
            (all, day, false),
            (day, all, false),
            (all, month, false),
            (month, all, false),
            (month, day, false),
            (day, month, false),
            (day, day, true),
            (month, month, true),
            (all, all, true),
            (all, day, true),
        ] {
            let what = format!("{before:?} {after:?} {narrow}");
            area.set_split(before);
            still();
            adj.set_value(200_000.0);
            still();
            let columns = area.columns_in(area.width()).unwrap() as usize;
            let l = model.layout(columns, f64::from(area.cell_size()));
            let pos = (l.first_full(200_000.0) + 1) as u32;
            ui.grid_view.emit_by_name::<()>("activate", &[&pos]);
            still();
            area.set_split(after);
            if narrow {
                ui.window.set_default_size(wide - 300, 640);
                wait("resize", &|| ui.window.width() < wide - 200);
            }
            // Far enough to be out of view.
            for _ in 0..60 {
                act("viewer-next");
            }
            still();
            act("viewer-close");
            still();
            let last = pos + 60;
            let cell = area.picture_at(last).unwrap();
            let height = area.height() as f32;
            assert!(
                cell.y() >= 0.0 && cell.y() + cell.height() <= height,
                "{what}: {cell:?} in {height}"
            );
            let size = area.cell_size();
            let columns = (ui.grid_view.width() / size) as usize;
            let l = model.layout(columns, f64::from(size));
            assert_eq!(l.split, after);
            let y = l.place(last as usize).0 - adj.value().trunc();
            assert!(
                (y as f32 + 2.0 - cell.y()).abs() < 1.0,
                "{what}: {y} {cell:?}"
            );
            let picked = ui.grid_view.model().unwrap().selection();
            assert_eq!((picked.size(), picked.nth(0)), (1, last), "{what}");
            assert_eq!(area.focused(), Some(last), "{what}");
            ui.window.set_default_size(wide, 640);
            wait("resize", &|| ui.window.width() > wide - 40);
        }
        // A change of the view and an import before the next layout: with another page in front, the import comes
        // first, and with the viewer, the change of the view comes first. Each of the two keeps the first full row,
        // so the row at the top has at most two rows between it and the one of before.
        const NEW: usize = 1000;
        let top = || {
            let columns = (ui.grid_view.width() / area.cell_size()) as usize;
            let l = model.layout(columns, f64::from(area.cell_size()));
            (l.first_full(adj.value()), columns)
        };
        for (before, after, viewer) in [
            (all, day, false),
            (day, all, false),
            (all, month, false),
            (month, all, false),
            (month, day, false),
            (day, month, false),
            (all, day, true),
            (day, all, true),
            (all, month, true),
            (month, all, true),
            (month, day, true),
            (day, month, true),
        ] {
            let what = format!("{before:?} {after:?}, viewer {viewer}");
            area.set_split(before);
            model.reload(entries(100_000).split_off(NEW));
            still();
            // The grid shows the cell with the focus when its page comes back.
            gtk::prelude::GtkWindowExt::set_focus(&ui.window, None::<&gtk::Widget>);
            adj.set_value(200_000.0);
            still();
            let (item, columns) = top();
            if viewer {
                ui.grid_view
                    .emit_by_name::<()>("activate", &[&(item as u32)]);
                still();
                area.set_split(after);
                model.reload(entries(100_000));
            } else {
                ui.library.set_visible_child_name("viewer");
                still();
                model.reload(entries(100_000));
                area.set_split(after);
                ui.library.set_visible_child_name("grid");
            }
            still();
            let now = top().0;
            assert!(
                (item + NEW).abs_diff(now) < 2 * columns,
                "{what}: {item} {now}"
            );
        }
        // After each change of the view, the gesture of the finger is still the last one that the grid view got.
        for split in [all, day, all, month, day, month, all] {
            area.set_split(split);
            let all = ui.grid_view.observe_controllers();
            let drags = all.iter::<gtk::glib::Object>().flatten();
            let mut drags = drags.filter_map(|c| c.downcast::<gtk::GestureDrag>().ok());
            assert!(drags.next().unwrap().is_touch_only(), "{split:?}");
            assert!(drags.any(|g| !g.is_touch_only()), "control: {split:?}");
        }
        // An item that opens with no selection of its own. Control: a selected item keeps the others.
        let s = ui.grid_view.model().unwrap();
        for (pos, others) in [(5u32, 2u64), (9, 0)] {
            s.select_item(3, true);
            s.select_range(4, 2, false);
            ui.grid_view.emit_by_name::<()>("activate", &[&pos]);
            ui.window
                .lookup_action("viewer-close")
                .unwrap()
                .activate(None);
            let picked = s.selection();
            assert!(picked.contains(pos), "{pos}");
            assert_eq!(picked.size(), 1 + others, "{pos}");
        }
        ui.window.destroy();
    }

    /// LIB-012: Shift with a key or a click makes a range from the item that the viewer showed last. With no selection, for
    /// example after a trash, it goes from the item with the focus, or it takes only the item of the click. Control: a
    /// range from a selected item still goes from this item, also after a new order.
    #[cfg(feature = "uitest")]
    fn shift_goes_from_what_the_window_shows(gapp: &adw::Application) {
        // The X key codes.
        const CTRL: i32 = 37;
        const SHIFT: i32 = 50;
        const HOME: i32 = 110;
        const RIGHT: i32 = 114;
        const DOWN: i32 = 116;
        const COMMA: i32 = 59;
        const SPACE: i32 = 65;
        const ITEMS: i64 = 20_000;
        let app = shown_from(gapp, 960, ITEMS, Rc::new(Pictures::default()));
        let (ui, area) = (&app.ui, &app.ui.grid_area);
        let model = app.open.borrow().clone().unwrap();
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        app.settings.borrow_mut().transition_ms = 0;
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        wait("active", &|| ui.window.is_active());
        let frames = Rc::new(StdCell::new(0));
        let f = frames.clone();
        let clock = ui.window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| f.set(f.get() + 1));
        let still = || {
            let end = frames.get() + 4;
            wait("frames", &|| {
                ui.window.queue_draw();
                frames.get() >= end
            });
        };
        let with = |held: &[i32], code: i32| {
            for h in held {
                key(*h, "press");
            }
            key(code, "click");
            for h in held {
                key(*h, "release");
            }
            still();
        };
        let picked = || {
            let s = ui.grid_view.model().unwrap().selection();
            // The first ones and the count: a range can be long.
            let first: Vec<_> = (0..s.size().min(20) as u32).map(|i| s.nth(i)).collect();
            (first, s.size())
        };
        let range = |a: u32, b: u32| ((a..=b).take(20).collect::<Vec<_>>(), u64::from(b - a + 1));
        let act = |name: &str| ui.window.lookup_action(name).unwrap().activate(None);
        // The middle of the cell of the item at `pos` on the screen.
        let point = |pos: u32| {
            let cell = area.picture_at(pos).unwrap();
            let zero = gtk::graphene::Point::new(0.0, 0.0);
            let zero = area.compute_point(&ui.window, &zero).unwrap();
            let (dx, dy) = ui.window.surface_transform();
            let x = f64::from(zero.x() + cell.x() + cell.width() / 2.0) + dx;
            let y = f64::from(zero.y() + cell.y() + cell.height() / 2.0) + dy;
            (x as i32, y as i32)
        };
        let click = |held: &[i32], pos: u32| {
            let (x, y) = point(pos);
            input(x, y, "abs");
            for h in held {
                key(*h, "press");
            }
            input(x, y, "b1c");
            for h in held {
                key(*h, "release");
            }
            still();
        };
        // The first item is selected, and the focus is some rows below it.
        let far = || {
            model.reload(entries(ITEMS));
            ui.grid_view.grab_focus();
            still();
            with(&[], HOME);
            assert_eq!(picked(), range(0, 0));
            for _ in 0..3 {
                with(&[CTRL], DOWN);
            }
            assert_eq!(picked(), range(0, 0));
            assert!(area.focused().unwrap() > 9);
        };
        let trash = || {
            let moved = vernicia_core::item::Moved {
                done: vec![0],
                failed: Vec::new(),
            };
            model.trash_done(false, Ok(moved), Some(entries(ITEMS).split_off(1)));
            still();
            assert_eq!(picked().1, 0);
        };
        for split in VIEWS {
            area.set_split(split);
            let view = |next: usize| {
                model.reload(entries(ITEMS));
                ui.grid_view.grab_focus();
                still();
                with(&[], HOME);
                with(&[], 36);
                assert!(model.viewer_open());
                for _ in 0..next {
                    act("viewer-next");
                }
            };
            let close = || {
                view(40);
                act("viewer-close");
                still();
                assert_eq!(picked(), range(40, 40), "{split:?}");
                assert_eq!(area.focused(), Some(40), "{split:?}");
            };
            for held in [&[SHIFT][..], &[CTRL, SHIFT]] {
                close();
                with(held, DOWN);
                let to = area.focused().unwrap();
                assert!(to > 40);
                assert_eq!(
                    picked(),
                    range(40, to),
                    "{split:?} {held:?}: a close, a key"
                );
                close();
                click(held, 41);
                assert_eq!(
                    picked(),
                    range(40, 41),
                    "{split:?} {held:?}: a close, a click"
                );
            }

            far();
            trash();
            let from = area.focused().unwrap();
            with(&[SHIFT], DOWN);
            assert_eq!(picked(), range(from, from), "{split:?}: a trash, a key");
            with(&[SHIFT], DOWN);
            let to = area.focused().unwrap();
            assert!(to > from);
            assert_eq!(picked(), range(from, to), "{split:?}: a trash, two keys");
            far();
            trash();
            let at = area.focused().unwrap() + 1;
            click(&[SHIFT], at);
            assert_eq!(picked(), range(at, at), "{split:?}: a trash, a click");

            // The trash of the only selected item far below the first row: the next item gets the focus, no item is
            // selected, and the view stays. This is also true for a trash from the viewer and with this item out of
            // view. Then, and also after an undo, End and the page keys go from the item with the focus, and a range
            // with Shift starts at it.
            let l = model.layout(
                ui.grid_view.max_columns() as usize,
                f64::from(area.cell_size()),
            );
            let adj = ui.grid_scroll.vadjustment();
            let y = l.place(3000).0;
            let trash_one = |what: &str, value: f64| {
                model.reload(entries(ITEMS));
                adj.set_value(y);
                area.focus_item(3000);
                area.select_only(3000);
                still();
                if what == "viewer" {
                    ui.grid_view.emit_by_name::<()>("activate", &[&3000u32]);
                    still();
                } else if value != y {
                    adj.set_value(value);
                    still();
                }
                let before = adj.value();
                let moved = vernicia_core::item::Moved {
                    done: vec![3000],
                    failed: Vec::new(),
                };
                let mut left = entries(ITEMS);
                left.remove(3000);
                model.trash_done(false, Ok(moved), Some(left));
                still();
                assert_eq!(
                    (picked().1, area.focused()),
                    (0, Some(3000)),
                    "{split:?} {what}"
                );
                assert_eq!(adj.value(), before, "{split:?} {what}");
            };
            trash_one("viewer", y);
            trash_one("out of view", 1000.0);
            // A trash of the first items, many, the last one and all, and its undo: no item is selected. This is also
            // true when another page shows, and the focus stays in this page.
            let n = ITEMS as usize;
            let act_page = |id: &str| {
                let page = ui.window.lookup_action(vm::SHOW_PAGE).unwrap();
                page.activate(Some(&id.to_variant()));
            };
            for (gone, page) in [
                (0..1, "library"),
                (3000..3100, "library"),
                (n - 1..n, "library"),
                (0..n, "library"),
                (3000..3001, "map"),
                (3000..3001, "map, Tab"),
            ] {
                let what = format!("{split:?} {gone:?} {page}");
                model.reload(entries(ITEMS));
                adj.set_value(l.place(gone.start).0);
                area.focus_item(gone.start as u32);
                let all = gtk::Bitset::new_range(gone.start as u32, gone.len() as u32);
                ui.grid_view.model().unwrap().set_selection(&all, &all);
                still();
                assert_eq!(picked().1, gone.len() as u64, "{what}");
                let other = page != "library";
                if other {
                    act_page("map");
                }
                if page == "map, Tab" {
                    ui.stack.child_focus(gtk::DirectionType::TabForward);
                }
                still();
                let focus = gtk::prelude::GtkWindowExt::focus(&ui.window);
                let done: Vec<i64> = gone.clone().map(|id| id as i64).collect();
                let moved = |done: &Vec<i64>| {
                    Ok(vernicia_core::item::Moved {
                        done: done.clone(),
                        failed: Vec::new(),
                    })
                };
                let mut left = entries(ITEMS);
                left.drain(gone.clone());
                let next = gone.start.min(left.len().saturating_sub(1)) as u32;
                let next = (!left.is_empty()).then_some(next);
                model.trash_done(false, moved(&done), Some(left));
                still();
                assert_eq!(picked().1, 0, "{what}: trash");
                if other {
                    assert_eq!(
                        gtk::prelude::GtkWindowExt::focus(&ui.window),
                        focus,
                        "{what}"
                    );
                } else {
                    assert_eq!(area.focused(), next, "{what}");
                }
                model.trash_done(true, moved(&done), Some(entries(ITEMS)));
                still();
                assert_eq!(picked().1, 0, "{what}: undo");
                if other {
                    assert_eq!(
                        gtk::prelude::GtkWindowExt::focus(&ui.window),
                        focus,
                        "{what}"
                    );
                    act_page("library");
                    still();
                    assert_eq!(picked().1, 0, "{what}: back");
                    ui.grid_view.grab_focus();
                }
            }
            // A trash, a trash from the viewer and an import that end while another page shows: the place and the
            // focus stay. Control: the focus and the view went to the first item.
            const NEW: usize = 1000;
            for what in ["trash", "viewer", "import"] {
                let new = if what == "import" { NEW } else { 0 };
                model.reload(entries(ITEMS).split_off(new));
                adj.set_value(y);
                area.focus_item(3000);
                area.select_only(3000);
                still();
                if what == "viewer" {
                    ui.grid_view.emit_by_name::<()>("activate", &[&3000u32]);
                    still();
                }
                let top = || model.layout(l.columns, l.row).first_full(adj.value());
                let (value, item) = (adj.value(), top());
                act_page("map");
                still();
                if what == "import" {
                    model.reload(entries(ITEMS));
                } else {
                    let moved = vernicia_core::item::Moved {
                        done: vec![3000],
                        failed: Vec::new(),
                    };
                    let mut left = entries(ITEMS);
                    left.remove(3000);
                    model.trash_done(false, Ok(moved), Some(left));
                }
                still();
                act_page("library");
                still();
                let what = format!("{split:?} {what} behind another page");
                assert_eq!(area.focused(), Some((3000 + new) as u32), "{what}");
                assert!((item + new).abs_diff(top()) < 2 * l.columns, "{what}");
                if new == 0 {
                    assert_eq!(adj.value(), value, "{what}");
                }
            }
            // Tab goes in and out of the grid in one step, to the item with the focus. Control: it went to the next
            // item.
            const TAB: i32 = 23;
            model.reload(entries(ITEMS));
            adj.set_value(y);
            ui.grid_view.grab_focus();
            area.focus_item(3000);
            still();
            let value = adj.value();
            for (held, item) in [
                (&[][..], None),
                (&[SHIFT], Some(3000)),
                (&[SHIFT], None),
                (&[], Some(3000)),
                (&[SHIFT], None),
            ] {
                with(held, TAB);
                assert_eq!(area.focused(), item, "{split:?} {held:?} Tab");
                assert_eq!(adj.value(), value, "{split:?} {held:?} Tab");
            }
            // When no item had the focus, Tab goes to the first full row in view.
            let before = gtk::prelude::GtkWindowExt::focus(&ui.window).unwrap();
            model.reload(Vec::new());
            still();
            model.reload(entries(ITEMS));
            still();
            before.grab_focus();
            adj.set_value(y + 30.0);
            still();
            let value = adj.value();
            let row = model.layout(l.columns, l.row).first_full(value) as u32;
            with(&[], TAB);
            assert_eq!(
                (area.focused(), adj.value()),
                (Some(row), value),
                "{split:?}"
            );
            assert_eq!(picked().1, 0, "{split:?}");
            for (code, to) in [
                (115, Move::Last),
                (117, Move::PageDown),
                (112, Move::PageUp),
            ] {
                for held in [&[][..], &[CTRL], &[SHIFT], &[CTRL, SHIFT]] {
                    for undo in [false, true] {
                        let what = format!("{split:?} {held:?} {to:?}, undo {undo}");
                        trash_one(&what, y);
                        if undo {
                            model.reload(entries(ITEMS));
                            still();
                            assert_eq!(picked().1, 0, "{what}");
                        }
                        let from = area.focused().unwrap();
                        with(held, code);
                        let now = area.focused().unwrap();
                        let way = l.place(now as usize).0 - l.place(from as usize).0;
                        match to {
                            Move::Last => assert_eq!(now + 1, model.n_items(), "{what}"),
                            Move::PageDown => assert!(way > l.row, "{what}: {way}"),
                            _ => assert!(way < -l.row, "{what}: {way}"),
                        }
                        let want = match held {
                            [] => range(now, now),
                            [SHIFT] => range(from.min(now), from.max(now)),
                            // GTK: Ctrl and Shift give the range the state of its start, which is not selected.
                            _ => (Vec::new(), 0),
                        };
                        assert_eq!(picked(), want, "{what}");
                    }
                }
            }

            // The selected item goes with a new order.
            far();
            model.reload(entries(ITEMS).split_off(1));
            still();
            let from = area.focused().unwrap();
            with(&[SHIFT], DOWN);
            assert_eq!(picked(), range(from, from), "{split:?}: a new order");
            // The new order closes the viewer.
            view(40);
            model.reload(entries(ITEMS).split_off(1));
            still();
            assert_eq!(picked().1, 0);
            let from = area.focused().unwrap();
            with(&[SHIFT], DOWN);
            assert_eq!(
                picked(),
                range(from, from),
                "{split:?}: an order in the viewer"
            );
            // Control: the selected item stays, and the range goes from it.
            far();
            with(&[], HOME);
            with(&[], RIGHT);
            for _ in 0..2 {
                with(&[CTRL], DOWN);
            }
            model.reload(entries(ITEMS).split_off(1));
            still();
            assert_eq!(picked(), range(0, 0));
            with(&[SHIFT], DOWN);
            assert_eq!(picked(), range(0, area.focused().unwrap()), "{split:?}");
            // Another view, a new order and Home, all before the next frame: the grid follows the next scroll.
            for to in VIEWS {
                area.set_split(split);
                model.reload(entries(ITEMS).split_off(1));
                ui.grid_view.grab_focus();
                still();
                area.set_split(to);
                model.reload(entries(ITEMS));
                ui.grid_view.grab_focus();
                with(&[], HOME);
                adj.set_value(200_000.0);
                still();
                let cells = std::iter::successors(ui.grid_view.first_child(), |c| c.next_sibling());
                let shown = cells.filter(|c| c.is_child_visible()).count();
                assert!(shown >= 30, "{split:?} {to:?}: {shown}");
                adj.set_value(100_000.0);
                still();
            }
        }

        // The rule: after each way to select, and after each change behind it, a key or a click with Shift takes only items in view.
        // The item with the focus and the start of the last range are far away before.
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum By {
            Click,
            Key,
            Band,
            /// In a view with sections, the rubber band starts in the gap above an item: a press there gives the focus to no
            /// item.
            Gap,
            Viewer,
        }
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Then {
            Nothing,
            Trash,
            Undo,
            Import,
            View,
            Unselect,
            Dialog,
            Library,
        }
        use {By as W, Then as T};
        let cases = [W::Click, W::Key, W::Band, W::Gap, W::Viewer].map(|w| (w, T::Nothing));
        let after = [
            T::Trash,
            T::Undo,
            T::Import,
            T::View,
            T::Unselect,
            T::Dialog,
            T::Library,
        ];
        let cases = cases.into_iter().chain(after.map(|t| (W::Gap, t)));
        let first = model;
        let settings_open = ui.window.lookup_action(vm::PREFERENCES).unwrap();
        let adj = ui.grid_scroll.vadjustment();
        for ((by, then), split, code) in cases.flat_map(|c| {
            VIEWS
                .into_iter()
                .flat_map(move |d| [Some(DOWN), Some(SPACE), None].map(|k| (c, d, k)))
        }) {
            let what = format!("{by:?}, {then:?}, {split:?}, key {code:?}");
            area.set_split(split);
            let mut model = first.clone();
            model.reload(entries(ITEMS));
            ui.grid_view.grab_focus();
            still();
            // Home goes to the first item, also when the item with the focus is not selected.
            with(&[], HOME);
            assert_eq!((picked(), area.focused()), (range(0, 0), Some(0)), "{what}");
            let l = model.layout(
                ui.grid_view.max_columns() as usize,
                f64::from(area.cell_size()),
            );
            // An item with a gap above it, when the view has gaps.
            let half = ITEMS as usize / 2;
            let y = |pos| l.place(pos).0;
            let gap = (half..ITEMS as usize).find(|&p| y(p) > y(p - 1) + l.row);
            assert_eq!(gap.is_some(), split.is_some(), "control: {what}");
            let row = y(gap.unwrap_or(half));
            let from = l.first_full(row) as u32;
            adj.set_value(row - l.row);
            still();
            let view = adj.value();
            match by {
                W::Click => click(&[], from + 1),
                W::Key => {
                    click(&[], from);
                    with(&[], RIGHT);
                }
                W::Band | W::Gap => {
                    let ((x, y), end) = (point(from + 1), point(from + 2));
                    let gap = split.is_some() && by == W::Gap;
                    let y = y - if gap { (l.row / 2.0) as i32 + 4 } else { 0 };
                    input(x, y, "abs");
                    input(x, y, "b1p");
                    input(x + 30, y + 5, "abs");
                    input(end.0, end.1, "abs");
                    still();
                    input(end.0, end.1, "b1r");
                    still();
                    assert_eq!(picked(), range(from + 1, from + 2), "{what}");
                }
                W::Viewer => {
                    ui.grid_view.emit_by_name::<()>("activate", &[&from]);
                    act("viewer-next");
                    act("viewer-close");
                    still();
                }
            }
            assert_eq!(adj.value(), view, "{what}");
            let without = |gone: std::ops::Range<usize>| {
                let mut all = entries(ITEMS);
                all.drain(gone);
                all
            };
            let two = from as usize + 1..from as usize + 3;
            match then {
                T::Nothing => {}
                T::Trash | T::Undo => {
                    let done = vec![0, 1];
                    let moved = vernicia_core::item::Moved {
                        done,
                        failed: Vec::new(),
                    };
                    model.trash_done(false, Ok(moved), Some(without(two)));
                    if then == T::Undo {
                        still();
                        model.reload(entries(ITEMS));
                    }
                }
                T::Import => {
                    model.reload(without(0..1));
                    still();
                    model.reload(entries(ITEMS));
                }
                // The keys and the click go to both other views.
                T::View => {
                    let now = VIEWS.iter().position(|v| *v == split).unwrap();
                    let by = 1 + usize::from(code == Some(SPACE));
                    area.set_split(VIEWS[(now + by) % 3]);
                }
                T::Unselect => with(&[CTRL, SHIFT], 38),
                T::Dialog => {
                    // The test application has no shortcuts, but the grid gets the key.
                    with(&[CTRL], COMMA);
                    settings_open.activate(None);
                    wait("dialog", &|| !ui.window.is_active());
                    app.preferences.upgrade().unwrap().close();
                    wait("close", &|| !preferences::is_open(&app));
                }
                T::Library => {
                    model = GridModel::new(entries(ITEMS), Rc::new(Pictures::default()));
                    app.open.replace(Some(model.clone()));
                    bind_grid(&app, &model);
                    still();
                    ui.grid_view.grab_focus();
                }
            }
            still();
            let shown = |pos: u32| {
                let cell = area.picture_at(pos).unwrap();
                cell.y() + cell.height() > 0.0 && cell.y() < area.height() as f32
            };
            let selection = || ui.grid_view.model().unwrap().selection().copy();
            let before = selection();
            match code {
                Some(code) => with(&[SHIFT], code),
                None => {
                    let at = (from + 3..from + 40).find(|p| shown(*p));
                    let at = at.unwrap_or_else(|| (0..40).find(|p| shown(*p)).unwrap());
                    click(&[SHIFT], at);
                }
            }
            let s = selection();
            match code {
                // It changes the item with the focus only.
                Some(SPACE) => {
                    before.difference(&s);
                    assert_eq!(before.size(), 1, "{what}");
                    assert!(shown(before.nth(0)), "{what}: {}", before.nth(0));
                }
                _ => {
                    assert!(!s.is_empty(), "{what}");
                    let ends = (s.minimum(), s.maximum());
                    assert!(shown(ends.0) && shown(ends.1), "{what}: {ends:?}");
                    assert_eq!(s.size(), u64::from(ends.1 - ends.0 + 1), "{what}");
                    if then == T::Nothing {
                        assert_eq!(ends.0, from + 1, "{what}");
                    }
                }
            }
            if then == T::Library {
                app.open.replace(Some(first.clone()));
                bind_grid(&app, &first);
            }
        }
        input(640, 512, "abs");
        ui.window.destroy();
    }

    /// SET-007: a damaged settings file stays under another name at the first save, and the user gets its name. The
    /// program waits for a save. The dialog opens one time, and the actions on photos are off behind it.
    #[cfg(feature = "uitest")]
    fn a_change_of_the_settings_is_safe(gapp: &adw::Application) {
        let path = settings::path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "library_folder = \"/photos").unwrap();
        let app = shown_from(gapp, 960, 100, Rc::new(Pictures::default()));
        assert!(app.lost_settings.get());
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        app.main.borrow_mut().dismiss_error();
        assert!(app.main.borrow().error().is_none());

        let idle = close::work();
        for ms in [120, 250] {
            app.settings.borrow_mut().transition_ms = ms;
            preferences::save(&app);
            assert_eq!(close::work(), idle + 1);
        }
        wait("save", &|| close::work() == idle);
        assert_eq!(settings::load(&path).settings.transition_ms, 250);
        let old = path.with_file_name("settings.toml.old-1");
        let kept = std::fs::read_to_string(&old).unwrap();
        assert_eq!(kept, "library_folder = \"/photos");
        let error = app.main.borrow().error().cloned().unwrap();
        assert!(error.what.contains("settings.toml.old-1"), "{error:?}");
        assert!(!path.with_file_name("settings.toml.old-2").exists());

        let on = |name: &str| app.ui.window.lookup_action(name).unwrap().is_enabled();
        set_actions(&app);
        assert!(on("trash"));
        let open = app.ui.window.lookup_action(vm::PREFERENCES).unwrap();
        let count = || gtk::Window::list_toplevels().len();
        let windows = count();
        open.activate(None);
        open.activate(None);
        assert_eq!(count(), windows + 1);
        assert!(!on("trash"));
        app.preferences.upgrade().unwrap().close();
        wait("close", &|| on("trash"));
        open.activate(None);
        assert!(preferences::is_open(&app));

        // A new window during the save of the window before has its values, and its own change comes last. Control: the
        // file has the old value then.
        app.settings.borrow_mut().transition_ms = 120;
        app.lost_settings.set(true);
        preferences::save(&app);
        assert_eq!(settings::load(&path).settings.transition_ms, 250);
        app.ui.window.destroy();
        let next = new_window(gapp);
        assert_eq!(next.settings.borrow().transition_ms, 120);
        assert!(next.lost_settings.get());
        next.settings.borrow_mut().transition_ms = 0;
        preferences::save(&next);
        wait("save", &|| preferences::saves().is_none());
        assert_eq!(settings::load(&path).settings.transition_ms, 0);
        assert!(!next.lost_settings.get());
        // The window of the save has gone, so its message goes to the new one.
        let error = next.main.borrow().error().cloned().unwrap();
        assert!(error.what.contains("settings.toml.old-2"), "{error:?}");
        // One save kept the file, and the save after it did not.
        assert!(path.with_file_name("settings.toml.old-2").exists());
        assert!(!path.with_file_name("settings.toml.old-3").exists());
        next.ui.window.destroy();
    }

    /// Sends a key through the X server.
    #[cfg(feature = "uitest")]
    fn key(code: i32, what: &'static str) {
        use atspi::proxy::device_event_controller::KeySynthType as K;
        let kind = match what {
            "press" => K::Press,
            "release" => K::Release,
            _ => K::Pressrelease,
        };
        let input = std::thread::spawn(move || {
            atspi::zbus::block_on(async {
                let a11y = atspi::AccessibilityConnection::new().await.unwrap();
                let input = atspi::proxy::device_event_controller::DeviceEventControllerProxy::new(
                    a11y.connection(),
                );
                let input = input.await.unwrap();
                input.generate_keyboard_event(code, "", kind).await.unwrap();
            });
        });
        wait("key", &|| input.is_finished());
        input.join().unwrap();
    }

    /// Turns the wheel by one notch over the middle of the window.
    #[cfg(feature = "uitest")]
    fn notch_down() {
        input(400, 300, "abs");
        input(400, 300, "b5c");
    }

    /// Sends an event of the mouse through the X server.
    #[cfg(feature = "uitest")]
    fn input(x: i32, y: i32, event: &'static str) {
        let input = std::thread::spawn(move || {
            atspi::zbus::block_on(async {
                let a11y = atspi::AccessibilityConnection::new().await.unwrap();
                let input = atspi::proxy::device_event_controller::DeviceEventControllerProxy::new(
                    a11y.connection(),
                )
                .await
                .unwrap();
                input.generate_mouse_event(x, y, event).await.unwrap();
            });
        });
        // The registry can ask this program during the call, so the main loop runs.
        wait("input", &|| input.is_finished());
        input.join().unwrap();
    }

    /// UI-007: a name of 255 characters with no space in an error, in the progress line or on the button of the first
    /// start does not make the window wider. Control: the same text in a label that cannot break is wider.
    #[cfg(feature = "uitest")]
    fn long_names_keep_the_width(gapp: &adw::Application) {
        let app = new_window(gapp);
        let ui = &app.ui;
        let least = |w: &gtk::Widget| w.measure(gtk::Orientation::Horizontal, -1).0;
        let window = ui.window.content().unwrap();
        let before = least(&window);
        let name = format!("/photos/{}", "W".repeat(255));
        assert!(least(gtk::Label::new(Some(&name)).upcast_ref()) > 2 * before);
        app.main.borrow_mut().push_error(vm::ErrorMessage {
            what: name.clone(),
            action: name.clone(),
        });
        app.main.borrow_mut().start(name.clone());
        ui.use_default.set_label(&name);
        show(&app);
        for (what, w) in [
            ("error", ui.error_what.upcast_ref()),
            ("action", ui.error_action.upcast_ref()),
            ("status", ui.status_label.upcast_ref::<gtk::Widget>()),
            ("button", ui.use_default.upcast_ref()),
        ] {
            assert!(least(w) < before, "{what}: {} of {before}", least(w));
        }
        assert_eq!(least(&window), before);
        ui.window.destroy();
    }

    /// The count of the visible widgets of the type `T` in `w`.
    #[cfg(feature = "uitest")]
    fn shown<T: IsA<gtk::Widget>>(w: &gtk::Widget) -> usize {
        let below: usize = std::iter::successors(w.first_child(), |c| c.next_sibling())
            .filter(|c| c.is_visible())
            .map(|c| shown::<T>(&c))
            .sum();
        below + usize::from(w.is::<T>())
    }

    /// UI-005: the system text size sets each font size.
    #[test]
    fn no_fixed_font_size() {
        let css = include_str!("ui/style.css");
        for property in ["font-size", "font:"] {
            assert!(!css.contains(property), "style.css sets {property}");
        }
    }
}
