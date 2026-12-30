//! The clean of the backups of the database (VLT-030, VLT-031, section 3.12). After a lock, it deletes the rows of the
//! locked pictures from each old database file in `.vernicia`.
//!
//! A backup is the safety net of the owner. The clean never writes to a backup. It makes a new file next to it, compares
//! each row with the backup, and then replaces the backup with one rename. In doubt the backup stays, and a text names
//! it.
//!
//! The backups are hostile input (B7), as the database of a copied library is.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::{Read as _, Seek as _, Write as _};
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, params};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, Stat, Timespec, Timestamps};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;

use super::moves::{self, Failure, Note};
use super::rows::{self, sql};
use super::{Error, Kind, check_cancel, plain, slots, std_io};
use crate::db::{self, Db};
use crate::import::{self, open_dotv};
use crate::log::{Level, log};
use crate::pinned;
use crate::thumbs::{self, Thumbs};

/// The work files of the clean, next to the backup: the copy, and the new file. Each one is a full database.
const COPY: &str = "vernicia-clean-1.tmp";
const NEW: &str = "vernicia-clean-2.tmp";
/// The start of each SQLite file.
const MAGIC: &[u8; 16] = b"SQLite format 3\0";
const SIDES: [&str; 3] = ["-wal", "-shm", "-journal"];
const JOINED: &str = "a picture of the library is one entry with a locked picture there";
/// How often one file can change during its turn before the clean goes on at the next start.
const AGAIN_MAX: usize = 5;

/// The result of [`clean_backups`].
#[derive(Debug, Default)]
pub struct Cleaned {
    /// The files that have a clean copy in their place now.
    pub clean: usize,
    /// The files that vernicia cannot clean, below the library folder, each with the reason. They did not change.
    pub never: Vec<(PathBuf, String)>,
    /// Why the work did not end, for example a full disk. The next call goes on. Show no message for it (VLT-031).
    pub waits: Option<Failure>,
    /// The work that ends when the user saw [`Cleaned::note`].
    pass: Option<Pass>,
}

/// One look at each file, for the hashes that `vault_clean` had at the start.
struct Pass {
    all: Vec<[u8; 32]>,
    /// The state of each file after its turn.
    seen: BTreeMap<PathBuf, FileKey>,
    /// The hashes of `all` that a turn did not look for: the picture was in the library at that time.
    missed: BTreeSet<[u8; 32]>,
    /// The files and reasons that the user knows.
    told: Vec<(PathBuf, String)>,
}

impl std::fmt::Debug for Pass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Pass")
    }
}

impl Cleaned {
    /// VLT-031: the one message about the files of [`Cleaned::never`]. It comes also when another file fails for now. Call
    /// [`Cleaned::confirm`] as soon as the message is on the screen. Do not wait for a click: until that call, the
    /// database keeps the hashes of the locked pictures. Without the call, for example after a kill, the next start gives
    /// the message again.
    pub fn note(&self) -> Option<Note> {
        let stopped = matches!(&self.waits, Some(e) if e.kind == Kind::Cancelled);
        if self.never.is_empty() || stopped {
            return None;
        }
        let files: Vec<_> = self
            .never
            .iter()
            .map(|(p, why)| format!("{} ({why})", plain::name(p)))
            .collect();
        Some(Note(format!(
            "vernicia cannot delete the data of the locked pictures from these files: {}. The files can still hold names, \
             dates and places of locked pictures. vernicia did not change the files. Delete them if you do not need them.",
            files.join(", ")
        )))
    }

    /// The message is on the screen. Ends the clean: vernicia does not try these files again for these pictures. The result
    /// can have a new message, for example about a file that came after the first one, but never the same one. When a file
    /// fails for now, the hashes stay, and the next start tries again. Run it on a worker thread.
    pub fn confirm(self, db: &Db, thumbs: &Thumbs, stop: &Arc<AtomicBool>) -> Self {
        match self.pass {
            Some(mut p) => {
                p.told.extend(self.never);
                work(db, thumbs, stop, Some(p))
            }
            // The clean did not start, for example without a usable folder for the backups.
            None => Self {
                never: Vec::new(),
                ..self
            },
        }
    }

    fn add(&mut self, n: (PathBuf, String)) {
        self.never.retain(|o| o.0 != n.0);
        self.never.push(n);
    }
}

/// Deletes the rows of the pictures in `vault_clean` from each old database file. With no row in `vault_clean`, it does
/// nothing. It needs no password.
///
/// It takes minutes with a large library. Run it on a worker thread with the lowest class, after each lock and at each
/// start. `stop` ends it in a short time: then each backup is complete, and the next call starts again. Show
/// [`Cleaned::note`], and then call [`Cleaned::confirm`].
pub fn clean_backups(db: &Db, thumbs: &Thumbs, stop: &Arc<AtomicBool>) -> Cleaned {
    work(db, thumbs, stop, None)
}

fn work(db: &Db, thumbs: &Thumbs, stop: &Arc<AtomicBool>, told: Option<Pass>) -> Cleaned {
    let mut out = Cleaned::default();
    let r = (|| match hashes(db, ALL)?.is_empty() && !has_work_file(db)? {
        true => Ok(()),
        false => Clean::begin(db, stop, &mut out)?.run(thumbs, told, &mut out),
    })();
    out.waits = r.err().map(Failure::from);
    log(
        Level::Info,
        "vault",
        &format!(
            "clean of the backups: {} files clean, {} files stay, waits: {:?}",
            out.clean,
            out.never.len(),
            out.waits.as_ref().map(|w| w.kind)
        ),
    );
    out
}

