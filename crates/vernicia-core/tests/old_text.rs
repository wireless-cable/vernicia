//! The database and the thumbnail cache keep no part of a deleted text or picture (VLT-002), and the work before the
//! first picture lock removes the parts that an older version left. The scans read the raw files. Generated rows only.

#![cfg(feature = "vault")]

use std::collections::HashMap;
use std::fs;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use rusqlite::{Connection, OptionalExtension, params};
use vernicia_core::db::{self, DIR, Db, FILE, Kind, MIGRATIONS, latest, refresh_fts, user_version};
use vernicia_core::pool::{Class, Pool};
use vernicia_core::thumbs::{self, Source, Thumbs};
use vernicia_core::vault::slots::{FreePassword, new_lock, prepare_library};
use vernicia_core::vault::{self, Key};

/// The items of a library, and the ones that the tests delete.
const ITEMS: i64 = 400;
fn goes(i: i64) -> bool {
    i % 40 == 7
}

fn library(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("old-text-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join(DIR)).unwrap();
    dir
}

fn state() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("state")
}

fn open(lib: &Path) -> Result<Db, db::Error> {
    Db::open_at(lib, &state())
}

fn db_path(lib: &Path) -> PathBuf {
    lib.join(DIR).join(FILE)
}

/// Eight letters that no other call gives. The index has them as one word.
fn word(i: i64, field: i64) -> String {
    let mut z = (i as u64 * 64 + field as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z ^= z >> 27;
    (0..8)
        .map(|_| {
            let c = b'a' + (z % 26) as u8;
            z /= 26;
            c as char
        })
        .collect()
}

/// The values of an item that are no text: the capture time (after the year 2038, so that SQLite stores 6 bytes), the
/// position and the perceptual hash.
fn numbers(i: i64) -> (i64, f64, f64, i64) {
    let bits = |f| i64::from_be_bytes(word(i, f).as_bytes().try_into().unwrap());
    (
        5_000_000_000 + i * 1_000_003,
        10.0 + i as f64 * 0.012_345_678,
        20.0 + i as f64 * 0.023_456_789,
        bits(60),
    )
}

/// The names of the values of item `i` and their bytes in a database file.
fn markers(i: i64) -> Vec<(&'static str, Vec<u8>)> {
    let (ts, lat, lon, phash) = numbers(i);
    let text = |f| word(i, f).into_bytes();
    let near = |v: f64| (v as f32).to_be_bytes();
    vec![
        ("name", text(0)),
        ("title", text(1)),
        ("old title", text(2)),
        ("description", text(3)),
        ("tag", text(4)),
        ("person", text(5)),
        ("caption", text(6)),
        ("event", text(7)),
        ("sha256", text(8).repeat(4)),
        ("capture time", ts.to_be_bytes()[2..].to_vec()),
        ("latitude", lat.to_be_bytes().to_vec()),
        ("longitude", lon.to_be_bytes().to_vec()),
        // The R*Tree has the position as 32-bit numbers. The low bits of the two limits can differ.
        (
            "position in the tree",
            [&near(lat)[..], &near(lon)[..]].concat(),
        ),
        ("perceptual hash", phash.to_be_bytes().to_vec()),
    ]
}

/// Adds the items `from..to`. Each one gets its values, and then a new title in place of the old one.
fn fill(c: &mut Connection, from: i64, to: i64) {
    let tx = c.transaction().unwrap();
    for i in from..to {
        let (ts, lat, lon, phash) = numbers(i);
        let w = |f| word(i, f);
        let id = |sql: &str, p: &[&dyn rusqlite::ToSql]| {
            tx.execute(sql, p).unwrap();
            tx.last_insert_rowid()
        };
        let event = id(
            "INSERT INTO event (name, source) VALUES (?1, 'owner')",
            &[&w(7)],
        );
        id(
            "INSERT INTO item (id, kind, capture_ts, date_known, day, lat, lon, title, description, event_id) \
             VALUES (?1, 'photo', ?2, 1, 0, ?3, ?4, ?5, ?6, ?7)",
            &[&i, &ts, &lat, &lon, &w(2), &w(3), &event],
        );
        let file = id(
            "INSERT INTO file (rel_path, name, size, mtime, sha256, format, phash) VALUES (?1, ?2, 1, 0, ?3, 'jpeg', ?4)",
            &[
                &format!("2024/{}.jpg", w(0)).into_bytes(),
                &w(0),
                &w(8).into_bytes().repeat(4),
                &phash,
            ],
        );
        id(
            "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, 0, ?2, 0)",
            &[&i, &file],
        );
        let tag = id("INSERT INTO tag (name) VALUES (?1)", &[&w(4)]);
        id(
            "INSERT INTO item_tag (item_id, tag_id, source) VALUES (?1, ?2, 'owner')",
            &[&i, &tag],
        );
        let person = id("INSERT INTO person (name) VALUES (?1)", &[&w(5)]);
        id(
            "INSERT INTO face (item_id, box_x, box_y, box_w, box_h, confidence, person_id, status, model_id) \
             VALUES (?1, 0, 0, 1, 1, 1, ?2, 'accepted', 'm')",
            &[&i, &person],
        );
        id(
            "INSERT INTO caption (item_id, model_id, text) VALUES (?1, 'm', ?2)",
            &[&i, &w(6)],
        );
        refresh_fts(&tx, i).unwrap();
        tx.execute("UPDATE item SET title = ?2 WHERE id = ?1", params![i, w(1)])
            .unwrap();
        tx.execute(
            "INSERT INTO history (ts, item_id, field, old_value, new_value, origin) VALUES (0, ?1, 'title', ?2, ?3, 'owner')",
            params![i, w(2), w(1)],
        )
        .unwrap();
        refresh_fts(&tx, i).unwrap();
    }
    tx.commit().unwrap();
}

/// Deletes the rows of the items of [`goes`], as the lock of an item does. The trigger of the history goes and comes
/// back in the same transaction.
fn delete(c: &mut Connection) {
    let tx = c.transaction().unwrap();
    let trigger: String = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'history_no_delete'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    tx.execute_batch("DROP TRIGGER history_no_delete").unwrap();
    for i in (1..=ITEMS).filter(|i| goes(*i)) {
        let mut parts = vec![];
        for q in [
            "SELECT 'DELETE FROM event WHERE id = ' || event_id FROM item WHERE id = ?1",
            "SELECT 'DELETE FROM tag WHERE id = ' || tag_id FROM item_tag WHERE item_id = ?1",
            "SELECT 'DELETE FROM person WHERE id = ' || person_id FROM face WHERE item_id = ?1",
        ] {
            parts.push(tx.query_row(q, [i], |r| r.get::<_, String>(0)).unwrap());
        }
        tx.execute("DELETE FROM item WHERE id = ?1", [i]).unwrap();
        tx.execute("DELETE FROM history WHERE item_id = ?1", [i])
            .unwrap();
        for p in parts {
            tx.execute_batch(&p).unwrap();
        }
    }
    tx.execute_batch(&trigger).unwrap();
    tx.commit().unwrap();
}

/// The names of the values of the deleted items that the raw files of the database still have.
fn left(lib: &Path) -> Vec<&'static str> {
    let bytes: Vec<u8> = ["", "-wal", "-shm", "-journal"]
        .iter()
        .flat_map(|s| fs::read(format!("{}{s}", db_path(lib).display())).unwrap_or_default())
        .collect();
    let mut by_start: HashMap<[u8; 4], Vec<_>> = HashMap::new();
    for m in (1..=ITEMS).filter(|i| goes(*i)).flat_map(markers) {
        by_start
            .entry(m.1[..4].try_into().unwrap())
            .or_default()
            .push(m);
    }
    let mut out = Vec::new();
    for at in 0..bytes.len().saturating_sub(3) {
        let start: [u8; 4] = bytes[at..at + 4].try_into().unwrap();
        for (name, m) in by_start.get(&start).into_iter().flatten() {
            if bytes[at..].starts_with(m) {
                out.push(*name);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    out
}

fn all_names() -> Vec<&'static str> {
    let mut all: Vec<_> = markers(7).into_iter().map(|(n, _)| n).collect();
    all.sort_unstable();
    all
}

/// A connection with no setting of vernicia, to a database of schema version `v`.
fn raw(lib: &Path, v: usize) -> Connection {
    let mut c = Connection::open(db_path(lib)).unwrap();
    c.pragma_update(None, "journal_mode", "WAL").unwrap();
    c.pragma_update(None, "foreign_keys", true).unwrap();
    db::migrate(&mut c, &lib.join(DIR), &MIGRATIONS[..v]).unwrap();
    c
}

/// A library of schema version 4 whose deleted items left parts in the free pages and in the index.
fn old_library(name: &str) -> PathBuf {
    let lib = library(name);
    let mut c = raw(&lib, 4);
    for k in 0..10 {
        fill(&mut c, 1 + k * ITEMS / 10, 1 + (k + 1) * ITEMS / 10);
    }
    delete(&mut c);
    drop(c);
    // The control of each scan: without the settings of version 5, a delete leaves the values in the file.
    assert_eq!(left(&lib), all_names());
    lib
}

fn no_cancel() -> Arc<AtomicBool> {
    Arc::new(AtomicBool::new(false))
}

/// Each kept item has its rows, and the index finds it. The two integrity checks pass.
fn rows(db: &Db) {
    db.writer()
        .call(|c| check_rows(c))
        .recv()
        .expect("the rows");
}

fn check_rows(c: &Connection) {
    let n = |sql: &str| -> i64 { c.query_row(sql, [], |r| r.get(0)).unwrap() };
    let kept = (1..=ITEMS).filter(|i| !goes(*i)).count() as i64;
    let found = [
        "SELECT count(*) FROM item",
        "SELECT count(*) FROM file",
        "SELECT count(*) FROM history",
        "SELECT count(*) FROM item_geo",
        "SELECT count(*) FROM item_fts",
    ]
    .map(n);
    assert_eq!(found, [kept; 5]);
    let hits = (1..=ITEMS)
        .filter(|i| !goes(*i))
        .flat_map(|i| [(i, word(i, 1)), (i, word(i, 5))])
        .map(|(i, w)| {
            c.query_row(
                "SELECT rowid = ?2 FROM item_fts WHERE item_fts MATCH ?1",
                params![w, i],
                |r| r.get(0),
            )
            .unwrap()
        })
        .collect::<Vec<i64>>();
    assert!(hits.iter().all(|h| *h == 1));
    let check: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
    c.execute_batch("INSERT INTO item_fts (item_fts) VALUES ('integrity-check')")
        .unwrap();
}

/// The value of the option `secure-delete` of the index.
fn sign(lib: &Path) -> Option<i64> {
    Connection::open(db_path(lib))
        .unwrap()
        .query_row(
            "SELECT v FROM item_fts_config WHERE k = 'secure-delete'",
            [],
            |r| r.get(0),
        )
        .optional()
        .unwrap()
}
/// The sign that the work is done.
const DONE: Option<i64> = Some(2);

/// After the work, the delete of items leaves no value in the files after the checkpoint. The schema compare of the next
/// open passes, so the trigger of the history is the same again. Controls: without
/// `secure_delete`, or in a new library without the work, values stay.
#[test]
fn a_deleted_item_leaves_no_value() {
    for (secure, index) in [(true, true), (false, true), (true, false)] {
        let lib = library(&format!("new-{secure}-{index}"));
        let db = open(&lib).unwrap();
        assert_eq!(sign(&lib), None);
        if index {
            assert!(db.drop_old_text(&no_cancel()).unwrap());
            assert_eq!(sign(&lib), DONE);
        }
        db.writer()
            .call(move |c| {
                if !secure {
                    c.pragma_update(None, "secure_delete", false).unwrap();
                }
                for k in 0..10 {
                    fill(c, 1 + k * ITEMS / 10, 1 + (k + 1) * ITEMS / 10);
                }
                delete(c);
            })
            .recv()
            .unwrap();
        drop(db);
        let found = left(&lib);
        match (secure, index) {
            (true, true) => assert_eq!(found, [""; 0]),
            (false, _) => assert!(found.contains(&"capture time"), "{found:?}"),
            (_, false) => assert!(found.contains(&"title"), "{found:?}"),
        }
        let db = open(&lib).unwrap();
        rows(&db);
    }
}

/// VLT-010: the work before the first picture lock removes each value that an older version left. Each other row stays.
#[test]
fn the_work_before_the_first_lock_removes_old_values() {
    let lib = old_library("first");
    let db = open(&lib).unwrap();
    assert!(db.drop_old_text(&no_cancel()).unwrap());
    assert_eq!(left(&lib), [""; 0]);
    rows(&db);
    // The settings of the write connection are the ones of the open again.
    let settings = db
        .writer()
        .call(|c| {
            ["secure_delete", "temp_store", "foreign_keys"].map(|p| {
                c.pragma_query_value(None, p, |r| r.get::<_, i64>(0))
                    .unwrap()
            })
        })
        .recv()
        .unwrap();
    assert_eq!(settings, [1, 0, 1]);
    drop(db);
    assert_eq!(
        user_version(&raw(&lib, MIGRATIONS.len())).unwrap(),
        latest()
    );
    // The mark of the integrity check is good: the VACUUM is a write of this connection.
    rows(&open(&lib).unwrap());
}

/// A cancel stops the work inside the first transaction. The database is complete, and a second try does the work.
#[test]
fn a_cancel_leaves_a_complete_database() {
    let lib = old_library("cancel");
    let db = open(&lib).unwrap();
    let cancel = Arc::new(AtomicBool::new(true));
    assert_eq!(db.drop_old_text(&cancel).unwrap_err().kind, Kind::Cancelled);
    rows(&db);
    assert!(!left(&lib).is_empty(), "control: no work was done");
    assert_eq!(sign(&lib), None);
    // The cancel does not stop a later statement of the same connection.
    db.writer()
        .call(|c| c.execute_batch("UPDATE item SET rating = 1"))
        .recv()
        .unwrap()
        .unwrap();
    assert!(db.drop_old_text(&no_cancel()).unwrap());
    assert_eq!(left(&lib), [""; 0]);
}

/// The work runs one time: a cancel does not stop the second call, because it does not start the work. Another connection
/// that wrote the index before the work also gets the option.
#[test]
fn the_work_runs_one_time_for_all_connections() {
    let lib = library("once");
    let (db, other) = (open(&lib).unwrap(), open(&lib).unwrap());
    let run = |f: fn(&mut Connection)| other.writer().call(f).recv().unwrap();
    run(|c| fill(c, 1, ITEMS / 2));
    assert!(db.drop_old_text(&no_cancel()).unwrap());
    run(|c| fill(c, ITEMS / 2, ITEMS + 1));
    run(delete);
    assert!(db.drop_old_text(&Arc::new(AtomicBool::new(true))).unwrap());
    assert_eq!(left(&lib), [""; 0]);
    rows(&db);
}

/// The other process of the two tests below: it holds a read or a write transaction until its input ends.
#[test]
fn other_process_child() {
    let Some(lib) = std::env::var_os(OTHER) else {
        return;
    };
    let c = Connection::open(db_path(Path::new(&lib))).unwrap();
    let begin = std::env::var(BEGIN).unwrap();
    c.execute_batch(&begin).unwrap();
    println!("ready");
    let _ = std::io::Read::read(&mut std::io::stdin(), &mut [0]);
}
const OTHER: &str = "VERNICIA_OLD_TEXT_OTHER";
const BEGIN: &str = "VERNICIA_OLD_TEXT_BEGIN";

fn other_process(lib: &Path, begin: &str) -> std::process::Child {
    use std::io::BufRead;
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "other_process_child", "--nocapture"])
        .env(OTHER, lib)
        .env(BEGIN, begin)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    while !line.ends_with("ready\n") {
        line.clear();
        assert!(out.read_line(&mut line).unwrap() > 0, "the child ended");
    }
    // The pipe stays open for the last lines of the child.
    child.stdout = Some(out.into_inner());
    child
}

