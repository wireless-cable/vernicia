//! The grid of the library page (VIEW-001, VIEW-002, VIEW-003, VIEW-010, VIEW-011).
//!
//! [`Grid`] is the logic in plain Rust: the order of the items, the date of each cell, the pages of cell data around
//! the view, and the thumbnails that the cells in view and the prefetch rows need. [`GridModel`] is the
//! `gio::ListModel` of the grid view. It runs the plan of [`Grid`] through a [`Source`], which the glue implements with
//! the database and the helpers. [`GridItem`] is one cell. The glue copies its values into the widgets of the cell
//! template.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::rc::Rc;

use gio::glib;
use gio::prelude::*;
use gio::subclass::prelude::*;
use vernicia_core::grid::{Entry, FileRef, Row};
use vernicia_core::item::{Details, Moved};
use vernicia_core::thumbs;

use crate::viewer::{Action, Viewer};
use crate::{ErrorMessage, clean};

/// The cell data loads in pages of this many items.
pub const PAGE: usize = 128;
/// The thumbnails load this many rows of cells behind the cells in view. Ahead, in the direction of the last scroll,
/// they load one more view, and at least this many rows (section 3.4).
pub const PREFETCH_ROWS: usize = 3;
/// The limit for the memory of all decoded thumbnails of the grid, in view and out of view (section 3.4). A cell shows
/// only pixels of this store.
pub const THUMB_BYTES: usize = 192 << 20;
/// At most this many pages of cell data stay in memory: 8,192 items. The pages far from the view go first.
pub const MAX_PAGES: usize = 64;
/// The reason of a cell whose cached thumbnail does not decode in the grid helper.
pub const DECODE_FAILED: &str = "vernicia cannot read the cached thumbnail";
/// The reason of a cell whose grid helper stopped or did not start.
pub const DECODER_STOPPED: &str = "the decoder stopped";

/// The window action that moves the selected items to the trash (LIB-012). The key Delete starts it.
pub const TRASH: &str = "trash";
/// The window action of the Undo button of the trash toast: the restore of the items of the last trash.
pub const UNDO_TRASH: &str = "undo-trash";
/// The label of the button of the trash toast.
pub const UNDO: &str = "Undo";

/// The text of the toast after a trash (`restore` false) or a restore of `moved`, or after the error `Err`.
pub fn trash_text(restore: bool, moved: &Result<Moved, String>) -> String {
    let items = |n: usize| match n {
        1 => "1 item".to_owned(),
        n => format!("{n} items"),
    };
    let m = match moved {
        Ok(m) => m,
        Err(e) if restore => return clean(&format!("The restore failed: {e}")),
        Err(e) => return clean(&format!("The move to the trash failed: {e}")),
    };
    let mut text = match (restore, m.done.len()) {
        (_, 0) => String::new(),
        (false, n) => format!("{} moved to the trash", items(n)),
        (true, n) => format!("{} restored", items(n)),
    };
    if let Some((_, why)) = m.failed.first() {
        if !text.is_empty() {
            text += ". ";
        }
        text += &format!("{} did not move: {why}", items(m.failed.len()));
    }
    clean(&text)
}

/// The message of the start recovery of the trash (LIB-012) with the message `import` of the recovery of an import,
/// which runs at the same open. An item that failed stays in the trash, so the grid does not show it.
pub fn recovery_message(trash: &Moved, import: Option<ErrorMessage>) -> Option<ErrorMessage> {
    let Some((_, why)) = trash.failed.first() else {
        return import;
    };
    let (items, stay) = match trash.failed.len() {
        1 => (
            "1 item".to_owned(),
            "It stays in the trash, and the grid does not show it.",
        ),
        n => (
            format!("{n} items"),
            "They stay in the trash, and the grid does not show them.",
        ),
    };
    let mut m = ErrorMessage {
        what: format!(
            "vernicia could not finish an old move to or from the trash for {items}: {why}. {stay} No file is deleted."
        ),
        action: "Correct the cause, for example move the other file away from this path. Then open the library again."
            .into(),
    };
    if let Some(i) = import {
        m.what += &format!(" {}", i.what);
        m.action += &format!(" For the import: {}", i.action);
    }
    Some(m)
}

/// The reason for the owner when the cache gives no thumbnail.
pub fn thumb_reason(kind: thumbs::Kind) -> &'static str {
    use thumbs::Kind as K;
    match kind {
        K::Source => "the file cannot be read",
        K::Stale => "the file changed outside vernicia",
        K::Helper | K::TooLarge | K::Failed => "vernicia cannot read this image",
        // The grid keeps a failed cell until the library opens again: no "later" here.
        K::Crash => "vernicia could not read this file to its end",
        K::Unavailable => "the decoder did not start",
        K::Unsafe | K::Io | K::Closed => "the thumbnail cache is not available",
    }
}

/// The column count of a grid view of width `view` with cells of the smallest width `cell`, as GtkGridView counts it.
/// `None` before the first layout.
pub fn columns(view: i32, cell: i32) -> Option<usize> {
    (cell > 0 && view > 0).then(|| (view / cell).max(1) as usize)
}

/// A decoded thumbnail: tightly packed RGBA8 rows of `width` x 4 bytes.
#[derive(Debug, Clone)]
pub struct Thumb {
    pub width: u32,
    pub height: u32,
    pub pixels: glib::Bytes,
}

impl Thumb {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self {
            width,
            height,
            pixels: glib::Bytes::from_owned(pixels),
        }
    }
}

/// The date text of a day number since 1970-01-01.
pub fn day_text(day: i64) -> String {
    let (y, m, d) = vernicia_core::import::civil(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The text of the selection line (VIEW-002).
pub fn selection_text(n: u64) -> String {
    match n {
        0 => "No items selected".into(),
        1 => "1 item selected".into(),
        n => format!("{n} items selected"),
    }
}

/// The work that [`Grid::plan`] asks for.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    /// Pages of cell data to load: the page and the ids of its items.
    pub pages: Vec<(usize, Vec<i64>)>,
    /// Thumbnails to request, cells in view first: the item, its position, its file and the number of the request.
    pub requests: Vec<(i64, u32, FileRef, u64)>,
    /// Items whose thumbnail request must stop: their cells are out of view and out of the prefetch rows, or the
    /// request asks for too few pixels.
    pub cancels: Vec<i64>,
    /// The pixels that each side of a requested thumbnail covers ([`Source::thumb`]).
    pub cover: u32,
}

/// What the grid view shows. The glue gives it after each layout and each scroll.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct View {
    /// The width of the grid view and the smallest width of a cell.
    pub width: i32,
    pub cell: i32,
    /// The vertical scroll position, the height of the view and the height of all rows.
    pub value: f64,
    pub page: f64,
    pub upper: f64,
    /// The scale factor of the display.
    pub scale: i32,
}

/// A decoded thumbnail of the store.
#[derive(Debug)]
struct Stored {
    thumb: Thumb,
    pos: u32,
    /// The cover of its request.
    cover: u32,
}

/// The decoded thumbnails by item, each with its position, bounded by [`THUMB_BYTES`]. The thumbnail farthest from the
/// view goes first.
#[derive(Debug, Default)]
struct Store {
    map: HashMap<i64, Stored>,
    bytes: usize,
}

impl Store {
    /// The thumbnail of `id` for the cell at `pos`.
    fn get(&mut self, id: i64, pos: u32) -> Option<Thumb> {
        let s = self.map.get_mut(&id)?;
        // A new grid order can move the item.
        s.pos = pos;
        Some(s.thumb.clone())
    }

    /// Stores the thumbnail of `id`. Returns the positions of the cells that must drop their pixels, because
    /// their thumbnails went for the limit.
    fn put(&mut self, id: i64, new: Stored, near: &Near) -> Vec<u32> {
        self.bytes += new.thumb.pixels.len();
        if let Some(old) = self.map.insert(id, new) {
            self.bytes -= old.thumb.pixels.len();
        }
        let mut gone = Vec::new();
        while self.bytes > THUMB_BYTES {
            // ponytail: a scan for each thumbnail that goes. The store has at most some thousand thumbnails; an
            // ordered map by position is the upgrade.
            let key = |s: &Stored| (near.rank(s.pos), s.pos);
            let far = self.map.iter().max_by_key(|(_, s)| key(s));
            let Some((&far, _)) = far else { break };
            let s = self.map.remove(&far).expect("the scan found it");
            self.bytes -= s.thumb.pixels.len();
            gone.push(s.pos);
        }
        gone
    }

    /// The mean size of a stored thumbnail: the guess for one that is not decoded yet.
    fn mean(&self) -> usize {
        self.bytes / self.map.len().max(1)
    }
}

/// The cells in view and the direction of the last scroll: they give the order in which the thumbnails matter.
#[derive(Debug, Clone, Default)]
struct Near {
    /// The positions of the cells in view. Empty before the first layout.
    view: Range<usize>,
    up: bool,
}

impl Near {
    /// 0 in the view. Outside it, the count of cells to the view. The cells behind come after one more view ahead.
    fn rank(&self, pos: u32) -> usize {
        let (pos, v) = (pos as usize, &self.view);
        let (before, after) = (v.start.saturating_sub(pos), (pos + 1).saturating_sub(v.end));
        let behind = if self.up { after } else { before };
        before + after + if behind > 0 { v.len() } else { 0 }
    }
}

/// The logic of the grid. Positions are indexes into the grid order.
#[derive(Debug, Default)]
pub struct Grid {
    entries: Vec<Entry>,
    pages: HashMap<usize, HashMap<i64, Row>>,
    loading: HashSet<usize>,
    near: Near,
    columns: usize,
    /// The pixels of the display that one side of a picture can have. A thumbnail with fewer pixels shows until a
    /// better one comes.
    cover: u32,
    /// Running thumbnail requests: item, position, the number of the request and its cover. A result of an older
    /// request of the same item does not count.
    inflight: HashMap<i64, (u32, u64, u32)>,
    next_request: u64,
    thumbs: Store,
    failed: HashMap<i64, String>,
}

