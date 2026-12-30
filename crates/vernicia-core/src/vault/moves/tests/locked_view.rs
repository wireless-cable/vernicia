//! The locked view (VLT-021, VLT-023, VLT-024): the memory database and the files of one picture lock.

use std::sync::{Mutex, mpsc};
use std::time::{Duration, Instant};

use super::super::super::meta::{FileEntry, Meta};
use super::super::super::view::{FILE_MAX, How, Limits, View, check_copies};
use super::super::super::{Digest, ExposeSecret, Part};
use super::*;
use crate::grid::FileRef;
use vernicia_proto::PrivateSink;

/// The memory of a test in place of the sealed memory.
#[derive(Debug, Default)]
struct Mem(Vec<u8>);

impl std::io::Write for Mem {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.write(b)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl PrivateSink for Mem {}

fn stop() -> Arc<AtomicBool> {
    Arc::default()
}

fn open_view(o: &Open, key: &Opened) -> View {
    let (v, found) = View::open(&o.db, key.key.clone(), stop()).unwrap();
    assert!(found.complete && found.bad == 0, "{found:?}");
    assert_eq!(found.items, items(v.db()).len());
    v
}

/// The file of the current version of `item`, as the grid and the viewer get it.
fn file_of(db: &Db, item: i64) -> FileRef {
    let c = db.reader().unwrap();
    crate::item::details(&c, item)
        .unwrap()
        .unwrap()
        .file
        .unwrap()
}

fn bytes(v: &View, f: &FileRef) -> Vec<u8> {
    v.file(f, |_| Ok(Mem::default())).unwrap().0
}

/// Metadata of one item with the file `path`. No blob of the file is in the store.
fn meta(id: StoreId, path: &str, file: &Digest, thumb: Option<&Digest>, title: &str) -> Meta {
    let row = |l: &[(&str, Value)]| {
        l.iter()
            .map(|(n, v)| ((*n).to_owned(), v.clone()))
            .collect()
    };
    let text = |s: &str| Value::Text(s.into());
    let rows = [
        (
            "item",
            row(&[
                ("id", Value::Int(1)),
                ("kind", text("photo")),
                ("capture_ts", Value::Int(MAY_1)),
                ("date_known", Value::Int(1)),
                ("day", Value::Int(MAY_1 / 86_400)),
                ("title", text(title)),
                ("current_version_id", Value::Int(1)),
            ]),
        ),
        (
            "file",
            row(&[
                ("id", Value::Int(1)),
                ("rel_path", text(path)),
                ("format", text("jpeg")),
            ]),
        ),
        (
            "version",
            row(&[
                ("id", Value::Int(1)),
                ("item_id", Value::Int(1)),
                ("file_id", Value::Int(1)),
                ("seq", Value::Int(0)),
                ("created_ts", Value::Int(1)),
            ]),
        ),
    ];
    Meta::new(
        id,
        6,
        None,
        vec![FileEntry::new(Path::new(path), file, 5, 0o600)],
        thumb.map(super::super::super::meta::ThumbEntry::new),
        rows.map(|(t, r)| (t.to_owned(), vec![r])).into(),
    )
}

fn put(w: &World, key: &Opened, id: StoreId, part: Part, b: &[u8]) -> Digest {
    let v = w.vault();
    let p = v.encrypt(&key.key, Blob { id, part }, b, &NEVER).unwrap();
    v.place(p).unwrap().plain
}

/// Puts metadata with the file `f` into the picture lock. The file is not in the store.
fn add(w: &World, key: &Opened, f: &Digest, title: &str) -> StoreId {
    let id = StoreId::random().unwrap();
    let m = meta(id, "2024/a.jpg", f, None, title);
    put(w, key, id, Part::Meta, m.to_toml(id).unwrap().as_bytes());
    id
}

/// 100 KB.
fn long_title() -> String {
    "word ".repeat(20_000)
}

/// The view has the items of its picture lock and no other one, with all their values and bytes. Nothing can change it.
#[test]
fn the_view_has_only_the_items_of_its_lock() {
    let w = World::new("view");
    let o = w.open();
    let id = rich(&w, &o);
    let z = item(&o.db, "z.jpg");
    let plains = w.plains();
    let (a, b) = (
        w.new_lock(&o, PASSWORD),
        w.new_lock(&o, "the second password"),
    );
    lock_ok(&o, &a, &[id]);
    lock_ok(&o, &b, &[z]);

    let v = open_view(&o, &a);
    let db = v.db();
    let all = items(db);
    assert_eq!(all.len(), 1);
    assert_eq!((fts(db, "secret"), fts(&o.db, "secret")), (1, 0));
    let c = db.reader().unwrap();
    let d = crate::item::details(&c, all[0]).unwrap().unwrap();
    assert_eq!(d.position, Some((1.5, 2.5)));
    assert_eq!(d.versions.len(), 2);
    assert_eq!(crate::grid::entries(&c).unwrap().len(), 1);
    let file = d.file.unwrap();
    assert!(plains.values().any(|p| *p == bytes(&v, &file)));
    let t = v.thumb(&file, |_| Ok(Mem::default())).unwrap().0;
    assert!(t.starts_with(b"THUMB FAKE"), "{t:?}");

    // No write reaches the database, and no work on files has a folder.
    assert!(c.execute_batch("DELETE FROM item").is_err());
    assert!(
        c.execute_batch("PRAGMA query_only = 0; DELETE FROM item")
            .is_err()
    );
    assert!(db.writer().call(|_| ()).recv().is_err());
    assert!(crate::trash::trash(db, &crate::trash::Desk::none(), &all).is_err());
    let nowhere = db.library_fd().unwrap();
    assert!(open_dirs(nowhere.as_fd(), Path::new("2024"), false).is_err());
    let r = lock(db, &o.thumbs, &Fake, &a, &all, &go());
    assert!(r.done.is_empty());
    assert_eq!(items(db), all);
    drop(c);

    let v = open_view(&o, &b);
    let file = file_of(v.db(), items(v.db())[0]);
    assert!(bytes(&v, &file).starts_with(b"FAKE"));
    // A file of the other view.
    let other = file_of(db, all[0]);
    let e = v.file(&other, |_| Ok(Mem::default())).unwrap_err();
    assert_eq!(e.kind, Kind::Missing);
    let e = v.file(&file_of(&o.db, id_of_none(&o)), |_| Ok(Mem::default()));
    assert_eq!(e.unwrap_err().kind, Kind::Missing);
}

/// An item of the library with a normal path.
fn id_of_none(o: &Open) -> i64 {
    exec(
        &o.db,
        "INSERT INTO file (rel_path, name, size, mtime, sha256, format) \
         VALUES (x'622e6a7067', 'b.jpg', 1, 1, zeroblob(32), 'jpeg'); \
         INSERT INTO item (id, kind, capture_ts, date_known, day) VALUES (900, 'photo', 1, 1, 0); \
         INSERT INTO version (item_id, file_id, seq, created_ts) SELECT 900, id, 0, 1 FROM file WHERE name = 'b.jpg'",
    );
    900
}

/// A crafted store has a new event, camera or lens in each item. The search for an equal row uses an index, so the time
/// does not grow with the square.
#[test]
fn the_view_finds_equal_rows_with_an_index() {
    let w = World::new("view-index");
    let o = w.open();
    let v = open_view(&o, &w.new_lock(&o, PASSWORD));
    let c = v.db().reader().unwrap();
    for table in ["camera", "lens", "trip", "event", "tag", "person"] {
        let mut s = c.prepare("SELECT name FROM pragma_table_info(?1)").unwrap();
        let all = s.query_map([table], |r| r.get::<_, String>(0)).unwrap();
        let all: Vec<_> = all.map(Result::unwrap).filter(|n| n != "id").collect();
        assert!(!all.is_empty(), "{table}");
        let q = format!(
            "EXPLAIN QUERY PLAN SELECT id FROM {table} WHERE {} IS 1",
            all.join(" IS 1 AND ")
        );
        let plan: String = c.query_row(&q, [], |r| r.get(3)).unwrap();
        // An index of only one column can have all rows in one value.
        let all = format!("INDEX same_{table} ");
        assert!(
            plan.contains(&all) || plan.contains("INDEX sqlite_autoindex_"),
            "{table}: {plan}"
        );
    }
}

/// Two locked pictures had the same path, one after the other. The view shows both. The frames of a burst are one set.
#[test]
fn equal_paths_and_bursts_open() {
    let w = World::new("view-paths");
    let o = w.open();
    let key = w.new_lock(&o, PASSWORD);
    for tag in ["one", "two"] {
        w.import(&o, &[("same.jpg", photo(MAY_1, tag))]);
        lock_ok(&o, &key, &[item(&o.db, "same.jpg")]);
    }
    w.import(
        &o,
        &[
            ("b1.jpg", photo(MAY_1 + 9, "b1")),
            ("b2.jpg", photo(MAY_1 + 99, "b2")),
        ],
    );
    let (b1, b2) = (item(&o.db, "b1.jpg"), item(&o.db, "b2.jpg"));
    exec(
        &o.db,
        &format!(
            "INSERT INTO burst (id, cover_id) VALUES (1, {b2}); UPDATE item SET burst_id = 1 WHERE id IN ({b1}, {b2})"
        ),
    );
    lock_ok(&o, &key, &[b1]);
    let v = open_view(&o, &key);
    let c = v.db().reader().unwrap();
    let names = |q: &str| -> Vec<String> {
        let mut s = c.prepare(q).unwrap();
        let r = s.query_map([], |r| r.get(0)).unwrap();
        r.map(Result::unwrap).collect()
    };
    assert_eq!(
        names("SELECT name FROM file WHERE name = 'same.jpg'").len(),
        2
    );
    let cover = "SELECT f.name FROM burst b JOIN version v ON v.item_id = b.cover_id JOIN file f ON f.id = v.file_id";
    assert_eq!(names(cover), ["b2.jpg"]);
    let all: BTreeSet<_> = items(v.db())
        .into_iter()
        .map(|i| bytes(&v, &file_of(v.db(), i)))
        .collect();
    assert_eq!(all.len(), 4);
}

/// VLT-023: the view writes no byte to a file system, also not to a temp file of SQLite. The child opens a view with 20 MB
/// of texts, reads a picture and a thumbnail into its own memory, and sorts 60 MB. It has a file size limit
/// of 0, so the kernel ends it at the first write to a file. The scan covers each folder that the child can use.
#[test]
fn an_open_view_leaves_no_plain_byte() {
    let w = World::new("view-scan");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    for d in ["tmp", "run"] {
        fs::create_dir(w.root.join(d)).unwrap();
    }
    assert!(scan(&w).len() >= 8, "control: {:?}", scan(&w));
    lock_ok(&o, &key, &[id]);
    let none = Digest {
        size: 1,
        sha256: [7; 32],
    };
    for _ in 0..200 {
        add(&w, &key, &none, &long_title());
    }
    drop((o, key));
    let run = |work: &str| {
        let mut c = w.command(work, "");
        for v in ["TMPDIR", "SQLITE_TMPDIR"] {
            c.env(v, w.root.join("tmp"));
        }
        c.env("XDG_RUNTIME_DIR", w.root.join("run"));
        c.output().unwrap()
    };
    let out = run("view");
    let text = String::from_utf8_lossy(&out.stdout);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && text.contains("view: open") && text.contains("child: done"),
        "{:?} {text} {log}",
        out.status
    );
    quiet("view", &out.stderr);
    // Two opens with other counts would tell a reader of the log about two picture locks.
    let told = log
        .lines()
        .find(|l| l.contains("view") || l.contains("items"));
    assert_eq!(told, None);
    assert_eq!(scan(&w), BTreeSet::from(["hash"]));
    // Control: the same sort on a normal database with temp files ends the child.
    let out = run("view write");
    assert_eq!(
        out.status.signal(),
        Some(rustix::process::Signal::XFSZ.as_raw())
    );
}

