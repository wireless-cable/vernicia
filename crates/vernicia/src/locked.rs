//! The [`Source`] of the locked view (VLT-021, VLT-023, VLT-024): the rows come from the database in memory, and the
//! pictures from the encrypted files. They go only to helpers that work for this view alone. Nothing here writes to a
//! file, and no line goes to the log.

use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use vernicia_core::grid::FileRef;
use vernicia_core::thumbs::THUMB_EDGE;
use vernicia_core::vault::view::View;
use vernicia_core::vault::{Error, Kind};
use vernicia_platform::helper::{PrivateHelper, ProcError};
use vernicia_platform::outbuf::{InputBuf, SealedInput};
use vernicia_proto::{HelperError, Size};
use vernicia_viewmodel::grid::{DECODER_STOPPED, GridModel, Source, Thumb, ThumbReply};
use vernicia_viewmodel::source::{BATCH, Lane, NO_DECODE};
use vernicia_viewmodel::vault::unreadable;
use vernicia_viewmodel::viewer::full_size;

use crate::grid::{load_details, load_rows};

/// The helpers for the thumbnails. With the one for the full picture, these are the 3 of the foreground work (ARC-030).
const THUMB_HELPERS: usize = 2;

struct ThumbJob {
    file: FileRef,
    /// The pixels that each side must cover.
    cover: u32,
    reply: ThumbReply,
}

struct FullJob {
    file: FileRef,
    reply: ThumbReply,
}

/// A helper of the view. The close takes it away.
type Slot = Arc<Mutex<Option<PrivateHelper>>>;

/// The open view with its helpers. Each helper process starts at its first request.
pub struct Locked {
    pub view: Arc<View>,
    thumbs: Arc<Lane<ThumbJob>>,
    full: Arc<Lane<FullJob>>,
    helpers: Vec<Slot>,
}

impl Locked {
    /// Starts the threads of the helpers. `helper` is the program. An error closes the view.
    pub fn new(view: View, helper: &Path) -> std::io::Result<Self> {
        let helpers = (0..=THUMB_HELPERS)
            .map(|_| {
                let h = PrivateHelper::new(helper, view.stop())?;
                Ok(Arc::new(Mutex::new(Some(h))))
            })
            .collect::<std::io::Result<Vec<Slot>>>()?;
        let l = Self {
            view: Arc::new(view),
            thumbs: Arc::default(),
            full: Arc::default(),
            helpers,
        };
        // The UI tests make a read hang with this variable: it ends this time after the start of the close.
        #[cfg(feature = "uitest")]
        if let Some(ms) = std::env::var("VERNICIA_TEST_VIEW_HANGS_MS")
            .ok()
            .and_then(|v| v.parse().ok())
        {
            let ms = std::time::Duration::from_millis(ms);
            let (db, stop) = (l.view.db().clone(), l.view.stop().clone());
            std::thread::spawn(move || {
                let reader = db.reader();
                drop(db);
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                std::thread::sleep(ms);
                drop(reader);
            });
        }
        let spawn = |work: Box<dyn FnOnce() + Send>| {
            std::thread::Builder::new()
                .name("locked-view".into())
                .spawn(work)
                .map(drop)
        };
        for slot in &l.helpers[1..] {
            let (view, lane, slot) = (l.view.clone(), l.thumbs.clone(), slot.clone());
            spawn(Box::new(move || {
                while let Some(jobs) = lane.pop_batch(BATCH, |a, b| a.cover == b.cover) {
                    small(&view, &slot, jobs);
                }
            }))?;
        }
        let (view, lane, slot) = (l.view.clone(), l.full.clone(), l.helpers[0].clone());
        spawn(Box::new(move || {
            lane.run(|job: FullJob| job.reply.send(large(&view, &slot, &job.file)));
        }))?;
        Ok(l)
    }

    /// Ends each query, read and request at its next check. It does not wait.
    pub fn stop(&self) {
        self.view.stop().store(true, Ordering::Relaxed);
        self.thumbs.stop();
        self.full.stop();
    }