impl Grid {
    /// `entries` in the grid order of [`vernicia_core::grid::entries`].
    pub fn new(entries: Vec<Entry>) -> Self {
        Self {
            entries,
            columns: 1,
            ..Self::default()
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn id(&self, pos: u32) -> Option<i64> {
        self.entries.get(pos as usize).map(|e| e.id)
    }

    /// VIEW-001: the date of the first cell of each day. The other cells of the day have none.
    pub fn caption(&self, pos: u32) -> Option<String> {
        let p = pos as usize;
        let day = self.entries.get(p)?.day();
        let first = p == 0 || self.entries[p - 1].day() != day;
        first.then(|| day_text(day))
    }

    /// The cell data, when its page is loaded.
    pub fn row(&self, pos: u32) -> Option<&Row> {
        let id = self.id(pos)?;
        self.pages.get(&(pos as usize / PAGE))?.get(&id)
    }

    /// The decoded thumbnail of the item at `pos`, when the grid has it.
    pub fn thumb(&mut self, pos: u32) -> Option<Thumb> {
        let id = self.id(pos)?;
        self.thumbs.get(id, pos)
    }

    /// The accessible label of a cell: the kind, the date, the marks and the state of the thumbnail.
    pub fn label(&mut self, pos: u32) -> String {
        let Some(e) = self.entries.get(pos as usize).copied() else {
            return String::new();
        };
        let mut s = format!("{}, {}", "Photo", day_text(e.day()));
        let Some(row) = self.row(pos).cloned() else {
            return s + ", loading";
        };
        if row.video {
            s = format!("Video, {}", day_text(e.day()));
        }
        if row.versions > 1 {
            s += &format!(", stack of {} versions", row.versions);
        }
        if row.frames > 1 {
            s += &format!(", burst of {} frames", row.frames);
        }
        if row.file.is_none() {
            s + ", no thumbnail: the file is not available"
        } else if let Some(why) = self.failed.get(&e.id) {
            s + ", no thumbnail: " + why
        } else if self.thumbs.map.contains_key(&e.id) {
            s
        } else {
            s + ", loading"
        }
    }

    /// Takes the cells in view from the scroll position, and the size of the thumbnails from the width of a column:
    /// a picture is not higher than its column is wide. All rows have the same height. Returns `true` when one of them
    /// changed. A view with no size (no layout yet) changes nothing.
    pub fn set_view(&mut self, v: &View) -> bool {
        let Some(columns) = columns(v.width, v.cell) else {
            return false;
        };
        if v.page <= 0.0 || v.upper <= 0.0 {
            return false;
        }
        let rows = self.len().div_ceil(columns);
        let row = v.upper / rows.max(1) as f64;
        let first = (v.value / row).floor().max(0.0) as usize * columns;
        let end = ((v.value + v.page) / row).ceil().max(0.0) as usize * columns;
        let view = first.min(self.len())..end.min(self.len());
        let cover = (v.width as u32).div_ceil(columns as u32) * v.scale.max(1) as u32;
        // In steps: a resize does not ask again for each pixel.
        let cover = cover.next_multiple_of(32).min(thumbs::THUMB_EDGE);
        if view.start != self.near.view.start {
            self.near.up = view.start < self.near.view.start;
        }
        let changed = view != self.near.view || columns != self.columns || cover != self.cover;
        self.cover = cover;
        self.near.view = view;
        self.columns = columns;
        changed
    }

    /// The positions of the cells in view and of the prefetch rows around them. Empty when no cell is in view.
    fn window(&self) -> Range<usize> {
        let view = &self.near.view;
        if view.is_empty() {
            return 0..0;
        }
        let behind = self.columns * PREFETCH_ROWS;
        let ahead = behind.max(view.len());
        let (before, after) = if self.near.up {
            (ahead, behind)
        } else {
            (behind, ahead)
        };
        view.start.saturating_sub(before)..(view.end + after).min(self.len())
    }

    /// The pages to load, the thumbnails to request and the requests to stop. It marks each page and each request
    /// that it gives as running, so the next plan does not give it again.
    pub fn plan(&mut self) -> Plan {
        let mut plan = Plan {
            cover: self.cover,
            ..Plan::default()
        };
        let window = self.window();
        if !window.is_empty() {
            // One more page on each side: a thumbnail request needs the cell data.
            let last = (window.end - 1 + PAGE).min(self.len() - 1);
            for page in window.start.saturating_sub(PAGE) / PAGE..=last / PAGE {
                if !self.pages.contains_key(&page) && self.loading.insert(page) {
                    let ids = self.entries[page * PAGE..((page + 1) * PAGE).min(self.len())]
                        .iter()
                        .map(|e| e.id)
                        .collect();
                    plan.pages.push((page, ids));
                }
            }
        }
        let gone: Vec<i64> = self
            .inflight
            .iter()
            .filter(|&(_, &(pos, _, cover))| {
                !window.contains(&(pos as usize)) || cover < self.cover
            })
            .map(|(&id, _)| id)
            .collect();
        for id in gone {
            self.inflight.remove(&id);
            plan.cancels.push(id);
        }
        // The cells in view first, then the rows ahead, then the rows behind.
        let mut wanted: Vec<u32> = window.clone().map(|p| p as u32).collect();
        wanted.sort_by_key(|&p| self.near.rank(p));
        // No request for a thumbnail that has no room next to the nearer ones: it would push one of them out.
        let (mut used, mean) = (0, self.thumbs.mean());
        for pos in wanted {
            let Some(row) = self.row(pos) else { continue };
            let (id, Some(file)) = (row.id, row.file.clone()) else {
                continue;
            };
            let stored = self.thumbs.map.get(&id);
            used += stored.map_or(mean, |s| s.thumb.pixels.len());
            if used > THUMB_BYTES {
                break;
            }
            if self.inflight.contains_key(&id)
                || self.failed.contains_key(&id)
                || stored.is_some_and(|s| s.cover >= self.cover)
            {
                continue;
            }
            self.next_request += 1;
            self.inflight
                .insert(id, (pos, self.next_request, self.cover));
            plan.requests.push((id, pos, file, self.next_request));
        }
        plan
    }

    /// The rows of a page arrived. Keeps at most `MAX_PAGES` pages: the pages farthest from the view go.
    pub fn page_loaded(&mut self, page: usize, rows: Vec<Row>) {
        self.loading.remove(&page);
        self.pages
            .insert(page, rows.into_iter().map(|r| (r.id, r)).collect());
        let mid = if self.near.view.is_empty() {
            page
        } else {
            self.near.view.start / PAGE
        };
        while self.pages.len() > MAX_PAGES {
            let far = *self
                .pages
                .keys()
                .max_by_key(|&&p| p.abs_diff(mid))
                .expect("more than MAX_PAGES pages");
            self.pages.remove(&far);
        }
    }

    /// The load of a page failed. The page is not stored: the next plan asks for it again.
    pub fn page_failed(&mut self, page: usize) {
        self.loading.remove(&page);
    }

    /// The thumbnail of request `request` of `id` arrived, or failed with a reason for the owner. Returns the
    /// positions of the cells that change: the cell of the request first, then the cells whose thumbnails went for the
    /// memory limit. A request that was stopped before, or that a newer request of the item replaced, changes nothing
    /// and gives `None`: its error can be the stop.
    pub fn thumb_done(
        &mut self,
        id: i64,
        request: u64,
        result: Result<Thumb, String>,
    ) -> Option<Vec<u32>> {
        let &(pos, r, cover) = self.inflight.get(&id)?;
        if r != request {
            return None;
        }
        self.inflight.remove(&id);
        let mut changed = vec![pos];
        match result {
            Ok(thumb) => {
                let new = Stored { thumb, pos, cover };
                changed.extend(self.thumbs.put(id, new, &self.near));
            }
            Err(why) => {
                self.failed.insert(id, why);
            }
        }
        Some(changed)
    }

    /// True while request `request` of `id` runs: no result and no stop came for it.
    pub fn running(&self, id: i64, request: u64) -> bool {
        self.inflight
            .get(&id)
            .is_some_and(|&(_, r, _)| r == request)
    }

    /// The range of positions of a page.
    pub fn page_range(&self, page: usize) -> Range<u32> {
        (page * PAGE).min(self.len()) as u32..((page + 1) * PAGE).min(self.len()) as u32
    }

    /// A new grid order, after a trash or an import. The pages go, because each position can have another
    /// item now. The decoded thumbnails and the failed marks stay: their key is the item. Returns the
    /// items of the running thumbnail requests, which the caller stops.
    pub fn reload(&mut self, entries: Vec<Entry>) -> Vec<i64> {
        self.entries = entries;
        self.pages.clear();
        self.loading.clear();
        // The cells of the view stay in view until the next layout gives another view.
        let v = &self.near.view;
        self.near.view = v.start.min(self.len())..v.end.min(self.len());
        self.inflight.drain().map(|(id, _)| id).collect()
    }
}

/// The data and the helpers behind the grid. The glue implements it.
pub trait Source {
    /// Loads the rows of `ids` off the UI thread, then calls [`GridModel::page_loaded`] on the UI thread.
    fn rows(&self, model: &GridModel, page: usize, ids: Vec<i64>);
    /// Starts the thumbnail of `file` and gives the result to `reply`, from any thread. The thumbnail can be smaller
    /// than the cached one, but not below `cover` pixels on a side. The returned function stops
    /// the request. After the stop, `reply` can still get a result.
    fn thumb(&self, file: &FileRef, cover: u32, reply: ThumbReply) -> Box<dyn FnOnce()>;
    /// Loads the details of item `id` off the UI thread, then calls [`GridModel::details_done`] with `request` on
    /// the UI thread.
    fn details(&self, model: &GridModel, request: u64, id: i64) {
        let _ = (model, request, id);
    }
    /// Moves the items `ids` to the trash, or with `restore` back from it, off the UI thread (LIB-012). Then calls
    /// [`GridModel::trash_done`] on the UI thread with the result and the new grid order.
    fn trash(&self, model: &GridModel, ids: Vec<i64>, restore: bool) {
        let _ = (model, ids, restore);
    }
    /// Starts the full decode of `file` for the viewer, as [`Source::thumb`] does.
    fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let _ = file;
        reply.send(Err("no viewer helper".into()));
        Box::new(|| {})
    }
}

/// The receiver of a result: a cell, or the viewer with the image kind.
#[derive(Debug, Clone, Copy)]
enum To {
    Cell(i64),
    Viewer { full: bool },
}

/// Takes one thumbnail result from any thread to [`GridModel::thumb_done`] on the main context of the grid.
pub struct ThumbReply {
    model: glib::SendWeakRef<GridModel>,
    context: glib::MainContext,
    to: To,
    request: u64,
}

impl ThumbReply {
    fn new(model: &GridModel, to: To, request: u64) -> Self {
        Self {
            model: model.downgrade().into(),
            context: glib::MainContext::ref_thread_default(),
            to,
            request,
        }
    }