/// Temporary tables and a sort of 60 MB, far above the page cache. A title can have 100 kB: each row takes only its start.
fn large_sort(c: &rusqlite::Connection) {
    let n: i64 = c
        .query_row(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 60000), \
             s AS MATERIALIZED (SELECT i, coalesce((SELECT substr(title, 1, 100) FROM item), '') || hex(randomblob(500)) AS t FROM n) \
             SELECT count(*) FROM (SELECT DISTINCT t FROM s ORDER BY t DESC)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 60_000);
}

pub(super) fn view_child(w: &World, write: bool) {
    let o = w.open();
    let key = w.opened(PASSWORD);
    // The core dump of the control has no place.
    for r in [
        rustix::process::Resource::Core,
        rustix::process::Resource::Fsize,
    ] {
        rustix::process::setrlimit(
            r,
            rustix::process::Rlimit {
                current: Some(0),
                maximum: Some(0),
            },
        )
        .unwrap();
    }
    if write {
        let c = o.db.reader().unwrap();
        c.pragma_update(None, "temp_store", "file").unwrap();
        large_sort(&c);
        return;
    }
    let v = open_view(&o, &key);
    let all = items(v.db());
    assert_eq!(all.len(), 201);
    // The other items have no thumbnail.
    let mut files = all.into_iter().map(|i| file_of(v.db(), i));
    let file = files.find(|f| v.thumb(f, |_| Ok(Mem::default())).is_ok());
    let file = file.unwrap();
    let all = (
        bytes(&v, &file),
        v.thumb(&file, |_| Ok(Mem::default())).unwrap().0,
    );
    let c = v.db().reader().unwrap();
    large_sort(&c);
    // The scan while the view is open.
    assert_eq!(scan(w), BTreeSet::from(["hash"]));
    assert!(!all.0.is_empty() && !all.1.is_empty());
    println!("view: open");
    drop(c);
    assert!(v.close(|| ()));
    // The close of the library writes to it.
    std::mem::forget(o);
}

