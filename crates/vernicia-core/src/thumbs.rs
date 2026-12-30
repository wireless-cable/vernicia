//! The thumbnail cache (ARCHITECTURE.md, section 3.4): `thumbs.db` in the cache folder, and the requests that fill
//! it through the pool.
//!
//! The key is the sha256 of the file in the namespace of its library ([`library_key`]) and the generator version. The value is the JPEG bytes from the helper and the
//! perceptual hash. The cache is only a cache: a foreign or corrupt database is deleted and made again. A value from
//! the cache gets the same length check as a helper reply before use. The JPEG bytes are hostile to each consumer, as
//! the bytes of a helper reply are: only a helper decodes them.
//!
//! One cache thread owns the SQLite connection. `Thumbs::request` only sends a message to it, so the caller (the GTK
//! thread) never blocks and never calls SQLite. The cache thread answers a hit at once. On a miss it queues one pool
//! job for each key, also when more requests for the key come before the job ends.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use rusqlite::{
    Connection, ErrorCode, OptionalExtension, Transaction, TransactionBehavior, config::DbConfig,
    ffi, params,
};
use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;
use vernicia_proto::{PHASH_VERSION, jpeg_buf_len};

use crate::db::dir_lock;
use crate::log::{Level, log};
use crate::pinned;
use crate::pool::{Class, JobHandle, Pool};
use crate::previews::Previews;
use crate::work::Count;

/// The longest edge of a thumbnail in pixels.
pub const THUMB_EDGE: u32 = 512;
/// The version of the thumbnail encoder of the helper (scaler, orientation, JPEG quality 85). Increase it when the
/// helper makes other bytes for the same file. `generator()` adds the edge and `PHASH_VERSION`.
pub const ENCODER_VERSION: u32 = 1;
/// The default cap of the cache in bytes: 50 GB. A setting gives the cap later.
pub const DEFAULT_CAP: u64 = 50_000_000_000;
/// The longest JPEG that the cache accepts: the output buffer of a `Thumb` request with `THUMB_EDGE`.
pub fn max_jpeg() -> u64 {
    jpeg_buf_len(THUMB_EDGE)
}

const FILE: &str = "thumbs.db";
const SIDE: [&str; 3] = ["thumbs.db-wal", "thumbs.db-shm", "thumbs.db-journal"];
/// `PRAGMA application_id` of a thumbnail cache: "VTHM".
const APP_ID: i32 = 0x5654_484D;
/// The version of a new cache. From version 4, each write has `secure_delete`: no part of a deleted thumbnail stays in
/// `thumbs.db` after the close of the cache. Before the close, the `-wal` can still have the old pages.
const USER_VERSION: i32 = 4;
/// The version with the same schema and without `secure_delete` before. The open accepts it: a cache is large.
const OLD_VERSION: i32 = 3;
/// `failed.permanent` is 1 after an `Err` reply or a JPEG that fails the length check, and 0 after a crash or a hang.
/// `meta` has the sum of the JPEG lengths in the row with the `id` 1, so that the open needs no scan of `thumb`. The
/// other rows are the sign of [`Place`].
const SCHEMA: &str = "
CREATE TABLE thumb(
    id INTEGER PRIMARY KEY,
    sha256 BLOB NOT NULL,
    gen TEXT NOT NULL,
    jpeg BLOB NOT NULL,
    phash BLOB NOT NULL,
    used INTEGER NOT NULL,
    UNIQUE (sha256, gen)
) STRICT;
CREATE INDEX thumb_used ON thumb(used);
CREATE TABLE failed(
    id INTEGER PRIMARY KEY,
    sha256 BLOB NOT NULL,
    gen TEXT NOT NULL,
    permanent INTEGER NOT NULL,
    tries INTEGER NOT NULL,
    at INTEGER NOT NULL,
    UNIQUE (sha256, gen)
) STRICT;
CREATE TABLE meta(
    id INTEGER PRIMARY KEY,
    total INTEGER NOT NULL
) STRICT;
";
/// The longest wait for a lock of another instance: a SQLite lock, and the lock of the cache folder.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// Eviction deletes at most this many rows in one batch.
const EVICT_BATCH: i64 = 64;
/// A recount of the JPEG lengths reads this many rows in one batch.
const COUNT_BATCH: i64 = 1000;
/// The longest time of one SQLite call of the cache. The progress handler interrupts a longer call.
pub const CALL_LIMIT: Duration = Duration::from_secs(10);
/// The highest `used` value that the open accepts. A higher value comes only from another program, and the open
/// makes the cache again, so that the LRU clock cannot overflow.
const USED_MAX: i64 = 1 << 62;
/// The highest id of a failed mark that the open accepts. A higher id comes only from another program. Near the
/// end of the id range, SQLite gives new marks random ids, and the trim of the failed marks deletes them.
const FAILED_ID_MAX: i64 = 1 << 62;
/// The interrupts in a row of one upkeep batch. After this count, the upkeep waits for its retry time.
const MAX_INTERRUPTS: u32 = 3;
/// The first wait before a retry of the upkeep or of the open. Each failure in a row doubles it, up to `RETRY_MAX`.
const RETRY_FIRST: Duration = Duration::from_secs(60);
const RETRY_MAX: Duration = Duration::from_secs(3600);
/// The most failed marks. The oldest marks above this count are deleted.
pub const FAILED_MAX: i64 = 100_000;
/// A key that failed by a crash or a hang goes to the helper once more after this time.
pub const RETRY_AFTER: Duration = Duration::from_secs(3600);
/// The longest `sha256` and `gen` values that the open accepts, in bytes.
const KEY_LEN: i64 = 32;
/// Writes the sum into `meta`, also when another program deleted the row.
const SET_TOTAL: &str = "INSERT OR REPLACE INTO meta(id, total) VALUES (1, ?1)";
const GEN_MAX: i64 = 64;

/// The generator version of the key: the encoder version, the edge and the hash version. The suffix `-lib` marks the
/// keys of [`library_key`]: the rows with the plain sha256 of an older version never match, and they leave by the
/// LRU eviction. The open deletes their failed marks.
pub fn generator() -> String {
    format!("e{ENCODER_VERSION}-{THUMB_EDGE}px-p{PHASH_VERSION}-lib")
}

/// The namespace of the thumbnails of one library: the sha256 of the canonical library path and the random id of the
/// library (`db::Db::library_id`, a file in `.vernicia`). Thus a copied library with a forged sha256 in its rows cannot
/// put a thumbnail into the namespace of a library at another path. A library that moves gets new thumbnails. A new
/// library at the same path gets a new id, and a library that comes back from a backup at its path keeps its
/// thumbnails. The inode is not part of it: a FUSE, vfat or exFAT folder can get a new inode at each mount.
pub fn namespace(path: &Path, id: &[u8; 16]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    use std::os::unix::ffi::OsStrExt;
    let mut h = Sha256::new();
    h.update(b"vernicia-thumbs\0");
    h.update(id);
    h.update(path.as_os_str().as_bytes());
    h.finalize().into()
}

/// The place of a library: the values of [`namespace`]. The key of a thumbnail has them, so the thumbnails of the time
/// before a move of the library folder, or of an older library id, have other keys, and nobody can find them by a
/// sha256. Thus the first thumbnail that a connection stores also writes a sign into `meta`: the id with the path, and
/// the path with the id. A value that changes, and a new sign in a cache that has thumbnails, become [`MANY`]. A
/// sign with the right values means that the cache has no thumbnail of this library under another key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    /// The rows of `meta`: the id of the row and its value.
    pub(crate) rows: [(i64, i64); 2],
}

/// The sign of a library whose thumbnails can have more than one [`Place`].
const MANY: i64 = -1;
/// The row of `meta` for a thumbnail that came before the place was known. Its value is [`MANY`].
const NO_PLACE: i64 = 2;

impl Place {
    pub fn new(path: &Path, id: &[u8; 16]) -> Self {
        use sha2::{Digest, Sha256};
        use std::os::unix::ffi::OsStrExt;
        // 62 bits, above the fixed rows.
        let number = |kind: &[u8], b: &[u8]| {
            let h = Sha256::new().chain_update(kind).chain_update(b).finalize();
            let n = u64::from_be_bytes(*h.first_chunk().expect("32 bytes"));
            (n >> 2) as i64 + NO_PLACE + 1
        };
        let id = number(b"vernicia-library\0", id);
        let path = number(b"vernicia-path\0", path.as_os_str().as_bytes());
        Self {
            rows: [(id, path), (path, id)],
        }
    }

    /// True when the cache can have thumbnails of this library with other keys.
    fn is_mixed(&self, c: &Connection) -> rusqlite::Result<bool> {
        let empty = !has_thumbs(c)?;
        let sign = |row: i64| {
            c.query_row("SELECT total FROM meta WHERE id = ?1", [row], |r| {
                r.get::<_, i64>(0)
            })
            .optional()
        };
        if empty {
            return Ok(false);
        }
        for (row, value) in self.rows {
            if sign(row)? != Some(value) {
                return Ok(true);
            }
        }
        Ok(sign(NO_PLACE)?.is_some())
    }
}

fn has_thumbs(c: &Connection) -> rusqlite::Result<bool> {
    c.query_row("SELECT EXISTS (SELECT 1 FROM thumb)", [], |r| r.get(0))
}

/// Writes the sign before the first thumbnail of a connection, in the same transaction.
fn write_sign(tx: &Connection, place: Option<Place>) -> rusqlite::Result<()> {
    let rows = place.map_or(vec![(NO_PLACE, MANY)], |p| p.rows.to_vec());
    let new = !has_thumbs(tx)?;
    for (row, value) in rows {
        tx.execute(
            "INSERT INTO meta(id, total) VALUES (?1, ?2) \
             ON CONFLICT (id) DO UPDATE SET total = ?4 WHERE total IS NOT ?3",
            params![row, if new { value } else { MANY }, value, MANY],
        )?;
    }
    Ok(())
}

/// The cache key of the file with `sha256` in the library of `namespace` ([`namespace`]).
pub fn library_key(namespace: &[u8; 32], sha256: &[u8; 32]) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    Sha256::new()
        .chain_update(namespace)
        .chain_update(sha256)
        .finalize()
        .into()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The cache folder is a symlink, not a folder, or not of this user. Or a folder is at the name of a cache file.
    Unsafe,
    Io,
    /// The source file did not open, or it is not a regular file.
    Source,
    /// The source file has another size or modification time than the request gives. Nothing is stored.
    Stale,
    /// The helper gave an `Err` reply or a bad reply. The cache keeps a failed mark for the key and this generator
    /// version.
    Helper,
    /// The helper crashed or hung. The cache keeps a failed mark. After `RETRY_AFTER`, the key goes to the helper
    /// once more. A second crash or hang makes the mark permanent.
    Crash,
    /// The JPEG from the helper failed the length check. The cache keeps a failed mark for the key.
    TooLarge,
    /// The key has a failed mark of this generator version. The helper does not get the file again.
    Failed,
    /// The helper did not run, for example because it did not start. A later request tries again.
    Unavailable,
    /// A HEIC photo, and this build has no HEVC decoder. Nothing is stored.
    NoHeic,
    /// The cache closed before the job ended.
    Closed,
}

