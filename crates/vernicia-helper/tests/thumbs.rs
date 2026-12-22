//! The thumbnail cache and the pool with real sandboxed helpers: a thumbnail through the cache, a killed helper in a
//! pool job, and the measurement of PERF-002, PERF-003 and the cache hit time (ignored, run in release).

use std::os::fd::BorrowedFd;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use vernicia_core::pool::{Class, Pool, system_cpus, worker_count};
use vernicia_core::thumbs::{self, GenError, Generator, Kind, Source, Thumb, Thumbs};
use vernicia_platform::helper::{HelperProc, ProcError};
use vernicia_proto::Role;
use vernicia_testkit::fixtures::{Exif, jpeg_of, scene};

const BIN: &str = env!("CARGO_BIN_EXE_vernicia-helper");
/// A guard against a hang. No test waits for this time when the cache works.
const LIMIT: Duration = Duration::from_secs(60);

/// The pool helper: one helper slot of the platform crate. The mapping of the glue of the grid item:
///
/// - An `Err` reply, a reply that fails `check_reply` and `Usage` (for example an fd that is not a regular file) give
///   the same result on each try: `GenError::File`, a permanent failed mark.
/// - A request that did not go out is not a failure of the file: `GenError::Unavailable`, no mark.
/// - Each other error (a crash, a hang past the deadline, a kill, a bad `Hello`, the log budget) can be a problem of
///   the helper or of the machine: `GenError::Crash`, one more try later.
struct Slot(HelperProc);

impl Generator for Slot {
    fn thumb(&mut self, file: BorrowedFd<'_>, edge: u32) -> Result<Thumb, GenError> {
        match self.0.thumb(file, edge) {
            Ok(Ok((jpeg, phash))) => Ok(Thumb { jpeg, phash }),
            Ok(Err(e)) => Err(GenError::File(format!("{:?}: {}", e.kind, e.text))),
            Err(e @ (ProcError::Reply(_) | ProcError::Usage(_))) => {
                Err(GenError::File(format!("{e:?}")))
            }
            Err(e @ ProcError::Spawn(_)) => Err(GenError::Unavailable(format!("{e:?}"))),
            Err(e) => Err(GenError::Crash(format!("{e:?}"))),
        }
    }
}

fn slot(args: &[&str]) -> Slot {
    let log = Box::new(|| Box::new(|_: &[u8]| {}) as Box<dyn FnMut(&[u8]) + Send>);
    Slot(HelperProc::new(Path::new(BIN), args, Role::Image, log).unwrap())
}

fn pool(n: usize) -> Arc<Pool<Slot>> {
    Arc::new(Pool::with_helpers((0..n).map(|_| slot(&[])).collect()).unwrap())
}

/// An empty folder below the target folder, never `~/.cache`.
fn dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("thumbs-helper")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A key for file `i`. The cache takes the sha256 from the caller. The import computes it.
fn key(i: u32) -> [u8; 32] {
    let mut k = [0; 32];
    k[..4].copy_from_slice(&i.to_be_bytes());
    k
}

type Got = Result<Arc<Thumb>, thumbs::Error>;

fn ask(t: &Thumbs, path: &Path, k: [u8; 32], class: Class) -> mpsc::Receiver<(Got, Instant)> {
    let (tx, rx) = mpsc::channel();
    let st = std::fs::metadata(path).unwrap();
    let source = Source::Path {
        path: path.to_owned(),
        size: st.len(),
        mtime_ns: st.mtime() * 1_000_000_000 + st.mtime_nsec(),
    };
    t.request(k, source, class, move |r| {
        let _ = tx.send((r, Instant::now()));
    });
    rx
}

fn get(t: &Thumbs, path: &Path, k: [u8; 32]) -> Got {
    ask(t, path, k, Class::VisibleThumbnail)
        .recv_timeout(LIMIT)
        .expect("no answer")
        .0
}

/// The pid of the helper of the only pool thread.
fn pid(p: &Pool<Slot>) -> Option<u32> {
    let (tx, rx) = mpsc::channel();
    p.submit_with(Class::VisibleThumbnail, move |h: &mut Slot| {
        let _ = tx.send(h.0.pid());
    });
    rx.recv_timeout(LIMIT).unwrap()
}

/// A JPEG of `w` x `h` with a trailer after its end marker, so each file has other bytes.
fn photo(w: u32, h: u32, seed: u32) -> Vec<u8> {
    let mut bytes = jpeg_of(&scene(w, h, seed % 2), 90, &Exif::default());
    bytes.extend_from_slice(&seed.to_be_bytes());
    bytes
}

