//! The stored previews (VIEW-014, ARCHITECTURE.md section 3.4): one JPEG in the cache folder for each photo that is
//! expensive to decode, and the thread that makes them in the background.
//!
//! The files are `previews/<library>/<generator>-<edge>/<key>.jpg`. `<key>` is the key of the thumbnail
//! (`thumbs::library_key`). `<library>` has the two numbers of `thumbs::Place`, so that a lock of pictures finds the
//! previews of the time before a move of the library folder. The files are the only record: a missing file is made again,
//! and a restart goes on where the last run ended. An empty file is a mark: the helper cannot make this preview.
//!
//! The JPEG bytes are hostile to each consumer, as the bytes of a helper reply are: only a helper decodes them.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use rustix::fs::{AtFlags, FileType, Mode, OFlags};
use rustix::io::Errno;
use vernicia_proto::jpeg_buf_len;

use crate::db::Db;
use crate::grid::FileRef;
use crate::log::{Level, log};
use crate::pinned;
use crate::pool::{Class, Pool};
use crate::thumbs::{self, Error, Generator, Kind, Place, Source};
use crate::work::Count;

/// The shortest and the longest edge of a stored preview in pixels.
pub const EDGE_MIN: u32 = 2560;
pub const EDGE_MAX: u32 = 3840;
/// The version of the preview encoder of the helper. Increase it when the helper makes other bytes for the same file:
/// the fill then deletes the old previews.
pub const GENERATOR: &str = "v1";
/// The space that the fill keeps free in the cache for each running job.
const RESERVE: u64 = 4 << 20;
/// The wait after the pool stopped a preview for a more important job.
const PAUSE: Duration = Duration::from_millis(500);

const FOLDER: &str = "previews";

/// The edge of the previews for a largest monitor with the long side `monitor` in pixels of the display.
pub fn edge(monitor: u32) -> u32 {
    monitor.clamp(EDGE_MIN, EDGE_MAX)
}

/// The files of the previews in one cache folder.
pub struct Previews {
    cache: OwnedFd,
    root: PathBuf,
    state: Mutex<State>,
    /// The fill, for a preview that is damaged.
    fill: OnceLock<mpsc::Sender<Msg>>,
}

#[derive(Default)]
struct State {
    /// The folder of the open library below `previews`.
    library: Option<String>,
    /// The count of purges. A preview of a job that started before a purge is not stored.
    purges: u64,
}

/// One file in the cache.
struct Stored {
    /// The folder below `previews`, and the name.
    dir: String,
    name: String,
    len: u64,
    mtime: i64,
}

fn io(what: &Path, e: impl std::fmt::Display) -> Error {
    Error::new(Kind::Io, format!("{}: {e}", what.display()))
}

/// The text of `e` names the folder of the previews already.
fn pin(e: pinned::Error) -> Error {
    let kind = match e.kind {
        pinned::Kind::Unsafe => Kind::Unsafe,
        _ => Kind::Io,
    };
    Error::new(kind, e.text)
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn library_name(place: Place) -> String {
    let [(id, path), _] = place.rows;
    format!("{id:016x}-{path:016x}")
}

/// The names in the folder `dir`, without `.` and `..`. A name that is not UTF-8 is not of vernicia.
fn names(dir: &OwnedFd) -> rustix::io::Result<Vec<String>> {
    let mut out = Vec::new();
    for e in rustix::fs::Dir::read_from(dir)? {
        let e = e?;
        if let Ok(n) = e.file_name().to_str()
            && n != "."
            && n != ".."
        {
            out.push(n.to_owned());
        }
    }
    Ok(out)
}

/// The folders in `dir`. Another program can put its own file there, and a symlink is not followed.
fn folders(dir: &OwnedFd) -> rustix::io::Result<Vec<String>> {
    let mut all = names(dir)?;
    all.retain(|n| {
        rustix::fs::statat(dir, n.as_str(), AtFlags::SYMLINK_NOFOLLOW)
            .is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Directory)
    });
    Ok(all)
}

/// Deletes the folder `name` in `dir`. It stays when it has a file of another program.
fn rmdir(dir: &OwnedFd, name: &str) -> rustix::io::Result<()> {
    match rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR) {
        Err(Errno::NOTEMPTY | Errno::EXIST | Errno::NOENT) => Ok(()),
        r => r,
    }
}