pub type Error = crate::error::Error<Kind>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Thumb {
    pub jpeg: Vec<u8>,
    /// The perceptual hash of `PHASH_VERSION`, big-endian.
    pub phash: [u8; 8],
}

/// Why the helper gave no thumbnail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GenError {
    /// The file failed: an `Err` reply or a bad reply. The key gets a permanent failed mark.
    File(String),
    /// The helper crashed, hung past its deadline, or was killed. The key gets a failed mark that `RETRY_AFTER`
    /// later allows one more try.
    Crash(String),
    /// The request did not go out, for example because the helper did not start. No failed mark.
    Unavailable(String),
    /// A HEIC photo, and this build has no HEVC decoder. No failed mark: another build can decode it.
    NoHeic,
}

/// The helper of a pool thread. The platform implementation sends `Op::Thumb` through its helper slot, which has
/// the reply check, the restart and the backoff. The text of an error is for the log.
pub trait Generator {
    fn thumb(&mut self, file: BorrowedFd<'_>, edge: u32) -> Result<Thumb, GenError>;

    /// The JPEG of the stored preview (`core::previews`). True in `stop` ends the request with `Unavailable`.
    fn preview(
        &mut self,
        _file: BorrowedFd<'_>,
        _edge: u32,
        _stop: &Arc<AtomicBool>,
    ) -> Result<Vec<u8>, GenError> {
        Err(GenError::Unavailable("this helper makes no preview".into()))
    }
}

/// The file of a request.
pub enum Source {
    Fd(OwnedFd),
    /// A path opens in the pool job, with no symlink follow. The file must be a regular file with this size and
    /// modification time (nanoseconds), as the library database has them. Else the request fails with `Stale`.
    Path {
        path: PathBuf,
        size: u64,
        mtime_ns: i64,
    },
    /// The file `rel` below the folder `root`, for example a file of the library. Each folder of `rel` opens below
    /// the one before it with no symlink follow (B7), so the file is below `root`. The checks of `Path` apply too.
    Below {
        root: Arc<OwnedFd>,
        rel: PathBuf,
        size: u64,
        mtime_ns: i64,
    },
    /// The caller opens and checks the file. The call runs in a source job of the pool, and only when the cache has no thumbnail.
    Open(OpenFile),
}

/// Opens one file, with the checks of the caller.
pub type OpenFile = Box<dyn FnOnce() -> Result<std::fs::File, crate::db::Error> + Send>;

/// Gets the result of one request on the cache thread. It must not block: the GTK side sends the result to the main
/// context.
pub type Callback = Box<dyn FnOnce(Result<Arc<Thumb>, Error>) + Send>;

/// The JPEG check of a helper reply (`proto::check_reply`): above 0 and at most the output buffer of the request.
fn jpeg_ok(len: u64) -> bool {
    len > 0 && len <= max_jpeg()
}

/// Runs `f`, and logs a panic instead of letting it end the thread. Each callback and each drop of a callback goes
/// through this function: code of the caller must not stop the cache thread.
fn contain(what: &str, f: impl FnOnce()) {
    if let Err(payload) = catch_unwind(AssertUnwindSafe(f)) {
        log(Level::Error, "thumbs", &format!("{what} panicked"));
        // The drop of a panic payload can panic too.
        std::mem::forget(payload);
    }
}

fn answer(callback: Callback, result: Result<Arc<Thumb>, Error>) {
    contain("a thumbnail callback", move || callback(result));
}

enum Msg {
    Request {
        id: u64,
        cancelled: Arc<AtomicBool>,
        sha256: [u8; 32],
        source: Source,
        class: Class,
        callback: Callback,
    },
    Cancel(u64),
    Forget([u8; 32]),
    SetPlace(Place),
    Renew(Place, mpsc::SyncSender<Result<(), Error>>),
    Purge(Vec<[u8; 32]>, mpsc::SyncSender<Result<(), Error>>),
    Done {
        sha256: [u8; 32],
        result: Result<Thumb, Error>,
    },
    Stop,
}

/// One request. `cancel` removes its callback. A request that the cache thread did not take yet costs no read: else
/// old requests of a fast scroll hold up the new ones. When no callback of the key is left and the job is still queued,
/// the job leaves the queue.
pub struct Handle {
    id: u64,
    cancelled: Arc<AtomicBool>,
    tx: mpsc::Sender<Msg>,
}

impl Handle {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Msg::Cancel(self.id));
    }
}

pub struct Thumbs {
    tx: mpsc::Sender<Msg>,
    next: AtomicU64,
    thread: Option<JoinHandle<()>>,
    previews: Arc<Previews>,
    count: Arc<Count>,
}

impl Thumbs {
    /// Opens or makes `<root>/thumbs.db` and starts the cache thread. `cap` is the byte cap of the JPEG bytes.
    pub fn open<H: Generator + Send + 'static>(
        root: &Path,
        cap: u64,
        pool: Arc<Pool<H>>,
    ) -> Result<Self, Error> {
        Self::open_with_limit(root, cap, pool, CALL_LIMIT)
    }

    /// `open` with another limit for one SQLite call than `CALL_LIMIT`. For tests.
    #[doc(hidden)]
    pub fn open_with_limit<H: Generator + Send + 'static>(
        root: &Path,
        cap: u64,
        pool: Arc<Pool<H>>,
        limit: Duration,
    ) -> Result<Self, Error> {
        let store = Store::open(root, cap, limit)?;
        let previews = Arc::new(Previews::new(&store.dir, root)?);
        let (tx, rx) = mpsc::channel();
        let count = Arc::<Count>::default();
        let worker = Worker {
            store,
            pool,
            tx: tx.clone(),
            count: Arc::clone(&count),
            made: 0,
            flights: HashMap::new(),
            purged: HashSet::new(),
        };
        let thread = std::thread::Builder::new()
            .name("thumbs".into())
            .spawn(move || worker.run(&rx))
            .map_err(|e| Error::new(Kind::Io, format!("cannot start the cache thread: {e}")))?;
        Ok(Self {
            tx,
            next: AtomicU64::new(0),
            thread: Some(thread),
            previews,
            count,
        })
    }

    /// The thumbnails that helpers make now. A thumbnail from the cache does not count.
    pub fn count(&self) -> &Arc<Count> {
        &self.count
    }

    /// The stored previews in the same cache folder.
    pub fn previews(&self) -> &Arc<Previews> {
        &self.previews
    }

    /// Asks for the thumbnail of the file with `sha256`. Never blocks: `callback` gets the result on the cache
    /// thread, from the cache or from a pool job of `class`. When the cache thread is gone, `callback` gets `Closed`
    /// at once on the thread of the caller.
    pub fn request(
        &self,
        sha256: [u8; 32],
        source: Source,
        class: Class,
        callback: impl FnOnce(Result<Arc<Thumb>, Error>) + Send + 'static,
    ) -> Handle {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let cancelled = Arc::new(AtomicBool::new(false));
        if let Err(mpsc::SendError(Msg::Request { callback, .. })) = self.tx.send(Msg::Request {
            id,
            cancelled: Arc::clone(&cancelled),
            sha256,
            source,
            class,
            callback: Box::new(callback),
        }) {
            answer(
                callback,
                Err(Error::new(
                    Kind::Closed,
                    "the thumbnail cache thread is gone",
                )),
            );
        }
        Handle {
            id,
            cancelled,
            tx: self.tx.clone(),
        }
    }

    /// Deletes the failed marks of the file with `sha256`, so that the next request asks the helper again. For a
    /// retry that the user asks for.
    pub fn forget_failed(&self, sha256: [u8; 32]) {
        let _ = self.tx.send(Msg::Forget(sha256));
    }

    /// The place of the open library. Call it before the first request.
    pub fn set_place(&self, place: Place) {
        self.previews.set_place(place);
        let _ = self.tx.send(Msg::SetPlace(place));
    }

    /// Before each lock of pictures: deletes a cache that was written without `secure_delete`, because its free pages
    /// can have parts of old thumbnails, and a cache that can have thumbnails of the library with other keys
    /// ([`Place`]). Then it makes an empty one. Another cache stays. An error means that the old cache can still be
    /// there. With no cache file, there is nothing to delete, also when the cache is off. Blocks until the cache thread
    /// did it. The stored previews of the library with other keys go too.
    pub fn renew_old(&self, place: Place) -> Result<(), Error> {
        self.previews.renew(place)?;
        self.ask(|tx| Msg::Renew(place, tx))
    }

    /// VLT-002: deletes the stored previews, the thumbnails and the failed marks of `keys`, and makes the `-wal` empty with
    /// `synchronous=FULL`: the cache normally runs with `OFF`. With no cache file, there is nothing to delete. After an
    /// error, a thumbnail can still be there. Blocks until the cache thread did it.
    pub fn purge(&self, keys: Vec<[u8; 32]>) -> Result<(), Error> {
        self.previews.purge(&keys)?;
        self.ask(|tx| Msg::Purge(keys, tx))
    }

    fn ask(
        &self,
        msg: impl FnOnce(mpsc::SyncSender<Result<(), Error>>) -> Msg,
    ) -> Result<(), Error> {
        let (tx, rx) = mpsc::sync_channel(1);
        let _ = self.tx.send(msg(tx));
        rx.recv().unwrap_or_else(|_| {
            Err(Error::new(
                Kind::Closed,
                "the thumbnail cache thread is gone",
            ))
        })
    }
}

