//! The grid of the library page (VIEW-001, VIEW-002, VIEW-003, VIEW-010, VIEW-011).
//!
//! [`Grid`] is the logic in plain Rust: the order of the items, the dates of the ruler, the pages of cell data around
//! the view, and the thumbnails that the cells in view and the prefetch rows need. [`GridModel`] is the
//! `gio::ListModel` of the grid view. It runs the plan of [`Grid`] through a [`Source`], which the glue implements with
//! the database and the helpers. [`GridItem`] is one cell. The glue copies its values into the widgets of the cell
//! template.

use std::cell::{Cell, Ref, RefCell};
use std::cmp::{Ordering, Reverse};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use gio::glib;
use gio::prelude::*;
use gio::subclass::prelude::*;
use vernicia_core::changed::New;
use vernicia_core::grid::{Entry, FileRef, Look, Row};
use vernicia_core::item::{Details, Moved, Part, Pic, screen_text};
use vernicia_core::series::{Before, Done};
use vernicia_core::thumbs;
use vernicia_core::trash::no_code;

use crate::layout::{Layout, Start, starts};
use crate::ruler::{Axis, Kind, Mark, Ruler};
use crate::viewer::{Action, Card, Neighbours, Round, Set, SetKind, Stage, Viewer};
use crate::{ErrorMessage, clean};

/// The cell data loads in pages of this many items.
pub const PAGE: usize = 128;
/// The thumbnails load this many rows of cells behind the cells in view. Ahead, in the direction of the last scroll,
/// they load one more view, and at least this many rows (section 3.4).
pub const PREFETCH_ROWS: usize = 3;
/// The time of a grid helper for two batches: the one in work and the next one, with a reserve. In a scroll, the answer
/// to a request at the front of the queue comes this much later, and the view moved on.
const ANSWER: Duration = Duration::from_millis(80);
/// A scroll ends when no new position comes for this time.
const REST: Duration = Duration::from_millis(100);
/// VIEW-018: a change of the size of the pictures ends when no new size comes for this time. Until then, no picture that the
/// grid has loads again.
const SIZED: Duration = Duration::from_millis(300);
/// The most [`Source::larger`] requests at the same time. One grid helper stays free for the thumbnails.
const LARGER: usize = crate::source::GRID_HELPERS - 1;
/// The neighbour pictures of the viewer get a new size when the window keeps its size for this time.
const RESIZED: Duration = Duration::from_millis(200);
/// The metadata panel keeps the lines of the last picture for this time while the details of the next one load.
const DETAILS_LATE: Duration = Duration::from_millis(150);
/// The indicators of one picture (VIEW-016). A count is 0 when there is no bubble.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Marks {
    /// The original and its edited versions, with no RAW file.
    pub versions: u32,
    /// The pictures of the burst series.
    pub frames: u32,
    pub changed: bool,
    pub unseen: bool,
    pub raw: bool,
}

/// VIEW-016: the only selected picture of the grid counts as looked at after this time.
const SELECTED: Duration = Duration::from_millis(500);
/// The looks go to the database at most one time in this time.
const LOOKS: Duration = Duration::from_secs(1);
/// The limit for the memory of all decoded thumbnails of the grid, in view and out of view (section 3.4). A cell shows
/// only pixels of this store.
pub const THUMB_BYTES: usize = 192 << 20;
/// At most this many pages of cell data stay in memory: 8,192 items. The pages far from the view go first.
pub const MAX_PAGES: usize = 64;
/// The reason of a cell whose cached thumbnail does not decode in the grid helper.
pub const DECODE_FAILED: &str = "vernicia cannot read the cached thumbnail";
/// The answer of [`Source::larger`] with no picture. No cell shows it.
pub const NO_LARGER: &str = "no larger picture";
/// The reason of a cell whose grid helper stopped or did not start.
pub const DECODER_STOPPED: &str = "the decoder stopped";

/// The window action that moves the selected items to the trash (LIB-012). The key Delete starts it.
pub const TRASH: &str = "trash";
/// The window action of the Undo button of the trash toast: the restore of the items of the last trash.
pub const UNDO_TRASH: &str = "undo-trash";
/// The label of the button of the trash toast.
pub const UNDO: &str = "Undo";

/// The window action *Open File Location* (VIEW-015).
pub const OPEN_LOCATION: &str = "open-location";

/// The message when the file manager gets no file, with the reason `why`.
pub fn location_error(why: &str) -> ErrorMessage {
    ErrorMessage {
        what: format!("vernicia cannot open the location of the file: {why}."),
        action:
            "Make sure that the file is in the library folder and that a file manager is installed."
                .into(),
    }
}

/// The message when a series keeps its main picture.
pub fn cover_error(why: &str) -> ErrorMessage {
    ErrorMessage {
        what: format!("vernicia cannot set the main picture of the series: {why}."),
        action: "Close the picture, open it again and try again.".into(),
    }
}

/// The message when vernicia cannot give each picture to the other program.
pub fn give_error(to: To, why: &str) -> ErrorMessage {
    let (what, again) = match to {
        To::Drag => ("gave no file to the other program", "drag the pictures"),
        To::Cast => ("did not cast the pictures", "choose Cast to Device"),
    };
    ErrorMessage {
        what: format!("vernicia {what}: {why}."),
        action: format!(
            "Make sure that vernicia can open each of the pictures. Then {again} again."
        ),
    }
}

/// The window action that casts the shown or the selected pictures (VIEW-040). It exists only while `sjurygg` is there.
pub const CAST: &str = "cast";
/// The most pictures of one cast.
pub const CAST_MAX: usize = 1000;

/// The message when the program of a cast does not start or ends with an error.
pub fn cast_error(why: &str) -> ErrorMessage {
    ErrorMessage {
        what: format!("vernicia did not cast the pictures: {why}."),
        action: "Make sure that the device is on and in the same network. Then choose Cast to Device again.".into(),
    }
}

/// The message for a selection of `n` pictures, which are more than [`CAST_MAX`].
pub fn too_many_to_cast(n: usize) -> ErrorMessage {
    ErrorMessage {
        what: format!(
            "One cast takes at most {CAST_MAX} pictures, and {n} are selected. vernicia started nothing."
        ),
        action: "Select fewer pictures. Then choose Cast to Device again.".into(),
    }
}

/// Why `sjurygg` ended with an error, from its text `stderr`: the first line that starts with its name, else the last line,
/// because the libraries of its windows write there too. The text comes from another program, so it gets the text rule of the
/// database (B7).
pub fn cast_reason(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let lines = || text.lines().map(str::trim).filter(|l| !l.is_empty());
    let own = |l: &str| {
        let (name, why) = l.split_once(": ")?;
        ["sjurygg", "sjurygg-gtk"]
            .contains(&name)
            .then(|| why.to_owned())
    };
    let line = lines()
        .find_map(own)
        .or_else(|| lines().next_back().map(str::to_owned));
    match line.and_then(|l| screen_text(l.trim_end_matches('.'), 300)) {
        Some(l) => format!("the program sjurygg reports \u{201c}{l}\u{201d}"),
        None => "the program sjurygg ended with an error".into(),
    }
}

/// The text of the toast after a trash (`restore` false) or a restore of `moved`, or after the error `Err`. It has no error
/// number of the system.
pub fn trash_text(restore: bool, moved: &Result<Moved, String>) -> String {
    let items = |n: usize| match n {
        1 => "1 item".to_owned(),
        n => format!("{n} items"),
    };
    let m = match moved {
        Ok(m) => m,
        Err(e) if restore => return clean(&no_code(&format!("The restore failed: {e}"))),
        Err(e) => return clean(&no_code(&format!("The move to the trash failed: {e}"))),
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
    if !m.left.is_empty() {
        if !text.is_empty() {
            text += ". ";
        }
        text += &format!("Cancelled: {} did not change", items(m.left.len()));
    }
    clean(&no_code(&text))
}

/// A command of the user for the series (LIB-046).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Series {
    /// Takes the series of these items apart.
    Split(Vec<i64>),
    /// Makes one series of these items.
    Make(Vec<i64>),
    /// Takes back the last command.
    Undo(Before),
}

/// The text of the toast of a command for the series. `done`: the command and the count of [`Done`], 0 for an undo.
pub fn series_text(done: &Result<(Series, usize), String>) -> String {
    match done {
        Ok((Series::Split(_), 1)) => "The series is split".into(),
        Ok((Series::Split(_), n)) => format!("{n} series are split"),
        Ok((Series::Make(_), n)) => format!("Series of {n} pictures"),
        Ok((Series::Undo(_), _)) => "The series are as before".into(),
        Err(e) => clean(&no_code(&format!("The series did not change: {e}"))),
    }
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
            "vernicia could not finish an old move to or from the trash for {items}: {}. {stay} No file is deleted.",
            no_code(why)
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
        K::Source | K::Stale => "the file cannot be read",
        K::Helper | K::TooLarge | K::Failed => "vernicia cannot read this image",
        // The grid keeps a failed cell until the library opens again: no "later" here.
        K::Crash => "vernicia could not read this file to its end",
        K::Unavailable => "the decoder did not start",
        K::NoHeic => vernicia_core::import::NO_HEIC,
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
    /// The embedded preview of a RAW file in place of its raw data (MED-013).
    pub preview_only: bool,
}

impl Thumb {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Self {
        Self::from_bytes(width, height, glib::Bytes::from_owned(pixels))
    }

    pub fn from_bytes(width: u32, height: u32, pixels: glib::Bytes) -> Self {
        Self {
            width,
            height,
            pixels,
            preview_only: false,
        }
    }
}

/// The date text of a day number since 1970-01-01.
pub fn day_text(day: i64) -> String {
    let (y, m, d) = vernicia_core::import::civil(day);
    format!("{y:04}-{m:02}-{d:02}")
}

/// The length of a video: `1:23`, or `1:02:03` from one hour. Cut to a full second.
pub fn length_text(s: u32) -> String {
    let (h, m, s) = (s / 3600, s / 60 % 60, s % 60);
    match h {
        0 => format!("{m}:{s:02}"),
        _ => format!("{h}:{m:02}:{s:02}"),
    }
}

/// The text of the selection line (VIEW-002).
pub fn selection_text(n: u64) -> String {
    match n {
        0 => "No items selected".into(),
        1 => "1 item selected".into(),
        n => format!("{n} items selected"),
    }
}

/// The end of the selection line while the filter *New* is on (VIEW-017).
pub const NEW_ONLY: &str = " · New only";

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
    /// Larger pictures to request ([`Source::larger`]): the item, its file and the number of the request.
    pub larger: Vec<(i64, FileRef, u64)>,
    /// The pixels that each side of a larger picture covers.
    pub need: u32,
}

/// What the grid view shows. The glue gives it after each layout and each scroll.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct View {
    /// The width of the grid view and the smallest width of a cell.
    pub width: i32,
    pub cell: i32,
    /// The vertical scroll position, the height of the view, and the height of all rows or of the view when that is more.
    pub value: f64,
    pub page: f64,
    pub upper: f64,
    /// The scale factor of the display.
    pub scale: i32,
    /// The time of the frame, from any fixed start.
    pub time: Duration,
}

impl View {
    /// The height of a row: a cell is as high as it is wide. `upper` does not give it, see there.
    fn row(&self) -> f64 {
        f64::from(self.cell)
    }
}

/// A decoded thumbnail of the store.
#[derive(Debug)]
struct Stored {
    thumb: Thumb,
    pos: u32,
    /// The cover of its request, or its shorter side when that is more. 0 when the item shows another file now: a new
    /// request comes, and this picture stays until its answer.
    cover: u32,
    /// The cover of the last request for a larger picture. It can have found none.
    tried: u32,
    /// The sha256 of its file.
    file: [u8; 32],
}

impl Stored {
    /// VIEW-018: a cell of `need` pixels is larger than the full cached thumbnail, and nobody asked for a larger picture yet.
    fn is_small(&self, need: u32) -> bool {
        let (w, h) = (self.thumb.width, self.thumb.height);
        self.cover > 0 && w.max(h) >= thumbs::THUMB_EDGE && w.min(h) < need && self.tried < need
    }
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
    /// their thumbnails went for the limit. A full store also drops some thumbnails outside `window`, the cells of the
    /// plan: then the next ones have room, and not each new one looks at all of them.
    fn put(&mut self, id: i64, new: Stored, near: &Near, window: &Range<usize>) -> Vec<u32> {
        self.bytes += new.thumb.pixels.len();
        if let Some(old) = self.map.insert(id, new) {
            self.bytes -= old.thumb.pixels.len();
        }
        let mut gone = Vec::new();
        if self.bytes > THUMB_BYTES {
            let key = |(&id, s): (&i64, &Stored)| (near.rank(s.pos), s.pos, id);
            let mut all: Vec<_> = self.map.iter().map(key).collect();
            all.sort_unstable();
            for (_, pos, far) in all.into_iter().rev() {
                let room = THUMB_BYTES - THUMB_BYTES / 16;
                let pos = pos as usize;
                let spare = self.bytes > room && !window.contains(&pos) && !near.shows(pos);
                if self.bytes <= THUMB_BYTES && !spare {
                    break;
                }
                gone.extend(self.remove(far));
            }
        }
        gone
    }

    /// Drops the thumbnail of `id`. Gives the position of its cell.
    fn remove(&mut self, id: i64) -> Option<u32> {
        let s = self.map.remove(&id)?;
        self.bytes -= s.thumb.pixels.len();
        Some(s.pos)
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
    /// The count of cells that the view passes in the time [`ANSWER`], in full rows: 0 at rest and in a slow scroll.
    reach: usize,
}

/// A running thumbnail request of an item.
#[derive(Debug, Clone)]
struct Request {
    pos: u32,
    /// A result with another number belongs to an older request and does not count.
    number: u64,
    cover: u32,
    file: FileRef,
    /// The stop went out, but the cell is still in view or comes into view. A helper that already has the image still
    /// gives it.
    late: bool,
    /// A request for a larger picture than the thumbnail.
    larger: bool,
}

impl Near {
    /// 0 in the view. Outside it, the count of cells to the view. The cells behind come after one more view ahead.
    fn rank(&self, pos: u32) -> usize {
        let (pos, v) = (pos as usize, &self.view);
        let (before, after) = (v.start.saturating_sub(pos), (pos + 1).saturating_sub(v.end));
        let behind = if self.up { after } else { before };
        before
            + after
            + if behind > 0 {
                v.len() + 2 * self.reach
            } else {
                0
            }
    }

    /// True for a cell in view and for one that the scroll brings into view before a request of now has its answer.
    fn shows(&self, pos: usize) -> bool {
        let v = &self.view;
        if self.up {
            (v.start.saturating_sub(self.reach)..v.end).contains(&pos)
        } else {
            (v.start..v.end + self.reach).contains(&pos)
        }
    }
}

/// A place where a new grid order has other items: the positions `old` of the old order became `new` of the new one.
#[derive(Debug, Clone, PartialEq)]
struct Change {
    old: Range<usize>,
    new: Range<usize>,
}

/// The place of an entry in the order of [`vernicia_core::grid::entries`].
fn key(e: &Entry) -> (Reverse<i64>, i64) {
    (Reverse(e.capture_ts), e.id)
}

/// The entries of `all` that are also in `some`. Both have the order of [`vernicia_core::grid::entries`].
fn both(all: &[Entry], some: &[Entry]) -> Vec<Entry> {
    let mut kept = Vec::with_capacity(some.len().min(all.len()));
    let mut some = some.iter().peekable();
    kept.extend(all.iter().filter(|e| {
        while some.next_if(|s| key(s) < key(e)).is_some() {}
        some.next_if(|s| s == e).is_some()
    }));
    kept
}

/// The changes from `old` to `new`, in one pass over the two orders. Both have the order of
/// [`vernicia_core::grid::entries`], or both have the reverse of it with `oldest`. For other lists, the changes are right
/// but not the smallest.
fn changes(old: &[Entry], new: &[Entry], oldest: bool) -> Vec<Change> {
    let after = match oldest {
        true => Ordering::Less,
        false => Ordering::Greater,
    };
    let (mut i, mut j) = (0, 0);
    let mut out: Vec<Change> = Vec::new();
    loop {
        let (a, b) = (i, j);
        match (old.get(i), new.get(j)) {
            (None, None) => return out,
            (Some(x), Some(y)) if x == y => {
                (i, j) = (i + 1, j + 1);
                continue;
            }
            (Some(x), Some(y)) if key(x).cmp(&key(y)) == after => j += 1,
            (Some(_), _) => i += 1,
            (None, Some(_)) => j += 1,
        }
        match out.last_mut() {
            Some(c) if (c.old.end, c.new.end) == (a, b) => (c.old.end, c.new.end) = (i, j),
            _ => out.push(Change {
                old: a..i,
                new: b..j,
            }),
        }
    }
}

/// The new position of the item at the old position `pos`, `None` when a change removed it.
fn moved(changes: &[Change], pos: usize) -> Option<usize> {
    match changes[..changes.partition_point(|c| c.old.start <= pos)].last() {
        Some(c) if pos < c.old.end => None,
        Some(c) => Some(pos - c.old.end + c.new.end),
        None => Some(pos),
    }
}

/// Two changes with at most this many items from the first to the last one always join.
const JOIN: usize = 64;

/// Joins changes to have few signals. `hold` has the old positions of the cells, in their order. When a change has a cell
/// in it, GTK asks for each new item of the change. So changes join when no cell is in them or between them, or when
/// they are so near that one more signal takes longer.
fn joined(changes: &[Change], hold: &[usize]) -> Vec<Change> {
    let mut out: Vec<Change> = Vec::new();
    for c in changes {
        match out.last_mut() {
            Some(last)
                if (c.old.end - last.old.start).max(c.new.end - last.new.start) <= JOIN
                    || hold.partition_point(|&p| p < last.old.start)
                        == hold.partition_point(|&p| p < c.old.end) =>
            {
                (last.old.end, last.new.end) = (c.old.end, c.new.end);
            }
            _ => out.push(c.clone()),
        }
    }
    out
}

/// The position of a cell object whose item is no longer in the grid order.
const GONE: u32 = u32::MAX;

/// The logic of the grid. Positions are indexes into the grid order.
#[derive(Debug, Default)]
pub struct Grid {
    /// The items that show, in the order that shows. It can be the same list as `all`.
    entries: Rc<Vec<Entry>>,
    /// VIEW-017: `entries` has the oldest item first.
    oldest: bool,
    /// VIEW-017: each item of the library, the newest first, while `entries` has only some of them.
    all: Option<Rc<Vec<Entry>>>,
    pages: HashMap<usize, HashMap<i64, Row>>,
    loading: HashSet<usize>,
    /// The pages of `loading` whose rows changed after the start of the load: they load again after it.
    again: HashSet<usize>,
    near: Near,
    /// The last view with a size.
    at: View,
    /// The distance of [`Grid::way`] at that view.
    way: f64,
    columns: usize,
    /// The setting *Indicators* (SET-007) is off.
    plain: bool,
    /// The dates of `entries`.
    starts: Rc<[Start]>,
    /// The view (VIEW-008): [`Layout::split`].
    split: Option<Kind>,
    /// The places of the items in the last view.
    layout: Layout,
    /// The pixels of the display that one side of a picture can have. A thumbnail with fewer pixels shows until a
    /// better one comes.
    cover: u32,
    /// The same with no limit: a cached thumbnail has at most [`thumbs::THUMB_EDGE`] pixels.
    need: u32,
    /// The size of the cells changes. `wanted` is `need` for the last size, and the requests keep the old one until the end.
    sizes: bool,
    wanted: u32,
    /// The last plan left something out: the next answer needs a new plan.
    more: bool,
    /// The running thumbnail requests by item.
    inflight: HashMap<i64, Request>,
    next_request: u64,
    thumbs: Store,
    /// The files that somebody looked at in this run (VIEW-016). A page that was read before the look is in the database can come
    /// after it.
    // ponytail: 40 bytes for each picture that the viewer showed, until the library closes.
    seen: HashMap<i64, [u8; 32]>,
    /// The items whose thumbnail failed: the reason, and the file of the request. A wrong time of the file is a reason too, so the
    /// mark is not for each file with this content.
    failed: HashMap<i64, (String, FileRef)>,
}

impl Grid {
    /// `entries` in the grid order of [`vernicia_core::grid::entries`].
    pub fn new(entries: Vec<Entry>) -> Self {
        Self {
            starts: starts(&entries).into(),
            entries: entries.into(),
            columns: 1,
            ..Self::default()
        }
    }

    fn len(&self) -> usize {
        self.entries.len()
    }

    /// `list` from the newest-first order into the order that shows, or back.
    fn turned(&self, mut list: Vec<Entry>) -> Vec<Entry> {
        if self.oldest {
            list.reverse();
        }
        list
    }

    /// Each item of the library, the newest first.
    fn library(&self) -> Rc<Vec<Entry>> {
        match &self.all {
            Some(all) => Rc::clone(all),
            None if self.oldest => self.turned(self.entries.to_vec()).into(),
            None => Rc::clone(&self.entries),
        }
    }

    pub fn id(&self, pos: u32) -> Option<i64> {
        self.entries.get(pos as usize).map(|e| e.id)
    }

    /// VIEW-004: the date ruler for the last view. `None` before the first layout.
    pub fn ruler(&self) -> Option<Ruler> {
        // GtkGridView draws its rows at full pixels.
        let value = self.at.value.trunc();
        if self.at.page <= 0.0 {
            return None;
        }
        Ruler::new(&self.entries, &self.layout, value, self.at.page)
    }

    /// The places of the items in rows of `columns` cells of `row` pixels.
    fn layout(&self, columns: usize, row: f64) -> Layout {
        let l = &self.layout;
        if (l.columns, l.row, l.split) == (columns, row, self.split) {
            return l.clone();
        }
        Layout::new(
            self.len(),
            Rc::clone(&self.starts),
            columns,
            row,
            self.split,
        )
    }

