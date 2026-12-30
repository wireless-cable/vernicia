//! VIEW-016: the files of the library that another program changed. A fake `Media` reads the first word of a file:
//! `FAKE <capture time> <tag>` is a photo with the width of the tag, `VIDEO` is a video, and each other file is not
//! supported.

use std::fs;
use std::num::NonZero;
use std::os::fd::AsFd;
use std::os::unix::fs::{FileExt, symlink};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use vernicia_core::changed::{New, check, scan};
use vernicia_core::db::Db;
use vernicia_core::grid::{self, FileRef, Row};
use vernicia_core::import::{self, Media, MediaKind, Mode, Probe, ProbeError, Request};
use vernicia_core::pool::Pool;
use vernicia_core::work::Count;
use vernicia_proto::{CaptureTime, Motion, ProbeInfo, Size};

const MAY_1: i64 = 1_714_564_800;

type Hook = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Fake {
    /// Runs in the next probe.
    during: Mutex<Option<Hook>>,
    probes: AtomicUsize,
    no_answer: AtomicBool,
}

impl Media for Fake {
    fn probe(&self, f: &fs::File) -> Result<Probe, ProbeError> {
        self.probes.fetch_add(1, Ordering::Relaxed);
        if let Some(hook) = self.during.lock().unwrap().take() {
            hook();
        }
        if self.no_answer.load(Ordering::Relaxed) {
            return Err(ProbeError::NotDone("no helper".into()));
        }
        let mut head = [0; 64];
        let n = f.read_at(&mut head, 0).unwrap();
        let text = String::from_utf8_lossy(&head[..n]).into_owned();
        let mut words = text.split_whitespace();
        let kind = match words.next() {
            Some("FAKE") => MediaKind::Photo,
            Some("VIDEO") => MediaKind::Video,
            _ => return Err(ProbeError::Unsupported),
        };
        let ts = words.next().and_then(|w| w.parse().ok());
        Ok(Probe {
            kind,
            format: "fake".into(),
            info: ProbeInfo {
                size: Size {
                    width: 100 * words.next().map_or(1, str::len) as u32,
                    height: 80,
                },
                orientation: 1,
                capture_time: ts.map(|local| CaptureTime {
                    local,
                    offset: None,
                }),
                gps: None,
                make: None,
                model: None,
                lens: None,
                exposure_time: None,
                f_number: None,
                focal_length: None,
                iso: None,
                embedded_preview: None,
                raw: false,
                subsec_ms: None,
                burst_id: None,
                seq_no: None,
                single_shot: false,
                body_serial: None,
                video: None,
            },
            phash: None,
            subsec_ms: None,
            burst_id: None,
            seq_no: None,
            motion: Motion::None,
        })
    }
}

fn photo(ts: i64, tag: &str) -> Vec<u8> {
    format!("FAKE {ts} {tag} {}", "x".repeat(100)).into_bytes()
}

struct World {
    lib: PathBuf,
    db: Arc<Db>,
    media: Arc<Fake>,
}

static NEVER: AtomicBool = AtomicBool::new(false);