/// True when a stopped clean left a work file. It is a full copy of a database.
fn has_work_file(db: &Db) -> Result<bool, Error> {
    let dotv = open_dotv(library(db)?.as_fd(), db)?;
    for (_, dir, _) in folders(&dotv, &mut Vec::new())? {
        if entries(&dir)?.iter().any(|n| is_work_file(n)) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn is_work_file(name: &OsStr) -> bool {
    [COPY, NEW]
        .iter()
        .any(|t| name.as_bytes().starts_with(t.as_bytes()))
}

/// The count of the old database files. The text of a lock tells about them.
pub(super) fn count(dotv: &OwnedFd) -> usize {
    list(dotv, &mut Vec::new()).map_or(0, |f| f.len())
}

fn library(db: &Db) -> Result<OwnedFd, Error> {
    db.library_fd().map_err(|e| std_io(&e))
}

const ALL: &str = "SELECT sha256 FROM vault_clean";
/// Without the pictures that are in the library again. A hash in `imported_hash` with an item is of a picture in the library
/// too: its file had these bytes before another program changed it. The clean would delete its rows from an old backup.
const LOCKED: &str = "SELECT sha256 FROM vault_clean c WHERE NOT EXISTS (SELECT 1 FROM file f WHERE f.sha256 = c.sha256) \
                      AND NOT EXISTS (SELECT 1 FROM imported_hash h WHERE h.sha256 = c.sha256 AND h.item_id IS NOT NULL)";

fn hashes(db: &Db, query: &str) -> Result<Vec<[u8; 32]>, Error> {
    let c = db.reader()?;
    let mut s = c.prepare(query).map_err(sql)?;
    s.query_map([], |r| r.get(0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
}

/// Tells a file from another one at its name, and from the same one after a write.
type FileKey = (u64, u64, i64, i64, i64);

// The fields have other types on some targets.
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn file_key(st: &Stat) -> FileKey {
    let (dev, ino) = (u64::from(st.st_dev), u64::from(st.st_ino));
    let times = (pinned::mtime_ns(st), import::ctime_ns(st));
    (dev, ino, st.st_size as i64, times.0, times.1)
}

fn fstat_key(f: &File) -> Result<FileKey, Error> {
    Ok(file_key(&rustix::fs::fstat(f).map_err(super::io)?))
}

/// An old database file. It can also be another file that the owner put in the folder.
#[derive(Clone)]
struct Backup {
    dir: Arc<OwnedFd>,
    name: OsString,
    /// The path below the library folder.
    shown: PathBuf,
    st: Stat,
    /// The side file of SQLite with content: `-wal` or `-journal`.
    side: Option<&'static str>,
}

/// The state of one file after its turn.
enum Turn {
    /// It has no row of a locked picture.
    Good,
    /// A clean file has its name now.
    Clean(FileKey),
    /// vernicia cannot clean it.
    Never(String),
    /// The file, or the list of the locked pictures, changed during the work.
    Again,
}

/// A backup that is open for reads.
enum Pin {
    File(File),
    Never(String),
    /// Another file is at the name now.
    Changed,
}

fn never(why: &str) -> Result<Turn, Error> {
    Ok(Turn::Never(why.to_owned()))
}

/// The path, the folder, and `true` when each file in it counts. Else only the ones with the name of the database.
type Folder = (PathBuf, Arc<OwnedFd>, bool);
/// The files and folders that vernicia cannot use, each with the reason.
type No = Vec<(PathBuf, String)>;

/// The folders with old database files: `backup`, and `rebuild` and `old-<n>` with their backups (LIB-048).
fn folders(dotv: &OwnedFd, no: &mut No) -> Result<Vec<Folder>, Error> {
    let mut open = |parent: &OwnedFd, shown: &Path| {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let name = shown.file_name().unwrap_or_default();
        match rustix::fs::openat(parent, name, flags, Mode::empty()) {
            Ok(fd) => Ok(Some(Arc::new(fd))),
            Err(Errno::NOENT) => Ok(None),
            Err(e @ (Errno::NOTDIR | Errno::LOOP | Errno::ACCESS)) => {
                no.push((shown.to_owned(), format!("vernicia cannot open it: {e}")));
                Ok(None)
            }
            Err(e) => Err(super::io(e)),
        }
    };
    let mut out = Vec::new();
    let backup = db::BACKUP_DIR.as_bytes();
    for name in entries(dotv)? {
        let old = name.as_bytes().strip_prefix(b"old-");
        let old = old.is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit));
        let at = Path::new(db::DIR).join(&name);
        if name.as_bytes() == backup {
            out.extend(open(dotv, &at)?.map(|d| (at, d, true)));
        } else if (old || name.as_bytes() == db::REBUILD.as_bytes())
            && let Some(dir) = open(dotv, &at)?
        {
            for b in entries(&dir)? {
                if b.as_bytes().starts_with(backup) {
                    let at = at.join(b);
                    out.extend(open(&dir, &at)?.map(|d| (at, d, true)));
                }
            }
            out.push((at, dir, false));
        }
    }
    Ok(out)
}

fn entries(dir: &OwnedFd) -> Result<Vec<OsString>, Error> {
    let mut out = Vec::new();
    for e in Dir::read_from(dir).map_err(super::io)? {
        let e = e.map_err(super::io)?;
        let n = e.file_name().to_bytes();
        if n != b"." && n != b".." {
            out.push(OsStr::from_bytes(n).to_owned());
        }
    }
    Ok(out)
}

fn stat(dir: &OwnedFd, name: &OsStr) -> Result<Option<Stat>, Error> {
    match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Some(st)),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(super::io(e)),
    }
}

/// Each old database file, the newest one first: a restore offers it first (LIB-049).
fn list(dotv: &OwnedFd, no: &mut No) -> Result<Vec<Backup>, Error> {
    let mut out = Vec::new();
    for (at, dir, all) in folders(dotv, no)? {
        let names: BTreeSet<_> = entries(&dir)?.into_iter().collect();
        for name in &names {
            let n = name.as_bytes();
            // The side file of a file that is here goes with it.
            let side = SIDES.iter().any(|s| {
                n.strip_suffix(s.as_bytes())
                    .is_some_and(|b| names.contains(OsStr::from_bytes(b)))
            });
            if side || is_work_file(name) || !(all || n.starts_with(db::FILE.as_bytes())) {
                continue;
            }
            let Some(st) = stat(&dir, name)? else {
                continue;
            };
            // An empty file holds nothing.
            if is_regular(&st) && st.st_size == 0 {
                continue;
            }
            let mut b = Backup {
                shown: at.join(name),
                dir: Arc::clone(&dir),
                name: name.clone(),
                st,
                side: None,
            };
            b.side = b.side_now()?;
            out.push(b);
        }
    }
    out.sort_by_key(|b| Reverse(pinned::mtime_ns(&b.st)));
    Ok(out)
}

