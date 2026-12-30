//! The page of the trash (LIB-051): its grid, its commands and their work. The list, the texts and the result are in
//! `vernicia_viewmodel::trash`, and the rules for the files are in `vernicia_core::trash`. The grid, the cells and the
//! viewer are the ones of the library page.
//!
//! The page has the trash only while it shows ([`Visit`]): the core keeps the trash folders open, and an open folder keeps a drive
//! from its unmount. The page reads the trash when it shows, when the window gets the focus, when a file comes or goes, and after
//! each command. One read runs at a time, and the next one waits as long as the last one took.
//!
//! *Empty Trash…* and *Delete…* take the page of the core that shows and their own list of entries. Both go through the confirmation
//! to the delete with no change, also when the trash changes in this time.
//!
//! The thumbnail of a photo of the library comes from the cache. The one of a file that the library does not know goes only into
//! the memory of the grid, and it goes away when the user leaves the page.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::db::{Db, Kind};
use vernicia_core::grid::FileRef;
use vernicia_core::import::{self, Media};
use vernicia_core::item::Pic;
use vernicia_core::log::{Level, log};
use vernicia_core::pool::Pool;
use vernicia_core::thumbs;
use vernicia_core::trash as store;
use vernicia_viewmodel::ErrorMessage;
use vernicia_viewmodel::grid::{Caption, GridModel, LocationReply, Source, ThumbReply};
use vernicia_viewmodel::trash::{self as vt, List, Outcome, Work, entry_of};
use vernicia_viewmodel::work as vw;

use crate::grid::{Library, desk, purge};
use crate::import::{HelperMedia, Target, reload};
#[cfg(feature = "uitest")]
use crate::vault::hold;
use crate::{App, Pane, RESOURCES, glide, object, set_actions, show, work};

/// The shortest time between two reads of the trash. A move of many files is then a small number of reads.
const REST: Duration = Duration::from_millis(300);
/// The time in which the events of the files that a command changed come.
const SETTLE: Duration = Duration::from_millis(50);
/// The items of one call of the core in a restore. A cancel works between two calls.
const RESTORES: usize = 100;

#[cfg(not(feature = "uitest"))]
fn hold(_: &str) {}

/// What the page knows about the trash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Known {
    #[default]
    Nothing,
    All,
    /// The last read had an error.
    Failed,
}

/// The time from the show of the page until the user leaves it.
#[derive(Default)]
struct Visit {
    /// The user left: the read ends.
    stop: Arc<AtomicBool>,
    known: Cell<Known>,
    /// The loop of [`refresh`] runs. `again`: it must read one more time.
    reads: Cell<bool>,
    again: Cell<bool>,
    /// The number of the last read that started. The result of an older one is out of date.
    turn: Cell<u64>,
    /// The end of the last read, and the time that the next one waits after it.
    rest: Cell<Option<(Instant, Duration)>>,
    /// The folders of the trashes, each with its monitors.
    monitors: RefCell<Vec<(PathBuf, Vec<gio::FileMonitor>)>>,
}

/// The page of one open library.
struct Open {
    library: Rc<Library>,
    list: Rc<RefCell<List>>,
    model: GridModel,
    visit: RefCell<Option<Rc<Visit>>>,
}

impl Open {
    /// The user left the page: it closes the trash folders and has no picture any more.
    fn leave(&self) {
        let Some(visit) = self.visit.take() else {
            return;
        };
        visit.stop.store(true, Ordering::Relaxed);
        self.model.clear();
        drop_off(self.list.take());
    }
}

/// The page in the window.
pub(crate) struct Page {
    pub(crate) pane: Pane,
    stack: gtk::Stack,
    viewer: adw::Bin,
    /// The buttons above the pictures.
    bar: gtk::Widget,
    /// The confirmation or the result that shows.
    dialog: glib::WeakRef<adw::AlertDialog>,
    actions: gio::SimpleActionGroup,
    open: RefCell<Option<Rc<Open>>>,
    /// A command runs, from its start through its dialogs to its result.
    busy: Cell<bool>,
}