fn end(mut child: std::process::Child) {
    drop(child.stdin.take());
    child.wait().unwrap();
}

/// A reader in another process stops the checkpoint: the call says it, and the old values stay in the database file. The
/// next open moves the pages. `db` stays open until then, so its close does not do it.
#[test]
fn an_open_reader_stops_only_the_checkpoint() {
    let lib = old_library("reader");
    let db = open(&lib).unwrap();
    let reader = other_process(&lib, "BEGIN; SELECT count(*) FROM item");
    assert!(!db.drop_old_text(&no_cancel()).unwrap());
    assert!(!left(&lib).is_empty());
    rows(&db);
    // While the reader is there, an open does not wait and does not fail.
    drop(open(&lib).unwrap());
    assert!(!left(&lib).is_empty());
    end(reader);
    let next = open(&lib).unwrap();
    assert_eq!(left(&lib), [""; 0]);
    drop(next);
    drop(db);
}

/// A write transaction of another process gives `Busy`, and nothing changes. After its end, the work runs.
#[test]
fn a_writer_in_another_process_gives_busy() {
    let lib = old_library("writer");
    let db = open(&lib).unwrap();
    let writer = other_process(&lib, "BEGIN IMMEDIATE");
    assert_eq!(db.drop_old_text(&no_cancel()).unwrap_err().kind, Kind::Busy);
    end(writer);
    rows(&db);
    assert!(db.drop_old_text(&no_cancel()).unwrap());
    assert_eq!(left(&lib), [""; 0]);
}