/// The order of the close: the stop, the helpers, the database, the key. Each reader and each read ends, and no new one
/// starts.
#[test]
fn a_close_ends_the_queries_and_the_reads_and_then_drops_the_key() {
    let w = World::new("view-close");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[id]);
    let v = Arc::new(open_view(&o, &key));
    let weak = Arc::downgrade(&key.key.0);
    drop(key);
    assert!(weak.upgrade().is_some(), "control: the view has the key");
    let file = file_of(v.db(), items(v.db())[0]);
    let (tx, rx) = mpsc::channel();

    let (db, started) = (v.db().clone(), tx.clone());
    let query = std::thread::spawn(move || {
        let c = db.reader().unwrap();
        started.send(()).unwrap();
        let endless = "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n) SELECT count(*) FROM n";
        c.query_row(endless, [], |r| r.get::<_, i64>(0))
            .unwrap_err()
    });
    /// Each write waits until the stop, as a slow decrypt.
    struct Slow(Arc<AtomicBool>, mpsc::Sender<()>);
    impl std::io::Write for Slow {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            let _ = self.1.send(());
            while !self.0.load(Ordering::Relaxed) {
                std::thread::yield_now();
            }
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl PrivateSink for Slow {}
    let (view, f) = (v.clone(), file.clone());
    let read = std::thread::spawn(move || {
        let slow = Slow(view.stop().clone(), tx);
        view.file(&f, |_| Ok(slow)).map(drop).unwrap_err()
    });
    rx.recv().unwrap();
    rx.recv().unwrap();

    let order = Mutex::new(Vec::new());
    let ended = v.close(|| {
        assert!(v.stop().load(Ordering::Relaxed), "the stop comes first");
        assert!(weak.upgrade().is_some(), "the key goes last");
        order.lock().unwrap().push("helpers");
    });
    assert!(ended);
    assert_eq!(*order.lock().unwrap(), ["helpers"]);
    assert!(weak.upgrade().is_none(), "the key is gone");
    assert!(query.join().unwrap().to_string().contains("interrupted"));
    assert_eq!(read.join().unwrap().kind, Kind::Cancelled);
    assert_eq!(v.db().reader().err().unwrap().kind, db::Kind::Cancelled);
    let e = v.file(&file, |_| Ok(Mem::default())).unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled);
    assert!(v.close(|| ()), "a second close does nothing");
}