impl Drop for Thumbs {
    /// Each waiting callback gets `Closed`. A running pool job ends, and its result is not stored. When this holds
    /// the last `Arc<Pool>`, the drop of the pool waits for the running jobs, at most for the deadline of a helper.
    fn drop(&mut self) {
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

struct Flight<H> {
    /// The id, the class and the callback of each request.
    waiters: Vec<(u64, Class, Callback)>,
    job: JobHandle<H>,
    /// The class of the queued job: the highest class of the waiters.
    class: Class,
}

impl<H> Flight<H> {
    /// Gives the queued job the highest class of the waiters. A job that started keeps its class.
    fn reclass(&mut self) {
        if let Some(top) = self.waiters.iter().map(|w| w.1).min()
            && top != self.class
            && self.job.set_class(top)
        {
            self.class = top;
        }
    }
}

struct Worker<H> {
    store: Store,
    pool: Arc<Pool<H>>,
    tx: mpsc::Sender<Msg>,
    count: Arc<Count>,
    /// The jobs that ended since the last time with no job.
    made: u64,
    flights: HashMap<[u8; 32], Flight<H>>,
    /// The keys that a purge deleted while their job ran. The result of this job does not go into the cache.
    purged: HashSet<[u8; 32]>,
}

/// A panic still answers the waiters: the pool catches it, and the flight would wait for ever.
fn contained<T>(f: impl FnOnce() -> Result<T, Error>) -> Result<T, Error> {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(Error::new(Kind::Unavailable, "the thumbnail job panicked")))
}

/// Queues the pool job of one key. It sends `Msg::Done` when it ends. An open of the caller runs in a source job first.
fn submit<H: Generator + Send + 'static>(
    pool: &Pool<H>,
    tx: &mpsc::Sender<Msg>,
    sha256: [u8; 32],
    source: Source,
    class: Class,
) -> JobHandle<H> {
    let tx = tx.clone();
    let end = move |result| drop(tx.send(Msg::Done { sha256, result }));
    let make = {
        let end = end.clone();
        move |helper: &mut H, source| end(contained(|| generate(helper, source)))
    };
    let Source::Open(_) = source else {
        return pool.submit_with(class, move |helper| make(helper, source));
    };
    // The open can hang. After it, a cancel no longer ends the job, and the flight waits for its result.
    let open = move || {
        contained(|| open_source(source))
            .map_err(|e| end(Err(e)))
            .ok()
    };
    pool.submit_after(class, open, move |helper, fd| make(helper, Source::Fd(fd)))
}

impl<H: Generator + Send + 'static> Worker<H> {
    /// Handles the messages. Between two messages, it runs one batch of the cache upkeep (recount, eviction, trim of
    /// the failed marks) while upkeep is pending. After an error that is not an interrupt, the upkeep waits for the
    /// next message.
    fn run(mut self, rx: &mpsc::Receiver<Msg>) {
        let mut stalled = false;
        loop {
            if !stalled && self.store.pending() {
                stalled = !self.store.step();
            }
            let msg = if !stalled && self.store.pending() {
                match rx.try_recv() {
                    Ok(msg) => msg,
                    Err(mpsc::TryRecvError::Empty) => continue,
                    Err(mpsc::TryRecvError::Disconnected) => break,
                }
            } else {
                match rx.recv() {
                    Ok(msg) => msg,
                    Err(_) => break,
                }
            };
            stalled = false;
            match msg {
                Msg::Request {
                    cancelled,
                    callback,
                    ..
                } if cancelled.load(Ordering::Relaxed) => {
                    contain("the drop of a cancelled callback", move || drop(callback));
                }
                Msg::Request {
                    id,
                    sha256,
                    source,
                    class,
                    callback,
                    ..
                } => self.request(id, sha256, source, class, callback),
                Msg::Cancel(id) => self.cancel(id),
                Msg::Forget(sha256) => {
                    if let Err(e) = self.store.forget(&sha256) {
                        log(Level::Warn, "thumbs", &format!("forget a failed mark: {e}"));
                    }
                }
                Msg::SetPlace(place) => self.store.set_place(place),
                Msg::Renew(place, reply) => {
                    self.store.set_place(place);
                    let _ = reply.send(self.store.renew_old(place));
                }
                Msg::Purge(keys, reply) => {
                    let running = keys.iter().filter(|k| self.flights.contains_key(*k));
                    self.purged.extend(running);
                    let _ = reply.send(self.store.purge(&keys));
                }
                Msg::Done { sha256, result } => {
                    self.made += 1;
                    self.done(sha256, result);
                }
                Msg::Stop => break,
            }
            let jobs = self.flights.len() as u64;
            if jobs == 0 {
                self.made = 0;
            }
            self.count
                .set((jobs > 0).then_some((self.made, Some(self.made + jobs))));
        }
        self.count.set(None);
        for (_, flight) in self.flights.drain() {
            flight.job.cancel();
            for (_, _, cb) in flight.waiters {
                answer(
                    cb,
                    Err(Error::new(Kind::Closed, "the thumbnail cache closed")),
                );
            }
        }
    }

    fn request(
        &mut self,
        id: u64,
        sha256: [u8; 32],
        source: Source,
        class: Class,
        callback: Callback,
    ) {
        if let Some(flight) = self.flights.get_mut(&sha256) {
            // A higher class raises the job while it is in the queue. The job keeps its source.
            flight.waiters.push((id, class, callback));
            flight.reclass();
            return;
        }
        match self.store.get(&sha256) {
            Ok(Lookup::Hit(thumb)) => return answer(callback, Ok(Arc::new(thumb))),
            Ok(Lookup::Failed) => {
                return answer(
                    callback,
                    Err(Error::new(
                        Kind::Failed,
                        "the helper failed on this file with this generator version",
                    )),
                );
            }
            Ok(Lookup::Miss) => {}
            Err(e) => log(Level::Warn, "thumbs", &format!("cache read: {e}")),
        }
        let job = submit(&self.pool, &self.tx, sha256, source, class);
        self.flights.insert(
            sha256,
            Flight {
                waiters: vec![(id, class, callback)],
                job,
                class,
            },
        );
    }

    fn cancel(&mut self, id: u64) {
        let Some((&key, flight)) = self
            .flights
            .iter_mut()
            .find(|(_, f)| f.waiters.iter().any(|w| w.0 == id))
        else {
            return;
        };
        if let Some(i) = flight.waiters.iter().position(|w| w.0 == id) {
            let (_, _, cb) = flight.waiters.remove(i);
            contain("the drop of a cancelled callback", move || drop(cb));
        }
        if flight.waiters.is_empty() {
            if flight.job.cancel() {
                self.flights.remove(&key);
                self.purged.remove(&key);
            }
        } else {
            // A raise ends with its request: the job goes back to the highest class of the other waiters.
            flight.reclass();
        }
    }

    fn done(&mut self, sha256: [u8; 32], result: Result<Thumb, Error>) {
        let purged = self.purged.remove(&sha256);
        match &result {
            _ if purged => {}
            Ok(thumb) => {
                if let Err(e) = self.store.put(&sha256, thumb) {
                    log(Level::Warn, "thumbs", &format!("cache write: {e}"));
                }
            }
            Err(e) if matches!(e.kind, Kind::Helper | Kind::TooLarge | Kind::Crash) => {
                if let Err(e) = self.store.fail(&sha256, e.kind != Kind::Crash) {
                    log(Level::Warn, "thumbs", &format!("failed mark: {e}"));
                }
            }
            Err(_) => {}
        }
        let result = result.map(Arc::new);
        for (_, _, cb) in self
            .flights
            .remove(&sha256)
            .into_iter()
            .flat_map(|f| f.waiters)
        {
            answer(cb, result.clone());
        }
    }
}

/// Opens and checks the file of a request.
pub(crate) fn open_source(source: Source) -> Result<OwnedFd, Error> {
    let source_err = |path: &Path, e: &dyn std::fmt::Display| {
        Error::new(Kind::Source, format!("{}: {e}", path.display()))
    };
    let (fd, path, size, mtime_ns) = match source {
        Source::Fd(fd) => (fd, PathBuf::new(), None, 0),
        Source::Open(open) => {
            let file = open().map_err(|e| Error::new(Kind::Source, e.to_string()))?;
            (OwnedFd::from(file), PathBuf::new(), None, 0)
        }
        Source::Path {
            path,
            size,
            mtime_ns,
        } => {
            let fd = rustix::fs::open(
                &path,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
                Mode::empty(),
            )
            .map_err(|e| source_err(&path, &e))?;
            (fd, path, Some(size), mtime_ns)
        }
        Source::Below {
            root,
            rel,
            size,
            mtime_ns,
        } => {
            let (file, _) = crate::import::open_file(root.as_fd(), &rel, None)
                .map_err(|e| source_err(&rel, &e))?;
            (OwnedFd::from(file), rel, Some(size), mtime_ns)
        }
    };
    if let Some(size) = size {
        let st = rustix::fs::fstat(&fd).map_err(|e| source_err(&path, &e))?;
        if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
            return Err(source_err(&path, &"not a regular file"));
        }
        // st_size is i64 on each Linux target.
        if st.st_size as u64 != size || pinned::mtime_ns(&st) != mtime_ns {
            return Err(Error::new(
                Kind::Stale,
                format!(
                    "{}: the file changed after the library read it",
                    path.display()
                ),
            ));
        }
    }
    Ok(fd)
}

impl From<GenError> for Error {
    fn from(e: GenError) -> Self {
        match e {
            GenError::File(e) => Error::new(Kind::Helper, e),
            GenError::Crash(e) => Error::new(Kind::Crash, e),
            GenError::Unavailable(e) => Error::new(Kind::Unavailable, e),
            GenError::NoHeic => Error::new(Kind::NoHeic, crate::import::NO_HEIC),
        }
    }
}

/// The pool job: opens and checks a path source, asks the helper, checks the JPEG length. A call outside the cache makes a
/// thumbnail that the cache never gets.
pub fn generate(helper: &mut impl Generator, source: Source) -> Result<Thumb, Error> {
    let fd = open_source(source)?;
    let thumb = helper.thumb(fd.as_fd(), THUMB_EDGE)?;
    if !jpeg_ok(thumb.jpeg.len() as u64) {
        return Err(Error::new(
            Kind::TooLarge,
            format!("a thumbnail of {} bytes", thumb.jpeg.len()),
        ));
    }
    Ok(thumb)
}

/// The result of a cache read.
enum Lookup {
    Hit(Thumb),
    /// The key has a failed mark of this generator version.
    Failed,
    Miss,
}

thread_local! {
    /// The end of the SQLite call that runs on this thread. The progress handler reads it.
    static DEADLINE: Cell<Option<Instant>> = const { Cell::new(None) };
}

/// Starts the time of the next SQLite calls of this thread: `limit`.
fn arm(limit: Duration) {
    DEADLINE.with(|d| d.set(Some(Instant::now() + limit)));
}

fn interrupted(e: &rusqlite::Error) -> bool {
    e.sqlite_error_code() == Some(ErrorCode::OperationInterrupted)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// The sum of the JPEG lengths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Total {
    Known(u64),
    /// A recount in batches of rows by `id`: `sum` holds the rows up to `after`.
    Counting {
        after: i64,
        sum: u64,
    },
}