fn is_regular(st: &Stat) -> bool {
    FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
}

const READ: OFlags = OFlags::RDONLY
    .union(OFlags::NOFOLLOW)
    .union(OFlags::NONBLOCK)
    .union(OFlags::CLOEXEC);

impl Backup {
    fn key(&self) -> FileKey {
        file_key(&self.st)
    }

    fn side_now(&self) -> Result<Option<&'static str>, Error> {
        for s in ["-wal", "-journal"] {
            let mut n = self.name.clone();
            n.push(s);
            if stat(&self.dir, &n)?.is_some_and(|st| st.st_size > 0) {
                return Ok(Some(s));
            }
        }
        Ok(None)
    }

    /// Why vernicia does not touch the file, from its state in the folder.
    #[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
    fn refusal(&self) -> Option<String> {
        let nlink = u64::from(self.st.st_nlink);
        let euid = rustix::process::geteuid().as_raw();
        if let Some(why) = pinned::refusal(is_regular(&self.st), self.st.st_uid, euid, nlink, true)
        {
            Some(why.to_owned())
        } else if self.st.st_mode & 0o200 == 0 {
            Some("it is read-only".to_owned())
        } else if self.st.st_size as u64 > db::CHECK_MAX {
            Some("it is too large".to_owned())
        } else {
            // SQLite would write the pages of this side file into a new file at the name.
            let text = |s| format!("another program left work in its {s} file");
            self.side.map(text)
        }
    }

    /// Opens the file with no wait on a FIFO, and checks the descriptor. The checks of [`Backup::refusal`] are the ones of
    /// the descriptor, because it has the same key.
    fn pin(&self) -> Result<Pin, Error> {
        if let Some(why) = self.refusal() {
            return Ok(Pin::Never(why));
        }
        let fd = match rustix::fs::openat(&*self.dir, &self.name, READ, Mode::empty()) {
            Ok(fd) => fd,
            Err(Errno::ACCESS | Errno::PERM) => {
                return Ok(Pin::Never("vernicia cannot read it".to_owned()));
            }
            Err(e) => return Err(super::io(e)),
        };
        if file_key(&rustix::fs::fstat(&fd).map_err(super::io)?) != self.key() {
            return Ok(Pin::Changed);
        }
        Ok(Pin::File(File::from(fd)))
    }

    /// True when the name still has the same file in the same state.
    fn is_same(&self) -> Result<bool, Error> {
        let now = stat(&self.dir, &self.name)?.map(|st| file_key(&st));
        Ok(now == Some(self.key()) && self.side_now()? == self.side)
    }

    /// Opens the file for reads only. SQLite makes no lock and no side file for it. It opens files by name only, so the
    /// caller asks [`Backup::is_same`] after the reads.
    fn open(&self, stop: &Arc<AtomicBool>) -> Result<Connection, Error> {
        let link = pinned::proc_link(Path::new("/proc"), &*self.dir, &self.shown)?;
        let mut uri = format!("file:{}/", link.display());
        for b in self.name.as_bytes() {
            uri.push_str(&format!("%{b:02x}"));
        }
        uri.push_str("?immutable=1");
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut c = Connection::open_with_flags(uri, flags).map_err(sql)?;
        set_up(&mut c, stop)?;
        Ok(c)
    }

    /// Makes a work file next to the backup, with mode 0600.
    fn temp(&self, name: &str) -> rustix::io::Result<File> {
        let flags =
            OFlags::RDWR | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        rustix::fs::openat(&*self.dir, name, flags, Mode::RUSR | Mode::WUSR).map(File::from)
    }

    /// Copies the backup with plain reads: each byte of the copy comes from a read that did not fail. `false`: the file
    /// is another one now.
    fn copy(&self, mut from: &File, mut to: File, stop: &AtomicBool) -> Result<bool, Error> {
        from.rewind().map_err(|e| std_io(&e))?;
        let (mut buf, mut done) = (vec![0; 1 << 20], 0);
        loop {
            check_cancel(stop)?;
            let n = match from.read(&mut buf) {
                Ok(0) => return Ok(done == self.key().2),
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(std_io(&e)),
            };
            to.write_all(&buf[..n]).map_err(|e| std_io(&e))?;
            done += n as i64;
        }
    }
}

/// The settings of a connection to a backup or to a work file.
fn set_up(c: &mut Connection, stop: &Arc<AtomicBool>) -> Result<(), Error> {
    db::configure(c)?;
    // No text of a picture goes to a temp file in another folder.
    c.pragma_update(None, "temp_store", "memory").map_err(sql)?;
    let stop = Arc::clone(stop);
    c.progress_handler(1000, Some(move || stop.load(Ordering::Relaxed)))
        .map_err(sql)
}

/// Checks the schema and the page size. Gives the version.
fn checked(c: &Connection) -> Result<i64, db::Error> {
    let version = db::check(c, db::MIGRATIONS)?;
    if db::pragma_count(c, "page_size")? != db::BACKUP_PAGE_SIZE {
        return Err(db::Error::new(db::Kind::Foreign, "another page size"));
    }
    Ok(version)
}

/// Why vernicia can never clean a database that gives the error `e`. `None`: the cause can go.
fn reason(e: &db::Error) -> Option<&'static str> {
    match e.kind {
        db::Kind::Corrupt => Some("it is damaged"),
        db::Kind::Newer => Some("a newer version of vernicia made it"),
        db::Kind::Foreign => Some("it is not a database of vernicia"),
        _ => None,
    }
}

/// The locked pictures in one database.
struct Hits {
    items: Vec<i64>,
    /// The sidecar rows without a file that belong to a file of these items.
    sidecars: Vec<i64>,
    /// The database has a file of a locked picture, or rows of the journal or of the list of a clean.
    any: bool,
}