/// A real helper makes the thumbnail: a JPEG within 512 px and the cap. The second request is a hit.
#[test]
fn a_real_helper_fills_the_cache() {
    let files = dir("real-files");
    let path = files.join("a.jpg");
    std::fs::write(&path, photo(1200, 900, 0)).unwrap();
    let p = pool(1);
    let t = Thumbs::open(&dir("real-cache"), thumbs::DEFAULT_CAP, p.clone()).unwrap();
    let got = get(&t, &path, key(1)).unwrap();
    assert!(got.jpeg.starts_with(&[0xff, 0xd8]), "not a JPEG");
    assert!(got.jpeg.len() as u64 <= thumbs::max_jpeg());
    let first = pid(&p).expect("a helper runs");
    assert_eq!(get(&t, &path, key(1)).unwrap(), got);
    assert_eq!(pid(&p), Some(first), "a hit does not use the helper");
}

/// A helper that dies between two requests: the next job fails at once, and the job after it gets a new helper.
/// The helper dies by SIGKILL, so it writes no core dump.
#[test]
fn a_killed_helper_fails_the_job_and_restarts() {
    let files = dir("kill-files");
    let path = files.join("a.jpg");
    std::fs::write(&path, photo(640, 480, 1)).unwrap();
    let p = pool(1);
    let t = Thumbs::open(&dir("kill-cache"), thumbs::DEFAULT_CAP, p.clone()).unwrap();
    get(&t, &path, key(1)).unwrap();
    let first = pid(&p).expect("a helper runs");
    let raw = rustix::process::Pid::from_raw(first as i32).unwrap();
    rustix::process::kill_process(raw, rustix::process::Signal::KILL).unwrap();
    let err = get(&t, &path, key(2)).unwrap_err();
    assert_eq!(err.kind, Kind::Crash, "{err}");
    assert_eq!(pid(&p), None, "the slot stopped the dead helper");
    get(&t, &path, key(3)).unwrap();
    let second = pid(&p).expect("a new helper runs");
    assert_ne!(second, first);
}

/// A signal that also goes to the app, for example Ctrl+C in a terminal, ends the helper: the job gets no failed mark,
/// so the next request of the same key goes to a helper again. Control: after a SIGKILL, the mark stops that request.
#[test]
fn a_helper_that_a_signal_ended_gives_no_mark() {
    let path = dir("signal-files").join("a.jpg");
    std::fs::write(&path, photo(64, 48, 1)).unwrap();
    let exe = std::env::current_exe().unwrap();
    for (i, n) in (0..).zip(["1", "2", "15", "9"]) {
        let log = Box::new(|| Box::new(|_: &[u8]| {}) as _);
        let args = ["--exact", "ended_helper", "--ignored", n];
        let slot = Slot(HelperProc::new(&exe, &args, Role::Image, log).unwrap());
        let p = Arc::new(Pool::with_helpers(vec![slot]).unwrap());
        let cache = dir(&format!("signal-cache-{n}"));
        let t = Thumbs::open(&cache, thumbs::DEFAULT_CAP, p).unwrap();
        let kinds = [(); 2].map(|()| get(&t, &path, key(i)).unwrap_err().kind);
        let want = match n {
            "9" => [Kind::Crash, Kind::Failed],
            _ => [Kind::Unavailable, Kind::Unavailable],
        };
        assert_eq!(kinds, want, "signal {n}");
    }
}

/// The helper of `a_helper_that_a_signal_ended_gives_no_mark`: it ends by the signal of its last argument.
#[test]
#[ignore = "a child process of a_helper_that_a_signal_ended_gives_no_mark"]
fn ended_helper() {
    use rustix::process::{Signal, getpid, kill_process};
    let n = std::env::args().next_back().unwrap().parse().unwrap();
    kill_process(getpid(), Signal::from_named_raw(n).unwrap()).unwrap();
    std::thread::sleep(LIMIT);
}

