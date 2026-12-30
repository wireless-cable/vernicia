//! The thumbnail cache with a fake helper: hit and miss, dedupe, priority, crash and failed mark, eviction, the
//! corrupt and the foreign cache, the symlinked folder, the length check of cached bytes, crafted rows, a changed
//! source, callbacks that panic and two instances with one cache.

use std::fs::File;
use std::io::Read;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension};
use vernicia_core::pool::{Class, Pool};
use vernicia_core::thumbs::{
    self, Error, GenError, Generator, Kind, Place, Source, Thumb, Thumbs, max_jpeg,
};

/// A guard against a hang. No test waits for this time when the cache works.
const LIMIT: Duration = Duration::from_secs(30);

/// What the fake helper does on its next calls.
#[derive(Default)]
struct Script {
    /// The count of next calls that fail as a crash or a hang.
    crashes: usize,
    /// The count of next calls that get an `Err` reply.
    errors: usize,
    /// The count of next calls that fail because the helper did not start.
    unavailable: usize,
    /// The count of next calls that fail because the build has no HEVC decoder.
    no_heic: usize,
    /// Each call waits for one message on this gate.
    gate: Option<Arc<Mutex<mpsc::Receiver<()>>>>,
    /// The JPEG length of the next calls, else the file bytes.
    len: Option<usize>,
}

/// The shared state of the fake helpers of a pool.
#[derive(Default)]
struct Fake {
    calls: AtomicUsize,
    script: Mutex<Script>,
    /// The file bytes of each call, in call order.
    order: Mutex<Vec<Vec<u8>>>,
}

/// The fake helper: the thumbnail is the file content, the hash its first 8 bytes.
struct FakeHelper(Arc<Fake>);

impl Generator for FakeHelper {
    fn thumb(&mut self, file: BorrowedFd<'_>, edge: u32) -> Result<Thumb, GenError> {
        assert_eq!(edge, thumbs::THUMB_EDGE);
        let mut bytes = Vec::new();
        File::from(file.try_clone_to_owned().unwrap())
            .read_to_end(&mut bytes)
            .unwrap();
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        self.0.order.lock().unwrap().push(bytes.clone());
        // The wait does not hold the script lock: the test changes the script while a call waits.
        let gate = self.0.script.lock().unwrap().gate.clone();
        if let Some(g) = gate {
            let _ = g.lock().unwrap().recv_timeout(LIMIT);
        }
        let (crash, error, unavailable, no_heic, len) = {
            let mut s = self.0.script.lock().unwrap();
            let crash = s.crashes > 0;
            s.crashes = s.crashes.saturating_sub(1);
            let error = !crash && s.errors > 0;
            s.errors -= usize::from(error);
            let unavailable = !crash && !error && s.unavailable > 0;
            s.unavailable -= usize::from(unavailable);
            let no_heic = !crash && !error && !unavailable && s.no_heic > 0;
            s.no_heic -= usize::from(no_heic);
            (crash, error, unavailable, no_heic, s.len)
        };
        if crash {
            return Err(GenError::Crash("helper crashed (fake)".into()));
        }
        if error {
            return Err(GenError::File("an Err reply (fake)".into()));
        }
        if unavailable {
            return Err(GenError::Unavailable("helper did not start (fake)".into()));
        }
        if no_heic {
            return Err(GenError::NoHeic);
        }
        let jpeg = len.map_or(bytes.clone(), |n| vec![0xab; n]);
        let mut phash = [0; 8];
        phash[..bytes.len().min(8)].copy_from_slice(&bytes[..bytes.len().min(8)]);
        Ok(Thumb { jpeg, phash })
    }
}

/// An empty folder for one test below the target folder, never `~/.cache`.
fn dir(name: &str) -> PathBuf {
    let d = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("thumbs")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// The place of a library at the path `path`, with one id for all.
fn place(path: &str) -> Place {
    Place::new(Path::new(path), &[7; 16])
}

struct Setup {
    fake: Arc<Fake>,
    pool: Arc<Pool<FakeHelper>>,
    files: PathBuf,
}

fn setup(name: &str, threads: usize) -> Setup {
    let fake = Arc::new(Fake::default());
    let helpers = (0..threads).map(|_| FakeHelper(fake.clone())).collect();
    Setup {
        fake,
        pool: Arc::new(Pool::with_helpers(helpers).unwrap()),
        files: dir(&format!("{name}-files")),
    }
}

impl Setup {
    fn open(&self, root: &Path, cap: u64) -> Thumbs {
        let t = Thumbs::open(root, cap, self.pool.clone()).expect("open cache");
        t.set_place(place("a"));
        t
    }

    /// A file with `content`, and its key. The key is not a real sha256: the cache takes it as given.
    fn file(&self, content: &[u8]) -> (Source, [u8; 32]) {
        let mut key = [0; 32];
        key[..content.len().min(32)].copy_from_slice(&content[..content.len().min(32)]);
        let name = format!(
            "f{}",
            content
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<String>()
        );
        let path = self.files.join(&name[..name.len().min(129)]);
        // Written once: a second write would truncate the file under a running job.
        if !path.exists() {
            std::fs::write(&path, content).unwrap();
        }
        (source(&path), key)
    }

    fn calls(&self) -> usize {
        self.fake.calls.load(Ordering::SeqCst)
    }
}

/// A path source with the size and the modification time of the file now.
fn source(path: &Path) -> Source {
    let st = std::fs::metadata(path).unwrap();
    Source::Path {
        path: path.to_owned(),
        size: st.len(),
        mtime_ns: st.mtime() * 1_000_000_000 + st.mtime_nsec(),
    }
}

type Got = Result<Arc<Thumb>, Error>;

/// Sends a request and returns the receiver of its result.
fn ask(t: &Thumbs, (source, key): (Source, [u8; 32]), class: Class) -> mpsc::Receiver<Got> {
    let (tx, rx) = mpsc::channel();
    t.request(key, source, class, move |r| {
        let _ = tx.send(r);
    });
    rx
}

fn get(t: &Thumbs, s: &Setup, content: &[u8]) -> Got {
    ask(t, s.file(content), Class::VisibleThumbnail)
        .recv_timeout(LIMIT)
        .expect("no answer")
}

#[test]
fn miss_then_hit_and_hit_after_reopen() {
    let s = setup("hit", 1);
    let root = dir("hit-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    let a = get(&t, &s, b"photo a").unwrap();
    assert_eq!(a.jpeg, b"photo a");
    assert_eq!(&a.phash, b"photo a\0");
    assert_eq!(s.calls(), 1, "a miss asks the helper");
    assert_eq!(get(&t, &s, b"photo a").unwrap(), a);
    assert_eq!(s.calls(), 1, "a hit does not ask the helper");
    // Control: another key is a miss.
    get(&t, &s, b"photo b").unwrap();
    assert_eq!(s.calls(), 2);
    drop(t);
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, b"photo a").unwrap(), a);
    assert_eq!(s.calls(), 2, "the cache file keeps the thumbnail");
}

#[test]
fn folder_0700_and_file_0600() {
    let s = setup("modes", 1);
    let root = dir("modes-cache");
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"x").unwrap();
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&root), 0o700);
    assert_eq!(mode(&root.join("thumbs.db")), 0o600);
}

