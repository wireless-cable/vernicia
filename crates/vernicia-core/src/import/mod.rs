//! The import engine: a folder import in copy, move or adopt mode (IMP-002, IMP-003, IMP-050), the duplicate rules
//! with exact hashes (LIB-014, LIB-016) and perceptual hashes (LIB-015, LIB-017), sidecars (IMP-017), edited
//! versions and exports (IMP-018), RAW and JPEG pairs (LIB-050), the journal and its recovery (IMP-010, IMP-011),
//! full disk and cancel (IMP-012, IMP-013), name collisions (IMP-014, LIB-013), and progress and report (IMP-040).
//!
//! [`start`] runs the import on its own thread and returns at once. The UI polls [`Import::progress`] or gets each
//! change through the `notify` callback, and never waits for the import (PERF-007). The hash, the probe and the copy
//! of each file are jobs of the worker pool (class `Import`). The database writes go through the writer thread.
//!
//! A batch of files goes through these stages, in this order (IMP-010):
//!
//! 1. Hash each file (pool). Copy and move leave a file that another program has open for a write.
//! 2. Apply the duplicate rules and write the `planned` journal rows (one transaction).
//! 3. Probe, copy to a temp file in `.vernicia/tmp`, flush, check the sha256 of the copy through its open descriptor
//!    (pool). Then the perceptual hash rule (LIB-015).
//! 4. Choose the final names (LIB-002, LIB-013) and write them with the step `verified`.
//! 5. Hard-link each temp file to its final name (a rename with no replace on a file system with no hard links),
//!    check that the new name is the inode of the checked copy, flush the folders, write `renamed`, remove the temp
//!    files.
//! 6. Write the rows of each file and the step `recorded` (one transaction).
//! 7. In move mode: delete each source that did not change, that no program has open for a write, and whose library file
//!    is still the checked copy. Then write `source_deleted`.
//!
//! Adopt in place (IMP-050) has stages 1, 2, the probe and 6 only, and no journal: it changes no file.
//!
//! A sidecar (IMP-017) goes with its file through each stage: it has its own journal row, and each step of its file
//! writes the step of the sidecar in the same transaction. The import reads no byte of a sidecar other than for its
//! sha256 and its copy. Edited versions and exports (IMP-018) go after each other file, so the item of their stack is
//! known: each gets a version row with `seq > 0` under that item, in the library folder of the original.
//!
//! A RAW file and the JPEG of the same shot are one item (LIB-050). In one import, the RAW file goes into the batch
//! after the batch of its JPEG. Stage 3 gives it the stack of the item of the JPEG ([`Run::pair`]), after the probe
//! told that it is a RAW file with the same capture second. A file whose partner is in the library already takes the
//! same way.

mod date;
mod dedupe;
mod fsx;
mod group;
mod journal;
mod lease;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, FileType};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;
use vernicia_proto::{CaptureTime, Motion, ProbeInfo};

use crate::db::{self, Db};
use crate::pool::{Class, Pool};
pub(crate) use date::seconds;
pub use dedupe::{CAMERA_BURST_MAX, PHASH_DISTANCE};
use dedupe::{Frame, Phashes};
pub(crate) use fsx::{
    DB_PATH_MAX, Mounts, NO_CANCEL, TMP, VAULT_TEMP, ctime_ns, db_rel, delete_source, file_id,
    is_file, mnt_id, open_beneath, open_dirs, open_dotv, open_file, open_root, place_file, sha256,
    sha256_max, split, stat_beneath,
};
pub(crate) use group::BURST_MAX;
use group::{EXPORTED, Unit, group, side_name};
pub(crate) use group::{is_side_name, is_sidecar, loose_sidecars, numbered_group, stem_ext};
pub(crate) use journal::{Found, bursts as group_bursts, has_owner, has_row, refresh, unread};
pub use journal::{GROUPS_MAX, Recovery, recover, shown};
pub(crate) use lease::is_written;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The library folder cannot be opened.
    Library,
    Database,
}

pub type Error = crate::error::Error<Kind>;

/// The number of files that go through the stages together. Each stage writes one transaction for the batch.
const BATCH: usize = 64;

/// The largest sidecar that the import copies (B7). A darktable sidecar with a long history has about 1 MiB.
pub const SIDECAR_MAX: u64 = 16 << 20;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// The default (IMP-003). The source stays as it is.
    #[default]
    Copy,
    /// The source of each imported file is deleted after its batch is recorded and its copy is checked (IMP-010).
    Move,
    /// The source folder is in the library. Each file in a `YYYY/MM/DD` folder and in the folder `undated` gets its
    /// rows, in place (IMP-050).
    Adopt,
}

/// The value of [`Probe::format`] and of the column `file.format` for a RAW file (LIB-050).
pub const RAW: &str = "raw";

/// The group of the pictures of one import (EVT-030). All folders of one import and each *Import anyway* of its report have the
/// same one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Group {
    /// `None` before the first new picture.
    pub id: Option<i64>,
    /// The start of the import in milliseconds.
    pub started_ts: i64,
}

impl Group {
    /// The group of an import that starts now.
    pub fn new() -> Self {
        Self {
            id: None,
            started_ts: db::now_ms(),
        }
    }
}

impl Default for Group {
    fn default() -> Self {
        Self::new()
    }
}

/// What to import.
#[derive(Debug, Clone)]
pub struct Request {
    /// A folder. For [`Mode::Adopt`], a folder in the library.
    pub source: PathBuf,
    /// The [`folder_id`] of `source` from the time when the owner chose it. The import stops when the folder at the
    /// path has another one, for example through a symlink that another program put there (B6).
    pub source_id: (u64, u64),
    pub mode: Mode,
    /// Only these paths below `source`, when set.
    pub only: Option<Vec<PathBuf>>,
    /// Turns off the rules LIB-016 and LIB-015 (rule 3). The action *Import anyway* of a "deleted before" entry and of
    /// a near duplicate uses it with `only`.
    pub anyway: bool,
    /// The file of `only` is in a trash ([`Request::from_trash`]): the name for the library.
    pub trashed: Option<OsString>,
    /// The file of `only` from the report. Another file at its path does not import.
    pub file: Option<SourceFile>,
    /// The group for the new pictures. `None`: they go into no group.
    pub group: Option<Group>,
}

/// The device and inode of the folder `dir`, for [`Request::source_id`]. No folder has the value (0, 0) of a failed
/// read, so the import then stops. It reads the disk: call it on a worker thread, when the owner chooses the folder.
pub fn folder_id(dir: &Path) -> (u64, u64) {
    std::fs::metadata(dir).map_or((0, 0), |m| (m.dev(), m.ino()))
}

impl Request {
    pub fn new(source: impl Into<PathBuf>, source_id: (u64, u64), mode: Mode) -> Self {
        Self {
            source: source.into(),
            source_id,
            mode,
            only: None,
            anyway: false,
            trashed: None,
            file: None,
            group: Some(Group::new()),
        }
    }

    /// The copy of the file `name` in the folder `files` of a trash with the device and inode `id` (LIB-051). It gets the
    /// name `library_name` in the library. Files beside it in a trash are not of the same shot, so it goes alone. The
    /// folder can be in the library folder: the own trash of vernicia, or the trash of a drive with the library at its top.
    pub(crate) fn from_trash(
        files: PathBuf,
        id: (u64, u64),
        name: &OsStr,
        library_name: &OsStr,
    ) -> Self {
        Self {
            only: Some(vec![name.into()]),
            anyway: true,
            trashed: Some(library_name.to_owned()),
            // The user brings back one picture: that is no import for the groups.
            group: None,
            ..Self::new(files, id, Mode::Copy)
        }
    }

    /// The name of the source file `rel` for the library.
    fn name_of<'a>(&'a self, rel: &'a Path) -> &'a OsStr {
        self.trashed.as_deref().unwrap_or(fsx::split(rel).1)
    }

    /// The action *Import anyway* (LIB-017) for the "deleted before" or near duplicate entry `entry` of an import of
    /// `source`. `source_id` is the one of that import.
    pub fn import_anyway(
        source: impl Into<PathBuf>,
        source_id: (u64, u64),
        mode: Mode,
        entry: impl Into<PathBuf>,
    ) -> Self {
        Self {
            only: Some(vec![entry.into()]),
            anyway: true,
            ..Self::new(source, source_id, mode)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Photo,
    Video,
}

/// The metadata of one file (MED-003).
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub kind: MediaKind,
    /// The decoder name, for example `jpeg`, or [`RAW`]. For a video `video/` and the four letters of its format.
    pub format: String,
    pub info: ProbeInfo,
    /// The 64-bit perceptual hash of the decoded picture (LIB-015). The helper calculates it, never the thumbnail
    /// cache. `None` when the helper gave none.
    pub phash: Option<u64>,
    /// The milliseconds of the capture time (LIB-015, LIB-046). The import keeps 0 to 999 only.
    pub subsec_ms: Option<u16>,
    /// The burst identifier of the camera, for example the Apple `BurstUUID` (LIB-046). The import keeps at most
    /// [`CAMERA_BURST_MAX`] bytes of printable ASCII with no space only.
    pub burst_id: Option<String>,
    /// The sequence number of the camera (LIB-015, LIB-046).
    pub seq_no: Option<u32>,
    /// The video part of a motion photo (LIB-047). The import checks the range against the bytes that its hash read.
    pub motion: Motion,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProbeError {
    /// No decoder reads the file. The import skips it (IMP-002).
    Unsupported,
    /// A HEIC photo, and this build has no HEVC decoder ([`NO_HEIC`]). The import skips it ([`Skip::NoHeic`]). It says
    /// nothing about the file.
    NoHeic,
    /// The file is damaged. The import adds it with a failed mark (MED-004).
    Damaged(String),
    /// No helper read the file or looked for its video part, for this reason. It says nothing about the file. The
    /// import skips it ([`Skip::NoAnswer`]), and the recovery tries again at the next open. The owner reads the reason.
    NotDone(String),
    /// [`Media::stop`], or the close of the library, ended the probe. It says nothing about the file. The import counts
    /// the file as not done, and the recovery probes no other file. The next open tries again.
    Stopped,
}

/// The metadata source of the import. The real one sends the file to a helper (B1). A value from it is hostile:
/// the import writes NULL for each value out of range.
pub trait Media: Send + Sync {
    fn probe(&self, file: &File) -> Result<Probe, ProbeError>;

    /// The import is cancelled: each probe that runs or comes later gives [`ProbeError::Stopped`] at once. A media
    /// whose probes are fast does nothing.
    fn stop(&self) {}
}

/// The reason for the owner in a build without the Cargo feature `heic`.
pub const NO_HEIC: &str = "this build of vernicia has no HEIC support";

/// Why the import skipped a file. The file stays at the source.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Skip {
    /// The name starts with a dot: a hidden file or folder (IMP-016). A hidden folder is one entry.
    Hidden,
    /// Zero bytes (IMP-016).
    Empty,
    Symlink,
    /// A FIFO, a device or a socket.
    NotRegular,
    /// Deeper than the folder depth limit of the walk.
    TooDeep,
    Unreadable(String),
    /// No decoder reads the file (IMP-002).
    Unsupported,
    /// A Matroska, WebM or AVI video (MED-030).
    LaterVideo,
    /// The helper gave no answer about the file ([`ProbeError::NotDone`]). A later import gets the file.
    NoAnswer,
    /// Another program has the file open for a write, so the file can be incomplete. Or it has a file open that belongs to this
    /// one: a sidecar, the other file of a RAW+JPEG pair, or the original of this version. A later import gets the file.
    Open,
    /// A HEIC photo, and this build has no HEVC decoder ([`ProbeError::NoHeic`]).
    NoHeic,
    /// An XMP sidecar with no file (IMP-017). It stays at the source.
    Sidecar,
    /// An XMP sidecar larger than the cap. It stays at the source, and its file imports without it.
    LargeSidecar,
    /// Adopt in place: the file is not in a `YYYY/MM/DD` folder or in `undated` (IMP-050).
    OutsideLayout,
    /// Adopt in place: the record of this path has other bytes. Another program changed the file. The record stays.
    Changed,
    /// Adopt in place: a file row with no item, or with an item in the trash, has this path, with other content.
    InLibrary,
    /// A folder that is the library folder or its `.vernicia` folder at another path, for example a bind mount.
    LibraryFolder,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Imported {
        item: i64,
    },
    /// LIB-014: the item that has the same bytes. `None` for a file at the target name with the same bytes that has
    /// no rows (IMP-014).
    Duplicate {
        item: Option<i64>,
    },
    /// LIB-014, IMP-011: a file of an earlier import with the same sha256 in the journal waits in the library folder
    /// for the next recovery. The import checked only the size of that file, so the owner must keep the source. The
    /// counts add it to `duplicate`.
    Waits,
    /// Adopt in place: the record of this path has the bytes of the file, and its item is not in the trash (IMP-050).
    /// A file with the same bytes at another path is a [`Outcome::Duplicate`].
    Recorded,
    /// LIB-015: the item with the same capture second and a near perceptual hash. The bytes differ, so the entry has
    /// the action *Import anyway* ([`Request::import_anyway`]). The counts add it to `duplicate`.
    NearDuplicate {
        item: i64,
    },
    /// LIB-016, also when the photo is in the trash. The entry has the action *Import anyway* ([`Request::import_anyway`]).
    DeletedBefore,
    Skipped(Skip),
    Failed(String),
}

/// One source file and what the import did with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The path below the source folder.
    pub path: PathBuf,
    pub outcome: Outcome,
    /// The sidecars of the file (IMP-017), below the source folder. They have the outcome of the file: imported
    /// next to it, or left at the source.
    pub sidecars: Vec<PathBuf>,
    /// The file that the import hashed, for [`open_source`]. `None` when it hashed none, and for an imported file.
    pub file: Option<SourceFile>,
}