impl Page {
    /// `tb` is the builder of `pages/trash.blp`.
    pub(crate) fn new(tb: &gtk::Builder) -> Self {
        Self {
            pane: Pane {
                scroll: object(tb, "grid_scroll"),
                area: object(tb, "grid_area"),
                view: object(tb, "grid_view"),
                label: object(tb, "selection_label"),
            },
            stack: object(tb, "stack"),
            viewer: object(tb, "viewer"),
            bar: object(tb, "bar"),
            dialog: glib::WeakRef::new(),
            actions: gio::SimpleActionGroup::new(),
            open: RefCell::default(),
            busy: Cell::default(),
        }
    }

    /// A command of the page runs: no import, lock, trash or other library can start.
    pub(crate) fn busy(&self) -> bool {
        self.busy.get()
    }

    /// For [`App::open_library`].
    pub(crate) fn library(&self) -> Option<Rc<Library>> {
        self.open.borrow().as_ref().map(|o| o.library.clone())
    }

    pub(crate) fn model(&self) -> Option<GridModel> {
        self.open.borrow().as_ref().map(|o| o.model.clone())
    }

    pub(crate) fn bar(&self) -> &gtk::Widget {
        &self.bar
    }

    /// The place of the viewer on this page.
    pub(crate) fn viewer(&self) -> &adw::Bin {
        &self.viewer
    }

    /// True while the page shows its entries or one of them.
    pub(crate) fn shows_entries(&self) -> bool {
        let child = self.stack.visible_child_name();
        child.is_some_and(|c| c == "grid" || c == "viewer")
    }
}

/// True while the window shows the page.
pub(crate) fn is_shown(app: &App) -> bool {
    let page = app.ui.stack.visible_child_name();
    page.is_some_and(|p| p == vt::PAGE)
}

/// Connects the page. `tb` is its builder.
pub(crate) fn bind(app: &Rc<App>, tb: &gtk::Builder) {
    let page: gtk::Widget = object(tb, "page");
    let p = &app.trash;
    // The grid is in the order of the deletes, so it has no dates.
    p.pane.area.ruler().set_visible(false);
    let command = |name, run: fn(&Rc<App>)| {
        let a = Rc::downgrade(app);
        gio::ActionEntry::<gio::SimpleActionGroup>::builder(name)
            .activate(move |_, _, _| {
                if let Some(app) = a.upgrade() {
                    run(&app);
                }
            })
            .build()
    };
    p.actions.add_action_entries([
        command(vt::RESTORE, |app| start(app, Work::Restore, false)),
        command(vt::IMPORT, |app| start(app, Work::Import, false)),
        command(vt::DELETE, |app| start(app, Work::Delete, false)),
        command(vt::EMPTY, |app| start(app, Work::Delete, true)),
    ]);
    // GTK 4.22 gives a new group only to the children of the widget and not to widgets below them. The bar has the
    // buttons, the area and the viewer have the menus, and the page has the key.
    let viewer = app.ui.viewer_overlay.upcast_ref();
    for w in [&page, &p.bar, p.pane.area.upcast_ref(), viewer] {
        w.insert_action_group(vt::GROUP, Some(&p.actions));
    }
    let key = gtk::Shortcut::new(
        gtk::ShortcutTrigger::parse_string("Delete"),
        Some(gtk::NamedAction::new(&format!(
            "{}.{}",
            vt::GROUP,
            vt::DELETE
        ))),
    );
    let keys = gtk::ShortcutController::new();
    // The key works from each place of the window, as in the library.
    keys.set_scope(gtk::ShortcutScope::Managed);
    keys.add_shortcut(key);
    page.add_controller(keys);
    glide::bind(&app.ui.window, &p.pane.scroll);
    // The user comes back, for example from the file manager.
    let a = Rc::downgrade(app);
    app.ui.window.connect_is_active_notify(move |w| {
        if let Some(app) = a.upgrade().filter(|_| w.is_active()) {
            refresh(&app);
        }
    });
}

/// A library opened: the page starts again.
pub(crate) fn opened(app: &Rc<App>, library: &Rc<Library>) {
    close(app);
    let list = Rc::new(RefCell::new(List::default()));
    let source = Files {
        library: library.clone(),
        list: list.clone(),
    };
    let model = GridModel::new(Vec::new(), Rc::new(source));
    model.set_in_trash();
    model.set_indicators(app.settings.borrow().indicators);
    crate::bind_pane(app, |a| &a.trash.pane, &model);
    let a = Rc::downgrade(app);
    model.connect_viewer_label_notify(move |m| {
        let Some(app) = a.upgrade() else { return };
        crate::show_viewer(&app, m);
        if !m.viewer_open() {
            catch_up(&app);
        }
    });
    app.trash.open.replace(Some(Rc::new(Open {
        library: library.clone(),
        list,
        model,
        visit: RefCell::default(),
    })));
    page_changed(app);
}