/// Equal keys in flight give one helper call and one answer for each request. Control: two keys give two calls.
#[test]
fn equal_keys_in_flight_make_one_job() {
    let s = setup("dedupe", 1);
    let t = s.open(&dir("dedupe-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let waits: Vec<_> = (0..5)
        .map(|_| ask(&t, s.file(b"same"), Class::VisibleThumbnail))
        .collect();
    let other = ask(&t, s.file(b"other"), Class::VisibleThumbnail);
    // UI-008: the count has the jobs, and no hit.
    sync(&t, &s);
    assert_eq!(t.count().get(), Some((0, Some(2))));
    for _ in 0..2 {
        gate.send(()).unwrap();
    }
    for w in waits {
        assert_eq!(w.recv_timeout(LIMIT).unwrap().unwrap().jpeg, b"same");
    }
    assert_eq!(other.recv_timeout(LIMIT).unwrap().unwrap().jpeg, b"other");
    assert_eq!(s.calls(), 3, "warm, same and other");
    sync(&t, &s);
    assert_eq!(t.count().get(), None);
}

/// Waits until the cache thread handled each earlier message: a hit of the key `warm` is answered on that thread
/// in message order.
fn sync(t: &Thumbs, s: &Setup) {
    get(t, s, b"warm").unwrap();
}

/// Puts `warm` into the cache, then makes each helper call wait for one gate message. Returns the gate.
fn gated(t: &Thumbs, s: &Setup) -> mpsc::Sender<()> {
    get(t, s, b"warm").unwrap();
    let (gate, rx) = mpsc::channel();
    s.fake.script.lock().unwrap().gate = Some(Arc::new(Mutex::new(rx)));
    gate
}

/// Waits until the helper got `n` calls, at most `LIMIT`.
fn wait_calls(s: &Setup, n: usize) {
    let end = Instant::now() + LIMIT;
    while s.calls() < n {
        assert!(
            Instant::now() < end,
            "the helper got {} calls, not {n}",
            s.calls()
        );
        std::thread::yield_now();
    }
}

/// A visible thumbnail overtakes the queued jobs of lower classes.
#[test]
fn visible_thumbnail_overtakes_lower_classes() {
    let s = setup("priority", 1);
    let t = s.open(&dir("priority-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let first = ask(&t, s.file(b"running"), Class::Ai);
    // The first job holds the only helper, so the next jobs queue.
    wait_calls(&s, 2);
    let waits = [
        ask(&t, s.file(b"ai"), Class::Ai),
        ask(&t, s.file(b"preload"), Class::Preload),
        ask(&t, s.file(b"import"), Class::Import),
        ask(&t, s.file(b"visible"), Class::VisibleThumbnail),
    ];
    sync(&t, &s);
    for _ in 0..5 {
        gate.send(()).unwrap();
    }
    first.recv_timeout(LIMIT).unwrap().unwrap();
    for w in waits {
        w.recv_timeout(LIMIT).unwrap().unwrap();
    }
    let order = s.fake.order.lock().unwrap().clone();
    assert_eq!(
        order,
        [
            &b"warm"[..],
            b"running",
            b"visible",
            b"import",
            b"preload",
            b"ai"
        ]
    );
}

/// A crash of the helper fails that request at once, and the next key works.
#[test]
fn helper_crash_fails_the_request_cleanly() {
    let s = setup("crash", 1);
    s.fake.script.lock().unwrap().crashes = 1;
    let t = s.open(&dir("crash-cache"), thumbs::DEFAULT_CAP);
    let err = get(&t, &s, b"crash").unwrap_err();
    assert_eq!(err.kind, Kind::Crash, "{err}");
    assert_eq!(get(&t, &s, b"next").unwrap().jpeg, b"next");
    assert_eq!(s.calls(), 2);
}

/// A key that got an `Err` reply gets a failed mark: three requests give one helper call, also after a new open.
/// The mark of another generator version does not apply. Control: a helper that did not start gives no mark.
#[test]
fn a_failed_key_asks_the_helper_once() {
    let s = setup("failed", 1);
    let root = dir("failed-cache");
    s.fake.script.lock().unwrap().errors = 1;
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, b"bad").unwrap_err().kind, Kind::Helper);
    for _ in 0..2 {
        assert_eq!(get(&t, &s, b"bad").unwrap_err().kind, Kind::Failed);
    }
    assert_eq!(
        s.calls(),
        1,
        "the failed mark keeps the file from the helper"
    );
    drop(t);
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, b"bad").unwrap_err().kind, Kind::Failed);
    assert_eq!(s.calls(), 1, "the mark is in the cache file");
    drop(t);
    // The mark that an older generator wrote.
    Connection::open(root.join("thumbs.db"))
        .unwrap()
        .execute("UPDATE failed SET gen = 'e0-512px-p0'", [])
        .unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, b"bad").unwrap().jpeg, b"bad");
    assert_eq!(s.calls(), 2, "a new generator version tries again");

    s.fake.script.lock().unwrap().unavailable = 1;
    assert_eq!(get(&t, &s, b"busy").unwrap_err().kind, Kind::Unavailable);
    assert_eq!(get(&t, &s, b"busy").unwrap().jpeg, b"busy");
    assert_eq!(s.calls(), 4, "control: no mark when the helper did not run");
}

/// MED-020: a HEIC photo in a build without the HEVC decoder gets no failed mark. The next request asks the helper again,
/// also after a new open, so a build with the decoder shows the photo.
#[test]
fn a_photo_with_no_decoder_gets_no_failed_mark() {
    let s = setup("no-heic", 1);
    let root = dir("no-heic-cache");
    s.fake.script.lock().unwrap().no_heic = 2;
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    for calls in 1..=2 {
        assert_eq!(get(&t, &s, b"heic").unwrap_err().kind, Kind::NoHeic);
        assert_eq!(s.calls(), calls);
    }
    drop(t);
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, b"heic").unwrap().jpeg, b"heic");
    assert_eq!(s.calls(), 3);
}

#[test]
fn a_missing_file_fails_the_request() {
    let s = setup("missing", 1);
    let t = s.open(&dir("missing-cache"), thumbs::DEFAULT_CAP);
    let got = ask(
        &t,
        (
            Source::Path {
                path: s.files.join("absent"),
                size: 0,
                mtime_ns: 0,
            },
            [7; 32],
        ),
        Class::Import,
    )
    .recv_timeout(LIMIT)
    .unwrap();
    assert_eq!(got.unwrap_err().kind, Kind::Source);
    assert_eq!(s.calls(), 0);
}

/// The helper gives a JPEG above the cap: the request fails, nothing is stored, and the key gets a failed mark.
/// Control: the cap itself passes.
#[test]
fn a_helper_jpeg_above_the_cap_is_refused() {
    let s = setup("helper-cap", 1);
    let t = s.open(&dir("helper-cap-cache"), thumbs::DEFAULT_CAP);
    s.fake.script.lock().unwrap().len = Some(max_jpeg() as usize + 1);
    assert_eq!(get(&t, &s, b"big").unwrap_err().kind, Kind::TooLarge);
    assert_eq!(get(&t, &s, b"big").unwrap_err().kind, Kind::Failed);
    s.fake.script.lock().unwrap().len = Some(max_jpeg() as usize);
    assert_eq!(get(&t, &s, b"cap").unwrap().jpeg.len() as u64, max_jpeg());
    get(&t, &s, b"cap").unwrap();
    assert_eq!(
        s.calls(),
        2,
        "the refused JPEG was not stored, the JPEG of the cap was"
    );
}

/// The cache holds JPEG bytes up to the cap. The least recently used row goes first, and a hit counts as a use.
#[test]
fn eviction_removes_the_least_recently_used() {
    let s = setup("evict", 1);
    let t = s.open(&dir("evict-cache"), 3 * 100);
    let content = |c: u8| vec![c; 100];
    for c in *b"abc" {
        get(&t, &s, &content(c)).unwrap();
    }
    assert_eq!(s.calls(), 3);
    // `a` is now newer than `b`.
    get(&t, &s, &content(b'a')).unwrap();
    assert_eq!(s.calls(), 3);
    get(&t, &s, &content(b'd')).unwrap();
    assert_eq!(s.calls(), 4);
    for c in *b"acd" {
        get(&t, &s, &content(c)).unwrap();
    }
    assert_eq!(s.calls(), 4, "a, c and d stay");
    get(&t, &s, &content(b'b')).unwrap();
    assert_eq!(s.calls(), 5, "b went first");
}

/// Waits until the `thumb` table of the cache has `n` rows. The eviction after the open runs in batches on the cache
/// thread. `LIMIT` applies to the time with no change: the time of all batches depends on the load of the computer.
fn wait_rows(root: &Path, n: i64) {
    let c = Connection::open(root.join("thumbs.db")).unwrap();
    let (mut last, mut end) = (-1, Instant::now() + LIMIT);
    loop {
        let rows: i64 = c
            .query_row("SELECT count(*) FROM thumb", [], |r| r.get(0))
            .unwrap();
        if rows == n {
            return;
        }
        if rows != last {
            (last, end) = (rows, Instant::now() + LIMIT);
        }
        assert!(Instant::now() < end, "the cache has {rows} rows, not {n}");
        // A count reads the full table: a loop with no rest slows the eviction.
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A smaller cap at the open evicts after the open.
#[test]
fn a_smaller_cap_evicts_at_open() {
    let s = setup("evict-open", 1);
    let root = dir("evict-open-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    for c in *b"abc" {
        get(&t, &s, &[c; 100]).unwrap();
    }
    drop(t);
    let t = s.open(&root, 100);
    wait_rows(&root, 1);
    get(&t, &s, &[b'c'; 100]).unwrap();
    assert_eq!(s.calls(), 3, "the newest stays");
    get(&t, &s, &[b'a'; 100]).unwrap();
    assert_eq!(s.calls(), 4, "the oldest went");
}

/// Garbage at `thumbs.db` and a database of another program: the open deletes the file and makes a new cache.
#[test]
fn a_corrupt_or_foreign_cache_is_made_again() {
    let s = setup("corrupt", 1);
    let root = dir("corrupt-cache");
    let db = root.join("thumbs.db");
    std::fs::write(&db, vec![0x5a; 8192]).unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"one").unwrap();
    drop(t);
    assert!(
        std::fs::read(&db)
            .unwrap()
            .starts_with(b"SQLite format 3\0")
    );

    let foreign = Connection::open(&db).unwrap();
    foreign
        .execute_batch("PRAGMA application_id = 1; CREATE TABLE other(x);")
        .unwrap();
    drop(foreign);
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"one").unwrap();
    assert_eq!(s.calls(), 2, "the old rows are gone");
    drop(t);
    let names: Vec<String> = Connection::open(&db)
        .unwrap()
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' ORDER BY name")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(names, ["failed", "meta", "thumb"]);
}

/// A symlink at `thumbs.db` is deleted, not followed. Its target, an empty file that SQLite would take as a new
/// database, stays empty.
#[test]
fn a_symlink_at_the_cache_file_is_not_followed() {
    let s = setup("file-link", 1);
    let root = dir("file-link-cache");
    let victim = s.files.join("victim");
    std::fs::write(&victim, b"").unwrap();
    std::os::unix::fs::symlink(&victim, root.join("thumbs.db")).unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"x").unwrap();
    drop(t);
    assert_eq!(std::fs::read(&victim).unwrap(), b"");
    assert!(
        !std::fs::symlink_metadata(root.join("thumbs.db"))
            .unwrap()
            .is_symlink()
    );
}

/// A symlink as the cache folder is refused, and nothing is made in its target. Control: the target folder itself
/// opens.
#[test]
fn a_symlinked_cache_folder_is_refused() {
    let s = setup("dir-link", 1);
    let real = dir("dir-link-real");
    let link = dir("dir-link").join("cache");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let err = Thumbs::open(&link, thumbs::DEFAULT_CAP, s.pool.clone())
        .err()
        .expect("a symlinked folder opened");
    assert_eq!(err.kind, Kind::Unsafe, "{err}");
    assert_eq!(std::fs::read_dir(&real).unwrap().count(), 0);
    s.open(&real, thumbs::DEFAULT_CAP);
}