/// The edge of a folder `<generator>-<edge>` of this generator version.
fn edge_of(dir: &str) -> Option<u32> {
    let (r#gen, edge) = dir.rsplit_once('-')?;
    edge.parse().ok().filter(|_| r#gen == GENERATOR)
}

/// Deletes the file `name`. A folder with this name is no preview: it stays, and it stops no purge.
fn unlink(dir: &OwnedFd, name: &str) -> rustix::io::Result<bool> {
    match rustix::fs::unlinkat(dir, name, AtFlags::empty()) {
        Ok(()) => Ok(true),
        Err(Errno::NOENT | Errno::ISDIR) => Ok(false),
        Err(e) => Err(e),
    }
}

impl Previews {
    pub(crate) fn new(cache: &OwnedFd, root: &Path) -> Result<Self, Error> {
        Ok(Self {
            cache: cache.try_clone().map_err(|e| io(root, e))?,
            root: root.join(FOLDER),
            state: Mutex::default(),
            fill: OnceLock::new(),
        })
    }

    pub(crate) fn set_place(&self, place: Place) {
        self.lock().library = Some(library_name(place));
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The count of purges, for [`Previews::put`].
    pub(crate) fn purges(&self) -> u64 {
        self.lock().purges
    }

    /// The folder `path` below the cache folder, or `None` when it does not exist. Follows no symlink.
    fn dir(&self, path: &[&str]) -> Result<Option<OwnedFd>, Error> {
        let mut fd = None;
        for name in std::iter::once(&FOLDER).chain(path) {
            let at = fd.as_ref().unwrap_or(&self.cache);
            match pinned::existing_dir(at, name, &self.root) {
                Ok(Some(d)) => fd = Some(d),
                Ok(None) => return Ok(None),
                Err(e) => return Err(pin(e)),
            }
        }
        Ok(fd)
    }

    /// The folders `<library>/<generator>-<edge>` of `library`, the largest edge first.
    fn edges(&self, library: &str) -> Result<Vec<(String, OwnedFd)>, Error> {
        let Some(dir) = self.dir(&[library])? else {
            return Ok(vec![]);
        };
        let mut all = folders(&dir).map_err(|e| io(&self.root, e))?;
        all.sort_by_key(|n| std::cmp::Reverse(edge_of(n)));
        let open = |n: String| Ok(self.dir(&[library, &n])?.map(|d| (n, d)));
        all.into_iter()
            .filter_map(|n| open(n).transpose())
            .collect()
    }

    /// The stored preview of `key` for a read, and the edge that no side of it exceeds. `None` when there is none. A file
    /// that is not a complete JPEG is deleted.
    pub fn get(&self, key: &[u8; 32]) -> Option<(File, u32)> {
        let library = self.lock().library.clone()?;
        let name = format!("{}.jpg", hex(key));
        for (dir, fd) in self.edges(&library).ok()? {
            let Some(edge) = edge_of(&dir).filter(|e| *e <= EDGE_MAX) else {
                continue;
            };
            let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
            let Ok(file) = rustix::fs::openat(&fd, name.as_str(), flags, Mode::empty()) else {
                continue;
            };
            let file = File::from(file);
            match complete(&file, edge) {
                Some(true) => return Some((file, edge)),
                // A mark.
                Some(false) => {}
                None => self.damaged(key),
            }
        }
        None
    }

    /// The path of the stored preview of `key` for another program (B11). When there is none, `make` gives a JPEG with no side
    /// above `edge`, and it is stored as the preview. The other program can read it as long as the limit of the cache and
    /// a purge leave it there.
    pub fn path(
        &self,
        key: &[u8; 32],
        edge: u32,
        make: impl FnOnce() -> Option<Vec<u8>>,
    ) -> Result<Option<PathBuf>, Error> {
        let purges = self.purges();
        let path = |(file, _): (File, u32)| pinned::real_path(&file, &self.root).map_err(pin);
        if let Some(found) = self.get(key) {
            return path(found).map(Some);
        }
        let good = |j: &Vec<u8>| !j.is_empty() && j.len() as u64 <= jpeg_buf_len(edge);
        let Some(jpeg) = make().filter(good) else {
            return Ok(None);
        };
        // After a purge, the picture can be a locked one.
        match self.put(key, edge, &jpeg, purges)? {
            true => self.get(key).map(path).transpose(),
            false => Ok(None),
        }
    }

    /// Deletes the preview of `key`, which does not decode. The fill makes it again.
    pub fn damaged(&self, key: &[u8; 32]) {
        log(
            Level::Warn,
            "previews",
            "a stored preview is damaged; deleted",
        );
        self.discard(&[*key]);
    }

    /// Deletes the previews of `keys`. The fill makes the ones that it stores again.
    pub fn discard(&self, keys: &[[u8; 32]]) {
        if keys.is_empty() {
            return;
        }
        if let Err(e) = self.remove(keys) {
            log(Level::Warn, "previews", &e.text);
        } else if let Some(fill) = self.fill.get() {
            let _ = fill.send(Msg::Again);
        }
    }

    /// Deletes each file of `keys`, in the folder of each library, generator and edge.
    fn remove(&self, keys: &[[u8; 32]]) -> Result<(), Error> {
        let _state = self.lock();
        let Some(root) = self.dir(&[])? else {
            return Ok(());
        };
        for library in folders(&root).map_err(|e| io(&self.root, e))? {
            for (_, dir) in self.edges(&library)? {
                let mut gone = false;
                for key in keys.iter().map(|k| hex(k)) {
                    for end in ["jpg", "tmp"] {
                        gone |=
                            unlink(&dir, &format!("{key}.{end}")).map_err(|e| io(&self.root, e))?;
                    }
                }
                if gone {
                    rustix::fs::fsync(&dir).map_err(|e| io(&self.root, e))?;
                }
            }
        }
        Ok(())
    }

    /// `Thumbs::purge`: the previews of `keys` go, and no job that runs now stores one.
    pub(crate) fn purge(&self, keys: &[[u8; 32]]) -> Result<(), Error> {
        self.lock().purges += 1;
        self.remove(keys)
    }

    /// `Thumbs::renew_old`: deletes the previews of the library at `place` that can have other keys: the folders with the
    /// same id and another path, or with the same path and another id.
    pub(crate) fn renew(&self, place: Place) -> Result<(), Error> {
        let mut state = self.lock();
        state.library = Some(library_name(place));
        state.purges += 1;
        let Some(root) = self.dir(&[])? else {
            return Ok(());
        };
        let own = library_name(place);
        for name in folders(&root).map_err(|e| io(&self.root, e))? {
            let same = |a: Option<(&str, &str)>, b: Option<(&str, &str)>| {
                a.zip(b).is_some_and(|(a, b)| a.0 == b.0 || a.1 == b.1)
            };
            if name != own && same(name.split_once('-'), own.split_once('-')) {
                self.remove_library(&root, &name)?;
            }
        }
        Ok(())
    }

    fn remove_library(&self, root: &OwnedFd, name: &str) -> Result<(), Error> {
        let e = |e| io(&self.root, e);
        for (edge, _) in self.edges(name)? {
            self.remove_edge(name, &edge)?;
        }
        rmdir(root, name).map_err(e)?;
        rustix::fs::fsync(root).map_err(e)
    }

    /// Deletes the folder `edge` of `library` with its files.
    fn remove_edge(&self, library: &str, edge: &str) -> Result<(), Error> {
        let e = |e| io(&self.root, e);
        if let Some(dir) = self.dir(&[library, edge])? {
            let ours = |n: &String| n.ends_with(".jpg") || n.ends_with(".tmp");
            for file in names(&dir).map_err(e)?.into_iter().filter(ours) {
                unlink(&dir, &file).map_err(e)?;
            }
        }
        match self.dir(&[library])? {
            Some(up) => rmdir(&up, edge).map_err(e),
            None => Ok(()),
        }
    }

    /// Stores `jpeg` as the preview of `key`, or a mark when it is empty. The file gets its name when its bytes are on the
    /// disk. Stores nothing when a purge came after `purges`.
    pub(crate) fn put(
        &self,
        key: &[u8; 32],
        edge: u32,
        jpeg: &[u8],
        purges: u64,
    ) -> Result<bool, Error> {
        let state = self.lock();
        let Some(library) = state.library.as_ref().filter(|_| state.purges == purges) else {
            return Ok(false);
        };
        let mut dir = pinned::private_dir(&self.cache, FOLDER, &self.root).map_err(pin)?;
        for name in [library, &format!("{GENERATOR}-{edge}")] {
            dir = pinned::private_dir(&dir, name, &self.root).map_err(pin)?;
        }
        let (tmp, name) = (format!("{}.tmp", hex(key)), format!("{}.jpg", hex(key)));
        let write = || -> std::io::Result<()> {
            unlink(&dir, &tmp)?;
            let fd = pinned::private_file(&dir, &tmp, &self.root, true)
                .map_err(|e| std::io::Error::other(e.text))?;
            let mut file = File::from(fd);
            file.write_all(jpeg)?;
            file.sync_data()?;
            Ok(rustix::fs::renameat(&dir, &tmp, &dir, &name)?)
        };
        write().map_err(|e| {
            let _ = unlink(&dir, &tmp);
            io(&self.root, e)
        })?;
        // The new one takes the place of a smaller one, from the time of a smaller monitor.
        if !jpeg.is_empty() {
            for (old, dir) in self.edges(library)? {
                if edge_of(&old) < Some(edge) {
                    unlink(&dir, &name).map_err(|e| io(&self.root, e))?;
                }
            }
        }
        Ok(true)
    }

    /// The previews of all libraries. The folders of another generator version and the remains of a stopped write go.
    /// Takes the lock only to delete the remains of a write, because the read of many files must not hold up a
    /// [`Previews::get`]. A file that a purge deletes during the scan is left out or has no effect.
    fn scan(&self) -> Result<Vec<Stored>, Error> {
        let mut out = Vec::new();
        let Some(root) = self.dir(&[])? else {
            return Ok(out);
        };
        for library in folders(&root).map_err(|e| io(&self.root, e))? {
            for (edge, dir) in self.edges(&library)? {
                if edge_of(&edge).is_none() {
                    self.remove_edge(&library, &edge)?;
                    continue;
                }
                for name in names(&dir).map_err(|e| io(&self.root, e))? {
                    if name.ends_with(".tmp") {
                        // A write that runs has the lock until its file has its name.
                        let _state = self.lock();
                        let _ = unlink(&dir, &name);
                        continue;
                    }
                    let st = rustix::fs::statat(&dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW);
                    if let Ok(st) = st
                        && name.ends_with(".jpg")
                    {
                        out.push(Stored {
                            dir: format!("{library}/{edge}"),
                            name,
                            // st_size is i64 on each Linux target.
                            len: st.st_size as u64,
                            mtime: pinned::mtime_ns(&st),
                        });
                    }
                }
            }
        }
        Ok(out)
    }

    fn evict(&self, s: &Stored) -> Result<(), Error> {
        let _state = self.lock();
        let path: Vec<&str> = s.dir.split('/').collect();
        if let Some(dir) = self.dir(&path)? {
            unlink(&dir, &s.name).map_err(|e| io(&self.root, e))?;
        }
        Ok(())
    }

    /// The size of the thumbnail cache, which shares the limit.
    fn thumbs_size(&self) -> u64 {
        rustix::fs::statat(&self.cache, "thumbs.db", AtFlags::SYMLINK_NOFOLLOW)
            .map_or(0, |st| st.st_size as u64)
    }
}

/// `Some(true)` for a regular file with the start and the end of a JPEG and a length that a helper reply can have,
/// `Some(false)` for an empty one, else `None`.
fn complete(file: &File, edge: u32) -> Option<bool> {
    let st = rustix::fs::fstat(file).ok()?;
    let len = st.st_size as u64;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile || len > jpeg_buf_len(edge) {
        return None;
    }
    if len == 0 {
        return Some(false);
    }
    let (mut start, mut end) = ([0; 2], [0; 2]);
    file.read_exact_at(&mut start, 0).ok()?;
    file.read_exact_at(&mut end, len.checked_sub(2)?).ok()?;
    (start == [0xff, 0xd8] && end == [0xff, 0xd9]).then_some(true)
}

enum Msg {
    /// The pictures of the library or the files of the cache changed.
    Again,
    Hold(bool),
    Done(usize, Result<Vec<u8>, Error>),
    /// [`Fill::idle`].
    Idle(mpsc::Sender<()>),
    Stop,
}

/// What the fill needs.
pub struct Work<H> {
    pub db: Arc<Db>,
    /// The library folder.
    pub root: Arc<OwnedFd>,
    /// `thumbs::namespace` of the library.
    pub namespace: [u8; 32],
    pub previews: Arc<Previews>,
    pub pool: Arc<Pool<H>>,
    /// The size limit of the cache folder in bytes, with the thumbnails.
    pub cap: u64,
    /// The edge of new previews: [`edge`].
    pub edge: u32,
    /// The most jobs in the pool at a time.
    pub jobs: usize,
}

/// The thread that makes the missing previews. The drop stops its jobs and waits for the thread, not for the jobs.
pub struct Fill {
    tx: mpsc::Sender<Msg>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    count: Arc<Count>,
}

impl Fill {
    /// Starts the thread. It goes through the photos of [`crate::grid::expensive`], newest first.
    pub fn start<H: Generator + Send + 'static>(work: Work<H>) -> std::io::Result<Self> {
        let (tx, rx) = mpsc::channel();
        let _ = work.previews.fill.set(tx.clone());
        let stop = Arc::new(AtomicBool::new(false));
        let count = Arc::<Count>::default();
        let filler = Filler {
            work,
            count: Arc::clone(&count),
            tx: tx.clone(),
            stop: Arc::clone(&stop),
            running: HashMap::new(),
            tried: HashSet::new(),
            pass: Pass::default(),
            again: true,
            held: false,
            pause: None,
            waiting: Vec::new(),
        };
        let thread = std::thread::Builder::new()
            .name("previews".into())
            .spawn(move || filler.run(&rx))?;
        Ok(Self {
            tx,
            stop,
            thread: Some(thread),
            count,
        })
    }

    /// The previews of this pass. It rests in a hold.
    pub fn count(&self) -> &Arc<Count> {
        &self.count
    }

    /// Looks for missing previews again, for example after an import.
    pub fn again(&self) {
        let _ = self.tx.send(Msg::Again);
    }

    /// Stops the jobs and makes no preview until `hold(false)`: a lock of pictures deletes files of the library.
    pub fn hold(&self, on: bool) {
        let _ = self.tx.send(Msg::Hold(on));
    }

    /// Waits until no job runs, and no photo waits for its preview except in a hold. For the tests.
    #[doc(hidden)]
    pub fn idle(&self, limit: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        let _ = self.tx.send(Msg::Idle(tx));
        // The thread drops the sender.
        rx.recv_timeout(limit) == Err(mpsc::RecvTimeoutError::Disconnected)
    }
}

impl Drop for Fill {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.tx.send(Msg::Stop);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// One way through the photos.
#[derive(Default)]
struct Pass {
    photos: Vec<FileRef>,
    next: usize,
    /// The photos whose job the pool stopped.
    again: Vec<usize>,
    /// The files that can go when the cache is full, with the index of their photo. The last one goes first: first the
    /// files of no photo in the list, the oldest before the others, then the ones of the oldest photos.
    spare: Vec<(Option<usize>, Stored)>,
    /// The photos with a preview or a mark that is good for the edge.
    have: HashSet<usize>,
    /// The bytes of all previews in the cache.
    total: u64,
    purges: u64,
    /// The photos of this pass that had no preview, and the ones of them that are done.
    need: u64,
    made: u64,
}

struct Filler<H> {
    work: Work<H>,
    count: Arc<Count>,
    tx: mpsc::Sender<Msg>,
    stop: Arc<AtomicBool>,
    /// The stop flag of each job in the pool.
    running: HashMap<usize, Arc<AtomicBool>>,
    /// The photos that failed in this run of the program with no mark in the cache.
    // ponytail: a photo that crashes the helper crashes it one time in each run of the program. Upgrade: a mark with a
    // count, as the failed marks of the thumbnails.
    tried: HashSet<[u8; 32]>,
    pass: Pass,
    /// A new pass is necessary.
    again: bool,
    held: bool,
    /// No new job before this time.
    pause: Option<Instant>,
    waiting: Vec<mpsc::Sender<()>>,
}

impl<H: Generator + Send + 'static> Filler<H> {
    fn run(mut self, rx: &mpsc::Receiver<Msg>) {
        while !self.stop.load(Ordering::Relaxed) {
            self.go_on();
            let Pass { made, need, .. } = self.pass;
            let runs = !self.held && need > 0;
            self.count.set(runs.then_some((made, Some(need))));
            let msg = match self.pause {
                Some(t) => match rx.recv_timeout(t.saturating_duration_since(Instant::now())) {
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        self.pause = None;
                        continue;
                    }
                    r => r.ok(),
                },
                None => rx.recv().ok(),
            };
            let Some(msg) = msg else { break };
            self.take(msg);
            // Several changes that wait give one pass.
            for msg in rx.try_iter() {
                self.take(msg);
            }
        }
        self.count.set(None);
        self.stop_jobs();
    }

    /// Starts a new pass when one is necessary, and gives jobs to the pool.
    fn go_on(&mut self) {
        if !self.held && self.again && self.running.is_empty() {
            self.again = false;
            self.pass = self.list().unwrap_or_else(|e| {
                log(Level::Warn, "previews", &e);
                Pass::default()
            });
        }
        if !self.held && !self.again && self.pause.is_none() {
            while self.running.len() < self.work.jobs.max(1)
                && let Some(i) = self.next()
            {
                self.submit(i);
            }
            if self.running.is_empty() {
                // The end of the pass. Its lists can have many megabytes.
                self.pass = Pass::default();
                self.waiting.clear();
            }
        }
        if self.held && self.running.is_empty() {
            self.waiting.clear();
        }
    }

    fn take(&mut self, msg: Msg) {
        match msg {
            Msg::Again => self.again = true,
            Msg::Hold(on) => {
                self.held = on;
                self.again = true;
                if on {
                    self.stop_jobs();
                }
            }
            Msg::Done(i, result) => {
                if self.done(i, result) {
                    self.pause = Some(Instant::now() + PAUSE);
                }
            }
            Msg::Idle(tx) => self.waiting.push(tx),
            // The flag `stop` is set.
            Msg::Stop => {}
        }
    }

    fn stop_jobs(&self) {
        for stop in self.running.values() {
            stop.store(true, Ordering::Relaxed);
        }
    }

    fn key(&self, f: &FileRef) -> [u8; 32] {
        thumbs::library_key(&self.work.namespace, &f.sha256)
    }

    /// The photos and the files of a new pass. Two photos with the same bytes have one preview.
    fn list(&self) -> Result<Pass, String> {
        let w = &self.work;
        // Before the read of the photos: a purge after this line can delete the preview of a photo in the list.
        let purges = w.previews.purges();
        let library = w.previews.lock().library.clone();
        let library = library.ok_or("no library is open")?;
        let photos = (w.db.reader())
            .and_then(|r| crate::grid::expensive(&r))
            .map_err(|e| format!("the list of photos: {e}"))?;
        let mut index = HashMap::new();
        for (i, f) in photos.iter().enumerate() {
            index.entry(hex(&self.key(f)) + ".jpg").or_insert(i);
        }
        let mut pass = Pass {
            purges,
            ..Pass::default()
        };
        for s in w.previews.scan().map_err(|e| e.text)? {
            pass.total += s.len;
            let (lib, dir) = s.dir.split_once('/').unwrap_or_default();
            let photo = index.get(&s.name).copied().filter(|_| lib == library);
            let good = s.len == 0 || edge_of(dir) >= Some(w.edge);
            if let Some(i) = photo.filter(|_| good) {
                pass.have.insert(i);
            }
            pass.spare.push((photo, s));
        }
        pass.spare
            .sort_by_key(|(i, s)| (i.is_none(), i.unwrap_or(0), std::cmp::Reverse(s.mtime)));
        // The second photo with the same bytes needs no job.
        let double = |i: &usize| index.get(&(hex(&self.key(&photos[*i])) + ".jpg")) != Some(i);
        pass.have.extend((0..photos.len()).filter(double));
        let need = |(i, f): &(usize, &FileRef)| {
            !pass.have.contains(i) && !self.tried.contains(&self.key(f))
        };
        pass.need = photos.iter().enumerate().filter(need).count() as u64;
        pass.photos = photos;
        Ok(pass)
    }

    /// The next photo that needs a preview, when the cache has room for it.
    fn next(&mut self) -> Option<usize> {
        let i = loop {
            let i = match self.pass.again.pop() {
                Some(i) => i,
                None => {
                    self.pass.next += 1;
                    self.pass.next - 1
                }
            };
            let photo = self.pass.photos.get(i);
            if photo.is_none() {
                self.make_room(usize::MAX, 0);
                return None;
            }
            let failed = photo.is_some_and(|f| self.tried.contains(&self.key(f)));
            if !self.pass.have.contains(&i) && !failed {
                break i;
            }
        };
        if self.make_room(i, RESERVE * (self.running.len() as u64 + 1)) {
            return Some(i);
        }
        log(
            Level::Info,
            "previews",
            "the cache is full: the oldest photos get no stored preview",
        );
        self.pass.next = self.pass.photos.len();
        None
    }

    /// Deletes files until `more` bytes fit in the limit. No file of a photo before `photo` goes, except when the
    /// thumbnails left no space at all (`photo` is `usize::MAX`).
    fn make_room(&mut self, photo: usize, more: u64) -> bool {
        let w = &self.work;
        let budget = w.cap.saturating_sub(w.previews.thumbs_size());
        while self.pass.total + more > budget {
            let newer = |i: Option<usize>| photo != usize::MAX && i.is_some_and(|i| i <= photo);
            if self.pass.spare.last().is_none_or(|(i, _)| newer(*i)) {
                return false;
            }
            let Some((i, s)) = self.pass.spare.pop() else {
                return false;
            };
            if let Err(e) = w.previews.evict(&s) {
                log(Level::Warn, "previews", &e.text);
                return false;
            }
            self.pass.total = self.pass.total.saturating_sub(s.len);
            if let Some(i) = i {
                self.pass.have.remove(&i);
            }
        }
        true
    }

    fn submit(&mut self, i: usize) {
        let w = &self.work;
        let f = &self.pass.photos[i];
        let source = Source::Below {
            root: Arc::clone(&w.root),
            rel: f.rel_path.clone(),
            size: f.size,
            mtime_ns: f.mtime_ns,
        };
        let stop = Arc::new(AtomicBool::new(false));
        self.running.insert(i, Arc::clone(&stop));
        let (tx, edge, flag) = (self.tx.clone(), w.edge, Arc::clone(&stop));
        let job = move |helper: &mut H| {
            let make = || {
                if flag.load(Ordering::Relaxed) {
                    return Err(Error::new(Kind::Unavailable, "stopped"));
                }
                let fd = thumbs::open_source(source)?;
                let jpeg = helper.preview(fd.as_fd(), edge, &flag)?;
                match jpeg.len() as u64 {
                    n if n == 0 || n > jpeg_buf_len(edge) => Err(Error::new(
                        Kind::TooLarge,
                        format!("a preview of {n} bytes"),
                    )),
                    _ => Ok(jpeg),
                }
            };
            // A panic still gives an answer: the fill waits for each job.
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(make))
                .unwrap_or_else(|_| Err(Error::new(Kind::Crash, "the preview job panicked")));
            let _ = tx.send(Msg::Done(i, result));
        };
        w.pool.submit_yielding(Class::StoredPreview, stop, job);
    }

    /// Stores the result of a job. Returns true when the pool stopped the job for a more important one.
    fn done(&mut self, i: usize, result: Result<Vec<u8>, Error>) -> bool {
        let stopped = (self.running.remove(&i)).is_some_and(|s| s.load(Ordering::Relaxed));
        let Some(f) = self.pass.photos.get(i) else {
            return false;
        };
        self.pass.made += 1;
        let (key, w) = (self.key(f), &self.work);
        let jpeg = match result {
            Ok(jpeg) => jpeg,
            Err(e) if stopped && e.kind == Kind::Unavailable => {
                self.pass.made -= 1;
                self.pass.again.push(i);
                return true;
            }
            Err(e) => {
                // The text of the helper can have words of the file: the log gets only the kind.
                let text = format!("no stored preview of a photo: {:?}", e.kind);
                log(Level::Info, "previews", &text);
                if !matches!(e.kind, Kind::Helper | Kind::TooLarge) {
                    self.tried.insert(key);
                    return false;
                }
                vec![]
            }
        };
        match w.previews.put(&key, w.edge, &jpeg, self.pass.purges) {
            Ok(true) => {
                self.pass.total += jpeg.len() as u64;
                self.pass.have.insert(i);
            }
            // A purge came during the pass, so the cache takes no result of it. The photos of the library now are the ones
            // that can have a preview.
            Ok(false) => self.again = true,
            // For example a full disk: no more tries in this pass.
            Err(e) => {
                log(Level::Warn, "previews", &e.text);
                self.tried.insert(key);
                self.pass.next = self.pass.photos.len();
            }
        }
        false
    }
}
