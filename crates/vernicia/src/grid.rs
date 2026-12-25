//! The helpers and the data behind the grid model of `vernicia_viewmodel::grid`: the [`Source`] of the open library.
//! The logic is in `vernicia_viewmodel::source`. This file runs the helper client of `vernicia-platform` and maps its
//! errors onto `source::Failure`.
//!
//! - A missing thumbnail comes from the thumbnail cache (`core::thumbs`). Its pool helpers make it with the class
//!   `VisibleThumbnail`, the highest class of the pool (ARC-030).
//! - The cached JPEG becomes pixels in one of the three grid helpers (AD-7). They are outside the pool, so a full
//!   pool does not stop the scroll. The UI process decodes no image (AD-2, VIEW-011).
//! - The viewer helper decodes the full image (`source::full_image`).
//! - Each result goes to the main context through `ThumbReply`. The cell data and the details load on a worker
//!   thread.

use std::os::fd::{BorrowedFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use vernicia_core::db::Db;
use vernicia_core::grid::{Entry, FileRef};
use vernicia_core::item::Moved;
use vernicia_core::log::{HelperLog, Level, log};
use vernicia_core::pool::{Class, Pool, system_cpus, worker_count};
use vernicia_core::thumbs::{self, GenError, Generator, THUMB_EDGE, Thumb, Thumbs};
use vernicia_core::vault::moves::{self, Note};
use vernicia_platform::helper::{Batch, HelperProc, LogFactory, ProcError};
use vernicia_proto::{HelperError, Role, Size};
use vernicia_viewmodel::ErrorMessage;
use vernicia_viewmodel::grid::{GridModel, Source, ThumbReply, recovery_message, thumb_reason};

use crate::import::{Target, recovery_at_open};
use vernicia_viewmodel::source::{
    BATCH, Failure, FullDecoder, GRID_HELPERS, Lane, decode_batch, drop_elsewhere, full_image,
    gen_result,
};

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

/// A helper result as a `Failure`: an `Err` reply is `Answer`. `ProcError::Reply` and `ProcError::Usage` are
/// `BadReply`: each try gives the same result. `Spawn` and `Stopped` are `NotStarted`: no helper read the file. Each
/// other error (`Channel`, `Hello`, `Seal`, `LogBudget`) is `Stopped`.
fn result<T>(r: Result<Result<T, HelperError>, ProcError>) -> Result<T, Failure> {
    match r {
        Ok(Ok(v)) => Ok(v),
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
    vernicia_viewmodel::grid::Thumb::new(size.width, size.height, px)
}

/// The helper of a pool thread.
pub struct Slot(pub HelperProc);

impl Generator for Slot {
    fn thumb(&mut self, file: BorrowedFd<'_>, edge: u32) -> Result<Thumb, GenError> {
        #[cfg(feature = "perf")]
        let _busy = crate::perf::Busy::new();
        gen_result(result(self.0.thumb(file, edge)).map(|(jpeg, phash)| Thumb { jpeg, phash }))
    }
}

/// The viewer helper.
struct Viewer(HelperProc);

impl FullDecoder for Viewer {
    fn probe(&mut self, file: BorrowedFd<'_>) -> Result<(u32, u32, u8), Failure> {
        result(self.0.probe(file)).map(|p| (p.size.width, p.size.height, p.orientation))
    }

    fn full(
        &mut self,
        file: BorrowedFd<'_>,
        width: u32,
        height: u32,
    ) -> Result<vernicia_viewmodel::grid::Thumb, Failure> {
        result(self.0.full(file, Size { width, height })).map(pixels)
    }
}

/// One decode of a cached JPEG for a grid helper.
struct Job {
    jpeg: Arc<Thumb>,
    /// The pixels that each side must cover.
    cover: u32,
    reply: ThumbReply,
}

/// One full decode for the viewer helper.
struct FullJob {
    file: FileRef,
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
    /// `None` only in the drop.
    open: Option<Open>,
    /// The message of the recoveries of the trash (LIB-012) and of an old import (IMP-011) at the start, for the window.
    pub recovery: Option<ErrorMessage>,
    /// The result of the recovery of the locks and unlocks of pictures at the start (VLT-003), for the window.
    pub moves: Option<Result<Vec<Note>, moves::Failure>>,
}

/// What a lock, an unlock for good and the clean of the backups need. Its owner drops it before `close::library` ends.
#[derive(Clone)]
pub(crate) struct Files {
    pub(crate) thumbs: Arc<Thumbs>,
    pub(crate) db: Arc<Db>,
}

/// The parts of a library whose drop waits for running jobs. The fields drop in this order.
struct Open {
    thumbs: Arc<Thumbs>,
    /// The app keeps its own reference, so the drop of `Thumbs` does not drop the pool and wait for its jobs.
    pool: Arc<Pool<Slot>>,
    db: Arc<Db>,
}

impl Library {
    /// Starts the pool helpers, the cache in `cache` and the grid and viewer helpers. Each helper process starts at
    /// its first request. Call it on a worker thread: it starts processes and threads and opens the cache database.
    /// True in `stop` ends the request of each helper, also in the recovery of this call.
    pub fn start(
        db: Arc<Db>,
        cache: &Path,
        cap: u64,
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
        // LIB-012: a trash that a crash or an error stopped is undone now, and a stopped restore ends. The window shows
        // the count of the items that failed and the first reason. An error of the call goes into the log only.
        let trash = vernicia_core::item::finish_trash(&db).unwrap_or_else(|e| {
            let text = format!("the recovery of the trash did not run: {e}");
            log(Level::Warn, "trash", &text);
            Moved::default()
        });
        for (id, why) in trash.failed.iter().take(20) {
            log(
                Level::Warn,
                "trash",
                &format!("item {id} stays in the trash: {why}"),
            );
        }
        let helper = helper_path().map_err(|e| format!("cannot find the helper program: {e}"))?;
        let n = worker_count(system_cpus()).get();
        let slots = (0..n)
            .map(|i| slot(&helper, format!("pool{i}"), stop).map(Slot))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("helper {}: {e}", helper.display()))?;
        let pool = Arc::new(Pool::with_helpers(slots).map_err(|e| e.to_string())?);
        // IMP-011: the recovery runs after the open of the database and before an import. Its probes use the pool
        // helpers.
        let recovery = recovery_message(&trash, recovery_at_open(&db, &pool));
        std::fs::create_dir_all(cache)
            .map_err(|e| format!("cannot make the cache folder {}: {e}", cache.display()))?;
        let thumbs = Thumbs::open(cache, cap, Arc::clone(&pool)).map_err(|e| e.to_string())?;
        thumbs.set_place(thumbs::Place::new(db.library(), &id));
        // VLT-003: before the first command that can lock, and before the read of the grid order.
        let moves = Some(moves::recover(&db, &thumbs, stop));
        let library = Self {
            lane: Arc::default(),
            viewer: Arc::default(),
            root: Arc::new(root),
            namespace,
            open: Some(Open {
                thumbs: Arc::new(thumbs),
                pool,
                db,
            }),
            moves,
            recovery,
        };
        // An error below drops `library`: the drop stops the helper threads that started.
        for i in 0..GRID_HELPERS {
            let s = slot(&helper, format!("grid{i}"), stop).map_err(|e| e.to_string())?;
            let s = Arc::new(Mutex::new(s));
            // Two threads for each helper: one makes and reads buffers while the helper works for the other.
            for t in 0..2 {
                let (s, l) = (Arc::clone(&s), Arc::clone(&library.lane));
                let work = move || {
                    while let Some(jobs) = l.pop_batch(BATCH, |a, b| a.cover == b.cover) {
                        let done = decode_batch(jobs, |jobs: &[Job]| {
                            let jpegs: Vec<&[u8]> =
                                jobs.iter().map(|j| j.jpeg.jpeg.as_slice()).collect();
                            let images =
                                Batch::new(&jpegs, THUMB_EDGE, jobs[0].cover).and_then(|b| {
                                    let mut s = s.lock().unwrap_or_else(PoisonError::into_inner);
                                    s.decode_batch(b)
                                });
                            let images = result(result(images)?.read().map(Ok))?;
                            Ok(images.into_iter().map(pixels).collect())
                        });
                        for (job, r) in done {
                            job.reply.send(r);
                        }
                    }
                };
                std::thread::Builder::new()
                    .name(format!("grid-{i}{t}"))
                    .spawn(work)
                    .map_err(|e| format!("cannot start a grid helper thread: {e}"))?;
            }
        }
        let mut s = Viewer(slot(&helper, "viewer".into(), stop).map_err(|e| e.to_string())?);
        let (l, root) = (Arc::clone(&library.viewer), Arc::clone(&library.root));
        std::thread::Builder::new()
            .name("viewer".into())
            .spawn(move || {
                l.run(|job: FullJob| {
                    let root = std::os::fd::AsFd::as_fd(&*root);
                    job.reply.send(full_image(root, &job.file, &mut s));
                });
            })
            .map_err(|e| format!("cannot start the viewer helper thread: {e}"))?;
        Ok(library)
    }

    fn open(&self) -> &Open {
        self.open.as_ref().expect("only the drop takes it")
    }

    pub(crate) fn files(&self) -> Files {
        Files {
            thumbs: Arc::clone(&self.open().thumbs),
            db: Arc::clone(&self.open().db),
        }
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

/// [`Source::rows`] of the database `db`. Without `logs`, an error gives no line.
pub(crate) fn load_rows(db: &Arc<Db>, logs: bool, model: &GridModel, page: usize, ids: Vec<i64>) {
    let db = Arc::clone(db);
    let weak = model.downgrade();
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
        if let Some(m) = weak.upgrade() {
            m.page_loaded(page, rows);
        }
    });
}

/// [`Source::details`] as [`load_rows`].
pub(crate) fn load_details(db: &Arc<Db>, logs: bool, model: &GridModel, request: u64, id: i64) {
    let db = Arc::clone(db);
    let weak = model.downgrade();
    glib::spawn_future_local(async move {
        let d = gio::spawn_blocking(move || {
            db.reader()
                .and_then(|r| vernicia_core::item::details(&r, id))
        })
        .await;
        let d = match d {
            Ok(Ok(d)) => d,
            Ok(Err(e)) => {
                if logs {
                    log(Level::Error, "viewer", &format!("details: {e}"));
                }
                None
            }
            Err(_) => None,
        };
        if let Some(m) = weak.upgrade() {
            m.details_done(request, d);
        }
    });
}

impl Source for Library {
    fn rows(&self, model: &GridModel, page: usize, ids: Vec<i64>) {
        load_rows(&self.open().db, true, model, page, ids);
    }

    fn details(&self, model: &GridModel, request: u64, id: i64) {
        load_details(&self.open().db, true, model, request, id);
    }

    fn trash(&self, model: &GridModel, ids: Vec<i64>, restore: bool) {
        let db = Arc::clone(&self.open().db);
        let weak = model.downgrade();
        glib::spawn_future_local(async move {
            let again = Arc::clone(&db);
            let r = gio::spawn_blocking(move || {
                let moved = match restore {
                    true => vernicia_core::item::restore(&db, &ids),
                    false => vernicia_core::item::trash(&db, &ids),
                };
                let entries = db
                    .reader()
                    .and_then(|r| vernicia_core::grid::entries(&r))
                    .ok();
                (moved.map_err(|e| e.to_string()), entries)
            })
            .await;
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

    fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        self.viewer.push(
            Arc::clone(&stopped),
            FullJob {
                file: file.clone(),
                reply,
            },
        );
        Box::new(move || stopped.store(true, Ordering::Relaxed))
    }

    fn thumb(&self, file: &FileRef, cover: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let source = thumbs::Source::Below {
            root: Arc::clone(&self.root),
            rel: file.rel_path.clone(),
            size: file.size,
            mtime_ns: file.mtime_ns,
        };
        let (lane, s) = (Arc::clone(&self.lane), Arc::clone(&stopped));
        let handle = self.open().thumbs.request(
            thumbs::library_key(&self.namespace, &file.sha256),
            source,
            Class::VisibleThumbnail,
            move |r| match r {
                Ok(jpeg) => lane.push(s, Job { jpeg, cover, reply }),
                Err(e) => reply.send(Err(thumb_reason(e.kind).into())),
            },
        );
        Box::new(move || {
            stopped.store(true, Ordering::Relaxed);
            handle.cancel();
        })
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
    use vernicia_proto::ErrKind;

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
