//! The library database `<library>/.vernicia/vernicia.db`: open, migrations, the writer thread, read connections
//! and `apply_edit`, the only write path for owned metadata.
//!
//! One writer thread owns the write connection. Worker threads open read connections with `query_only=ON`. The UI
//! thread calls [`mark_ui_thread`]. Then each SQLite entry point of this module fails a debug assertion on it.
//!
//! The database can come from a copied library, so the open treats it as hostile (B7): the folder and the files
//! must be owned by this user and follow no symlink, and the application id and the schema must be exactly those of
//! a known version. SQLite opens the database through the kept folder descriptor (`/proc/self/fd`).

use std::cell::Cell;
use std::ffi::OsString;
use std::ops::Deref;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rusqlite::config::DbConfig;
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use rustix::fs::{AtFlags, FileType, FlockOperation, Mode, OFlags};
use rustix::io::Errno;
use sha2::{Digest, Sha256};
use vernicia_failpoint::failpoint;

use crate::log::{Level, log};
pub use crate::pinned::{SQLITE_MIN, check_sqlite, refusal};
use crate::pinned::{
    check_side_files, existing_dir, file_id, mtime_ns, open_pinned, private_dir, private_file,
    proc_link, same_file, secure, vacuum_into,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The library folder is absent or not a folder. Nothing was created (LIB-007).
    NoLibrary,
    Io,
    /// A folder or file below `.vernicia` is a symlink, has the wrong type, belongs to another user or has more than
    /// one hard link.
    Unsafe,
    Sqlite,
    /// The database has a schema version that is newer than this program. Nothing was written.
    Newer,
    /// The file is not a vernicia database, or its schema differs from the schema of its version.
    Foreign,
    /// LIB-048: SQLite cannot read the file as a database, or `PRAGMA integrity_check` or a read found damage. Nothing
    /// was written. A file that cannot be read now (a lock, no permission, an I/O error, a full disk) has another kind.
    Corrupt,
    /// A migration failed. The database keeps its old version and data.
    Migration,
    NoItem,
    /// A value that the schema does not accept, for example a tag name with a control character.
    BadValue,
    /// The writer thread is gone.
    Writer,
    /// LIB-048: the library has its `.vernicia` folder but no database, or a rebuild of the database did not end.
    Lost,
    /// LIB-048: the trash has a folder with a number that is too high for an item id. Nothing was written.
    TrashId,
    /// Another open of the library holds a lock for too long. Nothing was written.
    Busy,
    /// The file system has no space, or the user has no quota left.
    Full,
    /// The computer has not enough free memory for the work. Nothing was written.
    Memory,
    /// The caller cancelled the work. The database is complete.
    Cancelled,
    /// A lock or an unlock of pictures did not end, and this build has no store that can end it. Nothing was written.
    NoVault,
}

pub type Error = crate::error::Error<Kind>;

pub(crate) fn sql(e: rusqlite::Error) -> Error {
    let kind = match e.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase) => {
            Kind::Corrupt
        }
        Some(rusqlite::ErrorCode::DiskFull) => Kind::Full,
        // SQLite cannot make the `-shm` larger: it gives this code also with no space on the drive.
        _ if e.sqlite_extended_error_code() == Some(rusqlite::ffi::SQLITE_IOERR_SHMSIZE) => {
            Kind::Full
        }
        _ => Kind::Sqlite,
    };
    Error::new(kind, e.to_string())
}

/// The kinds of the shared open helpers keep their meaning.
impl From<crate::pinned::Error> for Error {
    fn from(e: crate::pinned::Error) -> Self {
        use crate::pinned::Kind as P;
        let kind = match e.kind {
            P::Io => Kind::Io,
            P::Unsafe => Kind::Unsafe,
            P::Sqlite => Kind::Sqlite,
            P::Corrupt => Kind::Corrupt,
            P::Full => Kind::Full,
        };
        Error::new(kind, e.text)
    }
}

pub(crate) fn io(path: &Path, e: Errno) -> Error {
    crate::pinned::io(path, e).into()
}

/// The folder below the library that holds the database, its backups, the trash and temp files.
pub const DIR: &str = ".vernicia";
pub const FILE: &str = "vernicia.db";
/// Below `DIR`: the random id of the library ([`Db::library_id`]).
pub const ID_FILE: &str = "library-id";

/// The id of the text of [`ID_FILE`]: 32 lowercase hex digits and a newline.
fn parse_id(text: &[u8]) -> Option<[u8; 16]> {
    let hex = text.strip_suffix(b"\n")?;
    if hex.len() != 32 || !hex.iter().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    let mut id = [0; 16];
    for (i, pair) in hex.chunks(2).enumerate() {
        id[i] = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
    }
    Some(id)
}

/// Removes each temp file of [`Db::library_id`] in the folder `dir`: `library-id.<16 hex digits>.tmp`. Only a caller
/// that holds the lock of `library_id` calls it, so no temp file of a running write goes. Another name stays.
fn remove_id_temps(dir: &OwnedFd) {
    for name in id_temps(dir).unwrap_or_default() {
        let _ = rustix::fs::unlinkat(dir, name, AtFlags::empty());
    }
}

/// The names of the temp files of [`Db::library_id`] in the folder `dir`.
fn id_temps(dir: &OwnedFd) -> rustix::io::Result<Vec<String>> {
    let mut out = Vec::new();
    for e in rustix::fs::Dir::read_from(dir)? {
        let e = e?;
        let Ok(name) = e.file_name().to_str() else {
            continue;
        };
        let hex = name
            .strip_prefix(ID_FILE)
            .and_then(|n| n.strip_prefix('.'))
            .and_then(|n| n.strip_suffix(".tmp"));
        if hex.is_some_and(|h| {
            h.len() == 16 && h.bytes().all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
        }) {
            out.push(name.to_owned());
        }
    }
    Ok(out)
}

/// The id in [`ID_FILE`] of the folder `dir`: the text of [`parse_id`].
fn read_id(dir: &OwnedFd) -> Option<[u8; 16]> {
    parse_id(&read_regular(dir, ID_FILE, 34)?)
}

/// At most `max` bytes of the regular file `name` in the folder `dir`: no symlink, no blocking open.
fn read_regular(dir: &OwnedFd, name: &str, max: u64) -> Option<Vec<u8>> {
    use std::io::Read;
    let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let st = rustix::fs::fstat(&fd).ok()?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return None;
    }
    let mut text = Vec::new();
    std::fs::File::from(fd)
        .take(max)
        .read_to_end(&mut text)
        .ok()?;
    Some(text)
}

/// The wait of [`Db::library_id`] for the lock of `.vernicia`. Then it only reads the id file.
const ID_LOCK_WAIT: Duration = Duration::from_millis(250);

/// A new descriptor of the folder `dir` with `flock(LOCK_EX)`. The lock does not block: another holder makes it try
/// again for at most `wait`, then it fails with `EWOULDBLOCK`.
pub(crate) fn dir_lock(dir: &OwnedFd, wait: Duration) -> rustix::io::Result<OwnedFd> {
    dir_lock_as(dir, wait, FlockOperation::NonBlockingLockExclusive)
}

/// [`dir_lock`] with the lock operation `op`, which must not block.
pub(crate) fn dir_lock_as(
    dir: &OwnedFd,
    wait: Duration,
    op: FlockOperation,
) -> rustix::io::Result<OwnedFd> {
    let fd = rustix::fs::openat(
        dir,
        ".",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let end = std::time::Instant::now() + wait;
    loop {
        match rustix::fs::flock(&fd, op) {
            Err(Errno::WOULDBLOCK) if std::time::Instant::now() < end => {
                std::thread::sleep(Duration::from_millis(10));
            }
            r => return r.map(|()| fd),
        }
    }
}

/// B7: one scan of `file` and `sidecar` for a path longer than 4096 bytes ([`Db::long_paths`]). `octet_length` reads
/// only the record header of a value, so the scan loads no long path. `NOT INDEXED` reads the table, not the index of
/// `rel_path`.
fn long_paths(conn: &Connection) -> Result<bool, Error> {
    conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM file NOT INDEXED WHERE octet_length(rel_path) > 4096) \
         OR EXISTS (SELECT 1 FROM sidecar NOT INDEXED WHERE octet_length(rel_path) > 4096)",
        [],
        |r| r.get(0),
    )
    .map_err(sql)
}

/// Below `DIR`.
pub const BACKUP_DIR: &str = "backup";
/// `PRAGMA application_id` of a vernicia database: "VERN". Migration 1 sets it.
pub const APPLICATION_ID: i64 = 0x5645_524E;

/// The migrations in order. Migration `n` (from 0) takes the schema from version `n` to `n + 1`.
pub const MIGRATIONS: &[&str] = &[
    include_str!("db/0001_v1.sql"),
    include_str!("db/0002_v2.sql"),
    include_str!("db/0003_v3.sql"),
    include_str!("db/0004_v4.sql"),
    include_str!("db/0005_v5.sql"),
    include_str!("db/0006_v6.sql"),
    include_str!("db/0007_v7.sql"),
    include_str!("db/0008_v8.sql"),
    include_str!("db/0009_v9.sql"),
    include_str!("db/0010_v10.sql"),
    include_str!("db/0011_v11.sql"),
];

/// The schema version of this program.
pub fn latest() -> i64 {
    MIGRATIONS.len() as i64
}

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// The wait of the open for the write lock to drop the statistics tables. Then the open goes on without the drop.
const STAT_DROP_WAIT: Duration = Duration::from_millis(250);

thread_local! {
    static UI_THREAD: Cell<bool> = const { Cell::new(false) };
}

/// Marks the calling thread as the UI thread. A later SQLite call of this module on it fails a debug assertion.
pub fn mark_ui_thread() {
    UI_THREAD.set(true);
}

