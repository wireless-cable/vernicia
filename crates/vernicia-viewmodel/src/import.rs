//! The import view model (IMP-001, IMP-002, IMP-003, IMP-013, IMP-040, LIB-017): what a drop or the folder dialog
//! imports, the choice of copy, move or adopt in place (IMP-050), the progress, the report with the
//! action *Import anyway*, and the message of the recovery at the open of a library (IMP-011). The glue runs
//! `core::import` on its own thread and copies these values into the widgets.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use vernicia_core::db::{Db, Error};
use vernicia_core::grid::FileRef;
use vernicia_core::import::{
    Group as Pictures, Import, MediaKind, Mode, NO_HEIC, Outcome, Progress, Recovery, Report,
    Request, Skip, SourceFile, folder_id, kind_by_name, open_source, shown,
};
use vernicia_core::item::LONG_PATH;

use crate::ErrorMessage;
use crate::work::{Step, number};

/// The window action that opens the folder dialog.
pub const IMPORT_FOLDER: &str = "import-folder";
/// The window action that imports a list of paths (a drop, or the files of the command line). Its parameter is an
/// array of byte strings (`aay`). It only proposes the paths: the dialog shows them with copy on.
pub const IMPORT_PATHS: &str = "import-paths";
/// The action group of the import dialog, with the actions below. The glue inserts it on the dialog only, never on the
/// window or the app: the session bus exports the actions of the window and the app (`org.gtk.Actions`), and another
/// program must not choose move, start an import or run *Import anyway*.
pub const IMPORT_GROUP: &str = "import";
/// The stateful action of the mode: `copy`, `move` (IMP-003) or `adopt` (IMP-050). Its state is a copy of
/// [`Importer::mode_name`].
pub const IMPORT_MODE: &str = "mode";
/// The action that starts the import that the dialog shows.
pub const IMPORT_START: &str = "start";
/// The action that closes the import dialog.
pub const IMPORT_CLOSE: &str = "close";
/// The action *Import anyway* (LIB-017). Its parameter is the index of the report line (`u`).
pub const IMPORT_ANYWAY: &str = "anyway";
pub const IMPORT_CANCEL: &str = "cancel";

/// Why copy and move are off for files in the library folder (IMP-050).
const IN_PLACE: &str =
    "These files are in the library folder already, so vernicia cannot copy or move them.";

/// A folder to import.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    pub dir: PathBuf,
    /// The [`folder_id`] of `dir`.
    pub id: (u64, u64),
    /// The names of the files in `dir` to import. `None`: the whole folder.
    pub only: Option<Vec<PathBuf>>,
    /// The path of `dir` with no symbolic link: it tells if the folder is in the library (IMP-050). Empty when the
    /// read of the path failed. Only the choices of the dialog use it: the import checks the open folder.
    real: PathBuf,
}

impl Folder {
    /// It reads the disk: call it on a worker thread.
    pub fn new(dir: PathBuf, id: (u64, u64), only: Option<Vec<PathBuf>>) -> Self {
        let real = dir.canonicalize().unwrap_or_default();
        Self {
            dir,
            id,
            only,
            real,
        }
    }
}

/// What a drop or the folder dialog gives to import.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Sources {
    pub folders: Vec<Folder>,
    /// Items that are not a regular file or a folder on this computer, for example a URL or a symbolic link.
    pub ignored: usize,
}

/// Sorts the items of a drop (IMP-001). `None` is an item with no local path, for example a web URL. Only a folder
/// and a regular file count. It reads the file type of each path: call it on a worker thread.
pub fn sources(items: Vec<Option<PathBuf>>) -> Sources {
    let mut s = Sources::default();
    let mut files: BTreeMap<PathBuf, ((u64, u64), Vec<PathBuf>)> = BTreeMap::new();
    for item in items {
        let meta = item
            .as_deref()
            .filter(|p| p.is_absolute())
            .and_then(|p| std::fs::symlink_metadata(p).ok());
        match (item, meta) {
            (Some(p), Some(m)) if m.is_dir() => {
                s.folders.push(Folder::new(p, (m.dev(), m.ino()), None));
            }
            (Some(p), Some(m)) if m.is_file() => match (p.parent(), p.file_name()) {
                (Some(dir), Some(name)) => files
                    .entry(dir.to_owned())
                    .or_insert_with(|| (folder_id(dir), Vec::new()))
                    .1
                    .push(PathBuf::from(name)),
                _ => s.ignored += 1,
            },
            _ => s.ignored += 1,
        }
    }
    s.folders.extend(
        files
            .into_iter()
            .map(|(dir, (id, names))| Folder::new(dir, id, Some(names))),
    );
    s
}

/// The message for the items of a drop that vernicia ignored (IMP-001), `None` when it ignored none.
pub fn ignored_message(n: usize) -> Option<ErrorMessage> {
    (n > 0).then(|| ErrorMessage {
        what: format!(
            "vernicia ignored {n} dropped {}: only files and folders on this computer can be imported.",
            if n == 1 { "item" } else { "items" }
        ),
        action: "Drop photo files or folders from a file manager.".into(),
    })
}

/// The message when an import cannot start now: an import runs, or no library is open.
pub fn not_now_message(running: bool) -> ErrorMessage {
    if running {
        ErrorMessage {
            what: "An import runs. vernicia imports one folder at a time.".into(),
            action: "Wait for the end of the import, or cancel it, then import again.".into(),
        }
    } else {
        ErrorMessage {
            what: "No library is open. vernicia shows the import when a library opens.".into(),
            action: "Choose a library folder.".into(),
        }
    }
}

/// The library for a proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Library<'a> {
    /// The canonical path of the open library folder.
    Open(&'a Path),
    /// The open of a library runs, for example at the start.
    Opening,
    None,
}

/// The most paths of each list in the message of the recovery.
const PATHS_MAX: usize = 10;

/// The message of the recovery at the open of a library (IMP-011). `None` when no import was left open.
pub fn recovery_message(r: &Recovery) -> Option<ErrorMessage> {
    let rows = r.rolled_back + r.finished + r.refused + r.waiting;
    if rows == 0 && r.unrecorded.is_empty() {
        return None;
    }
    let mut what = format!(
        "An import did not end. vernicia finished {} {} of it and undid {}. Each undone file stays at its source.",
        r.finished,
        if r.finished == 1 { "file" } else { "files" },
        r.rolled_back
    );
    let paths = |list: &mut dyn ExactSizeIterator<Item = &PathBuf>, more: usize| {
        let more = more + list.len().saturating_sub(PATHS_MAX);
        let list = list.take(PATHS_MAX);
        let list: Vec<String> = list.map(|p| shown(p.as_os_str().as_bytes())).collect();
        let more = if more > 0 {
            format!(" and {more} more")
        } else {
            String::new()
        };
        list.join(", ") + &more
    };
    let mut action =
        "No action is necessary. Import the folder again to import the undone files.".to_string();
    if r.refused > 0 {
        what += &format!(
            " {} journal {} did not pass the checks, and vernicia did not use {}.",
            r.refused,
            if r.refused == 1 { "entry" } else { "entries" },
            if r.refused == 1 { "it" } else { "them" }
        );
    }
    if !r.parts.is_empty() {
        what += &format!(
            " These photos are in the library as normal photos, because their video part is damaged: {}.",
            paths(&mut r.parts.iter().map(|p| &p.0), r.parts_more)
        );
    }
    if !r.unrecorded.is_empty() {
        what += &format!(
            " These files are in the library folder, but not in the library: {}.",
            paths(&mut r.unrecorded.iter(), r.unrecorded_more)
        );
        action = "Move these files out of the library folder, then import them again.".into();
    }
    if r.waiting > 0 {
        what += &format!(
            " vernicia could not check {} {} of it and changed nothing there: {}. The grid may not show {} yet. vernicia \
             tries again at the next open of the library.",
            r.waiting,
            if r.waiting == 1 { "file" } else { "files" },
            r.waiting_why,
            if r.waiting == 1 { "it" } else { "them" }
        );
        // Only a file system error has a cause that the access rights can remove.
        let rights = match r.waiting_io {
            true => {
                "make sure that vernicia can read and write the library folder and its files. If that does not help, "
            }
            false => "",
        };
        let more = format!(
            "Open the library again. vernicia checks these files then. If the message comes again for the same file, \
             {rights}move this file out of the library folder."
        );
        action = match rows == r.waiting && r.unrecorded.is_empty() {
            true => more,
            false => format!("{more} For the other files: {action}"),
        };
    }
    Some(ErrorMessage { what, action })
}

/// The message when the recovery at the open failed.
pub fn recovery_error(e: &str) -> ErrorMessage {
    if e.contains(LONG_PATH) {
        return ErrorMessage {
            what: "Another program wrote a file path longer than 4,096 bytes into the library database. Thus vernicia \
                   cannot finish an old import. Your files are safe."
                .into(),
            action: "Close vernicia and remove the long path from the database. The text \"Removal of a long path\" in \
                     ARCHITECTURE.md of vernicia has the commands."
                .into(),
        };
    }
    ErrorMessage {
        what: format!("vernicia could not finish an old import of this library: {e}."),
        action: "Open the library again. When the error comes again, make sure that the library folder can be \
                 written."
            .into(),
    }
}

/// What the import dialog shows.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Dialog {
    #[default]
    Hidden,
    /// The sources and the choice of the mode (IMP-003, IMP-050).
    Mode,
    /// The report of the last import (IMP-040).
    Report,
}

impl Dialog {
    /// The name of the child of the dialog stack in `import.blp`.
    pub fn child(self) -> &'static str {
        match self {
            Dialog::Hidden | Dialog::Mode => "mode",
            Dialog::Report => "report",
        }
    }
}

/// The groups of the report (IMP-041), in their order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Duplicates,
    Possible,
    DeletedBefore,
    NotImported,
    /// What is not about a file that stayed out.
    Notes,
}

impl Group {
    const ALL: [Self; 5] = [
        Self::Duplicates,
        Self::Possible,
        Self::DeletedBefore,
        Self::NotImported,
        Self::Notes,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Duplicates => "Duplicates",
            Self::Possible => "Possible Duplicates",
            Self::DeletedBefore => "Deleted Before",
            Self::NotImported => "Not Imported",
            Self::Notes => "Notes",
        }
    }
}

/// A picture that the report can show and open.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Picture {
    /// A file at the source, below the folder `dir` with the id `dir_id` ([`open_source`]).
    Source {
        dir: PathBuf,
        dir_id: (u64, u64),
        rel: PathBuf,
        file: Option<SourceFile>,
    },
    /// An item of the library.
    Item(i64),
}