    /// VIEW-007: the axis of the pressed ruler and its marks. `y` is the place of the press, and `ends` are the ends of the
    /// axis. `None` when there is nothing to scroll.
    pub fn axis(&self, y: f64, ends: (f64, f64)) -> Option<(Axis, Vec<Mark>)> {
        let v = &self.at;
        let end = v.upper - v.page;
        if self.len() == 0 || v.page <= 0.0 || end <= 0.0 {
            return None;
        }
        let dates = self.layout.date_rows(v.value);
        let axis = Axis::new(y, ends, v.value, end, v.row(), v.page, &dates);
        let marks = axis.marks(&self.entries, &self.layout);
        Some((axis, marks))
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

    /// The indicators of a cell with `row` (VIEW-016): none with the setting *Indicators* off.
    fn marks(&self, row: &Row) -> Marks {
        if self.plain {
            return Marks::default();
        }
        let many = |n: u32| if n > 1 { n } else { 0 };
        Marks {
            versions: many(row.versions),
            frames: many(row.frames),
            changed: row.changed,
            unseen: row.unseen,
            raw: row.raw,
        }
    }

    /// The accessible label of a cell: the kind, the date, the marks and the state of the thumbnail.
    pub fn label(&mut self, pos: u32) -> String {
        self.label_with(pos, None)
    }

    /// [`Grid::label`] with the text `head` in place of the kind and the date.
    fn label_with(&mut self, pos: u32, head: Option<String>) -> String {
        let Some(e) = self.entries.get(pos as usize).copied() else {
            return String::new();
        };
        let own = head.is_some();
        let mut s = head.unwrap_or_else(|| format!("{}, {}", "Photo", day_text(e.day())));
        let Some(row) = self.row(pos).cloned() else {
            return s + ", loading";
        };
        if row.video && !own {
            s = format!("Video, {}", day_text(e.day()));
            if let Some(n) = row.seconds {
                s += &format!(", length {}", length_text(n));
            }
        }
        let m = self.marks(&row);
        if m.versions > 0 {
            s += &format!(", stack of {} versions", m.versions);
        }
        if m.frames > 0 {
            s += &format!(", burst of {} frames", m.frames);
        }
        for (on, text) in [
            (m.raw, ", with a RAW file"),
            (m.changed, ", the file changed"),
            (m.unseen, ", not looked at yet"),
        ] {
            if on {
                s += text;
            }
        }
        if row.file.is_none() {
            s + ", no thumbnail: the file is not available"
        } else if row.video {
            s
        } else if let Some((why, _)) = self.failed.get(&e.id) {
            s + ", no thumbnail: " + why
        } else if self.thumbs.map.contains_key(&e.id) {
            s
        } else {
            s + ", loading"
        }
    }

    /// Takes the cells in view from the scroll position, and the size of the thumbnails from the width of a column:
    /// a picture is not higher than its column is wide. All rows have the same height. Returns `true` when one of them
    /// changed. A view with no size (no layout yet) or with a value that is not finite changes nothing.
    pub fn set_view(&mut self, v: &View) -> bool {
        let Some(columns) = columns(v.width, v.cell) else {
            return false;
        };
        let finite = [v.value, v.page, v.upper].iter().all(|x| x.is_finite());
        if !finite || v.page <= 0.0 || v.upper <= 0.0 {
            return false;
        }
        let sized = self.at.cell > 0 && v.cell != self.at.cell;
        // A new size moves the position, but it is no scroll.
        self.way = if sized { 0.0 } else { self.way(v) };
        self.sizes |= sized;
        self.at = *v;
        let row = v.row();
        self.layout = self.layout(columns, row);
        let view = self.cells(v);
        let cover = (v.width as u32).div_ceil(columns as u32) * v.scale.max(1) as u32;
        // In steps: a resize does not ask again for each pixel. A cell can have up to 1/16 more pixels than its
        // thumbnail. Then a stored thumbnail of 512 x 384 pixels gives a third of its size to a cell of 136 pixels, and
        // not the half: the half has more than 2 times as many pixels to decode into memory and to give to the GPU.
        let cover = (cover * 15).div_ceil(16);
        self.wanted = cover.next_multiple_of(32);
        let need = match self.sizes {
            true => self.wanted.min(self.need),
            false => self.wanted,
        };
        if view.start != self.near.view.start {
            self.near.up = view.start < self.near.view.start;
        }
        let reach = (self.way / row) as usize * columns;
        let changed = view != self.near.view
            || columns != self.columns
            || need != self.need
            || reach != self.near.reach;
        self.near.reach = reach;
        self.set_need(need);
        self.near.view = view;
        self.columns = columns;
        changed
    }

    /// The positions of the cells in view.
    fn cells(&self, v: &View) -> Range<usize> {
        self.layout.between(v.value, v.value + v.page)
    }

    /// The distance that a scroll goes in the time [`ANSWER`], at the mean speed of about the last [`REST`]. A jump by a
    /// full view or more is not a scroll. At most one view, so that the rows after it have room in the store.
    fn way(&self, v: &View) -> f64 {
        let way = (v.value - self.at.value).abs();
        match v.time.checked_sub(self.at.time) {
            // A second view in the same frame.
            Some(Duration::ZERO) if way < v.page => self.way,
            Some(t) if way < v.page && t < REST => {
                let now = (way * ANSWER.as_secs_f64() / t.as_secs_f64()).min(v.page);
                self.way + (now - self.way) * t.as_secs_f64() / REST.as_secs_f64()
            }
            _ => 0.0,
        }
    }

    fn set_need(&mut self, need: u32) {
        self.need = need;
        self.cover = need.min(thumbs::THUMB_EDGE);
    }

    /// The scroll ended with no slow part, or the size stays, so no new view comes. Returns `true` when the plan changes.
    pub fn rest(&mut self) -> bool {
        self.way = 0.0;
        let sized = std::mem::take(&mut self.sizes) && self.wanted != self.need;
        if sized {
            self.set_need(self.wanted);
        }
        std::mem::take(&mut self.near.reach) > 0 || sized
    }

    /// The time after which [`Grid::rest`] must come when no new view comes before. `None`: nothing changes at rest.
    fn rests(&self) -> Option<Duration> {
        match (self.sizes, self.near.reach) {
            (true, _) => Some(SIZED),
            (false, 0) => None,
            _ => Some(REST),
        }
    }

    /// The positions of the cells in view and of the prefetch rows around them. In a fast scroll, only the cells that
    /// come into view after the time [`ANSWER`]: an answer for a nearer one comes too late. With more requests than the
    /// helpers can do, the helpers then work only for cells that the scroll shows for their full way. Empty when no
    /// cell is in view.
    fn window(&self) -> Range<usize> {
        let view = &self.near.view;
        if view.is_empty() {
            return 0..0;
        }
        let Near { up, reach, .. } = self.near;
        let page = view.len();
        let behind = self.columns * PREFETCH_ROWS;
        let ahead = behind.max(page);
        let (near, far) = if reach > 0 {
            (page + reach, page + reach + ahead)
        } else {
            (0, page + ahead)
        };
        let behind = if reach > 0 { 0 } else { behind };
        if up {
            view.end.saturating_sub(far)..(view.end + behind).saturating_sub(near)
        } else {
            (view.start + near).saturating_sub(behind)..view.start + far
        }
    }

    /// The pages to load, the thumbnails to request and the requests to stop. It marks each page and each request
    /// that it gives as running, so the next plan does not give it again.
    pub fn plan(&mut self) -> Plan {
        let mut plan = Plan {
            cover: self.cover,
            need: self.need,
            ..Plan::default()
        };
        let all = self.window();
        let window = all.start.min(self.len())..all.end.min(self.len());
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
        let near = &self.near;
        // The far edge goes back a little when the speed or the count of rows in view changes. A request that it leaves
        // behind goes on.
        let keep = if near.up {
            all.start.saturating_sub(near.view.len())..all.end
        } else {
            all.start..all.end + near.view.len()
        };
        self.inflight.retain(|&id, r| {
            let pos = r.pos as usize;
            // A larger picture takes a helper for a long time, so none loads in a fast scroll.
            let busy = r.larger && near.reach > 0;
            if keep.contains(&pos) && r.cover >= self.cover && !busy {
                return true;
            }
            if !std::mem::replace(&mut r.late, true) {
                plan.cancels.push(id);
            }
            // A late answer still fills a cell in view. The request goes when its cell leaves the view.
            near.reach > 0 && near.shows(pos)
        });
        // The cells in view first, then the rows ahead, then the rows behind.
        let mut wanted: Vec<u32> = window.clone().map(|p| p as u32).collect();
        wanted.sort_by_key(|&p| self.near.rank(p));
        // No request for a thumbnail that has no room next to the nearer ones: it would push one of them out.
        // The cells between the view and the window of a fast scroll also have room there.
        // After larger cells, the mean is too much for a small one: a side has less than 2 times the pixels of `cover`.
        let most = 24 * (self.cover as usize).pow(2);
        let mean = self.thumbs.mean().min(most);
        let gap = if near.up {
            near.view.end.saturating_sub(window.end)
        } else {
            window.start.saturating_sub(near.view.start)
        };
        let mut used = gap * mean;
        let bytes = |s: Option<&Stored>| s.map_or(mean, |s| s.thumb.pixels.len());
        let ids = wanted.iter().filter_map(|&p| self.id(p));
        let all: usize = ids.map(|id| bytes(self.thumbs.map.get(&id))).sum();
        // The pictures of larger cells can take the room of the many small cells: they come again with fewer pixels.
        let tight = used + all > THUMB_BYTES;
        self.more = false;
        for pos in wanted {
            // No helper makes a thumbnail of a video. A request would leave a failed mark in the cache, and a later
            // version that can make one would then not try.
            let Some(row) = self.row(pos).filter(|r| !r.video) else {
                continue;
            };
            let (id, Some(file)) = (row.id, row.file.clone()) else {
                continue;
            };
            let stored = self.thumbs.map.get_mut(&id).map(|s| {
                // An item that came back has no position yet.
                s.pos = pos;
                &*s
            });
            // An answer for `cover` has less than 2 times its pixels on the shorter side, so it is not too large again. A
            // stored preview for a large cell has less than 2 times `need`.
            let stored = stored.filter(|s| !tight || s.cover < 2 * self.need);
            used += stored.map_or(mean, |s| s.thumb.pixels.len());
            if used > THUMB_BYTES {
                self.more = true;
                break;
            }
            if self.inflight.get(&id).is_some_and(|r| !r.late)
                || self.failed.contains_key(&id)
                || stored.is_some_and(|s| s.cover >= self.cover)
            {
                continue;
            }
            self.next_request += 1;
            let request = Request {
                pos,
                number: self.next_request,
                cover: self.cover,
                file: file.clone(),
                late: false,
                larger: false,
            };
            self.inflight.insert(id, request);
            plan.requests.push((id, pos, file, self.next_request));
        }
        self.plan_larger(&mut plan);
        plan
    }

    /// VIEW-018: the larger pictures for the cells in view whose thumbnail has too few pixels, from the first one. Not in a
    /// fast scroll and not during a change of the size, and only what has room in the store.
    fn plan_larger(&mut self, plan: &mut Plan) {
        if self.near.reach > 0 || self.sizes {
            return;
        }
        let running = self
            .inflight
            .values()
            .filter(|r| r.larger && !r.late)
            .count();
        let mut free = LARGER.saturating_sub(running);
        // As in [`Grid::plan`], for a picture that is not decoded yet.
        let one = 24 * (self.need as usize).pow(2);
        let mut used = 0;
        for pos in self.near.view.clone() {
            let Some(id) = self.id(pos as u32) else { break };
            let Some(s) = self.thumbs.map.get(&id) else {
                continue;
            };
            let small = s.is_small(self.need);
            used += if small { one } else { s.thumb.pixels.len() };
            if used > THUMB_BYTES {
                self.more = true;
                break;
            }
            if !small || self.inflight.get(&id).is_some_and(|r| !r.late) {
                continue;
            }
            let Some(file) = self.row(pos as u32).and_then(|r| r.file.clone()) else {
                continue;
            };
            if free == 0 {
                self.more = true;
                break;
            }
            free -= 1;
            self.next_request += 1;
            let request = Request {
                pos: pos as u32,
                number: self.next_request,
                cover: self.need,
                file: file.clone(),
                late: false,
                larger: true,
            };
            self.inflight.insert(id, request);
            plan.larger.push((id, file, self.next_request));
        }
    }

    /// The rows of a page arrived. Keeps at most `MAX_PAGES` pages: the pages farthest from the view go.
    /// An import can give an item another current file (LIB-050): its thumbnail or its failed mark is then the one of
    /// the old file.
    pub fn page_loaded(&mut self, page: usize, mut rows: Vec<Row>) {
        self.loading.remove(&page);
        for r in &mut rows {
            let Some(f) = &r.file else {
                // The picture of an item with no good file would be an old one.
                self.thumbs.remove(r.id);
                continue;
            };
            if self.seen.get(&r.id) == Some(&f.sha256) {
                (r.unseen, r.changed) = (false, false);
            }
            if let Some(s) = self.thumbs.map.get_mut(&r.id)
                && s.file != f.sha256
            {
                s.cover = 0;
            }
            if self.failed.get(&r.id).is_some_and(|m| m.1 != *f) {
                self.failed.remove(&r.id);
            }
        }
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

    /// VIEW-016: somebody looked at the item at `pos` with the file `sha`, or with each file for `None`. `false`: its row has no
    /// mark, so there is nothing to write.
    fn look(&mut self, pos: u32, sha: Option<[u8; 32]>) -> bool {
        let Some(id) = self.id(pos) else {
            return false;
        };
        if let Some(sha) = sha {
            self.seen.insert(id, sha);
        }
        let page = self.pages.get_mut(&(pos as usize / PAGE));
        let Some(row) = page.and_then(|p| p.get_mut(&id)) else {
            return true;
        };
        // The new row of a changed file can be on its way.
        if sha.is_some() && row.file.as_ref().map(|f| f.sha256) != sha {
            return true;
        }
        let had = row.unseen || row.changed;
        (row.unseen, row.changed) = (false, false);
        had
    }

    /// VIEW-016: the rows of the items `ids` changed in the database. Gives their loaded pages with the items to load again.
    /// The old rows and thumbnails show until the new ones come.
    fn changed_pages(&mut self, ids: &[i64]) -> Vec<(usize, Vec<i64>)> {
        self.again.extend(&self.loading);
        let has = |p: &HashMap<i64, Row>| ids.iter().any(|id| p.contains_key(id));
        let pages = self.pages.iter().filter(|(_, p)| has(p));
        let mut pages: Vec<_> = pages.map(|(&n, _)| n).collect();
        pages.retain(|&n| self.loading.insert(n));
        let ids = |g: &Self, n| g.page_range(n).filter_map(|p| g.id(p)).collect();
        pages.into_iter().map(|n| (n, ids(self, n))).collect()
    }

    /// The load of a page failed. The page is not stored: the next plan asks for it again.
    pub fn page_failed(&mut self, page: usize) {
        self.loading.remove(&page);
    }

    /// The thumbnail of request `request` of `id` arrived, or failed with a reason for the owner. Returns the
    /// positions of the cells that change: the cell of the request first, then the cells whose thumbnails went for the
    /// memory limit. No position: the item has another file now, and the next plan asks for its thumbnail, or it has no larger
    /// picture. A request that a
    /// newer one of the item replaced changes nothing and gives `None`. The same applies to
    /// a stopped request, but not when its cell still shows and its thumbnail came: its error can be the stop.
    pub fn thumb_done(
        &mut self,
        id: i64,
        request: u64,
        result: Result<Thumb, String>,
    ) -> Option<Vec<u32>> {
        let r = self.inflight.get(&id).filter(|r| r.number == request)?;
        let Request {
            pos,
            cover,
            file,
            larger,
            ..
        } = r.clone();
        let stopped = r.late && result.is_err();
        self.inflight.remove(&id);
        if stopped {
            return None;
        }
        let row = self.row(pos).filter(|r| r.id == id);
        let now = row.and_then(|r| r.file.as_ref());
        // The picture depends only on the content, and an error also on the time and the size in the request.
        if now.is_some_and(|f| f.sha256 != file.sha256 || result.is_err() && *f != file) {
            return Some(Vec::new());
        }
        let mut changed = vec![pos];
        match result {
            Ok(thumb) => {
                let new = Stored {
                    pos,
                    // The next size of the cells can need no more pixels than these.
                    cover: cover.max(thumb.width.min(thumb.height)),
                    tried: if larger { cover } else { 0 },
                    thumb,
                    file: file.sha256,
                };
                self.more |= new.is_small(self.need);
                let window = self.window();
                changed.extend(self.thumbs.put(id, new, &self.near, &window));
            }
            Err(_) if larger => {
                // There is none. The thumbnail stays.
                if let Some(s) = self.thumbs.map.get_mut(&id) {
                    s.tried = cover;
                }
                changed.clear();
            }
            Err(why) => {
                self.failed.insert(id, (why, file));
            }
        }
        Some(changed)
    }

    /// True while request `request` of `id` runs: no result and no stop came for it.
    pub fn running(&self, id: i64, request: u64) -> bool {
        self.inflight.get(&id).is_some_and(|r| r.number == request)
    }

    /// The range of positions of a page.
    pub fn page_range(&self, page: usize) -> Range<u32> {
        (page * PAGE).min(self.len()) as u32..((page + 1) * PAGE).min(self.len()) as u32
    }

    /// A new grid order, after a trash or an import. The pages go, because each position can have another
    /// item now. The decoded thumbnails and the failed marks stay: their key is the item. `changes`
    /// is [`changes`] from the old order. Returns the items of the running thumbnail requests, which the caller stops.
    fn reload(&mut self, entries: Vec<Entry>, changes: &[Change]) -> Vec<i64> {
        let running = self.replace(entries, |pos| moved(changes, pos));
        self.follow(changes);
        running
    }

    /// [`Grid::reload`] with the reverse of the entries: the view goes to the top.
    fn turn(&mut self, entries: Vec<Entry>) -> Vec<i64> {
        let len = entries.len();
        let running = self.replace(entries, |pos| (len - 1).checked_sub(pos));
        self.at.value = 0.0;
        self.follow(&[]);
        running
    }

    fn replace(
        &mut self,
        entries: Vec<Entry>,
        new_pos: impl Fn(usize) -> Option<usize>,
    ) -> Vec<i64> {
        self.starts = starts(&entries).into();
        self.entries = entries.into();
        self.pages.clear();
        self.loading.clear();
        self.again.clear();
        // The thumbnail of an item that went is the first that the store drops. An undo can use it until then.
        for s in self.thumbs.map.values_mut() {
            let old = (s.pos != GONE).then_some(s.pos as usize);
            s.pos = old.and_then(&new_pos).map_or(GONE, |p| p as u32);
        }
        self.inflight.drain().map(|(id, _)| id).collect()
    }

    /// Moves the view so that the first full row in view stays at its place. The first of its items that is still there
    /// counts, or else the next item after the row. A view at the top stays at the top, so that it shows new photos.
    fn follow(&mut self, changes: &[Change]) {
        let len = self.len();
        let new = Layout::new(
            len,
            Rc::clone(&self.starts),
            self.columns,
            self.layout.row,
            self.layout.split,
        );
        let old = std::mem::replace(&mut self.layout, new);
        if self.at.page <= 0.0 || len == 0 {
            self.near.view = 0..0;
            // The next items start at the top.
            self.at.value = 0.0;
            return;
        }
        self.keep(&old, |first| {
            // After the end of a change, the next item is still there.
            let change = changes.iter().find(|c| c.old.contains(&first));
            let pos = change.map_or(first, |c| c.old.end);
            moved(changes, pos).map_or(len - 1, |p| p.min(len - 1))
        });
        self.near.view = self.cells(&self.at);
    }

    /// The first full row of the view in the layout `old` keeps its place in the layout of now. `now` gives the new
    /// position of its first item.
    fn keep(&mut self, old: &Layout, now: impl Fn(usize) -> usize) {
        self.at.upper = self.layout.height().max(self.at.page);
        if self.at.value > 0.0 {
            let first = old.first_full(self.at.value);
            let below = old.place(first).0 - self.at.value;
            self.at.value = self.layout.keep(now(first), below, self.at.page);
        }
    }

    /// Shows the view with this [`Layout::split`]. The first full row in view stays at its place.
    fn set_split(&mut self, split: Option<Kind>) {
        self.split = split;
        let new = self.layout(self.layout.columns, self.layout.row);
        let old = std::mem::replace(&mut self.layout, new);
        if self.at.page > 0.0 && !old.is_empty() {
            self.keep(&old, |first| first);
        }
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
    /// Starts the decode of a stored picture of `file` with more pixels than the thumbnail, as [`Source::thumb`] does. It
    /// never decodes the original. Without such a picture, `reply` gets an error.
    fn larger(&self, file: &FileRef, cover: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let _ = (file, cover);
        reply.send(Err(NO_LARGER.into()));
        Box::new(|| {})
    }
    /// The texts of the cell of item `id`, when the cell shows its name.
    fn caption(&self, id: i64) -> Option<Caption> {
        let _ = id;
        None
    }
    /// Loads the details of `pic` off the UI thread, then calls [`GridModel::details_done`] with `request` on
    /// the UI thread. A source with series and versions also fills them ([`vernicia_core::item::sets`]).
    fn details(&self, model: &GridModel, request: u64, pic: Pic) {
        let _ = (model, request, pic);
    }
    /// Loads the versions of item `id` off the UI thread for a menu, and gives them to `reply` on the UI thread. An error gives
    /// nothing.
    fn versions(&self, id: i64, reply: Box<dyn FnOnce(Vec<Part>)>) {
        let _ = (id, reply);
    }
    /// Moves the items `ids` to the trash, or with `restore` back from it, off the UI thread (LIB-012). Then calls
    /// [`GridModel::trash_done`] on the UI thread with the result and the new grid order.
    fn trash(&self, model: &GridModel, ids: Vec<i64>, restore: bool) {
        let _ = (model, ids, restore);
    }
    /// VIEW-032: moves the pictures of the series with the main picture `main` to the trash, without `main`. For the rest, as
    /// [`Source::trash`].
    fn trash_others(&self, model: &GridModel, main: i64) {
        let _ = (model, main);
    }
    /// [`Source::trash`] back from the trash, after [`Source::trash_others`]. The pictures are in the series `before` again.
    fn restore_others(&self, model: &GridModel, ids: Vec<i64>, before: Before) {
        let _ = (model, ids, before);
    }
    /// VIEW-032: makes `item` the main picture of its series in the place of `cover`, off the UI thread. Then calls
    /// [`GridModel::cover_done`] on the UI thread, and gives the reason of an error to `failed`.
    fn set_cover(&self, model: &GridModel, item: i64, cover: i64, failed: Box<dyn FnOnce(String)>) {
        let _ = (model, item, cover, failed);
    }
    /// LIB-046: runs `what` off the UI thread. Then calls [`GridModel::series_done`] on the UI thread with the result and the new
    /// grid order.
    fn series(&self, model: &GridModel, what: Series) {
        let _ = (model, what);
    }
    /// Finds the file of `pic` and checks it, off the UI thread (B7). Then gives its absolute path
    /// or the reason to `reply` on the UI thread. A source of locked pictures keeps this default: it gives no path.
    fn location(&self, pic: Pic, reply: LocationReply) {
        let _ = (pic, reply);
    }
    /// VIEW-016: writes that somebody looked at these pictures. It does not wait.
    fn look(&self, looks: Vec<Look>) {
        let _ = looks;
    }
    /// VIEW-017: reads the items that nobody looked at yet, after each look that [`Source::look`] got before. Then it gives them
    /// to [`GridModel::unseen_done`] on the UI thread, in the order of [`vernicia_core::grid::unseen`].
    fn unseen(&self, model: &GridModel, request: u64) {
        let _ = (model, request);
    }
    /// Gives to `reply` on the UI thread whether one of the items `ids` has an orange or a red dot.
    fn has_dot(&self, ids: Vec<i64>, reply: Box<dyn FnOnce(bool)>) {
        let _ = ids;
        reply(false);
    }
    /// Finds and checks the files of the items `ids` that another program gets, as [`Source::location`]. `reply` gets the
    /// path of each one in the same order, or the reason of the first item that has none. True in `stop` ends it between two
    /// files with an error.
    fn give(&self, ids: Vec<i64>, to: To, stop: Arc<AtomicBool>, reply: GiveReply) {
        let _ = (ids, to, stop);
        reply(Err("these pictures have no file for another program".into()));
    }
    /// Starts the full decode of `file` for the viewer, as [`Source::thumb`] does.
    fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let _ = file;
        reply.send(Err("no viewer helper".into()));
        Box::new(|| {})
    }
    /// Starts the decode of the stored preview of `file` for the viewer, as [`Source::thumb`] does (VIEW-014). Without a
    /// preview, `reply` gets nothing.
    fn stored(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let _ = (file, reply);
        Box::new(|| {})
    }
    /// The library has other items, for example after an import.
    fn changed(&self) {}
    /// Stops the work in the background that reads files of the library (`on`), or lets it go on.
    fn hold(&self, on: bool) {
        let _ = on;
    }
    /// The most [`Source::neighbour`] requests at the same time. 0: this source has no neighbour pictures.
    fn neighbour_workers(&self) -> usize {
        0
    }
    /// Loads the picture of `pic` for the view `view` in the background ([`crate::source::neighbour_image`]), as
    /// [`Source::thumb`] does.
    fn neighbour(&self, pic: Pic, view: (u32, u32), reply: NeighbourReply) -> Box<dyn FnOnce()> {
        let _ = (pic, view, reply);
        Box::new(|| {})
    }
}

/// The items of the last trash. After [`GridModel::trash_others`], also the main picture and the series of before.
pub type UndoState = (Vec<i64>, Option<(i64, Before)>);

/// Takes the result of [`Source::location`].
pub type LocationReply = Box<dyn FnOnce(Result<PathBuf, String>)>;

/// What gets the files of [`Source::give`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum To {
    /// The target of a drag: the file as it is.
    Drag,
    /// A device: a JPG in place of a RAW or BMP file (VIEW-040).
    Cast,
}

/// Takes the result of [`Source::give`].
pub type GiveReply = Box<dyn FnOnce(Result<Vec<PathBuf>, String>)>;

/// The texts of a cell that shows the name of its file (LIB-051).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caption {
    /// The accessible label, before the state of the thumbnail.
    pub label: String,
    /// It shows while the cell has no thumbnail.
    pub name: String,
    /// Two or three words when something is wrong with the files.
    pub mark: Option<&'static str>,
}

/// Takes the result of [`Source::neighbour`] from any thread: the sha256 of the file with the picture, or `None` for a
/// video and for an error.
pub type NeighbourReply = Box<dyn FnOnce(Option<([u8; 32], Thumb)>) + Send>;

/// The receiver of a result: a cell, or the viewer with the image kind.
enum Receiver {
    Cell(i64),
    Viewer {
        full: bool,
    },
    /// A function on the main context, with no grid.
    Call(Box<dyn FnOnce(Result<Thumb, String>) + Send>),
}

/// Takes one thumbnail result from any thread to [`GridModel::thumb_done`] on the main context of the grid.
pub struct ThumbReply {
    model: glib::SendWeakRef<GridModel>,
    context: glib::MainContext,
    to: Receiver,
    request: u64,
}

impl ThumbReply {
    fn new(model: &GridModel, to: Receiver, request: u64) -> Self {
        Self {
            model: model.downgrade().into(),
            context: glib::MainContext::ref_thread_default(),
            to,
            request,
        }
    }

    /// A reply that calls `f` on the main context of this thread.
    pub fn call(f: impl FnOnce(Result<Thumb, String>) + Send + 'static) -> Self {
        Self {
            model: glib::WeakRef::new().into(),
            context: glib::MainContext::ref_thread_default(),
            to: Receiver::Call(Box::new(f)),
            request: 0,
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
            match (to, model.upgrade()) {
                (Receiver::Call(f), _) => f(result),
                (Receiver::Cell(id), Some(m)) => m.thumb_done(id, request, result),
                (Receiver::Viewer { full }, Some(m)) => m.viewer_image_done(request, full, result),
                (_, None) => {}
            }
        });
    }
}

/// What the user has after a new order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// The selected items that still show. The focus stays with its item.
    Selection,
    /// No selection. The focus stays with its item.
    Focus,
    /// No selection, and the focus on the first item.
    Top,
}

/// The part of the glue in a reload. It takes the selection away, calls the second function and gives the user what
/// [`After`] tells. The first function gives the new position of an old one, `None` for an item that went.
pub type KeepSelection = Box<dyn Fn(&dyn Fn(u32) -> Option<u32>, After, &mut dyn FnMut())>;

/// A series got another main picture (VIEW-032). `old` and `new` are one picture when the series has other pictures now.
#[derive(Clone)]
pub struct NewCover {
    pub old: i64,
    pub new: i64,
    /// The versions of the new one ([`vernicia_core::item::sets`]).
    pub versions: Vec<Part>,
}

/// A small picture of the row in the viewer (VIEW-032).
pub enum PartThumb {
    /// Its request runs, with its stop.
    Loads(Option<Box<dyn FnOnce()>>),
    /// `None`: no picture came.
    Ready(Option<Thumb>),
}

/// The state of the list between two signals of one reload: the new order up to `done.new.end`, then the old order from
/// `done.old.end`.
struct Step {
    changes: Rc<Vec<Change>>,
    old_len: usize,
    done: Change,
}

impl Step {
    fn len(&self) -> usize {
        self.done.new.end + self.old_len - self.done.old.end
    }

