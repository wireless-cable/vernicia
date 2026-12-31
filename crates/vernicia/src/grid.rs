//! The helpers and the data behind the grid model of `vernicia_viewmodel::grid`: the [`Source`] of the open library.
//! The logic is in `vernicia_viewmodel::source`. This file runs the helper client of `vernicia-platform` and maps its
//! errors onto `source::Failure`.
//!
//! - A missing thumbnail comes from the thumbnail cache (`core::thumbs`). Its pool helpers make it with the class
//!   `VisibleThumbnail`, the highest class of the pool (ARC-030).
//! - The cached JPEG becomes pixels in one of the three grid helpers (AD-7). They are outside the pool, so a full
//!   pool does not stop the scroll. The UI process decodes no image (AD-2, VIEW-011).
//! - The stored previews (VIEW-014) fill in the background with the class `StoredPreview` (`core::previews`). A grid helper
//!   decodes the one of the shown picture, and a pool helper the one of a neighbour.
//! - The viewer helper decodes the full image (`source::full_image`). The pool helpers decode the pictures around it with
//!   the class `Neighbour` (VIEW-026).
//! - Each result goes to the main context through `ThumbReply`. The cell data and the details load on a worker
//!   thread.

use std::cell::RefCell;
use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::fs::FileExt as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use vernicia_core::changed::{self, New};
use vernicia_core::db::{Db, Kind};
use vernicia_core::grid::{Entry, FileRef, Look};
use vernicia_core::item::{self, Details, Moved, Part, Pic};
use vernicia_core::log::{HelperLog, Level, log};
use vernicia_core::pool::{Class, Pool, system_cpus, worker_count};
use vernicia_core::previews::{self, Fill, Previews};
use vernicia_core::series::{self, Before};
use vernicia_core::thumbs::{self, GenError, Generator, OpenFile, THUMB_EDGE, Thumb, Thumbs};
use vernicia_core::trash::{Desk, Refreshed};
use vernicia_core::work::Count;
use vernicia_platform::helper::{
    Batch, Decoded, HelperProc, LogFactory, ProcError, viewer_threads,
};
use vernicia_proto::{ErrKind, HelperError, Role, Size};
use vernicia_viewmodel::ErrorMessage;
use vernicia_viewmodel::grid::{
    GiveReply, GridModel, LocationReply, NO_LARGER, NeighbourReply, Series, Source, ThumbReply, To,
    recovery_message, thumb_reason,
};

use crate::import::{HelperMedia, Target, recovery_at_open};
use crate::vault;
use vernicia_viewmodel::source::{
    BATCH, Failure, FullDecoder, GRID_HELPERS, Lane, Probed, decode_batch, drop_elsewhere, full_of,
    gen_result, neighbour_image,
};
use vernicia_viewmodel::viewer::{covers, neighbour_size, neighbour_workers, shrink};
use vernicia_viewmodel::work;

/// The helper binary: `vernicia-helper` in the folder of the program, from its canonical path. Never from `PATH`.
pub fn helper_path() -> std::io::Result<PathBuf> {
    let exe = std::env::current_exe()?.canonicalize()?;
    Ok(exe.with_file_name("vernicia-helper"))
}

/// The log sink of each helper process of a slot: `HelperLog` of core (section 5.2).
fn log_factory(name: String) -> LogFactory {
    let mut n = 0u32;
    Box::new(move || {
        n += 1;
        let mut l = HelperLog::new(&format!("{name}-{n}"));
        Box::new(move |line: &[u8]| {
            l.accept(line);
        })
    })
}

/// A helper slot of the app. True in `stop` ends its requests.
fn slot(helper: &Path, name: String, stop: &Arc<AtomicBool>) -> std::io::Result<HelperProc> {
    let mut h = HelperProc::new(helper, &[], Role::Image, log_factory(name))?;
    h.stop = Arc::clone(stop);
    Ok(h)
}

/// A helper result as a `Failure`: an `Err` reply is `Answer`, or `NoHeic`. `ProcError::Reply` and `ProcError::Usage` are
/// `BadReply`: each try gives the same result. `Spawn` and `Stopped` are `NotStarted`: no helper read the file. Each
/// other error (`Channel`, `Hello`, `Seal`, `LogBudget`) is `Stopped`.
fn result<T>(r: Result<Result<T, HelperError>, ProcError>) -> Result<T, Failure> {
    match r {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) if e.kind == ErrKind::NoHeic => Err(Failure::NoHeic),
        Ok(Err(e)) => Err(Failure::Answer(format!("{:?}: {}", e.kind, e.text))),
        Err(e @ (ProcError::Reply(_) | ProcError::Usage(_))) => {
            Err(Failure::BadReply(format!("{e:?}")))
        }
        Err(e @ (ProcError::Spawn(_) | ProcError::Stopped)) => {
            Err(Failure::NotStarted(format!("{e:?}")))
        }
        Err(e) => Err(Failure::Stopped(format!("{e:?}"))),
    }
}

/// The pixels of one image of a decode reply.
fn pixels((size, px): (Size, Vec<u8>)) -> vernicia_viewmodel::grid::Thumb {
    #[cfg(feature = "perf")]
    crate::perf::decoded();
    let large = px.len() >= LARGE;
    let px = match large {
        true => glib::Bytes::from_owned(Elsewhere(px)),
        false => glib::Bytes::from_owned(px),
    };
    vernicia_viewmodel::grid::Thumb::from_bytes(size.width, size.height, px)
}

/// The kernel needs 12 ms to take the 92 MiB of an image with 24 megapixels back. An image from this size goes on another
/// thread, because its last owner is the UI thread.
const LARGE: usize = 8 << 20;
const PIECE: usize = 2 << 20;

struct Elsewhere(Vec<u8>);

impl AsRef<[u8]> for Elsewhere {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Elsewhere {
    fn drop(&mut self) {
        let mut pixels = std::mem::take(&mut self.0);
        // With no thread, the pixels go here.
        let _ = std::thread::Builder::new().spawn(move || {
            // Each piece goes back alone: the kernel locks the memory of the process, and a frame would wait for all.
            while !pixels.is_empty() {
                pixels.truncate(pixels.len().saturating_sub(PIECE));
                pixels.shrink_to_fit();
            }
        });
    }
}

/// The helper of a pool thread.
pub struct Slot(pub HelperProc);

impl Generator for Slot {
    fn thumb(&mut self, file: BorrowedFd<'_>, edge: u32) -> Result<Thumb, GenError> {
        #[cfg(feature = "perf")]
        let _busy = crate::perf::Busy::new();
        #[cfg(feature = "uitest")]
        vault::hold("thumb");
        gen_result(result(self.0.thumb(file, edge)).map(|(jpeg, phash)| Thumb { jpeg, phash }))
    }