/// The child of the two tests below: does the work, and prints the kind of its error.
#[cfg(feature = "it")]
#[test]
fn work_child() {
    let Some(lib) = std::env::var_os(WORK) else {
        return;
    };
    let db = open(Path::new(&lib)).unwrap();
    if let Some(limit) = std::env::var(LIMIT).ok().and_then(|l| l.parse().ok()) {
        let limit = rustix::process::Rlimit {
            current: Some(limit),
            maximum: None,
        };
        rustix::process::setrlimit(rustix::process::Resource::Fsize, limit).unwrap();
    }
    println!(
        "work: {:?}",
        db.drop_old_text(&no_cancel()).map_err(|e| e.kind)
    );
    // No close: the state of the files is the state after a stop.
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).unwrap();
    std::process::abort();
}
#[cfg(feature = "it")]
const WORK: &str = "VERNICIA_OLD_TEXT_WORK";
#[cfg(feature = "it")]
const LIMIT: &str = "VERNICIA_OLD_TEXT_LIMIT";

/// The output of the child with an ignored SIGXFSZ: a write above the limit gives an error, as on a full disk.
#[cfg(feature = "it")]
fn work(lib: &Path, point: &str, limit: &str) -> String {
    let out = std::process::Command::new("sh")
        .args(["-c", "trap '' XFSZ; exec \"$@\"", "sh"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "work_child", "--nocapture"])
        .env(WORK, lib)
        .env(LIMIT, limit)
        .env(vernicia_failpoint::ENV, point)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr)
}

