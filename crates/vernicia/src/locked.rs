//! The [`Source`] of the locked view (VLT-021, VLT-023, VLT-024): the rows come from the database in memory, and the
//! pictures from the encrypted files. They go only to helpers that work for this view alone. No line about a picture goes
//! to the log.
//!
//! The only plain files are the copies for a drag and a cast (VLT-025), in a folder in memory that goes with the view.

use std::ffi::OsStr;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use gtk4::{gio, glib};
use vernicia_core::grid::FileRef;
use vernicia_core::item::{Part, Pic};
use vernicia_core::log::{Level, log};
use vernicia_core::previews::EDGE_MAX;
use vernicia_core::thumbs::THUMB_EDGE;
use vernicia_core::vault::view::{View, check_copies, free};
use vernicia_core::vault::{Error, Kind};
use vernicia_platform::copies::{Copies, Copy, Place, Room};
use vernicia_platform::helper::{PrivateHelper, ProcError};
use vernicia_platform::outbuf::{InputBuf, SealedInput};
use vernicia_platform::pixels::Erase;
use vernicia_proto::{ErrKind, HelperError, Size};
use vernicia_viewmodel::grid::{
    DECODER_STOPPED, GiveReply, GridModel, Source, Thumb, ThumbReply, To,
};
use vernicia_viewmodel::source::{BATCH, Lane, NO_DECODE};
use vernicia_viewmodel::vault::{COPIES_MAX, no_copy, no_folder, too_many_copies, unreadable};
use vernicia_viewmodel::viewer::full_or_preview;

use crate::grid::{load_details, load_rows, load_versions};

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
    stopped: Arc<AtomicBool>,
    reply: ThumbReply,
}

/// A helper of the view. The close takes it away.
pub(crate) type Slot = Arc<Mutex<Option<PrivateHelper>>>;

/// The open view with its helpers. Each helper process starts at its first request.
pub struct Locked {
    pub view: Arc<View>,
    thumbs: Arc<Lane<ThumbJob>>,
    full: Arc<Lane<FullJob>>,
    helpers: Vec<Slot>,
    /// The folder of the plain copies. The first drag or cast makes it.
    copies: Mutex<Option<Arc<Copies>>>,
    /// The pixels of all pictures of the view. The close erases them.
    pub pixels: Arc<Erase>,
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
            copies: Mutex::default(),
            pixels: Arc::default(),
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
            let pixels = l.pixels.clone();
            spawn(Box::new(move || {
                while let Some(jobs) = lane.pop_batch(BATCH, |a, b| a.cover == b.cover) {
                    small(&view, &slot, &pixels, jobs);
                }
            }))?;
        }
        let (view, lane, slot) = (l.view.clone(), l.full.clone(), l.helpers[0].clone());
        let pixels = l.pixels.clone();
        spawn(Box::new(move || {
            lane.run(|job: FullJob| {
                let r = large(&view, &slot, &pixels, &job.file, &job.stopped);
                job.reply.send(r);
            });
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
        // Before the wait for the view: a read can hang.
        if let Some(Err(e)) = self.lock_copies().as_ref().map(|c| c.delete()) {
            let what = format!("a plain copy can stay until the next start: {:?}", e.kind());
            log(Level::Error, "window", &what);
        }
        self.view.close(|| {
            for h in &self.helpers {
                drop(h.lock().unwrap_or_else(PoisonError::into_inner).take());
            }
        })
    }

    fn lock_copies(&self) -> std::sync::MutexGuard<'_, Option<Arc<Copies>>> {
        self.copies.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn folder(&self) -> Result<Arc<Copies>, String> {
        let mut copies = self.lock_copies();
        if self.view.stop().load(Ordering::Relaxed) {
            return Err(no_copy(Kind::Cancelled));
        }
        if let Some(c) = &*copies {
            return Ok(Arc::clone(c));
        }
        let dir = std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default();
        let c = Copies::new(Path::new(&dir)).map_err(|e| no_folder(e.kind()))?;
        Ok(Arc::clone(copies.insert(Arc::new(c))))
    }

    /// VLT-025: the paths of plain copies of the items `ids`, all or none. The store gives a file only after the check of each
    /// byte, so no path of a bad copy goes out.
    fn copy(&self, ids: &[i64], to: To) -> Result<Vec<PathBuf>, String> {
        if ids.len() > COPIES_MAX {
            return Err(too_many_copies(ids.len()));
        }
        let closed = || no_copy(Kind::Cancelled);
        let rows = {
            let r = self.view.db().reader().map_err(|_| closed())?;
            let row = |id: &i64| {
                let d = vernicia_core::item::details(&r, *id).ok().flatten();
                let d = d.ok_or_else(|| no_copy(Kind::Missing))?;
                let file = d.file.ok_or_else(|| no_copy(Kind::Missing))?;
                Ok((file, d.name, d.raw))
            };
            ids.iter().map(row).collect::<Result<Vec<_>, String>>()?
        };
        let sizes: Vec<_> = rows.iter().map(|(f, ..)| f.size).collect();
        check_copies(&sizes).map_err(|e| no_copy(e.kind))?;
        let copies = self.folder()?;
        let rooms = |sizes: &[u64]| {
            let rooms = copies.reserve(sizes, || free().ok());
            rooms.map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => closed(),
                _ => no_copy(Kind::Memory),
            })
        };
        let one = |((file, name, raw), room): (&(FileRef, String, bool), Room)| match to {
            To::Drag => ended(self.view.file(file, |n| room.named(OsStr::new(name), n))),
            To::Cast => {
                if *raw {
                    drop(room);
                } else {
                    let whole = self.view.file(file, |n| room.numbered(&ending(name), n));
                    let whole = whole.map_err(|e| no_copy(e.kind))?;
                    if !whole.starts_with(b"BM") {
                        return ended(Ok(whole));
                    }
                }
                let input = read(self.view.file(file, InputBuf::new))?;
                let jpeg = ask(&self.helpers[0], |h| h.stored_preview(&input, EDGE_MAX))?;
                // A picture that no JPEG can show, for example one with transparent parts.
                if jpeg.is_empty() {
                    return Err(NO_DECODE.into());
                }
                // The JPG has another size than the original, whose room went back.
                let n = jpeg.len() as u64;
                let room = rooms(&[n])?.pop().ok_or_else(closed)?;
                let mut copy = room.numbered("jpg", n).map_err(|_| no_copy(Kind::Memory))?;
                copy.write_all(&jpeg).map_err(|_| no_copy(Kind::Memory))?;
                ended(Ok(copy))
            }
        };
        let all = rows.iter().zip(rooms(&sizes)?);
        let all = all.map(one).collect::<Result<Vec<_>, _>>()?;
        Ok(all.into_iter().map(Place::keep).collect())
    }
}