    fn preview(
        &mut self,
        file: BorrowedFd<'_>,
        edge: u32,
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<u8>, GenError> {
        #[cfg(feature = "perf")]
        let _busy = crate::perf::Busy::new();
        gen_result(result(
            self.0.stop_with(stop, |h| h.stored_preview(file, edge)),
        ))
    }
}

/// A helper that decodes full images: the one of the viewer, or one of the pool for a neighbour picture.
struct Viewer<'a>(&'a mut HelperProc);

impl FullDecoder for Viewer<'_> {
    fn probe(&mut self, file: BorrowedFd<'_>) -> Result<Probed, Failure> {
        let size = |s: Size| (s.width, s.height);
        result(self.0.probe(file)).map(|p| Probed {
            size: size(p.size),
            orientation: p.orientation,
            preview: p.embedded_preview.map(size),
        })
    }

    fn full(
        &mut self,
        file: BorrowedFd<'_>,
        width: u32,
        height: u32,
        preview: bool,
    ) -> Result<vernicia_viewmodel::grid::Thumb, Failure> {
        let size = Size { width, height };
        result(match preview {
            true => self.0.preview(file, size),
            false => self.0.full(file, size),
        })
        .map(pixels)
    }
}

/// One decode of a cached JPEG for a grid helper.
enum Job {
    Thumb {
        jpeg: Arc<Thumb>,
        /// The pixels that each side must cover.
        cover: u32,
        reply: ThumbReply,
    },
    /// The stored preview with this key. It gives no reply when there is none.
    Preview([u8; 32], ThumbReply),
    /// The stored preview with this key for a large cell: each side covers these pixels. An error when there is none.
    Cell([u8; 32], u32, ThumbReply),
}

/// The pixels of the stored preview `key`, or `None`. With `cover`, the picture is smaller, but not below these pixels on a
/// side. A preview that does not decode is deleted, and the fill makes it again.
fn stored(
    previews: &Previews,
    key: &[u8; 32],
    cover: Option<u32>,
    decode: impl FnOnce(Batch) -> Result<Result<Decoded, HelperError>, ProcError>,
) -> Option<(vernicia_viewmodel::grid::Thumb, u32)> {
    let (file, edge) = previews.get(key)?;
    let mut jpeg = Vec::new();
    // The file can grow after the check of its length.
    file.take(vernicia_proto::jpeg_buf_len(edge))
        .read_to_end(&mut jpeg)
        .ok()?;
    // With a cover of more than the half, the helper does not make the picture smaller.
    let most = edge / 2 + 1;
    let cover = cover.map_or(most, |c| c.min(most));
    let images = result(Batch::new(&[&jpeg], edge, cover).and_then(decode))
        .and_then(|d| result(d.read().map(Ok)));
    match images {
        Ok(mut images) => Some((pixels(images.pop()?), edge)),
        Err(Failure::NotStarted(_)) => None,
        Err(e) => {
            // The text of the helper can have words of the file: the log gets only the kind.
            let kind = match e {
                Failure::Answer(_) => "Answer",
                Failure::NoHeic => "NoHeic",
                Failure::BadReply(_) => "BadReply",
                Failure::NotStarted(_) => "NotStarted",
                Failure::Stopped(_) => "Stopped",
            };
            log(Level::Warn, "previews", &format!("no decode: {kind}"));
            previews.damaged(key);
            None
        }
    }
}

/// One full decode for the viewer helper.
struct FullJob {
    open: OpenFile,
    stopped: Arc<AtomicBool>,
    reply: ThumbReply,
}

/// The count of libraries and import targets that stay open after a failed start of their close thread
/// (`source::MAX_LEAKED`). One count for both, so that at most `MAX_LEAKED` stay open in all.
pub(crate) static LEAKED: AtomicUsize = AtomicUsize::new(0);

/// The open library behind the grid: the library folder, the database, the thumbnail cache with its pool, and the
/// grid and viewer helpers. The drop stops the helper threads and closes the rest on a worker thread.
pub struct Library {
    lane: Arc<Lane<Job>>,
    /// The lane of the viewer helper. A new item stops the jobs of the old item (`GridModel`).
    viewer: Arc<Lane<FullJob>>,
    /// The library folder. Each thumbnail source opens below it (`thumbs::Source::Below`).
    root: Arc<OwnedFd>,
    /// The thumbnail namespace of this library (`thumbs::namespace`).
    namespace: [u8; 32],
    /// The stop flag of the last [`Source::details`]. It ends the hash of a changed file.
    details: RefCell<Arc<AtomicBool>>,
    /// The library closes: ends the hash of a changed file in [`Source::give`].
    closes: Arc<AtomicBool>,
    /// The edge of new stored previews.
    edge: u32,
    /// The works of a move to the trash and of a restore.
    moving: [Arc<Count>; 2],
    /// `None` only in the drop.
    open: Option<Open>,
    /// The message of the recoveries of the trash (LIB-012) and of an old import (IMP-011) at the start, for the window.
    pub recovery: Option<ErrorMessage>,
    /// The result of the recovery of the locks and unlocks of pictures at the start (VLT-003), for the window.
    pub moves: Option<vault::Recovered>,
}

/// What a lock, an unlock for good and the clean of the backups need. Its owner drops it before `close::library` ends.
#[derive(Clone)]
pub(crate) struct Files {
    pub(crate) thumbs: Arc<Thumbs>,
    pub(crate) db: Arc<Db>,
    pool: Arc<Pool<Slot>>,
}

#[cfg_attr(not(feature = "vault"), expect(dead_code))]
impl Files {
    /// The media of a lock. True in `stop` ends its requests.
    pub(crate) fn media(&self, stop: &Arc<AtomicBool>) -> HelperMedia {
        HelperMedia {
            pool: Arc::clone(&self.pool),
            stop: Arc::clone(stop),
        }
    }
}

/// The parts of a library whose drop waits for running jobs. The fields drop in this order.
struct Open {
    /// First: its thread uses the parts below. `None` when it did not start.
    fill: Option<Fill>,
    /// Its thread uses the parts below too.
    scan: RefCell<Scan>,
    thumbs: Arc<Thumbs>,
    /// The app keeps its own reference, so the drop of `Thumbs` does not drop the pool and wait for its jobs.
    pool: Arc<Pool<Slot>>,
    db: Arc<Db>,
}

/// The time between two scans for changed files.
const SCAN_AGAIN: Duration = Duration::from_secs(60);

/// The thread of [`Library::scan`]. The drop stops it and waits for its end.
#[derive(Default)]
struct Scan {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    started: Option<Instant>,
    /// The model that gets the changed files.
    to: Arc<Mutex<glib::SendWeakRef<GridModel>>>,
    /// A lock of pictures runs.
    held: bool,
    count: Arc<Count>,
}

impl Scan {
    /// The time until the next scan can start, or `None` when it can start now. A scan that runs passed some files already, so it
    /// is no answer to a new request.
    fn wait(&self) -> Option<Duration> {
        let runs = self.thread.as_ref().is_some_and(|t| !t.is_finished());
        if runs || self.held {
            return Some(SCAN_AGAIN);
        }
        let rest = SCAN_AGAIN.saturating_sub(self.started?.elapsed());
        (!rest.is_zero()).then_some(rest)
    }
}