/// A kill at each step of the work leaves a complete database, and the next try ends the work.
#[cfg(feature = "it")]
#[test]
fn a_kill_at_each_step_leaves_a_complete_database() {
    for point in [
        "old-text-in-index",
        "old-text-after-index",
        "old-text-in-vacuum",
        "old-text-after-vacuum",
        "old-text-after-sign",
        "old-text-after-checkpoint",
    ] {
        let lib = old_library(&format!("kill-{point}"));
        let out = work(&lib, point, "");
        assert!(out.contains(&format!("failpoint {point}: abort")), "{out}");
        assert_eq!(
            left(&lib).is_empty(),
            point == "old-text-after-checkpoint",
            "{point}"
        );
        let signed = point.contains("sign") || point.contains("checkpoint");
        assert_eq!(sign(&lib) == DONE, signed, "{point}");
        let db = open(&lib).unwrap();
        rows(&db);
        // After the VACUUM, the open alone removes the old pages.
        assert_eq!(
            left(&lib).is_empty(),
            point.contains("after-vacuum") || signed,
            "{point}"
        );
        assert!(db.drop_old_text(&no_cancel()).unwrap());
        assert_eq!(left(&lib), [""; 0], "{point}");
        assert_eq!(sign(&lib), DONE);
    }
}

