//! The GTK app. It loads the templates from the GResource, adds one page for each id of
//! `vernicia_viewmodel::PAGES`, connects the named actions and shows the state of the view models in the widgets.
//! The logic is in `vernicia_viewmodel`. This file only binds. A `RefCell` borrow of the state never stays open
//! during a GTK call, because a GTK call can emit a signal whose handler borrows the state again.

mod close;
mod grid;
mod import;
#[cfg(feature = "perf")]
mod perf;
mod thumb;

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
use vernicia_core::settings;
use vernicia_viewmodel::grid::{self as vgrid, GridItem, GridModel, selection_text};
use vernicia_viewmodel::import::{IMPORT_PATHS, Importer};
use vernicia_viewmodel::library::{self as lib, Library};
use vernicia_viewmodel::viewer;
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
    grid_view: gtk::GridView,
    selection_label: gtk::Label,
    viewer_scroll: gtk::ScrolledWindow,
    viewer_picture: gtk::Picture,
    viewer_panel: gtk::Label,
}

/// The state of the window: the view models, the settings and the grid model of the open library.
struct App {
    ui: Ui,
    main: RefCell<MainWindow>,
    library: RefCell<Library>,
    settings: RefCell<settings::Settings>,
    open: RefCell<Option<GridModel>>,
    /// The image number (`GridModel::viewer_image_generation`) of the texture of the viewer picture.
    shown: StdCell<u64>,
    /// A report of the view waits in the main loop ([`report_view_soon`]).
    reporting: StdCell<bool>,
    importer: RefCell<Importer>,
    import_ui: import::Widgets,
    /// The database and the pool helpers of the open library, for an import.
    import_to: RefCell<Option<import::Target>>,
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
    let b = gtk::Builder::from_resource(&format!("{RESOURCES}/window.ui"));
    let window: adw::ApplicationWindow = object(&b, "window");
    window.set_application(Some(gapp));
    let stack: adw::ViewStack = object(&b, "stack");
    let mut library_page = None;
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
        grid_view: object(&lb, "grid_view"),
        selection_label: object(&lb, "selection_label"),
        viewer_scroll: object(&lb, "viewer_scroll"),
        viewer_picture: object(&lb, "viewer_picture"),
        viewer_panel: object(&lb, "viewer_panel"),
    };

    let loaded = settings::path().map(|p| settings::load(&p));
    let mut main_state = MainWindow::default();
    for m in loaded.iter().flat_map(|l| &l.messages) {
        main_state.push_error(m.into());
    }
    // The helpers refuse to work below the minimum Landlock ABI. The owner sees why at the start.
    if let Some(e) = vm::old_kernel(vernicia_platform::sandbox::kernel_abi()) {
        main_state.push_error(e);
    }
    let settings = loaded.map(|l| l.settings).unwrap_or_default();
    let (library, first) = Library::start(settings.library_folder.clone());
    let default = lib::default_folder(std::env::var_os("HOME"));
    match &default {
        Some(d) => ui.use_default.set_label(&lib::use_default_label(d)),
        None => ui.use_default.set_visible(false),
    }
    let app = Rc::new(App {
        ui,
        main: RefCell::new(main_state),
        library: RefCell::new(library),
        settings: RefCell::new(settings),
        open: RefCell::new(None),
        shown: StdCell::new(0),
        reporting: StdCell::new(false),
        importer: RefCell::default(),
        import_ui: import::Widgets::new(&window),
        import_to: RefCell::new(None),
        left: Arc::default(),
    });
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
            let selected: Vec<u32> =
                a.ui.grid_view
                    .model()
                    .map(|s| {
                        let b = s.selection();
                        (0..b.size()).map(|i| b.nth(i as u32)).collect()
                    })
                    .unwrap_or_default();
            if let Some(m) = a.open.borrow().clone() {
                m.trash(&selected);
            }
        })
        .build();
    let a = app.clone();
    let undo = gio::ActionEntry::builder(vgrid::UNDO_TRASH)
        .activate(move |_: &adw::ApplicationWindow, _, _| {
            if let Some(m) = a.open.borrow().clone() {
                m.undo_trash();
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
                m.viewer_action(what, view_size(&a.ui));
            }
        });
        window.add_action(&action);
    }
    // Each time the menu shows: GTK sets the wrong relation again when a property of an item changes.
    if let Some(menu) = object::<gtk::MenuButton>(&b, "main_menu_button").popover() {
        menu.connect_map(|m| name_menu_items(m.upcast_ref()));
    }
    bind_lost(&app);
    bind_zoom(&app);
    bind_view(&app);
    import::bind(&app);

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
    if app.library.borrow_mut().choose(folder.clone()) {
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
        *app.settings.borrow_mut() = s.clone();
        let a = app.clone();
        glib::spawn_future_local(async move {
            let saved = gio::spawn_blocking(move || lib::save_settings(settings::path(), &s)).await;
            if let Some(e) = lib::save_message(saved) {
                a.main.borrow_mut().push_error(e);
                show(&a);
            }
        });
    }
    let mut library = o.library;
    if let Some(e) = library.recovery.take() {
        app.main.borrow_mut().push_error(e);
    }
    if let Some(old) = app.import_to.replace(Some(library.import_target())) {
        close::library(old);
    }
    let model = GridModel::new(o.entries, Rc::new(library));
    // The stop drops the source of the old model: the drop of `grid::Library` closes it.
    let old = app.open.replace(Some(model.clone()));
    if let Some(old) = old {
        old.stop();
    }
    bind_grid(app, &model);
    let a = app.clone();
    model.connect_viewer_label_notify(move |m| show_viewer(&a, m));
    let a = app.clone();
    model.connect_toast_notify(move |m| show_toast(&a, m));
    // The new model has a closed viewer: the viewer actions go off and the old picture goes.
    show_viewer(app, &model);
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
    fit_columns(app);
    // After the handler of the grid view, so its new cells exist.
    let app_weak = Rc::downgrade(app);
    model.connect_items_changed(move |_, _, _, _| {
        if let Some(app) = app_weak.upgrade() {
            fit_columns(&app);
        }
    });
    let weak = model.downgrade();
    app.ui.grid_view.connect_activate(move |_, pos| {
        if let Some(m) = weak.upgrade() {
            m.open_viewer(pos);
        }
    });
}