fn assert_not_ui() {
    debug_assert!(!UI_THREAD.get(), "SQLite call on the UI thread");
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// The open library database: the writer thread and what a read connection needs.
pub struct Db {
    /// First field, so it drops first: the write connection closes before `dir_fd`.
    writer: Writer,
    path: PathBuf,
    /// `.vernicia`, kept open for the life of `Db`: each connection opens `FILE` through it, and checks that `FILE`
    /// in it is still the checked file.
    dir_fd: OwnedFd,
    /// Device and inode of the checked database file.
    id: (u64, u64),
    /// The library folder that the open checked. Each user of the folder gets a dup of it ([`Db::library_fd`]).
    lib_fd: OwnedFd,
    /// The canonical library path and the state folder: [`Db`] writes the mark again at its close.
    library: PathBuf,
    state_home: PathBuf,
    /// A row of `file` or `sidecar` has a path longer than 4096 bytes ([`Db::long_paths`]).
    long_paths: bool,
    /// The lock of the library folder ([`library_lock`]), `None` on a file system with no flock.
    lock: Option<OwnedFd>,
    /// LIB-048, IMP-050: the new database does not have all files yet ([`Db::rebuilding`]).
    rebuild: AtomicBool,
    /// [`Db::old_temps`].
    old_temps: Vec<PathBuf>,
    /// The database is in memory only ([`Db::memory`]).
    memory: Option<Memory>,
}

/// A database in the memory of this process. Each connection opens it by its random name.
struct Memory {
    uri: String,
    /// It holds the database. `None` after the close.
    anchor: Mutex<Option<Connection>>,
    /// Ends each query.
    stop: Arc<AtomicBool>,
    /// Each reader has a clone.
    readers: Arc<()>,
}

impl Memory {
    /// The settings that keep each byte in memory and that let a stop end each query.
    fn connect(&self, flags: OpenFlags) -> Result<Connection, Error> {
        let flags = flags | OpenFlags::SQLITE_OPEN_URI | OpenFlags::SQLITE_OPEN_NO_MUTEX;
        let mut conn = Connection::open_with_flags(&self.uri, flags).map_err(sql)?;
        configure(&conn)?;
        // The VFS `memdb` also keeps temp files in memory. This is a second protection.
        conn.pragma_update(None, "temp_store", "memory")
            .map_err(sql)?;
        let stop = Arc::clone(&self.stop);
        conn.progress_handler(1000, Some(move || stop.load(Ordering::Relaxed)))
            .map_err(sql)?;
        Ok(conn)
    }

    fn reader(&self) -> Result<Reader, Error> {
        // The close takes the anchor first, so it sees each reader.
        let anchor = self.anchor.lock().unwrap_or_else(PoisonError::into_inner);
        if anchor.is_none() || self.stop.load(Ordering::Relaxed) {
            return Err(Error::new(
                Kind::Cancelled,
                "the database in memory is closed",
            ));
        }
        let conn = self.connect(OpenFlags::SQLITE_OPEN_READ_ONLY)?;
        conn.pragma_update(None, "query_only", true).map_err(sql)?;
        Ok(Reader(conn, Some(Arc::clone(&self.readers))))
    }
}

/// Waits until nobody else has a clone of `a`. `false` after `wait`.
pub(crate) fn alone<T>(a: &Arc<T>, wait: Duration) -> bool {
    let end = Instant::now() + wait;
    while Arc::strong_count(a) > 1 {
        if Instant::now() > end {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// The longest canonical library path. SQLite allows 512 bytes for a full file name and 8 more bytes for a suffix
/// (pager.c). The longest file name is `<library>/.vernicia/backup/vernicia-v<19 digits>.db`.
pub const LIBRARY_PATH_MAX: usize =
    512 - 8 - "/.vernicia/backup/vernicia-v".len() - 19 - ".db".len();

/// `$XDG_STATE_HOME`, else `$HOME/.local/state`. Empty and relative values are ignored, as the XDG base directory
/// specification says.
pub fn state_home_from(
    xdg_state_home: Option<OsString>,
    home: Option<OsString>,
) -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    absolute(xdg_state_home).or_else(|| absolute(home).map(|h| h.join(".local/state")))
}

/// The integrity check mark of the canonical library path `library`: `<state home>/vernicia/checked/<sha256 of the
/// path>`. It holds the [`stamp`] of the database file after the last `PRAGMA integrity_check` that passed, or after
/// the last clean close.
pub fn check_mark(state_home: &Path, library: &Path) -> PathBuf {
    state_home
        .join("vernicia")
        .join("checked")
        .join(mark_name(library))
}

fn mark_name(library: &Path) -> String {
    Sha256::digest(library.as_os_str().as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

impl Db {
    /// [`Db::open_at`] with the state folder of this process environment ([`state_home_from`]).
    pub fn open(library: &Path) -> Result<Self, Error> {
        let state = state_home_from(std::env::var_os("XDG_STATE_HOME"), std::env::var_os("HOME"))
            .ok_or_else(|| {
            Error::new(
                Kind::Io,
                "no state folder: XDG_STATE_HOME and HOME are not set",
            )
        })?;
        Self::open_at(library, &state)
    }

    /// Opens or creates `<library>/.vernicia/vernicia.db`, checks it and migrates it to [`latest`]. The library
    /// folder must exist. `.vernicia` gets mode 0700 and the database file 0600. `state_home` holds the integrity
    /// check marks ([`check_mark`]).
    pub fn open_at(library: &Path, state_home: &Path) -> Result<Self, Error> {
        Self::open_with(library, state_home, How::New, &|| ())
    }

    /// [`Db::open_at`] with the rule `how` for a folder with no database. It calls `migrates` before the migration of an old database: it can take minutes. A new
    /// database gives no call.
    pub fn open_with(
        library: &Path,
        state_home: &Path,
        how: How,
        migrates: &dyn Fn(),
    ) -> Result<Self, Error> {
        Self::open_in(library, state_home, how, migrates, Path::new("/proc"))
            .map_err(|e| confirm_damage(library, e))
    }

    /// [`Db::open_with`] with the check of `/proc` at the path `proc`.
    fn open_in(
        library: &Path,
        state_home: &Path,
        how: How,
        migrates: &dyn Fn(),
        proc: &Path,
    ) -> Result<Self, Error> {
        assert_not_ui();
        check_sqlite(rusqlite::version_number())?;
        let no_library = || {
            Error::new(
                Kind::NoLibrary,
                format!("the library folder {} is not available", library.display()),
            )
        };
        // The canonical path names the integrity check mark.
        let library = library.canonicalize().map_err(|_| no_library())?;
        let lib_fd = rustix::fs::open(
            &library,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(|_| no_library())?;
        warn_if_shared(&lib_fd, &library);
        // Both checks come before the open makes `.vernicia`.
        if library.as_os_str().len() > LIBRARY_PATH_MAX {
            return Err(Error::new(
                Kind::Io,
                format!(
                    "the library path {} is too long for SQLite: {} bytes, at most {LIBRARY_PATH_MAX}",
                    library.display(),
                    library.as_os_str().len()
                ),
            ));
        }
        proc_link(proc, &lib_fd, &library)?;
        let dir = library.join(DIR);
        let lock = library_lock(&lib_fd, how, &library)?;
        let found = find(&lib_fd, &dir, how)?;
        if found == Found::Lost && how != How::Rebuild {
            return Err(Error::new(
                Kind::Lost,
                format!("the library folder {} has no database", library.display()),
            ));
        }
        // IMP-050: a new library in a folder that has files in the layout gets their rows from an adopt in place. It
        // goes the way of a rebuild from here: the mark is there before the database, so that a stop never leaves a
        // library that shows a part of the files and tells nothing.
        let first = found == Found::New && crate::import::holds_layout(&library);
        if first && let Some(l) = &lock {
            let alone = rustix::fs::flock(l, FlockOperation::NonBlockingLockExclusive);
            if alone == Err(Errno::WOULDBLOCK) {
                return Err(busy(&library));
            }
        }
        let dir_fd = private_dir(&lib_fd, DIR, &dir)?;
        // The check runs again under the lock of the library: the offer that the owner accepted can be old.
        let damaged = (how == How::Rebuild && matches!(found, Found::Library | Found::Unfinished))
            .then(|| is_damaged(&dir_fd, &dir))
            .transpose()?
            .flatten();
        let rebuild = first || damaged.is_some() || how == How::Rebuild && found != Found::Library;
        let finish =
            how == How::Finish && found == Found::Unfinished && unread_in(&dir_fd).is_some();
        let floor = match rebuild {
            true => prepare_rebuild(&dir_fd, &dir, found, damaged)?,
            false => 0,
        };
        let path = dir.join(FILE);
        let (mut conn, id, stamp) = open_refusable(&dir_fd, FILE, &dir)?;
        if rebuild {
            failpoint!("rebuild-after-file");
        }
        let old = check(&conn, MIGRATIONS)?;
        integrity_check_once(&conn, state_home, &library, stamp.as_deref())?;
        if !crate::HAS_VAULT {
            refuse_unfinished_lock(&conn, old)?;
        }
        // After the checks: a newer, foreign or damaged database gives its own error and no offer.
        if found == Found::Unfinished && !rebuild && !finish {
            return Err(Error::new(
                Kind::Lost,
                format!(
                    "the rebuild of the database in {} did not end",
                    library.display()
                ),
            ));
        }
        remove_old_check(&dir_fd, &dir);
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, false)
            .map_err(sql)?;
        // After the checks: journal_mode=WAL writes the file header.
        let mode: String = conn
            .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
            .map_err(sql)?;
        if !mode.eq_ignore_ascii_case("wal") {
            return Err(Error::new(
                Kind::Sqlite,
                format!("journal_mode is {mode}, not wal"),
            ));
        }
        conn.pragma_update(None, "synchronous", "FULL")
            .map_err(sql)?;
        // B7: the planner reads the statistics of another program. Forged rows turn the index searches into scans
        // with a cost that grows with the square of the items. Without the tables, each plan is the plan of a
        // library that vernicia made. A connection keeps the statistics that it read until the schema changes, so
        // a second connection drops the tables: `conn` then reads the schema again. Before the data version.
        // When the tables stay, the library opens with them, and their plans last until the next open (section 3.3).
        let other = open_checked(&dir_fd, &path, id)?;
        configure(&other)?;
        if !drop_statistics(&conn, &other)? {
            log(
                Level::Warn,
                "db",
                "the statistics tables stay until the next open: another program holds the write lock, or another \
                 file was at the path. The first DROP may have succeeded.",
            );
        }
        drop(other);
        // After journal_mode: the change of a new database to WAL also changes the data version.
        let version = data_version(&conn)?;
        migrate_in(&mut conn, &dir_fd, &dir, MIGRATIONS, migrates)?;
        if rebuild {
            failpoint!("rebuild-after-migration");
            raise_item_ids(&mut conn, floor)?;
            failpoint!("rebuild-after-ids");
        } else if let Some(l) = lock.as_ref().filter(|_| !finish) {
            // `Rebuild` or `Finish` of a library that another process made again: it is a normal library now.
            let _ = rustix::fs::flock(l, FlockOperation::NonBlockingLockShared);
        }
        // After a stop of an earlier process, or while a reader held the `-wal`, deleted rows can still be in the `-wal`
        // and in the old pages of the file (VLT-002). No wait: another open library keeps its `-wal`.
        let wal = format!("{FILE}-wal");
        if rustix::fs::statat(&dir_fd, wal, AtFlags::SYMLINK_NOFOLLOW).is_ok_and(|s| s.st_size > 0)
        {
            conn.busy_timeout(Duration::ZERO).map_err(sql)?;
            let emptied = empty_wal(&conn);
            conn.busy_timeout(BUSY_TIMEOUT).map_err(sql)?;
            if let Err(e) = emptied {
                log(Level::Warn, "db", &format!("the -wal stays: {e}"));
            }
        }
        let long_paths = long_paths(&conn)?;
        let writer = Writer::start(conn, version)?;
        let mut db = Self {
            path,
            dir_fd,
            lib_fd,
            id,
            writer,
            library,
            state_home: state_home.to_owned(),
            long_paths,
            lock,
            rebuild: AtomicBool::new(rebuild || finish),
            old_temps: Vec::new(),
            memory: None,
        };
        if finish {
            db.old_temps = db.end_rebuild()?;
        }
        Ok(db)
    }

    /// VLT-021, VLT-023: a database with the schema of [`latest`] that is only in the memory of this process, for the
    /// locked view. `fill` writes its rows. After that, it is read only: a job for [`Db::writer`] never runs, and its
    /// receiver gets an error. It has no library folder: [`Db::library_fd`] gives a descriptor of `/dev/null`, so each
    /// open below it fails. True in `stop` ends each query with an error.
    pub(crate) fn memory<E: From<Error>>(
        stop: &Arc<AtomicBool>,
        fill: impl FnOnce(&mut Connection) -> Result<(), E>,
    ) -> Result<Self, E> {
        assert_not_ui();
        let nowhere = Path::new("/dev/null");
        let open = || {
            rustix::fs::open(nowhere, OFlags::RDONLY | OFlags::CLOEXEC, Mode::empty())
                .map_err(|e| io(nowhere, e))
        };
        let mut name = [0; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut name))
            .map_err(|e| Error::new(Kind::Io, format!("/dev/urandom: {e}")))?;
        let name: String = name.iter().map(|b| format!("{b:02x}")).collect();
        let memory = Memory {
            uri: format!("file:/{name}?vfs=memdb"),
            anchor: Mutex::new(None),
            stop: Arc::clone(stop),
            readers: Arc::new(()),
        };
        let mut conn =
            memory.connect(OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE)?;
        for m in MIGRATIONS {
            conn.execute_batch(m).map_err(sql)?;
        }
        conn.pragma_update(None, "user_version", latest())
            .map_err(sql)?;
        fill(&mut conn)?;
        conn.pragma_update(None, "query_only", true).map_err(sql)?;
        *memory.anchor.lock().unwrap_or_else(PoisonError::into_inner) = Some(conn);
        Ok(Self {
            writer: Writer {
                jobs: None,
                thread: None,
            },
            path: nowhere.to_owned(),
            dir_fd: open()?,
            id: (0, 0),
            lib_fd: open()?,
            library: nowhere.to_owned(),
            state_home: nowhere.to_owned(),
            // The trash, the import and the lock refuse the database.
            long_paths: true,
            lock: None,
            rebuild: AtomicBool::new(false),
            old_temps: Vec::new(),
            memory: Some(memory),
        })
    }

    /// Closes a database in memory: no new reader starts, each query ends, and SQLite frees the memory with the last
    /// connection. `false`: a reader is still there after `wait`.
    pub(crate) fn close_memory(&self, wait: Duration) -> bool {
        let Some(m) = &self.memory else { return true };
        m.stop.store(true, Ordering::Relaxed);
        drop(
            m.anchor
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take(),
        );
        alone(&m.readers, wait)
    }

    /// After the write connection closed: writes the [`stamp`] of the closed database file to the mark. Writes
    /// nothing when another file is at the path. When a read connection is still open, its close can change the
    /// file again. Then the stamp differs, or a `-wal` with pages stays, and the next open runs the check.
    fn mark_closed(&self) -> Result<(), Error> {
        if file_id(&self.dir_fd, FILE, &self.path)? != self.id {
            return Ok(());
        }
        match stamp(&self.dir_fd, FILE, AtFlags::SYMLINK_NOFOLLOW, &self.path)? {
            Some(s) => write_mark(&self.state_home, &self.library, &s),
            None => Ok(()),
        }
    }

    /// VLT-002: the work on the database before each lock of pictures. When its sign ([`TEXT_DROPPED`]) is in the
    /// database, it only makes the `-wal` empty. A rebuilt database and an old backup have no sign. After it, the
    /// files of the database have no part of a text that vernicia deleted or replaced before: the free pages, and the
    /// old words in the segments of the index, go. From then on, `secure_delete` and the option `secure-delete` of the
    /// index do this at each write.
    ///
    /// The FTS `rebuild` and the `VACUUM` are one transaction each, so a cancel, an error or a kill leaves a complete
    /// database. `cancel` gives [`Kind::Cancelled`]. `false`: a reader holds the `-wal`, so the old pages are still
    /// there. The next call and the next open try again. A normal checkpoint does not help: only a TRUNCATE
    /// checkpoint makes the `-wal` empty.
    #[cfg(feature = "vault")]
    pub fn drop_old_text(&self, cancel: &Arc<AtomicBool>) -> Result<bool, Error> {
        assert_not_ui();
        let dir = self
            .dir_fd
            .try_clone()
            .map_err(|e| Error::new(Kind::Io, format!("the folder of the database: {e}")))?;
        let cancel = Arc::clone(cancel);
        self.writer
            .call(move |c| {
                let free = crate::vault::slots::free_now().unwrap_or(0);
                drop_old_text(c, &dir, free, &cancel)
            })
            .recv()
            .map_err(|_| Error::new(Kind::Writer, "the writer job of the database panicked"))?
    }

    /// Makes the `-wal` empty, so that it has no old page of a deleted row. `false`: another connection reads from it.
    pub fn empty_wal(&self) -> Result<bool, Error> {
        assert_not_ui();
        self.writer
            .call(|c| empty_wal(c))
            .recv()
            .map_err(|_| Error::new(Kind::Writer, "the writer job of the database panicked"))?
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// B7: true when the open found a row of `file` or `sidecar` with a path longer than 4096 bytes. vernicia never
    /// writes such a path, so another program wrote it. The trash, the restore, the import and the start recoveries
    /// of the trash and of the import refuse such a library. An index search on `rel_path` loads each long key on its
    /// way, and a few keys of 150 MB made a trash take minutes. The recovery of the import refuses it only when an open
    /// job has a row that needs such a search. A row that another process writes after the open is not seen until the
    /// next open.
    pub fn long_paths(&self) -> bool {
        self.long_paths
    }

    /// The canonical library folder.
    pub fn library(&self) -> &Path {
        &self.library
    }

    /// A dup of the library folder fd that the open checked: no second open by path, so a folder that another
    /// program put at the path later is never used.
    pub fn library_fd(&self) -> std::io::Result<OwnedFd> {
        self.lib_fd.try_clone()
    }

    /// The random id of this library: the file [`ID_FILE`] in the checked `.vernicia` folder, 32 hex digits and a
    /// newline. The first call on a library without the file makes it from `/dev/urandom`. A file with another
    /// content, a symlink, a FIFO and each other file type at the name except a folder are replaced: the id names the
    /// thumbnails of the library and protects nothing else (`thumbs::namespace`). The new file is complete before it
    /// gets the name, so a crash leaves the old file or the new file. The write goes to a new file with a random name
    /// (`O_EXCL`, no symlink, no blocking open), never through a link or a FIFO that another program put there. Each
    /// call holds `flock(LOCK_EX)` on a new descriptor of `.vernicia` while it reads the file, removes the temp files
    /// that a crash left (`library-id.<16 hex digits>.tmp`) and writes a new id. Thus two callers (two instances of
    /// the app, or two threads) never both replace a missing or damaged file: the second caller reads the id of the
    /// first. When another holder keeps the lock for more than 250 ms, the call logs a warning and only reads: it
    /// returns a valid stored id, and it never makes, replaces or removes a file. When the lock fails for another
    /// reason (a file system with no flock), the call stores an id without it. When the id cannot be stored (a held
    /// lock, a folder at the name, a read-only folder), the call logs the cause and returns a new random id: this
    /// session then uses thumbnails of its own. Only `/dev/urandom` can make it fail.
    pub fn library_id(&self) -> std::io::Result<[u8; 16]> {
        self.library_id_within(ID_LOCK_WAIT)
    }

    /// [`Db::library_id`] with the wait for the lock as a parameter, for the tests.
    #[doc(hidden)]
    pub fn library_id_within(&self, wait: Duration) -> std::io::Result<[u8; 16]> {
        use std::io::Read;
        let lock = dir_lock(&self.dir_fd, wait);
        match &lock {
            Ok(fd) => remove_id_temps(fd),
            Err(e) => log(
                Level::Warn,
                "db",
                &format!("the library id is read without the lock of .vernicia: {e}"),
            ),
        }
        if let Some(id) = read_id(&self.dir_fd) {
            return Ok(id);
        }
        let mut rnd = [0; 24];
        std::fs::File::open("/dev/urandom")?.read_exact(&mut rnd)?;
        let id: [u8; 16] = rnd[..16].try_into().expect("16 bytes");
        let tmp: String = rnd[16..].iter().map(|b| format!("{b:02x}")).collect();
        let tmp = format!("{ID_FILE}.{tmp}.tmp");
        let stored = match &lock {
            // Another caller has the lock: two callers can both replace a damaged file and keep different ids.
            Err(e @ Errno::WOULDBLOCK) => Err((*e).into()),
            // A file system with no flock also stores the id, else each session would make all thumbnails again.
            _ => self.store_id(&id, &tmp).inspect_err(|_| {
                let _ = rustix::fs::unlinkat(&self.dir_fd, tmp.as_str(), AtFlags::empty());
            }),
        };
        let Err(e) = stored else { return Ok(id) };
        // Another caller stored its id between the two reads.
        if let Some(other) = read_id(&self.dir_fd) {
            return Ok(other);
        }
        log(
            Level::Warn,
            "db",
            &format!("cannot store the library id, a random id for this session: {e}"),
        );
        Ok(id)
    }

    /// Writes `id` to the new file `tmp` and renames it to [`ID_FILE`]. The rename replaces no valid id file. A file
    /// system without `RENAME_NOREPLACE` gets a plain rename.
    fn store_id(&self, id: &[u8; 16], tmp: &str) -> std::io::Result<()> {
        use rustix::fs::RenameFlags;
        use std::io::Write;
        let fd = rustix::fs::openat(
            &self.dir_fd,
            tmp,
            OFlags::WRONLY
                | OFlags::CREATE
                | OFlags::EXCL
                | OFlags::NOFOLLOW
                | OFlags::NONBLOCK
                | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o600),
        )?;
        let mut f = std::fs::File::from(fd);
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        f.write_all(format!("{hex}\n").as_bytes())?;
        f.sync_all()?;
        let rename =
            |flags| rustix::fs::renameat_with(&self.dir_fd, tmp, &self.dir_fd, ID_FILE, flags);
        match rename(RenameFlags::NOREPLACE) {
            Err(Errno::INVAL) => rename(RenameFlags::empty())?,
            // A damaged file or another file type: replace it. A valid file of another caller stays.
            Err(Errno::EXIST) if read_id(&self.dir_fd).is_none() => rename(RenameFlags::empty())?,
            r => r?,
        }
        Ok(())
    }

    /// Device and inode of the pinned `.vernicia` folder. The import compares the folder that it opens with it.
    // st_dev and st_ino are u32 on some targets.
    #[allow(clippy::useless_conversion)]
    pub(crate) fn dir_id(&self) -> rustix::io::Result<(u64, u64)> {
        let st = rustix::fs::fstat(&self.dir_fd)?;
        Ok((u64::from(st.st_dev), u64::from(st.st_ino)))
    }

    /// True until an adopt in place of the whole library folder ended, from an open with [`How::Rebuild`] that made the
    /// database again, or went on with it (LIB-048), or from the open that made a library in a folder with files in the
    /// layout (IMP-050).
    pub fn rebuilding(&self) -> bool {
        self.rebuild.load(Ordering::Relaxed)
    }

    /// LIB-048: the folders of old temp files after an open with [`How::Finish`] that ended the rebuild. They can hold
    /// photos of an import that did not end.
    pub fn old_temps(&self) -> &[PathBuf] {
        &self.old_temps
    }

    /// LIB-048: the rebuild stays open because of `paths`: files and folders that the adopt could not read, with no
    /// control character. The list [`UNREAD`] keeps them for [`unread`].
    pub(crate) fn keep_rebuild(&self, paths: &[String]) -> Result<(), Error> {
        use std::io::Write;
        let shown = self.library.join(DIR).join(REBUILD);
        let aside = private_dir(&self.dir_fd, REBUILD, &shown)?;
        let _ = rustix::fs::unlinkat(&aside, UNREAD, AtFlags::empty());
        let shown = shown.join(UNREAD);
        let fd = rustix::fs::openat(
            &aside,
            UNREAD,
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::RUSR | Mode::WUSR,
        )
        .map_err(|e| io(&shown, e))?;
        let mut text = paths.join("\n");
        text.push('\n');
        std::fs::File::from(fd)
            .write_all(text.as_bytes())
            .map_err(|e| Error::new(Kind::Io, format!("{}: {e}", shown.display())))
    }

    /// LIB-048: the end of the rebuild, after each file of the library folder has its rows. The folder [`REBUILD`] with
    /// the old files becomes `old-<n>` with the first free `n`. An empty one goes. Until then, each open gives
    /// [`Kind::Lost`]. After an error the rebuild is still open. Gives each folder of old temp files that has an entry:
    /// after a crash of a move, a file there can be the only copy.
    pub(crate) fn end_rebuild(&self) -> Result<Vec<PathBuf>, Error> {
        let dir = self.library.join(DIR);
        // A copy of the database file alone then has each photo. A reader can keep the `-wal`: that is no error.
        match self.writer.call(|c| empty_wal(c)).recv() {
            Ok(Ok(true)) => {}
            r => log(
                Level::Warn,
                "db",
                &format!("the -wal of the new database stays: {r:?}"),
            ),
        }
        let mut old = None;
        failpoint!("rebuild-before-end");
        match rustix::fs::unlinkat(&self.dir_fd, REBUILD, AtFlags::REMOVEDIR) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(Errno::NOTEMPTY | Errno::EXIST) => {
                let names = (1u32..).map(|n| format!("old-{n}"));
                let name = rename_free(&self.dir_fd, REBUILD, &self.dir_fd, names)
                    .map_err(|e| io(&dir.join(REBUILD), e))?;
                old = Some(dir.join(name));
            }
            Err(e) => return Err(io(&dir.join(REBUILD), e)),
        }
        rustix::fs::fsync(&self.dir_fd).map_err(|e| io(&dir, e))?;
        failpoint!("rebuild-after-end");
        self.rebuild.store(false, Ordering::Relaxed);
        if let Some(l) = &self.lock {
            let _ = rustix::fs::flock(l, FlockOperation::NonBlockingLockShared);
        }
        let tmp = crate::import::TMP;
        let mut temps: Vec<PathBuf> = old
            .and_then(|o| std::fs::read_dir(o).ok())
            .into_iter()
            .flatten()
            .flatten()
            // `prepare_rebuild` can set a second folder aside as `tmp-1`.
            .filter(|e| e.file_name().to_string_lossy().starts_with(tmp))
            .map(|e| e.path())
            .filter(|p| std::fs::read_dir(p).is_ok_and(|mut d| d.next().is_some()))
            .collect();
        temps.sort();
        Ok(temps)
    }

    pub fn writer(&self) -> &Writer {
        &self.writer
    }

    /// A new read connection for a worker thread. Refuses it when the database path names another file than the
    /// file that the open checked.
    pub fn reader(&self) -> Result<Reader, Error> {
        assert_not_ui();
        if let Some(m) = &self.memory {
            return m.reader();
        }
        let conn = open_checked(&self.dir_fd, &self.path, self.id)?;
        configure(&conn)?;
        conn.pragma_update(None, "query_only", true).map_err(sql)?;
        Ok(Reader(conn, None))
    }
}

impl Drop for Db {
    /// Runs the queued jobs and closes the write connection. Then the mark gets the stamp of the closed file, so
    /// that the next open needs no check. When another connection committed to the database during the session,
    /// the mark stays as it is, and the next open runs the check.
    fn drop(&mut self) {
        if self.memory.is_some() {
            return;
        }
        if !self.writer.close() {
            log(
                Level::Warn,
                "db",
                "another connection changed the database during the session: no integrity check mark",
            );
            return;
        }
        if let Err(e) = self.mark_closed() {
            log(
                Level::Warn,
                "db",
                &format!("cannot write the integrity check mark: {e}"),
            );
        }
    }
}

/// A read connection. Each use checks that the thread is not the UI thread.
pub struct Reader(
    Connection,
    #[expect(dead_code, reason = "the close counts it")] Option<Arc<()>>,
);

impl Deref for Reader {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        assert_not_ui();
        &self.0
    }
}

/// How an open treats a library folder with no database.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// A folder with no `.vernicia`, or with an empty one, gets a new library. When the folder has files in the layout,
    /// the library needs an adopt in place, as after `Rebuild` ([`Db::rebuilding`]).
    New,
    /// Only a library that exists opens. A folder with no `.vernicia` gives [`Kind::NoLibrary`].
    Existing,
    /// LIB-048: as `Existing`, and a lost or damaged database is made again. The damaged file goes into the folder
    /// [`REBUILD`]. Only after the owner accepted the offer. The new
    /// database has no item: an adopt in place of the library folder ([`crate::import::Mode::Adopt`]) fills it and
    /// ends the rebuild.
    Rebuild,
    /// LIB-048: as `Existing`, and it ends a rebuild that stays open only because of the files and folders of
    /// [`unread`]. Only after the owner chose to open the library without them. With no such list it gives
    /// [`Kind::Lost`].
    Finish,
}

/// What [`find`] found at `.vernicia`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Found {
    /// No library: the open makes one.
    New,
    /// The database file exists. The checks of the open follow.
    Library,
    /// LIB-048: the database is gone.
    Lost,
    /// LIB-048: the database file exists, and the folder [`REBUILD`] says that its rebuild did not end.
    Unfinished,
}