/// A write that fails in the index and in the VACUUM: an error, and the database is complete. The control: a large limit
/// gives no error.
#[cfg(feature = "it")]
#[test]
fn a_failed_write_leaves_a_complete_database() {
    let lib = old_library("full");
    drop(open(&lib).unwrap());
    let size = fs::metadata(db_path(&lib)).unwrap().len();
    // The -wal gets the new index first and then the database.
    for limit in [40_000, size / 4, size / 2, size] {
        let out = work(&lib, "", &limit.to_string());
        assert!(out.contains("work: Err("), "{limit} of {size}: {out}");
        let db = open(&lib).unwrap();
        rows(&db);
    }
    let out = work(&lib, "", &(size * 4).to_string());
    assert!(out.contains("work: Ok(true)"), "{out}");
    assert_eq!(left(&lib), [""; 0]);
}

/// Makes the same thumbnail for each file.
struct Fake;
impl thumbs::Generator for Fake {
    fn thumb(&mut self, _: BorrowedFd<'_>, _: u32) -> Result<thumbs::Thumb, thumbs::GenError> {
        Ok(thumbs::Thumb {
            jpeg: THUMB.to_vec(),
            phash: [1; 8],
        })
    }
}
const THUMB: &[u8] = b"the bytes of a thumbnail of an older version";