impl Drop for Scan {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Deletes the thumbnails and the stored previews of the old files of `new`.
fn purge_old(thumbs: &Thumbs, namespace: &[u8; 32], new: &[New]) {
    let gone = new.iter().filter_map(|n| n.gone.as_ref());
    let gone: Vec<_> = gone.map(|s| thumbs::library_key(namespace, s)).collect();
    if !gone.is_empty()
        && let Err(e) = thumbs.purge(gone)
    {
        log(Level::Warn, "changed", &format!("old thumbnails stay: {e}"));
    }
}

/// Takes the changed files on any thread: their old pictures leave the cache, and the model of `scan` gets them.
fn tell(
    thumbs: &Arc<Thumbs>,
    namespace: [u8; 32],
    scan: &Scan,
) -> impl Fn(Vec<New>) + Send + use<> {
    let (thumbs, to) = (Arc::clone(thumbs), Arc::clone(&scan.to));
    let context = glib::MainContext::ref_thread_default();
    move |new| {
        purge_old(&thumbs, &namespace, &new);
        let to = Arc::clone(&to);
        context.invoke(move || {
            let model = to.lock().unwrap_or_else(PoisonError::into_inner).upgrade();
            if let Some(m) = model {
                m.files_changed(&new);
            }
        });
    }
}

impl Library {
    /// Runs `work`, a move to the trash or with `restore` back from it, on a worker thread. Then gives its result to `model`.
    fn move_items(
        &self,
        model: &GridModel,
        restore: bool,
        work: impl FnOnce(&Db, &Count) -> Result<Moved, vernicia_core::db::Error> + Send + 'static,
    ) {
        let db = Arc::clone(&self.open().db);
        let count = Arc::clone(&self.moving[usize::from(restore)]);
        count.set(Some((0, None)));
        let weak = model.downgrade();
        glib::spawn_future_local(async move {
            let again = Arc::clone(&db);
            let steps = Arc::clone(&count);
            let r = gio::spawn_blocking(move || {
                #[cfg(feature = "uitest")]
                vault::hold("move");
                let moved = work(&db, &steps);
                let entries = db
                    .reader()
                    .and_then(|r| vernicia_core::grid::entries(&r))
                    .ok();
                (moved.map_err(|e| e.to_string()), entries)
            })
            .await;
            count.set(None);
            let (moved, entries) =
                r.unwrap_or_else(|_| (Err("the worker thread stopped".into()), None));
            let stale = weak
                .upgrade()
                .is_some_and(|m| m.trash_done(restore, moved, entries));
            if !stale {
                return;
            }
            let read = move || {
                again
                    .reader()
                    .and_then(|r| vernicia_core::grid::entries(&r))
            };
            read_again(weak, move || read().ok()).await;
        });
    }

    /// VIEW-016: looks on a thread for the files that another program changed, and gives them to `model`. It does nothing while
    /// a scan or a lock runs, and in the first minute after the start of the last scan. Then it gives the time after which
    /// the caller asks again.
    pub fn scan(&self, model: &GridModel) -> Option<Duration> {
        let open = self.open();
        let mut scan = open.scan.borrow_mut();
        *scan.to.lock().unwrap_or_else(PoisonError::into_inner) = model.downgrade().into();
        let wait = scan.wait();
        if wait.is_some() {
            return wait;
        }
        scan.started = Some(Instant::now());
        scan.stop = Arc::default();
        let (db, root) = (Arc::clone(&open.db), Arc::clone(&self.root));
        let stop = Arc::clone(&scan.stop);
        let found = tell(&open.thumbs, self.namespace, &scan);
        let media = HelperMedia {
            pool: Arc::clone(&open.pool),
            stop: Arc::clone(&stop),
        };
        let count = Arc::clone(&scan.count);
        let work = move || {
            let root = std::os::fd::AsFd::as_fd(&*root);
            let r = changed::scan(&db, root, &media, &stop, &count, found);
            if let Err(e) = r {
                log(
                    Level::Warn,
                    "changed",
                    &format!("the scan ended: {:?}", e.kind),
                );
            }
        };
        let thread = std::thread::Builder::new().name("changed".into());
        scan.thread = thread
            .spawn(work)
            .inspect_err(|e| log(Level::Warn, "changed", &format!("no scan thread: {e}")))
            .ok();
        None
    }