/// Cached bytes get the length check of a helper reply. A row above the cap is a miss, and the helper makes the
/// thumbnail again. Control: a row of exactly the cap is a hit.
#[test]
fn a_cached_jpeg_above_the_cap_is_refused() {
    let s = setup("cache-cap", 1);
    let root = dir("cache-cap-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"edit me").unwrap();
    drop(t);
    let set_len = |n: u64| {
        Connection::open(root.join("thumbs.db"))
            .unwrap()
            .execute("UPDATE thumb SET jpeg = zeroblob(?1)", [n as i64])
            .unwrap();
    };
    set_len(max_jpeg());
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(
        get(&t, &s, b"edit me").unwrap().jpeg.len() as u64,
        max_jpeg()
    );
    assert_eq!(s.calls(), 1, "control: the cap is a hit");
    drop(t);
    set_len(max_jpeg() + 1);
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, b"edit me").unwrap().jpeg, b"edit me");
    assert_eq!(s.calls(), 2, "the oversized row is a miss");
}

/// A cancel of the only request of a queued job removes the job.
#[test]
fn cancel_removes_a_queued_job() {
    let s = setup("cancel", 1);
    let t = s.open(&dir("cancel-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let first = ask(&t, s.file(b"first"), Class::Import);
    wait_calls(&s, 2);
    let (source, key) = s.file(b"cancelled");
    let h = t.request(key, source, Class::Import, |_| {});
    h.cancel();
    let last = ask(&t, s.file(b"last"), Class::Ai);
    sync(&t, &s);
    gate.send(()).unwrap();
    gate.send(()).unwrap();
    first.recv_timeout(LIMIT).unwrap().unwrap();
    last.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(
        s.fake.order.lock().unwrap().clone(),
        [&b"warm"[..], b"first", b"last"]
    );
}

/// An open of the caller that hangs holds no thumbnail of another file. An open that fails or panics gives an answer. The answer of an
/// open that a cancel does not reach goes nowhere, and the next request for the key works.
#[test]
fn a_hung_open_of_the_caller_stops_no_thumbnail() {
    let s = setup("hung-open", 1);
    let t = s.open(&dir("hung-open-cache"), thumbs::DEFAULT_CAP);
    let (file, key) = s.file(b"hung");
    let Source::Path { path, .. } = file else {
        panic!("no path")
    };
    let open = |f: Box<dyn FnOnce() + Send>| {
        let path = path.clone();
        let open = move || {
            f();
            Ok(File::open(path).unwrap())
        };
        Source::Open(Box::new(open))
    };
    let (started, starts) = mpsc::channel();
    let (gate, wait) = mpsc::channel::<()>();
    let hung = open(Box::new(move || {
        started.send(()).unwrap();
        let _ = wait.recv();
    }));
    let (tx, rx) = mpsc::channel();
    let hung = t.request(key, hung, Class::VisibleThumbnail, move |r| {
        let _ = tx.send(r.is_ok());
    });
    starts.recv_timeout(LIMIT).unwrap();
    let other = ask(&t, s.file(b"other"), Class::VisibleThumbnail);
    let other = other.recv_timeout(Duration::from_secs(5));
    hung.cancel();
    sync(&t, &s);
    let _ = gate.send(());
    assert_eq!(
        other.expect("the hung open holds it").unwrap().jpeg,
        b"other"
    );
    let next = ask(&t, (open(Box::new(|| {})), key), Class::VisibleThumbnail);
    assert_eq!(next.recv_timeout(LIMIT).unwrap().unwrap().jpeg, b"hung");
    assert!(rx.try_recv().is_err(), "an answer to a cancelled request");

    let no = || vernicia_core::db::Error::new(vernicia_core::db::Kind::Io, "no drive");
    let fails: thumbs::OpenFile = Box::new(move || Err(no()));
    let panics: thumbs::OpenFile = Box::new(|| panic!("the open panics (test)"));
    for (i, open, kind) in [(1, fails, Kind::Source), (2, panics, Kind::Unavailable)] {
        let r = ask(&t, (Source::Open(open), [i; 32]), Class::VisibleThumbnail);
        assert_eq!(r.recv_timeout(LIMIT).unwrap().unwrap_err().kind, kind);
    }
}

/// A request that is cancelled before the cache thread takes it costs no read and gets no answer, also when its
/// thumbnail is in the cache. Else a fast scroll makes a queue of old requests, and each answer comes too late.
#[test]
fn a_cancelled_hit_gets_no_answer() {
    let s = setup("cancel-hit", 1);
    let t = s.open(&dir("cancel-hit-cache"), thumbs::DEFAULT_CAP);
    get(&t, &s, b"warm").unwrap();
    // The cache thread waits in this callback.
    let (gate, wait) = mpsc::channel::<()>();
    let (source, key) = s.file(b"warm");
    t.request(key, source, Class::VisibleThumbnail, move |_| {
        let _ = wait.recv_timeout(LIMIT);
    });
    let (tx, rx) = mpsc::channel();
    let ask = |tx: mpsc::Sender<bool>| {
        let (source, key) = s.file(b"warm");
        t.request(key, source, Class::VisibleThumbnail, move |r| {
            let _ = tx.send(r.is_ok());
        })
    };
    ask(tx.clone()).cancel();
    gate.send(()).unwrap();
    sync(&t, &s);
    assert!(rx.try_recv().is_err(), "an answer to a cancelled request");
    // Control: the same request with no cancel gets its answer.
    ask(tx);
    sync(&t, &s);
    assert_eq!(rx.try_recv(), Ok(true));
}

/// The drop of the cache answers each waiting request with `Closed`, also the request of a running job.
#[test]
fn close_answers_the_waiting_requests() {
    let s = setup("close", 1);
    let t = s.open(&dir("close-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let first = ask(&t, s.file(b"running"), Class::Import);
    wait_calls(&s, 2);
    let queued = ask(&t, s.file(b"queued"), Class::Import);
    drop(t);
    gate.send(()).unwrap();
    let got = [first, queued].map(|r| r.recv_timeout(LIMIT).unwrap());
    assert!(
        got.iter()
            .all(|r| matches!(r, Err(e) if e.kind == Kind::Closed)),
        "{got:?}"
    );
}

/// A callback that panics on a hit, on a miss and in the drop of a cancelled request does not stop the cache
/// thread: the next key gets its answer.
#[test]
fn a_panicking_callback_keeps_the_cache_thread() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("drop of a cancelled callback (test)");
        }
    }
    let s = setup("panic-cb", 1);
    let t = s.open(&dir("panic-cb-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let (source, key) = s.file(b"warm");
    t.request(key, source, Class::VisibleThumbnail, |_| {
        panic!("hit callback (test)")
    });
    let first = ask(&t, s.file(b"running"), Class::Import);
    wait_calls(&s, 2);
    let (source, key) = s.file(b"cancelled");
    let bomb = PanicOnDrop;
    let h = t.request(key, source, Class::Import, move |_| {
        let _keep = &bomb;
    });
    h.cancel();
    let (source, key) = s.file(b"miss");
    t.request(key, source, Class::VisibleThumbnail, |_| {
        panic!("miss callback (test)")
    });
    sync(&t, &s);
    gate.send(()).unwrap();
    gate.send(()).unwrap();
    first.recv_timeout(LIMIT).unwrap().unwrap();
    wait_calls(&s, 3);
    s.fake.script.lock().unwrap().gate = None;
    assert_eq!(get(&t, &s, b"after").unwrap().jpeg, b"after");
}

/// A visible request for a key that waits in the queue as an import raises the job: it runs before the other
/// imports. One helper call serves both requests.
#[test]
fn a_visible_request_raises_a_queued_import() {
    let s = setup("raise", 1);
    let t = s.open(&dir("raise-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let first = ask(&t, s.file(b"running"), Class::Import);
    wait_calls(&s, 2);
    let names: Vec<Vec<u8>> = (0..40)
        .map(|i| format!("import {i}").into_bytes())
        .collect();
    let imports: Vec<_> = names
        .iter()
        .map(|n| ask(&t, s.file(n), Class::Import))
        .collect();
    let visible = ask(&t, s.file(&names[39]), Class::VisibleThumbnail);
    sync(&t, &s);
    for _ in 0..41 {
        gate.send(()).unwrap();
    }
    first.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(
        visible.recv_timeout(LIMIT).unwrap().unwrap().jpeg,
        names[39]
    );
    for (w, n) in imports.iter().zip(&names) {
        assert_eq!(&w.recv_timeout(LIMIT).unwrap().unwrap().jpeg, n);
    }
    let order = s.fake.order.lock().unwrap().clone();
    assert_eq!(order.len(), 42, "one call for each key");
    assert_eq!(order[2], names[39], "the raised job runs first");
    assert_eq!(order[3], names[0], "control: then the imports in order");
}

/// A cancel of one of two requests for a queued key keeps the job: the other request gets its answer.
#[test]
fn cancel_of_one_waiter_keeps_the_other() {
    let s = setup("cancel-one", 1);
    let t = s.open(&dir("cancel-one-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let first = ask(&t, s.file(b"running"), Class::Import);
    wait_calls(&s, 2);
    let (tx, cancelled) = mpsc::channel();
    let (source, key) = s.file(b"shared");
    let h = t.request(key, source, Class::Import, move |r| {
        let _ = tx.send(r);
    });
    let kept = ask(&t, s.file(b"shared"), Class::Import);
    h.cancel();
    sync(&t, &s);
    gate.send(()).unwrap();
    gate.send(()).unwrap();
    first.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(kept.recv_timeout(LIMIT).unwrap().unwrap().jpeg, b"shared");
    assert!(
        cancelled.recv_timeout(LIMIT).is_err(),
        "the cancelled callback never runs"
    );
    assert_eq!(s.calls(), 3);
}

/// After a cancel removed the queued job, a new request for the same key gets a new job and its answer.
#[test]
fn cancel_then_a_new_request_for_the_same_key() {
    let s = setup("cancel-again", 1);
    let t = s.open(&dir("cancel-again-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let first = ask(&t, s.file(b"running"), Class::Import);
    wait_calls(&s, 2);
    let (source, key) = s.file(b"again");
    t.request(key, source, Class::Import, |_| {}).cancel();
    let again = ask(&t, s.file(b"again"), Class::Import);
    sync(&t, &s);
    gate.send(()).unwrap();
    gate.send(()).unwrap();
    first.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(again.recv_timeout(LIMIT).unwrap().unwrap().jpeg, b"again");
    assert_eq!(
        s.fake.order.lock().unwrap().clone(),
        [&b"warm"[..], b"running", b"again"]
    );
}

/// A path source with another size or modification time than the request gives fails with `Stale`, without the
/// helper and without a store. A FIFO is not a regular file. Control: the right values give the thumbnail.
#[test]
fn a_changed_source_is_stale() {
    let s = setup("stale", 1);
    let t = s.open(&dir("stale-cache"), thumbs::DEFAULT_CAP);
    let (good, key) = s.file(b"photo");
    let Source::Path {
        path,
        size,
        mtime_ns,
    } = good
    else {
        unreachable!()
    };
    for (size, mtime_ns) in [(size + 1, mtime_ns), (size, mtime_ns + 1)] {
        let src = Source::Path {
            path: path.clone(),
            size,
            mtime_ns,
        };
        let got = ask(&t, (src, key), Class::VisibleThumbnail)
            .recv_timeout(LIMIT)
            .unwrap();
        assert_eq!(got.unwrap_err().kind, Kind::Stale);
    }
    let fifo = s.files.join("fifo");
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &fifo,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        0,
    )
    .unwrap();
    let got = ask(&t, (source(&fifo), [9; 32]), Class::VisibleThumbnail)
        .recv_timeout(LIMIT)
        .unwrap();
    assert_eq!(got.unwrap_err().kind, Kind::Source);
    assert_eq!(s.calls(), 0, "no helper call");
    assert_eq!(get(&t, &s, b"photo").unwrap().jpeg, b"photo");
    assert_eq!(s.calls(), 1, "control: nothing was stored before");
}

/// The page of the `thumb` table on the disk, after a checkpoint by another connection.
fn damage_thumb_page(db: &Path) {
    let other = Connection::open(db).unwrap();
    other
        .execute_batch("UPDATE thumb SET used = used; PRAGMA wal_checkpoint(TRUNCATE);")
        .unwrap();
    let (root, size): (i64, i64) = other
        .query_row(
            "SELECT rootpage, (SELECT page_size FROM pragma_page_size) FROM sqlite_schema WHERE name = 'thumb'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    drop(other);
    let f = std::fs::OpenOptions::new().write(true).open(db).unwrap();
    std::os::unix::fs::FileExt::write_all_at(
        &f,
        &vec![0xff; size as usize],
        ((root - 1) * size) as u64,
    )
    .unwrap();
}

/// Damage of the file during use: the next request finds it, the cache is made again, and the request gets its
/// thumbnail from the helper. Then it is a hit.
#[test]
fn damage_during_use_makes_the_cache_again() {
    let s = setup("damage-use", 1);
    let root = dir("damage-use-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"a").unwrap();
    damage_thumb_page(&root.join("thumbs.db"));
    assert_eq!(get(&t, &s, b"a").unwrap().jpeg, b"a");
    assert_eq!(s.calls(), 2, "the damaged row is gone");
    get(&t, &s, b"a").unwrap();
    assert_eq!(s.calls(), 2, "the new cache keeps the thumbnail");
}

/// Damage in the table page of a closed cache, with a good header and schema: the first query of the open finds
/// it, and the open makes the cache again.
#[test]
fn damage_at_the_open_makes_the_cache_again() {
    let s = setup("damage-open", 1);
    let root = dir("damage-open-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"a").unwrap();
    drop(t);
    damage_thumb_page(&root.join("thumbs.db"));
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, b"a").unwrap().jpeg, b"a");
    get(&t, &s, b"a").unwrap();
    assert_eq!(s.calls(), 2, "one new helper call, then a hit");
}

/// A rebuild that fails (the cache folder is read-only, so the files cannot be deleted) leaves the cache off, and
/// each request still gets an answer. When the folder is writable again, the next request opens the cache again.
/// The open reads no page of the `thumb` table, so the write of that request finds the damage and makes the cache
/// again. Then the cache works. Root writes into a read-only folder, so the test does nothing as root.
#[test]
fn a_failed_rebuild_is_tried_again() {
    if rustix::process::geteuid().is_root() {
        eprintln!("skipped: root writes into a read-only folder");
        return;
    }
    /// Makes the folder writable again, also when the test fails.
    struct Writable<'a>(&'a Path);
    impl Drop for Writable<'_> {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o700));
        }
    }
    let s = setup("rebuild-again", 1);
    let root = dir("rebuild-again-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"a").unwrap();
    damage_thumb_page(&root.join("thumbs.db"));
    let writable = Writable(&root);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o500)).unwrap();
    assert_eq!(get(&t, &s, b"a").unwrap().jpeg, b"a");
    assert_eq!(get(&t, &s, b"a").unwrap().jpeg, b"a");
    assert_eq!(s.calls(), 3, "no cache while the folder is read-only");
    drop(writable);
    get(&t, &s, b"b").unwrap();
    get(&t, &s, b"b").unwrap();
    get(&t, &s, b"b").unwrap();
    assert_eq!(s.calls(), 5, "the cache works again");
}

/// Changes the `thumb` table of a closed cache with a loose schema, so that `sql` can write a value that the
/// STRICT table refuses. Then the schema text is the real text again.
fn craft(db: &Path, sql: &str) {
    let c = Connection::open(db).unwrap();
    let strict: String = c
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'thumb'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let loose = strict.replace(" STRICT", "").replace(" NOT NULL", "");
    assert_ne!(loose, strict);
    let set = |c: &Connection, text: &str| {
        c.execute_batch("PRAGMA writable_schema = ON;").unwrap();
        c.execute(
            "UPDATE sqlite_schema SET sql = ?1 WHERE name = 'thumb'",
            [text],
        )
        .unwrap();
    };
    set(&c, &loose);
    drop(c);
    let c = Connection::open(db).unwrap();
    c.execute_batch(sql).unwrap();
    set(&c, &strict);
    drop(c);
    let c = Connection::open(db).unwrap();
    c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
}

/// A row with no JPEG is deleted and is a miss; the new thumbnail is then a hit. A `used` value that is not an
/// integer makes the cache again.
#[test]
fn crafted_rows() {
    let s = setup("crafted", 1);
    let root = dir("crafted-cache");
    let db = root.join("thumbs.db");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"null").unwrap();
    get(&t, &s, b"keep").unwrap();
    drop(t);
    craft(
        &db,
        "UPDATE thumb SET jpeg = NULL WHERE jpeg = CAST('null' AS BLOB);",
    );
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, b"null").unwrap().jpeg, b"null");
    assert_eq!(get(&t, &s, b"null").unwrap().jpeg, b"null");
    assert_eq!(s.calls(), 3, "one new helper call, then a hit");
    get(&t, &s, b"keep").unwrap();
    assert_eq!(s.calls(), 3, "control: the other row stays");
    drop(t);
    craft(
        &db,
        "UPDATE thumb SET used = 'zz' WHERE jpeg = CAST('keep' AS BLOB);",
    );
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"null").unwrap();
    assert_eq!(s.calls(), 4, "the cache was made again");
}

/// `used` values up to 2^62 stay, and the LRU order holds. A value above 2^62 comes only from another program: the
/// open makes the cache again, so the clock cannot overflow.
#[test]
fn used_at_the_end_of_the_clock() {
    let s = setup("used-max", 1);
    let root = dir("used-max-cache");
    let t = s.open(&root, 2 * 100);
    get(&t, &s, &[b'a'; 100]).unwrap();
    get(&t, &s, &[b'b'; 100]).unwrap();
    drop(t);
    let set_used = |a: i64, b: i64| {
        Connection::open(root.join("thumbs.db"))
            .unwrap()
            .execute_batch(&format!(
                "UPDATE thumb SET used = {a} WHERE substr(jpeg, 1, 1) = CAST('a' AS BLOB);
                 UPDATE thumb SET used = {b} WHERE substr(jpeg, 1, 1) = CAST('b' AS BLOB);"
            ))
            .unwrap();
    };
    set_used((1 << 62) - 1, 1 << 62);
    let t = s.open(&root, 2 * 100);
    get(&t, &s, &[b'b'; 100]).unwrap();
    get(&t, &s, &[b'a'; 100]).unwrap();
    assert_eq!(s.calls(), 2, "both rows are hits");
    get(&t, &s, &[b'c'; 100]).unwrap();
    assert_eq!(s.calls(), 3);
    get(&t, &s, &[b'a'; 100]).unwrap();
    get(&t, &s, &[b'c'; 100]).unwrap();
    assert_eq!(s.calls(), 3, "a and c stay");
    get(&t, &s, &[b'b'; 100]).unwrap();
    assert_eq!(s.calls(), 4, "b was the least recently used");
    drop(t);
    set_used(i64::MAX - 1, i64::MAX);
    let t = s.open(&root, 2 * 100);
    get(&t, &s, &[b'b'; 100]).unwrap();
    assert_eq!(s.calls(), 5, "the cache was made again");
}

/// Another program adds a trigger while the cache is open. The trigger does not run: the stored bytes are the
/// bytes of the helper.
#[test]
fn a_trigger_of_another_program_does_not_run() {
    let s = setup("trigger", 1);
    let root = dir("trigger-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"a").unwrap();
    Connection::open(root.join("thumbs.db"))
        .unwrap()
        .execute_batch(
            "CREATE TRIGGER t AFTER INSERT ON thumb BEGIN UPDATE thumb SET jpeg = CAST('trigger' AS BLOB); END;",
        )
        .unwrap();
    get(&t, &s, b"b").unwrap();
    assert_eq!(get(&t, &s, b"b").unwrap().jpeg, b"b");
    assert_eq!(get(&t, &s, b"a").unwrap().jpeg, b"a");
    assert_eq!(s.calls(), 2);
}

/// A non-empty `-journal` next to the cache: SQLite would roll it back into the database, so the open makes the
/// cache again. Control: without the journal the row is a hit.
#[test]
fn a_journal_next_to_the_cache_makes_it_again() {
    let s = setup("journal", 1);
    let root = dir("journal-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"a").unwrap();
    drop(t);
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"a").unwrap();
    assert_eq!(s.calls(), 1, "control: a hit");
    drop(t);
    let journal = root.join("thumbs.db-journal");
    std::fs::write(&journal, vec![0x5a; 4096]).unwrap();
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o600)).unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"a").unwrap();
    assert_eq!(s.calls(), 2, "the cache was made again");
    assert!(!journal.exists());
}

