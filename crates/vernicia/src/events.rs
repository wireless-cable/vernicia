//! The Events page (EVT-030): the object *Imports*, one object for each of the last imports, and the pictures of one import.
//! The texts and the places are in `vernicia_viewmodel::events`, and [`crate::object`] draws an object. The grid, the cells and
//! the viewer are the ones of the library page.
//!
//! The model of the library stays the only one that moves pictures to the trash and has the Undo. The grid of an import only
//! shows its pictures, and each new order of the library gives a new read of the page. One read runs at a time. A read that
//! started before the last order can have a locked picture, so the page drops it and reads again.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::db::Error;
use vernicia_core::grid::{self as store, Entry, Import, Row};
use vernicia_core::log::{Level as Log, log};
use vernicia_viewmodel::events::{self as ve, Level};
use vernicia_viewmodel::grid::{GridModel, Source, Thumb, ThumbReply};

use crate::grid::Library;
use crate::object::{Content, Object, Picture};
use crate::{App, Pane, glide, object, show, thumb};

/// A picture of an object: the hash of its file, and its thumbnail when it came.
struct Known {
    sha256: Option<[u8; 32]>,
    picture: Picture,
    /// The receiver of the thumbnail and the stop of its request.
    load: Option<(glib::BoxedAnyObject, Box<dyn FnOnce()>)>,
}

type Take = Box<dyn Fn(Result<Thumb, String>)>;

/// The page of one open library.
struct Open {
    library: Rc<Library>,
    /// The pictures of the open import, and empty at the other levels.
    model: GridModel,
    imports: RefCell<Vec<Import>>,
    pictures: RefCell<HashMap<i64, Known>>,
    /// The first read ended.
    known: Cell<bool>,
    /// The loop of [`refresh`] runs. `again`: it must read one more time.
    reads: Cell<bool>,
    again: Cell<bool>,
}

/// The page in the window.
pub(crate) struct Page {
    pub(crate) pane: Pane,
    stack: gtk::Stack,
    viewer: adw::Bin,
    bar: gtk::Widget,
    back: adw::ButtonContent,
    title: gtk::Label,
    count: gtk::Label,
    /// The objects of the first level and of the imports.
    boxes: [gtk::FlowBox; 2],
    level: Cell<Level>,
    open: RefCell<Option<Rc<Open>>>,
}

impl Page {
    /// `eb` is the builder of `pages/events.blp`. The grid of an import has the selection line of the library.
    pub(crate) fn new(eb: &gtk::Builder, label: gtk::Label) -> Self {
        Self {
            pane: Pane {
                scroll: object(eb, "grid_scroll"),
                area: object(eb, "grid_area"),
                view: object(eb, "grid_view"),
                label,
            },
            stack: object(eb, "stack"),
            viewer: object(eb, "viewer"),
            bar: object(eb, "bar"),
            back: object(eb, "back_content"),
            title: object(eb, "title"),
            count: object(eb, "count"),
            boxes: [object(eb, "events"), object(eb, "imports")],
            level: Cell::default(),
            open: RefCell::default(),
        }
    }

    pub(crate) fn model(&self) -> Option<GridModel> {
        self.open.borrow().as_ref().map(|o| o.model.clone())
    }

    /// The place of the viewer on this page.
    pub(crate) fn viewer(&self) -> &adw::Bin {
        &self.viewer
    }

    /// False while the grid can have a picture that went to the trash.
    pub(crate) fn is_fresh(&self) -> bool {
        self.open.borrow().as_ref().is_none_or(|o| !o.reads.get())
    }
}

/// True while the window shows the page.
fn is_shown(app: &App) -> bool {
    let page = app.ui.stack.visible_child_name();
    page.is_some_and(|p| p == ve::PAGE)
}

/// True while the page shows the pictures of an import or one of them.
pub(crate) fn has_grid(app: &App) -> bool {
    matches!(app.events.level.get(), Level::Import(_))
        && is_shown(app)
        && app.events.open.borrow().is_some()
}