impl Picture {
    /// The path of a source file, for the screen.
    pub fn path(&self) -> Option<PathBuf> {
        match self {
            Self::Source { dir, rel, .. } => Some(dir.join(rel)),
            Self::Item(_) => None,
        }
    }

    /// The open of a source file, on a worker thread. `None` for an item of the library.
    pub fn opener(
        &self,
    ) -> Option<impl FnOnce() -> Result<(File, SourceFile), Error> + Send + 'static> {
        let Self::Source {
            dir,
            dir_id,
            rel,
            file,
        } = self.clone()
        else {
            return None;
        };
        Some(move || open_source(&dir, dir_id, &rel, file.as_ref()))
    }
}

/// A place for a picture in a line of the report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Preview {
    /// What a click opens. `None`: vernicia cannot show the file.
    pub picture: Option<Picture>,
    /// The icon in the place of the picture. `None`: the picture shows.
    pub icon: Option<&'static str>,
    /// The text below, when two pictures are side by side.
    pub label: Option<&'static str>,
    /// The name of the file.
    pub name: String,
}

/// The icon of a file whose picture cannot show.
pub const NO_PICTURE: &str = "image-missing-symbolic";
/// The reason for a file that *Import anyway* did not find.
const GONE: &str = "the file is not at its source";
const VIDEO: &str = "video-x-generic-symbolic";

/// One line of the report.
#[derive(Debug, Default, Clone)]
pub struct Line {
    /// The name of the file. Empty for a note.
    pub title: String,
    pub text: String,
    /// The folder of the file.
    pub folder: String,
    pub previews: Vec<Preview>,
    /// The request of *Import anyway*.
    request: Option<Request>,
}

impl Line {
    /// True when the line has the action *Import anyway*.
    pub fn has_anyway(&self) -> bool {
        self.request.is_some()
    }
}

/// A row of the list of the report.
#[derive(Debug, Clone)]
pub enum Row {
    /// The heading of a group, with the count of its lines.
    Head(Group, usize),
    /// A line. The flags tell the first one and the last one of a group.
    Line(Box<Line>, [bool; 2]),
}

/// What a row shows: the number of the import, and the index in one of its lists. The texts come when the row shows, because a
/// report can have very many rows.
#[derive(Debug, Clone, Copy)]
enum Key {
    Head(Group, usize),
    Stopped(usize),
    Entry(usize, usize),
    Possible(usize, usize),
    NotDone(usize, usize),
    Part(usize, usize),
    Note(usize, usize),
    New(usize, usize),
}

/// An item of the library that the report names.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Known {
    pub name: String,
    pub video: bool,
    pub file: Option<FileRef>,
}

/// One finished import: its source folder, its mode and its report.
#[derive(Debug)]
struct Done {
    source: PathBuf,
    source_id: (u64, u64),
    mode: Mode,
    report: Report,
    /// The entries with a result of *Import anyway*, each with the item that its file looks like.
    again: HashMap<usize, Option<i64>>,
}

/// A request that runs or waits.
#[derive(Debug)]
struct Job {
    request: Request,
    /// The import and the entry of the line whose *Import anyway* this is.
    line: Option<(usize, usize)>,
}

impl From<Request> for Job {
    fn from(request: Request) -> Self {
        Self {
            request,
            line: None,
        }
    }
}

/// The state of the import.
#[derive(Debug, Default)]
pub struct Importer {
    mode: Mode,
    /// Each proposed folder is the library folder or is in it: the only mode is adopt in place (IMP-050).
    in_place: bool,
    /// LIB-048, IMP-050: the import that runs or waits fills a new database.
    rebuild: bool,
    dialog: Dialog,
    proposed: Vec<Folder>,
    /// The sources that came before a library opened (IMP-001), for example the files of the command line.
    waiting: Option<Sources>,
    queue: VecDeque<Job>,
    running: Option<Job>,
    done: Vec<Done>,
    items: HashMap<i64, Known>,
    rows: Vec<Key>,
    missed: Option<ErrorMessage>,
    /// EVT-030: the group of the pictures of the import that runs or that the report shows. `None`: they go into no group.
    group: Option<Pictures>,
}

impl Importer {
    pub fn dialog(&self) -> Dialog {
        self.dialog
    }

    /// True while an import runs or waits.
    pub fn busy(&self) -> bool {
        self.running.is_some() || !self.queue.is_empty()
    }

    /// A drop, the command line or the folder dialog gave `s`. With an open library, the dialog shows the sources and
    /// the mode. The default is copy (IMP-003), and adopt in place for files in the library folder (IMP-050).
    /// With no open library, the sources wait for [`Importer::take_waiting`]. Returns the message for the window: an
    /// import runs (and nothing changes), or no library is open and no open runs. Empty sources change nothing.
    pub fn propose(&mut self, s: Sources, library: Library<'_>) -> Option<ErrorMessage> {
        if self.busy() {
            return Some(not_now_message(true));
        }
        if s.folders.is_empty() {
            return None;
        }
        let Library::Open(lib) = library else {
            self.waiting = Some(s);
            return (library == Library::None).then(|| not_now_message(false));
        };
        self.proposed = s.folders;
        self.in_place = self.proposed.iter().all(|f| f.real.starts_with(lib));
        self.mode = match self.in_place {
            true => Mode::Adopt,
            false => Mode::Copy,
        };
        self.dialog = Dialog::Mode;
        None
    }

    /// The sources that wait for an open library. The glue proposes them when a library opened.
    pub fn take_waiting(&mut self) -> Option<Sources> {
        self.waiting.take()
    }

    /// The text of the dialog above the choice of the mode.
    pub fn mode_text(&self) -> String {
        let mut lines = vec!["vernicia imports the photos and videos of:".to_string()];
        for Folder { dir, only, .. } in &self.proposed {
            let shown_dir = shown(dir.as_os_str().as_bytes());
            lines.push(match only {
                None => format!("{shown_dir} and each folder in it"),
                Some(names) if names.len() == 1 => {
                    shown(dir.join(&names[0]).as_os_str().as_bytes())
                }
                Some(names) => format!("{} files in {shown_dir}", names.len()),
            });
        }
        lines.join("\n")
    }