/// How to find a source file again: its device and inode, its size and its modification time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SourceFile {
    id: (u64, u64),
    pub size: u64,
    pub mtime_ns: i64,
}

impl SourceFile {
    fn of(st: &rustix::fs::Stat) -> Self {
        Self {
            id: fsx::file_id(st),
            size: st.st_size as u64,
            mtime_ns: fsx::mtime_ns(st),
        }
    }
}

/// Opens the file `rel` of an import again for a read, for the report (IMP-041). `source` and `source_id` are the ones of the
/// [`Request`], and `file` is the one of the [`Entry`]. It follows no symlink below the folder. [`db::Kind::Io`]: the file is
/// not there. [`db::Kind::Unsafe`]: another file is there, or it has other content. It is hostile input: only a helper
/// decodes it.
pub fn open_source(
    source: &Path,
    source_id: (u64, u64),
    rel: &Path,
    file: Option<&SourceFile>,
) -> Result<(File, SourceFile), db::Error> {
    let gone = |e: &dyn std::fmt::Display| db::Error::new(db::Kind::Io, e.to_string());
    let root = fsx::open_root(source).map_err(|e| gone(&e))?;
    let st = rustix::fs::fstat(&root).map_err(|e| gone(&e))?;
    // Another drive can be at the path now.
    if fsx::file_id(&st) != source_id {
        return Err(gone(&"another folder is at the path"));
    }
    let changed = |why: &str| db::Error::new(db::Kind::Unsafe, why);
    let st = fsx::stat_beneath(root.as_fd(), rel).map_err(|e| gone(&e))?;
    let now = SourceFile::of(&st);
    if file.is_some_and(|f| *f != now) {
        return Err(changed("the file changed after the import"));
    }
    let open = fsx::open_file(root.as_fd(), rel, Some(now.id));
    let (f, _) = open.map_err(|e| changed(&e.to_string()))?;
    Ok((f, now))
}

/// The counts of IMP-040. Their sum is the number of source files.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    pub imported: usize,
    pub duplicate: usize,
    /// Adopt in place: files that had their record before.
    pub recorded: usize,
    pub deleted_before: usize,
    pub skipped: usize,
    pub failed: usize,
    /// Files that a cancel or a stop left at the source, with no change.
    pub not_done: usize,
    /// Possible duplicates (LIB-015). Each is also in `imported`, so it is not in the sum.
    pub possible: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub entries: Vec<Entry>,
    /// Files that a cancel or a stop left at the source.
    pub not_done: Vec<PathBuf>,
    /// Why the import stopped before its end, for example a full disk (IMP-012).
    pub stopped: Option<String>,
    pub cancelled: bool,
    /// LIB-048: the new database of the library is not complete after this import ([`Db::rebuilding`]).
    pub rebuild_open: bool,
    /// Other lines for the owner, for example a source that a move could not delete.
    pub notes: Vec<String>,
    /// Possible duplicates (LIB-015, LIB-017): an imported file with no capture time, or a match with a library item
    /// with no capture time. The path below the source folder and the item that it looks like.
    pub possible: Vec<(PathBuf, i64)>,
    /// LIB-046: each burst set that this import made or gave a frame: its cover and its frame count.
    pub bursts: Vec<(i64, usize)>,
    /// LIB-047: the imported files with a damaged video part: the path below the source folder and the reason. Each is
    /// a normal photo in the library. The reason can come from the helper: show it as plain text.
    pub parts: Vec<(PathBuf, String)>,
    /// The group of the import, for the next import of the same report.
    pub group: Option<Group>,
}

impl Counts {
    fn add(&mut self, o: &Outcome) {
        match o {
            Outcome::Imported { .. } => self.imported += 1,
            Outcome::Duplicate { .. } | Outcome::NearDuplicate { .. } | Outcome::Waits => {
                self.duplicate += 1
            }
            Outcome::Recorded => self.recorded += 1,
            Outcome::DeletedBefore => self.deleted_before += 1,
            Outcome::Skipped(_) => self.skipped += 1,
            Outcome::Failed(_) => self.failed += 1,
        }
    }
}

impl Report {
    pub fn counts(&self) -> Counts {
        let mut c = Counts {
            not_done: self.not_done.len(),
            possible: self.possible.len(),
            ..Counts::default()
        };
        for e in &self.entries {
            c.add(&e.outcome);
        }
        c
    }

    /// The outcome of the source file `path`.
    pub fn outcome(&self, path: impl AsRef<Path>) -> Option<&Outcome> {
        self.entries
            .iter()
            .find(|e| e.path == path.as_ref())
            .map(|e| &e.outcome)
    }
}

/// The state of a running import.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    /// The source files found, 0 until the walk ends.
    pub total: usize,
    pub counts: Counts,
    pub finished: bool,
}

impl Progress {
    pub fn done(&self) -> usize {
        let c = self.counts;
        c.imported + c.duplicate + c.recorded + c.deleted_before + c.skipped + c.failed
    }

    pub fn left(&self) -> usize {
        self.total.saturating_sub(self.done())
    }
}

pub type Notify = Box<dyn Fn(&Progress) + Send>;

/// A running import.
pub struct Import {
    cancel: Arc<AtomicBool>,
    media: Arc<dyn Media>,
    progress: Arc<Mutex<Progress>>,
    thread: JoinHandle<Report>,
}