/// A folder at the name of a cache file leaves the cache off: each request gets its thumbnail from the helper. The
/// folder and its content stay. Control: without the folder the cache opens and works.
#[test]
fn a_folder_at_a_cache_file_name_leaves_the_cache_off() {
    let s = setup("folder-name", 1);
    let root = dir("folder-name-cache");
    for name in ["thumbs.db", "thumbs.db-wal", "thumbs.db-journal"] {
        let folder = root.join(name);
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("inside"), b"keep").unwrap();
        let t = s.open(&root, thumbs::DEFAULT_CAP);
        let calls = s.calls();
        for n in 1..=2 {
            assert_eq!(get(&t, &s, b"x").unwrap().jpeg, b"x");
            assert_eq!(s.calls(), calls + n, "{name}: the cache is off");
        }
        drop(t);
        assert_eq!(std::fs::read(folder.join("inside")).unwrap(), b"keep");
        std::fs::remove_dir_all(&folder).unwrap();
        let t = s.open(&root, thumbs::DEFAULT_CAP);
        get(&t, &s, name.as_bytes()).unwrap();
        get(&t, &s, name.as_bytes()).unwrap();
        assert_eq!(s.calls(), calls + 3, "{name}: the cache works");
    }
}

/// A visible request raises a queued import, and the cancel of that request lowers the job again: the raise ends with
/// its request. A fast scroll over 39 queued imports thus leaves them in the class `Import`, and a new visible key
/// runs first. The lowered jobs keep their place in the queue. Control: `a_visible_request_raises_a_queued_import`.
#[test]
fn a_cancelled_raise_lowers_the_job_again() {
    let s = setup("raise-cancel", 1);
    let t = s.open(&dir("raise-cancel-cache"), thumbs::DEFAULT_CAP);
    let gate = gated(&t, &s);
    let first = ask(&t, s.file(b"running"), Class::Import);
    wait_calls(&s, 2);
    let names: Vec<Vec<u8>> = (0..40)
        .map(|i| format!("import {i}").into_bytes())
        .collect();
    let imports: Vec<_> = names
        .iter()
        .map(|n| ask(&t, s.file(n), Class::Import))
        .collect();
    for n in &names[1..] {
        let (source, key) = s.file(n);
        t.request(key, source, Class::VisibleThumbnail, |_| {})
            .cancel();
    }
    let visible = ask(&t, s.file(b"new visible"), Class::VisibleThumbnail);
    sync(&t, &s);
    for _ in 0..42 {
        gate.send(()).unwrap();
    }
    first.recv_timeout(LIMIT).unwrap().unwrap();
    assert_eq!(
        visible.recv_timeout(LIMIT).unwrap().unwrap().jpeg,
        b"new visible"
    );
    for (w, n) in imports.iter().zip(&names) {
        assert_eq!(&w.recv_timeout(LIMIT).unwrap().unwrap().jpeg, n);
    }
    let order = s.fake.order.lock().unwrap().clone();
    assert_eq!(order.len(), 43, "one call for each key");
    assert_eq!(order[2], b"new visible", "the new visible key runs first");
    assert_eq!(&order[3..], &names[..], "then the imports in their order");
}

