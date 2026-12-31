//! The GTK app. It loads the templates from the GResource, adds one page for each id of
//! `vernicia_viewmodel::PAGES`, connects the named actions and shows the state of the view models in the widgets.
//! The logic is in `vernicia_viewmodel`. This file only binds. A `RefCell` borrow of the state never stays open
//! during a GTK call, because a GTK call can emit a signal whose handler borrows the state again.

// Without the locked pictures, some functions of the other modules have no caller. The normal build finds real dead code.
#![cfg_attr(not(feature = "vault"), allow(dead_code))]

mod area;
mod close;
mod context;
#[cfg(feature = "vault")]
mod desktop;
mod details;
mod events;
mod fullscreen;
mod give;
mod glide;
mod grid;
mod import;
mod library_row;
#[cfg(feature = "vault")]
mod locked;
mod motion;
mod object;
#[cfg(feature = "perf")]
mod perf;
mod preferences;
mod report;
mod ruler;
mod sharp;
mod size;
mod slider;
mod strip;
mod thumb;
mod trash;
#[cfg_attr(not(feature = "vault"), path = "no_vault.rs")]
mod vault;
mod work;
mod zoom;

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
use sharp::Sharp;
use thumb::Thumb;
use vernicia_core::item::Pic;
use vernicia_core::log::{Level, log};
use vernicia_core::settings;
use vernicia_viewmodel::grid::{self as vgrid, After, GridItem, GridModel, selection_text};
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
    ("trash",   "Trash",   "user-trash-symbolic"),
];

/// The grid of a page: the one of the library, of the trash or of an import.
struct Pane {
    scroll: gtk::ScrolledWindow,
    area: area::GridArea,
    view: gtk::GridView,
    label: gtk::Label,
}

/// A pane of the window, for a handler that holds the window only as a weak reference.
type PaneOf = fn(&App) -> &Pane;

fn library_pane(app: &App) -> &Pane {
    &app.ui.pane
}

/// The pane with items of the library: the one of an import while it shows, else the one of the library page.
fn grid_pane(app: &App) -> &Pane {
    match events::has_grid(app) {
        true => &app.events.pane,
        false => &app.ui.pane,
    }
}

/// Each pane of the window.
fn panes(app: &App) -> [&Pane; 3] {
    [&app.ui.pane, &app.events.pane, &app.trash.pane]
}

/// The pane of the page that shows. Each page with no grid gives the one of the library.
fn shown_pane(app: &App) -> &Pane {
    match trash::is_shown(app) {
        true => &app.trash.pane,
        false => grid_pane(app),
    }
}

/// Takes the focus out of `stack` before it shows a page with no widget for the focus, so that Tab starts at the top of the
/// window. A widget above the page that remembers its last child with the focus keeps Tab at a place that is gone.
fn drop_focus(app: &App, stack: &gtk::Stack) {
    gtk::prelude::GtkWindowExt::set_focus(&app.ui.window, gtk::Widget::NONE);
    let mut above = Some(stack.clone().upcast::<gtk::Widget>());
    while let Some(w) = above {
        w.set_focus_child(gtk::Widget::NONE);
        above = w.parent();
    }
}

/// The widgets that show the state of `MainWindow` and of the library page.
struct Ui {
    window: adw::ApplicationWindow,
    toast_overlay: adw::ToastOverlay,
    /// The settings of the view, below the main bar.
    view_revealer: gtk::Revealer,
    row: library_row::Row,
    stack: adw::ViewStack,
    error_revealer: gtk::Revealer,
    error_what: gtk::Label,
    error_action: gtk::Label,
    library: gtk::Stack,
    use_default: gtk::Button,
    opening: adw::StatusPage,
    lost_page: adw::StatusPage,
    lost_rebuild: gtk::Button,
    lost_finish: gtk::Button,
    lost_decline: gtk::Button,
    /// The grid of the library.
    pane: Pane,
    /// The place of the viewer on the library page, and the viewer. Another page with a grid takes it while it shows.
    viewer_home: adw::Bin,
    viewer_box: gtk::Box,
    viewer_message: gtk::Label,
    viewer_overlay: gtk::Overlay,
    viewer_scroll: gtk::ScrolledWindow,
    viewer_picture: gtk::Picture,
    /// The neutral picture of a video.
    viewer_video: gtk::Image,
    viewer_panel_scroll: gtk::ScrolledWindow,
    /// One list for each card.
    viewer_panel: gtk::Box,
    /// It opens the folder of the row next to it. In the trash, the file is not in this folder.
    viewer_location: gtk::Button,
    viewer_cover: gtk::Button,
    viewer_others: gtk::Button,
    /// The buttons over the picture of the viewer.
    viewer_buttons: [gtk::Widget; 2],
    /// Over the pages.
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
    preferences: glib::WeakRef<adw::Dialog>,
    /// The viewer on the full screen, and the slideshow.
    full: fullscreen::Full,
    zoom: zoom::Zooming,
    size: size::Sizing,
    cast: give::Casts,
    /// Its row with the library folder.
    library_folder: glib::WeakRef<adw::ActionRow>,
    open: RefCell<Option<GridModel>>,
    /// The image number (`GridModel::viewer_image_generation`) of the texture of the viewer picture.
    shown: StdCell<u64>,
    /// The position of the item that the viewer opened with. A new order closes the viewer.
    opened: StdCell<u32>,
    /// The last key event is a repeat of a key that stays down.
    repeats: StdCell<bool>,
    /// A report of the view waits in the main loop ([`report_view_soon`]).
    reporting: StdCell<bool>,
    /// A request for a scan waits ([`scan_later`]).
    scan_waits: StdCell<bool>,
    /// The toasts since the last trash that moved an item. A new one takes them away, so that the only button Undo is the
    /// one of the last trash.
    toasts: RefCell<Vec<adw::Toast>>,
    importer: RefCell<Importer>,
    /// The Undo of the library while the window shows the locked pictures.
    undo: RefCell<vgrid::UndoState>,
    /// The page of the trash.
    trash: trash::Page,
    events: events::Page,
    import_ui: import::Widgets,
    /// The database and the pool helpers of the open library, for an import.
    import_to: RefCell<Option<import::Target>>,
    /// The current work.
    work: work::Widgets,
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

    fn open_library(&self) -> Option<Rc<Source>> {
        self.trash.library()
    }

    /// An import runs, or its dialog shows a proposal or a report with items of the open library.
    fn imports(&self) -> bool {
        self.importer.borrow().busy() || self.import_ui.is_open()
    }
}

fn object<T: IsA<glib::Object>>(builder: &gtk::Builder, id: &str) -> T {
    builder
        .object(id)
        .unwrap_or_else(|| panic!("the template has no object {id}"))
}

/// `GSK_RENDERER` is from [`prefer_gl`] and not from the user, so another program must not get it.
static OWN_RENDERER: AtomicBool = AtomicBool::new(false);

/// Selects the GL renderer of GTK when the user did not set `GSK_RENDERER`: the Vulkan renderer, the default of GTK on
/// Wayland, misses more refreshes in a scroll (PERF-001). GTK has no function for this. The name `opengl` gives no
/// warning, but `gl` gives one in GTK 4.18 and `ngl` in 4.20 and later.
/// When GL does not work, GTK uses the next renderer of its own list, at last cairo.
fn prefer_gl() {
    if std::env::var_os("GSK_RENDERER").is_none() {
        // SAFETY: `main` calls this first, so the process has one thread, and nothing else reads the environment.
        #[expect(unsafe_code)]
        unsafe {
            std::env::set_var("GSK_RENDERER", "opengl");
        }
        OWN_RENDERER.store(true, Ordering::Relaxed);
    }
}

fn main() -> glib::ExitCode {
    prefer_gl();
    vernicia_platform::sandbox::free_large_blocks();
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
    let (mut library_page, mut events_page, mut trash_page) = (None, None, None);
    let motion = Motion::new();
    // Before the controls of the full screen, so it is below them.
    object::<gtk::Overlay>(&b, "window_overlay").add_overlay(&motion);
    for &id in PAGES {
        let &(_, title, icon) = PAGE_LOOK
            .iter()
            .find(|l| l.0 == id)
            .unwrap_or_else(|| panic!("PAGE_LOOK has no row for the page {id}"));
        let pb = gtk::Builder::from_resource(&format!("{RESOURCES}/pages/{id}.ui"));
        let page: gtk::Widget = object(&pb, "page");
        stack
            .add_titled(&page, Some(id), title)
            .set_icon_name(Some(icon));
        match id {
            "library" => library_page = Some(pb),
            vm::events::PAGE => events_page = Some(pb),
            vm::trash::PAGE => trash_page = Some(pb),
            _ => {}
        }
    }
    let lb = library_page.expect("PAGES has the library page");
    let eb = events_page.expect("PAGES has the page of the events");
    let tb = trash_page.expect("PAGES has the page of the trash");
    let ui = Ui {
        window: window.clone(),
        toast_overlay: object(&b, "toast_overlay"),
        view_revealer: object(&b, "view_revealer"),
        row: library_row::Row::new(&b),
        stack,
        error_revealer: object(&b, "error_revealer"),
        error_what: object(&b, "error_what"),
        error_action: object(&b, "error_action"),
        library: object(&lb, "page"),
        use_default: object(&lb, "use_default"),
        opening: object(&lb, "opening"),
        lost_page: object(&lb, "lost_page"),
        lost_rebuild: object(&lb, "lost_rebuild"),
        lost_finish: object(&lb, "lost_finish"),
        lost_decline: object(&lb, "lost_decline"),
        pane: Pane {
            scroll: object(&lb, "grid_scroll"),
            area: object(&lb, "grid_area"),
            view: object(&lb, "grid_view"),
            label: object(&b, "selection_label"),
        },
        viewer_home: object(&lb, "viewer_home"),
        viewer_box: object(&lb, "viewer_box"),
        viewer_message: object(&lb, "viewer_message"),
        viewer_overlay: object(&lb, "viewer_overlay"),
        viewer_scroll: object(&lb, "viewer_scroll"),
        viewer_picture: object(&lb, "viewer_picture"),
        viewer_video: object(&lb, "viewer_video"),
        viewer_panel_scroll: object(&lb, "viewer_panel_scroll"),
        viewer_panel: object(&lb, "viewer_panel"),
        viewer_location: object(&lb, "viewer_location"),
        viewer_cover: object(&lb, "viewer_cover"),
        viewer_others: object(&lb, "viewer_others"),
        viewer_buttons: ["viewer_back", "viewer_details"].map(|id| object(&lb, id)),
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
    let default = lib::default_folder(
        glib::user_special_dir(glib::UserDirectory::Pictures),
        std::env::var_os("HOME"),
    );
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
        full: fullscreen::Full::new(&b),
        zoom: zoom::Zooming::new(&b),
        size: size::Sizing::new(&b),
        cast: give::Casts::default(),
        library_folder: glib::WeakRef::default(),
        opened: StdCell::default(),
        open: RefCell::new(None),
        shown: StdCell::new(0),
        repeats: StdCell::new(false),
        reporting: StdCell::new(false),
        scan_waits: StdCell::new(false),
        toasts: RefCell::default(),
        importer: RefCell::default(),
        undo: RefCell::default(),
        trash: trash::Page::new(&tb),
        events: events::Page::new(&eb, object(&b, "selection_label")),
        import_ui: import::Widgets::new(&window),
        import_to: RefCell::new(None),
        work: work::Widgets::new(&b),
        vault: vault::Vault::new(b.clone(), &window),
        left: Arc::default(),
    });
    work::bind(&app);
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
    let first_page = app.main.borrow().current();
    app.ui.stack.set_visible_child_name(first_page);
    let a = app.clone();
    app.ui
        .stack
        .connect_visible_child_name_notify(move |stack| {
            if let Some(name) = stack.visible_child_name() {
                a.main.borrow_mut().show_page(&name);
            }
            page_changed(&a);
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
            let ids = current(&a).map(|m| m.ids(&selected(&a)));
            // The model of the library has the Undo, also for the pictures of an import.
            if let (Some(m), Some(ids)) = (a.open.borrow().clone(), ids) {
                m.trash_ids(ids);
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
    let a = app.clone();
    let location = gio::ActionEntry::builder(vgrid::OPEN_LOCATION)
        .activate(move |_: &adw::ApplicationWindow, _, _| open_location(&a, None))
        .build();
    window.add_action_entries([
        show_page,
        dismiss,
        use_default,
        choose,
        trash,
        undo,
        location,
    ]);
    for (what, name, _) in viewer::ACTIONS {
        let a = app.clone();
        let action = gio::SimpleAction::new(name, None);
        action.set_enabled(false);
        action.connect_activate(move |_, _| {
            use viewer::Action as A;
            match (what, viewing(&a)) {
                (A::ZoomIn, _) => zoom::turn(&a, Some(1.0), None),
                (A::ZoomOut, _) => zoom::turn(&a, Some(-1.0), None),
                (A::ZoomFit, _) => zoom::turn(&a, None, None),
                (_, Some(m)) => act_in_viewer(&a, &m, what),
                (_, None) => {}
            }
        });
        window.add_action(&action);
    }
    // Each time the menu shows: GTK sets the wrong relation again when a property of an item changes.
    let menu_button: gtk::MenuButton = object(&b, "main_menu_button");
    name_menu(&menu_button);
    // The menu of the locked view is a new popover.
    menu_button.connect_popover_notify(name_menu);
    let a = Rc::downgrade(&app);
    menu_button.connect_active_notify(move |b| {
        if let Some(app) = a.upgrade().filter(|_| b.is_active()) {
            give::look(&app);
        }
    });
    preferences::bind(&app, &b);
    library_row::bind(&app);
    details::bind(&app);
    fullscreen::bind(&app);
    strip::bind(&app);
    context::bind(&app, library_pane, object(&lb, "grid_menu"));
    context::bind(&app, |a| &a.events.pane, object(&lb, "grid_menu"));
    context::bind(&app, |a| &a.trash.pane, object(&tb, "trash_menu"));
    let menu = object(&tb, "trash_viewer_menu");
    context::bind_viewer(&app, object(&lb, "viewer_menu"), menu);
    preferences::apply(&app);
    bind_lost(&app);
    bind_motion(&app);
    bind_zoom(&app);
    size::bind(&app);
    bind_view(&app);
    for pane in panes(&app) {
        bind_touch(&pane.area);
        bind_clear(&app, pane);
    }
    events::bind(&app, &eb);
    trash::bind(&app, &tb);
    trash::bind_undo(&app);
    let ui = &app.ui;
    // The wheel over the picture of the viewer zooms.
    glide::bind(&window, &ui.viewer_panel_scroll);
    let run = glide::bind(&window, &ui.pane.scroll);
    library_row::bind_scroll(&app, &run);
    import::bind(&app);
    give::bind(&app);
    vault::bind(&app);

    if let Some(folder) = first {
        start_open(&app, folder, lib::How::Saved);
    }
    show(&app);
    #[cfg(feature = "perf")]
    if let Some(phase) = perf::start(&window, &app.ui.pane.view) {
        glib::spawn_future_local(fullscreen::measure(app.clone(), phase));
    }
    window.present();
    app
}

/// The main window closed, by its button, the quit action or the end of the session: stops the import and closes the
/// library. The program ends after that (`close`).
fn leave(app: &Rc<App>) {
    if app.left.swap(true, Ordering::Relaxed) {
        return;
    }
    fullscreen::leave(app);
    size::save(app);
    app.import_ui.destroy();
    vault::leave(app);
    trash::close(app);
    events::close(app);
    // The timer of the import gives the cancel to it. The close waits for its end.
    app.work.works.borrow().cancel_all();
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
        // A menu reads two `_` as one.
        let text = text.unwrap_or_default().replace("__", "_");
        w.reset_relation(gtk::AccessibleRelation::LabelledBy);
        w.update_property(&[gtk::accessible::Property::Label(&text)]);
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
            // The window tells what comes of it: the new library, an offer or an error.
            preferences::close(&a);
            open_library(&a, path, lib::How::Chosen);
        }
    });
}