/// LIB-048: the folder below `.vernicia` that marks a rebuild that did not end. It holds the old files that a new
/// database must not touch. At the end of the rebuild it becomes `old-<n>`. It also marks the first adopt in place of a
/// new library (IMP-050): then it holds no old file.
pub const REBUILD: &str = "rebuild";

/// LIB-048: the list of the files and folders that the adopt of a rebuild could not read: a text file in [`REBUILD`],
/// one path below the library folder in each line. It exists only after an adopt that went through the whole library
/// folder. The next rebuild deletes it first.
const UNREAD: &str = "unread.txt";

/// The most bytes that [`unread`] reads of [`UNREAD`].
// ponytail: a longer list gives a count that is too small. A count in the first line corrects this.
const UNREAD_MAX: u64 = 16 << 20;

/// LIB-048: the count of the files and folders that the last adopt of the rebuild in `library` could not read, and the
/// first of them. `None`: there is no list, so [`How::Finish`] does not open the library. The text comes from the disk:
/// clean it before it shows.
pub fn unread(library: &Path) -> Option<(usize, Vec<u8>)> {
    let dir = rustix::fs::open(
        library.join(DIR),
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    unread_in(&dir)
}

/// [`unread`] for the folder `.vernicia`.
fn unread_in(dir: &OwnedFd) -> Option<(usize, Vec<u8>)> {
    let aside = rustix::fs::openat(
        dir,
        REBUILD,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .ok()?;
    let text = read_regular(&aside, UNREAD, UNREAD_MAX)?;
    let mut lines = text.split_inclusive(|b| *b == b'\n');
    let first = lines.next()?;
    let first = first.strip_suffix(b"\n").unwrap_or(first);
    Some((1 + lines.count(), first[..first.len().min(4096)].to_vec()))
}

/// The names below `.vernicia` that vernicia makes, without the database file and its `-journal`.
const OWN_NAMES: [&str; 8] = [
    REBUILD,
    CHECK,
    ID_FILE,
    crate::item::TRASH,
    crate::import::TMP,
    BACKUP_DIR,
    "vernicia.db-wal",
    "vernicia.db-shm",
];

/// Tells a lost database (LIB-048) from a new folder and from the folder of another program. `dir` is the path of
/// `.vernicia`. It changes nothing.
///
/// The database is lost when `vernicia.db` is absent or has no byte, and the folder has another entry of
/// [`OWN_NAMES`], or `how` says that the folder had a library. A file with no byte holds nothing: an open would make
/// an empty library in it, and SQLite would delete the `-wal` next to it. Only `ENOENT` means absent. Each other error
/// is an error, so that no new database hides one that cannot be read now. A `-journal` counts only with no database
/// file: SQLite makes one for a short time next to the empty file of a new database.
///
/// A `.vernicia` with other entries only belongs to another program: the open would change its mode and put a
/// database beside its files.
fn find(lib_fd: impl AsFd, dir: &Path, how: How) -> Result<Found, Error> {
    let fd = match rustix::fs::openat(
        &lib_fd,
        DIR,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) if how == How::New => return Ok(Found::New),
        Err(Errno::NOENT) => {
            return Err(Error::new(
                Kind::NoLibrary,
                format!("there is no folder {}", dir.display()),
            ));
        }
        Err(e) => return Err(Error::new(Kind::Unsafe, format!("{}: {e}", dir.display()))),
    };
    let absent = match rustix::fs::statat(&fd, FILE, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st)
            if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile || st.st_size > 0 =>
        {
            let mark = rustix::fs::statat(&fd, REBUILD, AtFlags::SYMLINK_NOFOLLOW);
            return match mark {
                Ok(m) if FileType::from_raw_mode(m.st_mode) == FileType::Directory => {
                    Ok(Found::Unfinished)
                }
                Ok(_) | Err(Errno::NOENT) => Ok(Found::Library),
                Err(e) => Err(io(&dir.join(REBUILD), e)),
            };
        }
        Ok(_) => false,
        Err(Errno::NOENT) => true,
        Err(e) => return Err(io(&dir.join(FILE), e)),
    };
    let (mut own, mut other) = (false, false);
    for e in rustix::fs::Dir::read_from(&fd).map_err(|e| io(dir, e))? {
        let e = e.map_err(|e| io(dir, e))?;
        match e.file_name().to_bytes() {
            b"." | b".." => {}
            n if n == FILE.as_bytes() => {}
            b"vernicia.db-journal" => own |= absent,
            n if OWN_NAMES.iter().any(|o| o.as_bytes() == n) => own = true,
            _ => other = true,
        }
    }
    if absent && other && !own {
        return Err(Error::new(
            Kind::Foreign,
            format!(
                "the folder {} has files but no {FILE}: it is not the folder of a vernicia library",
                dir.display()
            ),
        ));
    }
    Ok(match how {
        How::New if !own => Found::New,
        _ => Found::Lost,
    })
}

