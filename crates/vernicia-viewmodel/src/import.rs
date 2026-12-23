//! The import view model (IMP-001, IMP-002, IMP-003, IMP-013, IMP-040, LIB-017): what a drop or the folder dialog
//! imports, the choice of copy, move or adopt in place (IMP-050), the text of the progress line, the report with the
//! action *Import anyway*, and the message of the recovery at the open of a library (IMP-011). The glue runs
//! `core::import` on its own thread and copies these values into the widgets.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use vernicia_core::db::Db;
use vernicia_core::import::{
    Import, Mode, Outcome, Progress, Recovery, Report, Request, Skip, folder_id, shown,
};
use vernicia_core::item::LONG_PATH;

use crate::ErrorMessage;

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

/// Why copy and move are off for files in the library folder (IMP-050).
const IN_PLACE: &str =
    "These files are in the library folder already, so vernicia cannot copy or move them.";

/// The report shows at most this many lines, then one line with the count of the others.
pub const LINES_MAX: usize = 200;

/// The report looks up at most this many item names. The other items show as "a library photo".
// ponytail: one details query for each name. A query for many ids at once comes when a report needs more names.
pub const NAMES_MAX: usize = 200;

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

/// One line of the report.
#[derive(Debug, Clone)]
pub struct Line {
    pub text: String,
    /// The request of *Import anyway*.
    request: Option<Request>,
}

impl Line {
    fn new(text: String) -> Self {
        Self {
            text,
            request: None,
        }
    }

    /// True when the line has the action *Import anyway*.
    pub fn has_anyway(&self) -> bool {
        self.request.is_some()
    }
}