impl World {
    /// A library with the photos `a.jpg`, `b.jpg` and so on, one for each of `tags`, the newest first.
    fn new(name: &str, tags: &[&str]) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join("changed")
            .join(name);
        let _ = fs::remove_dir_all(&root);
        let (lib, src) = (root.join("lib"), root.join("src"));
        fs::create_dir_all(&lib).unwrap();
        fs::create_dir_all(&src).unwrap();
        for (i, tag) in tags.iter().enumerate() {
            let name = format!("{}.jpg", (b'a' + i as u8) as char);
            fs::write(src.join(name), photo(MAY_1 - 60 * i as i64, tag)).unwrap();
        }
        let db = Arc::new(Db::open_at(&lib, &root.join("state")).unwrap());
        let pool = Arc::new(Pool::new(NonZero::new(2).unwrap()).unwrap());
        let media = Arc::new(Fake::default());
        let req = Request::new(&src, import::folder_id(&src), Mode::Copy);
        let r = import::start(db.clone(), pool, media.clone(), req, None)
            .unwrap()
            .wait();
        assert_eq!(r.counts().imported, tags.len(), "{r:?}");
        media.probes.store(0, Ordering::Relaxed);
        Self { lib, db, media }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.lib.join("2024/05/01").join(name)
    }

    fn rows(&self) -> Vec<Row> {
        let r = self.db.reader().unwrap();
        let ids: Vec<_> = grid::entries(&r).unwrap().iter().map(|e| e.id).collect();
        grid::rows(&r, &ids).unwrap()
    }

    fn check(&self, item: i64, file: &FileRef) -> Option<New> {
        let root = self.db.library_fd().unwrap();
        check(&self.db, root.as_fd(), &*self.media, item, file, &NEVER).unwrap()
    }

    /// [`check`] of the first item with its file in the database.
    fn first(&self) -> Option<New> {
        let r = self.rows().remove(0);
        self.check(r.id, &r.file.unwrap())
    }

    fn scan(&self) -> Vec<New> {
        let root = self.db.library_fd().unwrap();
        let mut all = Vec::new();
        // UI-008: the scan tells its steps.
        let count = Count::default();
        let steps = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&steps);
        count.on_start(move || s.store(true, Ordering::Relaxed));
        scan(&self.db, root.as_fd(), &*self.media, &NEVER, &count, |n| {
            assert_eq!(count.get(), Some((0, Some(self.rows().len() as u64))));
            all.extend(n)
        })
        .unwrap();
        assert!(steps.load(Ordering::Relaxed) && count.get().is_none());
        all
    }

    fn sql(&self, q: &str) {
        let q = q.to_owned();
        let r = self.db.writer().call(move |c| c.execute_batch(&q)).recv();
        r.unwrap().unwrap();
    }

    fn number(&self, q: &str) -> i64 {
        let r = self.db.reader().unwrap();
        r.query_row(q, [], |r| r.get(0)).unwrap()
    }
}

fn touch(p: &PathBuf, seconds: u64) {
    let t = SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    let f = fs::File::options().write(true).open(p).unwrap();
    f.set_modified(t).unwrap();
}

/// The row gets the values of the new bytes. The date, the rating and the place in the grid stay. The controls: a file with
/// no change, and a new modification time with the same bytes.
#[test]
fn a_changed_file_gets_its_new_values() {
    let w = World::new("values", &["one", "two"]);
    w.sql("UPDATE item SET unseen = 0; UPDATE item SET rating = 4 WHERE capture_ts = 1714564800");
    let old = w.rows();
    let (id, file) = (old[0].id, old[0].file.clone().unwrap());
    assert_eq!(w.first(), None);
    let p = w.path("a.jpg");
    touch(&p, 5);
    let new = w.first().unwrap();
    let now = w.rows().remove(0);
    let f = now.file.unwrap();
    assert_eq!((new.item, &new.file, new.gone), (id, &f, None));
    assert_eq!((f.mtime_ns, f.sha256), (5_000_000_000, file.sha256));
    assert!(!now.changed);
    assert_eq!(w.media.probes.load(Ordering::Relaxed), 0);
    assert_eq!(w.first(), None);

    fs::write(&p, photo(MAY_1 + 999, "longer")).unwrap();
    let new = w.first().unwrap();
    let now = w.rows();
    assert_eq!((new.item, new.gone), (id, Some(file.sha256)));
    assert_eq!(Some(new.file), now[0].file);
    assert!(now[0].changed && !now[0].unseen && now[0].id == id);
    assert_eq!(now[1], old[1]);
    let f = now[0].file.clone().unwrap();
    assert_eq!(f.size, fs::metadata(&p).unwrap().len());
    assert_ne!(f.sha256, file.sha256);
    let kept =
        "SELECT count(*) FROM item WHERE rating = 4 AND capture_ts = 1714564800 AND width = 600";
    assert_eq!(w.number(kept), 1);
    // Both hashes stay with the item.
    let q = format!("SELECT count(*) FROM imported_hash WHERE item_id = {id}");
    assert_eq!(w.number(&q), 2);
    // A read of the grid from before the change writes nothing.
    assert_eq!(w.check(id, &file), None);
    assert_eq!(w.rows(), now);

    // No decoder reads the new bytes, or they are of another kind.
    for bytes in [&b"text"[..], b"VIDEO 1 x"] {
        fs::write(&p, bytes).unwrap();
        assert!(w.first().is_some());
        assert_eq!(
            w.number("SELECT count(*) FROM file WHERE state = 'failed'"),
            1
        );
        assert_eq!(
            w.number("SELECT count(*) FROM item WHERE kind = 'photo'"),
            2
        );
    }
}