/// Gives the model what the grid view shows, and sets `max-columns` to the columns that fit: GtkGridView keeps 30
/// rows of `max-columns` live cells, not of the real columns.
fn report_view(app: &App) {
    let grid = &app.ui.grid_view;
    let (Some(model), Some(cell), Some(v)) = (current(app), grid.first_child(), grid.vadjustment())
    else {
        return;
    };
    let view = vgrid::View {
        width: grid.width(),
        cell: cell.measure(gtk::Orientation::Horizontal, -1).0,
        value: v.value(),
        page: v.page_size(),
        upper: v.upper(),
        scale: grid.scale_factor(),
    };
    model.set_view(&view);
    if let Some(n) = vgrid::columns(view.width, view.cell).map(|n| n as u32)
        && n != grid.max_columns()
    {
        // Not now: GTK can be in the layout of the grid view, and then it loses the request for a new layout.
        let grid = grid.clone();
        glib::idle_add_local_once(move || grid.set_max_columns(n));
    }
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
    let Some(cell) = grid.first_child() else {
        return;
    };
    let cell = cell.measure(gtk::Orientation::Horizontal, -1).0;
    let n = vgrid::columns(app.ui.window.width(), cell).map_or(COLUMNS_NO_WIDTH, |n| n as u32);
    grid.set_max_columns(n);
}