/// One finished import: its source folder, its mode and its report.
#[derive(Debug)]
struct Done {
    source: PathBuf,
    source_id: (u64, u64),
    mode: Mode,
    report: Report,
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
    queue: VecDeque<Request>,
    running: Option<Request>,
    done: Vec<Done>,
    names: HashMap<i64, String>,
    lines: Vec<Line>,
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
        self.queue = self
            .proposed
            .drain(..)
            .map(|f| Request {
                only: f.only,
                ..Request::new(f.dir, f.id, mode)
            })
            .collect();
        self.done.clear();
        self.names.clear();
        self.lines.clear();
        self.dialog = Dialog::Hidden;
    }

    /// Queues the adopt in place of the whole library folder `dir`: after its lost database was made again (LIB-048), and
    /// for a new library whose folder has photos in the layout (IMP-050). It shows no dialog before its report. An
    /// import into the library before this one can still run: the adopt waits for it.
    pub fn adopt(&mut self, dir: PathBuf, id: (u64, u64)) {
        if !self.busy() {
            self.done.clear();
            self.names.clear();
            self.lines.clear();
        }
        self.rebuild = true;
        self.queue.push_back(Request::new(dir, id, Mode::Adopt));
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
        self.running.clone()
    }

    /// The label of the progress line (IMP-040) and the done and total counts. The total is `None` until the walk of
    /// the source ends: the line pulses.
    pub fn progress(&self, p: &Progress) -> (String, u64, Option<u64>) {
        let source = self
            .running
            .as_ref()
            .map(|r| shown(r.source.as_os_str().as_bytes()))
            .unwrap_or_default();
        let what = match self.running.as_ref().map(|r| r.mode) {
            Some(Mode::Adopt) if self.rebuild => format!("New database of {source}"),
            Some(Mode::Adopt) => format!("Adding {source} to the library"),
            _ => format!("Import from {source}"),
        };
        if p.total == 0 && !p.finished {
            return (format!("{what}: looking for files"), 0, None);
        }
        (
            format!(
                "{what}: {} of {} files done, {} left",
                p.done(),
                p.total,
                p.left()
            ),
            p.done() as u64,
            Some(p.total as u64),
        )
    }

    /// One tick of the timer of the running import `h`. `cancel`: the owner pressed Cancel in the status line
    /// (IMP-013). Then the import stops, and the requests that wait go. Returns the progress line
    /// ([`Importer::progress`]), or `None` when the import ended: its report comes from `Import::wait`.
    pub fn tick(&mut self, cancel: bool, h: &Import) -> Option<(String, u64, Option<u64>)> {
        if cancel {
            h.cancel();
            self.cancel();
        }
        (!h.is_finished()).then(|| self.progress(&h.progress()))
    }

    /// The running import ended with `report`. `names` gives the file name of the items of the report
    /// ([`names`]). After the last request, the dialog shows the report. The report has at most [`LINES_MAX`] lines
    /// and a line with the count of the others: only these lines get their text.
    pub fn finished(&mut self, report: Report, names: HashMap<i64, String>) {
        let Some(req) = self.running.take() else {
            return;
        };
        self.names.extend(names);
        self.done.push(Done {
            source: req.source,
            source_id: req.source_id,
            mode: req.mode,
            report,
        });
        if self.queue.is_empty() {
            let mut lines = Vec::new();
            let mut more = 0;
            for d in &self.done {
                self.lines_of(d, &mut |line| match lines.len() < LINES_MAX {
                    true => lines.push(line()),
                    false => more += 1,
                });
            }
            if more > 0 {
                lines.push(Line::new(format!(
                    "And {more} more {}.",
                    if more == 1 { "line" } else { "lines" }
                )));
            }
            self.lines = lines;
            self.dialog = Dialog::Report;
        }
    }

    /// The owner cancelled (IMP-013): the requests that wait go. The running import stops, and its report comes
    /// with [`Importer::finished`]. The adopt of a new database stays: it is not a part of the import that the owner sees
    /// now, and the library is not complete without it.
    pub fn cancel(&mut self) {
        self.queue.retain(|r| self.rebuild && r.mode == Mode::Adopt);
    }

    /// The action *Import anyway* of report line `index` (LIB-017): it imports that one file. Returns `false` when
    /// the line has no such action or an import runs.
    pub fn anyway(&mut self, index: usize) -> bool {
        if self.busy() {
            return false;
        }
        let Some(req) = self.lines.get(index).and_then(|l| l.request.clone()) else {
            return false;
        };
        self.rebuild = false;
        self.queue.push_back(req);
        self.done.clear();
        self.names.clear();
        self.lines.clear();
        self.dialog = Dialog::Hidden;
        true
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
            s += " You cancelled the import: each file that is not done stays at its source.";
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

    /// The lines of the report: each file that the import did not add, each possible duplicate, each damaged video
    /// part, each note. Adopt in place gives no line for a file that had its record, and lists the new files at the
    /// end.
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    fn name(&self, item: Option<i64>) -> String {
        item.and_then(|i| self.names.get(&i).cloned())
            .unwrap_or_else(|| "a library photo".into())
    }

    /// Gives each line of `d` to `add`, as a function that makes the line.
    fn lines_of(&self, d: &Done, add: &mut dyn FnMut(&dyn Fn() -> Line)) {
        let path = |rel: &Path| shown(d.source.join(rel).as_os_str().as_bytes());
        // The source of an adopt in place is the library.
        let stays = match d.mode {
            Mode::Adopt => "stays where it is",
            Mode::Copy | Mode::Move => "stays at its source",
        };
        if let Some(why) = &d.report.stopped {
            add(&|| {
                Line::new(format!(
                    "The import stopped: {why}. Each file that is not done {stays}. Correct the \
                     cause, then import again."
                ))
            });
        }
        for e in &d.report.entries {
            let p = || path(&e.path);
            let anyway = |text: String| Line {
                text,
                request: Some(Request::import_anyway(
                    &d.source,
                    d.source_id,
                    d.mode,
                    &e.path,
                )),
            };
            match &e.outcome {
                Outcome::Imported { .. } | Outcome::Recorded => {}
                Outcome::Duplicate { item } => add(&|| {
                    Line::new(format!(
                        "{}: the same file as {}. It {stays}.",
                        p(),
                        self.name(*item)
                    ))
                }),
                Outcome::Waits => add(&|| {
                    Line::new(format!(
                        "{}: the same file waits in the library folder. vernicia checks it the next time that the \
                         library opens. Keep your file until then.",
                        p()
                    ))
                }),
                Outcome::NearDuplicate { item } => add(&|| {
                    anyway(format!(
                        "{}: the same picture as {}, with other bytes. It {stays}.",
                        p(),
                        self.name(Some(*item))
                    ))
                }),
                Outcome::DeletedBefore => add(&|| {
                    anyway(format!(
                        "{}: imported before and then deleted from the library. It {stays}.",
                        p()
                    ))
                }),
                Outcome::Skipped(why) => {
                    add(&|| Line::new(format!("{}: skipped, {}", p(), skip_text(why, stays))))
                }
                Outcome::Failed(why) => add(&|| {
                    Line::new(format!(
                        "{}: not imported: {why}. It {stays}. Check that the file can be read and \
                         that the library folder has free space, then import it again.",
                        p()
                    ))
                }),
            }
        }
        for (rel, item) in &d.report.possible {
            add(&|| {
                Line::new(format!(
                    "{}: imported, a possible duplicate of {}. Compare the two photos.",
                    path(rel),
                    self.name(Some(*item))
                ))
            });
        }
        for (rel, why) in &d.report.parts {
            add(&|| {
                Line::new(format!(
                    "{}: imported as a normal photo. Its video part is damaged: {why}.",
                    path(rel)
                ))
            });
        }
        for rel in &d.report.not_done {
            add(&|| Line::new(format!("{}: not done, it {stays}.", path(rel))));
        }
        for n in &d.report.notes {
            add(&|| Line::new(n.clone()));
        }
        // A first adopt adds each file: a list of the new files is of use only next to files that had their record.
        if d.report
            .entries
            .iter()
            .any(|e| e.outcome == Outcome::Recorded)
        {
            for e in &d.report.entries {
                if matches!(e.outcome, Outcome::Imported { .. }) {
                    add(&|| Line::new(format!("{}: new in the library.", path(&e.path))));
                }
            }
        }
    }
}