    /// The position in the new order of the item that is now at `pos`. `None` for an item that a later signal removes.
    fn new_pos(&self, pos: usize) -> Option<usize> {
        match pos.checked_sub(self.done.new.end) {
            Some(after) => moved(&self.changes, after + self.done.old.end),
            None => Some(pos),
        }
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
        /// VIEW-017: the user wants only the items that nobody looked at. The old items show until the first list of them comes.
        /// It notifies after each change of what the filter shows, also with the same value.
        #[property(get)]
        pub new_only: Cell<bool>,
        /// The number of the last [`Source::unseen`]. An older answer changes nothing.
        pub unseen: Cell<u64>,
        /// The items of the last trash that moved some: the Undo button of its toast restores them.
        pub undo: RefCell<Vec<i64>>,
        /// After a trash of the other pictures of a series (VIEW-032): its main picture, and the series of the items in `undo`.
        pub undo_others: RefCell<Option<(i64, Before)>>,
        /// The main picture of the series whose other pictures move to the trash or back.
        pub others: Cell<Option<i64>>,
        /// The Undo of the last command for the series. It comes before `undo`.
        pub undo_series: RefCell<Option<Before>>,
        /// The last toast is the one of `undo`.
        pub toast_undo: Cell<bool>,
        /// A trash or a restore runs. Its end always comes ([`super::GridModel::trash_done`]), or the model goes.
        pub moving: Cell<bool>,
        /// The count of the new orders ([`super::GridModel::reload`]).
        pub orders: Cell<u32>,
        /// [`GridModel::on_order`](super::GridModel::on_order).
        pub on_order: RefCell<Option<Box<dyn Fn()>>>,
        /// The new main picture of a series, until the next order has it.
        pub cover: RefCell<Option<NewCover>>,
        /// [`GridModel::set_peer`](super::GridModel::set_peer).
        pub peer: glib::WeakRef<super::GridModel>,
        /// `orders` at the start of the trash or the restore that runs. `None`: no one runs.
        pub started: Cell<Option<u32>>,
        pub viewer: RefCell<Viewer>,
        /// The small pictures of the row in the viewer ([`GridModel::show_parts`](super::GridModel::show_parts)).
        pub parts: RefCell<HashMap<Pic, PartThumb>>,
        /// The count of the results of `parts`. It notifies after each one.
        #[property(get)]
        pub part_results: Cell<u32>,
        pub viewer_stops: RefCell<Vec<Box<dyn FnOnce()>>>,
        pub neighbours: RefCell<Neighbours>,
        /// The timer of a new size of the window ([`GridModel::set_viewer_view`](super::GridModel::set_viewer_view)).
        pub resized: RefCell<Option<glib::JoinHandle<()>>>,
        /// The timer of the details that did not arrive ([`GridModel::wait_details`](super::GridModel::wait_details)).
        pub late: RefCell<Option<glib::JoinHandle<()>>>,
        pub grid: RefCell<Grid>,
        pub live: RefCell<HashMap<u32, glib::WeakRef<super::GridItem>>>,
        pub source: RefCell<Option<Rc<dyn Source>>>,
        pub stops: RefCell<HashMap<i64, Box<dyn FnOnce()>>>,
        pub planned: Cell<bool>,
        pub keep_selection: RefCell<Option<super::KeepSelection>>,
        /// Only while [`GridModel::reload`](super::GridModel::reload) tells the grid view the changes.
        pub(super) step: RefCell<Option<Step>>,
        /// The looks that are not in the database yet, and the timer until the next write ([`LOOKS`]).
        pub looks: RefCell<HashMap<i64, Option<[u8; 32]>>>,
        pub writes: RefCell<Option<glib::JoinHandle<()>>>,
        /// The only selected picture and its timer ([`SELECTED`]).
        pub selected: RefCell<Option<(i64, glib::JoinHandle<()>)>>,
        /// The timer that ends a fast scroll ([`Grid::rest`]).
        pub rest: RefCell<Option<glib::JoinHandle<()>>>,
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
            let step = self.step.borrow();
            step.as_ref()
                .map_or_else(|| self.grid.borrow().len(), Step::len) as u32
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
    /// `entries` in the order of [`vernicia_core::grid::entries`], as in [`GridModel::reload`].
    pub fn new(entries: Vec<Entry>, source: Rc<dyn Source>) -> Self {
        let m: Self = glib::Object::new();
        *m.imp().grid.borrow_mut() = Grid::new(entries);
        *m.imp().source.borrow_mut() = Some(source);
        m
    }

    /// The cell at `pos`. A live cell object is shared, so a later result reaches the cell on screen.
    pub fn item_at(&self, pos: u32) -> Option<GridItem> {
        if pos >= self.n_items() {
            return None;
        }
        let now = match &*self.imp().step.borrow() {
            Some(step) => step.new_pos(pos as usize),
            None => Some(pos as usize),
        };
        let Some(pos) = now.map(|p| p as u32) else {
            return Some(glib::Object::builder().property("position", GONE).build());
        };
        if let Some(item) = self.imp().live.borrow().get(&pos).and_then(|w| w.upgrade()) {
            return Some(item);
        }
        let item: GridItem = glib::Object::builder().property("position", pos).build();
        self.refresh(&item);
        let mut live = self.imp().live.borrow_mut();
        // Drop the entries of cells that are gone, so the map stays as small as the cells on screen and the selection. The
        // new room is as large as the rest, so the scans for a large selection take a short time.
        if live.len() == live.capacity() {
            live.retain(|_, w| w.upgrade().is_some());
            let room = live.len().max(4096);
            live.reserve(room);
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
        let old = self.imp().rest.take();
        if let Some(old) = old {
            old.abort();
        }
        let rests = self.imp().grid.borrow().rests();
        if let Some(after) = rests {
            let weak = self.downgrade();
            let end = glib::MainContext::ref_thread_default().spawn_local(async move {
                glib::timeout_future(after).await;
                let Some(m) = weak.upgrade() else { return };
                if m.imp().grid.borrow_mut().rest() {
                    m.schedule();
                }
            });
            self.imp().rest.replace(Some(end));
        }
    }

    /// The date ruler of the last view (VIEW-004).
    pub fn ruler(&self) -> Option<Ruler> {
        self.imp().grid.borrow().ruler()
    }

    /// VIEW-008: shows the view with this [`Layout::split`]. [`GridModel::place`] then gives the place in it.
    pub fn set_split(&self, split: Option<Kind>) {
        self.imp().grid.borrow_mut().set_split(split);
    }

    /// The places of the items in rows of `columns` cells of `row` pixels, in the view of now.
    pub fn layout(&self, columns: usize, row: f64) -> Layout {
        self.imp().grid.borrow().layout(columns, row)
    }

    /// The axis of the pressed ruler ([`Grid::axis`]).
    pub fn axis(&self, y: f64, ends: (f64, f64)) -> Option<(Axis, Vec<Mark>)> {
        self.imp().grid.borrow().axis(y, ends)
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
        let thumbs = plan.requests.into_iter().map(|r| (r.0, r.2, r.3, false));
        let larger = plan.larger.into_iter().map(|r| (r.0, r.1, r.2, true));
        for (id, file, request, larger) in thumbs.chain(larger) {
            let reply = ThumbReply::new(self, Receiver::Cell(id), request);
            let stop = match larger {
                true => source.larger(&file, plan.need, reply),
                false => source.thumb(&file, plan.cover, reply),
            };
            // A source can give the result during the call (for example `Closed` of a closed cache). Then the
            // request is done, and its stop must not stay: a later cancel would stop nothing that runs.
            if self.imp().grid.borrow().running(id, request) {
                self.imp().stops.borrow_mut().insert(id, stop);
            }
        }
    }

    /// [`GridModel::page_loaded`] for a load of `page` that starts now. When the grid gets another order in this time, the call
    /// does nothing: `page` has other items then, and the model asks for them.
    pub fn page_reply(&self, page: usize) -> impl FnOnce(Option<Vec<Row>>) + use<> {
        let model = self.downgrade();
        let order = Rc::clone(&self.imp().grid.borrow().entries);
        move |rows| {
            let same = |m: &Self| Rc::ptr_eq(&order, &m.imp().grid.borrow().entries);
            if let Some(m) = model.upgrade().filter(same) {
                m.page_loaded(page, rows);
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
        let (range, again) = {
            let mut g = self.imp().grid.borrow_mut();
            let again = g
                .again
                .remove(&page)
                .then(|| rows.iter().map(|r| r.id).collect());
            g.page_loaded(page, rows);
            (g.page_range(page), again)
        };
        for pos in range {
            self.refresh_at(pos);
        }
        self.schedule();
        if let Some(ids) = again {
            let ids: Vec<i64> = ids;
            self.load_again(&ids);
        }
    }

    /// Loads the pages of the items `ids` again.
    fn load_again(&self, ids: &[i64]) {
        let pages = self.imp().grid.borrow_mut().changed_pages(ids);
        let source = self.imp().source.borrow().clone();
        if let Some(source) = source {
            for (page, ids) in pages {
                source.rows(self, page, ids);
            }
        }
    }

    /// VIEW-016: another program changed these files, and the database has their new values. The grid gets the new rows and
    /// then the new thumbnails. The viewer opens its picture again when it has the old file.
    pub fn files_changed(&self, new: &[New]) {
        if let Some(peer) = self.imp().peer.upgrade() {
            peer.take_changed(new);
        }
        self.take_changed(new);
        let source = self.imp().source.borrow().clone();
        if let Some(s) = source {
            s.changed();
        }
    }

    fn take_changed(&self, new: &[New]) {
        let ids: Vec<i64> = new.iter().map(|n| n.item).collect();
        self.load_again(&ids);
        for n in new {
            let sha = Some(n.file.sha256);
            let mut g = self.imp().grid.borrow_mut();
            if g.seen.get(&n.item) != sha.as_ref() {
                g.seen.remove(&n.item);
            }
            drop(g);
            self.imp().neighbours.borrow_mut().check(n.item.into(), sha);
        }
        let shown = self.viewer_pos();
        let shown = shown.and_then(|p| Some((p, self.imp().grid.borrow().id(p)?)));
        let shown = shown.and_then(|(pos, id)| Some((pos, new.iter().find(|n| n.item == id)?)));
        // The viewer can show another picture of the series or another version: that one stays.
        let flipped = self.viewer_flipped().is_some();
        let old = |file: &FileRef| {
            let viewer = self.imp().viewer.borrow();
            let details = viewer.details();
            details.is_none_or(|d| d.file.as_ref() != Some(file))
        };
        if let Some((pos, new)) = shown.filter(|(_, n)| !flipped && old(&n.file)) {
            // The picture of the old file does not come back for a moment.
            self.imp().grid.borrow_mut().thumbs.remove(new.item);
            self.open_viewer(pos);
        } else {
            self.load_neighbours();
        }
    }

    /// `peer` shows items of the same library in another grid. The two tell each other the looks, and this one tells the changed
    /// files and the hold of the neighbour pictures.
    pub fn set_peer(&self, peer: &GridModel) {
        self.imp().peer.set(Some(peer));
        peer.imp().peer.set(Some(self));
    }

    /// `f` runs after each new order: the items of the library changed.
    pub fn on_order(&self, f: impl Fn() + 'static) {
        self.imp().on_order.replace(Some(Box::new(f)));
    }

    /// A thumbnail result arrived on the UI thread. The stop of the item goes only with the result of its own
    /// request.
    pub fn thumb_done(&self, id: i64, request: u64, result: Result<Thumb, String>) {
        let changed = self.imp().grid.borrow_mut().thumb_done(id, request, result);
        let Some(changed) = changed else { return };
        self.imp().stops.borrow_mut().remove(&id);
        if changed.is_empty() || self.imp().grid.borrow().more {
            self.schedule();
        }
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
        let id = self.imp().grid.borrow().id(pos);
        let source = self.imp().source.borrow().clone();
        let mut caption = id.and_then(|id| source?.caption(id));
        let (label, marks, video, thumb) = {
            let mut g = self.imp().grid.borrow_mut();
            let row = g.row(pos).cloned();
            (
                {
                    // A helper could not make the picture.
                    let failed = id.is_some_and(|id| g.failed.contains_key(&id));
                    if let Some(c) = caption.as_mut().filter(|_| failed) {
                        c.mark = c.mark.or(Some("Not readable"));
                    }
                    g.label_with(pos, caption.as_ref().map(|c| c.label.clone()))
                },
                row.as_ref().map(|r| g.marks(r)).unwrap_or_default(),
                (row.as_ref().filter(|r| r.video))
                    .map(|r| r.seconds.map(length_text).unwrap_or_default()),
                g.thumb(pos),
            )
        };
        *item.imp().video.borrow_mut() = video;
        *item.imp().caption.borrow_mut() = caption;
        item.set_state(label, marks, thumb);
    }

    /// The setting *Indicators* (SET-007).
    pub fn set_indicators(&self, on: bool) {
        if std::mem::replace(&mut self.imp().grid.borrow_mut().plain, !on) == on {
            let live: Vec<u32> = self.imp().live.borrow().keys().copied().collect();
            live.into_iter().for_each(|pos| self.refresh_at(pos));
        }
    }

    /// LIB-012: moves the items at `positions` (the selection of the grid) to the trash. While the viewer is open, it
    /// moves the item of the viewer. While a trash or a restore runs, it does nothing: the positions can be old, and the
    /// result would replace the Undo of the first one.
    pub fn trash(&self, positions: &[u32]) {
        self.trash_ids(self.ids(positions));
    }

    /// [`GridModel::trash`] of the items `ids`, which another grid of the same library can have.
    pub fn trash_ids(&self, ids: Vec<i64>) {
        let source = self.imp().source.borrow().clone();
        if let (false, false, Some(source)) = (self.trash_runs(), ids.is_empty(), source) {
            self.imp().moving.set(true);
            self.imp().started.set(Some(self.orders()));
            source.trash(self, ids, false);
        }
    }

    /// The main picture of the series that the viewer goes through, also while another picture of it shows.
    pub fn main_picture(&self) -> Option<i64> {
        let viewer = self.imp().viewer.borrow();
        let on = !viewer.private && viewer.has_set(SetKind::Series);
        self.viewer_item().filter(|_| on)
    }

    /// VIEW-032: moves the pictures of the series with the main picture `main` to the trash, without `main`. While a trash, a
    /// restore or another such change runs, it does nothing.
    pub fn trash_others(&self, main: i64) {
        let source = self.imp().source.borrow().clone();
        if let (false, Some(source)) = (self.trash_runs(), source) {
            self.imp().moving.set(true);
            self.imp().started.set(Some(self.orders()));
            self.imp().others.set(Some(main));
            source.trash_others(self, main);
        }
    }

    /// LIB-046: runs a command for the series. While a trash, a restore or another such change runs, it does nothing.
    pub fn series(&self, what: Series) {
        let source = self.imp().source.borrow().clone();
        if let (false, Some(source)) = (self.trash_runs(), source) {
            self.imp().moving.set(true);
            self.imp().started.set(Some(self.orders()));
            source.series(self, what);
        }
    }

    /// The end of [`GridModel::series`] arrived on the UI thread. `entries` and the result: as for [`GridModel::trash_done`].
    pub fn series_done(
        &self,
        done: Result<(Series, Option<Done>), String>,
        entries: Option<Vec<Entry>>,
    ) -> bool {
        let stale = (self.imp().started.take()).is_some_and(|n| n != self.orders());
        if let Some(entries) = entries.filter(|_| !stale) {
            self.take_order(entries, After::Selection);
        }
        self.imp().moving.set(false);
        let done = done.map(|(what, done)| {
            let count = done.as_ref().map_or(0, |d| d.count);
            let before = done.map(|d| d.before);
            self.imp().toast_undo.set(before.is_some());
            self.imp().undo_series.replace(before);
            (what, count)
        });
        if done.is_err() {
            // The Undo of the command before stays.
            self.imp().toast_undo.set(false);
        }
        *self.imp().toast.borrow_mut() = series_text(&done);
        self.notify_toast();
        stale
    }

    /// The items that an action works on: the item of the open viewer, else the items at `positions`.
    pub fn ids(&self, positions: &[u32]) -> Vec<i64> {
        let pos = self.imp().viewer.borrow().pos();
        let g = self.imp().grid.borrow();
        match pos {
            Some(p) => g.id(p).into_iter().collect(),
            None => positions.iter().filter_map(|&p| g.id(p)).collect(),
        }
    }

    /// The pictures that a command for single files works on: the one that the viewer shows, also of a series or a version, else
    /// the items at `positions`.
    pub fn pics(&self, positions: &[u32]) -> Vec<Pic> {
        match self.viewer_flipped() {
            Some(pic) => vec![pic],
            None => self.ids(positions).into_iter().map(Pic::from).collect(),
        }
    }

    /// The item that shows and the main picture of its series, when the first one can take the place of the second one
    /// (VIEW-032). `pic`: another picture of the row.
    pub fn new_cover(&self, pic: Option<Pic>) -> Option<(i64, i64)> {
        let pic = pic.or_else(|| self.viewer_pic())?;
        let viewer = self.imp().viewer.borrow();
        if viewer.private || !viewer.can_be_main(pic) {
            return None;
        }
        Some((pic.item, self.viewer_item()?))
    }

    /// VIEW-032: makes `item` the main picture of its series in the place of `cover`. While a trash, a restore or another such
    /// change runs, it does nothing.
    pub fn set_cover(&self, item: i64, cover: i64, failed: Box<dyn FnOnce(String)>) {
        let source = self.imp().source.borrow().clone();
        if let (false, Some(source)) = (self.trash_runs(), source) {
            self.imp().moving.set(true);
            self.imp().started.set(Some(self.orders()));
            source.set_cover(self, item, cover, failed);
        }
    }

    /// The end of [`GridModel::set_cover`] arrived on the UI thread. `done`: the change and the new grid order. The viewer stays
    /// open at its picture. True: as for [`GridModel::trash_done`], the caller reads the order again.
    pub fn cover_done(&self, done: Option<(NewCover, Vec<Entry>)>) -> bool {
        let stale = (self.imp().started.take()).is_some_and(|n| n != self.orders());
        self.imp().moving.set(false);
        if let Some((cover, entries)) = done {
            self.keep_viewer(cover);
            if !stale {
                self.take_order(entries, After::Selection);
            }
        }
        self.viewer_changed();
        stale
    }

    /// The next order closes no viewer, also not the one on the page of the events.
    fn keep_viewer(&self, cover: NewCover) {
        if let Some(peer) = self.imp().peer.upgrade() {
            peer.imp().cover.replace(Some(cover.clone()));
        }
        self.imp().cover.replace(Some(cover));
    }

    /// VIEW-016: somebody looked at the item at `pos` ([`Grid::look`]). The dots go at once, and the database gets the looks of
    /// a fast run together.
    fn look(&self, pos: u32, sha: Option<[u8; 32]>) {
        let id = {
            let mut g = self.imp().grid.borrow_mut();
            let id = g.id(pos);
            id.filter(|_| g.look(pos, sha))
        };
        let Some(id) = id else { return };
        self.refresh_at(pos);
        if let Some(peer) = self.imp().peer.upgrade() {
            let pos = {
                let mut g = peer.imp().grid.borrow_mut();
                let pos = g.entries.iter().position(|e| e.id == id);
                pos.map(|p| p as u32).filter(|&p| g.look(p, sha))
            };
            pos.iter().for_each(|&p| peer.refresh_at(p));
        }
        self.imp().looks.borrow_mut().insert(id, sha);
        if self.imp().writes.borrow().is_some() {
            return;
        }
        let weak = self.downgrade();
        let end = glib::MainContext::ref_thread_default().spawn_local(async move {
            while weak.upgrade().is_some_and(|m| m.write_looks()) {
                glib::timeout_future(LOOKS).await;
            }
            if let Some(m) = weak.upgrade() {
                m.imp().writes.take();
            }
        });
        self.imp().writes.replace(Some(end));
    }

    /// `false`: there was nothing to write.
    fn write_looks(&self) -> bool {
        let looks = self.imp().looks.take();
        let source = self.imp().source.borrow().clone();
        match source {
            Some(source) if !looks.is_empty() => {
                source.look(looks.into_iter().collect());
                true
            }
            _ => false,
        }
    }

    /// The sha256 of the file that the cell at `pos` shows.
    fn file_at(&self, pos: u32) -> Option<[u8; 32]> {
        let g = self.imp().grid.borrow();
        Some(g.row(pos)?.file.as_ref()?.sha256)
    }

    /// VIEW-016: the selection of the grid changed. `only` is the position of the only selected picture. It counts as looked at
    /// when it stays the only one for [`SELECTED`].
    pub fn selection_changed(&self, only: Option<u32>) {
        let item = only.and_then(|p| self.item_at(p));
        let id = only.and_then(|p| self.imp().grid.borrow().id(p));
        let old = self.imp().selected.take();
        if let Some((old_id, timer)) = old {
            if Some(old_id) == id {
                self.imp().selected.replace(Some((old_id, timer)));
                return;
            }
            timer.abort();
        }
        let (Some(id), Some(item)) = (id, item) else {
            return;
        };
        let weak = self.downgrade();
        let timer = glib::MainContext::ref_thread_default().spawn_local(async move {
            glib::timeout_future(SELECTED).await;
            if let Some(m) = weak.upgrade() {
                // A new order can move the item.
                let pos = item.position();
                m.look(pos, m.file_at(pos));
            }
        });
        self.imp().selected.replace(Some((id, timer)));
    }

    /// The command *Mark as Seen* for the items at `positions` (VIEW-016).
    pub fn mark_seen(&self, positions: &[u32]) {
        for &pos in positions {
            self.look(pos, None);
        }
    }

    /// Gives to `reply` whether one of the items at `positions` has an orange or a red dot. The database gives the answer for
    /// the pages that are not loaded.
    pub fn has_dot(&self, positions: &[u32], reply: Box<dyn FnOnce(bool)>) {
        let mut ids = Vec::new();
        let dot = {
            let g = self.imp().grid.borrow();
            if g.plain {
                // The answer would tell that a file changed.
                drop(g);
                return reply(false);
            }
            positions.iter().any(|&p| match g.row(p) {
                Some(r) => r.unseen || r.changed,
                None => {
                    ids.extend(g.id(p));
                    false
                }
            })
        };
        let source = self.imp().source.borrow().clone();
        match source {
            Some(source) if !dot && !ids.is_empty() => source.has_dot(ids, reply),
            _ => reply(dot),
        }
    }

    /// [`Source::location`] of `pic`.
    pub fn location(&self, pic: Pic, reply: LocationReply) {
        let source = self.imp().source.borrow().clone();
        if let Some(source) = source {
            source.location(pic, reply);
        }
    }

    /// [`Source::versions`] of the item at `pos`.
    pub fn versions(&self, pos: u32, reply: Box<dyn FnOnce(Vec<Part>)>) {
        let source = self.imp().source.borrow().clone();
        let id = self.imp().grid.borrow().id(pos);
        if let (Some(source), Some(id)) = (source, id) {
            source.versions(id, reply);
        }
    }

    /// [`Source::give`] of the items `ids`.
    pub fn give(&self, ids: Vec<i64>, to: To, stop: Arc<AtomicBool>, reply: GiveReply) {
        let source = self.imp().source.borrow().clone();
        match source {
            Some(source) => source.give(ids, to, stop, reply),
            None => reply(Err("no library is open".into())),
        }
    }

    /// The model of the locked view: its viewer writes no line to the log (VLT-023).
    pub fn set_private(&self) {
        self.imp().viewer.borrow_mut().private = true;
    }

    /// The model shows one file: its viewer goes to no other one of a series or of the versions.
    pub fn set_single(&self) {
        self.imp().viewer.borrow_mut().single = true;
    }

    /// The model of the page of the trash: the panel tells the folder from which the file was deleted.
    pub fn set_in_trash(&self) {
        self.imp().viewer.borrow_mut().in_trash = true;
    }

    /// Another number after each new order: an order that was read before the last one can have a locked item.
    pub fn orders(&self) -> u32 {
        self.imp().orders.get()
    }

    /// True while a trash or a restore runs.
    pub fn trash_runs(&self) -> bool {
        self.imp().moving.get()
    }

    /// True when [`GridModel::undo_trash`] has items to restore. After a trash that moved nothing, these are the items of
    /// the trash before it.
    pub fn can_undo(&self) -> bool {
        !self.trash_runs()
            && (self.imp().undo_series.borrow().is_some() || !self.imp().undo.borrow().is_empty())
    }

    /// The Undo button of the toast: restores the items of the last trash that moved some. The items that do not come
    /// back keep their Undo.
    pub fn undo_trash(&self) {
        if !self.can_undo() {
            return;
        }
        // An undo that fails goes too: else no Ctrl+Z reaches the undo of the trash.
        let series = self.imp().undo_series.take();
        if let Some(before) = series {
            self.series(Series::Undo(before));
            return;
        }
        let ids = self.imp().undo.borrow().clone();
        let source = self.imp().source.borrow().clone();
        if let Some(source) = source {
            self.imp().moving.set(true);
            self.imp().started.set(Some(self.orders()));
            let before = self.imp().undo_others.borrow().clone();
            match before {
                Some((main, before)) => {
                    self.imp().others.set(Some(main));
                    source.restore_others(self, ids, before);
                }
                None => source.trash(self, ids, true),
            }
        }
    }

    /// What [`GridModel::undo_trash`] restores.
    pub fn undo_state(&self) -> UndoState {
        let imp = self.imp();
        (imp.undo.borrow().clone(), imp.undo_others.borrow().clone())
    }

    /// Takes the [`GridModel::undo_state`] of an earlier model of the same library.
    pub fn set_undo(&self, (ids, series): UndoState) {
        self.imp().undo.replace(ids);
        self.imp().undo_others.replace(series);
    }

    /// The items `ids` went out of the trash in another way (LIB-051): the Undo has them no more.
    pub fn forget_undo(&self, ids: &[i64]) {
        let ids: HashSet<_> = ids.iter().collect();
        self.imp().undo.borrow_mut().retain(|i| !ids.contains(i));
    }

    /// True when the last toast has the Undo button: the trash moved at least one item, or a restore left at least one
    /// in the trash.
    pub fn toast_has_undo(&self) -> bool {
        self.imp().toast_undo.get()
    }

    /// The result of a trash or a restore arrived on the UI thread, with the new grid order (`None` when its read
    /// failed). The grid shows the new order, and the toast tells the result. True: the grid got another order in this
    /// time, for example after a lock of pictures. `entries` can then have a locked item, so the grid does not take it,
    /// and the caller reads the order again and gives it to [`GridModel::reload`]. After [`GridModel::trash_others`] and its
    /// Undo, an open viewer stays, and it shows the main picture when it was at this series.
    pub fn trash_done(
        &self,
        restore: bool,
        mut moved: Result<Moved, String>,
        entries: Option<Vec<Entry>>,
    ) -> bool {
        let stale = (self.imp().started.take()).is_some_and(|n| n != self.orders());
        let others = self.imp().others.take();
        if let Some(main) = others.filter(|_| entries.is_some()) {
            self.keep_viewer(NewCover {
                old: main,
                new: main,
                versions: Vec::new(),
            });
        }
        if let Some(entries) = entries.filter(|_| !stale) {
            // After a trash, a key repeat of Delete finds no selection. An item that did not move leaves the selection
            // too: the next try would take the Undo of the items that moved.
            self.take_order(
                entries,
                if restore || others.is_some() {
                    After::Selection
                } else {
                    After::Focus
                },
            );
        }
        self.imp().moving.set(false);
        // A trash that moved nothing keeps the Undo of the one before, but its toast has no button.
        let undo = match (&moved, restore) {
            (Ok(m), false) if !m.done.is_empty() => Some(m.done.clone()),
            (Ok(m), true) => {
                let failed = m.failed.iter().map(|(id, _)| id);
                Some(failed.chain(&m.left).copied().collect())
            }
            (Err(_), true) => Some(self.imp().undo.take()),
            _ => None,
        };
        let button = undo.as_ref().is_some_and(|ids| !ids.is_empty());
        self.imp().toast_undo.set(button);
        if let Some(undo) = undo {
            self.imp().undo.replace(undo);
            if !restore {
                let series = moved.as_mut().ok().and_then(|m| m.series.take());
                self.imp().undo_others.replace(others.zip(series));
            }
            // The last command has the Undo.
            self.imp().undo_series.take();
        }
        *self.imp().toast.borrow_mut() = trash_text(restore, &moved);
        self.notify_toast();
        stale
    }

    /// Shows the new grid order `entries`, and each cell loads its data again. The decoded thumbnails stay, so a cell
    /// that keeps its item shows its thumbnail. An open viewer closes, because its position can have another item now, and
    /// the selection is then empty.
    ///
    /// The grid view gets only the changes, and an item keeps its cell object. Thus the focus and the view stay with
    /// their items. A change of all items has two more problems in a large library. GTK then calculates the new position of
    /// the view with 32 bits, and the product overflows. It also asks for the object of each item.
    pub fn reload(&self, entries: Vec<Entry>) {
        self.imp().orders.set(self.orders().wrapping_add(1));
        self.take_order(entries, After::Selection);
    }

    /// Shows the order without `ids`, when the read of the new order failed after a lock: no locked picture stays.
    pub fn leave_out(&self, ids: &[i64]) {
        let ids: HashSet<i64> = ids.iter().copied().collect();
        let mut left = self.imp().grid.borrow().library().to_vec();
        left.retain(|e| !ids.contains(&e.id));
        self.reload(left);
    }

    /// Shows no item and drops each picture: the page of the trash keeps no picture of a file after the user left it.
    pub fn clear(&self) {
        self.reload(Vec::new());
        let mut g = self.imp().grid.borrow_mut();
        g.thumbs = Store::default();
        g.failed.clear();
    }

    /// The library has the items `entries`, the newest first. With the filter, only the items that already show stay, until
    /// the source tells the new ones. So no item shows that is not in `entries`.
    fn take_order(&self, entries: Vec<Entry>, after: After) {
        let cover = self.imp().cover.borrow().as_ref().map(|c| (c.old, c.new));
        let list = {
            let mut g = self.imp().grid.borrow_mut();
            let list = match &g.all {
                Some(_) => {
                    let mut shown = g.turned(g.entries.to_vec());
                    // The new main picture of a series shows in the place of the old one.
                    let new = cover.filter(|c| shown.iter().any(|e| e.id == c.0));
                    let new = new.and_then(|c| entries.iter().find(|e| e.id == c.1));
                    if let Some(new) = new.filter(|n| !shown.contains(n)) {
                        shown.push(*new);
                        shown.sort_unstable_by_key(key);
                    }
                    let list = both(&entries, &shown);
                    g.all = Some(entries.into());
                    list
                }
                None => entries,
            };
            g.turned(list)
        };
        self.show_order(list, after);
        let source = self.imp().source.borrow().clone();
        if let Some(s) = source {
            s.changed();
        }
        if let Some(f) = &*self.imp().on_order.borrow() {
            f();
        }
        // The user looked at the picture of a new cover, so the filter would hide it at once.
        if self.new_only() && cover.is_none() {
            self.ask_unseen();
        }
    }

    /// VIEW-017: shows the oldest item first, or the newest one. The view goes to the top.
    pub fn set_oldest_first(&self, on: bool) {
        let list = {
            let mut g = self.imp().grid.borrow_mut();
            if std::mem::replace(&mut g.oldest, on) == on || g.len() == 0 {
                return;
            }
            g.entries.iter().rev().copied().collect()
        };
        self.show_order(list, After::Top);
    }

    /// VIEW-017: shows only the items that nobody looked at yet, or each item. An item that gets a look stays until the next
    /// order.
    pub fn set_new_only(&self, on: bool) {
        if self.new_only() == on {
            return;
        }
        self.imp().new_only.set(on);
        if on {
            self.ask_unseen();
        } else {
            let all = {
                let mut g = self.imp().grid.borrow_mut();
                g.all.take().map(|all| g.turned(all.to_vec()))
            };
            if let Some(all) = all {
                self.show_order(all, After::Selection);
            }
        }
        self.notify_new_only();
    }

    /// [`GridModel::set_new_only`] with the known items `unseen`, for a new model.
    pub fn show_new_only(&self, unseen: Vec<Entry>) {
        self.imp().new_only.set(true);
        self.unseen_done(self.imp().unseen.get(), Some(unseen));
    }

    fn ask_unseen(&self) {
        let request = self.imp().unseen.get() + 1;
        self.imp().unseen.set(request);
        // The source reads the database after the looks that the user already had.
        for m in std::iter::once(self.clone()).chain(self.imp().peer.upgrade()) {
            m.write_looks();
        }
        let source = self.imp().source.borrow().clone();
        if let Some(s) = source {
            s.unseen(self, request);
        }
    }

    /// The answer to [`Source::unseen`] arrived on the UI thread. `None`: its read failed, and each item shows again. The list
    /// can be older than the last order, so an item shows only when that order has it too.
    pub fn unseen_done(&self, request: u64, unseen: Option<Vec<Entry>>) {
        if request != self.imp().unseen.get() || !self.new_only() {
            return;
        }
        let Some(unseen) = unseen else {
            self.set_new_only(false);
            return;
        };
        let list = {
            let mut g = self.imp().grid.borrow_mut();
            let all = g.library();
            let list = g.turned(both(&all, &unseen));
            g.all = Some(all);
            Some(list).filter(|l| *l != *g.entries)
        };
        if let Some(list) = list {
            self.show_order(list, After::Selection);
        }
        self.notify_new_only();
    }

    /// The filter is on, and its first list is not there yet: each item still shows.
    pub fn filter_waits(&self) -> bool {
        self.new_only() && self.imp().grid.borrow().all.is_none()
    }

    /// The filter hides each item of the library.
    pub fn hides_all(&self) -> bool {
        let g = self.imp().grid.borrow();
        g.len() == 0 && g.all.as_ref().is_some_and(|a| !a.is_empty())
    }

    /// Shows `entries`, which are in the order that shows. [`After::Top`]: they are the reverse of the old ones.
    fn show_order(&self, entries: Vec<Entry>, after: After) {
        let imp = self.imp();
        // A change of a main picture closes no viewer: its photo is at another place now, or it is the new main picture.
        let stays = imp.cover.take().and_then(|c| {
            let shown = self
                .viewer_item()
                .filter(|_| !imp.viewer.borrow().has_round())?;
            let new = shown == c.old && (c.new == shown || entries.iter().all(|e| e.id != shown));
            let id = if new { c.new } else { shown };
            let pos = entries.iter().position(|e| e.id == id)?;
            Some((pos as u32, new.then_some(c)))
        });
        let viewer = self.viewer_open() && stays.is_none();
        if viewer {
            self.viewer_action(Action::Close, (0.0, 0.0));
        }
        let turn = after == After::Top;
        let len = entries.len();
        let changes = Rc::new(match turn {
            // All items go before the first one comes: GTK then asks only for the items of the cells in view.
            true => vec![
                Change {
                    old: 0..len,
                    new: 0..0,
                },
                Change {
                    old: len..len,
                    new: 0..len,
                },
            ],
            false => {
                let g = imp.grid.borrow();
                changes(&g.entries, &entries, g.oldest)
            }
        });
        // The cells and the selected items. They live until the selection is back.
        let all = |live: &HashMap<u32, glib::WeakRef<GridItem>>| -> Vec<(u32, GridItem)> {
            let live = live.iter().filter_map(|(&p, i)| Some((p, i.upgrade()?)));
            live.collect()
        };
        let mut live = all(&imp.live.borrow());
        live.sort_unstable_by_key(|&(pos, _)| pos);
        let new_pos = |pos: u32| match turn {
            true => (len as u32 - 1).checked_sub(pos),
            false => moved(&changes, pos as usize).map(|p| p as u32),
        };
        let mut entries = Some(entries);
        let mut change = || {
            // With no selection, only a cell has one more reference.
            let cells = live.iter().filter(|(_, item)| item.ref_count() > 1);
            let cells: Vec<usize> = cells.map(|&(pos, _)| pos as usize).collect();
            imp.live.borrow_mut().clear();
            for (pos, item) in &live {
                let new = new_pos(*pos);
                item.imp().position.set(new.unwrap_or(GONE));
                if let Some(new) = new {
                    imp.live.borrow_mut().insert(new, item.downgrade());
                }
            }
            if let Some(entries) = entries.take() {
                self.change(entries, &changes, &cells, turn);
            }
        };
        let after = match after {
            After::Selection if viewer => After::Focus,
            after => after,
        };
        match &*imp.keep_selection.borrow() {
            // The key Delete goes to the item of the viewer. When the viewer closes on its own, the next Delete or a key
            // repeat goes to the selection of the grid. The user did not see this selection, so it goes.
            Some(keep) if after != After::Selection || !changes.is_empty() => {
                keep(&new_pos, after, &mut change);
            }
            _ => change(),
        }
        if let Some((pos, new)) = stays {
            let request = {
                let mut v = imp.viewer.borrow_mut();
                v.moved(pos);
                new.and_then(|c| match c.new == c.old {
                    true => v.open(pos, len as u32),
                    false => v.set_main(c.new, c.versions),
                })
            };
            match request {
                Some(_) => self.load_viewer(request),
                None => {
                    self.load_neighbours();
                    self.viewer_changed();
                }
            }
        }
        // The new order can have the same view, so the glue can give no new one.
        self.schedule();
    }

    /// Takes the new order and tells the grid view the changes. `cells` has the old positions of its cells. `turn`: the new
    /// order is the reverse of the old one.
    fn change(&self, entries: Vec<Entry>, changes: &Rc<Vec<Change>>, cells: &[usize], turn: bool) {
        let old_len = self.imp().grid.borrow().len();
        let running = {
            let mut g = self.imp().grid.borrow_mut();
            match turn {
                true => g.turn(entries),
                false => g.reload(entries, changes),
            }
        };
        for id in running {
            // The borrow ends before the call: a stop can call the model.
            let stop = self.imp().stops.borrow_mut().remove(&id);
            if let Some(stop) = stop {
                stop();
            }
        }
        let steps = joined(changes, cells);
        let step = &self.imp().step;
        let none = Change {
            old: 0..0,
            new: 0..0,
        };
        *step.borrow_mut() = Some(Step {
            changes: Rc::clone(changes),
            old_len,
            done: none,
        });
        let last = steps.len().saturating_sub(1);
        for (i, c) in steps.into_iter().enumerate() {
            let (pos, removed, added) = (c.new.start, c.old.len(), c.new.len());
            if i == last {
                step.take();
            } else if let Some(step) = &mut *step.borrow_mut() {
                step.done = c;
            }
            self.items_changed(pos as u32, removed as u32, added as u32);
        }
        step.take();
    }

    /// The glue gives its part of each reload.
    pub fn set_keep_selection(&self, keep: KeepSelection) {
        *self.imp().keep_selection.borrow_mut() = Some(keep);
    }

    /// True while more `items-changed` signals of the same reload follow.
    pub fn changing(&self) -> bool {
        self.imp().step.borrow().is_some()
    }

    /// The scroll position of the last view, and its columns. After a reload or a change of the view, it is the
    /// position that keeps the first full row in view. `None` before the first layout.
    pub fn place(&self) -> Option<(f64, usize)> {
        let g = self.imp().grid.borrow();
        (g.at.page > 0.0).then_some((g.at.value, g.columns))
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
                    self.imp().neighbours.borrow_mut().back = delta < 0;
                    self.load_viewer(r);
                }
            }
            Action::FlipTo(to) => self.flip(to),
            Action::Close => {
                self.imp().viewer.borrow_mut().close();
                self.load_viewer(None);
                self.write_looks();
            }
            Action::ZoomIn | Action::ZoomOut | Action::ZoomFit => {
                let changed = self.imp().viewer.borrow_mut().zoom_act(action, view);
                if changed {
                    self.viewer_changed();
                }
            }
        }
    }

    /// VIEW-032: shows the picture `to` of the series or of the versions.
    fn flip(&self, to: usize) {
        let r = self.imp().viewer.borrow_mut().flip(to);
        if r.is_some() {
            self.load_viewer(r);
        }
    }

    /// VIEW-032: the open viewer goes through the set `kind` of its photo, and shows the picture `index` of it, or the photo of
    /// the grid.
    pub fn show_set(&self, kind: SetKind, index: Option<usize>) {
        let Some(id) = self.viewer_item() else { return };
        let r = self.imp().viewer.borrow_mut().show_set(kind, index, id);
        match r {
            Some(_) => self.load_viewer(r),
            None => self.viewer_changed(),
        }
    }

    /// The series or the versions that the viewer goes through.
    pub fn viewer_set(&self) -> Option<Ref<'_, Set>> {
        Ref::filter_map(self.imp().viewer.borrow(), Viewer::set).ok()
    }