/// Connects the page. `eb` is its builder.
pub(crate) fn bind(app: &Rc<App>, eb: &gtk::Builder) {
    let (page, p): (gtk::Widget, _) = (object(eb, "page"), &app.events);
    let actions = gio::SimpleActionGroup::new();
    let a = Rc::downgrade(app);
    let back = gio::ActionEntry::<gio::SimpleActionGroup>::builder(ve::BACK)
        .activate(move |_, _, _| {
            if let Some(app) = a.upgrade() {
                go(&app, app.events.level.get().up());
            }
        })
        .build();
    actions.add_action_entries([back]);
    // GTK 4.22 gives a new group only to the children of the widget and not to widgets below them.
    for w in [&page, &p.bar] {
        w.insert_action_group(ve::GROUP, Some(&actions));
    }
    // The viewer has the key Escape while it is open.
    let back = gtk::NamedAction::new(&format!("{}.{}", ve::GROUP, ve::BACK));
    // Escape first clears a selection (VIEW-015), with the focus at each place of the page.
    let (b, area) = (back.clone(), p.pane.area.downgrade());
    let escape = gtk::CallbackAction::new(move |page, _| {
        let shown = area.upgrade().filter(|a| a.is_mapped());
        if !shown.is_some_and(|a| a.clear_selection()) {
            b.activate(gtk::ShortcutActionFlags::empty(), page, None);
        }
        glib::Propagation::Stop
    });
    let keys = gtk::ShortcutController::new();
    for (key, action) in [
        ("Escape", escape.upcast::<gtk::ShortcutAction>()),
        ("<Alt>Left", back.upcast()),
    ] {
        let trigger = gtk::ShortcutTrigger::parse_string(key);
        keys.add_shortcut(gtk::Shortcut::new(trigger, Some(action)));
    }
    page.add_controller(keys);
    let a = Rc::downgrade(app);
    p.boxes[0].connect_child_activated(move |_, _| {
        if let Some(app) = a.upgrade() {
            go(&app, Level::Imports);
        }
    });
    let a = Rc::downgrade(app);
    p.boxes[1].connect_child_activated(move |_, child| {
        let Some(app) = a.upgrade() else { return };
        let open = app.events.open.borrow().clone();
        let id = open.and_then(|o| Some(o.imports.borrow().get(child.index() as usize)?.id));
        if let Some(id) = id {
            go(&app, Level::Import(id));
        }
    });
    let window = &app.ui.window;
    let scrolls = p
        .boxes
        .iter()
        .filter_map(|b| b.ancestor(gtk::ScrolledWindow::static_type()));
    for s in scrolls
        .filter_map(|s| s.downcast().ok())
        .chain([p.pane.scroll.clone()])
    {
        glide::bind(window, &s);
    }
    let a = Rc::downgrade(app);
    p.boxes[1].connect_scale_factor_notify(move |_| {
        if let Some(o) = a.upgrade().and_then(|a| a.events.open.borrow().clone()) {
            // The next read loads each picture for the new scale.
            o.pictures.take();
            a.upgrade().iter().for_each(refresh);
        }
    });
}

/// A library opened: the page starts again.
pub(crate) fn opened(app: &Rc<App>, library: &Rc<Library>) {
    close(app);
    let model = GridModel::new(Vec::new(), library.clone());
    model.set_indicators(app.settings.borrow().indicators);
    crate::bind_pane(app, |a| &a.events.pane, &model);
    let a = Rc::downgrade(app);
    model.connect_viewer_label_notify(move |m| {
        if let Some(app) = a.upgrade() {
            crate::show_viewer(&app, m);
        }
    });
    app.events.open.replace(Some(Rc::new(Open {
        library: library.clone(),
        model,
        imports: RefCell::default(),
        pictures: RefCell::default(),
        known: Cell::default(),
        reads: Cell::default(),
        again: Cell::default(),
    })));
    page_changed(app);
}