/// A reader or a read that never ends does not stop the close. Its part goes when it ends.
#[test]
fn a_close_does_not_wait_for_ever() {
    let w = World::new("view-stuck");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[id]);
    let v = open_view(&o, &key);
    let weak = Arc::downgrade(&key.key.0);
    drop(key);
    assert!(!v.ended(), "the view is open");
    let reader = v.db().reader().unwrap();
    assert!(!v.close(|| ()));
    assert!(!v.ended(), "a reader is there");
    assert!(
        weak.upgrade().is_none(),
        "the key does not wait for the reader"
    );
    drop(reader);
    assert!(v.close(|| ()));
    a_read_that_hangs(&w, &o);
}

/// The sink of a read hangs, as a disk that gives no answer. The key goes when it ends.
fn a_read_that_hangs(w: &World, o: &Open) {
    struct Hangs(mpsc::Sender<()>, mpsc::Receiver<()>);
    impl std::io::Write for Hangs {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.send(()).unwrap();
            let _ = self.1.recv();
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    impl PrivateSink for Hangs {}
    let key = w.opened(PASSWORD);
    let v = Arc::new(open_view(o, &key));
    let weak = Arc::downgrade(&key.key.0);
    drop(key);
    let file = file_of(v.db(), items(v.db())[0]);
    let ((started, rx), (go, wait)) = (mpsc::channel(), mpsc::channel());
    let view = v.clone();
    let read = std::thread::spawn(move || {
        let r = view.file(&file, |_| Ok(Hangs(started, wait)));
        r.map(drop).unwrap_err()
    });
    rx.recv().unwrap();
    assert!(!v.close(|| ()) && !v.ended());
    assert!(weak.upgrade().is_some(), "control: the read has the key");
    assert!(!v.close(|| ()), "a second close tells the same");
    go.send(()).unwrap();
    assert_eq!(read.join().unwrap().kind, Kind::Cancelled);
    assert!(weak.upgrade().is_none() && v.ended());
}

/// VLT-025: a very large file gets no copy.
#[test]
fn copies_have_a_limit() {
    let kind = |sizes: &[u64]| check_copies(sizes).map_err(|e| e.kind);
    assert_eq!(kind(&[1, FILE_MAX]), Ok(()));
    assert_eq!(kind(&[1, FILE_MAX + 1]), Err(Kind::TooLarge));
}

/// VLT-024: a file of more than 1 GiB gives the message before a read. Its thumbnail shows.
#[test]
fn a_very_large_file_shows_only_its_thumbnail() {
    let w = World::new("view-large");
    let o = w.open();
    let key = w.new_lock(&o, PASSWORD);
    for (size, kind) in [
        ((1 << 30) + 1, Kind::TooLarge),
        (4 << 30, Kind::TooLarge),
        // Control: below the limit, the view looks for the file.
        (1000, Kind::Missing),
    ] {
        let id = StoreId::random().unwrap();
        let t = put(&w, &key, id, Part::Thumb, b"THUMB");
        let f = Digest {
            size,
            sha256: [size as u8; 32],
        };
        let m = meta(id, "2024/video.mp4", &f, Some(&t), "a video");
        put(&w, &key, id, Part::Meta, m.to_toml(id).unwrap().as_bytes());
        let v = open_view(&o, &key);
        let q = format!(
            "SELECT v.item_id FROM version v JOIN file f ON f.id = v.file_id WHERE f.size = {size}"
        );
        let file = file_of(v.db(), number(v.db(), &q));
        let e = v.file(&file, |_| -> std::io::Result<Mem> {
            assert!(size < 1 << 30, "no memory for a very large file");
            Ok(Mem::default())
        });
        let e = e.unwrap_err();
        assert_eq!(e.kind, kind, "{size}: {e:?}");
        assert_eq!(e.text.contains("Unlock the item for good"), size > 1 << 30);
        assert_eq!(v.thumb(&file, |_| Ok(Mem::default())).unwrap().0, b"THUMB");
    }
}

/// At a limit, the view opens with the items before it and tells it. With too little memory for one item, the open
/// gives a clear error. A damaged item and one with wrong rows do not stop the others.
#[test]
fn a_full_view_is_not_complete() {
    let w = World::new("view-full");
    let o = w.open();
    let key = w.new_lock(&o, PASSWORD);
    let f = Digest {
        size: 5,
        sha256: [7; 32],
    };
    let add = |title: &str| add(&w, &key, &f, title);
    // The only picture of the lock is damaged after the header. The view says so, also with the recovery key.
    let id = add("damaged").to_string();
    let only = w
        .lib()
        .join(".vernicia/vault")
        .join(&id[..2])
        .join(format!("{id}.m"));
    let mut b = fs::read(&only).unwrap();
    *b.last_mut().unwrap() ^= 1;
    fs::write(&only, b).unwrap();
    let by_key = Key::from_recovery(key.key.recovery().expose_secret()).unwrap();
    for k in [key.key.clone(), by_key] {
        let (_, found) = View::open(&o.db, k, stop()).unwrap();
        assert_eq!((found.items, found.bad, found.complete), (0, 1, true));
    }
    fs::remove_file(&only).unwrap();
    for _ in 0..200 {
        add(&long_title());
    }
    let open = |l: Limits| View::open_with(&o.db, key.key.clone(), stop(), &l);
    let normal = || Limits::default();
    let (_, all) = open(normal()).unwrap();
    assert_eq!(
        (all.items, all.bad, all.complete),
        (200, 0, true),
        "control"
    );
    for (what, l) in [
        (
            "metadata",
            Limits {
                meta: 10 << 20,
                ..normal()
            },
        ),
        (
            "pages",
            Limits {
                pages: 6000,
                ..normal()
            },
        ),
    ] {
        let (v, found) = open(l).unwrap();
        assert!(!found.complete, "{what}: {found:?}");
        assert!((64..200).contains(&found.items), "{what}: {found:?}");
        assert_eq!(items(v.db()).len(), found.items, "{what}");
        let c = v.db().reader().unwrap();
        let ok: String = c
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ok, "ok", "{what}");
        // An unlock of all pictures that show does not save the lock, and the text says so.
        v.by_password(w.opened(PASSWORD).slot);
        let own = w.lib().join(".vernicia/vault/slots").join(&key.slot.0);
        let good = fs::read(&own).unwrap();
        fs::remove_file(&own).unwrap();
        let e = v.set_password(&o.db, &o.thumbs, secret("short"), &stop());
        fs::write(&own, good).unwrap();
        let e = e.unwrap_err();
        assert!(
            e.kind == Kind::SlotGone && e.text.contains("only a part of the lock"),
            "{e:?}"
        );
        assert!(!e.text.contains("for good first"), "{e:?}");
    }
    let e = open(Limits {
        free: u64::MAX,
        ..normal()
    })
    .unwrap_err();
    assert_eq!(e.kind, Kind::Memory);
    let stopped = stop();
    stopped.store(true, Ordering::Relaxed);
    let e = View::open(&o.db, key.key.clone(), stopped).unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled);

    // An unknown column, and a file with other bytes.
    let id = StoreId::random().unwrap();
    let mut m = meta(id, "2024/a.jpg", &f, None, "t");
    m.rows.get_mut("item").unwrap()[0].insert("evil".into(), Value::Int(1));
    put(&w, &key, id, Part::Meta, m.to_toml(id).unwrap().as_bytes());
    // A changed byte in the data counts: the header shows that the item is of this lock. A changed byte in the header and
    // a cut header do not count: nothing tells which lock the item is of.
    for damage in ["data", "header", "cut"] {
        let id = add("damaged").to_string();
        let p = w
            .lib()
            .join(".vernicia/vault")
            .join(&id[..2])
            .join(format!("{id}.m"));
        let mut b = fs::read(&p).unwrap();
        match damage {
            "data" => *b.last_mut().unwrap() ^= 1,
            "header" => b[60] ^= 1,
            _ => b.truncate(60),
        }
        fs::write(&p, b).unwrap();
        let (_, found) = open(normal()).unwrap();
        let all = (found.items, found.bad, found.complete);
        assert_eq!(all, (200, 2, true), "{damage}");
    }
    let other = Key::generate();
    let (_, found) = View::open(&o.db, other, stop()).unwrap();
    assert_eq!((found.items, found.bad, found.complete), (0, 0, true));
}