/// The library goes, or the window: each work of the page ends and drops its references of the library.
pub(crate) fn close(app: &App) {
    let p = &app.trash;
    if let Some(dialog) = p.dialog.upgrade() {
        dialog.force_close();
    }
    if let Some(o) = p.open.take() {
        o.leave();
        o.model.stop();
    }
}

/// The window shows another page.
pub(crate) fn page_changed(app: &Rc<App>) {
    let Some(o) = app.trash.open.borrow().clone() else {
        return;
    };
    if !is_shown(app) {
        o.leave();
    } else if o.visit.borrow().is_none() {
        o.visit.replace(Some(Rc::default()));
        refresh(app);
    }
}

/// The viewer closed or a command ended: a read that waited for this runs now.
fn catch_up(app: &Rc<App>) {
    let visit = visit(app).map(|(_, v)| v);
    if visit.is_some_and(|v| v.again.get()) {
        refresh(app);
    }
}

fn visit(app: &App) -> Option<(Rc<Open>, Rc<Visit>)> {
    let o = app.trash.open.borrow().clone()?;
    let v = o.visit.borrow().clone()?;
    Some((o, v))
}

/// Reads the trash again when the page shows. While a command runs or the viewer is open, the read waits for its end: a command reads
/// the trash itself, and a new order closes the viewer.
pub(crate) fn refresh(app: &Rc<App>) {
    let Some((o, v)) = visit(app) else { return };
    v.again.set(true);
    let waits = |app: &App, o: &Open| app.trash.busy() || o.model.viewer_open();
    if waits(app, &o) || v.reads.replace(true) {
        return;
    }
    let app = app.clone();
    glib::spawn_future_local(async move {
        while v.again.get() {
            let rest = v
                .rest
                .get()
                .map(|(end, rest)| rest.saturating_sub(end.elapsed()));
            if let Some(rest) = rest.filter(|r| !r.is_zero()) {
                glib::timeout_future(rest).await;
            }
            if v.stop.load(Ordering::Relaxed) || waits(&app, &o) {
                break;
            }
            v.again.set(false);
            read(&app, &o, &v, false).await;
        }
        v.reads.set(false);
    });
}

/// Reads the trash one time and shows it. `command`: a command ended, so the viewer closes too.
async fn read(app: &Rc<App>, o: &Rc<Open>, v: &Visit, command: bool) {
    let turn = v.turn.get() + 1;
    v.turn.set(turn);
    let start = Instant::now();
    let (files, namespace) = (o.library.files(), o.library.namespace());
    let (numbers, stop) = (o.list.borrow().numbers(), Arc::clone(&v.stop));
    let (id, _) = work::start(app, vw::READ_TRASH, vw::Kind::Background);
    let r = worker(move || {
        hold("trash-read");
        let mut seen = store::Refreshed::default();
        let page = store::open(&files.db, &desk(), &stop, &mut seen);
        hold("trash-read-end");
        purge(&files.thumbs, &namespace, &seen.gone);
        let list = page.map(|p| p.map(|p| List::next(&numbers, p)));
        Ok((list.map_err(|e| e.to_string()), seen))
    })
    .await;
    work::finish(app, id);
    v.rest
        .set(Some((Instant::now(), start.elapsed().max(REST))));
    let (r, seen) = r.unwrap_or_else(|why| (Err(why), Default::default()));
    // The file manager deleted or restored photos of the library. The library shows this also when the user left the page.
    let back = &seen.moved.done;
    let open = app.trash.open.borrow().clone();
    if (seen.claimed || !back.is_empty()) && open.is_some_and(|now| Rc::ptr_eq(&now, o)) {
        forget(app, back);
        reload(app, &o.library.import_target());
    }
    if v.stop.load(Ordering::Relaxed) || v.turn.get() != turn {
        return;
    }
    let list = match r {
        Ok(Some(list)) => list,
        Ok(None) => return,
        Err(why) => {
            // Each look can have the same error. One message is enough.
            if v.known.replace(Known::Failed) != Known::Failed {
                tell(app, vt::failed("read", &why));
            }
            return;
        }
    };
    if let Some(page) = list.page() {
        if v.known.get() == Known::Nothing {
            for (at, why) in page.refused() {
                let text = format!("no look into the trash {}: {why}", at.display());
                log(Level::Info, "trash", &text);
            }
            if let Some(e) = vt::incomplete(&page) {
                app.main.borrow_mut().push_error(e);
            }
        }
        watch(
            app,
            v,
            page.parts.iter().map(|(at, _)| at.clone()).collect(),
        );
    }
    // The user opened an entry in this time, or started a command.
    if !command && (o.model.viewer_open() || app.trash.busy()) {
        v.again.set(true);
        return;
    }
    v.known.set(Known::All);
    let order = list.order();
    drop_off(o.list.replace(list));
    o.model.reload(order);
    show(app);
}