/// Puts the locked pictures of the database `c` into temp tables. `want` has the hashes, `hit` the items with a file of
/// them, and `hit_file` the files of these items. `hit_burst` has the bursts that lose a frame. A damaged index can hide
/// a row, so the search reads the table of the files.
fn find(c: &Connection, version: i64, want: &[[u8; 32]]) -> Result<Hits, Error> {
    c.execute_batch(
        "CREATE TEMP TABLE want (sha256 BLOB PRIMARY KEY) WITHOUT ROWID; \
         CREATE TEMP TABLE hit (id INTEGER PRIMARY KEY); \
         CREATE TEMP TABLE hit_file (id INTEGER PRIMARY KEY); \
         CREATE TEMP TABLE hit_burst (id INTEGER PRIMARY KEY); \
         BEGIN",
    )
    .map_err(sql)?;
    let mut s = c
        .prepare("INSERT INTO temp.want VALUES (?1)")
        .map_err(sql)?;
    for h in want {
        s.execute([&h[..]]).map_err(sql)?;
    }
    c.execute_batch(
        "INSERT INTO temp.hit_file SELECT id FROM main.file NOT INDEXED WHERE sha256 IN want; \
         INSERT OR IGNORE INTO temp.hit SELECT item_id FROM main.version WHERE file_id IN hit_file; \
         INSERT OR IGNORE INTO temp.hit_file SELECT v.file_id FROM main.version v WHERE v.item_id IN hit \
             AND NOT EXISTS (SELECT 1 FROM main.version o WHERE o.file_id = v.file_id AND o.item_id NOT IN hit);",
    )
    .map_err(sql)?;
    if version >= 2 {
        c.execute_batch(
            "INSERT INTO temp.hit_burst \
             SELECT burst_id FROM main.item WHERE id IN hit AND burst_id IS NOT NULL \
             UNION SELECT id FROM main.burst WHERE cover_id IN hit",
        )
        .map_err(sql)?;
    }
    c.execute_batch("COMMIT").map_err(sql)?;
    let one = |q: &str| c.query_row(q, [], |r| r.get::<_, bool>(0)).map_err(sql);
    let any = one("SELECT EXISTS (SELECT 1 FROM temp.hit_file) \
              OR EXISTS (SELECT 1 FROM main.import_op WHERE sha256 IN want)")?
        || version >= 5
            && one("SELECT EXISTS (SELECT 1 FROM vault_op) OR EXISTS (SELECT 1 FROM vault_clean)")?
        || version >= 7 && one("SELECT EXISTS (SELECT 1 FROM vault_stay)")?;
    let mut s = c.prepare("SELECT id FROM temp.hit").map_err(sql)?;
    let items = s.query_map([], |r| r.get(0)).map_err(sql)?;
    Ok(Hits {
        items: items.collect::<Result<_, _>>().map_err(sql)?,
        sidecars: lone_sidecars(c)?,
        any,
    })
}

/// The sidecar rows without a file whose name belongs to a file of `hit_file` and to no other file (IMP-017).
fn lone_sidecars(c: &Connection) -> Result<Vec<i64>, Error> {
    let path = |b: Vec<u8>| PathBuf::from(OsString::from_vec(b));
    let mut lone = c
        .prepare("SELECT id, rel_path FROM sidecar WHERE file_id IS NULL AND length(rel_path) BETWEEN 5 AND 4096")
        .map_err(sql)?;
    // Each file whose path starts with the path of the sidecar without `.xmp`.
    let mut near = c
        .prepare(
            "SELECT rel_path, id IN hit_file FROM file \
             WHERE rel_path >= ?1 AND rel_path < ?2 AND length(rel_path) <= 4096",
        )
        .map_err(sql)?;
    let mut out = Vec::new();
    let mut found = lone.query([]).map_err(sql)?;
    while let Some(r) = found.next().map_err(sql)? {
        let (id, rel): (i64, Vec<u8>) = (r.get(0).map_err(sql)?, r.get(1).map_err(sql)?);
        let from = rel[..rel.len() - 4].to_vec();
        let to = [&from[..], &[0xff]].concat();
        let rel = path(rel);
        let (mut ours, mut other) = (false, false);
        let mut files = near.query([from, to]).map_err(sql)?;
        while let Some(f) = files.next().map_err(sql)? {
            if import::is_side_name(&rel, &[path(f.get(0).map_err(sql)?)]) {
                match f.get(1).map_err(sql)? {
                    true => ours = true,
                    false => other = true,
                }
            }
        }
        if ours && !other {
            out.push(id);
        }
    }
    Ok(out)
}

struct Clean<'a> {
    db: &'a Db,
    stop: &'a Arc<AtomicBool>,
    dotv: OwnedFd,
    /// Only one clean works at a time.
    _one: OwnedFd,
}

impl<'a> Clean<'a> {
    fn begin(db: &'a Db, stop: &'a Arc<AtomicBool>, out: &mut Cleaned) -> Result<Self, Error> {
        let dotv = open_dotv(library(db)?.as_fd(), db)?;
        let shown = Path::new(db::DIR).join(db::BACKUP_DIR);
        let own = pinned::private_dir(&dotv, db::BACKUP_DIR, &shown).inspect_err(|e| {
            if e.kind == pinned::Kind::Unsafe {
                out.add((shown.clone(), "vernicia cannot use this folder".to_owned()));
            }
        })?;
        let one = wait_lock(&own, stop)?;
        // The copy of a check that a kill ended is a database too.
        db::remove_old_check(&dotv, Path::new(db::DIR));
        Ok(Self {
            db,
            stop,
            dotv,
            _one: one,
        })
    }

    /// Until `vault_clean` is empty: a lock can add rows during the work. It also ends when the user must see a message
    /// first.
    fn run(&self, thumbs: &Thumbs, mut told: Option<Pass>, out: &mut Cleaned) -> Result<(), Error> {
        for (_, dir, _) in folders(&self.dotv, &mut Vec::new())? {
            clear(&dir)?;
        }
        loop {
            let mut p = match told.take() {
                Some(p) => p,
                None => Pass {
                    all: hashes(self.db, ALL)?,
                    seen: BTreeMap::new(),
                    missed: BTreeSet::new(),
                    told: Vec::new(),
                },
            };
            if p.all.is_empty() {
                return Ok(());
            }
            self.purge(thumbs)?;
            let r = self.pass(&mut p, out);
            if !matches!(r, Ok(true)) {
                out.pass = Some(p);
                return r.map(drop);
            }
        }
    }