/// Why the import skipped a file, for the report. `stays` tells where the file is, for example "stays at its source".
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
        Skip::NoAnswer => {
            format!("vernicia could not check this file now. It {stays}. Import it again.")
        }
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

/// The items that the report names: the match of each duplicate and of each possible duplicate.
pub fn item_ids(r: &Report) -> Vec<i64> {
    let mut ids: Vec<i64> = r
        .entries
        .iter()
        .filter_map(|e| match e.outcome {
            Outcome::Duplicate { item } => item,
            Outcome::NearDuplicate { item } => Some(item),
            _ => None,
        })
        .chain(r.possible.iter().map(|p| p.1))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// The file names of the items `ids`, at most [`NAMES_MAX`], as the screen shows them (`item::screen_text`). Call
/// it on a worker thread.
pub fn names(db: &Db, ids: &[i64]) -> HashMap<i64, String> {
    let Ok(r) = db.reader() else {
        return HashMap::new();
    };
    ids.iter()
        .take(NAMES_MAX)
        .filter_map(|&id| {
            let d = vernicia_core::item::details(&r, id).ok()??;
            Some((id, vernicia_core::item::screen_text(&d.name, 256)?))
        })
        .collect()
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
        }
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

    /// LIB-048: the adopt after a lost database shows no dialog before its report. The progress line names the new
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
        let (line, _, _) = i.progress(&Progress::default());
        assert_eq!(line, "New database of /lib: looking for files");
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
        i.finished(report.clone(), HashMap::from([(1, "a.jpg".into())]));
        assert_eq!(i.dialog(), Dialog::Report);
        let lines: Vec<&str> = i.lines().iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            lines,
            [
                "/lib/2024/05/02/a.jpg: the same file as a.jpg. It stays where it is.",
                "/lib/x/c.jpg: skipped, the file is not in a YYYY/MM/DD folder or in the folder undated.",
                "/lib/2024/05/01/b.jpg: new in the library.",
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
            let line = i.progress(&Progress::default()).0;
            assert_eq!(line.starts_with("Adding /"), inside, "{line}");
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
            i.lines()[0].text,
            "/lib/2024/05/01/a.jpg: skipped, its content is not the content that vernicia recorded. vernicia did not \
             change the record or the file."
        );
    }

    /// IMP-050: the owner changes to a new library in a dated folder while an import runs. The cancel of that import drops
    /// its folders that wait, and the adopt of the new library still runs. One report shows both.
    #[test]
    fn a_cancel_keeps_the_adopt_of_a_new_library() {
        let mut i = Importer::default();
        i.queue.push_back(Request::new("/src", (1, 1), Mode::Copy));
        assert_eq!(i.next_request().unwrap().mode, Mode::Copy);
        i.queue.push_back(Request::new("/src2", (1, 3), Mode::Copy));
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
        assert!(s.contains("You cancelled the import:"), "{s}");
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
            assert_eq!(
                i.lines()[0].text,
                "/lib/2024/05/01/a.jpg: not done, it stays where it is."
            );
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
        let lines: Vec<&str> = i.lines().iter().map(|l| l.text.as_str()).collect();
        assert_eq!(
            lines,
            [
                "/src/cut.jpg: imported as a normal photo. Its video part is damaged: no <b>moov</b> box."
            ]
        );
        assert!(!i.lines()[0].has_anyway());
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

    /// IMP-040: the progress line has the count done and the count left. Before the walk ends, it pulses.
    #[test]
    fn the_progress_line_has_done_and_left() {
        let mut i = Importer::default();
        running(&mut i, &["/src"]);
        i.next_request().unwrap();
        let (t, done, total) = i.progress(&Progress::default());
        assert_eq!(
            (t.as_str(), done, total),
            ("Import from /src: looking for files", 0, None)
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
        let (t, done, total) = i.progress(&p);
        assert_eq!(
            (t.as_str(), done, total),
            ("Import from /src: 4 of 10 files done, 6 left", 4, Some(10))
        );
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
                entry("bad.jpg", Outcome::Failed("disk error".into())),
            ],
            possible: vec![("undated.jpg".into(), 7)],
            not_done: vec!["late.jpg".into()],
            notes: vec!["a note".into()],
            cancelled: true,
            ..Report::default()
        };
        assert_eq!(item_ids(&report), [1, 7]);
        i.finished(report, HashMap::from([(1, "a.jpg".to_string())]));
        assert_eq!(i.dialog(), Dialog::Report);
        assert_eq!(
            i.summary(),
            "Imported: 1. Duplicates: 3. Deleted before: 1. Skipped: 2. Failed: 1. Not done: 1. Possible \
             duplicates: 1 (also in the imported count). You cancelled the import: each file that is not done \
             stays at its source."
        );
        let texts: Vec<(&str, bool)> = i
            .lines()
            .iter()
            .map(|l| (l.text.as_str(), l.has_anyway()))
            .collect();
        assert_eq!(
            texts,
            [
                (
                    "/src/same.jpg: the same file as a.jpg. It stays at its source.",
                    false
                ),
                (
                    "/src/twin.jpg: the same file waits in the library folder. vernicia checks it the next time that the \
                     library opens. Keep your file until then.",
                    false
                ),
                (
                    "/src/re.jpg: the same picture as a.jpg, with other bytes. It stays at its source.",
                    true
                ),
                (
                    "/src/gone.jpg: imported before and then deleted from the library. It stays at its source.",
                    true
                ),
                (
                    "/src/notes.txt: skipped, vernicia cannot read this file type.",
                    false
                ),
                (
                    "/src/wait.jpg: skipped, vernicia could not check this file now. It stays at its source. Import it \
                     again.",
                    false
                ),
                (
                    "/src/bad.jpg: not imported: disk error. It stays at its source. Check that the file can be \
                     read and that the library folder has free space, then import it again.",
                    false
                ),
                (
                    "/src/undated.jpg: imported, a possible duplicate of a library photo. Compare the two photos.",
                    false
                ),
                ("/src/late.jpg: not done, it stays at its source.", false),
                ("a note", false),
            ]
        );
        assert!(
            !i.anyway(0),
            "a duplicate with the same bytes has no action"
        );
        assert!(!i.anyway(1), "a file that waits has no action");
        assert!(i.anyway(3));
        assert_eq!(i.dialog(), Dialog::Hidden);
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
        assert!(!i.anyway(1), "no second action while an import runs");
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

    /// IMP-040: the report has at most `LINES_MAX` lines and a line with the count of the others. Only these lines get
    /// a text, so a report of many files stays cheap on the UI thread.
    #[test]
    fn the_report_has_at_most_200_lines() {
        let mut i = Importer::default();
        running(&mut i, &["/src"]);
        i.next_request().unwrap();
        let entries = (0..100_000)
            .map(|n| entry(&format!("{n}.txt"), Outcome::Skipped(Skip::Unsupported)))
            .collect();
        i.finished(
            Report {
                entries,
                notes: vec!["a note".into()],
                ..Report::default()
            },
            HashMap::new(),
        );
        assert_eq!(i.lines().len(), LINES_MAX + 1);
        assert_eq!(
            i.lines()[LINES_MAX - 1].text,
            "/src/199.txt: skipped, vernicia cannot read this file type."
        );
        assert_eq!(i.lines()[LINES_MAX].text, "And 99801 more lines.");
        assert!(
            i.summary()
                .starts_with("Imported: 0. Duplicates: 0. Deleted before: 0. Skipped: 100000.")
        );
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

    /// IMP-013: a tick with the cancel of the status line stops the running import and drops the request that waits.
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
        let (label, _, total) = i
            .tick(false, &h)
            .expect("the probe waits, so the import runs");
        assert!(label.starts_with(&format!("Import from {a}: ")), "{label}");
        assert_eq!(total, Some(20));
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
            i.summary().ends_with(
                "You cancelled the import: each file that is not done stays at its source."
            ),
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
                assert!(i.anyway(0));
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