/// Watches the folders of the trashes `at`. An event only asks for a read, so many events are one read.
fn watch(app: &Rc<App>, v: &Visit, at: Vec<PathBuf>) {
    let mut monitors = v.monitors.borrow_mut();
    monitors.retain(|(old, _)| at.contains(old));
    for trash in at {
        if monitors.iter().any(|(old, _)| *old == trash) {
            continue;
        }
        let monitor = |folder: &&str| {
            let file = gio::File::for_path(trash.join(folder));
            let none = gio::Cancellable::NONE;
            let m = file.monitor_directory(gio::FileMonitorFlags::NONE, none);
            let m = m.ok()?;
            let a = Rc::downgrade(app);
            m.connect_changed(move |_, _, _, _| {
                if let Some(app) = a.upgrade() {
                    refresh(&app);
                }
            });
            Some(m)
        };
        let new = ["files", "info"].iter().filter_map(monitor).collect();
        monitors.push((trash, new));
    }
}

/// Takes the items `ids` out of the last *Undo*: they are not in the trash any more.
fn forget(app: &App, ids: &[i64]) {
    let library = app.open.borrow().clone();
    if let Some(m) = library {
        m.forget_undo(ids);
        if !m.can_undo() {
            app.toasts.take().iter().for_each(adw::Toast::dismiss);
        }
    }
}

/// Drops `old` on a worker thread: it can have very many entries, and the close of a folder on a bad drive can wait.
fn drop_off(old: List) {
    drop(gio::spawn_blocking(move || drop(old)));
}

/// Runs `f` on a worker thread.
async fn worker<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let r = gio::spawn_blocking(f).await;
    r.unwrap_or_else(|_| Err("the worker thread stopped".into()))
}

/// Shows the state of the page.
pub(crate) fn show_page(app: &App) {
    let p = &app.trash;
    let open = p.open.borrow().clone();
    let child = open.map_or("empty", |o| {
        let empty = o.list.borrow().is_empty();
        let known = o.visit.borrow().as_ref().map(|v| v.known.get());
        match known.unwrap_or_default() {
            _ if o.model.viewer_open() => "viewer",
            _ if !empty => "grid",
            Known::Nothing => "loading",
            Known::All => "empty",
            Known::Failed => "failed",
        }
    });
    let window = &app.ui.window;
    let emptied = child == "empty"
        && p.stack.visible_child_name().is_some_and(|c| c != child)
        && is_shown(app)
        && window.visible_dialog().is_none();
    if emptied {
        // GTK gives the focus of the entry that goes to a button of the toast.
        crate::drop_focus(app, &p.stack);
    }
    p.stack.set_visible_child_name(child);
}

/// Sets which commands of the page work. `free`: no dialog is over the window, and it shows no locked pictures.
pub(crate) fn update_actions(app: &App, free: bool) {
    let p = &app.trash;
    let moves = app
        .open
        .borrow()
        .as_ref()
        .is_some_and(GridModel::trash_runs);
    // The next picture of a slideshow can come right before the key.
    let on = free
        && is_shown(app)
        && p.shows_entries()
        && !p.busy()
        && !app.vault.busy()
        && !moves
        && !app.full.moves();
    let open = p.open.borrow().clone().filter(|_| on);
    let ids = open.as_ref().map(|o| chosen(app, o)).unwrap_or_default();
    let picks = |work| {
        let o = open.as_ref();
        o.is_some_and(|o| !o.list.borrow().picks(work, &ids).is_empty())
    };
    for (name, on) in [
        (vt::RESTORE, picks(Work::Restore)),
        (vt::IMPORT, picks(Work::Import)),
        (vt::DELETE, picks(Work::Delete)),
        (vt::EMPTY, on),
    ] {
        let action = p.actions.lookup_action(name);
        if let Some(a) = action.and_downcast::<gio::SimpleAction>() {
            a.set_enabled(on);
        }
    }
}