fn cache(lib: &Path) -> Thumbs {
    let pool = Arc::new(Pool::with_helpers(vec![Fake]).unwrap());
    Thumbs::open(&lib.join("cache"), thumbs::DEFAULT_CAP, pool).unwrap()
}

/// Gives `lib` a thumbnail cache of version 3 with one thumbnail.
fn old_cache(lib: &Path) {
    let file = lib.join("a.jpg");
    fs::write(&file, b"a").unwrap();
    let m = fs::metadata(&file).unwrap();
    let source = Source::Path {
        path: file,
        size: 1,
        mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let t = cache(lib);
    t.request([1; 32], source, Class::VisibleThumbnail, move |r| {
        tx.send(r.map(drop)).unwrap();
    });
    rx.recv().unwrap().unwrap();
    drop(t);
    Connection::open(lib.join("cache/thumbs.db"))
        .unwrap()
        .pragma_update(None, "user_version", 3)
        .unwrap();
    assert!(has_thumb(lib));
}

fn has_thumb(lib: &Path) -> bool {
    ["", "-wal"].iter().any(|s| {
        fs::read(lib.join(format!("cache/thumbs.db{s}")))
            .is_ok_and(|b| b.windows(THUMB.len()).any(|w| w == THUMB))
    })
}

/// A new picture lock of `lib`, with the work before it.
fn new_picture_lock(
    lib: &Path,
    password: &str,
    cancel: &Arc<AtomicBool>,
) -> Result<(), vault::Error> {
    let (db, thumbs) = (open(lib).unwrap(), cache(lib));
    // As the program does at the open. A new lock holds `.vernicia`, so no new id file can come then.
    db.library_id().unwrap();
    let dotv = fs::File::open(lib.join(DIR)).unwrap();
    let never = AtomicBool::new(false);
    let store = vault::Vault::open(dotv.as_fd())?;
    let free = FreePassword::check(store.as_ref(), password.to_owned().into(), &never)?;
    let prepare = || {
        assert!(!lib.join(DIR).join("vault.new").exists());
        prepare_library(&db, &thumbs, cancel)
    };
    new_lock(dotv.as_fd(), &Key::generate(), free, &prepare, &never).map(drop)
}

fn first_lock(lib: &Path, cancel: &Arc<AtomicBool>) -> Result<(), vault::Error> {
    new_picture_lock(lib, "a password of the test", cancel)
}

/// VLT-010: the first picture lock removes the old values from the database and the old thumbnail cache, and then makes
/// the store. When this work stops, no store is there. The next
/// picture lock finds the work done.
#[test]
fn the_first_lock_does_the_work_before_the_store() {
    let lib = old_library("lock");
    old_cache(&lib);
    let store = lib.join(DIR).join("vault");
    let e = first_lock(&lib, &Arc::new(AtomicBool::new(true))).unwrap_err();
    assert_eq!(e.kind, vault::Kind::Cancelled);
    assert!(!store.exists() && !lib.join(DIR).join("vault.new").exists());
    assert!(has_thumb(&lib) && !left(&lib).is_empty());

    first_lock(&lib, &no_cancel()).unwrap();
    assert!(store.exists());
    assert_eq!(left(&lib), [""; 0]);
    assert!(!has_thumb(&lib));
    rows(&open(&lib).unwrap());

    new_picture_lock(&lib, "another password of the test", &no_cancel()).unwrap();
    assert_eq!(left(&lib), [""; 0]);
}

/// VLT-002: a restored old backup and a rebuilt database have no sign. The next lock does the work again, also when the
/// store is there. An error of the work leaves the slot files as they were.
#[test]
fn a_restored_or_rebuilt_database_gets_the_work_again() {
    let lib = old_library("restored");
    let old = fs::read(db_path(&lib)).unwrap();
    first_lock(&lib, &no_cancel()).unwrap();
    assert_eq!(sign(&lib), DONE);
    let slots = || {
        fs::read_dir(lib.join(DIR).join("vault/slots"))
            .unwrap()
            .count()
    };
    let clear = || {
        for s in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{s}", db_path(&lib).display()));
        }
    };

    clear();
    fs::write(db_path(&lib), old).unwrap();
    drop(open(&lib).unwrap());
    assert_eq!((sign(&lib), left(&lib)), (None, all_names()));
    let count = slots();
    let e = new_picture_lock(&lib, "the password after a restore", &Arc::new(true.into()));
    assert_eq!(e.unwrap_err().kind, vault::Kind::Cancelled);
    assert_eq!(slots(), count);
    new_picture_lock(&lib, "the password after a restore", &no_cancel()).unwrap();
    assert_eq!(slots(), count + 1);
    assert_eq!((sign(&lib), left(&lib)), (DONE, vec![]));
    rows(&open(&lib).unwrap());

    clear();
    let db = Db::open_with(&lib, &state(), db::How::Rebuild, &|| ()).unwrap();
    db.writer()
        .call(|c| {
            fill(c, 1, ITEMS + 1);
            delete(c);
        })
        .recv()
        .unwrap();
    assert_eq!(sign(&lib), None);
    assert!(left(&lib).contains(&"title"));
    prepare_library(&db, &cache(&lib), &no_cancel()).unwrap();
    assert_eq!((sign(&lib), left(&lib)), (DONE, vec![]));
    rows(&db);
}

/// The child of the test below.
#[cfg(feature = "it")]
#[test]
fn first_lock_child() {
    if let Some(lib) = std::env::var_os("VERNICIA_OLD_TEXT_LOCK") {
        first_lock(Path::new(&lib), &no_cancel()).unwrap();
    }
}

/// A kill after the delete of the old cache: no store, and the next try makes the lock.
#[cfg(feature = "it")]
#[test]
fn a_kill_after_the_delete_of_the_cache_leaves_no_store() {
    let lib = old_library("lock-kill");
    old_cache(&lib);
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "first_lock_child", "--nocapture"])
        .env("VERNICIA_OLD_TEXT_LOCK", &lib)
        .env(vernicia_failpoint::ENV, "thumbs-after-delete")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(
        text.contains("failpoint thumbs-after-delete: abort"),
        "{text}"
    );
    assert!(!lib.join("cache/thumbs.db").exists());
    assert!(!lib.join(DIR).join("vault").exists());
    first_lock(&lib, &no_cancel()).unwrap();
    assert!(lib.join(DIR).join("vault").exists());
    rows(&open(&lib).unwrap());
}