fn open_library(app: &Rc<App>, folder: PathBuf, how: lib::How) {
    // The dialog of the locked pictures and the import report have items of the open library.
    let works = app.vault.busy() || app.vault.dialog_open() || app.trash.busy() || app.imports();
    if !works && app.library.borrow_mut().choose(folder.clone()) {
        start_open(app, folder, how);
    } else {
        let e = lib::not_now_error(&folder);
        app.main.borrow_mut().push_error(e);
    }
    show(app);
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
    let (id, _) = work::start(app, vm::work::OPEN, vm::work::Kind::Background);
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
        let edge = vernicia_core::previews::edge(monitor_side());
        let start = move |db, cache: &Path, cap| Source::start(db, cache, cap, edge, &stop);
        let open = move || {
            #[cfg(feature = "uitest")]
            vault::hold("open");
            lib::open(&folder, how, &env, &migrates, start)
        };
        let opened = gio::spawn_blocking(open)
            .await
            .unwrap_or_else(|_| Err(lib::internal_error().into()));
        if a.has_left() {
            if let Ok(o) = opened {
                close::library(o.library.import_target());
            }
            return;
        }
        work::finish(&a, id);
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
                if a.trash.busy() {
                    let e = vm::trash::trash_works();
                    a.main.borrow_mut().push_error(e);
                    show(&a);
                    return;
                }
                // An import into the open library runs: the owner sees its end and its report first.
                if a.imports() {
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
    events::opened(app, &library);
    let model = GridModel::new(o.entries, library.clone());
    library_row::prepare(app, &model, None);
    set_model(app, &model);
    trash::opened(app, &library);
    work::watch(app, library.counts());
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

/// The positions of the selected items in the grid of [`current`].
fn selected(app: &App) -> Vec<u32> {
    selected_in(grid_pane(app))
}

fn selected_in(pane: &Pane) -> Vec<u32> {
    let model = pane.view.model();
    let positions = |s: gtk::SelectionModel| {
        let b = s.selection();
        (0..b.size()).map(|i| b.nth(i as u32)).collect()
    };
    model.map(positions).unwrap_or_default()
}

/// VIEW-015: shows a file in the file manager: the one of `pic`, a picture of the row in the viewer, else the one that the
/// viewer shows, or the one of the only selected item.
fn open_location(app: &Rc<App>, pic: Option<Pic>) {
    let Some(model) = viewing(app) else { return };
    let chosen = move |app: &App, m: &GridModel| match pic {
        Some(p) => {
            let set = m.viewer_set()?;
            set.parts.iter().any(|x| x.pic == p).then_some(p)
        }
        None => match m.pics(&selected_in(shown_pane(app)))[..] {
            [p] => Some(p),
            _ => None,
        },
    };
    let is_on = |app: &App| {
        let on = app.ui.window.lookup_action(vgrid::OPEN_LOCATION);
        on.is_some_and(|a| a.is_enabled())
    };
    let Some(shown) = chosen(app, &model).filter(|_| is_on(app)) else {
        return;
    };
    if model.viewer_open() {
        // The button can be next to the folder of the picture before. The command is for the picture that shows, so the
        // panel must name its folder, or nothing.
        app.ui.motion.end();
        let cards = model.viewer_panel().unwrap_or_default();
        details::show(&app.ui.viewer_panel, &cards, !app.vault.in_view());
    }
    let (a, m) = (Rc::downgrade(app), model.clone());
    let reply = move |path: Result<PathBuf, String>| {
        let Some(app) = a.upgrade() else { return };
        // The item can be locked since the command, and then its path does not go out.
        set_actions(&app);
        let same = viewing(&app).as_ref() == Some(&m) && chosen(&app, &m) == Some(shown);
        if !same || !is_on(&app) {
            return;
        }
        match path {
            Ok(p) => {
                let window = app.ui.window.clone();
                show_in_file_manager(&window, &p, move |r| {
                    let Err(e) = r else { return };
                    // The user closed a dialog of the desktop.
                    let closed = [gtk::DialogError::Dismissed, gtk::DialogError::Cancelled];
                    if !closed.iter().any(|c| e.matches(*c)) {
                        // The text of GTK has names of D-Bus and can have the path of the picture (VLT-023).
                        log(Level::Warn, "window", "the file manager did not open");
                        location_failed(&app, "the file manager did not open");
                    }
                });
            }
            Err(e) => location_failed(&app, &e),
        }
    };
    model.location(shown, Box::new(reply));
}

fn location_failed(app: &App, why: &str) {
    app.main.borrow_mut().push_error(vgrid::location_error(why));
    show(app);
}

/// Opens the folder of `file` in the file manager of the desktop, which marks the file when it can. GTK asks the portal
/// `org.freedesktop.portal.OpenURI`, or without a portal `org.freedesktop.FileManager1`.
#[cfg(not(any(test, feature = "uitest")))]
fn show_in_file_manager(
    window: &adw::ApplicationWindow,
    file: &std::path::Path,
    done: impl FnOnce(Result<(), glib::Error>) + 'static,
) {
    gtk::FileLauncher::new(Some(&gio::File::for_path(file))).open_containing_folder(
        Some(window),
        gio::Cancellable::NONE,
        done,
    );
}

/// The tests have no file manager: the path is a new line in the file that `VERNICIA_TEST_FILE_MANAGER` names.
#[cfg(any(test, feature = "uitest"))]
fn show_in_file_manager(
    _: &adw::ApplicationWindow,
    file: &std::path::Path,
    done: impl FnOnce(Result<(), glib::Error>) + 'static,
) {
    use std::io::Write;
    let to = std::env::var_os("VERNICIA_TEST_FILE_MANAGER").unwrap_or_default();
    let to = std::fs::File::options().append(true).create(true).open(to);
    let r = to.and_then(|mut f| writeln!(f, "{}", file.display()));
    done(r.map_err(|e| glib::Error::new(gtk::DialogError::Failed, &e.to_string())));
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
    model.set_indicators(app.settings.borrow().indicators);
    bind_grid(app, model);
    let a = app.clone();
    model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
    strip::bind_model(app, model);
    let a = app.clone();
    model.connect_toast_notify(move |m| {
        show_toast(&a, m);
        trash::refresh(&a);
    });
    if !app.vault.in_view() {
        events::follow(app, model);
    }
    // The new model has a closed viewer: the viewer actions go off and the old picture goes.
    show_viewer(app, model);
}

/// Shows `model` in the grid of the library.
fn bind_grid(app: &Rc<App>, model: &GridModel) {
    bind_pane(app, library_pane, model);
}

/// Connects the grid view of `pane` to `model`: the selection (VIEW-002) and the cell template.
fn bind_pane(app: &Rc<App>, pane: PaneOf, model: &GridModel) {
    let ui = pane(app);
    let selection = gtk::MultiSelection::new(Some(model.clone()));
    let label = ui.label.clone();
    label.set_text(&selection_text(0));
    let a = Rc::downgrade(app);
    let m = model.downgrade();
    selection.connect_selection_changed(move |s, _, _| {
        let selected = s.selection();
        label.set_text(&selection_text(selected.size()));
        if let Some(m) = m.upgrade() {
            m.selection_changed((selected.size() == 1).then(|| selected.nth(0)));
        }
        if let Some(app) = a.upgrade() {
            if selected.is_empty() {
                pane(&app).area.set_by_touch(false);
            }
            set_actions(&app);
        }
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
    ui.view.set_factory(Some(&factory));
    ui.view.set_model(Some(&selection));
    ui.area.set_model(model);
    fit_columns(app, ui);
    // After the handler of the grid view, so its new cells exist.
    let app_weak = Rc::downgrade(app);
    model.connect_items_changed(move |m, _, _, _| {
        if let Some(app) = app_weak.upgrade().filter(|_| !m.changing()) {
            app.ui.motion.end();
            fit_columns(&app, pane(&app));
            pane(&app).area.move_to(m.place());
        }
    });
    let selection = selection.downgrade();
    let area = ui.area.downgrade();
    let a = Rc::downgrade(app);
    model.set_keep_selection(Box::new(move |new_pos, after, change| {
        let Some(s) = selection.upgrade() else {
            return change();
        };
        let keep = gtk::Bitset::new_empty();
        let old = s.selection();
        if let Some((all, first)) =
            gtk::BitsetIter::init_first(&old).filter(|_| after == After::Selection)
        {
            for pos in std::iter::once(first).chain(all).filter_map(new_pos) {
                keep.add(pos);
            }
        }
        let (len, area) = (s.n_items(), area.upgrade());
        let focus = area.as_ref().and_then(|a| a.focus_before());
        // The finger that is down has its place in the old order.
        let by_touch = area.as_ref().inspect(|a| a.end_sweep());
        let by_touch = by_touch.filter(|a| a.by_touch()).cloned();
        s.unselect_all();
        change();
        if let (Some(area), Some((pos, inside))) = (area, focus) {
            // The next item that is still there, or the last one.
            let top = after == After::Top;
            let new = if top {
                Some(0)
            } else {
                (pos..len).find_map(new_pos)
            };
            let new = new.or(s.n_items().checked_sub(1));
            area.keep_focus(new, inside, top || new_pos(pos).is_none());
        }
        s.set_selection(&keep, &gtk::Bitset::new_range(0, s.n_items()));
        if let Some(area) = by_touch {
            area.set_by_touch(!keep.is_empty());
        }
        // A cell whose item only moved gets no new item, and the adjustment can stay the same.
        if let Some(app) = a.upgrade() {
            report_view_soon(&app);
        }
    }));
    let (weak, app_weak) = (model.downgrade(), Rc::downgrade(app));
    ui.view.connect_activate(move |_, pos| {
        if let (Some(app), Some(m)) = (app_weak.upgrade(), weak.upgrade()) {
            let motion = &app.ui.motion;
            motion.end();
            let (before, cell) = (motion.before(), motion.cell(&pane(&app).area, pos));
            // The model of a new library has no size yet, and the widgets can keep theirs.
            report_viewer(&app);
            m.open_viewer(pos);
            app.opened.set(pos);
            let ms = app.settings.borrow().transition_ms;
            // The trash has no transition.
            if !trash::is_shown(&app) {
                motion.start(before, Way::Open(cell), ms);
            }
        }
    });
}

/// Runs an action of the viewer with its transition (VIEW-024, VIEW-025). A new action ends the transition before it.
/// While a key stays down, the picture changes at once. On the full screen, the close only brings the window back.
fn act_in_viewer(app: &App, model: &GridModel, what: viewer::Action) {
    if what == viewer::Action::Close && fullscreen::leave(app) {
        return;
    }
    let Pane { area, view, .. } = shown_pane(app);
    // The viewer of the import report has no grid.
    if app.import_ui.viewed().is_some() {
        model.viewer_action(what, view_size(&app.ui));
        return;
    }
    let motion = &app.ui.motion;
    motion.end();
    let (before, pos) = (motion.before(), model.viewer_pos());
    let pic = model.viewer_pic();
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
            let s = view.model();
            if pos != app.opened.get() || s.is_some_and(|s| !s.is_selected(pos)) {
                area.select_only(pos);
            }
            Way::Close(area.clone(), pos)
        }),
        viewer::Action::Next => Some(Way::Change(kind, 1.0)),
        viewer::Action::Previous => Some(Way::Change(kind, -1.0)),
        // The pictures of a series are nearly the same, so a slide would hide the difference.
        viewer::Action::FlipTo(_) => {
            Some(Way::Change(vernicia_core::settings::Transition::Fade, 1.0))
        }
        _ => None,
    };
    let still = app.repeats.get() || model.viewer_pic() == pic;
    if let Some(way) = way.filter(|_| !still && !trash::is_shown(app)) {
        motion.start(before, way, ms);
    }
    fullscreen::acted(app);
}

/// Connects the transitions, and finds the repeats of a key that stays down.
fn bind_motion(app: &Rc<App>) {
    let a = Rc::downgrade(app);
    let ui = &app.ui;
    let page: &gtk::Widget = ui.stack.upcast_ref();
    let (picture, buttons) = (&ui.viewer_picture, &ui.viewer_buttons);
    ui.motion.bind(page, picture, buttons, move || {
        // The full image can wait for the end.
        if let Some((app, m)) = a.upgrade().and_then(|a| viewing(&a).map(|m| (a, m))) {
            show_picture(&app, &m);
            // A new picture fills its place.
            zoom::show(&app, &m);
            prepare_soon(&app, &m);
            fullscreen::shown(&app);
            panel_at_rest(&app);
        }
    });
    let keys = gtk::EventControllerKey::new();
    // Before the shortcuts of the window: GTK asks the last controller first.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    let held = Rc::new(StdCell::new(None));
    let (a, h) = (Rc::downgrade(app), held.clone());
    keys.connect_key_pressed(move |_, key, code, state| {
        let Some(a) = a.upgrade() else {
            return glib::Propagation::Proceed;
        };
        set_repeats(&a, h.replace(Some(code)) == Some(code));
        let plain =
            !state.intersects(gdk::ModifierType::CONTROL_MASK | gdk::ModifierType::ALT_MASK);
        match plain && (zoom::key(&a, key) || strip::key(&a, key)) {
            true => glib::Propagation::Stop,
            false => glib::Propagation::Proceed,
        }
    });
    let a = Rc::downgrade(app);
    let release = move || {
        held.set(None);
        if let Some(a) = a.upgrade() {
            set_repeats(&a, false);
        }
    };
    let r = release.clone();
    keys.connect_key_released(move |_, _, _, _| r());
    ui.window.add_controller(keys);
    // Another window can get the release.
    let a = Rc::downgrade(app);
    ui.window.connect_is_active_notify(move |w| {
        release();
        // The user comes back, maybe from the program that changed a file.
        if let Some(a) = a.upgrade().filter(|_| w.is_active()) {
            vault::scan(&a);
        }
    });
}

/// VIEW-016: asks for a scan again after `wait`. One timer stands for all requests.
fn scan_later(app: &Rc<App>, wait: Option<Duration>) {
    let Some(wait) = wait.filter(|_| !app.scan_waits.replace(true)) else {
        return;
    };
    let a = Rc::downgrade(app);
    glib::timeout_add_local_once(wait, move || {
        if let Some(a) = a.upgrade().filter(|a| !a.has_left()) {
            a.scan_waits.set(false);
            vault::scan(&a);
        }
    });
}

fn set_repeats(app: &Rc<App>, on: bool) {
    if app.repeats.replace(on) && !on {
        panel_at_rest(app);
    }
}

/// The picture stopped to move: the panel gets its new texts after this frame, when no new transition started.
fn panel_at_rest(app: &Rc<App>) {
    let a = Rc::downgrade(app);
    glib::idle_add_local_once(move || {
        let Some(app) = a.upgrade().filter(|a| !moves(a)) else {
            return;
        };
        if let Some(m) = viewing(&app) {
            m.viewer_at_rest();
            show_panel(&app, &m);
        }
    });
}

/// A transition runs, or the pictures change fast because a key stays down. With the speed *Off*, nothing moves.
fn moves(app: &App) -> bool {
    app.ui.motion.runs() || (app.repeats.get() && app.settings.borrow().transition_ms > 0)
}

/// Gives the details to the metadata panel. New texts can make a frame long (the layout, and the memory of the graphics
/// card). Thus the panel keeps its texts while the picture moves. A closed viewer clears the panel at once.
fn show_panel(app: &App, model: &GridModel) {
    if model.viewer_open() && moves(app) {
        return;
    }
    if let Some(cards) = model.viewer_panel() {
        details::show(&app.ui.viewer_panel, &cards, !app.vault.in_view());
    }
}

/// Gives the model what the grid view shows, and draws the ruler for it.
fn report_view(app: &App) {
    let Pane {
        scroll,
        area,
        view: grid,
        ..
    } = shown_pane(app);
    let v = scroll.vadjustment();
    let (value, page) = area.next_view(&v);
    let (Some(model), Some(cell)) = (viewing(app), grid.first_child()) else {
        return;
    };
    let cell = cell.measure(gtk::Orientation::Horizontal, -1).0;
    // Before the layout with new cells, the scroll position is still the one of the old cells. The layout reports again.
    if cell != area.side() {
        return;
    }
    let view = vgrid::View {
        width: grid.width(),
        cell,
        value,
        page,
        upper: v.upper(),
        scale: grid.scale_factor(),
        time: Duration::from_micros(grid.frame_clock().map_or(0, |c| c.frame_time() as u64)),
    };
    model.set_view(&view);
    area.ruler().queue_draw();
    // The lines of the dates.
    area.queue_draw();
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
fn fit_columns(app: &App, pane: &Pane) {
    let grid = &pane.view;
    if grid.first_child().is_some() {
        let n = pane.area.columns_in(app.ui.window.width());
        grid.set_max_columns(n.unwrap_or(COLUMNS_NO_WIDTH));
    }
}

/// Reports the view of the grid after each scroll and each layout that changes its size. The width is the page size of
/// the horizontal adjustment. A new scale factor of the display also counts.
fn bind_view(app: &Rc<App>) {
    for pane in panes(app) {
        for adj in [pane.scroll.hadjustment(), pane.scroll.vadjustment()] {
            let a = app.clone();
            adj.connect_changed(move |_| report_view(&a));
            let a = app.clone();
            adj.connect_value_changed(move |_| report_view(&a));
        }
        let a = app.clone();
        pane.view
            .connect_scale_factor_notify(move |_| report_view(&a));
        let a = app.clone();
        pane.area.connect_side_notify(move |_| report_view(&a));
        let area = pane.area.downgrade();
        app.ui.window.connect_focus_widget_notify(move |_| {
            if let Some(area) = area.upgrade() {
                area.focus_moved();
            }
        });
    }
    // The scale of the surface has fractions, and the size of the widgets can stay the same.
    let a = app.clone();
    app.ui.window.connect_realize(move |w| {
        if let Some(surface) = w.surface() {
            let a = a.clone();
            surface.connect_scale_notify(move |_| report_viewer(&a));
        }
    });
}

/// Keeps a finger from the selection of the grid. A drag that starts up or down goes to the scrolled window. This gesture
/// takes each other one: else it draws the rubber band of the pointer or selects the photo at its end. GTK asks the last
/// gesture first, so this one comes before the rubber band. After a long press, the drag selects ([`area::GridArea::start_sweep`]).
fn bind_touch(area: &area::GridArea) {
    let sideways = gtk::GestureDrag::new();
    sideways.set_touch_only(true);
    let a = area.downgrade();
    sideways.connect_drag_update(move |g, dx, dy| {
        let far = g
            .widget()
            .is_some_and(|w| w.drag_check_threshold(0, 0, dx as i32, dy as i32));
        if far {
            g.set_state(gtk::EventSequenceState::Claimed);
        }
        if let (Some(area), Some((x, y))) = (a.upgrade(), g.start_point()) {
            area.sweep_to(x + dx, y + dy, far);
        }
    });
    area.add_touch(sideways);
    area.bind_taps();
}

/// VIEW-015: the key Escape clears each selection of the grid, and a button over the grid clears one of a finger.
fn bind_clear(app: &Rc<App>, pane: &Pane) {
    let area = &pane.area;
    let button = gtk::Button::builder()
        .child(
            &adw::ButtonContent::builder()
                .icon_name("window-close-symbolic")
                .label("Clear Selection")
                .build(),
        )
        .css_classes(["osd", "pill", "grid-clear"])
        .halign(gtk::Align::End)
        .valign(gtk::Align::End)
        .focus_on_click(false)
        .visible(false)
        .build();
    let over = pane.scroll.parent().and_downcast::<gtk::Overlay>();
    over.expect("a page has the grid in an overlay")
        .add_overlay(&button);
    let a = area.downgrade();
    button.connect_clicked(move |_| {
        if let Some(area) = a.upgrade() {
            area.clear_selection();
        }
    });
    area.connect_by_touch_notify(move |area| {
        let on = area.by_touch();
        // The keyboard can have the focus on the button. It goes back to the picture that had it.
        if let Some((pos, _)) = area.focus_before().filter(|_| !on && button.has_focus()) {
            area.focus_here(pos);
        }
        button.set_visible(on);
    });

    // For a focus at each place of the window. A menu, a dialog, the viewer and the events page get the key before.
    let (app, a) = (Rc::downgrade(app), area.downgrade());
    let clear = gtk::CallbackAction::new(move |_, _| {
        let shows = |a: &area::GridArea| {
            let app = app.upgrade();
            a.is_mapped() && app.is_some_and(|a| a.ui.window.visible_dialog().is_none())
        };
        match a
            .upgrade()
            .filter(shows)
            .is_some_and(|a| a.clear_selection())
        {
            true => glib::Propagation::Stop,
            false => glib::Propagation::Proceed,
        }
    });
    let key = gtk::ShortcutTrigger::parse_string("Escape");
    let keys = gtk::ShortcutController::new();
    keys.set_scope(gtk::ShortcutScope::Managed);
    keys.add_shortcut(gtk::Shortcut::new(key, Some(clear)));
    area.add_controller(keys);
}

/// The longest side of the largest monitor in pixels of the display, 0 with no monitor (VIEW-014). A monitor that comes
/// later counts from the next open of a library.
fn monitor_side() -> u32 {
    let monitors = gdk::Display::default().map(|d| d.monitors());
    let all = monitors.iter().flat_map(|m| m.iter::<gdk::Monitor>());
    all.flatten()
        .map(|m| {
            let g = m.geometry();
            (f64::from(g.width().max(g.height())) * m.scale()).round() as u32
        })
        .max()
        .unwrap_or(0)
}

/// The size of the view of the viewer picture.
fn view_size(ui: &Ui) -> (f64, f64) {
    (
        f64::from(ui.viewer_scroll.width()),
        f64::from(ui.viewer_scroll.height()),
    )
}

/// The model with items of the library that the commands use: the one of an import while its pictures show, else the one of the
/// library page.
fn current(app: &App) -> Option<GridModel> {
    match events::has_grid(app) {
        true => app.events.model(),
        false => app.open.borrow().clone(),
    }
}

/// The filter *New* is on, but the grid still shows each picture (VIEW-017). No command takes pictures then.
fn filter_waits(app: &App) -> bool {
    current(app).is_some_and(|m| m.filter_waits())
}

/// The model whose viewer shows: the one of the import report, or the one of the trash on its page, else [`current`].
fn viewing(app: &App) -> Option<GridModel> {
    if let Some(model) = app.import_ui.viewed() {
        return Some(model);
    }
    match trash::is_shown(app) {
        true => app.trash.model(),
        false => current(app),
    }
}

/// The page of the events or of the trash shows an open photo.
fn has_photo(app: &App) -> bool {
    (events::has_grid(app) || trash::is_shown(app)) && viewing(app).is_some_and(|m| m.viewer_open())
}

/// The viewer has one set of widgets: the page that shows has it, or the import report while it shows a picture.
fn place_viewer(app: &App) {
    let ui = &app.ui;
    let report = app.import_ui.viewed().is_some();
    let trash = !report && trash::is_shown(app);
    let home = match (report, trash) {
        (true, _) => app.import_ui.viewer(),
        (_, true) => app.trash.viewer(),
        _ if events::has_grid(app) => app.events.viewer(),
        _ => &ui.viewer_home,
    };
    if ui.viewer_box.parent().as_ref() != Some(home.upcast_ref()) {
        ui.motion.end();
        let homes = [
            app.events.viewer(),
            app.trash.viewer(),
            app.import_ui.viewer(),
        ];
        for bin in homes.into_iter().chain([&ui.viewer_home]) {
            bin.set_child(gtk::Widget::NONE);
        }
        home.set_child(Some(&ui.viewer_box));
        // The picture of the other page and its texts go.
        ui.viewer_picture.set_paintable(gdk::Paintable::NONE);
        app.shown.set(0);
        details::show(&ui.viewer_panel, &[], false);
        ui.viewer_location.set_visible(!trash && !report);
        let back = match report {
            true => "Back to the Report",
            false => "Back to the Grid",
        };
        ui.viewer_buttons[0].set_property("label", back);
    }
    if let Some(m) = viewing(app) {
        fill_viewer(app, &m);
    }
}

/// The window shows another page.
fn page_changed(app: &Rc<App>) {
    place_viewer(app);
    trash::page_changed(app);
    events::page_changed(app);
    show(app);
    report_view_soon(app);
}

/// A scroll of `dy` over the picture with the pointer at `at`: steps of a wheel, or with `pixels` the way of two fingers on
/// a touchpad. A wheel zooms with a motion, and the fingers zoom directly with Ctrl. Returns `false` when the scroll goes
/// on to the scrolled view: the fingers move the picture. Without a place, the zoom keeps the center.
fn scrolled(app: &Rc<App>, dy: f64, pixels: bool, ctrl: bool, at: Option<(f64, f64)>) -> bool {
    match (pixels, ctrl) {
        (true, false) => return false,
        (true, true) => {
            let view = view_size(&app.ui);
            let at = at.unwrap_or((view.0 / 2.0, view.1 / 2.0));
            let steps = -dy / viewer::PIXELS_EACH_STEP;
            pinched(app, viewer::ZOOM_STEP.powf(steps), at, at);
        }
        (false, _) => zoom::turn(app, Some(-dy), at),
    }
    true
}

/// The fingers of a pinch went from the place `from` to `to`, and their distance is `by` times as large.
fn pinched(app: &App, by: f64, from: (f64, f64), to: (f64, f64)) {
    if viewing(app).is_some_and(|m| m.viewer_zoom_at(by, from, to, view_size(&app.ui))) {
        zoomed(app);
    }
}

/// Ends the motion that goes on after a finger pans the picture. It also turns the two pan gestures of GTK off, which a
/// change of the kinetic scroll turns on: one claims its finger, and a second finger could start no pinch then. The drag
/// of [`bind_zoom`] pans in their place, and the swipe of GTK still gives the motion at the end. Gives the gestures of GTK.
fn rest(app: &App) -> Vec<gtk::GestureSingle> {
    let scroll = &app.ui.viewer_scroll;
    scroll.set_kinetic_scrolling(false);
    scroll.set_kinetic_scrolling(true);
    let controllers = scroll.observe_controllers();
    let of_gtk: Vec<_> = (0..controllers.n_items())
        .filter_map(|i| controllers.item(i).and_downcast::<gtk::GestureSingle>())
        // The swipe to the next picture is in the bubble phase.
        .filter(|g| g.is_touch_only() && g.propagation_phase() == gtk::PropagationPhase::Capture)
        .collect();
    for pan in of_gtk.iter().filter(|g| g.is::<gtk::GestureDrag>()) {
        pan.set_propagation_phase(gtk::PropagationPhase::None);
    }
    of_gtk
}

/// The wheel or a pinch changed the zoom.
fn zoomed(app: &App) {
    app.ui.motion.end();
    fullscreen::acted(app);
    fullscreen::zoomed(app);
}

/// The place of the pointer on `w`, `None` while it is not there. A scroll event does not tell it.
fn pointer_on(w: &impl IsA<gtk::Widget>) -> Rc<StdCell<Option<(f64, f64)>>> {
    let pointer = Rc::new(StdCell::new(None));
    let motion = gtk::EventControllerMotion::new();
    motion.set_propagation_phase(gtk::PropagationPhase::Capture);
    let p = pointer.clone();
    motion.connect_enter(move |_, x, y| p.set(Some((x, y))));
    let p = pointer.clone();
    motion.connect_motion(move |_, x, y| p.set(Some((x, y))));
    let p = pointer.clone();
    motion.connect_leave(move |_| p.set(None));
    w.add_controller(motion);
    pointer
}

/// Connects the zoom and the pan of the viewer (VIEW-020, VIEW-030): the wheel, a pinch, a drag of the picture, and the
/// scroll values for a new size of the picture. The view model decides each value.
fn bind_zoom(app: &Rc<App>) {
    zoom::bind(app);
    let scroll = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    scroll.set_propagation_phase(gtk::PropagationPhase::Capture);
    let a = app.clone();
    let pointer = pointer_on(&app.ui.viewer_scroll);
    scroll.connect_scroll(move |c, _, dy| {
        let ctrl = c
            .current_event_state()
            .contains(gdk::ModifierType::CONTROL_MASK);
        let pixels = c.unit() == gdk::ScrollUnit::Surface;
        match scrolled(&a, dy, pixels, ctrl, pointer.get()) {
            true => glib::Propagation::Stop,
            false => glib::Propagation::Proceed,
        }
    });
    app.ui.viewer_scroll.add_controller(scroll);
    let pinch = gtk::GestureZoom::new();
    pinch.set_propagation_phase(gtk::PropagationPhase::Capture);
    // The scale since the begin, and the place between the fingers.
    let last = Rc::new(StdCell::new((1.0, (0.0, 0.0))));
    let (a, l) = (app.clone(), last.clone());
    pinch.connect_begin(move |g, _| {
        // The pan, the swipe and the double click lose the fingers until they leave the screen.
        a.zoom.pinch.set(true);
        g.set_state(gtk::EventSequenceState::Claimed);
        // The swipe of GTK did not see the second finger yet, so the claim does not stop it. It comes back with the next one.
        for swipe in rest(&a).iter().filter(|g| g.is::<gtk::GestureSwipe>()) {
            swipe.set_propagation_phase(gtk::PropagationPhase::None);
        }
        l.set((1.0, g.bounding_box_center().unwrap_or_default()));
    });
    let a = app.clone();
    pinch.connect_end(move |_, _| a.zoom.pinch.set(false));
    let a = app.clone();
    pinch.connect_scale_changed(move |g, scale| {
        let (old, from) = last.get();
        let to = g.bounding_box_center().unwrap_or(from);
        last.set((scale, to));
        pinched(&a, scale / old, from, to);
    });
    app.ui.viewer_scroll.add_controller(pinch);
    let drag = gtk::GestureDrag::new();
    // Before the gestures of the scrolled window: `rest` must not end the ones of this finger.
    drag.set_propagation_phase(gtk::PropagationPhase::Capture);
    let start = Rc::new(StdCell::new((0.0, 0.0)));
    let (a, s) = (app.clone(), start.clone());
    drag.connect_drag_begin(move |_, _, _| {
        rest(&a);
        let (h, v) = adjustments(&a.ui);
        s.set((h.value(), v.value()));
    });
    let a = app.clone();
    drag.connect_drag_update(move |_, dx, dy| {
        if !viewing(&a).is_some_and(|m| m.viewer_pans()) {
            return;
        }
        let (h, v) = adjustments(&a.ui);
        let (sx, sy) = start.get();
        for (adj, s, d) in [(h, sx, dx), (v, sy, dy)] {
            adj.set_value(viewer::Zoom::drag(s, d, adj.upper(), adj.page_size()));
        }
    });
    app.ui.viewer_scroll.add_controller(drag);
    rest(app);
    let (h, v) = adjustments(&app.ui);
    for (axis, adj) in [(0, h), (1, v)] {
        let a = app.clone();
        // A new size of the picture or of the view: the view model gives the value.
        adj.connect_changed(move |adj| {
            if let Some(m) = viewing(&a) {
                let value = m.viewer_scroll_value(axis, adj.upper(), adj.page_size());
                if value != adj.value() {
                    adj.set_value(value);
                    // GTK loses the allocation that this asks for when a layout runs now, as in a resize.
                    let port = a.ui.viewer_picture.ancestor(gtk::Viewport::static_type());
                    glib::idle_add_local_once(move || {
                        if let Some(p) = port {
                            p.queue_allocate();
                        }
                    });
                }
            }
            report_viewer(&a);
        });
        let a = app.clone();
        adj.connect_value_changed(move |adj| {
            if let Some(m) = viewing(&a) {
                m.viewer_moved(axis, adj.value(), adj.upper(), adj.page_size());
                // GTK keeps the drawing of the picture in a pan, but the new part needs other tiles.
                a.ui.viewer_picture.queue_draw();
            }
        });
    }
}

/// Gives the model the size of the view of the picture in pixels of the display, for the neighbour pictures (VIEW-026).
fn report_viewer(app: &App) {
    let scale = app.ui.window.surface().map_or(1.0, |s| s.scale());
    let (w, h) = view_size(&app.ui);
    if let Some(m) = viewing(app) {
        let side = |s: f64| (s * scale).round() as u32;
        m.set_viewer_scale(scale);
        m.set_viewer_view((side(w), side(h)));
        zoom::show(app, &m);
    }
    // A layout runs now, and it loses a new size of another widget.
    let a = app.full.app();
    glib::idle_add_local_once(move || {
        if let Some(app) = a.upgrade().filter(|a| !a.has_left()) {
            zoom::show_sliders(&app);
            strip::show(&app);
        }
    });
}

fn adjustments(ui: &Ui) -> (gtk::Adjustment, gtk::Adjustment) {
    (
        ui.viewer_scroll.hadjustment(),
        ui.viewer_scroll.vadjustment(),
    )
}

/// Copies the viewer state of `model` into the viewer widgets.
fn show_viewer(app: &App, model: &GridModel) {
    if viewing(app).as_ref() != Some(model) {
        // The handler of an old model after a library change, or of the page that does not show.
        show(app);
        return;
    }
    fill_viewer(app, model);
    show(app);
    // The label also changes when an image arrives. A setting of the view keeps the focus then.
    if preferences::view_has_focus(app) {
        return;
    }
    // A control of the full screen keeps it too, and a dialog over a slideshow.
    let dialog = app.ui.window.visible_dialog().is_some();
    if model.viewer_open() && (dialog || fullscreen::has_focus(app) || zoom::has_focus(app)) {
        return;
    }
    focus_photos(app);
}

/// Gives the keyboard focus to the viewer, or to the grid.
fn focus_photos(app: &App) {
    if viewing(app).is_some_and(|m| m.viewer_open()) {
        app.ui.viewer_picture.grab_focus();
    } else {
        shown_pane(app).view.grab_focus();
    }
}

fn fill_viewer(app: &App, model: &GridModel) {
    let (open, label, size) = (
        model.viewer_open(),
        model.viewer_label(),
        model.viewer_zoom_size(view_size(&app.ui)),
    );
    if !open {
        app.ui.motion.end();
    }
    show_picture(app, model);
    let picture = &app.ui.viewer_picture;
    zoom::show(app, model);
    prepare_soon(app, model);
    match size {
        Some((w, h)) => {
            picture.set_size_request(w.round() as i32, h.round() as i32);
            // The viewport tells the new size only after it gave the picture its place, which is too late for the pan.
            let (x, y) = adjustments(&app.ui);
            for (adj, size) in [(x, w), (y, h)] {
                adj.set_upper(size.round().max(adj.page_size()));
            }
        }
        None => picture.set_size_request(-1, -1),
    }
    picture.update_property(&[gtk::accessible::Property::Label(&label)]);
    show_panel(app, model);
    app.ui.viewer_video.set_visible(model.viewer_video());
    let message = model.viewer_message();
    app.ui.viewer_message.set_text(&message);
    app.ui.viewer_message.set_visible(!message.is_empty());
    fullscreen::shown(app);
}

/// Runs [`prepare`] when the frames of a step are over. A step starts its transition after its new picture, and at the end
/// of the transition, another thread frees the old full image: the memory for a copy would wait for it.
fn prepare_soon(app: &App, model: &GridModel) {
    let (picture, motion) = (app.ui.viewer_picture.clone(), app.ui.motion.clone());
    let model = model.downgrade();
    glib::timeout_add_local_once(Duration::from_millis(100), move || {
        if let Some(m) = model.upgrade() {
            prepare(&picture, &motion, &m);
        }
    });
}

/// Gives the image of the next step to the picture of the viewer. Only while nothing moves: the copy to the GPU can take
/// longer than a frame.
fn prepare(picture: &gtk::Picture, motion: &Motion, model: &GridModel) {
    let shown = picture.paintable().and_downcast::<Sharp>();
    // Another page can have the viewer by now, with another model.
    let own = |p: &Sharp| model.viewer_image().is_some_and(|i| p.shows(&i));
    if let Some(p) = shown.filter(|p| !motion.runs() && own(p)) {
        p.set_ahead(model.viewer_ahead().filter(|_| model.viewer_settled()));
    }
}

/// Gives the image of the viewer to its picture. Only a new image changes the paintable: a zoom keeps it, so the GPU gets
/// no second upload. The full image goes into the paintable of its photo ([`Sharp`]). In a transition, a picture that has
/// an image keeps it until the end.
fn show_picture(app: &App, model: &GridModel) {
    let (picture, generation) = (&app.ui.viewer_picture, model.viewer_image_generation());
    let waits = app.ui.motion.runs() && picture.paintable().is_some();
    if generation == app.shown.get() || waits {
        return;
    }
    let (photo, full) = (model.viewer_photo(), model.viewer_full());
    let old = picture.paintable().and_downcast::<Sharp>();
    let old = old.filter(|p| full && p.photo() == photo);
    match (model.viewer_image(), old) {
        (Some(image), Some(old)) => old.set_full(&image),
        (image, _) => {
            let new =
                image.map(|t| Sharp::new(picture, photo, &t, full, &|px| app.vault.bytes(px)));
            picture.set_paintable(new.as_ref());
        }
    }
    app.shown.set(generation);
}

/// Shows the toast of a trash or a restore (LIB-012), with the Undo button when the view model gives one. The toast
/// shows text, not markup: a file name can have `<` or `&`.
fn show_toast(app: &App, model: &GridModel) {
    if app.open.borrow().as_ref() != Some(model) {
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

/// One cell of the library grid. Each live widget costs time in each layout, so a cell has only the picture. The picture
/// draws the indicators too.
struct Cell {
    picture: Thumb,
    /// The accessible label of the picture.
    label: RefCell<String>,
    texts: OnceCell<Texts>,
}

/// The widgets of `trash-marks.blp`: the texts of a cell of the trash (LIB-051). A cell gets them when it must show one of them.
struct Texts {
    root: gtk::Overlay,
    photo: gtk::Label,
    video: gtk::Label,
    trouble: gtk::Box,
    trouble_text: gtk::Label,
}

impl Texts {
    fn new() -> Self {
        let cb = gtk::Builder::from_resource(&format!("{RESOURCES}/trash-marks.ui"));
        Self {
            root: object(&cb, "cell"),
            photo: object(&cb, "photo_name"),
            video: object(&cb, "video_name"),
            trouble: object(&cb, "trouble"),
            trouble_text: object(&cb, "trouble_text"),
        }
    }

    fn show(&self, item: &GridItem, caption: &vgrid::Caption) {
        let (video, empty) = (item.video().is_some(), item.thumb().is_none());
        for (label, on) in [(&self.photo, !video), (&self.video, video)] {
            label.set_text(&caption.name);
            label.set_visible(on && empty && Self::needed(item, caption));
        }
        self.trouble.set_visible(caption.mark.is_some());
        self.trouble_text.set_text(caption.mark.unwrap_or_default());
    }

    /// A photo that loads, or that has its picture, shows no text. The widgets of the texts take most of the time of a new cell, and
    /// the grid makes some hundred cells in one frame.
    fn needed(item: &GridItem, caption: &vgrid::Caption) -> bool {
        item.video().is_some() || caption.mark.is_some()
    }
}

impl Cell {
    fn new() -> Self {
        Self {
            picture: Thumb::new(),
            label: RefCell::default(),
            texts: OnceCell::new(),
        }
    }

    /// Copies the values of `item` into the widgets of `li`.
    fn show(&self, li: &gtk::ListItem, item: &GridItem) {
        let caption = item.caption();
        self.picture
            .set_tooltip_text(caption.as_ref().map(|c| c.label.as_str()));
        // The overlay around the picture. A cell that comes back can have another one than before.
        let around = caption.filter(|c| Texts::needed(item, c)).map(|c| {
            let t = self.texts.get_or_init(Texts::new);
            t.show(item, &c);
            &t.root
        });
        let child: &gtk::Widget = around.map_or(self.picture.upcast_ref(), |o| o.upcast_ref());
        if li.child().as_ref() != Some(child) {
            li.set_child(gtk::Widget::NONE);
            if let Some(t) = self.texts.get() {
                t.root.set_child(gtk::Widget::NONE);
            }
            if let Some(o) = around {
                o.set_child(Some(&self.picture));
            }
            li.set_child(Some(child));
        }
        // A cell with a text shows no indicator: they take the same place.
        let marks = around.map_or_else(|| item.marks(), |_| vgrid::Marks::default());
        self.picture
            .show(item.thumb().as_ref(), item.video(), marks);
        let label = item.label();
        if *self.label.borrow() != label {
            self.picture
                .update_property(&[gtk::accessible::Property::Label(&label)]);
            self.label.replace(label);
        }
    }
}

/// Copies the error, the current work and the library page into the widgets. The values are copied out before the
/// first GTK call.
fn show(app: &App) {
    let error = app.main.borrow().error().cloned();
    let ui = &app.ui;
    ui.error_revealer.set_reveal_child(error.is_some());
    if let Some(e) = error {
        ui.error_what.set_text(&e.what);
        ui.error_action.set_text(&e.action);
        ui.error_action.set_visible(!e.action.is_empty());
    }
    work::show(app);
    let (items, viewing) = app
        .open
        .borrow()
        .as_ref()
        .map_or((0, false), |m| (m.n_items() as usize, m.viewer_open()));
    let child = match app.vault.closing() {
        true => "closing",
        false if app.vault.in_view() && items == 0 => "empty-lock",
        false => match app.library.borrow().page().child(items, viewing) {
            "empty" if app.open.borrow().as_ref().is_some_and(|m| m.hides_all()) => "no-new",
            child => child,
        },
    };
    ui.library.set_visible_child_name(child);
    trash::show_page(app);
    events::show_page(app);
    preferences::show_folder(app);
    set_actions(app);
    if !self::viewing(app).is_some_and(|m| m.viewer_open()) {
        fullscreen::leave(app);
    }
}

/// Sets which actions on photos work. They work only on what the window shows: the grid or the viewer, with no dialog
/// over it. A key of an action that is off goes to the widget with the focus, for example to the settings of the view.
fn set_actions(app: &App) {
    let ui = &app.ui;
    let library = ui.stack.visible_child_name();
    let shows = |child| ui.library.visible_child_name().is_some_and(|c| c == child);
    let preferences = preferences::is_open(app);
    let library = library.is_some_and(|p| p == vm::PAGES[0]);
    if !(library || has_photo(app)) || app.vault.in_view() {
        preferences::close_view(app);
    }
    library_row::show(app, library);
    let import = events::has_grid(app);
    let viewer = current(app).is_some_and(|m| m.viewer_open());
    ui.pane
        .label
        .set_visible(library && shows("grid") || import && !viewer);
    let selected = |p: &Pane| p.view.model().map_or(0, |s| s.selection().size());
    // The two grids have one line.
    let mut text = selection_text(selected(grid_pane(app)));
    // The row with *Clear Filter* can be hidden.
    let filter = |m: &GridModel| m.new_only() && !m.filter_waits();
    if !import && app.open.borrow().as_ref().is_some_and(filter) {
        text.push_str(vgrid::NEW_ONLY);
    }
    ui.pane.label.set_text(&text);
    let free = !app.import_ui.is_open() && !app.vault.dialog_open() && !preferences;
    let shown = (import || library && (shows("grid") || shows("viewer")))
        && free
        && !preferences::view_has_focus(app);
    // The viewer still goes to the next picture.
    let ready = shown && !filter_waits(app);
    let works = app.trash.busy();
    let set = |model: Option<GridModel>, name, on: &dyn Fn(&GridModel) -> bool| {
        let action = ui.window.lookup_action(name);
        if let Some(a) = action.and_downcast::<gio::SimpleAction>() {
            a.set_enabled(model.as_ref().is_some_and(on));
        }
    };
    let library = !app.vault.in_view();
    // The library, its page and the import stay the same behind the settings dialog.
    for name in [
        vm::SHOW_PAGE,
        vm::VIEW_SETTINGS,
        vm::CLEAR_FILTER,
        vm::import::IMPORT_FOLDER,
        lib::USE_DEFAULT_LIBRARY,
    ] {
        let action = ui.window.lookup_action(name);
        if let Some(a) = action.and_downcast::<gio::SimpleAction>() {
            a.set_enabled(library && !preferences);
        }
    }
    // The page that shows has its own model. A command of the trash has the files of the page.
    let entries = trash::is_shown(app) && app.trash.shows_entries() && free && !works;
    let fresh = !import || app.events.is_fresh();
    // The trash gets the photo of the grid, and the viewer can show another picture of its series or its versions.
    let own = current(app).is_none_or(|m| m.viewer_flipped().is_none());
    set(app.open.borrow().clone(), vgrid::TRASH, &|m| {
        // The next picture of a slideshow can come right before the key.
        ready && fresh && own && library && !works && !m.trash_runs() && !app.full.moves()
    });
    let one = |m: &GridModel| m.viewer_open() || selected(shown_pane(app)) == 1;
    set(viewing(app), vgrid::OPEN_LOCATION, &|m| {
        (ready || entries) && !app.vault.busy() && one(m)
    });
    // The toast and Ctrl+Z are on each page.
    set(app.open.borrow().clone(), vgrid::UNDO_TRASH, &|m| {
        free && library && !works && m.can_undo()
    });
    let report = app.import_ui.viewed().is_some();
    for (_, name, _) in viewer::ACTIONS {
        set(viewing(app), name, &|m| {
            (shown || entries || report) && m.viewer_actions_enabled()
        });
    }
    set(viewing(app), viewer::DETAILS, &|m| {
        (shown || entries || report) && m.viewer_actions_enabled() && !app.full.is_on()
    });
    fullscreen::update_actions(app, shown || entries);
    give::update_action(app, ready);
    trash::update_actions(app, free && library);
    vault::update_actions(app, ready);
    zoom::show_sliders(app);
    size::show(app);
    strip::show(app);
    strip::show_buttons(app);
}

#[cfg(test)]
pub mod tests {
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
        check_ids("tb", include_str!("ui/pages/trash.blp"), 1);
        check_ids("cb", include_str!("ui/trash-marks.blp"), 5);
        let work = include_str!("work.rs").replace("object(b,", "object(&b,");
        for (var, template, n) in [
            ("b", include_str!("ui/window.blp"), 4),
            ("lb", include_str!("ui/work.blp"), 2),
            ("rb", include_str!("ui/work-row.blp"), 5),
        ] {
            check_ids_in(&work, var, template, n);
        }
        let page = include_str!("ui/pages/trash.blp");
        for id in ["confirm", "result", "lines", "scroll"] {
            assert!(
                has_object(include_str!("ui/trash-dialogs.blp"), id),
                "no {id}"
            );
        }
        check_ids_in(
            &include_str!("trash.rs").replace("object(tb", "object(&tb"),
            "tb",
            page,
            6,
        );
        let controls = include_str!("ui/fullscreen.blp");
        check_ids_in(include_str!("fullscreen.rs"), "fb", controls, 5);
        for id in ["place", "buttons", "previous", "next", "locked"] {
            assert!(has_object(controls, id), "no {id}");
        }
        check_ids_in(
            include_str!("preferences.rs"),
            "pb",
            include_str!("ui/preferences.blp"),
            2,
        );
        check_ids_in(
            include_str!("preferences.rs"),
            "b",
            include_str!("ui/window.blp"),
            4,
        );
        check_ids_in(
            &include_str!("library_row.rs").replace("object(b,", "object(&b,"),
            "b",
            include_str!("ui/window.blp"),
            4,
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
            include_str!("report.rs"),
            "rb",
            include_str!("ui/import-row.blp"),
            7,
        );
        check_ids_in(
            include_str!("report.rs"),
            "pb",
            include_str!("ui/import-preview.blp"),
            5,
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
    pub fn wait(what: &str, done: &dyn Fn() -> bool) {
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
        each_icon_needs_no_theme();
        crate::sharp::tests::the_tiles_have_no_lines_between_them();
        crate::sharp::tests::an_erased_picture_draws_nothing();
        crate::strip::tests::a_closed_row_and_a_closed_menu_keep_no_name();
        let mut columns = Vec::new();
        for (width, import) in [(960, false), (960, true), (1260, false), (1260, true)] {
            let app = new_window(&gapp);
            app.ui.window.set_default_size(width, 640);
            wait("window", &|| app.ui.window.width() >= width - 100);
            let grid = &app.ui.pane.view;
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
            the_indicators_draw_in_their_corner(&app, &model);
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
        a_cell_changes_between_its_marks(&gapp);
        each_design_shows_its_pictures(&gapp);
        the_names_of_the_pages_are_whole(&gapp);
        the_gaps_stay_equal_at_a_resize(&gapp);
        a_permanent_scrollbar_leaves_the_grid_at_rest(&gapp);
        the_wheel_glides(&gapp);
        the_ruler_scrolls(&gapp);
        the_row_slides_over_the_grid(&gapp);
        a_new_order_keeps_the_place(&gapp);
        for split in [Kind::Month, Kind::Day] {
            a_view_with_sections_has_each_cell_in_its_place(&gapp, split);
        }
        a_picture_moves_between_its_cell_and_the_viewer(&gapp);
        a_step_shows_the_ready_neighbour(&gapp);
        the_wheel_and_a_pinch_zoom_at_their_place(&gapp);
        the_slider_shows_and_sets_the_scale(&gapp);
        the_pictures_change_their_size(&gapp);
        the_viewer_fills_the_screen(&gapp);
        the_view_of_the_viewer_keeps_its_size(&gapp);
        the_panel_waits_while_the_picture_moves(&gapp);
        the_view_changes_behind_the_viewer(&gapp);
        shift_goes_from_what_the_window_shows(&gapp);
        the_menu_works_on_the_selection(&gapp);
        a_finger_selects_more_pictures(&gapp);
        a_cast_has_a_limit(&gapp);
        ctrl_z_belongs_to_a_text_field(&gapp);
        the_settings_keep_the_focus_and_the_window(&gapp);
        a_change_of_the_settings_is_safe(&gapp);
        // The next tests have the same X server. It has no window manager, so the place of the pointer can decide which
        // window has the focus. Xvfb starts with the pointer in the middle.
        input(640, 512, "abs");
    }

    /// VIEW-017: the row of the library slides over the grid: the scroll position stays, and the grid gets no layout in the
    /// slide. A small tremble and a scroll by the program do not move the row. With the speed *Off*, it does not slide.
    /// At the top, the first pictures are below the row, and a new order and an import keep the view there.
    #[cfg(feature = "uitest")]
    fn the_row_slides_over_the_grid(gapp: &adw::Application) {
        for split in VIEWS {
            let app = shown_grid(gapp, 960);
            let area = &app.ui.pane.area;
            area.set_split(split);
            app.settings.borrow_mut().transition_ms = 1000;
            let settings = app.settings.borrow().clone();
            let _ = app.library.borrow_mut().opened("/".into(), &settings);
            show(&app);
            app.ui.library.set_visible_child_name("grid");
            set_actions(&app);
            let adj = app.ui.pane.scroll.vadjustment();
            let edge = || library_row::edge(&app).0;
            let height = library_row::edge(&app).1;
            assert!(height > 20.0, "{height}");
            let model = app.open.borrow().clone().unwrap();
            let picture = |pos| f64::from(area.picture_at(pos).unwrap().y());
            let settled = || {
                let (before, end) = (
                    area.layouts(),
                    std::time::Instant::now() + Duration::from_millis(200),
                );
                wait("rest", &|| std::time::Instant::now() > end);
                area.layouts() == before
            };
            wait("rest", &settled);
            assert_eq!((adj.value(), edge()), (-height, height), "{split:?}");
            assert!(picture(0) >= height, "the first picture is below the row");
            model.reload(entries(3000));
            wait("rest", &settled);
            assert_eq!((adj.value(), edge()), (-height, height), "{split:?}");

            // The slide. The scroll itself needs one layout.
            adj.set_value(700.0);
            wait("the first step", &|| edge() < height);
            let (layouts, cell) = (area.layouts(), picture(40));
            let steps = RefCell::new(vec![edge()]);
            wait("the end of the slide", &|| {
                let y = edge();
                if steps.borrow().last() != Some(&y) {
                    steps.borrow_mut().push(y);
                }
                y == 0.0
            });
            let now = (area.layouts(), adj.value(), picture(40));
            assert_eq!(now, (layouts, 700.0, cell), "{split:?}");
            let steps = steps.take();
            assert!(steps.len() > 3, "{steps:?}");
            assert!(steps.is_sorted_by(|a, b| a >= b), "{steps:?}");

            // No row for a tremble. Control: for a longer way.
            for v in [695.0, 702.0, 694.0, 700.0] {
                adj.set_value(v);
            }
            wait("rest", &settled);
            assert_eq!(edge(), 0.0);
            // A scroll by the program, up and down.
            area.focus_item(0);
            wait("the row at the top", &|| edge() == height);
            assert_eq!(adj.value(), -height);
            app.settings.borrow_mut().transition_ms = 0;
            area.focus_item(2000);
            wait("rest", &settled);
            assert!(adj.value() > 1000.0);
            assert_eq!(edge(), height);
            adj.set_value(adj.value() + 20.0);
            wait("the row goes at once", &|| edge() == 0.0);
            let at = adj.value();
            area.focus_item(1000);
            wait("rest", &settled);
            assert!(adj.value() < at - 1000.0);
            assert_eq!(edge(), 0.0);
            adj.set_value(adj.value() - 20.0);
            wait("the row comes at once", &|| edge() == height);
            // The picture that gets the focus is below the row.
            app.ui.pane.view.grab_focus();
            area.focus_item(500);
            wait("rest", &settled);
            let below = height + f64::from(thumb::GAP / 2);
            assert_eq!(picture(500), below);

            // The menu of a picture above the view, with a hidden row, is at the new place of the picture.
            adj.set_value(adj.value() + 1000.0);
            wait("the row goes at once", &|| edge() == 0.0);
            wait("rest", &settled);
            let menu = area.show_focused().unwrap().1;
            wait("rest", &settled);
            assert_eq!((f64::from(menu.y()), picture(500)), (below, below));

            // The row comes below the pointer while the wheel glides: the next notch joins the glide.
            adj.set_value(1000.0);
            adj.set_value(3000.0);
            wait("rest", &settled);
            assert_eq!(edge(), 0.0);
            let zero = gtk::graphene::Point::new(400.0, 20.0);
            let at = area.compute_point(&app.ui.window, &zero).unwrap();
            let (dx, dy) = app.ui.window.surface_transform();
            let (x, y) = (f64::from(at.x()) + dx, f64::from(at.y()) + dy);
            let (x, y, step) = (x as i32, y as i32, adj.page_size().powf(2.0 / 3.0));
            input(x, y, "abs");
            for _ in 0..4 {
                input(x, y, "b4c");
            }
            wait("the row comes at once", &|| edge() == height);
            input(x + 1, y, "abs");
            for _ in 0..4 {
                input(x, y, "b4c");
            }
            wait("rest", &settled);
            let way = 3000.0 - adj.value();
            assert!((way - 8.0 * step).abs() <= 3.0, "{way}, 8 of {step}");

            // The full screen, from a place where a part of the first pictures is behind the row.
            adj.set_value(-20.0);
            wait("rest", &settled);
            let a = app.clone();
            model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
            app.ui.pane.view.emit_by_name::<()>("activate", &[&8u32]);
            wait("the viewer", &|| model.viewer_open());
            let act = |name: &str| app.ui.window.lookup_action(name).unwrap().activate(None);
            for on in [true, false] {
                act(viewer::FULLSCREEN);
                wait("the full screen", &|| app.full.is_on() == on);
            }
            act("viewer-close");
            wait("the grid", &|| !model.viewer_open());
            wait("rest", &settled);
            assert_eq!((adj.value(), edge()), (-20.0, height));
            app.ui.window.destroy();
        }
    }

    /// VIEW-016: a live cell draws the indicators in the top corner at the end of a line, from the edge: orange, red, blue and
    /// green, and RAW below. They mirror with the direction of the text, and they go.
    #[cfg(feature = "uitest")]
    fn the_indicators_draw_in_their_corner(app: &Rc<App>, model: &GridModel) {
        let cell = app.ui.pane.view.first_child().unwrap();
        let thumb = Thumb::of_cell(&cell).unwrap();
        let em = thumb::em(&thumb);
        let size = thumb.width();
        assert!(size > 100, "no layout: {size}");
        let colors = |y: f32, rtl: bool| -> Vec<char> {
            let snapshot = gtk::Snapshot::new();
            use gtk::subclass::prelude::{ObjectSubclassIsExt, WidgetImpl};
            WidgetImpl::snapshot(thumb.imp(), &snapshot);
            let Some(node) = snapshot.to_node() else {
                return Vec::new();
            };
            let renderer = gtk::prelude::NativeExt::renderer(&app.ui.window).unwrap();
            let side = size as f32;
            let area = gtk::graphene::Rect::new(0.0, 0.0, side, side);
            let texture = renderer.render_texture(&node, Some(&area));
            let mut bytes = vec![0; (size * size * 4) as usize];
            texture.download(&mut bytes, size as usize * 4);
            // The colors of one line of pixels, from the end side. A color that comes again after another one counts again.
            let mut out = Vec::new();
            for x in 0..size {
                let x = if rtl { x } else { size - 1 - x };
                let at = ((y as i32 * size + x) * 4) as usize;
                let near = |b: u8, g: u8, r: u8| {
                    let of = |i: usize, v: u8| bytes[at + i].abs_diff(v) < 12;
                    of(0, b) && of(1, g) && of(2, r)
                };
                let c = if near(0, 120, 255) {
                    'o'
                } else if near(36, 27, 224) {
                    'r'
                } else if near(216, 113, 28) {
                    'b'
                } else if near(79, 127, 27) {
                    'g'
                } else {
                    continue;
                };
                if out.last() != Some(&c) {
                    out.push(c);
                }
            }
            out
        };
        let load = |versions, frames, dots: (bool, bool)| {
            let row = |id| vernicia_core::grid::Row {
                id,
                video: false,
                seconds: None,
                versions,
                frames,
                unseen: dots.0,
                changed: dots.1,
                raw: false,
                file: None,
            };
            model.page_loaded(0, Some((0..128).map(row).collect()));
        };
        // Near the top of the bubbles, over their texts: each bubble is one color there.
        let line = thumb::GAP as f32 / 2.0 + (0.45 * em).round() + 0.35 * em;
        for rtl in [false, true] {
            thumb.set_direction(match rtl {
                true => gtk::TextDirection::Rtl,
                false => gtk::TextDirection::Ltr,
            });
            for (versions, frames, dots, want) in [
                (3, 120, (true, true), "orbg"),
                (1, 3, (true, false), "ob"),
                (2, 1, (false, true), "rg"),
                (1, 0, (false, false), ""),
            ] {
                load(versions, frames, dots);
                assert_eq!(String::from_iter(colors(line, rtl)), want, "rtl: {rtl}");
            }
            load(3, 120, (true, true));
            let bottom = size as f32 - line;
            assert!(colors(bottom, rtl).is_empty(), "control: the bottom");
            model.set_indicators(false);
            assert!(colors(line, rtl).is_empty(), "the setting is off");
            model.set_indicators(true);
        }
        thumb.set_direction(gtk::TextDirection::None);
        load(1, 0, (false, false));
    }

    /// EVT-031: with each design, an object has the size of a cell. It shows the pictures that the design has room for, and with
    /// fewer pictures no place is empty. Control: the designs do not draw the same.
    #[cfg(feature = "uitest")]
    fn each_design_shows_its_pictures(gapp: &adw::Application) {
        use crate::object::{Content, Object, Picture};
        use gtk::subclass::prelude::{ObjectSubclassIsExt, WidgetImpl};
        use vernicia_core::settings::ObjectDesign as D;
        let app = shown_grid(gapp, 1000);
        let cell = Thumb::of_cell(&app.ui.pane.view.first_child().unwrap()).unwrap();
        wait("the cell", &|| cell.width() > 0);
        let want = (cell.width(), cell.height());
        let object = Object::new();
        app.ui.toast_overlay.set_child(Some(&object));
        wait("the object", &|| object.is_mapped() && object.width() > 0);
        let size = object.width();
        assert_eq!((size, object.height()), want);
        // Each picture has its own full channels, and the shade below the text keeps them.
        let plain = |mask: u8| Picture {
            texture: Some(thumb::texture(
                &vgrid::Thumb::new(
                    40,
                    30,
                    [mask & 1, mask >> 1 & 1, mask >> 2, 1]
                        .map(|c| c * 255)
                        .repeat(40 * 30),
                ),
                40 * 4,
            )),
            video: false,
        };
        let mut drawn = std::collections::BTreeSet::new();
        for (design, rooms) in [
            (D::Tiles, [1, 2, 4]),
            (D::OneLarge, [1, 2, 4]),
            (D::Stack, [1, 1, 1]),
            (D::Fan, [1, 2, 3]),
            (D::Strip, [1, 2, 5]),
            (D::Folder, [1, 2, 2]),
        ] {
            for (pictures, room) in [1, 2, 5].into_iter().zip(rooms) {
                object.show(
                    Content {
                        title: "Title".into(),
                        count: "248 pictures".into(),
                        icon: false,
                        pictures: (1..=pictures).map(plain).collect(),
                    },
                    design,
                );
                let snapshot = gtk::Snapshot::new();
                WidgetImpl::snapshot(object.imp(), &snapshot);
                let node = snapshot.to_node().unwrap();
                let renderer = gtk::prelude::NativeExt::renderer(&app.ui.window).unwrap();
                let side = size as f32;
                let area = gtk::graphene::Rect::new(0.0, 0.0, side, side);
                let mut bytes = vec![0; (size * size * 4) as usize];
                let texture = renderer.render_texture(&node, Some(&area));
                texture.download(&mut bytes, size as usize * 4);
                // The pixels of each picture, and in place 0 the ones with nothing.
                let mut parts = [0; 6];
                for y in thumb::GAP..size - thumb::GAP {
                    for x in thumb::GAP..size - thumb::GAP {
                        let at = ((y * size + x) * 4) as usize;
                        let p = &bytes[at..at + 4];
                        let mask = usize::from(p[2] > 40)
                            | usize::from(p[1] > 40) << 1
                            | usize::from(p[0] > 40) << 2;
                        if p[3] == 0 {
                            parts[0] += 1;
                        } else if (1..6).contains(&mask) {
                            parts[mask] += 1;
                        }
                    }
                }
                let what = format!("{design:?} with {pictures}: {parts:?}");
                let part = |n: i32| n as f32 / (size * size) as f32;
                let seen = parts[1..].iter().filter(|n| part(**n) > 0.01).count();
                assert_eq!(seen, room, "{what}");
                if matches!(design, D::Tiles | D::OneLarge | D::Strip) {
                    assert!(part(parts[0]) < 0.06, "{what}");
                }
                drawn.insert((pictures, parts));
            }
        }
        assert!(drawn.len() > 14, "control: {drawn:?}");
        app.ui.window.destroy();
    }

    /// The names of the symbolic icons in the sources and the templates of `dir`.
    #[cfg(feature = "uitest")]
    fn used_icons(dir: &Path, all: &mut std::collections::BTreeSet<String>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                used_icons(&path, all);
            } else if path.extension().is_some_and(|e| e == "rs" || e == "blp") {
                let text = std::fs::read_to_string(&path).unwrap();
                let names = text.split('"').filter(|s| s.ends_with("-symbolic"));
                all.extend(names.filter(|n| *n != "-symbolic").map(str::to_owned));
            }
        }
    }

    /// Each icon shows on a system whose icon theme does not exist: GTK has it, or the GResource of vernicia. Control: a
    /// name that nobody has gives no icon.
    #[cfg(feature = "uitest")]
    fn each_icon_needs_no_theme() {
        let mut names = std::collections::BTreeSet::new();
        used_icons(&Path::new(UI).join(".."), &mut names);
        assert!(names.len() > 10, "the scan found only {names:?}");
        let settings = gtk::Settings::default().unwrap();
        let icons = gtk::IconTheme::for_display(&gdk::Display::default().unwrap());
        let folders = icons.search_path();
        settings.set_gtk_icon_theme_name(Some("no-such-theme"));
        icons.set_search_path(&[]);
        assert!(!icons.has_icon("no-such-icon"), "control");
        names.retain(|n| !icons.has_icon(n));
        assert!(names.is_empty(), "no icon without a theme: {names:?}");
        settings.reset_property("gtk-icon-theme-name");
        let folders: Vec<&Path> = folders.iter().map(PathBuf::as_path).collect();
        icons.set_search_path(&folders);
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
            let v = app.ui.pane.scroll.vadjustment();
            app.ui.pane.view.width() > 0 && v.upper() > v.page_size()
        });
        app
    }

    /// VIEW-040: with more pictures than the limit, a message shows and the program does not start. Control: with the most
    /// pictures, vernicia asks for their files.
    #[cfg(feature = "uitest")]
    fn a_cast_has_a_limit(gapp: &adw::Application) {
        let app = shown_grid(gapp, 960);
        let none = PathBuf::from("/nonexistent/sjurygg");
        app.cast.program.replace(Some(none));
        let selection = app.ui.pane.view.model().unwrap();
        for (n, why) in [(1000, "have no file"), (1001, "at most 1000 pictures")] {
            selection.select_range(0, n, true);
            glib::MainContext::default().block_on(give::start(app.clone()));
            let e = app.main.borrow().error().cloned().unwrap();
            assert!(e.what.contains(why), "{n}: {}", e.what);
            app.main.borrow_mut().dismiss_error();
        }
        app.ui.window.destroy();
    }

    /// VIEW-006: a library that just fits, with a scrollbar that takes room from the grid. GTK tries both widths in one
    /// layout, and one more column fits without the scrollbar. The columns stay the same then.
    #[cfg(feature = "uitest")]
    fn a_permanent_scrollbar_leaves_the_grid_at_rest(gapp: &adw::Application) {
        let settings = gtk::Settings::default().unwrap();
        settings.set_gtk_overlay_scrolling(false);
        for split in VIEWS {
            let app = shown_grid(gapp, 700);
            let (window, area, grid) = (&app.ui.window, &app.ui.pane.area, &app.ui.pane.view);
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

    /// Items as in the trash, with two versions: each second one is a video.
    #[cfg(feature = "uitest")]
    struct Entries;

    #[cfg(feature = "uitest")]
    impl vgrid::Source for Entries {
        fn rows(&self, model: &GridModel, page: usize, ids: Vec<i64>) {
            let row = |id| vernicia_core::grid::Row {
                id,
                video: id % 2 == 1,
                seconds: None,
                versions: 2,
                frames: 0,
                unseen: false,
                changed: false,
                raw: false,
                file: None,
            };
            model.page_loaded(page, Some(ids.into_iter().map(row).collect()));
        }

        fn thumb(
            &self,
            _: &vernicia_core::grid::FileRef,
            _: u32,
            _: vgrid::ThumbReply,
        ) -> Box<dyn FnOnce()> {
            Box::new(|| {})
        }

        fn caption(&self, id: i64) -> Option<vgrid::Caption> {
            Some(vgrid::Caption {
                label: format!("item {id}"),
                name: format!("{id}"),
                mark: None,
            })
        }
    }

    /// LIB-051, VIEW-016: the grid uses a cell again for each kind of entry. A cell with a text shows no indicator.
    #[cfg(feature = "uitest")]
    fn a_cell_changes_between_its_marks(gapp: &adw::Application) {
        use gtk::subclass::prelude::ObjectSubclassIsExt;
        let app = shown_from(gapp, 700, 3000, Rc::new(Entries));
        let model = app.open.borrow().clone().unwrap();
        let item = |i| model.item(i).and_downcast::<GridItem>().unwrap();
        let (stack, video) = (item(0), item(1));
        wait("the data", &|| {
            stack.marks().versions == 2 && video.video().is_some()
        });
        let (li, cell) = (glib::Object::new::<gtk::ListItem>(), Cell::new());
        for i in 0..4 {
            let item = if i % 2 == 0 { &stack } else { &video };
            cell.show(&li, item);
            let picture: &gtk::Widget = cell.picture.upcast_ref();
            let child = li.child().unwrap();
            let versions = cell.picture.imp().marks.get().versions;
            if i % 2 == 0 {
                assert_eq!((&child, versions), (picture, 2), "{i}");
            } else {
                let root = &cell.texts.get().expect("the name of a video").root;
                assert_eq!(&child, root.upcast_ref::<gtk::Widget>(), "{i}");
                assert_eq!(root.child().as_ref(), Some(picture), "{i}");
                assert_eq!(versions, 0, "{i}");
            }
        }
        app.ui.window.destroy();
    }

    /// UI-001: at no width, the main bar cuts the name of a page. A narrow window shows only the icons, with the names as tooltips.
    #[cfg(feature = "uitest")]
    fn the_names_of_the_pages_are_whole(gapp: &adw::Application) {
        fn shown(w: &gtk::Widget, all: &mut Vec<gtk::Widget>) {
            if w.is_mapped() {
                all.push(w.clone());
                let children = std::iter::successors(w.first_child(), |c| c.next_sibling());
                children.for_each(|c| shown(&c, all));
            }
        }
        let app = shown_grid(gapp, 1000);
        let window = &app.ui.window;
        let titles: Vec<&str> = PAGE_LOOK.iter().map(|l| l.1).collect();
        for (width, names) in [(1000, true), (864, true), (856, false), (640, false)] {
            // The default size has the borders of the window.
            window.set_default_size(width + window.default_width() - window.width(), 640);
            wait("resize", &|| window.width() == width);
            let found = || {
                let mut all = Vec::new();
                shown(window.upcast_ref(), &mut all);
                let labels = all.iter().filter_map(|w| w.downcast_ref::<gtk::Label>());
                let pages: Vec<_> = labels
                    .filter(|l| titles.contains(&l.text().as_str()))
                    .cloned()
                    .collect();
                let tip = |w: &gtk::Widget| w.tooltip_text().or_else(|| w.tooltip_markup());
                let tips = all.iter().filter_map(tip);
                let tips = tips.filter(|t| titles.contains(&t.as_str())).count();
                (pages, tips)
            };
            // The window has no content in the frame of the change.
            wait("name or tooltip of each page", &|| match names {
                true => found().0.len() == titles.len(),
                false => found() == (vec![], titles.len()),
            });
            let (labels, _) = found();
            let cut = labels.iter().any(|l| l.layout().is_ellipsized());
            assert!(!cut, "{width}: a name is cut");
        }
        window.destroy();
    }

    /// VIEW-006: in each frame of a resize, each cell has its own fixed width and the two borders are equal.
    #[cfg(feature = "uitest")]
    fn the_gaps_stay_equal_at_a_resize(gapp: &adw::Application) {
        let app = shown_grid(gapp, 700);
        let (area, grid) = (app.ui.pane.area.clone(), app.ui.pane.view.clone());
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
        let adj = app.ui.pane.scroll.vadjustment();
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
            app.ui.pane.view.add_tick_callback(move |_, _| {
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
        let adj = app.ui.pane.scroll.vadjustment();
        let model = app.open.borrow().clone().unwrap();
        let area = app.ui.pane.area.clone();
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
        let (grid, adj) = (&app.ui.pane.view, app.ui.pane.scroll.vadjustment());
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
        app.ui.pane.area.set_split(None);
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
                assert_eq!(app.ui.pane.label.text(), selection_text(want.len() as u64));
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

        // The order turns around: the view is at the top, with no selection and the focus on the first item (VIEW-017).
        // Then the filter hides some of the selected items.
        for oldest in [true, false] {
            adj.set_value(1000.0 * cell);
            still();
            selection.select_range(5, 10, true);
            grid.scroll_to(1000 * columns as u32, gtk::ListScrollFlags::FOCUS, None);
            grid.grab_focus();
            still();
            model.set_oldest_first(oldest);
            still();
            assert_eq!((adj.value(), focus()), (0.0, Some(0)));
            assert!(selection.selection().is_empty());
        }
        let new = without(&|i| i % 2 == 0);
        selection.select_range(0, 10, true);
        model.show_new_only(new);
        still();
        assert_eq!(selection.n_items(), ITEMS as u32 / 2);
        assert_eq!(selection.selection().size(), 5);
        assert_eq!(selection.selection().maximum(), 4);
        model.set_new_only(false);
        still();
        assert_eq!(selection.n_items(), ITEMS as u32);
        assert_eq!(selection.selection().size(), 5);
        selection.unselect_all();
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
        let ruler = app.ui.pane.area.ruler();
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
        a_turn_of_a_small_library_draws_its_dates(gapp);
        a_permanent_scrollbar_keeps_the_place(gapp);
    }

    /// VIEW-004, VIEW-017: GTK keeps each cell of a small library with its item when the order turns around, so no cell gets
    /// a new item. The ruler gets the new dates all the same.
    #[cfg(feature = "uitest")]
    fn a_turn_of_a_small_library_draws_its_dates(gapp: &adw::Application) {
        let app = shown_items(gapp, 960, 30);
        let model = app.open.borrow().clone().unwrap();
        for oldest in [true, false] {
            wait("the last report", &|| !app.reporting.get());
            model.set_oldest_first(oldest);
            assert!(app.reporting.get(), "a report of the view");
        }
        app.ui.window.destroy();
    }

    /// VIEW-001: a new order keeps the place also with a scrollbar that takes the room of a column from the grid. GTK starts
    /// each layout with this scrollbar, so the first width of a layout already has the right columns.
    #[cfg(feature = "uitest")]
    fn a_permanent_scrollbar_keeps_the_place(gapp: &adw::Application) {
        let settings = gtk::Settings::default().unwrap();
        settings.set_gtk_overlay_scrolling(false);
        let app = shown_items(gapp, 700, 3000);
        let (window, area, grid) = (&app.ui.window, &app.ui.pane.area, &app.ui.pane.view);
        let model = app.open.borrow().clone().unwrap();
        let adj = app.ui.pane.scroll.vadjustment();
        let cell = grid.first_child().unwrap().height();
        let bar = app.ui.pane.scroll.width() - area.width();
        assert!(bar > 0, "control: the scrollbar takes no room");
        // Without the scrollbar, 7 columns fit. With it, 6 columns fit.
        let width = area.ruler().width() + 7 * cell + bar / 2;
        window.set_default_size(width + window.default_width() - window.width(), 640);
        let columns = || grid.width() / cell;
        wait("6 columns", &|| {
            app.ui.pane.scroll.width() == width && columns() == 6 && grid.max_columns() == 6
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
        app.ui.pane.area.set_split(None);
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
        a_scrollbar_ends_the_change_of_the_size(gapp);
        settings.set_gtk_overlay_scrolling(true);
    }

    /// VIEW-018: a scrollbar that takes room makes a picture of the width of the grid smaller. When the smaller picture needs
    /// no scrollbar, the size still comes to an end.
    #[cfg(feature = "uitest")]
    fn a_scrollbar_ends_the_change_of_the_size(gapp: &adw::Application) {
        let app = shown_items(gapp, 620, 100);
        app.open.borrow().clone().unwrap().reload(entries(1));
        let (window, area) = (&app.ui.window, &app.ui.pane.area);
        let frames = Rc::new(StdCell::new(0));
        let f = frames.clone();
        let clock = window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| f.set(f.get() + 1));
        size::set(&app, 400.0, None);
        let rest = |frames_more: i32| {
            let (end, quiet) = (frames.get() + frames_more, StdCell::new(0));
            let last = StdCell::new(0);
            wait("the end of the changes", &|| {
                area.queue_draw();
                let (now, side) = (frames.get(), area.side());
                if app.size.runs.get() || last.replace(side) != side {
                    quiet.set(now);
                }
                now >= end && now >= quiet.get() + 10
            });
        };
        rest(10);
        let side = area.side();
        assert!(
            side > 300 && app.ui.pane.scroll.width() < side * 2,
            "one column: {side}"
        );
        // Without a window manager, the window is a little smaller than its default size.
        let (width, height) = window.default_size();
        let other = height - app.ui.pane.scroll.height();
        let mut bars = [false; 2];
        for page in (side - 24..side + 24).step_by(4) {
            window.set_default_size(width, other + page);
            wait("the height", &|| app.ui.pane.scroll.height() == page);
            rest(10);
            bars[usize::from(area.width() < app.ui.pane.scroll.width())] = true;
        }
        assert_eq!(bars, [true; 2], "control: with and without a scrollbar");
        // All windows of this program have one size.
        size::set(&app, 100.0, None);
        wait("the normal size", &|| !app.size.runs.get());
        window.destroy();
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
        let (window, area) = (app.ui.window.clone(), app.ui.pane.area.clone());
        let (grid, adj) = (app.ui.pane.view.clone(), app.ui.pane.scroll.vadjustment());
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
        // It starts at a column with no selected item: from a selected one, a drag to another program starts.
        let from = point(2.5 * l.row, l.place(first).0 + 0.5 * l.row);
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

    /// A source with a wide thumbnail for each item at once. It keeps the replies of the full images and of the
    /// neighbour pictures. The last part has the details of the items that are no plain photo.
    #[cfg(feature = "uitest")]
    #[derive(Default)]
    struct Pictures(
        RefCell<Vec<vgrid::ThumbReply>>,
        Rc<RefCell<Vec<Neighbour>>>,
        RefCell<Vec<vernicia_core::item::Details>>,
        /// The replies of the stored previews.
        RefCell<Vec<vgrid::ThumbReply>>,
    );

    /// A request for a neighbour picture: the item, the view and the reply.
    #[cfg(feature = "uitest")]
    type Neighbour = (i64, (u32, u32), vgrid::NeighbourReply);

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
                seconds: None,
                versions: 1,
                raw: false,
                frames: 0,
                unseen: false,
                changed: false,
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
        fn details(&self, model: &GridModel, request: u64, pic: vernicia_core::item::Pic) {
            let id = pic.item;
            let model = model.clone();
            let plain = vernicia_core::item::Details {
                id,
                file: file_of(id),
                ..Default::default()
            };
            let special = self.2.borrow().iter().find(|d| d.id == id).cloned();
            let details = special.unwrap_or(plain);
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
        fn stored(
            &self,
            _: &vernicia_core::grid::FileRef,
            reply: vgrid::ThumbReply,
        ) -> Box<dyn FnOnce()> {
            self.3.borrow_mut().push(reply);
            Box::new(|| {})
        }
        fn neighbour_workers(&self) -> usize {
            1
        }
        fn neighbour(
            &self,
            pic: vernicia_core::item::Pic,
            view: (u32, u32),
            reply: vgrid::NeighbourReply,
        ) -> Box<dyn FnOnce()> {
            let id = pic.item;
            self.1.borrow_mut().push((id, view, reply));
            let all = self.1.clone();
            Box::new(move || {
                let i = all.borrow().iter().position(|r| (r.0, r.1) == (id, view));
                if let Some(i) = i {
                    // The end of a request comes after its stop.
                    let (_, _, reply) = all.borrow_mut().remove(i);
                    glib::idle_add_local_once(move || reply(None));
                }
            })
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
            let (adj, area) = (ui.pane.scroll.vadjustment(), &ui.pane.area);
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
            let open = |pos: u32| ui.pane.view.emit_by_name::<()>("activate", &[&pos]);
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
            ui.pane.view.queue_draw();
            ui.pane.view.first_child().unwrap().queue_draw();
            open(pos);
            assert!(motion.has_page());
            assert!(page() == "viewer" && motion.runs());
            assert_eq!(ui.viewer_picture.opacity(), 0.0);
            // The full image comes while the transition runs.
            motion.hold(true);
            wait("full image", &|| !source.0.borrow().is_empty());
            let full = vgrid::Thumb::new(60, 40, vec![100; 60 * 40 * 4]);
            source.0.take().pop().unwrap().send(Ok(full));
            wait("label", &|| model.viewer_label().contains("full image"));
            let width = || ui.viewer_picture.paintable().unwrap().intrinsic_width();
            assert_eq!((width(), motion.runs()), (30, true));
            motion.hold(false);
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

    /// VIEW-026: the neighbours load in the size of the view of the picture. A step to a ready one shows it from the first
    /// frame, also in a transition, and the full image after it changes the page by less than 1 percent (VIEW-023). A zoom
    /// shows the pixels of the full image (VIEW-020), and the GPU gets only the tiles around the view. A new
    /// size of the window loads them again. Control: a neighbour that is not ready shows its small thumbnail.
    #[cfg(feature = "uitest")]
    fn a_step_shows_the_ready_neighbour(gapp: &adw::Application) {
        use vernicia_viewmodel::viewer::{neighbour_size, shrink};
        let source = Rc::new(Pictures::default());
        let app = shown_from(gapp, 960, 100, source.clone());
        let ui = &app.ui;
        let model = app.open.borrow().clone().unwrap();
        app.settings.borrow_mut().transition_ms = 1000;
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        let item = |pos: u32| model.item(pos).and_downcast::<GridItem>().unwrap();
        wait("thumbnails", &|| {
            (0..4).all(|p| !item(p).label().contains("loading"))
        });
        let width = || ui.viewer_picture.paintable().unwrap().intrinsic_width();
        let act = |name: &str| ui.window.lookup_action(name).unwrap().activate(None);
        let pixels = || {
            ui.motion.end();
            let picture = ui.viewer_picture.paintable().unwrap();
            let (w, h) = view_size(ui);
            let s = gtk::Snapshot::new();
            picture.snapshot(&s, w, (w / 1.5).min(h));
            let renderer = ui.window.renderer().unwrap();
            let texture = renderer.render_texture(s.to_node().unwrap(), None);
            let mut px = vec![0u8; (texture.width() * texture.height() * 4) as usize];
            texture.download(&mut px, texture.width() as usize * 4);
            px
        };

        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        wait("a request", &|| !source.1.borrow().is_empty());
        let (_, view, reply) = source.1.borrow_mut().pop().unwrap();
        assert_eq!(view, {
            let (w, h) = view_size(ui);
            (w as u32, h as u32)
        });
        // Fine lines and a slope, 3:2.
        let (w, h) = (2400u32, 1600u32);
        let at = |i: u32| {
            let (x, y) = (i % w, i / w);
            [
                (x / 10) as u8,
                (y / 7) as u8,
                ((x / 3 + y / 5) % 2 * 90) as u8,
                255,
            ]
        };
        let full = vgrid::Thumb::new(w, h, (0..w * h).flat_map(at).collect());
        let small = shrink(full.clone(), neighbour_size((w, h), view));
        assert!(small.width > 30 && small.width <= view.0);
        reply(Some(([0; 32], small.clone())));
        wait("the next request", &|| !source.1.borrow().is_empty());
        assert_eq!(width(), 30, "the shown item keeps its picture");

        // The first request was for the next item.
        source.0.borrow_mut().clear();
        act("viewer-next");
        assert_eq!((width(), ui.motion.runs()), (small.width as i32, true));
        wait("the full request", &|| !source.0.borrow().is_empty());
        let before = pixels();
        source.0.take().pop().unwrap().send(Ok(full.clone()));
        wait("the full image", &|| width() == w as i32);
        let after = pixels();
        let sum: u64 = before
            .iter()
            .zip(&after)
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        let part = sum as f64 / before.len() as f64 / 255.0;
        assert!(before.len() == after.len() && part < 0.01, "{part}");

        // The neighbour picture has the pixels of the view. A zoom needs the tiles of the full image around the view.
        let shown = || ui.viewer_picture.paintable().and_downcast::<Sharp>();
        let tiles = || shown().unwrap().tiles();
        assert_eq!(tiles(), (0, false));
        let one = gdk::MemoryTexture::new(
            w as i32,
            h as i32,
            gdk::MemoryFormat::R8g8b8a8,
            &full.pixels,
            w as usize * 4,
        );
        // The mean difference in the view between the picture and a texture of the full image.
        let differs = |image: &gdk::Paintable| {
            let (zw, zh) = model.viewer_zoom_size(view_size(ui)).unwrap();
            let (x, y) = adjustments(ui);
            let part = gtk::graphene::Rect::new(
                x.value() as f32,
                y.value() as f32,
                x.page_size() as f32,
                y.page_size() as f32,
            );
            let [a, b] = [image, one.upcast_ref()].map(|p: &gdk::Paintable| {
                let s = gtk::Snapshot::new();
                p.snapshot(&s, zw, zh);
                let renderer = ui.window.renderer().unwrap();
                let t = renderer.render_texture(s.to_node().unwrap(), Some(&part));
                let mut px = vec![0u8; (t.width() * t.height() * 4) as usize];
                t.download(&mut px, t.width() as usize * 4);
                px
            });
            let sum: u64 = a
                .iter()
                .zip(&b)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            sum as f64 / a.len() as f64 / 255.0
        };
        let zoomed = |n: u32| {
            let from = model.viewer_zoom_range(view_size(ui)).unwrap().0;
            (0..n).for_each(|_| act("viewer-zoom-in"));
            let to = from * viewer::ZOOM_STEP.powi(n as i32);
            wait("the zoom", &|| {
                let (now, _, max) = model.viewer_zoom_range(view_size(ui)).unwrap();
                (now - to.min(max)).abs() < 1e-6
            });
            let (zw, _) = model.viewer_zoom_size(view_size(ui)).unwrap();
            let (x, _) = adjustments(ui);
            wait("the layout", &|| (x.upper() - zw).abs() < 2.0);
        };
        let is_full = || differs(shown().unwrap().upcast_ref()) < 0.002;
        zoomed(6);
        wait("the pixels of the full image", &is_full);
        let stride = small.width as usize * 4;
        let (sw, sh) = (small.width as i32, small.height as i32);
        let format = gdk::MemoryFormat::R8g8b8a8;
        let base = gdk::MemoryTexture::new(sw, sh, format, &small.pixels, stride);
        let control = differs(base.upcast_ref());
        assert!(control > 0.01, "{control}");
        // Only a part of the 5 x 4 tiles, also after a pan to the other end.
        zoomed(6);
        let (x, y) = adjustments(ui);
        for to in [0.0, 1.0] {
            x.set_value(to * x.upper());
            y.set_value(to * y.upper());
            wait("the tiles of the place", &|| {
                tiles().1 && tiles().0 < 10 && is_full()
            });
        }
        act("viewer-zoom-fit");
        wait("the fit", &|| tiles() == (0, false));

        // Control.
        act("viewer-next");
        ui.motion.hold(true);
        assert_eq!(width(), 30);
        // A larger picture waits for the end of the transition. A pinch ends it, and the picture has the size of the zoom.
        source.3.take();
        wait("the request of the preview", &|| {
            !source.3.borrow().is_empty()
        });
        source.3.take().pop().unwrap().send(Ok(small.clone()));
        wait("a picture that waits", &|| {
            model.viewer_image().is_some_and(|i| i.width == small.width)
        });
        assert_eq!((width(), ui.motion.runs()), (30, true));
        let (w, h) = view_size(ui);
        let middle = (w / 2.0, h / 2.0);
        pinched(&app, 0.5, middle, middle);
        assert_eq!((width(), ui.motion.runs()), (small.width as i32, false));
        let place = gtk::graphene::Rect::new(0.0, 0.0, 100.0, 100.0);
        assert_eq!(shown().unwrap().place(&place).width(), 50.0);
        act("viewer-zoom-fit");

        ui.window.set_default_size(700, 500);
        wait("requests for the new size", &|| {
            source.1.borrow().iter().any(|r| r.1 != view)
        });
        // The picture of the next step goes only to a picture of the same model: another page can have the viewer by then.
        wait("the picture of the next step", &|| {
            // The reply makes new requests.
            let asked = source.1.take();
            for (_, _, reply) in asked {
                reply(Some(([0; 32], small.clone())));
            }
            shown().unwrap().has_ahead()
        });
        assert!(model.viewer_ahead().is_some());
        let other = Sharp::new(
            &gtk::Picture::new(),
            1,
            &vgrid::Thumb::new(2, 1, vec![9; 8]),
            false,
            &glib::Bytes::from_owned,
        );
        ui.viewer_picture.set_paintable(Some(&other));
        prepare(&ui.viewer_picture, &ui.motion, &model);
        assert!(!other.has_ahead());
        act("viewer-close");
        ui.window.destroy();
    }

    /// VIEW-030: a notch of the wheel zooms, and the point of the picture under the pointer stays at its place. Below the
    /// fit, the picture is in the middle. A pinch zooms too, and shows no other picture. Control: a key moves the point, because it
    /// keeps the center.
    #[cfg(feature = "uitest")]
    fn the_wheel_and_a_pinch_zoom_at_their_place(gapp: &adw::Application) {
        let source = Rc::new(Pictures::default());
        let app = shown_from(gapp, 960, 100, source.clone());
        let ui = &app.ui;
        let model = app.open.borrow().clone().unwrap();
        app.settings.borrow_mut().transition_ms = 0;
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        wait("the full request", &|| !source.0.borrow().is_empty());
        wait("the layout", &|| view_size(ui).1 > 100.0);
        // The picture has the exact ratio of the view: each zoom above the fit has room on both axes, and a zoom at the
        // corner stays at the corner.
        let view = view_size(ui);
        let (wide, high) = (2 * view.0 as u32, 2 * view.1 as u32);
        let ratio = view.0 / view.1;
        let full = vgrid::Thumb::new(wide, high, vec![100; (wide * high * 4) as usize]);
        source.0.take().pop().unwrap().send(Ok(full));
        wait("the full image", &|| {
            model.viewer_label().contains("full image")
        });

        let at = (view.0 * 0.7, view.1 * 0.4);
        let place = gtk::graphene::Point::new(at.0 as f32, at.1 as f32);
        let place = ui.viewer_scroll.compute_point(&ui.window, &place).unwrap();
        // The X server counts from the edge of the surface, which has the shadow of the window.
        let (dx, dy) = ui.window.surface_transform();
        let x = (f64::from(place.x()) + dx).round() as i32;
        let y = (f64::from(place.y()) + dy).round() as i32;
        // The point of the image under the pointer, from the places on the screen.
        let point = || {
            let (h, v) = adjustments(ui);
            let picture = &ui.viewer_picture;
            let (w, all) = (f64::from(picture.width()), f64::from(picture.height()));
            let iw = w.min(all * ratio);
            let ih = iw / ratio;
            (
                (h.value() + at.0 - (w - iw) / 2.0) / iw,
                (v.value() + at.1 - (all - ih) / 2.0) / ih,
            )
        };
        let same =
            |a: (f64, f64), b: (f64, f64)| (a.0 - b.0).abs() < 0.002 && (a.1 - b.1).abs() < 0.002;
        let laid_out = |zoom: &str| {
            wait(zoom, &|| {
                let size = model.viewer_zoom_size(view_size(ui));
                let wide = size.map_or(view_size(ui).0, |s| s.0);
                let done = (f64::from(ui.viewer_picture.width()) - wide).abs() < 1.0;
                // The first layout with the new size has the new pan too: else the picture jumps.
                if done {
                    let at = ui.viewer_picture.compute_bounds(&ui.viewer_scroll).unwrap();
                    let (h, v) = adjustments(ui);
                    let off = (h.value() + f64::from(at.x()), v.value() + f64::from(at.y()));
                    assert!(off.0.abs() < 1.0 && off.1.abs() < 1.0, "{zoom}: {off:?}");
                }
                model.viewer_label().ends_with(zoom) && done && !app.zoom.runs()
            });
        };
        let start = point();
        input(x, y, "abs");
        // Below the fit, the picture is smaller in the middle of the same widget.
        let part = || {
            let all = gtk::graphene::Rect::new(0.0, 0.0, 100.0, 100.0);
            let shown = ui.viewer_picture.paintable().and_downcast::<Sharp>();
            shown.unwrap().place(&all)
        };
        input(x, y, "b5c");
        laid_out("zoom 80 % of the fit");
        assert!((part().width() - 80.0).abs() < 0.01 && (part().x() - 10.0).abs() < 0.01);
        assert!(!model.viewer_pans());
        input(x, y, "b4c");
        laid_out("full image");
        assert_eq!(part().width(), 100.0);
        for zoom in [
            "zoom 125 % of the fit",
            "zoom 156 % of the fit",
            "zoom 195 % of the fit",
        ] {
            input(x, y, "b4c");
            laid_out(zoom);
            assert!(same(point(), start), "{zoom}: {:?} {start:?}", point());
        }
        // Fast notches add up in one motion: no frame goes back, and the point stays in each frame.
        let factor = || model.viewer_zoom_range(view_size(ui)).unwrap().0;
        let path = Rc::new(RefCell::new(Vec::new()));
        let (p, m, w) = (path.clone(), model.clone(), ui.viewer_scroll.clone());
        let ticks = ui.window.add_tick_callback(move |_, _| {
            let view = (f64::from(w.width()), f64::from(w.height()));
            p.borrow_mut().push(m.viewer_zoom_range(view).unwrap().0);
            glib::ControlFlow::Continue
        });
        for dy in [-0.5, -0.5, -1.0] {
            scrolled(&app, dy, false, false, Some(at));
        }
        assert!(factor() < 1.96, "no jump");
        laid_out("zoom 305 % of the fit");
        assert!(same(point(), start));
        ticks.remove();
        let path = path.take();
        assert!(path.is_sorted() && path.len() > 5, "{path:?}");
        // A turn back in the motion starts at once.
        scrolled(&app, 2.0, false, false, Some(at));
        laid_out("zoom 195 % of the fit");
        // Two fingers on a touchpad pan. With Ctrl they zoom, with no motion.
        assert!(!scrolled(&app, 90.0, true, false, Some(at)));
        assert!(scrolled(
            &app,
            -viewer::PIXELS_EACH_STEP,
            true,
            true,
            Some(at)
        ));
        assert!((factor() - 1.25_f64.powi(4)).abs() < 1e-6);
        // Another change of the zoom ends the motion.
        scrolled(&app, -9.0, false, false, Some(at));
        assert!(scrolled(
            &app,
            viewer::PIXELS_EACH_STEP,
            true,
            true,
            Some(at)
        ));
        laid_out("zoom 195 % of the fit");
        // With no animations in the desktop, a step comes at once.
        let settings = ui.window.settings();
        settings.set_gtk_enable_animations(false);
        for (dy, to) in [(-1.0, 4), (1.0, 3)] {
            scrolled(&app, dy, false, false, Some(at));
            assert!((factor() - 1.25_f64.powi(to)).abs() < 1e-6);
        }
        settings.set_gtk_enable_animations(true);
        laid_out("zoom 195 % of the fit");
        // Control.
        ui.window
            .lookup_action("viewer-zoom-in")
            .unwrap()
            .activate(None);
        laid_out("zoom 244 % of the fit");
        assert!(!same(point(), start));
        for _ in 0..4 {
            input(x, y, "b5c");
        }
        laid_out("full image");
        assert!(same(point(), start));
        // A step past the fit ends at the fit, from both sides.
        for sign in [-1.0, 1.0] {
            let half = sign * viewer::PIXELS_EACH_STEP / 2.0;
            assert!(scrolled(&app, half, true, true, Some(at)));
            assert_ne!(factor(), 1.0);
            scrolled(&app, -sign, false, false, Some(at));
            laid_out("full image");
            assert_eq!(factor(), 1.0);
        }

        // No gesture of GTK takes the first finger of a pinch.
        let controllers = ui.viewer_scroll.observe_controllers();
        let claims = (0..controllers.n_items())
            .filter_map(|i| controllers.item(i).and_downcast::<gtk::GestureDrag>())
            .filter(|d| d.is_touch_only() && !d.is::<gtk::GesturePan>())
            .filter(|d| d.propagation_phase() != gtk::PropagationPhase::None);
        assert_eq!(claims.count(), 0);

        // No device of the test gives the fingers, so the pinch has no place between them: it zooms at the corner.
        let controllers = ui.viewer_scroll.observe_controllers();
        let pinch = (0..controllers.n_items())
            .find_map(|i| controllers.item(i).and_downcast::<gtk::GestureZoom>())
            .unwrap();
        for (scale, zoom) in [
            (1.5, "zoom 150 % of the fit"),
            (2.0, "zoom 200 % of the fit"),
            (0.5, "zoom 50 % of the fit"),
        ] {
            pinch.emit_by_name::<()>("scale-changed", &[&scale]);
            laid_out(zoom);
            assert_eq!(adjustments(ui).0.value(), 0.0);
        }
        assert_eq!(model.viewer_pos(), Some(1));

        // A new size of the window: the picture gets the pan of the scroll values too.
        pinch.emit_by_name::<()>("scale-changed", &[&2.0]);
        laid_out("zoom 200 % of the fit");
        let before = view_size(ui);
        let (w, h) = (ui.window.width() - 150, ui.window.height() - 90);
        ui.window.set_default_size(w, h);
        wait("the pan of the new size", &|| {
            let at = ui.viewer_picture.compute_bounds(&ui.viewer_scroll).unwrap();
            let (h, v) = adjustments(ui);
            let off = (h.value() + f64::from(at.x()), v.value() + f64::from(at.y()));
            view_size(ui) != before && off.0.abs() < 1.0 && off.1.abs() < 1.0
        });
        ui.window
            .lookup_action("viewer-zoom-fit")
            .unwrap()
            .activate(None);
        laid_out("full image");

        // GTK gives the signal of a swipe also when a pinch takes its finger.
        let swipe = (0..controllers.n_items())
            .filter_map(|i| controllers.item(i).and_downcast::<gtk::GestureSwipe>())
            .find(|s| s.propagation_phase() == gtk::PropagationPhase::Bubble)
            .unwrap();
        app.zoom.pinch.set(true);
        swipe.emit_by_name::<()>("swipe", &[&-900.0, &0.0]);
        assert_eq!(model.viewer_pos(), Some(1));
        app.zoom.pinch.set(false);
        // A swipe works below the fit too. The next picture starts at the fit.
        scrolled(&app, 1.0, false, false, Some(at));
        laid_out("zoom 80 % of the fit");
        swipe.emit_by_name::<()>("swipe", &[&-900.0, &0.0]);
        assert_eq!(model.viewer_pos(), Some(2));
        assert!(!model.viewer_label().contains("zoom"));
        ui.window.destroy();
    }

    /// VIEW-030: the slider shows the scale of the photo, with 400 percent at the left end and 10 percent at the right one. A
    /// drag sets the scale with no motion, and it holds at 100 percent. A double click goes back to the fit. The keys of the
    /// slider work while it has the focus. The bar keeps its height. On the full screen, the slider shows for a moment at each
    /// zoom.
    #[cfg(feature = "uitest")]
    fn the_slider_shows_and_sets_the_scale(gapp: &adw::Application) {
        // Each event of the test needs its own connection.
        let desktop = gtk::Settings::default().unwrap();
        desktop.set_gtk_double_click_time(10_000);
        // A press that stays for this time makes the drag of GTK slower.
        desktop.set_gtk_long_press_time(10_000);
        let source = Rc::new(Pictures::default());
        let app = shown_from(gapp, 960, 100, source.clone());
        let (ui, slider) = (&app.ui, &app.zoom.slider);
        let model = app.open.borrow().clone().unwrap();
        app.settings.borrow_mut().transition_ms = 0;
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        let bar = slider.root.parent().and_then(|p| p.parent()).unwrap();
        let high = bar.height();
        assert!(high > 0 && !slider.root.is_visible(), "the grid");
        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        wait("the full request", &|| !source.0.borrow().is_empty());
        wait("the layout", &|| view_size(ui).1 > 100.0);
        assert!(!slider.root.is_visible(), "no scale yet");
        let full = vgrid::Thumb::new(3000, 2000, vec![100; 3000 * 2000 * 4]);
        source.0.take().pop().unwrap().send(Ok(full));
        wait("the place of the slider", &|| {
            let at = slider.root.compute_bounds(&bar).unwrap();
            let right = at.x() + at.width();
            slider.root.is_mapped() && at.width() > 0.0 && (right - bar.width() as f32).abs() < 2.0
        });
        assert_eq!(bar.height(), high);
        let view = view_size(ui);
        let fit = (view.0 / 3000.0).min(view.1 / 2000.0) * 100.0;
        let (scale, _, marks) = slider.parts();
        let near = |a: f64, b: f64| (a - b).abs() < 0.001 * b;
        let text = |percent: f64| slider.parts().1 == format!("{percent:.0} %");
        assert!(
            text(fit)
                && marks.len() == 4
                && [75.0, 100.0, 200.0, fit]
                    .iter()
                    .zip(&marks)
                    .all(|(a, b)| near(*a, *b)),
            "{marks:?}"
        );

        // The place of a scale on the X server.
        let place = |percent: f64| {
            // The middle of the handle goes from one end of the line to the other one.
            let all = scale.range_rect();
            let (left, wide) = (f64::from(all.x()), f64::from(all.width()));
            let part = (400.0 / percent).ln() / 40.0_f64.ln();
            let x = left + part * wide;
            let y = f64::from(all.y()) + f64::from(all.height()) / 2.0;
            let at = gtk::graphene::Point::new(x as f32, y as f32);
            let at = scale.compute_point(&ui.window, &at).unwrap();
            let (dx, dy) = ui.window.surface_transform();
            (
                (f64::from(at.x()) + dx) as i32,
                (f64::from(at.y()) + dy) as i32,
            )
        };
        let handle = scale.slider_range();
        let middle = scale.compute_point(
            &ui.window,
            &gtk::graphene::Point::new((handle.0 + handle.1) as f32 / 2.0, 0.0),
        );
        let middle = f64::from(middle.unwrap().x()) + ui.window.surface_transform().0;
        assert!(
            (middle - f64::from(place(fit).0)).abs() < 3.0,
            "{middle} {:?}",
            place(fit)
        );
        let (x, y) = place(fit);
        input(x, y, "abs");
        let on_slider = || scale.state_flags().contains(gtk::StateFlags::PRELIGHT);
        wait("the pointer on the slider", &on_slider);
        input(x, y, "b1p");
        let moves = Rc::new(StdCell::new(0));
        let motion = gtk::EventControllerMotion::new();
        motion.set_propagation_phase(gtk::PropagationPhase::Capture);
        let m = moves.clone();
        motion.connect_motion(move |_, _, _| m.set(m.get() + 1));
        slider.root.add_controller(motion);
        // One pixel of the slider is 2.5 percent of the scale, and a stop holds for 16 pixels. A press at a stop holds too.
        for (at, off, percent) in [
            // GTK itself holds for 12 pixels.
            (fit, -14, fit),
            (fit, -18, 0.0),
            // One long move stops at each mark on its way.
            (400.0, -40, 75.0),
            (400.0, -41, 100.0),
            (400.0, -40, 200.0),
            (400.0, -41, 400.0),
            // The way back holds at the same marks, also a little past them.
            (200.0, 14, 200.0),
            (200.0, -14, 200.0),
            (200.0, 18, 0.0),
            (100.0, 5, 100.0),
            (100.0, 18, 75.0),
            (10.0, 40, fit),
            (10.0, 41, 10.0),
        ] {
            let (x, _) = place(at);
            let old = moves.get();
            input(x + off, y, "abs");
            // A handle that holds looks the same before the event.
            wait("the event", &|| moves.get() > old);
            // 0: the handle is at the pointer.
            let (percent, exact) = match percent {
                0.0 => (
                    at * 40f64
                        .ln()
                        .mul_add(-f64::from(off) / f64::from(scale.range_rect().width()), 0.0)
                        .exp(),
                    false,
                ),
                p => (p, true),
            };
            wait(&format!("the scale of the drag at {at} {off}"), &|| {
                let now = match model.viewer_percent(view_size(ui)) {
                    viewer::Percent::Of(now, _) => now,
                    p => panic!("{p:?}"),
                };
                (now / percent - 1.0).abs() < 0.04
                    && (!exact || text(percent))
                    && slider.parts().1 == format!("{now:.0} %")
            });
            assert!(!app.zoom.runs());
            assert_eq!(model.viewer_pans(), percent > fit * 1.001);
        }
        input(place(10.0).0 + 41, y, "b1r");
        assert!(
            !scale.has_focus(),
            "a click leaves the focus at the picture"
        );
        let (x, _) = place(200.0);
        input(x, y, "abs");
        input(x, y, "b1c");
        wait("the place of the click", &|| model.viewer_pans());
        input(x, y, "b1c");
        wait("the fit", &|| text(fit) && !app.zoom.runs());
        assert_eq!(model.viewer_zoom_range(view_size(ui)).unwrap().0, 1.0);

        // The keys: Left, Right, Page Up, Page Down.
        // A press turns the focus of the slider off for a moment.
        wait("a slider that takes the focus", &|| scale.is_focusable());
        assert!(scale.grab_focus());
        // A page key and the wheel end at a mark. GTK moves the handle with an animation.
        desktop.set_gtk_enable_animations(false);
        input(x, y, "abs");
        for (from, to) in [(60.0f64, 75.0), (90.0, 100.0), (150.0, 200.0)] {
            scale.set_value(from.ln());
            wait("the value", &|| text(from));
            key(112, "click");
            wait("the mark of a page key", &|| text(to));
        }
        scale.set_value(150f64.ln());
        wait("the value", &|| text(150.0));
        for _ in 0..60 {
            if text(100.0) || text(200.0) {
                break;
            }
            let old = scale.value();
            input(x, y, "b5c");
            wait("the wheel", &|| scale.value() != old);
            let now = scale.value().exp();
            assert!((99.0..201.0).contains(&now), "{now}");
        }
        assert!(text(100.0) || text(200.0), "the wheel ends at a mark");
        desktop.set_gtk_enable_animations(true);
        scale.set_value(fit.ln());
        wait("the fit again", &|| text(fit));
        // An arrow key goes by 1 percent, also over a mark: each value is in reach.
        let full = fit.round();
        for (code, to) in [
            (113, full + 1.0),
            (114, full),
            (112, full * 2.0),
            (117, full),
        ] {
            key(code, "click");
            wait("the step of a key", &|| text(to));
            assert!(scale.has_focus() && model.viewer_pos() == Some(1), "{code}");
        }
        ui.viewer_picture.grab_focus();

        // The wheel goes on past the end of the slider.
        let act = |name: &str| ui.window.lookup_action(name).unwrap().activate(None);
        (0..30).for_each(|_| act("viewer-zoom-in"));
        wait("the largest zoom", &|| text(800.0));
        assert_eq!(scale.value(), scale.adjustment().upper());
        act("viewer-zoom-fit");
        wait("the fit", &|| text(fit) && !app.zoom.runs());

        // Another page has no slider, and the viewer stays open behind it.
        ui.stack.set_visible_child_name(vm::PAGES[2]);
        wait("the other page", &|| !slider.root.is_visible());
        ui.stack.set_visible_child_name(vm::PAGES[0]);
        wait("the viewer again", &|| slider.root.is_visible());

        let on = &app.full.slider;
        assert!(!on.root.is_visible());
        act(viewer::FULLSCREEN);
        wait("the slider of the full screen", &|| on.root.is_mapped());
        assert!(!slider.root.is_visible());
        let gone = || on.root.has_css_class("fullscreen-hidden");
        wait("no controls", &|| app.full.hidden.get());
        assert!(gone());
        scrolled(&app, -1.0, false, false, None);
        wait("the slider alone", &|| !gone());
        assert!(app.full.hidden.get());
        wait("the end of its time", &gone);
        act(viewer::FULLSCREEN);
        wait("the slider of the window", &|| slider.root.is_visible());
        assert!(!on.root.is_visible());
        act("viewer-close");
        wait("no slider", &|| !slider.root.is_visible());
        wait("the same bar", &|| bar.height() == high);
        ui.window.destroy();
    }

    /// VIEW-018: at 50, 100, 200 and 400 percent and in the three views, the cells fill the width with equal gaps, and the
    /// indicators stay in the picture. The wheel with Ctrl keeps the picture below the pointer in its place in each frame, also
    /// over a row of steps. The slider and the keys keep the middle of the view or the picture with the focus. Control: the
    /// wheel with no Ctrl scrolls and changes no size.
    #[cfg(feature = "uitest")]
    fn the_pictures_change_their_size(gapp: &adw::Application) {
        use gtk::subclass::prelude::{ObjectSubclassIsExt, WidgetImpl};
        use vernicia_viewmodel::layout::Layout;
        const CTRL: i32 = 37;
        let desktop = gtk::Settings::default().unwrap();
        desktop.set_gtk_long_press_time(10_000);
        desktop.set_gtk_double_click_time(10_000);
        let app = shown_items(gapp, 960, 50_000);
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        let (ui, slider) = (&app.ui, &app.size.slider);
        let (area, grid) = (ui.pane.area.clone(), ui.pane.view.clone());
        let adj = ui.pane.scroll.vadjustment();
        let model = app.open.borrow().clone().unwrap();
        set_actions(&app);
        assert!(slider.root.is_visible() && !app.zoom.slider.root.is_visible());
        assert_eq!(slider.parts().1, "100 %");
        assert_eq!(slider.parts().2, [75.0, 100.0, 200.0]);
        let normal = area.side();
        let frames = Rc::new(StdCell::new(0));
        let f = frames.clone();
        let clock = ui.window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| f.set(f.get() + 1));
        let still = || {
            wait("the size", &|| !app.size.runs.get());
            let end = frames.get() + 4;
            wait("frames", &|| {
                grid.queue_draw();
                frames.get() >= end
            });
        };
        // The cells in view: the position and the place from the top left corner of the grid view.
        let cells = || -> Vec<(usize, f64, f64)> {
            std::iter::successors(grid.first_child(), |c| c.next_sibling())
                .filter(|c| c.is_child_visible())
                .filter_map(|c| {
                    let pos = Thumb::of_cell(&c)?.position()? as usize;
                    let at = c.compute_bounds(&area)?;
                    let left = grid.compute_bounds(&area)?.x();
                    Some((pos, f64::from(at.x() - left), f64::from(at.y())))
                })
                .collect()
        };
        let layout = || -> Layout {
            let side = area.side();
            model.layout((grid.width() / side) as usize, f64::from(side))
        };
        let row = |id| vernicia_core::grid::Row {
            id,
            video: id % 2 == 0,
            seconds: Some(36_000),
            versions: 120,
            frames: 120,
            unseen: true,
            changed: true,
            raw: true,
            file: None,
        };

        for split in VIEWS {
            area.set_split(split);
            for percent in [50, 100, 200, 400] {
                size::set(&app, f64::from(percent), None);
                still();
                adj.set_value((adj.upper() / 2.0).round());
                still();
                let side = area.side();
                // The gap has the same size at each size of the pictures, and a cell is a multiple of 4 pixels.
                let want = (normal - thumb::GAP) * percent / 100 + thumb::GAP;
                assert!(
                    side % 4 == 0 && (side - want).abs() <= 8,
                    "{percent}: {side}"
                );
                assert_eq!(slider.parts().1, format!("{percent} %"));
                let (l, shown) = (layout(), cells());
                assert_eq!(l.columns, (grid.width() / side) as usize);
                assert!(grid.width() - l.columns as i32 * side < side);
                let view = l.between(adj.value(), adj.value() + adj.page_size());
                assert!(!view.is_empty());
                for pos in view {
                    let (y, column) = l.place(pos);
                    let at = shown.iter().find(|c| c.0 == pos);
                    let at = at.unwrap_or_else(|| panic!("no cell {pos} at {percent}"));
                    let want = (column as f64 * l.row, y - adj.value());
                    let off = ((at.1 - want.0).abs(), (at.2 - want.1).abs());
                    assert!(
                        off.0 < 1.0 && off.1 <= 2.0,
                        "{split:?} {percent} {pos}: {off:?}"
                    );
                }
                // All indicators, the play mark and the length.
                model.page_loaded(0, Some((0..128).map(row).collect()));
                adj.set_value(0.0);
                still();
                let cell = grid.first_child().unwrap();
                let thumb = Thumb::of_cell(&cell).unwrap();
                let snapshot = gtk::Snapshot::new();
                WidgetImpl::snapshot(thumb.imp(), &snapshot);
                let node = snapshot.to_node().unwrap();
                let drawn = node.bounds();
                let edge = side as f32 + 0.5;
                assert!(
                    drawn.x() >= -0.5
                        && drawn.y() >= -0.5
                        && drawn.x() + drawn.width() <= edge
                        && drawn.y() + drawn.height() <= edge,
                    "{percent}: {drawn:?} in {side}"
                );
                // The green bubble is the last one of the row. No part of it is at the other side of the picture, where the
                // drawn row ends.
                let renderer = gtk::prelude::NativeExt::renderer(&ui.window).unwrap();
                let area = gtk::graphene::Rect::new(0.0, 0.0, side as f32, side as f32);
                let texture = renderer.render_texture(&node, Some(&area));
                let mut bytes = vec![0; (side * side * 4) as usize];
                texture.download(&mut bytes, side as usize * 4);
                let green = |x: i32| {
                    let at = |y: i32| ((y * side + x) * 4) as usize;
                    let near = |i: usize, v: u8| bytes[i].abs_diff(v) < 12;
                    (0..side).any(|y| {
                        let i = at(y);
                        near(i, 79) && near(i + 1, 127) && near(i + 2, 27)
                    })
                };
                let first = (0..side).find(|&x| green(x)).expect("a green bubble");
                assert!(first > thumb::GAP / 2, "{percent}: cut at {first}");
            }
        }

        // From the largest to the smallest size, one frame makes the cells of at most two more columns. The other grids do not
        // work for a size that nobody sees.
        size::set(&app, 400.0, None);
        still();
        let live = |g: &gtk::GridView| {
            std::iter::successors(g.first_child(), |c| c.next_sibling()).count()
        };
        let most = Rc::new(StdCell::new((live(&grid), 0)));
        let (m, g) = (most.clone(), grid.clone());
        let count = clock.connect_after_paint(move |_| {
            let (now, (old, worst)) = (live(&g), m.get());
            m.set((now, worst.max(now.saturating_sub(old))));
        });
        size::set(&app, 50.0, None);
        still();
        clock.disconnect(count);
        let (now, worst) = most.get();
        assert!(now > 300, "control: {now} cells");
        assert!(worst <= 62, "{worst} new cells in one frame");
        assert_eq!(app.trash.pane.area.imp().sized.get(), 1.0);

        // A picture that is wider than the grid gets the width of the grid.
        size::set(&app, 400.0, None);
        still();
        let (wide, large) = (ui.window.width(), area.side());
        ui.window.set_default_size(620, 640);
        wait("the narrow window", &|| ui.window.width() < 640);
        still();
        let room = area.width() - area.ruler().width();
        assert!(room < large, "control: {room} {large}");
        assert!(
            area.side() > room - 8 && area.side() <= room,
            "{} {room}",
            area.side()
        );
        ui.window.set_default_size(wide, 640);
        wait("the wide window", &|| ui.window.width() >= wide - 20);
        still();
        assert_eq!(area.side(), large);

        // A pinch past a limit starts its way back at once.
        let controllers = ui.pane.scroll.observe_controllers();
        let pinch = (0..controllers.n_items())
            .find_map(|i| controllers.item(i).and_downcast::<gtk::GestureZoom>())
            .unwrap();
        for (scale, size) in [
            (3.0, "400 %"),
            (1.5, "200 %"),
            // The stop holds, and then the size goes to the fingers. The way back stops there again.
            (1.4, "200 %"),
            (1.15, "153 %"),
            (3.0, "200 %"),
            (3.1, "400 %"),
        ] {
            pinch.emit_by_name::<()>("scale-changed", &[&scale]);
            assert_eq!(slider.parts().1, size);
        }

        // The wheel over a picture. Each frame has the point of this picture below the pointer.
        size::set(&app, 100.0, None);
        still();
        adj.set_value((adj.upper() / 2.0).round());
        still();
        assert!(adj.value() > 10_000.0, "far from the ends of the library");
        let place = area.compute_point(&ui.window, &gtk::graphene::Point::new(400.0, 300.0));
        let (dx, dy) = ui.window.surface_transform();
        let place = place.unwrap();
        let x = (f64::from(place.x()) + dx).round() as i32;
        let y = (f64::from(place.y()) + dy).round() as i32;
        input(x, y, "abs");
        let first = layout().hold(adj.value(), 300.0, 400.0 / f64::from(normal));
        let start = (adj.value(), area.side());
        input(x, y, "b5c");
        wait("the scroll", &|| adj.value() > start.0);
        assert_eq!(area.side(), start.1, "control: no Ctrl");
        wait("the end of the scroll", &|| {
            let v = adj.value();
            still();
            adj.value() == v
        });
        adj.set_value(start.0);
        still();
        let (a, g, m, v) = (area.clone(), grid.clone(), model.clone(), adj.clone());
        let on = Rc::new(StdCell::new(true));
        let checks = on.clone();
        clock.connect_after_paint(move |_| {
            if !checks.get() {
                return;
            }
            let side = a.side();
            let l = m.layout((g.width() / side) as usize, f64::from(side));
            let now = l.place(first.pos).0 + first.part * l.row - v.value();
            assert!((now - first.y).abs() <= 3.0, "{side}: {now} {first:?}");
        });
        key(CTRL, "press");
        for (event, sizes) in [
            ("b4c", ["125 %", "156 %", "195 %"]),
            ("b5c", ["156 %", "125 %", "100 %"]),
            ("b5c", ["80 %", "75 %", "60 %"]),
            ("b4c", ["75 %", "94 %", "100 %"]),
        ] {
            for size in sizes {
                input(x, y, event);
                wait(size, &|| slider.parts().1 == size);
            }
            still();
        }
        assert_eq!(area.side(), normal);
        on.set(false);

        // The keys, with no focus in view: the middle of the view stays. Then the picture with the focus stays.
        let middle = || {
            let l = layout();
            let page = adj.page_size();
            l.hold(adj.value(), page / 2.0, l.columns as f64 / 2.0)
        };
        let old = middle();
        for (code, size) in [(21, "125 %"), (20, "100 %"), (20, "80 %"), (19, "100 %")] {
            key(code, "click");
            wait(size, &|| slider.parts().1 == size);
            still();
            let l = layout();
            let now = l.place(old.pos).0 + old.part * l.row - adj.value();
            assert!((now - old.y).abs() <= 3.0, "{size}: {now} {old:?}");
        }
        key(CTRL, "release");
        let l = layout();
        let pos = l.first_full(adj.value());
        area.focus_item(pos as u32);
        still();
        for percent in [50.0, 400.0, 100.0] {
            size::set(&app, percent, None);
            still();
            let y = layout().place(pos).0 - adj.value();
            let room = adj.page_size() - f64::from(area.side());
            // A picture that is higher than the view starts below the row.
            let most = room.max(library_row::edge(&app).0) + 2.0;
            assert!(y >= -2.0 && y <= most, "{percent}: {y}");
        }

        // The slider: a click sets the size, and a double click goes back.
        let scale = slider.parts().0;
        let all = scale.range_rect();
        let at = |part: f32| {
            let x = all.x() as f32 + part * all.width() as f32;
            let y = all.y() as f32 + all.height() as f32 / 2.0;
            let p = scale.compute_point(&ui.window, &gtk::graphene::Point::new(x, y));
            let p = p.unwrap();
            let (dx, dy) = ui.window.surface_transform();
            (
                (f64::from(p.x()) + dx) as i32,
                (f64::from(p.y()) + dy) as i32,
            )
        };
        // 400 percent is at the left, and 200 percent is one third of the way.
        let (x, y) = at(1.0 / 3.0);
        input(x, y, "abs");
        input(x, y, "b1c");
        wait("the size of the click", &|| {
            area.side() > normal * 18 / 10 && area.side() < normal * 22 / 10
        });
        input(x, y, "b1c");
        wait("the normal size", &|| {
            slider.parts().1 == "100 %" && area.side() == normal
        });
        assert_eq!(app.settings.borrow().picture_size, 100);

        // The row over the grid (VIEW-017): at the top and in the middle, the point below the pointer stays, and the row does
        // not move. Only the top of the library stops it, and there the first pictures are below the row.
        app.settings.borrow_mut().transition_ms = 0;
        show(&app);
        let edge = || library_row::edge(&app).0;
        let height = library_row::edge(&app).1;
        assert!(height > 20.0, "control: {height}");
        let middle = (adj.upper() / 2.0).round();
        for split in VIEWS {
            area.set_split(split);
            for (start, on) in [(-height, true), (middle, false), (middle, true)] {
                adj.set_value(start + if on { 40.0 } else { -40.0 });
                still();
                adj.set_value(start);
                still();
                let row = if on { height } else { 0.0 };
                assert_eq!((adj.value(), edge()), (start, row), "{split:?}");
                let (x, y) = (400.0, 300.0);
                let hold = layout().hold(start, y, x / f64::from(normal));
                for percent in [150.0, 60.0, 300.0, 100.0] {
                    let left = f64::from(area.ruler().width());
                    size::set(&app, percent, Some((left + x, y)));
                    still();
                    let l = layout();
                    let want = l.place(hold.pos).0 + hold.part * l.row - hold.y;
                    let off = adj.value() - want.max(-height);
                    assert!(off.abs() <= 3.0, "{split:?} {start} {percent}: {off}");
                    assert_eq!(edge(), row, "{split:?} {start} {percent}");
                }
                assert!((adj.value() - start).abs() <= 1.0, "{split:?} {start}");
            }
            // A scroll inside one row moves only the cells in view: GTK has no new place for all its cells.
            let l = layout();
            adj.set_value(l.place(l.first_full(middle)).0 + 2.0);
            still();
            let (own, value) = (grid.vadjustment().unwrap(), adj.value());
            let old = own.value();
            adj.set_value(value + 20.0);
            still();
            assert_eq!((adj.value(), own.value()), (value + 20.0, old), "{split:?}");
        }

        // The viewer has its own slider at the same place, and a page with no grid has none.
        ui.stack.set_visible_child_name(vm::PAGES[2]);
        wait("no slider", &|| !slider.root.is_visible());
        ui.stack.set_visible_child_name(vm::PAGES[0]);
        wait("the slider again", &|| slider.root.is_visible());
        model.open_viewer(1);
        set_actions(&app);
        assert!(!slider.root.is_visible());
        ui.window.destroy();
    }

    /// VIEW-027, VIEW-028: the viewer on the full screen. A double click enters and leaves it, and only the picture with its
    /// controls shows. The controls hide with the pointer, but not under the pointer or with the focus. A slideshow waits
    /// for the full image, goes on without it after a limit, and draws nothing in a pause or with hidden controls. Two
    /// selected pictures make a round. Each way out ends all of it. Controls: one click changes nothing, and in the window
    /// Escape closes the viewer.
    #[cfg(feature = "uitest")]
    fn the_viewer_fills_the_screen(gapp: &adw::Application) {
        use gtk::prelude::RootExt;
        let desktop = gtk::Settings::default().unwrap();
        // Each event of the test needs its own connection.
        desktop.set_gtk_double_click_time(10_000);
        let source = Rc::new(Pictures::default());
        let app = shown_from(gapp, 960, 100, source.clone());
        let (ui, full) = (&app.ui, &app.full);
        let model = app.open.borrow().clone().unwrap();
        {
            let mut s = app.settings.borrow_mut();
            (s.transition_ms, s.viewer_details, s.slideshow_seconds) = (0, true, 2);
        }
        ui.viewer_panel_scroll.set_visible(true);
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        let action = |name: &str| ui.window.lookup_action(name).unwrap();
        let act = |name: &str| action(name).activate(None);
        let slideshow = "slideshow";
        let parts = || {
            let shown = |w: &gtk::Widget| w.is_visible();
            let bars = full.bars.iter().chain(&ui.viewer_buttons).map(shown);
            let bars = bars.chain([ui.viewer_panel_scroll.is_visible()]);
            let bars: std::collections::BTreeSet<_> = bars.collect();
            let controls: std::collections::BTreeSet<_> = full.controls.iter().map(shown).collect();
            (bars, controls)
        };
        let (window, screen) = (
            ([true].into(), [false].into()),
            ([false].into(), [true].into()),
        );
        assert!(!action("viewer-fullscreen").is_enabled());
        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        wait("the viewer", &|| ui.viewer_scroll.is_mapped());
        assert_eq!(parts(), window);

        let (x, y) = (400, 320);
        let clicks = Rc::new(StdCell::new(0));
        let (count, c) = (gtk::GestureClick::new(), clicks.clone());
        count.connect_released(move |_, _, _, _| c.set(c.get() + 1));
        ui.viewer_scroll.add_controller(count);
        // A move before the layout does not reach the picture, and a move to the same place is no event.
        wait("the layout", &|| {
            let at = ui.window.pick(x.into(), y.into(), gtk::PickFlags::DEFAULT);
            at.is_some_and(|w| w.is_ancestor(&ui.viewer_scroll))
        });
        input(x + 50, y, "abs");
        input(x, y, "abs");
        wait("the pointer on the picture", &|| {
            let state = ui.viewer_scroll.state_flags();
            state.contains(gtk::StateFlags::PRELIGHT)
        });
        input(x, y, "b1c");
        wait("one click", &|| clicks.get() == 1);
        assert_eq!((full.is_on(), parts()), (false, window.clone()));
        input(x, y, "b1c");
        wait("the full screen", &|| full.is_on());
        assert_eq!(parts(), screen);
        wait("the whole window", &|| {
            let size = |w: &gtk::Widget| (w.width(), w.height());
            size(ui.viewer_overlay.upcast_ref()) == size(ui.window.upcast_ref())
        });
        assert_eq!(full.place.text(), "2 of 100");
        assert!(!full.locked.is_visible(), "no locked view");
        // An error message shows here too, and no control is over it.
        let what = vm::ErrorMessage {
            what: "what".into(),
            action: "action".into(),
        };
        app.main.borrow_mut().push_error(what);
        show(&app);
        wait("the message", &|| {
            let below = |w: &gtk::Widget| w.compute_bounds(&ui.window).unwrap().y();
            let line = ui.error_revealer.compute_bounds(&ui.window).unwrap();
            ui.error_what.is_mapped()
                && line.height() > 0.0
                && below(&full.controls[1]) >= line.y() + line.height()
        });
        app.main.borrow_mut().dismiss_error();
        show(&app);
        full.controls[3].emit_by_name::<()>("clicked", &[]);
        assert_eq!(full.place.text(), "3 of 100");
        full.controls[2].emit_by_name::<()>("clicked", &[]);
        assert_eq!((full.place.text(), full.is_on()), ("2 of 100".into(), true));

        // A finger. In the test, no device gives the event.
        let controllers = ui.viewer_scroll.observe_controllers();
        let swipe = (0..controllers.n_items())
            .find_map(|i| controllers.item(i).and_downcast::<gtk::GestureSwipe>())
            .unwrap();
        for (speed, up, at) in [
            (-900.0, 50.0, 2),
            (900.0, 50.0, 1),
            (900.0, 800.0, 1),
            (90.0, 0.0, 1),
        ] {
            swipe.emit_by_name::<()>("swipe", &[&speed, &up]);
            assert_eq!(model.viewer_pos(), Some(at), "{speed} {up}");
        }

        // The controls hide, and a move or the focus brings them back.
        let cursor = || ui.viewer_overlay.cursor().and_then(|c| c.name());
        let hidden = || full.hidden.get();
        wait("no controls", &hidden);
        assert_eq!(cursor().as_deref(), Some("none"));
        assert!(full.controls.iter().all(|c| !c.can_target()));
        input(x + 9, y, "abs");
        wait("the controls", &|| !hidden());
        assert_eq!(cursor(), None);
        let button = &full.controls[2];
        let middle = button.compute_point(&ui.window, &gtk::graphene::Point::new(20.0, 20.0));
        let middle = middle.unwrap();
        input(middle.x() as i32, middle.y() as i32, "abs");
        let time_over = || full.hide.borrow().is_none();
        wait("the pointer on a button", &|| {
            button.state_flags().contains(gtk::StateFlags::PRELIGHT)
        });
        wait("the end of the time", &time_over);
        assert!(!hidden(), "under the pointer");
        input(x, y, "abs");
        wait("no controls", &hidden);
        // The key Tab.
        key(23, "click");
        wait("the controls", &|| !hidden());
        assert!(fullscreen::has_focus(&app));
        assert!(button.grab_focus());
        wait("the end of the time", &time_over);
        assert!(!hidden(), "with the focus");
        act("viewer-next");
        assert!(fullscreen::has_focus(&app), "a step keeps the focus");
        act("viewer-previous");

        // A slideshow.
        source.0.borrow_mut().clear();
        act("viewer-next");
        wait("the request", &|| !source.0.borrow().is_empty());
        let runs = || full.show.get().is_some_and(|s| s.runs());
        let draws = || full.animation.borrow().is_some();
        assert!(action("trash").is_enabled(), "control");
        // The program is not there, so the window has no action.
        let cast = gio::SimpleAction::new(vgrid::CAST, None);
        ui.window.add_action(&cast);
        set_actions(&app);
        assert!(cast.is_enabled(), "control");
        act(slideshow);
        assert!(!fullscreen::has_focus(&app));
        assert!(full.moves() && !runs() && !draws(), "it waits");
        assert!(full.awake.get().is_some() && full.pause.is_visible());
        assert!(!action("trash").is_enabled());
        assert!(!cast.is_enabled() && full.cast.is_visible());
        let image = || vgrid::Thumb::new(60, 40, vec![100; 60 * 40 * 4]);
        source.0.take().pop().unwrap().send(Ok(image()));
        wait("the time", &runs);
        assert!(draws() && full.line.is_visible());
        act("slideshow-pause");
        assert!(full.timer.borrow().is_none() && !draws());
        assert!(full.awake.get().is_none() && full.line.is_visible());
        assert_eq!(full.pause_content.label(), "Continue");
        assert!(cast.is_enabled(), "in a pause, the picture stays");
        act("slideshow-pause");
        assert!(runs() && draws() && full.awake.get().is_some());
        // The next picture never comes in full quality, and the one after it shows anyway.
        wait("the next picture", &|| model.viewer_pos() == Some(3));
        wait("no controls", &hidden);
        assert!(!draws() && !full.line.is_visible());
        wait("the picture after it", &|| model.viewer_pos() == Some(4));
        // The next picture has the new time of the settings.
        let long = || {
            let now = std::time::Duration::from_micros(glib::monotonic_time() as u64);
            let rest = full
                .show
                .get()
                .filter(|s| s.runs())
                .and_then(|s| s.rest(now));
            rest.is_some_and(|r| r.as_secs() > 20)
        };
        app.settings.borrow_mut().slideshow_seconds = 30;
        assert!(!long(), "control");
        source.0.borrow_mut().clear();
        act("viewer-next");
        wait("the request", &|| !source.0.borrow().is_empty());
        source.0.take().pop().unwrap().send(Ok(image()));
        wait("the new time", &long);
        act(slideshow);
        assert!(full.is_on() && full.show.get().is_none(), "it stops");
        assert!(full.awake.get().is_none() && full.timer.borrow().is_none());
        act(slideshow);

        // The desktop ends the full screen. The test has no window manager that does it.
        ui.window.notify("fullscreened");
        assert_eq!((full.is_on(), parts()), (false, window.clone()));
        assert!(full.show.get().is_none() && full.awake.get().is_none());
        act("viewer-fullscreen");
        act(slideshow);

        // Escape: the window, and then the grid.
        act("viewer-close");
        assert_eq!((full.is_on(), parts()), (false, window.clone()));
        assert!(full.show.get().is_none() && full.awake.get().is_none());
        assert!(model.viewer_open());
        act("viewer-close");
        assert!(!model.viewer_open());

        // The selected pictures go around.
        let selection = ui.pane.view.model().unwrap();
        selection.select_item(3, true);
        wait("one selected", &|| !action(slideshow).is_enabled());
        selection.select_item(6, false);
        assert!(action(slideshow).is_enabled());
        act(slideshow);
        let mut places = Vec::new();
        for _ in 0..3 {
            places.push((model.viewer_pos().unwrap(), full.place.text().to_string()));
            act("viewer-next");
        }
        let (one, two) = ((3, "1 of 2".into()), (6, "2 of 2".into()));
        assert_eq!(places, [one.clone(), two, one]);

        // A new order closes the viewer, and all ends with it.
        model.reload(entries(90));
        wait("the end", &|| !full.is_on());
        assert!(full.show.get().is_none() && full.awake.get().is_none());
        assert!(full.hide.borrow().is_none() && full.timer.borrow().is_none());
        assert_eq!(parts(), window);
        assert!(RootExt::focus(&ui.window).is_some());
        desktop.reset_property("gtk-double-click-time");
        ui.window.destroy();
    }

    /// VIEW-026: a video, a picture with a long name and lens, a preview of a RAW file and an error keep the size of the
    /// view, so the ready neighbours stay. A new scale of the display alone reports the size again. The next library gets
    /// the size too, also when the widgets keep theirs. Control: the message shows, inside the view of the picture.
    #[cfg(feature = "uitest")]
    fn the_view_of_the_viewer_keeps_its_size(gapp: &adw::Application) {
        use vernicia_core::item::Details;
        let source = Rc::new(Pictures::default());
        let app = shown_from(gapp, 960, 100, source.clone());
        let ui = &app.ui;
        let model = app.open.borrow().clone().unwrap();
        app.settings.borrow_mut().transition_ms = 0;
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        let long = "W".repeat(200);
        let special = |id| Details {
            id,
            file: file_of(id),
            ..Default::default()
        };
        let ids = model.ids(&[2, 3]);
        let video = Details {
            name: "film.mp4".into(),
            video: true,
            ..special(ids[0])
        };
        let hostile = format!("<b>{long}</b>&amp;.jpg");
        let named = Details {
            name: hostile.clone(),
            lens: Some(format!("{long} {long}")),
            camera: Some(long.clone()),
            ..special(ids[1])
        };
        source.2.borrow_mut().extend([video, named]);

        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        wait("a request", &|| !source.1.borrow().is_empty());
        let view = source.1.borrow()[0].1;
        // The time in which a new size starts new requests, and some frames.
        let rest = || {
            let end = std::time::Instant::now() + std::time::Duration::from_millis(400);
            wait("rest", &|| std::time::Instant::now() > end);
        };
        let same = |what: &str| {
            rest();
            let (w, h) = view_size(ui);
            assert_eq!((w as u32, h as u32), view, "{what}");
            let all = source.1.borrow();
            assert!(all.len() == 1 && all[0].1 == view, "{what}: a new request");
        };
        let over = |what: &str| {
            let b = ui.viewer_message.compute_bounds(&ui.viewer_scroll).unwrap();
            let (w, h) = view_size(ui);
            assert!(ui.viewer_message.is_mapped(), "{what}: no message");
            assert!(
                b.x() >= 0.0 && b.x() + b.width() <= w as f32,
                "{what}: {b:?}"
            );
            assert!(
                b.y() > h as f32 / 2.0 && b.y() + b.height() <= h as f32,
                "{what}: {b:?}"
            );
        };
        let next = || {
            ui.window
                .lookup_action("viewer-next")
                .unwrap()
                .activate(None)
        };
        same("the first picture");
        let row = || {
            let list = ui.viewer_panel.first_child();
            let list = list.and_downcast::<gtk::ListBox>().unwrap();
            list.row_at_index(0)
                .and_downcast::<adw::ActionRow>()
                .unwrap()
        };
        let first = row();
        next();
        same("a video");
        over("a video");
        next();
        same("a long name");
        assert_eq!(row().subtitle().unwrap(), hostile);
        assert!(!row().uses_markup(), "text and no markup");
        assert!(row() == first && row().is_mapped(), "the rows stay");
        let details = || {
            let action = ui.window.lookup_action(viewer::DETAILS).unwrap();
            action.activate(None);
        };
        let panel = &ui.viewer_panel_scroll;
        assert_eq!(panel.width(), 320);
        details();
        wait("the full width", &|| view_size(ui).0 as u32 == view.0 + 320);
        assert!(!panel.is_mapped());
        details();
        wait("the panel", &|| view_size(ui).0 as u32 == view.0);
        same("the panel hidden and back at once");
        source.0.borrow_mut().clear();
        next();
        wait("the full request", &|| !source.0.borrow().is_empty());
        let raw = vgrid::Thumb {
            preview_only: true,
            ..vgrid::Thumb::new(30, 20, vec![90; 30 * 20 * 4])
        };
        source.0.take().pop().unwrap().send(Ok(raw));
        wait("the message", &|| ui.viewer_message.is_visible());
        same("a preview of a RAW file");
        over("a preview of a RAW file");

        // No widget changes its size, as at a move to a display with another scale.
        model.set_viewer_view((10, 10));
        ui.window.surface().unwrap().notify("scale");
        same("a new scale");
        ui.window
            .lookup_action("viewer-close")
            .unwrap()
            .activate(None);

        let source = Rc::new(Pictures::default());
        set_model(&app, &GridModel::new(entries(100), source.clone()));
        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        wait("a request of the next library", &|| {
            source.1.borrow().iter().any(|r| r.1 == view)
        });
        ui.window.destroy();
    }

    /// VIEW-022 and VIEW-025: the panel changes no text while the picture moves. A run of steps gives one update, with the
    /// last picture. The command for the folder brings the panel to the picture that shows. A closed viewer and the empty
    /// model of a lock clear the panel at once. Control: with the speed *Off*, each step changes the panel.
    #[cfg(feature = "uitest")]
    fn the_panel_waits_while_the_picture_moves(gapp: &adw::Application) {
        use vernicia_core::item::Details;
        let source = Rc::new(Pictures::default());
        let app = shown_from(gapp, 960, 100, source.clone());
        let ui = &app.ui;
        let model = app.open.borrow().clone().unwrap();
        app.settings.borrow_mut().transition_ms = 1000;
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        let ids = model.ids(&(0..20).collect::<Vec<_>>());
        for &id in &ids {
            source.2.borrow_mut().push(Details {
                id,
                file: file_of(id),
                name: format!("{id}.jpg"),
                ..Default::default()
            });
        }
        let name = |pos: u32| format!("{}.jpg", ids[pos as usize]);
        let row = ui.viewer_panel.first_child().unwrap().first_child();
        let row = row.and_downcast::<adw::ActionRow>().unwrap();
        let text = || row.subtitle().unwrap().to_string();
        let updates = Rc::new(StdCell::new(0));
        let u = updates.clone();
        row.connect_subtitle_notify(move |_| u.set(u.get() + 1));
        let act = |name: &str| ui.window.lookup_action(name).unwrap().activate(None);
        let arrived = |pos: u32| {
            wait("details", &|| model.viewer_label().contains(&name(pos)));
        };
        let shows = |pos: u32| wait("the panel", &|| text() == name(pos));

        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        ui.motion.hold(true);
        arrived(1);
        assert_eq!(text(), "", "the open");
        ui.motion.hold(false);
        shows(1);
        assert!(!ui.motion.runs());

        updates.set(0);
        for pos in 2..6 {
            act("viewer-next");
            ui.motion.hold(true);
            arrived(pos);
            assert_eq!((text(), updates.get()), (name(1), 0), "a step");
        }
        ui.motion.hold(false);
        shows(5);
        assert!(!ui.motion.runs());
        assert_eq!(updates.get(), 1, "one update for a run of steps");

        act("viewer-next");
        arrived(6);
        assert!(ui.motion.runs() && text() == name(5));
        act(vgrid::OPEN_LOCATION);
        assert_eq!(text(), name(6), "the folder of the picture that shows");

        act("viewer-next");
        act(vgrid::OPEN_LOCATION);
        assert_eq!(text(), "", "the details are not there");
        shows(7);

        // A key that stays down: no transition, and the pictures change fast.
        app.repeats.set(true);
        act("viewer-next");
        arrived(8);
        assert!(!ui.motion.runs() && text() == name(7));
        set_repeats(&app, false);
        shows(8);

        app.settings.borrow_mut().transition_ms = 0;
        app.repeats.set(true);
        act("viewer-next");
        arrived(9);
        assert_eq!(text(), name(9), "control: the speed Off");
        app.repeats.set(false);

        app.settings.borrow_mut().transition_ms = 1000;
        act("viewer-next");
        arrived(10);
        assert!(ui.motion.runs() && text() == name(9));
        act("viewer-close");
        assert_eq!(text(), "", "a closed viewer");
        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        shows(1);
        act("viewer-next");
        assert!(ui.motion.runs() && text() == name(1));
        set_model(&app, &GridModel::new(Vec::new(), source.clone()));
        assert_eq!(text(), "", "a lock");
        ui.window.destroy();
    }

    /// VIEW-008 and VIEW-024: the view, or the width of the window, changes while the viewer is open. After the close, the
    /// full cell of the last picture is in view, with the new columns. Control: it was out of view.
    #[cfg(feature = "uitest")]
    fn the_view_changes_behind_the_viewer(gapp: &adw::Application) {
        let app = shown_from(gapp, 960, 100_000, Rc::new(Pictures::default()));
        let (ui, area) = (&app.ui, &app.ui.pane.area);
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
        let adj = ui.pane.scroll.vadjustment();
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
            ui.pane.view.emit_by_name::<()>("activate", &[&pos]);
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
            let columns = (ui.pane.view.width() / size) as usize;
            let l = model.layout(columns, f64::from(size));
            assert_eq!(l.split, after);
            let y = l.place(last as usize).0 - adj.value().trunc();
            assert!(
                (y as f32 + 2.0 - cell.y()).abs() < 1.0,
                "{what}: {y} {cell:?}"
            );
            let picked = ui.pane.view.model().unwrap().selection();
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
            let columns = (ui.pane.view.width() / area.cell_size()) as usize;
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
                ui.pane
                    .view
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
            let all = ui.pane.view.observe_controllers();
            let drags = all.iter::<gtk::glib::Object>().flatten();
            let mut drags = drags.filter_map(|c| c.downcast::<gtk::GestureDrag>().ok());
            assert!(drags.next().unwrap().is_touch_only(), "{split:?}");
            assert!(drags.any(|g| !g.is_touch_only()), "control: {split:?}");
        }
        // An item that opens with no selection of its own. Control: a selected item keeps the others.
        let s = ui.pane.view.model().unwrap();
        for (pos, others) in [(5u32, 2u64), (9, 0)] {
            s.select_item(3, true);
            s.select_range(4, 2, false);
            ui.pane.view.emit_by_name::<()>("activate", &[&pos]);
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
        let (ui, area) = (&app.ui, &app.ui.pane.area);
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
            let s = ui.pane.view.model().unwrap().selection();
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
            ui.pane.view.grab_focus();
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
                ..Default::default()
            };
            model.trash_done(false, Ok(moved), Some(entries(ITEMS).split_off(1)));
            still();
            assert_eq!(picked().1, 0);
        };
        for split in VIEWS {
            area.set_split(split);
            let view = |next: usize| {
                model.reload(entries(ITEMS));
                ui.pane.view.grab_focus();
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
                ui.pane.view.max_columns() as usize,
                f64::from(area.cell_size()),
            );
            let adj = ui.pane.scroll.vadjustment();
            let y = l.place(3000).0;
            let trash_one = |what: &str, value: f64| {
                model.reload(entries(ITEMS));
                adj.set_value(y);
                area.focus_item(3000);
                area.select_only(3000);
                still();
                if what == "viewer" {
                    ui.pane.view.emit_by_name::<()>("activate", &[&3000u32]);
                    still();
                } else if value != y {
                    adj.set_value(value);
                    still();
                }
                let before = adj.value();
                let moved = vernicia_core::item::Moved {
                    done: vec![3000],
                    failed: Vec::new(),
                    ..Default::default()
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
                ui.pane.view.model().unwrap().set_selection(&all, &all);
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
                        ..Default::default()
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
                    ui.pane.view.grab_focus();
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
                    ui.pane.view.emit_by_name::<()>("activate", &[&3000u32]);
                    still();
                }
                let top = || model.layout(l.columns, l.row).first_full(adj.value());
                let (value, item, viewer) = (adj.value(), top(), what == "viewer");
                act_page("map");
                still();
                if what == "import" {
                    model.reload(entries(ITEMS));
                } else {
                    let moved = vernicia_core::item::Moved {
                        done: vec![3000],
                        failed: Vec::new(),
                        ..Default::default()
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
                    // Over the grid, the row shows again. The item with the focus is below it and not behind it.
                    let now = model.layout(l.columns, l.row).place(3000).0;
                    let below = now - library_row::edge(&app).1;
                    let want = if viewer { value } else { below };
                    assert_eq!(adj.value(), want, "{what}");
                }
            }
            // Tab goes in and out of the grid in one step, to the item with the focus. Control: it went to the next
            // item.
            const TAB: i32 = 23;
            model.reload(entries(ITEMS));
            adj.set_value(y);
            ui.pane.view.grab_focus();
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
            // The row of the library stays while it has the focus.
            let below = value + library_row::edge(&app).0;
            let row = model.layout(l.columns, l.row).first_full(below) as u32;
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
                ui.pane.view.grab_focus();
                still();
                area.set_split(to);
                model.reload(entries(ITEMS));
                ui.pane.view.grab_focus();
                with(&[], HOME);
                adj.set_value(200_000.0);
                still();
                let cells = std::iter::successors(ui.pane.view.first_child(), |c| c.next_sibling());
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
        let adj = ui.pane.scroll.vadjustment();
        for ((by, then), split, code) in cases.flat_map(|c| {
            VIEWS
                .into_iter()
                .flat_map(move |d| [Some(DOWN), Some(SPACE), None].map(|k| (c, d, k)))
        }) {
            let what = format!("{by:?}, {then:?}, {split:?}, key {code:?}");
            area.set_split(split);
            let mut model = first.clone();
            model.reload(entries(ITEMS));
            ui.pane.view.grab_focus();
            still();
            // Home goes to the first item, also when the item with the focus is not selected.
            with(&[], HOME);
            assert_eq!((picked(), area.focused()), (range(0, 0), Some(0)), "{what}");
            let l = model.layout(
                ui.pane.view.max_columns() as usize,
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
                    ui.pane.view.emit_by_name::<()>("activate", &[&from]);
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
                        ..Default::default()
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
                    wait("dialog", &|| ui.window.visible_dialog().is_some());
                    app.preferences.upgrade().unwrap().close();
                    wait("close", &|| !preferences::is_open(&app));
                }
                T::Library => {
                    model = GridModel::new(entries(ITEMS), Rc::new(Pictures::default()));
                    app.open.replace(Some(model.clone()));
                    bind_grid(&app, &model);
                    still();
                    ui.pane.view.grab_focus();
                }
            }
            still();
            let shown = |pos: u32| {
                let cell = area.picture_at(pos).unwrap();
                cell.y() + cell.height() > 0.0 && cell.y() < area.height() as f32
            };
            let selection = || ui.pane.view.model().unwrap().selection().copy();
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

    /// VIEW-015: a right click, a long press and the menu key open the menu at a picture, in each view of the grid. A picture
    /// that is not selected becomes the only selected one, else the selection stays. The view stays at a click, and a key
    /// brings the picture into view. The menu goes with the grid and does not come back with it.
    #[cfg(feature = "uitest")]
    fn the_menu_works_on_the_selection(gapp: &adw::Application) {
        use gtk::prelude::PopoverExt;
        let app = shown_grid(gapp, 960);
        let (ui, area) = (&app.ui, &app.ui.pane.area);
        let menu = area.last_child().and_downcast::<gtk::PopoverMenu>();
        let menu = menu.unwrap();
        let picked = || -> Vec<u32> { selected(&app) };
        let close = || {
            menu.popdown();
            wait("no menu", &|| !menu.is_mapped());
        };
        let open = |what: &str| wait(what, &|| menu.is_mapped());
        let adj = ui.pane.scroll.vadjustment();
        let point = |pos: u32| {
            let cell = area.picture_at(pos).unwrap();
            let middle = gtk::graphene::Point::new(cell.x() + 40.0, cell.y() + 40.0);
            let at = area.compute_point(&ui.window, &middle).unwrap();
            let (dx, dy) = ui.window.surface_transform();
            (at.x() as i32 + dx as i32, at.y() as i32 + dy as i32)
        };
        let right_click = |pos| {
            let (x, y) = point(pos);
            input(x, y, "abs");
            input(x, y, "b3c");
        };
        let frames = Rc::new(StdCell::new(0));
        let f = frames.clone();
        let clock = ui.window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| f.set(f.get() + 1));
        let still = || {
            let end = frames.get() + 5;
            wait("frames", &|| {
                ui.pane.view.queue_draw();
                frames.get() >= end
            });
        };
        for split in VIEWS {
            area.set_split(split);
            adj.set_value(0.0);
            still();
            ui.pane.view.model().unwrap().unselect_all();
            right_click(3);
            open("menu of a click");
            assert_eq!(picked(), [3], "{split:?}");
            assert_eq!(adj.value(), 0.0, "{split:?}");
            close();
            ui.pane.view.model().unwrap().select_range(1, 3, true);
            right_click(2);
            open("menu of the selection");
            assert_eq!(picked(), [1, 2, 3], "{split:?}");
            close();
            assert_eq!(area.focused(), Some(2), "{split:?}: the focus comes back");
            right_click(0);
            open("menu of another picture");
            assert_eq!(picked(), [0], "{split:?}");
            close();

            // The X server gives no touch events here, so the gesture gets its signal.
            let controllers = ui.pane.view.observe_controllers();
            let long = (0..controllers.n_items())
                .find_map(|i| controllers.item(i).and_downcast::<gtk::GestureLongPress>());
            let long = long.unwrap();
            assert!(long.is_touch_only());
            let cell = area.picture_at(1).unwrap();
            let grid = ui.pane.view.compute_bounds(area).unwrap();
            let (x, y) = (
                f64::from(cell.x() - grid.x()),
                f64::from(cell.y() - grid.y()),
            );
            // The first one selects the picture, and the next one is on a selected picture.
            long.emit_by_name::<()>("pressed", &[&(x + 9.0), &(y + 9.0)]);
            assert!(!menu.is_visible(), "{split:?}");
            assert_eq!(picked(), [0, 1], "{split:?}");
            area.end_sweep();
            long.emit_by_name::<()>("pressed", &[&(x + 9.0), &(y + 9.0)]);
            open("menu of a long press");
            assert_eq!(picked(), [0, 1], "{split:?}");
            assert!(!area.sweeps(), "{split:?}");
            close();
            area.select_only(1);
            // The place of no picture has no menu.
            long.emit_by_name::<()>("pressed", &[&-5.0, &-5.0]);
            assert!(!menu.is_visible(), "{split:?}");

            // The picture with the focus is far out of view.
            for shift in [false, true] {
                adj.set_value(4000.0);
                wait("scroll", &|| {
                    area.picture_at(1).is_some_and(|r| r.y() < -1000.0)
                });
                if shift {
                    key(50, "press");
                    key(76, "click");
                    key(50, "release");
                } else {
                    key(135, "click");
                }
                open("menu of a key");
                assert_eq!(picked(), [1], "{split:?}");
                wait("the picture", &|| {
                    area.picture_at(1).is_some_and(|r| r.y() >= 0.0)
                });
                let place = menu.pointing_to().1;
                let cell = area.picture_at(1).unwrap();
                assert!(
                    (place.y() - cell.y() as i32).abs() <= 4,
                    "{place:?} {cell:?}"
                );
                close();
            }
        }
        // A menu that shows gets its new size.
        adj.set_value(0.0);
        still();
        right_click(0);
        open("menu before the new size");
        menu.set_size_request(500, -1);
        wait("the new size", &|| menu.width() >= 500);
        menu.set_size_request(-1, -1);
        close();

        key(135, "click");
        open("menu before the change of the page");
        ui.library.set_visible_child_name("closing");
        wait("no menu", &|| !menu.is_mapped());
        ui.library.set_visible_child_name("grid");
        wait("grid", &|| ui.pane.view.is_mapped());
        assert!(!menu.is_visible());

        // The new model has fewer items than the position of the menu.
        adj.set_value(0.0);
        still();
        right_click(8);
        open("menu before the new library");
        bind_grid(&app, &GridModel::new(entries(5), Rc::new(NoFiles)));
        wait("no menu", &|| !menu.is_visible());
        input(640, 512, "abs");
        ui.window.destroy();
    }

    /// VIEW-015: after a long press, the pictures from the first one to the finger are selected, in each view of the grid, and
    /// the ones of before stay. A tap adds or takes out. No test has a finger, so the gestures get their signals.
    #[cfg(feature = "uitest")]
    fn a_finger_selects_more_pictures(gapp: &adw::Application) {
        use gtk::subclass::prelude::ObjectSubclassIsExt;
        fn all<T: IsA<gtk::glib::Object>>(w: &impl IsA<gtk::Widget>) -> Vec<T> {
            let all = w.observe_controllers();
            let all = (0..all.n_items()).filter_map(|i| all.item(i).and_downcast::<T>());
            all.collect()
        }
        let app = shown_grid(gapp, 960);
        let (ui, area) = (&app.ui, &app.ui.pane.area);
        let (view, adj) = (&ui.pane.view, ui.pane.scroll.vadjustment());
        let model = app.open.borrow().clone().unwrap();
        let picked = || selected(&app);
        let long = all::<gtk::GestureLongPress>(view).remove(0);
        let over = ui.pane.scroll.parent().unwrap();
        let button = over.last_child().and_downcast::<gtk::Button>().unwrap();
        let frames = Rc::new(StdCell::new(0));
        let f = frames.clone();
        let clock = ui.window.frame_clock().unwrap();
        clock.connect_after_paint(move |_| f.set(f.get() + 1));
        let touch = area.imp().touch.get().unwrap();
        let taps = all::<gtk::GestureClick>(area);
        let phase = |p| taps.iter().find(|g| g.propagation_phase() == p).unwrap();
        let before = phase(gtk::PropagationPhase::Capture);
        let after = phase(gtk::PropagationPhase::Bubble);
        assert!(before.is_touch_only() && after.is_touch_only());
        // The middle of a picture in the grid view.
        let point = |pos: u32| {
            let cell = area.picture_at(pos).unwrap();
            let half = f64::from(cell.width()) / 2.0;
            let x = f64::from(cell.x()) - f64::from(area.imp().left.get());
            (x + half, f64::from(cell.y()) + half)
        };
        let press = |pos| {
            let (x, y) = point(pos);
            long.emit_by_name::<()>("pressed", &[&x, &y]);
        };
        let to = |pos| {
            let (x, y) = point(pos);
            area.sweep_to(x, y, true);
        };
        let lift = || touch.emit_by_name::<()>("end", &[&None::<gdk::EventSequence>]);
        // The three gestures of a tap in their order. The first one stops the others when it claims the finger.
        let tap = |pos: Option<u32>, n: i32| {
            let (x, y) = pos.map_or((-5.0, 5.0), point);
            let x = x + f64::from(area.imp().left.get());
            let claims = area.by_touch() && pos.is_some();
            before.emit_by_name::<()>("pressed", &[&n, &x, &y]);
            before.emit_by_name::<()>("released", &[&n, &x, &y]);
            if !claims {
                if let Some(pos) = pos {
                    let select = (pos, false, false).to_variant();
                    view.activate_action("list.select-item", Some(&select))
                        .unwrap();
                }
                after.emit_by_name::<()>("released", &[&n, &x, &y]);
            }
        };
        let rests = || {
            wait("rest", &|| {
                view.queue_draw();
                let placed = area.picture_at(0).is_some();
                placed && glib::monotonic_time() - area.imp().scrolled.get() > 200_000
            });
        };
        for split in VIEWS {
            area.set_split(split);
            adj.set_value(0.0);
            rests();
            view.model().unwrap().unselect_all();

            // A normal tap selects one. The second one takes it away, but not as a part of a double tap.
            tap(Some(4), 1);
            assert_eq!(picked(), [4], "{split:?}");
            tap(Some(4), 2);
            assert_eq!(picked(), [4], "{split:?}: a double tap");
            tap(Some(6), 1);
            assert_eq!(picked(), [6], "{split:?}");
            tap(Some(6), 1);
            assert!(picked().is_empty(), "{split:?}");
            tap(Some(9), 1);
            // Another part of the test makes this time longer.
            area.settings().reset_property("gtk-long-press-time");
            before.emit_by_name::<()>("pressed", &[&1, &-5.0, &5.0]);
            let start = glib::monotonic_time();
            wait("a long hold", &|| glib::monotonic_time() - start > 700_000);
            after.emit_by_name::<()>("released", &[&1, &-5.0, &5.0]);
            assert_eq!(picked(), [9], "{split:?}: a long hold");
            tap(None, 1);
            assert!(picked().is_empty(), "{split:?}: a free place");

            // The long press adds to a normal tap, and a finger that did not go far selects only its picture.
            tap(Some(9), 1);
            press(3);
            assert_eq!(picked(), [3, 9], "{split:?}");
            let (x, y) = point(4);
            area.sweep_to(x, y, false);
            assert_eq!(picked(), [3, 9], "{split:?}");
            to(6);
            assert_eq!(picked(), [3, 4, 5, 6, 9], "{split:?}");
            to(11);
            assert_eq!(picked(), (3..=11).collect::<Vec<_>>(), "{split:?}");
            to(4);
            assert_eq!(picked(), [3, 4, 9], "{split:?}: back");
            to(1);
            assert_eq!(picked(), [1, 2, 3, 9], "{split:?}: before the first one");
            let (x, y) = point(3);
            area.sweep_to(x, y, false);
            assert_eq!(picked(), [3, 9], "{split:?}: at the first one again");
            to(4);
            lift();
            assert!(!area.sweeps());
            to(8);
            assert_eq!(picked(), [3, 4, 9], "{split:?}: after the release");

            // Taps, and a second long press.
            tap(Some(6), 1);
            tap(Some(4), 1);
            assert_eq!(picked(), [3, 6, 9], "{split:?}");
            press(12);
            to(13);
            lift();
            assert_eq!(picked(), [3, 6, 9, 12, 13], "{split:?}");
            // A tap that stops a scroll changes nothing.
            adj.set_value(1.0);
            tap(Some(6), 1);
            tap(None, 1);
            assert_eq!(picked().len(), 5, "{split:?}");
            rests();
            // A change of the library keeps the selection and ends only the finger.
            press(2);
            model.reload(entries(2999));
            assert!(!area.sweeps() && area.by_touch(), "{split:?}");
            assert_eq!(picked().len(), 6, "{split:?}");
            model.reload(entries(3000));
            rests();
            assert_eq!(picked(), [2, 3, 6, 9, 12, 13], "{split:?}");
            tap(None, 1);
            assert!(picked().is_empty() && !area.by_touch(), "{split:?}");
            // The last picture that goes ends it too: the next tap is a normal one.
            press(5);
            lift();
            tap(Some(5), 1);
            tap(Some(7), 1);
            tap(Some(8), 1);
            assert_eq!(picked(), [8], "{split:?}");
            // A selection with the mouse is not one of a finger.
            press(5);
            lift();
            assert!(button.is_visible(), "{split:?}");
            area.select_only(2);
            assert!(!button.is_visible(), "{split:?}");
            tap(Some(8), 1);
            assert_eq!(picked(), [8], "{split:?}");

            // The grid scrolls under a finger that is still at the edge, and back.
            view.model().unwrap().unselect_all();
            press(5);
            let (x, _) = point(5);
            area.sweep_to(x, f64::from(area.height()) - 5.0, true);
            wait("scroll down", &|| adj.value() > 600.0);
            let down = picked();
            assert_eq!(down, (5..5 + down.len() as u32).collect::<Vec<_>>());
            assert!(area.picture_at(down[down.len() - 1]).unwrap().y() > 0.0);
            area.sweep_to(x, 5.0, true);
            wait("scroll up", &|| adj.value() <= adj.lower());
            assert_eq!(picked()[picked().len() - 1], 5, "{split:?}");
            area.sweep_to(x, f64::from(area.height()) / 2.0, true);
            let value = adj.value();
            rests();
            assert_eq!(adj.value(), value, "{split:?}: no scroll in the middle");
            lift();
        }
        // The button is in the corner of the grid. It clears the selection of a finger and gives the focus back.
        let still = || {
            let n = frames.get() + 4;
            wait("frames", &|| {
                view.queue_draw();
                frames.get() >= n
            });
        };
        view.model().unwrap().unselect_all();
        tap(Some(4), 1);
        assert!(!button.is_visible(), "a normal tap");
        press(5);
        to(6);
        area.focus_here(6);
        still();
        let place = button.compute_bounds(&over).unwrap();
        assert!(place.width() >= 48.0 && place.height() >= 48.0, "{place:?}");
        let gaps = (
            over.width() as f32 - place.x() - place.width(),
            over.height() as f32 - place.y() - place.height(),
        );
        assert!((8.0..40.0).contains(&gaps.0) && (8.0..40.0).contains(&gaps.1));
        assert!(button.grab_focus() && button.has_focus());
        button.emit_clicked();
        assert!(picked().is_empty() && !button.is_visible());
        assert!(!area.sweeps() && !area.by_touch());
        assert_eq!(area.focused(), Some(6));

        // Escape clears each selection, also with the focus out of the grid, and the focus stays. A menu goes first.
        wait("active", &|| ui.window.is_active());
        view.model().unwrap().select_range(4, 3, true);
        key(135, "click");
        let menu = area.last_child().and_downcast::<gtk::PopoverMenu>();
        let menu = menu.unwrap();
        wait("menu", &|| menu.is_mapped());
        key(9, "click");
        wait("no menu", &|| !menu.is_mapped());
        still();
        assert_eq!(picked(), [4, 5, 6], "the menu closes first");
        key(9, "click");
        wait("no selection", &|| picked().is_empty());
        assert_eq!(area.focused(), Some(6));
        press(5);
        lift();
        assert!(button.grab_focus());
        key(9, "click");
        wait("no selection of the finger", &|| picked().is_empty());
        assert_eq!(area.focused(), Some(6));

        // The page of the trash does the same, with its own menu.
        let pane = &app.trash.pane;
        let trash = GridModel::new(entries(3000), Rc::new(NoFiles));
        bind_pane(&app, |a| &a.trash.pane, &trash);
        assert!(pane.area.start_sweep(2));
        assert!(pane.area.by_touch() && !pane.area.start_sweep(2));
        assert_eq!(selected_in(pane), [2]);
        assert!(pane.area.clear_selection() && !pane.area.by_touch());
        // Another library, for example at the lock of the pictures.
        view.model().unwrap().unselect_all();
        press(5);
        bind_grid(&app, &GridModel::new(entries(5), Rc::new(NoFiles)));
        assert!(!area.sweeps() && !area.by_touch() && picked().is_empty());
        ui.window.destroy();
    }

    /// SET-007: a full image that arrives does not take the focus from a setting of the view, so the next key stays in this
    /// setting. SET-001: a drop does nothing while the settings dialog is open. Control: after its close, the drop works.
    #[cfg(feature = "uitest")]
    fn the_settings_keep_the_focus_and_the_window(gapp: &adw::Application) {
        let source = Rc::new(Pictures::default());
        let app = shown_from(gapp, 960, 100, source.clone());
        let ui = &app.ui;
        let model = app.open.borrow().clone().unwrap();
        app.settings.borrow_mut().transition_ms = 0;
        let settings = app.settings.borrow().clone();
        let _ = app.library.borrow_mut().opened("/".into(), &settings);
        let a = app.clone();
        model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
        ui.pane.view.emit_by_name::<()>("activate", &[&1u32]);
        wait("the request", &|| !source.0.borrow().is_empty());

        gapp.set_accels_for_action("win.viewer-next", &["Right"]);
        ui.window
            .lookup_action(vm::VIEW_SETTINGS)
            .unwrap()
            .activate(None);
        let mut slide = Vec::new();
        let mut todo = vec![ui.view_revealer.clone().upcast::<gtk::Widget>()];
        while let Some(w) = todo.pop() {
            todo.extend(std::iter::successors(w.first_child(), |c| c.next_sibling()));
            if let Some(b) = w.downcast_ref::<gtk::ToggleButton>() {
                slide.extend(b.label().filter(|l| l == "Slide").map(|_| b.clone()));
            }
        }
        let [slide] = &slide[..] else {
            panic!("{slide:?}")
        };
        wait("the settings", &|| {
            slide.is_mapped() && ui.view_revealer.is_child_revealed()
        });
        slide.grab_focus();
        let focus = || gtk::prelude::RootExt::focus(&ui.window).unwrap();
        assert_eq!(focus(), *slide.upcast_ref::<gtk::Widget>(), "control");
        let full = vgrid::Thumb::new(60, 40, vec![100; 60 * 40 * 4]);
        source.0.take().pop().unwrap().send(Ok(full));
        wait("label", &|| model.viewer_label().contains("full image"));
        assert_eq!(focus(), *slide.upcast_ref::<gtk::Widget>());
        key(114, "click");
        wait("the next choice", &|| {
            focus() != *slide.upcast_ref::<gtk::Widget>()
        });
        assert!(preferences::view_has_focus(&app), "{:?}", focus());
        assert_eq!(model.viewer_pos(), Some(1));

        let act = |name| ui.window.lookup_action(name).unwrap().activate(None);
        act(vm::PREFERENCES);
        wait("dialog", &|| ui.window.visible_dialog().is_some());
        let controllers = ui.window.observe_controllers();
        let target = (0..controllers.n_items())
            .find_map(|i| controllers.item(i).and_downcast::<gtk::DropTarget>());
        let target = target.unwrap();
        let drop = || {
            let list = gdk::FileList::from_array(&[gio::File::for_path("/none")]);
            let value = glib::BoxedValue(list.to_value());
            target.emit_by_name::<bool>("drop", &[&value, &9.0, &9.0])
        };
        assert!(!drop(), "a drop behind the dialog");
        // SET-008: the time of the slideshow.
        let mut todo = vec![ui.window.visible_dialog().unwrap().upcast::<gtk::Widget>()];
        let (mut seconds, mut design) = (None, None);
        while let Some(w) = todo.pop() {
            todo.extend(std::iter::successors(w.first_child(), |c| c.next_sibling()));
            design = design.or(w.clone().downcast::<adw::ComboRow>().ok());
            seconds = seconds.or(w.downcast::<adw::SpinRow>().ok());
        }
        let seconds = seconds.unwrap();
        assert_eq!(seconds.value(), 7.0);
        for (set, value) in [(12.0, 12), (100.0, 60), (0.0, 2)] {
            seconds.set_value(set);
            assert_eq!(app.settings.borrow().slideshow_seconds, value);
        }
        // SET-008: the design of the objects.
        let design = design.unwrap();
        assert_eq!(design.selected(), 1);
        for (i, (_, d)) in vernicia_core::settings::OBJECT_DESIGNS.iter().enumerate() {
            design.set_selected(i as u32);
            assert_eq!(app.settings.borrow().object_design, *d);
        }
        wait("save", &|| preferences::saves().is_none());
        preferences::close(&app);
        wait("close", &|| !preferences::is_open(&app));
        assert!(drop(), "control");
        wait("the message", &|| app.main.borrow().error().is_some());
        ui.window.destroy();
    }

    /// LIB-012: Ctrl+Z in a text field changes the text and restores no photo. Control: the same keys restore from the grid.
    #[cfg(feature = "uitest")]
    fn ctrl_z_belongs_to_a_text_field(gapp: &adw::Application) {
        let app = shown_from(gapp, 960, 100, Rc::new(NoFiles));
        let model = app.open.borrow().clone().unwrap();
        let moved = vernicia_core::item::Moved {
            done: vec![0],
            failed: Vec::new(),
            ..Default::default()
        };
        model.trash_done(false, Ok(moved), Some(entries(100)[1..].to_vec()));
        set_actions(&app);
        let entry = gtk::Entry::new();
        let toast = adw::Toast::builder().custom_title(&entry).build();
        app.ui.toast_overlay.add_toast(toast);
        wait("entry", &|| entry.is_mapped());
        entry.grab_focus();
        let undo = || {
            key(37, "press");
            key(52, "click");
            key(37, "release");
        };
        // The key a.
        key(38, "click");
        wait("the text", &|| entry.text() == "a");
        undo();
        wait("the undo of the text", &|| entry.text().is_empty());
        assert!(!model.trash_runs());
        // The text has nothing more to undo, and the key still belongs to it.
        undo();
        key(38, "click");
        wait("the text", &|| entry.text() == "a");
        assert!(!model.trash_runs());
        app.ui.pane.view.grab_focus();
        undo();
        wait("the restore", &|| model.trash_runs());
        app.ui.window.destroy();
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
        open.activate(None);
        open.activate(None);
        assert_eq!(app.ui.window.dialogs().n_items(), 1);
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

    /// UI-007: a name of 255 characters with no space in an error, in the current work or on the button of the first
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
        let old = std::time::Instant::now()
            .checked_sub(vm::work::DELAY)
            .unwrap();
        (app.work.works.borrow_mut()).start(name.clone(), vm::work::Kind::Background, old);
        ui.use_default.set_label(&name);
        show(&app);
        for (what, w) in [
            ("error", ui.error_what.upcast_ref::<gtk::Widget>()),
            ("action", ui.error_action.upcast_ref()),
            ("button", ui.use_default.upcast_ref()),
        ] {
            assert!(least(w) < before, "{what}: {} of {before}", least(w));
        }
        assert_eq!(least(&window), before);
        ui.window.destroy();
    }

    /// The color syntax in `css` that only GTK 4 has: the named colors and the color functions of GTK.
    fn old_colors(css: &str) -> Vec<String> {
        let mut code = String::new();
        for (i, part) in css.split("/*").enumerate() {
            code += if i == 0 {
                part
            } else {
                part.split_once("*/").expect("the end of a comment").1
            };
        }
        let functions = ["lighter(", "darker(", "shade(", "alpha(", "mix("];
        // `color-mix()` is standard CSS. An old function can also be inside another one.
        let old = |w: &str| {
            let inside = |c: char| c.is_alphanumeric() || c == '-' || c == '_';
            let starts = |i: usize| !w[..i].ends_with(inside);
            let mut all = functions.iter().flat_map(|f| w.match_indices(f));
            all.any(|(i, _)| starts(i))
        };
        let words = code.split(|c: char| c.is_whitespace() || ",:;".contains(c));
        words
            .filter(|w| w.contains('@') || old(w))
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn style_css_defines_each_name_that_it_uses() {
        let css = include_str!("ui/style.css");
        let used: Vec<_> = css
            .split("var(--vernicia-")
            .skip(1)
            .map(|rest| &rest[..rest.find([')', ',']).expect("the end of the name")])
            .collect();
        assert!(used.len() > 5, "the scan found only {used:?}");
        for name in used {
            assert!(
                css.contains(&format!("  --vernicia-{name}: ")),
                "style.css uses --vernicia-{name} and does not define it"
            );
        }
    }

    #[test]
    fn style_css_has_only_standard_colors() {
        let css = include_str!("ui/style.css");
        assert_eq!(old_colors(css), [""; 0]);
        let old = "/* @a */ @define-color b red; x { color:alpha(@b, 0.5); fill: shade(red, 1.3); y: rgb(from alpha(red,1) r g b); z: color-mix(in srgb, x, max(mix(a)) }";
        assert_eq!(
            old_colors(old),
            [
                "@define-color",
                "alpha(@b",
                "shade(red",
                "alpha(red",
                "max(mix(a))"
            ]
        );
        let new =
            "x { color: color-mix(in srgb, red, rgb(from var(--b) r g b / calc(alpha * 0.5))) }";
        assert_eq!(old_colors(new), [""; 0]);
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
