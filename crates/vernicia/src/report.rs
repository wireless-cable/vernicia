//! The pictures of the import report (IMP-041): the rows of the list with their previews, and the viewer in the import dialog.
//! The groups, the texts and the pictures of each line are in `vernicia_viewmodel::import`.
//!
//! A file at the source is hostile input: `import::open_source` opens it, and only the helpers decode it. Its preview is only in
//! the memory of its row, and it goes when the row shows another line. The picture of an item of the library comes from the
//! cache, as in the grid.
//!
//! The viewer is the one of the library page. While it shows a picture of the report, it is a page of the dialog. Its model has
//! only this picture and no command that changes a file.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::db::{Error, Kind};
use vernicia_core::grid::{Entry, FileRef, Row as GridRow};
use vernicia_core::import::SourceFile;
use vernicia_core::item::{Details, Pic};
use vernicia_core::thumbs::{Kind as ThumbKind, OpenFile};
use vernicia_viewmodel::grid::{GridModel, Source, Thumb, ThumbReply, thumb_reason};
use vernicia_viewmodel::import::{Dialog, NO_PICTURE, Picture, Preview, Row};
use vernicia_viewmodel::viewer;

use crate::grid::Library;
#[cfg(feature = "uitest")]
use crate::vault::hold;
use crate::{App, RESOURCES, object, place_viewer, report_viewer, set_actions, thumb};

type Opened = (std::fs::File, SourceFile);

/// The time for the open of a source before a message.
const WAIT: Duration = Duration::from_secs(5);

#[cfg(not(feature = "uitest"))]
fn hold(_: &str) {}

/// The child of the stack of the dialog with the viewer.
const VIEWER: &str = "viewer";

/// The function that gets a preview. The row holds it. Without it, a late result goes nowhere.
type Take = Box<dyn Fn(Result<Thumb, String>)>;

type Stop = Box<dyn FnOnce()>;

/// The widgets of `import-preview.blp`.
struct Slot {
    root: gtk::Box,
    open: gtk::Button,
    picture: gtk::Picture,
    icon: gtk::Image,
    label: gtk::Label,
    /// The picture that a click opens, with its name.
    shows: RefCell<Option<(Picture, String)>>,
    /// The request that runs: its receiver and its stop.
    request: RefCell<Option<(glib::BoxedAnyObject, Stop)>>,
}

impl Slot {
    fn new(app: &Weak<App>) -> Rc<Self> {
        let pb = gtk::Builder::from_resource(&format!("{RESOURCES}/import-preview.ui"));
        let slot = Rc::new(Self {
            root: object(&pb, "preview"),
            open: object(&pb, "open"),
            picture: object(&pb, "picture"),
            icon: object(&pb, "icon"),
            label: object(&pb, "label"),
            shows: RefCell::default(),
            request: RefCell::default(),
        });
        let (a, s) = (app.clone(), Rc::downgrade(&slot));
        slot.open.connect_clicked(move |button| {
            if let (Some(app), Some(slot)) = (a.upgrade(), s.upgrade())
                && let Some((picture, name)) = slot.shows.borrow().clone()
            {
                open(&app, picture, name, button);
            }
        });
        slot
    }

    /// Stops the request and takes the picture away.
    fn clear(&self) {
        if let Some((_, stop)) = self.request.take() {
            stop();
        }
        self.picture.set_paintable(gdk::Paintable::NONE);
        self.shows.take();
    }

    fn set_icon(&self, icon: Option<&str>) {
        self.icon.set_icon_name(icon);
        self.icon.set_visible(icon.is_some());
    }