/// The ids of the selected entries, or of the one in the viewer.
fn chosen(app: &App, o: &Open) -> Vec<i64> {
    o.model.ids(&crate::selected_in(&app.trash.pane))
}

/// Runs `work` on the selected entries, or on `all`. A delete asks first. An import refuses the command, and the user sees why.
fn start(app: &Rc<App>, work: Work, all: bool) {
    let Some((o, v)) = visit(app) else { return };
    let Some(page) = o.list.borrow().page() else {
        return;
    };
    let picks = match all {
        true => (0..page.entries.len()).collect(),
        false => o.list.borrow().picks(work, &chosen(app, &o)),
    };
    if picks.is_empty() {
        return;
    }
    if app.importer.borrow().busy() {
        return tell(app, vt::import_runs());
    }
    app.trash.busy.set(true);
    set_actions(app);
    let app = app.clone();
    glib::spawn_future_local(async move {
        let agreed = match work {
            Work::Delete => {
                let (heading, body) = vt::confirm_text(all, &page, &picks);
                ask(&app, "confirm", &heading, &body, &[]).await == "delete"
            }
            _ => true,
        };
        if agreed && !app.has_left() {
            change(&app, &o, &v, work, page, picks).await;
        }
        app.trash.busy.set(false);
        if !app.has_left() {
            show(&app);
            catch_up(&app);
        }
    });
}

/// Runs `f` for `all` entries on a worker thread as the current work `name`. `f` gets the cancel flag of the work and its count.
async fn run<T: Send + 'static>(
    app: &Rc<App>,
    all: usize,
    name: &str,
    f: impl FnOnce(&AtomicBool, &AtomicUsize) -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (id, cancel) = work::start(app, name, vw::Kind::Cancellable);
    show(app);
    let count = Arc::new(AtomicUsize::new(0));
    let ended = Rc::new(Cell::new(false));
    let (a, n, e) = (app.clone(), count.clone(), ended.clone());
    glib::timeout_add_local(Duration::from_millis(100), move || {
        if e.get() {
            return glib::ControlFlow::Break;
        }
        let steps = (n.load(Ordering::Relaxed) as u64, Some(all as u64));
        a.work.works.borrow_mut().set(id, steps);
        glib::ControlFlow::Continue
    });
    let r = worker(move || f(&cancel, &count)).await;
    ended.set(true);
    work::finish(app, id);
    r
}

/// Shows a message at the top of the window.
fn tell(app: &App, message: ErrorMessage) {
    if !app.has_left() {
        app.main.borrow_mut().push_error(message);
        show(app);
    }
}

/// Does `work` with the entries `picks` of `page`, reads the trash again and shows the result.
async fn change(
    app: &Rc<App>,
    o: &Rc<Open>,
    v: &Visit,
    work: Work,
    page: Arc<store::Page>,
    picks: Vec<usize>,
) {
    let all = picks.len();
    let (files, namespace) = (o.library.files(), o.library.namespace());
    let (target, p, chosen) = (o.library.import_target(), page.clone(), picks.clone());
    let r = run(app, all, work.name(), move |cancel, count| {
        hold("trash-start");
        match work {
            Work::Restore => Ok(restore(&target.db, &p, &chosen, cancel, count)),
            Work::Import => import_all(&target, &p, &chosen, cancel, count),
            Work::Delete => {
                let progress = |n| {
                    count.store(n, Ordering::Relaxed);
                    hold("trash-step");
                };
                let r = store::delete(&files.db, &p, &chosen, cancel, progress);
                let r = r.map_err(|e| e.to_string())?;
                purge(&files.thumbs, &namespace, &r.gone);
                Ok(Outcome {
                    done: r.done,
                    failed: r.failed,
                })
            }
        }
    })
    .await;
    if app.has_left() {
        return;
    }
    if work != Work::Delete {
        reload(app, &o.library.import_target());
    }
    // The events of the command itself ask for a read. The read below starts after them, so no other one is necessary.
    glib::timeout_future(SETTLE).await;
    v.again.set(false);
    // Also after an error or a refusal: the next command needs the files as they are now.
    read(app, o, v, true).await;
    let out = match r {
        Ok(out) => out,
        Err(why) => {
            let what = match work {
                Work::Restore => "restore",
                Work::Import => "import",
                Work::Delete => "delete",
            };
            return tell(app, vt::failed(what, &why));
        }
    };
    let went = out.done.iter().filter_map(|&i| page.entries.get(i)?.item);
    forget(app, &went.collect::<Vec<_>>());
    let report = vt::report(work, &page, &picks, &out);
    // The dialog can stay open for a long time, and the page of the core has the trash folders open.
    drop(page);
    show(app);
    let Some(heading) = report.heading() else {
        let toast = adw::Toast::new(&glib::markup_escape_text(&report.text));
        app.ui.toast_overlay.add_toast(toast);
        return;
    };
    let lines: Vec<&str> = report.stay.iter().map(String::as_str).collect();
    ask(app, "result", &heading, &report.text, &lines).await;
}