/// Reports the view of the grid after each scroll and each layout that changes its size. The width is the page size of
/// the horizontal adjustment. A new scale factor of the display also counts.
fn bind_view(app: &Rc<App>) {
    let grid = &app.ui.grid_view;
    for adj in [grid.hadjustment(), grid.vadjustment()]
        .into_iter()
        .flatten()
    {
        let a = app.clone();
        adj.connect_changed(move |_| report_view(&a));
        let a = app.clone();
        adj.connect_value_changed(move |_| report_view(&a));
    }
    let a = app.clone();
    grid.connect_scale_factor_notify(move |_| report_view(&a));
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

/// Copies the viewer state of `model` into the viewer widgets. The viewer actions are on only while the view model
/// says so.
fn show_viewer(app: &App, model: &GridModel) {
    if current(app).as_ref() != Some(model) {
        // The handler of an old model after a library change: the new model owns the widgets.
        return;
    }
    let (open, enabled, image, generation, panel, label, size) = (
        model.viewer_open(),
        model.viewer_actions_enabled(),
        model.viewer_image(),
        model.viewer_image_generation(),
        model.viewer_panel(),
        model.viewer_label(),
        model.viewer_zoom_size(view_size(&app.ui)),
    );
    for (_, name, _) in viewer::ACTIONS {
        if let Some(a) = app
            .ui
            .window
            .lookup_action(name)
            .and_downcast::<gio::SimpleAction>()
        {
            a.set_enabled(enabled);
        }
    }
    let picture = &app.ui.viewer_picture;
    // Only a new image gets a new texture: a zoom keeps the texture, so the GPU gets no second upload.
    if generation != app.shown.get() {
        let texture = image.map(|t| {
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
    match size {
        Some((w, h)) => picture.set_size_request(w.round() as i32, h.round() as i32),
        None => picture.set_size_request(-1, -1),
    }
    picture.update_property(&[gtk::accessible::Property::Label(&label)]);
    app.ui.viewer_panel.set_text(&panel);
    show(app);
    if open {
        picture.grab_focus();
    } else {
        app.ui.grid_view.grab_focus();
    }
}

/// Shows the toast of a trash or a restore (LIB-012), with the Undo button when the view model gives one. The toast
/// shows text, not markup: a file name can have `<` or `&`.
fn show_toast(app: &App, model: &GridModel) {
    if current(app).as_ref() != Some(model) {
        return;
    }
    let toast = adw::Toast::new(&glib::markup_escape_text(&model.toast()));
    toast.set_timeout(10);
    if model.toast_has_undo() {
        toast.set_button_label(Some(vgrid::UNDO));
        toast.set_action_name(Some(&format!("win.{}", vgrid::UNDO_TRASH)));
    }
    app.ui.toast_overlay.add_toast(toast);
    show(app);
}

/// The widgets of one cell of the library grid. Each live cell costs time in each layout, so a plain cell has only the
/// picture. A cell with a date or a mark puts the picture into an overlay. The first layout makes hundreds of cells in
/// one step (PERF-007), and a `GtkBuilder` for each cell takes most of that time. Thus the code makes the widgets of the
/// cell, and only the rare marks come from a template.
struct Cell {
    picture: Thumb,
    /// The accessible label of the picture.
    label: RefCell<String>,
    parts: OnceCell<Parts>,
    marks: OnceCell<Marks>,
}

/// The parts of a cell with a date or a mark.
struct Parts {
    root: gtk::Overlay,
    /// On the first cell of a day.
    caption: gtk::Label,
}

impl Parts {
    fn new() -> Self {
        Self {
            root: gtk::Overlay::new(),
            caption: gtk::Label::builder()
                .xalign(0.0)
                .valign(gtk::Align::Start)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .css_classes(["grid-date"])
                .build(),
        }
    }

    /// Puts `part` into the overlay or takes it out. Returns `true` when it is new in the overlay.
    fn overlay(&self, part: &impl IsA<gtk::Widget>, show: bool) -> bool {
        match (show, part.parent().is_some()) {
            (true, false) => self.root.add_overlay(part),
            (false, true) => self.root.remove_overlay(part),
            _ => return false,
        }
        show
    }
}

/// The widgets of `grid-marks.blp`: the marks of a stack (VIEW-003) and of the cover of a burst (LIB-046).
struct Marks {
    root: gtk::Box,
    stack: gtk::Image,
    burst: gtk::Image,
}

impl Marks {
    fn new() -> Self {
        let mb = gtk::Builder::from_resource(&format!("{RESOURCES}/grid-marks.ui"));
        Self {
            root: object(&mb, "marks"),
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
            parts: OnceCell::new(),
            marks: OnceCell::new(),
        }
    }

    /// Copies the values of `item` into the widgets of `li`.
    fn show(&self, li: &gtk::ListItem, item: &GridItem) {
        let caption = item.caption();
        let marked = item.stacked() || item.burst();
        if caption.is_empty() && !marked {
            if let Some(p) = self.parts.get() {
                p.root.set_child(gtk::Widget::NONE);
            }
            if self.picture.parent().is_none() {
                li.set_child(Some(&self.picture));
            }
        } else {
            let p = self.parts.get_or_init(Parts::new);
            if p.root.child().is_none() {
                li.set_child(gtk::Widget::NONE);
                p.root.set_child(Some(&self.picture));
                li.set_child(Some(&p.root));
            }
            p.caption.set_text(&caption);
            if p.overlay(&p.caption, !caption.is_empty()) {
                // A screen reader reads the date before the picture.
                p.caption.insert_before(&p.root, Some(&self.picture));
            }
            if marked || self.marks.get().is_some() {
                let marks = self.marks.get_or_init(Marks::new);
                marks.stack.set_visible(item.stacked());
                marks.burst.set_visible(item.burst());
                p.overlay(&marks.root, marked);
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
    let child = app.library.borrow().page().child(items, viewing);
    ui.library.set_visible_child_name(child);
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

    /// IT-PERF-007, with no time: the first layout of the grid makes only the cells of the columns that fit, and the
    /// first frame has the right number of columns. GtkGridView makes 32 rows of `max-columns` cells in one step. The
    /// cases are an open library, and a first import into an empty library, each in a small and in a wide window. Run it
    /// with tools/test-ui.sh. The controls: the grid shows more than one column, and the wide window shows more.
    ///
    /// Then a live cell shows and loses its marks (VIEW-003, LIB-046), and a cell that GTK uses again loses its date
    /// (VIEW-001).
    #[cfg(feature = "uitest")]
    #[test]
    fn the_first_layout_makes_only_the_cells_that_fit() {
        use vernicia_core::grid::{Entry, FileRef};
        struct NoFiles;
        impl vgrid::Source for NoFiles {
            fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
            fn thumb(&self, _: &FileRef, _: u32, _: vgrid::ThumbReply) -> Box<dyn FnOnce()> {
                Box::new(|| {})
            }
        }
        let entries = |n: i64| {
            let entry = |id| Entry {
                id,
                capture_ts: -id * 1800,
            };
            (0..n).map(entry).collect::<Vec<_>>()
        };
        let context = glib::MainContext::default();
        let wait = |what: &str, done: &dyn Fn() -> bool| {
            let end = std::time::Instant::now() + std::time::Duration::from_secs(20);
            while !done() {
                assert!(std::time::Instant::now() < end, "no {what}");
                context.iteration(false);
            }
        };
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
            // A live cell gets the marks of a stack and of a burst, and loses them. The first cell has a date, the
            // third has none.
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
                let third = first.next_sibling().and_then(|c| c.next_sibling());
                assert_eq!(shown::<gtk::Image>(&first), marks, "with a date");
                assert_eq!(shown::<gtk::Image>(&third.unwrap()), marks, "with no date");
            }
            // A scroll uses the cells again for other items, and each old date goes: 48 items have one day.
            let dates = || shown::<gtk::Label>(grid.upcast_ref());
            assert!(dates() > 1, "control: {} dates", dates());
            let adjustment = grid.vadjustment().unwrap();
            for step in 1..=10 {
                frame.set(false);
                adjustment.set_value(f64::from(step) * adjustment.page_size());
                wait("frame of the scroll", &|| frame.get());
            }
            let days = cells() / 48 + 2;
            assert!(dates() <= days, "{} dates for {days} days", dates());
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
