//! The logic behind the helper slots of the grid and the viewer, with no helper client: the crate `vernicia` runs the
//! helpers (`vernicia-platform`) and maps each helper error onto [`Failure`] (ARCHITECTURE.md, section 2).
//!
//! - [`gen_result`] and [`decoded`] map a helper result onto the thumbnail cache and onto a grid cell.
//! - [`Lane`] is the queue of a helper thread outside the pool (AD-7).
//! - [`full_image`] is the full decode of the viewer: the open below the library folder, the probe, the size check
//!   and the decode, through a [`FullDecoder`].
//! - [`drop_elsewhere`] closes a library away from the UI thread.

use std::collections::VecDeque;
use std::os::fd::BorrowedFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use vernicia_core::grid::FileRef;
use vernicia_core::log::{Level, log};
use vernicia_core::thumbs::GenError;

use crate::grid::{DECODE_FAILED, DECODER_STOPPED};
use crate::viewer::{neighbour_size, shrink};

/// The count of grid helpers (AD-7). Two have a reserve of 10 to 20 percent at 20,000 px/s, and other programs use it.
pub const GRID_HELPERS: usize = 3;

/// A grid helper decodes at most this many thumbnails in one request. A request has a fixed cost (two context switches,
/// and the seal of an output buffer waits for each CPU), so one request for each thumbnail is slow.
pub const BATCH: usize = 32;

/// A failed helper request, in the terms of the view model. The text is for the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// The helper replied with an error: the file does not decode.
    Answer(String),
    /// The file is a HEIC photo, and this build has no HEVC decoder.
    NoHeic,
    /// The reply failed its check, or the request was wrong: each try gives the same result.
    BadReply(String),
    /// No verdict on the file: the helper did not start, or the caller stopped the request.
    NotStarted(String),
    /// The helper crashed, hung, closed the channel or spent its log budget: a later try can work.
    Stopped(String),
}

/// The result of a pool helper for the thumbnail cache:
///
/// - An `Err` reply and a bad reply give the same result on each try: `GenError::File`, a permanent failed mark.
/// - `NotStarted`: `GenError::Unavailable`, no mark. `NoHeic` also gives no mark.
/// - `Stopped` can be a problem of the helper or of the machine: `GenError::Crash`, one more try later.
pub fn gen_result<T>(r: Result<T, Failure>) -> Result<T, GenError> {
    r.map_err(|f| match f {
        Failure::Answer(e) | Failure::BadReply(e) => GenError::File(e),
        Failure::NotStarted(e) => GenError::Unavailable(e),
        Failure::NoHeic => GenError::NoHeic,
        Failure::Stopped(e) => GenError::Crash(e),
    })
}

/// The result of a grid helper for the cell: the pixels, or the reason for the owner. An `Err` reply is a cached
/// JPEG that does not decode. Each other failure is a helper that stopped or did not start.
pub fn decoded(r: Result<crate::grid::Thumb, Failure>) -> Result<crate::grid::Thumb, String> {
    r.map_err(|f| {
        log(Level::Warn, "grid", &format!("grid helper: {f:?}"));
        match f {
            Failure::Answer(_) => DECODE_FAILED.into(),
            _ => DECODER_STOPPED.into(),
        }
    })
}

/// Decodes `jobs` in one request of `decode`. When the request fails, each job runs alone, so that one bad thumbnail
/// fails only its own cell.
pub fn decode_batch<J>(
    jobs: Vec<J>,
    mut decode: impl FnMut(&[J]) -> Result<Vec<crate::grid::Thumb>, Failure>,
) -> Vec<(J, Result<crate::grid::Thumb, String>)> {
    if jobs.len() > 1
        && let Ok(thumbs) = decode(&jobs)
    {
        return jobs.into_iter().zip(thumbs.into_iter().map(Ok)).collect();
    }
    let mut one = |job| {
        let r = decode(std::slice::from_ref(&job)).and_then(|mut v| {
            v.pop()
                .ok_or_else(|| Failure::BadReply("no image in the reply".into()))
        });
        (job, decoded(r))
    };
    jobs.into_iter().map(&mut one).collect()
}