    /// Starts the pool helpers, the cache in `cache` and the grid and viewer helpers. Each helper process starts at
    /// its first request. Call it on a worker thread: it starts processes and threads and opens the cache database.
    /// True in `stop` ends the request of each helper, also in the recovery of this call. `edge` is the edge of new stored
    /// previews (`previews::edge`).
    pub fn start(
        db: Arc<Db>,
        cache: &Path,
        cap: u64,
        edge: u32,
        stop: &Arc<AtomicBool>,
    ) -> Result<Self, String> {
        // The folder that the database open checked, not a second open by path.
        let root = db
            .library_fd()
            .map_err(|e| format!("cannot open the library folder: {e}"))?;
        let id = db
            .library_id()
            .map_err(|e| format!("cannot read the library id: {e}"))?;
        let namespace = thumbs::namespace(db.library(), &id);
        let helper = helper_path().map_err(|e| format!("cannot find the helper program: {e}"))?;
        let n = worker_count(system_cpus()).get();
        let slots = (0..n)
            .map(|i| slot(&helper, format!("pool{i}"), stop).map(Slot))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("helper {}: {e}", helper.display()))?;
        let pool = Arc::new(Pool::with_helpers(slots).map_err(|e| e.to_string())?);
        std::fs::create_dir_all(cache)
            .map_err(|e| format!("cannot make the cache folder {}: {e}", cache.display()))?;
        let thumbs = Thumbs::open(cache, cap, Arc::clone(&pool)).map_err(|e| e.to_string())?;
        thumbs.set_place(thumbs::Place::new(db.library(), &id));
        // LIB-012: a trash that a crash or an error stopped is undone now, and a stopped restore ends. The window shows
        // the count of the items that failed and the first reason. An error of the call goes into the log only.
        // The rows of the photos that the file manager deleted or restored follow too. No step that can fail is between
        // this and the purge: a later start does not find the photos again.
        let found = vernicia_core::trash::refresh(&db, &desk()).unwrap_or_else(|e| {
            let text = format!("the recovery of the trash did not run: {e}");
            log(Level::Warn, "trash", &text);
            Refreshed::default()
        });
        purge(&thumbs, &namespace, &found.gone);
        let trash = found.moved;
        for (id, why) in trash.failed.iter().take(20) {
            log(
                Level::Warn,
                "trash",
                &format!("item {id} stays in the trash: {why}"),
            );
        }
        // IMP-011: the recovery runs after the open of the database and before an import. Its probes use the pool
        // helpers.
        let recovery = recovery_message(&trash, recovery_at_open(&db, &pool));
        // VLT-003: before the first command that can lock, and before the read of the grid order.
        let moves = vault::recover(&db, &thumbs, stop);
        let root = Arc::new(root);
        // VIEW-014: after the recovery, which can delete files of the library and previews.
        let fill = Fill::start(previews::Work {
            db: Arc::clone(&db),
            root: Arc::clone(&root),
            namespace,
            previews: Arc::clone(thumbs.previews()),
            pool: Arc::clone(&pool),
            cap,
            edge,
            jobs: neighbour_workers(n),
        })
        .inspect_err(|e| log(Level::Warn, "previews", &format!("no fill thread: {e}")))
        .ok();
        let library = Self {
            lane: Arc::default(),
            viewer: Arc::default(),
            root,
            namespace,
            details: RefCell::default(),
            closes: Arc::default(),
            edge,
            moving: Default::default(),
            open: Some(Open {
                fill,
                scan: RefCell::default(),
                thumbs: Arc::new(thumbs),
                pool,
                db,
            }),
            moves: Some(moves),
            recovery,
        };
        // An error below drops `library`: the drop stops the helper threads that started.
        for i in 0..GRID_HELPERS {
            let s = slot(&helper, format!("grid{i}"), stop).map_err(|e| e.to_string())?;
            let s = Arc::new(Mutex::new(s));
            // Two threads for each helper: one makes and reads buffers while the helper works for the other.
            for t in 0..2 {
                let (s, l) = (Arc::clone(&s), Arc::clone(&library.lane));
                let previews = Arc::clone(library.open().thumbs.previews());
                let run = move |b| {
                    let mut s = s.lock().unwrap_or_else(PoisonError::into_inner);
                    s.decode_batch(b)
                };
                let same = |a: &Job, b: &Job| match (a, b) {
                    (Job::Thumb { cover: a, .. }, Job::Thumb { cover: b, .. }) => a == b,
                    _ => false,
                };
                let work = move || {
                    while let Some(jobs) = l.pop_batch(BATCH, same) {
                        // One preview, or thumbnails of one size.
                        let mut size = 0;
                        let show = |job| match job {
                            Job::Thumb { jpeg, cover, reply } => {
                                size = cover;
                                Some((jpeg, reply))
                            }
                            Job::Preview(key, reply) => {
                                let (image, _) = stored(&previews, &key, None, &run)?;
                                reply.send(Ok(image));
                                None
                            }
                            Job::Cell(key, cover, reply) => {
                                let image = stored(&previews, &key, Some(cover), &run);
                                reply.send(image.map(|i| i.0).ok_or(NO_LARGER.into()));
                                None
                            }
                        };
                        let thumbs: Vec<_> = jobs.into_iter().filter_map(show).collect();
                        if thumbs.is_empty() {
                            continue;
                        }
                        let done = decode_batch(thumbs, |jobs: &[(Arc<Thumb>, ThumbReply)]| {
                            let jpegs: Vec<&[u8]> =
                                jobs.iter().map(|j| j.0.jpeg.as_slice()).collect();
                            let images = Batch::new(&jpegs, THUMB_EDGE, size).and_then(&run);
                            let images = result(result(images)?.read().map(Ok))?;
                            Ok(images.into_iter().map(pixels).collect())
                        });
                        for ((_, reply), r) in done {
                            reply.send(r);
                        }
                    }
                };
                std::thread::Builder::new()
                    .name(format!("grid-{i}{t}"))
                    .spawn(work)
                    .map_err(|e| format!("cannot start a grid helper thread: {e}"))?;
            }
        }
        let s = slot(&helper, "viewer".into(), stop).map_err(|e| e.to_string())?;
        let mut s = s.with_threads(viewer_threads());
        let l = Arc::clone(&library.viewer);
        std::thread::Builder::new()
            .name("viewer".into())
            .spawn(move || {
                l.run(|job: FullJob| {
                    let mut s = Viewer(&mut s);
                    job.reply.send(full_of((job.open)(), &job.stopped, &mut s));
                });
            })
            .map_err(|e| format!("cannot start the viewer helper thread: {e}"))?;
        Ok(library)
    }

    fn open(&self) -> &Open {
        self.open.as_ref().expect("only the drop takes it")
    }

    /// The works of the library for the bar (UI-008).
    pub fn counts(&self) -> Vec<(&'static str, work::Kind, Arc<Count>)> {
        let open = self.open();
        let [trash, restore] = self.moving.each_ref().map(Arc::clone);
        let scan = Arc::clone(&open.scan.borrow().count);
        let mut all = vec![
            (work::TRASH, work::Kind::Cancellable, trash),
            (work::RESTORE, work::Kind::Cancellable, restore),
            (
                work::THUMBNAILS,
                work::Kind::Background,
                Arc::clone(open.thumbs.count()),
            ),
            (work::SCAN, work::Kind::Background, scan),
        ];
        if let Some(f) = &open.fill {
            all.push((
                work::PREVIEWS,
                work::Kind::Background,
                Arc::clone(f.count()),
            ));
        }
        all
    }

    pub(crate) fn files(&self) -> Files {
        Files {
            thumbs: Arc::clone(&self.open().thumbs),
            db: Arc::clone(&self.open().db),
            pool: Arc::clone(&self.open().pool),
        }
    }

    /// The full image of the file that `open` opens, for the viewer.
    pub(crate) fn full_from(&self, open: OpenFile, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let job = FullJob {
            open,
            stopped: Arc::clone(&stopped),
            reply,
        };
        self.viewer.push(Arc::clone(&stopped), job);
        Box::new(move || stopped.store(true, Ordering::Relaxed))
    }