/// B7: a file that is missing, empty, a symlink, a folder or a FIFO changes no row, and nothing waits for the FIFO. The
/// control: the first file is back with other bytes.
#[test]
fn a_name_without_a_regular_file_changes_nothing() {
    let w = World::new("no-file", &["one"]);
    let old = w.rows();
    let p = w.path("a.jpg");
    let other = w.lib.join("other.jpg");
    fs::write(&other, photo(MAY_1, "other")).unwrap();
    fs::remove_file(&p).unwrap();
    let same = |what: &str| {
        assert_eq!(w.first(), None, "{what}");
        assert_eq!(w.rows(), old, "{what}");
    };
    same("missing");
    fs::write(&p, b"").unwrap();
    same("empty");
    fs::remove_file(&p).unwrap();
    symlink(&other, &p).unwrap();
    same("symlink");
    fs::remove_file(&p).unwrap();
    fs::create_dir(&p).unwrap();
    same("folder");
    fs::remove_dir(&p).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        &p,
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        0,
    )
    .unwrap();
    same("FIFO");
    fs::remove_file(&p).unwrap();
    // A symlink in the place of the folder.
    let day = w.lib.join("2024/05/01");
    fs::remove_dir(&day).unwrap();
    fs::create_dir(w.lib.join("else")).unwrap();
    fs::write(w.lib.join("else/a.jpg"), photo(MAY_1, "else")).unwrap();
    symlink(w.lib.join("else"), &day).unwrap();
    same("folder symlink");
    fs::remove_file(&day).unwrap();
    fs::create_dir(&day).unwrap();
    fs::write(&p, photo(MAY_1, "back")).unwrap();
    assert!(w.first().is_some());
}

/// A program writes the file while vernicia reads it: the row does not change, and the next check takes the file. The same
/// when no helper gives an answer.
#[test]
fn a_file_that_is_written_during_the_check_waits() {
    let w = World::new("writes", &["one"]);
    let old = w.rows();
    let p = w.path("a.jpg");
    fs::write(&p, photo(MAY_1, "half")).unwrap();
    let to = p.clone();
    *w.media.during.lock().unwrap() = Some(Box::new(move || {
        let f = fs::File::options().write(true).open(to).unwrap();
        f.write_all_at(b"y", 60).unwrap();
    }));
    assert_eq!(w.first(), None);
    assert_eq!(w.rows(), old);
    w.media.no_answer.store(true, Ordering::Relaxed);
    assert_eq!(w.first(), None);
    assert_eq!(w.rows(), old);
    w.media.no_answer.store(false, Ordering::Relaxed);
    assert!(w.first().is_some());
    assert!(w.rows()[0].changed);
}

/// VLT-002: a lock copied the rows of the item, so nothing changes them until its end. An item in the trash does not change
/// too. The control: the same file without the row of the lock.
#[test]
fn a_refresh_during_a_lock_changes_nothing() {
    let w = World::new("lock", &["one"]);
    let old = w.rows().remove(0);
    fs::write(w.path("a.jpg"), photo(MAY_1, "new")).unwrap();
    let op = format!(
        "INSERT INTO vault_op (direction, item_id, store_id, step) VALUES ('lock', {}, zeroblob(16), 'planned')",
        old.id
    );
    for (on, off) in [
        (op.as_str(), "DELETE FROM vault_op"),
        (
            "UPDATE item SET trashed_at = 1",
            "UPDATE item SET trashed_at = NULL",
        ),
    ] {
        w.sql(on);
        assert_eq!(w.check(old.id, old.file.as_ref().unwrap()), None, "{on}");
        w.sql(off);
        assert_eq!(w.rows()[0], old);
    }
    assert!(w.first().is_some());
}