/// A retry time that doubles after each failure in a row, from `first` up to `RETRY_MAX`. A success resets it.
#[derive(Debug)]
struct Backoff {
    first: Duration,
    next: Duration,
    until: Option<Instant>,
}

impl Backoff {
    fn new(first: Duration) -> Self {
        Self {
            first,
            next: first,
            until: None,
        }
    }

    /// The retry time is not reached.
    fn waiting(&self) -> bool {
        self.until.is_some_and(|t| Instant::now() < t)
    }

    fn failed(&mut self) {
        self.until = Some(Instant::now() + self.next);
        self.next = (self.next * 2).min(RETRY_MAX);
    }

    fn ok(&mut self) {
        self.next = self.first;
        self.until = None;
    }
}

/// The SQLite file of the cache.
struct Store {
    dir: OwnedFd,
    root: PathBuf,
    /// `None` after a failed open: the next call tries the open again.
    conn: Option<Connection>,
    /// Device and inode of the file of `conn`.
    id: (u64, u64),
    version: String,
    cap: u64,
    /// The longest time of one SQLite call.
    limit: Duration,
    total: Total,
    /// The LRU clock: the `used` value of the next hit or write.
    clock: i64,
    /// The failed marks can be above `FAILED_MAX`.
    trim: bool,
    /// The sum is from a recount of this connection, not only from `meta`.
    counted: bool,
    /// The interrupts in a row of the upkeep.
    interrupts: u32,
    /// After `MAX_INTERRUPTS` interrupts in a row, the upkeep waits for its retry time. Until then, the cache
    /// stores nothing, so no write can go past a cap that the upkeep keeps.
    upkeep: Backoff,
    /// After a failed open, the next open waits for its retry time. Until then, each read is a miss and each write
    /// stores nothing.
    reopen: Backoff,
    place: Option<Place>,
    /// This connection wrote the sign of `place`.
    signed: bool,
}

impl Store {
    /// Opens the cache. An old SQLite, a folder that is not safe and a missing `/proc` stop the open, and no file is
    /// deleted. Each other problem deletes the cache files and makes a new cache, or leaves the cache off
    /// ([`Load`]). A cache that cannot be made again also stays off. The first call after the retry time tries the
    /// open again.
    fn open(root: &Path, cap: u64, limit: Duration) -> Result<Self, Error> {
        pinned::check_sqlite(rusqlite::version_number())
            .map_err(|e| Error::new(Kind::Io, e.text))?;
        let dir = open_root(root)?;
        pinned::proc_link(Path::new("/proc"), &dir, root)
            .map_err(|e| Error::new(Kind::Io, e.text))?;
        let mut store = Self {
            dir,
            root: root.to_owned(),
            conn: None,
            id: (0, 0),
            version: generator(),
            cap,
            limit,
            total: Total::Known(0),
            clock: 0,
            trim: false,
            counted: false,
            interrupts: 0,
            upkeep: Backoff::new(RETRY_FIRST),
            reopen: Backoff::new(RETRY_FIRST),
            place: None,
            signed: false,
        };
        if let Err(e) = store.connect() {
            log(
                Level::Warn,
                "thumbs",
                &format!("{}; the cache is off until the retry time", e.text),
            );
        }
        Ok(store)
    }

    /// Runs `f` with `flock(LOCK_EX)` on the cache folder. Each check, delete and creation of the cache files runs in
    /// it, so another instance never sees a half-made cache and never deletes a cache that this one made. When another
    /// holder keeps the lock or the lock fails, `f` does not run, and the next open waits for its retry time. On a
    /// file system with no flock, `f` runs without the lock.
    fn locked(&mut self, f: impl FnOnce(&mut Self) -> Result<(), Error>) -> Result<(), Error> {
        let lock = dir_lock(&self.dir, BUSY_TIMEOUT.min(self.limit));
        if let Err(e) = &lock {
            let busy = !matches!(
                *e,
                Errno::NOLCK | Errno::OPNOTSUPP | Errno::NOSYS | Errno::INVAL
            );
            let then = if busy {
                "the open is tried again after the retry time"
            } else {
                "the cache opens without it"
            };
            log(
                Level::Warn,
                "thumbs",
                &format!(
                    "{}: no lock of the folder: {e}; {then}",
                    self.root.display()
                ),
            );
            if busy {
                self.reopen.failed();
                return Ok(());
            }
        }
        f(self)
    }

    /// Opens the cache file and loads it. When this fails, deletes the files and makes a new cache. After a
    /// [`Load::Later`], the connection stays absent, and the first call after the retry time tries again.
    fn connect(&mut self) -> Result<(), Error> {
        self.locked(Self::connect_locked)
    }

    fn connect_locked(&mut self) -> Result<(), Error> {
        let result = self.connect_once();
        if self.conn.is_some() {
            self.reopen.ok();
        } else {
            self.reopen.failed();
        }
        result
    }

    fn connect_once(&mut self) -> Result<(), Error> {
        let loaded = match load(&self.dir, &self.root, &self.version, self.cap, self.limit) {
            Err(Load::Rebuild(why)) => {
                log(
                    Level::Warn,
                    "thumbs",
                    &format!("{}: {why}; the cache is made again", self.root.display()),
                );
                remove_files(&self.dir, &self.root)?;
                load(&self.dir, &self.root, &self.version, self.cap, self.limit)
            }
            other => other,
        };
        let (conn, id, total, clock) = match loaded {
            Ok(v) => v,
            Err(Load::Later(why)) => {
                log(
                    Level::Warn,
                    "thumbs",
                    &format!(
                        "{}: {why}; the open is tried again after the retry time",
                        self.root.display()
                    ),
                );
                return Ok(());
            }
            Err(Load::Rebuild(why)) => {
                return Err(Error::new(
                    Kind::Io,
                    format!("{}: {why}", self.root.display()),
                ));
            }
        };
        self.conn = Some(conn);
        self.id = id;
        self.total = total;
        self.clock = clock;
        self.trim = true;
        self.counted = false;
        self.interrupts = 0;
        self.signed = false;
        self.upkeep.ok();
        Ok(())
    }

    /// True when the cache is open. After the retry time of a failed open, it opens the cache first.
    fn ready(&mut self) -> Result<bool, Error> {
        if self.conn.is_none() && !self.reopen.waiting() {
            self.connect()?;
        }
        Ok(self.conn.is_some())
    }