/// A crash in a pool job (`abort` in the helper, IT-ARC-011): the job gets an error, the next job of the same thread
/// gets a new helper.
#[cfg(feature = "it")]
#[test]
fn a_helper_crash_in_a_pool_job() {
    use vernicia_platform::channel::ChannelError;
    use vernicia_platform::helper::{DEADLINE, ProcError};
    let files = dir("crash-files");
    let path = files.join("a.jpg");
    std::fs::write(&path, photo(640, 480, 0)).unwrap();
    let p = Arc::new(Pool::with_helpers(vec![slot(&["--it-ping", "abort"])]).unwrap());
    let (tx, rx) = mpsc::channel();
    p.submit_with(Class::Import, move |h: &mut Slot| {
        let got = h.0.request(vernicia_proto::Op::Ping, &[], vec![], DEADLINE);
        let _ = tx.send(matches!(got, Err(ProcError::Channel(ChannelError::Closed))));
    });
    assert!(
        rx.recv_timeout(LIMIT).unwrap(),
        "the crash gives a closed channel"
    );
    let t = Thumbs::open(&dir("crash-cache"), thumbs::DEFAULT_CAP, p).unwrap();
    get(&t, &path, key(1)).unwrap();
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    sorted[((sorted.len() - 1) as f64 * p).round() as usize]
}

/// PERF-002, PERF-003 and the cache hit time with real sandboxed helpers on 1,000 JPEGs of 12 MP (4000 x 3000). The
/// files have no embedded preview, so each thumbnail needs the full decode: more work than the requirements ask for.
/// The limits: the first thumbnail in 2 s, and 20 thumbnails each second. They can fail on a machine with other load,
/// so the test is not in the gate. Run in release:
/// `cargo test --release -p vernicia-helper --test thumbs -- --ignored --nocapture`.
#[test]
#[ignore = "measurement; run in release"]
fn measure_thumbnail_times() {
    const COUNT: u32 = 1000;
    let files = dir("perf-files");
    let bodies = [photo(4000, 3000, 0), photo(4000, 3000, 1)];
    let paths: Vec<PathBuf> = (0..COUNT)
        .map(|i| {
            let mut b = bodies[(i % 2) as usize].clone();
            b.extend_from_slice(&i.to_be_bytes());
            let path = files.join(format!("{i:04}.jpg"));
            std::fs::write(&path, b).unwrap();
            path
        })
        .collect();
    let n = worker_count(system_cpus()).get();
    println!(
        "CPUs {}, N {n}, file size {} bytes",
        system_cpus(),
        bodies[0].len()
    );

    // PERF-002: a new file in an empty cache with cold helpers: the helper start, the decode and the store.
    let p = pool(n);
    let t = Thumbs::open(&dir("perf-cache"), thumbs::DEFAULT_CAP, p.clone()).unwrap();
    let start = Instant::now();
    let (r, at) = ask(&t, &paths[0], key(0), Class::VisibleThumbnail)
        .recv_timeout(LIMIT)
        .unwrap();
    r.unwrap();
    let first = at - start;
    println!("PERF-002 first thumbnail, cold helper: {first:?}");
    assert!(first <= Duration::from_secs(2), "PERF-002: {first:?}");
    let start = Instant::now();
    let (r, at) = ask(&t, &paths[1], key(1), Class::VisibleThumbnail)
        .recv_timeout(LIMIT)
        .unwrap();
    r.unwrap();
    println!("PERF-002 one thumbnail, warm helper: {:?}", at - start);

    // PERF-003: all other files at once through N helpers.
    let start = Instant::now();
    let waits: Vec<_> = (2..COUNT)
        .map(|i| ask(&t, &paths[i as usize], key(i), Class::Import))
        .collect();
    let mut last = start;
    for w in waits {
        let (r, at) = w.recv_timeout(LIMIT).unwrap();
        r.unwrap();
        last = last.max(at);
    }
    let secs = (last - start).as_secs_f64();
    let rate = f64::from(COUNT - 2) / secs;
    println!(
        "PERF-003 {} thumbnails in {secs:.2} s: {rate:.1} each second",
        COUNT - 2
    );
    assert!(rate >= 20.0, "PERF-003: {rate:.1} each second");

    // Cache hits: one request at a time, from the request to the callback.
    let mut hits: Vec<Duration> = (0..COUNT)
        .map(|i| {
            let start = Instant::now();
            let (r, at) = ask(&t, &paths[i as usize], key(i), Class::VisibleThumbnail)
                .recv_timeout(LIMIT)
                .unwrap();
            r.unwrap();
            at - start
        })
        .collect();
    hits.sort();
    println!(
        "cache hit: median {:?}, p99 {:?}, max {:?}",
        percentile(&hits, 0.5),
        percentile(&hits, 0.99),
        hits[hits.len() - 1]
    );
    drop(t);
    drop(p);
    std::fs::remove_dir_all(&files).unwrap();
}