/// The wait of an open for the lock of the library folder.
const LIBRARY_LOCK_WAIT: Duration = Duration::from_secs(1);

/// The lock of an open library: `flock` on a new descriptor of the library folder, for the life of [`Db`]. It makes no
/// file. Each open holds it shared. [`How::Rebuild`] needs it alone (LIB-048), until the rebuild ends: a process that
/// still has the deleted database open deletes `vernicia.db-wal` by its path at its close (SQLite), and that would be
/// the `-wal` of the new database. `None` on a file system with no flock.
fn library_lock(lib_fd: &OwnedFd, how: How, library: &Path) -> Result<Option<OwnedFd>, Error> {
    let op = match how {
        How::Rebuild | How::Finish => FlockOperation::NonBlockingLockExclusive,
        How::New | How::Existing => FlockOperation::NonBlockingLockShared,
    };
    match dir_lock_as(lib_fd, LIBRARY_LOCK_WAIT, op) {
        Err(Errno::WOULDBLOCK) => Err(busy(library)),
        lock => Ok(lock.ok()),
    }
}

fn busy(library: &Path) -> Error {
    Error::new(
        Kind::Busy,
        format!("{}: the library is open", library.display()),
    )
}

/// A connection, the device and inode of its file, and the [`stamp`] of the file.
type Refusable = (Connection, (u64, u64), Option<String>);

/// Opens the database file `name` in the folder `dir_fd` with the path `dir`, and makes an empty file when it is absent.
/// The file and its `-wal` stay as they are when the connection closes: the caller can refuse the database.
fn open_refusable(dir_fd: &OwnedFd, name: &str, dir: &Path) -> Result<Refusable, Error> {
    let path = dir.join(name);
    // Before the database file is made: a refused open of a new library leaves no empty database file.
    let wal = check_side_files(dir_fd, name, dir)?;
    let db_fd = private_file(dir_fd, name, &path, false)?;
    let conn = open_pinned(dir_fd, name, &path)?;
    let id = same_file(&db_fd, dir_fd, name, &path)?;
    let stamp = stamp(&db_fd, "", AtFlags::EMPTY_PATH, &path)?;
    // No checkpoint of the -wal into the file when the connection closes.
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)
        .map_err(sql)?;
    configure(&conn)?;
    // A -wal with pages changes the database without a change of the file, so the mark does not apply.
    Ok((conn, id, stamp.filter(|_| !wal)))
}

/// LIB-048: the key of the database file when it is damaged, else `None`. It always runs the integrity check: the mark
/// does not see damage that came with no write. SQLite reads the file first, with its locks: a good database needs no
/// copy. `Corrupt` counts only after the check of a copy ([`check_copy`]). An error of the copy is the error of the
/// open. Each other error gives `None`, and the open that follows reports it.
fn is_damaged(dir_fd: &OwnedFd, dir: &Path) -> Result<Option<FileKey>, Error> {
    let r = open_refusable(dir_fd, FILE, dir)
        .and_then(|(conn, ..)| check(&conn, MIGRATIONS).and_then(|_| integrity_check(&conn)));
    match r {
        Err(e) if e.kind == Kind::Corrupt => check_copy(dir_fd, dir).map(Some),
        _ => Ok(None),
    }
}

/// Tells a database file from another file at its name, and from the same file with new content: device, inode, size
/// and the time of the last write. A rename keeps it.
type FileKey = (u64, u64, i64, i64);

// The fields have other types on some targets.
#[allow(clippy::useless_conversion, clippy::unnecessary_cast)]
fn file_key(st: &rustix::fs::Stat) -> FileKey {
    let (dev, ino) = (u64::from(st.st_dev), u64::from(st.st_ino));
    (dev, ino, st.st_size as i64, mtime_ns(st))
}

/// LIB-048: the folder below `.vernicia` for the copy of a database that SQLite calls damaged ([`check_copy`]).
const CHECK: &str = "check";

/// The name of the copy in [`CHECK`].
const COPY: &str = "copy.db";

/// The side files of a SQLite database, after the database file itself.
const SUFFIXES: [&str; 4] = ["", "-wal", "-shm", "-journal"];

/// The most bytes of a database and its `-wal` that [`check_copy`] copies. The library with 500,000 photos needs less
/// than a tenth of it.
pub(crate) const CHECK_MAX: u64 = 16 << 30;

/// LIB-048: the key of the database file of `.vernicia` (`dir_fd`, with the path `dir`) when a copy of it is damaged,
/// else an error. SQLite gives `SQLITE_CORRUPT` also for a read that failed (`EIO`, a short read), so its verdict on the
/// file says nothing about the bytes. The copy has the bytes of plain reads that all succeeded, and SQLite checks the
/// copy. A failed or short read, a write while the copy ran and a good copy give [`Kind::Io`]. A full disk gives
/// [`Kind::Full`].
///
/// The lock of `.vernicia` lets one check run at a time. A second open waits for it, and then makes its own copy.
///
/// The copy is in `.vernicia`: it needs the space that a new database needs too, and the content of the database gets
/// no new place on another drive.
// ponytail: a read of the copy itself can fail one time and be good in the second read. The pages are in memory after
// the write, so this needs a full memory too. An own SQLite VFS that keeps the read errors would close it.
fn check_copy(dir_fd: &OwnedFd, dir: &Path) -> Result<FileKey, Error> {
    let shown = dir.join(CHECK);
    let lock = dir_lock(dir_fd, MIGRATION_LOCK_WAIT);
    if matches!(lock, Err(Errno::WOULDBLOCK)) {
        return Err(busy(dir));
    }
    let to = private_dir(dir_fd, CHECK, &shown)?;
    // Also the copy of a process that a kill ended.
    clear_check(&to);
    let r = copy_database(dir_fd, dir, &to, CHECK_MAX).and_then(|(key, hashes)| {
        let verdict = open_refusable(&to, COPY, &shown)
            .and_then(|(conn, ..)| check(&conn, MIGRATIONS).and_then(|_| integrity_check(&conn)));
        match verdict {
            Ok(()) => Err(Error::new(
                Kind::Io,
                "a read of the database failed, and the database is not damaged",
            )),
            Err(e) if e.kind == Kind::Corrupt => {
                for (s, hash) in ["", "-wal"].into_iter().zip(hashes) {
                    let name = format!("{COPY}{s}");
                    if let Some(want) = hash
                        && read_all(&to, &name, &shown, |_| Ok(()))?.1 != want
                    {
                        let text = format!("{}: another content than before", name);
                        return Err(Error::new(Kind::Io, text));
                    }
                }
                Ok(key)
            }
            Err(e) => Err(e),
        }
    });
    clear_check(&to);
    let _ = rustix::fs::unlinkat(dir_fd, CHECK, AtFlags::REMOVEDIR);
    r
}

/// Deletes the copy of [`check_copy`] in its folder `to`. Only a caller with the lock of `.vernicia` calls it.
fn clear_check(to: &OwnedFd) {
    for s in SUFFIXES {
        let _ = rustix::fs::unlinkat(to, format!("{COPY}{s}"), AtFlags::empty());
    }
}

/// Deletes the folder [`CHECK`] that a killed process left. A good database makes no copy, so [`check_copy`] does not
/// delete it. With no such folder, this is one failed open. A check that runs holds the lock, and its folder stays. It
/// also stays on a file system with no flock.
pub(crate) fn remove_old_check(dir_fd: &OwnedFd, dir: &Path) {
    if let Ok(Some(to)) = existing_dir(dir_fd, CHECK, &dir.join(CHECK))
        && let Ok(_lock) = dir_lock(dir_fd, Duration::ZERO)
    {
        clear_check(&to);
        let _ = rustix::fs::unlinkat(dir_fd, CHECK, AtFlags::REMOVEDIR);
    }
}

/// The key of a database file, and the sha256 of it and of its `-wal`.
type Copied = (FileKey, [Option<Vec<u8>>; 2]);

/// Copies the database file and the `-wal` of `.vernicia` to [`COPY`] in the folder `to`. Fails when they have more than
/// `max` bytes, and when one of them changed while the copy ran.
fn copy_database(dir_fd: &OwnedFd, dir: &Path, to: &OwnedFd, max: u64) -> Result<Copied, Error> {
    use std::io::Write;
    let names = ["", "-wal"].map(|s| format!("{FILE}{s}"));
    let key = |name: &str| match rustix::fs::statat(dir_fd, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Some(file_key(&st))),
        Err(Errno::NOENT) => Ok(None),
        Err(e) => Err(io(&dir.join(name), e)),
    };
    let keys = [key(&names[0])?, key(&names[1])?];
    let changed = || {
        let text = format!(
            "{}: another program changes it now",
            dir.join(FILE).display()
        );
        Error::new(Kind::Io, text)
    };
    let main = keys[0].ok_or_else(changed)?;
    let size: i64 = keys.iter().flatten().map(|k| k.2).sum();
    if u64::try_from(size).is_ok_and(|s| s > max) {
        let text = format!("{}: {size} bytes are too many for a check", dir.display());
        return Err(Error::new(Kind::Io, text));
    }
    let mut hashes = [None, None];
    for ((name, suffix), (want, hash)) in names
        .iter()
        .zip(["", "-wal"])
        .zip(keys.iter().zip(&mut hashes))
    {
        let Some(want) = want else { continue };
        let shown = dir.join(CHECK).join(format!("{COPY}{suffix}"));
        let copy = private_file(to, &format!("{COPY}{suffix}"), &shown, true)?;
        let mut copy = std::fs::File::from(copy);
        let write = |b: &[u8]| {
            copy.write_all(b)
                .map_err(|e| io(&shown, Errno::from_io_error(&e).unwrap_or(Errno::IO)))
        };
        let (got, sha) = read_all(dir_fd, name, dir, write)?;
        if got != *want {
            return Err(changed());
        }
        *hash = Some(sha);
    }
    if [key(&names[0])?, key(&names[1])?] != keys {
        return Err(changed());
    }
    Ok((main, hashes))
}

/// Reads the regular file `name` of `dir` to its end with plain reads, and gives each part to `each`. Gives the key and
/// the sha256 of the file. Fewer or more bytes than the size of the file are an error. `std::io::copy` is not usable: the
/// kernel then copies the file with no read (`copy_file_range`).
fn read_all(
    dir: &OwnedFd,
    name: &str,
    shown: &Path,
    mut each: impl FnMut(&[u8]) -> Result<(), Error>,
) -> Result<(FileKey, Vec<u8>), Error> {
    use std::io::Read;
    let shown = shown.join(name);
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| io(&shown, e))?;
    let st = rustix::fs::fstat(&fd).map_err(|e| io(&shown, e))?;
    let key = file_key(&st);
    let fail = |why: String| Error::new(Kind::Io, format!("{}: {why}", shown.display()));
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(fail("not a file".into()));
    }
    let mut file = std::fs::File::from(fd);
    let (mut sha, mut done, mut buf) = (Sha256::new(), 0i64, vec![0; 1 << 20]);
    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(fail(e.to_string())),
        };
        done += n as i64;
        if done > key.2 {
            break;
        }
        sha.update(&buf[..n]);
        each(&buf[..n])?;
    }
    if done != key.2 {
        return Err(fail(format!("read {done} bytes of {}", key.2)));
    }
    Ok((key, sha.finalize().to_vec()))
}

/// The highest name in the old trash that a rebuild accepts as an item id. A higher name stops the rebuild: there would
/// be no space for new ids above it, and a new item could get the id of that folder. [`SEQ_MAX`] leaves space for new
/// ids above this cap.
const TRASH_ID_MAX: i64 = 1 << 52;

/// LIB-048: makes `.vernicia` (`dir_fd`, with the path `dir`) ready for a new database. For a lost or `damaged`
/// database, it moves each old file that the new database would read, replace or delete into the folder [`REBUILD`].
/// Else the rebuild goes on with the database that exists, or the library is new. Gives the highest item id that has a folder in the trash.
///
/// Set aside: a damaged or empty database file and the side files of SQLite ([`move_database`]), the temp files (the
/// recovery of the import deletes them), the backups (a migration replaces one) and a damaged library id with its temp
/// files (`Db::library_id` replaces them). The trash, a valid library id and each unknown name stay. No file goes, and
/// no name is replaced. The moves are on the disk before this function ends: SQLite must never find an old `-wal` next
/// to the new database.
fn prepare_rebuild(
    dir_fd: &OwnedFd,
    dir: &Path,
    found: Found,
    damaged: Option<FileKey>,
) -> Result<i64, Error> {
    let floor = highest_trash_id(dir_fd, dir)?;
    let shown = dir.join(REBUILD);
    let to = private_dir(dir_fd, REBUILD, &shown)?;
    failpoint!("rebuild-after-mark");
    // The adopt that follows makes the list again.
    let _ = rustix::fs::unlinkat(&to, UNREAD, AtFlags::empty());
    let sync = || -> Result<(), Error> {
        for (fd, path) in [(&to, shown.as_path()), (dir_fd, dir)] {
            rustix::fs::fsync(fd).map_err(|e| io(path, e))?;
        }
        Ok(())
    };
    // The mark is on the disk before a file moves, and before a new database. With no file to move, an error is no
    // reason to refuse the library: some file systems have no fsync for a folder.
    let synced = sync();
    if found != Found::Lost && damaged.is_none() {
        return Ok(floor);
    }
    synced?;
    move_database(dir_fd, dir, &to, damaged, &sync).inspect_err(|_| {
        // The mark goes only when this call made it, and only when it is empty.
        if found == Found::Library {
            let _ = rustix::fs::unlinkat(dir_fd, REBUILD, AtFlags::REMOVEDIR);
        }
    })?;
    let mut names = vec![crate::import::TMP.to_owned(), BACKUP_DIR.to_owned()];
    if read_id(dir_fd).is_none() {
        names.push(ID_FILE.to_owned());
    }
    names.extend(id_temps(dir_fd).map_err(|e| io(dir, e))?);
    for name in names {
        let free = (0u32..).map(|n| match n {
            0 => name.clone(),
            n => format!("{name}-{n}"),
        });
        match rename_free(dir_fd, &name, &to, free) {
            Ok(_) => failpoint!("rebuild-after-move"),
            Err(Errno::NOENT) => {}
            Err(e) => return Err(io(&dir.join(&name), e)),
        }
    }
    failpoint!("rebuild-after-moves");
    sync()?;
    Ok(floor)
}