    /// [`View::close`] with the end of the helpers. It can wait some seconds: call it on a worker thread.
    pub fn close(&self) -> bool {
        self.stop();
        self.view.close(|| {
            for h in &self.helpers {
                drop(h.lock().unwrap_or_else(PoisonError::into_inner).take());
            }
        })
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read(r: Result<InputBuf, Error>) -> Result<SealedInput, String> {
    let b = r.map_err(|e| unreadable(e.kind, &e.text))?;
    b.seal().map_err(|_| unreadable(Kind::Io, ""))
}

/// Runs a request in the helper of `slot`. The reason of an error has no text of the helper.
fn ask<T>(
    slot: &Slot,
    f: impl FnOnce(&mut PrivateHelper) -> Result<Result<T, HelperError>, ProcError>,
) -> Result<T, String> {
    let mut h = slot.lock().unwrap_or_else(PoisonError::into_inner);
    match h.as_mut().map(f) {
        Some(Ok(Ok(t))) => Ok(t),
        Some(Ok(Err(_))) => Err(NO_DECODE.into()),
        _ => Err(DECODER_STOPPED.into()),
    }
}

fn thumb_of((size, px): (Size, Vec<u8>)) -> Thumb {
    Thumb::new(size.width, size.height, px)
}

/// Decrypts and decodes the thumbnails of `jobs`, which all have the same `cover`. When the request fails, each thumbnail
/// runs alone, so that a bad one fails only its own cell.
fn small(view: &View, slot: &Slot, jobs: Vec<ThumbJob>) {
    let decode = |files: &[&FileRef]| -> Result<Vec<Thumb>, String> {
        let one = |f: &&FileRef| read(view.thumb(f, InputBuf::new));
        let srcs = files.iter().map(one).collect::<Result<_, _>>()?;
        let all = ask(slot, |h| h.thumbs(srcs, THUMB_EDGE, jobs[0].cover))?;
        Ok(all.into_iter().map(thumb_of).collect())
    };
    let files: Vec<_> = jobs.iter().map(|j| &j.file).collect();
    let all: Vec<_> = match decode(&files) {
        Ok(all) if all.len() == files.len() => all.into_iter().map(Ok).collect(),
        Err(e) if files.len() == 1 => vec![Err(e)],
        _ => {
            let one = |f| decode(&[f])?.pop().ok_or_else(|| NO_DECODE.to_owned());
            files.iter().map(|&f| one(f)).collect()
        }
    };
    for (job, r) in jobs.into_iter().zip(all) {
        job.reply.send(r);
    }
}

/// Decrypts and decodes the full picture. The view has one full file in memory at a time.
fn large(view: &View, slot: &Slot, file: &FileRef) -> Result<Thumb, String> {
    let input = read(view.file(file, InputBuf::new))?;
    let info = ask(slot, |h| h.probe(&input))?;
    let (width, height) = full_size(info.size.width, info.size.height, info.orientation)?;
    ask(slot, |h| h.full(&input, Size { width, height })).map(thumb_of)
}

/// The view as the source of a grid model.
pub struct Handle(pub Arc<Locked>);

impl Handle {
    pub fn new(l: &Arc<Locked>) -> Rc<Self> {
        Rc::new(Self(l.clone()))
    }
}

impl Source for Handle {
    fn rows(&self, model: &GridModel, page: usize, ids: Vec<i64>) {
        load_rows(self.0.view.db(), false, model, page, ids);
    }

    fn details(&self, model: &GridModel, request: u64, id: i64) {
        load_details(self.0.view.db(), false, model, request, id);
    }

    fn thumb(&self, file: &FileRef, cover: u32, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let file = file.clone();
        self.0
            .thumbs
            .push(stopped.clone(), ThumbJob { file, cover, reply });
        Box::new(move || stopped.store(true, Ordering::Relaxed))
    }

    fn full(&self, file: &FileRef, reply: ThumbReply) -> Box<dyn FnOnce()> {
        let stopped = Arc::new(AtomicBool::new(false));
        let file = file.clone();
        self.0.full.push(stopped.clone(), FullJob { file, reply });
        Box::new(move || stopped.store(true, Ordering::Relaxed))
    }
}
