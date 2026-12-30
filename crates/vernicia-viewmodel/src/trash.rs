//! The page of the trash (LIB-051): its list, the texts of its cells, the confirmation and the result. The grid of the page
//! is a [`GridModel`](crate::grid::GridModel) with the ids of [`List`].
//!
//! Each name and each reason is hostile text (B10): the page shows them only through [`viewer::text`] and [`clean`].

use std::cmp::Reverse;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;

use gio::glib;
use vernicia_core::desktop_trash::Identity;
use vernicia_core::grid::{self, FileRef, Row};
use vernicia_core::import::MediaKind;
use vernicia_core::item::Details;
use vernicia_core::trash::{Page, Shown, no_code};

use crate::grid::{Caption, day_text, length_text};
use crate::{ErrorMessage, clean, viewer};

/// The id of the page in [`crate::PAGES`].
pub const PAGE: &str = "trash";
/// The action group of the page. It is on the page only: the session bus exports the actions of the window, and no other
/// program may start a delete.
pub const GROUP: &str = "trash";
pub const RESTORE: &str = "restore";
pub const IMPORT: &str = "import";
pub const DELETE: &str = "delete";
pub const EMPTY: &str = "empty";
/// The key of [`crate::grid::UNDO_TRASH`]. It is no shortcut of the application, because a text field has it too.
pub const UNDO_KEY: &str = "<Control>z";

/// The place of the entries with no date in the order of the grid: after each other one.
const NO_DATE: i64 = -(1 << 50);

/// The entries of the page. The grid needs an id for each entry, and only a photo of the library has one. So the grid ids
/// are own numbers: `-id` for item `id`, and a positive number for each other entry. An entry keeps its number while the
/// page shows, so the selection and the picture of its cell stay after a new read of the trash. Another file under the same name
/// is a new entry: the user did not select it.
#[derive(Debug, Default)]
pub struct List {
    page: Option<Arc<Page>>,
    order: Vec<grid::Entry>,
    /// The index in [`Page::entries`] of each grid id.
    at: HashMap<i64, usize>,
    /// The numbers of the entries that the library does not know.
    numbers: Arc<HashMap<Key, i64>>,
    last: i64,
}

impl List {
    /// The list of `page` after this one. Call it on a worker thread: a trash can have very many files.
    pub fn next(numbers: &Numbers, page: Page) -> Self {
        let mut last = numbers.1;
        let mut new = HashMap::new();
        let mut order = Vec::with_capacity(page.entries.len());
        let mut at = HashMap::with_capacity(page.entries.len());
        for (i, e) in page.entries.iter().enumerate() {
            let id = match (e.item, page.front(i)) {
                (Some(id), _) => -id,
                (None, Some((trash, file))) => {
                    let key = (trash.join(file.name()), file.id);
                    let id = numbers.0.get(&key).copied().unwrap_or_else(|| {
                        last += 1;
                        last
                    });
                    new.insert(key, id);
                    id
                }
                (None, None) => continue,
            };
            let capture_ts = e.deleted.unwrap_or(NO_DATE).max(NO_DATE);
            if at.insert(id, i).is_none() {
                order.push(grid::Entry { id, capture_ts });
            }
        }
        order.sort_unstable_by_key(|e| (Reverse(e.capture_ts), e.id));
        Self {
            page: Some(Arc::new(page)),
            order,
            at,
            numbers: Arc::new(new),
            last,
        }
    }

    /// What [`List::next`] needs of this list.
    pub fn numbers(&self) -> Numbers {
        (Arc::clone(&self.numbers), self.last)
    }

    /// The order for the grid: the newest delete first.
    pub fn order(&self) -> Vec<grid::Entry> {
        self.order.clone()
    }

    pub fn is_empty(&self) -> bool {
        self.order.is_empty()
    }

    /// The page of this list. Its indices are the ones of [`List::picks`].
    pub fn page(&self) -> Option<Arc<Page>> {
        self.page.clone()
    }

    pub fn index(&self, id: i64) -> Option<usize> {
        self.at.get(&id).copied()
    }

    fn get(&self, id: i64) -> Option<(usize, &Shown)> {
        let i = self.index(id)?;
        Some((i, self.page.as_ref()?.entries.get(i)?))
    }

    /// The entries `ids` for `work`: a photo of the library is for *Restore*, each other one is for *Import*.
    pub fn picks(&self, work: Work, ids: &[i64]) -> Vec<usize> {
        let fits = |e: &Shown| match work {
            Work::Restore => e.item.is_some(),
            Work::Import => e.item.is_none(),
            Work::Delete => true,
        };
        let all = ids.iter().filter_map(|id| self.get(*id));
        all.filter(|(_, e)| fits(e)).map(|(i, _)| i).collect()
    }