/// Moves each failed mark `RETRY_AFTER` into the past.
fn age_marks(root: &Path) {
    Connection::open(root.join("thumbs.db"))
        .unwrap()
        .execute(
            "UPDATE failed SET at = at - ?1",
            [thumbs::RETRY_AFTER.as_secs() as i64],
        )
        .unwrap();
}

/// A crash or a hang gives a mark that allows one more try after `RETRY_AFTER`. A second crash makes the mark
/// permanent. Control: an `Err` reply gives a permanent mark at once. `forget_failed` deletes a mark, and the next
/// request asks the helper again.
#[test]
fn a_crash_gets_one_more_try_later() {
    let s = setup("crash-retry", 1);
    let root = dir("crash-retry-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    s.fake.script.lock().unwrap().crashes = 2;
    assert_eq!(get(&t, &s, b"hang").unwrap_err().kind, Kind::Crash);
    assert_eq!(get(&t, &s, b"hang").unwrap_err().kind, Kind::Failed);
    assert_eq!(s.calls(), 1, "no new try before RETRY_AFTER");
    age_marks(&root);
    assert_eq!(get(&t, &s, b"hang").unwrap_err().kind, Kind::Crash);
    assert_eq!(s.calls(), 2, "one more try after RETRY_AFTER");
    age_marks(&root);
    assert_eq!(get(&t, &s, b"hang").unwrap_err().kind, Kind::Failed);
    assert_eq!(s.calls(), 2, "the second crash makes the mark permanent");

    s.fake.script.lock().unwrap().errors = 1;
    assert_eq!(get(&t, &s, b"bad").unwrap_err().kind, Kind::Helper);
    age_marks(&root);
    assert_eq!(get(&t, &s, b"bad").unwrap_err().kind, Kind::Failed);
    assert_eq!(s.calls(), 3, "control: an Err reply is permanent");

    t.forget_failed(s.file(b"hang").1);
    assert_eq!(get(&t, &s, b"hang").unwrap().jpeg, b"hang");
    assert_eq!(s.calls(), 4, "the retry of the user asks the helper");
    assert_eq!(get(&t, &s, b"bad").unwrap_err().kind, Kind::Failed);
    assert_eq!(s.calls(), 4, "control: the other mark stays");
}

/// The content of a crafted row `x`: 32 digits. It is also the key (`Setup::file`) and the JPEG.
fn row(x: i64) -> Vec<u8> {
    format!("{x:032}").into_bytes()
}

/// Puts `rows` rows `1..=rows` into a closed cache: key and JPEG `row(x)`, `used` = x. `meta` gets the sum.
fn fill(root: &Path, rows: i64) {
    let c = Connection::open(root.join("thumbs.db")).unwrap();
    c.execute(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < ?1)
         INSERT INTO thumb(sha256, gen, jpeg, phash, used)
         SELECT k, ?2, k, substr(k, 1, 8), x FROM (SELECT x, CAST(printf('%032d', x) AS BLOB) AS k FROM c)",
        rusqlite::params![rows, thumbs::generator()],
    )
    .unwrap();
    c.execute("UPDATE meta SET total = ?1", [rows * 32])
        .unwrap();
    c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
}

/// A cache with many more rows than one batch, and a call limit of 2 ms: the key check is interrupted, and the cache
/// stays off with each row in the file (no rebuild). With the normal limit, the cache opens. Then a smaller cap
/// recounts and evicts in batches, and the newest rows stay.
#[test]
fn a_large_cache_opens_with_a_low_limit() {
    const ROWS: i64 = 200_000;
    let s = setup("large", 1);
    let root = dir("large-cache");
    drop(s.open(&root, thumbs::DEFAULT_CAP));
    fill(&root, ROWS);
    let low = Thumbs::open_with_limit(
        &root,
        thumbs::DEFAULT_CAP,
        s.pool.clone(),
        Duration::from_millis(2),
    )
    .unwrap();
    assert_eq!(get(&low, &s, &row(1)).unwrap().jpeg, row(1));
    assert_eq!(s.calls(), 1, "the cache is off");
    drop(low);
    wait_rows(&root, ROWS);
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    for x in [1, ROWS / 2, ROWS] {
        assert_eq!(get(&t, &s, &row(x)).unwrap().jpeg, row(x));
    }
    assert_eq!(s.calls(), 1, "each row stays");
    drop(t);
    // The hits made rows 1, ROWS / 2 and ROWS the newest. The 97 rows below ROWS follow them.
    let t = s.open(&root, 100 * 32);
    wait_rows(&root, 100);
    for x in [1, ROWS / 2, ROWS, ROWS - 1, ROWS - 97] {
        assert_eq!(get(&t, &s, &row(x)).unwrap().jpeg, row(x));
    }
    assert_eq!(s.calls(), 1, "the newest rows stay");
    get(&t, &s, &row(ROWS - 98)).unwrap();
    assert_eq!(s.calls(), 2, "control: the next older row went");
}