    /// Deletes the thumbnails again: a job of another process can have written one during the lock.
    fn purge(&self, thumbs: &Thumbs) -> Result<(), Error> {
        let space = thumbs::namespace(self.db.library(), &slots::library_id(self.db)?);
        let locked = hashes(self.db, LOCKED)?;
        let keys = locked.iter().map(|h| thumbs::library_key(&space, h));
        // The error of the cache names its folder.
        thumbs.purge(keys.collect()).map_err(|_| {
            Error::new(
                Kind::Io,
                "vernicia cannot delete the thumbnails of a locked picture now",
            )
        })
    }

    /// One turn for each file. Then the rows of the pass in `vault_clean` go. `false`: they wait until the user saw the
    /// message.
    fn pass(&self, p: &mut Pass, out: &mut Cleaned) -> Result<bool, Error> {
        let mut again: BTreeMap<PathBuf, usize> = BTreeMap::new();
        let mut later = None;
        // The files that failed for now.
        let mut failed = Vec::new();
        loop {
            let mut no = Vec::new();
            // Each maker of a backup holds this lock, so each file is complete now.
            let lock = wait_lock(&self.dotv, self.stop)?;
            let all = list(&self.dotv, &mut no)?;
            let next = all
                .iter()
                .position(|b| p.seen.get(&b.shown) != Some(&b.key()));
            let Some(next) = next else {
                // A file that is gone needs no message.
                out.never.retain(|n| all.iter().any(|b| b.shown == n.0));
                no.into_iter().for_each(|n| out.add(n));
                out.never.retain(|n| !p.told.contains(n));
                if let Some(e) = later {
                    // They get a new turn when the work goes on.
                    p.seen.retain(|f, _| !failed.contains(f));
                    return Err(e);
                }
                if !out.never.is_empty() {
                    return Ok(false);
                }
                failpoint!("clean-before-end");
                let (all, missed) = (p.all.clone(), p.missed.clone());
                moves::write(self.db, move |tx| {
                    for h in &all {
                        // An unlock for good took the picture out, and a later lock put it back: a file can have had its
                        // turn between them. The next pass looks for it.
                        let again = missed.contains(h);
                        tx.execute(
                            &format!(
                                "DELETE FROM vault_clean WHERE sha256 = ?1 AND (NOT ?2 OR ?1 NOT IN ({LOCKED}))"
                            ),
                            params![&h[..], again],
                        )
                        .map_err(sql)?;
                    }
                    // With no row in `vault_clean`, no old place of a locked picture is left.
                    rows::clear_places(tx)
                })?;
                drop(lock);
                failpoint!("clean-after-end");
                // The old pages with the hashes. A reader can hold them until the next open.
                let _ = self.db.empty_wal();
                return Ok(true);
            };
            drop(lock);
            let b = all.into_iter().nth(next).expect("a file of the list");
            let mut key = b.key();
            match self.turn(&b, p) {
                Ok(Turn::Good) => out.never.retain(|n| n.0 != b.shown),
                Ok(Turn::Clean(new)) => {
                    out.clean += 1;
                    out.never.retain(|n| n.0 != b.shown);
                    key = new;
                    #[cfg(test)]
                    moves::tests::during("clean-renamed");
                }
                Ok(Turn::Never(why)) => out.add((b.shown.clone(), why)),
                Ok(Turn::Again) => {
                    let n = again.entry(b.shown.clone()).or_default();
                    *n += 1;
                    if *n <= AGAIN_MAX {
                        continue;
                    }
                    later = Some(Error::new(
                        Kind::Changed,
                        "a backup changes again and again",
                    ));
                    failed.push(b.shown.clone());
                }
                Err(e) if e.kind == Kind::Cancelled => return Err(e),
                // The other files get their turn first.
                Err(e) => {
                    later = Some(e);
                    failed.push(b.shown.clone());
                }
            }
            p.seen.insert(b.shown, key);
        }
    }

    /// The turn of one file. An error means that the next call tries again. No work file stays.
    fn turn(&self, b: &Backup, p: &mut Pass) -> Result<Turn, Error> {
        let r = self.file(b, p);
        clear(&b.dir)?;
        if !matches!(r, Ok(Turn::Clean(_) | Turn::Again)) {
            // The answer is only right for a file that no program changed during the reads.
            let _lock = wait_lock(&self.dotv, self.stop)?;
            if !b.is_same()? {
                return Ok(Turn::Again);
            }
        }
        r
    }