    /// The cell data of `ids`.
    pub fn rows(&self, ids: &[i64]) -> Vec<Row> {
        let row = |id: &i64| {
            let (_, e) = self.get(*id)?;
            Some(Row {
                id: *id,
                video: e.kind == MediaKind::Video,
                seconds: e.cell.as_ref().and_then(|c| c.seconds),
                versions: e.cell.as_ref().map_or(1, |c| c.versions),
                frames: 0,
                // The indicators of the library (VIEW-016) do not show here.
                unseen: false,
                changed: false,
                raw: false,
                file: self.file(*id),
            })
        };
        ids.iter().filter_map(row).collect()
    }

    /// The file of entry `id` for the grid and the viewer. The grid uses the hash only to see that the file is another one, and no
    /// hash of the content is known here. So it has the number of the entry and the values that change with the file.
    /// [`entry_of`] reads the number. The path is the first path, for the screen only.
    fn file(&self, id: i64) -> Option<FileRef> {
        let (i, e) = self.get(id)?;
        let (_, file) = self.page.as_ref()?.front(i)?;
        let mut key = [0; 32];
        let values = [id, file.id.ino as i64, file.id.mtime_ns, file.id.ctime_ns];
        for (part, value) in key.as_chunks_mut::<8>().0.iter_mut().zip(values) {
            *part = value.to_le_bytes();
        }
        let library = e.cell.as_ref().and_then(|c| c.file.as_ref());
        let path = library.map(|f| f.rel_path.clone());
        Some(FileRef {
            rel_path: path.or_else(|| e.first.clone()).unwrap_or_default(),
            sha256: key,
            size: file.id.size,
            mtime_ns: file.id.mtime_ns,
        })
    }

    /// The details of entry `id` for the viewer: those of the item in the database, with the file in the trash.
    pub fn details(&self, id: i64, item: Option<Details>) -> Option<Details> {
        let (_, e) = self.get(id)?;
        let file = self.file(id);
        let own = Details {
            video: e.kind == MediaKind::Video,
            name: e.name.to_string_lossy().into_owned(),
            ..Details::default()
        };
        Some(Details {
            id,
            bytes: file.as_ref().and_then(|f| i64::try_from(f.size).ok()),
            file,
            ..item.unwrap_or(own)
        })
    }

    /// The item of the library of entry `id`.
    pub fn item(&self, id: i64) -> Option<i64> {
        self.get(id)?.1.item
    }

    pub fn caption(&self, id: i64) -> Option<Caption> {
        self.get(id).map(|(_, e)| caption(e))
    }
}

/// The numbers of the entries of a [`List`], and the last one.
pub type Numbers = (Arc<HashMap<Key, i64>>, i64);
/// The path of a file in the trash, and the file that it had.
type Key = (PathBuf, Identity);

/// The grid id in the hash of a file of [`List::rows`].
pub fn entry_of(file: &FileRef) -> i64 {
    let (id, _) = file.sha256.split_at(8);
    i64::from_le_bytes(id.try_into().expect("8 bytes"))
}

fn shown_name(name: &OsStr) -> String {
    let name = viewer::text(&name.to_string_lossy()).filter(|n| !n.is_empty());
    name.unwrap_or_else(|| "Unknown name".into())
}

fn caption(e: &Shown) -> Caption {
    let name = shown_name(&e.name);
    let kind = match e.kind {
        MediaKind::Video => "Video",
        MediaKind::Photo => "Photo",
    };
    let mut label = format!("{kind}, {name}");
    if let Some(s) = e.cell.as_ref().and_then(|c| c.seconds) {
        label += &format!(", length {}", length_text(s));
    }
    if let Some(t) = e.deleted {
        label += &format!(", deleted {}", day_text(t.div_euclid(86_400)));
    }
    if e.item.is_none() {
        label += ", not in the library";
    }
    match e.missing {
        0 => {}
        1 => label += ", 1 file is missing",
        n => label += &format!(", {n} files are missing"),
    }
    Caption {
        label,
        name,
        mark: (e.missing > 0).then_some("File missing"),
    }
}

fn items(n: usize) -> String {
    match n {
        1 => "1 item".into(),
        n => format!("{n} items"),
    }
}

/// The size of the entries `picks` of `page`.
fn size(page: &Page, picks: &[usize]) -> glib::GString {
    let sizes = picks.iter().filter_map(|&i| page.entries.get(i));
    glib::format_size(sizes.fold(0, |n, e| n.saturating_add(e.size)))
}