/// Brings the photos `picks` back into the library.
fn restore(
    db: &Db,
    page: &store::Page,
    picks: &[usize],
    cancel: &AtomicBool,
    count: &AtomicUsize,
) -> Outcome {
    let mut out = Outcome::default();
    for part in picks.chunks(RESTORES) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let item = |&i: &usize| Some((page.entries.get(i)?.item?, i));
        let index: std::collections::HashMap<i64, usize> = part.iter().filter_map(item).collect();
        let ids: Vec<i64> = part.iter().filter_map(item).map(|(id, _)| id).collect();
        // An error stops only this part: the result must have the photos before it.
        let moved =
            store::restore(db, &desk(), &ids).unwrap_or_else(|e| vernicia_core::item::Moved {
                done: Vec::new(),
                failed: ids.iter().map(|id| (*id, e.to_string())).collect(),
                ..Default::default()
            });
        let place = |id: &i64| index.get(id).copied();
        out.done.extend(moved.done.iter().filter_map(place));
        let failed = moved.failed.into_iter();
        out.failed
            .extend(failed.filter_map(|(id, why)| Some((place(&id)?, why))));
        count.fetch_add(part.len(), Ordering::Relaxed);
    }
    out
}

/// Copies the files `picks` into the library, one after the other. Each one leaves the trash after the check of its copy.
fn import_all(
    target: &Target,
    page: &store::Page,
    picks: &[usize],
    cancel: &AtomicBool,
    count: &AtomicUsize,
) -> Result<Outcome, String> {
    let pool = Arc::new(Pool::from_system().map_err(|e| e.to_string())?);
    let media: Arc<dyn Media> = Arc::new(HelperMedia::new(&target.pool));
    let mut out = Outcome::default();
    for &i in picks {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let one = || {
            let (db, pool, media) = (target.db.clone(), pool.clone(), media.clone());
            let job = import::start(db, pool, media, page.import(i)?, None);
            let job = job.map_err(|e| e.to_string())?;
            while !job.is_finished() {
                if cancel.load(Ordering::Relaxed) {
                    job.cancel();
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            store::imported(&target.db, page, i, &job.wait())
        };
        match one() {
            Ok(()) => out.done.push(i),
            // The file stays as it is, and the result counts it as cancelled.
            Err(_) if cancel.load(Ordering::Relaxed) => break,
            Err(why) => out.failed.push((i, why)),
        }
        count.fetch_add(1, Ordering::Relaxed);
    }
    Ok(out)
}

/// Shows the dialog `name` of the template, and gives the answer. Each one is new: libadwaita gives a dialog the focus
/// only the first time that it shows, and a forced close of a dialog that does not show keeps its next opening away.
async fn ask(app: &App, name: &str, heading: &str, body: &str, lines: &[&str]) -> glib::GString {
    let b = gtk::Builder::from_resource(&format!("{RESOURCES}/trash-dialogs.ui"));
    let dialog: adw::AlertDialog = object(&b, name);
    dialog.set_heading(Some(heading));
    dialog.set_body(body);
    object::<gtk::StringList>(&b, "lines").splice(0, 0, lines);
    if lines.len() > 1 {
        // The natural height of the list has room for one line only.
        object::<gtk::ScrolledWindow>(&b, "scroll").set_min_content_height(240);
    }
    app.trash.dialog.set(Some(&dialog));
    dialog.choose_future(Some(&app.ui.window)).await
}

/// The [`Source`] of the page: its [`List`], with the pictures from the open files of the core.
struct Files {
    library: Rc<Library>,
    list: Rc<RefCell<List>>,
}

impl Files {
    /// The page of the core with the index of the entry `id`.
    fn entry(&self, id: i64) -> Option<(Arc<store::Page>, usize)> {
        let list = self.list.borrow();
        Some((list.page()?, list.index(id)?))
    }
}

const GONE: &str = "it is not in the trash now";

impl Source for Files {
    fn rows(&self, model: &GridModel, page: usize, ids: Vec<i64>) {
        let rows = self.list.borrow().rows(&ids);
        model.page_loaded(page, Some(rows));
    }

    fn thumb(&self, file: &FileRef, cover: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let Some((page, i)) = self.entry(entry_of(file)) else {
            reply.send(Err(GONE.into()));
            return Box::new(|| {});
        };
        let known = page.entries[i].sha256;
        let open: thumbs::OpenFile = Box::new(move || page.open(i));
        match known {
            Some(sha) => {
                let source = thumbs::Source::Open(open);
                self.library.thumb_from(&sha, source, cover, reply)
            }
            None => self.library.thumb_uncached(open, cover, reply),
        }
    }

    fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let Some((page, i)) = self.entry(entry_of(file)) else {
            reply.send(Err(GONE.into()));
            return Box::new(|| {});
        };
        self.library
            .full_from(Box::new(move || page.open(i)), reply)
    }

    fn location(&self, pic: Pic, reply: LocationReply) {
        let entry = self.entry(pic.item);
        glib::spawn_future_local(async move {
            let path = worker(move || {
                let (page, i) = entry.ok_or(GONE)?;
                let path = page.location(i);
                hold("location");
                path.map_err(|e| {
                    let text = format!("a file of the trash has no location: {:?}", e.kind);
                    log(Level::Warn, "trash", &text);
                    match e.kind {
                        Kind::Io => GONE.into(),
                        _ => "it changed after the page showed it".into(),
                    }
                })
            });
            reply(path.await);
        });
    }

    fn caption(&self, id: i64) -> Option<Caption> {
        self.list.borrow().caption(id)
    }

    fn details(&self, model: &GridModel, request: u64, pic: Pic) {
        let id = pic.item;
        let item = self.list.borrow().item(id);
        let (db, list, weak) = (
            self.library.files().db,
            self.list.clone(),
            model.downgrade(),
        );
        glib::spawn_future_local(async move {
            let read = move || match item {
                Some(id) => (db.reader())
                    .and_then(|r| vernicia_core::item::details(&r, id))
                    .map_err(|e| e.to_string()),
                None => Ok(None),
            };
            // An error leaves the details of the entry itself.
            let item = worker(read).await.ok().flatten();
            let details = list.borrow().details(id, item);
            if let Some(m) = weak.upgrade() {
                m.details_done(request, details);
            }
        });
    }
}

/// Ctrl+Z (LIB-012): *Undo* of the last move to the trash, on each page. A text field keeps the key for its own text.
pub(crate) fn bind_undo(app: &Rc<App>) {
    let a = Rc::downgrade(app);
    let undo = gtk::CallbackAction::new(move |_, _| {
        let Some(app) = a.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let focus = gtk::prelude::RootExt::focus(&app.ui.window);
        let text = focus.is_some_and(|f| f.is::<gtk::Editable>() || f.is::<gtk::TextView>());
        if text {
            return glib::Propagation::Proceed;
        }
        let name = format!("win.{}", vernicia_viewmodel::grid::UNDO_TRASH);
        match WidgetExt::activate_action(&app.ui.window, &name, None) {
            Ok(()) => glib::Propagation::Stop,
            Err(_) => glib::Propagation::Proceed,
        }
    });
    let key = gtk::ShortcutTrigger::parse_string(vt::UNDO_KEY);
    let keys = gtk::ShortcutController::new();
    keys.add_shortcut(gtk::Shortcut::new(key, Some(undo)));
    app.ui.window.add_controller(keys);
}