    /// The thumbnail of a file with the hash `sha256`: from the cache, else from `source`.
    pub(crate) fn thumb_from(
        &self,
        sha256: &[u8; 32],
        source: thumbs::Source,
        cover: u32,
        reply: ThumbReply,
    ) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let (lane, s) = (Arc::clone(&self.lane), Arc::clone(&stopped));
        let handle = self.open().thumbs.request(
            thumbs::library_key(&self.namespace, sha256),
            source,
            Class::VisibleThumbnail,
            move |r| match r {
                Ok(jpeg) => lane.push(s, Job::Thumb { jpeg, cover, reply }),
                Err(e) => reply.send(Err(thumb_reason(e.kind).into())),
            },
        );
        Box::new(move || {
            stopped.store(true, Ordering::Relaxed);
            handle.cancel();
        })
    }

    /// The thumbnail of a file that the library does not know. The cache on the disk never gets it. An open that hangs stops no
    /// other thumbnail.
    pub(crate) fn thumb_uncached(
        &self,
        open: OpenFile,
        cover: u32,
        reply: ThumbReply,
    ) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let (lane, s) = (Arc::clone(&self.lane), Arc::clone(&stopped));
        let class = Class::VisibleThumbnail;
        let read = move || {
            if s.load(Ordering::Relaxed) {
                return None;
            }
            match open() {
                Ok(file) => Some((file, s, reply)),
                Err(_) => {
                    reply.send(Err(thumb_reason(thumbs::Kind::Source).into()));
                    None
                }
            }
        };
        let work =
            move |slot: &mut Slot,
                  (file, s, reply): (std::fs::File, Arc<AtomicBool>, ThumbReply)| {
                if s.load(Ordering::Relaxed) {
                    return;
                }
                match thumbs::generate(slot, thumbs::Source::Fd(file.into())) {
                    Ok(jpeg) => {
                        let jpeg = Arc::new(jpeg);
                        lane.push(s, Job::Thumb { jpeg, cover, reply });
                    }
                    Err(e) => reply.send(Err(thumb_reason(e.kind).into())),
                }
            };
        let job = self.open().pool.submit_after(class, read, work);
        Box::new(move || {
            stopped.store(true, Ordering::Relaxed);
            job.cancel();
        })
    }

    fn push_preview(&self, file: &FileRef, job: impl FnOnce([u8; 32]) -> Job) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let key = thumbs::library_key(&self.namespace, &file.sha256);
        self.lane.push(Arc::clone(&stopped), job(key));
        Box::new(move || stopped.store(true, Ordering::Relaxed))
    }

    pub(crate) fn namespace(&self) -> [u8; 32] {
        self.namespace
    }

    /// The database and the pool helpers for an import.
    pub fn import_target(&self) -> Target {
        Target {
            db: Arc::clone(&self.open().db),
            pool: Arc::clone(&self.open().pool),
        }
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        self.lane.stop();
        self.viewer.stop();
        self.details.borrow().store(true, Ordering::Relaxed);
        self.closes.store(true, Ordering::Relaxed);
        if let Some(open) = self.open.take() {
            let spawn = |f: Box<dyn FnOnce() + Send>| {
                std::thread::Builder::new()
                    .name("library-close".into())
                    .spawn(f)
                    .map(drop)
            };
            drop_elsewhere(open, spawn, &LEAKED);
        }
    }
}

/// VIEW-017: the items that nobody looked at yet. Call it on a worker thread.
pub(crate) fn unseen(db: &Db) -> Option<Vec<Entry>> {
    // The writer has the looks that came before. This job ends after them.
    let _ = db.writer().call(|_| ()).recv();
    let list = db.reader().and_then(|r| vernicia_core::grid::unseen(&r));
    #[cfg(feature = "uitest")]
    {
        vault::hold("unseen");
        if vault::fails("unseen") {
            return None;
        }
    }
    list.inspect_err(|e| log(Level::Error, "grid", &format!("the new pictures: {e}")))
        .ok()
}

/// [`Source::rows`] of the database `db`. Without `logs`, an error gives no line.
pub(crate) fn load_rows(db: &Arc<Db>, logs: bool, model: &GridModel, page: usize, ids: Vec<i64>) {
    let db = Arc::clone(db);
    let done = model.page_reply(page);
    glib::spawn_future_local(async move {
        let rows = gio::spawn_blocking(move || {
            db.reader()
                .and_then(|r| vernicia_core::grid::rows(&r, &ids))
        })
        .await;
        let rows = match rows {
            Ok(Ok(rows)) => Some(rows),
            Ok(Err(e)) => {
                if logs {
                    log(Level::Error, "grid", &format!("cell data: {e}"));
                }
                None
            }
            Err(_) => None,
        };
        done(rows);
    });
}

/// [`Source::details`] as [`load_rows`]. `check` looks on the worker thread whether another program changed the file. Then the
/// model gets the details of the new file.
pub(crate) fn load_details(
    db: &Arc<Db>,
    logs: bool,
    model: &GridModel,
    request: u64,
    pic: Pic,
    check: impl FnOnce(&Details) -> Option<New> + Send + 'static,
) {
    let db = Arc::clone(db);
    let weak = model.downgrade();
    glib::spawn_future_local(async move {
        let d = gio::spawn_blocking(move || {
            let read = || {
                let r = db.reader()?;
                let mut d = item::details(&r, pic)?;
                // The viewer keeps the series and the versions of the photo while it shows another picture of them.
                if let Some(d) = d.as_mut().filter(|_| pic.version.is_none()) {
                    item::sets(&r, d)?;
                }
                Ok::<_, vernicia_core::db::Error>(d)
            };
            let d = read()?;
            let new = d.as_ref().and_then(check);
            let d = if new.is_some() { read()? } else { d };
            Ok::<_, vernicia_core::db::Error>((d, new))
        })
        .await;
        let (d, new) = match d {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => {
                if logs {
                    log(Level::Error, "viewer", &format!("details: {e}"));
                }
                (None, None)
            }
            Err(_) => (None, None),
        };
        if let Some(m) = weak.upgrade() {
            m.details_done(request, d);
            if let Some(new) = new {
                m.files_changed(&[new]);
            }
        }
    });
}

/// [`Source::versions`] as [`load_rows`].
pub(crate) fn load_versions(db: &Arc<Db>, logs: bool, id: i64, reply: Box<dyn FnOnce(Vec<Part>)>) {
    let db = Arc::clone(db);
    glib::spawn_future_local(async move {
        let read = move || {
            let r = db.reader()?;
            let mut d = item::details(&r, id)?.unwrap_or_default();
            item::sets(&r, &mut d)?;
            Ok::<_, vernicia_core::db::Error>(d.edits)
        };
        match gio::spawn_blocking(read).await {
            Ok(Ok(all)) => reply(all),
            Ok(Err(e)) if logs => log(Level::Error, "grid", &format!("versions: {e}")),
            _ => {}
        }
    });
}

/// The reason why a file has no location, for the screen. The text of `e` has the path of the database. The file can be
/// locked in the meantime, so the log gets only the kind (VLT-023).
fn no_location(e: &vernicia_core::db::Error) -> String {
    log(
        Level::Warn,
        "viewer",
        &format!("a file has no location: {:?}", e.kind),
    );
    match e.kind {
        Kind::Io => "it is missing",
        Kind::Unsafe => "it is not a plain file in the library, or vernicia cannot read it",
        _ => "vernicia cannot read the database",
    }
    .into()
}

/// The work of [`Source::neighbour`] on a pool thread with its helper `h`. True in `stop` ends the helper. The picture comes
/// from the stored preview when `previews` (with the namespace of the library) has one with enough pixels for `view`.
pub(crate) fn neighbour(
    db: &Db,
    root: &OwnedFd,
    pic: impl Into<Pic>,
    view: (u32, u32),
    previews: Option<(&Previews, &[u8; 32])>,
    stop: &Arc<AtomicBool>,
    h: &mut HelperProc,
) -> Option<([u8; 32], vernicia_viewmodel::grid::Thumb)> {
    if stop.load(Ordering::Relaxed) {
        return None;
    }
    let details = db
        .reader()
        .and_then(|r| item::details(&r, pic))
        .inspect_err(|e| log(Level::Error, "viewer", &format!("details: {e}")));
    // No helper decodes a frame of a video.
    let item = details.ok()??;
    let file = item.file.filter(|_| !item.video)?;
    #[cfg(feature = "uitest")]
    vault::hold("neighbour");
    let root = std::os::fd::AsFd::as_fd(root);
    let image = h.stop_with(stop, |h| {
        if let Some((previews, namespace)) = previews {
            let key = thumbs::library_key(namespace, &file.sha256);
            if let Some((image, edge)) = stored(previews, &key, None, |b| h.decode_batch(b))
                && covers((image.width, image.height), edge, view)
            {
                let size = neighbour_size((image.width, image.height), view);
                return Some(shrink(image, size));
            }
        }
        neighbour_image(root, &file, view, stop, &mut Viewer(h))
    })?;
    Some((file.sha256, image))
}