    /// The state of the mode action: `copy`, `move` or `adopt`.
    pub fn mode_name(&self) -> &'static str {
        match self.mode {
            Mode::Copy => "copy",
            Mode::Move => "move",
            Mode::Adopt => "adopt",
        }
    }

    /// IMP-050: the reason why copy and move are off. Then the dialog offers adopt in place. `None`: it offers copy and
    /// move only.
    pub fn in_place(&self) -> Option<&'static str> {
        self.in_place.then_some(IN_PLACE)
    }

    /// Sets the mode from the action. Returns `false` for an unknown name and for a mode that the proposal does not
    /// have: the mode stays.
    pub fn set_mode(&mut self, name: &str) -> bool {
        self.mode = match (name, self.in_place) {
            ("copy", false) => Mode::Copy,
            ("move", false) => Mode::Move,
            ("adopt", true) => Mode::Adopt,
            _ => return false,
        };
        true
    }

    /// The owner started the import of the dialog. The requests wait for [`Importer::next_request`].
    pub fn start(&mut self) {
        if self.dialog != Dialog::Mode || self.busy() {
            return;
        }
        let mode = self.mode;
        self.rebuild = false;
        self.group = Some(Pictures::new());
        self.queue = self
            .proposed
            .drain(..)
            .map(|f| Request {
                only: f.only,
                ..Request::new(f.dir, f.id, mode)
            })
            .map(Job::from)
            .collect();
        self.done.clear();
        self.items.clear();
        self.rows.clear();
        self.dialog = Dialog::Hidden;
    }

    /// Queues the adopt in place of the whole library folder `dir`: after its lost database was made again (LIB-048), and
    /// for a new library whose folder has photos in the layout (IMP-050). It shows no dialog before its report. An
    /// import into the library before this one can still run: the adopt waits for it.
    pub fn adopt(&mut self, dir: PathBuf, id: (u64, u64)) {
        if !self.busy() {
            self.done.clear();
            self.items.clear();
            self.rows.clear();
            self.group = None;
        }
        self.rebuild = true;
        let request = Request {
            group: None,
            ..Request::new(dir, id, Mode::Adopt)
        };
        self.queue.push_back(request.into());
    }

    /// Closes the dialog. A proposal that did not start goes.
    pub fn close(&mut self) {
        if self.dialog == Dialog::Mode {
            self.proposed.clear();
        }
        self.dialog = Dialog::Hidden;
    }

    /// The next request to run, `None` when no request waits. Only one request runs at a time.
    pub fn next_request(&mut self) -> Option<Request> {
        if self.running.is_some() {
            return None;
        }
        self.running = self.queue.pop_front();
        let job = self.running.as_mut()?;
        // The import before this one can have made the group.
        job.request.group = job.request.group.and(self.group);
        Some(job.request.clone())
    }

    /// The name of the import, its source with the count left (IMP-040), and the steps. The total is `None` until the walk of the
    /// source ends.
    pub fn progress(&self, p: &Progress) -> Step {
        let source = self
            .running
            .as_ref()
            .map(|j| shown(j.request.source.as_os_str().as_bytes()))
            .unwrap_or_default();
        let name = match self.running.as_ref().map(|j| j.request.mode) {
            Some(Mode::Adopt) if self.rebuild => "Making a new database",
            Some(Mode::Adopt) => "Adding to the library",
            _ => "Importing",
        };
        let walks = p.total == 0 && !p.finished;
        Step {
            name: name.into(),
            detail: match walks {
                true => format!("{source}: looking for files"),
                false => format!("{source}: {} left", number(p.left() as u64)),
            },
            steps: (p.done() as u64, (!walks).then_some(p.total as u64)),
        }
    }

    /// One tick of the timer of the running import `h`. `cancel`: the owner pressed Cancel in the list of the current work
    /// (IMP-013). Then the import stops, and the requests that wait go. Returns the progress
    /// ([`Importer::progress`]), or `None` when the import ended: its report comes from `Import::wait`.
    pub fn tick(&mut self, cancel: bool, h: &Import) -> Option<Step> {
        if cancel {
            h.cancel();
            self.cancel();
        }
        (!h.is_finished()).then(|| self.progress(&h.progress()))
    }

    /// The running import ended with `report`. `items` has the items of the report ([`items`]). After the last request, the
    /// dialog shows the report. Returns `true` when the rows of the report stay, because this was an *Import anyway*: then the
    /// content of a row can be new, and new notes are at the end.
    pub fn finished(&mut self, report: Report, items: HashMap<i64, Known>) -> bool {
        let Some(Job { request: req, line }) = self.running.take() else {
            return false;
        };
        self.items.extend(items);
        if req.group.is_some() {
            // An import that did not start gives no group.
            self.group = report.group.or(self.group);
        }
        if let Some((d, i)) = line {
            self.finished_again(d, i, report);
            return true;
        }
        self.done.push(Done {
            source: req.source,
            source_id: req.source_id,
            mode: req.mode,
            report,
            again: HashMap::new(),
        });
        if self.queue.is_empty() {
            self.rows = self.list();
            self.dialog = Dialog::Report;
        }
        false
    }

    /// The *Import anyway* of the entry `i` of the import `d` ended with `r`. The line stays at its place with the new outcome.
    fn finished_again(&mut self, d: usize, i: usize, mut r: Report) {
        if let Some(last) = self.done.last_mut() {
            last.report.rebuild_open = r.rebuild_open;
        }
        let Some(done) = self.done.get_mut(d) else {
            return;
        };
        let Some(entry) = done.report.entries.get_mut(i) else {
            return;
        };
        // A note about the whole library is in the report one time.
        r.notes.retain(|n| !done.report.notes.contains(n));
        let new = r.entries.iter().position(|e| e.path == entry.path);
        let new = match (new.map(|n| r.entries.swap_remove(n)), r.stopped.take()) {
            (Some(e), stopped) => {
                r.notes
                    .extend(stopped.map(|why| format!("The import stopped: {why}.")));
                e
            }
            (None, Some(why)) => vernicia_core::import::Entry {
                outcome: Outcome::Failed(why),
                ..entry.clone()
            },
            // The line has its action again.
            (None, None) if r.cancelled => return,
            // Core found no file at the path.
            (None, None) => vernicia_core::import::Entry {
                outcome: Outcome::Failed(GONE.into()),
                ..entry.clone()
            },
        };
        let old = std::mem::replace(entry, new);
        let imported = matches!(entry.outcome, Outcome::Imported { .. });
        let moved = group(&entry.outcome) != group(&old.outcome);
        let like = match old.outcome {
            _ if !r.possible.is_empty() => Some(r.possible[0].1),
            Outcome::NearDuplicate { item } => Some(item),
            _ => None,
        };
        done.report.possible.append(&mut r.possible);
        done.again.insert(i, like);
        let row = |k: &Key| matches!(*k, Key::Entry(a, b) if (a, b) == (d, i));
        if let (true, Some(row)) = (moved, self.rows.iter().position(row)) {
            let head = self.rows[..row].iter_mut().rev().find_map(|k| match k {
                Key::Head(_, n) => Some(n),
                _ => None,
            });
            if let Some(n) = head {
                *n -= 1;
            }
        }
        // *Notes* is the last group, so its new lines move no other row.
        let old = [done.report.parts.len(), done.report.notes.len()];
        done.report.parts.append(&mut r.parts);
        done.report.notes.append(&mut r.notes);
        let parts = (old[0]..done.report.parts.len()).map(|i| Key::Part(d, i));
        let notes = (old[1]..done.report.notes.len()).map(|i| Key::Note(d, i));
        let new: Vec<Key> = parts.chain(notes).collect();
        let head = self.rows.iter_mut().find_map(|k| match k {
            Key::Head(Group::Notes, n) => Some(n),
            _ => None,
        });
        match head {
            Some(n) => *n += new.len(),
            None if new.is_empty() => {}
            None => self.rows.push(Key::Head(Group::Notes, new.len())),
        }
        self.rows.extend(new);
        if self.dialog == Dialog::Hidden && !imported {
            let line = self.line(Key::Entry(d, i));
            self.missed = line.map(|l| ErrorMessage {
                what: format!("{}: {}", l.title, l.text),
                action: String::new(),
            });
        }
    }

    /// The message about a file that *Import anyway* did not import, when the user closed the report before the end.
    pub fn take_missed(&mut self) -> Option<ErrorMessage> {
        self.missed.take()
    }

    /// The rows of the report: the groups with their lines. A group with no line has no heading.
    fn list(&self) -> Vec<Key> {
        let mut groups: [Vec<Key>; 5] = Default::default();
        let mut add = |g: Group, key| groups[g as usize].push(key);
        for (d, done) in self.done.iter().enumerate() {
            let r = &done.report;
            if r.stopped.is_some() {
                add(Group::Notes, Key::Stopped(d));
            }
            for (i, e) in r.entries.iter().enumerate() {
                if let Some(group) = group(&e.outcome) {
                    add(group, Key::Entry(d, i));
                }
            }
            (0..r.possible.len()).for_each(|i| add(Group::Possible, Key::Possible(d, i)));
            (0..r.not_done.len()).for_each(|i| add(Group::NotImported, Key::NotDone(d, i)));
            (0..r.parts.len()).for_each(|i| add(Group::Notes, Key::Part(d, i)));
            (0..r.notes.len()).for_each(|i| add(Group::Notes, Key::Note(d, i)));
            // A first adopt adds each file: a list of the new files is of use only next to files that had their record.
            if r.entries.iter().any(|e| e.outcome == Outcome::Recorded) {
                for (i, e) in r.entries.iter().enumerate() {
                    if matches!(e.outcome, Outcome::Imported { .. }) {
                        add(Group::Notes, Key::New(d, i));
                    }
                }
            }
        }
        let mut rows = Vec::new();
        for (group, keys) in Group::ALL.into_iter().zip(groups) {
            if !keys.is_empty() {
                rows.push(Key::Head(group, keys.len()));
                rows.extend(keys);
            }
        }
        rows
    }

    /// The owner cancelled (IMP-013): the requests that wait go. The running import stops, and its report comes
    /// with [`Importer::finished`]. The adopt of a new database stays: it is not a part of the import that the owner sees
    /// now, and the library is not complete without it.
    pub fn cancel(&mut self) {
        self.queue
            .retain(|j| self.rebuild && j.request.mode == Mode::Adopt);
    }

    /// The action *Import anyway* of the report row `index` (LIB-017): it imports that one file. The report stays (IMP-041). The
    /// file waits when another one runs. Returns `false` when the line has no such action.
    pub fn anyway(&mut self, index: usize) -> bool {
        let Some(&key @ Key::Entry(d, i)) = self.rows.get(index) else {
            return false;
        };
        let Some(request) = self.line(key).and_then(|l| l.request) else {
            return false;
        };
        if !self.busy() {
            self.rebuild = false;
        }
        let line = Some((d, i));
        self.queue.push_back(Job { request, line });
        true
    }

    /// True while the *Import anyway* of the entry `i` of the import `d` runs or waits.
    fn waits(&self, d: usize, i: usize) -> bool {
        let mut jobs = self.running.iter().chain(&self.queue);
        jobs.any(|j| j.line == Some((d, i)))
    }

    /// The counts of IMP-040 of each import since the start, in one line.
    pub fn summary(&self) -> String {
        let mut c = vernicia_core::import::Counts::default();
        let (mut cancelled, mut adopt_cancelled) = (false, false);
        for d in &self.done {
            let k = d.report.counts();
            c.imported += k.imported;
            c.duplicate += k.duplicate;
            c.recorded += k.recorded;
            c.deleted_before += k.deleted_before;
            c.skipped += k.skipped;
            c.failed += k.failed;
            c.not_done += k.not_done;
            c.possible += k.possible;
            match d.mode {
                // LIB-048: the text about the new database is below.
                Mode::Adopt => adopt_cancelled |= d.report.cancelled && !d.report.rebuild_open,
                Mode::Copy | Mode::Move => cancelled |= d.report.cancelled,
            }
        }
        let mut s = format!(
            "Imported: {}. Duplicates: {}. Deleted before: {}. Skipped: {}. Failed: {}.",
            c.imported, c.duplicate, c.deleted_before, c.skipped, c.failed
        );
        if c.recorded > 0 {
            s += &format!(" In the library before: {}.", c.recorded);
        }
        if c.not_done > 0 {
            s += &format!(" Not done: {}.", c.not_done);
        }
        if c.possible > 0 {
            s += &format!(
                " Possible duplicates: {} (also in the imported count).",
                c.possible
            );
        }
        if cancelled {
            s += " You cancelled the import.";
        }
        if adopt_cancelled {
            s += " You cancelled the import. No file changed. To add the files that are not done, import the folder \
                  again.";
        }
        // LIB-048: the last import knows the state of the database.
        if self.done.last().is_some_and(|d| d.report.rebuild_open) {
            s += " The new database is not complete. At the next start, vernicia offers to continue.";
        }
        s
    }

    /// The count of the rows of the report.
    pub fn rows(&self) -> usize {
        self.rows.len()
    }

    /// The row `index` of the report.
    pub fn row(&self, index: usize) -> Option<Row> {
        let key = *self.rows.get(index)?;
        if let Key::Head(group, n) = key {
            return Some(Row::Head(group, n));
        }
        let head = |i: Option<usize>| {
            let key = i.and_then(|i| self.rows.get(i));
            matches!(key, None | Some(Key::Head(..)))
        };
        let ends = [head(index.checked_sub(1)), head(Some(index + 1))];
        Some(Row::Line(Box::new(self.line(key)?), ends))
    }

    /// The item `id` of the library, when the report names it.
    pub fn item(&self, id: i64) -> Option<&Known> {
        self.items.get(&id)
    }

    fn name(&self, item: Option<i64>) -> String {
        let name = item.and_then(|i| self.items.get(&i)).map(|k| &k.name);
        let name = name.filter(|n| !n.is_empty()).cloned();
        name.unwrap_or_else(|| "a library photo".into())
    }

    fn line(&self, key: Key) -> Option<Line> {
        let (Key::Stopped(d)
        | Key::Entry(d, _)
        | Key::Possible(d, _)
        | Key::NotDone(d, _)
        | Key::Part(d, _)
        | Key::Note(d, _)
        | Key::New(d, _)) = key
        else {
            return None;
        };
        let waits = matches!(key, Key::Entry(d, i) if self.waits(d, i));
        let d = self.done.get(d)?;
        let r = &d.report;
        // Only a move takes files away, so only there the place of a skipped file is news.
        let stays = match d.mode {
            Mode::Copy | Mode::Adopt => "",
            Mode::Move => " It stays at its source.",
        };
        let text = |text: String| Line {
            text,
            ..Line::default()
        };
        // A line about the file `rel`, with no picture.
        let about = |rel: &Path, text: String| {
            let path = d.source.join(rel);
            let folder = path.parent().unwrap_or(Path::new(""));
            Line {
                title: file_name(rel),
                text,
                folder: shown(folder.as_os_str().as_bytes()),
                ..Line::default()
            }
        };
        let source = |rel: &Path, file: Option<SourceFile>| Preview {
            picture: Some(Picture::Source {
                dir: d.source.clone(),
                dir_id: d.source_id,
                rel: rel.to_owned(),
                file,
            }),
            icon: is_video(rel).then_some(VIDEO),
            label: None,
            name: file_name(rel),
        };
        let item = |id: i64| Preview {
            picture: Some(Picture::Item(id)),
            icon: self.items.get(&id).filter(|k| k.video).map(|_| VIDEO),
            label: None,
            name: self.name(Some(id)),
        };
        let pair = |this: Preview, item: Preview| {
            let this = Preview {
                label: Some("This file"),
                ..this
            };
            let item = Preview {
                label: Some("In the library"),
                ..item
            };
            vec![this, item]
        };
        Some(match key {
            Key::Head(..) => return None,
            Key::Stopped(_) => text(format!(
                "The import stopped: {}. Correct the cause, then import again.",
                r.stopped.as_ref()?
            )),
            Key::Entry(_, i) => {
                let e = r.entries.get(i)?;
                let this = source(&e.path, e.file);
                let request = || {
                    Some(Request {
                        file: e.file,
                        group: r.group,
                        ..Request::import_anyway(&d.source, d.source_id, d.mode, &e.path)
                    })
                };
                let mut line = match &e.outcome {
                    Outcome::Imported { item: new } => {
                        let mut text = "Imported. It is in the library now.".to_string();
                        let previews = match *d.again.get(&i)? {
                            Some(id) => {
                                text += &format!(" It looks like {}.", self.name(Some(id)));
                                pair(item(*new), item(id))
                            }
                            None => vec![item(*new)],
                        };
                        Line {
                            previews,
                            ..about(&e.path, text)
                        }
                    }
                    Outcome::Recorded => return None,
                    Outcome::Duplicate { item } => {
                        let name = self.name(*item);
                        let text = match d.mode {
                            // The file is in the library folder itself.
                            Mode::Adopt => format!("Skipped, the same file as {name}."),
                            _ if name == file_name(&e.path) => {
                                format!("Skipped, already in the library.{stays}")
                            }
                            _ => format!("Skipped, already in the library as {name}.{stays}"),
                        };
                        Line {
                            previews: vec![this],
                            ..about(&e.path, text)
                        }
                    }
                    Outcome::Waits => Line {
                        previews: vec![this],
                        ..about(
                            &e.path,
                            "The same file waits in the library folder. vernicia checks it the next time that the \
                             library opens. Keep your file until then."
                                .into(),
                        )
                    },
                    Outcome::NearDuplicate { item: id } => Line {
                        previews: pair(this, item(*id)),
                        request: request(),
                        ..about(
                            &e.path,
                            format!(
                                "Skipped, the same picture as {}, with other bytes.{stays}",
                                self.name(Some(*id))
                            ),
                        )
                    },
                    Outcome::DeletedBefore => Line {
                        previews: vec![this],
                        request: request(),
                        ..about(
                            &e.path,
                            format!("Skipped, imported before and then deleted from the library.{stays}"),
                        )
                    },
                    Outcome::Skipped(why) => {
                        let icon = skip_icon(why);
                        Line {
                            previews: vec![Preview {
                                picture: this.picture.filter(|_| icon.is_none()),
                                icon: icon.or(this.icon),
                                ..this
                            }],
                            ..about(&e.path, format!("Skipped, {}", skip_text(why, stays)))
                        }
                    }
                    Outcome::Failed(why) if why == GONE => Line {
                        previews: vec![this],
                        ..about(
                            &e.path,
                            format!(
                                "Not imported: {GONE} now. Connect the drive that holds it, then import it again."
                            ),
                        )
                    },
                    Outcome::Failed(why) => Line {
                        previews: vec![this],
                        ..about(
                            &e.path,
                            format!(
                                "Not imported: {why}.{stays} Check that the file can be read and that the \
                                 library folder has free space, then import it again."
                            ),
                        )
                    },
                };
                if waits {
                    line.text = "vernicia imports this file now.".into();
                    line.request = None;
                }
                line
            }
            Key::Possible(_, i) => {
                let (rel, id) = r.possible.get(i)?;
                // The file is in the library now, and a move deleted its source.
                let new = r.entries.iter().find_map(|e| match e.outcome {
                    Outcome::Imported { item } if e.path == *rel => Some(item),
                    _ => None,
                });
                let this = new.map_or_else(|| source(rel, None), item);
                Line {
                    previews: pair(this, item(*id)),
                    ..about(
                        rel,
                        format!(
                            "Imported. It looks like {}. Compare the two photos.",
                            self.name(Some(*id))
                        ),
                    )
                }
            }
            Key::NotDone(_, i) => {
                let rel = r.not_done.get(i)?;
                Line {
                    previews: vec![source(rel, None)],
                    ..about(rel, format!("Not done.{stays}"))
                }
            }
            Key::Part(_, i) => {
                let (rel, why) = r.parts.get(i)?;
                about(
                    rel,
                    format!("Imported as a normal photo. Its video part is damaged: {why}."),
                )
            }
            Key::Note(_, i) => text(r.notes.get(i)?.clone()),
            Key::New(_, i) => about(&r.entries.get(i)?.path, "New in the library.".into()),
        })
    }
}