    fn show(self: &Rc<Self>, app: &Rc<App>, preview: Option<Preview>) {
        // The same picture stays, also when its request still runs.
        let now = preview
            .as_ref()
            .and_then(|p| Some((p.picture.clone()?, p.name.clone())));
        if now.is_some() && now == *self.shows.borrow() {
            return;
        }
        self.clear();
        self.root.set_visible(preview.is_some());
        let Some(p) = preview else { return };
        self.set_icon(p.icon);
        self.label.set_text(p.label.unwrap_or_default());
        self.label.set_visible(p.label.is_some());
        self.open.set_sensitive(p.picture.is_some());
        let label = match (&p.picture, p.label) {
            (None, _) => format!("No picture of {}", p.name),
            (Some(_), Some(label)) => format!("Open {}, {}", p.name, label.to_lowercase()),
            (Some(_), None) => format!("Open {}", p.name),
        };
        let label = gtk::accessible::Property::Label(&label);
        self.open.update_property(&[label]);
        let Some(picture) = p.picture else { return };
        if p.icon.is_none() {
            self.load(app, &picture);
        }
        self.shows.replace(Some((picture, p.name)));
    }

    /// Starts the preview of `picture`. An icon shows when there is none.
    fn load(self: &Rc<Self>, app: &Rc<App>, picture: &Picture) {
        if app.import_ui.failed.borrow().contains(picture) {
            self.set_icon(Some(NO_PICTURE));
            return;
        }
        let (slot, a, key) = (Rc::downgrade(self), Rc::downgrade(app), picture.clone());
        let take: Take = Box::new(move |r| {
            let (Some(slot), Some(app)) = (slot.upgrade(), a.upgrade()) else {
                return;
            };
            // Another try can open the file or start the helper.
            let again = [ThumbKind::Source, ThumbKind::Unavailable].map(thumb_reason);
            if r.as_ref().is_err_and(|e| !again.contains(&e.as_str())) {
                app.import_ui.failed.borrow_mut().insert(key.clone());
            }
            match r {
                Ok(t) => slot
                    .picture
                    .set_paintable(Some(&thumb::texture(&t, t.width as usize * 4))),
                Err(_) => slot.set_icon(Some(NO_PICTURE)),
            }
        });
        let library = app.open_library();
        let item = match picture {
            Picture::Item(id) => app.importer.borrow().item(*id).and_then(|k| k.file.clone()),
            Picture::Source { .. } => None,
        };
        let receiver = glib::BoxedAnyObject::new(take);
        let weak = glib::SendWeakRef::from(receiver.downgrade());
        let reply = ThumbReply::call(move |r| {
            if let Some(take) = weak.upgrade() {
                take.borrow::<Take>()(r);
            }
        });
        // The height of a preview in pixels of the display.
        let side = f64::from(thumb::em(&self.open)) * 6.0;
        let scale = app.ui.window.surface().map_or(1.0, |s| s.scale());
        let cover = (side * scale).ceil() as u32;
        let stop = match (library, picture, item) {
            (Some(l), Picture::Item(_), Some(file)) => l.thumb(&file, cover, reply),
            (Some(l), Picture::Source { .. }, _) => match opener(picture) {
                Some(open) => l.thumb_uncached(open, cover, reply),
                None => return,
            },
            _ => {
                self.set_icon(Some(NO_PICTURE));
                return;
            }
        };
        self.request.replace(Some((receiver, stop)));
    }
}

/// [`Picture::opener`] for a preview.
fn opener(picture: &Picture) -> Option<OpenFile> {
    let open = picture.opener()?;
    Some(Box::new(move || {
        hold("report-open");
        open().map(|(file, _)| file)
    }))
}

/// The widgets of `import-row.blp`.
struct Line {
    head: gtk::Box,
    title: gtk::Label,
    count: gtk::Label,
    line: gtk::Box,
    text: gtk::Label,
    anyway: gtk::Button,
    slots: [Rc<Slot>; 2],
}