impl Import {
    /// The current progress. It never waits for the import: the lock only guards a copy of the numbers.
    pub fn progress(&self) -> Progress {
        *self.progress.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Stops the import (IMP-013). A probe stops at once ([`Media::stop`]). A hash or a copy that runs stops at its
    /// next unit of 256 KiB, and a file of one unit that is in a copy ends. Each file is then imported or unchanged at
    /// the source.
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
        self.media.stop();
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// Waits for the end of the import. Do not call it on the UI thread before [`Import::is_finished`] is true.
    pub fn wait(self) -> Report {
        self.thread.join().unwrap_or_else(|_| Report {
            stopped: Some("the import thread panicked".into()),
            ..Report::default()
        })
    }
}

/// Starts an import on a new thread. `notify` gets each change of the progress, on the import thread.
pub fn start(
    db: Arc<Db>,
    pool: Arc<Pool>,
    media: Arc<dyn Media>,
    req: Request,
    notify: Option<Notify>,
) -> Result<Import, Error> {
    let cancel = Arc::new(AtomicBool::new(false));
    let progress = Arc::new(Mutex::new(Progress::default()));
    let run = Run {
        db,
        pool,
        media: Arc::clone(&media),
        req,
        cancel: Arc::clone(&cancel),
        progress: Arc::clone(&progress),
        notify,
        report: Report::default(),
        total: 0,
        seq: 0,
        counts: Counts::default(),
        counted: 0,
        phashes: Phashes::default(),
        sides: HashMap::new(),
        files: HashMap::new(),
        stacks: HashMap::new(),
        stack_dirs: HashMap::new(),
        raws: HashMap::new(),
        stems: HashSet::new(),
        waiting: HashSet::new(),
        originals: HashSet::new(),
        written: HashSet::new(),
        no_stack: HashMap::new(),
        frames: Vec::new(),
    };
    let thread = std::thread::Builder::new()
        .name("import".into())
        .spawn(move || run.main())
        .map_err(|e| {
            Error::new(
                Kind::Library,
                format!("cannot start the import thread: {e}"),
            )
        })?;
    Ok(Import {
        cancel,
        media,
        progress,
        thread,
    })
}

/// LIB-048: the line for the owner about a folder of [`Db::old_temps`].
pub fn old_temps_note(dir: &Path) -> String {
    format!(
        "The folder {} can have photos of an import that did not end. They can be the only copies. Look at them before \
         you delete this folder.",
        show(dir)
    )
}

/// The probe of `file`: the inner `Err` has the reason when the file is damaged. An unsupported file gives it too: only
/// the recovery calls this for a file that the import accepted before. The outer `Err` has the reason when two probes
/// in a row were not done, and is `None` when the probe was stopped. There is no second probe when the first one takes
/// `time` or longer.
pub(crate) fn probe(
    media: &dyn Media,
    file: &File,
    name: &OsStr,
    time: Duration,
) -> Result<Result<Probe, String>, Option<String>> {
    let start = Instant::now();
    let probe = match probe_named(media, file, name) {
        Err(ProbeError::NotDone(_)) if start.elapsed() < time => probe_named(media, file, name),
        r => r,
    };
    match probe {
        Ok(p) => Ok(Ok(p)),
        Err(ProbeError::Unsupported) => Ok(Err("no decoder reads the file".into())),
        Err(ProbeError::Damaged(why)) => Ok(Err(why)),
        Err(ProbeError::NotDone(why)) => Err(Some(why)),
        // A build with the decoder ends the job later.
        Err(ProbeError::NoHeic) => Err(Some(NO_HEIC.into())),
        Err(ProbeError::Stopped) => Err(None),
    }
}

/// The probe of `file` with the name `name`. A video with no date of its own clock gets its capture time here: the
/// helper knows no name and no time zone.
fn probe_named(media: &dyn Media, file: &File, name: &OsStr) -> Result<Probe, ProbeError> {
    let mut p = media.probe(file)?;
    if let (None, Some(v)) = (p.info.capture_time, &p.info.video) {
        p.info.capture_time = date::video(v, name).map(|local| CaptureTime {
            local,
            offset: None,
        });
    }
    Ok(p)
}

/// The library folder of the files with no capture date (LIB-002).
const UNDATED: &str = "undated";

/// The library folder of a file with this probe (LIB-002): `YYYY/MM/DD` of the capture date, else `undated`.
fn layout(probe: Option<&Probe>) -> PathBuf {
    match journal::capture(probe, 0) {
        (ts, true) => {
            let (y, m, d) = civil(ts.div_euclid(86_400));
            PathBuf::from(format!("{y:04}/{m:02}/{d:02}"))
        }
        _ => PathBuf::from(UNDATED),
    }
}

/// The date of a day number since 1970-01-01, in the proleptic Gregorian calendar.
pub fn civil(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

/// True when `rel` is `<name>` or `darktable_exported/<name>` in a folder `YYYY/MM/DD` or in `undated` (IMP-050,
/// IMP-018).
fn in_layout(rel: &Path) -> bool {
    let parts: Vec<&[u8]> = rel.iter().map(OsStr::as_bytes).collect();
    let num = |b: &[u8], len: usize, lo: u32, hi: u32| {
        b.len() == len
            && b.iter().all(u8::is_ascii_digit)
            && std::str::from_utf8(b)
                .ok()
                .and_then(|s| s.parse::<u32>().ok())
                .is_some_and(|n| (lo..=hi).contains(&n))
    };
    let name = match parts.as_slice() {
        [u, name @ ..] if *u == UNDATED.as_bytes() => name,
        [y, m, d, name @ ..] if num(y, 4, 1, 9999) && num(m, 2, 1, 12) && num(d, 2, 1, 31) => name,
        _ => return false,
    };
    matches!(name, [_]) || matches!(name, [e, _] if *e == EXPORTED.as_bytes())
}

/// True when `rel` is in the layout, or when a file below the folder `rel` can be in it ([`in_layout`]).
fn can_hold_layout(rel: &Path) -> bool {
    ["", "x", "01/x", "01/01/x", "undated/x"]
        .iter()
        .any(|rest| in_layout(&rel.join(rest)))
}

/// The two extensions of a TIFF file, and then the ones of the RAW files in a TIFF container. The
/// helper decodes them, or shows the preview of `iiq` and `kdc`.
const TIFF_EXTENSIONS: [&str; 18] = [
    "tif", "tiff", "dng", "3fr", "arw", "cr2", "dcr", "erf", "iiq", "kdc", "mef", "mos", "nef",
    "nrw", "pef", "sr2", "srf", "srw",
];

/// True for the name of a RAW file in [`TIFF_EXTENSIONS`].
fn raw_extension(name: &OsStr) -> bool {
    let ext = Path::new(name).extension().map(OsStr::to_ascii_lowercase);
    ext.is_some_and(|e| TIFF_EXTENSIONS[2..].iter().any(|x| e == *x))
}

/// True for the name of a file that [`vernicia_proto::is_video`] can be true for. It gives the kind of a damaged file.
fn video_name(name: &OsStr) -> bool {
    let ext = Path::new(name).extension().map(OsStr::to_ascii_lowercase);
    ext.is_some_and(|e| {
        ["mp4", "m4v", "mov", "qt", "3gp", "3g2"]
            .iter()
            .any(|x| e == *x)
    })
}

/// The kind of a file by the extension of its name, for a file that nothing reads: the trash shows each picture and each
/// video. The import takes a file by its content ([`looks_supported`]) and knows fewer formats, so a file with a kind here
/// can have no thumbnail and no import.
pub fn kind_by_name(name: &OsStr) -> Option<MediaKind> {
    const PHOTO: [&str; 21] = [
        "jpg", "jpeg", "jpe", "jfif", "png", "gif", "bmp", "webp", "heic", "heif", "hif", "avif",
        "jxl", "cr3", "crw", "raf", "orf", "rw2", "rwl", "mrw", "x3f",
    ];
    const VIDEO: [&str; 10] = [
        "mkv", "webm", "avi", "mts", "m2ts", "mpg", "mpeg", "wmv", "flv", "ogv",
    ];
    let ext = Path::new(name).extension()?.to_ascii_lowercase();
    if video_name(name) || VIDEO.iter().any(|x| ext == *x) {
        return Some(MediaKind::Video);
    }
    let photo = PHOTO.iter().chain(&TIFF_EXTENSIONS).any(|x| ext == *x);
    photo.then_some(MediaKind::Photo)
}

/// True for the start of a Matroska, WebM or AVI file: the helper has no reader for them.
fn later_video(file: &File) -> bool {
    use std::os::unix::fs::FileExt;
    let mut head = [0u8; 12];
    let n = file.read_at(&mut head, 0).unwrap_or(0);
    head[..n].starts_with(b"\x1a\x45\xdf\xa3")
        || head[..n].starts_with(b"RIFF") && head[8..] == *b"AVI "
}

/// True when `file` with the name `name` starts as a file of a format that the import helper decodes. The probe of the
/// helper decides later whether the import takes the file. A RAW file can start as a TIFF file: its name tells it.
pub fn looks_supported(file: &File, name: &OsStr) -> bool {
    use std::os::unix::fs::FileExt;
    let mut head = [0u8; 12];
    let n = file.read_at(&mut head, 0).unwrap_or(0);
    let is = |magic: &[u8]| head[..n].starts_with(magic);
    let ext = Path::new(name).extension().map(OsStr::to_ascii_lowercase);
    is(b"\xff\xd8\xff")
        || is(b"\x89PNG\r\n\x1a\n")
        || is(b"GIF8")
        || is(b"BM")
        || is(b"RIFF") && head[8..] == *b"WEBP"
        || vernicia_proto::is_heif(&head[..n])
        || vernicia_proto::is_video(&head[..n])
        || (is(b"II*\0") || is(b"MM\0*"))
            && ext.is_some_and(|e| TIFF_EXTENSIONS.iter().any(|x| e == *x))
}

/// True when the folder `library` has a file in the layout ([`in_layout`]) that is not hidden and that
/// [`looks_supported`]. It reads only the folders of the layout, up to the first such file, and follows no symlink. Also
/// true for a folder of the layout that cannot be read: the adopt then puts it into its report.
pub(crate) fn holds_layout(library: &Path) -> bool {
    fn supported(path: &Path, name: &OsStr) -> bool {
        use rustix::fs::OFlags;
        let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
        rustix::fs::open(path, flags, rustix::fs::Mode::empty())
            .is_ok_and(|fd| looks_supported(&File::from(fd), name))
    }
    fn below(library: &Path, rel: &Path) -> bool {
        let dir = match std::fs::read_dir(library.join(rel)) {
            Ok(dir) => dir,
            Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
        };
        dir.flatten().any(|e| {
            let name = e.file_name();
            let rel = rel.join(&name);
            !name.as_bytes().starts_with(b".")
                && can_hold_layout(&rel)
                && e.file_type().is_ok_and(|t| {
                    t.is_file() && in_layout(&rel) && supported(&e.path(), &name)
                        || t.is_dir() && below(library, &rel)
                })
        })
    }
    below(library, Path::new(""))
}

/// Runs `f` for each item as a pool job of class `Import`, and gives the results in the order of the items. A job
/// that panicked gives `None`.
fn par<T: Send + 'static, R: Send + 'static>(
    pool: &Pool,
    items: Vec<T>,
    f: impl Fn(T) -> R + Send + Sync + 'static,
) -> Vec<Option<R>> {
    let f = Arc::new(f);
    let (tx, rx) = mpsc::channel();
    let n = items.len();
    for (i, item) in items.into_iter().enumerate() {
        let (tx, f) = (tx.clone(), Arc::clone(&f));
        pool.submit(Class::Import, move || {
            let _ = tx.send((i, f(item)));
        });
    }
    drop(tx);
    let mut out: Vec<Option<R>> = (0..n).map(|_| None).collect();
    for (i, r) in rx {
        out[i] = Some(r);
    }
    out
}

/// A sidecar after stage 1: its path below the source folder, the open file, its status and its sha256.
struct Side {
    rel: PathBuf,
    file: File,
    st: rustix::fs::Stat,
    sha: [u8; 32],
    /// The bytes that the hash read.
    size: u64,
}

/// IMP-018: the stack of an edited version or an export. The item, and the library folder of its original.
#[derive(Clone)]
struct Stack {
    item: i64,
    dir: Option<PathBuf>,
    export: bool,
    /// LIB-050: the file is the RAW file or the JPEG of the photo `item`.
    pair: bool,
    /// LIB-050: the stem of the library name of the other file, when LIB-013 gave it a number. This file gets the same
    /// one.
    stem: Option<Vec<u8>>,
}

/// A source file after stage 1.
struct Prepared {
    rel: PathBuf,
    file: File,
    st: rustix::fs::Stat,
    sha: [u8; 32],
    /// The bytes that the hash read.
    size: u64,
    sides: Vec<Side>,
    stack: Option<Stack>,
    /// [`Unit::jpeg`].
    jpeg: Option<PathBuf>,
}

/// The temp file of a sidecar: its name, its journal row and its open copy with the device and inode.
struct SideCopy {
    temp: String,
    op: Option<i64>,
    copy: Option<(File, (u64, u64))>,
}

/// A file after stage 3.
struct Copied {
    p: Prepared,
    op: Option<i64>,
    temp: String,
    probe: Result<Probe, String>,
    /// The open temp file and its device and inode. `None` in adopt mode.
    copy: Option<(File, (u64, u64))>,
    /// One for each of `p.sides`.
    sides: Vec<SideCopy>,
}

enum CopyResult {
    Done(Box<Copied>),
    Skip(Prepared, Skip),
    Fail(Prepared, String),
    /// The disk is full: the import stops (IMP-012).
    Full(Prepared, String),
    Cancelled(Prepared),
}

/// A sidecar at its library path: the path, the journal row, the open copy and the index in `Prepared::sides`.
struct PlacedSide {
    rel: Vec<u8>,
    op: Option<i64>,
    copy: Option<(File, (u64, u64))>,
    index: usize,
}

/// A file with its library path, ready for its rows. The open checked copy at the path, with its device and inode
/// (`None` in adopt mode), stays open until stage 7 ends: an open inode is not freed, so its number cannot go to
/// another file, and the identity check of stage 7 stays valid.
struct Placed {
    p: Prepared,
    probe: Result<Probe, String>,
    rel: Vec<u8>,
    op: Option<i64>,
    copy: Option<(File, (u64, u64))>,
    sides: Vec<PlacedSide>,
    /// A sidecar could not get its library name: the move keeps each source of the file.
    keep_source: bool,
}

/// The library folders of the batch, kept open.
type Dirs = HashMap<PathBuf, OwnedFd>;

struct Run {
    db: Arc<Db>,
    pool: Arc<Pool>,
    media: Arc<dyn Media>,
    req: Request,
    cancel: Arc<AtomicBool>,
    progress: Arc<Mutex<Progress>>,
    notify: Option<Notify>,
    report: Report,
    total: usize,
    /// The number of the last temp name.
    seq: u64,
    /// The counts of `report.entries[..counted]`, so that each publish counts only the new entries.
    counts: Counts,
    counted: usize,
    phashes: Phashes,
    /// The sidecars of each source file, for its entry.
    sides: HashMap<PathBuf, Vec<PathBuf>>,
    /// The source files that the import hashed and that have no entry yet.
    files: HashMap<PathBuf, SourceFile>,
    /// IMP-018: the item of each original of this import that a version names, and the library folder of its file
    /// when known.
    stacks: HashMap<PathBuf, (i64, Option<PathBuf>)>,
    /// IMP-018: the library folder of the original of each stack item that the import read from the database.
    stack_dirs: HashMap<i64, Option<PathBuf>>,
    /// LIB-050: the library items of the RAW files beside each JPEG of this import, by the path of the JPEG.
    /// A JPEG with a file beside it that is not in the library has an empty list.
    raws: HashMap<PathBuf, Vec<i64>>,
    /// LIB-050: the stem of each file of this import that is not a version or a video, and true for the name of a JPEG.
    stems: HashSet<(Vec<u8>, bool)>,
    /// The originals that a version of this import names, and each JPEG with a file that can be its RAW file.
    originals: HashSet<PathBuf>,
    /// The files that stay at the source because a program writes them or a file that belongs to them. For a file beside a JPEG,
    /// also the JPEG.
    written: HashSet<PathBuf>,
    /// IMP-018: why an original that a version names has no stack, for the note of the version.
    no_stack: HashMap<PathBuf, String>,
    /// The files of other open jobs that wait for the next recovery ([`journal::waiting`]). Empty for an adopt.
    waiting: HashSet<[u8; 32]>,
    /// LIB-046: the items of the originals that this import added, and the items with the same bytes as a source
    /// file. The end of the import groups them into bursts.
    frames: Vec<i64>,
}

/// The result of [`Run::check_source`]: for adopt the path of the source folder below the library folder, the device
/// and inode of the library folder and of `.vernicia`, and the guard of the walk.
type SourceCheck = (Option<PathBuf>, [(u64, u64); 2], fsx::Guard);

/// The open folders of one import.
struct Fds {
    lib: OwnedFd,
    src: Arc<OwnedFd>,
    tmp: Option<Arc<OwnedFd>>,
    /// Adopt: the path of the source folder below the library folder.
    base: Option<PathBuf>,
    job: Option<i64>,
}

/// Removes the temp files of a copied file and its sidecars.
fn drop_temps(tmp: Option<&Arc<OwnedFd>>, c: &Copied) {
    if let Some(tmp) = tmp {
        for t in std::iter::once(&c.temp).chain(c.sides.iter().map(|s| &s.temp)) {
            let _ = rustix::fs::unlinkat(tmp.as_fd(), t.as_str(), AtFlags::empty());
        }
    }
}

impl Run {
    fn main(mut self) -> Report {
        if let Err(e) = self.run() {
            self.report.stopped = Some(e);
        }
        self.report.rebuild_open = self.db.rebuilding();
        self.publish(true);
        self.report
    }

    fn publish(&mut self, finished: bool) {
        for e in &self.report.entries[self.counted..] {
            self.counts.add(&e.outcome);
        }
        self.counted = self.report.entries.len();
        let p = Progress {
            total: self.total,
            counts: Counts {
                not_done: self.report.not_done.len(),
                possible: self.report.possible.len(),
                ..self.counts
            },
            finished,
        };
        *self.progress.lock().unwrap_or_else(|e| e.into_inner()) = p;
        if let Some(n) = &self.notify {
            n(&p);
        }
    }

    fn entry(&mut self, path: PathBuf, outcome: Outcome) {
        let sidecars = self.sides.get(&path).cloned().unwrap_or_default();
        let file = self.files.remove(&path);
        let file = file.filter(|_| !matches!(outcome, Outcome::Imported { .. }));
        self.report.entries.push(Entry {
            path,
            outcome,
            sidecars,
            file,
        });
    }

    /// The checks of the source folder against the library folder and `.vernicia`, by path, by the device and inode
    /// of each folder up through `..`, and by the place in the file system (a bind mount of a folder in the library).
    /// Gives the path of the source folder below the library folder for adopt, and the guard of the walk.
    fn check_source(
        &self,
        lib_fd: std::os::fd::BorrowedFd<'_>,
        src_fd: std::os::fd::BorrowedFd<'_>,
    ) -> Result<SourceCheck, String> {
        let lib = self.db.library().to_owned();
        let source = &self.req.source;
        let err = |e: &dyn std::fmt::Display| format!("{}: {e}", show(source));
        // The path of the open folder, with no symlink: a later change of the path does not change it.
        let canon = std::fs::read_link(format!("/proc/self/fd/{}", src_fd.as_raw_fd()))
            .map_err(|e| err(&e))?;
        let dotv = fsx::open_dotv(lib_fd, &self.db).map_err(|e| e.to_string())?;
        // The library folder and `.vernicia` by device and inode: a bind mount gives them another path.
        let id = |fd: std::os::fd::BorrowedFd<'_>| {
            rustix::fs::fstat(fd)
                .map(|st| fsx::file_id(&st))
                .map_err(|e| err(&e))
        };
        let lib_ids = [id(lib_fd)?, id(dotv.as_fd())?];
        let under = |dir: std::os::fd::BorrowedFd<'_>, ids: &[(u64, u64)]| {
            fsx::under(dir, ids).map_err(|e| err(&e))
        };
        // A bind mount of a folder in the library has no `..` into the library: its place in the file system has.
        let mounts = fsx::Mounts::read().map_err(|e| err(&e))?;
        let place = |fd| mounts.place(fd).map_err(|e| err(&e));
        let (src_place, lib_place, dotv_place) =
            (place(src_fd)?, place(lib_fd)?, place(dotv.as_fd())?);
        // The import reads one file of a trash, and the id of the folder is the check.
        if self.req.trashed.is_some() {
            let guard = fsx::Guard {
                mounts,
                lib: lib_place,
                dotv: dotv_place,
            };
            return Ok((None, lib_ids, guard));
        }
        if canon.starts_with(lib.join(db::DIR))
            || under(src_fd, &lib_ids[1..])?
            || src_place.within(&dotv_place)
        {
            return Err(err(
                &"the source folder is in the database folder of the library",
            ));
        }
        let base = match self.req.mode {
            Mode::Adopt => Some(
                canon
                    .strip_prefix(&lib)
                    .map_err(|_| {
                        format!(
                            "{} is not in the library folder, so vernicia cannot add its files where they are",
                            show(source)
                        )
                    })?
                    .to_owned(),
            ),
            _ if canon.starts_with(&lib)
                || under(src_fd, &lib_ids[..1])?
                || src_place.within(&lib_place) =>
            {
                return Err(err(&format!(
                    "the source folder is in the library folder {}, so vernicia cannot copy or move its files. \
                         Choose only this folder, at its path in the library folder, to add its files where they are",
                    show(&lib)
                )));
            }
            // A move of a folder that holds the library would delete the files of the library. A request with `only`
            // reads no folder below the files of `only`, so it can have such a source folder.
            _ if self.req.only.is_none()
                && (lib.starts_with(&canon)
                    || under(lib_fd, &[id(src_fd)?])?
                    || lib_place.within(&src_place)) =>
            {
                return Err(err(&"the source folder holds the library"));
            }
            _ => None,
        };
        let guard = fsx::Guard {
            mounts,
            lib: lib_place,
            dotv: dotv_place,
        };
        Ok((base, lib_ids, guard))
    }