    pub fn send(self, result: Result<Thumb, String>) {
        let Self {
            model,
            context,
            to,
            request,
        } = self;
        // The default priority, not the idle priority of `invoke`: GTK draws before an idle callback, so in a scroll
        // the results would wait, each with its pixels, for as long as the next frame is always ready.
        context.invoke_with_priority(glib::Priority::DEFAULT, move || {
            if let Some(m) = model.upgrade() {
                match to {
                    To::Cell(id) => m.thumb_done(id, request, result),
                    To::Viewer { full } => m.viewer_image_done(request, full, result),
                }
            }
        });
    }
}

mod model_imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::GridModel)]
    pub struct GridModel {
        /// The accessible label of the viewer picture, empty when the viewer is closed. It changes last, after each
        /// other value of the viewer: the glue copies the viewer state when it changes.
        #[property(get)]
        pub viewer_label: RefCell<String>,
        /// The text of the last toast. Each new toast notifies, also with the same text.
        #[property(get)]
        pub toast: RefCell<String>,
        /// The items of the last trash: the Undo button of the toast restores them.
        pub undo: RefCell<Vec<i64>>,
        pub viewer: RefCell<Viewer>,
        pub viewer_stops: RefCell<Vec<Box<dyn FnOnce()>>>,
        pub grid: RefCell<Grid>,
        pub live: RefCell<HashMap<u32, glib::WeakRef<super::GridItem>>>,
        pub source: RefCell<Option<Rc<dyn Source>>>,
        pub stops: RefCell<HashMap<i64, Box<dyn FnOnce()>>>,
        pub planned: Cell<bool>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GridModel {
        const NAME: &'static str = "VerniciaGridModel";
        type Type = super::GridModel;
        type Interfaces = (gio::ListModel,);
    }

    #[glib::derived_properties]
    impl ObjectImpl for GridModel {}

    impl ListModelImpl for GridModel {
        fn item_type(&self) -> glib::Type {
            super::GridItem::static_type()
        }
        fn n_items(&self) -> u32 {
            self.grid.borrow().len() as u32
        }
        fn item(&self, pos: u32) -> Option<glib::Object> {
            self.obj().item_at(pos).map(Cast::upcast)
        }
    }
}

glib::wrapper! {
    /// The list model of the grid view. Only the cells that the grid view asks for exist as objects.
    pub struct GridModel(ObjectSubclass<model_imp::GridModel>) @implements gio::ListModel;
}

impl GridModel {
    pub fn new(entries: Vec<Entry>, source: Rc<dyn Source>) -> Self {
        let m: Self = glib::Object::new();
        *m.imp().grid.borrow_mut() = Grid::new(entries);
        *m.imp().source.borrow_mut() = Some(source);
        m
    }

    /// The cell at `pos`. A live cell object is shared, so a later result reaches the cell on screen.
    pub fn item_at(&self, pos: u32) -> Option<GridItem> {
        if pos as usize >= self.imp().grid.borrow().len() {
            return None;
        }
        if let Some(item) = self.imp().live.borrow().get(&pos).and_then(|w| w.upgrade()) {
            return Some(item);
        }
        let item: GridItem = glib::Object::builder().property("position", pos).build();
        self.refresh(&item);
        let mut live = self.imp().live.borrow_mut();
        // Drop the entries of cells that are gone, so the map stays as small as the cells on screen.
        if live.len() > 4096 {
            live.retain(|_, w| w.upgrade().is_some());
        }
        live.insert(pos, item.downgrade());
        Some(item)
    }

    /// The glue gives what the grid view shows after each layout and each scroll. The pages and the thumbnails of the
    /// cells in view and of the prefetch rows load. A thumbnail request out of the prefetch rows stops.
    pub fn set_view(&self, view: &View) {
        if self.imp().grid.borrow_mut().set_view(view) {
            self.schedule();
        }
    }

    /// Runs [`GridModel::plan_now`] once when the main context is idle: a layout can give the view more than once.
    fn schedule(&self) {
        if self.imp().planned.replace(true) {
            return;
        }
        let weak = self.downgrade();
        glib::MainContext::ref_thread_default().spawn_local(async move {
            if let Some(m) = weak.upgrade() {
                m.plan_now();
            }
        });
    }

    /// Runs the plan of [`Grid::plan`] through the source.
    pub fn plan_now(&self) {
        self.imp().planned.set(false);
        let plan = self.imp().grid.borrow_mut().plan();
        let Some(source) = self.imp().source.borrow().clone() else {
            return;
        };
        for id in plan.cancels {
            // The borrow ends before the call: a stop can call the model.
            let stop = self.imp().stops.borrow_mut().remove(&id);
            if let Some(stop) = stop {
                stop();
            }
        }
        for (page, ids) in plan.pages {
            source.rows(self, page, ids);
        }
        for (id, _, file, request) in plan.requests {
            let reply = ThumbReply::new(self, To::Cell(id), request);
            let stop = source.thumb(&file, plan.cover, reply);
            // A source can give the result during the call (for example `Closed` of a closed cache). Then the
            // request is done, and its stop must not stay: a later cancel would stop nothing that runs.
            if self.imp().grid.borrow().running(id, request) {
                self.imp().stops.borrow_mut().insert(id, stop);
            }
        }
    }

    /// The rows of `page` arrived on the UI thread, or the load failed (`None`). A failed page loads again at the
    /// next plan.
    pub fn page_loaded(&self, page: usize, rows: Option<Vec<Row>>) {
        let Some(rows) = rows else {
            self.imp().grid.borrow_mut().page_failed(page);
            return;
        };
        let range = {
            let mut g = self.imp().grid.borrow_mut();
            g.page_loaded(page, rows);
            g.page_range(page)
        };
        for pos in range {
            self.refresh_at(pos);
        }
        self.schedule();
    }

    /// A thumbnail result arrived on the UI thread. The stop of the item goes only with the result of its own
    /// request.
    pub fn thumb_done(&self, id: i64, request: u64, result: Result<Thumb, String>) {
        let changed = self.imp().grid.borrow_mut().thumb_done(id, request, result);
        let Some(changed) = changed else { return };
        self.imp().stops.borrow_mut().remove(&id);
        for pos in changed {
            self.refresh_at(pos);
        }
    }

    fn refresh_at(&self, pos: u32) {
        let item = self.imp().live.borrow().get(&pos).and_then(|w| w.upgrade());
        if let Some(item) = item {
            self.refresh(&item);
        }
    }

    /// Copies the state of the cell into `item`. The borrow of the grid ends before the notify, because a handler
    /// of the glue can call the model again.
    fn refresh(&self, item: &GridItem) {
        let pos = item.position();
        let (caption, label, stacked, burst, thumb) = {
            let mut g = self.imp().grid.borrow_mut();
            let row = g.row(pos).cloned();
            (
                g.caption(pos).unwrap_or_default(),
                g.label(pos),
                row.as_ref().is_some_and(|r| r.versions > 1),
                row.as_ref().is_some_and(|r| r.frames > 1),
                g.thumb(pos),
            )
        };
        item.set_state(caption, label, stacked, burst, thumb);
    }

    /// LIB-012: moves the items at `positions` (the selection of the grid) to the trash. While the viewer is open, it
    /// moves the item of the viewer.
    pub fn trash(&self, positions: &[u32]) {
        let ids: Vec<i64> = {
            let pos = self.imp().viewer.borrow().pos();
            let g = self.imp().grid.borrow();
            match pos {
                Some(p) => g.id(p).into_iter().collect(),
                None => positions.iter().filter_map(|&p| g.id(p)).collect(),
            }
        };
        let source = self.imp().source.borrow().clone();
        if let (false, Some(source)) = (ids.is_empty(), source) {
            source.trash(self, ids, false);
        }
    }

    /// The Undo button of the toast: restores the items of the last trash.
    pub fn undo_trash(&self) {
        let ids = self.imp().undo.take();
        let source = self.imp().source.borrow().clone();
        if let (false, Some(source)) = (ids.is_empty(), source) {
            source.trash(self, ids, true);
        }
    }

    /// True when the last toast has the Undo button: the trash moved at least one item.
    pub fn toast_has_undo(&self) -> bool {
        !self.imp().undo.borrow().is_empty()
    }

    /// The result of a trash or a restore arrived on the UI thread, with the new grid order (`None` when its read
    /// failed). The grid shows the new order, and the toast tells the result.
    pub fn trash_done(
        &self,
        restore: bool,
        moved: Result<Moved, String>,
        entries: Option<Vec<Entry>>,
    ) {
        if let Some(entries) = entries {
            self.reload(entries);
        }
        let undo = match (&moved, restore) {
            (Ok(m), false) => m.done.clone(),
            _ => Vec::new(),
        };
        *self.imp().undo.borrow_mut() = undo;
        *self.imp().toast.borrow_mut() = trash_text(restore, &moved);
        self.notify_toast();
    }

    /// Shows the new grid order `entries`. The grid view gets one change of all items, and each cell loads again. The
    /// decoded thumbnails stay, so a cell that keeps its item shows its thumbnail at once. An open viewer closes,
    /// because its position can have another item now.
    pub fn reload(&self, entries: Vec<Entry>) {
        let old = self.n_items();
        let running = self.imp().grid.borrow_mut().reload(entries);
        for id in running {
            // The borrow ends before the call: a stop can call the model.
            let stop = self.imp().stops.borrow_mut().remove(&id);
            if let Some(stop) = stop {
                stop();
            }
        }
        self.imp().live.borrow_mut().clear();
        if self.viewer_open() {
            self.viewer_action(Action::Close, (0.0, 0.0));
        }
        self.items_changed(0, old, self.n_items());
        // A new order with the same count changes no scroll position, so the glue can give no new view.
        self.schedule();
    }

