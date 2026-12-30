//! The stored previews (VIEW-014) with a fake helper: which photos get one, the restart, the lost and the damaged file,
//! failed photos, the limit of the cache, a lock during a job, a library that moved, and the pool that stops a job.

use std::fs;
use std::io::Read;
use std::os::fd::BorrowedFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use rusqlite::params;
use vernicia_core::db::Db;
use vernicia_core::pool::{Class, Pool};
use vernicia_core::previews::{Fill, Work};
use vernicia_core::thumbs::{self, GenError, Generator, Place, Source, Thumb, Thumbs};

/// A guard against a hang. No test waits for this time when the fill works.
const LIMIT: Duration = Duration::from_secs(30);
const EDGE: u32 = 2560;
const NO_LIMIT: u64 = 1 << 40;

/// The fake helper. The first word of a file says what it does.
#[derive(Default)]
struct Fake {
    calls: AtomicUsize,
    /// While true, a job of a file `slow` waits. It ends early when the pool stops it.
    gate: AtomicBool,
    /// The files of the jobs that the pool stopped.
    stopped: AtomicUsize,
    made: Mutex<Vec<u32>>,
}

struct Helper(Arc<Fake>);

impl Generator for Helper {
    fn thumb(&mut self, _: BorrowedFd<'_>, _: u32) -> Result<Thumb, GenError> {
        Ok(Thumb {
            jpeg: vec![1],
            phash: [0; 8],
        })
    }

    fn preview(
        &mut self,
        file: BorrowedFd<'_>,
        edge: u32,
        stop: &Arc<AtomicBool>,
    ) -> Result<Vec<u8>, GenError> {
        let mut text = String::new();
        let mut file = fs::File::from(file.try_clone_to_owned().unwrap());
        file.read_to_string(&mut text).unwrap();
        self.0.calls.fetch_add(1, Ordering::SeqCst);
        if text.starts_with("bad") {
            return Err(GenError::File("an error reply (fake)".into()));
        }
        if text.starts_with("crash") {
            return Err(GenError::Crash("a crash (fake)".into()));
        }
        while text.starts_with("slow") && self.0.gate.load(Ordering::SeqCst) {
            if stop.load(Ordering::SeqCst) {
                self.0.stopped.fetch_add(1, Ordering::SeqCst);
                return Err(GenError::Unavailable("stopped (fake)".into()));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        self.0.made.lock().unwrap().push(edge);
        let fill = if text.starts_with("large") {
            1 << 20
        } else {
            9
        };
        Ok([&[0xff, 0xd8][..], &vec![7; fill], &[0xff, 0xd9]].concat())
    }
}

/// One library with its cache.
struct Setup {
    dir: PathBuf,
    db: Arc<Db>,
    fake: Arc<Fake>,
    pool: Arc<Pool<Helper>>,
    thumbs: Thumbs,
    place: Place,
    namespace: [u8; 32],
}

fn setup(name: &str) -> Setup {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("previews")
        .join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("library")).unwrap();
    reopen(&dir)
}

fn reopen(dir: &Path) -> Setup {
    let db = Db::open_at(&dir.join("library"), &dir.join("state")).unwrap();
    let id = db.library_id().unwrap();
    let fake = Arc::new(Fake::default());
    let pool = Arc::new(Pool::with_helpers(vec![Helper(fake.clone())]).unwrap());
    let thumbs = Thumbs::open(&dir.join("cache"), NO_LIMIT, pool.clone()).unwrap();
    let place = Place::new(db.library(), &id);
    thumbs.set_place(place);
    Setup {
        dir: dir.to_owned(),
        namespace: thumbs::namespace(db.library(), &id),
        db: Arc::new(db),
        fake,
        pool,
        thumbs,
        place,
    }
}

impl Setup {
    /// Adds a photo with the capture time `ts`. The first word of `text` is for the fake helper.
    fn add(&self, name: &str, text: &str, format: &'static str, side: i64, ts: i64) -> [u8; 32] {
        let path = self.db.library().join(name);
        fs::write(&path, text).unwrap();
        let m = fs::metadata(&path).unwrap();
        let mtime = m.mtime() * 1_000_000_000 + m.mtime_nsec();
        let (name, size) = (name.to_owned(), m.size() as i64);
        let mut sha = [0u8; 32];
        sha[..name.len()].copy_from_slice(name.as_bytes());
        let job = move |c: &mut rusqlite::Connection| {
            c.execute(
                "INSERT INTO item (kind, capture_ts, date_known, day, width, height) \
                 VALUES ('photo', ?1, 1, 0, ?2, ?2)",
                [ts, side],
            )
            .unwrap();
            let item = c.last_insert_rowid();
            c.execute(
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, 'n', ?2, ?3, ?4, ?5)",
                params![name.as_bytes(), size, mtime, sha, format],
            )
            .unwrap();
            let file = c.last_insert_rowid();
            c.execute(
                "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, 0, ?2, 0)",
                [item, file],
            )
            .unwrap();
        };
        self.db.writer().call(job).recv().unwrap();
        thumbs::library_key(&self.namespace, &sha)
    }