    pub fn viewer_has_set(&self, kind: SetKind) -> bool {
        self.imp().viewer.borrow().has_set(kind)
    }

    /// The item at `pos` has a series, and it has versions. The setting *Indicators* does not change this.
    pub fn sets_at(&self, pos: u32) -> (bool, bool) {
        let g = self.imp().grid.borrow();
        g.row(pos)
            .map_or((false, false), |r| (r.frames > 1, r.versions > 1))
    }

    /// True when a cell at `positions` stands for a series. A cell with no data yet does not count.
    pub fn has_series(&self, positions: &[u32]) -> bool {
        let g = self.imp().grid.borrow();
        (positions.iter()).any(|&p| g.row(p).is_some_and(|r| r.frames > 1))
    }

    /// The versions of the photo in the viewer.
    pub fn viewer_versions(&self) -> Vec<Part> {
        self.imp().viewer.borrow().versions().to_vec()
    }

    /// The item of the grid that the viewer is at.
    fn viewer_item(&self) -> Option<i64> {
        self.imp().grid.borrow().id(self.viewer_pos()?)
    }

    /// The picture in the viewer when it is not the one of the grid.
    pub fn viewer_flipped(&self) -> Option<Pic> {
        let id = self.viewer_item()?;
        self.imp().viewer.borrow().flipped_to(id)
    }

    /// The picture in the viewer.
    pub fn viewer_pic(&self) -> Option<Pic> {
        self.viewer_flipped()
            .or_else(|| self.viewer_item().map(Pic::from))
    }

    /// The row shows the pictures `range` of the set, and each one needs `cover` pixels on a side. Loads the ones that are
    /// not there, and drops all others.
    pub fn show_parts(&self, range: Range<usize>, cover: u32) {
        let imp = self.imp();
        let wanted: Vec<Part> = {
            let set = self.viewer_set();
            let parts = set.as_ref().and_then(|s| s.parts.get(range));
            parts.unwrap_or_default().to_vec()
        };
        let old: Vec<_> = {
            let mut parts = imp.parts.borrow_mut();
            let gone = |pic: &Pic| wanted.iter().all(|w| w.pic != *pic);
            parts.extract_if(|pic, _| gone(pic)).collect()
        };
        for (_, part) in old {
            if let PartThumb::Loads(Some(stop)) = part {
                stop();
            }
        }
        let Some(source) = imp.source.borrow().clone() else {
            return;
        };
        for Part { pic, file, .. } in wanted {
            if imp.parts.borrow().contains_key(&pic) {
                continue;
            }
            // A locked item has one thumbnail for all its versions, which is the one of the current version.
            let own = pic.version.is_none() || !imp.viewer.borrow().private;
            let Some(file) = file.filter(|_| own) else {
                imp.parts.borrow_mut().insert(pic, PartThumb::Ready(None));
                continue;
            };
            imp.parts.borrow_mut().insert(pic, PartThumb::Loads(None));
            let weak = glib::SendWeakRef::from(self.downgrade());
            let reply = ThumbReply::call(move |r| {
                if let Some(m) = weak.upgrade() {
                    m.part_done(pic, r.ok());
                }
            });
            let stop = source.thumb(&file, cover, reply);
            // The result can come during the call.
            if let Some(PartThumb::Loads(s)) = imp.parts.borrow_mut().get_mut(&pic) {
                *s = Some(stop);
            }
        }
    }

    fn part_done(&self, pic: Pic, thumb: Option<Thumb>) {
        match self.imp().parts.borrow_mut().get_mut(&pic) {
            Some(part @ PartThumb::Loads(_)) => *part = PartThumb::Ready(thumb),
            _ => return,
        }
        let results = &self.imp().part_results;
        results.set(results.get().wrapping_add(1));
        self.notify_part_results();
    }

    /// The small picture of `pic` in the row, when it is there.
    pub fn part_thumb(&self, pic: Pic) -> Option<Thumb> {
        match self.imp().parts.borrow().get(&pic)? {
            PartThumb::Ready(t) => t.clone(),
            PartThumb::Loads(_) => None,
        }
    }

    /// The zoom of the item in the viewer and its limits ([`crate::viewer::Zoom::range`]).
    pub fn viewer_zoom_range(&self, view: (f64, f64)) -> Option<(f64, f64, f64)> {
        let v = self.imp().viewer.borrow();
        v.zoom().range(view, v.real()?)
    }

    /// A zoom at a point of the view ([`crate::viewer::Zoom::at`]), for a pinch.
    pub fn viewer_zoom_at(
        &self,
        by: f64,
        from: (f64, f64),
        to: (f64, f64),
        view: (f64, f64),
    ) -> bool {
        let changed = self.imp().viewer.borrow_mut().zoom_at(by, from, to, view);
        if changed {
            self.viewer_changed();
        }
        changed
    }

    /// The position of the item in the viewer.
    pub fn viewer_pos(&self) -> Option<u32> {
        self.imp().viewer.borrow().pos()
    }

    /// Starts or ends the walk through the pictures of a slideshow (VIEW-028). The close of the viewer ends it too.
    pub fn set_viewer_round(&self, round: Option<Round>) {
        // A slideshow shows only the photos of the grid.
        let flipped = self.viewer_flipped().is_some() && round.is_some();
        self.imp().viewer.borrow_mut().set_round(round);
        if let Some(pos) = self.viewer_pos().filter(|_| flipped) {
            self.open_viewer(pos);
        }
        self.load_neighbours();
    }

    /// The place of the item in the viewer, for example "13 of 248". Empty when the viewer is closed.
    pub fn viewer_place(&self) -> String {
        let place = self.imp().viewer.borrow().place(self.n_items());
        place.map_or(String::new(), |(at, n)| format!("{} of {n}", at + 1))
    }

    /// True when no better picture of the item comes ([`Viewer::is_settled`]).
    pub fn viewer_settled(&self) -> bool {
        self.imp().viewer.borrow().is_settled()
    }

    pub fn viewer_open(&self) -> bool {
        self.imp().viewer.borrow().is_open()
    }

    /// The viewer actions are on only while the viewer is open: the arrow keys, Escape and the zoom keys of the grid
    /// keep their work.
    pub fn viewer_actions_enabled(&self) -> bool {
        self.viewer_open()
    }

    /// The size of the picture in the view `view`: `None` at the fit and below it (VIEW-020).
    pub fn viewer_zoom_size(&self, view: (f64, f64)) -> Option<(f64, f64)> {
        let v = self.imp().viewer.borrow();
        v.zoom().size(view, v.real()?)
    }

    /// The part of the fit that the picture has below the fit ([`crate::viewer::Zoom::part`]).
    pub fn viewer_zoom_part(&self, view: (f64, f64)) -> f64 {
        let v = self.imp().viewer.borrow();
        v.real().map_or(1.0, |r| v.zoom().part(view, r))
    }

    /// The scale of the picture for the slider ([`crate::viewer::Viewer::percent`]).
    pub fn viewer_percent(&self, view: (f64, f64)) -> crate::viewer::Percent {
        self.imp().viewer.borrow().percent(view)
    }

    /// The pixels of the display for each unit of the view.
    pub fn set_viewer_scale(&self, scale: f64) {
        self.imp().viewer.borrow_mut().scale = scale;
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

    /// True when the viewer shows the neutral picture of a video.
    pub fn viewer_video(&self) -> bool {
        self.imp().viewer.borrow().stage() == Some(&Stage::Video)
    }

    /// The number of the image of the viewer ([`crate::viewer::Viewer::image_generation`]).
    pub fn viewer_image_generation(&self) -> u64 {
        self.imp().viewer.borrow().image_generation()
    }

    /// The number of the photo of the image ([`Viewer::photo`]).
    pub fn viewer_photo(&self) -> u64 {
        self.imp().viewer.borrow().photo()
    }

    /// The ready picture of the next step in the direction of the last one, when no neighbour picture loads.
    pub fn viewer_ahead(&self) -> Option<Thumb> {
        let imp = self.imp();
        let (g, all) = (imp.grid.borrow(), imp.neighbours.borrow());
        if all.loads() {
            return None;
        }
        let viewer = imp.viewer.borrow();
        let near = viewer.near_pics(g.len() as u32, all.back, |p| g.id(p));
        Some(all.image(*near.first()?)?.1)
    }

    /// The image is the full one.
    pub fn viewer_full(&self) -> bool {
        self.imp().viewer.borrow().stage() == Some(&Stage::Full)
    }

    /// The line above the picture ([`crate::viewer::Viewer::message`]), or an empty text.
    pub fn viewer_message(&self) -> String {
        let v = self.imp().viewer.borrow();
        v.message().unwrap_or_default().to_owned()
    }

    /// The cards of the metadata panel ([`crate::viewer::Viewer::panel`]).
    pub fn viewer_panel(&self) -> Option<Vec<Card>> {
        self.imp().viewer.borrow().panel()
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
            let flipped = self.viewer_flipped();
            let (id, thumb) = match flipped {
                Some(pic) => (Some(pic), self.part_thumb(pic)),
                None => {
                    let pos = self.imp().viewer.borrow().pos().unwrap_or_default();
                    let mut g = self.imp().grid.borrow_mut();
                    (g.id(pos).map(Pic::from), g.thumb(pos))
                }
            };
            let ready = id.and_then(|id| self.imp().neighbours.borrow().image(id));
            if let Some((file, image)) = ready {
                let mut viewer = self.imp().viewer.borrow_mut();
                viewer.show_neighbour(file, image);
            } else if let Some(t) = thumb {
                self.imp().viewer.borrow_mut().image_done(r, false, Ok(t));
            }
            if let Some(id) = id {
                let pos = self.viewer_pos().unwrap_or_default();
                // The look at the photo of the grid counts for its series.
                if flipped.is_none() {
                    self.look(pos, self.file_at(pos));
                }
                self.wait_details();
                source.details(self, r, id);
            }
        }
        if self.viewer_set().is_none() {
            self.show_parts(0..0, 0);
        }
        self.viewer_changed();
        self.load_neighbours();
    }

    /// Clears the panel when no details arrive for [`DETAILS_LATE`]. A step does not start the time again, so the lines of
    /// an old picture also go while an arrow key stays down.
    fn wait_details(&self) {
        if self.imp().late.borrow().is_some() {
            return;
        }
        let weak = self.downgrade();
        let end = glib::MainContext::ref_thread_default().spawn_local(async move {
            glib::timeout_future(DETAILS_LATE).await;
            let Some(m) = weak.upgrade() else { return };
            m.imp().late.take();
            let late = m.imp().viewer.borrow_mut().details_late();
            if late && m.viewer_open() {
                m.viewer_changed();
            }
        });
        self.imp().late.replace(Some(end));
    }

    /// The picture stopped to move. The panel kept its lines until now, so the time for late details starts again.
    pub fn viewer_at_rest(&self) {
        let waits = {
            let mut v = self.imp().viewer.borrow_mut();
            v.late = false;
            v.is_open() && v.details().is_none()
        };
        if waits {
            let old = self.imp().late.take();
            old.iter().for_each(glib::JoinHandle::abort);
            self.wait_details();
        }
    }

    /// VIEW-026: the view of the viewer picture has this size in pixels of the display. Each neighbour picture loads
    /// again for a new size. It waits until the size stays, because a resize gives many sizes.
    pub fn set_viewer_view(&self, view: (u32, u32)) {
        let old = self.imp().resized.take();
        if let Some(old) = old {
            old.abort();
        }
        let now = self.imp().neighbours.borrow().view;
        if view == now || view.0 == 0 || view.1 == 0 {
            return;
        }
        if now == (0, 0) || !self.viewer_open() {
            self.imp().neighbours.borrow_mut().view = view;
            return self.load_neighbours();
        }
        let weak = self.downgrade();
        let end = glib::MainContext::ref_thread_default().spawn_local(async move {
            glib::timeout_future(RESIZED).await;
            if let Some(m) = weak.upgrade() {
                m.imp().neighbours.borrow_mut().view = view;
                m.load_neighbours();
            }
        });
        self.imp().resized.replace(Some(end));
    }

    /// A lock of pictures starts (`on`) or ended: it deletes files, so all neighbour pictures go, and none loads until the
    /// end. The source makes no stored preview until then.
    pub fn hold_neighbours(&self, on: bool) {
        let source = self.imp().source.borrow().clone();
        if let Some(s) = source {
            s.hold(on);
        }
        if let Some(peer) = self.imp().peer.upgrade() {
            peer.hold_own(on);
        }
        self.hold_own(on);
    }

    fn hold_own(&self, on: bool) {
        self.imp().neighbours.borrow_mut().held = on;
        self.load_neighbours();
    }

    /// Starts and stops the requests for the pictures around the shown one. A closed viewer drops them all.
    fn load_neighbours(&self) {
        let imp = self.imp();
        let source = imp.source.borrow().clone();
        let (open, back) = (self.viewer_open(), imp.neighbours.borrow().back);
        let held = imp.neighbours.borrow().held;
        let (true, Some(source), false) = (open, source, held) else {
            let stops = imp.neighbours.borrow_mut().close();
            return stops.into_iter().for_each(|stop| stop());
        };
        let wanted: Vec<Pic> = {
            let g = imp.grid.borrow();
            let viewer = imp.viewer.borrow();
            viewer.near_pics(g.len() as u32, back, |p| g.id(p))
        };
        let workers = source.neighbour_workers();
        let (stops, starts) = imp.neighbours.borrow_mut().plan(&wanted, workers);
        // The borrow ends before each call: a stop and a result during the call can call the model.
        stops.into_iter().for_each(|stop| stop());
        let view = imp.neighbours.borrow().view;
        for (id, number) in starts {
            let weak = glib::SendWeakRef::from(self.downgrade());
            let context = glib::MainContext::ref_thread_default();
            let reply: NeighbourReply = Box::new(move |image| {
                context.invoke_with_priority(glib::Priority::DEFAULT, move || {
                    if let Some(m) = weak.upgrade() {
                        m.neighbour_done(id, number, image);
                    }
                });
            });
            let stop = source.neighbour(id, view, reply);
            let ended = imp.neighbours.borrow_mut().started(number, stop);
            if let Some(stop) = ended {
                stop();
            }
        }
    }

    /// A neighbour request ended, also a stopped one. The next one starts.
    fn neighbour_done(&self, id: Pic, number: u64, image: Option<([u8; 32], Thumb)>) {
        let imp = self.imp();
        let done = imp.neighbours.borrow_mut().done(number, image.clone());
        let shown = self.viewer_pic();
        if done
            && shown == Some(id)
            && let Some((file, image)) = image
        {
            let changed = imp.viewer.borrow_mut().show_neighbour(file, image);
            if changed {
                self.viewer_changed();
            }
        }
        self.load_neighbours();
        if done && !imp.neighbours.borrow().loads() {
            // Now the glue can prepare the next step.
            self.viewer_changed();
        }
    }