    fn file(&self, b: &Backup, p: &mut Pass) -> Result<Turn, Error> {
        let want = hashes(self.db, LOCKED)?;
        let now: HashSet<_> = want.iter().collect();
        let missed = p.all.iter().filter(|h| !now.contains(h));
        p.missed.extend(missed);
        if want.is_empty() {
            return Ok(Turn::Good);
        }
        #[cfg(test)]
        moves::tests::during("clean-turn");
        let file = match b.pin()? {
            Pin::File(f) => f,
            Pin::Never(why) => return Ok(Turn::Never(why)),
            Pin::Changed => return Ok(Turn::Again),
        };
        // No copy of a file that is no database.
        let mut head = [0; MAGIC.len()];
        match (&file).read_exact(&mut head) {
            Ok(()) if head == *MAGIC => {}
            Err(e) if e.kind() != std::io::ErrorKind::UnexpectedEof => return Err(std_io(&e)),
            _ => return never("it is not a database of vernicia"),
        }
        // First only reads: no copy of a file without a locked picture.
        let mut joined = false;
        let first = b.open(self.stop).map(|c| -> Result<bool, db::Error> {
            let v = checked(&c)?;
            if v == 0 {
                return Err(db::Error::new(db::Kind::Foreign, "an empty database"));
            }
            // An error here goes to the copy.
            let hits = find(&c, v, &want).map_or(true, |h| h.any);
            if !hits {
                db::integrity_check(&c)?;
            } else {
                joined = self.shares_an_item(&c).unwrap_or(false);
            }
            Ok(hits)
        });
        if joined {
            return never(JOINED);
        }
        match first {
            Ok(Ok(false)) => return Ok(Turn::Good),
            Ok(Err(e)) if matches!(e.kind, db::Kind::Newer | db::Kind::Foreign) => {
                return never(reason(&e).unwrap_or_default());
            }
            // SQLite also calls a file damaged after a failed read, so only the copy decides.
            _ => {}
        }

        #[allow(clippy::unnecessary_cast)]
        let need = (b.st.st_size as u64)
            .saturating_mul(2)
            .saturating_add(db::BACKUP_SPARE);
        let fs = rustix::fs::fstatvfs(&*b.dir).map_err(super::io)?;
        if need > fs.f_bavail.saturating_mul(fs.f_frsize) {
            return Err(Error::new(Kind::Full, "no space for the clean of a backup"));
        }
        let copy = match b.temp(COPY) {
            Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => {
                return never("its folder is read-only");
            }
            f => f.map_err(super::io)?,
        };
        #[cfg(test)]
        moves::tests::during("clean-start");
        if !b.copy(&file, copy, self.stop)? {
            return Ok(Turn::Again);
        }
        failpoint!("clean-copied");
        #[cfg(test)]
        moves::tests::during("clean-copy");
        let mut c = pinned::open_pinned(&b.dir, COPY, &b.shown)?;
        set_up(&mut c, self.stop)?;
        let version = match checked(&c).and_then(|v| db::integrity_check(&c).map(|()| v)) {
            Ok(v) => v,
            Err(e) => match reason(&e) {
                Some(why) => return never(why),
                None => return Err(e.into()),
            },
        };
        // After the checks, because it can write to the file. A kill makes the work new, so nothing here needs a flush.
        c.execute_batch("PRAGMA journal_mode = MEMORY; PRAGMA synchronous = OFF")
            .map_err(sql)?;
        let hits = find(&c, version, &want)?;
        if self.shares_an_item(&c)? {
            return never(JOINED);
        }
        delete(&mut c, version, &hits)?;
        failpoint!("clean-deleted");
        #[cfg(test)]
        moves::tests::during("clean-delete");

        // The new file has only the pages in use, so no old part of a text.
        let new = b.temp(NEW).map_err(super::io)?;
        #[cfg(test)]
        moves::tests::during("clean-made");
        pinned::vacuum_into(&c, &b.dir, NEW, &b.shown)?.map_err(sql)?;
        drop(c);
        #[cfg(test)]
        moves::tests::during("clean-vacuumed");
        // From here on, no program may write to the new file.
        let state = fstat_key(&new)?;
        failpoint!("clean-vacuumed");

        // The new file against the backup itself, not against the copy. A locked picture that is still there is a row too
        // many.
        let mut c = pinned::open_pinned(&b.dir, NEW, &b.shown)?;
        set_up(&mut c, self.stop)?;
        if checked(&c)? != version {
            return Err(Error::new(Kind::Changed, "another version"));
        }
        db::integrity_check(&c)?;
        let old = b.open(self.stop)?;
        let hits = find(&old, version, &want)?;
        if let Some(table) = other_rows(&old, &c, version, &hits)? {
            return Ok(Turn::Never(format!(
                "the check of a clean copy found a difference in the table {table}"
            )));
        }
        drop((c, old));
        failpoint!("clean-checked");
        #[cfg(test)]
        moves::tests::during("clean-checked");
        if fstat_key(&new)? != state {
            return Ok(Turn::Again);
        }
        self.replace(b, &new, want)
    }