/// The jobs of a lane with their stop flags, and the stop of the lane.
type Queue<T> = (VecDeque<(Arc<AtomicBool>, T)>, bool);

/// The queue of a helper thread, oldest request first. Each job has a stop flag. A stopped job never starts, but a
/// job that runs goes on to its end: at most the deadline of a helper.
pub struct Lane<T> {
    jobs: Mutex<Queue<T>>,
    ready: Condvar,
}

impl<T> Default for Lane<T> {
    fn default() -> Self {
        Self {
            jobs: Mutex::default(),
            ready: Condvar::new(),
        }
    }
}

impl<T> Lane<T> {
    /// Queues `job`. The stopped jobs leave the queue, so it holds only the requests that run, and no data of a
    /// stopped request. A stopped lane takes no job.
    pub fn push(&self, stopped: Arc<AtomicBool>, job: T) {
        let mut q = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        if q.1 {
            return;
        }
        q.0.retain(|j| !j.0.load(Ordering::Relaxed));
        q.0.push_back((stopped, job));
        drop(q);
        self.ready.notify_one();
    }

    /// The next job that is not stopped. `None` when the lane stops.
    pub fn pop(&self) -> Option<T> {
        let mut q = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if q.1 {
                return None;
            }
            while let Some((stopped, job)) = q.0.pop_front() {
                if !stopped.load(Ordering::Relaxed) {
                    return Some(job);
                }
            }
            q = self.ready.wait(q).unwrap_or_else(PoisonError::into_inner);
        }
    }

    /// The next jobs that are not stopped: at most `max`, all `same` as the first. `None` when the lane stops. It waits
    /// only for the first job.
    pub fn pop_batch(&self, max: usize, same: impl Fn(&T, &T) -> bool) -> Option<Vec<T>> {
        let mut batch = vec![self.pop()?];
        let mut q = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        while batch.len() < max
            && let Some((stopped, job)) = q.0.front()
        {
            let stopped = stopped.load(Ordering::Relaxed);
            if !stopped && !same(&batch[0], job) {
                break;
            }
            let (_, job) = q.0.pop_front().expect("a front");
            if !stopped {
                batch.push(job);
            }
        }
        Some(batch)
    }

    /// The loop of a helper thread: runs `f` on each job until the lane stops.
    pub fn run(&self, mut f: impl FnMut(T)) {
        while let Some(job) = self.pop() {
            f(job);
        }
    }

    pub fn stop(&self) {
        let mut q = self.jobs.lock().unwrap_or_else(PoisonError::into_inner);
        q.1 = true;
        q.0.clear();
        self.ready.notify_all();
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.jobs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .0
            .len()
    }
}

/// What the full decode needs of a probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probed {
    /// The stored width and height.
    pub size: (u32, u32),
    /// The EXIF orientation.
    pub orientation: u8,
    /// The stored width and height of the embedded preview of a RAW file.
    pub preview: Option<(u32, u32)>,
}