/// Moves the database file and its side files from `.vernicia` (`dir_fd`, with the path `dir`) into the folder `to`.
/// They keep names that belong together, so that SQLite can still read an old database with its own `-wal`:
/// `vernicia.db` and `vernicia.db-wal`, else `vernicia.db-1` and `vernicia.db-1-wal`. No name is replaced.
///
/// The database file goes first and is on the disk there (`sync`) before a side file moves. After a stop, the database
/// is thus lost and never one with no `-wal`, which can look good and be old. The next call then gives the side files
/// the number of the database file that went before them.
///
/// The file that moved must be the file with the key `checked`: another program can put a good copy at the name after
/// the check. Such a file goes back, and nothing else moves.
fn move_database(
    dir_fd: &OwnedFd,
    dir: &Path,
    to: &OwnedFd,
    checked: Option<FileKey>,
    sync: &dyn Fn() -> Result<(), Error>,
) -> Result<(), Error> {
    let there =
        |fd: &OwnedFd, name: &str| match rustix::fs::statat(fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(_) => Ok(true),
            Err(Errno::NOENT) => Ok(false),
            Err(e) => Err(io(&dir.join(name), e)),
        };
    let target = |n: u32, suffix: &str| match n {
        0 => format!("{FILE}{suffix}"),
        n => format!("{FILE}-{n}{suffix}"),
    };
    let mut here = Vec::new();
    for s in SUFFIXES {
        if there(dir_fd, &format!("{FILE}{s}"))? {
            here.push(s);
        }
    }
    let mut n = 0;
    // The first number with no file at all. Without a database file here, the number before it when it has space.
    while SUFFIXES
        .iter()
        .map(|s| there(to, &target(n, s)))
        .collect::<Result<Vec<_>, _>>()?
        .contains(&true)
    {
        n += 1;
    }
    if n > 0 && !here.contains(&"") {
        let taken = here.iter().map(|s| there(to, &target(n - 1, s)));
        if !taken.collect::<Result<Vec<_>, _>>()?.contains(&true) {
            n -= 1;
        }
    }
    for s in here {
        let name = format!("{FILE}{s}");
        let new = rename_free(dir_fd, &name, to, std::iter::once(target(n, s)))
            .map_err(|e| io(&dir.join(&name), e))?;
        if s.is_empty() {
            let moved = rustix::fs::statat(to, new.as_str(), AtFlags::SYMLINK_NOFOLLOW)
                .map(|st| file_key(&st));
            if checked.is_some_and(|c| moved != Ok(c)) {
                rename_free(to, &new, dir_fd, std::iter::once(name.clone()))
                    .map_err(|e| io(&dir.join(REBUILD).join(&new), e))?;
                return Err(Error::new(
                    Kind::Io,
                    format!(
                        "{}: another program changed it now",
                        dir.join(&name).display()
                    ),
                ));
            }
            failpoint!("rebuild-after-database");
            sync()?;
        } else {
            failpoint!("rebuild-after-move");
        }
    }
    Ok(())
}

/// Renames `name` in `from` to the first free name of `names` in `to`, and gives that name. It never replaces an entry.
fn rename_free(
    from: &OwnedFd,
    name: &str,
    to: &OwnedFd,
    names: impl Iterator<Item = String>,
) -> rustix::io::Result<String> {
    use rustix::fs::{RenameFlags, renameat_with};
    for new in names {
        match renameat_with(from, name, to, new.as_str(), RenameFlags::NOREPLACE) {
            Err(Errno::EXIST) => {}
            // A file system without `RENAME_NOREPLACE`. The lock of the library keeps other windows away.
            Err(Errno::INVAL) => {
                match rustix::fs::statat(to, new.as_str(), AtFlags::SYMLINK_NOFOLLOW) {
                    Ok(_) => {}
                    Err(Errno::NOENT) => {
                        return renameat_with(from, name, to, new.as_str(), RenameFlags::empty())
                            .map(|()| new);
                    }
                    Err(e) => return Err(e),
                }
            }
            r => return r.map(|()| new),
        }
    }
    Err(Errno::EXIST)
}

/// The highest item id with an entry in the trash, 0 with no trash. An error stops the rebuild: a new item with an old
/// id would share the trash folder of the old item.
fn highest_trash_id(dir_fd: &OwnedFd, dir: &Path) -> Result<i64, Error> {
    let shown = dir.join(crate::item::TRASH);
    let fd = match rustix::fs::openat(
        dir_fd,
        crate::item::TRASH,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(0),
        Err(e) => {
            return Err(Error::new(
                Kind::Unsafe,
                format!("{}: {e}", shown.display()),
            ));
        }
    };
    let mut max = 0;
    for e in rustix::fs::Dir::read_from(&fd).map_err(|e| io(&shown, e))? {
        let e = e.map_err(|e| io(&shown, e))?;
        let name = e.file_name().to_bytes();
        if !name.iter().all(u8::is_ascii_digit) {
            continue;
        }
        let id = str::from_utf8(name).ok().and_then(|n| n.parse().ok());
        let Some(id) = id.filter(|id| *id <= TRASH_ID_MAX) else {
            let name = String::from_utf8_lossy(name);
            return Err(Error::new(
                Kind::TrashId,
                format!(
                    "{} has a number that is too high",
                    shown.join(&*name).display()
                ),
            ));
        };
        max = max.max(id);
    }
    Ok(max)
}

/// The next new item gets an id above `floor`.
fn raise_item_ids(conn: &mut Connection, floor: i64) -> Result<(), Error> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    tx.execute(
        "INSERT INTO sqlite_sequence (name, seq) SELECT 'item', 0 \
         WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'item')",
        [],
    )
    .map_err(sql)?;
    tx.execute(
        "UPDATE sqlite_sequence SET seq = max(seq, ?1) WHERE name = 'item'",
        [floor],
    )
    .map_err(sql)?;
    tx.commit().map_err(sql)
}

/// Logs a warning when other users can rename entries in the library folder: write access for group or other and
/// no sticky bit. A shared folder is a normal setup, so this is no refusal.
fn warn_if_shared(lib_fd: impl AsFd, library: &Path) {
    if let Ok(st) = rustix::fs::fstat(&lib_fd)
        && st.st_mode & 0o022 != 0
        && st.st_mode & 0o1000 == 0
    {
        log(
            Level::Warn,
            "db",
            &format!(
                "other users can write to the library folder {}",
                library.display()
            ),
        );
    }
}

/// VLT-003: only the store can end a lock or an unlock of pictures. Until then, the files of the item can be in the library
/// folder, in the store or in both. A build without the store thus refuses the library. `version` is the schema version.
fn refuse_unfinished_lock(conn: &Connection, version: i64) -> Result<(), Error> {
    // The first version with the table.
    let waits = version >= 5
        && conn
            .query_row("SELECT EXISTS (SELECT 1 FROM vault_op)", [], |r| r.get(0))
            .map_err(sql)?;
    if waits {
        return Err(Error::new(
            Kind::NoVault,
            "a lock or an unlock of pictures did not end",
        ));
    }
    Ok(())
}

/// The settings of each connection, before its first read. `journal_mode` and `synchronous` are set by
/// [`Db::open`].
pub(crate) fn configure(conn: &Connection) -> Result<(), Error> {
    conn.busy_timeout(BUSY_TIMEOUT).map_err(sql)?;
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)
        .map_err(sql)?;
    conn.pragma_update(None, "trusted_schema", false)
        .map_err(sql)?;
    conn.pragma_update(None, "cell_size_check", true)
        .map_err(sql)?;
    // The delete of a row by INSERT OR REPLACE fires the delete triggers: the history guard and the file cleanup.
    conn.pragma_update(None, "recursive_triggers", true)
        .map_err(sql)?;
    // The text of a deleted row must not stay in the free pages (VLT-002).
    conn.pragma_update(None, "secure_delete", true)
        .map_err(sql)?;
    conn.pragma_update(None, "foreign_keys", true).map_err(sql)
}

/// Moves the pages of the `-wal` into the database file and makes the `-wal` empty. `false`: another connection reads
/// from it or writes to it past the busy timeout.
fn empty_wal(conn: &Connection) -> Result<bool, Error> {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        r.get::<_, i64>(0)
    })
    .map(|busy| busy == 0)
    .map_err(sql)
}

/// The value of the option `secure-delete` of the index after the end of [`Db::drop_old_text`]. For SQLite, each value
/// above 0 is on. The value 1 is there while the work runs.
const TEXT_DROPPED: i64 = 2;

/// [`Db::drop_old_text`] on the write connection. `dir` is the folder of the database, and `memory` is the free memory.
fn drop_old_text(
    conn: &mut Connection,
    dir: &OwnedFd,
    memory: u64,
    cancel: &Arc<AtomicBool>,
) -> Result<bool, Error> {
    let sign: Option<i64> = conn
        .query_row(
            "SELECT v FROM item_fts_config WHERE k = 'secure-delete' AND typeof(v) = 'integer'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    if sign == Some(TEXT_DROPPED) {
        return empty_wal(conn);
    }
    // The new index and the new database go through the `-wal` into the file.
    let used = used_bytes(conn)?;
    let need = used.saturating_mul(2).saturating_add(BACKUP_SPARE);
    let fs = rustix::fs::fstatvfs(dir).map_err(|e| io(Path::new(DIR), e))?;
    let free = fs.f_bavail.saturating_mul(fs.f_frsize);
    if need > free {
        return Err(Error::new(
            Kind::Full,
            format!("the work on the database needs {need} bytes, the file system has {free} free"),
        ));
    }
    // Measured: 1.1 times the pages in use.
    let need = used.saturating_add(used / 4).saturating_add(BACKUP_SPARE);
    if need > memory {
        return Err(Error::new(
            Kind::Memory,
            format!(
                "The work on the database needs {} MB of free memory, and {} MB are free. Close other programs and \
                 try again.",
                need >> 20,
                memory >> 20
            ),
        ));
    }
    // The VACUUM writes a full copy of the database to a temp file. In the memory, the names of all pictures go to no
    // other file system.
    conn.pragma_update(None, "temp_store", "memory")
        .map_err(sql)?;
    let done = with_cancel(
        conn,
        // One transaction: no other process can write the index between the option and the rebuild, or after them
        // without the option.
        "BEGIN IMMEDIATE; \
         INSERT INTO item_fts (item_fts, rank) VALUES ('secure-delete', 1); \
         INSERT INTO item_fts (item_fts) VALUES ('rebuild'); \
         COMMIT",
        cancel,
        || failpoint!("old-text-in-index"),
    )
    .and_then(|()| {
        failpoint!("old-text-after-index");
        with_cancel(conn, "VACUUM", cancel, || failpoint!("old-text-in-vacuum"))?;
        failpoint!("old-text-after-vacuum");
        // Last: the sign is never there without the work.
        conn.execute(
            "INSERT INTO item_fts (item_fts, rank) VALUES ('secure-delete', ?1)",
            [TEXT_DROPPED],
        )
        .map(drop)
        .map_err(sql)
    });
    failpoint!("old-text-after-sign");
    let reset = conn
        .pragma_update(None, "temp_store", "default")
        .map_err(sql);
    // Also after an error: the `-wal` can be as large as the database.
    let empty = empty_wal(conn);
    failpoint!("old-text-after-checkpoint");
    done.and(reset).and(empty)
}

/// Runs one transaction. `cancel` stops it, and the database stays as before. `at_work` runs again and again during
/// the statement.
fn with_cancel(
    conn: &mut Connection,
    text: &str,
    cancel: &Arc<AtomicBool>,
    at_work: impl Fn() + Send + 'static,
) -> Result<(), Error> {
    let stop = Arc::clone(cancel);
    conn.progress_handler(
        1000,
        Some(move || {
            at_work();
            stop.load(Ordering::Relaxed)
        }),
    )
    .map_err(sql)?;
    let done = conn
        .execute_batch(text)
        .map_err(|e| match e.sqlite_error_code() {
            Some(rusqlite::ErrorCode::OperationInterrupted) => {
                Error::new(Kind::Cancelled, "the work on the database was cancelled")
            }
            Some(rusqlite::ErrorCode::DatabaseBusy) => Error::new(
                Kind::Busy,
                "another vernicia window or process works with the library now. Try again.",
            ),
            _ => sql(e),
        });
    let reset = conn.progress_handler(0, None::<fn() -> bool>).map_err(sql);
    if !conn.is_autocommit() {
        conn.execute_batch("ROLLBACK").map_err(sql)?;
    }
    reset.and(done)
}

/// `PRAGMA data_version` of `conn`. It changes when another connection commits to the database, never for a
/// commit of `conn`.
fn data_version(conn: &Connection) -> Result<i64, Error> {
    conn.pragma_query_value(None, "data_version", |r| r.get(0))
        .map_err(sql)
}

pub fn user_version(conn: &Connection) -> Result<i64, Error> {
    conn.pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(sql)
}