impl Line {
    fn show(&self, app: &Rc<App>, li: &gtk::ListItem) {
        let pos = li.position();
        let row = app.importer.borrow().row(pos as usize);
        let head = matches!(row, Some(Row::Head(..)));
        self.head.set_visible(head);
        self.line.set_visible(!head);
        let (line, [first, last]) = match row {
            None => return self.clear(),
            Some(Row::Head(group, n)) => {
                self.title.set_text(group.title());
                self.count.set_text(&n.to_string());
                li.set_accessible_label(&format!("{} {n}", group.title()));
                return self.clear();
            }
            Some(Row::Line(line, ends)) => (*line, ends),
        };
        for (class, on) in [("first", first), ("last", last)] {
            match on {
                true => self.line.add_css_class(class),
                false => self.line.remove_css_class(class),
            }
        }
        li.set_accessible_label(format!("{} {}", line.title, line.text).trim_start());
        // A file name can have `<` or `&`.
        let e = |s: &str| glib::markup_escape_text(s);
        let text = match line.title.is_empty() {
            true => e(&line.text).to_string(),
            false => format!(
                "<b>{}</b>\n{}\n<small><span alpha=\"70%\">{}</span></small>",
                e(&line.title),
                e(&line.text),
                e(&line.folder)
            ),
        };
        // A new text takes the selection of the user away.
        if self.text.label() != text {
            self.text.set_markup(&text);
        }
        if self.anyway.has_focus() && !line.has_anyway() {
            self.slots[0].open.grab_focus();
        }
        self.anyway.set_visible(line.has_anyway());
        self.anyway.set_action_target_value(Some(&pos.to_variant()));
        let mut previews = line.previews.into_iter();
        for slot in &self.slots {
            slot.show(app, previews.next());
        }
    }

    fn clear(&self) {
        self.slots.iter().for_each(|s| s.clear());
    }
}

/// Shows the summary and the live rows again, and the new rows at the end. The other rows stay, and with them the scroll place and
/// the focus.
pub(crate) fn refresh(app: &App) {
    if app.has_left() {
        return;
    }
    let ui = &app.import_ui;
    let (rows, busy) = {
        let i = app.importer.borrow();
        ui.summary.set_text(&i.summary());
        (i.rows(), i.busy())
    };
    if ui.cancel.has_focus() && !busy {
        ui.close.grab_focus();
    }
    ui.cancel.set_visible(busy);
    let old = ui.lines.n_items();
    // A closed report has no rows.
    if old > 0 {
        let new = rows.saturating_sub(old as usize);
        ui.lines.splice(old, 0, &vec![""; new]);
    }
    ui.live.borrow_mut().retain(|li| li.upgrade().is_some());
    // A focus that moves can make new rows.
    let live = ui.live.borrow().clone();
    for li in live.iter().filter_map(|li| li.upgrade()) {
        li.notify("item");
    }
}

/// Connects the list `view` of the report and the viewer of the dialog. `rows` has one string for each row.
pub(crate) fn bind(app: &Rc<App>, view: &gtk::ListView, rows: &gtk::StringList) {
    let factory = gtk::SignalListItemFactory::new();
    let a = Rc::downgrade(app);
    factory.connect_setup(move |_, obj| {
        let Some(li) = obj.downcast_ref::<gtk::ListItem>() else {
            return;
        };
        let rb = gtk::Builder::from_resource(&format!("{RESOURCES}/import-row.ui"));
        let line = Line {
            head: object(&rb, "head"),
            title: object(&rb, "title"),
            count: object(&rb, "count"),
            line: object(&rb, "line"),
            text: object(&rb, "text"),
            anyway: object(&rb, "anyway"),
            slots: [Slot::new(&a), Slot::new(&a)],
        };
        let previews: gtk::Box = object(&rb, "previews");
        line.slots.iter().for_each(|s| previews.append(&s.root));
        li.set_child(Some(&object::<gtk::Widget>(&rb, "row")));
        li.set_activatable(false);
        if let Some(app) = a.upgrade() {
            app.import_ui.live.borrow_mut().push(li.downgrade());
        }
        let a = a.clone();
        li.connect_item_notify(move |li| match a.upgrade() {
            Some(app) if li.item().is_some() => line.show(&app, li),
            _ => line.clear(),
        });
    });
    view.set_factory(Some(&factory));
    view.set_model(Some(&gtk::NoSelection::new(Some(rows.clone()))));

    // The dialog has only these actions of the window, so no key in it can change the library.
    let ui = &app.import_ui;
    let group = gio::SimpleActionGroup::new();
    let names = viewer::ACTIONS.iter().map(|(_, name, _)| *name);
    for name in names.chain([viewer::DETAILS]) {
        if let Some(action) = app.ui.window.lookup_action(name) {
            group.add_action(&action);
        }
    }
    ui.viewer().insert_action_group("win", Some(&group));
    let keys = gtk::ShortcutController::new();
    keys.set_scope(gtk::ShortcutScope::Managed);
    for (action, accels) in viewer::shortcuts() {
        for key in accels {
            let trigger = gtk::ShortcutTrigger::parse_string(&key);
            let action = gtk::NamedAction::new(&action);
            keys.add_shortcut(gtk::Shortcut::new(trigger, Some(action)));
        }
    }
    ui.viewer().add_controller(keys);
}