    /// The cached thumbnail, a failed mark or a miss. A row with a JPEG length that fails the reply check, with no
    /// JPEG, or with a hash that is not 8 bytes, is deleted and is a miss. The query does not load such a JPEG or
    /// hash. A closed cache gives a miss.
    fn get(&mut self, sha256: &[u8; 32]) -> Result<Lookup, Error> {
        if !self.ready()? {
            return Ok(Lookup::Miss);
        }
        let row = self.with_rebuild(|c, version| {
            c.query_row(
                "SELECT id, ifnull(octet_length(jpeg), 0),
                        CASE WHEN typeof(jpeg) = 'blob' AND octet_length(jpeg) BETWEEN 1 AND ?3 THEN jpeg END,
                        CASE WHEN typeof(phash) = 'blob' AND octet_length(phash) = 8 THEN phash END
                 FROM thumb WHERE sha256 = ?1 AND gen = ?2",
                params![&sha256[..], version, max_jpeg() as i64],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, Option<Vec<u8>>>(2)?,
                        r.get::<_, Option<Vec<u8>>>(3)?,
                    ))
                },
            )
            .optional()
        })?;
        let Some((id, len, jpeg, phash)) = row else {
            let mark = self.with_rebuild(|c, version| {
                c.query_row(
                    "SELECT CASE WHEN typeof(permanent) = 'integer' THEN permanent END,
                            CASE WHEN typeof(tries) = 'integer' THEN tries END,
                            CASE WHEN typeof(at) = 'integer' THEN at END
                     FROM failed WHERE sha256 = ?1 AND gen = ?2",
                    params![&sha256[..], version],
                    |r| {
                        let v = |i| r.get::<_, Option<i64>>(i).map(|v| v.unwrap_or(0));
                        Ok((v(0)?, v(1)?, v(2)?))
                    },
                )
                .optional()
            })?;
            // A crash or a hang gets one more try after `RETRY_AFTER`. A value that is not an integer counts as 0.
            let failed = mark.is_some_and(|(permanent, tries, at)| {
                permanent != 0
                    || tries >= 2
                    || now_secs().saturating_sub(at) < RETRY_AFTER.as_secs() as i64
            });
            return Ok(if failed { Lookup::Failed } else { Lookup::Miss });
        };
        let len = len.max(0) as u64;
        let jpeg = jpeg.filter(|j| j.len() as u64 == len && jpeg_ok(len));
        match (jpeg, phash.and_then(|p| <[u8; 8]>::try_from(p).ok())) {
            (Some(jpeg), Some(phash)) => {
                let used = self.tick()?;
                self.with_rebuild(|c, _| {
                    c.execute(
                        "UPDATE thumb SET used = ?1 WHERE id = ?2",
                        params![used, id],
                    )
                })?;
                Ok(Lookup::Hit(Thumb { jpeg, phash }))
            }
            _ => {
                log(
                    Level::Warn,
                    "thumbs",
                    &format!("a cached thumbnail of {len} bytes failed the check; deleted"),
                );
                self.with_rebuild(|c, _| c.execute("DELETE FROM thumb WHERE id = ?1", [id]))?;
                self.adjust(Some((id, len)), None);
                self.save_total().map_err(sql)?;
                Ok(Lookup::Miss)
            }
        }
    }

    /// Stores the thumbnail. A closed cache and an upkeep that waits for its retry time store nothing.
    fn put(&mut self, sha256: &[u8; 32], thumb: &Thumb) -> Result<(), Error> {
        if !self.ready()? || self.upkeep.waiting() {
            return Ok(());
        }
        let used = self.tick()?;
        let (place, signed) = (self.place, self.signed);
        let (old, id) = self.with_rebuild(|c, version| {
            // A deferred transaction reads first. When another instance writes before the INSERT, SQLite refuses the
            // INSERT at once, with no busy wait.
            let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
            if !signed {
                write_sign(&tx, place)?;
            }
            let old: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT id, ifnull(octet_length(jpeg), 0) FROM thumb WHERE sha256 = ?1 AND gen = ?2",
                    params![&sha256[..], version],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            tx.execute(
                "INSERT OR REPLACE INTO thumb(sha256, gen, jpeg, phash, used) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![&sha256[..], version, thumb.jpeg, &thumb.phash[..], used],
            )?;
            let id = tx.last_insert_rowid();
            tx.commit()?;
            Ok((old, id))
        })?;
        self.signed = true;
        self.adjust(
            old.map(|(id, len)| (id, len.max(0) as u64)),
            Some((id, thumb.jpeg.len() as u64)),
        );
        self.save_total().map_err(sql)?;
        // One batch at most: the upkeep between the messages evicts the rest.
        if matches!(self.total, Total::Known(t) if t > self.cap) {
            self.evict_batch().map_err(sql)?;
        }
        Ok(())
    }

    /// Adds a write and subtracts a delete in the sum of the JPEG lengths. During a recount, only the rows that the
    /// recount already read change the sum.
    fn adjust(&mut self, gone: Option<(i64, u64)>, added: Option<(i64, u64)>) {
        match &mut self.total {
            Total::Known(t) => {
                *t = t
                    .saturating_sub(gone.map_or(0, |g| g.1))
                    .saturating_add(added.map_or(0, |a| a.1));
            }
            Total::Counting { after, sum } => {
                if let Some((id, len)) = gone
                    && id <= *after
                {
                    *sum = sum.saturating_sub(len);
                }
                if let Some((id, len)) = added
                    && id <= *after
                {
                    *sum = sum.saturating_add(len);
                }
            }
        }
    }

    /// Writes the known sum into `meta`. During a recount, `meta` keeps its old value: the next open then counts
    /// again.
    fn save_total(&mut self) -> rusqlite::Result<()> {
        let Total::Known(t) = self.total else {
            return Ok(());
        };
        let t = i64::try_from(t).unwrap_or(i64::MAX);
        self.call(|c, _| c.execute(SET_TOTAL, [t])).map(drop)
    }

    /// Writes the failed mark of the key. A `permanent` mark comes from an `Err` reply. Else the mark counts the
    /// tries. A closed cache and an upkeep that waits for its retry time store nothing.
    fn fail(&mut self, sha256: &[u8; 32], permanent: bool) -> Result<(), Error> {
        if !self.ready()? || self.upkeep.waiting() {
            return Ok(());
        }
        self.with_rebuild(|c, version| {
            c.execute(
                "INSERT INTO failed(sha256, gen, permanent, tries, at) VALUES (?1, ?2, ?3, 1, ?4)
                 ON CONFLICT (sha256, gen) DO UPDATE SET
                     permanent = max(permanent, excluded.permanent),
                     tries = min(tries, 1000) + 1,
                     at = excluded.at",
                params![&sha256[..], version, i64::from(permanent), now_secs()],
            )
        })?;
        self.trim = true;
        Ok(())
    }

    /// Deletes the failed marks of the file.
    fn forget(&mut self, sha256: &[u8; 32]) -> Result<(), Error> {
        self.with_rebuild(|c, _| c.execute("DELETE FROM failed WHERE sha256 = ?1", [&sha256[..]]))
            .map(drop)
    }

    fn tick(&mut self) -> Result<i64, Error> {
        let used = self.clock;
        self.clock = used
            .checked_add(1)
            .ok_or_else(|| Error::new(Kind::Io, "the LRU clock is at its end"))?;
        Ok(used)
    }

    /// The upkeep is not done: a recount, an eviction or a trim of the failed marks.
    fn pending(&self) -> bool {
        self.conn.is_some()
            && !self.upkeep.waiting()
            && (self.trim
                || match self.total {
                    Total::Known(t) => t > self.cap,
                    Total::Counting { .. } => true,
                })
    }

    /// Runs one batch of the upkeep, each batch in its own call limit. Returns `false` after an error that is not an
    /// interrupt: then the upkeep waits for the next message. An interrupted batch is tried again. After
    /// `MAX_INTERRUPTS` interrupts in a row, the upkeep waits for its retry time: the first message after that time
    /// starts it again.
    fn step(&mut self) -> bool {
        let result = match self.total {
            Total::Counting { .. } => self.count_batch(),
            Total::Known(t) if t > self.cap => self.evict_batch(),
            Total::Known(_) => self.trim_batch(),
        };
        match result {
            Ok(()) => {
                self.interrupts = 0;
                self.upkeep.ok();
                true
            }
            Err(e) => {
                log(Level::Warn, "thumbs", &format!("cache upkeep: {e}"));
                if !interrupted(&e) {
                    return false;
                }
                self.interrupts += 1;
                if self.interrupts >= MAX_INTERRUPTS {
                    self.interrupts = 0;
                    let wait = self.upkeep.next;
                    self.upkeep.failed();
                    log(
                        Level::Warn,
                        "thumbs",
                        &format!(
                            "{}: after {MAX_INTERRUPTS} interrupts, the upkeep and the writes wait {wait:?}",
                            self.root.display()
                        ),
                    );
                    return false;
                }
                true
            }
        }
    }

    /// Reads the JPEG lengths of the next `COUNT_BATCH` rows. After the last row, the sum is known.
    fn count_batch(&mut self) -> rusqlite::Result<()> {
        let Total::Counting { after, sum } = self.total else {
            return Ok(());
        };
        let rows: Vec<(i64, i64)> = self.call(|c, _| {
            let mut st = c.prepare_cached(
                "SELECT id, ifnull(octet_length(jpeg), 0) FROM thumb WHERE id > ?1 ORDER BY id LIMIT ?2",
            )?;
            st.query_map([after, COUNT_BATCH], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect()
        })?;
        let Some(&(last, _)) = rows.last() else {
            self.total = Total::Known(sum);
            self.counted = true;
            return self.save_total();
        };
        let sum = sum.saturating_add(rows.iter().map(|r| r.1.max(0) as u64).sum());
        self.total = Total::Counting { after: last, sum };
        if rows.len() < COUNT_BATCH as usize {
            self.total = Total::Known(sum);
            self.counted = true;
            self.save_total()?;
        }
        Ok(())
    }

    /// Deletes up to `EVICT_BATCH` least recently used rows while the sum is above the cap, in one transaction with
    /// the new sum in `meta`. A sum from `meta` that this connection did not count starts a recount first: a crafted
    /// sum must not evict rows that fit in the cap.
    fn evict_batch(&mut self) -> rusqlite::Result<()> {
        let Total::Known(mut total) = self.total else {
            return Ok(());
        };
        if !self.counted {
            self.total = Total::Counting {
                after: i64::MIN,
                sum: 0,
            };
            return Ok(());
        }
        let cap = self.cap;
        total = self.call(|c, _| {
            let tx = c.unchecked_transaction()?;
            let rows: Vec<(i64, i64)> = {
                let mut st = tx.prepare_cached(
                    "SELECT id, ifnull(octet_length(jpeg), 0) FROM thumb ORDER BY used LIMIT ?1",
                )?;
                st.query_map([EVICT_BATCH], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?
            };
            if rows.is_empty() {
                total = 0;
            }
            for (id, len) in rows {
                if total <= cap {
                    break;
                }
                tx.execute("DELETE FROM thumb WHERE id = ?1", [id])?;
                total = total.saturating_sub(len.max(0) as u64);
            }
            tx.execute(SET_TOTAL, [i64::try_from(total).unwrap_or(i64::MAX)])?;
            tx.commit()?;
            Ok(total)
        })?;
        self.total = Total::Known(total);
        Ok(())
    }

    /// Deletes up to `EVICT_BATCH` of the oldest failed marks above `FAILED_MAX`. The ids grow with each new mark,
    /// so at most `FAILED_MAX` marks have an id above the highest id minus `FAILED_MAX`.
    fn trim_batch(&mut self) -> rusqlite::Result<()> {
        let deleted = self.call(|c, _| {
            let max: Option<i64> = c.query_row("SELECT max(id) FROM failed", [], |r| r.get(0))?;
            let Some(max) = max else {
                return Ok(0);
            };
            c.execute(
                "DELETE FROM failed WHERE id IN
                     (SELECT id FROM failed WHERE id <= ?1 ORDER BY id LIMIT ?2)",
                [max.saturating_sub(FAILED_MAX), EVICT_BATCH],
            )
        })?;
        self.trim = deleted as i64 == EVICT_BATCH;
        Ok(())
    }

    /// Runs `f` on the open connection within the call limit. When SQLite finds the file corrupt, the cache is made
    /// again empty, and the call gives the error.
    fn call<T>(
        &mut self,
        f: impl FnOnce(&Connection, &str) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        let Some(conn) = &self.conn else {
            return Err(rusqlite::Error::InvalidQuery);
        };
        arm(self.limit);
        let e = match f(conn, &self.version) {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        if matches!(
            e.sqlite_error_code(),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
        ) {
            log(
                Level::Warn,
                "thumbs",
                &format!("{}: {e}; the cache is made again", self.root.display()),
            );
            if let Err(r) = self.rebuild() {
                log(Level::Warn, "thumbs", &r.text);
            }
        }
        Err(e)
    }

    /// `call`, and after the retry time of a failed open it opens the cache first.
    fn with_rebuild<T>(
        &mut self,
        f: impl FnOnce(&Connection, &str) -> rusqlite::Result<T>,
    ) -> Result<T, Error> {
        if !self.ready()? {
            return Err(Error::new(Kind::Io, "the cache is not open"));
        }
        self.call(f).map_err(sql)
    }

    /// Deletes the cache files and makes a new cache. When the path names another file than the open connection,
    /// another instance already made the cache again: then this only opens it. After a failure, the connection stays
    /// absent, and the next call tries again.
    fn rebuild(&mut self) -> Result<(), Error> {
        let conn = self.conn.take();
        self.total = Total::Known(0);
        self.locked(|s| {
            // The connection is still open here, so no new file can have its inode number.
            let ours = pinned::file_id(&s.dir, FILE, &s.root).is_ok_and(|id| id == s.id);
            drop(conn);
            if ours {
                remove_files(&s.dir, &s.root)?;
            }
            failpoint!("thumbs-after-delete");
            s.connect_locked()
        })
    }

    fn set_place(&mut self, place: Place) {
        self.signed &= self.place == Some(place);
        self.place = Some(place);
    }

    /// True when no cache file is there.
    fn no_file(&self) -> bool {
        std::iter::once(FILE).chain(SIDE).all(|name| {
            rustix::fs::statat(&self.dir, name, AtFlags::SYMLINK_NOFOLLOW).err()
                == Some(Errno::NOENT)
        })
    }

    /// [`Thumbs::purge`].
    fn purge(&mut self, keys: &[[u8; 32]]) -> Result<(), Error> {
        // No wait for the retry time of the open.
        if self.conn.is_none() {
            let _ = self.connect();
        }
        if self.conn.is_none() && self.no_file() {
            return Ok(());
        }
        for key in keys {
            let gone = self.with_rebuild(|c, _| {
                let tx = Transaction::new_unchecked(c, TransactionBehavior::Immediate)?;
                let mut s = tx.prepare(
                    "DELETE FROM thumb WHERE sha256 = ?1 RETURNING id, ifnull(octet_length(jpeg), 0)",
                )?;
                let gone = s
                    .query_map([&key[..]], |r| Ok((r.get(0)?, r.get::<_, i64>(1)?)))?
                    .collect::<Result<Vec<_>, _>>()?;
                drop(s);
                tx.execute("DELETE FROM failed WHERE sha256 = ?1", [&key[..]])?;
                tx.commit()?;
                Ok(gone)
            })?;
            for (id, len) in gone {
                self.adjust(Some((id, len.max(0) as u64)), None);
            }
        }
        self.save_total().map_err(sql)?;
        let empty = self.with_rebuild(|c, _| {
            c.pragma_update(None, "synchronous", "FULL")?;
            let busy = c.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                r.get::<_, i64>(0)
            });
            c.pragma_update(None, "synchronous", "OFF")?;
            busy
        })? == 0;
        if !empty {
            return Err(Error::new(
                Kind::Io,
                "another vernicia window or process reads the thumbnail cache now",
            ));
        }
        Ok(())
    }

    /// [`Thumbs::renew_old`]. The version comes from the file: another instance can have made the cache again.
    fn renew_old(&mut self, place: Place) -> Result<(), Error> {
        for again in [true, false] {
            // No wait for the retry time of the open.
            if self.conn.is_none() {
                let _ = self.connect();
            }
            if self.conn.is_none() {
                break;
            }
            let state = self.call(|c, _| {
                let version = c.pragma_query_value(None, "user_version", |r| r.get::<_, i32>(0))?;
                Ok((version, place.is_mixed(c)?))
            });
            if again && matches!(state, Ok((OLD_VERSION, _) | (_, true))) {
                self.rebuild()?;
            } else {
                return match state.map_err(sql)? {
                    (USER_VERSION, false) => Ok(()),
                    _ => Err(Error::new(
                        Kind::Io,
                        "the old thumbnail cache is still there",
                    )),
                };
            }
        }
        if self.no_file() {
            return Ok(());
        }
        Err(Error::new(Kind::Io, "the thumbnail cache is not open"))
    }
}