/// Refuses a database that fails `PRAGMA integrity_check`. Unlike `quick_check`, it also compares each index with
/// its table.
pub(crate) fn integrity_check(conn: &Connection) -> Result<(), Error> {
    let mut s = conn.prepare("PRAGMA integrity_check").map_err(sql)?;
    let rows: Vec<String> = s
        .query_map([], |r| r.get(0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    if rows == ["ok"] {
        Ok(())
    } else {
        Err(Error::new(
            Kind::Corrupt,
            format!(
                "the database is damaged: {}",
                rows.into_iter().take(3).collect::<Vec<_>>().join("; ")
            ),
        ))
    }
}

/// LIB-048: `e`, or another error when `e` is [`Kind::Corrupt`] and the bytes of the database of `library` do not
/// confirm it ([`check_copy`]). It copies the database: call it on a worker thread.
pub fn confirm_damage(library: &Path, e: Error) -> Error {
    if e.kind != Kind::Corrupt {
        return e;
    }
    let dir = library.join(DIR);
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    rustix::fs::open(&dir, flags, Mode::empty())
        .map_err(|e| io(&dir, e))
        .and_then(|fd| check_copy(&fd, &dir))
        .err()
        .unwrap_or(e)
}

/// The mark text of the database file `name` in `dir` (`""` with [`AtFlags::EMPTY_PATH`]: the file `dir`): device,
/// inode, birth time, size, change time of the data and change time of the inode, in nanoseconds. The birth time tells
/// a new file with a reused inode number from the checked file. The size and the times change with each write, also
/// a copy that keeps the old times (the inode change time). `None` when the file system gives no birth time.
fn stamp(
    dir: impl AsFd,
    name: &str,
    flags: AtFlags,
    shown: &Path,
) -> Result<Option<String>, Error> {
    use rustix::fs::StatxFlags;
    let st = rustix::fs::statx(
        dir,
        name,
        flags,
        StatxFlags::BASIC_STATS | StatxFlags::BTIME,
    )
    .map_err(|e| io(shown, e))?;
    Ok((st.stx_mask & StatxFlags::BTIME.bits() != 0).then(|| {
        format!(
            "{} {} {} {} {} {} {} {} {}",
            rustix::fs::makedev(st.stx_dev_major, st.stx_dev_minor),
            st.stx_ino,
            st.stx_btime.tv_sec,
            st.stx_btime.tv_nsec,
            st.stx_size,
            st.stx_mtime.tv_sec,
            st.stx_mtime.tv_nsec,
            st.stx_ctime.tv_sec,
            st.stx_ctime.tv_nsec
        )
    }))
}

/// The text of the mark of the canonical `library`, or `None` when the mark or its folders do not exist. Makes
/// nothing. A state folder that cannot be opened gives a warning and `None`. An unsafe mark or mark folder gives
/// `Unsafe`.
fn read_mark(state_home: &Path, library: &Path) -> Result<Option<Vec<u8>>, Error> {
    let state_fd = match rustix::fs::open(
        state_home,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => {
            log(
                Level::Warn,
                "db",
                &format!("the state folder {}: {e}", state_home.display()),
            );
            return Ok(None);
        }
    };
    let shown = check_mark(state_home, library);
    let checked = shown.parent().unwrap_or(state_home);
    let app = checked.parent().unwrap_or(state_home);
    let Some(app_fd) = existing_dir(&state_fd, "vernicia", app)? else {
        return Ok(None);
    };
    let Some(checked_fd) = existing_dir(&app_fd, "checked", checked)? else {
        return Ok(None);
    };
    let mark = match rustix::fs::openat(
        &checked_fd,
        mark_name(library),
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => fd,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => {
            return Err(Error::new(
                Kind::Unsafe,
                format!("{}: {e}", shown.display()),
            ));
        }
    };
    secure(&mark, FileType::RegularFile, true, &shown)?;
    let mut old = [0u8; 256];
    let n = rustix::io::read(&mark, &mut old).map_err(|e| io(&shown, e))?;
    Ok(Some(old[..n].to_vec()))
}

/// Writes `stamp` to the mark of the canonical `library`. Makes the state folder, `vernicia/` and `checked/` with
/// mode 0700 and the mark with mode 0600, with the checks of `.vernicia`.
fn write_mark(state_home: &Path, library: &Path, stamp: &str) -> Result<(), Error> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(state_home)
        .map_err(|e| Error::new(Kind::Io, format!("{}: {e}", state_home.display())))?;
    let state_fd = rustix::fs::open(
        state_home,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| io(state_home, e))?;
    let shown = check_mark(state_home, library);
    let checked = shown.parent().unwrap_or(state_home);
    let app_fd = private_dir(
        &state_fd,
        "vernicia",
        checked.parent().unwrap_or(state_home),
    )?;
    let checked_fd = private_dir(&app_fd, "checked", checked)?;
    let mark = private_file(&checked_fd, &mark_name(library), &shown, false)?;
    rustix::fs::ftruncate(&mark, 0).map_err(|e| io(&shown, e))?;
    rustix::io::pwrite(&mark, stamp.as_bytes(), 0).map_err(|e| io(&shown, e))?;
    Ok(())
}

/// Runs [`integrity_check`] when the mark of the canonical `library` ([`check_mark`]) does not hold `stamp`. Thus a
/// new or changed database file, also a copied library, gets a check. With no stamp, the check runs at each open.
/// After a pass, it writes `stamp` to the mark. When the mark cannot be written, it logs a warning: the check then
/// runs at each open, and the library still opens.
fn integrity_check_once(
    conn: &Connection,
    state_home: &Path,
    library: &Path,
    stamp: Option<&str>,
) -> Result<(), Error> {
    let old = read_mark(state_home, library)?;
    if let Some(want) = stamp
        && old.as_deref() == Some(want.as_bytes())
    {
        return Ok(());
    }
    integrity_check(conn)?;
    if let Some(want) = stamp
        && let Err(e) = write_mark(state_home, library, want)
    {
        log(
            Level::Warn,
            "db",
            &format!("cannot write the integrity check mark, the check runs at each open: {e}"),
        );
    }
    Ok(())
}

type Schema = Vec<(String, String, String, Option<String>)>;

/// The statistics tables that ANALYZE of another program makes, with the exact SQL text of SQLite (analyze.c).
const STAT_TABLES: [(&str, &str); 2] = [
    ("sqlite_stat1", "CREATE TABLE sqlite_stat1(tbl,idx,stat)"),
    (
        "sqlite_stat4",
        "CREATE TABLE sqlite_stat4(tbl,idx,neq,nlt,ndlt,sample)",
    ),
];

/// Each schema object, except a statistics table of [`STAT_TABLES`] with exactly its SQL text. vernicia never runs
/// ANALYZE. Another program can run it, and the integrity check covers the root page of such a table. Each other
/// form of a statistics name is a foreign object.
fn schema(conn: &Connection) -> Result<Schema, Error> {
    let mut s = conn
        .prepare(
            "SELECT type, name, tbl_name, sql FROM sqlite_schema WHERE NOT (type = 'table' AND tbl_name = name \
             AND ((name = ?1 AND sql IS ?2) OR (name = ?3 AND sql IS ?4))) ORDER BY name",
        )
        .map_err(sql)?;
    let [(n1, s1), (n4, s4)] = STAT_TABLES;
    s.query_map([n1, s1, n4, s4], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
    .map_err(sql)?
    .collect::<Result<_, _>>()
    .map_err(sql)
}

/// The schema of `migrations[..version]`, made in memory.
fn expected_schema(migrations: &[&str], version: usize) -> Result<Schema, Error> {
    let m = Connection::open_in_memory().map_err(sql)?;
    for s in &migrations[..version] {
        m.execute_batch(s).map_err(sql)?;
    }
    schema(&m)
}

/// The highest AUTOINCREMENT value that a database can hold: an id above it is not exact as a float (2^53).
pub const SEQ_MAX: i64 = 1 << 53;

/// Checks that `conn` is an empty database or a vernicia database with exactly the schema of its version.
/// Returns the version. Writes nothing. One read transaction: between two reads, a migration of another connection
/// would give a wrong error. The application id and the version come first: they need no schema, so a damaged database
/// of another program or of a newer version is never [`Kind::Corrupt`].
pub(crate) fn check(conn: &Connection, migrations: &[&str]) -> Result<i64, Error> {
    let _read = conn.unchecked_transaction().map_err(sql)?;
    let foreign =
        |why: String| Error::new(Kind::Foreign, format!("not a vernicia database: {why}"));
    let version = user_version(conn)?;
    let app: i64 = conn
        .pragma_query_value(None, "application_id", |r| r.get(0))
        .map_err(sql)?;
    if version < 0 {
        return Err(foreign(format!("schema version {version}")));
    }
    if version == 0 {
        let not_empty = || foreign("schema version 0, but the file is not empty".into());
        if app != 0 {
            return Err(not_empty());
        }
        let objects: i64 = conn
            .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r.get(0))
            // Each database of vernicia with a table has its application id.
            .map_err(|e| match sql(e) {
                e if e.kind == Kind::Corrupt => not_empty(),
                e => e,
            })?;
        return if objects == 0 {
            Ok(0)
        } else {
            Err(not_empty())
        };
    }
    if app != APPLICATION_ID {
        return Err(foreign(format!("application id {app:#x}")));
    }
    let known = migrations.len() as i64;
    if version > known {
        return Err(Error::new(
            Kind::Newer,
            format!(
                "the database has schema version {version}, this program knows only up to {known}; update vernicia"
            ),
        ));
    }
    if schema(conn)? != expected_schema(migrations, version as usize)? {
        return Err(foreign(format!(
            "the schema differs from schema version {version}"
        )));
    }
    let seq: Option<i64> = conn
        .query_row("SELECT max(seq) FROM sqlite_sequence", [], |r| r.get(0))
        .map_err(sql)?;
    if seq.is_some_and(|s| s > SEQ_MAX) {
        return Err(foreign(format!("an id counter above {SEQ_MAX}")));
    }
    Ok(version)
}

/// Runs each migration of `migrations` that is newer than the `user_version` of `conn`. `dir` is the `.vernicia`
/// folder. Before each migration, it checks the database ([`check`]). Before a migration of a database with a
/// version above 0, it runs `PRAGMA integrity_check` and copies the database to `<dir>/backup/vernicia-v<old>.db`
/// ([`backup`]). A database that was new (version 0) at the call gets neither. Each migration and its new
/// `user_version` are one transaction, so a failed migration leaves the old version and data. At the end, it checks
/// the database again.
pub fn migrate(conn: &mut Connection, dir: &Path, migrations: &[&str]) -> Result<(), Error> {
    let dir_fd = rustix::fs::open(
        dir,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| Error::new(Kind::Unsafe, format!("{}: {e}", dir.display())))?;
    secure(&dir_fd, FileType::Directory, false, dir)?;
    migrate_in(conn, &dir_fd, dir, migrations, &|| ())
}

/// The wait of a migration for the lock of `.vernicia`: the migration of another open of the same library, with its
/// integrity check and its backup, can take minutes.
const MIGRATION_LOCK_WAIT: Duration = Duration::from_secs(600);

/// [`migrate`] with the checked `.vernicia` folder `dir_fd`. `dir` is its path for messages. Calls `migrates` before
/// the migration of a database with a version above 0.
///
/// It holds `flock(LOCK_EX)` of `.vernicia` from the check of the version to the last commit. Thus a second open of
/// the same library waits, reads the new version and makes no backup. Without the lock, it could read the old version
/// before the commit of the first open, and then replace the backup with a copy of the migrated database.
fn migrate_in(
    conn: &mut Connection,
    dir_fd: &OwnedFd,
    dir: &Path,
    migrations: &[&str],
    migrates: &dyn Fn(),
) -> Result<(), Error> {
    assert_not_ui();
    let mig = |e: rusqlite::Error, v: i64| {
        Error::new(
            Kind::Migration,
            format!("migration to version {}: {e}", v + 1),
        )
    };
    let version = check(conn, migrations)?;
    if version == migrations.len() as i64 {
        return Ok(());
    }
    if version > 0 {
        migrates();
    }
    let _lock = match dir_lock(dir_fd, MIGRATION_LOCK_WAIT) {
        Err(Errno::WOULDBLOCK) => {
            return Err(Error::new(
                Kind::Busy,
                format!("{}: another open holds the lock", dir.display()),
            ));
        }
        // A file system with no flock: the migration runs without the lock.
        lock => lock.ok(),
    };
    // A new database has nothing to check and nothing to back up, also before its later migrations.
    let mut new = check(conn, migrations)? == 0;
    loop {
        let version = check(conn, migrations)?;
        let Some(sql_text) = migrations.get(version as usize) else {
            return Ok(());
        };
        if version > 0 && !new {
            integrity_check(conn)?;
            backup(conn, dir_fd, dir, version)?;
        }
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| mig(e, version))?;
        // On a file system with no flock, another process can have migrated between the check and the transaction.
        if user_version(&tx)? != version {
            // The database is not new any more: the next migration gets its check and its backup.
            new = false;
            continue;
        }
        tx.execute_batch(sql_text).map_err(|e| mig(e, version))?;
        tx.pragma_update(None, "user_version", version + 1)
            .map_err(|e| mig(e, version))?;
        tx.commit().map_err(|e| mig(e, version))?;
        log(
            Level::Info,
            "db",
            &format!("schema migrated to version {}", version + 1),
        );
        failpoint!("db-after-migration");
    }
}

/// Free space that a backup leaves on its file system, on top of its own size.
pub(crate) const BACKUP_SPARE: u64 = 64 << 20;
/// The page size of a database that [`backup`] accepts: the SQLite default.
pub(crate) const BACKUP_PAGE_SIZE: u64 = 4096;

pub(crate) fn pragma_count(conn: &Connection, name: &str) -> Result<u64, Error> {
    conn.pragma_query_value(None, name, |r| r.get::<_, i64>(0))
        .map(|v| v.max(0) as u64)
        .map_err(sql)
}

/// The bytes of the pages in use of the main database.
fn used_bytes(conn: &Connection) -> Result<u64, Error> {
    pragma_count(conn, "page_count")?
        .checked_sub(pragma_count(conn, "freelist_count")?)
        .ok_or_else(|| {
            Error::new(
                Kind::Corrupt,
                "the database is damaged: more free pages than pages",
            )
        })
        .and_then(|n| Ok(n.saturating_mul(pragma_count(conn, "page_size")?)))
}