/// The window has the new model `library` of the same library: the page follows it.
pub(crate) fn follow(app: &Rc<App>, library: &GridModel) {
    if let Some(m) = app.events.model() {
        library.set_peer(&m);
    }
    let a = Rc::downgrade(app);
    library.on_order(move || {
        if let Some(app) = a.upgrade() {
            refresh(&app);
        }
    });
    refresh(app);
}

/// The library goes, or the window: each work of the page ends and drops its references of the library.
pub(crate) fn close(app: &App) {
    let p = &app.events;
    p.level.set(Level::default());
    if let Some(o) = p.open.take() {
        o.model.clear();
        o.model.stop();
        stop(o.pictures.take());
        for b in &p.boxes {
            b.remove_all();
        }
    }
}

fn stop(pictures: HashMap<i64, Known>) {
    pictures
        .into_values()
        .filter_map(|k| k.load)
        .for_each(|(_, stop)| stop());
}

/// The window shows another page.
pub(crate) fn page_changed(app: &Rc<App>) {
    let open = app.events.open.borrow().clone();
    if is_shown(app) && open.is_some_and(|o| !o.known.get()) {
        read_again(app);
    }
}

/// Shows the level `to` with the focus on what the user had there.
fn go(app: &Rc<App>, to: Level) {
    let (p, from) = (&app.events, app.events.level.get());
    let Some(o) = p.open.borrow().clone().filter(|_| to != from) else {
        return;
    };
    // The viewer of the import closes with it.
    o.model.clear();
    p.level.set(to);
    crate::place_viewer(app);
    if let Level::Import(_) = to {
        read_again(app);
    }
    let index = match from {
        Level::Import(id) => o.imports.borrow().iter().position(|i| i.id == id),
        _ => None,
    };
    show_level(app, index.unwrap_or(0));
}

/// Shows a new level, with the focus on the grid or on the object `index`.
fn show_level(app: &Rc<App>, index: usize) {
    show(app);
    let p = &app.events;
    match p.level.get() {
        Level::Import(_) => {
            p.pane.view.grab_focus();
        }
        level => {
            let b = &p.boxes[usize::from(level == Level::Imports)];
            if let Some(child) = b.child_at_index(index as i32) {
                child.grab_focus();
            }
        }
    }
    crate::report_view_soon(app);
}

/// The library has another order. A page that was never on the screen reads nothing, and one with a failed read reads
/// again.
fn refresh(app: &Rc<App>) {
    let open = app.events.open.borrow().clone();
    if open.is_some_and(|o| o.known.get() || o.reads.get() || is_shown(app)) {
        read_again(app);
    }
}

/// What one read gives.
struct Read {
    imports: Vec<Import>,
    /// The first pictures of the imports.
    rows: Vec<Row>,
    entries: Vec<Entry>,
}

fn read_again(app: &Rc<App>) {
    let Some(o) = app.events.open.borrow().clone() else {
        return;
    };
    o.again.set(true);
    if o.reads.replace(true) {
        return;
    }
    let app = app.clone();
    glib::spawn_future_local(async move {
        let is_open = |app: &App| {
            app.events
                .open
                .borrow()
                .as_ref()
                .is_some_and(|now| Rc::ptr_eq(now, &o))
        };
        while o.again.replace(false) && is_open(&app) {
            let (files, level) = (o.library.files(), app.events.level.get());
            let read = move || -> Result<Option<Read>, Error> {
                let r = files.db.reader()?;
                let imports = store::imports(&r)?;
                let mut ids: Vec<i64> = imports
                    .iter()
                    .flat_map(|i| i.first.iter().copied())
                    .collect();
                ids.sort_unstable();
                ids.dedup();
                let read = Read {
                    rows: store::rows(&r, &ids)?,
                    imports,
                    entries: match level {
                        Level::Import(id) => store::import_entries(&r, id)?,
                        _ => Vec::new(),
                    },
                };
                // A lock can end here. Its pictures are still in what this read has.
                #[cfg(feature = "uitest")]
                {
                    crate::vault::hold("events-read");
                    if crate::vault::fails("events") {
                        return Ok(None);
                    }
                }
                Ok(Some(read))
            };
            let r = gio::spawn_blocking(read).await;
            if o.again.get() || !is_open(&app) {
                continue;
            }
            let why = match r {
                Ok(Ok(Some(r))) => {
                    take(&app, &o, r);
                    o.known.set(true);
                    continue;
                }
                Ok(Ok(None)) => "a test".to_owned(),
                Ok(Err(e)) => format!("{:?}", e.kind),
                Err(_) => "the read stopped".to_owned(),
            };
            log(Log::Warn, "events", &format!("the page is empty: {why}"));
            forget(&app, &o);
        }
        o.reads.set(false);
        show(&app);
    });
}