/// Deletes the thumbnails of the files with the hashes `gone`. It blocks, so call it on a worker thread.
pub(crate) fn purge(thumbs: &Thumbs, namespace: &[u8; 32], gone: &[[u8; 32]]) {
    if gone.is_empty() {
        return;
    }
    let keys = gone.iter().map(|s| thumbs::library_key(namespace, s));
    if let Err(e) = thumbs.purge(keys.collect()) {
        log(Level::Warn, "trash", &format!("old thumbnails stay: {e}"));
    }
}

/// The trash of the desktop of this user.
#[cfg(not(any(feature = "it", feature = "uitest", feature = "perf")))]
pub(crate) fn desk() -> Desk {
    Desk::new(glib::user_data_dir(), Some("/proc/self/mountinfo".into()))
}

/// A test build knows only the data folder and the mount table of its test. Without them, it finds no trash of the desktop.
#[cfg(any(feature = "it", feature = "uitest", feature = "perf"))]
pub(crate) fn desk() -> Desk {
    Desk::new(
        std::env::var_os("XDG_DATA_HOME").unwrap_or_default(),
        std::env::var_os("VERNICIA_TEST_MOUNTS").map(Into::into),
    )
}

/// The file of each picture of `pics`, and true for a RAW file. A new reader costs more than a row, so all
/// items use one.
fn shown_files<P: Copy + Into<Pic>>(db: &Db, pics: &[P]) -> Result<Vec<(FileRef, bool)>, String> {
    let r = db.reader().map_err(|e| no_location(&e))?;
    let one = |pic: &P| {
        let details = item::details(&r, *pic).map_err(|e| no_location(&e))?;
        let details = details.ok_or("it is not in the library")?;
        let file = details
            .file
            .ok_or("its path in the database is not valid")?;
        Ok((file, details.raw))
    };
    pics.iter().map(one).collect()
}

/// True for a file that starts as a BMP file. Its name can have another ending.
fn is_bmp(file: &std::fs::File) -> bool {
    let mut start = [0; 2];
    file.read_exact_at(&mut start, 0).is_ok() && start == *b"BM"
}

impl Source for Library {
    fn rows(&self, model: &GridModel, page: usize, ids: Vec<i64>) {
        load_rows(&self.open().db, true, model, page, ids);
    }

    fn details(&self, model: &GridModel, request: u64, pic: Pic) {
        let stop = Arc::new(AtomicBool::new(false));
        let old = self.details.replace(Arc::clone(&stop));
        old.store(true, Ordering::Relaxed);
        let open = self.open();
        let (db, root, thumbs) = (
            Arc::clone(&open.db),
            Arc::clone(&self.root),
            Arc::clone(&open.thumbs),
        );
        let namespace = self.namespace;
        let media = HelperMedia {
            pool: Arc::clone(&open.pool),
            stop: Arc::clone(&stop),
        };
        load_details(&open.db, true, model, request, pic, move |d| {
            // Only the current file of an item has its values in the grid.
            if pic.version.is_some() {
                return None;
            }
            let root = std::os::fd::AsFd::as_fd(&*root);
            let new = changed::check(&db, root, &media, pic.item, d.file.as_ref()?, &stop);
            let new = new
                .inspect_err(|e| log(Level::Warn, "changed", &format!("no check: {:?}", e.kind)))
                .ok()??;
            purge_old(&thumbs, &namespace, std::slice::from_ref(&new));
            Some(new)
        });
    }

    fn versions(&self, id: i64, reply: Box<dyn FnOnce(Vec<Part>)>) {
        load_versions(&self.open().db, true, id, reply);
    }

    fn trash(&self, model: &GridModel, ids: Vec<i64>, restore: bool) {
        self.move_items(model, restore, move |db, steps| match restore {
            true => vernicia_core::trash::restore_with(db, &desk(), &ids, steps),
            false => vernicia_core::trash::trash_with(db, &desk(), &ids, steps),
        });
    }

    fn trash_others(&self, model: &GridModel, main: i64) {
        self.move_items(model, false, move |db, steps| {
            vernicia_core::trash::trash_others(db, &desk(), main, steps)
        });
    }

    fn restore_others(&self, model: &GridModel, ids: Vec<i64>, before: Before) {
        self.move_items(model, true, move |db, steps| {
            vernicia_core::trash::restore_others(db, &desk(), &ids, &before, steps)
        });
    }

    fn series(&self, model: &GridModel, what: Series) {
        let db = Arc::clone(&self.open().db);
        let weak = model.downgrade();
        glib::spawn_future_local(async move {
            let again = Arc::clone(&db);
            let r = gio::spawn_blocking(move || {
                let done = match what.clone() {
                    Series::Split(ids) => series::split(&db, ids).map(Some),
                    Series::Make(ids) => series::make(&db, ids).map(Some),
                    Series::Undo(before) => series::undo(&db, before).map(|()| None),
                };
                let entries = db
                    .reader()
                    .and_then(|r| vernicia_core::grid::entries(&r))
                    .ok();
                let done = done.map(|d| (what, d)).map_err(|e| e.to_string());
                (done, entries)
            });
            let (done, entries) =
                (r.await).unwrap_or_else(|_| (Err("the worker thread stopped".into()), None));
            let unread = entries.is_none();
            let stale = weak.upgrade().is_some_and(|m| m.series_done(done, entries));
            if stale || unread {
                let read = move || {
                    let r = again.reader().ok()?;
                    vernicia_core::grid::entries(&r).ok()
                };
                read_again(weak, read).await;
            }
        });
    }

    fn set_cover(&self, model: &GridModel, item: i64, cover: i64, failed: Box<dyn FnOnce(String)>) {
        let db = Arc::clone(&self.open().db);
        let weak = model.downgrade();
        glib::spawn_future_local(async move {
            let again = Arc::clone(&db);
            let r = gio::spawn_blocking(move || {
                item::set_cover(&db, item, cover)?;
                let read = || {
                    let r = db.reader()?;
                    let mut versions = Vec::new();
                    if let Some(mut d) = item::details(&r, item)? {
                        item::sets(&r, &mut d)?;
                        versions = d.edits;
                    }
                    let new = vernicia_viewmodel::grid::NewCover {
                        old: cover,
                        new: item,
                        versions,
                    };
                    Ok::<_, vernicia_core::db::Error>((new, vernicia_core::grid::entries(&r)?))
                };
                // The database has the new cover: an error of the read is no error of the command.
                Ok::<_, vernicia_core::db::Error>(read().ok())
            })
            .await;
            let r = match r {
                Ok(r) => r.map_err(|e| e.to_string()),
                Err(_) => Err("the worker thread stopped".into()),
            };
            let unread = matches!(r, Ok(None));
            let done = r.unwrap_or_else(|e| {
                failed(e);
                None
            });
            let stale = weak.upgrade().is_some_and(|m| m.cover_done(done));
            if stale || unread {
                let read = move || {
                    let r = again.reader().ok()?;
                    vernicia_core::grid::entries(&r).ok()
                };
                read_again(weak, read).await;
            }
        });
    }