    fn run(&mut self) -> Result<(), String> {
        let lib = self.db.library().to_owned();
        let lib_fd =
            fsx::open_root(&lib).map_err(|e| format!("the library folder {}: {e}", show(&lib)))?;
        let source = &self.req.source.clone();
        let src_fd = fsx::open_root(source)
            .map_err(|e| format!("the source folder {}: {e}", show(source)))?;
        // The inode number of a folder that did not change can also be another one (FAT, FUSE), and the read of the
        // id can have failed. The text is true in each case.
        if rustix::fs::fstat(&src_fd).map(|st| fsx::file_id(&st)) != Ok(self.req.source_id) {
            return Err(format!(
                "vernicia cannot confirm that {} is still the folder that you chose. Choose the folder again",
                show(source)
            ));
        }
        let (base, lib_ids, mut guard) = self.check_source(lib_fd.as_fd(), src_fd.as_fd())?;
        let tmp = Arc::new(fsx::tmp_dir(lib_fd.as_fd(), &self.db).map_err(|e| e.to_string())?);
        // Shared: the recovery at the open of the library does not run while an import holds it. Each import ends
        // through the recovery of its own job, so two imports do not disturb each other. Adopt in place takes
        // the lock too: the recovery can write the rows of a file that the adopt finds.
        let _lock = match db::dir_lock_as(
            &tmp,
            journal::LOCK_WAIT,
            rustix::fs::FlockOperation::NonBlockingLockShared,
        ) {
            Err(rustix::io::Errno::WOULDBLOCK) => {
                return Err(
                    "another vernicia window or process works with this library now. Try again"
                        .into(),
                );
            }
            // A file system with no flock: the import runs without the lock.
            lock => lock.ok(),
        };
        // A lock of pictures that waits for its recovery. An import could add a version to its item.
        let waits: bool = self
            .db
            .reader()
            .map_err(|e| e.to_string())?
            .query_row("SELECT EXISTS (SELECT 1 FROM vault_op)", [], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        if waits {
            return Err("vernicia did not end its last work on a picture. Open the library again, and then import".into());
        }
        // Adopt in place makes no copy.
        let tmp = (self.req.mode != Mode::Adopt).then_some(tmp);
        self.phashes = self
            .db
            .reader()
            .map_err(|e| e.to_string())
            .and_then(|r| Phashes::load(&r).map_err(|e| e.to_string()))?;
        // The pictures of a lost database are not new.
        let pictures = self.req.group.filter(|_| !self.db.rebuilding());
        self.report.group = pictures;
        // The last step that can stop the import before the walk: after the walk, each file goes into the report.
        let job = match tmp {
            Some(_) => {
                let src = source.as_os_str().as_bytes().to_vec();
                let mode = if self.req.mode == Mode::Move {
                    "move"
                } else {
                    "copy"
                };
                Some(
                    journal::call(&self.db, move |c| {
                        journal::insert_job(c, src, mode, pictures)
                    })
                    .map_err(|e| e.to_string())?,
                )
            }
            None => None,
        };
        if let Some(job) = job {
            let r = self.db.reader().map_err(|e| e.to_string())?;
            self.waiting = journal::waiting(&r, lib_fd.as_fd(), job).map_err(|e| e.to_string())?;
        }
        // With `only`, the walk reads only the entries near these files: a dropped file in a large folder does not
        // walk that folder.
        let near = self.req.only.as_deref().map(group::near);
        // Such a walk refuses each folder in the library. `lib_ids[0]` is the library folder and `lib_ids[1]` is
        // `.vernicia`. Adopt in place refuses `.vernicia` only.
        let mut refused = &lib_ids[..];
        if base.is_some() && near.is_some() {
            refused = &lib_ids[1..];
            guard.lib = guard.dotv.clone();
        }
        let mut walk = match (&self.req.trashed, &self.req.only) {
            (Some(_), Some(only)) => fsx::one(src_fd.as_fd(), &only[0]),
            _ => fsx::walk(src_fd.as_fd(), near.as_ref(), refused, &guard, &self.cancel),
        };
        // A cancel stopped the walk: no file of the part that it read goes into the report.
        if self.cancel.load(Ordering::Relaxed) {
            walk = fsx::Walk::default();
        }
        let wanted = |rel: &Path| {
            self.req
                .only
                .as_ref()
                .is_none_or(|o| o.iter().any(|p| p == rel))
        };
        let grouped = group(walk.files);
        let mut entries = Vec::new();
        let mut queue = VecDeque::new();
        let mut versions = VecDeque::new();
        // The adopt of the whole library folder sees the folder of the library itself: that is no news.
        let own = |rel: &Path| {
            base.as_ref()
                .is_some_and(|b| b.join(rel) == Path::new(db::DIR))
        };
        for (rel, skip) in walk.skipped.into_iter().chain(grouped.skipped) {
            if wanted(&rel) && !own(&rel) {
                entries.push((rel, Outcome::Skipped(skip)));
            }
        }
        for rel in grouped.no_original.iter().filter(|r| wanted(r)) {
            self.report.notes.push(format!(
                "{}: an edited version or an export with no original; it imports as its own photo",
                show(rel)
            ));
        }
        // LIB-050: the files that wait for their JPEG, by the path of the JPEG.
        let mut raws: BTreeMap<PathBuf, Vec<Unit>> = BTreeMap::new();
        for u in grouped.units {
            if !wanted(&u.f.rel) {
                continue;
            }
            if !u.sides.is_empty() {
                self.sides.insert(
                    u.f.rel.clone(),
                    u.sides.iter().map(|s| s.rel.clone()).collect(),
                );
            }
            if base.as_ref().is_some_and(|b| !in_layout(&b.join(&u.f.rel))) {
                entries.push((u.f.rel, Outcome::Skipped(Skip::OutsideLayout)));
            } else if let Some((o, _)) = &u.of {
                self.originals.insert(o.clone());
                versions.push_back(u);
            } else {
                let name = self.req.name_of(&u.f.rel);
                let stem = group::stem_ext(name.as_bytes()).0.to_vec();
                if !video_name(name) {
                    self.stems.insert((stem, group::is_jpeg_name(name)));
                }
                if let Some(j) = &u.jpeg {
                    self.originals.insert(j.clone());
                    self.raws.entry(j.clone()).or_default();
                    raws.entry(j.clone()).or_default().push(u);
                } else {
                    queue.push_back(u);
                }
            }
        }
        // An adopt can find a pair by a number in one of the names. The pairs with equal names go before it, so each other
        // file goes after the JPEG files and the files beside them.
        if self.req.mode == Mode::Adopt {
            let jpeg = |u: &Unit| group::is_jpeg_name(fsx::split(&u.f.rel).1);
            queue.make_contiguous().sort_by_key(|u| !jpeg(u));
        }
        // Each such file goes directly after its JPEG, so a stop leaves few photos with only one of their files.
        for u in std::mem::take(&mut queue) {
            let rel = u.f.rel.clone();
            queue.push_back(u);
            queue.extend(raws.remove(&rel).unwrap_or_default());
        }
        queue.extend(raws.into_values().flatten());
        self.total = entries.len() + queue.len() + versions.len();
        for (p, o) in entries {
            self.entry(p, o);
        }
        if self.phashes.missing > 0 {
            self.report
                .notes
                .push(dedupe::not_compared(self.phashes.missing));
        }
        self.publish(false);
        let fds = Fds {
            lib: lib_fd,
            src: Arc::new(src_fd),
            tmp,
            base,
            job,
        };
        let mut later = Vec::new();
        // The versions go after each other file: then the item of each stack is known (IMP-018).
        let mut result = self.drain(&fds, &mut queue, &mut later);
        if result.is_ok() {
            result = self.drain(&fds, &mut versions, &mut later);
        }
        if self.cancel.load(Ordering::Relaxed) {
            self.report.cancelled = true;
        }
        self.report
            .not_done
            .extend(queue.into_iter().chain(versions).map(|u| u.f.rel));
        self.report
            .not_done
            .extend(later.into_iter().map(|p| p.rel));
        // The end of the job goes through the recovery: after a stop it finishes or undoes each journal row, and it
        // removes each temp file. A failure leaves the job open for the recovery at the next open.
        // The bursts go before the end of the job: after a crash before them, the job is open, and the recovery
        // groups the items of its journal rows.
        self.write_bursts();
        if let Some(job) = fds.job {
            self.end_job(job);
        }
        if result.is_ok() {
            self.end_rebuild(&fds);
        }
        result
    }

    /// LIB-048: an adopt of the whole library folder that read each file ends the rebuild of a lost database. A file
    /// that failed or that no decoder reads is in the report, and it does not keep the rebuild open. But when no file
    /// has an item, the cause can be the helper or the drive. Then such files keep it open, so that no empty library
    /// looks complete. A folder or file of the layout that cannot be read always keeps it open: the photos below it are
    /// not known. One that cannot be in the layout, for example `lost+found`, is only in the report. A file for which
    /// the helper gave no answer also always keeps it open: it can be a good photo. So does a HEIC photo in a build without
    /// the decoder.
    /// The list of these paths goes next to the mark, and the owner can open the library without them
    /// ([`db::How::Finish`]).
    fn end_rebuild(&mut self, fds: &Fds) {
        let whole = fds.base.as_deref() == Some(Path::new("")) && self.req.only.is_none();
        let c = self.report.counts();
        if !whole || !self.db.rebuilding() || self.report.cancelled || c.not_done > 0 {
            return;
        }
        // A file that changed has a record, so it has an item.
        let changed = |e: &Entry| e.outcome == Outcome::Skipped(Skip::Changed);
        let no_item =
            c.imported + c.duplicate + c.recorded == 0 && !self.report.entries.iter().any(changed);
        let keeps = |e: &Entry| match &e.outcome {
            Outcome::Skipped(Skip::Unreadable(_)) => can_hold_layout(&e.path),
            Outcome::Skipped(Skip::NoAnswer | Skip::NoHeic) => true,
            Outcome::Failed(_) | Outcome::Skipped(Skip::Unsupported | Skip::LaterVideo) => no_item,
            _ => false,
        };
        let unread = self.report.entries.iter().filter(|e| keeps(e));
        let unread: Vec<String> = unread.map(|e| show(&e.path)).collect();
        if !unread.is_empty() {
            if let Err(e) = self.db.keep_rebuild(&unread) {
                let why = format!("the list of the files that vernicia could not read: {e}");
                self.report.notes.push(why);
            }
            return;
        }
        match self.db.end_rebuild() {
            Ok(temps) => {
                let notes = temps.iter().map(|p| old_temps_note(p));
                self.report.notes.extend(notes);
            }
            Err(e) => self
                .report
                .notes
                .push(format!("the new database is not marked as complete: {e}")),
        }
    }

    /// LIB-046: groups the items of [`Run::frames`] and their library frames into bursts, in one transaction
    /// ([`journal::bursts`]). A failure leaves the items as they are: a new import of the same folder finds each file
    /// as a duplicate and groups the items then.
    fn write_bursts(&mut self) {
        failpoint!("import-before-bursts");
        let items = std::mem::take(&mut self.frames);
        if items.is_empty() {
            return;
        }
        match journal::call(&self.db, move |c| journal::bursts(c, items)) {
            Ok(sets) => self.report.bursts = sets,
            Err(e) => self.report.notes.push(format!(
                "the burst pictures of this import are not grouped: {e}; a new import of the same folder groups them"
            )),
        }
    }

    /// Runs the batches of `queue` until it and `later` are empty, a cancel, or a stop.
    fn drain(
        &mut self,
        fds: &Fds,
        queue: &mut VecDeque<Unit>,
        later: &mut Vec<Prepared>,
    ) -> Result<(), String> {
        loop {
            if self.cancel.load(Ordering::Relaxed) {
                self.report.cancelled = true;
                return Ok(());
            }
            if queue.is_empty() && later.is_empty() {
                return Ok(());
            }
            let mut batch = std::mem::take(later);
            // LIB-050: the item of a JPEG is known after its batch, so the files beside it wait for the next one. They
            // get their hash now: the JPEG must know a RAW file that is in the library already.
            let mut now: HashSet<PathBuf> = batch.iter().map(|p| p.rel.clone()).collect();
            let waits =
                |j: &Option<PathBuf>, now: &HashSet<_>| j.as_ref().is_some_and(|j| now.contains(j));
            later.extend(batch.extract_if(.., |p| waits(&p.jpeg, &now)));
            let (mut units, mut beside) = (Vec::new(), Vec::new());
            while let Some(u) = queue.pop_front() {
                let wait = waits(&u.jpeg, &now);
                if wait && beside.len() < BATCH {
                    beside.push(u);
                } else if !wait && batch.len() + units.len() < BATCH {
                    now.insert(u.f.rel.clone());
                    units.push(u);
                } else {
                    queue.push_front(u);
                    break;
                }
            }
            batch.extend(self.prepare(fds, units));
            let mut beside = self.prepare(fds, beside);
            self.leave_written(&mut batch);
            self.leave_written(&mut beside);
            let found = self.find_raws(&beside);
            later.extend(beside);
            if let Err(e) = found {
                later.extend(batch);
                return Err(e);
            }
            let rels: Vec<PathBuf> = batch.iter().map(|p| p.rel.clone()).collect();
            let mark = (self.report.entries.len(), self.report.not_done.len());
            let r = self.batch(fds, batch, later);
            if r.is_err() {
                self.account(rels, mark, later);
            }
            self.publish(false);
            r?;
        }
    }

    /// The recovery of the journal rows of `job`, and its notes in the report.
    fn end_job(&mut self, job: i64) {
        match journal::recover_job(&self.db, &*self.media, Some(job)) {
            Ok(r) => {
                if r.refused > 0 {
                    self.report.notes.push(format!(
                        "{} journal rows of this import were refused",
                        r.refused
                    ));
                }
                if r.waiting > 0 {
                    self.report.notes.push(format!(
                        "{} journal rows of this import wait for the next open of the library: {}",
                        r.waiting, r.waiting_why
                    ));
                }
                for p in r.unrecorded {
                    self.report.notes.push(format!(
                        "{}: a file in the library that the import did not record",
                        show(&p)
                    ));
                }
                if r.unrecorded_more > 0 {
                    self.report.notes.push(format!(
                        "{} more files in the library that the import did not record",
                        r.unrecorded_more
                    ));
                }
                for (p, why) in r.parts {
                    self.report.notes.push(format!(
                        "{}: in the library as a normal photo. Its video part is damaged: {why}.",
                        show(&p)
                    ));
                }
                if r.parts_more > 0 {
                    self.report.notes.push(format!(
                        "{} more photos in the library with a damaged video part",
                        r.parts_more
                    ));
                }
            }
            Err(e) => self.report.notes.push(format!(
                "the import journal stays open, the next start finishes it: {e}"
            )),
        }
    }

    /// After a batch stopped with an error: each file of the batch `rels` that has no entry since `mark` and is not in
    /// `later` goes into `not_done`, so that the counts add up (IMP-040).
    fn account(&mut self, rels: Vec<PathBuf>, mark: (usize, usize), later: &[Prepared]) {
        let seen: HashSet<&Path> = self.report.entries[mark.0..]
            .iter()
            .map(|e| e.path.as_path())
            .chain(self.report.not_done[mark.1..].iter().map(PathBuf::as_path))
            .chain(later.iter().map(|p| p.rel.as_path()))
            .collect();
        let missing: Vec<PathBuf> = rels
            .into_iter()
            .filter(|r| !seen.contains(r.as_path()))
            .collect();
        self.report.not_done.extend(missing);
    }

    /// IMP-018: the stack of the original `rel`: its item, and the library folder of its file. `None` when the
    /// original has no item, for example because it failed.
    fn stack_of(&mut self, rel: &Path, export: bool) -> Option<Stack> {
        let (item, dir) = self.stacks.get(rel)?.clone();
        let dir = dir.or_else(|| self.stack_dir(item));
        Some(Stack {
            item,
            dir,
            export,
            pair: false,
            stem: None,
        })
    }

    /// LIB-050: keeps the library item of each file of `beside` that is in the library already, for its JPEG.
    fn find_raws(&mut self, beside: &[Prepared]) -> Result<(), String> {
        if beside.is_empty() {
            return Ok(());
        }
        let reader = self.db.reader().map_err(|e| e.to_string())?;
        for p in beside {
            let item = journal::item_of(&reader, &p.sha).map_err(|e| e.to_string())?;
            if let (Some(item), Some(jpeg)) = (item, &p.jpeg) {
                self.raws.entry(jpeg.clone()).or_default().push(item);
            }
        }
        Ok(())
    }

    /// LIB-050: the stack that the file `p` joins, when it and the original of a photo are the RAW file and the JPEG of
    /// one shot. Both have the capture second `ts`, and they do not name two cameras. In one source folder, the names
    /// tell the pair ([`Unit::jpeg`]). For another photo of the library, the perceptual hashes must be near, and the
    /// stems must be equal. A photo in the trash gets no file. Adopt in place moves no file, so there the two must be in
    /// one folder.
    ///
    /// The library can also give a number to a name (LIB-013). A file joins such a photo only when exactly one photo
    /// fits, the two files are not of one burst, and no other file or photo can be its partner: see `alone` and `exact`.
    /// Else a file could go into the stack of another frame, for example `F1.dng` to `F1-1.jpg`.
    fn pair(
        &self,
        reader: &rusqlite::Connection,
        base: Option<&Path>,
        p: &Prepared,
        probe: &Probe,
        ts: i64,
    ) -> Result<Option<Stack>, String> {
        let (name, raw) = (self.req.name_of(&p.rel), probe.format == RAW);
        // A video can have the name of a JPEG.
        if raw == group::is_jpeg_name(name) || probe.kind == MediaKind::Video {
            return Ok(None);
        }
        let stem = group::stem_ext(name.as_bytes()).0;
        let beside: Vec<i64> = match &p.jpeg {
            Some(j) => self.stacks.get(j).map(|s| s.0).into_iter().collect(),
            None => self.raws.get(&p.rel).cloned().unwrap_or_default(),
        };
        let frame = Frame::of(Some(probe));
        let near = (probe.phash).map_or(Vec::new(), |ph| self.phashes.shots(ts, ph, &frame, raw));
        let camera = [&probe.info.make, &probe.info.model].map(|t| t.as_deref().unwrap_or(""));
        // The file has no partner with its name in this import. An adopt sees each photo, also of other days, so there only
        // the folder counts. A JPEG beside the file with another capture second is not its partner.
        let mut alone = match (base, &p.jpeg) {
            (None, _) => !self.stems.contains(&(stem.to_vec(), raw)),
            (Some(_), None) => !self.raws.contains_key(&p.rel),
            (Some(_), Some(_)) => false,
        };
        let mut exact = false;
        let mut numbered = Vec::new();
        for (item, named, one) in (beside.into_iter().map(|item| (item, true, true)))
            .chain(near.into_iter().map(|(item, one)| (item, false, one)))
        {
            let Some(other) =
                journal::partner(reader, item, name, raw).map_err(|e| e.to_string())?
            else {
                continue;
            };
            let (dir, file) = fsx::split(&other.path);
            let its = group::stem_ext(file.as_bytes()).0;
            if other.ts != Some(ts) {
                alone |= named && raw && base.is_some();
                continue;
            }
            exact |= its == stem;
            if !other.fits
                || other.trashed
                || group::other_camera(camera, other.camera.each_ref().map(String::as_str))
                || base.is_some_and(|b| fsx::split(&b.join(&p.rel)).0 != dir)
            {
                continue;
            }
            let stack = Stack {
                item,
                dir: Some(dir.to_owned()),
                export: false,
                pair: true,
                stem: group::is_numbered(its, stem).then(|| its.to_owned()),
            };
            if named || its == stem {
                return Ok(Some(stack));
            }
            // In a copy, only the library gives numbers. In an adopt, each of the two names is in the library.
            if one
                && (group::is_numbered(its, stem)
                    || base.is_some() && group::is_numbered(stem, its))
            {
                numbered.push(stack);
            }
        }
        let stack = numbered.pop();
        Ok(stack.filter(|_| numbered.is_empty() && alone && !exact))
    }

    /// IMP-018: the library folder of the original of `item`, read one time for each import. For an original that was
    /// a duplicate of a library item. B7: a path from the database. SQL loads it only when it has at most
    /// [`fsx::DB_PATH_MAX`] bytes.
    fn stack_dir(&mut self, item: i64) -> Option<PathBuf> {
        if let Some(dir) = self.stack_dirs.get(&item) {
            return dir.clone();
        }
        let dir = self.db.reader().ok().and_then(|r| {
            let path: Option<Vec<u8>> = r
                .query_row(
                    "SELECT CASE WHEN length(f.rel_path) <= ?2 THEN f.rel_path END \
                     FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1 AND v.seq = 0",
                    rusqlite::params![item, fsx::DB_PATH_MAX as i64],
                    |r| r.get(0),
                )
                .ok()?;
            fsx::db_rel(&path?).map(|p| fsx::split(p).0.to_owned())
        });
        self.stack_dirs.insert(item, dir.clone());
        dir
    }

    /// LIB-050: takes each file out of `files` whose partner a program still writes. The two files of a pair go into the library
    /// together, because a file that comes alone can become a photo of its own.
    fn leave_written(&mut self, files: &mut Vec<Prepared>) {
        let written = &self.written;
        let open = |p: &mut Prepared| {
            written.contains(&p.rel) || p.jpeg.as_ref().is_some_and(|j| written.contains(j))
        };
        for p in files.extract_if(.., open).collect::<Vec<_>>() {
            self.leave(p.rel);
        }
    }

    /// The file `rel` is not ready: it stays at the source.
    fn leave(&mut self, rel: PathBuf) {
        self.written.insert(rel.clone());
        self.entry(rel, Outcome::Skipped(Skip::Open));
    }

    /// Stage 1: opens each file and its sidecars again (each must be the file of the walk) and hashes them.
    fn prepare(&mut self, fds: &Fds, mut units: Vec<Unit>) -> Vec<Prepared> {
        let (src, cancel) = (Arc::clone(&fds.src), Arc::clone(&self.cancel));
        // An adopt copies and deletes no file, and a later scan finds the change.
        let copies = fds.tmp.is_some();
        // IMP-018: a version whose original waits for its writer waits too.
        let waits = |u: &mut Unit| u.of.as_ref().is_some_and(|(o, _)| self.written.contains(o));
        let left: Vec<Unit> = units.extract_if(.., waits).collect();
        left.into_iter().for_each(|u| self.leave(u.f.rel));
        let rels: Vec<(PathBuf, Option<PathBuf>)> = (units.iter())
            .map(|u| (u.f.rel.clone(), u.jpeg.clone()))
            .collect();
        let mut stacks = Vec::with_capacity(units.len());
        for u in &units {
            let stack = u.of.as_ref().and_then(|(o, e)| self.stack_of(o, *e));
            if let (Some((o, _)), None) = (&u.of, &stack) {
                let why = self
                    .no_stack
                    .get(o)
                    .map_or("its original was not imported", String::as_str);
                self.report.notes.push(format!(
                    "{}: {why}; it imports as its own photo",
                    show(&u.f.rel)
                ));
            }
            stacks.push(stack);
        }
        let shown = self.req.file;
        let results = par(&self.pool, units, move |u| {
            let open = |f: &fsx::Found,
                        max: u64|
             -> std::io::Result<(File, rustix::fs::Stat, [u8; 32], u64)> {
                let (mut file, st) = fsx::open_file(src.as_fd(), &f.rel, Some((f.dev, f.ino)))?;
                let (sha, size) = fsx::sha256_max(&mut file, max, &cancel)?;
                Ok((file, st, sha, size))
            };
            let (file, st, sha, size) = open(&u.f, u64::MAX)?;
            if shown.is_some_and(|f| f != SourceFile::of(&st)) {
                return Err(std::io::Error::other("the file changed after the report"));
            }
            let mut sides = Vec::new();
            for s in &u.sides {
                // B7: a sidecar can grow after the walk. The hash reads at most SIDECAR_MAX + 1 bytes.
                let (file, st, sha, size) =
                    open(s, SIDECAR_MAX).map_err(|e| match fsx::is_cancelled(&e) {
                        true => e,
                        false => {
                            std::io::Error::other(format!("the sidecar {}: {e}", show(&s.rel)))
                        }
                    })?;
                sides.push(Side {
                    rel: s.rel.clone(),
                    file,
                    st,
                    sha,
                    size,
                });
            }
            // After the hash: a later write gives the copy another hash, so the copy fails.
            if copies {
                for f in std::iter::once(&file).chain(sides.iter().map(|s| &s.file)) {
                    if is_written(f)? {
                        return Ok(None);
                    }
                }
            }
            Ok::<_, std::io::Error>(Some(Prepared {
                rel: u.f.rel,
                file,
                st,
                sha,
                size,
                sides,
                stack: None,
                jpeg: u.jpeg,
            }))
        });
        let mut out = Vec::new();
        for (((rel, jpeg), r), stack) in rels.into_iter().zip(results).zip(stacks) {
            if let Some(Ok(Some(p))) = &r {
                self.files.insert(rel.clone(), SourceFile::of(&p.st));
            }
            match r {
                Some(Ok(None)) => {
                    self.written.extend(jpeg);
                    self.leave(rel);
                }
                // LIB-014: the file is in the library folder, and it gets its rows at the next open.
                Some(Ok(Some(p))) if self.waiting.contains(&p.sha) => {
                    self.entry(rel, Outcome::Waits)
                }
                Some(Ok(Some(p))) => out.push(Prepared { stack, ..p }),
                Some(Err(e)) if fsx::is_cancelled(&e) => self.report.not_done.push(rel),
                Some(Err(e)) => self.entry(rel, Outcome::Failed(e.to_string())),
                None => self.entry(rel, Outcome::Failed("the hash job failed".into())),
            }
        }
        out
    }

    /// Stages 2 to 7 for one batch. An error stops the import. The caller then puts each file of the batch that has
    /// no entry into `not_done`.
    fn batch(
        &mut self,
        fds: &Fds,
        batch: Vec<Prepared>,
        later: &mut Vec<Prepared>,
    ) -> Result<(), String> {
        // Stage 2. Each temp name is `<job>-<n>`. The journal row has the kind and the parent: the recovery reads them.
        let src_root = self.req.source.as_os_str().as_bytes().to_vec();
        let source = |rel: &Path| {
            let mut s = src_root.clone();
            s.push(b'/');
            s.extend_from_slice(rel.as_os_str().as_bytes());
            s
        };
        let mut temps = Vec::with_capacity(batch.len());
        let candidates = batch
            .iter()
            .map(|p| {
                let mut next = || {
                    self.seq += 1;
                    format!("{}-{}", fds.job.unwrap_or(0), self.seq)
                };
                let temp = next();
                let side_temps: Vec<String> = p.sides.iter().map(|_| next()).collect();
                temps.push((temp.clone(), side_temps.clone()));
                journal::Candidate {
                    sha: p.sha,
                    size: p.size,
                    stack: p.stack.as_ref().map(|s| s.item),
                    journal: fds.job.map(|_| (source(&p.rel), temp)),
                    sides: p
                        .sides
                        .iter()
                        .zip(side_temps)
                        .map(|(s, t)| (source(&s.rel), t, s.sha, s.size))
                        .collect(),
                }
            })
            .collect();
        let (job, anyway) = (fds.job, self.req.anyway);
        let decisions = journal::call(&self.db, move |c| {
            journal::decide(c, job, candidates, anyway)
        })
        .map_err(|e| e.to_string())?;
        // IMP-050: the record of the path of each file of an adopt, when it has one.
        let reader = self.db.reader().map_err(|e| e.to_string())?;
        let mut accepted = Vec::new();
        for ((p, d), temp) in batch.into_iter().zip(decisions).zip(temps) {
            let recorded = match &fds.base {
                Some(base) => journal::recorded_at(&reader, &base.join(&p.rel), &p.sha)
                    .map_err(|e| e.to_string())?,
                None => None,
            };
            if recorded == Some(false) {
                self.entry(p.rel, Outcome::Skipped(Skip::Changed));
                continue;
            }
            match d {
                journal::Decision::Duplicate(item) => {
                    // IMP-018: the versions of this file go into the stack of the item with the same bytes.
                    if let (Some(i), true) = (item, self.originals.contains(&p.rel)) {
                        self.stacks.insert(p.rel.clone(), (i, None));
                    }
                    // LIB-046: a frame of a burst that is in the library already. Its burst joins that set.
                    if let (Some(i), None) = (item, &p.stack) {
                        self.frames.push(i);
                    }
                    let outcome = match recorded {
                        Some(true) => Outcome::Recorded,
                        _ => Outcome::Duplicate { item },
                    };
                    self.entry(p.rel, outcome)
                }
                journal::Decision::DeletedBefore(item) => {
                    // IMP-018: a version of a photo in the trash stays at the source.
                    if let (Some(i), true) = (item, self.originals.contains(&p.rel)) {
                        self.stacks.insert(p.rel.clone(), (i, None));
                    }
                    self.entry(p.rel, Outcome::DeletedBefore)
                }
                journal::Decision::Later => later.push(p),
                journal::Decision::Accept(op, side_ops) => {
                    let mut p = p;
                    // LIB-012: a new file at its library path would take the photo out of the trash at the next start.
                    if let Some(item) = p.stack.as_ref().map(|s| s.item)
                        && journal::trashed(&reader, item).map_err(|e| e.to_string())?
                    {
                        let adopt = fds.tmp.is_none();
                        let what = match adopt {
                            true => "it is its own photo",
                            false => "it stays at the source",
                        };
                        self.report.notes.push(format!(
                            "{}: its original is in the trash, so {what}",
                            show(&p.rel)
                        ));
                        if !adopt {
                            self.entry(p.rel, Outcome::NearDuplicate { item });
                            continue;
                        }
                        p.stack = None;
                    }
                    accepted.push((p, op, temp, side_ops))
                }
            }
        }
        failpoint!("import-after-planned");
        // Stage 3: the probe, then the copy of the file and of each sidecar. A failure of one copy fails the file
        // and removes each temp file of it: a sidecar never goes without its file.
        let rels: Vec<PathBuf> = accepted.iter().map(|a| a.0.rel.clone()).collect();
        let (media, tmp, cancel) = (
            Arc::clone(&self.media),
            fds.tmp.clone(),
            Arc::clone(&self.cancel),
        );
        let base = fds.base.clone();
        let req = self.req.clone();
        let results = par(
            &self.pool,
            accepted,
            move |(mut p, op, (temp, side_temps), side_ops)| {
                if cancel.load(Ordering::Relaxed) {
                    return CopyResult::Cancelled(p);
                }
                let probe = match probe_named(&*media, &p.file, req.name_of(&p.rel)) {
                    // IMP-050: the folder `undated` tells that the date is not known, also when the metadata has a
                    // date. The rows are then the rows of a copy import of a file with no capture time.
                    Ok(mut probe)
                        if base
                            .as_ref()
                            .is_some_and(|b| b.join(&p.rel).starts_with(UNDATED)) =>
                    {
                        probe.info.capture_time = None;
                        Ok(probe)
                    }
                    Ok(probe) => Ok(probe),
                    Err(ProbeError::Unsupported) => {
                        let why = match later_video(&p.file) {
                            true => Skip::LaterVideo,
                            false => Skip::Unsupported,
                        };
                        return CopyResult::Skip(p, why);
                    }
                    Err(ProbeError::NoHeic) => return CopyResult::Skip(p, Skip::NoHeic),
                    Err(ProbeError::NotDone(_)) => return CopyResult::Skip(p, Skip::NoAnswer),
                    Err(ProbeError::Stopped) => return CopyResult::Cancelled(p),
                    Err(ProbeError::Damaged(why)) => Err(why),
                };
                let mut sides: Vec<SideCopy> = side_temps
                    .into_iter()
                    .enumerate()
                    .map(|(k, temp)| SideCopy {
                        temp,
                        op: side_ops.get(k).copied(),
                        copy: None,
                    })
                    .collect();
                let mut copy = None;
                if let Some(tmp) = &tmp {
                    let one = |file: &mut File, temp: &str, st: &rustix::fs::Stat, max: u64| {
                        let f = fsx::copy(file, tmp.as_fd(), temp, st, max, &cancel)?;
                        match rustix::fs::fstat(&f) {
                            Ok(st) => Ok((f, fsx::file_id(&st))),
                            Err(e) => {
                                let _ = rustix::fs::unlinkat(tmp.as_fd(), temp, AtFlags::empty());
                                Err(fsx::CopyError::from_errno(e))
                            }
                        }
                    };
                    let st = p.st;
                    let mut r = one(&mut p.file, &temp, &st, u64::MAX).map(|c| copy = Some(c));
                    for (s, sc) in p.sides.iter_mut().zip(sides.iter_mut()) {
                        if r.is_err() {
                            break;
                        }
                        let st = s.st;
                        // B7: the copy of a sidecar reads at most SIDECAR_MAX + 1 bytes.
                        r = one(&mut s.file, &sc.temp, &st, SIDECAR_MAX).map(|c| sc.copy = Some(c));
                    }
                    if let Err(e) = r {
                        for t in std::iter::once(&temp).chain(sides.iter().map(|s| &s.temp)) {
                            let _ = rustix::fs::unlinkat(tmp.as_fd(), t.as_str(), AtFlags::empty());
                        }
                        return match e {
                            fsx::CopyError::Full(e) => CopyResult::Full(p, e),
                            fsx::CopyError::Cancelled => CopyResult::Cancelled(p),
                            fsx::CopyError::Other(e) => CopyResult::Fail(p, e),
                        };
                    }
                }
                CopyResult::Done(Box::new(Copied {
                    p,
                    op,
                    temp,
                    probe,
                    copy,
                    sides,
                }))
            },
        );
        let mut copied = Vec::new();
        let mut full = None;
        for (rel, r) in rels.into_iter().zip(results) {
            match r {
                Some(CopyResult::Done(c)) => copied.push(*c),
                Some(CopyResult::Skip(p, s)) => self.entry(p.rel, Outcome::Skipped(s)),
                Some(CopyResult::Fail(p, e)) => self.entry(p.rel, Outcome::Failed(e)),
                Some(CopyResult::Full(p, e)) => {
                    self.report.not_done.push(p.rel);
                    full = Some(format!("the library disk is full: {e}"));
                }
                Some(CopyResult::Cancelled(p)) => self.report.not_done.push(p.rel),
                None => self.entry(rel, Outcome::Failed("the copy job failed".into())),
            }
        }
        if let Some(stop) = full {
            // The other copies of the batch are complete, but each later step needs disk space too. The journal
            // rows stay at `planned`, so the end of the job removes their temp files.
            return Err(stop);
        }
        // Stage 3: one flush of the file system for the batch, then the check of each copy and its sidecars.
        if let Some(tmp) = &fds.tmp
            && !copied.is_empty()
        {
            rustix::fs::syncfs(tmp.as_fd())
                .map_err(|e| format!("the flush of the library disk: {e}"))?;
            failpoint!("import-after-flush");
            let rels: Vec<PathBuf> = copied.iter().map(|c| c.p.rel.clone()).collect();
            let (tmp, cancel) = (Arc::clone(tmp), Arc::clone(&self.cancel));
            let results = par(&self.pool, copied, move |c| {
                let mut r = match &c.copy {
                    Some((file, _)) => fsx::verify(file, &c.p.sha, &cancel),
                    None => Ok(()),
                };
                for (s, sc) in c.p.sides.iter().zip(&c.sides) {
                    if let (Ok(()), Some((file, _))) = (&r, &sc.copy) {
                        r = fsx::verify(file, &s.sha, &cancel);
                    }
                }
                if r.is_err() {
                    drop_temps(Some(&tmp), &c);
                }
                (c, r)
            });
            copied = Vec::new();
            for (rel, r) in rels.into_iter().zip(results) {
                match r {
                    Some((c, Ok(()))) => copied.push(c),
                    Some((c, Err(fsx::CopyError::Cancelled))) => self.report.not_done.push(c.p.rel),
                    Some((c, Err(fsx::CopyError::Full(e) | fsx::CopyError::Other(e)))) => {
                        self.entry(c.p.rel, Outcome::Failed(e))
                    }
                    None => self.entry(rel, Outcome::Failed("the check job failed".into())),
                }
            }
        }
        // Stage 3, rule LIB-015: a file with a capture time and an original of the library with the same capture
        // second and a near perceptual hash is a near duplicate. Two frames of a burst never match (`Frame`). An
        // earlier file of this batch can be such an original: it has no item yet, so the file goes into the next
        // batch. Versions of a stack and *Import anyway* skip the rule. Adopt in place never skips a supported file
        // in the library: it records the file, and the report lists it as a possible duplicate.
        //
        // LIB-050 goes first: the RAW file or the JPEG of a photo joins its stack, in each mode.
        let mut batch_dated: Vec<(i64, u64, Frame, PathBuf, bool)> = Vec::new();
        let mut joined = HashSet::new();
        let mut kept = Vec::with_capacity(copied.len());
        for mut c in copied {
            let probe = c.probe.as_ref().ok();
            let (ts, known) = journal::capture(probe, fsx::mtime_ns(&c.p.st));
            // Versions of a stack skip each rule.
            let (Some(probe), true) = (probe, known && c.p.stack.is_none()) else {
                kept.push(c);
                continue;
            };
            let (raw, frame) = (probe.format == RAW, Frame::of(Some(probe)));
            let ph = probe.phash;
            let name = self.req.name_of(&c.p.rel).to_owned();
            let name = &*name;
            let stem = group::stem_ext(name.as_bytes()).0;
            // The other file of the shot can be in this batch. It comes first: a photo of the library can be near too.
            let other_waits = batch_dated.iter().any(|(t, h, f, rel, r)| {
                let other = fsx::split(rel).1;
                let its = group::stem_ext(other.as_bytes()).0;
                *t == ts
                    && ph.is_some_and(|ph| dedupe::near(*h, ph))
                    && group::raw_and_jpeg((other, *r), (name, raw))
                    && (its == stem && f.may_be_one_shot(&frame)
                        || fds.base.is_some()
                            && f.may_match(&frame)
                            && group::one_is_numbered(its, stem))
            });
            if other_waits {
                drop_temps(fds.tmp.as_ref(), &c);
                later.push(c.p);
                continue;
            }
            if let Some(s) = self.pair(&reader, fds.base.as_deref(), &c.p, probe, ts)? {
                // A second file of this batch for the same photo sees the first one in the next batch.
                if joined.insert(s.item) {
                    // The JPEG becomes the original, so a later file of this batch can be a copy of it.
                    if let (Some(ph), false) = (ph, raw) {
                        batch_dated.push((ts, ph, frame, c.p.rel.clone(), raw));
                    }
                    c.p.stack = Some(s);
                    kept.push(c);
                } else {
                    drop_temps(fds.tmp.as_ref(), &c);
                    later.push(c.p);
                }
                continue;
            }
            let Some(ph) = ph else {
                kept.push(c);
                continue;
            };
            let rule_three = !self.req.anyway && fds.tmp.is_some();
            let waits = rule_three
                && batch_dated
                    .iter()
                    .any(|(t, h, f, ..)| *t == ts && dedupe::near(*h, ph) && f.may_match(&frame));
            if let (Some(item), true) = (self.phashes.same(ts, ph, &frame), rule_three) {
                drop_temps(fds.tmp.as_ref(), &c);
                // B1: a forged hash can match any item. A version follows only an original with the same bytes.
                if self.originals.contains(&c.p.rel) {
                    self.no_stack.insert(
                        c.p.rel.clone(),
                        format!("its original looks like item {item}, but it has other bytes"),
                    );
                }
                self.entry(c.p.rel, Outcome::NearDuplicate { item });
            } else if waits {
                drop_temps(fds.tmp.as_ref(), &c);
                later.push(c.p);
            } else {
                batch_dated.push((ts, ph, frame, c.p.rel.clone(), raw));
                kept.push(c);
            }
        }
        let copied = kept;
        let mut recs: Vec<Placed> = Vec::new();
        let mut stop = None;
        match &fds.tmp {
            None => {
                let base = fds.base.clone().unwrap_or_default();
                for c in copied {
                    let rel = base.join(&c.p.rel);
                    let bytes = rel.as_os_str().as_bytes().to_vec();
                    if journal::rel_path_taken(&reader, &bytes).map_err(|e| e.to_string())? {
                        self.entry(c.p.rel, Outcome::Skipped(Skip::InLibrary));
                        continue;
                    }
                    let sides =
                        c.p.sides
                            .iter()
                            .enumerate()
                            .map(|(index, s)| PlacedSide {
                                rel: base.join(&s.rel).into_os_string().into_vec(),
                                op: None,
                                copy: None,
                                index,
                            })
                            .collect();
                    recs.push(Placed {
                        p: c.p,
                        probe: c.probe,
                        rel: bytes,
                        op: None,
                        copy: None,
                        sides,
                        keep_source: false,
                    });
                }
            }
            Some(tmp) => {
                (recs, stop) = self.place(fds, tmp.as_fd(), copied)?;
            }
        }
        // Stage 6.
        let mut hashes = Vec::with_capacity(recs.len());
        let mut damaged = Vec::with_capacity(recs.len());
        let unseen = !self.db.rebuilding();
        let rows: Vec<journal::Record> = recs
            .iter_mut()
            .map(|r| {
                let probe = std::mem::replace(&mut r.probe, Err(String::new()));
                let mtime_ns = fsx::mtime_ns(&r.p.st);
                hashes.push(probe.as_ref().ok().and_then(|p| p.phash).map(|ph| {
                    let (ts, known) = journal::capture(probe.as_ref().ok(), mtime_ns);
                    let raw = probe.as_ref().is_ok_and(|p| p.format == RAW);
                    (ph, ts, known, Frame::of(probe.as_ref().ok()), raw)
                }));
                damaged.push(journal::part(probe.as_ref().ok(), r.p.size).err());
                journal::Record {
                    rel: r.rel.clone(),
                    size: r.p.size,
                    mtime_ns,
                    sha: r.p.sha,
                    probe,
                    op: r.op,
                    stack: r.p.stack.as_ref().map(|s| s.item),
                    unseen,
                    sides: r
                        .sides
                        .iter()
                        .map(|s| journal::SideRecord {
                            rel: s.rel.clone(),
                            mtime_ns: fsx::mtime_ns(&r.p.sides[s.index].st),
                            sha: r.p.sides[s.index].sha,
                            op: s.op,
                        })
                        .collect(),
                }
            })
            .collect();
        let (job, mut group) = (fds.job, self.report.group);
        let recorded = journal::call(&self.db, move |c| {
            Ok((journal::record(c, rows, job, &mut group)?, group))
        });
        let items = match recorded {
            Ok((items, group)) => {
                self.report.group = group;
                items
            }
            Err(e) => {
                self.after_record_error(fds, recs);
                return Err(e.to_string());
            }
        };
        failpoint!("import-after-recorded");
        let mut imported = Vec::new();
        for (((r, item), hash), damaged) in recs.into_iter().zip(items).zip(hashes).zip(damaged) {
            let Some(item) = item else {
                self.entry(
                    r.p.rel,
                    Outcome::Failed("a file row has the library path".into()),
                );
                continue;
            };
            let stack = r.p.stack.as_ref().filter(|s| s.item == item);
            if let (Some(Stack { pair: true, .. }), Some((ph, ts, _, frame, false))) =
                (stack, &hash)
            {
                self.phashes.set_jpeg(item, *ts, *ph, frame.clone());
            }
            if stack.is_none() {
                // LIB-015: the possible duplicates, then the file joins the check for the next files.
                if let Some((ph, ts, known, frame, raw)) = hash {
                    if let Some(like) = self.phashes.like(ts, known, ph, &frame) {
                        self.report.possible.push((r.p.rel.clone(), like));
                    }
                    self.phashes.add(item, ts, known, ph, frame, raw);
                }
                self.frames.push(item);
            }
            // Also the second file of a pair (LIB-050): an edited version can name it.
            if self.originals.contains(&r.p.rel) {
                let dir = fsx::split(Path::new(OsStr::from_bytes(&r.rel)))
                    .0
                    .to_owned();
                self.stacks.insert(r.p.rel.clone(), (item, Some(dir)));
            }
            if let Some(why) = damaged {
                self.report.parts.push((r.p.rel.clone(), why));
            }
            self.entry(r.p.rel.clone(), Outcome::Imported { item });
            imported.push(r);
        }
        // Stage 7. After a stop the new names can be missing on the disk, so each source stays.
        if self.req.mode == Mode::Move && stop.is_none() {
            let mut deleted = Vec::new();
            for r in imported {
                // Each copy is still open here: see `Placed`. The sidecars go first: when one stays, the file stays.
                let ours = |rel: &[u8], copy: &Option<(File, (u64, u64))>| {
                    copy.as_ref()
                        .is_some_and(|(_, id)| lib_file_is(fds.lib.as_fd(), rel, *id))
                };
                // The bytes that a program writes after the delete are lost, so the question comes directly before it.
                let closed = |f: &File| match is_written(f) {
                    Ok(false) => Ok(()),
                    Ok(true) => Err("another program writes it now".to_owned()),
                    Err(e) => Err(e.to_string()),
                };
                let mut res = match r.keep_source {
                    true => Err("a sidecar is not in the library".to_owned()),
                    false => closed(&r.p.file),
                };
                for s in &r.sides {
                    if res.is_err() {
                        break;
                    }
                    let side = &r.p.sides[s.index];
                    res = match ours(&s.rel, &s.copy) {
                        true => closed(&side.file).and_then(|()| {
                            fsx::delete_source(fds.src.as_fd(), &side.rel, &side.st)
                        }),
                        false => Err("the library file is not the checked copy".into()),
                    }
                    .map(|()| deleted.extend(s.op.map(|op| (op, None))))
                    .map_err(|why| format!("the sidecar {}: {why}", show(&side.rel)));
                }
                if res.is_ok() {
                    res = match ours(&r.rel, &r.copy) {
                        true => closed(&r.p.file)
                            .and_then(|()| fsx::delete_source(fds.src.as_fd(), &r.p.rel, &r.p.st)),
                        false => Err("the library file is not the checked copy".into()),
                    };
                    if res.is_ok() {
                        deleted.extend(r.op.map(|op| (op, None)));
                    }
                }
                if let Err(why) = res {
                    self.report
                        .notes
                        .push(format!("{}: the source stays: {why}", show(&r.p.rel)));
                }
                failpoint!("import-after-source-delete");
            }
            journal::call(&self.db, move |c| {
                journal::set_step(c, deleted, "source_deleted")
            })
            .map_err(|e| e.to_string())?;
        }
        stop.map_or(Ok(()), Err)
    }

    /// After a failed write of the rows: the recovery of the job finishes or undoes each journal row. Then each file
    /// of `recs` goes into the report as the database has it: imported when its library path has an item, else not
    /// done. The source of each stays.
    fn after_record_error(&mut self, fds: &Fds, recs: Vec<Placed>) {
        if let Some(job) = fds.job {
            self.end_job(job);
        }
        let reader = self.db.reader().ok();
        for r in recs {
            match reader
                .as_ref()
                .and_then(|c| journal::item_at(c, &r.rel).ok().flatten())
            {
                Some(item) => {
                    self.frames.push(item);
                    self.entry(r.p.rel, Outcome::Imported { item });
                }
                None => self.report.not_done.push(r.p.rel),
            }
        }
    }

    /// Stages 4 and 5: the final names, the new names and the journal steps `verified` and `renamed`. Gives the files
    /// to record with their library paths, and the reason of a stop. An error leaves the placed files at `verified`:
    /// the end of the job finishes them.
    fn place(
        &mut self,
        fds: &Fds,
        tmp: std::os::fd::BorrowedFd<'_>,
        copied: Vec<Copied>,
    ) -> Result<(Vec<Placed>, Option<String>), String> {
        let reader = self.db.reader().map_err(|e| e.to_string())?;
        let mut dirs: Dirs = HashMap::new();
        let mut taken = HashSet::new();
        let mut named = Vec::new();
        let mut stop = None;
        for c in copied {
            let r = match stop {
                None => self.name(fds, &reader, &mut dirs, &mut taken, &c),
                Some(_) => Err(fsx::CopyError::Cancelled),
            };
            if !matches!(r, Ok(Some(_))) {
                drop_temps(fds.tmp.as_ref(), &c);
            }
            match r {
                Ok(Some((rel, side_rels))) => named.push((c, rel, side_rels)),
                Ok(None) => {
                    if self.originals.contains(&c.p.rel) {
                        self.no_stack.insert(
                            c.p.rel.clone(),
                            "its original is a file in the library that has no item".into(),
                        );
                    }
                    self.entry(c.p.rel, Outcome::Duplicate { item: None })
                }
                Err(fsx::CopyError::Full(e)) => {
                    stop = Some(format!("the library disk is full: {e}"));
                    self.report.not_done.push(c.p.rel);
                }
                Err(fsx::CopyError::Cancelled) => self.report.not_done.push(c.p.rel),
                Err(fsx::CopyError::Other(e)) => self.entry(c.p.rel, Outcome::Failed(e)),
            }
        }
        let path = |p: &PathBuf| Some(p.as_os_str().as_bytes().to_vec());
        let steps = named
            .iter()
            .flat_map(|(c, rel, side_rels)| {
                let sides = c
                    .sides
                    .iter()
                    .zip(side_rels)
                    .filter_map(|(s, r)| s.op.map(|op| (op, path(r))));
                c.op.map(|op| (op, path(rel))).into_iter().chain(sides)
            })
            .collect();
        // LIB-050: the recovery must put the second file of a pair into the stack of its photo.
        let pairs = named
            .iter()
            .filter_map(|(c, ..)| Some((c.op?, c.p.stack.as_ref().filter(|s| s.pair)?.item)))
            .collect();
        journal::call(&self.db, move |c| {
            journal::set_step_in_stack(c, steps, "verified", pairs)
        })
        .map_err(|e| e.to_string())?;
        failpoint!("import-after-verified");
        let mut linked = Vec::new();
        for (mut c, rel, side_rels) in named {
            if stop.is_some() {
                drop_temps(fds.tmp.as_ref(), &c);
                self.report.not_done.push(c.p.rel);
                continue;
            }
            let (parent, name) = fsx::split(&rel);
            let dir = &dirs[parent];
            let id = c.copy.as_ref().map(|(_, id)| *id).unwrap_or_default();
            let ops = || {
                c.op.into_iter()
                    .chain(c.sides.iter().filter_map(|s| s.op))
                    .collect()
            };
            match fsx::place_file(tmp, OsStr::new(&c.temp), dir.as_fd(), name, id) {
                Ok(true) => {}
                Ok(false) => {
                    // Not a file of the import: it stays, and no row and no source delete uses it. The recovery takes
                    // a row at `verified` with no temp name and with a final name as a rename of the import. Thus the
                    // rows go back to `planned` before the temp names go. When that write fails, the temp names stay,
                    // and the recovery removes them.
                    if self.unplan(ops()) {
                        drop_temps(fds.tmp.as_ref(), &c);
                    }
                    self.entry(
                        c.p.rel,
                        Outcome::Failed(format!(
                            "another program changed the temp file; {} in the library is not from the import",
                            show(&rel)
                        )),
                    );
                    continue;
                }
                Err(e) => {
                    // As above: the entry at the final name is not from the import.
                    if self.unplan(ops()) {
                        drop_temps(fds.tmp.as_ref(), &c);
                    }
                    match fsx::CopyError::from_errno(e) {
                        fsx::CopyError::Full(e) => {
                            stop = Some(format!("the library disk is full: {e}"));
                            self.report.not_done.push(c.p.rel);
                        }
                        _ => self.entry(c.p.rel, Outcome::Failed(format!("the final name: {e}"))),
                    }
                    continue;
                }
            }
            failpoint!("import-after-file-link");
            // The sidecars next to the file. One that gets no name stays at the source with its file.
            let mut sides = Vec::new();
            let mut keep_source = false;
            for (index, (sc, srel)) in c.sides.iter_mut().zip(&side_rels).enumerate() {
                let id = sc.copy.as_ref().map(|(_, id)| *id).unwrap_or_default();
                let sname = fsx::split(srel).1;
                let r = fsx::place_file(tmp, OsStr::new(&sc.temp), dir.as_fd(), sname, id);
                if matches!(r, Ok(true)) {
                    sides.push(PlacedSide {
                        rel: srel.as_os_str().as_bytes().to_vec(),
                        op: sc.op,
                        copy: sc.copy.take(),
                        index,
                    });
                } else {
                    // As for the file: the row goes back to `planned` before the temp name goes.
                    if self.unplan(sc.op.into_iter().collect()) {
                        let _ = rustix::fs::unlinkat(tmp, sc.temp.as_str(), AtFlags::empty());
                    }
                    let why =
                        r.map_or_else(|e| e.to_string(), |_| "another file has the name".into());
                    self.report.notes.push(format!(
                        "{}: the sidecar {} is not in the library, the source stays: {why}",
                        show(&c.p.rel),
                        show(&c.p.sides[index].rel)
                    ));
                    keep_source = true;
                }
            }
            linked.push((c, rel, sides, keep_source));
            failpoint!("import-after-link");
        }
        // The new names must be on the disk before a move deletes a source. The temp folder is on the file system
        // of the library: the new names prove it.
        if !linked.is_empty()
            && let Err(e) = rustix::fs::syncfs(tmp)
        {
            stop = Some(format!("the flush of the library disk: {e}"));
        }
        let steps = linked
            .iter()
            .flat_map(|(c, _, sides, _)| {
                c.op.into_iter()
                    .chain(sides.iter().filter_map(|s| s.op))
                    .map(|op| (op, None))
            })
            .collect();
        let r = journal::call(&self.db, move |c| journal::set_step(c, steps, "renamed"));
        failpoint!("import-after-renamed");
        let mut out = Vec::new();
        for (c, rel, sides, keep_source) in linked {
            drop_temps(fds.tmp.as_ref(), &c);
            out.push(Placed {
                p: c.p,
                probe: c.probe,
                rel: rel.into_os_string().into_vec(),
                op: c.op,
                copy: c.copy,
                sides,
                keep_source,
            });
        }
        if let Err(e) = r {
            // The placed files are at `verified`: the recovery finishes them.
            self.after_record_error(fds, out);
            return Err(e.to_string());
        }
        Ok((out, stop))
    }

    /// Sets the journal rows `ops` back to `planned`, so that the recovery does no file operation for them. False
    /// when the write failed.
    fn unplan(&self, ops: Vec<i64>) -> bool {
        let steps = ops.into_iter().map(|op| (op, None)).collect();
        journal::call(&self.db, move |c| journal::set_step(c, steps, "planned")).is_ok()
    }

    /// The final library path of a copied file and of its sidecars: a free name in the folder of its capture date
    /// (LIB-002), or in the folder of the original of its stack (IMP-018). A taken name gets a number (LIB-013); the
    /// name of each sidecar must be free too. `None` when a file with the same bytes is at the name (IMP-014).
    #[allow(clippy::type_complexity)]
    fn name(
        &self,
        fds: &Fds,
        reader: &crate::db::Reader,
        dirs: &mut Dirs,
        taken: &mut HashSet<PathBuf>,
        c: &Copied,
    ) -> Result<Option<(PathBuf, Vec<PathBuf>)>, fsx::CopyError> {
        let at = |rel: &Path, e: Errno| match fsx::CopyError::from_errno(e) {
            fsx::CopyError::Full(m) => fsx::CopyError::Full(format!("{}: {m}", show(rel))),
            _ => fsx::CopyError::Other(format!("{}: {e}", show(rel))),
        };
        let db_err = |e: Error| fsx::CopyError::Other(e.to_string());
        // An export whose original folder is not known goes into `darktable_exported` of the date folder.
        let dir_rel = match c.p.stack.as_ref().map(|s| (s.dir.clone(), s.export)) {
            Some((Some(dir), false)) => dir,
            Some((dir, true)) => dir
                .unwrap_or_else(|| layout(c.probe.as_ref().ok()))
                .join(EXPORTED),
            _ => layout(c.probe.as_ref().ok()),
        };
        if !dirs.contains_key(&dir_rel) {
            let fd =
                fsx::open_dirs(fds.lib.as_fd(), &dir_rel, true).map_err(|e| at(&dir_rel, e))?;
            dirs.insert(dir_rel.clone(), fd);
        }
        let dir = &dirs[&dir_rel];
        let name = self.req.name_of(&c.p.rel);
        // LIB-050: the two files of a pair keep one stem in the library.
        let first = match c.p.stack.as_ref().and_then(|s| s.stem.clone()) {
            Some(mut stem) => {
                stem.extend_from_slice(
                    &name.as_bytes()[group::stem_ext(name.as_bytes()).0.len()..],
                );
                std::ffi::OsString::from_vec(stem)
            }
            None => name.to_owned(),
        };
        let taken_row = |rel: &Path| -> Result<bool, fsx::CopyError> {
            let b = rel.as_os_str().as_bytes();
            Ok(journal::rel_path_taken(reader, b).map_err(db_err)?
                || journal::sidecar_taken(reader, b).map_err(db_err)?)
        };
        'cand: for n in 0..10_000u32 {
            let cand = if n == 0 {
                first.clone()
            } else {
                fsx::numbered(&first, n)
            };
            let rel = dir_rel.join(&cand);
            if taken.contains(&rel) || taken_row(&rel)? {
                continue;
            }
            match rustix::fs::statat(dir, &cand, AtFlags::SYMLINK_NOFOLLOW) {
                Err(Errno::NOENT) => {}
                Ok(st)
                    if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
                        && st.st_size == c.p.st.st_size
                        && fsx::same_bytes(fds.lib.as_fd(), &rel, &c.p.sha) =>
                {
                    return Ok(None);
                }
                Ok(_) => continue,
                Err(e) => return Err(at(&rel, e)),
            }
            let sides: Vec<PathBuf> =
                c.p.sides
                    .iter()
                    .map(|s| dir_rel.join(side_name(name, fsx::split(&s.rel).1, &cand)))
                    .collect();
            for s in &sides {
                if taken.contains(s) || taken_row(s)? {
                    continue 'cand;
                }
                match rustix::fs::statat(dir, fsx::split(s).1, AtFlags::SYMLINK_NOFOLLOW) {
                    Err(Errno::NOENT) => {}
                    Ok(_) => continue 'cand,
                    Err(e) => return Err(at(s, e)),
                }
            }
            taken.insert(rel.clone());
            taken.extend(sides.iter().cloned());
            return Ok(Some((rel, sides)));
        }
        Err(fsx::CopyError::Other("no free name".into()))
    }
}