/// A read failed: the page can have a locked picture, so it drops all that it has. The next visit reads again.
fn forget(app: &Rc<App>, o: &Open) {
    o.known.set(false);
    o.model.clear();
    o.imports.take();
    stop(o.pictures.take());
    app.events.level.set(Level::Events);
    crate::place_viewer(app);
    fill(app, o);
}

/// Shows the result of a read.
fn take(app: &Rc<App>, o: &Rc<Open>, r: Read) {
    let p = &app.events;
    let old = o.pictures.take();
    let (mut kept, mut new) = (HashMap::new(), Vec::new());
    let mut old = old;
    for row in r.rows {
        let sha256 = row.file.as_ref().map(|f| f.sha256);
        match old.remove(&row.id).filter(|k| k.sha256 == sha256) {
            Some(k) => {
                kept.insert(row.id, k);
            }
            None => new.push((row, sha256)),
        }
    }
    // The pictures that no object shows go, also a locked one.
    stop(old);
    o.pictures.replace(kept);
    // The object that takes the place of a group that goes.
    let left = r.imports.len().saturating_sub(1);
    let old = o.imports.replace(r.imports);
    let before = match p.level.get() {
        Level::Import(id) => old.iter().position(|i| i.id == id).unwrap_or(0).min(left),
        _ => 0,
    };
    for (row, sha256) in new {
        load(app, o, row, sha256);
    }
    let level = p.level.get();
    let gone = matches!(level, Level::Import(_)) && r.entries.is_empty()
        || level == Level::Imports && o.imports.borrow().is_empty();
    if gone {
        let up = match o.imports.borrow().is_empty() {
            true => Level::Events,
            false => Level::Imports,
        };
        o.model.clear();
        p.level.set(up);
        crate::place_viewer(app);
    } else if let Level::Import(_) = level {
        let first = o.model.n_items() == 0;
        o.model.reload(r.entries);
        // The grid got the focus while it had no picture. Now its first one takes it.
        if first && p.pane.view.is_focus() {
            p.pane.view.grab_focus();
        }
    }
    fill(app, o);
    if gone && is_shown(app) && app.ui.window.visible_dialog().is_none() {
        show_level(app, before);
    }
}

/// Loads the thumbnail of `row` from the cache, off the UI thread.
fn load(app: &Rc<App>, o: &Rc<Open>, row: Row, sha256: Option<[u8; 32]>) {
    let id = row.id;
    let picture = Picture {
        texture: None,
        video: row.video,
    };
    let known = Known {
        sha256,
        picture,
        load: None,
    };
    o.pictures.borrow_mut().insert(id, known);
    let Some(file) = row.file.filter(|_| !row.video) else {
        return;
    };
    let (weak, a) = (Rc::downgrade(o), Rc::downgrade(app));
    let take: Take = Box::new(move |r| {
        let (Some(o), Some(app), Ok(t)) = (weak.upgrade(), a.upgrade(), r) else {
            return;
        };
        if let Some(k) = o.pictures.borrow_mut().get_mut(&id) {
            k.picture.texture = Some(thumb::texture(&t, t.width as usize * 4));
        }
        fill(&app, &o);
    });
    // The receiver goes with its picture, so a late result finds no other one.
    let receiver = glib::BoxedAnyObject::new(take);
    let to = glib::SendWeakRef::from(receiver.downgrade());
    let reply = ThumbReply::call(move |r| {
        if let Some(take) = to.upgrade() {
            take.borrow::<Take>()(r);
        }
    });
    let view = &app.events.boxes[1];
    let cover = thumb::cell_size(thumb::em(view)) * view.scale_factor();
    let stop = o.library.thumb(&file, cover as u32, reply);
    if let Some(k) = o.pictures.borrow_mut().get_mut(&id) {
        k.load = Some((receiver, stop));
    }
}