/// The group of a file with this outcome.
fn group(o: &Outcome) -> Option<Group> {
    match o {
        Outcome::Imported { .. } | Outcome::Recorded => None,
        Outcome::Duplicate { .. } | Outcome::Waits | Outcome::NearDuplicate { .. } => {
            Some(Group::Duplicates)
        }
        Outcome::DeletedBefore => Some(Group::DeletedBefore),
        Outcome::Skipped(_) | Outcome::Failed(_) => Some(Group::NotImported),
    }
}

fn file_name(rel: &Path) -> String {
    shown(rel.file_name().unwrap_or_default().as_bytes())
}

pub fn is_video(rel: &Path) -> bool {
    let kind = rel.file_name().and_then(kind_by_name);
    kind == Some(MediaKind::Video)
}

/// The icon of a file that the import did not read as a picture. `None`: the picture of the file can show.
fn skip_icon(s: &Skip) -> Option<&'static str> {
    match s {
        Skip::NoAnswer | Skip::Open | Skip::OutsideLayout | Skip::Changed | Skip::InLibrary => None,
        Skip::Hidden => Some("view-conceal-symbolic"),
        Skip::LaterVideo => Some(VIDEO),
        Skip::TooDeep | Skip::LibraryFolder => Some("folder-symbolic"),
        Skip::Unsupported | Skip::Sidecar | Skip::LargeSidecar => Some("text-x-generic-symbolic"),
        Skip::Empty | Skip::Symlink | Skip::NotRegular | Skip::Unreadable(_) | Skip::NoHeic => {
            Some(NO_PICTURE)
        }
    }
}

/// Why the import skipped a file, for the report. `stays`: the sentence about the place of the file, or empty.
fn skip_text(s: &Skip, stays: &str) -> String {
    match s {
        Skip::Hidden => "a hidden file or folder.".into(),
        Skip::Empty => "the file is empty.".into(),
        Skip::Symlink => "a symbolic link.".into(),
        Skip::NotRegular => "not a regular file.".into(),
        Skip::TooDeep => "the folder is too deep below the chosen folder.".into(),
        Skip::Unreadable(why) => {
            format!(
                "vernicia cannot read it ({why}). Give your user read permission, then import it again."
            )
        }
        Skip::Unsupported => "vernicia cannot read this file type.".into(),
        Skip::NoHeic => format!("{NO_HEIC}.{stays}"),
        Skip::LaterVideo => {
            "vernicia cannot read this video format yet. It reads MP4, MOV and 3GP videos.".into()
        }
        Skip::NoAnswer => {
            format!("vernicia could not check this file now.{stays} Import it again.")
        }
        Skip::Open => format!(
            "another program writes this file or a file that belongs to it now, or it wrote it some seconds ago.{stays} Import it \
             again when it is ready."
        ),
        Skip::Sidecar => "an XMP sidecar with no photo.".into(),
        Skip::LargeSidecar => {
            "the XMP sidecar is larger than 16 MiB. Its photo imports without it.".into()
        }
        Skip::OutsideLayout => {
            "the file is not in a YYYY/MM/DD folder or in the folder undated.".into()
        }
        Skip::Changed => "its content is not the content that vernicia recorded. vernicia did not change the record or \
                          the file."
            .into(),
        Skip::InLibrary => {
            "the library has a record of another file at this path, for example of a photo in the trash.".into()
        }
        Skip::LibraryFolder => "this folder is the library folder.".into(),
    }
}