fn sql(e: rusqlite::Error) -> Error {
    Error::new(Kind::Io, e.to_string())
}

/// Why the open of the cache file failed.
enum Load {
    /// Delete the cache files and make them again.
    Rebuild(String),
    /// The cause is not the content of the files: an interrupt, a lock of another instance, a full disk, or no free
    /// memory or descriptor. Keep the files and try the open again later.
    Later(String),
}

impl From<rusqlite::Error> for Load {
    /// An I/O error of a read is `Rebuild`: a bad sector would keep the cache off for all time. Each other I/O error
    /// comes from a write, a file growth or a lock. `open_db` finds the one damage that gives `CannotOpen`.
    fn from(e: rusqlite::Error) -> Self {
        let later = match e.sqlite_error_code() {
            Some(
                ErrorCode::OperationInterrupted
                | ErrorCode::DatabaseBusy
                | ErrorCode::DiskFull
                | ErrorCode::CannotOpen
                | ErrorCode::OutOfMemory
                | ErrorCode::FileLockingProtocolFailed,
            ) => true,
            Some(ErrorCode::SystemIoFailure) => !matches!(
                e.sqlite_extended_error_code(),
                Some(
                    ffi::SQLITE_IOERR
                        | ffi::SQLITE_IOERR_READ
                        | ffi::SQLITE_IOERR_SHORT_READ
                        | ffi::SQLITE_IOERR_DATA
                        | ffi::SQLITE_IOERR_CORRUPTFS
                        | ffi::SQLITE_IOERR_IN_PAGE
                )
            ),
            _ => false,
        };
        if later {
            Self::Later(e.to_string())
        } else {
            Self::Rebuild(e.to_string())
        }
    }
}

/// Opens the cache file and reads its state: the connection, the device and inode of the file, the sum of the JPEG
/// lengths and the LRU clock. Each query reads an index or a few rows, and has its own call limit, so the open needs
/// no scan of `thumb`:
///
/// - A `sha256` or `gen` value with a wrong type or length is a reason to make the cache again. `typeof()` and
///   `octet_length()` read only the record header, so this check loads no long value.
/// - A failed mark with an id above `FAILED_ID_MAX` is a reason to make the cache again.
/// - The failed marks of other generator versions are deleted.
/// - The lowest and the highest `used` value come from the `thumb_used` index. A value that is not an integer, or a
///   value above `USED_MAX`, is a reason to make the cache again.
/// - The sum comes from `meta`. The row is not trusted: a value that is not an integer, below 0, above the bytes of
///   the file or above `cap` starts a recount in batches. An eviction from a sum of `meta` also starts a recount
///   first. A crafted value thus gives a recount, and never an eviction of rows that fit in the cap.
///
/// An interrupt of the delete of old marks gives a log line, and the open continues. An interrupt of another query,
/// also of the key check, gives `Later`: the cache stays off, and no query reads a key that the check did not read.
fn load(
    dir: &OwnedFd,
    root: &Path,
    version: &str,
    cap: u64,
    limit: Duration,
) -> Result<(Connection, (u64, u64), Total, i64), Load> {
    arm(limit);
    let (conn, id) = open_db(dir, root)?;
    let skip = |what: &str, e: rusqlite::Error| -> Result<(), Load> {
        if interrupted(&e) {
            log(
                Level::Warn,
                "thumbs",
                &format!("{}: {what} interrupted; the open continues", root.display()),
            );
            Ok(())
        } else {
            Err(e.into())
        }
    };
    arm(limit);
    let bad_key = format!(
        "typeof(sha256) != 'blob' OR octet_length(sha256) != {KEY_LEN}
         OR typeof(gen) != 'text' OR octet_length(gen) > {GEN_MAX}"
    );
    match conn.query_row(
        &format!(
            "SELECT EXISTS (SELECT 1 FROM thumb WHERE {bad_key})
                 OR EXISTS (SELECT 1 FROM failed WHERE {bad_key})"
        ),
        [],
        |r| r.get::<_, bool>(0),
    ) {
        Ok(true) => {
            return Err(Load::Rebuild(
                "a sha256 or gen value of a wrong type or length".into(),
            ));
        }
        Ok(false) => {}
        Err(e) => return Err(e.into()),
    }
    arm(limit);
    let max_failed: Option<i64> = conn.query_row("SELECT max(id) FROM failed", [], |r| r.get(0))?;
    if max_failed.is_some_and(|id| id > FAILED_ID_MAX) {
        return Err(Load::Rebuild(
            "a failed mark id at the end of the id range".into(),
        ));
    }
    arm(limit);
    if let Err(e) = conn.execute("DELETE FROM failed WHERE gen != ?1", [version]) {
        skip("the delete of old failed marks", e)?;
    }
    arm(limit);
    let lowest: Option<String> = conn
        .query_row(
            "SELECT typeof(used) FROM thumb ORDER BY used LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let highest: Option<(String, Option<i64>)> = conn
        .query_row(
            "SELECT typeof(used), CASE WHEN typeof(used) = 'integer' THEN used END
             FROM thumb ORDER BY used DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let clock = match (lowest.as_deref(), highest) {
        (None, _) => 0,
        (Some("integer"), Some((t, Some(max)))) if t == "integer" && max <= USED_MAX => {
            max.max(-1) + 1
        }
        _ => {
            return Err(Load::Rebuild(
                "a used value that is not an integer or is at the end of the clock".into(),
            ));
        }
    };
    let meta: Option<Option<i64>> = conn
        .query_row(
            "SELECT CASE WHEN typeof(total) = 'integer' THEN total END FROM meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let bytes: i64 = conn.query_row(
        "SELECT (page_count - freelist_count) * page_size
         FROM pragma_page_count, pragma_freelist_count, pragma_page_size",
        [],
        |r| r.get(0),
    )?;
    let total = match meta.flatten() {
        Some(t) if t >= 0 && t <= bytes && t as u64 <= cap => Total::Known(t as u64),
        other => {
            log(
                Level::Info,
                "thumbs",
                &format!(
                    "{}: the stored sum {other:?} needs a recount (file {bytes} bytes, cap {cap})",
                    root.display()
                ),
            );
            Total::Counting {
                after: i64::MIN,
                sum: 0,
            }
        }
    };
    Ok((conn, id, total, clock))
}

/// Makes `root` with mode 0700 when it is absent, and opens it with no symlink follow. Refuses a symlink, a file
/// and a folder of another user. A wider mode becomes 0700.
fn open_root(root: &Path) -> Result<OwnedFd, Error> {
    let unsafe_err =
        |e: &dyn std::fmt::Display| Error::new(Kind::Unsafe, format!("{}: {e}", root.display()));
    if let Some(parent) = root.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .map_err(|e| Error::new(Kind::Io, format!("{}: {e}", parent.display())))?;
    }
    match rustix::fs::mkdir(root, Mode::RWXU) {
        Ok(()) | Err(Errno::EXIST) => {}
        Err(e) => return Err(Error::new(Kind::Io, format!("{}: {e}", root.display()))),
    }
    let fd = rustix::fs::open(
        root,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|e| unsafe_err(&e))?;
    pinned::secure(&fd, FileType::Directory, false, root).map_err(|e| unsafe_err(&e.text))?;
    Ok(fd)
}

/// Deletes the database file and its side files. A symlink at a name is deleted, not its target. A folder at a name
/// stops the cache: the program never deletes a folder that it did not make.
fn remove_files(dir: &OwnedFd, root: &Path) -> Result<(), Error> {
    for name in std::iter::once(FILE).chain(SIDE) {
        match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(Errno::ISDIR) => {
                let text = format!(
                    "{}: a folder is at the name {name}; the thumbnail cache stays off until it is removed",
                    root.display()
                );
                log(Level::Error, "thumbs", &text);
                return Err(Error::new(Kind::Unsafe, text));
            }
            Err(e) => {
                return Err(Error::new(
                    Kind::Unsafe,
                    format!("{}: cannot delete {name}: {e}", root.display()),
                ));
            }
        }
    }
    Ok(())
}