/// The stored sum in `meta` is not trusted. A value above the cap (20,000 is also below the bytes of the file), a
/// value above the bytes of the file, a value below 0 and a missing row each give a recount, and no row that fits in
/// the cap leaves. Control: the true sum above the cap evicts.
#[test]
fn a_crafted_stored_sum_gives_a_recount() {
    let s = setup("meta", 1);
    let root = dir("meta-cache");
    drop(s.open(&root, thumbs::DEFAULT_CAP));
    fill(&root, 3);
    let cap = 1000;
    for crafted in [
        "UPDATE meta SET total = 20000",
        "UPDATE meta SET total = 999999",
        "UPDATE meta SET total = 9223372036854775807",
        "UPDATE meta SET total = -1",
        "DELETE FROM meta",
    ] {
        Connection::open(root.join("thumbs.db"))
            .unwrap()
            .execute_batch(crafted)
            .unwrap();
        let t = s.open(&root, cap);
        for x in 1..=3 {
            assert_eq!(get(&t, &s, &row(x)).unwrap().jpeg, row(x), "{crafted}");
        }
        assert_eq!(s.calls(), 0, "{crafted}: each row stays");
        drop(t);
        let total: Option<i64> = Connection::open(root.join("thumbs.db"))
            .unwrap()
            .query_row("SELECT total FROM meta", [], |r| r.get(0))
            .optional()
            .unwrap();
        assert_eq!(total, Some(96), "{crafted}: the recount stored the sum");
    }
    let t = s.open(&root, 64);
    wait_rows(&root, 2);
    drop(t);
}

/// At most `FAILED_MAX` failed marks stay: the open deletes the oldest marks above that count in batches. The
/// newest mark stays, and the oldest key goes to the helper again.
#[test]
fn failed_marks_are_bounded() {
    let s = setup("failed-max", 1);
    let root = dir("failed-max-cache");
    drop(s.open(&root, thumbs::DEFAULT_CAP));
    let marks = thumbs::FAILED_MAX + 500;
    let c = Connection::open(root.join("thumbs.db")).unwrap();
    c.execute(
        "WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < ?1)
         INSERT INTO failed(sha256, gen, permanent, tries, at)
         SELECT CAST(printf('%032d', x) AS BLOB), ?2, 1, 1, 0 FROM c",
        rusqlite::params![marks, thumbs::generator()],
    )
    .unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    let end = Instant::now() + LIMIT;
    loop {
        let n: i64 = c
            .query_row("SELECT count(*) FROM failed", [], |r| r.get(0))
            .unwrap();
        if n == thumbs::FAILED_MAX {
            break;
        }
        assert!(Instant::now() < end, "{n} failed marks");
        std::thread::yield_now();
    }
    assert_eq!(get(&t, &s, &row(marks)).unwrap_err().kind, Kind::Failed);
    assert_eq!(s.calls(), 0, "the newest mark stays");
    assert_eq!(get(&t, &s, &row(500)).unwrap().jpeg, row(500));
    assert_eq!(s.calls(), 1, "the oldest marks went");
}

/// The cache folder of `long_keys_child`.
#[cfg(feature = "it")]
const CHILD: &str = "VERNICIA_THUMBS_TEST_CHILD";

/// The peak memory of this process (`VmHWM`) in KiB.
#[cfg(feature = "it")]
fn peak_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().trim_end_matches(" kB").trim().parse().ok())
        .unwrap()
}

/// The child of `long_keys_are_not_loaded`: opens the cache and asks for row 1. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn long_keys_child() {
    let Some(root) = std::env::var_os(CHILD) else {
        return;
    };
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).unwrap();
    let s = setup("long-keys-child", 1);
    let before = peak_kib();
    let t = s.open(Path::new(&root), thumbs::DEFAULT_CAP);
    assert_eq!(get(&t, &s, &row(1)).unwrap().jpeg, row(1));
    let grew = peak_kib() - before;
    println!("peak memory grew by {grew} KiB");
    assert!(grew < 32 << 10, "a long value was loaded: {grew} KiB");
    assert_eq!(s.calls(), 1, "the cache was made again");
    println!("long keys child: ok");
}

/// L3: a `sha256` or `gen` value of 300 MB in `thumb` or `failed`. The open checks the types and the lengths in SQL
/// before it reads a key, and makes the cache again, so the peak memory grows by less than 32 MiB. The child process
/// measures its own peak (`VmHWM`); another test cannot change it.
#[cfg(feature = "it")]
#[test]
fn long_keys_are_not_loaded() {
    let s = setup("long-keys", 1);
    for (name, sql) in [
        (
            "thumb-sha256",
            "UPDATE thumb SET sha256 = zeroblob(300000000)",
        ),
        (
            "failed-sha256",
            "INSERT INTO failed(sha256, gen, permanent, tries, at) VALUES (zeroblob(300000000), ?1, 1, 1, 0)",
        ),
        (
            "failed-gen",
            "INSERT INTO failed(sha256, gen, permanent, tries, at)
             VALUES (zeroblob(32), CAST(zeroblob(300000000) AS TEXT), 1, 1, 0)",
        ),
    ] {
        let root = dir(&format!("long-keys-{name}"));
        drop(s.open(&root, thumbs::DEFAULT_CAP));
        fill(&root, 1);
        let c = Connection::open(root.join("thumbs.db")).unwrap();
        let mut st = c.prepare(sql).unwrap();
        if st.parameter_count() == 1 {
            st.execute([thumbs::generator()]).unwrap();
        } else {
            st.execute([]).unwrap();
        }
        drop(st);
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
        drop(c);
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "long_keys_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(CHILD, &root)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            out.status.success(),
            "{name}: {:?}\n{stdout}\n{stderr}",
            out.status
        );
        assert!(stdout.contains("long keys child: ok"), "{name}: {stdout}");
        println!(
            "{name}: {}",
            stdout
                .lines()
                .find(|l| l.contains("peak memory"))
                .unwrap_or("")
        );
        std::fs::remove_dir_all(&root).unwrap();
    }
}

/// B7: a `Below` source opens each folder of its path below the root with no symlink follow. A symlinked folder
/// in the library that points out of it gives `Kind::Source`, and the helper gets no call. Control: the same file
/// through a real folder gives its thumbnail, and a `Path` source through the symlinked folder reaches it.
#[test]
fn a_below_source_follows_no_symlinked_folder() {
    let s = setup("below", 1);
    let t = s.open(&dir("below-cache"), thumbs::DEFAULT_CAP);
    let outside = dir("below-outside");
    std::fs::write(outside.join("secret.jpg"), b"outside the library").unwrap();
    std::fs::create_dir(s.files.join("2023")).unwrap();
    std::fs::write(s.files.join("2023/in.jpg"), b"inside the library").unwrap();
    std::os::unix::fs::symlink(&outside, s.files.join("2024")).unwrap();
    let root = Arc::new(
        rustix::fs::open(
            &s.files,
            rustix::fs::OFlags::RDONLY
                | rustix::fs::OFlags::DIRECTORY
                | rustix::fs::OFlags::CLOEXEC,
            rustix::fs::Mode::empty(),
        )
        .unwrap(),
    );
    let below = |rel: &str| {
        let Source::Path { size, mtime_ns, .. } = source(&s.files.join(rel)) else {
            unreachable!()
        };
        Source::Below {
            root: root.clone(),
            rel: rel.into(),
            size,
            mtime_ns,
        }
    };
    let got = ask(
        &t,
        (below("2023/in.jpg"), [0x61; 32]),
        Class::VisibleThumbnail,
    )
    .recv_timeout(LIMIT)
    .unwrap();
    assert_eq!(got.unwrap().jpeg, b"inside the library");
    let got = ask(
        &t,
        (below("2024/secret.jpg"), [0x62; 32]),
        Class::VisibleThumbnail,
    )
    .recv_timeout(LIMIT)
    .unwrap();
    assert_eq!(got.unwrap_err().kind, Kind::Source);
    assert_eq!(s.calls(), 1);
    let got = ask(
        &t,
        (source(&s.files.join("2024/secret.jpg")), [0x63; 32]),
        Class::VisibleThumbnail,
    )
    .recv_timeout(LIMIT)
    .unwrap();
    assert_eq!(got.unwrap().jpeg, b"outside the library");
}