/// Opens `picture` in the viewer of the dialog. `button` gets the focus again at the close.
fn open(app: &Rc<App>, picture: Picture, name: String, button: &gtk::Button) {
    // One open at a time: each one that hangs holds a thread.
    if let Some(since) = app.import_ui.opening.get() {
        if since.elapsed() >= WAIT {
            message(app, &no_answer(&name));
        }
        return;
    }
    let (a, button) = (app.clone(), button.downgrade());
    glib::spawn_future_local(async move {
        let file = match picture.opener() {
            None => None,
            Some(open) => match source(&a, open, &name).await {
                Some(file) => Some(file),
                None => return,
            },
        };
        let ui = &a.import_ui;
        // The user closed the report or opened another picture.
        let free = ui.is_open()
            && ui
                .stack()
                .visible_child_name()
                .is_some_and(|c| c == Dialog::Report.child());
        let (Some(library), true) = (a.open_library(), free) else {
            return;
        };
        let id = match picture {
            Picture::Item(id) => id,
            Picture::Source { .. } => 0,
        };
        let one = One {
            library: Rc::downgrade(&library),
            picture,
            file,
            name,
        };
        let model = GridModel::new(vec![Entry { id, capture_ts: 0 }], Rc::new(one));
        model.set_single();
        let w = Rc::downgrade(&a);
        let done = Cell::new(false);
        model.connect_viewer_label_notify(move |m| {
            let Some(app) = w.upgrade().filter(|_| !done.get()) else {
                return;
            };
            if m.viewer_open() {
                crate::show_viewer(&app, m);
                return;
            }
            done.set(true);
            close(&app);
            if let Some(b) = button.upgrade() {
                b.grab_focus();
            }
        });
        ui.set_viewed(Some(model.clone()));
        place_viewer(&a);
        ui.stack().set_visible_child_name(VIEWER);
        report_viewer(&a);
        model.open_viewer(0);
    });
}

fn no_answer(name: &str) -> String {
    format!("The source does not answer. Look at its drive or its network, then try again: {name}")
}

/// The source file that the user clicked, or `None` after a message. The name comes last in each message: it can be long.
async fn source(
    app: &App,
    open: impl FnOnce() -> Result<Opened, Error> + Send + 'static,
    name: &str,
) -> Option<Opened> {
    let opening = &app.import_ui.opening;
    opening.set(Some(Instant::now()));
    let mut work = gio::spawn_blocking(move || {
        hold("report-open");
        open()
    });
    let seen = match glib::future_with_timeout(WAIT, &mut work).await {
        Ok(seen) => seen,
        Err(_) => {
            message(app, &no_answer(name));
            let _ = work.await;
            opening.set(None);
            return None;
        }
    };
    opening.set(None);
    let text = match seen {
        Ok(Ok(file)) => return Some(file),
        Ok(Err(e)) if e.kind != Kind::Unsafe => format!(
            "The file is not at its source now. Connect the drive that holds it, then try again: {name}"
        ),
        _ => format!("The file changed after the import, so vernicia does not show it: {name}"),
    };
    message(app, &text);
    None
}