/// True when the `-wal` file has the magic number of SQLite and another format version than SQLite writes. SQLite then
/// gives `CannotOpen` at each open, as it does when the process has no free descriptor.
fn bad_wal_version(dir: &OwnedFd) -> bool {
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let Ok(fd) = rustix::fs::openat(dir, SIDE[0], flags, Mode::empty()) else {
        return false;
    };
    let mut head = [0; 8];
    if !matches!(rustix::io::pread(&fd, &mut head, 0), Ok(8)) {
        return false;
    }
    let head = u64::from_be_bytes(head);
    (head >> 32) & !1 == 0x377f_0682 && head as u32 != 3_007_000
}

/// Opens `thumbs.db` through `/proc/self/fd/<dir>` with the checks of `pinned`, as `db::Db` opens the library
/// database, and checks that it is a thumbnail cache of this version. A new file gets the schema. Each other state
/// gives `Load::Rebuild` or `Load::Later`. Also returns the device and inode of the file.
fn open_db(dir: &OwnedFd, root: &Path) -> Result<(Connection, (u64, u64)), Load> {
    let why = |e: &dyn std::fmt::Display| {
        // With no free descriptor, each check fails, also for a good file.
        if dir.try_clone().is_err() {
            Load::Later(e.to_string())
        } else {
            Load::Rebuild(e.to_string())
        }
    };
    // Before SQLite opens them: a symlink, a FIFO, a second link, and a non-empty -journal that SQLite would roll
    // back into the database.
    pinned::check_side_files(dir, FILE, root).map_err(|e| why(&e))?;
    if bad_wal_version(dir) {
        return Err(Load::Rebuild("a -wal file of an unknown version".into()));
    }
    let path = root.join(FILE);
    let fd = pinned::private_file(dir, FILE, &path, false).map_err(|e| why(&e))?;
    let mut conn = pinned::open_pinned(dir, FILE, &path).map_err(|e| why(&e))?;
    let id = pinned::same_file(&fd, dir, FILE, &path).map_err(|e| why(&e))?;
    // Before the first SQLite lock: a close of any descriptor of the file drops the POSIX locks of this process.
    drop(fd);
    let setup = |conn: &mut Connection| -> rusqlite::Result<()> {
        conn.busy_timeout(BUSY_TIMEOUT)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, true)?;
        // Another program can add a trigger or a view after the schema check. Neither runs.
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
        conn.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_VIEW, false)?;
        conn.pragma_update(None, "trusted_schema", false)?;
        conn.pragma_update(None, "cell_size_check", true)?;
        // A deleted thumbnail must not stay in the free pages (VLT-002).
        conn.pragma_update(None, "secure_delete", true)?;
        conn.progress_handler(
            1000,
            Some(|| DEADLINE.with(|d| d.get().is_some_and(|t| Instant::now() > t))),
        )
    };
    setup(&mut conn)?;
    check_schema(&conn)?;
    conn.pragma_update_and_check(None, "journal_mode", "WAL", |_| Ok(()))?;
    conn.pragma_update(None, "synchronous", "OFF")?;
    Ok((conn, id))
}

type SchemaRows = Vec<(String, String, String, Option<String>)>;

fn schema_rows(conn: &Connection) -> rusqlite::Result<SchemaRows> {
    let mut st =
        conn.prepare("SELECT type, name, tbl_name, sql FROM sqlite_schema ORDER BY type, name")?;
    st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect()
}