/// The setting of the design changed.
pub(crate) fn show_design(app: &Rc<App>) {
    let open = app.events.open.borrow().clone();
    if let Some(o) = open {
        fill(app, &o);
    }
}

/// Gives the objects their texts and their pictures. An object that stays keeps its widget, so the focus stays too.
fn fill(app: &App, o: &Open) {
    let (imports, all) = (o.imports.borrow(), o.pictures.borrow());
    let pictures = |ids: &mut dyn Iterator<Item = &i64>| {
        let known = ids.filter_map(|id| all.get(id));
        known.map(|k| k.picture.clone()).collect()
    };
    let objects = imports.iter().map(|i| Content {
        title: ve::import_title(i.started_ts),
        count: ve::pictures(i.pictures),
        icon: false,
        pictures: pictures(&mut i.first.iter()),
    });
    let first = (!imports.is_empty()).then(|| Content {
        title: Level::Imports.name().into(),
        count: ve::imports(imports.len()),
        icon: true,
        pictures: pictures(
            &mut imports
                .iter()
                .filter_map(|i| i.first.first())
                .take(store::IMPORT_FIRST),
        ),
    });
    let design = app.settings.borrow().object_design;
    let place = |b: &gtk::FlowBox, objects: Vec<Content>| {
        while let Some(more) = b.child_at_index(objects.len() as i32) {
            b.remove(&more);
        }
        for (i, content) in objects.into_iter().enumerate() {
            let child = b.child_at_index(i as i32).unwrap_or_else(|| {
                let child = gtk::FlowBoxChild::builder().child(&Object::new()).build();
                b.append(&child);
                child
            });
            let name = format!("{}, {}", content.title, content.count);
            child.update_property(&[gtk::accessible::Property::Label(&name)]);
            if let Some(w) = child.child().and_downcast::<Object>() {
                w.show(content, design);
            }
        }
    };
    let [events, list] = &app.events.boxes;
    place(events, first.into_iter().collect());
    place(list, objects.collect());
}

/// Shows the level of the page. [`show`] calls it.
pub(crate) fn show_page(app: &App) {
    let p = &app.events;
    let open = p.open.borrow().clone();
    let (level, viewer) = (
        p.level.get(),
        open.as_ref().is_some_and(|o| o.model.viewer_open()),
    );
    let none = open.as_ref().is_none_or(|o| o.imports.borrow().is_empty());
    let child = match (&open, level) {
        (Some(o), _) if !o.known.get() => "loading",
        (Some(_), Level::Import(_)) if viewer => "viewer",
        (Some(_), Level::Import(_)) => "grid",
        _ if none => "empty",
        (_, Level::Imports) => "imports",
        _ => "events",
    };
    let bare = |c: &str| matches!(c, "loading" | "empty");
    if bare(child)
        && p.stack.visible_child_name().is_some_and(|c| !bare(&c))
        && is_shown(app)
        && app.ui.window.visible_dialog().is_none()
    {
        crate::drop_focus(app, &p.stack);
    }
    p.stack.set_visible_child_name(child);
    p.bar
        .set_visible(level != Level::Events && child != "viewer");
    let Some(o) = open else { return };
    let imports = o.imports.borrow();
    let (title, count) = match level {
        Level::Import(id) => match imports.iter().find(|i| i.id == id) {
            Some(i) => (
                ve::import_page_title(i.started_ts),
                ve::pictures(i.pictures),
            ),
            None => Default::default(),
        },
        _ => (level.name().into(), ve::imports_page(imports.len())),
    };
    p.back.set_label(level.up().name());
    p.title.set_text(&title);
    p.count.set_text(&count);
}