/// The numbers of ARCHITECTURE.md, by hand and with a release build.
#[test]
#[ignore = "runs for minutes"]
fn the_time_to_open_a_large_store() {
    let w = World::new("view-time");
    let o = w.open();
    let key = w.new_lock(&o, PASSWORD);
    let status = |n: &str| -> u64 {
        let t = fs::read_to_string("/proc/self/status").unwrap();
        let l = t.lines().find_map(|l| l.strip_prefix(n)).unwrap();
        l.trim().trim_end_matches(" kB").parse::<u64>().unwrap() / 1024
    };
    let mut n = 0u64;
    for count in [1000, 10_000] {
        while n < count {
            n += 1;
            let id = StoreId::random().unwrap();
            let mut sha256 = [0; 32];
            sha256[..8].copy_from_slice(&n.to_be_bytes());
            let f = Digest { size: n, sha256 };
            let path = format!("2024/05/{:02}/IMG_{n}.jpg", n % 28 + 1);
            let m = meta(
                id,
                &path,
                &f,
                None,
                &format!("title {n} {}", "word ".repeat(100)),
            );
            put(&w, &key, id, Part::Meta, m.to_toml(id).unwrap().as_bytes());
        }
        let was = status("VmRSS:");
        fs::write("/proc/self/clear_refs", "5").unwrap();
        let t = Instant::now();
        let v = open_view(&o, &key);
        let time = t.elapsed();
        let (now, peak) = (status("VmRSS:"), status("VmHWM:"));
        let t = Instant::now();
        assert!(v.close(|| ()));
        let close = t.elapsed();
        println!(
            "{count} items: open {time:?}, memory +{} MB, peak +{} MB, close {close:?}",
            now - was,
            peak - was
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// VLT-004 from the view: the items of the view that the owner takes go into the library, a burst as one entry. The view
/// then shows only the others. A cancel and a close end the work, and the rest stays in the lock.
#[test]
fn an_unlock_from_the_view_takes_whole_entries() {
    let w = World::new("view-unlock");
    let o = w.open();
    let key = w.new_lock(&o, PASSWORD);
    let photos = ["a", "b1", "b2", "c"].map(|t| (format!("{t}.jpg"), t));
    for (i, (name, tag)) in photos.iter().enumerate() {
        w.import(&o, &[(name, photo(MAY_1 + i as i64, tag))]);
    }
    let [a, b1, b2, c] = photos.map(|(n, _)| item(&o.db, &n));
    exec(
        &o.db,
        &format!(
            "INSERT INTO burst (id, cover_id) VALUES (1, {b1}); UPDATE item SET burst_id = 1 WHERE id IN ({b1}, {b2})"
        ),
    );
    lock_ok(&o, &key, &[a, b1, c]);
    let v = open_view(&o, &key);
    let name = |id: i64| {
        let p = file_of(v.db(), id).rel_path;
        p.file_name().unwrap().to_str().unwrap().to_owned()
    };
    let shown = || -> Vec<_> {
        v.entries()
            .unwrap()
            .iter()
            .map(|e| (e.id, name(e.id)))
            .collect()
    };
    let names = |l: &[(i64, String)]| l.iter().map(|e| e.1.clone()).collect::<Vec<_>>();
    let all = shown();
    assert_eq!(names(&all), ["c.jpg", "b1.jpg", "a.jpg"]);

    let cancelled = AtomicBool::new(true);
    let r = v.unlock(&o.db, &o.thumbs, &[all[0].0], &cancelled).unwrap();
    assert_eq!(r.stopped.unwrap().kind, Kind::Cancelled);
    assert_eq!((r.done.len(), shown().len()), (0, 3));

    // The frame that is not the cover has damage: it stays, and the entry shows it.
    let c = v.db().reader().unwrap();
    let store = |n: &str| -> String {
        let q = "SELECT CAST(substr(rel_path, 1, 32) AS TEXT) FROM file WHERE name = ?1";
        c.query_row(q, [n], |r| r.get(0)).unwrap()
    };
    let id = store("b2.jpg");
    let dir = w.lib().join(".vernicia/vault").join(&id[..2]);
    let blob = dir.join(format!("{id}.0"));
    let good = fs::read(&blob).unwrap();
    fs::write(&blob, &good[..good.len() - 1]).unwrap();
    let r = v.unlock(&o.db, &o.thumbs, &[all[1].0], &NEVER).unwrap();
    assert_eq!((r.done.len(), r.failed.len()), (1, 1), "{r:?}");
    assert_eq!(r.done[0].0, all[1].0);
    let left = shown();
    assert_eq!(names(&left), ["c.jpg", "b2.jpg", "a.jpg"]);
    assert_eq!(r.failed[0].0, left[1].0);
    fs::write(&blob, good).unwrap();
    let r = v.unlock(&o.db, &o.thumbs, &[left[1].0], &NEVER).unwrap();
    assert_eq!((r.done.len(), r.failed.len()), (1, 0), "{r:?}");
    assert_eq!(r.done[0].0, left[1].0);
    assert_eq!(names(&shown()), ["c.jpg", "a.jpg"]);
    for n in ["b1.jpg", "b2.jpg"] {
        assert!(item(&o.db, n) > 0);
    }

    drop(c);
    v.stop().store(true, Ordering::Relaxed);
    let e = v.unlock(&o.db, &o.thumbs, &[all[0].0], &NEVER).unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled);
}

/// VLT-014: the slot file of a forgotten password is gone, and the recovery key still opens the lock. A new password then
/// adds one slot file and changes no other file of the store. It refuses while the journal has a row, and with no store
/// it makes none.
#[test]
fn a_view_by_the_recovery_key_adds_a_password() {
    let w = World::new("add-password");
    let o = w.open();
    let id = rich(&w, &o);
    let z = item(&o.db, "z.jpg");
    let photos = w.lib().join("2024");
    let plain = files_below(&photos);
    let (key, other) = (w.new_lock(&o, PASSWORD), w.new_lock(&o, "another password"));
    lock_ok(&o, &key, &[id, z]);
    let left = files_below(&photos);
    assert!(left.len() + 2 <= plain.len(), "control");
    let vault = w.lib().join(".vernicia/vault");
    fs::remove_file(vault.join("slots").join(&key.slot.0)).unwrap();
    let store = || files_below(&vault);
    let by_key = Key::from_recovery(key.key.recovery().expose_secret()).unwrap();
    let (v, found) = View::open(&o.db, by_key, stop()).unwrap();
    assert_eq!((found.items, found.bad), (2, 0));
    // The last way out: with no password at all, the pictures come back with the same bytes.
    let view_id = item(v.db(), "a.jpg");
    let r = v.unlock(&o.db, &o.thumbs, &[view_id], &NEVER).unwrap();
    assert!(
        r.done.len() == 1 && r.failed.is_empty() && r.stopped.is_none(),
        "{r:?}"
    );
    let now = files_below(&photos);
    assert_eq!(now.len(), plain.len() - 1);
    assert!(now.iter().all(|(p, b)| plain[p] == *b));
    let before = store();
    let add = |p: &str| v.set_password(&o.db, &o.thumbs, secret(p), &stop());
    assert_eq!(add("another password").unwrap_err().kind, Kind::InUse);
    assert_eq!(add("short").unwrap_err().kind, Kind::Short);
    let row = |q: &'static str| write(&o.db, move |tx| tx.execute_batch(q).map_err(sql)).unwrap();
    row(
        "INSERT INTO vault_op (direction, store_id, step) VALUES ('unlock', zeroblob(16), 'planned')",
    );
    assert_eq!(add("the new password").unwrap_err().kind, Kind::Waits);
    row("DELETE FROM vault_op");
    assert!(store() == before);
    let (how, sync) = add("the new password").unwrap();
    assert!(how == How::ByKey && sync.is_ok());
    let after = store();
    assert_eq!(after.len(), before.len() + 1);
    assert!(before.iter().all(|(p, b)| after[p] == *b));
    // The next one replaces it.
    assert!(v.has_password());
    let (how, sync) = add("the newest password").unwrap();
    assert!(how == How::Replaced && sync.is_ok());
    assert_eq!(store().len(), after.len());
    let old = w.vault().try_password(&secret("the new password"), &NEVER);
    assert!(old.unwrap().opened.is_none());
    assert!(w.opened("the newest password").key.same(&key.key));
    assert!(w.opened("another password").key.same(&other.key));
    let away = w.root.join("away");
    fs::rename(&vault, &away).unwrap();
    assert_eq!(add("one more password").unwrap_err().kind, Kind::Missing);
    assert!(!vault.exists());
    fs::rename(&away, &vault).unwrap();
    // Only the slot file of the view is away: this is another error.
    let slot = w.opened("the newest password").slot.0;
    fs::remove_file(vault.join("slots").join(slot)).unwrap();
    assert_eq!(add("short").unwrap_err().kind, Kind::SlotGone);
}

/// The bytes of each file below `dir`.
pub(super) fn files_below(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in fs::read_dir(dir).unwrap().map(Result::unwrap) {
        if e.file_type().unwrap().is_dir() {
            out.extend(files_below(&e.path()));
        } else {
            out.insert(e.path(), fs::read(e.path()).unwrap());
        }
    }
    out
}

/// VLT-012: a full cycle in each of three locks: a lock, a view, an unlock for good, a change of the password, and a new
/// password from the recovery key. After each step, each file of the two others has the same bytes, their passwords open
/// them, and all slot files have one time.
#[test]
fn a_full_cycle_in_one_lock_changes_no_file_of_another_one() {
    let w = World::new("cycle");
    let o = w.open();
    let names: Vec<_> = (0..9).map(|n| format!("p{n}.jpg")).collect();
    let photos: Vec<_> = (0i64..)
        .zip(&names)
        .map(|(n, name)| (name.as_str(), photo(MAY_1 + n * 1000, name)))
        .collect();
    w.import(&o, &photos);
    let ids: Vec<_> = names.iter().map(|n| item(&o.db, n)).collect();
    let vault = w.lib().join(".vernicia/vault");
    // The passwords that open each lock now.
    let mut passwords: Vec<Vec<String>> = Vec::new();
    let mut keys = Vec::new();
    for n in 0..3 {
        let p = format!("password number {n}");
        let key = w.new_lock(&o, &p);
        lock_ok(&o, &key, &ids[n * 2..n * 2 + 2]);
        passwords.push(vec![p]);
        keys.push(key);
    }
    // The files of the lock `n` by path, and the count of its pictures.
    let own = |n: usize, passwords: &[Vec<String>]| {
        let key = &keys[n].key;
        let v = w.vault();
        let mut names: Vec<String> = passwords[n]
            .iter()
            .map(|p| {
                let o = w.opened(p);
                assert!(o.key.same(key) && !o.second, "{p}");
                o.slot.0
            })
            .collect();
        let mut all = v.ids().unwrap();
        all.retain(|id| v.read_meta(key, *id, &NEVER).is_ok());
        names.extend(all.iter().map(ToString::to_string));
        let mut files = files_below(&vault);
        files.retain(|p, _| {
            let f = p.file_name().unwrap().to_str().unwrap();
            names.iter().any(|n| f.starts_with(n.as_str()))
        });
        assert!(files.len() > all.len() * 2, "control");
        (files, all.len())
    };
    let steps = ["lock", "view", "unlock", "change", "key"];
    for n in 0..3 {
        for step in steps {
            let others: Vec<_> = (0..3).filter(|m| *m != n).collect();
            let before: Vec<_> = others.iter().map(|m| own(*m, &passwords)).collect();
            let newest = w.opened(passwords[n].last().unwrap());
            let set = |v: &View, p: &str| v.set_password(&o.db, &o.thumbs, secret(p), &stop());
            match step {
                "lock" => drop(lock_ok(&o, &newest, &ids[6 + n..7 + n])),
                "view" => {
                    let v = open_view(&o, &newest);
                    let all = items(v.db());
                    assert_eq!(all.len(), 3);
                    for i in all {
                        assert!(!bytes(&v, &file_of(v.db(), i)).is_empty());
                    }
                }
                "unlock" => {
                    let v = open_view(&o, &newest);
                    let one = items(v.db())[0];
                    let r = v.unlock(&o.db, &o.thumbs, &[one], &NEVER).unwrap();
                    assert_eq!((r.done.len(), r.failed.len()), (1, 0));
                }
                "change" => {
                    let v = open_view(&o, &newest);
                    v.by_password(newest.slot);
                    let p = format!("changed password {n}");
                    set(&v, &p).unwrap().1.unwrap();
                    let old = passwords[n].pop().unwrap();
                    let t = w.vault().try_password(&secret(&old), &NEVER).unwrap();
                    assert!(t.opened.is_none(), "{old}");
                    passwords[n].push(p);
                }
                _ => {
                    let v = open_view(&o, &newest);
                    let p = format!("password by the key {n}");
                    set(&v, &p).unwrap().1.unwrap();
                    passwords[n].push(p);
                }
            }
            let after: Vec<_> = others.iter().map(|m| own(*m, &passwords)).collect();
            assert!(after == before, "{step} in the lock {n}");
            let count = own(n, &passwords).1;
            assert_eq!(
                count,
                if matches!(step, "lock" | "view") {
                    3
                } else {
                    2
                }
            );
            let times: BTreeSet<_> = fs::read_dir(vault.join("slots"))
                .unwrap()
                .map(|e| e.unwrap().metadata().unwrap().modified().unwrap())
                .collect();
            assert_eq!(times.len(), 1, "{step}");
        }
    }
    assert_eq!(items(&o.db).len(), 3);
}

/// VLT-013: the view is open, and its slot file goes, or a sync program brings the one of another computer. The view then
/// has the last key of the pictures: a new password adds a slot file. When this fails, the text says to unlock the
/// pictures before the close.
#[test]
fn a_view_whose_slot_file_is_gone_gets_a_new_one() {
    let w = World::new("slot-gone");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[id]);
    let slots = w.lib().join(".vernicia/vault/slots");
    let own = slots.join(&key.slot.0);
    let good = fs::read(&own).unwrap();
    let v = open_view(&o, &key);
    v.by_password(w.opened(PASSWORD).slot);
    let set = |v: &View, p: &str| v.set_password(&o.db, &o.thumbs, secret(p), &stop());
    let fails = |v: &View, p: &str| {
        let e = set(v, p).unwrap_err();
        assert!(
            e.text.contains("Unlock the pictures for good first."),
            "{e:?}"
        );
        assert_eq!(e.kind, Kind::SlotGone);
        e.text
    };
    assert!(!v.slot_gone());
    assert_eq!(set(&v, "short").unwrap_err().kind, Kind::Short, "control");
    fs::remove_file(&own).unwrap();
    assert!(v.slot_gone());
    assert!(fails(&v, "short").contains("12 characters"));
    // The view closes during the change. The error still tells that the old password opens nothing.
    let closed = open_view(&o, &key);
    fs::write(&own, &good).unwrap();
    closed.by_password(w.opened(PASSWORD).slot);
    assert!(closed.close(|| ()));
    let e = set(&closed, "the new password").unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled, "control");
    fs::remove_file(&own).unwrap();
    fails(&closed, "the new password");
    let cancel = Arc::new(AtomicBool::new(true));
    let e = v.set_password(&o.db, &o.thumbs, secret("the new password"), &cancel);
    assert!(!e.unwrap_err().text.contains("cancelled"));
    // The largest number of slot files.
    let mut more = Vec::new();
    while w.names("vault/slots").len() < slots::SLOTS_MAX {
        let p = slots.join(hex(&random::<16>().unwrap()));
        fs::write(&p, &good[..200]).unwrap();
        more.push(p);
    }
    assert!(fails(&v, "the new password").contains("largest possible number"));
    let by_key = open_view(&o, &key);
    let e = set(&by_key, "the new password").unwrap_err();
    assert!(
        e.kind == Kind::TooMany && e.text.ends_with("Keep the recovery key."),
        "{e:?}"
    );
    drop(by_key);
    more.iter().for_each(|p| fs::remove_file(p).unwrap());

    let before = files_below(&slots);
    let (how, sync) = set(&v, "the new password").unwrap();
    assert!(how == How::SlotGone && sync.is_ok() && !v.slot_gone());
    let after = files_below(&slots);
    assert_eq!(after.len(), before.len() + 1);
    assert!(before.iter().all(|(p, b)| after[p] == *b));
    assert!(w.opened("the new password").key.same(&key.key));
    // The slot file of another computer comes to the name of the view. It stays, and the two passwords open the lock.
    let mine = slots.join(w.opened("the new password").slot.0);
    fs::write(&mine, &good).unwrap();
    assert!(v.slot_gone());
    assert_eq!(set(&v, "one more password").unwrap().0, How::SlotGone);
    for p in [PASSWORD, "one more password"] {
        assert!(w.opened(p).key.same(&key.key), "{p}");
    }

    // A flush fails after the new file has its name: the change is done, and the value tells it.
    let fault = &super::super::super::tests::SYNC_FAULT;
    fault.set(Some(Errno::IO));
    let r = set(&v, "the last password");
    fault.set(None);
    let (how, sync) = r.unwrap();
    assert!(how == How::Replaced && sync.is_err() && !v.slot_gone());
    assert!(w.opened("the last password").key.same(&key.key));
}