/// The two requests of the full decode of the viewer. The glue implements it with the viewer helper.
pub trait FullDecoder {
    fn probe(&mut self, file: BorrowedFd<'_>) -> Result<Probed, Failure>;
    /// The decoded image of `file`, upright, with exactly the size `width` x `height`. With `preview`, the embedded
    /// preview of a RAW file. After a crash or an error, the next request goes to a new helper.
    fn full(
        &mut self,
        file: BorrowedFd<'_>,
        width: u32,
        height: u32,
        preview: bool,
    ) -> Result<crate::grid::Thumb, Failure>;
}

/// The reason of a file that does not open.
pub const UNREADABLE: &str = "the file cannot be read";
/// The reason of a file that the helper does not decode.
pub const NO_DECODE: &str = "vernicia cannot read this image";

/// The full image of `file` below the library folder `root` for the viewer, as [`full_of`]. No symlink is followed (B7).
pub fn full_image(
    root: BorrowedFd<'_>,
    file: &FileRef,
    stopped: &AtomicBool,
    decoder: &mut impl FullDecoder,
) -> Result<crate::grid::Thumb, String> {
    full_of(vernicia_core::item::open(root, file), stopped, decoder)
}

/// The full image of the open file `file` for the viewer: the
/// probe for the upright size, the size limits of [`crate::viewer::full_size`], then the decode. Each error gives the
/// reason for the owner. An image above the limits is never decoded. A RAW file whose raw data gives no image shows its
/// embedded preview ([`crate::viewer::full_or_preview`]), but not when `stopped` is true.
pub fn full_of(
    file: Result<std::fs::File, vernicia_core::db::Error>,
    stopped: &AtomicBool,
    decoder: &mut impl FullDecoder,
) -> Result<crate::grid::Thumb, String> {
    let f = file.map_err(|e| {
        log(Level::Warn, "viewer", &format!("{e}"));
        UNREADABLE.to_owned()
    })?;
    decode(&f, stopped, decoder)
}

/// [`full_image`] of the open file `f`.
fn decode(
    f: &std::fs::File,
    stopped: &AtomicBool,
    decoder: &mut impl FullDecoder,
) -> Result<crate::grid::Thumb, String> {
    let reason = |f: Failure| {
        // The stop of a request ends its helper.
        if !stopped.load(Ordering::Relaxed) {
            log(Level::Warn, "viewer", &format!("viewer helper: {f:?}"));
        }
        match f {
            Failure::Answer(_) => NO_DECODE.to_owned(),
            Failure::NoHeic => vernicia_core::import::NO_HEIC.to_owned(),
            _ => DECODER_STOPPED.to_owned(),
        }
    };
    let fd = std::os::fd::AsFd::as_fd(f);
    let p = decoder.probe(fd).map_err(reason)?;
    crate::viewer::full_or_preview(
        p.size,
        p.orientation,
        p.preview,
        stopped,
        |w, h, preview| decoder.full(fd, w, h, preview).map_err(reason),
    )
}

/// VIEW-026: the picture of `file` for the view `view`, as [`full_image`], in the size of [`neighbour_size`]. `None` for an
/// error, which goes only into the log: an open of the picture gives its reason to the owner. The line has no path: the
/// lock of the picture can delete the file at the same time.
pub fn neighbour_image(
    root: BorrowedFd<'_>,
    file: &FileRef,
    view: (u32, u32),
    stopped: &AtomicBool,
    decoder: &mut impl FullDecoder,
) -> Option<crate::grid::Thumb> {
    if stopped.load(Ordering::Relaxed) {
        return None;
    }
    let f = vernicia_core::item::open(root, file).inspect_err(|e| {
        let why = format!("a neighbour picture does not open: {:?}", e.kind);
        log(Level::Warn, "viewer", &why);
    });
    let image = decode(&f.ok()?, stopped, decoder).ok()?;
    if stopped.load(Ordering::Relaxed) {
        return None;
    }
    let size = neighbour_size((image.width, image.height), view);
    Some(shrink(image, size))
}

/// At most this many libraries stay open after a failed start of the close thread: [`drop_elsewhere`].
pub const MAX_LEAKED: usize = 4;

/// Drops `value` on a new thread, because its drop can wait for running jobs (at most the deadline of a helper).
/// `spawn` starts the thread. When the thread does not start, `value` is leaked with a log line, and never dropped
/// on the calling thread: that is the UI thread. `leaked` counts the leaks. After [`MAX_LEAKED`] leaks, `value` drops
/// on the calling thread: the UI then waits for the close, at most the deadline of a helper. Thus a thread limit
/// that stays leaks at most `MAX_LEAKED` libraries: their helper processes, their threads and their files.
pub fn drop_elsewhere<T: Send + 'static>(
    value: T,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>) -> std::io::Result<()>,
    leaked: &AtomicUsize,
) {
    let cell = Arc::new(Mutex::new(Some(value)));
    let c = Arc::clone(&cell);
    let started = spawn(Box::new(move || {
        drop(c.lock().unwrap_or_else(PoisonError::into_inner).take());
    }));
    let Err(e) = started else { return };
    let value = cell.lock().unwrap_or_else(PoisonError::into_inner).take();
    let n = leaked.fetch_add(1, Ordering::Relaxed);
    if n < MAX_LEAKED {
        log(
            Level::Warn,
            "grid",
            &format!("no close thread ({e}): the library stays open until the end of the program"),
        );
        std::mem::forget(value);
    } else {
        log(
            Level::Warn,
            "grid",
            &format!("no close thread ({e}): the library closes on the UI thread"),
        );
        drop(value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::io;
    use vernicia_core::thumbs::Thumb;

    /// The mapping: `Answer` and `BadReply` are `File`; `NotStarted` is `Unavailable`; `Stopped` is `Crash`.
    #[test]
    fn failures_map_to_the_generator_errors() {
        let map = |f| gen_result(Err::<Thumb, _>(f)).unwrap_err();
        assert_eq!(map(Failure::Answer("a".into())), GenError::File("a".into()));
        assert_eq!(map(Failure::NoHeic), GenError::NoHeic);
        assert_eq!(
            map(Failure::BadReply("b".into())),
            GenError::File("b".into())
        );
        assert_eq!(
            map(Failure::NotStarted("s".into())),
            GenError::Unavailable("s".into())
        );
        assert_eq!(
            map(Failure::Stopped("c".into())),
            GenError::Crash("c".into())
        );
        let t = Thumb {
            jpeg: vec![1],
            phash: [2; 8],
        };
        assert_eq!(gen_result(Ok(t.clone())), Ok(t));
    }

    /// A grid helper result: pixels, an `Err` reply (`DECODE_FAILED`) and each other failure (`DECODER_STOPPED`).
    #[test]
    fn grid_helper_replies_map_to_the_cell() {
        let t = decoded(Ok(crate::grid::Thumb::new(2, 1, vec![7; 8]))).unwrap();
        assert_eq!((t.width, t.height, t.pixels.len()), (2, 1, 8));
        assert_eq!(
            decoded(Err(Failure::Answer("x".into()))).unwrap_err(),
            DECODE_FAILED
        );
        for f in [Failure::BadReply("r".into()), Failure::Stopped("s".into())] {
            assert_eq!(decoded(Err(f)).unwrap_err(), DECODER_STOPPED);
        }
    }

    /// The lane gives the jobs in order and skips the stopped ones. A push drops the stopped jobs from the queue. A
    /// stopped lane gives `None` and takes no job, and its loop ends.
    #[test]
    fn the_lane_skips_stopped_jobs() {
        let lane = Lane::default();
        let flags: Vec<_> = (0..4).map(|_| Arc::new(AtomicBool::new(false))).collect();
        for (i, f) in flags.iter().enumerate().take(3) {
            lane.push(Arc::clone(f), i);
        }
        flags[0].store(true, Ordering::Relaxed);
        lane.push(Arc::clone(&flags[3]), 3);
        assert_eq!(lane.len(), 3, "the push dropped the stopped job");
        flags[2].store(true, Ordering::Relaxed);
        assert_eq!(lane.pop(), Some(1));
        assert_eq!(lane.pop(), Some(3));
        let lane = Arc::new(lane);
        let l = Arc::clone(&lane);
        let waiter = std::thread::spawn(move || {
            let mut seen = Vec::new();
            l.run(|j| seen.push(j));
            seen
        });
        lane.push(Arc::new(AtomicBool::new(false)), 7);
        let end = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while lane.len() > 0 {
            assert!(std::time::Instant::now() < end, "the loop took no job");
            std::thread::yield_now();
        }
        lane.stop();
        // The job left the queue, so the loop runs it before it sees the stop.
        assert_eq!(waiter.join().unwrap(), [7]);
        lane.push(Arc::new(AtomicBool::new(false)), 9);
        assert_eq!(lane.len(), 0);
    }

    /// A batch has the oldest jobs of one kind, at most `max`, and no stopped job.
    #[test]
    fn a_batch_has_jobs_of_one_kind() {
        let lane = Lane::default();
        let go = || Arc::new(AtomicBool::new(false));
        let stopped = go();
        lane.push(go(), (1, 'a'));
        lane.push(Arc::clone(&stopped), (2, 'b'));
        for job in [(3, 'a'), (4, 'a'), (5, 'a'), (6, 'b'), (7, 'a')] {
            lane.push(go(), job);
        }
        stopped.store(true, Ordering::Relaxed);
        let next = || {
            let b = lane.pop_batch(3, |a, b| a.1 == b.1).unwrap();
            b.iter().map(|j| j.0).collect::<Vec<_>>()
        };
        assert_eq!(next(), [1, 3, 4]);
        assert_eq!(next(), [5]);
        assert_eq!(next(), [6]);
        assert_eq!(next(), [7]);
        lane.stop();
        assert_eq!(lane.pop_batch(3, |_, _| true), None);
    }

    /// One bad thumbnail fails only its own job. Control: a good batch is one request.
    #[test]
    fn a_bad_thumbnail_fails_only_its_job() {
        let calls = RefCell::new(Vec::new());
        let decode = |jobs: &[i32]| {
            calls.borrow_mut().push(jobs.to_vec());
            if jobs.contains(&13) {
                return Err(Failure::Answer("bad".into()));
            }
            Ok(jobs
                .iter()
                .map(|&j| crate::grid::Thumb::new(j as u32, 1, vec![]))
                .collect())
        };
        let ok = |r: Vec<(i32, Result<crate::grid::Thumb, String>)>| {
            r.into_iter()
                .map(|(j, r)| (j, r.map(|t| t.width)))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ok(decode_batch(vec![1, 2], decode)),
            [(1, Ok(1)), (2, Ok(2))]
        );
        assert_eq!(calls.take(), [vec![1, 2]]);
        assert_eq!(
            ok(decode_batch(vec![1, 13, 3], decode)),
            [(1, Ok(1)), (13, Err(DECODE_FAILED.into())), (3, Ok(3))]
        );
        assert_eq!(calls.take(), [vec![1, 13, 3], vec![1], vec![13], vec![3]]);
    }

    /// The value drops on the close thread, never on the calling thread. When the thread does not start, the value is
    /// leaked, up to `MAX_LEAKED` times. After that, it drops on the caller. Control: a thread that starts drops it.
    #[test]
    fn a_failed_close_thread_leaks_a_bounded_count() {
        struct Probe(Arc<Mutex<Vec<std::thread::ThreadId>>>);
        impl Drop for Probe {
            fn drop(&mut self) {
                self.0.lock().unwrap().push(std::thread::current().id());
            }
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        let leaked = AtomicUsize::new(0);
        let fail = |_| Err(io::Error::other("thread limit"));
        for _ in 0..MAX_LEAKED {
            drop_elsewhere(Probe(Arc::clone(&seen)), fail, &leaked);
        }
        assert!(seen.lock().unwrap().is_empty(), "dropped on the caller");
        drop_elsewhere(Probe(Arc::clone(&seen)), fail, &leaked);
        assert_eq!(
            *seen.lock().unwrap(),
            [std::thread::current().id()],
            "the leak is bounded"
        );
        seen.lock().unwrap().clear();
        let mut handle = None;
        drop_elsewhere(
            Probe(Arc::clone(&seen)),
            |f| {
                handle = Some(std::thread::spawn(f));
                Ok(())
            },
            &leaked,
        );
        handle.unwrap().join().unwrap();
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_ne!(seen[0], std::thread::current().id());
    }

    /// A decoder that records its calls.
    struct Fake {
        probe: Result<Probed, Failure>,
        /// The answer to a request for the full picture, and to one for the preview.
        full: [Result<(), Failure>; 2],
        calls: RefCell<Vec<(u32, u32, bool)>>,
    }

    impl FullDecoder for Fake {
        fn probe(&mut self, _: BorrowedFd<'_>) -> Result<Probed, Failure> {
            self.probe.clone()
        }
        fn full(
            &mut self,
            _: BorrowedFd<'_>,
            w: u32,
            h: u32,
            preview: bool,
        ) -> Result<crate::grid::Thumb, Failure> {
            self.calls.borrow_mut().push((w, h, preview));
            self.full[usize::from(preview)].clone()?;
            Ok(crate::grid::Thumb::new(1, 1, vec![0; 4]))
        }
    }

    /// The probe of a 1,000,000 x 100 PNG (the size of `the_probe_gives_the_size_of_an_extreme_png` of the
    /// helper) and an image of 20,000 x 100 pixels (2 megapixels, a side above `MAX_FULL_SIDE`) give the thumbnail
    /// only, with a message, and no `Full` request. An orientation of 6 decodes at the upright size. Control: an image
    /// of 16,384 x 3,000 pixels decodes.
    #[test]
    fn the_viewer_decodes_no_image_above_the_limits() {
        // Next to the test program, in the build output.
        let exe = std::env::current_exe().unwrap();
        let dir = exe.with_file_name("vm-full-image");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.png"), b"png").unwrap();
        let m =
            std::os::unix::fs::MetadataExt::mtime(&std::fs::metadata(dir.join("a.png")).unwrap());
        let ns = std::os::unix::fs::MetadataExt::mtime_nsec(
            &std::fs::metadata(dir.join("a.png")).unwrap(),
        );
        let file = FileRef {
            rel_path: "a.png".into(),
            sha256: [0; 32],
            size: 3,
            mtime_ns: m * 1_000_000_000 + ns,
        };
        let root = std::fs::File::open(&dir).unwrap();
        let probed = |w, h, orientation| {
            Ok(Probed {
                size: (w, h),
                orientation,
                preview: None,
            })
        };
        let run = |probe| {
            let mut d = Fake {
                probe,
                full: [Ok(()), Ok(())],
                calls: RefCell::default(),
            };
            let r = full_image(
                std::os::fd::AsFd::as_fd(&root),
                &file,
                &AtomicBool::new(false),
                &mut d,
            );
            (r.map(|_| ()), d.calls.into_inner())
        };
        for (w, h) in [
            (1_000_000, 100),
            (20_000, 100),
            (100, 20_000),
            (8_000, 7_000),
        ] {
            assert_eq!(
                run(probed(w, h, 1)),
                (Err(crate::viewer::TOO_LARGE.into()), vec![]),
                "{w} x {h}"
            );
        }
        assert_eq!(
            run(probed(16_384, 3_000, 1)),
            (Ok(()), vec![(16_384, 3_000, false)])
        );
        assert_eq!(run(probed(4, 3, 6)), (Ok(()), vec![(3, 4, false)]));
        assert_eq!(
            run(Err(Failure::Answer("bad".into()))),
            (Err(NO_DECODE.into()), vec![])
        );
        assert_eq!(
            run(Err(Failure::NoHeic)),
            (Err(vernicia_core::import::NO_HEIC.into()), vec![])
        );
        assert_eq!(
            run(Err(Failure::Stopped("hang".into()))),
            (Err(DECODER_STOPPED.into()), vec![])
        );
        // MED-013: a crash of the helper on the raw data gives the preview, with its mark.
        let mut d = Fake {
            probe: Ok(Probed {
                size: (8, 6),
                orientation: 1,
                preview: Some((4, 3)),
            }),
            full: [Err(Failure::Stopped("crash".into())), Ok(())],
            calls: RefCell::default(),
        };
        let got = full_image(
            std::os::fd::AsFd::as_fd(&root),
            &file,
            &AtomicBool::new(false),
            &mut d,
        )
        .unwrap();
        assert!(got.preview_only);
        assert_eq!(d.calls.take(), [(8, 6, false), (4, 3, true)]);
        let other = FileRef {
            size: 4,
            ..file.clone()
        };
        let mut d = Fake {
            probe: probed(1, 1, 1),
            full: [Ok(()), Ok(())],
            calls: RefCell::default(),
        };
        assert_eq!(
            full_image(
                std::os::fd::AsFd::as_fd(&root),
                &other,
                &AtomicBool::new(false),
                &mut d
            )
            .map(|_| ()),
            Err(UNREADABLE.into())
        );
    }
}