/// Copies the main database of `conn` to `<dir>/backup/vernicia-v<version>.db` with `VACUUM INTO`, which writes the
/// pages in use only: a database with many free pages gives a small backup. Removes an old file of that name and its
/// journal files first. Refuses a page size other than [`BACKUP_PAGE_SIZE`], and refuses when the file system has
/// less free space than the pages in use and [`BACKUP_SPARE`]. Makes a new file with mode 0600, and SQLite writes it
/// at the path of the `backup` folder descriptor. A failed backup leaves no file.
fn backup(conn: &Connection, dir_fd: &OwnedFd, dir: &Path, version: i64) -> Result<PathBuf, Error> {
    // B7: with large pages, a page of zeros can be a hole of the file system, so a small file of another program
    // gives a large backup. vernicia uses the SQLite default of 4096 bytes.
    let page_size = pragma_count(conn, "page_size")?;
    if page_size != BACKUP_PAGE_SIZE {
        return Err(Error::new(
            Kind::Foreign,
            format!("not a vernicia database: page size {page_size}, not {BACKUP_PAGE_SIZE}"),
        ));
    }
    let shown = dir.join(BACKUP_DIR);
    let backup_fd = private_dir(dir_fd, BACKUP_DIR, &shown)?;
    let name = format!("vernicia-v{version}.db");
    let path = shown.join(&name);
    let clear = || -> Result<(), Error> {
        for suffix in ["", "-journal", "-wal", "-shm"] {
            match rustix::fs::unlinkat(&backup_fd, format!("{name}{suffix}"), AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(io(&path, e)),
            }
        }
        Ok(())
    };
    clear()?;
    let used = used_bytes(conn)?;
    let fs = rustix::fs::fstatvfs(&backup_fd).map_err(|e| io(&shown, e))?;
    let free = fs.f_bavail.saturating_mul(fs.f_frsize);
    if used.saturating_add(BACKUP_SPARE) > free {
        return Err(Error::new(
            Kind::Full,
            format!(
                "backup to {}: it needs {used} bytes and {BACKUP_SPARE} spare bytes, the file system has {free} free",
                path.display()
            ),
        ));
    }
    let fd = private_file(&backup_fd, &name, &path, true)?;
    let made = (|| -> Result<(), Error> {
        vacuum_into(conn, &backup_fd, &name, &shown)?.map_err(|e| {
            let kind = match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::DiskFull) => Kind::Full,
                _ => Kind::Io,
            };
            Error::new(kind, format!("backup to {}: {e}", path.display()))
        })?;
        same_file(&fd, &backup_fd, &name, &path)?;
        Ok(())
    })();
    if let Err(e) = made {
        drop(clear());
        return Err(e);
    }
    Ok(path)
}

type Job = Box<dyn FnOnce(&mut Connection) + Send>;

/// The thread that owns the write connection. Each job runs alone, in the order of `call`.
pub struct Writer {
    jobs: Option<Sender<Job>>,
    thread: Option<JoinHandle<bool>>,
}

impl Writer {
    /// `version` is the [`data_version`] of `conn` after the checks of the open and the change to WAL.
    fn start(mut conn: Connection, version: i64) -> Result<Self, Error> {
        let (jobs, rx) = mpsc::channel::<Job>();
        let thread = std::thread::Builder::new()
            .name("db-writer".into())
            .spawn(move || {
                for job in rx {
                    // A panic drops the open transaction of the job, which rolls it back. This needs
                    // panic=unwind: with panic=abort, a panic of a job stops the process.
                    let r =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job(&mut conn)));
                    if r.is_err() {
                        log(Level::Error, "db", "a writer job panicked");
                    }
                }
                // The last job: true when no other connection committed while this connection was open.
                data_version(&conn).is_ok_and(|v| v == version)
            })
            .map_err(|e| Error::new(Kind::Writer, format!("cannot start the writer: {e}")))?;
        Ok(Self {
            jobs: Some(jobs),
            thread: Some(thread),
        })
    }

    /// Queues `f` for the writer thread. The receiver gets its result. It gets a `RecvError` when the job
    /// panicked. Do not block the UI thread on the receiver.
    pub fn call<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Connection) -> R + Send + 'static,
    ) -> Receiver<R> {
        let (tx, rx) = mpsc::sync_channel(1);
        let job: Job = Box::new(move |c| {
            let _ = tx.send(f(c));
        });
        // The receiver of `jobs` lives until drop, so the send fails only after a writer thread panic outside a job.
        if let Some(j) = &self.jobs {
            let _ = j.send(job);
        }
        rx
    }
}

impl Writer {
    /// Runs the queued jobs, then closes the connection. Returns true when no other connection committed to the
    /// database while the write connection was open. A second call does nothing and returns false.
    fn close(&mut self) -> bool {
        drop(self.jobs.take());
        self.thread
            .take()
            .is_some_and(|t| t.join().unwrap_or(false))
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

/// An owned metadata value (LIB-006, LIB-040).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Edit {
    Title(Option<String>),
    Description(Option<String>),
    /// 0 to 5.
    Rating(u8),
    Favourite(bool),
    Hidden(bool),
    /// The full set of owner tags. Model tags stay.
    Tags(Vec<String>),
}
// ponytail: event, class and people come with the event, class and face code that sets them.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    Owner,
    /// The newer value of a sidecar (LIB-043).
    Sidecar,
    /// A restore of an older value (LIB-045).
    Restore,
}

impl Origin {
    fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::Sidecar => "sidecar",
            Self::Restore => "restore",
        }
    }
}

impl Edit {
    fn field(&self) -> &'static str {
        match self {
            Self::Title(_) => "title",
            Self::Description(_) => "description",
            Self::Rating(_) => "rating",
            Self::Favourite(_) => "favourite",
            Self::Hidden(_) => "hidden",
            Self::Tags(_) => "tags",
        }
    }

    /// The value as it goes into the history. Tags are sorted and joined with a newline.
    fn value(&self) -> rusqlite::types::Value {
        use rusqlite::types::Value;
        let text = |s: &Option<String>| s.clone().map_or(Value::Null, Value::Text);
        match self {
            Self::Title(s) | Self::Description(s) => text(s),
            Self::Rating(r) => Value::Integer(i64::from(*r)),
            Self::Favourite(b) | Self::Hidden(b) => Value::Integer(i64::from(*b)),
            Self::Tags(t) => {
                let mut t = t.clone();
                t.sort();
                t.dedup();
                Value::Text(t.join("\n"))
            }
        }
    }
}

const OWNER_TAGS: &str = "SELECT coalesce(group_concat(name, char(10)), '') FROM (SELECT t.name FROM item_tag it \
     JOIN tag t ON t.id = it.tag_id WHERE it.item_id = ?1 AND it.source = 'owner' ORDER BY t.name)";

/// Sets one owned metadata value of an item. One transaction writes the history row, the new value, the FTS row
/// of a text and the sidecar outbox row. Returns the history id, or `None` when the value does not change.
pub fn apply_edit(
    conn: &mut Connection,
    item_id: i64,
    edit: &Edit,
    origin: Origin,
    group_id: Option<i64>,
) -> Result<Option<i64>, Error> {
    assert_not_ui();
    if let Edit::Tags(tags) = edit
        && let Some(bad) = tags
            .iter()
            .find(|t| t.trim().is_empty() || t.chars().any(char::is_control))
    {
        return Err(Error::new(Kind::BadValue, format!("bad tag name {bad:?}")));
    }
    let field = edit.field();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let old_sql = if field == "tags" {
        OWNER_TAGS.to_owned()
    } else {
        format!("SELECT {field} FROM item WHERE id = ?1")
    };
    let exists: bool = tx
        .query_row("SELECT 1 FROM item WHERE id = ?1", [item_id], |_| Ok(()))
        .optional()
        .map_err(sql)?
        .is_some();
    if !exists {
        return Err(Error::new(Kind::NoItem, format!("no item {item_id}")));
    }
    // A lock of pictures copied the values of the item: this edit would be lost.
    let moves: bool = tx
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM vault_op WHERE item_id = ?1)",
            [item_id],
            |r| r.get(0),
        )
        .map_err(sql)?;
    if moves {
        return Err(Error::new(Kind::Busy, "This picture is in use. Try again."));
    }
    let old: rusqlite::types::Value = tx
        .query_row(&old_sql, [item_id], |r| r.get(0))
        .map_err(sql)?;
    let new = edit.value();
    if old == new {
        return Ok(None);
    }
    let now = now_ms();
    tx.execute(
        "INSERT INTO history (ts, item_id, field, old_value, new_value, origin, group_id) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![now, item_id, field, old, new, origin.as_str(), group_id],
    )
    .map_err(sql)?;
    let history_id = tx.last_insert_rowid();
    failpoint!("db-edit-after-history");
    match edit {
        Edit::Tags(tags) => set_owner_tags(&tx, item_id, tags)?,
        _ => {
            tx.execute(
                &format!("UPDATE item SET {field} = ?2 WHERE id = ?1"),
                params![item_id, new],
            )
            .map_err(|e| match e.sqlite_error_code() {
                Some(rusqlite::ErrorCode::ConstraintViolation) => {
                    Error::new(Kind::BadValue, format!("{field}: {e}"))
                }
                _ => sql(e),
            })?;
        }
    }
    // The index has no rating and no mark.
    if matches!(edit, Edit::Title(_) | Edit::Description(_) | Edit::Tags(_)) {
        refresh_fts(&tx, item_id)?;
    }
    tx.execute(
        "INSERT INTO sidecar_outbox (item_id, queued_ts) VALUES (?1, ?2) \
         ON CONFLICT (item_id) DO UPDATE SET queued_ts = excluded.queued_ts",
        params![item_id, now],
    )
    .map_err(sql)?;
    failpoint!("db-edit-before-commit");
    tx.commit().map_err(sql)?;
    failpoint!("db-edit-after-commit");
    Ok(Some(history_id))
}

fn set_owner_tags(tx: &Transaction, item_id: i64, tags: &[String]) -> Result<(), Error> {
    tx.execute(
        "DELETE FROM item_tag WHERE item_id = ?1 AND source = 'owner'",
        [item_id],
    )
    .map_err(sql)?;
    for t in tags {
        tx.execute("INSERT OR IGNORE INTO tag (name) VALUES (?1)", [t])
            .map_err(sql)?;
        // A model tag with the same name becomes an owner tag.
        tx.execute(
            "INSERT INTO item_tag (item_id, tag_id, source) SELECT ?1, id, 'owner' FROM tag WHERE name = ?2 \
             ON CONFLICT (item_id, tag_id) DO UPDATE SET source = 'owner', confidence = NULL",
            params![item_id, t],
        )
        .map_err(sql)?;
    }
    Ok(())
}

/// Writes the FTS row of an item again from the tables. Each writer of a value that the index has must call it in the
/// same transaction: the name, title, description, tags, event, camera, people and caption. No other code fixes the
/// row later: an edit of a rating or a mark does not write it.
pub fn refresh_fts(tx: &Connection, item_id: i64) -> Result<(), Error> {
    tx.execute("DELETE FROM item_fts WHERE rowid = ?1", [item_id])
        .map_err(sql)?;
    tx.execute(
        "INSERT INTO item_fts (rowid, name, title, description, tags, event, camera, people, caption) \
         SELECT i.id, \
           (SELECT f.name FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = i.id AND v.seq = 0), \
           i.title, i.description, \
           (SELECT group_concat(t.name, ' ') FROM item_tag it JOIN tag t ON t.id = it.tag_id \
              WHERE it.item_id = i.id), \
           (SELECT e.name FROM event e WHERE e.id = i.event_id), \
           (SELECT trim(c.make || ' ' || c.model) FROM camera c WHERE c.id = i.camera_id), \
           (SELECT group_concat(p.name, ' ') FROM face fa JOIN person p ON p.id = fa.person_id \
              WHERE fa.item_id = i.id AND fa.status = 'accepted'), \
           (SELECT group_concat(c.text, ' ') FROM caption c WHERE c.item_id = i.id) \
         FROM item i WHERE i.id = ?1",
        [item_id],
    )
    .map_err(sql)?;
    Ok(())
}

/// A connection to the database file below `dir_fd`. Refused with `Unsafe` when the path names another file than
/// `id` after the open. SQLite opens by path, so another file can be at the path during the open and gone again at
/// the compare. A caller that writes checks the result on a connection that it trusts.
fn open_checked(dir_fd: &OwnedFd, path: &Path, id: (u64, u64)) -> Result<Connection, Error> {
    let conn = open_pinned(dir_fd, FILE, path)?;
    if file_id(dir_fd, FILE, path)? != id {
        return Err(Error::new(
            Kind::Unsafe,
            format!("{}: another file is at this path now", path.display()),
        ));
    }
    Ok(conn)
}

/// Drops the statistics tables through `other` and returns `true` when the checked connection `conn` then sees none.
/// `false` when another program holds the write lock past `STAT_DROP_WAIT`, or when `other` is on another file.
fn drop_statistics(conn: &Connection, other: &Connection) -> Result<bool, Error> {
    other.busy_timeout(STAT_DROP_WAIT).map_err(sql)?;
    match other
        .execute_batch("DROP TABLE IF EXISTS sqlite_stat1; DROP TABLE IF EXISTS sqlite_stat4;")
    {
        Err(rusqlite::Error::SqliteFailure(e, _))
            if e.code == rusqlite::ErrorCode::DatabaseBusy => {}
        r => r.map_err(sql)?,
    }
    let left: i64 = conn
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name IN ('sqlite_stat1', 'sqlite_stat4')",
            [],
            |r| r.get(0),
        )
        .map_err(sql)?;
    Ok(left == 0)
}

#[cfg(test)]
mod tests {
    use super::{Db, Kind, SQLITE_MIN, check_sqlite, drop_statistics, open_pinned, refusal};
    use std::path::Path;