    fn location(&self, pic: Pic, reply: LocationReply) {
        let (db, root) = (Arc::clone(&self.open().db), Arc::clone(&self.root));
        glib::spawn_future_local(async move {
            let path = gio::spawn_blocking(move || {
                let path = shown_files(&db, &[pic]).and_then(|files| {
                    let (file, _) = &files[0];
                    item::location(root.as_fd(), file).map_err(|e| no_location(&e))
                });
                #[cfg(feature = "uitest")]
                vault::hold("location");
                path
            })
            .await;
            reply(path.unwrap_or_else(|_| Err("the worker thread stopped".into())));
        });
    }

    fn look(&self, looks: Vec<Look>) {
        // The writer runs each job that waits, also at the close of the library.
        self.open().db.writer().call(move |c| {
            if let Err(e) = vernicia_core::grid::look(c, &looks) {
                log(Level::Warn, "grid", &format!("the dots stay: {:?}", e.kind));
            }
        });
    }

    fn unseen(&self, model: &GridModel, request: u64) {
        let db = Arc::clone(&self.open().db);
        let weak = model.downgrade();
        glib::spawn_future_local(async move {
            let list = gio::spawn_blocking(move || unseen(&db)).await;
            if let Some(m) = weak.upgrade() {
                m.unseen_done(request, list.ok().flatten());
            }
        });
    }

    fn has_dot(&self, ids: Vec<i64>, reply: Box<dyn FnOnce(bool)>) {
        let db = Arc::clone(&self.open().db);
        glib::spawn_future_local(async move {
            let dot = gio::spawn_blocking(move || {
                db.reader()
                    .and_then(|r| vernicia_core::grid::has_dot(&r, &ids))
            });
            reply(matches!(dot.await, Ok(Ok(true))));
        });
    }

    fn give(&self, ids: Vec<i64>, to: To, stop: Arc<AtomicBool>, reply: GiveReply) {
        let open = self.open();
        // The JPG files of many pictures take long. The work must not keep a library open that the window closed.
        let (db, pool) = (Arc::downgrade(&open.db), Arc::downgrade(&open.pool));
        let previews = Arc::clone(open.thumbs.previews());
        let (root, space, edge) = (Arc::clone(&self.root), self.namespace, self.edge);
        let found = tell(&open.thumbs, space, &open.scan.borrow());
        let closes = Arc::clone(&self.closes);
        // The current values of a file that another program changed: the old JPG must not go out.
        let (library, folder, helpers) = (db.clone(), Arc::clone(&root), pool.clone());
        let changed = move |id: i64, file: &FileRef| {
            let media = HelperMedia {
                pool: helpers.upgrade()?,
                stop: Arc::clone(&closes),
            };
            let db = library.upgrade()?;
            let new = changed::check(&db, folder.as_fd(), &media, id, file, &closes);
            let new = new.ok()??;
            found(vec![new.clone()]);
            Some(new.file)
        };
        glib::spawn_future_local(async move {
            let (cancel, store) = (Arc::clone(&stop), Arc::clone(&previews));
            // The previews that this call made.
            let (made, mine) = std::sync::mpsc::channel();
            let one = move |(id, (file, raw)): (&i64, &(FileRef, bool))| {
                #[cfg(feature = "uitest")]
                vault::hold("give-step");
                if stop.load(Ordering::Relaxed) {
                    return Err("cancelled".into());
                }
                let (now, path) = item::located(root.as_fd(), file).map_err(|e| no_location(&e))?;
                if to == To::Drag || !(*raw || is_bmp(&now)) {
                    return Ok(path);
                }
                let new = match item::open(root.as_fd(), file) {
                    Ok(_) => file.clone(),
                    Err(_) => changed(*id, file).ok_or("another program changes it now")?,
                };
                let make = || {
                    let file = item::open(root.as_fd(), &new).ok()?;
                    let (tx, rx) = std::sync::mpsc::channel();
                    // One picture at a time: the thumbnails keep the other helpers.
                    pool.upgrade()?.submit_with(Class::Neighbour, move |slot| {
                        let _ = tx.send(slot.0.stored_preview(file.as_fd(), edge));
                    });
                    result(rx.recv().ok()?).ok()
                };
                let key = thumbs::library_key(&space, &new.sha256);
                let make = || {
                    let jpeg = make()?;
                    let _ = made.send(key);
                    Some(jpeg)
                };
                let jpg = previews.path(&key, edge, make).ok().flatten();
                jpg.ok_or("vernicia cannot make a JPG file of it".into())
            };
            let all = move || {
                let files = {
                    let db = db.upgrade().ok_or("the library is closed")?;
                    shown_files(&db, &ids)?
                };
                let paths = ids.iter().zip(&files).map(one).collect();
                #[cfg(feature = "uitest")]
                vault::hold("give");
                if cancel.load(Ordering::Relaxed) {
                    store.discard(&mine.try_iter().collect::<Vec<_>>());
                    return Err("cancelled".into());
                }
                paths
            };
            let paths = gio::spawn_blocking(all).await;
            reply(paths.unwrap_or_else(|_| Err("the worker thread stopped".into())));
        });
    }

    fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let (root, file) = (Arc::clone(&self.root), file.clone());
        let open = move || vernicia_core::item::open(std::os::fd::AsFd::as_fd(&*root), &file);
        self.full_from(Box::new(open), reply)
    }

    fn stored(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        self.push_preview(file, |key| Job::Preview(key, reply))
    }

    fn larger(&self, file: &FileRef, cover: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
        self.push_preview(file, |key| Job::Cell(key, cover, reply))
    }

    fn changed(&self) {
        if let Some(fill) = &self.open().fill {
            fill.again();
        }
    }

    fn hold(&self, on: bool) {
        let mut scan = self.open().scan.borrow_mut();
        scan.held = on;
        if on {
            scan.stop.store(true, Ordering::Relaxed);
            // The rest of the files gets its turn at the next scan.
            scan.started = None;
        }
        if let Some(fill) = &self.open().fill {
            fill.hold(on);
        }
    }

    fn neighbour_workers(&self) -> usize {
        neighbour_workers(self.open().pool.threads())
    }

    fn neighbour(&self, pic: Pic, view: (u32, u32), reply: NeighbourReply) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let (db, root) = (Arc::clone(&self.open().db), Arc::clone(&self.root));
        let s = Arc::clone(&stopped);
        let (previews, space) = (Arc::clone(self.open().thumbs.previews()), self.namespace);
        self.open().pool.submit_with(Class::Neighbour, move |slot| {
            #[cfg(feature = "perf")]
            let _busy = crate::perf::Busy::new();
            let work = || {
                let stored = Some((&*previews, &space));
                neighbour(&db, &root, pic, view, stored, &s, &mut slot.0)
            };
            // Each request must end with a reply: the model counts it until then.
            reply(catch_unwind(AssertUnwindSafe(work)).unwrap_or_default());
        });
        // The job stays in the queue: its reply tells the model that it ended.
        Box::new(move || stopped.store(true, Ordering::Relaxed))
    }

    fn thumb(&self, file: &FileRef, cover: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let source = thumbs::Source::Below {
            root: Arc::clone(&self.root),
            rel: file.rel_path.clone(),
            size: file.size,
            mtime_ns: file.mtime_ns,
        };
        self.thumb_from(&file.sha256, source, cover, reply)
    }
}