/// B7: one cache for two libraries. A copied library has a row with the sha256 of a photo of the owner and a file
/// with another picture. With the key of `thumbs::library_key`, the request of the owner's library gets its own
/// picture, and the helper runs twice. Control: with the plain sha256 as the key, the owner's library gets the
/// picture of the copied library.
#[test]
fn a_copied_library_cannot_plant_a_thumbnail() {
    use rustix::fs::{Mode, OFlags};
    let s = setup("plant", 1);
    let t = s.open(&dir("plant-cache"), thumbs::DEFAULT_CAP);
    let (hostile, own) = (dir("plant-hostile"), dir("plant-own"));
    std::fs::write(hostile.join("a.jpg"), b"PICTURE-OF-THE-COPIED-LIBRARY").unwrap();
    std::fs::write(own.join("mine.jpg"), b"my own photo").unwrap();
    let open = |p: &Path| {
        rustix::fs::open(
            p,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .unwrap()
    };
    let below = |root: &Path, rel: &str| {
        let Source::Path { size, mtime_ns, .. } = source(&root.join(rel)) else {
            unreachable!()
        };
        Source::Below {
            root: Arc::new(open(root)),
            rel: rel.into(),
            size,
            mtime_ns,
        }
    };
    let ns = |root: &Path| thumbs::namespace(root, &[1; 16]);
    let sha = [0x77; 32];
    let jpeg = |g: Got| String::from_utf8(g.unwrap().jpeg.clone()).unwrap();
    let get = |root: &Path, rel: &str, key| {
        ask(&t, (below(root, rel), key), Class::VisibleThumbnail)
            .recv_timeout(LIMIT)
            .expect("no answer")
    };
    let a = get(&hostile, "a.jpg", thumbs::library_key(&ns(&hostile), &sha));
    assert_eq!(jpeg(a), "PICTURE-OF-THE-COPIED-LIBRARY");
    let b = get(&own, "mine.jpg", thumbs::library_key(&ns(&own), &sha));
    assert_eq!(jpeg(b), "my own photo");
    assert_eq!(s.calls(), 2);
    // Control: the plain sha256 is one key for both libraries.
    assert_eq!(
        jpeg(get(&hostile, "a.jpg", sha)),
        "PICTURE-OF-THE-COPIED-LIBRARY"
    );
    assert_eq!(
        jpeg(get(&own, "mine.jpg", sha)),
        "PICTURE-OF-THE-COPIED-LIBRARY"
    );
    // The namespace follows the folder, not its content: the same folder gives the same namespace.
    assert_eq!(ns(&own), ns(&own));
    assert_ne!(ns(&own), ns(&hostile));
}

/// Two instances of the app open and close one cache at the same time. A closing connection deletes the `-wal` and
/// the `-shm` while the check of the other open reads them. That is no reason to delete `thumbs.db`: the thumbnail
/// stays. Control: the first request asks the helper, so a rebuild would ask it again.
#[test]
fn open_and_close_on_two_threads_keeps_the_cache() {
    let s = setup("open-race", 1);
    let root = dir("open-race-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"photo a").unwrap();
    assert_eq!(s.calls(), 1);
    drop(t);
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let (root, pool) = (root.clone(), s.pool.clone());
            std::thread::spawn(move || {
                for _ in 0..200 {
                    drop(Thumbs::open(&root, thumbs::DEFAULT_CAP, pool.clone()).unwrap());
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"photo a").unwrap();
    assert_eq!(s.calls(), 1, "the cache was rebuilt");
}

/// Two instances open one cache at the same time, when the file is absent, has an old version or is damaged. Both
/// get a working cache, and each one reads the thumbnail that the other one stored. The barrier starts both opens
/// together, and the rounds make a bad interleaving very likely. `a_held_folder_lock_keeps_the_files` forces one.
#[test]
fn two_opens_at_once_share_one_cache() {
    let s = setup("two-opens", 1);
    for case in ["absent", "old", "damaged"] {
        for round in 0..10 {
            let root = dir("two-opens-cache");
            let db = root.join("thumbs.db");
            match case {
                "old" => {
                    let t = s.open(&root, thumbs::DEFAULT_CAP);
                    drop(t);
                    let c = Connection::open(&db).unwrap();
                    c.execute_batch("PRAGMA user_version = 2").unwrap();
                }
                "damaged" => std::fs::write(&db, vec![0x5a; 8192]).unwrap(),
                _ => {}
            }
            let start = std::sync::Barrier::new(2);
            let open = || {
                start.wait();
                Thumbs::open(&root, thumbs::DEFAULT_CAP, s.pool.clone())
            };
            let (a, b) = std::thread::scope(|scope| {
                let a = scope.spawn(open);
                (open(), a.join().unwrap())
            });
            let (a, b) = match (a, b) {
                (Ok(a), Ok(b)) => (a, b),
                (a, b) => panic!("{case} {round}: {:?} {:?}", a.err(), b.err()),
            };
            for (from, to, content) in [(&a, &b, b"photo a"), (&b, &a, b"photo b")] {
                let calls = s.calls();
                get(from, &s, content).unwrap();
                assert_eq!(s.calls(), calls + 1, "control: {case} {round}: a miss");
                assert_eq!(get(to, &s, content).unwrap().jpeg, content);
                assert_eq!(s.calls(), calls + 1, "{case} {round}: two caches");
            }
        }
    }
}

/// Another instance holds the lock of the cache folder: the open ends with the cache off and changes no file, also
/// a damaged one, and each request still gets its thumbnail. Control: without the lock, the same open makes the
/// cache again.
#[test]
fn a_held_folder_lock_keeps_the_files() {
    let s = setup("held-lock", 1);
    let root = dir("held-lock-cache");
    let db = root.join("thumbs.db");
    let damaged = vec![0x5a; 8192];
    std::fs::write(&db, &damaged).unwrap();
    let lock = File::open(&root).unwrap();
    lock.lock().unwrap();
    let limit = Duration::from_millis(1);
    let t =
        Thumbs::open_with_limit(&root, thumbs::DEFAULT_CAP, s.pool.clone(), limit).expect("open");
    for _ in 0..2 {
        assert_eq!(get(&t, &s, b"x").unwrap().jpeg, b"x");
    }
    assert_eq!(s.calls(), 2, "the cache is off");
    assert_eq!(std::fs::read(&db).unwrap(), damaged);
    drop((t, lock));
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"x").unwrap();
    get(&t, &s, b"x").unwrap();
    assert_eq!(s.calls(), 3, "the cache works");
}

/// The cache folder of `short_of_resources_child`.
const SHORT: &str = "VERNICIA_THUMBS_TEST_SHORT";

/// The child of `a_process_short_of_resources_keeps_the_files`. Does nothing in a normal run.
#[test]
fn short_of_resources_child() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    let Some(root) = std::env::var_os(SHORT) else {
        return;
    };
    let root = Path::new(&root);
    let s = setup("short-child", 1);
    s.file(b"old");
    let id = || std::fs::metadata(root.join("thumbs.db")).unwrap().ino();
    let before = id();
    // Opens the cache with the limit. Returns false when the open fails or the cache is off.
    let works = |what: Resource, limit: u64| {
        let all = getrlimit(what);
        let low = Rlimit {
            current: Some(limit),
            maximum: all.maximum,
        };
        setrlimit(what, low).unwrap();
        let t = Thumbs::open(root, thumbs::DEFAULT_CAP, s.pool.clone());
        setrlimit(what, all).unwrap();
        let calls = s.calls();
        let hit = t.is_ok_and(|t| get(&t, &s, b"old").is_ok() && s.calls() == calls);
        assert_eq!(id(), before, "{what:?} {limit}: the cache was made again");
        hit
    };
    // The -shm file has 32 KiB: it cannot grow.
    assert!(!works(Resource::Fsize, 8192), "control: a full disk");
    let next = std::os::fd::AsRawFd::as_raw_fd(&File::open("/dev/null").unwrap()) as u64;
    let with_fds: Vec<bool> = (0..16).map(|n| works(Resource::Nofile, next + n)).collect();
    assert!(!with_fds[0] && with_fds[15], "control: {with_fds:?}");
    println!("short child: ok {with_fds:?}");
}

/// An open with a full disk (a file size limit) and an open with 0 to 15 free descriptors keep a good cache. The
/// limits apply to a full process, so a child process runs the opens. Its shell ignores SIGXFSZ: a write above the
/// limit then gives an error, as on a full disk.
#[test]
fn a_process_short_of_resources_keeps_the_files() {
    let s = setup("short", 1);
    let root = dir("short-cache");
    get(&s.open(&root, thumbs::DEFAULT_CAP), &s, b"old").unwrap();
    let out = std::process::Command::new("sh")
        .args(["-c", "trap '' XFSZ; exec \"$@\"", "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "short_of_resources_child", "--nocapture"])
        .env(SHORT, &root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout) + String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{text}", out.status);
    assert!(text.contains("short child: ok"), "{text}");
}

/// A `-wal` file with a good checksum and an unknown format version: SQLite cannot open the cache, at each try. The
/// open makes the cache again, so the damage does not keep the cache off. Control: with the real version, the same
/// `-wal` file keeps the thumbnail.
#[test]
fn a_wal_of_an_unknown_version_makes_the_cache_again() {
    let s = setup("wal-version", 1);
    for (version, calls) in [(3_007_000u32, 1), (3_007_001, 2)] {
        let (live, root) = (dir("wal-version-live"), dir("wal-version-cache"));
        let before = s.calls();
        let t = s.open(&live, thumbs::DEFAULT_CAP);
        get(&t, &s, b"a").unwrap();
        // The live cache has no checkpoint, so its -wal holds the thumbnail.
        std::fs::copy(live.join("thumbs.db"), root.join("thumbs.db")).unwrap();
        let mut wal = std::fs::read(live.join("thumbs.db-wal")).unwrap();
        drop(t);
        wal[4..8].copy_from_slice(&version.to_be_bytes());
        // The lowest bit of the magic number gives the byte order of the checksum.
        let big = wal[3] & 1 == 1;
        let (mut a, mut b) = (0u32, 0u32);
        for pair in wal[..24].chunks(8) {
            let word = |i: usize| {
                let w = pair[i..i + 4].try_into().unwrap();
                if big {
                    u32::from_be_bytes(w)
                } else {
                    u32::from_le_bytes(w)
                }
            };
            a = a.wrapping_add(word(0)).wrapping_add(b);
            b = b.wrapping_add(word(4)).wrapping_add(a);
        }
        if version == 3_007_000 {
            assert_eq!(wal[24..28], a.to_be_bytes(), "control: the checksum");
        }
        wal[24..28].copy_from_slice(&a.to_be_bytes());
        wal[28..32].copy_from_slice(&b.to_be_bytes());
        std::fs::write(root.join("thumbs.db-wal"), &wal).unwrap();
        let t = s.open(&root, thumbs::DEFAULT_CAP);
        get(&t, &s, b"a").unwrap();
        get(&t, &s, b"a").unwrap();
        assert_eq!(s.calls() - before, calls, "version {version}");
    }
}

/// VLT-010: a cache of version 3, which had no `secure_delete` before, opens and keeps its thumbnails. The first
/// picture lock makes it again empty with version 4. A cache of version 4 stays.
#[test]
fn an_old_cache_opens_and_the_first_lock_renews_it() {
    let s = setup("renew", 1);
    let root = dir("renew-cache");
    let file = root.join("thumbs.db");
    let version = |set: Option<i32>| -> i32 {
        let c = rusqlite::Connection::open(&file).unwrap();
        if let Some(v) = set {
            c.pragma_update(None, "user_version", v).unwrap();
        }
        c.pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    };
    let old = b"the bytes of an old thumbnail";
    get(&s.open(&root, thumbs::DEFAULT_CAP), &s, old).unwrap();
    assert_eq!(version(None), 4);
    // Control: another version than 3 makes the cache again.
    version(Some(2));
    get(&s.open(&root, thumbs::DEFAULT_CAP), &s, old).unwrap();
    assert_eq!((s.calls(), version(None)), (2, 4));

    version(Some(3));
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, old).unwrap();
    assert_eq!((s.calls(), version(None)), (2, 3), "the old cache stays");
    t.renew_old(place("a")).unwrap();
    assert_eq!(version(None), 4);
    get(&t, &s, old).unwrap();
    assert_eq!(s.calls(), 3, "the new cache was empty");
    t.renew_old(place("a")).unwrap();
    get(&t, &s, old).unwrap();
    assert_eq!(s.calls(), 3, "a new cache stays");

    // A second instance has the old file open while the first one renews it.
    drop(t);
    version(Some(3));
    let (a, b) = (
        s.open(&root, thumbs::DEFAULT_CAP),
        s.open(&root, thumbs::DEFAULT_CAP),
    );
    a.renew_old(place("a")).unwrap();
    get(&a, &s, old).unwrap();
    assert_eq!(s.calls(), 4);
    b.renew_old(place("a")).unwrap();
    get(&b, &s, old).unwrap();
    assert_eq!((s.calls(), version(None)), (4, 4), "it opens the new cache");
}

/// VLT-010: a cache that is off. With no cache file, there is no old thumbnail, so the call gives no error. With an old
/// file that cannot be changed, it gives an error, and the file stays. Control: after the folder is writable again, the
/// call works at once.
#[test]
fn a_cache_that_is_off_stops_the_first_lock_only_with_a_file() {
    if rustix::process::geteuid().is_root() {
        eprintln!("skipped: root writes into a read-only folder");
        return;
    }
    let s = setup("renew-off", 1);
    let root = dir("renew-off-cache");
    let mode = |m| std::fs::set_permissions(&root, std::fs::Permissions::from_mode(m)).unwrap();
    // A folder at the name of a side file: no code deletes it, and the cache stays off.
    std::fs::create_dir(root.join("thumbs.db-journal")).unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    t.renew_old(place("a")).unwrap_err();
    std::fs::remove_dir(root.join("thumbs.db-journal")).unwrap();
    t.renew_old(place("a")).unwrap();
    drop(t);

    let file = root.join("thumbs.db");
    let version = || -> i32 {
        rusqlite::Connection::open(&file)
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    };
    rusqlite::Connection::open(&file)
        .unwrap()
        .pragma_update(None, "user_version", 3)
        .unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    get(&t, &s, b"old").unwrap();
    mode(0o500);
    let e = t.renew_old(place("a"));
    mode(0o700);
    e.unwrap_err();
    assert_eq!(version(), 3);
    t.renew_old(place("a")).unwrap();
    assert_eq!(version(), 4);
    drop(t);

    // No file, and no way to make one.
    for f in std::fs::read_dir(&root).unwrap() {
        std::fs::remove_file(f.unwrap().path()).unwrap();
    }
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    drop(t);
    for f in std::fs::read_dir(&root).unwrap() {
        std::fs::remove_file(f.unwrap().path()).unwrap();
    }
    std::fs::create_dir(&file).unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    t.renew_old(place("a")).unwrap_err();
    std::fs::remove_dir(&file).unwrap();
    mode(0o500);
    let e = t.renew_old(place("a"));
    let empty = std::fs::read_dir(&root).unwrap().count() == 0;
    mode(0o700);
    e.unwrap();
    assert!(empty, "control: the cache was off");
}

/// VLT-002: a deleted thumbnail leaves no bytes in the files of the cache. Here the byte cap deletes it. Control: the
/// thumbnail was in the files before.
#[test]
fn a_deleted_thumbnail_leaves_no_bytes() {
    let s = setup("no-bytes", 1);
    let root = dir("no-bytes-cache");
    let of = |n: u32| -> Vec<u8> {
        (0..60u32)
            .map(|k| b'A' + ((k * 7 + n * 13) % 58) as u8)
            .collect()
    };
    let has = |n: u32| {
        ["", "-wal", "-shm"].iter().any(|x| {
            std::fs::read(root.join(format!("thumbs.db{x}")))
                .is_ok_and(|b| b.windows(60).any(|w| w == of(n)))
        })
    };
    let t = s.open(&root, 120);
    get(&t, &s, &of(1)).unwrap();
    drop(t);
    assert!(has(1));
    let t = s.open(&root, 120);
    for n in 2..5 {
        get(&t, &s, &of(n)).unwrap();
    }
    drop(t);
    assert!(!has(1));
    assert!(has(4));
}

/// VLT-002: the keys of a thumbnail have the path and the id of its library. A cache that can have thumbnails of this
/// library with other keys is made again before a lock, and each other cache stays.
#[test]
fn a_moved_library_gets_a_new_cache_before_a_lock() {
    let s = setup("place", 1);
    let at = |path: &str, id: u8| Place::new(Path::new(path), &[id; 16]);
    let rows = |root: &Path| -> i64 {
        rusqlite::Connection::open(root.join("thumbs.db"))
            .unwrap()
            .query_row("SELECT count(*) FROM thumb", [], |r| r.get(0))
            .unwrap()
    };
    // The places of the opens in their order, each with one thumbnail, the place of the lock, and if the cache stays.
    let (p, q) = (Some(at("/p", 1)), Some(at("/q", 1)));
    let cases = [
        ("one", vec![p, p, p], p, true),
        ("moved", vec![p, q], q, false),
        ("back", vec![p, q, p], p, false),
        (
            "new-id",
            vec![p, Some(at("/p", 2))],
            Some(at("/p", 2)),
            false,
        ),
        ("old-id", vec![p, Some(at("/p", 2)), p], p, false),
        ("no-place", vec![None, p], p, false),
        ("later-no-place", vec![p, None], p, false),
        ("first-of-two", vec![p, Some(at("/r", 3))], p, true),
        ("second-of-two", vec![Some(at("/r", 3)), p], p, false),
    ];
    for (name, opens, lock, stays) in cases {
        let root = dir(&format!("place-{name}"));
        let n = opens.len() as i64;
        for (i, place) in opens.into_iter().enumerate() {
            let t = Thumbs::open(&root, thumbs::DEFAULT_CAP, s.pool.clone()).unwrap();
            if let Some(place) = place {
                t.set_place(place);
            }
            get(&t, &s, format!("{name} {i}").as_bytes()).unwrap();
        }
        assert_eq!(rows(&root), n, "{name}");
        let t = Thumbs::open(&root, thumbs::DEFAULT_CAP, s.pool.clone()).unwrap();
        t.renew_old(lock.unwrap()).unwrap();
        assert_eq!(rows(&root), if stays { n } else { 0 }, "{name}");
        // The new cache has the sign, so the next lock keeps it.
        get(&t, &s, b"later").unwrap();
        t.renew_old(lock.unwrap()).unwrap();
        assert_eq!(rows(&root), if stays { n + 1 } else { 1 }, "{name}");
    }
}

/// VLT-002: a purge deletes the thumbnail and the failed mark of a key, and no file has a byte of it while the cache is
/// open. The other keys stay. Without a cache file, it does nothing.
#[test]
fn a_purge_leaves_no_bytes_while_the_cache_is_open() {
    let s = setup("purge", 1);
    let root = dir("purge-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    let (goes, stays) = (b"a thumbnail that goes", b"a thumbnail that stays");
    get(&t, &s, goes).unwrap();
    get(&t, &s, stays).unwrap();
    s.fake.script.lock().unwrap().errors = 1;
    get(&t, &s, b"a broken file").unwrap_err();
    let has = |b: &[u8]| {
        std::fs::read_dir(&root).unwrap().any(|f| {
            let raw = std::fs::read(f.unwrap().path()).unwrap();
            raw.windows(b.len()).any(|w| w == b)
        })
    };
    assert!(has(goes) && has(stays), "control");
    t.purge(vec![s.file(goes).1, s.file(b"a broken file").1])
        .unwrap();
    assert!(!has(goes) && has(stays));
    let calls = s.calls();
    get(&t, &s, stays).unwrap();
    assert_eq!(s.calls(), calls);
    get(&t, &s, b"a broken file").unwrap();
    assert_eq!(s.calls(), calls + 1, "the failed mark is gone");
    drop(t);
    for f in std::fs::read_dir(&root).unwrap() {
        std::fs::remove_file(f.unwrap().path()).unwrap();
    }
    std::fs::create_dir(root.join("thumbs.db-journal")).unwrap();
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    t.purge(vec![[1; 32]]).unwrap_err();
    std::fs::remove_dir(root.join("thumbs.db-journal")).unwrap();
    t.purge(vec![[1; 32]]).unwrap();
}

/// VLT-002: a job that runs during the purge does not put its thumbnail back. Its caller gets it. Control: the next
/// request goes into the cache.
#[test]
fn a_running_job_does_not_fill_a_purged_key() {
    let s = setup("purge-running", 1);
    let root = dir("purge-running-cache");
    let t = s.open(&root, thumbs::DEFAULT_CAP);
    let (go, gate) = mpsc::channel();
    s.fake.script.lock().unwrap().gate = Some(Arc::new(Mutex::new(gate)));
    let (source, key) = s.file(b"a locked photo");
    let (tx, rx) = mpsc::channel();
    let _h = t.request(key, source, Class::VisibleThumbnail, move |r| {
        tx.send(r.map(|t| t.jpeg.clone())).unwrap();
    });
    while s.calls() == 0 {
        std::thread::yield_now();
    }
    t.purge(vec![key]).unwrap();
    go.send(()).unwrap();
    assert_eq!(rx.recv_timeout(LIMIT).unwrap().unwrap(), b"a locked photo");
    s.fake.script.lock().unwrap().gate = None;
    for calls in [2, 2] {
        get(&t, &s, b"a locked photo").unwrap();
        assert_eq!(s.calls(), calls);
    }
}