/// A path for a report note, with control characters escaped.
fn show(p: &Path) -> String {
    shown(p.as_os_str().as_bytes())
}

/// True when the library path `rel` is a regular file with the device and inode `id`.
fn lib_file_is(lib: std::os::fd::BorrowedFd<'_>, rel: &[u8], id: (u64, u64)) -> bool {
    let (parent, name) = fsx::split(Path::new(OsStr::from_bytes(rel)));
    fsx::open_dirs(lib, parent, false).is_ok_and(|d| fsx::is_file(d.as_fd(), name, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_of_names() {
        let kind = |ext: &str| kind_by_name(OsStr::new(&format!("a.b.{ext}")));
        for ext in [
            "jpg", "JPEG", "jpe", "jfif", "png", "gif", "bmp", "webp", "heic", "HEIF", "hif",
            "avif", "jxl", "tif", "tiff", "dng", "nef", "cr2", "arw", "cr3", "crw", "raf", "orf",
            "rw2", "rwl", "mrw", "x3f",
        ] {
            assert_eq!(kind(ext), Some(MediaKind::Photo), "{ext}");
        }
        for ext in [
            "mp4", "MOV", "m4v", "qt", "3gp", "3g2", "mkv", "webm", "avi", "mts", "m2ts", "mpg",
            "mpeg", "wmv", "flv", "ogv",
        ] {
            assert_eq!(kind(ext), Some(MediaKind::Video), "{ext}");
        }
        for ext in [
            "",
            "txt",
            "ts",
            "raw",
            "dat",
            "psd",
            "svg",
            "xmp",
            "jpg2",
            "trashinfo",
            "2",
        ] {
            assert_eq!(kind(ext), None, "{ext}");
        }
        for name in ["jpg", ".jpg", ""] {
            assert_eq!(kind_by_name(OsStr::new(name)), None, "{name}");
        }
        // The import does not read these videos: their names do not go into its rules.
        assert!(!video_name(OsStr::new("a.mkv")) && !raw_extension(OsStr::new("a.cr3")));
    }

    #[test]
    fn civil_dates() {
        assert_eq!(civil(0), (1970, 1, 1));
        assert_eq!(civil(19_844), (2024, 5, 1));
        assert_eq!(civil(-1), (1969, 12, 31));
        assert_eq!(civil(11_016), (2000, 2, 29));
    }

    #[test]
    fn layout_rule() {
        assert!(in_layout(Path::new("2024/05/01/a.jpg")));
        assert!(!in_layout(Path::new("2024/5/01/a.jpg")));
        assert!(!in_layout(Path::new("2024/13/01/a.jpg")));
        assert!(!in_layout(Path::new("2024/05/a.jpg")));
        assert!(!in_layout(Path::new("x/2024/05/01/a.jpg")));
        assert!(in_layout(Path::new("2024/05/01/darktable_exported/a.png")));
        assert!(!in_layout(Path::new("2024/05/01/other/a.png")));
        assert!(in_layout(Path::new("undated/a.jpg")));
        assert!(in_layout(Path::new("undated/darktable_exported/a.png")));
        assert!(!in_layout(Path::new("undated")));
        assert!(!in_layout(Path::new("undated/other/a.png")));
        assert!(!in_layout(Path::new("x/undated/a.jpg")));
        assert!(!in_layout(Path::new("2024/05/01")));
    }

    #[test]
    fn folders_that_can_hold_the_layout() {
        for yes in [
            "",
            "2023",
            "2023/01",
            "2023/01/02",
            "2023/01/02/a.jpg",
            "2023/01/02/darktable_exported",
            "2023/01/02/darktable_exported/a.jpg",
            "undated",
            "undated/a.jpg",
        ] {
            assert!(can_hold_layout(Path::new(yes)), "{yes}");
        }
        for no in [
            "lost+found",
            "x/2023",
            "0000",
            "20233",
            "2023/13",
            "2023/1",
            "2023/01/32",
            "2023/x",
            "2023/01/02/other/a.jpg",
            "undated/other/a.jpg",
        ] {
            assert!(!can_hold_layout(Path::new(no)), "{no}");
        }
    }

    #[test]
    fn sidecar_names() {
        let n =
            |f: &str, s: &str, fin: &str| side_name(OsStr::new(f), OsStr::new(s), OsStr::new(fin));
        assert_eq!(n("X.jpg", "X.jpg.xmp", "X-1.jpg"), "X-1.jpg.xmp");
        assert_eq!(n("X.jpg", "X.jpg.XMP", "X.jpg"), "X.jpg.XMP");
        assert_eq!(n("Y.jpg", "Y.xmp", "Y-2.jpg"), "Y-2.xmp");
        assert_eq!(n("Y.tar.jpg", "Y.tar.xmp", "Y.tar-1.jpg"), "Y.tar-1.xmp");
    }
}