/// Gives the viewer back to its page, and shows the report again.
pub(crate) fn close(app: &App) {
    let ui = &app.import_ui;
    let Some(model) = ui.viewed() else { return };
    ui.set_viewed(None);
    model.stop();
    ui.stack().set_visible_child_name(Dialog::Report.child());
    place_viewer(app);
    set_actions(app);
}

fn message(app: &App, text: &str) {
    let toast = adw::Toast::new(text);
    toast.set_use_markup(false);
    app.import_ui.toasts().add_toast(toast);
}

/// The one picture of the viewer in the dialog.
struct One {
    library: Weak<Library>,
    picture: Picture,
    /// The source file of the click. The viewer reads this file, and opens no other one.
    file: Option<Opened>,
    name: String,
}

impl One {
    /// The source file for the viewer. The hash stays empty, because no hash of this file is in the database.
    fn source(&self) -> Option<(FileRef, PathBuf)> {
        let (path, (_, file)) = (self.picture.path()?, self.file.as_ref()?);
        let file = FileRef {
            rel_path: path.clone(),
            sha256: [0; 32],
            size: file.size,
            mtime_ns: file.mtime_ns,
        };
        Some((file, path))
    }

    /// The open file again. The helpers read it only with `pread`, so two requests can share it.
    fn opener(&self) -> Option<OpenFile> {
        let file = self.file.as_ref()?.0.try_clone().ok()?;
        Some(Box::new(move || Ok(file)))
    }
}

fn no_library(reply: ThumbReply) -> Box<dyn FnOnce()> {
    reply.send(Err("no library is open".into()));
    Box::new(|| {})
}

impl Source for One {
    fn rows(&self, model: &GridModel, page: usize, ids: Vec<i64>) {
        let row = |id| GridRow {
            id,
            video: false,
            seconds: None,
            versions: 1,
            frames: 0,
            unseen: false,
            changed: false,
            raw: false,
            file: self.source().map(|s| s.0),
        };
        match (&self.picture, self.library.upgrade()) {
            (Picture::Item(_), Some(l)) => l.rows(model, page, ids),
            _ => model.page_loaded(page, Some(ids.into_iter().map(row).collect())),
        }
    }

    fn details(&self, model: &GridModel, request: u64, pic: Pic) {
        if let (Picture::Item(_), Some(l)) = (&self.picture, self.library.upgrade()) {
            return l.details(model, request, pic);
        }
        let details = self.source().map(|(file, path)| Details {
            id: pic.item,
            video: vernicia_viewmodel::import::is_video(&path),
            name: self.name.clone(),
            bytes: i64::try_from(file.size).ok(),
            file: Some(file),
            ..Details::default()
        });
        // The caller has not stored the request yet.
        let weak = model.downgrade();
        glib::idle_add_local_once(move || {
            if let Some(m) = weak.upgrade() {
                m.details_done(request, details);
            }
        });
    }

    fn thumb(&self, file: &FileRef, cover: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
        match (self.library.upgrade(), self.opener()) {
            (Some(l), Some(open)) => l.thumb_uncached(open, cover, reply),
            (Some(l), None) if self.file.is_none() => l.thumb(file, cover, reply),
            _ => no_library(reply),
        }
    }

    fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        match (self.library.upgrade(), self.opener()) {
            (Some(l), Some(open)) => l.full_from(open, reply),
            (Some(l), None) if self.file.is_none() => l.full(file, reply),
            _ => no_library(reply),
        }
    }

    fn stored(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        match (&self.picture, self.library.upgrade()) {
            (Picture::Item(_), Some(l)) => l.stored(file, reply),
            _ => Box::new(|| {}),
        }
    }
}