/// Reads the grid order until no other order came during the read, and gives it to `model`. An error of a read ends it: the
/// grid keeps its order.
async fn read_again(
    model: glib::WeakRef<GridModel>,
    read: impl Fn() -> Option<Vec<Entry>> + Clone + Send + 'static,
) {
    while let Some(before) = model.upgrade().map(|m| m.orders()) {
        let entries = gio::spawn_blocking(read.clone()).await;
        let (Some(m), Ok(Some(e))) = (model.upgrade(), entries) else {
            return;
        };
        if m.orders() == before {
            m.reload(e);
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    /// A lock ends while the grid order is read after a late undo: the read has the locked item, so it runs again.
    #[test]
    fn an_order_that_is_old_is_read_again() {
        struct None_;
        impl Source for None_ {
            fn rows(&self, _: &GridModel, _: usize, _: Vec<i64>) {}
            fn thumb(&self, _: &FileRef, _: u32, _: ThumbReply) -> Box<dyn FnOnce()> {
                Box::new(|| {})
            }
        }
        let entries = |n: i64| -> Vec<Entry> {
            let entry = |id| Entry { id, capture_ts: 0 };
            (0..n).map(entry).collect()
        };
        let ctx = glib::MainContext::new();
        ctx.with_thread_default(|| {
            let model = GridModel::new(entries(3), std::rc::Rc::new(None_));
            let (start, started) = std::sync::mpsc::channel();
            let (go, wait) = std::sync::mpsc::channel::<()>();
            let wait = Arc::new(Mutex::new(wait));
            let reads = Arc::new(AtomicUsize::new(0));
            let r = reads.clone();
            let read = move || {
                // The first read is older than the lock, and it ends after it.
                if r.fetch_add(1, Ordering::Relaxed) == 0 {
                    start.send(()).unwrap();
                    wait.lock().unwrap().recv().unwrap();
                    return Some(entries(3));
                }
                Some(entries(2))
            };
            let done = ctx.spawn_local(read_again(model.downgrade(), read));
            while started.try_recv().is_err() {
                ctx.iteration(false);
            }
            model.reload(entries(2));
            go.send(()).unwrap();
            ctx.block_on(done).unwrap();
            assert_eq!((model.n_items(), reads.load(Ordering::Relaxed)), (2, 2));
        })
        .unwrap();
    }

    /// VIEW-016: a request in the first minute after a scan, or during a scan or a lock, waits. It is not lost.
    #[test]
    fn a_request_for_a_scan_waits_for_its_turn() {
        let ago = |s| Instant::now().checked_sub(Duration::from_secs(s));
        let mut scan = Scan::default();
        assert_eq!(scan.wait(), None);
        scan.started = ago(20);
        let rest = scan.wait().unwrap();
        assert!(
            rest > Duration::ZERO && rest <= Duration::from_secs(40),
            "{rest:?}"
        );
        scan.started = ago(61);
        assert_eq!(scan.wait(), None);
        scan.held = true;
        assert_eq!(scan.wait(), Some(SCAN_AGAIN));
        scan.held = false;
        let (end, wait) = std::sync::mpsc::channel::<()>();
        scan.thread = Some(std::thread::spawn(move || {
            let _ = wait.recv();
        }));
        assert_eq!(scan.wait(), Some(SCAN_AGAIN));
        drop(end);
    }

    /// The reason on the screen has no text of the database.
    #[test]
    fn a_reason_has_no_path() {
        let reason = |k| no_location(&vernicia_core::db::Error::new(k, "a\u{202e}b.jpg: x"));
        let all = [Kind::Io, Kind::Unsafe, Kind::Sqlite].map(reason);
        assert!(all.iter().all(|r| !r.contains("jpg")), "{all:?}");
        assert!(all[0] != all[1] && all[1] != all[2], "{all:?}");
    }

    /// The mapping onto the generator errors: an `Err` reply, `Reply` and `Usage` are `File`; `Spawn` and
    /// `Stopped` are `Unavailable`, so a stop at the end of the program leaves no failed mark; each other error is `Crash`.
    #[test]
    fn helper_errors_map_to_the_generator_errors() {
        let map = |r: Result<Result<(), HelperError>, ProcError>| {
            gen_result(result(r).map(|()| Thumb {
                jpeg: vec![1],
                phash: [2; 8],
            }))
        };
        let file = |r| matches!(map(r), Err(GenError::File(_)));
        let err_reply = HelperError {
            kind: ErrKind::Corrupt,
            text: "x".into(),
        };
        assert!(file(Ok(Err(err_reply))));
        assert!(file(Err(ProcError::Reply(vernicia_proto::Error::Seq))));
        assert!(file(Err(ProcError::Usage("u"))));
        assert!(matches!(
            map(Err(ProcError::Spawn(io::Error::other("s")))),
            Err(GenError::Unavailable(_))
        ));
        assert!(matches!(
            map(Err(ProcError::Stopped)),
            Err(GenError::Unavailable(_))
        ));
        for e in [
            ProcError::Hello(vernicia_proto::Error::Proto),
            ProcError::LogBudget,
            ProcError::Channel(vernicia_platform::channel::ChannelError::Timeout),
            ProcError::Seal(vernicia_platform::outbuf::SealError::Busy),
        ] {
            assert!(matches!(map(Err(e)), Err(GenError::Crash(_))));
        }
        assert!(map(Ok(Ok(()))).is_ok());
    }

    /// A decode reply gives the pixels with its size.
    #[test]
    fn a_decode_reply_gives_the_pixels() {
        let size = Size {
            width: 2,
            height: 1,
        };
        let t = pixels((size, vec![7; 8]));
        assert_eq!((t.width, t.height, t.pixels.len()), (2, 1, 8));
    }

    #[test]
    fn the_helper_is_next_to_the_program() {
        let p = helper_path().unwrap();
        assert!(p.is_absolute());
        assert_eq!(p.file_name().unwrap(), "vernicia-helper");
        assert_eq!(
            p.parent(),
            std::env::current_exe()
                .unwrap()
                .canonicalize()
                .unwrap()
                .parent()
        );
    }
}