    fn raw(&self, name: &str, text: &str, ts: i64) -> [u8; 32] {
        self.add(name, text, "raw", 10, ts)
    }

    fn fill(&self, cap: u64, edge: u32) -> Fill {
        Fill::start(Work {
            db: Arc::clone(&self.db),
            root: Arc::new(self.db.library_fd().unwrap()),
            namespace: self.namespace,
            previews: Arc::clone(self.thumbs.previews()),
            pool: Arc::clone(&self.pool),
            cap,
            edge,
            jobs: 1,
        })
        .unwrap()
    }

    fn calls(&self) -> usize {
        self.fake.calls.load(Ordering::SeqCst)
    }

    fn has(&self, key: &[u8; 32]) -> bool {
        self.thumbs.previews().get(key).is_some()
    }

    /// The files of the previews in the cache, also the marks.
    fn files(&self) -> Vec<PathBuf> {
        files(&self.dir.join("cache/previews"))
    }

    fn wait(&self, what: &str, f: impl Fn() -> bool) {
        let end = Instant::now() + LIMIT;
        while !f() {
            assert!(Instant::now() < end, "no end: {what}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Waits for the end of a new pass.
    fn pass(&self, fill: &Fill) {
        fill.again();
        assert!(fill.idle(LIMIT), "no end of the pass");
    }

    /// The library no longer has the photo, as after a lock or a delete.
    fn forget(&self, name: &str) {
        let path = name.as_bytes().to_vec();
        let job = move |c: &mut rusqlite::Connection| {
            c.execute_batch("PRAGMA foreign_keys = OFF").unwrap();
            let n = c.execute(
                "DELETE FROM item WHERE id = (SELECT item_id FROM version v JOIN file f ON f.id = v.file_id \
                 WHERE f.rel_path = ?1)",
                [&path],
            );
            c.execute_batch("PRAGMA foreign_keys = ON").unwrap();
            assert_eq!(n, Ok(1));
        };
        self.db.writer().call(job).recv().unwrap();
    }
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    for e in fs::read_dir(dir).into_iter().flatten() {
        let path = e.unwrap().path();
        match path.is_dir() {
            true => out.extend(files(&path)),
            false => out.push(path),
        }
    }
    out.sort();
    out
}

/// VIEW-014: the kinds that get a preview, and the ones that get none. A second run makes nothing. After a delete of the
/// cache, all previews come back and the library is the same. Only this user can read the files.
#[test]
fn the_expensive_photos_get_a_preview() {
    let s = setup("kinds");
    let yes = [
        s.raw("a.dng", "x", 1),
        s.add("b.HEIC", "x", "image", 100, 2),
        s.add("c.avif", "x", "image", 100, 3),
        s.add("d.tif", "x", "image", 100, 4),
        s.add("e.jpg", "x", "image", 4001, 5),
        s.add("f.png", "x", "image", 4001, 6),
        s.add("g.webp", "x", "image", 4001, 7),
    ];
    let no = [
        s.add("h.jpg", "x", "image", 4000, 8),
        s.add("i.png", "x", "image", 1000, 9),
    ];
    let before = files(s.db.library());
    let times = |v: &[PathBuf]| -> Vec<_> {
        let photos = v
            .iter()
            .filter(|p| !p.to_string_lossy().contains(".vernicia"));
        photos
            .map(|p| (fs::read(p).unwrap(), fs::metadata(p).unwrap().ctime_nsec()))
            .collect()
    };
    let old = times(&before);
    let fill = s.fill(NO_LIMIT, EDGE);
    s.wait("the previews", || yes.iter().all(|k| s.has(k)));
    drop(fill);
    assert!(!no.iter().any(|k| s.has(k)));
    assert_eq!((s.calls(), s.files().len()), (7, 7));
    for f in s.files() {
        assert_eq!(
            fs::metadata(&f).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let up = f.parent().unwrap();
        assert!(up.ends_with(format!("v1-{EDGE}")));
        assert_eq!(
            fs::metadata(up).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    // A new start: the files say what is done.
    let dir = s.dir.clone();
    drop(s);
    let s = reopen(&dir);
    let new = s.raw("new", "x", 0);
    let fill = s.fill(NO_LIMIT, EDGE);
    s.pass(&fill);
    assert!(s.has(&new));
    assert_eq!(s.calls(), 1, "only the new photo");

    fs::remove_dir_all(dir.join("cache/previews")).unwrap();
    assert!(!s.has(&yes[0]));
    fill.again();
    s.wait("the previews again", || yes.iter().all(|k| s.has(k)));
    assert_eq!(times(&before), old);
}

/// LIB-051: a photo in the trash gets no preview, and the fill does not come back to it. Its old preview stays for a restore, and it goes
/// with the photo. Control: the other photo gets its preview.
#[test]
fn a_photo_in_the_trash_gets_no_preview() {
    let s = setup("trash");
    let (old, new) = (s.raw("old", "x", 3), s.raw("new", "x", 2));
    let trash = |name: &'static str| {
        let q = "UPDATE item SET trashed_at = 1 WHERE id = (SELECT item_id FROM version v JOIN file f ON f.id = v.file_id \
                 WHERE f.rel_path = ?1)";
        let job = move |c: &mut rusqlite::Connection| c.execute(q, [name.as_bytes()]);
        assert_eq!(s.db.writer().call(job).recv().unwrap(), Ok(1));
    };
    trash("new");
    let fill = s.fill(NO_LIMIT, EDGE);
    assert!(fill.idle(LIMIT));
    assert!(s.has(&old) && !s.has(&new));
    trash("old");
    for _ in 0..3 {
        s.pass(&fill);
    }
    assert_eq!((s.calls(), s.has(&old)), (1, true));
    s.thumbs.purge(vec![old]).unwrap();
    s.pass(&fill);
    assert_eq!((s.calls(), s.files().len()), (1, 0));
}

/// A preview with no end gives nothing. The fill makes it again.
#[test]
fn a_damaged_preview_is_made_again() {
    let s = setup("damaged");
    let key = s.raw("a", "x", 1);
    let _fill = s.fill(NO_LIMIT, EDGE);
    s.wait("the preview", || s.has(&key));
    let file = s.files().pop().unwrap();
    let good = fs::read(&file).unwrap();
    fs::write(&file, &good[..good.len() - 1]).unwrap();
    assert!(!s.has(&key));
    s.wait("the new preview", || s.has(&key));
    assert_eq!(fs::read(&file).unwrap(), good);
    assert_eq!(s.calls(), 2);
}

/// A photo that the helper refuses goes to it one time, also after a restart. A crash gives one try in each run.
#[test]
fn a_photo_that_failed_is_not_tried_again() {
    let s = setup("failed");
    let (bad, crash) = (s.raw("bad", "bad", 3), s.raw("crash", "crash", 2));
    let fill = s.fill(NO_LIMIT, EDGE);
    s.pass(&fill);
    assert_eq!(s.calls(), 2);
    s.pass(&fill);
    assert_eq!(s.calls(), 2);
    assert!(!s.has(&bad) && !s.has(&crash));
    drop(fill);
    let dir = s.dir.clone();
    drop(s);
    let s = reopen(&dir);
    let fill = s.fill(NO_LIMIT, EDGE);
    s.pass(&fill);
    assert_eq!(s.calls(), 1, "the crash");
}

/// The newest photos get the space. A pass with a full cache makes nothing again and again, and a new photo takes the
/// space of the oldest one.
#[test]
fn a_full_cache_keeps_the_previews_of_the_newest_photos() {
    let s = setup("full");
    let keys: Vec<_> = (0..12)
        .map(|i| s.raw(&format!("p{i:02}"), "large", 100 - i))
        .collect();
    let cap = 10 << 20;
    let fill = s.fill(cap, EDGE);
    let newest = || keys.iter().take_while(|k| s.has(k)).count();
    s.pass(&fill);
    let (n, calls) = (newest(), s.calls());
    assert!((5..12).contains(&n) && s.files().len() == n, "{n}");
    assert_eq!(calls, n);
    s.pass(&fill);
    assert_eq!(s.calls(), calls, "a full cache makes nothing");

    let new = s.raw("new", "large", 500);
    s.pass(&fill);
    assert!(s.has(&new));
    s.pass(&fill);
    assert_eq!((newest(), s.calls()), (n - 1, calls + 1));
    let size: u64 = s
        .files()
        .iter()
        .map(|f| fs::metadata(f).unwrap().len())
        .sum();
    assert!(size <= cap, "{size}");
}

/// VLT-002: a lock purges the previews and deletes the rows. A job that read the photo before the purge stores nothing. A
/// file of another program in the folder does not stop the purge. During a hold, no job starts. Control: after it, the
/// photo that stays gets its preview.
#[test]
fn a_purge_wins_over_a_running_job() {
    let s = setup("purge");
    let (done, slow) = (s.raw("a", "x", 2), s.raw("b", "slow", 1));
    s.fake.gate.store(true, Ordering::SeqCst);
    let fill = s.fill(NO_LIMIT, EDGE);
    s.wait("the slow job", || s.calls() == 2);
    assert!(s.has(&done));
    fs::write(s.dir.join("cache/previews/.directory"), "x").unwrap();
    s.thumbs.purge(vec![done, slow]).unwrap();
    assert_eq!(s.files().len(), 1, "only the file of the other program");
    s.forget("a");
    s.forget("b");
    s.fake.gate.store(false, Ordering::SeqCst);
    assert!(fill.idle(LIMIT));
    let made = s.fake.made.lock().unwrap().len();
    assert_eq!(made, 2, "control: the job came to its end");
    assert_eq!((s.calls(), s.files().len()), (2, 1));

    let new = s.raw("c", "x", 3);
    fill.hold(true);
    s.pass(&fill);
    assert_eq!(s.calls(), 2, "held");
    fill.hold(false);
    assert!(fill.idle(LIMIT));
    assert!(s.has(&new));
}

/// A folder with the name of a preview stops no purge: the previews of the other keys go.
#[test]
fn a_folder_with_the_name_of_a_preview_stops_no_purge() {
    let s = setup("folder");
    let (a, b) = (s.raw("a", "x", 2), s.raw("b", "x", 1));
    let fill = s.fill(NO_LIMIT, EDGE);
    assert!(fill.idle(LIMIT));
    drop(fill);
    let name: String = a.iter().map(|b| format!("{b:02x}")).collect();
    let all = s.files();
    let file = all.iter().find(|f| f.ends_with(format!("{name}.jpg")));
    let file = file.unwrap();
    fs::remove_file(file).unwrap();
    fs::create_dir(file).unwrap();
    assert!(s.has(&b), "control");
    s.thumbs.purge(vec![a, b]).unwrap();
    assert!(file.is_dir() && s.files().is_empty());
}

/// A purge of another picture during a job, as the clean of the backups does it. The photos still get their previews, and
/// only the running job is lost.
#[test]
fn a_purge_of_another_picture_does_not_end_the_work() {
    let s = setup("other-purge");
    let slow = s.raw("a", "slow", 9);
    let more: Vec<_> = (0..5).map(|i| s.raw(&format!("p{i}"), "x", i)).collect();
    s.fake.gate.store(true, Ordering::SeqCst);
    let fill = s.fill(NO_LIMIT, EDGE);
    s.wait("the job", || s.calls() == 1);
    s.thumbs.purge(vec![[1; 32]]).unwrap();
    s.fake.gate.store(false, Ordering::SeqCst);
    assert!(fill.idle(LIMIT));
    assert!(s.has(&slow) && more.iter().all(|k| s.has(k)));
    assert_eq!(s.calls(), 7, "one job two times");
}

/// A hold stops a job that runs.
#[test]
fn a_hold_stops_the_job() {
    let s = setup("hold");
    let key = s.raw("a", "slow", 1);
    s.fake.gate.store(true, Ordering::SeqCst);
    let fill = s.fill(NO_LIMIT, EDGE);
    s.wait("the job", || s.calls() == 1);
    // UI-008: no work shows during the hold.
    s.wait("the count", || fill.count().get() == Some((0, Some(1))));
    fill.hold(true);
    s.wait("the stop", || s.fake.stopped.load(Ordering::SeqCst) == 1);
    s.wait("no count", || fill.count().get().is_none());
    s.fake.gate.store(false, Ordering::SeqCst);
    fill.hold(false);
    s.wait("the preview", || s.has(&key));
    s.wait("the end", || fill.count().get().is_none());
}

/// Before a lock: the previews of this library from another path or with another id go, and the ones of another library
/// stay.
#[test]
fn a_moved_library_leaves_no_old_preview() {
    let s = setup("moved");
    let key = s.raw("a", "x", 1);
    let fill = s.fill(NO_LIMIT, EDGE);
    s.wait("the preview", || s.has(&key));
    drop(fill);
    let root = s.dir.join("cache/previews");
    let own = fs::read_dir(&root).unwrap().next().unwrap().unwrap();
    let own = own.file_name().into_string().unwrap();
    let (id, path) = own.split_once('-').unwrap();
    let other = "0123456789abcdef";
    let names = [
        format!("{id}-{other}"),
        format!("{other}-{path}"),
        format!("{other}-{other}"),
    ];
    for n in &names {
        let d = root.join(n).join("v1-3840");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join("x.jpg"), "x").unwrap();
    }
    s.thumbs.renew_old(s.place).unwrap();
    let left: Vec<_> = names.iter().map(|n| root.join(n).exists()).collect();
    assert_eq!(left, [false, false, true]);
    assert!(s.has(&key));
}

/// A larger monitor gives larger previews, one after the other, and a smaller one changes nothing.
#[test]
fn a_larger_edge_replaces_the_previews() {
    let s = setup("edge");
    let key = s.raw("a", "x", 1);
    for (edge, want, made) in [(2560, 2560, 1), (3840, 3840, 2), (2560, 3840, 2)] {
        let fill = s.fill(NO_LIMIT, edge);
        let now = || s.thumbs.previews().get(&key).map(|p| p.1);
        assert!(fill.idle(LIMIT));
        assert_eq!(now(), Some(want));
        drop(fill);
        assert_eq!((s.calls(), s.files().len()), (made, 1), "{edge}");
    }
}

/// A preview of many seconds holds up no thumbnail, also in a pool with one thread. Then the preview starts again.
#[test]
fn a_thumbnail_stops_a_running_preview() {
    let s = setup("yield");
    let key = s.raw("a", "slow", 1);
    s.fake.gate.store(true, Ordering::SeqCst);
    let _fill = s.fill(NO_LIMIT, EDGE);
    s.wait("the job", || s.calls() == 1);
    let (tx, rx) = mpsc::channel();
    let file = fs::File::open(s.db.library().join("a")).unwrap();
    let source = Source::Fd(file.into());
    let _handle = s
        .thumbs
        .request([1; 32], source, Class::VisibleThumbnail, move |r| {
            let _ = tx.send(r.is_ok());
        });
    assert_eq!(rx.recv_timeout(LIMIT), Ok(true));
    assert_eq!(s.fake.stopped.load(Ordering::SeqCst), 1);
    assert!(!s.has(&key));
    s.fake.gate.store(false, Ordering::SeqCst);
    s.wait("the preview", || s.has(&key));
}

/// The end of the library does not wait for the photos that have no preview yet.
#[test]
fn the_drop_stops_the_fill() {
    let s = setup("drop");
    for i in 0..50 {
        s.raw(&format!("p{i:02}"), "slow", i);
    }
    s.fake.gate.store(true, Ordering::SeqCst);
    let fill = s.fill(NO_LIMIT, EDGE);
    s.wait("the first job", || s.calls() == 1);
    let t = Instant::now();
    drop(fill);
    s.wait("the stop", || s.fake.stopped.load(Ordering::SeqCst) == 1);
    assert_eq!(Arc::strong_count(&s.db), 1, "the database can close");
    assert!(t.elapsed() < Duration::from_secs(5));
    assert_eq!(s.calls(), 1);
}