fn ended(copy: Result<Copy, Error>) -> Result<Place, String> {
    let copy = copy.map_err(|e| no_copy(e.kind))?;
    copy.end().map_err(|_| no_copy(Kind::Io))
}

/// The ending of a file name for a copy with a number: a device program knows the kind of a file by it. An ending with other
/// characters goes, because other users can see the name.
fn ending(name: &str) -> String {
    let end = Path::new(name).extension().and_then(OsStr::to_str);
    let end = end.filter(|e| e.len() <= 5 && e.bytes().all(|b| b.is_ascii_alphanumeric()));
    end.unwrap_or_default().to_ascii_lowercase()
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
        Some(Ok(Err(e))) if e.kind == ErrKind::NoHeic => Err(vernicia_core::import::NO_HEIC.into()),
        Some(Ok(Err(_))) => Err(NO_DECODE.into()),
        _ => Err(DECODER_STOPPED.into()),
    }
}

/// The pixels of a picture of the view for GTK, in the list `pixels`.
pub fn bytes(pixels: &Erase, px: Vec<u8>) -> glib::Bytes {
    let b = pixels.keep(px, glib::Bytes::from_owned);
    // A UI test holds each picture for ever with this variable, as GTK can do with an old frame.
    #[cfg(feature = "uitest")]
    if std::env::var_os("VERNICIA_TEST_HOLDS_PIXELS").is_some() {
        std::mem::forget(b.clone());
    }
    b
}

/// Sets the pixels of the pictures of a view to 0. Only the UI thread calls it, from the main loop.
#[expect(unsafe_code)]
pub fn erase(pixels: &Erase) {
    assert!(gtk4::is_initialized_main_thread());
    // SAFETY: after [`bytes`], only the UI thread reads the pixels: GTK in a draw, and `Sharp` and the grid in one call each.
    // None of them calls this function, and none keeps a reference after its call. This is the UI thread, so none runs now.
    unsafe { pixels.erase() }
}

fn thumb_of(pixels: &Erase, (size, px): (Size, Vec<u8>)) -> Thumb {
    Thumb::from_bytes(size.width, size.height, bytes(pixels, px))
}

/// Decrypts and decodes the thumbnails of `jobs`, which all have the same `cover`. When the request fails, each thumbnail
/// runs alone, so that a bad one fails only its own cell.
fn small(view: &View, slot: &Slot, pixels: &Erase, jobs: Vec<ThumbJob>) {
    let decode = |files: &[&FileRef]| -> Result<Vec<Thumb>, String> {
        let one = |f: &&FileRef| read(view.thumb(f, InputBuf::new));
        let srcs = files.iter().map(one).collect::<Result<_, _>>()?;
        let all = ask(slot, |h| h.thumbs(srcs, THUMB_EDGE, jobs[0].cover))?;
        Ok(all.into_iter().map(|t| thumb_of(pixels, t)).collect())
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
pub(crate) fn large(
    view: &View,
    slot: &Slot,
    pixels: &Erase,
    file: &FileRef,
    stopped: &AtomicBool,
) -> Result<Thumb, String> {
    let input = read(view.file(file, InputBuf::new))?;
    let info = ask(slot, |h| h.probe(&input))?;
    let of = |s: Size| (s.width, s.height);
    let preview = info.embedded_preview.map(of);
    full_or_preview(
        of(info.size),
        info.orientation,
        preview,
        stopped,
        |width, height, preview| {
            let size = Size { width, height };
            ask(slot, |h| match preview {
                true => h.preview(&input, size),
                false => h.full(&input, size),
            })
            .map(|t| thumb_of(pixels, t))
        },
    )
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

    fn details(&self, model: &GridModel, request: u64, pic: Pic) {
        load_details(self.0.view.db(), false, model, request, pic, |_| None);
    }

    fn versions(&self, id: i64, reply: Box<dyn FnOnce(Vec<Part>)>) {
        load_versions(self.0.view.db(), false, id, reply);
    }

    /// The bar shows no work of the locked view, so nothing can cancel it.
    fn give(&self, ids: Vec<i64>, to: To, _: Arc<AtomicBool>, reply: GiveReply) {
        let l = Arc::clone(&self.0);
        glib::spawn_future_local(async move {
            let paths = gio::spawn_blocking(move || l.copy(&ids, to)).await;
            reply(paths.unwrap_or_else(|_| Err("the worker thread stopped".into())));
        });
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
        let job = FullJob {
            file,
            stopped: stopped.clone(),
            reply,
        };
        self.0.full.push(stopped.clone(), job);
        Box::new(move || stopped.store(true, Ordering::Relaxed))
    }
}