    /// VIEW-020: opens the viewer on the item at `pos`.
    pub fn open_viewer(&self, pos: u32) {
        let len = self.n_items();
        let r = self.imp().viewer.borrow_mut().open(pos, len);
        self.load_viewer(r);
    }

    /// Runs a viewer action. `view` is the size of the view of the picture, for the zoom. Next and previous do nothing
    /// at the ends.
    pub fn viewer_action(&self, action: Action, view: (f64, f64)) {
        let len = self.n_items();
        match action {
            Action::Next | Action::Previous => {
                let delta = if action == Action::Next { 1 } else { -1 };
                let r = self.imp().viewer.borrow_mut().step(delta, len);
                if r.is_some() {
                    self.load_viewer(r);
                }
            }
            Action::Close => {
                self.imp().viewer.borrow_mut().close();
                self.load_viewer(None);
            }
            Action::ZoomIn | Action::ZoomOut | Action::ZoomFit => {
                let changed = self.imp().viewer.borrow_mut().zoom_act(action, view);
                if changed {
                    self.viewer_changed();
                }
            }
        }
    }

    /// A scroll of `dy` steps over the picture. With Ctrl it zooms. Returns `true` when the scroll ends here: each
    /// Ctrl+scroll, also at the largest zoom and at the fit, so that it never moves the picture. A scroll without Ctrl
    /// goes on to the scrolled view.
    pub fn viewer_scroll(&self, dy: f64, ctrl: bool, view: (f64, f64)) -> bool {
        if ctrl && self.imp().viewer.borrow_mut().zoom_scroll(dy, view) {
            self.viewer_changed();
        }
        ctrl
    }

    pub fn viewer_open(&self) -> bool {
        self.imp().viewer.borrow().is_open()
    }

    /// The viewer actions are on only while the viewer is open: the arrow keys, Escape and the zoom keys of the grid
    /// keep their work.
    pub fn viewer_actions_enabled(&self) -> bool {
        self.viewer_open()
    }

    /// The size of the picture in the view `view`: `None` at the fit (VIEW-020).
    pub fn viewer_zoom_size(&self, view: (f64, f64)) -> Option<(f64, f64)> {
        let v = self.imp().viewer.borrow();
        let image = v.image().map(|t| (t.width, t.height))?;
        v.zoom().size(view, image)
    }

    /// True when a drag pans the picture.
    pub fn viewer_pans(&self) -> bool {
        self.imp().viewer.borrow().zoom().pans()
    }

    /// The scroll value of one axis that keeps the zoom center in the middle ([`crate::viewer::Zoom::value`]).
    pub fn viewer_scroll_value(&self, axis: usize, upper: f64, page: f64) -> f64 {
        self.imp().viewer.borrow().zoom().value(axis, upper, page)
    }

    /// The view of the picture moved on one axis ([`crate::viewer::Zoom::moved`]).
    pub fn viewer_moved(&self, axis: usize, value: f64, upper: f64, page: f64) {
        self.imp()
            .viewer
            .borrow_mut()
            .zoom_moved(axis, value, upper, page);
    }

    /// The image of the viewer: the thumbnail or the full image.
    pub fn viewer_image(&self) -> Option<Thumb> {
        self.imp().viewer.borrow().image().cloned()
    }

    /// The number of the image of the viewer ([`crate::viewer::Viewer::image_generation`]).
    pub fn viewer_image_generation(&self) -> u64 {
        self.imp().viewer.borrow().image_generation()
    }