/// The heading and the text of the confirmation of a delete of the entries `picks` for good. `all`: *Empty Trash…*.
pub fn confirm_text(all: bool, page: &Page, picks: &[usize]) -> (String, String) {
    let heading = match (all, picks.len()) {
        (true, _) => "Empty the Trash?".to_owned(),
        (false, 1) => "Delete 1 Item for Good?".to_owned(),
        (false, n) => format!("Delete {n} Items for Good?"),
    };
    let one = match picks {
        [i] => page.entries.get(*i),
        _ => None,
    };
    let what = one.map(|e| format!("“{}”", shown_name(&e.name)));
    let text = format!(
        "vernicia deletes {} ({}) from the disk. Nobody can undo this. Files of other kinds stay in the trash.",
        what.unwrap_or_else(|| items(picks.len())),
        size(page, picks)
    );
    (heading, text)
}

/// A command that changes the entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Work {
    Restore,
    Import,
    Delete,
}

impl Work {
    /// The name in the bar.
    pub fn name(self) -> &'static str {
        match self {
            Self::Restore => crate::work::RESTORE,
            Self::Import => "Importing from the trash",
            Self::Delete => "Deleting for good",
        }
    }
}

/// What a command did with its entries. The numbers are indices of [`Page::entries`].
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    pub done: Vec<usize>,
    /// Each entry that stays, with the reason.
    pub failed: Vec<(usize, String)>,
}

/// The result of a command for the user.
#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    /// How many went, and how many did not get their turn before a cancel.
    pub text: String,
    /// One line for each entry that stays, with its reason.
    pub stay: Vec<String>,
}

impl Report {
    /// The heading of the dialog. `None`: each entry went, so a toast is enough.
    pub fn heading(&self) -> Option<String> {
        match self.stay.len() {
            0 => None,
            1 => Some("1 Item Stays in the Trash".into()),
            n => Some(format!("{n} Items Stay in the Trash")),
        }
    }
}

/// The report of `work` on the entries `picks` of `page`.
pub fn report(work: Work, page: &Page, picks: &[usize], out: &Outcome) -> Report {
    let what = match work {
        Work::Restore => "restored",
        Work::Import => "imported",
        Work::Delete => "deleted for good",
    };
    let mut text = match (work, out.done.len()) {
        (_, 0) => format!("No item {what}."),
        (Work::Delete, n) => format!("{} {what} ({}).", items(n), size(page, &out.done)),
        (_, n) => format!("{} {what}.", items(n)),
    };
    let left = (picks.len()).saturating_sub(out.done.len() + out.failed.len());
    if left > 0 {
        text += &format!(" Cancelled: {} did not change.", items(left));
    }
    let line = |(i, why): &(usize, String)| {
        let name = page.entries.get(*i).map(|e| shown_name(&e.name));
        let why = clean(&no_code(why));
        format!("{}: {why}", name.unwrap_or_default())
    };
    Report {
        text,
        stay: out.failed.iter().map(line).collect(),
    }
}

/// The message when the page does not have each picture of a trash: the disk gave an error, or there are too many files.
pub fn incomplete(page: &Page) -> Option<ErrorMessage> {
    let why = page.parts.iter().find_map(|(_, p)| match &p.failed {
        Some(why) => Some(clean(&no_code(why))),
        None => (p.left_out > 0).then(|| "it has too many files".into()),
    })?;
    Some(ErrorMessage {
        what: format!("The page does not show each picture of the trash: {why}"),
        action: "Delete some files of the trash or correct the cause. Then open this page again."
            .into(),
    })
}

/// The message when a command of the page cannot start: an import has the files of the library.
pub fn import_runs() -> ErrorMessage {
    ErrorMessage {
        what: "An import runs. vernicia changes the trash only when no import runs.".into(),
        action: "Wait for the end of the import, or cancel it. Then choose the command again."
            .into(),
    }
}

/// The message when an import or another library must wait for a command of the page.
pub fn trash_works() -> ErrorMessage {
    ErrorMessage {
        what: "vernicia works in the trash now, so it did not start another operation.".into(),
        action: "Wait for the end of this work, or cancel it. Then try again.".into(),
    }
}

/// The message after an error of a call of the core. `what`: "read", "restore", "import" or "delete".
pub fn failed(what: &str, why: &str) -> ErrorMessage {
    ErrorMessage {
        what: format!(
            "vernicia could not {what} the items of the trash: {}",
            clean(&no_code(why))
        ),
        action: "Correct the cause. Then open the page of the trash again.".into(),
    }
}