    /// True when an item of a locked picture also has a file of a picture that is in the library now.
    fn shares_an_item(&self, c: &Connection) -> Result<bool, Error> {
        let lib = self.db.reader()?;
        // Another program can have changed the bytes of a file, so the path of a file that is not locked counts too.
        let mut here = lib
            .prepare("SELECT 1 FROM file WHERE sha256 = ?1 OR rel_path = ?2")
            .map_err(sql)?;
        let mut s = c
            .prepare(
                "SELECT sha256, CASE WHEN sha256 NOT IN want AND length(rel_path) <= 4096 THEN rel_path END \
                 FROM file WHERE id IN hit_file",
            )
            .map_err(sql)?;
        let mut rows = s.query([]).map_err(sql)?;
        while let Some(r) = rows.next().map_err(sql)? {
            let file: (Vec<u8>, Option<Vec<u8>>) = (r.get(0).map_err(sql)?, r.get(1).map_err(sql)?);
            if here.exists(params![file.0, file.1]).map_err(sql)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Gives the new file the name of the backup. At each moment, the name has the complete old file or the complete new
    /// one.
    fn replace(&self, b: &Backup, new: &File, want: Vec<[u8; 32]>) -> Result<Turn, Error> {
        // The time of a backup is the time of its data.
        let time = Timespec {
            tv_sec: b.st.st_mtime as _,
            tv_nsec: b.st.st_mtime_nsec as _,
        };
        let times = Timestamps {
            last_access: time,
            last_modification: time,
        };
        rustix::fs::fchmod(new, Mode::from_raw_mode(b.st.st_mode & 0o700)).map_err(super::io)?;
        rustix::fs::futimens(new, &times).map_err(super::io)?;
        let state = fstat_key(new)?;
        super::sync_file(new)?;
        #[cfg(test)]
        moves::tests::during("clean-replace");
        let _lock = wait_lock(&self.dotv, self.stop)?;
        failpoint!("clean-before-rename");
        #[cfg(test)]
        moves::tests::during("clean-rename");
        let old = b.clone();
        // In a transaction of the library: no unlock for good brings a picture back between the look and the rename. The
        // other looks are here too: the flush, the lock and the queue of the writer can take long, and a sync program
        // does not know the lock.
        let done = moves::write(self.db, move |tx| {
            let mut s = tx
                .prepare(&format!("SELECT 1 WHERE ?1 NOT IN ({LOCKED})"))
                .map_err(sql)?;
            for h in &want {
                if s.exists([&h[..]]).map_err(sql)? {
                    return Ok(false);
                }
            }
            // SQLite wrote the new file through its name, and all its work is in the file.
            let named = stat(&old.dir, NEW.as_ref())?.map(|st| file_key(&st));
            let wal = stat(&old.dir, format!("{NEW}-wal").as_ref())?;
            if named != Some(state) || wal.is_some_and(|st| st.st_size > 0) || !old.is_same()? {
                return Ok(false);
            }
            rustix::fs::renameat(&*old.dir, NEW, &*old.dir, &old.name).map_err(super::io)?;
            Ok(true)
        })?;
        if !done {
            return Ok(Turn::Again);
        }
        super::trace("rename", b.dir.as_fd(), b.name.as_bytes());
        failpoint!("clean-after-rename");
        super::sync_dir(&b.dir)?;
        Ok(Turn::Clean(fstat_key(new)?))
    }
}

/// The lock of a folder. It waits for the holder until `stop`: a migration of another process can take minutes.
fn wait_lock(dir: &OwnedFd, stop: &AtomicBool) -> Result<OwnedFd, Error> {
    loop {
        check_cancel(stop)?;
        match db::dir_lock(dir, Duration::from_millis(100)) {
            Err(Errno::WOULDBLOCK) => {}
            r => return r.map_err(slots::lock_error),
        }
    }
}

/// Deletes the work files.
fn clear(dir: &OwnedFd) -> Result<(), Error> {
    for t in [COPY, NEW] {
        for s in std::iter::once("").chain(SIDES) {
            super::delete(dir, &format!("{t}{s}"))?;
        }
    }
    Ok(())
}

/// Deletes the rows of the locked pictures from the work file.
fn delete(c: &mut Connection, version: i64, hits: &Hits) -> Result<(), Error> {
    let tx = c.transaction().map_err(sql)?;
    let run = |q: &str| tx.execute_batch(q).map_err(sql);
    for id in &hits.sidecars {
        run(&format!(
            "DELETE FROM import_op WHERE final_path = (SELECT rel_path FROM sidecar WHERE id = {id}); \
             DELETE FROM sidecar WHERE id = {id}"
        ))?;
    }
    run("DELETE FROM import_op WHERE sha256 IN want")?;
    rows::with_history(&tx, || {
        hits.items
            .iter()
            .try_for_each(|i| rows::delete_item(&tx, *i))
    })?;
    // A file that no item has.
    run("DELETE FROM sidecar WHERE file_id IN hit_file; DELETE FROM file WHERE id IN hit_file")?;
    if version >= 5 {
        run("DELETE FROM vault_op; DELETE FROM vault_clean")?;
    }
    if version >= 7 {
        run("DELETE FROM vault_stay")?;
    }
    if version >= 10 {
        // A job has the time of its import. The id of a group that is not there tells that there was one.
        run(
            "DELETE FROM import_job WHERE id NOT IN (SELECT job_id FROM import_op) \
                 AND ifnull(group_id NOT IN (SELECT group_id FROM import_group_item), 1); \
             UPDATE import_job SET group_id = NULL WHERE group_id NOT IN (SELECT group_id FROM import_group_item)",
        )?;
    }
    rows::clear_places(&tx)?;
    // The index of an older version keeps the words of old texts.
    run("INSERT INTO item_fts (item_fts) VALUES ('rebuild')")?;
    tx.commit().map_err(sql)
}

/// The rows of each table that go, as a condition on the backup. The delete does not use it. A table that is not here
/// loses no row.
const GONE: [(&str, &str); 29] = [
    ("item", "id IN hit"),
    ("version", "item_id IN hit"),
    ("file", "id IN hit_file"),
    ("sidecar", "file_id IN hit_file OR id IN hit_sidecar"),
    ("sidecar_outbox", "item_id IN hit"),
    ("item_tag", "item_id IN hit"),
    ("album_item", "item_id IN hit"),
    ("face", "item_id IN hit"),
    ("embedding", "item_id IN hit"),
    ("caption", "item_id IN hit"),
    ("ai_state", "item_id IN hit"),
    ("history", "item_id IN hit"),
    ("item_geo", "id IN hit"),
    ("trash_file", "item_id IN hit"),
    ("item_fts", "rowid IN hit"),
    ("import_op", OP_GONE),
    ("import_group_item", "item_id IN hit"),
    (
        "import_group",
        "id IN (SELECT group_id FROM import_group_item WHERE item_id IN hit) \
         AND id NOT IN (SELECT group_id FROM import_group_item WHERE item_id NOT IN hit)",
    ),
    // Only from version 10: [`same_table`].
    (
        "import_job",
        "id NOT IN (SELECT job_id FROM import_op WHERE NOT ifnull(({OP}), 0)) \
         AND ifnull(group_id NOT IN (SELECT group_id FROM import_group_item WHERE item_id NOT IN hit), 1)",
    ),
    (
        "tag",
        "id IN (SELECT tag_id FROM item_tag WHERE item_id IN hit) \
         AND id NOT IN (SELECT tag_id FROM item_tag WHERE item_id NOT IN hit)",
    ),
    (
        "person",
        "id IN (SELECT person_id FROM face WHERE item_id IN hit) \
         AND id NOT IN (SELECT person_id FROM face WHERE item_id NOT IN hit AND person_id IS NOT NULL)",
    ),
    ("camera", USED),
    ("lens", USED),
    ("event", USED),
    (
        "trip",
        "id IN (SELECT trip_id FROM event WHERE id IN hit_event) \
         AND id NOT IN (SELECT trip_id FROM event WHERE id NOT IN hit_event AND trip_id IS NOT NULL)",
    ),
    ("vault_op", "1"),
    ("vault_op_file", "1"),
    ("vault_clean", "1"),
    ("vault_stay", "1"),
];

const OP_GONE: &str = "sha256 IN want OR final_path IN (SELECT rel_path FROM file WHERE id IN hit_file UNION ALL \
     SELECT rel_path FROM sidecar WHERE file_id IN hit_file OR id IN hit_sidecar)";

/// For a table with one value for each item.
const USED: &str = "id IN (SELECT {T}_id FROM item WHERE id IN hit) \
                    AND id NOT IN (SELECT {T}_id FROM item WHERE id NOT IN hit AND {T}_id IS NOT NULL)";

/// Compares each row of the backup `old` with the new file `new`. A row of a locked picture is gone. Each other row is
/// there with the same values, and `new` has no more rows. Gives the first table with a difference. `old` has the temp
/// tables of [`find`].
///
/// Only these values can differ: the item of a hash in `imported_hash` whose item is gone, the group of an import job whose
/// group is gone, and the state of a burst that lost a frame.
fn other_rows(
    old: &Connection,
    new: &Connection,
    version: i64,
    hits: &Hits,
) -> Result<Option<String>, Error> {
    let frames = match version {
        1 => "SELECT 0 WHERE 0",
        _ => "SELECT id FROM main.item WHERE burst_id IN hit_burst",
    };
    old.execute_batch(&format!(
        "CREATE TEMP TABLE hit_event (id INTEGER PRIMARY KEY); \
         CREATE TEMP TABLE hit_sidecar (id INTEGER PRIMARY KEY); \
         CREATE TEMP TABLE hit_frame (id INTEGER PRIMARY KEY); \
         INSERT INTO temp.hit_event SELECT id FROM main.event WHERE {}; \
         INSERT INTO temp.hit_frame {frames}",
        USED.replace("{T}", "event")
    ))
    .map_err(sql)?;
    for id in &hits.sidecars {
        old.execute("INSERT INTO temp.hit_sidecar VALUES (?1)", [id])
            .map_err(sql)?;
    }
    // The bursts that can differ are the ones of the backup.
    for t in ["old_burst", "old_frame"] {
        new.execute_batch(&format!("CREATE TEMP TABLE {t} (id INTEGER PRIMARY KEY)"))
            .map_err(sql)?;
        let from = t.replace("old", "hit");
        let mut s = old
            .prepare(&format!("SELECT id FROM temp.{from}"))
            .map_err(sql)?;
        let mut to = new
            .prepare(&format!("INSERT INTO temp.{t} VALUES (?1)"))
            .map_err(sql)?;
        let mut rows = s.query([]).map_err(sql)?;
        while let Some(r) = rows.next().map_err(sql)? {
            to.execute([r.get::<_, i64>(0).map_err(sql)?])
                .map_err(sql)?;
        }
    }
    for table in tables(old)? {
        if !same_table(old, new, &table)? {
            return Ok(Some(table));
        }
    }
    Ok(None)
}

/// [`other_rows`] of two databases of the newest version without a locked picture.
#[cfg(test)]
pub(super) fn compare(old: &Connection, new: &Connection) -> Result<Option<String>, Error> {
    let version = db::latest();
    let hits = find(old, version, &[])?;
    other_rows(old, new, version, &hits)
}

/// Each table with data of its own. The tables with the parts of an index hold it in another order after a rebuild: the
/// integrity check has them.
fn tables(c: &Connection) -> Result<Vec<String>, Error> {
    let mut s = c
        .prepare(
            "SELECT name FROM main.sqlite_schema WHERE type = 'table' AND name NOT LIKE 'item\\_fts\\_%' ESCAPE '\\' \
             AND name NOT LIKE 'item\\_geo\\_%' ESCAPE '\\' AND name NOT LIKE 'sqlite\\_stat%' ESCAPE '\\' ORDER BY name",
        )
        .map_err(sql)?;
    s.query_map([], |r| r.get(0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
}

fn same_table(old: &Connection, new: &Connection, table: &str) -> Result<bool, Error> {
    let mut s = old
        .prepare("SELECT name, pk FROM pragma_table_info(?1)")
        .map_err(sql)?;
    let cols: Vec<(String, i64)> = s
        .query_map([table], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let mut keys: Vec<_> = cols.iter().filter(|c| c.1 > 0).collect();
    keys.sort_by_key(|c| c.1);
    let mut order: Vec<&str> = keys.iter().map(|c| c.0.as_str()).collect();
    let mut names: Vec<&str> = cols.iter().map(|c| c.0.as_str()).collect();
    match table {
        "item_fts" => {
            names.insert(0, "rowid");
            order.push("rowid");
        }
        "item_geo" => order.push("id"),
        "sqlite_sequence" => order.push("name"),
        _ => {}
    }
    let old_job = table == "import_job" && !names.contains(&"group_id");
    let gone = GONE.iter().find(|g| g.0 == table && !old_job);
    let gone = gone.map_or("0", |g| g.1);
    let gone = gone.replace("{T}", table).replace("{OP}", OP_GONE);
    let query = |frame: &str, burst: &str, is_old: bool| {
        let cols: Vec<_> = names
            .iter()
            .map(|n| match (table, *n) {
                ("item", "burst_id" | "burst_frame") => {
                    format!("CASE WHEN id NOT IN {frame} THEN {n} END")
                }
                ("imported_hash", "item_id") if is_old => {
                    "CASE WHEN item_id NOT IN hit THEN item_id END".to_owned()
                }
                ("import_job", "group_id") if is_old => {
                    "CASE WHEN group_id IN (SELECT group_id FROM import_group_item WHERE item_id NOT IN hit) \
                     THEN group_id END"
                        .to_owned()
                }
                _ => format!("\"{n}\""),
            })
            .collect();
        let cond = match (table, is_old) {
            ("burst", _) => format!("id NOT IN {burst}"),
            (_, true) => format!("NOT ifnull(({gone}), 0)"),
            (_, false) => "1".to_owned(),
        };
        format!(
            "SELECT {} FROM main.{table} WHERE {cond} ORDER BY {}",
            cols.join(", "),
            order.join(", ")
        )
    };
    let mut a = old
        .prepare(&query("hit_frame", "hit_burst", true))
        .map_err(sql)?;
    let mut b = new
        .prepare(&query("old_frame", "old_burst", false))
        .map_err(sql)?;
    let (mut a, mut b) = (a.query([]).map_err(sql)?, b.query([]).map_err(sql)?);
    loop {
        match (a.next().map_err(sql)?, b.next().map_err(sql)?) {
            (None, None) => return Ok(true),
            (Some(a), Some(b)) => {
                for i in 0..names.len() {
                    if a.get_ref(i).map_err(sql)? != b.get_ref(i).map_err(sql)? {
                        return Ok(false);
                    }
                }
            }
            _ => return Ok(false),
        }
    }
}