/// The scan gives the changed items and no other one. A file with the old bytes of another item keeps their thumbnail. True
/// in the stop flag ends the scan before the first file.
#[test]
fn the_scan_finds_each_changed_file() {
    let w = World::new("scan", &["one", "two", "three"]);
    assert_eq!(w.scan(), []);
    let rows = w.rows();
    // `b.jpg` gets the bytes of `a.jpg`, and then `a.jpg` changes.
    fs::copy(w.path("a.jpg"), w.path("b.jpg")).unwrap();
    let root = w.db.library_fd().unwrap();
    let stop = AtomicBool::new(true);
    scan(
        &w.db,
        root.as_fd(),
        &*w.media,
        &stop,
        &Count::default(),
        |_| panic!("a change"),
    )
    .unwrap();
    let sha = |i: usize| rows[i].file.as_ref().unwrap().sha256;
    let found = |i: usize, gone| {
        let new: Vec<_> = w.scan().into_iter().map(|n| (n.item, n.gone)).collect();
        assert_eq!(new, [(rows[i].id, gone)]);
    };
    found(1, Some(sha(1)));
    fs::write(w.path("a.jpg"), photo(MAY_1, "new")).unwrap();
    found(0, None);
    assert_eq!(w.scan(), []);
    let changed: Vec<_> = w.rows().iter().map(|r| r.changed).collect();
    assert_eq!(changed, [true, true, false]);
}

/// UI-008: a panic in the scan leaves no work in the bar.
#[test]
fn a_panic_in_the_scan_ends_its_count() {
    let w = World::new("panic", &["one"]);
    fs::write(w.path("a.jpg"), photo(MAY_1, "new")).unwrap();
    let root = w.db.library_fd().unwrap();
    let count = Count::default();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        scan(&w.db, root.as_fd(), &*w.media, &NEVER, &count, |_| {
            assert!(count.get().is_none(), "the panic of this test");
        })
    }));
    assert!(r.is_err() && count.get().is_none());
}

/// The scan rests as long as the work on a file took, so that the disk has time for other programs.
#[test]
fn the_scan_rests_after_the_work() {
    let w = World::new("rest", &["one"]);
    fs::write(w.path("a.jpg"), photo(MAY_1, "other")).unwrap();
    let work = Duration::from_millis(200);
    *w.media.during.lock().unwrap() = Some(Box::new(move || std::thread::sleep(work)));
    let start = std::time::Instant::now();
    assert_eq!(w.scan().len(), 1);
    assert!(start.elapsed() >= 2 * work, "{:?}", start.elapsed());
}

/// VIEW-016: a look takes the two dots, and only from its item. A look at the old file does not hide a later change. The cover of a
/// burst stands for its frames. A lock that runs keeps its rows.
#[test]
fn a_look_does_not_hide_a_later_change() {
    let w = World::new("look", &["one", "two", "three"]);
    let look = |id: i64, sha: Option<[u8; 32]>| {
        let r = w.db.writer().call(move |c| grid::look(c, &[(id, sha)]));
        r.recv().unwrap().unwrap();
    };
    let dots = || -> Vec<_> { w.rows().iter().map(|r| (r.unseen, r.changed)).collect() };
    let has = |ids: &[i64]| grid::has_dot(&w.db.reader().unwrap(), ids).unwrap();
    let (new, both, none) = ((true, false), (true, true), (false, false));
    let old = w.rows();
    let sha = |r: &Row| Some(r.file.as_ref().unwrap().sha256);
    assert_eq!(dots(), [new, new, new]);
    fs::write(w.path("a.jpg"), photo(MAY_1, "new")).unwrap();
    assert!(w.first().is_some());
    assert_eq!(dots(), [both, new, new]);
    look(old[0].id, sha(&old[0]));
    assert_eq!(dots(), [(false, true), new, new]);
    assert!(has(&[old[0].id]));
    look(old[0].id, sha(&w.rows()[0]));
    assert_eq!(dots(), [none, new, new]);
    assert!(!has(&[old[0].id]) && has(&[old[0].id, old[1].id]));

    let op = format!(
        "INSERT INTO vault_op (direction, item_id, store_id, step) VALUES ('lock', {}, zeroblob(16), 'planned')",
        old[1].id
    );
    w.sql(&op);
    look(old[1].id, None);
    assert_eq!(dots(), [none, new, new]);
    w.sql("DELETE FROM vault_op; UPDATE item SET changed = 1");
    look(old[1].id, None);
    assert_eq!(dots(), [(false, true), none, both]);

    w.sql(&format!(
        "UPDATE item SET unseen = 1; INSERT INTO burst (id, cover_id) VALUES (1, {0}); \
         UPDATE item SET burst_id = 1 WHERE id IN ({0}, {1})",
        old[0].id, old[1].id
    ));
    look(old[0].id, None);
    let left = "SELECT count(*) FROM item WHERE unseen = 1";
    assert_eq!(w.number(left), 1);
}