/// An empty file gets the schema. Else the application id, the version and each row of `sqlite_schema` must be
/// equal to a cache of this version. A cache of [`OLD_VERSION`] keeps its version.
fn check_schema(conn: &Connection) -> Result<(), Load> {
    let app: i32 = conn.pragma_query_value(None, "application_id", |r| r.get(0))?;
    let version: i32 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    let rows = schema_rows(conn)?;
    if app == 0 && version == 0 && rows.is_empty() {
        let init = format!(
            "BEGIN; {SCHEMA} INSERT INTO meta(id, total) VALUES (1, 0);
             PRAGMA application_id = {APP_ID}; PRAGMA user_version = {USER_VERSION}; COMMIT;"
        );
        return Ok(conn.execute_batch(&init)?);
    }
    let want = Connection::open_in_memory()
        .and_then(|m| m.execute_batch(SCHEMA).and_then(|()| schema_rows(&m)))?;
    if app != APP_ID || ![OLD_VERSION, USER_VERSION].contains(&version) || rows != want {
        return Err(Load::Rebuild(format!(
            "not a thumbnail cache of version {USER_VERSION} (application id {app:#x}, version {version})"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        // Below the target folder: the folder of the test binary.
        let d = std::env::current_exe()
            .unwrap()
            .with_file_name("thumbs-unit")
            .join(name);
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// When the cache thread is gone, a request gets `Closed` at once. Control: the callback runs only once.
    #[test]
    fn request_after_the_thread_is_gone_is_closed() {
        let (tx, rx) = mpsc::channel();
        drop(rx);
        let cache = dir("gone");
        let t = Thumbs {
            tx,
            next: AtomicU64::new(0),
            thread: None,
            previews: Arc::new(Previews::new(&open_root(&cache).unwrap(), &cache).unwrap()),
            count: Arc::default(),
        };
        let (got_tx, got_rx) = mpsc::channel();
        t.request(
            [1; 32],
            Source::Path {
                path: "/nonexistent".into(),
                size: 0,
                mtime_ns: 0,
            },
            Class::VisibleThumbnail,
            move |r| got_tx.send(r).unwrap(),
        );
        let got = got_rx.try_recv().expect("an answer at once");
        assert_eq!(got.unwrap_err().kind, Kind::Closed);
        assert!(got_rx.try_recv().is_err());
    }

    /// A second write of the same key replaces its bytes in the eviction total. Control: a new key adds its bytes.
    #[test]
    fn eviction_total_after_a_replace() {
        let root = dir("replace");
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        let thumb = |n| Thumb {
            jpeg: vec![1; n],
            phash: [0; 8],
        };
        s.put(&[1; 32], &thumb(100)).unwrap();
        s.put(&[1; 32], &thumb(70)).unwrap();
        assert_eq!(s.total, Total::Known(70));
        s.put(&[2; 32], &thumb(30)).unwrap();
        assert_eq!(s.total, Total::Known(100));
    }

    /// A call that runs past its deadline is interrupted. Control: the same query in the time limit ends.
    #[test]
    fn a_long_call_is_interrupted() {
        let root = dir("progress");
        let (conn, _) = open_db(&open_root(&root).unwrap(), &root).ok().unwrap();
        let count = "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < ?1) \
                     SELECT count(*) FROM c";
        arm(CALL_LIMIT);
        let n: i64 = conn.query_row(count, [1000], |r| r.get(0)).unwrap();
        assert_eq!(n, 1000);
        DEADLINE.with(|d| d.set(Some(Instant::now())));
        let e = conn
            .query_row(count, [100_000_000], |r| r.get::<_, i64>(0))
            .unwrap_err();
        assert_eq!(e.sqlite_error_code(), Some(ErrorCode::OperationInterrupted));
    }

    fn small(n: usize) -> Thumb {
        Thumb {
            jpeg: vec![1; n],
            phash: [0; 8],
        }
    }

    fn key(n: u32) -> [u8; 32] {
        let mut k = [0; 32];
        k[..4].copy_from_slice(&n.to_be_bytes());
        k
    }

    fn rows(s: &mut Store, table: &str) -> i64 {
        s.call(|c, _| c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0)))
            .unwrap()
    }

    fn upkeep(s: &mut Store) {
        for _ in 0..10_000 {
            if !s.pending() {
                return;
            }
            assert!(s.step());
        }
        panic!("the upkeep does not end");
    }

    /// A cache file with the tables of `SCHEMA` but no column types, then the schema text of `SCHEMA`: as another
    /// program can write it. `rows` puts values of any type into it. The open accepts the file.
    fn loose(root: &Path, rows: &str) {
        let c = Connection::open(root.join(FILE)).unwrap();
        c.execute_batch(&format!(
            "CREATE TABLE thumb(id INTEGER PRIMARY KEY, sha256, gen, jpeg, phash, used, UNIQUE (sha256, gen));
             CREATE INDEX thumb_used ON thumb(used);
             CREATE TABLE failed(id INTEGER PRIMARY KEY, sha256, gen, permanent, tries, at, UNIQUE (sha256, gen));
             CREATE TABLE meta(id INTEGER PRIMARY KEY, total);
             INSERT INTO meta VALUES (1, 0);
             PRAGMA application_id = {APP_ID}; PRAGMA user_version = {USER_VERSION}; {rows}"
        ))
        .unwrap();
        let want = Connection::open_in_memory().unwrap();
        want.execute_batch(SCHEMA).unwrap();
        c.execute_batch("PRAGMA writable_schema = ON").unwrap();
        for name in ["thumb", "failed", "meta"] {
            let sql: String = want
                .query_row(
                    "SELECT sql FROM sqlite_schema WHERE name = ?1",
                    [name],
                    |r| r.get(0),
                )
                .unwrap();
            c.execute(
                "UPDATE sqlite_schema SET sql = ?1 WHERE name = ?2",
                [&sql, name],
            )
            .unwrap();
        }
    }

    /// A write when the sum is far above the cap deletes one batch at most: the upkeep between the messages deletes
    /// the rest. Control: the upkeep then brings the sum down to the cap.
    #[test]
    fn a_write_evicts_one_batch() {
        let root = dir("one-batch");
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        for n in 0..300 {
            s.put(&key(n), &small(10)).unwrap();
        }
        s.counted = true;
        s.cap = 10;
        s.put(&key(1000), &small(10)).unwrap();
        assert!(
            rows(&mut s, "thumb") >= 301 - EVICT_BATCH,
            "one batch at most"
        );
        upkeep(&mut s);
        assert_eq!(rows(&mut s, "thumb"), 1);
        assert_eq!(s.total, Total::Known(10));
    }

    /// The sum counts bytes with `octet_length` on the bundled SQLite, also for a TEXT value of another program: 'é'
    /// is 2 bytes. A recount, the delete of a bad row at a read, and an eviction each use the byte count. Control:
    /// the value has 1000 characters and 2000 bytes.
    #[test]
    fn lengths_count_bytes() {
        let root = dir("octet");
        let text = "é".repeat(1000);
        let version = generator();
        loose(
            &root,
            &format!(
                "INSERT INTO thumb VALUES (1, zeroblob(32), '{version}', '{text}', zeroblob(8), 1);
                 INSERT INTO thumb VALUES (2, randomblob(32), '{version}', '{text}', zeroblob(8), 2);
                 UPDATE meta SET total = -1;"
            ),
        );
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        let chars: i64 = s
            .call(|c, _| {
                c.query_row("SELECT length(jpeg) FROM thumb WHERE id = 1", [], |r| {
                    r.get(0)
                })
            })
            .unwrap();
        assert_eq!(chars, 1000);
        upkeep(&mut s);
        assert_eq!(s.total, Total::Known(4000));
        assert!(matches!(s.get(&[0; 32]), Ok(Lookup::Miss)));
        assert_eq!(s.total, Total::Known(2000));
        s.cap = 0;
        upkeep(&mut s);
        assert_eq!((rows(&mut s, "thumb"), s.total), (0, Total::Known(0)));
    }

    /// An upkeep batch that each try interrupts waits for its retry time after `MAX_INTERRUPTS` tries. Until then,
    /// a write and a failed mark store nothing: after 3,000 writes, the rows and the bytes are still in the cap. Each
    /// wait in a row doubles, up to `RETRY_MAX`. Control: after the retry time, the same recount ends, the wait goes
    /// back to its first value, and a write stores again and evicts to the cap.
    #[test]
    fn interrupted_upkeep_waits_and_stores_nothing() {
        let root = dir("interrupts");
        let cap = 20_000;
        let mut s = Store::open(&root, cap, CALL_LIMIT).unwrap();
        let first = Duration::from_secs(1200);
        s.upkeep = Backoff::new(first);
        for n in 0..2000 {
            s.put(&key(n), &small(10)).unwrap();
        }
        let recount = Total::Counting {
            after: i64::MIN,
            sum: 0,
        };
        let interrupt = |s: &mut Store| {
            s.total = recount;
            s.limit = Duration::ZERO;
            let mut tries = 0;
            while s.pending() && tries < 100 {
                s.step();
                tries += 1;
            }
            s.limit = CALL_LIMIT;
            assert_eq!((tries, s.total), (MAX_INTERRUPTS, recount));
        };
        interrupt(&mut s);
        assert_eq!(s.upkeep.next, first * 2);
        for n in 5000..8000 {
            s.put(&key(n), &small(10)).unwrap();
        }
        for n in 0..10 {
            s.fail(&key(n), true).unwrap();
        }
        let bytes: i64 = s
            .call(|c, _| {
                c.query_row("SELECT sum(octet_length(jpeg)) FROM thumb", [], |r| {
                    r.get(0)
                })
            })
            .unwrap();
        assert_eq!(
            (rows(&mut s, "thumb"), bytes, rows(&mut s, "failed")),
            (2000, 20_000, 0)
        );
        assert!(bytes as u64 <= cap);
        s.upkeep.until = Some(Instant::now());
        interrupt(&mut s);
        assert_eq!(s.upkeep.next, RETRY_MAX);
        s.upkeep.until = Some(Instant::now());
        upkeep(&mut s);
        assert_eq!(s.total, Total::Known(20_000));
        assert_eq!((s.upkeep.next, s.upkeep.until), (first, None));
        s.put(&key(9000), &small(10)).unwrap();
        upkeep(&mut s);
        assert_eq!(
            (rows(&mut s, "thumb"), s.total),
            (2000, Total::Known(20_000))
        );
    }

    /// After an interrupted open, the requests before the retry time do not try the open again: each read is a
    /// miss, and a write stores nothing. 100 requests make one open try, not 100. Control: after the retry time,
    /// the next request opens the cache and reads its failed mark, and the wait goes back to its first value.
    #[test]
    fn a_failed_open_waits_for_its_retry_time() {
        let root = dir("reopen");
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        for n in 0..2000 {
            s.fail(&key(n), true).unwrap();
        }
        drop(s);
        let mut s = Store::open(&root, DEFAULT_CAP, Duration::ZERO).unwrap();
        assert!(s.conn.is_none(), "the cache is off");
        for n in 0..100 {
            assert!(matches!(s.get(&key(n)), Ok(Lookup::Miss)));
            s.put(&key(n), &small(10)).unwrap();
        }
        assert_eq!(s.reopen.next, RETRY_FIRST * 2, "one open try");
        s.limit = CALL_LIMIT;
        assert!(matches!(s.get(&key(0)), Ok(Lookup::Miss)));
        assert!(s.conn.is_none(), "no open try before the retry time");
        s.reopen.until = Some(Instant::now());
        assert!(matches!(s.get(&key(0)), Ok(Lookup::Failed)));
        assert_eq!((s.reopen.next, rows(&mut s, "thumb")), (RETRY_FIRST, 0));
    }

    /// Two instances use one cache, and both find damage. The second one opens the cache that the first one made, and
    /// does not delete it: it reads the thumbnail that the first one stored after its rebuild. Control: the rebuild
    /// of the first one deletes the old thumbnail.
    #[test]
    fn a_second_rebuild_keeps_the_new_cache() {
        let root = dir("two-rebuilds");
        let mut a = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        a.put(&key(1), &small(10)).unwrap();
        let mut b = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        a.rebuild().unwrap();
        assert!(matches!(a.get(&key(1)), Ok(Lookup::Miss)));
        a.put(&key(2), &small(20)).unwrap();
        b.rebuild().unwrap();
        assert!(matches!(b.get(&key(2)), Ok(Lookup::Hit(t)) if t == small(20)));
        b.put(&key(3), &small(30)).unwrap();
        assert!(matches!(a.get(&key(3)), Ok(Lookup::Hit(t)) if t == small(30)));
    }

    /// Another instance holds the write lock of SQLite during the open: the cache stays off, and no file is deleted.
    /// Control: without the lock, the next open reads the stored thumbnail.
    #[test]
    fn a_busy_cache_is_not_made_again() {
        let root = dir("busy");
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        s.put(&key(1), &small(10)).unwrap();
        let other = Connection::open(root.join(FILE)).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        let off = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        assert!(off.conn.is_none(), "the cache is off");
        other.execute_batch("ROLLBACK").unwrap();
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        assert!(matches!(s.get(&key(1)), Ok(Lookup::Hit(_))));
    }

    /// A folder at a cache file name: the store opens with the cache off, reads are misses and writes store nothing.
    /// After the folder is gone and the retry time is over, the next call opens the cache.
    #[test]
    fn a_cache_that_cannot_be_made_recovers() {
        let root = dir("recovers");
        std::fs::create_dir(root.join(FILE)).unwrap();
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        s.put(&key(1), &small(10)).unwrap();
        assert!(matches!(s.get(&key(1)), Ok(Lookup::Miss)));
        assert!(s.conn.is_none() && s.reopen.waiting());
        std::fs::remove_dir(root.join(FILE)).unwrap();
        s.reopen.until = Some(Instant::now());
        s.put(&key(1), &small(10)).unwrap();
        assert!(matches!(s.get(&key(1)), Ok(Lookup::Hit(_))));
    }

    /// Another instance writes between the read and the INSERT of a `put`: SQLite asks the authorizer when it prepares
    /// the INSERT, and the authorizer writes with a second connection. The `put` still stores its thumbnail. Control:
    /// the second connection tried its write.
    #[test]
    fn a_write_of_another_instance_during_a_put_loses_nothing() {
        use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
        let root = dir("put-race");
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        let other = Connection::open(root.join(FILE)).unwrap();
        other.busy_timeout(Duration::ZERO).unwrap();
        let tries = Arc::new(AtomicU64::new(0));
        let count = tries.clone();
        let hook = move |ctx: AuthContext<'_>| {
            if matches!(
                ctx.action,
                AuthAction::Insert {
                    table_name: "thumb"
                }
            ) {
                count.fetch_add(1, Ordering::Relaxed);
                let _ = other.execute("UPDATE meta SET total = total + 1", []);
            }
            Authorization::Allow
        };
        let conn = s.conn.as_mut().unwrap();
        conn.authorizer(Some(hook)).unwrap();
        let stored = s.put(&key(1), &small(10));
        assert_eq!(tries.load(Ordering::Relaxed), 1, "control");
        stored.unwrap();
        assert!(matches!(s.get(&key(1)), Ok(Lookup::Hit(_))));
    }

    /// A failed mark with an id above `FAILED_ID_MAX` makes the cache again at the open. Control: the id
    /// `FAILED_ID_MAX` stays.
    #[test]
    fn a_failed_id_at_the_end_is_made_again() {
        for (id, left) in [(i64::MAX, 0), (FAILED_ID_MAX, 1)] {
            let root = dir("failed-id");
            drop(Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap());
            let c = Connection::open(root.join(FILE)).unwrap();
            c.execute(
                "INSERT INTO failed VALUES (?1, zeroblob(32), ?2, 1, 1, 0)",
                params![id, generator()],
            )
            .unwrap();
            drop(c);
            let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
            assert_eq!(rows(&mut s, "failed"), left, "id {id}");
        }
    }

    /// A sum from `meta` above the real sum: an eviction recounts first and deletes no row that fits in the cap.
    /// Control: after the recount, a real sum above the cap evicts.
    #[test]
    fn an_eviction_from_a_stored_sum_recounts() {
        let root = dir("stored-sum");
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        for n in 0..100 {
            s.put(&key(n), &small(30)).unwrap();
        }
        s.call(|c, _| c.execute(SET_TOTAL, [10_000])).unwrap();
        drop(s);
        let mut s = Store::open(&root, 10_000, CALL_LIMIT).unwrap();
        assert_eq!(s.total, Total::Known(10_000));
        s.put(&key(1000), &small(30)).unwrap();
        upkeep(&mut s);
        assert_eq!((rows(&mut s, "thumb"), s.total), (101, Total::Known(3030)));
        s.cap = 3000;
        s.put(&key(1001), &small(30)).unwrap();
        upkeep(&mut s);
        assert_eq!(s.total, Total::Known(3000));
    }

    /// An interrupted key check leaves the cache off (`Later`), and no row is deleted. Control: with the normal
    /// limit, the same file opens. A failed mark with values that are not integers is a miss, not an error.
    #[test]
    fn an_interrupted_key_check_leaves_the_cache_off() {
        let root = dir("key-check");
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        for n in 0..2000 {
            s.fail(&key(n), true).unwrap();
        }
        drop(s);
        let s = Store::open(&root, DEFAULT_CAP, Duration::ZERO).unwrap();
        assert!(s.conn.is_none(), "the cache is off");
        drop(s);
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        assert_eq!(rows(&mut s, "failed"), 2000);
        let root = dir("mark-types");
        let version = generator();
        loose(
            &root,
            &format!("INSERT INTO failed VALUES (1, zeroblob(32), '{version}', 'x', 'y', 'z');"),
        );
        let mut s = Store::open(&root, DEFAULT_CAP, CALL_LIMIT).unwrap();
        assert!(matches!(s.get(&[0; 32]), Ok(Lookup::Miss)));
    }
}