    /// The text of the metadata panel (VIEW-022): one line for each value.
    pub fn viewer_panel(&self) -> String {
        let lines = self.imp().viewer.borrow().panel();
        lines
            .iter()
            .map(|(k, v)| format!("{k}: {v}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Stops the requests of the old item, then starts the new request `request`: the grid thumbnail at once when
    /// the grid has it, and the details. `None`: the viewer closed.
    fn load_viewer(&self, request: Option<u64>) {
        let stops: Vec<_> = self.imp().viewer_stops.borrow_mut().drain(..).collect();
        for stop in stops {
            stop();
        }
        let source = self.imp().source.borrow().clone();
        if let (Some(r), Some(source)) = (request, source) {
            let (id, thumb) = {
                let pos = self.imp().viewer.borrow().pos().unwrap_or_default();
                let mut g = self.imp().grid.borrow_mut();
                (g.id(pos), g.thumb(pos))
            };
            if let Some(t) = thumb {
                self.imp().viewer.borrow_mut().image_done(r, false, Ok(t));
            }
            if let Some(id) = id {
                source.details(self, r, id);
            }
        }
        self.viewer_changed();
    }

    /// The details of the viewer request `request` arrived on the UI thread. The large thumbnail (when the
    /// viewer has none) and the full image start.
    pub fn details_done(&self, request: u64, details: Option<Details>) {
        let file = details.as_ref().map(|d| d.file.clone());
        if !self
            .imp()
            .viewer
            .borrow_mut()
            .details_done(request, details)
        {
            return;
        }
        let source = self.imp().source.borrow().clone();
        match (file, source) {
            (Some(Some(file)), Some(source)) => {
                // The thumbnail of the grid has only the pixels of a cell.
                let large = |t: &Thumb| t.width.max(t.height) >= thumbs::THUMB_EDGE;
                let has_image = self.imp().viewer.borrow().image().is_some_and(large);
                let mut stops = Vec::new();
                if !has_image {
                    let reply = ThumbReply::new(self, To::Viewer { full: false }, request);
                    stops.push(source.thumb(&file, thumbs::THUMB_EDGE, reply));
                }
                let reply = ThumbReply::new(self, To::Viewer { full: true }, request);
                stops.push(source.full(&file, reply));
                self.imp().viewer_stops.borrow_mut().extend(stops);
            }
            (Some(None), _) => {
                self.imp().viewer.borrow_mut().image_done(
                    request,
                    true,
                    Err("the file is not available".into()),
                );
            }
            _ => {}
        }
        self.viewer_changed();
    }

    /// An image of the viewer request `request` arrived on the UI thread.
    pub fn viewer_image_done(&self, request: u64, full: bool, result: Result<Thumb, String>) {
        let changed = self
            .imp()
            .viewer
            .borrow_mut()
            .image_done(request, full, result);
        if changed {
            self.viewer_changed();
        }
    }

    fn viewer_changed(&self) {
        let label = self.imp().viewer.borrow().label();
        *self.imp().viewer_label.borrow_mut() = label;
        self.notify_viewer_label();
    }

    /// Stops each running request and closes the viewer: the library closes. The viewer notifies its change, so the
    /// glue turns the viewer actions off and drops the picture.
    pub fn stop(&self) {
        let stops: Vec<_> = self.imp().stops.borrow_mut().drain().collect();
        for (_, stop) in stops {
            stop();
        }
        self.imp().source.borrow_mut().take();
        let open = self.viewer_open();
        if open {
            self.imp().viewer.borrow_mut().close();
        }
        // Stops the viewer requests. A closed viewer notifies only when it was open.
        let stops: Vec<_> = self.imp().viewer_stops.borrow_mut().drain(..).collect();
        for stop in stops {
            stop();
        }
        if open {
            self.viewer_changed();
        }
    }
}

mod item_imp {
    use super::*;

    #[derive(Default, glib::Properties)]
    #[properties(wrapper_type = super::GridItem)]
    pub struct GridItem {
        /// The index in the grid order.
        #[property(get, construct_only)]
        pub position: Cell<u32>,
        /// The date of the first cell of a day, else empty (VIEW-001).
        #[property(get)]
        pub caption: RefCell<String>,
        /// The accessible label. It changes last, after each other value: the glue copies the values when it changes.
        #[property(get)]
        pub label: RefCell<String>,
        /// The item has more than one version (VIEW-003).
        #[property(get)]
        pub stacked: Cell<bool>,
        /// The item is the cover of a burst set (LIB-046).
        #[property(get)]
        pub burst: Cell<bool>,
        pub thumb: RefCell<Option<Thumb>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for GridItem {
        const NAME: &'static str = "VerniciaGridItem";
        type Type = super::GridItem;
    }

    #[glib::derived_properties]
    impl ObjectImpl for GridItem {}
}

glib::wrapper! {
    /// One cell of the grid.
    pub struct GridItem(ObjectSubclass<item_imp::GridItem>);
}

impl GridItem {
    /// The decoded thumbnail, `None` while the cell shows a placeholder.
    pub fn thumb(&self) -> Option<Thumb> {
        self.imp().thumb.borrow().clone()
    }

    fn set_state(
        &self,
        caption: String,
        label: String,
        stacked: bool,
        burst: bool,
        thumb: Option<Thumb>,
    ) {
        let imp = self.imp();
        *imp.caption.borrow_mut() = caption;
        imp.stacked.set(stacked);
        imp.burst.set(burst);
        *imp.thumb.borrow_mut() = thumb;
        *imp.label.borrow_mut() = label;
        // The label goes last: the glue copies all values when it changes.
        self.notify_caption();
        self.notify_stacked();
        self.notify_burst();
        self.notify_label();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    const DAY: i64 = 86_400;

    fn entries(n: usize) -> Vec<Entry> {
        // Two items each day, newest first.
        (0..n)
            .map(|i| Entry {
                id: 1000 + i as i64,
                capture_ts: 20_000 * DAY - (i as i64 / 2) * DAY,
            })
            .collect()
    }

    fn row(id: i64, versions: u32, frames: u32) -> Row {
        Row {
            id,
            video: false,
            versions,
            frames,
            file: Some(FileRef {
                rel_path: PathBuf::from(format!("{id}.jpg")),
                sha256: [0; 32],
                size: 1,
                mtime_ns: 0,
            }),
        }
    }

    fn thumb(bytes: usize) -> Thumb {
        Thumb {
            width: 1,
            height: 1,
            pixels: glib::Bytes::from_owned(vec![0u8; bytes]),
        }
    }

    /// A view of `columns` cells in each row, at the row `first`, with `rows` rows in view. A cell is 100 x 100.
    fn view(len: usize, columns: usize, first: usize, rows: usize) -> View {
        View {
            width: columns as i32 * 100,
            cell: 100,
            value: first as f64 * 100.0,
            page: rows as f64 * 100.0,
            upper: len.div_ceil(columns) as f64 * 100.0,
            scale: 1,
        }
    }

    fn load(g: &mut Grid, plan: &Plan) {
        for (page, ids) in &plan.pages {
            g.page_loaded(*page, ids.iter().map(|&id| row(id, 1, 0)).collect());
        }
    }

    /// VIEW-001: the first cell of each day has the date, the second has none.
    #[test]
    fn captions_mark_the_first_cell_of_each_day() {
        let g = Grid::new(entries(5));
        assert_eq!(g.caption(0).as_deref(), Some("2024-10-04"));
        assert_eq!(g.caption(1), None);
        assert_eq!(g.caption(2).as_deref(), Some("2024-10-03"));
        assert_eq!(g.caption(3), None);
        assert_eq!(g.caption(5), None);
    }

    /// The pages of the cells in view and of the prefetch rows load once. No cell in view loads nothing: the
    /// model never reads the full table.
    #[test]
    fn pages_load_around_the_view_only() {
        let mut g = Grid::new(entries(500_000));
        assert_eq!(g.plan(), Plan::default());
        g.set_view(&view(500_000, 5, 200, 1));
        let p = g.plan();
        // 1000 - 15 to 1004 + 15 is page 7 (896 to 1023), and one page on each side.
        assert_eq!(p.pages.iter().map(|p| p.0).collect::<Vec<_>>(), [6, 7, 8]);
        assert_eq!(p.pages[1].1.len(), PAGE);
        assert_eq!(p.pages[1].1[0], 1000 + 7 * PAGE as i64);
        assert!(
            g.plan().pages.is_empty(),
            "a running load is not asked again"
        );
        g.set_view(&view(500_000, 5, 200, 5));
        let p = g.plan();
        assert_eq!(p.pages.iter().map(|p| p.0).collect::<Vec<_>>(), [9]);
        g.page_loaded(7, vec![]);
        for page in 100..200 {
            g.page_loaded(page, vec![]);
        }
        assert!(g.pages.len() <= MAX_PAGES);
        assert!(g.pages.contains_key(&7), "the page in view stays");
    }

    /// VIEW-011: the cells in view get their thumbnail first, then the 3 prefetch rows. A cell that leaves the
    /// view and the prefetch rows stops its request. A thumbnail that the grid has is not asked again.
    #[test]
    fn thumbnails_for_the_view_and_the_prefetch_rows() {
        let mut g = Grid::new(entries(1000));
        g.set_view(&view(1000, 4, 25, 2));
        let p = g.plan();
        load(&mut g, &p);
        let p = g.plan();
        let req = |p: &Plan, id: i64| p.requests.iter().find(|r| r.0 == id).expect("a request").3;
        let first = req(&p, 1100);
        let pos: Vec<u32> = p.requests.iter().map(|r| r.1).collect();
        assert_eq!(&pos[..8], &(100..108).collect::<Vec<_>>()[..]);
        let mut rest = pos[8..].to_vec();
        rest.sort_unstable();
        assert_eq!(rest, (88..100).chain(108..120).collect::<Vec<_>>());
        assert!(
            g.plan().requests.is_empty(),
            "a running request is not asked again"
        );
        assert_eq!(g.thumb_done(1100, first, Ok(thumb(4))), Some(vec![100]));
        g.set_view(&view(1000, 4, 150, 1));
        let p = g.plan();
        let mut cancels = p.cancels.clone();
        cancels.sort_unstable();
        let want: Vec<i64> = (88..120).filter(|&p| p != 100).map(|p| 1000 + p).collect();
        assert_eq!(cancels, want);
        // Back in view: the finished thumbnail is not asked again, the stopped ones are.
        g.set_view(&view(1000, 4, 25, 1));
        // The page is still in memory: the first plan has the requests.
        let p = g.plan();
        assert!(p.pages.is_empty());
        assert!(!p.requests.iter().any(|r| r.0 == 1100));
        assert!(p.requests.iter().any(|r| r.0 == 1101));
        let r = req(&p, 1101);
        assert_eq!(g.thumb_done(1101, r, Err("bad".into())), Some(vec![101]));
        assert!(g.label(101).ends_with("no thumbnail: bad"));
    }

    /// The result of a stopped request does not count: its error is often the stop. It does not end the newer
    /// request of the same item. Control: the result of the newer request counts.
    #[test]
    fn a_stale_result_changes_nothing() {
        let mut g = Grid::new(entries(1000));
        g.set_view(&view(1000, 4, 25, 1));
        let p = g.plan();
        load(&mut g, &p);
        let old = g.plan().requests.iter().find(|r| r.0 == 1100).unwrap().3;
        g.set_view(&view(1000, 4, 150, 1));
        assert!(g.plan().cancels.contains(&1100));
        g.set_view(&view(1000, 4, 25, 1));
        let new = g.plan().requests.iter().find(|r| r.0 == 1100).unwrap().3;
        assert_ne!(old, new);
        assert_eq!(g.thumb_done(1100, old, Err("stopped".into())), None);
        assert!(g.label(100).ends_with("loading"), "{}", g.label(100));
        assert!(g.plan().requests.is_empty(), "the newer request still runs");
        assert_eq!(g.thumb_done(1100, new, Ok(thumb(4))), Some(vec![100]));
        assert!(g.thumb(100).is_some());
    }

    /// A failed page load is not stored: the next plan asks for the page again. Control: a loaded page is not
    /// asked again.
    #[test]
    fn a_failed_page_loads_again() {
        let mut g = Grid::new(entries(100));
        g.set_view(&view(100, 4, 0, 1));
        assert_eq!(g.plan().pages.len(), 1);
        g.page_failed(0);
        let p = g.plan();
        assert_eq!(p.pages.iter().map(|p| p.0).collect::<Vec<_>>(), [0]);
        load(&mut g, &p);
        assert!(g.plan().pages.is_empty());
    }

    /// The column count comes from the widths. A width of 0 (no layout yet) gives none.
    #[test]
    fn columns_from_the_widths() {
        assert_eq!(columns(1000, 200), Some(5));
        assert_eq!(columns(1099, 200), Some(5));
        assert_eq!(columns(100, 200), Some(1));
        assert_eq!(columns(1000, 0), None);
        assert_eq!(columns(0, 200), None);
    }

    /// Each kind of cache error has a reason for the owner.
    #[test]
    fn each_cache_error_has_a_reason() {
        use thumbs::Kind as K;
        for k in [
            K::Source,
            K::Stale,
            K::Helper,
            K::TooLarge,
            K::Failed,
            K::Crash,
            K::Unavailable,
            K::Unsafe,
            K::Io,
            K::Closed,
        ] {
            assert!(thumb_reason(k).len() > 10, "{k:?}");
        }
        assert_eq!(thumb_reason(K::Stale), "the file changed outside vernicia");
        // The grid does not try a failed cell again until the library opens again.
        assert!(!thumb_reason(K::Crash).contains("later"));
    }

    /// VIEW-003 and LIB-046: the label names the stack and the burst. The state of the thumbnail ends it.
    #[test]
    fn labels_have_the_marks_and_the_state() {
        let mut g = Grid::new(entries(3));
        assert_eq!(g.label(0), "Photo, 2024-10-04, loading");
        g.page_loaded(
            0,
            vec![
                row(1000, 2, 0),
                row(1001, 1, 4),
                Row {
                    file: None,
                    ..row(1002, 1, 0)
                },
            ],
        );
        assert_eq!(
            g.label(0),
            "Photo, 2024-10-04, stack of 2 versions, loading"
        );
        assert_eq!(g.label(1), "Photo, 2024-10-04, burst of 4 frames, loading");
        assert!(
            g.label(2)
                .ends_with("no thumbnail: the file is not available")
        );
        g.set_view(&view(3, 3, 0, 1));
        let r = g.plan().requests.iter().find(|r| r.0 == 1001).unwrap().3;
        g.thumb_done(1001, r, Ok(thumb(4)));
        assert_eq!(g.label(1), "Photo, 2024-10-04, burst of 4 frames");
        assert_eq!(g.label(9), "");
    }

    /// PERF-006: the store never holds more than `THUMB_BYTES`. The thumbnail farthest from the view goes first, and
    /// the store names its cell.
    #[test]
    fn the_thumbnail_memory_is_bounded() {
        let mut l = Store::default();
        let (one, view) = (
            THUMB_BYTES / 4,
            Near {
                view: 10..12,
                up: false,
            },
        );
        let new = |pos, bytes| Stored {
            thumb: thumb(bytes),
            pos,
            cover: 1,
        };
        for (id, pos) in [(0, 9), (1, 10), (2, 15), (3, 11)] {
            assert!(l.put(id, new(pos, one), &view).is_empty());
        }
        assert_eq!(l.put(4, new(12, one), &view), [15], "the cell of item 2");
        assert!(l.get(2, 15).is_none() && l.get(0, 9).is_some());
        // The new position of item 0 counts, and the new thumbnail can be the farthest.
        assert_eq!(l.put(5, new(20, one), &view), [20]);
        assert_eq!(l.bytes, THUMB_BYTES);
        l.put(4, new(12, one / 2), &view);
        assert_eq!(l.bytes, one * 3 + one / 2, "it replaces the old one");
    }

    /// The requests ask for the pixels of a cell. A larger scale factor asks again for each cell, and the old
    /// thumbnail shows until the new one comes. A cell that is a little wider asks for nothing. A smaller scale factor keeps the thumbnails. No request asks for more
    /// than the cached thumbnail has.
    #[test]
    fn the_scale_factor_asks_for_more_pixels() {
        let mut g = Grid::new(entries(40));
        let at = |scale| View {
            scale,
            ..view(40, 10, 0, 4)
        };
        g.set_view(&at(1));
        let p = g.plan();
        load(&mut g, &p);
        let p = g.plan();
        assert_eq!((p.cover, p.requests.len()), (128, 40));
        // The half of the results is there at the change.
        for (id, _, _, request) in &p.requests[..20] {
            g.thumb_done(*id, *request, Ok(thumb(4)));
        }
        assert!(!g.set_view(&View {
            width: 1099,
            ..at(1)
        }));
        assert!(g.set_view(&at(2)));
        let p = g.plan();
        assert_eq!((p.cover, p.requests.len(), p.cancels.len()), (224, 40, 20));
        assert!(g.thumb(0).is_some(), "the old thumbnail shows");
        answer(&mut g, &p, 16);
        assert_eq!(g.thumb(0).unwrap().pixels.len(), 16);
        assert_eq!(g.plan().requests, []);
        assert!(g.set_view(&at(1)));
        assert_eq!(g.plan().requests, [], "the larger ones stay");
        g.set_view(&at(9));
        assert_eq!(g.plan().cover, thumbs::THUMB_EDGE);
    }

    /// Gives the thumbnail of each request of `plan`, with `bytes` bytes.
    fn answer(g: &mut Grid, plan: &Plan, bytes: usize) {
        for (id, _, _, request) in &plan.requests {
            g.thumb_done(*id, *request, Ok(thumb(bytes)));
        }
    }

    /// The positions that have pixels or a running request.
    fn pixels(g: &Grid) -> HashSet<usize> {
        (0..g.len())
            .filter(|&p| {
                let id = g.entries[p].id;
                g.thumbs.map.contains_key(&id) || g.inflight.contains_key(&id)
            })
            .collect()
    }

    /// VIEW-011: the requests follow the scroll position: a fast scroll, a jump with the scrollbar and a resize ask
    /// only for the cells in view and the prefetch rows. The requests of the old view stop.
    #[test]
    fn the_requests_follow_the_scroll_position() {
        const LEN: usize = 10_000;
        let mut g = Grid::new(entries(LEN));
        let plan_at = |g: &mut Grid, v: View| {
            assert!(g.set_view(&v));
            assert!(!g.set_view(&v), "the same view changes nothing");
            let p = g.plan();
            load(g, &p);
            g.plan()
        };
        let running = |g: &Grid| {
            let mut v: Vec<u32> = g.inflight.values().map(|&(p, ..)| p).collect();
            v.sort_unstable();
            v
        };
        plan_at(&mut g, view(LEN, 10, 0, 8));
        assert_eq!(running(&g), (0..160).collect::<Vec<_>>());
        // A fast scroll: half a row in view at each end counts as a row in view.
        let mut v = view(LEN, 10, 5, 8);
        v.value += 50.0;
        plan_at(&mut g, v);
        assert_eq!(running(&g), (20..230).collect::<Vec<_>>());
        // A jump down, then a jump up: one more view loads ahead, and 3 rows behind.
        plan_at(&mut g, view(LEN, 10, 900, 8));
        assert_eq!(running(&g), (8970..9160).collect::<Vec<_>>());
        plan_at(&mut g, view(LEN, 10, 500, 8));
        assert_eq!(running(&g), (4920..5110).collect::<Vec<_>>());
        // A resize to fewer columns, then the end of the library.
        plan_at(&mut g, view(LEN, 7, 1000, 8));
        assert_eq!(running(&g), (6979..7112).collect::<Vec<_>>());
        plan_at(&mut g, view(LEN, 7, LEN.div_ceil(7) - 8, 8));
        assert_eq!(running(&g).last(), Some(&(LEN as u32 - 1)));
        // No layout yet.
        assert!(!g.set_view(&View::default()));
    }

    /// PERF-006: with large thumbnails, the view gets its pixels first and the total stays in the limit. The rows that
    /// have no room get no request, so the plan does not ask for the same thumbnails again and again.
    #[test]
    fn large_thumbnails_keep_the_view_and_the_limit() {
        const LEN: usize = 10_000;
        let one = THUMB_BYTES / 100;
        let mut g = Grid::new(entries(LEN));
        for first in [0, 40, 43, 600] {
            let v = view(LEN, 10, first, 8);
            g.set_view(&v);
            let p = g.plan();
            load(&mut g, &p);
            for _ in 0..3 {
                let p = g.plan();
                answer(&mut g, &p, one);
                assert!(g.thumbs.bytes <= THUMB_BYTES);
            }
            let have = pixels(&g);
            for p in first * 10..first * 10 + 80 {
                assert!(have.contains(&p), "no pixels in view at {p}");
            }
            assert_eq!(g.plan().requests, [], "at row {first}");
        }
    }

    #[test]
    fn selection_texts() {
        assert_eq!(selection_text(0), "No items selected");
        assert_eq!(selection_text(1), "1 item selected");
        assert_eq!(selection_text(10), "10 items selected");
    }

    /// The source of the model test: it records each call.
    #[derive(Default)]
    struct Fake {
        pages: RefCell<Vec<usize>>,
        thumbs: RefCell<Vec<PathBuf>>,
        stopped: Rc<RefCell<Vec<PathBuf>>>,
        threads: RefCell<Vec<std::thread::JoinHandle<()>>>,
    }

    impl Source for Fake {
        fn rows(&self, _: &GridModel, page: usize, _: Vec<i64>) {
            self.pages.borrow_mut().push(page);
        }
        fn thumb(&self, file: &FileRef, _: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
            self.thumbs.borrow_mut().push(file.rel_path.clone());
            let (stopped, path) = (self.stopped.clone(), file.rel_path.clone());
            // A result from another thread reaches the model on its main context.
            let t = std::thread::spawn(move || reply.send(Ok(thumb(16))));
            self.threads.borrow_mut().push(t);
            Box::new(move || stopped.borrow_mut().push(path))
        }
    }

    /// VIEW-011, PERF-006: the results come before the redraw of GTK (`GDK_PRIORITY_REDRAW`, 120). A redraw that is
    /// always ready, as in a scroll on a busy UI thread, does not hold the decoded thumbnails in the main context.
    #[test]
    fn a_busy_redraw_does_not_hold_the_results() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let redraw = glib::idle_source_new(None, glib::Priority::from(120), || {
                glib::ControlFlow::Continue
            });
            redraw.attach(Some(&ctx));
            let fake = Rc::new(Fake::default());
            let m = GridModel::new(entries(300), fake.clone());
            let item = m.item_at(10).unwrap();
            m.set_view(&view(300, 4, 2, 1));
            m.page_loaded(0, Some((1000..1128).map(|id| row(id, 1, 0)).collect()));
            // The first iteration runs the plan, which has the default priority.
            ctx.iteration(false);
            let threads: Vec<_> = fake.threads.borrow_mut().drain(..).collect();
            assert!(!threads.is_empty(), "the plan asks for thumbnails");
            let results = threads.len();
            for t in threads {
                t.join().unwrap();
            }
            // Each iteration runs at least one of the waiting results.
            for _ in 0..results {
                ctx.iteration(false);
            }
            assert!(item.thumb().is_some(), "the result waits for the redraw");
            redraw.destroy();
        })
        .unwrap();
    }

    /// The model runs the plan through the source, and a result from another thread reaches the live cell.
    #[test]
    fn the_model_runs_the_plan_and_updates_the_cell() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(Fake::default());
            let m = GridModel::new(entries(300), fake.clone());
            assert_eq!(m.n_items(), 300);
            let item = m.item_at(10).unwrap();
            assert_eq!(m.item(10).unwrap(), item.clone().upcast::<glib::Object>());
            assert!(m.item_at(300).is_none());
            let labels = Rc::new(Cell::new(0));
            let l = labels.clone();
            item.connect_label_notify(move |_| l.set(l.get() + 1));
            m.set_view(&view(300, 4, 2, 1));
            while ctx.iteration(false) {}
            assert_eq!(*fake.pages.borrow(), [0, 1]);
            assert!(item.thumb().is_none());
            m.page_loaded(0, Some((1000..1128).map(|id| row(id, 1, 0)).collect()));
            while ctx.iteration(false) {}
            assert!(fake.thumbs.borrow().contains(&PathBuf::from("1010.jpg")));
            let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while item.thumb().is_none() {
                assert!(std::time::Instant::now() < end, "no thumbnail");
                ctx.iteration(true);
            }
            assert_eq!(item.label(), "Photo, 2024-09-29");
            assert!(labels.get() >= 2);
            m.stop();
            // No thread keeps the last reference of the context: the drop of a pending local task on another
            // thread panics.
            for t in fake.threads.take() {
                t.join().unwrap();
            }
            while ctx.iteration(false) {}
        })
        .unwrap();
    }

    /// A reload after an import: the list model tells the view of the new count, the running requests stop and the
    /// cells load their pages again. The thumbnail of an item stays with the item at its new position.
    #[test]
    fn a_reload_gives_the_new_order() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(Fake::default());
            let m = GridModel::new(entries(2), fake.clone());
            let changes = Rc::new(RefCell::new(Vec::new()));
            let c = changes.clone();
            m.connect_items_changed(move |_, pos, removed, added| {
                c.borrow_mut().push((pos, removed, added))
            });
            m.imp().grid.borrow_mut().thumbs.put(
                1001,
                Stored {
                    thumb: thumb(16),
                    pos: 1,
                    cover: thumbs::THUMB_EDGE,
                },
                &Near::default(),
            );
            m.set_view(&view(2, 4, 0, 1));
            m.page_loaded(0, Some(vec![row(1000, 1, 0), row(1001, 1, 0)]));
            m.plan_now();
            assert_eq!(*fake.thumbs.borrow(), [PathBuf::from("1000.jpg")]);
            // A new item before the two old ones.
            let mut new = vec![Entry {
                id: 999,
                capture_ts: 20_001 * DAY,
            }];
            new.extend(entries(2));
            m.reload(new);
            assert_eq!(*changes.borrow(), [(0, 2, 3)]);
            assert_eq!(m.n_items(), 3);
            assert_eq!(*fake.stopped.borrow(), [PathBuf::from("1000.jpg")]);
            assert_eq!(m.imp().grid.borrow().id(0), Some(999));
            assert!(
                m.imp().grid.borrow_mut().thumb(2).is_some(),
                "the thumbnail of 1001 stays"
            );
            fake.pages.borrow_mut().clear();
            m.plan_now();
            assert_eq!(*fake.pages.borrow(), [0], "the page loads again");
            m.stop();
            for t in fake.threads.take() {
                t.join().unwrap();
            }
            while ctx.iteration(false) {}
        })
        .unwrap();
    }

    /// PERF-006: a cell whose thumbnail went for the memory limit drops its pixels, also while the cell lives. Thus all
    /// cells together never hold more than the store. Control: the cell had the pixels before.
    #[test]
    fn a_live_cell_drops_the_pixels_that_the_store_drops() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let m = GridModel::new(entries(300), Rc::new(Reentrant));
            let items: Vec<_> = (0..30).map(|p| m.item_at(p).unwrap()).collect();
            m.set_view(&view(300, 10, 0, 1));
            m.page_loaded(0, Some((1000..1128).map(|id| row(id, 1, 0)).collect()));
            m.plan_now();
            let one = THUMB_BYTES / 20;
            // The farthest first: each new thumbnail pushes out a farther one.
            for (i, item) in items.iter().enumerate().rev() {
                let id = 1000 + i as i64;
                let request = m.imp().grid.borrow().inflight[&id].1;
                m.thumb_done(id, request, Ok(thumb(one)));
                assert!(item.thumb().is_some());
                let held: usize = items
                    .iter()
                    .filter_map(|i| i.thumb())
                    .map(|t| t.pixels.len())
                    .sum();
                assert!(held <= THUMB_BYTES, "{held} bytes in the cells");
            }
            let left = items.iter().filter(|i| i.thumb().is_some()).count();
            assert_eq!(left, 20);
            assert!(items[29].thumb().is_none() && items[29].label().ends_with("loading"));
            assert!(items[0].thumb().is_some());
            m.stop();
            while ctx.iteration(false) {}
        })
        .unwrap();
    }

    /// A source that gives each result during the call, as `Thumbs::request` does when the cache thread is gone.
    struct Sync;

    impl Source for Sync {
        fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
        fn thumb(&self, _: &FileRef, _: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
            reply.send(Err("closed".into()));
            Box::new(|| panic!("the stop of a finished request runs"))
        }
    }

    /// A result during the call leaves no stop: a later cancel does not run it. Control: the result reached the
    /// cell.
    #[test]
    fn a_result_during_the_call_leaves_no_stop() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let m = GridModel::new(entries(1000), Rc::new(Sync));
            let item = m.item_at(0).unwrap();
            m.set_view(&view(1000, 4, 0, 1));
            m.plan_now();
            m.page_loaded(0, Some((1000..1128).map(|id| row(id, 1, 0)).collect()));
            m.plan_now();
            assert!(
                item.label().ends_with("no thumbnail: closed"),
                "{}",
                item.label()
            );
            assert!(m.imp().stops.borrow().is_empty());
            m.set_view(&view(1000, 4, 225, 1));
            m.plan_now();
            while ctx.iteration(false) {}
        })
        .unwrap();
    }

    /// Each property that the glue reads gets a notify on a change, the label last.
    #[test]
    fn each_read_property_notifies() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let m = GridModel::new(entries(3), Rc::new(Reentrant));
            let item = m.item_at(0).unwrap();
            let seen = Rc::new(RefCell::new(Vec::new()));
            let s = seen.clone();
            item.connect_notify_local(None, move |_, p| s.borrow_mut().push(p.name().to_owned()));
            m.page_loaded(
                0,
                Some(vec![row(1000, 2, 3), row(1001, 1, 0), row(1002, 1, 0)]),
            );
            let seen = seen.borrow();
            for p in ["caption", "stacked", "burst", "label"] {
                assert!(seen.iter().any(|n| n == p), "no notify of {p}: {seen:?}");
            }
            assert_eq!(seen.last().map(String::as_str), Some("label"));
        })
        .unwrap();
    }

    /// A source whose stop calls the model, as a stop that gives its result at once can do.
    struct Reentrant;

    impl Source for Reentrant {
        fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
        fn thumb(&self, _: &FileRef, _: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
            Box::new(move || {
                if let Some(m) = reply.model.upgrade() {
                    m.imp().stops.borrow_mut().clear();
                }
            })
        }
    }

    /// The plan holds no borrow of the stops while a stop runs.
    #[test]
    fn a_stop_can_call_the_model() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let m = GridModel::new(entries(1000), Rc::new(Reentrant));
            m.set_view(&view(1000, 4, 0, 1));
            m.plan_now();
            m.page_loaded(0, Some((1000..1128).map(|id| row(id, 1, 0)).collect()));
            m.plan_now();
            assert!(!m.imp().stops.borrow().is_empty());
            m.set_view(&view(1000, 4, 225, 1));
            m.plan_now();
            m.stop();
            while ctx.iteration(false) {}
        })
        .unwrap();
    }

    /// A source for the viewer tests: it records each request and keeps each reply, so the test gives the results
    /// late and in any order.
    #[derive(Default)]
    struct ViewerFake {
        details: RefCell<Vec<(u64, i64)>>,
        replies: RefCell<Vec<(bool, PathBuf, ThumbReply)>>,
        stopped: Rc<Cell<usize>>,
    }

    impl Source for ViewerFake {
        fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
        fn thumb(&self, file: &FileRef, _: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
            self.replies
                .borrow_mut()
                .push((false, file.rel_path.clone(), reply));
            let s = self.stopped.clone();
            Box::new(move || s.set(s.get() + 1))
        }
        fn details(&self, _: &GridModel, request: u64, id: i64) {
            self.details.borrow_mut().push((request, id));
        }
        fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
            self.replies
                .borrow_mut()
                .push((true, file.rel_path.clone(), reply));
            let s = self.stopped.clone();
            Box::new(move || s.set(s.get() + 1))
        }
    }

    impl ViewerFake {
        fn request(&self, id: i64) -> u64 {
            let d = self.details.borrow();
            d.iter()
                .rev()
                .find(|d| d.1 == id)
                .expect("a details request")
                .0
        }

        /// Takes the reply of the request `full` of `path`.
        fn take(&self, full: bool, path: &str) -> ThumbReply {
            let mut r = self.replies.borrow_mut();
            let i = r
                .iter()
                .position(|(f, p, _)| *f == full && p == Path::new(path))
                .expect("a reply");
            r.remove(i).2
        }
    }

    fn details_of(id: i64) -> Details {
        Details {
            id,
            name: format!("{id}.jpg"),
            file: row(id, 1, 0).file,
            ..Details::default()
        }
    }

    /// VIEW-020, VIEW-021 and VIEW-023 on the model with a fake source: a fast Right, Right, Left. A late details
    /// result of an old item starts nothing. The full image before the thumbnail stays. A new item stops the requests
    /// of the old item, and a late result of the old item changes nothing. At the last item, Right gives no request.
    #[test]
    fn the_viewer_ignores_late_and_out_of_order_results() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(ViewerFake::default());
            let m = GridModel::new(entries(3), fake.clone());
            let view = (800.0, 600.0);
            m.open_viewer(0);
            m.viewer_action(Action::Next, view);
            m.viewer_action(Action::Next, view);
            m.viewer_action(Action::Next, view);
            let ids: Vec<i64> = fake.details.borrow().iter().map(|d| d.1).collect();
            assert_eq!(ids, [1000, 1001, 1002], "no request after the last item");
            let (r1, r2, r3) = (fake.request(1000), fake.request(1001), fake.request(1002));
            m.details_done(r1, Some(details_of(1000)));
            assert!(fake.replies.borrow().is_empty(), "a late details result");
            m.details_done(r3, Some(details_of(1002)));
            m.details_done(r2, Some(details_of(1001)));
            let paths: Vec<_> = fake.replies.borrow().iter().map(|r| r.1.clone()).collect();
            assert_eq!(
                paths,
                [PathBuf::from("1002.jpg"), PathBuf::from("1002.jpg")]
            );
            assert_eq!(m.viewer_label(), "Photo, 1002.jpg, loading");
            fake.take(true, "1002.jpg")
                .send(Ok(Thumb::new(8, 1, vec![0; 32])));
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_label(), "Photo, 1002.jpg, full image");
            fake.take(false, "1002.jpg")
                .send(Ok(Thumb::new(2, 1, vec![0; 8])));
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_image().unwrap().width, 8, "a late thumbnail");
            m.viewer_action(Action::Previous, view);
            assert_eq!(fake.stopped.get(), 2, "the stops of the old item ran");
            let r4 = fake.request(1001);
            assert!(r4 > r3);
            m.details_done(r4, Some(details_of(1001)));
            m.viewer_action(Action::Previous, view);
            assert_eq!(fake.stopped.get(), 4);
            fake.take(true, "1001.jpg")
                .send(Ok(Thumb::new(8, 1, vec![0; 32])));
            fake.take(false, "1001.jpg").send(Err("stopped".into()));
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_label(), "Photo, loading");
            assert!(m.viewer_image().is_none(), "a result of the old item");
            // Control: the result of the current item counts.
            let r5 = fake.request(1000);
            m.details_done(r5, Some(details_of(1000)));
            fake.take(true, "1000.jpg").send(Err("bad file".into()));
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_label(), "Photo, 1000.jpg, no image: bad file");
        })
        .unwrap();
    }

    /// The viewer shows the small thumbnail of the grid at once. Then it asks for the large one, because the full
    /// image can fail. A failed request keeps the picture. Control: a large thumbnail of the grid is enough.
    #[test]
    fn the_viewer_asks_for_the_large_thumbnail() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            for (edge, requests) in [(thumbs::THUMB_EDGE / 2, 2), (thumbs::THUMB_EDGE, 1)] {
                let fake = Rc::new(ViewerFake::default());
                let m = GridModel::new(entries(3), fake.clone());
                let stored = Stored {
                    thumb: Thumb::new(edge, 1, vec![0; edge as usize * 4]),
                    pos: 0,
                    cover: 1,
                };
                m.imp()
                    .grid
                    .borrow_mut()
                    .thumbs
                    .put(1000, stored, &Near::default());
                m.open_viewer(0);
                assert_eq!(m.viewer_image().unwrap().width, edge, "at once");
                m.details_done(fake.request(1000), Some(details_of(1000)));
                assert_eq!(fake.replies.borrow().len(), requests);
                if requests == 2 {
                    fake.take(false, "1000.jpg").send(Err("stopped".into()));
                    while ctx.iteration(false) {}
                    assert_eq!(m.viewer_label(), "Photo, 1000.jpg, preview");
                }
                while ctx.iteration(false) {}
            }
        })
        .unwrap();
    }

    /// The glue makes a new texture only for a new image number: a zoom keeps the number, the full image after the
    /// thumbnail gets a new one, and a closed viewer has 0. The image of another model never gets the number of an
    /// image of this model. Each Ctrl+scroll ends at the picture, also at the largest zoom. A scroll without Ctrl goes
    /// on and does not zoom.
    #[test]
    fn the_viewer_decides_the_texture_and_the_scroll() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(ViewerFake::default());
            let m = GridModel::new(entries(3), fake.clone());
            let view = (800.0, 600.0);
            assert_eq!(m.viewer_image_generation(), 0);
            m.open_viewer(0);
            m.details_done(fake.request(1000), Some(details_of(1000)));
            fake.take(false, "1000.jpg")
                .send(Ok(Thumb::new(1600, 1, vec![0; 6400])));
            while ctx.iteration(false) {}
            let thumb = m.viewer_image_generation();
            assert_ne!(thumb, 0);
            assert!(!m.viewer_scroll(-1.0, false, view));
            assert_eq!(m.viewer_label(), "Photo, 1000.jpg, preview", "no zoom");
            assert!(m.viewer_scroll(-1.0, true, view));
            assert!(m.viewer_label().ends_with("zoom 125 %"));
            m.viewer_action(Action::ZoomIn, view);
            assert_eq!(
                m.viewer_image_generation(),
                thumb,
                "a zoom keeps the texture"
            );
            for _ in 0..100 {
                m.viewer_action(Action::ZoomIn, view);
            }
            assert!(m.viewer_scroll(-1.0, true, view), "at the largest zoom");
            fake.take(true, "1000.jpg")
                .send(Ok(Thumb::new(1600, 1, vec![0; 6400])));
            while ctx.iteration(false) {}
            let full = m.viewer_image_generation();
            assert!(full != thumb && full != 0);
            let other = GridModel::new(entries(3), fake.clone());
            other.open_viewer(1);
            other.details_done(fake.request(1001), Some(details_of(1001)));
            fake.take(true, "1001.jpg")
                .send(Ok(Thumb::new(8, 1, vec![0; 32])));
            while ctx.iteration(false) {}
            assert!(![0, thumb, full].contains(&other.viewer_image_generation()));
            m.viewer_action(Action::Close, view);
            assert_eq!(m.viewer_image_generation(), 0);
            m.stop();
            other.stop();
            while ctx.iteration(false) {}
        })
        .unwrap();
    }

    /// A library change stops the model: the viewer closes and notifies, its requests stop, and the viewer actions go
    /// off, so the arrow keys and Escape go back to the grid. Control: the actions are on while the viewer is open.
    #[test]
    fn a_library_change_closes_the_viewer() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(ViewerFake::default());
            let m = GridModel::new(entries(3), fake.clone());
            let notes = Rc::new(Cell::new(0));
            let n = notes.clone();
            m.connect_viewer_label_notify(move |_| n.set(n.get() + 1));
            assert!(!m.viewer_actions_enabled());
            m.open_viewer(1);
            assert!(m.viewer_actions_enabled());
            m.details_done(fake.request(1001), Some(details_of(1001)));
            fake.take(true, "1001.jpg")
                .send(Ok(Thumb::new(8, 1, vec![0; 32])));
            while ctx.iteration(false) {}
            assert!(m.viewer_image().is_some());
            let before = notes.get();
            m.stop();
            assert!(!m.viewer_open() && !m.viewer_actions_enabled());
            assert!(m.viewer_image().is_none());
            assert_eq!(m.viewer_label(), "");
            assert!(notes.get() > before, "no notify");
            assert_eq!(fake.stopped.get(), 2, "the requests of the item stopped");
        })
        .unwrap();
    }

    #[test]
    fn trash_texts() {
        let moved = |done: Vec<i64>, failed: Vec<(i64, String)>| Ok(Moved { done, failed });
        assert_eq!(
            trash_text(false, &moved(vec![1], vec![])),
            "1 item moved to the trash"
        );
        assert_eq!(
            trash_text(true, &moved(vec![1, 2], vec![])),
            "2 items restored"
        );
        assert_eq!(
            trash_text(false, &moved(vec![1], vec![(2, "a.jpg: busy".into())])),
            "1 item moved to the trash. 1 item did not move: a.jpg: busy"
        );
        assert_eq!(
            trash_text(true, &moved(vec![], vec![(2, "x".into()), (3, "y".into())])),
            "2 items did not move: x"
        );
        assert_eq!(
            trash_text(false, &Err("no writer".into())),
            "The move to the trash failed: no writer"
        );
        // A path in an error text shows no control or bidirectional character.
        for m in [
            moved(vec![], vec![(2, "a\u{202e}b".into())]),
            Err("a\u{202e}b".into()),
        ] {
            let text = trash_text(true, &m);
            assert!(text.ends_with(": a\\u{202e}b"), "{text:?}");
        }
    }

    /// LIB-012: the items that the start recovery of the trash could not give back are in the message of the open,
    /// before the message of the import. Control: with no failure, the message of the import does not change.
    #[test]
    fn the_recovery_message_names_the_failed_items() {
        let import = || {
            Some(ErrorMessage {
                what: "An import did not end.".into(),
                action: "No action is necessary.".into(),
            })
        };
        let ok = Moved {
            done: vec![1],
            failed: vec![],
        };
        assert_eq!(recovery_message(&ok, None), None);
        assert_eq!(recovery_message(&ok, import()), import(), "control");
        let mut bad = Moved {
            done: vec![],
            failed: vec![(2, "d/a.jpg: another file is at the target path".into())],
        };
        let m = recovery_message(&bad, None).unwrap();
        assert!(
            m.what
                .contains("for 1 item: d/a.jpg: another file is at the target path. It stays"),
            "{m:?}"
        );
        assert!(m.action.ends_with("Then open the library again."), "{m:?}");
        bad.failed.push((3, "x".into()));
        let m = recovery_message(&bad, import()).unwrap();
        assert!(m.what.contains("for 2 items: d/a.jpg"), "{m:?}");
        assert!(m.what.ends_with(" An import did not end."), "{m:?}");
        assert!(
            m.action
                .ends_with("For the import: No action is necessary."),
            "{m:?}"
        );
    }

    /// A reload keeps the decoded thumbnails and the failed marks, and gives the running requests to stop. Control:
    /// the pages go, so the next plan loads them again.
    #[test]
    fn a_reload_keeps_the_thumbnails() {
        let mut g = Grid::new(entries(4));
        g.set_view(&view(4, 4, 0, 1));
        let plan = g.plan();
        assert_eq!(plan.pages.len(), 1);
        g.page_loaded(0, (1000..1004).map(|id| row(id, 1, 0)).collect());
        let r = g.plan().requests;
        g.thumb_done(1000, r[0].3, Ok(thumb(4)));
        g.thumb_done(1001, r[1].3, Err("bad".into()));
        let mut running = g.reload(entries(4)[1..].to_vec());
        running.sort_unstable();
        assert_eq!(running, [1002, 1003]);
        assert!(g.thumbs.map.contains_key(&1000) && g.failed.contains_key(&1001));
        assert_eq!(g.id(0), Some(1001));
        assert!(g.row(0).is_none(), "the pages went");
        assert_eq!(g.plan().pages.len(), 1);
    }

    /// The source of the trash test: it records each call and keeps the model.
    #[derive(Default)]
    struct TrashFake {
        calls: RefCell<Vec<(Vec<i64>, bool)>>,
    }

    impl Source for TrashFake {
        fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
        fn thumb(&self, _: &FileRef, _: u32, _: ThumbReply) -> Box<dyn FnOnce()> {
            Box::new(|| {})
        }
        fn trash(&self, _: &GridModel, ids: Vec<i64>, restore: bool) {
            self.calls.borrow_mut().push((ids, restore));
        }
    }

    /// LIB-012: Delete on the selection trashes its items. The result reloads the grid, the toast tells it and has
    /// Undo, and Undo restores the same items. A restore gives no Undo. While the viewer is open, the item of the
    /// viewer goes, and the viewer closes. Control: an empty selection calls nothing.
    #[test]
    fn delete_and_undo() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(TrashFake::default());
            let m = GridModel::new(entries(3), fake.clone());
            let toasts = Rc::new(Cell::new(0));
            let t = toasts.clone();
            m.connect_toast_notify(move |_| t.set(t.get() + 1));
            let changes = Rc::new(RefCell::new(Vec::new()));
            let c = changes.clone();
            m.connect_items_changed(move |_, p, r, a| c.borrow_mut().push((p, r, a)));
            m.trash(&[]);
            assert!(fake.calls.borrow().is_empty(), "control");
            m.trash(&[0, 2]);
            assert_eq!(*fake.calls.borrow(), [(vec![1000, 1002], false)]);
            let moved = Moved {
                done: vec![1000, 1002],
                failed: vec![],
            };
            m.trash_done(false, Ok(moved), Some(entries(3)[1..2].to_vec()));
            assert_eq!(m.n_items(), 1);
            assert_eq!(*changes.borrow(), [(0, 3, 1)]);
            assert_eq!(m.toast(), "2 items moved to the trash");
            assert!(m.toast_has_undo());
            assert_eq!(toasts.get(), 1);
            m.undo_trash();
            assert_eq!(fake.calls.borrow()[1], (vec![1000, 1002], true));
            let moved = Moved {
                done: vec![1000, 1002],
                failed: vec![],
            };
            m.trash_done(true, Ok(moved), Some(entries(3)));
            assert_eq!(m.n_items(), 3);
            assert_eq!(m.toast(), "2 items restored");
            assert!(!m.toast_has_undo());
            m.undo_trash();
            assert_eq!(fake.calls.borrow().len(), 2, "no Undo after a restore");
            m.open_viewer(1);
            m.trash(&[0]);
            assert_eq!(
                fake.calls.borrow()[2],
                (vec![1001], false),
                "the item of the viewer"
            );
            m.trash_done(false, Err("x".into()), Some(entries(3)));
            assert!(!m.viewer_open());
            assert!(!m.toast_has_undo());
            while ctx.iteration(false) {}
        })
        .unwrap();
    }
}