    /// The `VACUUM` needs memory for a full copy. With less, the work stops before its first write. The control: with
    /// enough memory, the same call does the work.
    #[test]
    fn little_memory_stops_the_work_before_a_write() {
        let mut c = rusqlite::Connection::open_in_memory().unwrap();
        for m in super::MIGRATIONS {
            c.execute_batch(m).unwrap();
        }
        let dir = std::fs::File::open("/").unwrap().into();
        let cancel = std::sync::Arc::default();
        let sign = |c: &rusqlite::Connection| -> i64 {
            c.query_row(
                "SELECT count(*) FROM item_fts_config WHERE k = 'secure-delete'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let e = super::drop_old_text(&mut c, &dir, super::BACKUP_SPARE, &cancel).unwrap_err();
        assert_eq!((e.kind, sign(&c)), (Kind::Memory, 0), "{}", e.text);
        super::drop_old_text(&mut c, &dir, 2 * super::BACKUP_SPARE, &cancel).unwrap();
        assert_eq!(sign(&c), 1);
    }

    /// Without `/proc`, the open stops before it makes a folder or a file. The control: the same library opens with
    /// `/proc`.
    #[test]
    fn no_proc_makes_nothing() {
        let lib = std::env::temp_dir().join(format!("vernicia-no-proc-{}", std::process::id()));
        std::fs::create_dir(&lib).unwrap();
        let state = lib.join("state");
        let e = Db::open_in(
            &lib,
            &state,
            super::How::New,
            &|| (),
            Path::new("/nonexistent/proc"),
        )
        .err()
        .map(|e| e.kind);
        let made = std::fs::read_dir(&lib).unwrap().count();
        let control =
            Db::open_in(&lib, &state, super::How::New, &|| (), Path::new("/proc")).map(drop);
        std::fs::remove_dir_all(&lib).unwrap();
        assert_eq!(e, Some(Kind::Io));
        assert_eq!(made, 0);
        control.expect("the control opens");
    }

    /// LIB-048: only damage is `Corrupt`. A lock, no permission, an I/O error and a full disk are not.
    #[test]
    fn only_damage_is_corrupt() {
        use rusqlite::ffi;
        let kind = |code| {
            let e = ffi::Error::new(code);
            super::sql(rusqlite::Error::SqliteFailure(e, None)).kind
        };
        for code in [
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_CORRUPT_INDEX,
            ffi::SQLITE_CORRUPT_VTAB,
            ffi::SQLITE_NOTADB,
        ] {
            assert_eq!(kind(code), Kind::Corrupt, "{code}");
        }
        for code in [
            ffi::SQLITE_BUSY,
            ffi::SQLITE_LOCKED,
            ffi::SQLITE_PERM,
            ffi::SQLITE_AUTH,
            ffi::SQLITE_READONLY,
            ffi::SQLITE_IOERR,
            ffi::SQLITE_IOERR_READ,
            ffi::SQLITE_IOERR_SHORT_READ,
            ffi::SQLITE_CANTOPEN,
            ffi::SQLITE_NOMEM,
            ffi::SQLITE_PROTOCOL,
        ] {
            assert_eq!(kind(code), Kind::Sqlite, "{code}");
        }
        for code in [ffi::SQLITE_FULL, ffi::SQLITE_IOERR_SHMSIZE] {
            assert_eq!(kind(code), Kind::Full, "{code}");
        }
    }

    /// A `.vernicia` in a new folder, with a good database that has rows, and its descriptor.
    fn good_dir(name: &str) -> (std::path::PathBuf, super::OwnedFd) {
        let lib = std::env::temp_dir().join(format!("vernicia-{name}-{}", std::process::id()));
        let dir = lib.join(super::DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let c = rusqlite::Connection::open(dir.join(super::FILE)).unwrap();
        c.execute_batch(&format!(
            "PRAGMA journal_mode = WAL; BEGIN; {} PRAGMA user_version = {}; COMMIT",
            super::MIGRATIONS.concat(),
            super::MIGRATIONS.len()
        ))
        .unwrap();
        drop(c);
        let fd = std::fs::File::open(&dir).unwrap().into();
        (lib, fd)
    }

    /// LIB-048: SQLite gives `SQLITE_CORRUPT` for a read that failed. The database is damaged only when a copy of its bytes
    /// is damaged. A good copy, a copy that failed (a folder at the name of the `-wal` gives an error of `read`) and a file
    /// that is too large are I/O errors. The copy goes, also the copy of a stopped process. Controls: a damaged file
    /// stays `Corrupt`, and another error stays as it is.
    #[test]
    fn a_failed_read_is_no_damage() {
        let (lib, fd) = good_dir("failed-read");
        let dir = lib.join(super::DIR);
        let kind = |kind| super::confirm_damage(&lib, super::Error::new(kind, "x")).kind;
        std::fs::create_dir(dir.join("check")).unwrap();
        std::fs::write(dir.join("check/copy.db"), b"old").unwrap();
        let good = kind(Kind::Corrupt);
        std::fs::create_dir(dir.join("vernicia.db-wal")).unwrap();
        let (wal, other) = (kind(Kind::Corrupt), kind(Kind::Foreign));
        std::fs::remove_dir(dir.join("vernicia.db-wal")).unwrap();
        let size = std::fs::metadata(dir.join(super::FILE)).unwrap().len();
        let to = super::private_dir(&fd, "to", &dir).unwrap();
        let large = super::copy_database(&fd, &dir, &to, size - 1).map(drop);
        let fits = super::copy_database(&fd, &dir, &to, size).map(drop);
        std::fs::write(dir.join(super::FILE), [0xff; 9000]).unwrap();
        let bad = kind(Kind::Corrupt);
        let left = dir.join("check").exists();
        std::fs::remove_dir_all(&lib).unwrap();
        assert_eq!(
            (good, wal, other, bad, left),
            (Kind::Io, Kind::Io, Kind::Foreign, Kind::Corrupt, false)
        );
        assert_eq!(large.map_err(|e| e.kind), Err(Kind::Io));
        assert_eq!(fits.map_err(|e| e.kind), Ok(()));
    }

    /// Two opens find the same damage: the second one waits for the check of the first one, which then deletes the folder of
    /// the copy. Both give `Corrupt`. The test is the first open: it holds the locks until the second one waits.
    #[test]
    fn two_checks_at_once_give_the_same_verdict() {
        let (lib, fd) = good_dir("two-checks");
        let dir = lib.join(super::DIR).canonicalize().unwrap();
        std::fs::write(dir.join(super::FILE), [0xff; 9000]).unwrap();
        let check = dir.join(super::CHECK);
        std::fs::create_dir(&check).unwrap();
        let to = std::fs::File::open(&check).unwrap().into();
        let locks = [&fd, &to].map(|d| super::dir_lock(d, super::Duration::ZERO).unwrap());
        let open = || {
            let fds = std::fs::read_dir("/proc/self/fd").unwrap();
            fds.filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
                .filter(|p| [&dir, &check].contains(&p))
                .count()
        };
        let before = open();
        let second = std::thread::spawn({
            let lib = lib.clone();
            move || super::confirm_damage(&lib, super::Error::new(Kind::Corrupt, "x"))
        });
        // The second check opens its folder, and the same folder again for the lock.
        let end = std::time::Instant::now() + super::Duration::from_secs(20);
        while open() < before + 2 {
            assert!(std::time::Instant::now() < end, "the second check waits");
            std::thread::yield_now();
        }
        std::fs::remove_dir(&check).unwrap();
        drop(locks);
        let e = second.join().unwrap();
        std::fs::remove_dir_all(&lib).unwrap();
        assert_eq!(e.kind, Kind::Corrupt, "{e}");
    }

    /// LIB-048: another program puts a good file at the name after the check, or writes the file again. The rebuild gives
    /// an error, the file is at its name again, and no mark stays. Control: the file of the check goes aside.
    #[test]
    fn a_file_that_changed_after_the_check_goes_back() {
        let (lib, fd) = good_dir("swap");
        let dir = lib.join(super::DIR);
        let file = dir.join(super::FILE);
        let key = || super::file_key(&rustix::fs::stat(&file).unwrap());
        let rebuild = |k| super::prepare_rebuild(&fd, &dir, super::Found::Library, Some(k));
        let old = key();
        let bytes = std::fs::read(&file).unwrap();
        std::fs::write(dir.join("new"), &bytes).unwrap();
        std::fs::rename(dir.join("new"), &file).unwrap();
        let swapped = rebuild(old).map_err(|e| e.kind);
        let back = std::fs::read(&file).ok() == Some(bytes);
        let mark = dir.join(super::REBUILD).exists();
        let old = key();
        std::fs::write(&file, b"another content").unwrap();
        let written = rebuild(old).map_err(|e| e.kind);
        let control = rebuild(key()).map_err(|e| e.kind);
        let aside = dir.join(super::REBUILD).join(super::FILE).is_file();
        std::fs::remove_dir_all(&lib).unwrap();
        assert_eq!((swapped, back, mark), (Err(Kind::Io), true, false));
        assert_eq!((written, control, aside), (Err(Kind::Io), Ok(0), true));
    }

    /// The check reads one state of the database. Another connection commits a migration after the check read the
    /// version and before it reads the application id: the check still gives the old version. Controls: the migration ran,
    /// and the next check gives the new version.
    #[test]
    fn a_migration_next_to_the_check_gives_no_error() {
        use super::{MIGRATIONS, check};
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let dir = std::env::temp_dir().join(format!("vernicia-check-race-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let open = || rusqlite::Connection::open(dir.join("a.db")).unwrap();
        let old = MIGRATIONS.len() as i64;
        let writer = open();
        writer
            .execute_batch(&format!(
                "PRAGMA journal_mode = WAL; BEGIN; {} PRAGMA user_version = {old}; COMMIT",
                MIGRATIONS.concat()
            ))
            .unwrap();
        let new = "CREATE TABLE x (y);";
        let migrations: Vec<&str> = MIGRATIONS.iter().copied().chain([new]).collect();
        let sql = format!("BEGIN; {new} PRAGMA user_version = {}; COMMIT", old + 1);
        let mut writer = Some(writer);
        let mut c = open();
        c.authorizer(Some(move |a: AuthContext<'_>| {
            if let AuthAction::Pragma { pragma_name, .. } = a.action
                && pragma_name == "application_id"
                && let Some(w) = writer.take()
            {
                w.execute_batch(&sql).unwrap();
            }
            Authorization::Allow
        }))
        .unwrap();
        let during = check(&c, &migrations).map_err(|e| e.to_string());
        let after = check(&c, &migrations).map_err(|e| e.to_string());
        drop(c);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!((during, after), (Ok(old), Ok(old + 1)));
    }

    /// `open_pinned` refuses a symlink at the file name. The control: the real file name opens.
    #[test]
    fn open_pinned_refuses_a_symlink() {
        let dir = std::env::temp_dir().join(format!("vernicia-open-pinned-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        drop(rusqlite::Connection::open(dir.join("real.db")).unwrap());
        std::os::unix::fs::symlink(dir.join("real.db"), dir.join("link.db")).unwrap();
        let fd = rustix::fs::open(
            &dir,
            rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::DIRECTORY,
            rustix::fs::Mode::empty(),
        )
        .unwrap();
        open_pinned(&fd, "real.db", &dir).expect("the control opens");
        let e = open_pinned(&fd, "link.db", &dir).expect_err("symlink");
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(e.kind, crate::pinned::Kind::Unsafe, "{e}");
    }

    /// LIB-004, B7: another program puts a symlink at the name of the new backup, right before SQLite opens this file.
    /// SQLite writes nothing at the other end, and the migration gets an error. The control: the next backup.
    #[test]
    fn a_symlink_at_the_new_backup_gets_no_data() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        use std::sync::atomic::{AtomicBool, Ordering};
        for exists in [false, true] {
            let (lib, fd) = good_dir(&format!("backup-link-{exists}"));
            let dir = lib.join(super::DIR);
            let (at, outside) = (dir.join("backup/vernicia-v1.db"), lib.join("outside.db"));
            if exists {
                std::fs::write(&outside, b"").unwrap();
            }
            let mut conn = open_pinned(&fd, super::FILE, &dir).unwrap();
            let swapped = std::sync::Arc::new(AtomicBool::new(false));
            let (done, name, to) = (swapped.clone(), at.clone(), outside.clone());
            // `VACUUM INTO` attaches the new file, and SQLite asks before it.
            conn.authorizer(Some(move |a: AuthContext<'_>| {
                if matches!(a.action, AuthAction::Attach { .. })
                    && name.exists()
                    && !done.swap(true, Ordering::SeqCst)
                {
                    std::fs::remove_file(&name).unwrap();
                    std::os::unix::fs::symlink(&to, &name).unwrap();
                }
                Authorization::Allow
            }))
            .unwrap();
            let e = super::backup(&conn, &fd, &dir, 1).map_err(|e| e.kind);
            let len = std::fs::metadata(&outside).ok().map(|m| m.len());
            let left = std::fs::symlink_metadata(&at).is_ok();
            let control = super::backup(&conn, &fd, &dir, 1).map_err(|e| e.to_string());
            let size = std::fs::metadata(&at).map_or(0, |m| m.len());
            drop(conn);
            std::fs::remove_dir_all(&lib).unwrap();
            assert!(swapped.load(Ordering::SeqCst), "control: the swap");
            assert!(e.is_err());
            assert_eq!((len, left), (exists.then_some(0), false));
            assert_eq!(control, Ok(at));
            assert!(size > 4096, "control: {size}");
        }
    }

    /// A DROP that goes into another file leaves the statistics of the checked file: `drop_statistics` gives
    /// `false`, so the open takes the path of the statistics that stay. The control: the DROP on the checked file.
    #[test]
    fn statistics_drop_on_another_file_is_seen() {
        let dir = std::env::temp_dir().join(format!("vernicia-stat-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        let stats = |name: &str| {
            let c = rusqlite::Connection::open(dir.join(name)).unwrap();
            c.execute_batch(
                "CREATE TABLE t (a); CREATE INDEX t_a ON t (a); INSERT INTO t VALUES (1), (2); ANALYZE;",
            )
            .unwrap();
            c
        };
        let (checked, other) = (stats("checked.db"), stats("other.db"));
        let count = |c: &rusqlite::Connection| -> i64 {
            c.query_row(
                "SELECT count(*) FROM sqlite_schema WHERE name IN ('sqlite_stat1', 'sqlite_stat4')",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(count(&checked), 2);
        let into_other = drop_statistics(&checked, &other).unwrap();
        let (left, other_left) = (count(&checked), count(&other));
        let same = rusqlite::Connection::open(dir.join("checked.db")).unwrap();
        let into_checked = drop_statistics(&checked, &same).unwrap();
        let after = count(&checked);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!into_other);
        assert_eq!((left, other_left), (2, 0));
        assert!(into_checked, "the control");
        assert_eq!(after, 0, "the control");
    }

    /// The bundled SQLite passes. The control: a version below 3.55 is refused.
    #[test]
    fn sqlite_version_check() {
        assert!(check_sqlite(rusqlite::version_number()).is_ok());
        assert!(check_sqlite(SQLITE_MIN).is_ok());
        assert!(check_sqlite(3_054_999).is_err());
    }

    /// A file of another user is refused. The open cannot make one without root, so this tests the rule only.
    /// The control: the same values with the own uid pass.
    #[test]
    fn refusal_rules() {
        assert_eq!(refusal(true, 1000, 1000, 1, true), None);
        assert_eq!(
            refusal(true, 0, 1000, 1, true),
            Some("another user owns it")
        );
        assert_eq!(
            refusal(true, 1001, 1000, 1, false),
            Some("another user owns it")
        );
        assert_eq!(
            refusal(true, 1000, 1000, 2, true),
            Some("it has more than one hard link")
        );
        assert_eq!(
            refusal(true, 1000, 1000, 2, false),
            None,
            "a folder has many links"
        );
        assert_eq!(
            refusal(false, 1000, 1000, 1, true),
            Some("it has the wrong file type")
        );
    }
}