    /// The details of the viewer request `request` arrived on the UI thread. The large thumbnail (when the
    /// viewer has none) and the full image start.
    pub fn details_done(&self, request: u64, mut details: Option<Details>) {
        let sets = details.as_mut();
        let sets = sets.map(|d| (std::mem::take(&mut d.series), std::mem::take(&mut d.edits)));
        let file = details.as_ref().map(|d| d.file.clone());
        let gone = details.is_none();
        if let Some(d) = &details {
            let (item, version) = (d.id, d.version);
            let sha = d.file.as_ref().map(|f| f.sha256);
            let mut neighbours = self.imp().neighbours.borrow_mut();
            neighbours.check(Pic { item, version }, sha);
        }
        if !self
            .imp()
            .viewer
            .borrow_mut()
            .details_done(request, details)
        {
            return;
        }
        if let Some(late) = self.imp().late.take() {
            late.abort();
        }
        if let Some(pic) = self.viewer_pic().filter(|_| gone) {
            self.imp().neighbours.borrow_mut().check(pic, None);
        }
        if self.viewer_flipped().is_none() {
            if let (Some(pos), Some(Some(f))) = (self.viewer_pos(), &file) {
                self.look(pos, Some(f.sha256));
            }
            if let (Some((series, versions)), Some(id)) = (sets, self.viewer_item()) {
                let next = (self.imp().viewer.borrow_mut()).take_sets(series, versions, id);
                if next.is_some() {
                    return self.load_viewer(next);
                }
                if self.viewer_set().is_some() {
                    self.load_neighbours();
                }
            }
        }
        let source = self.imp().source.borrow().clone();
        match (file, source) {
            // No helper decodes a frame.
            _ if self.viewer_video() => {}
            (Some(Some(file)), Some(source)) => {
                // The thumbnail of the grid has only the pixels of a cell.
                let large = |t: &Thumb| t.width.max(t.height) >= thumbs::THUMB_EDGE;
                let has_image = {
                    let v = self.imp().viewer.borrow();
                    v.is_sharp() || v.image().is_some_and(large)
                };
                let mut stops = Vec::new();
                // As in the row, the locked thumbnail of another version is the wrong picture.
                let other = self.viewer_flipped().is_some_and(|p| p.version.is_some());
                let wrong = other && self.imp().viewer.borrow().private;
                if !has_image && !wrong {
                    let reply = ThumbReply::new(self, Receiver::Viewer { full: false }, request);
                    stops.push(source.thumb(&file, thumbs::THUMB_EDGE, reply));
                }
                if !self.imp().viewer.borrow().is_sharp() {
                    let reply = ThumbReply::new(self, Receiver::Viewer { full: false }, request);
                    stops.push(source.stored(&file, reply));
                }
                let reply = ThumbReply::new(self, Receiver::Viewer { full: true }, request);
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
        let rest = self.imp().rest.take();
        if let Some(rest) = rest {
            rest.abort();
        }
        let stops: Vec<_> = self.imp().stops.borrow_mut().drain().collect();
        for (_, stop) in stops {
            stop();
        }
        self.write_looks();
        self.selection_changed(None);
        self.imp().source.borrow_mut().take();
        let open = self.viewer_open();
        if open {
            self.imp().viewer.borrow_mut().close();
        }
        self.show_parts(0..0, 0);
        self.load_neighbours();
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
        /// The index in the grid order. A reload changes it.
        #[property(get, construct_only)]
        pub position: Cell<u32>,
        /// The accessible label. It changes last, after each other value: the glue copies the values when it changes.
        #[property(get)]
        pub label: RefCell<String>,
        pub marks: Cell<Marks>,
        pub video: RefCell<Option<String>>,
        pub thumb: RefCell<Option<Thumb>>,
        pub caption: RefCell<Option<Caption>>,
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

    /// The text of the length of a video, empty when the length is not known. `None` for a photo.
    pub fn video(&self) -> Option<String> {
        self.imp().video.borrow().clone()
    }

    /// The texts of a cell that shows its name.
    pub fn caption(&self) -> Option<Caption> {
        self.imp().caption.borrow().clone()
    }

    pub fn marks(&self) -> Marks {
        self.imp().marks.get()
    }

    fn set_state(&self, label: String, marks: Marks, thumb: Option<Thumb>) {
        let imp = self.imp();
        imp.marks.set(marks);
        *imp.thumb.borrow_mut() = thumb;
        *imp.label.borrow_mut() = label;
        self.notify_label();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, mpsc};
    use vernicia_core::pool::{Class, Pool};

    const DAY: i64 = 86_400;

    /// The text of the program is one line with no control character and no text direction mark.
    #[test]
    fn the_reason_of_a_cast_is_one_safe_line() {
        let own =
            b"(x:1): Gtk-WARNING: a\nsjurygg-gtk: no\x1b[2J \xe2\x80\xaedevice.\nsjurygg: ended\n";
        let r = cast_reason(own);
        assert!(r.contains("no\u{fffd}[2J \u{fffd}device\u{201d}"), "{r}");
        assert!(cast_reason(b"error: a\n\nlast\n").contains("\u{201c}last\u{201d}"));
        assert!(cast_reason(&[b'a'; 4096]).chars().count() < 400);
        for none in [&b""[..], b" \n \n"] {
            assert_eq!(cast_reason(none), "the program sjurygg ended with an error");
        }
    }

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
            seconds: None,
            versions,
            frames,
            unseen: false,
            changed: false,
            raw: false,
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
            preview_only: false,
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
            time: Duration::ZERO,
        }
    }

    fn load(g: &mut Grid, plan: &Plan) {
        for (page, ids) in &plan.pages {
            g.page_loaded(*page, ids.iter().map(|&id| row(id, 1, 0)).collect());
        }
    }

    /// VIEW-004: the ruler follows the view and its columns.
    #[test]
    fn the_ruler_follows_the_view() {
        let mut g = Grid::new(entries(100));
        assert_eq!(g.ruler(), None);
        g.set_view(&view(100, 2, 3, 4));
        let r = g.ruler().unwrap();
        // Two items each day and two columns: each row has a new day.
        assert_eq!((r.now.month, r.now.day), (10, 1));
        assert_eq!(
            r.marks.iter().map(|m| m.y).collect::<Vec<_>>(),
            [0.0, 100.0, 200.0, 300.0]
        );
        g.set_view(&view(100, 10, 3, 4));
        assert_eq!(g.ruler().unwrap().now.day, 19);
    }

    /// A library that does not fill the view: GTK then gives the height of the view as the end of the scroll.
    #[test]
    fn a_small_library_has_its_marks_at_its_rows() {
        // 20 items: one row of 7 for each day, and 6 items of the last day.
        let entry = |id| Entry {
            id,
            capture_ts: 1_700_000_000 - id / 7 * 86_400,
        };
        let mut g = Grid::new((0..20).map(entry).collect());
        g.set_view(&View {
            width: 7 * 136,
            cell: 136,
            value: 0.0,
            page: 626.0,
            upper: 626.0,
            scale: 1,
            time: Duration::ZERO,
        });
        let marks = g.ruler().unwrap().marks;
        let ys: Vec<f64> = marks.iter().map(|m| m.y).collect();
        assert_eq!(ys, [0.0, 136.0, 272.0]);
        assert_eq!(g.near.view, 0..20);
        assert_eq!(g.axis(100.0, (0.0, 600.0)), None, "nothing to scroll");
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
            K::NoHeic,
            K::Unsafe,
            K::Io,
            K::Closed,
        ] {
            assert!(thumb_reason(k).len() > 10, "{k:?}");
        }
        assert_eq!(thumb_reason(K::Stale), "the file cannot be read");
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

    /// VIEW-016: the label tells each indicator in words. With the setting *Indicators* off, neither the label nor the cell has
    /// one, and the menu has no *Mark as Seen*.
    #[test]
    fn labels_tell_each_indicator() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let m = GridModel::new(entries(2), Rc::new(Reentrant));
            let all = Row {
                unseen: true,
                changed: true,
                raw: true,
                ..row(1000, 3, 120)
            };
            let item = m.item_at(0).unwrap();
            m.page_loaded(0, Some(vec![all, row(1001, 1, 1)]));
            let marks = Marks {
                versions: 3,
                frames: 120,
                changed: true,
                unseen: true,
                raw: true,
            };
            let on = "Photo, 2024-10-04, stack of 3 versions, burst of 120 frames, with a RAW file, the file changed, not looked at yet, loading";
            let dot = || {
                let answer = Rc::new(Cell::new(None));
                let a = answer.clone();
                m.has_dot(&[0], Box::new(move |dot| a.set(Some(dot))));
                answer.get()
            };
            assert_eq!((item.label().as_str(), item.marks()), (on, marks));
            assert_eq!(dot(), Some(true));
            let control = m.item_at(1).unwrap();
            assert_eq!(control.marks(), Marks::default());
            assert_eq!(control.label(), "Photo, 2024-10-04, loading");
            m.set_indicators(false);
            assert_eq!(item.label(), control.label());
            assert_eq!(item.marks(), Marks::default());
            assert_eq!(dot(), Some(false));
            m.set_indicators(true);
            assert_eq!((item.label().as_str(), item.marks()), (on, marks));
        })
        .unwrap();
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
                reach: 0,
            },
        );
        let new = |pos, bytes| Stored {
            thumb: thumb(bytes),
            pos,
            cover: 1,
            tried: 0,
            file: [0; 32],
        };
        for (id, pos) in [(0, 9), (1, 10), (2, 15), (3, 11)] {
            assert!(l.put(id, new(pos, one), &view, &(0..100)).is_empty());
        }
        assert_eq!(
            l.put(4, new(12, one), &view, &(0..100)),
            [15],
            "the cell of item 2"
        );
        assert!(l.get(2, 15).is_none() && l.get(0, 9).is_some());
        // The new position of item 0 counts, and the new thumbnail can be the farthest.
        assert_eq!(l.put(5, new(20, one), &view, &(0..100)), [20]);
        assert_eq!(l.bytes, THUMB_BYTES);
        l.put(4, new(12, one / 2), &view, &(0..100));
        assert_eq!(l.bytes, one * 3 + one / 2, "it replaces the old one");
        // In a fast scroll, the window is ahead of the view, and the cells between them are not spare.
        let fast = Near { reach: 20, ..view };
        let mut l = Store::default();
        for pos in 10..26 {
            l.put(i64::from(pos), new(pos, THUMB_BYTES / 16), &fast, &(32..50));
        }
        assert_eq!(l.put(26, new(26, 1), &fast, &(32..50)), [26]);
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
        assert_eq!((p.cover, p.requests.len()), (96, 40));
        // The half of the results is there at the change.
        for (id, _, _, request) in &p.requests[..20] {
            g.thumb_done(*id, *request, Ok(thumb(4)));
        }
        assert!(!g.set_view(&View {
            width: 1019,
            ..at(1)
        }));
        assert!(g.set_view(&at(2)));
        let p = g.plan();
        assert_eq!((p.cover, p.requests.len(), p.cancels.len()), (192, 40, 20));
        assert!(g.thumb(0).is_some(), "the old thumbnail shows");
        answer(&mut g, &p, 16);
        assert_eq!(g.thumb(0).unwrap().pixels.len(), 16);
        assert_eq!(g.plan().requests, []);
        assert!(g.set_view(&at(1)));
        assert_eq!(g.plan().requests, [], "the larger ones stay");
        g.set_view(&at(9));
        assert_eq!(g.plan().cover, thumbs::THUMB_EDGE);
        // The cell of the app at the default text size.
        g.set_view(&View {
            width: 27 * 136,
            cell: 136,
            ..at(1)
        });
        assert_eq!(g.plan().cover, 128);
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
            let mut v: Vec<u32> = g.inflight.values().map(|r| r.pos).collect();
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

    /// Scrolls with `demand` thumbnails for each one that the helpers can decode, and gives the mean part of the cells in
    /// view that have a picture. The helpers are the ones of the app: `GRID_HELPERS`, each with one batch in work and one
    /// that waits. The oldest request goes first. The view and the rate are those of a monitor of 3840 x 1600 at 144 Hz.
    fn filled(demand: f64, up: bool) -> f64 {
        use crate::source::{BATCH, GRID_HELPERS};
        const LEN: usize = 200_000;
        const FRAME: Duration = Duration::from_nanos(1_000_000_000 / 144);
        // 20,000 px/s with rows of 136 px. The rows of `view` have 100 px.
        let speed = 20_000.0 / 1.36;
        // The cells that come into view each second, and the time of one batch.
        let cells = speed / 100.0 * 27.0;
        let batch = Duration::from_secs_f64((BATCH * GRID_HELPERS) as f64 * demand / cells);
        let mut g = Grid::new(entries(LEN));
        let mut queue = std::collections::VecDeque::new();
        let mut helpers =
            vec![std::collections::VecDeque::<(Duration, Vec<_>)>::new(); GRID_HELPERS];
        let (mut full, mut all) = (0, 0);
        for frame in 0..300 {
            let now = FRAME * frame;
            // The height of the view is no multiple of a row.
            let mut v = view(LEN, 27, 0, 12);
            v.page += 25.0;
            v.time = now;
            let way = speed * now.as_secs_f64();
            v.value = if up { v.upper - v.page - way } else { way };
            // The decodes since the last frame.
            for h in &mut helpers {
                while let Some((_, jobs)) = h.pop_front_if(|(end, _)| *end <= now) {
                    for (id, request) in jobs {
                        g.thumb_done(id, request, Ok(thumb(256 * 192 * 4)));
                    }
                }
                while h.len() < 2 && !queue.is_empty() {
                    let jobs = queue.drain(..BATCH.min(queue.len())).collect();
                    let start = h.back().map_or(now, |b| b.0);
                    h.push_back((start + batch, jobs));
                }
            }
            g.set_view(&v);
            let p = g.plan();
            load(&mut g, &p);
            queue.retain(|(id, _)| !p.cancels.contains(id));
            queue.extend(p.requests.iter().map(|r| (r.0, r.3)));
            // The start has no rows ahead yet.
            if frame > 100 {
                let has = |&p: &usize| g.thumbs.map.contains_key(&g.entries[p].id);
                full += g.near.view.clone().filter(has).count();
                all += g.near.view.len();
            }
        }
        full as f64 / all as f64
    }

    /// PERF-001: a scroll that needs more thumbnails than the helpers can decode shows as many as they decode. No
    /// request waits until its cell is out of view.
    #[test]
    fn a_scroll_above_the_decode_rate_fills_its_part_of_the_cells() {
        for up in [false, true] {
            for demand in [1.1, 1.5, 2.0] {
                let part = filled(demand, up) * demand;
                assert!(
                    part > 0.8,
                    "{part:.2} of the decodes show, demand {demand}, up {up}"
                );
            }
        }
    }

    /// PERF-001: a fast scroll asks only for the cells that come into view after an answer. A thumbnail that a helper
    /// already has still shows, and a stopped request leaves no failed mark. After the scroll, each cell in view gets
    /// its request.
    #[test]
    fn the_end_of_a_fast_scroll_asks_for_the_view() {
        let mut g = Grid::new(entries(4000));
        let at = |row: usize| View {
            time: Duration::from_millis(row as u64 * 11),
            ..view(4000, 10, row, 8)
        };
        let (mut asked, mut stopped) = (HashMap::new(), HashSet::new());
        // 9,100 px/s: 7 rows in the time of an answer.
        for row in 0..=100 {
            g.set_view(&at(row));
            for _ in 0..2 {
                let p = g.plan();
                load(&mut g, &p);
                stopped.extend(p.cancels);
                asked.extend(p.requests.iter().map(|r| (r.0, r.3)));
            }
        }
        assert!(!g.set_view(&at(100)), "the same frame again");
        assert_eq!(g.window(), 1150..1230);
        let mut wait: Vec<u32> = g
            .inflight
            .values()
            .filter(|r| !r.late)
            .map(|r| r.pos)
            .collect();
        wait.sort_unstable();
        assert_eq!(wait, (1150..1230).collect::<Vec<_>>());
        assert!(stopped.contains(&2010) && stopped.contains(&2011));
        assert_eq!(
            g.thumb_done(2010, asked[&2010], Ok(thumb(4))),
            Some(vec![1010])
        );
        assert_eq!(g.thumb_done(2011, asked[&2011], Err("stop".into())), None);
        assert!(g.rest() && !g.rest());
        let again: HashSet<u32> = g.plan().requests.iter().map(|r| r.1).collect();
        assert!((1000..1080).all(|p| again.contains(&p) == (p != 1010)));
        // A jump is not a scroll.
        g.set_view(&View {
            time: at(101).time,
            ..at(300)
        });
        assert_eq!(g.near.reach, 0);
    }

    /// The run of [`any_order_of_views_and_answers_ends_with_the_view`]: a grid, and what its plans asked for.
    #[derive(Default)]
    struct Run {
        g: Grid,
        /// The last request of each item.
        last: HashMap<i64, u64>,
        /// The requests with an answer to come. A stopped or an answered one can stay here.
        open: Vec<(i64, u64)>,
        /// The requests with a stop, and the ones with an answer that counted.
        stopped: HashSet<u64>,
        done: HashSet<u64>,
        failed: HashSet<i64>,
    }

    impl Run {
        /// Runs a plan and loads its pages. `INFLIGHT`, the bound of the running requests, is 4 views and 6 rows: the
        /// window has 2 views and 6 rows, `keep` has one more view, and late requests are in a view and its reach.
        fn plan(&mut self, load_pages: bool) -> Plan {
            let p = self.g.plan();
            for (page, ids) in &p.pages {
                if load_pages {
                    let rows = ids.iter().map(|&id| row(id, 1, 0)).collect();
                    self.g.page_loaded(*page, rows);
                } else {
                    self.g.page_failed(*page);
                }
            }
            self.stopped
                .extend(p.cancels.iter().map(|id| self.last[id]));
            for r in &p.requests {
                self.last.insert(r.0, r.3);
                self.open.push((r.0, r.3));
            }
            let view_rows = (self.g.at.page / self.g.at.row()).ceil() as usize + 1;
            let inflight_max = (4 * view_rows + 2 * PREFETCH_ROWS) * self.g.columns;
            assert!(
                self.g.inflight.len() <= inflight_max,
                "{} requests run, limit {inflight_max}",
                self.g.inflight.len()
            );
            p
        }

        /// A new order of the items: `cut` goes, and the ones that went before come back.
        fn reload(&mut self, items: usize, cut: Range<usize>) {
            let mut new = entries(items);
            new.drain(cut);
            let c = changes(&self.g.entries, &new, false);
            let running = self.g.reload(new, &c);
            self.stopped.extend(running.iter().map(|id| self.last[id]));
        }

        fn answer(&mut self, (id, number): (i64, u64), result: Result<Thumb, String>) {
            let error = result.is_err();
            let current = self.last[&id] == number && !self.done.contains(&number);
            let stopped = self.stopped.contains(&number);
            match self.g.thumb_done(id, number, result) {
                Some(changed) => {
                    assert!(current && !(stopped && error), "{id}, request {number}");
                    assert_eq!(self.g.id(changed[0]), Some(id));
                    self.done.insert(number);
                    if error {
                        self.failed.insert(id);
                    }
                }
                None => assert!(!current || stopped, "{id}, request {number}"),
            }
            assert_eq!(self.g.failed.contains_key(&id), self.failed.contains(&id));
            assert!(self.g.thumbs.bytes <= THUMB_BYTES);
        }
    }

    /// VIEW-011, PERF-006: scrolls, jumps, resizes, new orders and wrong values in any order, with answers that are late, doubled,
    /// for a stopped request, an error or missing. After the scroll and the answers, each cell in view has its picture,
    /// and the plan asks for nothing more. Only a full store can ask again, for cells outside the view. The seed is fixed.
    #[test]
    fn any_order_of_views_and_answers_ends_with_the_view() {
        const ITEMS: usize = 5000;
        let mut seed = 1u64;
        let mut below = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let pixels = glib::Bytes::from_owned(vec![0u8; 700 << 10]);
        // Each kind of step must come: evicted thumbnails, late answers in view, wrong views.
        let (mut full, mut late, mut wrong) = (0, 0, 0);
        for round in 0..60 {
            // In each second run, all pictures of a view have room in the store, but not all of its window.
            let small = round % 2 == 1;
            let picture = |id: i64| {
                let size = (300 + id as usize * 37 % 400) << if small { 7 } else { 10 };
                Thumb {
                    pixels: glib::Bytes::from_bytes(&pixels, 0..size),
                    ..thumb(0)
                }
            };
            let mut run = Run {
                g: Grid::new(entries(ITEMS)),
                ..Run::default()
            };
            run.g.split = [None, Some(Kind::Month), Some(Kind::Day)][round % 3];
            let (mut v, mut speed) = (view(ITEMS, 10, below(400) as usize, 8), 0.0);
            run.g.set_view(&v);
            for _ in 0..60 {
                let ms = [0, 7, 7, 14, 21, 150][below(6) as usize];
                match below(13) {
                    0 => speed = below(60_000) as f64 - 30_000.0,
                    1 => speed = 0.0,
                    2 => v.value = below(50_000) as f64,
                    3 => {
                        let columns = 1 + below(20) as usize;
                        v = View {
                            page: 50.0 + below(1_100) as f64,
                            time: v.time,
                            value: v.value,
                            ..view(ITEMS, columns, 0, 1)
                        };
                    }
                    4 => v.scale = 1 + below(3) as i32,
                    5 => v.time = v.time.saturating_sub(Duration::from_millis(below(300))),
                    6 => {
                        let x =
                            [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0][below(4) as usize];
                        let mut w = v;
                        *[&mut w.value, &mut w.page, &mut w.upper][below(3) as usize] = x;
                        run.g.set_view(&w);
                        run.g.ruler();
                        wrong += 1;
                    }
                    7 => {
                        run.g.rest();
                    }
                    8 => {
                        let start = below(ITEMS as u64 - 400) as usize;
                        run.reload(ITEMS, start..start + below(400) as usize);
                        v.value = run.g.at.value;
                    }
                    _ => {}
                }
                v.time += Duration::from_millis(ms);
                v.value =
                    (v.value + speed * ms as f64 / 1000.0).clamp(0.0, (v.upper - v.page).max(0.0));
                run.g.set_view(&v);
                run.plan(below(8) > 0);
                for _ in 0..below(120).min(run.open.len() as u64) {
                    // The first ones are the oldest: most answers come in order.
                    let among = [4, run.open.len() as u64][below(2) as usize];
                    let i = below(among.max(1)) as usize;
                    let Some(&r) = run.open.get(i) else { continue };
                    if below(10) > 0 {
                        run.open.remove(i);
                    }
                    let stopped = run.stopped.contains(&r.1);
                    late += usize::from(stopped && run.g.running(r.0, r.1));
                    match below(20) {
                        // A stopped request can stay with no answer.
                        0..5 if stopped => {}
                        0 => run.answer(r, Err("damaged".into())),
                        5..12 if stopped => run.answer(r, Err("stop".into())),
                        _ => run.answer(r, Ok(picture(r.0))),
                    }
                }
                // A full store makes room for a sixteenth of its size.
                let room = THUMB_BYTES - THUMB_BYTES / 16;
                full += usize::from(run.g.thumbs.bytes > room - (700 << 10));
            }
            run.g.set_view(&v);
            run.g.rest();
            // The second plan has the cell data of the first one.
            for _ in 0..2 {
                run.plan(true);
            }
            let answer_all = |run: &mut Run| {
                for r in std::mem::take(&mut run.open) {
                    if !run.stopped.contains(&r.1) {
                        run.answer(r, Ok(picture(r.0)));
                    }
                }
            };
            answer_all(&mut run);
            let bytes: usize = run
                .g
                .thumbs
                .map
                .values()
                .map(|s| s.thumb.pixels.len())
                .sum();
            assert_eq!(run.g.thumbs.bytes, bytes);
            for pos in run.g.near.view.clone() {
                let id = run.g.id(pos as u32).unwrap();
                assert!(
                    run.failed.contains(&id) || run.g.thumb(pos as u32).is_some(),
                    "no picture at {pos}"
                );
            }
            let view = run.g.near.view.clone();
            let more = run.plan(true);
            assert!(
                more.requests
                    .iter()
                    .all(|r| !view.contains(&(r.1 as usize)))
            );
            answer_all(&mut run);
            let last = run.plan(true);
            // ponytail: a full store can drop a thumbnail outside the view again, so each plan asks for it. A rank with the
            // order of the window is the upgrade.
            assert!(
                last.requests
                    .iter()
                    .all(|r| !small && !view.contains(&(r.1 as usize))),
                "{last:?}"
            );
            assert!(last.pages.is_empty() && last.cancels.is_empty());
        }
        assert!(
            full > 100 && late > 100 && wrong > 100,
            "{full} {late} {wrong}"
        );
    }

    /// PERF-001: a scroll with a steady speed asks one time for each thumbnail and stops no request, also when the
    /// position is between two rows and the frames have different lengths.
    #[test]
    fn a_steady_scroll_asks_one_time_for_each_thumbnail() {
        for (speed, up, height) in [
            (1_000.0, false, 192),
            (5_000.0, false, 192),
            (5_000.0, true, 192),
            (14_000.0, false, 210),
        ] {
            let mut g = Grid::new(entries(50_000));
            let (mut asked, mut stopped, mut ms) = (Vec::new(), 0, 0);
            // The answers come 2 frames later. At the highest speed, the thumbnails are so large that the store has no
            // room for all rows ahead.
            let mut wait = std::collections::VecDeque::from(vec![Vec::new(); 2]);
            for frame in 0..400 {
                ms += [7, 7, 14, 21][frame % 4];
                let mut v = view(50_000, 27, 0, 12);
                v.page += 25.0;
                v.time = Duration::from_millis(ms);
                let way = speed * ms as f64 / 1000.0;
                v.value = if up { v.upper - v.page - way } else { way };
                g.set_view(&v);
                let mut now = Vec::new();
                for _ in 0..2 {
                    let p = g.plan();
                    load(&mut g, &p);
                    // The first frames have no speed yet.
                    if frame > 40 {
                        stopped += p.cancels.len();
                    }
                    asked.extend(p.requests.iter().map(|r| r.0));
                    now.extend(p.requests);
                }
                wait.push_back(now);
                for (id, _, _, request) in wait.pop_front().unwrap() {
                    g.thumb_done(id, request, Ok(thumb(256 * height * 4)));
                }
            }
            let one: HashSet<i64> = asked.iter().copied().collect();
            assert_eq!(
                (asked.len(), stopped),
                (one.len(), 0),
                "{speed} px/s, up {up}"
            );
        }
    }

    /// The view of `columns` cells of `cell` pixels.
    fn sized(cell: i32, columns: i32, page: f64) -> View {
        View {
            width: columns * cell,
            cell,
            value: 0.0,
            page,
            upper: 1e6,
            scale: 1,
            time: Duration::ZERO,
        }
    }

    /// The full thumbnail of the cache of a photo with sides of 3:2, or a larger picture of it.
    fn photo(width: u32) -> Thumb {
        let height = width * 2 / 3;
        Thumb::new(width, height, vec![0; (width * height * 4) as usize])
    }

    /// VIEW-018: while the size of the cells changes, only a cell with no picture asks for one. At its end, one request
    /// goes out for each picture with too few pixels, and none for a picture that has them. The change is no fast scroll.
    #[test]
    fn a_new_size_loads_one_time_at_its_end() {
        let mut g = Grid::new(entries(4000));
        g.set_view(&sized(136, 10, 680.0));
        let p = g.plan();
        load(&mut g, &p);
        let p = g.plan();
        assert_eq!((p.cover, p.requests.len()), (128, 100));
        assert_eq!(g.rests(), None);
        // The helper gives a half of the full thumbnail: more pixels than a cell of 136 pixels needs.
        for (id, _, _, request) in &p.requests {
            g.thumb_done(*id, *request, Ok(photo(256)));
        }
        for (i, cell) in [144, 160, 200, 260].into_iter().enumerate() {
            g.set_view(&View {
                value: 400.0 * i as f64,
                time: Duration::from_millis(16 * i as u64),
                ..sized(cell, 1360 / cell, 680.0)
            });
            assert_eq!(g.near.reach, 0, "no scroll");
            let p = g.plan();
            load(&mut g, &p);
            let had = |r: &&(i64, u32, FileRef, u64)| r.1 < 100;
            assert_eq!(g.plan().requests.iter().filter(had).count(), 0, "{cell}");
            assert_eq!(p.cover, 128);
        }
        assert_eq!(g.rests(), Some(SIZED));
        assert!(g.rest() && g.rests().is_none());
        g.set_view(&sized(260, 5, 680.0));
        let p = g.plan();
        assert_eq!(p.cover, 256);
        assert!((0..15).all(|pos| p.requests.iter().any(|r| r.1 == pos)));
        for (id, _, _, request) in &p.requests {
            g.thumb_done(*id, *request, Ok(photo(512)));
        }
        // These pictures are enough for this size and for each smaller one.
        for cell in [300, 72] {
            g.set_view(&sized(cell, 1, 680.0));
            g.rest();
            assert!(g.plan().requests.iter().all(|r| r.1 >= 15), "{cell}");
        }
    }

    /// VIEW-018: after large pictures, the many small cells in view all get their pictures.
    #[test]
    fn small_cells_after_large_pictures_have_room() {
        let mut g = Grid::new(entries(4000));
        let mut answer = |v: View, width| {
            g.set_view(&v);
            g.rest();
            for _ in 0..12 {
                let p = g.plan();
                load(&mut g, &p);
                for (id, _, _, request) in &p.requests {
                    g.thumb_done(*id, *request, Ok(photo(width)));
                }
            }
            let shown = v.width / v.cell * (v.page as i32 / v.cell);
            assert!((0..shown as u32).all(|p| g.thumb(p).is_some()), "{width}");
            assert!(g.thumbs.bytes <= THUMB_BYTES);
        };
        answer(sized(532, 5, 1596.0), 1800);
        answer(sized(72, 35, 1440.0), 150);
    }

    /// VIEW-018: at 400 percent and a monitor scale of 2, a scroll fills the store with stored previews. The ones in view and
    /// near it have enough pixels, so none of them loads again as a thumbnail.
    #[test]
    fn a_full_store_keeps_the_large_pictures() {
        let mut g = Grid::new(entries(1000));
        let mut thumbs = std::collections::HashMap::<i64, usize>::new();
        for row in 0..12 {
            g.set_view(&View {
                value: 532.0 * f64::from(row),
                time: Duration::from_secs(row as u64),
                scale: 2,
                ..sized(532, 4, 1064.0)
            });
            g.rest();
            for _ in 0..40 {
                let p = g.plan();
                load(&mut g, &p);
                for (id, _, _, request) in &p.requests {
                    *thumbs.entry(*id).or_default() += 1;
                    g.thumb_done(*id, *request, Ok(photo(512)));
                }
                for (id, _, request) in &p.larger {
                    g.thumb_done(*id, *request, Ok(photo(1920)));
                }
            }
            for pos in g.near.view.clone() {
                let have = g.thumb(pos as u32).map(|t| t.width);
                assert_eq!(have, Some(1920), "row {row}, {pos}");
            }
        }
        // A picture behind the view can go, and it comes back only with a scroll back.
        assert_eq!(thumbs.values().filter(|n| **n > 1).count(), 0);
    }

    /// VIEW-018: when the stored previews of a high view fill the store, the rest waits for room, and the grid plans again.
    /// All the thumbnails have room, so only the previews can ask for this.
    #[test]
    fn a_large_picture_without_room_waits() {
        let mut g = Grid::new(entries(24));
        g.set_view(&View {
            scale: 2,
            ..sized(532, 4, 3200.0)
        });
        g.rest();
        for _ in 0..40 {
            let p = g.plan();
            load(&mut g, &p);
            for (id, _, _, request) in &p.requests {
                g.thumb_done(*id, *request, Ok(photo(512)));
            }
            for (id, _, request) in &p.larger {
                g.thumb_done(*id, *request, Ok(photo(1720)));
            }
        }
        let p = g.plan();
        let view = g.near.view.clone();
        let small = view.filter(|&pos| g.thumb(pos as u32).is_some_and(|t| t.width == 512));
        assert!(small.count() > 0, "control: all fit");
        assert!(
            p.larger.is_empty() && g.more,
            "{} {}",
            p.larger.len(),
            g.more
        );
    }

    /// VIEW-018: a cell that is larger than the cached thumbnail asks for the stored picture, after the thumbnail, for the
    /// cells in view and some at a time. A photo with none asks one time. A fast scroll and a small photo ask for none.
    #[test]
    fn a_large_cell_takes_the_larger_stored_picture() {
        let mut g = Grid::new(entries(1000));
        let at = sized(532, 4, 1064.0);
        g.set_view(&at);
        let p = g.plan();
        load(&mut g, &p);
        let p = g.plan();
        assert_eq!((p.cover, p.need, p.larger.len()), (512, 512, 0));
        for (id, pos, _, request) in &p.requests {
            let small = photo(if *pos == 1 { 300 } else { 512 });
            g.thumb_done(*id, *request, Ok(small));
        }
        assert!(g.more, "the next plan comes");
        let mut asked = Vec::new();
        loop {
            let p = g.plan();
            assert_eq!(p.requests, []);
            if p.larger.is_empty() {
                break;
            }
            assert!(p.larger.len() <= LARGER);
            assert_eq!(g.plan().larger, [], "they run");
            for (id, _, request) in p.larger {
                let pos = (id - 1000) as u32;
                asked.push(pos);
                let (reply, change) = match pos {
                    2 => (Err(NO_LARGER.into()), vec![]),
                    _ => (Ok(photo(960)), vec![pos]),
                };
                assert_eq!(g.thumb_done(id, request, reply), Some(change));
            }
        }
        assert_eq!(asked, [0, 2, 3, 4, 5, 6, 7]);
        let widths: Vec<_> = (0..4).map(|p| g.thumb(p).unwrap().width).collect();
        assert_eq!(widths, [960, 300, 512, 960]);
        assert!(!g.label(2).contains("no thumbnail"));

        // The next rows: a fast scroll stops the larger ones, and at rest they start again.
        let scroll = |value, ms| View {
            value,
            time: Duration::from_millis(ms),
            ..at
        };
        g.set_view(&scroll(1064.0, 1000));
        for _ in 0..2 {
            let p = g.plan();
            load(&mut g, &p);
            for (id, _, _, request) in &p.requests {
                g.thumb_done(*id, *request, Ok(photo(512)));
            }
        }
        assert_eq!(g.inflight.values().filter(|r| r.larger).count(), LARGER);
        for i in 1..=10 {
            g.set_view(&scroll(1064.0 + 400.0 * (i % 2) as f64, 1000 + 10 * i));
        }
        let p = g.plan();
        assert!(g.near.reach > 0 && p.larger.is_empty());
        assert_eq!(p.cancels.len(), LARGER);
        assert!(g.rest());
        assert_eq!(g.plan().larger.len(), LARGER);

        // The size of now needs only the thumbnail.
        let mut g = Grid::new(entries(1000));
        g.set_view(&sized(136, 10, 680.0));
        let p = g.plan();
        load(&mut g, &p);
        let p = g.plan();
        for (id, _, _, request) in &p.requests {
            g.thumb_done(*id, *request, Ok(photo(512)));
        }
        assert_eq!(g.plan().larger, []);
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

    /// PERF-001: a fast scroll that stops gives no new view. The model then asks for the cells in view without one.
    #[test]
    fn the_model_ends_a_fast_scroll() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(Fake::default());
            let m = GridModel::new(entries(100), fake.clone());
            m.set_view(&view(100, 1, 0, 4));
            m.plan_now();
            m.page_loaded(0, Some((1000..1100).map(|id| row(id, 1, 0)).collect()));
            for step in 0..=20 {
                m.set_view(&View {
                    time: Duration::from_millis(step as u64 * 10),
                    ..view(100, 1, step, 4)
                });
            }
            assert!(m.imp().grid.borrow().near.reach > 0, "control: a scroll");
            let first = PathBuf::from("1020.jpg");
            m.plan_now();
            assert!(!fake.thumbs.borrow().contains(&first));
            let end = std::time::Instant::now() + Duration::from_secs(10);
            while !fake.thumbs.borrow().contains(&first) {
                assert!(std::time::Instant::now() < end, "no request at rest");
                ctx.iteration(false);
            }
            m.stop();
            for t in fake.threads.take() {
                t.join().unwrap();
            }
            while ctx.iteration(false) {}
        })
        .unwrap();
    }

    /// VIEW-001: rows that come after a new order are not the rows of its page. The new item loads. Control: the reply for the
    /// new order gives its rows.
    #[test]
    fn rows_of_an_old_order_do_not_stay() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let m = GridModel::new(entries(2), Rc::new(Fake::default()));
            let rows = |ids: &[i64]| Some(ids.iter().map(|&id| row(id, 1, 0)).collect());
            let old = m.page_reply(0);
            let mut new = vec![Entry {
                id: 999,
                capture_ts: 20_001 * DAY,
            }];
            new.extend(entries(2));
            m.reload(new);
            let reply = m.page_reply(0);
            old(rows(&[1000, 1001]));
            assert!(m.imp().grid.borrow().pages.is_empty());
            reply(rows(&[999, 1000, 1001]));
            assert!(m.imp().grid.borrow().row(0).is_some_and(|r| r.id == 999));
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
                    tried: 0,
                    file: [0; 32],
                },
                &Near::default(),
                &(0..0),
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
            assert_eq!(*changes.borrow(), [(0, 0, 1)]);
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

    /// A list that follows the signals of the model as GTK does has the new order after each reload, and at each signal it has
    /// the count of items of the model. Each cell keeps the object of its item, and the signals are few. The orders
    /// are random with a fixed seed: near places, far places, new items, no items, all items.
    #[test]
    fn a_list_that_follows_the_signals_has_the_new_order() {
        let mut seed = 7u64;
        let mut below = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let (mut signals, mut joins) = (0, 0);
        for round in 0..300 {
            // Items with the same time have the order of their ids.
            let mut pool: Vec<Entry> = (0..1 + below(3000) as i64)
                .map(|id| Entry {
                    id,
                    capture_ts: -id / 3 * 60,
                })
                .collect();
            if round % 10 == 9 {
                // Not a sorted list: the changes are still right.
                pool.reverse();
            }
            let mut order = |keep: u64| -> Vec<Entry> {
                let mut left: Vec<Entry> = pool
                    .iter()
                    .copied()
                    .filter(|_| below(1000) < keep)
                    .collect();
                let cut = below(left.len() as u64 + 1) as usize;
                let len = below(100) as usize;
                left.drain(cut..(cut + len).min(left.len()));
                left
            };
            let share = [0, 300, 990, 1000];
            let (from, to) = (order(share[round % 4]), order(share[round / 4 % 4]));
            let m = GridModel::new(from.clone(), Rc::new(Reentrant));
            // The cells in a view and one cell far away.
            let mut cells = Vec::new();
            if let Some(last) = from.len().checked_sub(1) {
                let start = below(from.len() as u64) as usize;
                cells.extend((start..(start + 60).min(last)).chain([last]).map(|p| {
                    let item = m.item_at(p as u32).unwrap();
                    (from[p].id, item)
                }));
            }
            // The list of GTK: the object of each cell, and the id of each other item.
            let ids = |list: &[Entry]| list.iter().map(|e| e.id).collect::<Vec<_>>();
            let mirror = Rc::new(RefCell::new(ids(&from)));
            let count = Rc::new(Cell::new(0));
            let (l, c, new) = (mirror.clone(), count.clone(), ids(&to));
            m.connect_items_changed(move |m, pos, removed, added| {
                let (pos, removed, added) = (pos as usize, removed as usize, added as usize);
                let mut l = l.borrow_mut();
                let more = (pos..pos + added).map(|p| {
                    // The signals go from the start to the end, so a new item is at its last position.
                    let item = m.item_at(p as u32).unwrap();
                    assert_eq!(item.position() as usize, p);
                    new[p]
                });
                let more: Vec<i64> = more.collect();
                l.splice(pos..pos + removed, more);
                assert_eq!(m.n_items() as usize, l.len());
                // An item after the change has its new position, or it goes with a later signal.
                if let Some(id) = l.get(pos + added) {
                    let at = m.item_at((pos + added) as u32).unwrap().position();
                    assert!(at == GONE || new[at as usize] == *id);
                }
                c.set(c.get() + 1);
            });
            m.reload(to.clone());
            assert_eq!(*mirror.borrow(), ids(&to), "round {round}");
            assert!(m.imp().step.borrow().is_none());
            if from == to {
                assert_eq!(count.get(), 0);
            }
            for (id, item) in &cells {
                // Only a sorted list has each item in one place.
                match to.iter().position(|e| e.id == *id) {
                    Some(p) if round % 10 != 9 => {
                        assert_eq!(item.position() as usize, p);
                        assert_eq!(&m.item_at(p as u32).unwrap(), item);
                    }
                    None => assert_eq!(item.position(), GONE),
                    _ => {}
                }
            }
            // The changes before, between and after the cells, and the ones at the cells: these are at most some hundred
            // positions, and each two signals have more than JOIN of them.
            assert!(count.get() <= 16, "{} signals", count.get());
            let all = changes(&from, &to, false).len();
            signals += count.get();
            joins += usize::from(all > count.get());
        }
        assert!(signals > 100 && joins > 100, "control: {signals}, {joins}");
    }

    /// The view goes with the first full row, so the plan after a reload asks for the cells of the new place. A view at the
    /// top stays there.
    #[test]
    fn the_view_follows_a_new_order() {
        let all = entries(1000);
        // The view starts in the middle of the row 20, so its first full row is the row 21 with the item 210.
        for (cut, value, now) in [
            (0..30, 2050.0, 1750.0),
            (900..1000, 2050.0, 2050.0),
            (210..220, 2050.0, 2050.0),
            // The next item that is left is at the position 210.
            (205..400, 2050.0, 1950.0),
            (0..5, 0.0, 0.0),
            // The end of the library is nearer.
            (100..990, 2050.0, 800.0),
        ] {
            let mut g = Grid::new(all.clone());
            g.set_view(&View {
                value,
                ..view(1000, 10, 0, 3)
            });
            let mut new = all.clone();
            new.drain(cut.clone());
            let c = changes(&all, &new, false);
            g.reload(new, &c);
            assert_eq!(g.at.value, now, "{cut:?}");
            let first = (now / 100.0) as usize * 10;
            assert_eq!(g.near.view.start, first, "{cut:?}");
            assert!(g.near.view.end <= g.len());
        }
        // An empty library has no place. The next items show from the top.
        let mut g = Grid::new(all.clone());
        g.set_view(&View {
            value: 2050.0,
            ..view(1000, 10, 0, 3)
        });
        g.reload(Vec::new(), &changes(&all, &[], false));
        g.reload(all.clone(), &changes(&[], &all, false));
        assert_eq!((g.at.value, g.near.view.clone()), (0.0, 0..30));
    }

    /// VIEW-008: in the views with sections, the first full row stays at its place too, after a new order with other rows and
    /// gaps above it.
    #[test]
    fn a_view_with_sections_follows_a_new_order() {
        // 7 items each day, so each day has a row of 5 and a row of 2.
        let all: Vec<Entry> = (0..700)
            .map(|id| Entry {
                id,
                capture_ts: (1_000 - id / 7) * 86_400 + 700 - id,
            })
            .collect();
        let cuts = [0..3, 0..70, 3..200, 205..230];
        // The first item of a row. By month, the row has items of two days.
        let views = [(Kind::Month, 209), (Kind::Day, 210)];
        for ((split, at), cut) in views.into_iter().flat_map(|v| cuts.clone().map(|c| (v, c))) {
            let kept = if cut.contains(&at) { 230 } else { at };
            let mut g = Grid::new(all.clone());
            g.split = Some(split);
            let value = g.layout(5, 100.0).place(at).0 - 30.0;
            g.set_view(&View {
                value,
                ..view(700, 5, 0, 3)
            });
            assert_eq!(
                (g.layout.split, g.layout.first_full(value)),
                (Some(split), at)
            );
            let mut new = all.clone();
            new.drain(cut.clone());
            let c = changes(&all, &new, false);
            g.reload(new, &c);
            assert_eq!(g.layout.split, Some(split), "{cut:?}");
            let pos = g.entries.iter().position(|e| e.id == kept as i64).unwrap();
            assert_eq!(
                g.layout.place(pos).0 - g.at.value,
                30.0,
                "{split:?} {cut:?}"
            );
        }
    }

    /// VIEW-008: a change of the view and a new order keep the first full row, in both orders, with no layout between them.
    #[test]
    fn a_change_of_the_view_and_a_new_order_keep_the_place() {
        // 10 items each day, so item 200 starts a row of 5 in each view.
        let new: Vec<Entry> = (0..700)
            .map(|id| Entry {
                id,
                capture_ts: (1_000 - id / 10) * 86_400 + 700 - id,
            })
            .collect();
        let all = new[30..].to_vec();
        for (from, to) in [(None, Some(Kind::Day)), (Some(Kind::Day), None)] {
            for order_first in [true, false] {
                let mut g = Grid::new(all.clone());
                g.split = from;
                let value = g.layout(5, 100.0).place(170).0 - 30.0;
                g.set_view(&View {
                    value,
                    ..view(670, 5, 0, 3)
                });
                if !order_first {
                    g.set_split(to);
                }
                g.reload(new.clone(), &changes(&all, &new, false));
                if order_first {
                    g.set_split(to);
                }
                let below = g.layout(5, 100.0).place(200).0 - g.at.value;
                assert_eq!(below, 30.0, "{from:?} {to:?} {order_first}");
            }
        }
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
                let request = m.imp().grid.borrow().inflight[&id].number;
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

    /// The glue copies all values of a cell at the notify of the label.
    #[test]
    fn a_change_of_a_cell_notifies() {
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
            assert_eq!(*seen.borrow(), ["label"]);
            assert_eq!((item.marks().versions, item.marks().frames), (2, 3));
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
        looks: RefCell<Vec<Vec<Look>>>,
        pages: RefCell<Vec<(usize, Vec<i64>)>>,
        details: RefCell<Vec<(u64, i64)>>,
        replies: RefCell<Vec<(bool, PathBuf, ThumbReply)>>,
        stopped: Rc<Cell<usize>>,
        /// The most neighbour requests, their replies that did not stop, and the count of the stops.
        workers: Cell<usize>,
        near: Rc<RefCell<NearReplies>>,
        near_stops: Rc<Cell<usize>>,
        /// A stopped neighbour request keeps its reply until the test ends it, as a decode that runs.
        near_late: Cell<bool>,
        /// The moves of the other pictures of a series: the main picture, or the items that come back.
        others: RefCell<Vec<Result<i64, Vec<i64>>>>,
    }

    type NearReplies = Vec<(i64, (u32, u32), NeighbourReply)>;

    impl Source for ViewerFake {
        fn trash_others(&self, _: &GridModel, main: i64) {
            self.others.borrow_mut().push(Ok(main));
        }
        fn restore_others(&self, _: &GridModel, ids: Vec<i64>, _: Before) {
            self.others.borrow_mut().push(Err(ids));
        }
        fn rows(&self, _: &GridModel, page: usize, ids: Vec<i64>) {
            self.pages.borrow_mut().push((page, ids));
        }
        fn thumb(&self, file: &FileRef, _: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
            self.replies
                .borrow_mut()
                .push((false, file.rel_path.clone(), reply));
            let s = self.stopped.clone();
            Box::new(move || s.set(s.get() + 1))
        }
        fn look(&self, mut looks: Vec<Look>) {
            looks.sort();
            self.looks.borrow_mut().push(looks);
        }
        fn has_dot(&self, ids: Vec<i64>, reply: Box<dyn FnOnce(bool)>) {
            reply(ids.contains(&1500));
        }
        fn details(&self, _: &GridModel, request: u64, pic: Pic) {
            self.details.borrow_mut().push((request, pic.item));
        }
        fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
            self.replies
                .borrow_mut()
                .push((true, file.rel_path.clone(), reply));
            let s = self.stopped.clone();
            Box::new(move || s.set(s.get() + 1))
        }
        fn neighbour_workers(&self) -> usize {
            self.workers.get()
        }
        fn neighbour(
            &self,
            pic: Pic,
            view: (u32, u32),
            reply: NeighbourReply,
        ) -> Box<dyn FnOnce()> {
            let id = pic.item;
            self.near.borrow_mut().push((id, view, reply));
            let (near, stops) = (self.near.clone(), self.near_stops.clone());
            let late = self.near_late.get();
            Box::new(move || {
                stops.set(stops.get() + 1);
                let mut near = near.borrow_mut();
                let i = near.iter().position(|r| (r.0, r.1) == (id, view));
                if let Some(i) = i.filter(|_| !late) {
                    // The end of a request comes after its stop.
                    let reply = near.remove(i).2;
                    let context = glib::MainContext::ref_thread_default();
                    context.spawn_local(async move { reply(None) });
                }
            })
        }
    }

    impl ViewerFake {
        /// The items of the neighbour requests that run.
        fn near(&self) -> Vec<i64> {
            self.near.borrow().iter().map(|r| r.0).collect()
        }

        /// Answers the oldest neighbour request with a picture as wide as the view, of the file with the sha256 `file`.
        fn answer_near(&self, file: Option<[u8; 32]>) -> i64 {
            let (id, view, reply) = self.near.borrow_mut().remove(0);
            let w = view.0;
            reply(file.map(|f| (f, Thumb::new(w, 1, vec![0; w as usize * 4]))));
            id
        }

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

    /// MED-031: a video gets no request for a picture, neither in the grid nor in the viewer. Its label has the length and
    /// is never "loading". The viewer shows the name and that this version does not play it, and next goes on.
    /// Control: the photo next to it gets its requests.
    #[test]
    fn a_video_asks_for_no_picture() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let mut g = Grid::new(entries(3));
            g.set_view(&view(3, 3, 0, 1));
            g.plan();
            let video = |id, seconds| Row {
                video: true,
                seconds,
                ..row(id, 1, 0)
            };
            g.page_loaded(
                0,
                vec![video(1000, Some(83)), video(1001, None), row(1002, 1, 0)],
            );
            let ids: Vec<i64> = g.plan().requests.iter().map(|r| r.0).collect();
            assert_eq!(ids, [1002]);
            let day = day_text(20_000);
            assert_eq!(g.label(0), format!("Video, {day}, length 1:23"));
            assert_eq!(g.label(1), format!("Video, {day}"));
            assert!(g.label(2).ends_with("loading"));

            let fake = Rc::new(ViewerFake::default());
            let m = GridModel::new(entries(2), fake.clone());
            m.open_viewer(0);
            let d = Details {
                video: true,
                seconds: Some(3723),
                name: "a.mp4".into(),
                ..details_of(1000)
            };
            m.details_done(fake.request(1000), Some(d));
            assert!(fake.replies.borrow().is_empty());
            assert!(m.viewer_video());
            assert_eq!(
                m.viewer_label(),
                "Video, a.mp4, no playback in this version"
            );
            assert_eq!(
                m.viewer_message(),
                format!("a.mp4: {}", crate::viewer::NO_PLAYBACK)
            );
            let cards = m.viewer_panel().unwrap();
            assert!(cards[2].contains(&("Length", "1:02:03".into())));
            m.viewer_action(Action::Next, (800.0, 600.0));
            assert!(!m.viewer_video());
            m.details_done(fake.request(1001), Some(details_of(1001)));
            assert_eq!(fake.replies.borrow().len(), 2);
            assert_eq!(m.viewer_message(), "");
        })
        .unwrap();
    }

    #[test]
    fn lengths_as_text() {
        let want = [
            (0, "0:00"),
            (9, "0:09"),
            (83, "1:23"),
            (3599, "59:59"),
            (3723, "1:02:03"),
            (360_000, "100:00:00"),
        ];
        for (s, text) in want {
            assert_eq!(length_text(s), text);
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

    /// VIEW-016: each picture that the viewer shows loses its dots at once, also in a fast run. The first look goes to the database,
    /// and the others go together. A picture with no dot, and a picture that only loads ahead, gives no write.
    #[test]
    fn a_fast_run_writes_its_looks_together() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let settle = || while ctx.iteration(false) {};
            let fake = Rc::new(ViewerFake::default());
            fake.workers.set(1);
            let m = GridModel::new(entries(6), fake.clone());
            m.set_viewer_view((8, 8));
            let rows = |changed: bool| -> Vec<Row> {
                let rows = (1000..1006).map(|id| Row {
                    unseen: id != 1002,
                    changed,
                    ..row(id, 1, 0)
                });
                rows.collect()
            };
            let dots = || -> Vec<bool> {
                let g = m.imp().grid.borrow();
                let dot = |r: &Row| r.unseen || r.changed;
                (0..6).map(|p| g.row(p).is_some_and(dot)).collect()
            };
            m.page_loaded(0, Some(rows(false)));
            let sha = Some([0; 32]);
            m.open_viewer(0);
            settle();
            assert_eq!(fake.looks.take(), [vec![(1000, sha)]]);
            for _ in 0..3 {
                m.viewer_action(Action::Next, (8.0, 8.0));
                settle();
            }
            assert_eq!(dots(), [false, false, false, false, true, true]);
            assert!(fake.looks.borrow().is_empty(), "a write for each step");
            // A page from before the writes brings no dot back.
            m.page_loaded(0, Some(rows(true)));
            assert_eq!(dots(), [false, false, false, false, true, true]);
            while fake.looks.borrow().is_empty() {
                ctx.iteration(true);
            }
            assert_eq!(fake.looks.take(), [vec![(1001, sha), (1003, sha)]]);
            m.viewer_action(Action::Next, (8.0, 8.0));
            m.viewer_action(Action::Close, (8.0, 8.0));
            assert_eq!(fake.looks.take(), [vec![(1004, sha)]]);

            // The viewer has the new file before the new row comes.
            let file = FileRef {
                sha256: [9; 32],
                ..row(1000, 1, 0).file.unwrap()
            };
            m.open_viewer(0);
            let r = fake.request(1000);
            let details = Details {
                file: Some(file.clone()),
                ..details_of(1000)
            };
            m.details_done(r, Some(details));
            let mut new = rows(true);
            new[0].file = Some(file);
            m.page_loaded(0, Some(new));
            assert!(!dots()[0]);
            // A later change shows again.
            let mut new = rows(true);
            new[0].file.as_mut().unwrap().sha256 = [7; 32];
            m.page_loaded(0, Some(new));
            assert!(dots()[0]);
            m.stop();
            assert_eq!(fake.looks.take().concat(), [(1000, Some([9; 32]))]);
        })
        .unwrap();
    }

    /// VIEW-016: the only selected picture loses its dots after half a second, and not before. *Mark as Seen* takes them from all
    /// selected pictures.
    #[test]
    fn a_selected_picture_loses_its_dots() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(ViewerFake::default());
            let m = GridModel::new(entries(600), fake.clone());
            let rows = (1000..1128).map(|id| Row {
                unseen: id != 1003,
                ..row(id, 1, 0)
            });
            m.page_loaded(0, Some(rows.collect()));
            let has = |positions: &[u32]| {
                let answer = Rc::new(Cell::new(None));
                let a = answer.clone();
                m.has_dot(positions, Box::new(move |dot| a.set(Some(dot))));
                answer.get().unwrap()
            };
            // One turn of the loop starts the timer of a selection, and it cannot end before the next turn.
            for only in [Some(0), Some(1), None] {
                m.selection_changed(only);
                ctx.iteration(false);
            }
            ctx.block_on(glib::timeout_future(SELECTED + Duration::from_millis(200)));
            assert!(fake.looks.borrow().is_empty(), "no picture stayed selected");
            // The same selection again does not start the time again: else no look comes.
            let start = std::time::Instant::now();
            while fake.looks.borrow().is_empty() {
                assert!(start.elapsed() < Duration::from_secs(20), "no look");
                m.selection_changed(Some(1));
                ctx.iteration(false);
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(start.elapsed() >= SELECTED, "a look before the time");
            assert_eq!(fake.looks.take(), [vec![(1001, Some([0; 32]))]]);
            assert!(!has(&[1, 3]) && has(&[0, 1]));
            // Only the database knows the pictures outside the loaded pages.
            assert!(has(&[1, 500]) && !has(&[1, 501]));
            m.mark_seen(&[0, 1, 2, 500]);
            assert!(!has(&[0, 1, 2, 3]));
            while fake.looks.borrow().is_empty() {
                ctx.iteration(true);
            }
            let looks = [(1000, None), (1002, None), (1500, None)];
            assert_eq!(fake.looks.take(), [looks.to_vec()]);
        })
        .unwrap();
    }

    /// VIEW-016: another program changed the files of two items. The grid keeps the old picture until the new one comes, and
    /// the error of a request for the old file leaves no mark. The viewer opens the new file one time.
    #[test]
    fn a_changed_file_gets_a_new_picture() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let settle = || while ctx.iteration(false) {};
            let fake = Rc::new(ViewerFake::default());
            let m = GridModel::new(entries(3), fake.clone());
            let ids = vec![1000, 1001, 1002];
            m.set_view(&view(3, 3, 0, 1));
            m.plan_now();
            assert_eq!(fake.pages.take(), [(0, ids.clone())]);
            let old: Vec<Row> = ids.iter().map(|&id| row(id, 1, 0)).collect();
            m.page_loaded(0, Some(old.clone()));
            settle();
            fake.take(false, "1000.jpg").send(Ok(thumb(4)));
            settle();
            let items: Vec<_> = (0..3).map(|p| m.item_at(p).unwrap()).collect();
            assert!(items[0].thumb().is_some());

            let mut rows = old;
            let mut new = Vec::new();
            for r in &mut rows[..2] {
                let file = r.file.as_mut().unwrap();
                file.sha256 = [9; 32];
                r.changed = true;
                let (item, file) = (r.id, file.clone());
                new.push(New {
                    item,
                    file,
                    gone: None,
                });
            }
            m.files_changed(&new);
            assert_eq!(fake.pages.take(), [(0, ids.clone())]);
            // A second change during the load: the page loads one more time after it.
            m.files_changed(&new[..1]);
            assert!(fake.pages.borrow().is_empty());
            m.page_loaded(0, Some(rows.clone()));
            assert_eq!(fake.pages.take(), [(0, ids)]);
            m.page_loaded(0, Some(rows));
            assert!(fake.pages.borrow().is_empty());
            assert!(items[0].thumb().is_some(), "the old picture shows");
            // The request of 1001 still has the old file.
            fake.take(false, "1001.jpg").send(Err("old".into()));
            settle();
            assert!(!items[1].label().contains("old"), "{}", items[1].label());
            for (item, name) in items.iter().zip(["1000.jpg", "1001.jpg"]) {
                fake.take(false, name).send(Ok(thumb(8)));
                settle();
                assert_eq!(item.thumb().unwrap().pixels.len(), 8);
            }

            m.open_viewer(0);
            let r1 = fake.request(1000);
            m.details_done(r1, Some(details_of(1000)));
            m.files_changed(&new[1..]);
            assert_eq!(fake.request(1000), r1, "another item changed");
            m.files_changed(&new);
            let r2 = fake.request(1000);
            assert_ne!(r1, r2);
            assert!(m.viewer_image().is_none(), "the old picture");
            let file = Some(new[0].file.clone());
            m.details_done(
                r2,
                Some(Details {
                    file,
                    ..details_of(1000)
                }),
            );
            m.files_changed(&new);
            assert_eq!(fake.request(1000), r2, "the viewer has the new file");
        })
        .unwrap();
    }

    /// VLT-002: with no new order after a lock, the locked pictures leave the grid with their thumbnails, and the other
    /// ones stay.
    #[test]
    fn a_locked_picture_leaves_with_no_new_order() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let e = entries(4);
            let (gone, left) = ([e[1].id, e[3].id], [e[0].id, e[2].id]);
            let m = GridModel::new(e, Rc::new(ViewerFake::default()));
            let orders = m.orders();
            m.leave_out(&gone);
            let ids: Vec<i64> = m.imp().grid.borrow().entries.iter().map(|e| e.id).collect();
            assert_eq!((ids, m.n_items()), (left.to_vec(), 2));
            assert!(m.orders() != orders, "the other pages read again");
        })
        .unwrap();
    }

    /// EVT-030: the grid of an import and the one of the library have the same pictures. A look in one takes the dots of the
    /// other, and the database gets it one time. A changed file reaches both, and so does the hold of a lock.
    #[test]
    fn two_grids_of_a_library_know_the_same() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let [a, b] = [entries(3), entries(3)[1..].to_vec()].map(|e| {
                let fake = Rc::new(ViewerFake::default());
                let m = GridModel::new(e, fake.clone());
                m.set_view(&view(3, 3, 0, 1));
                m.plan_now();
                let (_, ids) = fake.pages.take().remove(0);
                let new = |id| Row {
                    unseen: true,
                    ..row(id, 1, 0)
                };
                m.page_loaded(0, Some(ids.into_iter().map(new).collect()));
                (fake, m)
            });
            let orders = Rc::new(Cell::new(0));
            let n = orders.clone();
            a.1.on_order(move || n.set(n.get() + 1));
            a.1.set_peer(&b.1);
            let dots = |m: &GridModel| -> Vec<bool> {
                let g = m.imp().grid.borrow();
                (0..g.len() as u32)
                    .map(|p| g.row(p).unwrap().unseen)
                    .collect()
            };
            // Control: a picture that the other grid does not have.
            a.1.mark_seen(&[0]);
            assert_eq!(
                (dots(&a.1), dots(&b.1)),
                (vec![false, true, true], vec![true, true])
            );
            b.1.mark_seen(&[1]);
            assert_eq!(
                (dots(&a.1), dots(&b.1)),
                (vec![false, true, false], vec![true, false])
            );
            ctx.iteration(true);
            let written = |f: &ViewerFake| f.looks.take().concat().len();
            assert_eq!((written(&a.0), written(&b.0)), (1, 1));

            let r = row(1001, 1, 0);
            let new = New {
                item: r.id,
                file: r.file.unwrap(),
                gone: None,
            };
            a.1.files_changed(&[new]);
            assert_eq!([a.0.pages.take().len(), b.0.pages.take().len()], [1, 1]);
            for on in [true, false] {
                a.1.hold_neighbours(on);
                assert_eq!(b.1.imp().neighbours.borrow().held, on);
            }
            assert_eq!(orders.get(), 0);
            a.1.reload(entries(2));
            b.1.reload(Vec::new());
            assert_eq!(orders.get(), 1);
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
                    tried: 0,
                    file: [0; 32],
                };
                m.imp()
                    .grid
                    .borrow_mut()
                    .thumbs
                    .put(1000, stored, &Near::default(), &(0..0));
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
    /// image of this model. A zoom ends at the smallest and at the largest zoom.
    #[test]
    fn the_viewer_decides_the_texture_and_the_zoom() {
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
            let at = (9.0, 9.0);
            assert_eq!(m.viewer_label(), "Photo, 1000.jpg, preview", "no zoom");
            assert!(m.viewer_zoom_at(0.8, at, at, view));
            assert!(m.viewer_label().ends_with("zoom 80 % of the fit"));
            assert!((m.viewer_zoom_part(view) - 0.8).abs() < 1e-9 && !m.viewer_pans());
            m.viewer_action(Action::ZoomFit, view);
            assert!(m.viewer_zoom_at(1.25, at, at, view));
            assert!(m.viewer_label().ends_with("zoom 125 % of the fit"));
            assert!(m.viewer_zoom_at(0.8, at, at, view));
            assert!(m.viewer_label().ends_with("preview"));
            m.viewer_action(Action::ZoomIn, view);
            m.viewer_action(Action::ZoomIn, view);
            assert_eq!(
                m.viewer_image_generation(),
                thumb,
                "a zoom keeps the texture"
            );
            for _ in 0..100 {
                m.viewer_action(Action::ZoomIn, view);
            }
            assert!(!m.viewer_zoom_at(1.25, at, at, view));
            let (now, _, max) = m.viewer_zoom_range(view).unwrap();
            assert_eq!(now, max, "at the largest zoom");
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

    /// A model with the viewer on the item at `pos` of `n`, and `workers` neighbour requests at the same time.
    fn near_model(n: usize, pos: u32, workers: usize) -> (Rc<ViewerFake>, GridModel) {
        let fake = Rc::new(ViewerFake::default());
        fake.workers.set(workers);
        let m = GridModel::new(entries(n), fake.clone());
        m.open_viewer(pos);
        assert!(fake.near().is_empty(), "no size yet");
        m.set_viewer_view((800, 600));
        (fake, m)
    }

    const FIT: (f64, f64) = (800.0, 600.0);

    fn part(item: i64, version: Option<i64>) -> Part {
        let name = version.map_or(format!("{item}.jpg"), |v| format!("{item}_v{v}.jpg"));
        let mut file = row(item, 1, 0).file.unwrap();
        file.rel_path = PathBuf::from(&name);
        Part {
            pic: Pic { item, version },
            name,
            file: Some(file),
        }
    }

    fn flip(m: &GridModel, by: isize) {
        let to = m.viewer_set().and_then(|s| s.next(by));
        if let Some(to) = to {
            m.viewer_action(Action::FlipTo(to), FIT);
        }
    }

    /// Item 1020 is the fifth of twelve pictures of its series, and the second of three versions.
    fn with_sets() -> Details {
        let ids = (901..=904).chain([1020]).chain(906..=912);
        Details {
            series: ids.map(|id| part(id, None)).collect(),
            edits: [Some(7), None, Some(9)].map(|v| part(1020, v)).into(),
            ..details_of(1020)
        }
    }

    /// VIEW-032: the flip goes through the series and stops at its ends, and next goes to the next photo from each picture of
    /// it. The files of the commands and the looks follow the picture. A photo with no series does not flip.
    #[test]
    fn the_viewer_flips_through_a_series() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 0);
            let place = || m.viewer_set().map(|s| s.title());
            assert_eq!(place(), None, "no details yet");
            flip(&m, 1);
            assert_eq!(fake.details.borrow().len(), 1);
            m.details_done(fake.request(1020), Some(with_sets()));
            assert_eq!(place().unwrap(), "Series, 5 of 12");
            assert_eq!(m.pics(&[]), [Pic::from(1020)]);
            m.viewer_action(Action::Close, FIT);
            fake.looks.take();
            m.open_viewer(20);
            m.details_done(fake.request(1020), Some(with_sets()));

            flip(&m, 1);
            assert_eq!(place().unwrap(), "Series, 6 of 12");
            let old = fake.request(1020);
            assert_eq!(m.viewer_pic(), Some(906.into()));
            m.details_done(fake.request(906), Some(details_of(906)));
            m.details_done(old, Some(with_sets()));
            assert!(m.viewer_label().contains("906.jpg"), "{}", m.viewer_label());
            assert_eq!((m.ids(&[]), m.pics(&[])), (vec![1020], vec![906.into()]));
            for _ in 0..20 {
                flip(&m, -1);
            }
            assert_eq!(place().unwrap(), "Series, 1 of 12");
            assert_eq!(m.viewer_pic(), Some(901.into()));
            m.flip(11);
            m.flip(12);
            assert_eq!(place().unwrap(), "Series, 12 of 12");
            assert_eq!(m.viewer_pos(), Some(20));
            m.viewer_action(Action::Next, FIT);
            assert_eq!((m.viewer_pic(), place()), (Some(1021.into()), None));
            m.details_done(fake.request(1021), Some(details_of(1021)));
            let requests = fake.details.borrow().len();
            flip(&m, 1);
            assert_eq!((m.viewer_pic(), place()), (Some(1021.into()), None));
            assert_eq!(fake.details.borrow().len(), requests);
            m.viewer_action(Action::Close, FIT);
            let mut looks: Vec<i64> = fake.looks.take().concat().iter().map(|l| l.0).collect();
            looks.dedup();
            assert_eq!(
                looks,
                [1020, 1021],
                "no look at a single picture of a series"
            );
        })
        .unwrap();
    }

    /// VIEW-032: another main picture of the series: the viewer stays open at its picture, which is now the photo of the grid. A
    /// viewer at another photo stays there too. The filter does not hide the new one. Control: a new order from a lock in the
    /// meantime closes the viewer, and the old order does not come back.
    #[test]
    fn the_viewer_stays_at_a_new_main_picture() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let order = |capture: Option<i64>| {
                let mut all = entries(50);
                let old = all.remove(20);
                all.push(Entry {
                    id: 906,
                    capture_ts: capture.unwrap_or(old.capture_ts),
                });
                all.sort_unstable_by_key(key);
                all
            };
            let new = NewCover {
                old: 1020,
                new: 906,
                versions: vec![part(906, None), part(906, Some(4))],
            };
            let open = || {
                let (fake, m) = near_model(50, 20, 0);
                m.details_done(fake.request(1020), Some(with_sets()));
                assert_eq!(m.new_cover(None), None, "the main picture");
                flip(&m, 1);
                assert_eq!(m.new_cover(None), Some((906, 1020)));
                m.set_cover(906, 1020, Box::new(|_| ()));
                assert!(m.trash_runs());
                (fake, m)
            };
            let (_fake, m) = open();
            assert!(!m.cover_done(Some((new.clone(), order(None)))));
            assert_eq!(
                (m.viewer_pic(), m.viewer_pos()),
                (Some(906.into()), Some(20))
            );
            assert_eq!((m.viewer_flipped(), m.ids(&[])), (None, vec![906]));
            let set = m.viewer_set().unwrap().clone();
            assert_eq!(set.title(), "Series, 6 of 12");
            assert_eq!(set.label(5), "6 of 12, main picture, 906.jpg");
            assert_eq!(set.label(4), "5 of 12, 1020.jpg");
            assert_eq!(m.viewer_versions(), new.versions);
            assert_eq!(m.new_cover(None), None);
            assert_eq!(m.new_cover(Some(1020.into())), Some((1020, 906)));
            assert_eq!(
                m.new_cover(Some(5.into())),
                None,
                "no picture of the series"
            );
            assert!(!m.trash_runs());

            let (_fake, m) = open();
            m.viewer_action(Action::Next, FIT);
            assert!(!m.cover_done(Some((new.clone(), order(Some(-9_000_000_000))))));
            assert_eq!(
                (m.viewer_pic(), m.viewer_pos()),
                (Some(1021.into()), Some(20))
            );

            let (_fake, m) = open();
            m.show_new_only(vec![entries(50)[20]]);
            assert_eq!(m.n_items(), 1);
            m.cover_done(Some((new.clone(), order(None))));
            assert_eq!((m.n_items(), m.imp().grid.borrow().id(0)), (1, Some(906)));

            let (_fake, m) = open();
            m.reload(entries(10));
            assert!(!m.viewer_open());
            assert!(m.cover_done(Some((new, order(None)))));
            assert_eq!(m.n_items(), 10);
        })
        .unwrap();
    }

    /// VIEW-032: the other pictures of the series go to the trash while another frame than the main picture shows. The command names
    /// the main picture. The viewer stays open, also the one of the events, and shows the main picture with no series. The Undo
    /// gives the series back, and it goes to the next model of the library. A viewer at another photo stays there. Control: a plain
    /// trash closes the viewer, and its Undo has no series.
    #[test]
    fn the_other_pictures_go_and_the_main_one_shows() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let moved = |ids: &[i64], series: bool| {
                Ok(Moved {
                    done: ids.to_vec(),
                    series: series.then(Before::default),
                    ..Default::default()
                })
            };
            let (fake, m) = near_model(50, 20, 0);
            let (near, events) = near_model(50, 20, 0);
            m.set_peer(&events);
            assert_eq!(m.main_picture(), None, "no details yet");
            for (fake, m) in [(&fake, &m), (&near, &events)] {
                m.details_done(fake.request(1020), Some(with_sets()));
                assert_eq!(m.main_picture(), Some(1020));
                flip(m, 1);
                assert_eq!(m.viewer_pic(), Some(906.into()));
                assert_eq!(m.main_picture(), Some(1020));
            }
            m.trash_others(1020);
            m.trash_others(1020);
            m.trash(&[0]);
            assert_eq!(*fake.others.borrow(), [Ok(1020)], "one at a time");
            m.trash_done(false, moved(&[901, 906], true), Some(entries(50)));
            events.reload(entries(50));
            for (fake, m) in [(&fake, &m), (&near, &events)] {
                assert_eq!(m.viewer_pic(), Some(1020.into()));
                m.details_done(fake.request(1020), Some(details_of(1020)));
                assert!(m.viewer_set().is_none() && m.main_picture().is_none());
            }
            assert_eq!(m.toast(), "2 items moved to the trash");

            let next = GridModel::new(entries(50), fake.clone());
            next.set_undo(m.undo_state());
            next.undo_trash();
            m.undo_trash();
            assert_eq!(
                fake.others.borrow()[1..],
                [(); 2].map(|()| Err(vec![901, 906]))
            );
            m.trash_done(true, moved(&[901, 906], false), Some(entries(50)));
            assert_eq!(m.viewer_pic(), Some(1020.into()));
            m.details_done(fake.request(1020), Some(with_sets()));
            assert_eq!(m.main_picture(), Some(1020));

            m.trash_others(1020);
            m.viewer_action(Action::Next, FIT);
            m.trash_done(false, Err("busy".into()), Some(entries(50)));
            assert_eq!(m.viewer_pic(), Some(1021.into()));

            m.trash(&[]);
            m.trash_done(false, moved(&[1021], false), Some(entries(50)));
            assert!(!m.viewer_open(), "control");
            assert_eq!(m.undo_state(), (vec![1021], None));
        })
        .unwrap();
    }

    /// VIEW-032: a menu opens the versions, also one of them, before the details are there. A slideshow shows only the photo of
    /// the grid.
    #[test]
    fn a_menu_opens_the_versions() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 0);
            let title = || m.viewer_set().map(|s| s.title()).unwrap_or_default();
            m.show_set(SetKind::Versions, Some(2));
            m.details_done(fake.request(1020), Some(with_sets()));
            assert_eq!(title(), "Versions, 3 of 3");
            let edit = Pic {
                item: 1020,
                version: Some(9),
            };
            assert_eq!(m.pics(&[]), [edit]);
            m.show_set(SetKind::Series, None);
            assert_eq!(
                (title().as_str(), m.viewer_pic()),
                ("Series, 5 of 12", Some(1020.into()))
            );
            m.show_set(SetKind::Versions, None);
            assert_eq!(
                (title().as_str(), m.viewer_pic()),
                ("Versions, 2 of 3", Some(1020.into()))
            );
            m.flip(0);
            m.set_viewer_round(Some(Round::All));
            assert_eq!((title().as_str(), m.viewer_pic()), ("", Some(1020.into())));
            m.details_done(fake.request(1020), Some(with_sets()));
            flip(&m, 1);
            assert_eq!((title().as_str(), m.viewer_pic()), ("", Some(1020.into())));
            m.set_viewer_round(None);
            assert_eq!(title(), "Series, 5 of 12");
        })
        .unwrap();
    }

    /// VIEW-026 and VIEW-032: the pictures of the series and the next photos take turns in the same budget. After a flip, the
    /// series is first, in the direction of the flip.
    #[test]
    fn the_pictures_of_a_series_are_neighbours() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 1);
            m.details_done(fake.request(1020), Some(with_sets()));
            let run = |n: usize| {
                let mut seen = Vec::new();
                while seen.len() < n && !fake.near().is_empty() {
                    seen.push(fake.answer_near(Some([0; 32])));
                    while ctx.iteration(false) {}
                }
                seen
            };
            let all = run(100);
            assert_eq!(all[..6], [1021, 906, 1019, 904, 1022, 907]);
            assert_eq!((all.len(), all.last()), (21, Some(&1020)));
            flip(&m, -1);
            assert_eq!(m.viewer_image().unwrap().width, 800, "at once");
            assert_eq!(m.viewer_pic(), Some(904.into()));
            let viewer = m.imp().viewer.borrow();
            let near = viewer.near_pics(50, false, |p| Some(1000 + i64::from(p)));
            let near: Vec<i64> = near.iter().map(|p| p.item).collect();
            assert_eq!(near[..4], [903, 1021, 1020, 1019]);
            assert_eq!((near.len(), near.last()), (21, Some(&904)));
        })
        .unwrap();
    }

    /// The row loads only the pictures that it shows. A picture that leaves the row stops its request and frees its pixels.
    #[test]
    fn the_row_loads_only_what_it_shows() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 0);
            m.details_done(fake.request(1020), Some(with_sets()));
            let window = m.viewer_set().unwrap().window(5);
            assert_eq!(window, 2..7);
            fake.replies.borrow_mut().clear();
            m.show_parts(window.clone(), 64);
            assert_eq!(fake.replies.borrow().len(), 5);
            fake.take(false, "906.jpg")
                .send(Ok(Thumb::new(1, 1, vec![0; 4])));
            fake.take(false, "907.jpg").send(Err("no".into()));
            while ctx.iteration(false) {}
            assert_eq!(m.part_results(), 2);
            assert!(m.part_thumb(906.into()).is_some() && m.part_thumb(907.into()).is_none());
            m.show_parts(window, 64);
            assert_eq!(fake.replies.borrow().len(), 3, "no second request");
            let stopped = fake.stopped.get();
            m.show_parts(6..8, 64);
            assert_eq!(fake.stopped.get(), stopped + 3);
            assert!(m.part_thumb(906.into()).is_none());
            let late = fake.take(false, "903.jpg");
            late.send(Ok(Thumb::new(1, 1, vec![0; 4])));
            while ctx.iteration(false) {}
            assert!(m.part_thumb(903.into()).is_none());
            m.viewer_action(Action::Close, FIT);
            assert!(m.imp().parts.borrow().is_empty());
        })
        .unwrap();
    }

    /// VIEW-026: the 10 items on each side load, the next one first, at most `workers` at the same time. After a step
    /// back, the previous items come first. A video or a file with an error counts as done and gets no second request.
    #[test]
    fn the_neighbours_load_nearest_first() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 3);
            let mut seen = Vec::new();
            while !fake.near().is_empty() {
                assert!(fake.near().len() <= 3);
                // The item at 21 has no picture.
                let file = (fake.near()[0] != 1021).then_some([0; 32]);
                seen.push(fake.answer_near(file) - 1020);
                while ctx.iteration(false) {}
            }
            let mut want: Vec<i64> = (1..=10).flat_map(|d| [d, -d]).collect();
            want.push(0);
            assert_eq!(seen, want);
            m.viewer_action(Action::Previous, FIT);
            assert_eq!(fake.near(), [1009], "only the new item of the range");
            assert!(m.viewer_ahead().is_none(), "one still loads");
            fake.answer_near(Some([0; 32]));
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_ahead().unwrap().width, 800);
            m.viewer_action(Action::Next, FIT);
            m.viewer_action(Action::Next, FIT);
            assert_eq!(fake.near(), [1030, 1031], "the step back dropped 1030");
            m.viewer_action(Action::Close, FIT);
            m.open_viewer(20);
            while ctx.iteration(false) {}
            m.viewer_action(Action::Previous, FIT);
            // The one before is first now. 1021 and 1019 still run from the open.
            let mut near = fake.near();
            near.sort_unstable();
            assert_eq!(near, [1019, 1021, 1022]);
            fake.answer_near(None);
            while ctx.iteration(false) {}
            assert_eq!(fake.near().last(), Some(&1018));
        })
        .unwrap();
    }

    /// VIEW-026: a step to a ready picture shows it in the same call, with no request for a thumbnail. Then the full image
    /// replaces it. Control: a step to an item that is not ready shows no picture, and its late picture shows.
    #[test]
    fn a_step_to_a_ready_neighbour_is_sharp_at_once() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 1);
            let file = details_of(1021).file.unwrap().sha256;
            assert_eq!(fake.answer_near(Some(file)), 1021);
            while ctx.iteration(false) {}
            assert!(m.viewer_image().is_none(), "a picture of another item");
            m.viewer_action(Action::Next, FIT);
            assert_eq!(m.viewer_image().unwrap().width, 800);
            m.details_done(fake.request(1021), Some(details_of(1021)));
            assert_eq!(fake.replies.borrow().len(), 1, "only the full image");
            assert_eq!(m.viewer_label(), "Photo, 1021.jpg, preview");
            fake.take(true, "1021.jpg")
                .send(Ok(Thumb::new(4000, 1, vec![0; 16000])));
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_image().unwrap().width, 4000);
            assert_eq!(m.viewer_label(), "Photo, 1021.jpg, full image");

            m.viewer_action(Action::Next, FIT);
            assert!(m.viewer_image().is_none());
            m.details_done(fake.request(1022), Some(details_of(1022)));
            while fake.near()[0] != 1022 {
                fake.answer_near(Some(file));
                while ctx.iteration(false) {}
            }
            fake.answer_near(Some(details_of(1022).file.unwrap().sha256));
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_image().unwrap().width, 800);
            fake.take(false, "1022.jpg")
                .send(Ok(Thumb::new(512, 1, vec![0; 2048])));
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_image().unwrap().width, 800, "a late thumbnail");
        })
        .unwrap();
    }

    /// VIEW-016, VIEW-026: another program changed a neighbour of the open picture. The ready picture of its old file goes, and a
    /// new one loads. Control: a neighbour that did not change keeps its picture.
    #[test]
    fn a_changed_neighbour_gets_a_new_picture() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 1);
            let ready = |id: i64| m.imp().neighbours.borrow().image(id.into()).is_some();
            let old = details_of(1021).file.unwrap();
            for _ in 0..3 {
                fake.answer_near(Some(old.sha256));
                while ctx.iteration(false) {}
            }
            assert!(ready(1021) && ready(1022), "control");
            let new = New {
                item: 1021,
                file: FileRef {
                    sha256: [9; 32],
                    ..old
                },
                gone: None,
            };
            m.files_changed(&[new]);
            assert!(!ready(1021) && ready(1022));
            while !ready(1021) {
                fake.answer_near(Some([9; 32]));
                while ctx.iteration(false) {}
            }
        })
        .unwrap();
    }

    /// VIEW-026: fast steps leave only requests of the last range, and the others stop. The close, a new grid order and
    /// the end of the library stop all, and their late pictures change nothing. A picture of an item that has another file
    /// now goes.
    #[test]
    fn the_neighbours_follow_the_viewer() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let ready =
                |m: &GridModel, id: i64| m.imp().neighbours.borrow().image(id.into()).is_some();
            let (fake, m) = near_model(200, 0, 4);
            for _ in 0..100 {
                m.viewer_action(Action::Next, FIT);
                assert!(fake.near().len() <= 4);
            }
            while ctx.iteration(false) {}
            assert_eq!(fake.near().len(), 4);
            assert!(fake.near().iter().all(|id| (1090..=1110).contains(id)));
            assert!(fake.near_stops.get() > 0);

            let id = fake.answer_near(Some([9; 32]));
            while ctx.iteration(false) {}
            assert!(ready(&m, id));
            while m.viewer_pos() != Some((id - 1000) as u32) {
                let to_next = i64::from(m.viewer_pos().unwrap()) + 1000 < id;
                let step = if to_next {
                    Action::Next
                } else {
                    Action::Previous
                };
                m.viewer_action(step, FIT);
            }
            assert_eq!(m.viewer_image().unwrap().width, 800);
            m.details_done(fake.request(id), Some(details_of(id)));
            assert!(m.viewer_image().is_none(), "the picture of another file");
            assert!(!ready(&m, id));

            for end in [
                (|m| m.viewer_action(Action::Close, FIT)) as fn(&GridModel),
                |m| m.reload(entries(200).split_off(1)),
                |m| m.stop(),
            ] {
                m.open_viewer(50);
                while ctx.iteration(false) {}
                let id = fake.answer_near(Some([0; 32]));
                while ctx.iteration(false) {}
                assert!(ready(&m, id));
                let (late, _, reply) = fake.near.borrow_mut().remove(0);
                end(&m);
                assert!(!ready(&m, id) && fake.near().is_empty());
                reply(Some(([0; 32], Thumb::new(1, 1, vec![0; 4]))));
                while ctx.iteration(false) {}
                assert!(!ready(&m, late) && m.viewer_image().is_none());
            }
        })
        .unwrap();
    }

    /// VIEW-026: a new size of the window loads the pictures again when the size stays. Until then, a step shows the old
    /// picture. The same size again, or a view for which the pictures have the right size, changes nothing.
    #[test]
    fn a_new_size_keeps_the_old_neighbours_until_the_new_ones() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(3, 0, 1);
            for _ in 0..3 {
                fake.answer_near(Some([0; 32]));
                while ctx.iteration(false) {}
            }
            assert!(fake.near().is_empty());
            // The pictures are as wide as the view, so they have the right size for a higher one too.
            m.set_viewer_view((800, 700));
            ctx.block_on(glib::timeout_future(RESIZED + Duration::from_millis(50)));
            assert_eq!(m.imp().neighbours.borrow().view, (800, 700));
            assert!(fake.near().is_empty(), "the same size again");
            m.set_viewer_view((900, 600));
            m.set_viewer_view((800, 700));
            m.set_viewer_view((1000, 600));
            m.set_viewer_view((1600, 900));
            assert!(fake.near().is_empty(), "the size can still change");
            while fake.near().is_empty() {
                ctx.iteration(true);
            }
            assert_eq!(fake.near.borrow()[0].1, (1600, 900));
            m.viewer_action(Action::Next, FIT);
            assert_eq!(m.viewer_image().unwrap().width, 800, "no flash");
            assert_eq!(fake.answer_near(Some([0; 32])), 1001);
            while ctx.iteration(false) {}
            assert_eq!(m.viewer_image().unwrap().width, 1600);
        })
        .unwrap();
    }

    /// VIEW-022: the panel keeps the lines of the last picture for a short time. When the details are late, the lines go,
    /// also when steps follow each other. Control: details in time.
    #[test]
    fn late_details_clear_the_panel() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(ViewerFake::default());
            let m = GridModel::new(entries(9), fake.clone());
            let changes = Rc::new(Cell::new(0));
            let c = changes.clone();
            m.connect_viewer_label_notify(move |_| c.set(c.get() + 1));
            let rest = |part| ctx.block_on(glib::timeout_future(DETAILS_LATE.mul_f64(part)));
            m.open_viewer(0);
            m.details_done(fake.request(1000), Some(details_of(1000)));
            changes.set(0);
            rest(1.5);
            assert!(m.viewer_panel().is_some_and(|c| !c.is_empty()));
            assert_eq!(changes.get(), 0, "control: no timer runs");

            m.viewer_action(Action::Next, FIT);
            assert_eq!(m.viewer_panel(), None, "the lines stay");
            rest(0.7);
            m.viewer_action(Action::Next, FIT);
            changes.set(0);
            rest(0.7);
            assert_eq!(m.viewer_panel(), Some(vec![]));
            assert_eq!(changes.get(), 1, "the glue gets the change");
            // After a transition, the time starts again.
            m.viewer_at_rest();
            rest(0.7);
            assert_eq!(m.viewer_panel(), None);
            rest(0.7);
            assert_eq!(m.viewer_panel(), Some(vec![]));
            m.details_done(fake.request(1002), Some(details_of(1002)));
            m.viewer_at_rest();
            changes.set(0);
            rest(1.5);
            assert!(m.viewer_panel().is_some_and(|c| !c.is_empty()));
            assert_eq!(changes.get(), 0, "no timer with the details");
        })
        .unwrap();
    }

    /// VIEW-026: a stopped request counts until its end, also after the viewer closed and opened again. Thus never more than
    /// `workers` pictures decode.
    #[test]
    fn a_stopped_neighbour_counts_until_its_end() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(ViewerFake::default());
            fake.workers.set(4);
            fake.near_late.set(true);
            let m = GridModel::new(entries(200), fake.clone());
            m.set_viewer_view((800, 600));
            m.open_viewer(0);
            let first = fake.near();
            for _ in 0..50 {
                m.viewer_action(Action::Next, FIT);
            }
            m.viewer_action(Action::Close, FIT);
            m.open_viewer(100);
            assert_eq!((fake.near(), fake.near_stops.get()), (first, 4));
            for n in 1..=4 {
                fake.answer_near(Some([0; 32]));
                while ctx.iteration(false) {}
                assert_eq!(fake.near().len(), 4);
                let new = fake.near().iter().filter(|id| **id >= 1090).count();
                assert_eq!(new, n, "each end starts one request");
            }
        })
        .unwrap();
    }

    /// VIEW-014: the viewer asks for the stored preview of a photo. A new grid order, for example after an import or an Undo,
    /// and a lock of pictures reach the source.
    #[test]
    fn the_source_of_the_stored_previews_gets_each_change() {
        #[derive(Default)]
        struct Fake(RefCell<Vec<String>>, Cell<u64>);
        impl Source for Fake {
            fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
            fn thumb(&self, _: &FileRef, _: u32, _: ThumbReply) -> Box<dyn FnOnce()> {
                Box::new(|| {})
            }
            fn details(&self, _: &GridModel, request: u64, _: Pic) {
                self.1.set(request);
            }
            fn stored(&self, file: &FileRef, _: ThumbReply) -> Box<dyn FnOnce()> {
                let name = file.rel_path.display();
                self.0.borrow_mut().push(format!("stored {name}"));
                Box::new(|| {})
            }
            fn changed(&self) {
                self.0.borrow_mut().push("changed".into());
            }
            fn hold(&self, on: bool) {
                self.0.borrow_mut().push(format!("hold {on}"));
            }
        }
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(Fake::default());
            let m = GridModel::new(entries(3), fake.clone());
            m.open_viewer(0);
            m.details_done(fake.1.get(), Some(details_of(1000)));
            m.hold_neighbours(true);
            m.hold_neighbours(false);
            m.reload(entries(4));
            // The end of an Undo.
            m.trash_done(true, Ok(Moved::default()), Some(entries(5)));
            let want = [
                "stored 1000.jpg",
                "hold true",
                "hold false",
                "changed",
                "changed",
            ];
            assert_eq!(*fake.0.borrow(), want);
        })
        .unwrap();
    }

    /// VLT-023 and VIEW-026: a lock of pictures stops all neighbour requests and frees the pictures. No request starts
    /// until its end, also after a step or a new size. Then they load again.
    #[test]
    fn a_lock_holds_the_neighbours() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 3);
            let id = fake.answer_near(Some([0; 32]));
            while ctx.iteration(false) {}
            assert!(
                m.imp().neighbours.borrow().image(id.into()).is_some(),
                "control"
            );
            m.hold_neighbours(true);
            assert!(m.imp().neighbours.borrow().image(id.into()).is_none());
            m.viewer_action(Action::Next, FIT);
            m.set_viewer_view((900, 600));
            glib::MainContext::ref_thread_default()
                .block_on(glib::timeout_future(RESIZED + Duration::from_millis(50)));
            assert!(fake.near().is_empty());
            m.hold_neighbours(false);
            assert_eq!(fake.near(), [1022, 1020, 1023]);
            assert_eq!(fake.near.borrow()[0].1, (900, 600));
        })
        .unwrap();
    }

    /// The details say that the shown item is not in the library: its ready picture goes, and a late one does not show.
    #[test]
    fn an_item_that_is_gone_shows_no_neighbour_picture() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (fake, m) = near_model(50, 20, 1);
            let id = fake.answer_near(Some([0; 32]));
            while ctx.iteration(false) {}
            m.viewer_action(Action::Next, FIT);
            assert_eq!(m.viewer_image().unwrap().width, 800, "control");
            m.details_done(fake.request(id), None);
            assert!(m.viewer_image().is_none());
            assert!(m.imp().neighbours.borrow().image(id.into()).is_none());
            let gone = "Photo, no image: the item is not in the library";
            assert_eq!(m.viewer_label(), gone);
            let late = Thumb::new(1, 1, vec![0; 4]);
            assert!(!m.imp().viewer.borrow_mut().show_neighbour([0; 32], late));
        })
        .unwrap();
    }

    /// A source with the real pool: each neighbour request hangs in its job until the test sends or drops the gate.
    struct PoolSource {
        pool: Pool,
        gate: Arc<Mutex<mpsc::Receiver<()>>>,
        started: mpsc::Sender<&'static str>,
    }

    impl Source for PoolSource {
        fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
        fn thumb(&self, _: &FileRef, _: u32, _: ThumbReply) -> Box<dyn FnOnce()> {
            Box::new(|| {})
        }
        fn details(&self, _: &GridModel, _: u64, _: Pic) {}
        fn neighbour_workers(&self) -> usize {
            crate::viewer::neighbour_workers(self.pool.threads())
        }
        fn neighbour(&self, _: Pic, _: (u32, u32), reply: NeighbourReply) -> Box<dyn FnOnce()> {
            let (gate, started) = (self.gate.clone(), self.started.clone());
            self.pool.submit_with(Class::Neighbour, move |()| {
                started.send("neighbour").unwrap();
                let _ = gate.lock().unwrap().recv();
                reply(None);
            });
            Box::new(|| {})
        }
    }

    /// ARC-030 and VIEW-026, with 2 pool threads: the neighbours that hang leave one thread, so a visible thumbnail
    /// starts. A neighbour comes before a long queue of an import.
    #[test]
    fn the_neighbours_share_the_pool() {
        const LIMIT: Duration = Duration::from_secs(20);
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let (gate, wait) = mpsc::channel();
            let (started, starts) = mpsc::channel();
            let source = Rc::new(PoolSource {
                pool: Pool::new(std::num::NonZero::new(2).unwrap()).unwrap(),
                gate: Arc::new(Mutex::new(wait)),
                started: started.clone(),
            });
            let m = GridModel::new(entries(50), source.clone());
            // A failure drops the gate before the pool, whose drop waits for its jobs.
            let gate = gate;
            m.set_viewer_view((800, 600));
            m.open_viewer(20);
            assert_eq!(starts.recv_timeout(LIMIT), Ok("neighbour"));
            let s = started.clone();
            let thumb = move |_: &mut ()| s.send("thumbnail").unwrap();
            source.pool.submit_with(Class::VisibleThumbnail, thumb);
            assert_eq!(starts.recv_timeout(LIMIT), Ok("thumbnail"));

            // One thread has the neighbour. The other one gets the import, whose first job holds it.
            let (end, held) = mpsc::channel::<()>();
            let s = started.clone();
            source.pool.submit_with(Class::Import, move |()| {
                s.send("import").unwrap();
                let _ = held.recv();
            });
            assert_eq!(starts.recv_timeout(LIMIT), Ok("import"));
            for _ in 0..20 {
                let s = started.clone();
                let import = move |_: &mut ()| s.send("import").unwrap();
                source.pool.submit_with(Class::Import, import);
            }
            // This neighbour comes into the queue after the whole import.
            let s = started.clone();
            source.pool.submit_with(Class::Neighbour, move |()| {
                s.send("neighbour").unwrap();
            });
            end.send(()).unwrap();
            assert_eq!(starts.recv_timeout(LIMIT), Ok("neighbour"));
            drop(gate);
            m.stop();
        })
        .unwrap();
        assert_eq!(
            [0, 1, 2, 4, 16].map(crate::viewer::neighbour_workers),
            [1, 1, 1, 3, 4]
        );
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
        let moved = |done: Vec<i64>, failed: Vec<(i64, String)>| {
            Ok(Moved {
                done,
                failed,
                ..Default::default()
            })
        };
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
            trash_text(false, &Err("Read-only file system (os error 30)".into())),
            "The move to the trash failed: Read-only file system"
        );
        assert_eq!(
            trash_text(
                true,
                &moved(vec![], vec![(2, "a: Bad (os error 9); more".into())])
            ),
            "1 item did not move: a: Bad; more"
        );
        assert_eq!(
            trash_text(false, &Err("no writer".into())),
            "The move to the trash failed: no writer"
        );
        let cancelled = |done| {
            Ok(Moved {
                done,
                left: vec![7; 36],
                ..Default::default()
            })
        };
        assert_eq!(
            trash_text(false, &cancelled(vec![1; 64])),
            "64 items moved to the trash. Cancelled: 36 items did not change"
        );
        assert_eq!(
            trash_text(true, &cancelled(vec![])),
            "Cancelled: 36 items did not change"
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
            ..Default::default()
        };
        assert_eq!(recovery_message(&ok, None), None);
        assert_eq!(recovery_message(&ok, import()), import(), "control");
        let mut bad = Moved {
            done: vec![],
            failed: vec![(2, "d/a.jpg: another file is at the target path".into())],
            ..Default::default()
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
        let new = entries(4)[1..].to_vec();
        let c = changes(&g.entries, &new, false);
        let mut running = g.reload(new, &c);
        running.sort_unstable();
        assert_eq!(running, [1002, 1003]);
        assert!(g.thumbs.map.contains_key(&1000) && g.failed.contains_key(&1001));
        assert_eq!(g.id(0), Some(1001));
        assert!(g.row(0).is_none(), "the pages went");
        assert_eq!(g.plan().pages.len(), 1);
    }

    /// LIB-050: after an import, an item shows another file. Its old thumbnail shows until the new one comes, and a
    /// request for the new file goes out. Control: an item with the same file has no new request.
    #[test]
    fn a_new_current_file_gets_a_new_thumbnail() {
        let mut g = Grid::new(entries(2));
        g.set_view(&view(2, 4, 0, 1));
        g.plan();
        let rows = || vec![row(1000, 1, 0), row(1001, 1, 0)];
        g.page_loaded(0, rows());
        for (id, _, _, request) in g.plan().requests {
            g.thumb_done(id, request, Ok(thumb(4)));
        }
        g.reload(entries(2), &[]);
        assert_eq!(g.plan().pages.len(), 1);
        let mut new = rows();
        new[1].file.as_mut().unwrap().sha256 = [9; 32];
        g.page_loaded(0, new);
        assert!(g.thumb(1).is_some(), "the old picture stays");
        let requests = g.plan().requests;
        assert_eq!(requests.iter().map(|r| r.0).collect::<Vec<_>>(), [1001]);
        g.thumb_done(1001, requests[0].3, Ok(thumb(4)));
        assert!(g.plan().requests.is_empty());
    }

    /// LIB-050: the thumbnail of a RAW file failed, and then the item shows its JPEG. The failed mark goes, and a request
    /// for the new file goes out. Control: an item with the same file keeps its failed mark and has no new request.
    #[test]
    fn a_new_current_file_has_no_failed_mark() {
        let mut g = Grid::new(entries(2));
        g.set_view(&view(2, 4, 0, 1));
        g.plan();
        let rows = || vec![row(1000, 1, 0), row(1001, 1, 0)];
        g.page_loaded(0, rows());
        for (id, _, _, request) in g.plan().requests {
            g.thumb_done(id, request, Err("bad".into()));
        }
        g.reload(entries(2), &[]);
        assert_eq!(g.plan().pages.len(), 1);
        let mut new = rows();
        new[1].file.as_mut().unwrap().sha256 = [9; 32];
        g.page_loaded(0, new);
        assert!(g.failed.contains_key(&1000) && !g.failed.contains_key(&1001));
        let requests = g.plan().requests;
        assert_eq!(requests.iter().map(|r| r.0).collect::<Vec<_>>(), [1001]);
    }

    /// VIEW-016: the database had another time for two files with the same content. The scan gives the right time after the error
    /// of the first request, and during the one of the second. Both get a new request. Control: rows with no change ask for nothing.
    #[test]
    fn a_new_time_of_a_file_has_no_failed_mark() {
        let mut g = Grid::new(entries(3));
        g.set_view(&view(3, 4, 0, 1));
        g.plan();
        let mut rows: Vec<Row> = (1000..1003).map(|id| row(id, 1, 0)).collect();
        g.page_loaded(0, rows.clone());
        let old = g.plan().requests;
        for (id, _, _, request) in &old[..2] {
            g.thumb_done(*id, *request, Err("stale".into()));
        }
        assert_eq!(g.failed.len(), 2);
        g.page_loaded(0, rows.clone());
        assert!(g.plan().requests.is_empty(), "control");
        for r in &mut rows[1..] {
            r.file.as_mut().unwrap().mtime_ns = 5;
        }
        g.page_loaded(0, rows);
        assert_eq!(
            g.thumb_done(1002, old[2].3, Err("stale".into())),
            Some(vec![])
        );
        assert!(g.failed.contains_key(&1000) && g.failed.len() == 1);
        let requests = g.plan().requests;
        assert_eq!(
            requests.iter().map(|r| r.0).collect::<Vec<_>>(),
            [1001, 1002]
        );
        assert!(requests.iter().all(|r| r.2.mtime_ns == 5));
    }

    /// VLT-021: the window shows an empty model after the locked view. The panel gets its text from the model.
    #[test]
    fn a_model_with_no_item_has_no_text_for_the_panel() {
        let m = GridModel::new(Vec::new(), Rc::new(TrashFake::default()));
        assert_eq!(m.viewer_panel(), Some(vec![]));
        assert_eq!(m.viewer_label() + &m.viewer_message(), "");
    }

    /// An Undo that ends after a lock of pictures: its order still has the locked item, so the grid does not take it.
    /// Control: without a new order, the grid takes the one of the Undo.
    #[test]
    fn a_late_undo_does_not_show_a_locked_item() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            for locked in [false, true] {
                let m = GridModel::new(entries(4), Rc::new(TrashFake::default()));
                let done = || {
                    Ok(Moved {
                        done: vec![1000],
                        failed: vec![],
                        ..Default::default()
                    })
                };
                m.trash(&[0]);
                assert!(!m.trash_done(false, done(), Some(entries(4)[1..].to_vec())));
                m.undo_trash();
                if locked {
                    m.reload(entries(4)[2..].to_vec());
                }
                assert_eq!(m.trash_done(true, done(), Some(entries(4))), locked);
                assert_eq!(m.n_items(), if locked { 2 } else { 4 });
            }
        })
        .unwrap();
    }

    /// LIB-012: one trash or restore runs at a time, and a second one does nothing. A trash that moves nothing, or that ends
    /// with an error, keeps the Undo of the one before, but its own toast has no Undo.
    #[test]
    fn one_trash_at_a_time_and_a_failed_one_keeps_the_undo() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(TrashFake::default());
            let m = GridModel::new(entries(4), fake.clone());
            let calls = || fake.calls.borrow().len();
            let done = |ids: &[i64]| {
                Ok(Moved {
                    done: ids.to_vec(),
                    failed: vec![],
                    ..Default::default()
                })
            };
            m.trash(&[0]);
            assert!(m.trash_runs() && !m.can_undo());
            m.trash(&[1]);
            assert_eq!(calls(), 1, "a second trash");
            m.trash_done(false, done(&[1000]), Some(entries(4)[1..].to_vec()));
            assert!(m.can_undo() && m.toast_has_undo());

            m.trash(&[0]);
            m.undo_trash();
            assert_eq!(calls(), 2, "an undo while a trash runs");
            m.trash_done(false, Err("busy".into()), None);
            assert!(m.can_undo() && !m.toast_has_undo());
            m.trash(&[0]);
            let failed = Moved {
                done: vec![],
                failed: vec![(1001, "busy".into())],
                ..Default::default()
            };
            m.trash_done(false, Ok(failed), None);
            assert!(m.can_undo() && !m.toast_has_undo());

            m.undo_trash();
            assert_eq!(fake.calls.borrow()[3], (vec![1000], true));
            m.undo_trash();
            m.trash(&[0]);
            assert_eq!(calls(), 4, "a trash while a restore runs");
            m.trash_done(true, done(&[1000]), Some(entries(4)));
            assert!(!m.can_undo() && !m.toast_has_undo() && !m.trash_runs());

            // The items that a restore leaves in the trash keep their Undo.
            m.trash(&[0, 1]);
            m.trash_done(false, done(&[1000, 1001]), Some(entries(4)[2..].to_vec()));
            m.undo_trash();
            m.trash_done(true, Err("busy".into()), None);
            assert!(m.can_undo() && m.toast_has_undo(), "a failed restore");
            m.undo_trash();
            assert_eq!(fake.calls.borrow()[6], (vec![1000, 1001], true));
            let part = Moved {
                done: vec![1000],
                failed: vec![(1001, "busy".into())],
                ..Default::default()
            };
            m.trash_done(true, Ok(part), None);
            assert!(m.can_undo() && m.toast_has_undo(), "a part");
            m.undo_trash();
            assert_eq!(fake.calls.borrow()[7], (vec![1001], true));
            m.trash_done(true, done(&[1001]), Some(entries(4)));
            assert!(!m.can_undo() && !m.toast_has_undo());

            // A cancel: the Undo has the items that moved, and after its own cancel the ones that are still in the trash.
            let cancelled = |done: &[i64], left: &[i64]| {
                Ok(Moved {
                    done: done.to_vec(),
                    left: left.to_vec(),
                    ..Default::default()
                })
            };
            m.trash(&[0, 1, 2]);
            m.trash_done(
                false,
                cancelled(&[1000, 1001], &[1002]),
                Some(entries(4)[2..].to_vec()),
            );
            assert_eq!(m.undo_state().0, [1000, 1001]);
            m.undo_trash();
            m.trash_done(true, cancelled(&[1000], &[1001]), None);
            assert_eq!(m.undo_state().0, [1001]);
            assert!(m.toast_has_undo());
        })
        .unwrap();
    }

    /// The Undo has only the items that are still in the trash: a delete for good or a restore on the page of the trash
    /// takes the others (LIB-051).
    #[test]
    fn the_undo_forgets_the_items_that_left_the_trash() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let fake = Rc::new(TrashFake::default());
            let m = GridModel::new(entries(4), fake.clone());
            m.trash(&[0, 1]);
            let moved = Moved {
                done: vec![1000, 1001],
                failed: vec![],
                ..Default::default()
            };
            m.trash_done(false, Ok(moved), Some(entries(4)[2..].to_vec()));
            m.forget_undo(&[1000, 7]);
            assert!(m.can_undo());
            // The locked view takes the place of the model, and then the library comes back.
            let next = GridModel::new(entries(4)[2..].to_vec(), fake.clone());
            next.set_undo(m.undo_state());
            next.undo_trash();
            assert_eq!(fake.calls.borrow()[1], (vec![1001], true));
            m.forget_undo(&[1001]);
            assert!(!m.can_undo());
            m.undo_trash();
            assert_eq!(fake.calls.borrow().len(), 2);
        })
        .unwrap();
    }

    /// A cell whose file is not there now loses the thumbnail of the file before. Control: a row with the file keeps it.
    #[test]
    fn a_row_with_no_file_drops_its_thumbnail() {
        let mut g = Grid::new(entries(1));
        let row = |file: bool| Row {
            id: 1000,
            video: false,
            seconds: None,
            versions: 1,
            frames: 0,
            unseen: false,
            changed: false,
            raw: false,
            file: file.then(|| FileRef {
                rel_path: "a.jpg".into(),
                sha256: [1; 32],
                size: 1,
                mtime_ns: 1,
            }),
        };
        let stored = Stored {
            thumb: Thumb::new(1, 1, vec![0; 4]),
            pos: 0,
            cover: 1,
            tried: 0,
            file: [1; 32],
        };
        g.thumbs.put(1000, stored, &Near::default(), &(0..0));
        g.page_loaded(0, vec![row(true)]);
        assert!(g.thumb(0).is_some(), "control");
        g.page_loaded(0, vec![row(false)]);
        assert!(g.thumb(0).is_none());
        assert_eq!(g.thumbs.bytes, 0);
    }

    /// The page of the trash drops each picture and each failed mark when the user leaves it. Control: a reload keeps them.
    #[test]
    fn a_cleared_grid_keeps_no_picture() {
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let m = GridModel::new(entries(2), Rc::new(TrashFake::default()));
            let stored = Stored {
                thumb: Thumb::new(1, 1, vec![0; 4]),
                pos: 0,
                cover: 1,
                tried: 0,
                file: [1; 32],
            };
            let held = || {
                let g = m.imp().grid.borrow();
                (g.thumbs.map.len(), g.thumbs.bytes, g.failed.len())
            };
            {
                let mut g = m.imp().grid.borrow_mut();
                g.thumbs.put(1000, stored, &Near::default(), &(0..0));
                g.failed
                    .insert(1001, ("why".into(), row(1001, 1, 0).file.unwrap()));
            }
            m.reload(Vec::new());
            assert_eq!(held(), (1, 4, 1), "control");
            m.clear();
            assert_eq!((held(), m.n_items()), ((0, 0, 0), 0));
        })
        .unwrap();
    }

    /// The entries of the trash with no date have a time far before each date. The grid has a layout for them.
    #[test]
    fn an_order_with_no_dates_has_a_layout() {
        let entry = |id, capture_ts| Entry { id, capture_ts };
        let list = vec![
            entry(-1, 1_790_000_000_000),
            entry(-2, -5),
            entry(1, -(1 << 50)),
        ];
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let m = GridModel::new(list, Rc::new(TrashFake::default()));
            m.set_split(None);
            assert_eq!(m.layout(2, 100.0).len(), 3);
        })
        .unwrap();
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
                ..Default::default()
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
                ..Default::default()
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

    /// Keeps the numbers of the requests for the new items, and the looks.
    #[derive(Default)]
    struct Unseen {
        requests: RefCell<Vec<u64>>,
        looks: RefCell<Vec<Look>>,
    }

    impl Source for Unseen {
        fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
        fn thumb(&self, _: &FileRef, _: u32, _: ThumbReply) -> Box<dyn FnOnce()> {
            Box::new(|| {})
        }
        fn look(&self, looks: Vec<Look>) {
            self.looks.borrow_mut().extend(looks);
        }
        fn unseen(&self, _: &GridModel, request: u64) {
            self.requests.borrow_mut().push(request);
        }
    }

    impl Unseen {
        /// Answers the last request with the items `ids` of `all`.
        fn answer(&self, m: &GridModel, all: &[Entry], ids: &[i64]) {
            let list = all.iter().filter(|e| ids.contains(&e.id)).copied();
            let last = *self.requests.borrow().last().expect("a request");
            m.unseen_done(last, Some(list.collect()));
        }
    }

    fn shown(m: &GridModel) -> Vec<i64> {
        let all: Vec<u32> = (0..m.n_items()).collect();
        m.ids(&all)
    }

    fn in_context(f: impl FnOnce()) {
        glib::MainContext::new().with_thread_default(f).unwrap();
    }

    /// VIEW-017: *Oldest* turns the order around, and each new list of the library gets the same order. The view goes to the
    /// top, the thumbnails stay with their items, and the viewer closes.
    #[test]
    fn the_oldest_first_order_stays_at_each_new_list() {
        in_context(|| {
            let all = entries(300);
            let ids: Vec<i64> = all.iter().map(|e| e.id).collect();
            let turned = |l: &[i64]| l.iter().rev().copied().collect::<Vec<_>>();
            let m = GridModel::new(all.clone(), Rc::new(Unseen::default()));
            m.set_view(&View {
                value: 1000.0,
                ..view(300, 10, 0, 3)
            });
            let stored = Stored {
                thumb: thumb(16),
                pos: 7,
                cover: 32,
                tried: 0,
                file: [0; 32],
            };
            let near = Near::default();
            m.imp()
                .grid
                .borrow_mut()
                .thumbs
                .put(ids[7], stored, &near, &(0..300));
            m.open_viewer(3);
            m.set_oldest_first(true);
            assert_eq!(shown(&m), turned(&ids));
            assert!(!m.viewer_open());
            assert_eq!(m.place().unwrap().0, 0.0, "the top");
            let now = m.ruler().unwrap().now;
            assert_eq!(now, crate::ruler::Date::new(all[299].capture_ts));
            assert_eq!(m.imp().grid.borrow().thumbs.map[&ids[7]].pos, 292);
            // A cell stays with its item when the first ones go, and the selection with it.
            let item = m.item(50).and_downcast::<GridItem>().unwrap();
            m.reload(all[..290].to_vec());
            assert_eq!(m.imp().grid.borrow().id(40), Some(ids[249]));
            assert_eq!(item.imp().position.get(), 40);
            m.reload(all.clone());
            assert_eq!(item.imp().position.get(), 50);
            // An import, a lock with no new order, and a trash.
            m.reload(all[10..].to_vec());
            assert_eq!(shown(&m), turned(&ids[10..]));
            m.reload(all.clone());
            m.leave_out(&ids[..5]);
            assert_eq!(shown(&m), turned(&ids[5..]));
            m.trash_done(false, Err("x".into()), Some(all[20..].to_vec()));
            assert_eq!(shown(&m), turned(&ids[20..]));
            // The next picture of the viewer is the next one of the grid.
            m.open_viewer(0);
            m.viewer_action(Action::Next, (100.0, 100.0));
            assert_eq!(m.ids(&[]), [ids[298]]);
            m.set_oldest_first(false);
            assert_eq!(shown(&m), ids[20..]);
            // An empty library takes the order for its first items.
            m.clear();
            m.set_oldest_first(true);
            m.reload(all);
            assert_eq!(shown(&m), turned(&ids));
        });
    }

    /// VIEW-017: *New* shows only the items that the source gives. A look takes no item away before the next list. Control: at
    /// that list, it goes.
    #[test]
    fn a_picture_with_a_look_stays_until_the_next_list() {
        in_context(|| {
            let (all, source) = (entries(10), Rc::new(Unseen::default()));
            let m = GridModel::new(all.clone(), source.clone());
            m.mark_seen(&[9]);
            m.set_new_only(true);
            // The source has the look before it reads.
            assert_eq!(*source.looks.borrow(), [(1009, None)]);
            assert_eq!(shown(&m).len(), 10, "no list yet");
            source.answer(&m, &all, &[1001, 1004, 1006]);
            assert_eq!(shown(&m), [1001, 1004, 1006]);
            m.mark_seen(&[1]);
            m.open_viewer(0);
            m.viewer_action(Action::Next, (100.0, 100.0));
            assert_eq!(m.ids(&[]), [1004]);
            m.viewer_action(Action::Close, (100.0, 100.0));
            assert_eq!(shown(&m), [1001, 1004, 1006]);
            // An import.
            let mut more = vec![Entry {
                id: 1,
                capture_ts: 30_000 * DAY,
            }];
            more.extend(&all);
            m.reload(more.clone());
            assert_eq!(shown(&m), [1001, 1004, 1006]);
            source.answer(&m, &more, &[1, 1001, 1006]);
            assert_eq!(shown(&m), [1, 1001, 1006]);
            // The order works with the filter, and a delete keeps both.
            m.set_oldest_first(true);
            assert_eq!(shown(&m), [1006, 1001, 1]);
            m.trash_done(false, Err("x".into()), Some(all.clone()));
            assert_eq!(shown(&m), [1006, 1001]);
            // The undo.
            m.trash_done(true, Err("x".into()), Some(more.clone()));
            source.answer(&m, &more, &[1, 1001, 1006]);
            assert_eq!(shown(&m), [1006, 1001, 1]);
            m.set_new_only(false);
            let mut old: Vec<i64> = more.iter().map(|e| e.id).collect();
            old.reverse();
            assert_eq!(shown(&m), old);
            assert!(!m.hides_all());
        });
    }

    /// VIEW-017: an item that left the library never comes back with a late list of the new ones. An old answer, an answer after
    /// the end of the filter and a failed read show no wrong items.
    #[test]
    fn a_late_list_of_new_pictures_shows_no_locked_picture() {
        in_context(|| {
            let (all, source) = (entries(10), Rc::new(Unseen::default()));
            let m = GridModel::new(all.clone(), source.clone());
            m.set_new_only(true);
            source.answer(&m, &all, &[1001, 1004]);
            // The lock of 1004. The answer of now was read before it.
            m.leave_out(&[1004]);
            assert_eq!(shown(&m), [1001]);
            source.answer(&m, &all, &[1001, 1004]);
            assert_eq!(shown(&m), [1001]);
            m.leave_out(&[1001]);
            assert!(m.hides_all(), "other items are in the library");
            let old = *source.requests.borrow().last().unwrap();
            m.set_new_only(false);
            m.unseen_done(old, Some(Vec::new()));
            assert_eq!(shown(&m).len(), 8);
            m.set_new_only(true);
            m.unseen_done(old, Some(Vec::new()));
            assert_eq!(shown(&m).len(), 8, "the answer to an old request");
            source.answer(&m, &all, &[1002]);
            assert_eq!(shown(&m), [1002]);
            m.reload(all.clone());
            let last = *source.requests.borrow().last().unwrap();
            let tells = Rc::new(Cell::new(0));
            let t = tells.clone();
            m.connect_new_only_notify(move |_| t.set(t.get() + 1));
            m.unseen_done(last, None);
            assert_eq!((m.new_only(), shown(&m).len(), tells.get()), (false, 10, 1));
            m.show_new_only(Vec::new());
            assert!(m.new_only() && m.hides_all());
            m.clear();
            assert!(
                !m.hides_all(),
                "an empty library has no new picture to hide"
            );
        });
    }

    /// VIEW-017: a list that follows the signals of the model as GTK does has the right items after each change of the order, of
    /// the filter and of the library, in random rows with a fixed seed. A selection never gets an item that does not show.
    #[test]
    fn the_filter_and_the_order_agree_in_any_row_of_changes() {
        let mut seed = 11u64;
        let mut below = |n: u64| {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (seed >> 33) % n
        };
        let mut filtered = 0;
        for round in 0..60 {
            in_context(|| {
                let n = [5, 60, 900][round % 3];
                // Some items have the same time.
                let pool: Vec<Entry> = (0..n)
                    .map(|id| Entry {
                        id,
                        capture_ts: -id / 3 * 60,
                    })
                    .collect();
                let mut now = pool.clone();
                let source = Rc::new(Unseen::default());
                let m = GridModel::new(now.clone(), source.clone());
                let mirror = Rc::new(RefCell::new(shown(&m)));
                let l = mirror.clone();
                m.connect_items_changed(move |m, pos, removed, added| {
                    let new = (pos..pos + added).map(|p| m.item_at(p).unwrap().position());
                    let new = m.ids(&new.collect::<Vec<_>>());
                    let (pos, end) = (pos as usize, (pos + removed) as usize);
                    l.borrow_mut().splice(pos..end, new);
                    assert_eq!(m.n_items() as usize, l.borrow().len());
                });
                // The selection of the user, by id.
                let picked: Rc<RefCell<Vec<i64>>> = Rc::default();
                let (p, w) = (picked.clone(), m.downgrade());
                m.set_keep_selection(Box::new(move |new_pos, after, change| {
                    let m = w.upgrade().unwrap();
                    let old = shown(&m);
                    let at = |id: &i64| old.iter().position(|o| o == id).unwrap() as u32;
                    let kept: Vec<u32> = p.borrow().iter().map(at).filter_map(new_pos).collect();
                    change();
                    let kept = if after == After::Selection {
                        m.ids(&kept)
                    } else {
                        Vec::new()
                    };
                    assert!(kept.iter().all(|id| p.borrow().contains(id)));
                    p.replace(kept);
                }));
                let (mut oldest, mut new) = (false, None::<Vec<i64>>);
                for _ in 0..40 {
                    picked.replace(shown(&m).into_iter().step_by(3).collect());
                    let _cells: Vec<_> = (0..20).filter_map(|p| m.item_at(p)).collect();
                    match below(4) {
                        0 => {
                            oldest = !oldest;
                            m.set_oldest_first(oldest);
                        }
                        1 if m.new_only() => {
                            new = None;
                            m.set_new_only(false);
                        }
                        1 => m.set_new_only(true),
                        2 => {
                            now = pool.iter().filter(|_| below(10) > 0).copied().collect();
                            m.reload(now.clone());
                            if let Some(new) = &mut new {
                                new.retain(|id| now.iter().any(|e| e.id == *id));
                            }
                        }
                        _ if m.new_only() => {
                            let share = below(11);
                            let ids: Vec<i64> = (0..n).filter(|_| below(10) < share).collect();
                            source.answer(&m, &pool, &ids);
                            let known = |id: &i64| now.iter().any(|e| e.id == *id);
                            new = Some(ids.into_iter().filter(known).collect());
                        }
                        _ => {}
                    }
                    let mut want: Vec<i64> = now.iter().map(|e| e.id).collect();
                    if let Some(new) = &new {
                        want.retain(|id| new.contains(id));
                        filtered += 1;
                    }
                    if oldest {
                        want.reverse();
                    }
                    assert_eq!(shown(&m), want, "round {round}");
                    assert_eq!(*mirror.borrow(), want, "round {round}: the signals");
                    assert!(picked.borrow().iter().all(|id| want.contains(id)));
                }
            });
        }
        assert!(filtered > 200, "control: {filtered}");
    }

    /// The time on the UI thread of a new order in a library of 500,000 items:
    /// `cargo test --release -p vernicia-viewmodel --lib -- --ignored a_new_order_is_fast --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn a_new_order_is_fast() {
        in_context(|| {
            let all: Vec<Entry> = (0..500_000)
                .map(|id| Entry {
                    id,
                    capture_ts: (30_000 - id / 25) * DAY,
                })
                .collect();
            let part = |f: &dyn Fn(usize) -> bool| -> Vec<Entry> {
                let some = all.iter().enumerate().filter(|(i, _)| f(*i));
                some.map(|(_, e)| *e).collect()
            };
            let less = part(&|i| i != 250_000);
            for (name, new) in [
                ("each second one", part(&|i| i % 2 == 0)),
                ("one of 100", part(&|i| i % 100 == 0)),
                ("the first 1,000", part(&|i| i < 1_000)),
            ] {
                let m = GridModel::new(all.clone(), Rc::new(Unseen::default()));
                m.set_view(&view(500_000, 10, 20_000, 8));
                let cells: Vec<_> = (200_000..200_080).map(|p| m.item_at(p)).collect();
                let time = |what: &str, f: &dyn Fn()| {
                    let t = std::time::Instant::now();
                    f();
                    println!("{name}, {what}: {:?}", t.elapsed());
                };
                let lists = Cell::new(Some((less.clone(), all.clone())));
                let (one, two) = lists.take().unwrap();
                let (one, two) = (Cell::new(one), Cell::new(two));
                time("control, a delete", &|| m.reload(one.take()));
                time("control, its undo", &|| m.reload(two.take()));
                let lists = (Cell::new(new.clone()), Cell::new(all.clone()));
                time("control, a delete of the others", &|| {
                    m.reload(lists.0.take())
                });
                time("control, its undo", &|| m.reload(lists.1.take()));
                let new = Cell::new(new);
                time("New", &|| m.show_new_only(new.take()));
                time("Oldest", &|| m.set_oldest_first(true));
                time("All", &|| m.set_new_only(false));
                time("Newest", &|| m.set_oldest_first(false));
                drop(cells);
            }
        });
    }
}