/// The items that the report names: the match of each duplicate, and the two items of each possible duplicate. Also the new item of
/// a report with one file: after *Import anyway*, its line shows it.
pub fn item_ids(r: &Report) -> Vec<i64> {
    let possible: HashSet<&Path> = r.possible.iter().map(|p| p.0.as_path()).collect();
    let mut ids: Vec<i64> = r
        .entries
        .iter()
        .filter_map(|e| match e.outcome {
            Outcome::Duplicate { item } => item,
            Outcome::NearDuplicate { item } => Some(item),
            Outcome::Imported { item }
                if r.entries.len() == 1 || possible.contains(e.path.as_path()) =>
            {
                Some(item)
            }
            _ => None,
        })
        .chain(r.possible.iter().map(|p| p.1))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// The items `ids` with their names as the screen shows them (`item::screen_text`). Call it on a worker thread.
pub fn items(db: &Db, ids: &[i64]) -> HashMap<i64, Known> {
    let rows = db.reader().and_then(|r| vernicia_core::grid::rows(&r, ids));
    let known = |row: vernicia_core::grid::Row| {
        let name = row.file.as_ref().and_then(|f| f.rel_path.file_name());
        let name = name.and_then(|n| vernicia_core::item::screen_text(&n.to_string_lossy(), 256));
        let known = Known {
            name: name.unwrap_or_default(),
            video: row.video,
            file: row.file,
        };
        (row.id, known)
    };
    rows.unwrap_or_default().into_iter().map(known).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vernicia_core::import::{Counts, Entry};

    fn entry(path: &str, outcome: Outcome) -> Entry {
        Entry {
            path: path.into(),
            outcome,
            sidecars: Vec::new(),
            file: None,
        }
    }

    fn known(name: &str) -> Known {
        Known {
            name: name.into(),
            ..Known::default()
        }
    }

    /// The rows of the report as texts: `# title count` for a heading.
    fn rows(i: &Importer) -> Vec<String> {
        (0..i.rows())
            .map(|n| match i.row(n).unwrap() {
                Row::Head(g, n) => format!("# {} {n}", g.title()),
                Row::Line(l, _) if l.title.is_empty() => l.text,
                Row::Line(l, _) => format!("{}/{}: {}", l.folder, l.title, l.text),
            })
            .collect()
    }

    fn line(i: &Importer, title: &str) -> Line {
        let line = |n| match i.row(n) {
            Some(Row::Line(l, _)) if l.title == title => Some(*l),
            _ => None,
        };
        (0..i.rows()).find_map(line).unwrap()
    }

    fn folders(folders: &[&str]) -> Sources {
        Sources {
            folders: folders
                .iter()
                .map(|f| Folder::new(PathBuf::from(f), folder_id(Path::new(f)), None))
                .collect(),
            ignored: 0,
        }
    }

    fn running(i: &mut Importer, list: &[&str]) {
        assert_eq!(
            i.propose(folders(list), Library::Open(Path::new("/lib"))),
            None
        );
        i.start();
    }

    /// IMP-001, B6: a folder and a file import, a URL, a symbolic link and a FIFO are ignored. Two files of one
    /// folder go into one request with their names.
    #[test]
    fn a_drop_keeps_files_and_folders_only() {
        let d = std::env::temp_dir().join(format!("vm-import-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("dir")).unwrap();
        std::fs::write(d.join("a.jpg"), b"x").unwrap();
        std::fs::write(d.join("b.jpg"), b"x").unwrap();
        std::os::unix::fs::symlink(d.join("a.jpg"), d.join("link.jpg")).unwrap();
        let fifo = std::process::Command::new("mkfifo")
            .arg(d.join("pipe.jpg"))
            .status();
        assert!(fifo.unwrap().success());
        let s = sources(vec![
            Some(d.join("a.jpg")),
            None,
            Some(d.join("dir")),
            Some(d.join("link.jpg")),
            Some(d.join("b.jpg")),
            Some(d.join("missing.jpg")),
            Some("relative.jpg".into()),
            Some(d.join("pipe.jpg")),
        ]);
        assert_eq!(
            s,
            Sources {
                folders: vec![
                    Folder::new(d.join("dir"), folder_id(&d.join("dir")), None),
                    Folder::new(
                        d.clone(),
                        folder_id(&d),
                        Some(vec!["a.jpg".into(), "b.jpg".into()])
                    )
                ],
                ignored: 5,
            }
        );
        let m = ignored_message(s.ignored).unwrap();
        assert!(m.what.contains("ignored 5 dropped items"), "{m:?}");
        assert!(ignored_message(0).is_none());
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// LIB-048: the adopt after a lost database shows no dialog before its report. The current work names the new
    /// database. A file that has its record gives a count and no line. The new files come after the files
    /// that need a look. The summary says that the next start goes on only when core tells that the rebuild is open.
    /// Control: a report with files outside the layout only does not say so.
    #[test]
    fn the_adopt_of_a_lost_database_reports() {
        let mut i = Importer::default();
        i.adopt("/lib".into(), (1, 2));
        assert_eq!(i.dialog(), Dialog::Hidden);
        let r = i.next_request().unwrap();
        assert_eq!((r.mode, r.source_id, r.only), (Mode::Adopt, (1, 2), None));
        let step = i.progress(&Progress::default());
        assert_eq!(step.name, "Making a new database");
        assert_eq!(step.detail, "/lib: looking for files");
        let entries = vec![
            entry("2024/05/01/a.jpg", Outcome::Recorded),
            entry("2024/05/02/a.jpg", Outcome::Duplicate { item: Some(1) }),
            entry("2024/05/01/b.jpg", Outcome::Imported { item: 2 }),
            entry("x/c.jpg", Outcome::Skipped(Skip::OutsideLayout)),
        ];
        let report = Report {
            entries,
            ..Report::default()
        };
        i.finished(report.clone(), HashMap::from([(1, known("a.jpg"))]));
        assert_eq!(i.dialog(), Dialog::Report);
        assert_eq!(
            rows(&i),
            [
                "# Duplicates 1",
                "/lib/2024/05/02/a.jpg: Skipped, the same file as a.jpg.",
                "# Not Imported 1",
                "/lib/x/c.jpg: Skipped, the file is not in a YYYY/MM/DD folder or in the folder undated.",
                "# Notes 1",
                "/lib/2024/05/01/b.jpg: New in the library.",
            ]
        );
        assert_eq!(
            i.summary(),
            "Imported: 1. Duplicates: 1. Deleted before: 0. Skipped: 1. Failed: 0. In the library before: 1."
        );
        assert!(!i.summary().contains("next start"), "{}", i.summary());
        i.adopt("/lib".into(), (1, 2));
        i.next_request().unwrap();
        let outside = Report {
            entries: vec![entry("x/c.jpg", Outcome::Skipped(Skip::OutsideLayout))],
            ..Report::default()
        };
        i.finished(outside, HashMap::new());
        assert!(!i.summary().contains("next start"), "{}", i.summary());
        i.adopt("/lib".into(), (1, 2));
        i.next_request().unwrap();
        let open = Report {
            rebuild_open: true,
            ..report
        };
        i.finished(open, HashMap::new());
        let s = i.summary();
        assert!(
            s.ends_with("At the next start, vernicia offers to continue."),
            "{s}"
        );
    }

    /// IMP-050: for the library folder, a folder in it, a file in it and a symbolic link to it, the only mode is adopt
    /// in place. Controls: a folder next to the library, also one whose name starts with the name of the library and
    /// one with dated folders, the folder that holds the library, and a mix of both kinds start at copy and have no adopt.
    #[test]
    fn adopt_is_the_mode_for_files_in_the_library() {
        let d = std::env::temp_dir().join(format!("vm-import-adopt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for f in ["lib/2024/05/01", "lib2", "src", "dated/2023/05/01"] {
            std::fs::create_dir_all(d.join(f)).unwrap();
        }
        let d = d.canonicalize().unwrap();
        std::fs::write(d.join("lib/2024/05/01/a.jpg"), b"x").unwrap();
        std::os::unix::fs::symlink(d.join("lib"), d.join("link")).unwrap();
        let lib = d.join("lib");
        for (paths, inside) in [
            (vec!["lib"], true),
            (vec!["lib/2024"], true),
            (vec!["lib/2024/05/01/a.jpg", "lib/2024"], true),
            (vec!["link/2024"], true),
            (vec!["src"], false),
            (vec!["lib2"], false),
            (vec!["dated"], false),
            (vec!["."], false),
            (vec!["lib/2024", "src"], false),
        ] {
            let s = sources(paths.iter().map(|p| Some(d.join(p))).collect());
            assert_eq!(s.ignored, 0, "{paths:?}");
            let mut i = Importer::default();
            assert_eq!(i.propose(s, Library::Open(&lib)), None);
            assert_eq!(i.in_place(), inside.then_some(IN_PLACE), "{paths:?}");
            let (default, others) = match inside {
                true => ("adopt", ["copy", "move"]),
                false => ("copy", ["adopt", "adopt"]),
            };
            assert_eq!(i.mode_name(), default, "{paths:?}");
            for o in others {
                assert!(!i.set_mode(o), "{paths:?} {o}");
            }
            assert_eq!(i.mode_name(), default, "{paths:?}");
            assert!(i.set_mode(default), "{paths:?}");
            i.start();
            let want = if inside { Mode::Adopt } else { Mode::Copy };
            assert_eq!(i.next_request().unwrap().mode, want, "{paths:?}");
            let name = i.progress(&Progress::default()).name;
            assert_eq!(name.starts_with("Adding "), inside, "{name}");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// IMP-050: the report of an adopt names a file whose content changed, and tells that vernicia changed nothing.
    #[test]
    fn an_adopt_names_a_changed_file() {
        let mut i = Importer::default();
        i.adopt("/lib".into(), (1, 2));
        i.next_request().unwrap();
        let report = Report {
            entries: vec![entry("2024/05/01/a.jpg", Outcome::Skipped(Skip::Changed))],
            ..Report::default()
        };
        i.finished(report, HashMap::new());
        assert_eq!(
            rows(&i)[1],
            "/lib/2024/05/01/a.jpg: Skipped, its content is not the content that vernicia recorded. vernicia did not \
             change the record or the file."
        );
    }

    /// EVT-030: all folders of one import have one group, also when a later one makes it, and *Import anyway* adds to the group of
    /// its report. The next import gets a new group, and the adopt of a library gets none.
    #[test]
    fn one_import_has_one_group() {
        let mut i = Importer::default();
        running(&mut i, &["/a", "/b", "/c"]);
        let first = i.next_request().unwrap().group.expect("a group");
        let end = |i: &mut Importer, group| {
            let report = Report {
                entries: vec![entry("re.jpg", Outcome::NearDuplicate { item: 1 })],
                group,
                ..Report::default()
            };
            i.finished(report, HashMap::new());
        };
        // The first folder has no new picture, and the second one makes the group.
        end(&mut i, Some(first));
        assert_eq!(i.next_request().unwrap().group, Some(first));
        let made = Pictures {
            id: Some(7),
            ..first
        };
        end(&mut i, Some(made));
        assert_eq!(i.next_request().unwrap().group, Some(made));
        // An import that did not start keeps the group.
        i.finished(Report::default(), HashMap::new());
        let line = i.rows.iter().position(|k| matches!(k, Key::Entry(..)));
        assert!(i.anyway(line.unwrap()));
        assert_eq!(i.next_request().unwrap().group, Some(made));
        end(&mut i, Some(made));

        i.adopt("/lib".into(), (1, 2));
        assert_eq!(i.next_request().unwrap().group, None);
        end(&mut i, None);
        assert!(i.anyway(1));
        assert_eq!(i.next_request().unwrap().group, None);
        end(&mut i, None);
        i.close();
        running(&mut i, &["/d"]);
        assert_eq!(i.next_request().unwrap().group.unwrap().id, None);
    }

    /// IMP-050: the owner changes to a new library in a dated folder while an import runs. The cancel of that import drops
    /// its folders that wait, and the adopt of the new library still runs. One report shows both.
    #[test]
    fn a_cancel_keeps_the_adopt_of_a_new_library() {
        let mut i = Importer::default();
        i.queue
            .push_back(Request::new("/src", (1, 1), Mode::Copy).into());
        assert_eq!(i.next_request().unwrap().mode, Mode::Copy);
        i.queue
            .push_back(Request::new("/src2", (1, 3), Mode::Copy).into());
        i.adopt("/lib".into(), (1, 2));
        i.cancel();
        let r = Report {
            cancelled: true,
            ..Report::default()
        };
        i.finished(r.clone(), HashMap::new());
        assert_eq!(
            i.dialog(),
            Dialog::Hidden,
            "the adopt comes before the report"
        );
        let next = i.next_request().expect("the adopt");
        assert_eq!((next.source, next.mode), ("/lib".into(), Mode::Adopt));
        // The cancel of the adopt itself ends it.
        i.cancel();
        let r = Report {
            rebuild_open: true,
            ..r
        };
        i.finished(r, HashMap::new());
        assert!(!i.busy() && i.dialog() == Dialog::Report);
        let s = i.summary();
        assert!(s.contains("You cancelled the import."), "{s}");
        assert!(
            s.contains("At the next start, vernicia offers to continue."),
            "{s}"
        );
    }

    /// IMP-050, IMP-013: the report of an adopt that the owner cancelled tells that no file changed and what to do. It
    /// names no source. Control: an open rebuild has its own text only.
    #[test]
    fn a_cancelled_adopt_tells_how_to_go_on() {
        for rebuild_open in [false, true] {
            let mut i = Importer::default();
            i.adopt("/lib".into(), (1, 2));
            i.next_request().unwrap();
            let report = Report {
                cancelled: true,
                rebuild_open,
                not_done: vec!["2024/05/01/a.jpg".into()],
                ..Report::default()
            };
            i.finished(report, HashMap::new());
            assert_eq!(rows(&i)[1], "/lib/2024/05/01/a.jpg: Not done.");
            let s = i.summary();
            let text = "You cancelled the import. No file changed. To add the files that are not done, import the \
                        folder again.";
            assert_eq!(s.contains(text), !rebuild_open, "{s}");
            assert_eq!(s.contains("next start"), rebuild_open, "{s}");
        }
    }

    /// LIB-047: a photo with a damaged video part has one line that tells that the photo is in the library. The reason
    /// comes from the helper and stays as it is: the line is plain text. Control: a photo with a good part has none.
    #[test]
    fn a_damaged_part_has_a_report_line() {
        let mut i = Importer::default();
        running(&mut i, &["/src"]);
        i.next_request().unwrap();
        let report = Report {
            entries: vec![
                entry("good.jpg", Outcome::Imported { item: 1 }),
                entry("cut.jpg", Outcome::Imported { item: 2 }),
            ],
            parts: vec![("cut.jpg".into(), "no <b>moov</b> box".into())],
            ..Report::default()
        };
        i.finished(report, HashMap::new());
        assert_eq!(
            rows(&i),
            [
                "# Notes 1",
                "/src/cut.jpg: Imported as a normal photo. Its video part is damaged: no <b>moov</b> box."
            ]
        );
        assert!(!line(&i, "cut.jpg").has_anyway());
        assert!(i.summary().starts_with("Imported: 2."), "{}", i.summary());
    }

    /// IMP-003: the default is copy for each new proposal, and the dialog names the sources.
    #[test]
    fn copy_is_the_default_and_move_is_a_choice() {
        let mut i = Importer::default();
        assert_eq!(i.dialog(), Dialog::Hidden);
        let s = Sources {
            folders: vec![
                Folder::new("/src".into(), (0, 0), None),
                Folder::new("/x".into(), (0, 0), Some(vec!["a.jpg".into()])),
            ],
            ignored: 0,
        };
        assert_eq!(i.propose(s, Library::Open(Path::new("/lib"))), None);
        assert_eq!(i.dialog(), Dialog::Mode);
        assert_eq!(i.mode_name(), "copy");
        assert_eq!(
            i.mode_text(),
            "vernicia imports the photos and videos of:\n/src and each folder in it\n/x/a.jpg"
        );
        assert!(i.set_mode("move"));
        assert!(!i.set_mode("adopt"));
        assert_eq!(i.mode_name(), "move");
        i.start();
        assert_eq!(i.dialog(), Dialog::Hidden);
        let a = i.next_request().unwrap();
        assert_eq!(
            (a.source.as_path(), a.mode, a.only.as_ref()),
            (Path::new("/src"), Mode::Move, None)
        );
        assert!(i.next_request().is_none(), "one request runs at a time");
        // A new proposal while an import runs changes nothing.
        let m = i
            .propose(folders(&["/y"]), Library::Open(Path::new("/lib")))
            .unwrap();
        assert!(m.what.starts_with("An import runs."), "{m:?}");
        i.finished(Report::default(), HashMap::new());
        let b = i.next_request().unwrap();
        assert_eq!(b.only, Some(vec![PathBuf::from("a.jpg")]));
        i.finished(Report::default(), HashMap::new());
        assert_eq!(i.dialog(), Dialog::Report);
        // The next proposal starts at copy again.
        assert_eq!(
            i.propose(folders(&["/y"]), Library::Open(Path::new("/lib"))),
            None
        );
        assert_eq!(i.mode_name(), "copy");
        i.close();
        assert_eq!(i.dialog(), Dialog::Hidden);
        i.start();
        assert!(
            i.next_request().is_none(),
            "a closed proposal does not start"
        );
    }

    /// IMP-040: the progress has the count done and the count left. Before the walk ends, it has no total.
    #[test]
    fn the_progress_has_done_and_left() {
        let mut i = Importer::default();
        running(&mut i, &["/src"]);
        i.next_request().unwrap();
        let step = |detail: &str, steps| Step {
            name: "Importing".into(),
            detail: detail.into(),
            steps,
        };
        assert_eq!(
            i.progress(&Progress::default()),
            step("/src: looking for files", (0, None))
        );
        let p = Progress {
            total: 10,
            counts: Counts {
                imported: 3,
                skipped: 1,
                ..Counts::default()
            },
            finished: false,
        };
        assert_eq!(i.progress(&p), step("/src: 6 left", (4, Some(10))));
    }

    /// IMP-040 and LIB-017: the report has the counts, a line with a cause for each file that the import did not
    /// add, and *Import anyway* for a "deleted before" file and a near duplicate only. The action imports that one
    /// file in the mode of its import.
    #[test]
    fn the_report_lists_each_file_and_offers_import_anyway() {
        let mut i = Importer::default();
        running(&mut i, &["/src"]);
        i.next_request().unwrap();
        let report = Report {
            entries: vec![
                entry("new.jpg", Outcome::Imported { item: 9 }),
                entry("same.jpg", Outcome::Duplicate { item: Some(1) }),
                entry("twin.jpg", Outcome::Waits),
                entry("re.jpg", Outcome::NearDuplicate { item: 1 }),
                entry("gone.jpg", Outcome::DeletedBefore),
                entry("notes.txt", Outcome::Skipped(Skip::Unsupported)),
                entry("wait.jpg", Outcome::Skipped(Skip::NoAnswer)),
                entry("half.jpg", Outcome::Skipped(Skip::Open)),
                entry("a.heic", Outcome::Skipped(Skip::NoHeic)),
                entry("bad.jpg", Outcome::Failed("disk error".into())),
            ],
            possible: vec![("undated.jpg".into(), 7)],
            not_done: vec!["late.jpg".into()],
            notes: vec!["a note".into()],
            cancelled: true,
            ..Report::default()
        };
        assert_eq!(item_ids(&report), [1, 7]);
        i.finished(report, HashMap::from([(1, known("a.jpg"))]));
        assert_eq!(i.dialog(), Dialog::Report);
        assert_eq!(
            i.summary(),
            "Imported: 1. Duplicates: 3. Deleted before: 1. Skipped: 4. Failed: 1. Not done: 1. Possible \
             duplicates: 1 (also in the imported count). You cancelled the import."
        );
        assert_eq!(
            rows(&i),
            [
                "# Duplicates 3",
                "/src/same.jpg: Skipped, already in the library as a.jpg.",
                "/src/twin.jpg: The same file waits in the library folder. vernicia checks it the next time that the \
                 library opens. Keep your file until then.",
                "/src/re.jpg: Skipped, the same picture as a.jpg, with other bytes.",
                "# Possible Duplicates 1",
                "/src/undated.jpg: Imported. It looks like a library photo. Compare the two photos.",
                "# Deleted Before 1",
                "/src/gone.jpg: Skipped, imported before and then deleted from the library.",
                "# Not Imported 6",
                "/src/notes.txt: Skipped, vernicia cannot read this file type.",
                "/src/wait.jpg: Skipped, vernicia could not check this file now. Import it \
                 again.",
                "/src/half.jpg: Skipped, another program writes this file or a file that belongs to it now, or it wrote it some \
                 seconds ago. Import it again when it is ready.",
                "/src/a.heic: Skipped, this build of vernicia has no HEIC support.",
                "/src/bad.jpg: Not imported: disk error. Check that the file can be read and \
                 that the library folder has free space, then import it again.",
                "/src/late.jpg: Not done.",
                "# Notes 1",
                "a note",
            ]
        );
        let anyway = |n: &usize| matches!(i.row(*n), Some(Row::Line(l, _)) if l.has_anyway());
        assert_eq!((0..i.rows()).filter(anyway).collect::<Vec<_>>(), [3, 7]);
        assert!(
            !i.anyway(1),
            "a duplicate with the same bytes has no action"
        );
        assert!(!i.anyway(2), "a file that waits has no action");
        assert!(!i.anyway(0), "a heading has no action");
        assert!(i.anyway(7));
        let r = i.next_request().unwrap();
        assert_eq!(
            (r.source, r.mode, r.only, r.anyway),
            (
                "/src".into(),
                Mode::Copy,
                Some(vec!["gone.jpg".into()]),
                true
            )
        );
        assert!(!i.anyway(7), "no second import of a file that imports");
    }

    /// A copy leaves each source where it is, so only the report of a move tells where a skipped file is.
    #[test]
    fn only_a_move_tells_where_a_skipped_file_is() {
        for (mode, stays) in [(Mode::Copy, ""), (Mode::Move, " It stays at its source.")] {
            let mut i = Importer::default();
            i.queue.push_back(Request::new("/src", (1, 1), mode).into());
            i.next_request().unwrap();
            let same = || Outcome::Duplicate { item: Some(1) };
            let report = Report {
                entries: vec![entry("a.jpg", same()), entry("b.jpg", same())],
                ..Report::default()
            };
            i.finished(report, HashMap::from([(1, known("a.jpg"))]));
            let want = [
                "# Duplicates 2".into(),
                format!("/src/a.jpg: Skipped, already in the library.{stays}"),
                format!("/src/b.jpg: Skipped, already in the library as a.jpg.{stays}"),
            ];
            assert_eq!(rows(&i), want);
        }
    }

    /// IMP-041: after *Import anyway*, the report stays open, and the line shows the result at its place. The counts of its group and
    /// of the report are correct. A second one waits for the first.
    #[test]
    fn import_anyway_keeps_the_report() {
        let mut i = Importer::default();
        running(&mut i, &["/src"]);
        i.next_request().unwrap();
        let report = Report {
            entries: vec![
                entry("near.jpg", Outcome::NearDuplicate { item: 1 }),
                entry("near2.jpg", Outcome::NearDuplicate { item: 1 }),
                entry("gone.jpg", Outcome::DeletedBefore),
                entry("gone2.jpg", Outcome::DeletedBefore),
            ],
            notes: vec!["Known.".into()],
            ..Report::default()
        };
        i.finished(report, HashMap::from([(1, known("a.jpg"))]));
        assert_eq!(i.dialog(), Dialog::Report);
        let near = "/src/near.jpg: Skipped, the same picture as a.jpg, with other bytes.";
        let near2 = near.replace("near", "near2");
        let gone = "/src/gone.jpg: Skipped, imported before and then deleted from the library.";
        let gone2 = gone.replace("gone", "gone2");
        let before = [
            "# Duplicates 2",
            near,
            &near2,
            "# Deleted Before 2",
            gone,
            &gone2,
            "# Notes 1",
            "Known.",
        ];
        assert_eq!(rows(&i), before);

        assert!(i.anyway(1) && i.anyway(4) && i.anyway(5));
        assert_eq!(i.dialog(), Dialog::Report);
        let now = |name: &str| format!("/src/{name}: vernicia imports this file now.");
        let waits = [
            "# Duplicates 2",
            &now("near.jpg"),
            &near2,
            "# Deleted Before 2",
            &now("gone.jpg"),
            &now("gone2.jpg"),
            "# Notes 1",
            "Known.",
        ];
        assert_eq!(rows(&i), waits);
        assert!(!line(&i, "near.jpg").has_anyway() && line(&i, "near2.jpg").has_anyway());

        let only = |i: &mut Importer| i.next_request().unwrap().only.unwrap();
        assert_eq!(only(&mut i), [PathBuf::from("near.jpg")]);
        assert!(i.next_request().is_none(), "one import at a time");
        let report = Report {
            entries: vec![entry("near.jpg", Outcome::Imported { item: 9 })],
            possible: vec![("near.jpg".into(), 1)],
            notes: vec!["Known.".into(), "A note.".into()],
            ..Report::default()
        };
        assert_eq!(item_ids(&report), [1, 9]);
        assert!(i.finished(report, HashMap::from([(9, known("near.jpg"))])));
        let imported = "/src/near.jpg: Imported. It is in the library now. It looks like a.jpg.";
        assert_eq!(rows(&i)[..2], ["# Duplicates 1", imported]);
        assert_eq!(i.take_missed(), None);
        assert_eq!(rows(&i)[6..], ["# Notes 2", "Known.", "A note."]);
        let l = line(&i, "near.jpg");
        let shown: Vec<_> = l.previews.iter().map(|p| p.picture.clone()).collect();
        assert_eq!(shown, [Some(Picture::Item(9)), Some(Picture::Item(1))]);
        assert!(!l.has_anyway());

        // The user closed the report. It stays closed, and a message tells about a file that is not in the library.
        assert_eq!(only(&mut i), [PathBuf::from("gone.jpg")]);
        i.close();
        let report = Report {
            stopped: Some("the disk is full".into()),
            ..Report::default()
        };
        assert!(i.finished(report, HashMap::new()));
        assert_eq!(i.dialog(), Dialog::Hidden);
        let missed = i.take_missed().unwrap().what;
        assert!(missed.starts_with("gone.jpg: Not imported: the disk is full."));
        let failed = "/src/gone.jpg: Not imported: the disk is full. Check that the file can be read \
                      and that the library folder has free space, then import it again.";
        assert_eq!(rows(&i)[3..5], ["# Deleted Before 1", failed]);
        assert!(!line(&i, "gone.jpg").has_anyway());

        // A cancel gives the action back, also to a line that waits.
        assert_eq!(only(&mut i), [PathBuf::from("gone2.jpg")]);
        assert!(i.anyway(2));
        i.cancel();
        assert!(line(&i, "near2.jpg").has_anyway());
        let cancelled = Report {
            cancelled: true,
            ..Report::default()
        };
        assert!(i.finished(cancelled, HashMap::new()));
        assert_eq!(rows(&i)[5], gone2);
        assert!(line(&i, "gone2.jpg").has_anyway() && !i.busy());
        assert_eq!(
            i.summary(),
            "Imported: 1. Duplicates: 1. Deleted before: 1. Skipped: 0. Failed: 1. Possible duplicates: 1 (also in \
             the imported count)."
        );

        // Core gives no entry for a file that is gone. The line tells it.
        assert!(i.anyway(2));
        assert_eq!(only(&mut i), [PathBuf::from("near2.jpg")]);
        i.finished(Report::default(), HashMap::new());
        assert_eq!(
            rows(&i)[2],
            "/src/near2.jpg: Not imported: the file is not at its source now. Connect the drive that holds it, then \
             import it again."
        );
        assert!(!line(&i, "near2.jpg").has_anyway());
    }

    /// IMP-001: the sources that come before a library opens (the files of the command line at the start) wait in the
    /// importer, with no message while the open runs. The glue proposes them when the library opened.
    #[test]
    fn sources_wait_for_the_library() {
        let mut i = Importer::default();
        assert_eq!(i.propose(folders(&["/a"]), Library::Opening), None);
        assert_eq!(i.dialog(), Dialog::Hidden);
        let s = i.take_waiting().unwrap();
        assert_eq!(s, folders(&["/a"]));
        assert_eq!(i.take_waiting(), None);
        let m = i.propose(folders(&["/b"]), Library::None).unwrap();
        assert!(m.what.starts_with("No library is open."), "{m:?}");
        assert_eq!(i.dialog(), Dialog::Hidden);
        let s = i.take_waiting().unwrap();
        assert_eq!(i.propose(s, Library::Open(Path::new("/lib"))), None);
        assert_eq!(i.dialog(), Dialog::Mode);
        assert_eq!(
            i.mode_text(),
            "vernicia imports the photos and videos of:\n/b and each folder in it"
        );
    }

    /// IMP-041: the groups are in their order, each with its count, and a group with no entry does not show. The two pictures of a
    /// possible duplicate are items of the library, because a move deleted the source. Each other entry shows its source file.
    #[test]
    fn the_report_has_groups_with_pictures() {
        let mut i = Importer::default();
        running(&mut i, &["/src"]);
        i.next_request().unwrap();
        let report = Report {
            entries: vec![
                entry(".hidden", Outcome::Skipped(Skip::Hidden)),
                entry("new.jpg", Outcome::Imported { item: 7 }),
                entry("d/near.jpg", Outcome::NearDuplicate { item: 1 }),
                entry("gone.jpg", Outcome::DeletedBefore),
                entry("same.jpg", Outcome::Duplicate { item: Some(1) }),
                entry("open.jpg", Outcome::Skipped(Skip::Open)),
                entry("cut.jpg", Outcome::Failed("the file is damaged".into())),
                entry("b.mkv", Outcome::Skipped(Skip::LaterVideo)),
                entry("clip.mp4", Outcome::Duplicate { item: None }),
            ],
            possible: vec![("new.jpg".into(), 2)],
            not_done: vec!["late.jpg".into()],
            notes: vec!["a note".into()],
            ..Report::default()
        };
        assert_eq!(item_ids(&report), [1, 2, 7]);
        let items = HashMap::from([
            (1, known("a.jpg")),
            (2, known("b.jpg")),
            (7, known("new.jpg")),
        ]);
        i.finished(report, items);
        let rows = rows(&i);
        let heads: Vec<&String> = rows.iter().filter(|r| r.starts_with('#')).collect();
        assert_eq!(
            heads,
            [
                "# Duplicates 3",
                "# Possible Duplicates 1",
                "# Deleted Before 1",
                "# Not Imported 5",
                "# Notes 1"
            ]
        );
        let source = |rel: &str| Picture::Source {
            dir: "/src".into(),
            dir_id: folder_id(Path::new("/src")),
            rel: rel.into(),
            file: None,
        };
        type Seen = (Option<Picture>, Option<&'static str>, Option<&'static str>);
        let seen = |title: &str| -> Vec<Seen> {
            let previews = line(&i, title).previews.into_iter();
            previews.map(|p| (p.picture, p.icon, p.label)).collect()
        };
        let (this, library) = (Some("This file"), Some("In the library"));
        let near = [
            (Some(source("d/near.jpg")), None, this),
            (Some(Picture::Item(1)), None, library),
        ];
        assert_eq!(seen("near.jpg"), near);
        let new = [
            (Some(Picture::Item(7)), None, this),
            (Some(Picture::Item(2)), None, library),
        ];
        assert_eq!(seen("new.jpg"), new);
        for rel in ["gone.jpg", "same.jpg", "open.jpg", "cut.jpg", "late.jpg"] {
            assert_eq!(seen(rel), [(Some(source(rel)), None, None)], "{rel}");
        }
        assert_eq!(
            seen("clip.mp4"),
            [(Some(source("clip.mp4")), Some(VIDEO), None)]
        );
        assert_eq!(seen("b.mkv"), [(None, Some(VIDEO), None)]);
        assert_eq!(
            seen(".hidden"),
            [(None, Some("view-conceal-symbolic"), None)]
        );
        assert_eq!(line(&i, "near.jpg").folder, "/src/d");
        assert!(line(&i, "near.jpg").has_anyway() && line(&i, "gone.jpg").has_anyway());
        assert!(!line(&i, "same.jpg").has_anyway());
        assert!(rows[1..4].contains(
            &"/src/d/near.jpg: Skipped, the same picture as a.jpg, with other bytes.".into()
        ));
        // The card of a group has round corners at its first and its last line.
        let ends = |n| match i.row(n) {
            Some(Row::Line(_, ends)) => ends,
            _ => panic!("no line {n}"),
        };
        assert_eq!(
            [ends(1), ends(2), ends(3)],
            [[true, false], [false; 2], [false, true]]
        );
        assert_eq!(ends(5), [true, true]);
        assert!(i.row(i.rows()).is_none());
    }

    /// IMP-041: the report has a row for each entry of a large import, and a text only for a row that shows.
    #[test]
    fn the_report_has_a_row_for_each_entry() {
        let mut i = Importer::default();
        running(&mut i, &["/src"]);
        i.next_request().unwrap();
        let entries = (0..100_000)
            .map(|n| entry(&format!("{n}.txt"), Outcome::Skipped(Skip::Unsupported)))
            .collect();
        let report = Report {
            entries,
            ..Report::default()
        };
        i.finished(report, HashMap::new());
        assert_eq!(i.rows(), 100_001);
        let Some(Row::Line(l, ends)) = i.row(100_000) else {
            panic!("no last line");
        };
        assert_eq!((l.title.as_str(), ends), ("99999.txt", [false, true]));
        assert_eq!(l.text, "Skipped, vernicia cannot read this file type.");
    }

    /// A `Media` whose probe waits until the test drops the sender of `go`.
    struct Blocked {
        reached: std::sync::Mutex<std::sync::mpsc::Sender<()>>,
        go: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl vernicia_core::import::Media for Blocked {
        fn probe(
            &self,
            _: &std::fs::File,
        ) -> Result<vernicia_core::import::Probe, vernicia_core::import::ProbeError> {
            let _ = self.reached.lock().unwrap().send(());
            let _ = self.go.lock().unwrap().recv();
            Err(vernicia_core::import::ProbeError::Unsupported)
        }
    }

    /// IMP-013: a tick with the cancel of the user stops the running import and drops the request that waits.
    /// The probe of the first file waits until the cancel is set, so the import cannot end before the cancel. The
    /// report then says that the owner cancelled, and no other request runs.
    #[test]
    fn a_tick_with_cancel_stops_the_import() {
        use std::sync::{Arc, mpsc};
        let d = std::env::temp_dir().join(format!("vm-import-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        for f in ["lib", "state", "a", "b"] {
            std::fs::create_dir_all(d.join(f)).unwrap();
        }
        for n in 0..20 {
            std::fs::write(d.join(format!("a/{n}.jpg")), format!("photo {n}")).unwrap();
        }
        std::fs::write(d.join("b/b.jpg"), b"photo b").unwrap();
        let db = Arc::new(Db::open_at(&d.join("lib"), &d.join("state")).unwrap());
        let (reached_tx, reached) = mpsc::channel();
        let (go, go_rx) = mpsc::channel::<()>();
        let media = Arc::new(Blocked {
            reached: reached_tx.into(),
            go: go_rx.into(),
        });
        let mut i = Importer::default();
        let a = d.join("a").to_str().unwrap().to_owned();
        let b = d.join("b").to_str().unwrap().to_owned();
        running(&mut i, &[&a, &b]);
        let req = i.next_request().unwrap();
        let pool =
            Arc::new(vernicia_core::pool::Pool::new(std::num::NonZero::new(2).unwrap()).unwrap());
        let h = vernicia_core::import::start(Arc::clone(&db), pool, media, req, None).unwrap();
        reached.recv().unwrap();
        let step = i
            .tick(false, &h)
            .expect("the probe waits, so the import runs");
        assert!(step.detail.starts_with(&format!("{a}: ")), "{step:?}");
        assert_eq!(step.steps.1, Some(20));
        assert!(i.tick(true, &h).is_some(), "the probe still waits");
        drop(go);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(120);
        while i.tick(false, &h).is_some() {
            assert!(std::time::Instant::now() < end, "the import does not end");
            std::thread::yield_now();
        }
        let report = h.wait();
        assert!(report.cancelled, "{report:#?}");
        i.finished(report, HashMap::new());
        assert!(!i.busy());
        assert_eq!(
            i.next_request().map(|r| r.source),
            None,
            "the request of b runs"
        );
        assert!(
            i.summary().ends_with("You cancelled the import."),
            "{}",
            i.summary()
        );
        drop(db);
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// B6: between the drop and the start, and before *Import anyway*, another program puts a symbolic link at the
    /// path of the source folder. The import stops and reads no file of the other folder. The control: with no swap,
    /// each request reads its file.
    #[test]
    fn a_swapped_source_folder_stops_the_import() {
        use std::sync::{Arc, mpsc};
        for (n, dropped) in ["a", "a/1.jpg"].into_iter().enumerate() {
            for swap in ["none", "before the start", "before anyway"] {
                let d = std::env::temp_dir().join(format!("vm-swap-{}-{n}", std::process::id()));
                let _ = std::fs::remove_dir_all(&d);
                for f in ["lib", "state", "a", "other"] {
                    std::fs::create_dir_all(d.join(f)).unwrap();
                }
                std::fs::write(d.join("a/1.jpg"), b"photo").unwrap();
                std::fs::write(d.join("other/1.jpg"), b"private").unwrap();
                let swap_now = || {
                    std::fs::rename(d.join("a"), d.join("old")).unwrap();
                    std::os::unix::fs::symlink(d.join("other"), d.join("a")).unwrap();
                };
                let db = Arc::new(Db::open_at(&d.join("lib"), &d.join("state")).unwrap());
                let run = |req: Request| {
                    // No sender is left, so the probe does not wait.
                    let media = Arc::new(Blocked {
                        reached: mpsc::channel().0.into(),
                        go: mpsc::channel().1.into(),
                    });
                    let pool = vernicia_core::pool::Pool::new(std::num::NonZero::new(1).unwrap());
                    let pool = Arc::new(pool.unwrap());
                    let db = Arc::clone(&db);
                    let r = vernicia_core::import::start(db, pool, media, req, None);
                    r.unwrap().wait()
                };
                let check = |r: &Report, swapped: bool| {
                    let what = format!("{dropped}, swap {swap}: {r:#?}");
                    assert_eq!(r.entries.is_empty(), swapped, "{what}");
                    let why = r.stopped.as_deref().unwrap_or_default();
                    assert_eq!(why.contains("cannot confirm"), swapped, "{what}");
                };
                let mut i = Importer::default();
                let s = sources(vec![Some(d.join(dropped))]);
                assert_eq!(i.propose(s, Library::Open(Path::new("/lib"))), None);
                if swap == "before the start" {
                    swap_now();
                }
                i.start();
                let r = run(i.next_request().unwrap());
                check(&r, swap == "before the start");
                i.finished(
                    Report {
                        entries: vec![entry("1.jpg", Outcome::DeletedBefore)],
                        ..Report::default()
                    },
                    HashMap::new(),
                );
                if swap == "before anyway" {
                    swap_now();
                }
                assert!(i.anyway(1));
                check(&run(i.next_request().unwrap()), swap != "none");
                drop(db);
                std::fs::remove_dir_all(&d).unwrap();
            }
        }
    }

    /// A cancel drops the requests that wait. The running request ends with its report.
    #[test]
    fn a_cancel_drops_the_waiting_requests() {
        let mut i = Importer::default();
        running(&mut i, &["/a", "/b"]);
        i.next_request().unwrap();
        i.cancel();
        assert!(i.busy());
        i.finished(
            Report {
                cancelled: true,
                not_done: vec!["x.jpg".into()],
                ..Report::default()
            },
            HashMap::new(),
        );
        assert!(!i.busy());
        assert_eq!(i.dialog(), Dialog::Report);
        assert!(i.summary().contains("Not done: 1."), "{}", i.summary());
    }

    /// B7: the refusal of a long path has its own text. Control: another error keeps the text about the write access.
    #[test]
    fn a_long_path_has_its_own_recovery_message() {
        let m = recovery_error(&format!("Database: {LONG_PATH}: vernicia does not import"));
        assert!(
            m.what.contains("Another program") && m.what.contains("longer than 4,096 bytes"),
            "{m:?}"
        );
        assert!(m.what.contains("files are safe"), "{m:?}");
        assert!(!m.action.contains("written"), "{m:?}");
        assert!(m.action.contains("Removal of a long path"), "{m:?}");
        let m = recovery_error("Library: no access");
        assert!(m.what.contains("no access"), "control: {m:?}");
        assert!(m.action.contains("can be written"), "control: {m:?}");
    }

    /// IMP-011: the recovery at the open gives a message only when an import was left open, and lists each file in
    /// the library folder that is not in the library, with escaped control characters.
    #[test]
    fn the_recovery_message_names_the_unrecorded_files() {
        assert_eq!(recovery_message(&Recovery::default()), None);
        let m = recovery_message(&Recovery {
            finished: 1,
            rolled_back: 2,
            ..Recovery::default()
        })
        .unwrap();
        assert_eq!(
            m.what,
            "An import did not end. vernicia finished 1 file of it and undid 2. Each undone file stays at its \
             source."
        );
        let m = recovery_message(&Recovery {
            refused: 1,
            unrecorded: vec!["2024/05/01/a\nb.jpg".into()],
            unrecorded_more: 3,
            ..Recovery::default()
        })
        .unwrap();
        assert!(
            m.what.ends_with(
                "1 journal entry did not pass the checks, and vernicia did not use it. These files are in the library \
                 folder, but not in the library: 2024/05/01/a\\nb.jpg and 3 more."
            ),
            "{}",
            m.what
        );
        assert!(m.action.starts_with("Move these files"), "{}", m.action);
        let m = recovery_message(&Recovery {
            finished: 3,
            parts: vec![("2024/05/01/a\nb.jpg".into(), "no <moov> box".into())],
            parts_more: 2,
            ..Recovery::default()
        })
        .unwrap();
        assert!(
            m.what.ends_with(
                "source. These photos are in the library as normal photos, because their video part is damaged: \
                 2024/05/01/a\\nb.jpg and 2 more."
            ),
            "{}",
            m.what
        );
        // At most 10 paths of each list. The count has the others of the list and those that core counted.
        for (n, more, rest) in [
            (10, 0, ""),
            (11, 0, " and 1 more"),
            (100, 7, " and 97 more"),
        ] {
            let paths = (0..n).map(|i| PathBuf::from(format!("p{i}")));
            let m = recovery_message(&Recovery {
                finished: 200,
                unrecorded: paths.clone().collect(),
                unrecorded_more: more,
                parts: paths.map(|p| (p, "cause".into())).collect(),
                parts_more: more,
                ..Recovery::default()
            })
            .unwrap();
            let list = format!(": p0, p1, p2, p3, p4, p5, p6, p7, p8, p9{rest}.");
            assert_eq!(m.what.matches(&list).count(), 2, "{}", m.what);
        }
        let waits = Recovery {
            waiting: 2,
            waiting_why: "2024/05/01/a.jpg: Permission denied (os error 13)".into(),
            waiting_io: true,
            ..Recovery::default()
        };
        let m = recovery_message(&waits).unwrap();
        assert!(
            m.what.ends_with(
                "vernicia could not check 2 files of it and changed nothing there: 2024/05/01/a.jpg: Permission denied \
                 (os error 13). The grid may not show them yet. vernicia tries again at the next open of the library."
            ),
            "{}",
            m.what
        );
        assert!(!m.what.contains("did not pass"), "{}", m.what);
        assert_eq!(
            m.action,
            "Open the library again. vernicia checks these files then. If the message comes again for the same file, make \
             sure that vernicia can read and write the library folder and its files. If that does not help, move this file out \
             of the library folder."
        );
        // Another cause: no advice about the access rights.
        let m = recovery_message(&Recovery {
            waiting_io: false,
            ..waits.clone()
        })
        .unwrap();
        assert_eq!(
            m.action,
            "Open the library again. vernicia checks these files then. If the message comes again for the same file, move \
             this file out of the library folder."
        );
        let m = recovery_message(&Recovery {
            finished: 1,
            ..waits
        })
        .unwrap();
        assert!(m.action.starts_with("Open the library again."), "{m:?}");
        assert!(
            m.action.contains(" For the other files: No action"),
            "{m:?}"
        );
    }
}
