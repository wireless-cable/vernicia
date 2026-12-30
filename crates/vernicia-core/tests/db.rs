//! The library database: UT-LIB-004, IT-LIB-004, LIB-005, LIB-007 and LIB-044. Each test uses a private library
//! folder and a private state folder below the build output, never the home folder of the user.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension};
use vernicia_core::db::{
    self, DIR, Db, Edit, FILE, Kind, MIGRATIONS, Origin, apply_edit, latest, user_version,
};

/// An empty library folder with no integrity check mark. The state folder outlives a test run, so an entry of an
/// older run goes away here.
fn library(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("db-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let m = mark(&dir);
    let _ = fs::remove_file(&m);
    let _ = fs::remove_dir(&m);
    dir
}

/// The state folder of the tests (`XDG_STATE_HOME`). Each library has its own mark in it.
fn state() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("state")
}

fn open(lib: &Path) -> Result<Db, db::Error> {
    Db::open_at(lib, &state())
}

/// The integrity check mark of `lib` in the state folder.
fn mark(lib: &Path) -> PathBuf {
    db::check_mark(&state(), &lib.canonicalize().unwrap())
}

/// Removes the integrity check mark of `lib`: the next open runs the check.
fn forget(lib: &Path) {
    fs::remove_file(mark(lib)).unwrap();
}

/// Damage that the schema compare does not see: two schema rows share the root page of another object.
/// `PRAGMA integrity_check` finds it.
fn damage(db: &Path) {
    let c = Connection::open(db).unwrap();
    c.execute_batch(
        "PRAGMA writable_schema = ON; \
         UPDATE sqlite_schema SET rootpage = (SELECT rootpage FROM sqlite_schema WHERE name = 'file') \
           WHERE name = 'item_grid'; \
         UPDATE sqlite_schema SET rootpage = (SELECT rootpage FROM sqlite_schema WHERE name = 'tag') \
           WHERE name = 'history';",
    )
    .unwrap();
}

/// The quick-check mark of an older build in the library folder, with the machine id of this machine. The open
/// ignores it.
fn ship_old_mark(lib: &Path) {
    let id = fs::read_to_string("/etc/machine-id").unwrap_or_default();
    fs::write(lib.join(DIR).join("quick-check"), id.trim()).unwrap();
}

fn db_path(lib: &Path) -> PathBuf {
    lib.join(DIR).join(FILE)
}

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o777
}

/// Runs `f` on the writer thread and waits for its result.
fn write<R: Send + 'static>(db: &Db, f: impl FnOnce(&mut Connection) -> R + Send + 'static) -> R {
    db.writer().call(f).recv().expect("writer job")
}

/// Adds an item with an original file named `name`. Returns its id.
fn add_item(c: &Connection, name: &str, capture_ts: i64, geo: Option<(f64, f64)>) -> i64 {
    c.execute(
        "INSERT INTO item (kind, capture_ts, date_known, day, lat, lon) VALUES ('photo', ?1, 1, ?2, ?3, ?4)",
        rusqlite::params![
            capture_ts,
            capture_ts.div_euclid(86400),
            geo.map(|g| g.0),
            geo.map(|g| g.1)
        ],
    )
    .unwrap();
    let item = c.last_insert_rowid();
    c.execute(
        "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, ?2, 1, 0, ?3, 'jpeg')",
        rusqlite::params![name.as_bytes(), name, [item as u8; 32]],
    )
    .unwrap();
    c.execute(
        "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, 0, ?2, 0)",
        [item, c.last_insert_rowid()],
    )
    .unwrap();
    item
}

/// The migrations of this program and one more, `sql`.
fn with_extra(sql: &'static str) -> Vec<&'static str> {
    MIGRATIONS.iter().copied().chain([sql]).collect()
}

/// The name of the backup that a migration of the current version makes.
fn backup_name() -> String {
    format!("vernicia-v{}.db", latest())
}

fn count(c: &Connection, sql: &str) -> i64 {
    c.query_row(sql, [], |r| r.get(0)).unwrap()
}

/// The tables, virtual tables and indexes of the outline in ARCHITECTURE.md, section 3.3.
const SCHEMA: &[&str] = &[
    "item",
    "version",
    "file",
    "imported_hash",
    "sidecar",
    "sidecar_outbox",
    "import_job",
    "import_op",
    "import_group",
    "import_group_item",
    "import_group_item_group",
    "import_group_empty",
    "import_group_gone",
    "camera",
    "lens",
    "tag",
    "item_tag",
    "album",
    "album_item",
    "event",
    "trip",
    "person",
    "face",
    "embedding",
    "caption",
    "ai_state",
    "history",
    "item_geo",
    "item_fts",
    "item_capture",
    "item_grid",
    "item_trashed",
    "item_camera_time",
    "item_lens",
    "version_file_cleanup",
    "item_day",
    "item_event",
    "item_rating",
    "item_class",
    "file_sha256",
    "item_tag_tag",
    "album_item_item",
    "face_person",
    "face_item",
    "history_item",
    "history_no_update",
    "history_no_delete",
    "burst",
    "burst_cover",
    "item_burst",
    "burst_cover_change",
    "item_burst_change",
    "item_burst_insert",
    "item_burst_trash",
    "item_burst_delete",
    "item_burst_order",
    "item_camera_burst",
    "burst_insert_check",
    "burst_cover_check",
    "item_burst_check",
    "item_burst_frame",
    "vault_op",
    "vault_op_file",
    "vault_clean",
    "vault_stay",
    "trash_file",
];

/// UT-LIB-004: a new library gets the newest schema version with each table, index and trigger, and no backup. The control:
/// the file does not exist before the open.
#[test]
fn migration_from_empty() {
    let lib = library("empty");
    assert!(!db_path(&lib).exists());
    let db = open(&lib).expect("open");
    let names: Vec<String> = write(&db, |c| {
        let mut s = c.prepare("SELECT name FROM sqlite_schema").unwrap();
        s.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    });
    for n in SCHEMA {
        assert!(names.iter().any(|x| x == n), "{n} is missing");
    }
    assert_eq!(write(&db, |c| user_version(c).unwrap()), 11);
    assert_eq!(latest(), 11);
    // A second open migrates nothing and makes no backup.
    drop(db);
    let db = open(&lib).expect("open again");
    assert_eq!(write(&db, |c| user_version(c).unwrap()), 11);
    assert!(!lib.join(DIR).join(db::BACKUP_DIR).exists());
}

#[test]
fn folder_0700_and_files_0600() {
    let lib = library("modes");
    let db = open(&lib).expect("open");
    write(&db, |c| add_item(c, "a.jpg", 0, None));
    assert_eq!(mode(&lib.join(DIR)), 0o700);
    assert_eq!(mode(&db_path(&lib)), 0o600);
    let wal = lib.join(DIR).join(format!("{FILE}-wal"));
    assert!(wal.exists(), "WAL mode makes a -wal file");
    assert_eq!(mode(&wal), 0o600);
}

/// LIB-007: an absent library folder gives `NoLibrary` and no new file.
#[test]
fn missing_library_creates_nothing() {
    let lib = library("missing").join("unmounted");
    let e = open(&lib).err().expect("refused");
    assert_eq!(e.kind, Kind::NoLibrary);
    assert!(!lib.exists());
}

/// A database of a newer program is refused, and the database file stays the same. The file is in WAL mode, as
/// each vernicia database: the refused open can leave an empty `-wal` and `-shm` file, but it writes no page. The
/// control: the same file before the version change opens.
#[test]
fn newer_user_version_is_refused_without_a_write() {
    let lib = library("newer");
    drop(open(&lib).expect("the current version opens"));
    raw(&lib)
        .pragma_update(None, "user_version", latest() + 1)
        .unwrap();
    let before = fs::read(db_path(&lib)).unwrap();
    let e = open(&lib).err().expect("refused");
    assert_eq!(e.kind, Kind::Newer, "{e}");
    assert!(e.text.contains("update vernicia"), "{e}");
    assert_eq!(fs::read(db_path(&lib)).unwrap(), before);
    let wal = lib.join(DIR).join(format!("{FILE}-wal"));
    assert!(!wal.exists() || fs::metadata(&wal).unwrap().len() == 0);
}

/// A connection without the settings of `Db`, as another program has.
fn raw(lib: &Path) -> Connection {
    Connection::open(db_path(lib)).unwrap()
}

/// F3, F4: a database that is not exactly a vernicia schema is refused before any write. The control: each
/// library opens before its change.
#[test]
fn hostile_databases_are_refused() {
    type Change = (&'static str, fn(&Connection));
    let changes: [Change; 10] = [
        ("trigger", |c| {
            c.execute_batch("CREATE TRIGGER evil AFTER INSERT ON tag BEGIN DELETE FROM item; END")
                .unwrap()
        }),
        ("negative", |c| {
            c.pragma_update(None, "user_version", -1).unwrap()
        }),
        ("app-id", |c| {
            c.pragma_update(None, "application_id", 1).unwrap()
        }),
        ("view", |c| {
            c.execute_batch("CREATE VIEW v AS SELECT 1").unwrap()
        }),
        // Names that a LIKE 'sqlite_stat%' filter lets through.
        ("stat-like-trigger", |c| {
            c.execute_batch(
                "CREATE TRIGGER sqlitexstat_evil AFTER INSERT ON tag BEGIN DELETE FROM item; END",
            )
            .unwrap()
        }),
        ("stat-like-view", |c| {
            c.execute_batch("CREATE VIEW SQLITEaSTAT_v AS SELECT 1")
                .unwrap()
        }),
        ("stat-row", |c| {
            c.execute_batch(
                "PRAGMA writable_schema = ON; \
                 INSERT INTO sqlite_schema (type, name, tbl_name, rootpage, sql) VALUES ('trigger', \
                 'sqlite_stat_evil', 'tag', 0, \
                 'CREATE TRIGGER sqlite_stat_evil AFTER INSERT ON tag BEGIN DELETE FROM item; END'); \
                 PRAGMA writable_schema = OFF;",
            )
            .unwrap()
        }),
        // Only the exact statistics tables of ANALYZE are not foreign.
        ("stat1-columns", |c| {
            c.execute_batch(
                "CREATE TABLE zz (a, b, c, d DEFAULT (randomblob(9))); PRAGMA writable_schema = ON; \
                 UPDATE sqlite_schema SET name = 'sqlite_stat1', tbl_name = 'sqlite_stat1', \
                 sql = 'CREATE TABLE sqlite_stat1(a,b,c,d DEFAULT (randomblob(9)))' WHERE name = 'zz';",
            )
            .unwrap()
        }),
        ("stat4-trigger", |c| {
            c.execute_batch(
                "PRAGMA writable_schema = ON; \
                 INSERT INTO sqlite_schema (type, name, tbl_name, rootpage, sql) VALUES ('trigger', \
                 'sqlite_stat4', 'file', 0, \
                 'CREATE TRIGGER sqlite_stat4 AFTER INSERT ON file BEGIN DELETE FROM item; END');",
            )
            .unwrap()
        }),
        ("sequence", |c| {
            c.execute_batch(
                "DELETE FROM sqlite_sequence; INSERT INTO sqlite_sequence VALUES ('item', 9007199254740993)",
            )
            .unwrap()
        }),
    ];
    for (name, change) in changes {
        let lib = library(&format!("hostile-{name}"));
        drop(open(&lib).expect("the control opens"));
        change(&raw(&lib));
        ship_old_mark(&lib);
        let e = open(&lib).err().expect(name);
        assert_eq!(e.kind, Kind::Foreign, "{name}: {e}");
    }
    // Version 0 with a table: a file of another program.
    let lib = library("hostile-v0");
    fs::create_dir(lib.join(DIR)).unwrap();
    raw(&lib).execute_batch("CREATE TABLE notes (x)").unwrap();
    let before = fs::read(db_path(&lib)).unwrap();
    let e = open(&lib).err().expect("v0 with a table");
    assert_eq!(e.kind, Kind::Foreign, "{e}");
    assert_eq!(fs::read(db_path(&lib)).unwrap(), before);
}

/// Runs `Db::open` on another thread, so that a blocked open fails the test and does not hang it.
fn open_guarded(lib: &Path) -> Result<Db, db::Error> {
    let (tx, rx) = std::sync::mpsc::channel();
    let lib = lib.to_owned();
    std::thread::spawn(move || {
        let _ = tx.send(open(&lib));
    });
    rx.recv_timeout(std::time::Duration::from_secs(30))
        .expect("Db::open blocked")
}

/// S-2: each of `-wal`, `-shm` and `-journal` is checked before SQLite opens it. A hard link, a FIFO or a symlink
/// is refused, and the other file stays the same. A non-empty `-journal` next to the database is refused. The
/// control: each library opens before its change.
#[test]
fn side_files_are_checked() {
    let prepared = |name: &str| {
        let lib = library(name);
        drop(open(&lib).expect("the control opens"));
        lib
    };
    let side = |lib: &Path, suffix: &str| {
        let p = lib.join(DIR).join(format!("{FILE}{suffix}"));
        let _ = fs::remove_file(&p);
        p
    };
    for suffix in ["-wal", "-shm"] {
        let lib = prepared(&format!("side-link{suffix}"));
        let victim = lib.join("IMG_0001.jpg");
        fs::write(&victim, [0xAB; 50_000]).unwrap();
        fs::hard_link(&victim, side(&lib, suffix)).unwrap();
        assert_eq!(open_guarded(&lib).err().expect(suffix).kind, Kind::Unsafe);
        assert_eq!(fs::read(&victim).unwrap(), [0xAB; 50_000]);
    }
    for suffix in ["-wal", "-shm", "-journal"] {
        let lib = prepared(&format!("side-fifo{suffix}"));
        rustix::fs::mknodat(
            rustix::fs::CWD,
            side(&lib, suffix),
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
            0,
        )
        .unwrap();
        assert_eq!(open_guarded(&lib).err().expect(suffix).kind, Kind::Unsafe);

        let lib = prepared(&format!("side-symlink{suffix}"));
        let target = lib.join("outside.txt");
        fs::write(&target, "keep").unwrap();
        std::os::unix::fs::symlink(&target, side(&lib, suffix)).unwrap();
        assert_eq!(open_guarded(&lib).err().expect(suffix).kind, Kind::Unsafe);
        assert_eq!(fs::read(&target).unwrap(), b"keep");
    }
    let lib = prepared("side-journal");
    fs::write(side(&lib, "-journal"), [1u8; 512]).unwrap();
    assert_eq!(
        open_guarded(&lib).err().expect("journal").kind,
        Kind::Unsafe
    );
}

/// S-4: a newer version that is only in the `-wal` is refused, and the refused open does not checkpoint the
/// `-wal` into the database file.
#[test]
fn refused_open_does_not_checkpoint() {
    let src = library("nockpt-src");
    drop(open(&src).expect("open"));
    let c = raw(&src);
    c.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    c.pragma_update(None, "user_version", 99).unwrap();
    c.execute("INSERT INTO tag (name) VALUES ('t')", [])
        .unwrap();
    let lib = library("nockpt");
    fs::create_dir(lib.join(DIR)).unwrap();
    fs::set_permissions(lib.join(DIR), fs::Permissions::from_mode(0o700)).unwrap();
    for suffix in ["", "-wal"] {
        fs::copy(
            src.join(DIR).join(format!("{FILE}{suffix}")),
            lib.join(DIR).join(format!("{FILE}{suffix}")),
        )
        .unwrap();
    }
    drop(c);
    let wal = lib.join(DIR).join(format!("{FILE}-wal"));
    assert!(fs::metadata(&wal).unwrap().len() > 0);
    let before = fs::read(db_path(&lib)).unwrap();
    let e = open(&lib).err().expect("refused");
    assert_eq!(e.kind, Kind::Newer, "{e}");
    assert_eq!(fs::read(db_path(&lib)).unwrap(), before);
}

/// S-3: `PRAGMA integrity_check` runs at the first open of a database file and before a migration. A damaged page
/// stops both with `Corrupt`. The control: the same library opens before the damage, also without the mark.
#[test]
fn integrity_check_refuses_damage() {
    let lib = library("integrity-check");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let c = c.transaction().unwrap();
        for i in 0..3000 {
            c.execute(
                "INSERT INTO item (kind, capture_ts, date_known, day, title) VALUES ('photo', ?1, 1, 0, ?2)",
                rusqlite::params![i, format!("title {i} {}", "x".repeat(50))],
            )
            .unwrap();
        }
        c.commit().unwrap();
    });
    drop(db);
    assert!(mark(&lib).exists());
    forget(&lib);
    drop(open(&lib).expect("the control opens"));
    let mut bytes = fs::read(db_path(&lib)).unwrap();
    let n = bytes.len();
    bytes[n - 4096..].fill(0xFF);
    fs::write(db_path(&lib), &bytes).unwrap();
    forget(&lib);
    let e = open(&lib).err().expect("damaged");
    assert_eq!(e.kind, Kind::Corrupt, "{e}");
    assert!(!mark(&lib).exists(), "no mark after a failed check");
    let mut c = raw(&lib);
    let e = db::migrate(
        &mut c,
        &lib.join(DIR),
        &with_extra("CREATE TABLE extra (x)"),
    )
    .unwrap_err();
    assert_eq!(e.kind, Kind::Corrupt, "{e}");
    assert_eq!(user_version(&c).unwrap(), latest());
}

/// A library with a database file that was not checked on this machine, and the quick-check mark of an older build
/// with the machine id of this machine. The open ignores that mark and runs the check. The control: the library
/// opens before the damage.
#[test]
fn shipped_mark_is_ignored() {
    let lib = library("shipped-mark");
    drop(open(&lib).expect("the control opens"));
    damage(&db_path(&lib));
    forget(&lib);
    ship_old_mark(&lib);
    let e = open(&lib).err().expect("damaged");
    assert_eq!(e.kind, Kind::Corrupt, "{e}");
}

/// Another file at the database path after a good open: its device and inode differ from the mark, so the check
/// runs again. The control: the library opens before the change, and it has a mark.
#[test]
fn replaced_database_is_checked_again() {
    let lib = library("replaced");
    drop(open(&lib).expect("the control opens"));
    assert!(mark(&lib).exists());
    let copy = lib.join(DIR).join("copy.db");
    fs::copy(db_path(&lib), &copy).unwrap();
    damage(&copy);
    fs::rename(&copy, db_path(&lib)).unwrap();
    let e = open(&lib).err().expect("damaged");
    assert_eq!(e.kind, Kind::Corrupt, "{e}");
}

/// The index `version_file` holds `item_id` values, but its SQL text is the text of schema v1. The schema compare
/// and `PRAGMA quick_check` find nothing: only `PRAGMA integrity_check` compares an index with its table. The
/// control: the library opens before the change.
#[test]
fn index_on_the_wrong_column_is_corrupt() {
    let lib = library("index-column");
    let db = open(&lib).expect("the control opens");
    write(&db, |c| {
        for name in ["a.jpg", "b.jpg", "c.jpg"] {
            add_item(c, name, 0, None);
        }
    });
    drop(db);
    let c = raw(&lib);
    let sql: String = c
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'version_file'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    c.execute_batch(
        "PRAGMA foreign_keys = OFF; UPDATE file SET id = id + 100; UPDATE version SET file_id = file_id + 100; \
         DROP INDEX version_file; CREATE INDEX version_file ON version (item_id); PRAGMA writable_schema = ON;",
    )
    .unwrap();
    c.execute(
        "UPDATE sqlite_schema SET sql = ?1 WHERE name = 'version_file'",
        [sql],
    )
    .unwrap();
    drop(c);
    let quick: String = raw(&lib)
        .query_row("PRAGMA quick_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(quick, "ok", "quick_check does not see the damage");
    forget(&lib);
    let e = open(&lib).err().expect("wrong index");
    assert_eq!(e.kind, Kind::Corrupt, "{e}");
}

/// The mark text of the database file `db`, as the open makes it from `statx`: device, inode, birth time, size,
/// change time of the data and change time of the inode.
fn stamp_of(db: &Path) -> String {
    use std::os::unix::fs::MetadataExt;
    let st = fs::metadata(db).unwrap();
    let born = st
        .created()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    format!(
        "{} {} {} {} {} {} {} {} {}",
        st.dev(),
        st.ino(),
        born.as_secs(),
        born.subsec_nanos(),
        st.size(),
        st.mtime(),
        st.mtime_nsec(),
        st.ctime(),
        st.ctime_nsec()
    )
}

/// The mark is in `<state>/vernicia/checked/`, not in the library. The folders have mode 0700, the file 0600. The
/// file holds the stamp of the database file. The control: no mark before the first open.
#[test]
fn mark_is_in_the_state_folder() {
    let lib = library("mark-place");
    let m = mark(&lib);
    assert!(!m.exists());
    drop(open(&lib).expect("open"));
    let checked = state().join("vernicia").join("checked");
    assert_eq!(m.parent(), Some(checked.as_path()));
    assert_eq!(
        (mode(&state().join("vernicia")), mode(&checked), mode(&m)),
        (0o700, 0o700, 0o600)
    );
    assert_eq!(fs::read_to_string(&m).unwrap(), stamp_of(&db_path(&lib)));
    assert!(!lib.join(DIR).join("quick-check").exists());
}

/// A clean close writes the mark again after the last connection closed: the mark is the stamp of the closed file,
/// and no `-wal` is left. Then a new open does not run the check. The control for the skip: the same mark on a
/// damaged database lets it open, and another stamp does not (`mark_with_another_birth_time_is_checked`).
#[test]
fn clean_close_writes_the_mark() {
    let lib = library("clean-close");
    let db = open(&lib).expect("open");
    write(&db, |c| add_item(c, "a.jpg", 0, None));
    drop(db);
    assert!(!lib.join(DIR).join(format!("{FILE}-wal")).exists());
    let stamp = stamp_of(&db_path(&lib));
    assert_eq!(fs::read_to_string(mark(&lib)).unwrap(), stamp);
    drop(open(&lib).expect("open again"));
    assert_eq!(stamp_of(&db_path(&lib)), stamp, "an open without a write");
    assert_eq!(fs::read_to_string(mark(&lib)).unwrap(), stamp);
}

/// A mark with the device and inode of the database file but another birth time, or with no birth time: a new file
/// with a reused inode number. The check runs and finds the damage. The control: with the right mark, the check
/// does not run, and the damaged database opens.
#[test]
fn mark_with_another_birth_time_is_checked() {
    let lib = library("birth-time");
    drop(open(&lib).expect("open"));
    damage(&db_path(&lib));
    let right = stamp_of(&db_path(&lib));
    fs::write(mark(&lib), &right).unwrap();
    drop(open_guarded(&lib).expect("the right mark skips the check"));
    let right = stamp_of(&db_path(&lib));
    let f: Vec<&str> = right.split(' ').collect();
    let no_birth = format!("{} {} {}", f[0], f[1], f[4..].join(" "));
    fs::write(mark(&lib), &no_birth).unwrap();
    let e = open(&lib).err().expect("no birth time");
    assert_eq!(e.kind, Kind::Corrupt, "{e}");
    let mut later: Vec<String> = f.iter().map(|s| s.to_string()).collect();
    later[2] = (later[2].parse::<i64>().unwrap() + 1).to_string();
    fs::write(mark(&lib), later.join(" ")).unwrap();
    let e = open(&lib).err().expect("another birth time");
    assert_eq!(e.kind, Kind::Corrupt, "{e}");
}

/// A good library with a mark of its first open and its items.
fn checked_library(name: &str) -> PathBuf {
    let lib = library(name);
    let db = open(&lib).expect("the control opens");
    write(&db, |c| {
        for name in ["a.jpg", "b.jpg", "c.jpg"] {
            add_item(c, name, 0, None);
        }
    });
    drop(db);
    assert!(mark(&lib).exists());
    lib
}

/// A checked database file damaged in place by another program (same inode and birth time) gets a new check. The
/// control: the library opens before the change, with its mark.
#[test]
fn damage_in_place_is_checked_again() {
    let lib = checked_library("in-place-damage");
    damage(&db_path(&lib));
    assert_eq!(open(&lib).err().expect("damage").kind, Kind::Corrupt);
}

/// A damaged database file copied over the checked one with `cp` (in place, same inode). The control: the library
/// opens before the copy, with its mark.
#[test]
fn copy_over_is_checked_again() {
    let bad = checked_library("cp-source");
    damage(&db_path(&bad));
    let lib = checked_library("cp-over");
    fs::copy(db_path(&bad), db_path(&lib)).unwrap();
    assert_eq!(open(&lib).err().expect("cp").kind, Kind::Corrupt);
}

/// As `copy_over_is_checked_again`, but the copy keeps the old change time of the data (`cp -a`). Only the change
/// time of the inode is new. The control: the library opens before the copy, with its mark.
#[test]
fn copy_with_old_times_is_checked_again() {
    let bad = checked_library("cp-a-source");
    damage(&db_path(&bad));
    let lib = checked_library("cp-a-over");
    let st = fs::metadata(db_path(&lib)).unwrap();
    fs::copy(db_path(&bad), db_path(&lib)).unwrap();
    fs::File::options()
        .write(true)
        .open(db_path(&lib))
        .unwrap()
        .set_modified(st.modified().unwrap())
        .unwrap();
    let now = fs::metadata(db_path(&lib)).unwrap();
    use std::os::unix::fs::MetadataExt;
    assert_eq!(
        (now.ino(), now.size(), now.modified().unwrap()),
        (st.ino(), st.size(), st.modified().unwrap())
    );
    assert_eq!(open(&lib).err().expect("cp -a").kind, Kind::Corrupt);
}

/// The index of `index_on_the_wrong_column_is_corrupt`, made in place in a checked library. The control: the
/// library opens before the change, with its mark.
#[test]
fn wrong_index_in_place_is_checked_again() {
    let lib = checked_library("in-place-index");
    let c = raw(&lib);
    let sql: String = c
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE name = 'version_file'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    c.execute_batch(
        "PRAGMA foreign_keys = OFF; UPDATE file SET id = id + 100; UPDATE version SET file_id = file_id + 100; \
         DROP INDEX version_file; CREATE INDEX version_file ON version (item_id); PRAGMA writable_schema = ON;",
    )
    .unwrap();
    c.execute(
        "UPDATE sqlite_schema SET sql = ?1 WHERE name = 'version_file'",
        [sql],
    )
    .unwrap();
    drop(c);
    assert_eq!(open(&lib).err().expect("wrong index").kind, Kind::Corrupt);
}

/// The checked database file stays the same, and another program puts a `-wal` with damage next to it. A non-empty
/// `-wal` at the open runs the check. The control: the library opens before the `-wal` is there, with its mark.
#[test]
fn crafted_wal_is_checked() {
    let lib = checked_library("crafted-wal");
    let src = library("crafted-wal-src");
    fs::create_dir(src.join(DIR)).unwrap();
    fs::copy(db_path(&lib), db_path(&src)).unwrap();
    let c = Connection::open(db_path(&src)).unwrap();
    c.execute_batch(
        "PRAGMA wal_autocheckpoint = 0; PRAGMA writable_schema = ON; \
         UPDATE sqlite_schema SET rootpage = (SELECT rootpage FROM sqlite_schema WHERE name = 'tag') \
           WHERE name = 'history';",
    )
    .unwrap();
    let wal = format!("{FILE}-wal");
    let before = stamp_of(&db_path(&lib));
    fs::copy(src.join(DIR).join(&wal), lib.join(DIR).join(&wal)).unwrap();
    // No close: a close would checkpoint the -wal of the source.
    std::mem::forget(c);
    assert_eq!(stamp_of(&db_path(&lib)), before, "the database file stays");
    assert_eq!(open(&lib).err().expect("crafted -wal").kind, Kind::Corrupt);
}

/// `PRAGMA data_version` of the write connection.
fn data_version(db: &Db) -> i64 {
    write(db, |c| {
        c.pragma_query_value(None, "data_version", |r| r.get::<_, i64>(0))
            .unwrap()
    })
}

/// Another program commits damage through SQLite while `Db` holds the library. The clean close writes no mark, so
/// the next open runs the check. The control: a session with own writes and a read connection keeps the data
/// version, and its clean close writes the mark of the closed file, so the next open skips the check.
#[test]
fn commit_of_another_connection_is_checked_again() {
    let lib = checked_library("other-commit");
    let db = open(&lib).expect("the control opens");
    let before = data_version(&db);
    write(&db, |c| add_item(c, "own.jpg", 0, None));
    let reader = db.reader().expect("reader");
    assert_eq!(count(&reader, "SELECT count(*) FROM item"), 4);
    assert_eq!(
        data_version(&db),
        before,
        "own writes keep the data version"
    );
    drop(reader);
    drop(db);
    assert_eq!(
        fs::read_to_string(mark(&lib)).unwrap(),
        stamp_of(&db_path(&lib)),
        "the control: the mark of a session with own writes only"
    );

    let db = open(&lib).expect("open again");
    let before = data_version(&db);
    damage(&db_path(&lib));
    assert_ne!(
        data_version(&db),
        before,
        "a commit of another connection changes the data version"
    );
    drop(db);
    assert!(!lib.join(DIR).join(format!("{FILE}-wal")).exists());
    assert_eq!(open(&lib).err().expect("damage").kind, Kind::Corrupt);
}

/// LIB-048: a side file with no database file is a lost database. The refused open makes no database file, and the
/// target of a symlink at the name stays the same.
#[test]
fn refused_open_leaves_no_database_file() {
    let lib = library("no-db-after-refusal");
    fs::create_dir(lib.join(DIR)).unwrap();
    fs::set_permissions(lib.join(DIR), fs::Permissions::from_mode(0o700)).unwrap();
    let target = lib.join("outside.txt");
    fs::write(&target, "keep").unwrap();
    std::os::unix::fs::symlink(&target, lib.join(DIR).join(format!("{FILE}-wal"))).unwrap();
    assert_eq!(open(&lib).err().expect("-wal symlink").kind, Kind::Lost);
    assert!(
        fs::symlink_metadata(db_path(&lib)).is_err(),
        "no vernicia.db"
    );
    assert_eq!(fs::read(&target).unwrap(), b"keep");
}

/// A refused open makes nothing in the state folder: no folder and no empty mark. The control: a good library
/// makes the mark in the same kind of state folder.
#[test]
fn refused_open_makes_no_mark() {
    let lib = library("no-mark-after-corrupt");
    drop(open(&lib).expect("open"));
    damage(&db_path(&lib));
    let fresh = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("state-corrupt");
    let _ = fs::remove_dir_all(&fresh);
    assert_eq!(
        Db::open_at(&lib, &fresh).err().expect("damaged").kind,
        Kind::Corrupt
    );
    assert!(!fresh.join("vernicia").exists());
    let good = library("no-mark-control");
    drop(Db::open_at(&good, &fresh).expect("the control opens"));
    assert!(db::check_mark(&fresh, &good.canonicalize().unwrap()).exists());
}

/// A state folder that cannot be written: the open logs a warning, runs the check and does not refuse the library.
/// A damaged database is thus still refused. The control: the same good library opens with a writable state folder.
#[test]
fn read_only_state_folder() {
    let ro = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("state-read-only");
    if ro.exists() {
        fs::set_permissions(&ro, fs::Permissions::from_mode(0o700)).unwrap();
        fs::remove_dir_all(&ro).unwrap();
    }
    fs::create_dir(&ro).unwrap();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
    let lib = library("read-only-state");
    drop(open(&lib).expect("the control opens"));
    let good = Db::open_at(&lib, &ro);
    let bad = library("read-only-state-bad");
    drop(open(&bad).expect("the control opens"));
    damage(&db_path(&bad));
    let refused = Db::open_at(&bad, &ro).err().map(|e| e.kind);
    let entries = fs::read_dir(&ro).unwrap().count();
    fs::set_permissions(&ro, fs::Permissions::from_mode(0o700)).unwrap();
    drop(good.expect("a read-only state folder"));
    assert_eq!(refused, Some(Kind::Corrupt));
    assert_eq!(entries, 0);
}

/// A library path that is too long for SQLite is refused before the open makes `.vernicia`. The control: a path of
/// the maximum length opens, and its migration makes a backup.
#[test]
fn long_library_path() {
    let base = library("long").canonicalize().unwrap();
    let make = |len: usize| {
        let mut p = base.clone();
        let mut part = 0;
        while p.as_os_str().len() < len {
            // A part has its slash, its number (one digit) and at least one more byte.
            let rest = len - p.as_os_str().len() - 1;
            let mut n = rest.min(200);
            if rest - n == 1 || rest - n == 2 {
                n -= 2;
            }
            p = p.join(format!("{part}{}", "x".repeat(n - 1)));
            part += 1;
        }
        fs::create_dir_all(&p).unwrap();
        assert_eq!(p.as_os_str().len(), len);
        p
    };
    let max = make(db::LIBRARY_PATH_MAX);
    drop(open(&max).expect("the maximum length opens"));
    let mut c = raw(&max);
    db::migrate(
        &mut c,
        &max.join(DIR),
        &with_extra("CREATE TABLE extra (x)"),
    )
    .expect("migrate with a backup");
    let over = make(db::LIBRARY_PATH_MAX + 1);
    let e = open(&over).err().expect("too long");
    assert_eq!(e.kind, Kind::Io, "{e}");
    assert!(e.text.contains("too long"), "{e}");
    assert!(!over.join(DIR).exists());
}

/// A program that runs ANALYZE adds the statistics tables with the SQL text of SQLite. The library still opens.
/// The control: a statistics table with other columns and a trigger with a statistics name are foreign
/// (`hostile_databases_are_refused`).
#[test]
fn analyze_by_another_program_opens() {
    let lib = checked_library("analyze");
    raw(&lib).execute_batch("ANALYZE").unwrap();
    let c = raw(&lib);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM sqlite_schema WHERE name IN ('sqlite_stat1', 'sqlite_stat4')"
        ),
        2
    );
    drop(c);
    drop(open(&lib).expect("open after ANALYZE"));
}

/// Another program holds the write lock (section 3.3): the library opens. With statistics tables, the open cannot
/// drop them, so they stay until the next open, which drops them. The control: with no statistics tables, the open
/// needs no write lock.
#[test]
fn write_lock_of_another_program_does_not_stop_the_open() {
    let stats = "SELECT count(*) FROM sqlite_schema WHERE name IN ('sqlite_stat1', 'sqlite_stat4')";
    for analyze in [false, true] {
        let lib = checked_library(&format!("stat-lock-{analyze}"));
        if analyze {
            raw(&lib).execute_batch("ANALYZE").unwrap();
        }
        let before = count(&raw(&lib), stats);
        assert_eq!(before, if analyze { 2 } else { 0 });
        let holder = raw(&lib);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        let db = open(&lib).unwrap_or_else(|e| panic!("ANALYZE {analyze}: {e}"));
        assert_eq!(count(&holder, stats), before, "ANALYZE {analyze}");
        holder.execute_batch("ROLLBACK").unwrap();
        drop(holder);
        drop(db);
        drop(open(&lib).expect("the next open"));
        assert_eq!(count(&raw(&lib), stats), 0, "ANALYZE {analyze}");
    }
}

/// A statistics table on the root page of another table: the schema text is right, the integrity check finds the
/// damage. The control: the same library opens after ANALYZE alone (`analyze_by_another_program_opens`).
#[test]
fn stat_table_on_another_root_page_is_corrupt() {
    let lib = checked_library("analyze-root-page");
    raw(&lib)
        .execute_batch(
            "ANALYZE; PRAGMA writable_schema = ON; \
             UPDATE sqlite_schema SET rootpage = (SELECT rootpage FROM sqlite_schema WHERE name = 'history') \
               WHERE name = 'sqlite_stat1';",
        )
        .unwrap();
    assert_eq!(open(&lib).err().expect("root page").kind, Kind::Corrupt);
}

/// A symlink, a hard link, a FIFO or a folder at the mark is refused with `Unsafe`. The target of the symlink and
/// the other name of the hard link stay the same. The control: each library opens before the change.
#[test]
fn unsafe_marks_are_refused() {
    for kind in ["symlink", "hardlink", "fifo", "folder"] {
        let lib = library(&format!("mark-{kind}"));
        drop(open(&lib).expect("the control opens"));
        let m = mark(&lib);
        fs::remove_file(&m).unwrap();
        let outside = lib.join("outside");
        fs::write(&outside, "keep").unwrap();
        match kind {
            "symlink" => std::os::unix::fs::symlink(&outside, &m).unwrap(),
            "hardlink" => fs::hard_link(&outside, &m).unwrap(),
            "fifo" => rustix::fs::mknodat(
                rustix::fs::CWD,
                &m,
                rustix::fs::FileType::Fifo,
                rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
                0,
            )
            .unwrap(),
            _ => fs::create_dir(&m).unwrap(),
        }
        let e = open_guarded(&lib).err().expect(kind);
        assert_eq!(e.kind, Kind::Unsafe, "{kind}: {e}");
        assert_eq!(fs::read(&outside).unwrap(), b"keep", "{kind}");
        if kind == "folder" {
            fs::remove_dir(&m).unwrap();
        } else {
            fs::remove_file(&m).unwrap();
        }
    }
}

/// `XDG_STATE_HOME`, else `$HOME/.local/state`. An empty or relative value is ignored.
#[test]
fn state_home_from_the_environment() {
    let s = |v: &str| Some(std::ffi::OsString::from(v));
    assert_eq!(
        db::state_home_from(s("/x/state"), s("/users/u")),
        Some(PathBuf::from("/x/state"))
    );
    assert_eq!(
        db::state_home_from(s(""), s("/users/u")),
        Some(PathBuf::from("/users/u/.local/state"))
    );
    assert_eq!(
        db::state_home_from(s("rel"), s("/users/u")),
        Some(PathBuf::from("/users/u/.local/state"))
    );
    assert_eq!(db::state_home_from(None, s("rel")), None);
    assert_eq!(db::state_home_from(None, None), None);
}

/// S-6: a read connection is refused when another file is at the database path. The control: a read connection
/// before the swap.
#[test]
fn reader_refuses_a_swapped_file() {
    let lib = library("swap");
    let db = open(&lib).expect("open");
    drop(db.reader().expect("the control reader"));
    let other = lib.join(DIR).join("other.db");
    drop(Connection::open(&other).unwrap());
    fs::rename(&other, db_path(&lib)).unwrap();
    assert_eq!(db.reader().err().expect("swapped").kind, Kind::Unsafe);
}

/// The titles of the items, in id order.
fn titles(c: &Connection) -> String {
    c.query_row("SELECT group_concat(title) FROM item", [], |r| r.get(0))
        .unwrap()
}

/// The names and contents of the entries of a folder.
fn listing(dir: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
    let mut v: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (e.file_name(), fs::read(e.path()).unwrap())
        })
        .collect();
    v.sort();
    v
}

/// After the open, two renames in the library folder put another `.vernicia` folder at the path. A read
/// connection still reads the checked database through the kept folder descriptor, and SQLite makes no `-wal` or
/// `-shm` file in the other folder. The control: before the swap, the reader reads the same titles.
#[test]
fn reader_after_a_folder_swap() {
    let evil = library("folder-swap-evil");
    let db = open(&evil).expect("open");
    write(&db, |c| {
        add_item(c, "e.jpg", 0, None);
        c.execute("UPDATE item SET title = 'EVIL'", []).unwrap();
    });
    drop(db);
    let lib = library("folder-swap");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        add_item(c, "a.jpg", 0, None);
        c.execute("UPDATE item SET title = 'alpha'", []).unwrap();
    });
    assert_eq!(titles(&db.reader().expect("the control reader")), "alpha");
    fs::rename(lib.join(DIR), lib.join(".orig")).unwrap();
    fs::rename(evil.join(DIR), lib.join(DIR)).unwrap();
    let before = listing(&lib.join(DIR));
    let r = db.reader().expect("reader");
    assert_eq!(titles(&r), "alpha");
    assert_eq!(
        r.path().map(PathBuf::from),
        Some(lib.canonicalize().unwrap().join(".orig").join(FILE))
    );
    drop(r);
    assert_eq!(listing(&lib.join(DIR)), before);
}

/// The path of the library has a symlink, and the folder gets another name while the library is open. The open
/// connection and a new one work on, and nothing appears at the old name. Then the folder opens at its new name.
#[test]
fn a_renamed_library_folder_works_on() {
    let base = library("renamed");
    let [real, new, alias] = ["real", "new", "alias"].map(|n| base.join(n));
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &alias).unwrap();
    let db = open(&alias).expect("open");
    write(&db, |c| add_item(c, "a.jpg", 0, None));
    let rows = "SELECT count(*) FROM item";
    assert_eq!(count(&db.reader().expect("the control reader"), rows), 1);
    fs::rename(&real, &new).unwrap();
    write(&db, |c| add_item(c, "b.jpg", 1, None));
    let r = db.reader().expect("a reader after the rename");
    assert_eq!(count(&r, rows), 2);
    assert_eq!(
        r.path().map(PathBuf::from),
        Some(new.canonicalize().unwrap().join(DIR).join(FILE))
    );
    drop(r);
    drop(db);
    assert!(!real.exists());
    let db = open(&new).expect("open at the new name");
    assert_eq!(count(&db.reader().unwrap(), rows), 2);
}

/// A stop leaves rows only in the `-wal`. The next open has them, also through a symlink. The control: the database
/// file without its `-wal` does not have them.
#[test]
fn the_wal_of_a_stop_is_read() {
    let lib = library("left-wal");
    let db = open(&lib).expect("open");
    write(&db, |c| add_item(c, "a.jpg", 0, None));
    // The files of this moment are the ones that a kill leaves.
    let after = |name: &str, files: &[&str]| {
        let to = library(name);
        fs::create_dir(to.join(DIR)).unwrap();
        for f in files {
            fs::copy(lib.join(DIR).join(f), to.join(DIR).join(f)).unwrap();
        }
        let alias = to.with_extension("alias");
        let _ = fs::remove_file(&alias);
        std::os::unix::fs::symlink(&to, &alias).unwrap();
        let db = open(&alias).map_err(|e| e.to_string())?;
        db.reader()
            .map_err(|e| e.to_string())?
            .query_row("SELECT count(*) FROM item", [], |r| r.get::<_, i64>(0))
            .map_err(|e| e.to_string())
    };
    let wal = format!("{FILE}-wal");
    assert!(fs::metadata(lib.join(DIR).join(&wal)).unwrap().len() > 0);
    assert_eq!(after("left-wal-copy", &[FILE, &wal]), Ok(1));
    assert_ne!(after("left-wal-none", &[FILE]), Ok(1), "control");
}

/// S-6: a library folder that other users can write opens. The open logs a warning only.
#[test]
fn shared_library_folder_opens() {
    let lib = library("shared");
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o777)).unwrap();
    open(&lib).expect("open");
}

/// S-7: the file row follows a version that gets another file, by UPDATE and by INSERT OR REPLACE. The control:
/// the new file of the version stays.
#[test]
fn file_row_follows_version_changes() {
    let lib = library("file-change");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let item = add_item(c, "one.jpg", 0, None);
        for name in ["two.jpg", "three.jpg"] {
            c.execute(
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, ?2, 1, 0, ?3, 'jpeg')",
                rusqlite::params![name.as_bytes(), name, [name.len() as u8; 32]],
            )
            .unwrap();
        }
        assert_eq!(count(c, "SELECT count(*) FROM file"), 3);
        c.execute(
            "UPDATE version SET file_id = (SELECT id FROM file WHERE name = 'two.jpg') WHERE item_id = ?1",
            [item],
        )
        .unwrap();
        assert_eq!(
            count(c, "SELECT count(*) FROM file WHERE name = 'one.jpg'"),
            0
        );
        c.execute(
            "INSERT OR REPLACE INTO version (item_id, seq, file_id, created_ts) \
             SELECT ?1, 0, id, 0 FROM file WHERE name = 'three.jpg'",
            [item],
        )
        .unwrap();
        assert_eq!(
            count(c, "SELECT count(*) FROM file WHERE name = 'two.jpg'"),
            0
        );
        assert_eq!(
            count(c, "SELECT count(*) FROM file WHERE name = 'three.jpg'"),
            1
        );
    });
}

/// F2: a FIFO, a hard link or a symlink in the place of the database file is refused. The other file of the hard
/// link and the target of the symlink stay the same. The control: the same library without the entry opens.
#[test]
fn unsafe_database_files_are_refused() {
    let outside = |lib: &Path| {
        let o = lib.join("outside.db");
        fs::write(&o, "keep").unwrap();
        o
    };
    let lib = library("fifo");
    fs::create_dir(lib.join(DIR)).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        db_path(&lib),
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
        0,
    )
    .unwrap();
    assert_eq!(open_guarded(&lib).err().expect("fifo").kind, Kind::Unsafe);

    let lib = library("hardlink");
    fs::create_dir(lib.join(DIR)).unwrap();
    let o = outside(&lib);
    fs::hard_link(&o, db_path(&lib)).unwrap();
    assert_eq!(
        open_guarded(&lib).err().expect("hard link").kind,
        Kind::Unsafe
    );
    assert_eq!(fs::read(&o).unwrap(), b"keep");

    let lib = library("symlink");
    fs::create_dir(lib.join(DIR)).unwrap();
    let o = outside(&lib);
    std::os::unix::fs::symlink(&o, db_path(&lib)).unwrap();
    assert_eq!(
        open_guarded(&lib).err().expect("symlink").kind,
        Kind::Unsafe
    );
    assert_eq!(fs::read(&o).unwrap(), b"keep");

    let lib = library("dir-symlink");
    let real = lib.join("elsewhere");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, lib.join(DIR)).unwrap();
    assert_eq!(
        open_guarded(&lib).err().expect(".vernicia symlink").kind,
        Kind::Unsafe
    );
    assert_eq!(fs::read_dir(&real).unwrap().count(), 0);

    open_guarded(&library("safe")).expect("the control opens");
}

/// F1, F2: a wider mode of `.vernicia` and of the database file becomes 0700 and 0600 at the open.
#[test]
fn wide_modes_become_private() {
    let lib = library("wide");
    drop(open(&lib).expect("open"));
    fs::set_permissions(lib.join(DIR), fs::Permissions::from_mode(0o777)).unwrap();
    fs::set_permissions(db_path(&lib), fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!((mode(&lib.join(DIR)), mode(&db_path(&lib))), (0o777, 0o644));
    drop(open(&lib).expect("open again"));
    assert_eq!((mode(&lib.join(DIR)), mode(&db_path(&lib))), (0o700, 0o600));
}

/// F7: a library path through a symlinked parent opens. The database path is the canonical path.
#[test]
fn library_through_a_symlinked_parent() {
    let base = library("symlinked-parent");
    fs::create_dir_all(base.join("real/photos")).unwrap();
    std::os::unix::fs::symlink(base.join("real"), base.join("alias")).unwrap();
    let db = open(&base.join("alias/photos")).expect("open through the symlink");
    assert_eq!(db.path(), base.join("real/photos").join(DIR).join(FILE));
    assert!(base.join("real/photos").join(DIR).join(FILE).exists());
    // LIB-004: an old library there also gets its backup.
    v1_library(&base.join("real/old"), 4096, 0);
    drop(open(&base.join("alias/old")).expect("a migration through the symlink"));
    let backups = base.join("real/old").join(DIR).join(db::BACKUP_DIR);
    let b = Connection::open(backups.join("vernicia-v1.db")).unwrap();
    assert_eq!(user_version(&b).unwrap(), 1);
}

#[test]
fn pragmas_read_back() {
    let lib = library("pragmas");
    let db = open(&lib).expect("open");
    let get = |c: &Connection, p: &str| -> String {
        c.query_row(&format!("PRAGMA {p}"), [], |r| {
            r.get::<_, rusqlite::types::Value>(0)
        })
        .map(|v| format!("{v:?}"))
        .unwrap()
    };
    let w = write(&db, move |c| {
        [
            "journal_mode",
            "synchronous",
            "foreign_keys",
            "trusted_schema",
            "query_only",
            "cell_size_check",
            "recursive_triggers",
        ]
        .map(|p| get(c, p))
    });
    assert_eq!(
        w,
        [
            "Text(\"wal\")",
            "Integer(2)",
            "Integer(1)",
            "Integer(0)",
            "Integer(0)",
            "Integer(1)",
            "Integer(1)"
        ]
    );
    let defensive = write(&db, |c| {
        c.db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE)
            .unwrap()
    });
    assert!(defensive);
    let r = db.reader().expect("reader");
    let r = [
        "journal_mode",
        "foreign_keys",
        "trusted_schema",
        "query_only",
        "cell_size_check",
        "recursive_triggers",
    ]
    .map(|p| get(&r, p));
    assert_eq!(
        r,
        [
            "Text(\"wal\")",
            "Integer(1)",
            "Integer(0)",
            "Integer(1)",
            "Integer(1)",
            "Integer(1)"
        ]
    );
}

/// A version of an item that does not exist fails. The control: the same insert with an item passes.
#[test]
fn foreign_keys_are_on() {
    let lib = library("fk");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let item = add_item(c, "a.jpg", 0, None);
        let insert = |item: i64| {
            c.execute(
                "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, 1, 1, 0)",
                [item],
            )
        };
        let e = insert(item + 100).unwrap_err().to_string();
        assert!(e.contains("FOREIGN KEY"), "{e}");
        insert(item).expect("a version of an item");
    });
}

/// UT-LIB-004: a migration of a database of the current version makes a backup that opens and has that version.
#[test]
fn migration_makes_a_backup_that_opens() {
    let lib = library("backup");
    let db = open(&lib).expect("open");
    write(&db, |c| add_item(c, "kept.jpg", 0, None));
    drop(db);
    let mut c = Connection::open(db_path(&lib)).unwrap();
    let backups = lib.join(DIR).join(db::BACKUP_DIR);
    db::migrate(
        &mut c,
        &lib.join(DIR),
        &with_extra("CREATE TABLE extra (x)"),
    )
    .expect("migrate");
    assert_eq!(user_version(&c).unwrap(), latest() + 1);
    let file = backups.join(backup_name());
    assert_eq!(mode(&backups), 0o700);
    assert_eq!(mode(&file), 0o600);
    let b = Connection::open(&file).unwrap();
    assert_eq!(user_version(&b).unwrap(), latest());
    assert_eq!(count(&b, "SELECT count(*) FROM item"), 1);
    assert_eq!(
        count(
            &b,
            "SELECT count(*) FROM sqlite_schema WHERE name = 'extra'"
        ),
        0
    );
    let check: String = b
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
}

/// IT-LIB-004: a migration with a bad SQL statement leaves the version, the data and the backup. The control is
/// the test above: the same code with good SQL migrates.
#[test]
fn failed_migration_keeps_version_and_data() {
    let lib = library("failed");
    let db = open(&lib).expect("open");
    write(&db, |c| add_item(c, "kept.jpg", 0, None));
    drop(db);
    let mut c = Connection::open(db_path(&lib)).unwrap();
    let backups = lib.join(DIR).join(db::BACKUP_DIR);
    let bad = "CREATE TABLE extra (x); DELETE FROM item; NOT SQL;";
    let e = db::migrate(&mut c, &lib.join(DIR), &with_extra(bad)).unwrap_err();
    assert_eq!(e.kind, Kind::Migration, "{e}");
    assert_eq!(user_version(&c).unwrap(), latest());
    assert_eq!(count(&c, "SELECT count(*) FROM item"), 1);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM sqlite_schema WHERE name = 'extra'"
        ),
        0
    );
    let b = Connection::open(backups.join(backup_name())).unwrap();
    assert_eq!(count(&b, "SELECT count(*) FROM item"), 1);
    drop(c);
    let db = open(&lib).expect("the old file stays in use");
    assert_eq!(write(&db, |c| count(c, "SELECT count(*) FROM item")), 1);
}

/// LIB-044: UPDATE and DELETE of a history row abort. The control: an INSERT passes.
#[test]
fn history_is_append_only() {
    let lib = library("history");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let item = add_item(c, "a.jpg", 0, None);
        apply_edit(c, item, &Edit::Rating(3), Origin::Owner, None)
            .unwrap()
            .expect("a history row");
        for sql in [
            "UPDATE history SET new_value = 5",
            "DELETE FROM history",
            "INSERT OR REPLACE INTO history (id, ts, item_id, field, origin) VALUES (1, 0, 1, 'x', 'owner')",
        ] {
            let e = c.execute(sql, []).unwrap_err().to_string();
            assert!(e.contains("history is append-only"), "{sql}: {e}");
        }
        assert_eq!(count(c, "SELECT count(*) FROM history"), 1);
        // A delete of the item keeps its history.
        c.execute("DELETE FROM item WHERE id = ?1", [item]).unwrap();
        assert_eq!(count(c, "SELECT count(*) FROM history"), 1);
    });
}

/// The four rows of one edit: history, value, FTS and outbox.
fn rows(c: &Connection, item: i64) -> [i64; 4] {
    let q = |sql: &str| c.query_row(sql, [item], |r| r.get(0)).unwrap();
    [
        q("SELECT count(*) FROM history WHERE item_id = ?1"),
        q("SELECT count(*) FROM item WHERE id = ?1 AND title = 'Sunset'"),
        q("SELECT count(*) FROM item_fts WHERE item_fts MATCH 'sunset' AND rowid = ?1"),
        q("SELECT count(*) FROM sidecar_outbox WHERE item_id = ?1"),
    ]
}

/// UT-LIB-006 and LIB-044: `apply_edit` writes the four rows. The same value writes nothing. A bad value writes
/// nothing.
#[test]
fn apply_edit_writes_four_rows() {
    let lib = library("edit");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let item = add_item(c, "IMG_1.jpg", 0, None);
        assert_eq!(rows(c, item), [0, 0, 0, 0]);
        let title = Edit::Title(Some("Sunset".into()));
        let h = apply_edit(c, item, &title, Origin::Owner, Some(7)).unwrap();
        assert!(h.is_some());
        assert_eq!(rows(c, item), [1, 1, 1, 1]);
        let (field, old, new, origin, group): (String, Option<String>, String, String, i64) = c
            .query_row(
                "SELECT field, old_value, new_value, origin, group_id FROM history",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(
            (field.as_str(), old, new.as_str(), origin.as_str(), group),
            ("title", None, "Sunset", "owner", 7)
        );
        assert_eq!(
            apply_edit(c, item, &title, Origin::Owner, None).unwrap(),
            None
        );
        let e = apply_edit(c, item, &Edit::Rating(6), Origin::Owner, None).unwrap_err();
        assert_eq!(e.kind, Kind::BadValue, "{e}");
        let e = apply_edit(
            c,
            item,
            &Edit::Tags(vec!["a\nb".into()]),
            Origin::Owner,
            None,
        )
        .unwrap_err();
        assert_eq!(e.kind, Kind::BadValue, "{e}");
        assert_eq!(
            apply_edit(c, item + 1, &title, Origin::Owner, None)
                .unwrap_err()
                .kind,
            Kind::NoItem
        );
        assert_eq!(rows(c, item), [1, 1, 1, 1]);

        let tags = Edit::Tags(vec!["Taipei".into(), "beach".into()]);
        apply_edit(c, item, &tags, Origin::Owner, None)
            .unwrap()
            .unwrap();
        apply_edit(c, item, &Edit::Favourite(true), Origin::Owner, None)
            .unwrap()
            .unwrap();
        let fts = count(
            c,
            "SELECT count(*) FROM item_fts WHERE item_fts MATCH 'tags:taipei AND name:img_1'",
        );
        assert_eq!(fts, 1);
        let new: String = c
            .query_row(
                "SELECT new_value FROM history WHERE field = 'tags'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(new, "Taipei\nbeach");
        assert_eq!(count(c, "SELECT favourite FROM item"), 1);
        assert_eq!(count(c, "SELECT count(*) FROM history"), 3);
    });
}

/// A read connection refuses a write. The control: the writer does the same insert.
#[test]
fn reader_refuses_writes() {
    let lib = library("reader");
    let db = open(&lib).expect("open");
    let sql = "INSERT INTO tag (name) VALUES ('x')";
    let r = db.reader().expect("reader");
    let e = r.execute(sql, []).unwrap_err().to_string();
    assert!(e.contains("readonly") || e.contains("read only"), "{e}");
    write(&db, move |c| c.execute(sql, []).expect("writer insert"));
    assert_eq!(count(&r, "SELECT count(*) FROM tag"), 1);
}

/// A thread that `mark_ui_thread` marked fails the debug assertion at its first SQLite call. The control: an
/// unmarked thread passes.
#[cfg(debug_assertions)]
#[test]
fn ui_thread_assertion() {
    let lib = library("ui");
    let db = std::sync::Arc::new(open(&lib).expect("open"));
    let run = |mark: bool| {
        let db = std::sync::Arc::clone(&db);
        std::thread::spawn(move || {
            if mark {
                db::mark_ui_thread();
            }
            drop(db.reader());
        })
        .join()
    };
    assert!(run(false).is_ok());
    let panic = run(true).unwrap_err();
    assert_eq!(
        panic.downcast_ref::<&str>().copied(),
        Some("SQLite call on the UI thread")
    );
}

/// FTS5 with `remove_diacritics 2` and the prefix index. The control: a word that is not in the row finds nothing.
#[test]
fn fts_query_with_diacritics() {
    let lib = library("fts");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let item = add_item(c, "a.jpg", 0, None);
        apply_edit(
            c,
            item,
            &Edit::Title(Some("Café in Zürich, Ærøskøbing".into())),
            Origin::Owner,
            None,
        )
        .unwrap();
        let hits = |q: &str| {
            c.query_row(
                "SELECT count(*) FROM item_fts WHERE item_fts MATCH ?1",
                [q],
                |r| r.get::<_, i64>(0),
            )
            .unwrap()
        };
        for q in ["cafe", "CAFÉ", "zurich", "zür*", "zu*", "title:zürich"] {
            assert_eq!(hits(q), 1, "{q}");
        }
        assert_eq!(hits("tokyo"), 0);
        // A delete of the item deletes its FTS row (trigger, also with trusted_schema=OFF).
        c.execute("DELETE FROM item WHERE id = ?1", [item]).unwrap();
        assert_eq!(hits("cafe"), 0);
    });
}

/// The R*Tree box query of the place filter. The triggers follow an insert, a move and a delete. The control: a box
/// with no item finds nothing.
#[test]
fn rtree_box_query() {
    let lib = library("rtree");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let taipei = add_item(c, "t.jpg", 0, Some((25.03, 121.56)));
        let zurich = add_item(c, "z.jpg", 0, Some((47.37, 8.54)));
        add_item(c, "nogps.jpg", 0, None);
        let in_box = |lat: (f64, f64), lon: (f64, f64)| -> Vec<i64> {
            let mut s = c
                .prepare(
                    "SELECT id FROM item_geo WHERE min_lat >= ?1 AND max_lat <= ?2 AND min_lon >= ?3 \
                     AND max_lon <= ?4 ORDER BY id",
                )
                .unwrap();
            s.query_map(rusqlite::params![lat.0, lat.1, lon.0, lon.1], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let taiwan = ((21.0, 26.5), (119.0, 122.5));
        assert_eq!(in_box(taiwan.0, taiwan.1), [taipei]);
        assert_eq!(in_box((-90.0, 90.0), (-180.0, 180.0)), [taipei, zurich]);
        assert!(in_box((0.0, 1.0), (0.0, 1.0)).is_empty());
        c.execute(
            "UPDATE item SET lat = 22.6, lon = 120.3 WHERE id = ?1",
            [zurich],
        )
        .unwrap();
        assert_eq!(in_box(taiwan.0, taiwan.1), [taipei, zurich]);
        c.execute("DELETE FROM item WHERE id = ?1", [taipei])
            .unwrap();
        assert_eq!(in_box(taiwan.0, taiwan.1), [zurich]);
    });
}

const GRID_QUERY: &str = "SELECT id FROM item WHERE trashed_at IS NULL AND hidden = 0 AND burst_frame = 0 \
     ORDER BY capture_ts DESC, id";

/// Adds `n` items, every 10th hidden, every 7th in the trash and every 13th a frame of a burst that is not its cover.
/// Checks the plan and the result of the grid query.
/// Returns the insert time, the query time and the plan. The control of the plan check: an order by title needs a
/// temp B-tree.
fn grid(name: &str, n: i64) -> (Duration, Duration, Vec<String>) {
    let lib = library(name);
    let db = open(&lib).expect("open");
    // A fixed pseudo-random capture time for each item, with many equal times.
    let ts = |i: i64| (i * 7919) % 100_000 * 600;
    let shown = |i: i64| i % 10 != 0 && i % 7 != 0 && i % 13 != 0;
    let t = Instant::now();
    write(&db, move |c| {
        let tx = c.transaction().unwrap();
        {
            let mut s = tx
                .prepare(
                    "INSERT INTO item (kind, capture_ts, date_known, day, hidden, trashed_at, burst_frame) \
                     VALUES ('photo', ?1, 1, ?2, ?3, ?4, ?5)",
                )
                .unwrap();
            for i in 1..=n {
                let trashed = (i % 7 == 0).then_some(1);
                s.execute(rusqlite::params![
                    ts(i),
                    ts(i) / 86400,
                    i % 10 == 0,
                    trashed,
                    i % 13 == 0
                ])
                .unwrap();
            }
        }
        tx.commit().unwrap();
    });
    let insert = t.elapsed();
    let r = db.reader().expect("reader");
    let plan = |q: &str| -> Vec<String> {
        let mut s = r.prepare(&format!("EXPLAIN QUERY PLAN {q}")).unwrap();
        s.query_map([], |row| row.get(3))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    let p = plan(GRID_QUERY);
    assert_eq!(p, ["SCAN item USING COVERING INDEX item_grid"]);
    let control = plan(
        "SELECT id FROM item WHERE trashed_at IS NULL AND hidden = 0 AND burst_frame = 0 ORDER BY title",
    );
    assert!(
        control.iter().any(|d| d.contains("TEMP B-TREE")),
        "{control:?}"
    );
    let t = Instant::now();
    let ids: Vec<i64> = r
        .prepare(GRID_QUERY)
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let query = t.elapsed();
    let mut expected: Vec<i64> = (1..=n).filter(|&i| shown(i)).collect();
    expected.sort_by_key(|&i| (std::cmp::Reverse(ts(i)), i));
    assert_eq!(ids, expected);
    (insert, query, p)
}

/// The grid query uses the partial index `item_grid` alone: no temp B-tree and no table lookup.
#[test]
fn grid_query_plan() {
    grid("grid-20k", 20_000);
}

/// The grid at 500,000 items. Run it at the milestone gate in release:
/// `cargo test --release -p vernicia-core --test db -- --ignored --nocapture grid_order_500k`.
#[test]
#[ignore = "slow: milestone gate in release"]
fn grid_order_500k() {
    let (insert, query, p) = grid("grid-500k", 500_000);
    let lib = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("db-grid-500k");
    let c = raw(&lib);
    let t = Instant::now();
    let ok: String = c
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
    eprintln!("grid_order_500k: integrity_check {:?}", t.elapsed());
    eprintln!(
        "grid_order_500k: insert 500000 items {insert:?}, grid id list {query:?}, plan {p:?}"
    );
}

/// LIB-016: a delete of an item removes its file row and keeps its imported hash with no item. Then a new import
/// of the same bytes finds the hash in `imported_hash` and in no `file` row. The control: the file of another item
/// stays.
#[test]
fn item_delete_keeps_only_the_imported_hash() {
    let lib = library("lib016");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let gone = add_item(c, "gone.jpg", 0, None);
        let kept = add_item(c, "kept.jpg", 0, None);
        for item in [gone, kept] {
            c.execute(
                "INSERT INTO imported_hash (sha256, first_import_ts, item_id) \
                 SELECT sha256, 0, ?1 FROM file WHERE name = ?2",
                rusqlite::params![item, if item == gone { "gone.jpg" } else { "kept.jpg" }],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO sidecar (file_id, rel_path) SELECT id, CAST('gone.jpg.xmp' AS BLOB) FROM file WHERE name = 'gone.jpg'",
            [],
        )
        .unwrap();
        let sha = [gone as u8; 32];
        c.execute("DELETE FROM item WHERE id = ?1", [gone]).unwrap();
        let q = |sql: &str| {
            c.query_row(sql, [&sha[..]], |r| r.get::<_, Option<i64>>(0))
                .unwrap()
        };
        assert_eq!(q("SELECT count(*) FROM file WHERE sha256 = ?1"), Some(0));
        assert_eq!(
            q("SELECT count(*) FROM imported_hash WHERE sha256 = ?1"),
            Some(1)
        );
        assert_eq!(
            q("SELECT item_id FROM imported_hash WHERE sha256 = ?1"),
            None
        );
        assert_eq!(
            count(
                c,
                "SELECT count(*) FROM sidecar WHERE rel_path = CAST('gone.jpg.xmp' AS BLOB) AND file_id IS NULL"
            ),
            1
        );
        assert_eq!(
            count(c, "SELECT count(*) FROM file WHERE name = 'kept.jpg'"),
            1
        );
    });
}

/// A job that panics in a transaction: the caller gets an error, the transaction rolls back and the next job runs.
#[test]
fn writer_survives_a_panicking_job() {
    let lib = library("writer-panic");
    let db = open(&lib).expect("open");
    let rx: std::sync::mpsc::Receiver<()> = db.writer().call(|c| {
        let tx = c.transaction().unwrap();
        tx.execute("INSERT INTO tag (name) VALUES ('x')", [])
            .unwrap();
        panic!("a job panics in its transaction");
    });
    assert!(rx.recv().is_err());
    assert_eq!(write(&db, |c| count(c, "SELECT count(*) FROM tag")), 0);
}

/// A drop of `Db` runs each queued job before the writer stops.
#[test]
fn writer_runs_queued_jobs_before_drop() {
    const N: usize = 200;
    let lib = library("writer-drop");
    let db = open(&lib).expect("open");
    let ran = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    for i in 0..N {
        let ran = std::sync::Arc::clone(&ran);
        drop(db.writer().call(move |c| {
            c.execute("INSERT INTO tag (name) VALUES (?1)", [i.to_string()])
                .unwrap();
            ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }));
    }
    drop(db);
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), N);
    let db = open(&lib).expect("open again");
    assert_eq!(
        write(&db, |c| count(c, "SELECT count(*) FROM tag")),
        N as i64
    );
}

/// F5: an old file, a symlink or a journal in the place of the backup is removed, and the backup is a new private
/// file. The target of the symlink stays the same.
#[test]
fn backup_replaces_an_old_entry() {
    let lib = library("backup-old");
    drop(open(&lib).expect("open"));
    let backups = lib.join(DIR).join(db::BACKUP_DIR);
    fs::create_dir(&backups).unwrap();
    let target = lib.join("outside.txt");
    fs::write(&target, "keep").unwrap();
    let file = backups.join(backup_name());
    std::os::unix::fs::symlink(&target, &file).unwrap();
    fs::write(backups.join(format!("{}-journal", backup_name())), "stale").unwrap();
    let mut c = raw(&lib);
    db::migrate(
        &mut c,
        &lib.join(DIR),
        &with_extra("CREATE TABLE extra (x)"),
    )
    .expect("migrate");
    assert_eq!(fs::read(&target).unwrap(), b"keep");
    assert!(!fs::symlink_metadata(&file).unwrap().is_symlink());
    assert_eq!(mode(&file), 0o600);
    assert!(!backups.join(format!("{}-journal", backup_name())).exists());
    assert_eq!(
        user_version(&Connection::open(&file).unwrap()).unwrap(),
        latest()
    );
}

/// A library at `lib` with a database of schema version 1, pages of `page_size` bytes, and `mib` rows of 1 MiB.
fn v1_library(lib: &Path, page_size: i64, mib: usize) {
    fs::create_dir_all(lib.join(DIR)).unwrap();
    let mut c = raw(lib);
    c.pragma_update(None, "page_size", page_size).unwrap();
    c.pragma_update(None, "journal_mode", "WAL").unwrap();
    db::migrate(&mut c, &lib.join(DIR), &MIGRATIONS[..1]).unwrap();
    for _ in 0..mib {
        c.execute(
            "INSERT INTO history (ts, item_id, field, old_value, origin) \
             VALUES (0, 1, 'title', zeroblob(1048576), 'owner')",
            [],
        )
        .unwrap();
    }
}

/// B7, LIB-004: pages of 64 KiB let a small file of another program give a large backup: a page of zeros can be
/// a hole of the file system. The migration refuses the backup of such a database, writes no backup, and the version
/// stays. The control: the same database with pages of 4096 bytes migrates.
#[test]
fn backup_refuses_large_pages() {
    for (size, migrates) in [(4096, true), (65536, false)] {
        let lib = library(&format!("pages-{size}"));
        v1_library(&lib, size, 0);
        let r = open(&lib);
        let c = raw(&lib);
        let page: i64 = c
            .pragma_query_value(None, "page_size", |r| r.get(0))
            .unwrap();
        assert_eq!(page, size, "the control: the page size");
        if migrates {
            drop(r.expect("open"));
            assert_eq!(user_version(&raw(&lib)).unwrap(), latest());
        } else {
            let e = r.err().expect("refused");
            assert_eq!(e.kind, Kind::Foreign, "{e}");
            assert_eq!(user_version(&c).unwrap(), 1);
            assert!(
                !lib.join(DIR)
                    .join(db::BACKUP_DIR)
                    .join("vernicia-v1.db")
                    .exists()
            );
        }
    }
}

/// The library of the import of version 3 (`tests/fixtures/v3-library.sql`) at `lib`, with no photo files.
fn v3_library(lib: &Path) {
    fs::create_dir_all(lib.join(DIR)).unwrap();
    let mut c = raw(lib);
    c.pragma_update(None, "journal_mode", "WAL").unwrap();
    db::migrate(&mut c, &lib.join(DIR), &MIGRATIONS[..3]).unwrap();
    // One transaction: the foreign key of `item.current_version_id` is checked at the commit.
    let tx = c.transaction().unwrap();
    tx.execute_batch(include_str!("fixtures/v3-library.sql"))
        .unwrap();
    tx.commit().unwrap();
}

/// LIB-004: an open that read the old version while another open migrates the library waits for the lock of
/// `.vernicia`. It then reads the new version, makes no backup and keeps the backup of the first open. The test plays
/// the first open: it holds the lock, makes the backup and migrates. Control: the second open called `migrates`, so it
/// read version 3.
#[test]
fn a_second_open_keeps_the_backup_of_the_first() {
    const FIRST: &[u8] = b"the backup of the first open";
    let lib = library("two-migrations");
    v3_library(&lib);
    let dir = lib.join(DIR);
    let lock = fs::File::open(&dir).unwrap();
    lock.lock().unwrap();
    let (old, reads_old) = std::sync::mpsc::channel();
    let (go, migrated) = std::sync::mpsc::channel::<()>();
    let l = lib.clone();
    let second = std::thread::spawn(move || {
        Db::open_with(&l, &state(), db::How::New, &|| {
            old.send(()).unwrap();
            migrated.recv().unwrap();
        })
        .map(drop)
    });
    reads_old
        .recv_timeout(Duration::from_secs(60))
        .expect("the second open reads version 3");
    let backups = dir.join(db::BACKUP_DIR);
    let backup = backups.join("vernicia-v3.db");
    fs::create_dir_all(&backups).unwrap();
    fs::write(&backup, FIRST).unwrap();
    go.send(()).unwrap();
    // The second open either waits for the lock, with one more descriptor of `.vernicia`, or replaces the backup.
    let real = dir.canonicalize().unwrap();
    let folders = || {
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .filter(|e| fs::read_link(e.as_ref().unwrap().path()).is_ok_and(|p| p == real))
            .count()
    };
    let end = Instant::now() + Duration::from_secs(60);
    while folders() < 3 && fs::read(&backup).is_ok_and(|b| b == FIRST) {
        assert!(Instant::now() < end, "the second open does not go on");
        std::thread::yield_now();
    }
    let c = raw(&lib);
    c.execute_batch("BEGIN IMMEDIATE").unwrap();
    c.execute_batch(&MIGRATIONS[3..].concat()).unwrap();
    c.pragma_update(None, "user_version", latest()).unwrap();
    c.execute_batch("COMMIT").unwrap();
    lock.unlock().unwrap();
    second.join().unwrap().expect("the second open");
    assert_eq!(user_version(&c).unwrap(), latest());
    assert_eq!(
        fs::read(&backup).unwrap(),
        FIRST,
        "the second open replaced the backup"
    );
}

/// Each table and its columns.
fn columns(c: &Connection) -> Vec<(String, String)> {
    let mut s = c
        .prepare(
            "SELECT t.name, group_concat('\"' || i.name || '\"', ', ' ORDER BY i.cid) \
             FROM sqlite_schema t, pragma_table_info(t.name) i WHERE t.type = 'table' GROUP BY t.name",
        )
        .unwrap();
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// The values of the columns `of` of each row, one line for each row. An import that ended is not there: version 10 deletes its job.
fn all_rows(c: &Connection, of: &[(String, String)]) -> Vec<String> {
    let mut out = Vec::new();
    for (table, cols) in of {
        let open = match table.as_str() {
            "import_job" => "WHERE ended_ts IS NULL",
            _ => "",
        };
        let mut s = c
            .prepare(&format!("SELECT {cols} FROM {table} {open}"))
            .unwrap();
        let n = s.column_count();
        let mut q = s.query([]).unwrap();
        while let Some(r) = q.next().unwrap() {
            let values: Vec<_> = (0..n).map(|i| r.get_ref(i).unwrap()).collect();
            out.push(format!("{table}: {values:?}"));
        }
    }
    out.sort_unstable();
    out
}

/// LIB-004, LIB-047: a version 3 library with the rows of the import of commit 38d1573
/// (`tests/fixtures/v3-library.sql`) migrates to the newest version. Each value of each table is the same, and the
/// new columns of each file are null. The backup has version 3 and the same rows. The control: before the open, the
/// library has version 3, 11 files and no column for a video part.
#[test]
fn v3_library_migrates() {
    let lib = library("v3-migration");
    v3_library(&lib);
    let c = raw(&lib);
    let old = columns(&c);
    let before = all_rows(&c, &old);
    assert_eq!(user_version(&c).unwrap(), 3);
    assert_eq!(count(&c, "SELECT count(*) FROM file"), 11);
    assert!(!old.iter().any(|(_, cols)| cols.contains("motion_")));
    drop(c);
    drop(open(&lib).expect("open"));
    let c = raw(&lib);
    assert_eq!(user_version(&c).unwrap(), latest());
    assert_eq!(all_rows(&c, &old), before);
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM file \
             WHERE coalesce(motion_offset, motion_len, motion_still_us) IS NULL"
        ),
        11
    );
    let b = Connection::open(lib.join(DIR).join(db::BACKUP_DIR).join("vernicia-v3.db")).unwrap();
    assert_eq!(user_version(&b).unwrap(), 3);
    assert_eq!(columns(&b), old);
    assert_eq!(all_rows(&b, &old), before);
}

/// LIB-004, VLT-002: a version 4 library migrates to the newest version. Its rows are the ones of the version 3 fixture
/// and a video part, which only version 4 has. Each value of each table is the same. The new tables are empty. The backup has version 4 and the same rows. The control: before
/// the open, the library has version 4 and no table for locked pictures.
#[test]
fn v4_library_migrates() {
    let lib = library("v4-migration");
    v3_library(&lib);
    let mut c = raw(&lib);
    db::migrate(&mut c, &lib.join(DIR), &MIGRATIONS[..4]).unwrap();
    c.execute_batch(
        "UPDATE file SET motion_offset = 1, motion_len = 16, motion_still_us = 5 WHERE id = 1",
    )
    .unwrap();
    assert_eq!(user_version(&c).unwrap(), 4);
    let old = columns(&c);
    assert!(!old.iter().any(|(t, _)| t.starts_with("vault_")));
    let before = all_rows(&c, &old);
    drop(c);
    drop(open(&lib).expect("open"));
    let c = raw(&lib);
    assert_eq!(user_version(&c).unwrap(), latest());
    assert_eq!(all_rows(&c, &old), before);
    for t in ["vault_op", "vault_op_file", "vault_clean", "vault_stay"] {
        assert_eq!(count(&c, &format!("SELECT count(*) FROM {t}")), 0);
    }
    let b = Connection::open(lib.join(DIR).join(db::BACKUP_DIR).join("vernicia-v4.db")).unwrap();
    assert_eq!(user_version(&b).unwrap(), 4);
    assert_eq!(all_rows(&b, &old), before);
}

/// VLT-003: version 6 makes the empty journal again. With a row in it, the migration stops, and the row stays.
#[test]
fn migration_6_stops_at_a_row_of_the_journal() {
    for (n, rows) in [("empty", 0), ("row", 1)] {
        let lib = library(&format!("journal-{n}"));
        drop(open(&lib).expect("open"));
        let c = raw(&lib);
        c.execute_batch(&format!(
            "DROP TRIGGER import_group_gone; DROP TABLE import_group_item; DROP TABLE import_group; \
             ALTER TABLE import_job DROP COLUMN group_ts; ALTER TABLE import_job DROP COLUMN group_id; \
             ALTER TABLE item DROP COLUMN burst_fixed; ALTER TABLE item DROP COLUMN unseen; ALTER TABLE item DROP COLUMN changed; DROP TABLE trash_file; DROP TABLE vault_stay; DROP TABLE vault_op_file; DROP TABLE vault_op; DROP TABLE vault_clean; {} PRAGMA user_version = 5;",
            include_str!("../src/db/0005_v5.sql")
        ))
        .unwrap();
        if rows == 1 {
            c.execute_batch("INSERT INTO vault_op VALUES (1, 'lock', 1, zeroblob(16), 'verified')")
                .unwrap();
        }
        drop(c);
        assert_eq!(open(&lib).is_ok(), rows == 0, "{n}");
        let c = raw(&lib);
        assert_eq!(
            user_version(&c).unwrap(),
            if rows == 0 { latest() } else { 5 }
        );
        assert_eq!(count(&c, "SELECT count(*) FROM vault_op"), rows);
    }
}

/// LIB-004, VLT-003: a version 6 library with an open row in the journal migrates to the newest version. Each value of each
/// table is the same, and the new table is empty. The backup has version 6 and the same rows. A build
/// without the store refuses the open row before the migration.
#[test]
fn v6_library_migrates() {
    let lib = library("v6-migration");
    v3_library(&lib);
    let mut c = raw(&lib);
    db::migrate(&mut c, &lib.join(DIR), &MIGRATIONS[..6]).unwrap();
    c.execute_batch(
        "INSERT INTO vault_op VALUES (1, 'lock', 1, zeroblob(16), 'verified', NULL); \
         INSERT INTO vault_op_file VALUES (1, '0', x'61', 5, zeroblob(32), 9, zeroblob(32)); \
         INSERT INTO vault_clean VALUES (zeroblob(32))",
    )
    .unwrap();
    assert_eq!(user_version(&c).unwrap(), 6);
    let old = columns(&c);
    assert!(!old.iter().any(|(t, _)| t == "vault_stay"), "control");
    let before = all_rows(&c, &old);
    drop(c);
    let bytes = fs::read(db_path(&lib)).unwrap();
    let opened = open(&lib);
    if !vernicia_core::HAS_VAULT {
        assert_eq!(opened.err().expect("refused").kind, Kind::NoVault);
        assert!(fs::read(db_path(&lib)).unwrap() == bytes, "a file changed");
        let c = raw(&lib);
        assert_eq!(user_version(&c).unwrap(), 6);
        assert_eq!(all_rows(&c, &old), before);
        return;
    }
    drop(opened.expect("open"));
    let c = raw(&lib);
    assert_eq!(user_version(&c).unwrap(), latest());
    assert_eq!(all_rows(&c, &old), before);
    assert_eq!(count(&c, "SELECT count(*) FROM vault_stay"), 0);
    let b = Connection::open(lib.join(DIR).join(db::BACKUP_DIR).join("vernicia-v6.db")).unwrap();
    assert_eq!(user_version(&b).unwrap(), 6);
    assert_eq!(all_rows(&b, &old), before);
}

/// VIEW-016: each picture that is in the library before version 9 counts as looked at, and its file did not change. The
/// other values of each table are the same. The control: a row with the value 2 is refused.
#[test]
fn v8_library_migrates() {
    let lib = library("v8-migration");
    v3_library(&lib);
    let mut c = raw(&lib);
    db::migrate(&mut c, &lib.join(DIR), &MIGRATIONS[..8]).unwrap();
    assert_eq!(user_version(&c).unwrap(), 8);
    let old = columns(&c);
    let before = all_rows(&c, &old);
    let items = count(&c, "SELECT count(*) FROM item");
    assert!(items > 0, "control");
    drop(c);
    drop(open(&lib).expect("open"));
    let c = raw(&lib);
    assert_eq!(user_version(&c).unwrap(), latest());
    assert_eq!(all_rows(&c, &old), before);
    let clear = "SELECT count(*) FROM item WHERE unseen = 0 AND changed = 0";
    assert_eq!(count(&c, clear), items);
    for n in ["unseen", "changed"] {
        assert!(c.execute(&format!("UPDATE item SET {n} = 2"), []).is_err());
    }
}

/// EVT-030: an import from before version 10 has no group, and an open one gets none. The jobs that ended are gone: they have the
/// time and the source of their import.
#[test]
fn v9_library_migrates() {
    let lib = library("v9-migration");
    v3_library(&lib);
    let mut c = raw(&lib);
    db::migrate(&mut c, &lib.join(DIR), &MIGRATIONS[..9]).unwrap();
    let old = columns(&c);
    let before = all_rows(&c, &old);
    let jobs = |c: &Connection, ended: &str| {
        count(
            c,
            &format!("SELECT count(*) FROM import_job WHERE ended_ts IS {ended}"),
        )
    };
    assert_eq!((jobs(&c, "NULL"), jobs(&c, "NOT NULL")), (1, 1), "control");
    drop(c);
    drop(open(&lib).expect("open"));
    let c = raw(&lib);
    assert_eq!(user_version(&c).unwrap(), 11);
    assert_eq!(all_rows(&c, &old), before);
    assert_eq!((jobs(&c, "NULL"), jobs(&c, "NOT NULL")), (1, 0));
    let new = "SELECT (SELECT count(*) FROM import_group) + (SELECT count(*) FROM import_group_item) \
               + (SELECT count(*) FROM import_job WHERE group_ts IS NOT NULL OR group_id IS NOT NULL)";
    assert_eq!(count(&c, new), 0);
}

/// LIB-046: version 11 takes the series apart that the old rule by time made of single shots, and an import then leaves their
/// pictures alone. These series stay: three frames with small gaps, one with the burst tag, one with a number in each frame, one
/// with a cover of the user, and frames of a Canon camera that are too fast for a hand.
#[test]
fn v10_library_migrates() {
    let lib = library("v10-migration");
    v3_library(&lib);
    let mut c = raw(&lib);
    db::migrate(&mut c, &lib.join(DIR), &MIGRATIONS[..10]).unwrap();
    c.execute_batch(
        "INSERT INTO camera (id, make, model) VALUES (901, 'Canon', 'X'), (902, 'Sony', 'Y')",
    )
    .unwrap();
    // (camera, the milliseconds of the frames, the tag, numbers, the frame of the cover, stays)
    type Set = (i64, &'static [i64], Option<&'static str>, bool, usize, bool);
    let sets: [Set; 11] = [
        (902, &[0, 400], None, false, 0, false),
        (902, &[0, 400, 900], None, false, 0, false),
        (902, &[0, 400, 899], None, false, 0, true),
        (902, &[0, 990], Some("TAG"), false, 0, true),
        (902, &[0, 990], None, true, 0, true),
        (902, &[0, 990], None, false, 1, true),
        (901, &[0, 400, 800], None, false, 0, false),
        (901, &[0, 149, 298], None, false, 0, true),
        (901, &[0, 150, 298], None, false, 0, false),
        (901, &[0, 50], None, false, 0, false),
        (902, &[900, 1300, 1700, 2100], None, false, 0, true),
    ];
    for (i, (camera, frames, tag, numbers, cover, _)) in (1..).zip(sets) {
        let id = |f: usize| 10_000 + i * 100 + f as i64;
        for (f, ms) in frames.iter().enumerate() {
            c.execute(
                "INSERT INTO item (id, kind, capture_ts, date_known, day, camera_id, subsec_ms, seq_no, camera_burst) \
                 VALUES (?1, 'photo', ?2, 1, 0, ?3, ?4, ?5, ?6)",
                rusqlite::params![id(f), i * 1000 + ms / 1000, camera, ms % 1000, numbers.then_some(f as i64 + 1), tag],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO burst (id, cover_id) VALUES (?1, ?2)",
            [500 + i, id(cover)],
        )
        .unwrap();
        c.execute(
            "UPDATE item SET burst_id = ?1 WHERE id BETWEEN ?2 AND ?2 + 99",
            [500 + i, id(0)],
        )
        .unwrap();
    }
    // Two real bursts and single shots in one old series: 0 to 400 ms, 1000 ms, and 1900 to 2100 ms.
    for (f, ms) in [0, 100, 200, 300, 400, 1000, 1900, 2000, 2100]
        .into_iter()
        .enumerate()
    {
        c.execute(
            "INSERT INTO item (id, kind, capture_ts, date_known, day, camera_id, subsec_ms) \
             VALUES (?1, 'photo', ?2, 1, 0, 902, ?3)",
            [20_000 + f as i64, 90_000 + ms / 1000, ms % 1000],
        )
        .unwrap();
    }
    c.execute_batch(
        "INSERT INTO burst (id, cover_id) VALUES (600, 20000); UPDATE item SET burst_id = 600 WHERE id >= 20000",
    )
    .unwrap();
    let old = columns(&c);
    let others = count(&c, "SELECT count(*) FROM item WHERE id < 10000");
    drop(c);
    drop(open(&lib).expect("open"));
    let c = raw(&lib);
    assert_eq!(user_version(&c).unwrap(), 11);
    for (i, set) in (1..).zip(sets) {
        let (from, n) = (10_000 + i * 100, set.1.len() as i64);
        let state = |what: &str| {
            let range = format!("id BETWEEN {from} AND {from} + 99");
            count(
                &c,
                &format!("SELECT count(*) FROM item WHERE {range} AND {what}"),
            )
        };
        let (stays, goes) = if set.5 { (n, 0) } else { (0, n) };
        assert_eq!(state(&format!("burst_id = 500 + {i}")), stays, "{set:?}");
        assert_eq!(
            state("burst_id IS NULL AND burst_fixed = 1 AND burst_frame = 0"),
            goes,
            "{set:?}"
        );
        assert_eq!(
            state("burst_frame = 0"),
            if set.5 { 1 } else { n },
            "{set:?}"
        );
    }
    assert_eq!(
        count(
            &c,
            "SELECT count(*) FROM item WHERE id < 10000 AND burst_fixed = 0"
        ),
        others
    );
    let sets = "SELECT i.id * 100000 + coalesce(b.cover_id, 0) + i.burst_fixed FROM item i \
                LEFT JOIN burst b ON b.id = i.burst_id WHERE i.id >= 20000 ORDER BY i.id";
    let mut s = c.prepare(sets).unwrap();
    let have: Vec<i64> = s
        .query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let covers = [
        20_000, 20_000, 20_000, 20_000, 20_000, 1, 20_006, 20_006, 20_006,
    ];
    let want: Vec<i64> = (20_000..)
        .zip(covers)
        .map(|(i, c)| i * 100_000 + c)
        .collect();
    assert_eq!(have, want);
    assert_eq!(columns(&c).len(), old.len());
}

/// VLT-007: a build without the store refuses a library with a lock or an unlock that did not end, and changes nothing. A
/// build with the store opens it. The control: the lists of the clean and of the changed files refuse no library, and
/// their rows stay.
#[test]
fn a_build_without_the_store_refuses_an_unfinished_lock() {
    let lib = library("no-vault");
    let run = |sql: &str| {
        let c = Connection::open(db_path(&lib)).unwrap();
        c.execute_batch(sql).unwrap();
    };
    let rows = || {
        let c = Connection::open(db_path(&lib)).unwrap();
        ["vault_op", "vault_op_file", "vault_clean", "vault_stay"].map(|t| {
            c.query_row(&format!("SELECT count(*) FROM {t}"), [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
        })
    };
    drop(open(&lib).expect("a new library"));
    run("INSERT INTO vault_clean VALUES (zeroblob(32)); INSERT INTO vault_stay VALUES (1, X'61')");
    drop(open(&lib).expect("nothing waits"));
    assert_eq!(rows(), [0, 0, 1, 1]);
    for op in [
        "'lock', 1, 'planned', NULL",
        "'lock', 1, 'verified', NULL",
        "'lock', 1, 'deleting', zeroblob(32)",
        "'unlock', NULL, 'planned', NULL",
        "'unlock', 1, 'recorded', NULL",
    ] {
        run(&format!(
            "DELETE FROM vault_op; \
             INSERT INTO vault_op (id, store_id, direction, item_id, step, slots_sha256) \
             VALUES (1, zeroblob(16), {op}); \
             INSERT INTO vault_op_file (op_id, part) VALUES (1, 'm')"
        ));
        let before = fs::read(db_path(&lib)).unwrap();
        let kind = open(&lib).err().map(|e| e.kind);
        if vernicia_core::HAS_VAULT {
            assert_eq!(kind, None, "{op}");
        } else {
            assert_eq!(kind, Some(Kind::NoVault), "{op}");
            assert_eq!(fs::read(db_path(&lib)).unwrap(), before, "{op}");
        }
        assert_eq!(rows(), [1, 1, 1, 1], "{op}");
    }
}

/// VLT-007: the row of the lock is only in the `-wal`, first with a second connection and then with none. The refusal
/// changes neither file. The accepted offer of a rebuild (LIB-048) also gives the refusal and moves no file, because
/// the database is not damaged.
#[test]
fn a_build_without_the_store_refuses_a_lock_in_the_wal() {
    let lib = library("no-vault-wal");
    drop(open(&lib).expect("a new library"));
    let wal = lib.join(DIR).join(format!("{FILE}-wal"));
    let old = fs::read(db_path(&lib)).unwrap();
    let c = raw(&lib);
    c.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .unwrap();
    c.execute_batch(
        "INSERT INTO vault_op (id, store_id, direction, item_id, step) \
         VALUES (1, zeroblob(16), 'lock', 1, 'planned')",
    )
    .unwrap();
    let files = || (fs::read(db_path(&lib)).unwrap(), fs::read(&wal).unwrap());
    let before = files();
    assert!(before.0 == old && !before.1.is_empty(), "control");
    if vernicia_core::HAS_VAULT {
        drop(open(&lib).expect("a build with the store"));
        return;
    }
    let refused = || {
        for how in [db::How::Existing, db::How::Rebuild] {
            let e = Db::open_with(&lib, &state(), how, &|| ()).err();
            assert_eq!(e.map(|e| e.kind), Some(Kind::NoVault));
            assert!(files() == before, "a file changed");
            assert!(!lib.join(DIR).join(db::REBUILD).exists());
        }
    };
    refused();
    drop(c);
    refused();
}

/// VLT-003, B7: the CHECKs of the journal and of the clean list. The controls: the good rows of a lock and of an unlock.
#[test]
fn the_journal_of_locked_pictures_refuses_bad_rows() {
    let lib = library("vault-checks");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let mut n = 0;
        let mut op = |values: &str| {
            n += 1;
            c.execute_batch(&format!(
                "INSERT INTO vault_op (id, store_id, direction, item_id, step, slots_sha256) \
                 VALUES ({n}, randomblob(16), {values})"
            ))
        };
        for good in [
            "'lock', 1, 'planned', NULL",
            "'lock', 1, 'verified', NULL",
            "'lock', 1, 'deleting', zeroblob(32)",
            "'unlock', NULL, 'planned', zeroblob(32)",
            "'unlock', NULL, 'planned', NULL",
            "'unlock', 1, 'recorded', NULL",
        ] {
            op(good).unwrap();
        }
        for bad in [
            "'lock', NULL, 'planned', NULL",
            "'lock', 1, 'recorded', NULL",
            "'unlock', 1, 'planned', NULL",
            "'unlock', NULL, 'recorded', NULL",
            "'unlock', 1, 'verified', NULL",
            "'unlock', 1, 'deleting', NULL",
            "'lock', 1, 'deleting', NULL",
            "'lock', 1, 'verified', zeroblob(32)",
            "'lock', 1, 'deleting', zeroblob(31)",
            "'move', 1, 'planned', NULL",
        ] {
            let e = op(bad).expect_err(bad).to_string();
            assert!(e.contains("CHECK constraint failed"), "{bad}: {e}");
        }
        let id = "INSERT INTO vault_op VALUES (99, 'lock', 1, zeroblob(15), 'planned', NULL)";
        assert!(c.execute_batch(id).is_err());
        let file = |values: &str| {
            c.execute_batch(&format!("INSERT INTO vault_op_file VALUES (1, {values})"))
        };
        let (h, no) = ("zeroblob(32)", "NULL, NULL");
        for good in [
            format!("'m', NULL, {no}, {no}"),
            format!("'t', NULL, {no}, 9, {h}"),
            format!("'0', x'61', 0, {h}, {no}"),
            format!("'12', x'61', 5, {h}, 9, {h}"),
        ] {
            file(&good).expect(&good);
        }
        for bad in [
            // The part is not the end of a name in the store.
            format!("'x', x'61', 5, {h}, {no}"),
            format!("'', x'61', 5, {h}, {no}"),
            format!("'-1', x'61', 5, {h}, {no}"),
            format!("'01', x'61', 5, {h}, {no}"),
            format!("'1/../2', x'61', 5, {h}, {no}"),
            // A file of the item with no path, and a path of the metadata.
            format!("'2', NULL, 5, {h}, {no}"),
            format!("'2', x'', 5, {h}, {no}"),
            format!("'2', zeroblob(4097), 5, {h}, {no}"),
            format!("'m', x'61', 5, {h}, {no}"),
            // One value of a pair, and a wrong length.
            format!("'2', x'61', 5, NULL, {no}"),
            format!("'2', x'61', NULL, {h}, {no}"),
            format!("'2', x'61', -1, {h}, {no}"),
            format!("'2', x'61', 5, zeroblob(31), {no}"),
            format!("'2', x'61', 5, {h}, 9, NULL"),
            format!("'2', x'61', 5, {h}, NULL, {h}"),
            format!("'2', x'61', 5, {h}, 0, {h}"),
        ] {
            let e = file(&bad).expect_err(&bad).to_string();
            assert!(e.contains("constraint failed"), "{bad}: {e}");
        }
        // The files of an item go with its row.
        c.execute_batch("DELETE FROM vault_op WHERE id = 1")
            .unwrap();
        assert_eq!(count(c, "SELECT count(*) FROM vault_op_file"), 0);
        c.execute_batch("INSERT INTO vault_clean VALUES (zeroblob(32))")
            .unwrap();
        assert!(
            c.execute_batch("INSERT INTO vault_clean VALUES (zeroblob(31))")
                .is_err()
        );
        let stay = |rel: &str| {
            c.execute_batch(&format!("INSERT INTO vault_stay (rel_path) VALUES ({rel})"))
        };
        stay("x'61'").unwrap();
        stay("zeroblob(4096)").unwrap();
        for bad in ["NULL", "x''", "'a'", "zeroblob(4097)"] {
            assert!(stay(bad).is_err(), "{bad}");
        }
    });
}

/// LIB-044: an edit of the rating or of a mark writes nothing into the index, and the search finds the item as before.
/// The control: an edit of a title, of a description and of tags changes the index and the result.
#[test]
fn only_an_edit_of_a_text_changes_the_index() {
    let lib = library("edit-index");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let id = add_item(c, "a.jpg", 0, None);
        let edit = |c: &mut Connection, e: Edit| {
            assert!(
                apply_edit(c, id, &e, Origin::Owner, None)
                    .unwrap()
                    .is_some()
            );
        };
        let index = |c: &Connection| all_rows(c, &columns_of_index(c));
        let hits = |c: &Connection| {
            ["harbour", "sunset", "boat", "jpg"].map(|w| {
                count(
                    c,
                    &format!("SELECT count(*) FROM item_fts WHERE item_fts MATCH '{w}'"),
                )
            })
        };
        let mut before = index(c);
        for (e, found) in [
            (Edit::Title(Some("Harbour".into())), [1, 0, 0, 1]),
            (Edit::Description(Some("Sunset".into())), [1, 1, 0, 1]),
            (Edit::Tags(vec!["Boat".into()]), [1, 1, 1, 1]),
        ] {
            edit(c, e);
            assert_ne!(index(c), before);
            assert_eq!(hits(c), found);
            before = index(c);
        }
        for e in [Edit::Rating(4), Edit::Favourite(true), Edit::Hidden(true)] {
            edit(c, e);
            assert_eq!(index(c), before);
            assert_eq!(hits(c), [1; 4]);
        }
        edit(c, Edit::Title(None));
        assert_eq!(hits(c), [0, 1, 1, 1]);
    });
}

fn columns_of_index(c: &Connection) -> Vec<(String, String)> {
    let mut all = columns(c);
    all.retain(|(t, _)| t.starts_with("item_fts_"));
    all
}

/// LIB-047, B7: the CHECKs of the video part, for an INSERT and for an UPDATE of a file of 1000 bytes. The controls:
/// each good range passes the same statements.
#[test]
fn motion_columns_refuse_bad_ranges() {
    type Part = (Option<i64>, Option<i64>, Option<i64>);
    // The limits of the schema are the limits of the reply check.
    const STILL_MAX: i64 = vernicia_proto::MAX_STILL_US as i64;
    const { assert!(vernicia_proto::MIN_MOTION_LEN == 16) };
    let good: [Part; 6] = [
        (None, None, None),
        (Some(1), Some(16), None),
        (Some(1), Some(999), Some(0)),
        // The exact end of the file.
        (Some(984), Some(16), None),
        (Some(100), Some(900), Some(STILL_MAX)),
        (Some(100), Some(899), Some(1)),
    ];
    let bad: [Part; 18] = [
        // One of the two values.
        (Some(100), None, None),
        (None, Some(16), None),
        (Some(0), Some(16), None),
        (Some(-1), Some(16), None),
        (Some(i64::MIN), Some(16), None),
        (Some(100), Some(15), None),
        (Some(100), Some(0), None),
        (Some(100), Some(-16), None),
        // Past the end of the file.
        (Some(100), Some(901), None),
        (Some(985), Some(16), None),
        (Some(1000), Some(16), None),
        (Some(i64::MAX), Some(16), None),
        (Some(1), Some(i64::MAX), None),
        (Some(i64::MAX), Some(i64::MAX), None),
        // The time of the still image.
        (None, None, Some(0)),
        (Some(100), None, Some(0)),
        (Some(100), Some(16), Some(-1)),
        (Some(100), Some(16), Some(STILL_MAX + 1)),
    ];
    let lib = library("motion-checks");
    let db = open(&lib).expect("open");
    write(&db, move |c| {
        let insert = |(offset, len, still): Part| {
            c.execute(
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format, motion_offset, motion_len, motion_still_us) \
                 VALUES (randomblob(16), 'n', 1000, 0, zeroblob(32), 'jpeg', ?1, ?2, ?3)",
                [offset, len, still],
            )
        };
        insert((None, None, None)).unwrap();
        let id = c.last_insert_rowid();
        let update = |(offset, len, still): Part| {
            c.execute(
                "UPDATE file SET motion_offset = ?1, motion_len = ?2, motion_still_us = ?3 WHERE id = ?4",
                rusqlite::params![offset, len, still, id],
            )
        };
        for p in good {
            assert_eq!(insert(p), Ok(1), "{p:?}");
            assert_eq!(update(p), Ok(1), "{p:?}");
        }
        for p in bad {
            for r in [insert(p), update(p)] {
                let e = r.expect_err(&format!("{p:?}")).to_string();
                assert!(e.contains("CHECK constraint failed"), "{p:?}: {e}");
            }
        }
        // A new size of the file alone: the range stays inside it, or the UPDATE fails.
        let resize = |size: i64| c.execute("UPDATE file SET size = ?1 WHERE id = ?2", [size, id]);
        update((Some(100), Some(900), Some(5))).unwrap();
        assert_eq!(resize(1001), Ok(1));
        assert_eq!(resize(1000), Ok(1));
        for size in [999, 100, 0] {
            let e = resize(size).expect_err("a range past the size").to_string();
            assert!(e.contains("CHECK constraint failed"), "{size}: {e}");
        }
        assert_eq!(
            count(c, "SELECT size FROM file ORDER BY id LIMIT 1"),
            1000,
            "a refused UPDATE changes nothing"
        );
        // One UPDATE of the size and the range passes. With no range, each size passes.
        assert_eq!(
            c.execute(
                "UPDATE file SET size = 500, motion_offset = 400, motion_len = 100 WHERE id = ?1",
                [id],
            ),
            Ok(1)
        );
        update((None, None, None)).unwrap();
        assert_eq!(resize(0), Ok(1));
    });
}

/// The child of `crash_in_the_migration_keeps_the_library`: migrates the library and aborts at the statement that
/// `MIGRATION_STOP` names: `alter-<n>` or `commit`. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn migration_crash_child() {
    use rusqlite::hooks::{AuthAction, AuthContext, Authorization, TransactionOperation};
    let Some(lib) = std::env::var_os(MIGRATION_CHILD) else {
        return;
    };
    let stop = std::env::var(MIGRATION_STOP).unwrap_or_default();
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).unwrap();
    let lib = PathBuf::from(lib);
    let mut c = raw(&lib);
    let mut alters = 0;
    // SQLite calls this when it compiles a statement. Each statement before that one is complete.
    c.authorizer(Some(move |a: AuthContext<'_>| {
        let at = match a.action {
            AuthAction::AlterTable { .. } => {
                alters += 1;
                format!("alter-{alters}")
            }
            // rusqlite has no name for COMMIT.
            AuthAction::Transaction {
                operation: TransactionOperation::Unknown,
            } => "commit".into(),
            _ => return Authorization::Allow,
        };
        if at == stop {
            eprintln!("migration {at}: abort");
            std::process::abort();
        }
        Authorization::Allow
    }))
    .unwrap();
    db::migrate(&mut c, &lib.join(DIR), MIGRATIONS).unwrap();
}

#[cfg(feature = "it")]
const MIGRATION_CHILD: &str = "VERNICIA_MIGRATION_CHILD";
#[cfg(feature = "it")]
const MIGRATION_STOP: &str = "VERNICIA_MIGRATION_STOP";

/// IT-LIB-004: a crash in the migration of a version 3 library, between two statements and before the commit. The
/// library still has version 3 with the same schema and the same rows, and the next open migrates it. The child is
/// this test binary. The control: the child with no stop migrates the library and exits normally.
#[cfg(feature = "it")]
#[test]
fn crash_in_the_migration_keeps_the_library() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    for stop in [None, Some("alter-1"), Some("alter-3"), Some("commit")] {
        let lib = library(&format!("migration-crash-{}", stop.unwrap_or("none")));
        v3_library(&lib);
        let c = raw(&lib);
        let old = columns(&c);
        let before = all_rows(&c, &old);
        drop(c);
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "migration_crash_child", "--nocapture"])
            .env(MIGRATION_CHILD, &lib)
            .env_remove(MIGRATION_STOP)
            .env_remove(vernicia_failpoint::ENV);
        if let Some(s) = stop {
            cmd.env(MIGRATION_STOP, s);
        }
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        let c = raw(&lib);
        match stop {
            None => {
                assert!(out.status.success(), "{:?} {stderr}", out.status);
                assert_eq!(user_version(&c).unwrap(), latest());
            }
            Some(s) => {
                assert_eq!(out.status.signal(), Some(6), "{s}: {stderr}");
                assert!(
                    stderr.contains(&format!("migration {s}: abort")),
                    "{stderr}"
                );
                assert_eq!(user_version(&c).unwrap(), 3, "{s}");
                assert_eq!(columns(&c), old, "{s}");
            }
        }
        assert_eq!(all_rows(&c, &old), before, "{stop:?}");
        drop(c);
        drop(open(&lib).expect("the next open"));
        let c = raw(&lib);
        assert_eq!(user_version(&c).unwrap(), latest());
        assert_eq!(all_rows(&c, &old), before, "{stop:?}");
    }
}

/// The child of `backup_needs_free_space`: a tmpfs of 80 MiB at `<root>/fs`. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn free_space_child() {
    let Some(root) = std::env::var_os(FREE_SPACE_CHILD) else {
        return;
    };
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).unwrap();
    let fs_root = PathBuf::from(root).join("fs");
    // The control: a small database migrates, with its backup.
    let small = fs_root.join("small");
    v1_library(&small, 4096, 0);
    drop(open(&small).expect("the small library migrates"));
    assert!(
        small
            .join(DIR)
            .join(db::BACKUP_DIR)
            .join("vernicia-v1.db")
            .exists()
    );
    // The library has another path through a bind mount, and a symlink goes to this path. The migration makes its backup.
    let (mount, link) = (fs_root.join("mount"), fs_root.join("link"));
    fs::create_dir(&mount).unwrap();
    std::os::unix::fs::symlink(&mount, &link).unwrap();
    v1_library(&fs_root.join("old"), 4096, 0);
    let bind = std::process::Command::new("mount")
        .arg("--bind")
        .args([&fs_root.join("old"), &mount])
        .status();
    assert!(bind.unwrap().success());
    let db = open(&link).expect("the library on the bind mount migrates");
    assert_eq!(db.path(), mount.join(DIR).join(FILE), "control");
    drop(db);
    let b = Path::new(DIR).join(db::BACKUP_DIR).join("vernicia-v1.db");
    let b = Connection::open(fs_root.join("old").join(b)).unwrap();
    assert_eq!(user_version(&b).unwrap(), 1);
    drop(b);
    // VLT-010: the work before the first picture lock needs space for the `-wal`. The control: without the large file, it
    // runs.
    #[cfg(feature = "vault")]
    {
        let db = open(&small).expect("open again");
        let no = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let large = fs_root.join("large");
        fs::write(&large, vec![1; 20 << 20]).unwrap();
        let e = db.drop_old_text(&no).expect_err("no space");
        assert_eq!(e.kind, Kind::Full, "{e}");
        fs::remove_file(&large).unwrap();
        assert!(db.drop_old_text(&no).expect("the work"));
        drop(db);
    }
    // 24 MiB in use: the backup needs 24 MiB and 64 MiB spare, and the file system has less than 60 MiB free.
    let big = fs_root.join("big");
    v1_library(&big, 4096, 24);
    let e = open(&big).err().expect("refused");
    assert_eq!(e.kind, Kind::Full, "{e}");
    assert!(e.to_string().contains("spare bytes"), "{e}");
    assert_eq!(user_version(&raw(&big)).unwrap(), 1);
    assert!(
        !big.join(DIR)
            .join(db::BACKUP_DIR)
            .join("vernicia-v1.db")
            .exists()
    );
    // LIB-048: a damaged database, and too little space for the copy of the check. The file and the folder stay.
    let damaged = fs_root.join("damaged");
    v1_library(&damaged, 4096, 30);
    let mut b = fs::read(db_path(&damaged)).unwrap();
    b[100..4096].fill(0xff);
    fs::write(db_path(&damaged), &b).unwrap();
    let e = open(&damaged).err().expect("no space for the copy");
    assert_eq!(e.kind, Kind::Full, "{e}");
    assert_eq!(fs::read(db_path(&damaged)).unwrap(), b);
    assert!(!damaged.join(DIR).join("check").exists());
    // Control: with free space, the same database is damaged.
    fs::remove_dir_all(&big).unwrap();
    assert_eq!(open(&damaged).err().unwrap().kind, Kind::Corrupt);
    // A library on a read-only mount.
    let ro = fs_root.join("ro");
    fs::create_dir(&ro).unwrap();
    let old = fs_root.join("old");
    let bytes = fs::read(db_path(&old)).unwrap();
    for args in [&["--bind"][..], &["-o", "remount,bind,ro"]] {
        let s = std::process::Command::new("mount")
            .args(args)
            .args((args.len() == 1).then_some(&old))
            .arg(&ro)
            .status();
        assert!(s.unwrap().success());
    }
    assert!(fs::write(ro.join("x"), b"x").is_err(), "control");
    let e = open(&ro).err().expect("read-only");
    assert_eq!(e.kind, Kind::Unsafe);
    assert!(e.to_string().contains("Read-only file system"), "{e}");
    assert_eq!(fs::read(db_path(&old)).unwrap(), bytes);
    drop(open(&old).expect("control"));
    println!("free space child: ok");
}

#[cfg(feature = "it")]
const FREE_SPACE_CHILD: &str = "VERNICIA_FREE_SPACE_CHILD";

/// LIB-004: the backup before a migration needs free space for the pages in use and 64 MiB more. On a tmpfs of
/// 80 MiB in a private mount namespace (`unshare -r -m`), a database with 24 MiB in use is not migrated, no backup
/// stays, and the version stays. The control: a small database on the same file system migrates.
#[cfg(feature = "it")]
#[test]
fn backup_needs_free_space() {
    use std::process::Command;
    // The build sandbox of the Flatpak allows no `unshare`. Only there the test skips: an `unshare` failure on
    // another system stays a failure.
    if Path::new("/.flatpak-info").exists() {
        eprintln!("SKIP: backup free space test: no unshare in the Flatpak build sandbox");
        return;
    }
    let root = library("free-space");
    fs::create_dir(root.join("fs")).unwrap();
    let out = Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", "mount -t tmpfs -o size=80m tmpfs \"$1/fs\" && exec \"$2\" --exact free_space_child --nocapture --test-threads=1", "sh"])
        .arg(&root)
        .arg(std::env::current_exe().unwrap())
        .env(FREE_SPACE_CHILD, &root)
        .env_remove(vernicia_failpoint::ENV)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.contains("free space child: ok"), "{stdout}");
}

/// LIB-005: a kill inside `apply_edit` leaves none of the four rows, a kill after the commit leaves all four. The
/// child is this test binary. Its failpoint aborts it without a core dump. The control: the child without a
/// failpoint writes all four rows and exits normally.
#[cfg(feature = "it")]
#[test]
fn apply_edit_kill_gives_none_or_all() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    for (point, expect) in [
        (None, [1, 1, 1, 1]),
        (Some("db-edit-after-history"), [0, 0, 0, 0]),
        (Some("db-edit-before-commit"), [0, 0, 0, 0]),
        (Some("db-edit-after-commit"), [1, 1, 1, 1]),
    ] {
        let lib = library(&format!("kill-{}", point.unwrap_or("none")));
        let db = open(&lib).expect("open");
        let item = write(&db, |c| add_item(c, "a.jpg", 0, None));
        drop(db);
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "edit_child", "--nocapture", "--test-threads=1"])
            .env(CHILD, &lib)
            .env("XDG_STATE_HOME", state())
            .env_remove(vernicia_failpoint::ENV);
        if let Some(p) = point {
            cmd.env(vernicia_failpoint::ENV, p);
        }
        forget(&lib);
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        match point {
            None => {
                assert!(out.status.success(), "{:?} {stderr}", out.status);
                // `Db::open` takes the state folder from XDG_STATE_HOME.
                assert!(mark(&lib).exists());
            }
            Some(p) => {
                assert_eq!(out.status.signal(), Some(6), "{p}: {stderr}");
                assert!(
                    stderr.contains(&format!("failpoint {p}: abort")),
                    "{stderr}"
                );
            }
        }
        let c = Connection::open(db_path(&lib)).unwrap();
        let check: String = c
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        assert_eq!(rows(&c, item), expect, "{point:?}");
    }
}

/// The library folder of the child of `apply_edit_kill_gives_none_or_all`.
#[cfg(feature = "it")]
const CHILD: &str = "VERNICIA_DB_TEST_CHILD";

/// Does nothing in a normal run. As the child, it sets the title of item 1.
#[cfg(feature = "it")]
#[test]
fn edit_child() {
    let Some(lib) = std::env::var_os(CHILD) else {
        return;
    };
    let db = Db::open(Path::new(&lib)).expect("open");
    write(&db, |c| {
        apply_edit(
            c,
            1,
            &Edit::Title(Some("Sunset".into())),
            Origin::Owner,
            None,
        )
    })
    .expect("edit");
}

/// LIB-046: the grid shows the cover of a burst only. A change of the cover is one UPDATE. A trash of the cover
/// makes the next frame in capture order the cover, also when the trashed cover is the last frame. A set with one
/// frame out of the trash dissolves, and its frames are in the grid again. A delete of the cover moves the cover too.
/// The control: the item that is in no burst is in the grid in each step.
#[test]
fn burst_sets_keep_one_cover() {
    let lib = library("burst-sets");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let grid = |c: &Connection| -> Vec<i64> {
            let mut s = c.prepare(GRID_QUERY).unwrap();
            s.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let cover = |c: &Connection, b: i64| -> Option<i64> {
            c.query_row("SELECT cover_id FROM burst WHERE id = ?1", [b], |r| {
                r.get(0)
            })
            .optional()
            .unwrap()
        };
        let lone = add_item(c, "lone.jpg", 50, None);
        let f: Vec<i64> = (0..4)
            .map(|i| add_item(c, &format!("f{i}.jpg"), 100, None))
            .collect();
        for (i, id) in f.iter().enumerate() {
            c.execute(
                "UPDATE item SET subsec_ms = ?2 WHERE id = ?1",
                [*id, 200 * i as i64],
            )
            .unwrap();
        }
        assert_eq!(grid(c), [f[0], f[1], f[2], f[3], lone]);
        c.execute("INSERT INTO burst (cover_id) VALUES (?1)", [f[0]])
            .unwrap();
        let b = c.last_insert_rowid();
        c.execute(
            "UPDATE item SET burst_id = ?1 WHERE id IN (?2, ?3, ?4, ?5)",
            [b, f[0], f[1], f[2], f[3]],
        )
        .unwrap();
        assert_eq!(grid(c), [f[0], lone], "the cover only");
        c.execute("UPDATE burst SET cover_id = ?2 WHERE id = ?1", [b, f[3]])
            .unwrap();
        assert_eq!(grid(c), [f[3], lone], "a new cover with one UPDATE");
        c.execute("UPDATE item SET trashed_at = 1 WHERE id = ?1", [f[3]])
            .unwrap();
        assert_eq!(
            cover(c, b),
            Some(f[0]),
            "no frame after the last: the first"
        );
        c.execute("UPDATE item SET trashed_at = 1 WHERE id = ?1", [f[0]])
            .unwrap();
        assert_eq!(cover(c, b), Some(f[1]), "the next frame");
        assert_eq!(grid(c), [f[1], lone]);
        // A restore keeps the frame in the set, and not as the cover.
        c.execute("UPDATE item SET trashed_at = NULL WHERE id = ?1", [f[0]])
            .unwrap();
        assert_eq!(grid(c), [f[1], lone]);
        c.execute("DELETE FROM item WHERE id = ?1", [f[1]]).unwrap();
        assert_eq!(cover(c, b), Some(f[2]), "a delete of the cover");
        c.execute("UPDATE item SET trashed_at = 1 WHERE id = ?1", [f[2]])
            .unwrap();
        assert_eq!(cover(c, b), None, "one frame left: the set dissolves");
        assert_eq!(
            count(
                c,
                "SELECT count(*) FROM item WHERE burst_id IS NOT NULL OR burst_frame = 1"
            ),
            0
        );
        assert_eq!(grid(c), [f[0], lone]);
    });
}

/// Adds `n` frames of one camera second by second with milliseconds and puts them in a new set. Gives the set and
/// the frames in capture order.
fn burst_of(c: &Connection, name: &str, ts: i64, n: usize) -> (i64, Vec<i64>) {
    // One transaction: a commit for each row makes the setup slow.
    c.execute_batch("BEGIN").unwrap();
    let f: Vec<i64> = (0..n)
        .map(|i| {
            let id = add_item(c, &format!("{name}{i}.jpg"), ts + (i / 5) as i64, None);
            c.execute(
                "UPDATE item SET subsec_ms = ?2 WHERE id = ?1",
                [id, (i % 5) as i64 * 200],
            )
            .unwrap();
            id
        })
        .collect();
    c.execute("INSERT INTO burst (cover_id) VALUES (?1)", [f[0]])
        .unwrap();
    let b = c.last_insert_rowid();
    for id in &f {
        c.execute("UPDATE item SET burst_id = ?2 WHERE id = ?1", [*id, b])
            .unwrap();
    }
    c.execute_batch("COMMIT").unwrap();
    (b, f)
}

/// LIB-046: the cover of a set is a frame of it out of the trash. A change of the cover to a frame of another set,
/// to an item in no set or to a frame in the trash is refused, and so is a new set whose cover is in a set. The
/// cover cannot leave its set. A set that another program gave a cover that is not its frame dissolves when that
/// item goes. The controls: a change to a frame of the set and a frame that leaves its set pass.
#[test]
fn burst_cover_is_a_frame() {
    let lib = library("burst-cover-check");
    let db = open(&lib).expect("open");
    write(&db, |c| {
        let lone = add_item(c, "lone.jpg", 10, None);
        let (a, fa) = burst_of(c, "a", 100, 3);
        let (_, fb) = burst_of(c, "b", 200, 3);
        let set_cover = |c: &Connection, item: i64| {
            c.execute("UPDATE burst SET cover_id = ?2 WHERE id = ?1", [a, item])
        };
        for (item, why) in [
            (fb[1], "a frame of another set"),
            (lone, "an item in no set"),
        ] {
            let e = set_cover(c, item).expect_err(why);
            assert!(
                e.to_string().contains("must be a frame of it"),
                "{why}: {e}"
            );
        }
        c.execute("UPDATE item SET trashed_at = 1 WHERE id = ?1", [fa[2]])
            .unwrap();
        set_cover(c, fa[2]).expect_err("a frame in the trash");
        set_cover(c, fa[1]).expect("the control: a frame of the set");
        assert!(
            c.execute("INSERT INTO burst (cover_id) VALUES (?1)", [fb[0]])
                .is_err(),
            "a new set with a cover in a set"
        );
        let e = c
            .execute("UPDATE item SET burst_id = NULL WHERE id = ?1", [fa[1]])
            .expect_err("the cover leaves");
        assert!(e.to_string().contains("cannot leave"), "{e}");
        c.execute("UPDATE item SET burst_id = NULL WHERE id = ?1", [fa[0]])
            .expect("the control: a frame that is not the cover leaves");
        // A set of another program: its cover is an item in no set.
        c.execute("INSERT INTO burst (cover_id) VALUES (?1)", [lone])
            .unwrap();
        let x = c.last_insert_rowid();
        let (_, fx) = burst_of(c, "x", 300, 2);
        for id in &fx {
            c.execute("UPDATE item SET burst_id = NULL WHERE id = ?1 AND id NOT IN (SELECT cover_id FROM burst)", [*id])
                .unwrap();
        }
        c.execute("UPDATE item SET burst_id = ?2 WHERE id = ?1", [fx[1], x])
            .unwrap();
        c.execute("DELETE FROM item WHERE id = ?1", [lone])
            .expect("the delete of the foreign cover");
        assert_eq!(
            count(c, &format!("SELECT count(*) FROM burst WHERE id = {x}")),
            0
        );
        assert_eq!(
            count(
                c,
                &format!("SELECT burst_frame FROM item WHERE id = {}", fx[1])
            ),
            0
        );
    });
}

/// N2, LIB-046: one statement trashes each frame of a set of 1,000 frames. The set dissolves, and no frame keeps a
/// mark. The work is linear: SQLite runs less than 2.5 times the steps for 1,000 frames than for 500. The control:
/// the count of steps is above 0, so the handler ran.
#[test]
fn trash_of_a_whole_set_is_linear() {
    let lib = library("burst-bulk-trash");
    let db = open(&lib).expect("open");
    let steps = write(&db, |c| {
        let mut out = Vec::new();
        for (k, n) in [500usize, 1000].into_iter().enumerate() {
            let (b, _) = burst_of(c, &format!("s{k}-"), 1000 * k as i64, n);
            let mut ticks = 0u64;
            let counter = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
            let seen = std::sync::Arc::clone(&counter);
            c.progress_handler(
                100,
                Some(move || {
                    seen.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    false
                }),
            )
            .unwrap();
            c.execute("UPDATE item SET trashed_at = 1 WHERE burst_id = ?1", [b])
                .unwrap();
            c.progress_handler(0, None::<fn() -> bool>).unwrap();
            ticks += counter.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(
                count(c, &format!("SELECT count(*) FROM burst WHERE id = {b}")),
                0
            );
            out.push(ticks);
        }
        assert_eq!(
            count(
                c,
                "SELECT count(*) FROM item WHERE burst_id IS NOT NULL OR burst_frame = 1"
            ),
            0
        );
        out
    });
    assert!(steps[0] > 0, "{steps:?}");
    assert!(steps[1] * 2 < steps[0] * 5, "not linear: {steps:?}");
}

/// N1, UT-LIB-004: a version 1 database of 4 MiB with a free list of 8,000 pages in a sparse file migrates. The
/// backup holds the pages in use only, so it is smaller than 1 MiB. The control: the database file is larger than
/// 30 MiB.
#[test]
fn backup_of_a_sparse_database_is_small() {
    use std::os::unix::fs::FileExt;
    let lib = library("backup-sparse");
    let dir = lib.join(DIR);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(FILE);
    {
        let mut c = Connection::open(&path).unwrap();
        db::migrate(&mut c, &dir, &db::MIGRATIONS[..1]).unwrap();
        add_item(&c, "a.jpg", 0, None);
        let mode: String = c
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "delete");
    }
    {
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut h = [0u8; 100];
        f.read_exact_at(&mut h, 0).unwrap();
        let page = u64::from(u16::from_be_bytes([h[16], h[17]]));
        let pages = u32::from_be_bytes([h[28], h[29], h[30], h[31]]);
        assert_eq!(u32::from_be_bytes([h[36], h[37], h[38], h[39]]), 0);
        // Free list trunks of `per` leaves each, in a sparse file: the leaves are never written.
        let (trunks, per) = (8u32, (page / 4 - 2) as u32);
        let mut next = pages + 1;
        let first = next;
        for i in 0..trunks {
            let trunk = next;
            let after = trunk + 1 + per;
            let mut b = Vec::with_capacity(page as usize);
            b.extend_from_slice(&(if i + 1 < trunks { after } else { 0 }).to_be_bytes());
            b.extend_from_slice(&per.to_be_bytes());
            for l in 0..per {
                b.extend_from_slice(&(trunk + 1 + l).to_be_bytes());
            }
            b.resize(page as usize, 0);
            f.write_all_at(&b, u64::from(trunk - 1) * page).unwrap();
            next = after;
        }
        let total = next - 1;
        f.set_len(u64::from(total) * page).unwrap();
        f.write_all_at(&total.to_be_bytes(), 28).unwrap();
        f.write_all_at(&first.to_be_bytes(), 32).unwrap();
        f.write_all_at(&(trunks * (per + 1)).to_be_bytes(), 36)
            .unwrap();
    }
    assert!(fs::metadata(&path).unwrap().len() > 30 << 20, "the control");
    let db = open(&lib).expect("the migration");
    assert_eq!(user_version(&db.reader().unwrap()).unwrap(), latest());
    let backup = dir.join(db::BACKUP_DIR).join("vernicia-v1.db");
    let len = fs::metadata(&backup).unwrap().len();
    assert!(len < 1 << 20, "backup of {len} bytes");
    let b = Connection::open(&backup).unwrap();
    assert_eq!(user_version(&b).unwrap(), 1);
    assert_eq!(count(&b, "SELECT count(*) FROM item"), 1);
}

/// B7: a `.vernicia` folder with files but no `vernicia.db` belongs to another program. The open refuses it with
/// `Foreign` and changes nothing: no database, the same mode. Control: an empty `.vernicia` opens.
#[test]
fn a_foreign_vernicia_folder_is_refused() {
    let lib = library("foreign-folder");
    let dir = lib.join(DIR);
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("notes.txt"), b"of another program").unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    let e = open(&lib).err().expect("a foreign .vernicia");
    assert_eq!(e.kind, Kind::Foreign, "{e}");
    assert!(!dir.join(FILE).exists());
    assert_eq!(
        fs::metadata(&dir).unwrap().permissions().mode() & 0o7777,
        0o755
    );
    fs::remove_file(dir.join("notes.txt")).unwrap();
    // Only the exact names of the side files pass: a name that starts with `vernicia.db` is a foreign file.
    for name in ["vernicia.db-evil", "vernicia.dbx", "vernicia.db-wal.old"] {
        fs::write(dir.join(name), b"x").unwrap();
        let e = open(&lib).err().unwrap_or_else(|| panic!("{name} opens"));
        assert_eq!(e.kind, Kind::Foreign, "{name}: {e}");
        fs::remove_file(dir.join(name)).unwrap();
    }
    drop(open(&lib).expect("an empty .vernicia opens"));
}

/// LIB-048: which failures of an open are a lost database. Each refused open changes nothing in the library folder:
/// no entry, no byte, no mode. Only an absent or empty `vernicia.db` is lost. Controls: the good library opens, and a
/// folder with no `.vernicia` gets a new library only with `How::New`.
#[test]
fn only_a_missing_database_is_lost() {
    use db::How::{self, Existing, New};
    use std::os::unix::fs::PermissionsExt;
    type Change = fn(&Path);
    let set_mode =
        |p: &Path, m: u32| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
    // The name, the change of a good library, and the error of `New` and `Existing`. `None`: it opens.
    let cases: [(&str, Change, Option<Kind>, Option<Kind>); 15] = [
        ("good", |_| {}, None, None),
        (
            "no-file",
            |d| fs::remove_file(d.join(FILE)).unwrap(),
            Some(Kind::Lost),
            Some(Kind::Lost),
        ),
        (
            "empty-file",
            |d| fs::write(d.join(FILE), b"").unwrap(),
            Some(Kind::Lost),
            Some(Kind::Lost),
        ),
        (
            "empty-folder",
            |d| {
                fs::remove_dir_all(d).unwrap();
                fs::create_dir(d).unwrap();
            },
            None,
            Some(Kind::Lost),
        ),
        (
            "only-a-wal",
            |d| {
                fs::remove_dir_all(d).unwrap();
                fs::create_dir(d).unwrap();
                fs::write(d.join("vernicia.db-wal"), [1u8; 64]).unwrap();
            },
            Some(Kind::Lost),
            Some(Kind::Lost),
        ),
        (
            "no-folder",
            |d| fs::remove_dir_all(d).unwrap(),
            None,
            Some(Kind::NoLibrary),
        ),
        (
            "other-program",
            |d| {
                fs::remove_dir_all(d).unwrap();
                fs::create_dir(d).unwrap();
                fs::write(d.join("notes.txt"), b"x").unwrap();
            },
            Some(Kind::Foreign),
            Some(Kind::Foreign),
        ),
        (
            "damaged",
            |d| damage(&d.join(FILE)),
            Some(Kind::Corrupt),
            Some(Kind::Corrupt),
        ),
        (
            "other-database",
            |d| {
                fs::remove_file(d.join(FILE)).unwrap();
                let c = Connection::open(d.join(FILE)).unwrap();
                c.execute_batch("CREATE TABLE t (a)").unwrap();
            },
            Some(Kind::Foreign),
            Some(Kind::Foreign),
        ),
        (
            "newer",
            |d| {
                let c = Connection::open(d.join(FILE)).unwrap();
                c.pragma_update(None, "user_version", latest() + 1).unwrap();
            },
            Some(Kind::Newer),
            Some(Kind::Newer),
        ),
        (
            "rebuild-did-not-end",
            |d| fs::create_dir(d.join(db::REBUILD)).unwrap(),
            Some(Kind::Lost),
            Some(Kind::Lost),
        ),
        (
            "newer-in-a-rebuild",
            |d| {
                fs::create_dir(d.join(db::REBUILD)).unwrap();
                let c = Connection::open(d.join(FILE)).unwrap();
                c.pragma_update(None, "user_version", latest() + 1).unwrap();
            },
            Some(Kind::Newer),
            Some(Kind::Newer),
        ),
        (
            "folder-at-the-name",
            |d| {
                fs::remove_file(d.join(FILE)).unwrap();
                fs::create_dir(d.join(FILE)).unwrap();
            },
            Some(Kind::Unsafe),
            Some(Kind::Unsafe),
        ),
        (
            "no-search",
            |d| fs::set_permissions(d, fs::Permissions::from_mode(0o600)).unwrap(),
            Some(Kind::Io),
            Some(Kind::Io),
        ),
        (
            "unreadable",
            |d| fs::set_permissions(d, fs::Permissions::from_mode(0o000)).unwrap(),
            Some(Kind::Unsafe),
            Some(Kind::Unsafe),
        ),
    ];
    let names = |dir: &Path| {
        let mut v: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                (e.file_name(), fs::read(e.path()).ok())
            })
            .collect();
        v.sort();
        v
    };
    for (name, change, new, existing) in cases {
        for (how, want) in [(New, new), (Existing, existing)] {
            let lib = library(&format!("lost-{name}-{how:?}"));
            set_mode(&lib, 0o700);
            let db = open(&lib).unwrap();
            db.library_id().unwrap();
            drop(db);
            let dir = lib.join(DIR);
            change(&dir);
            let open = |how: How| Db::open_with(&lib, &state(), how, &|| ()).map(drop);
            let seen = || {
                (
                    dir.exists(),
                    fs::metadata(&dir).ok().map(|m| m.permissions().mode()),
                )
            };
            let (before, files) = (seen(), fs::read_dir(&dir).is_ok().then(|| names(&dir)));
            let got = open(how).err();
            assert_eq!(
                got.as_ref().map(|e| e.kind),
                want,
                "{name} {how:?}: {got:?}"
            );
            // SQLite leaves an empty -wal and -shm after the refused open of a file that exists.
            let sides = matches!(want, Some(Kind::Corrupt | Kind::Foreign | Kind::Newer))
                || name == "rebuild-did-not-end";
            if want.is_some() {
                assert_eq!(seen(), before, "{name} {how:?}");
                if let Some(mut files) = files {
                    let mut after = names(&dir);
                    let side = |n: &std::ffi::OsStr| n.to_string_lossy().contains("db-");
                    if sides {
                        files.retain(|f| !side(&f.0));
                        after.retain(|f| !side(&f.0));
                    }
                    assert!(after == files, "{name} {how:?}: the folder changed");
                }
            }
            if ["unreadable", "no-search"].contains(&name) {
                set_mode(&dir, 0o700);
                open(Existing).expect("control: readable again");
            }
        }
    }
    let gone = library("lost-gone");
    fs::remove_dir_all(&gone).unwrap();
    for how in [New, Existing] {
        let e = Db::open_with(&gone, &state(), how, &|| ()).err().unwrap();
        assert_eq!(e.kind, Kind::NoLibrary);
        assert!(!gone.exists());
    }
}

/// A stop in the change of a new database to WAL leaves one page and its journal. The library opens as a new one, for each
/// way to open it. Controls (B7): the same journal next to a database with tables is refused, and so is a journal that
/// says that the file had a page before.
#[test]
fn a_stop_in_the_first_write_of_a_database_is_no_dead_end() {
    use db::How::{Existing, New, Rebuild};
    let side = |lib: &Path| lib.join(DIR).join(format!("{FILE}-journal"));
    // The header of a journal: the magic number, no page, a random number, the pages before, sector and page size.
    let journal = |pages: u32| {
        let mut j = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
        for v in [0, 7, pages, 512, 4096] {
            j.extend(v.to_be_bytes());
        }
        j.resize(512, 0);
        j
    };
    let page = |lib: &Path| {
        let _ = fs::remove_file(db_path(lib));
        let c = Connection::open(db_path(lib)).unwrap();
        c.execute_batch("PRAGMA journal_mode = WAL").unwrap();
        drop(c);
        assert_eq!(fs::metadata(db_path(lib)).unwrap().len(), 4096);
    };
    for (i, how) in [New, Existing, Rebuild].into_iter().enumerate() {
        let lib = checked_library(&format!("unmade-{i}"));
        page(&lib);
        fs::write(side(&lib), journal(0)).unwrap();
        let db = Db::open_with(&lib, &state(), how, &|| ()).expect("a new library");
        let items = "SELECT count(*) FROM item";
        let n = db.reader().unwrap().query_row(items, [], |r| r.get(0));
        assert_eq!(n, Ok(0i64));
        assert!(!side(&lib).exists());
    }
    for (name, pages) in [("tables", 0), ("pages", 1)] {
        let lib = checked_library(&format!("unmade-{name}"));
        if name == "pages" {
            page(&lib);
        }
        let before = fs::read(db_path(&lib)).unwrap();
        fs::write(side(&lib), journal(pages)).unwrap();
        let e = Db::open_at(&lib, &state()).err().expect(name);
        assert_eq!(e.kind, Kind::Unsafe, "{name}: {e}");
        assert_eq!(fs::read(db_path(&lib)).unwrap(), before, "{name}");
    }
}

/// B7: a new library has one page in the database file and all its rows in the `-wal`. A journal that says that the file
/// had no page before is refused then: the roll back would make SQLite delete the `-wal`. No file changes. Control:
/// with no journal, the rows are there.
#[test]
fn a_planted_journal_does_not_drop_the_rows_of_the_wal() {
    let lib = library("planted-journal");
    let from = library("planted-journal-from");
    fs::create_dir(lib.join(DIR)).unwrap();
    fs::create_dir(from.join(DIR)).unwrap();
    let c = raw(&from);
    c.execute_batch(&format!(
        "PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; BEGIN; {} PRAGMA user_version = {}; \
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 50) \
         INSERT INTO tag (name) SELECT 't' || i FROM n; COMMIT",
        MIGRATIONS.concat(),
        latest()
    ))
    .unwrap();
    let file = |lib: &Path, suffix: &str| lib.join(DIR).join(format!("{FILE}{suffix}"));
    // The copy of an open database is the state after a kill.
    for suffix in ["", "-wal"] {
        fs::copy(file(&from, suffix), file(&lib, suffix)).unwrap();
    }
    drop(c);
    assert_eq!(fs::metadata(db_path(&lib)).unwrap().len(), 4096);
    let mut journal = vec![0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    for v in [0u32, 7, 0, 512, 4096] {
        journal.extend(v.to_be_bytes());
    }
    journal.resize(512, 0);
    fs::write(file(&lib, "-journal"), journal).unwrap();
    let before = ["", "-wal"].map(|s| fs::read(file(&lib, s)).unwrap());
    let e = open(&lib).err().expect("refused");
    assert_eq!(e.kind, Kind::Unsafe, "{e}");
    assert_eq!(
        ["", "-wal"].map(|s| fs::read(file(&lib, s)).unwrap()),
        before
    );
    fs::remove_file(file(&lib, "-journal")).unwrap();
    let db = open(&lib).expect("the control");
    let tags = "SELECT count(*) FROM tag";
    let n = db.reader().unwrap().query_row(tags, [], |r| r.get(0));
    assert_eq!(n, Ok(50i64));
}

/// LIB-048: an open of a good database deletes the copy that a killed check left. While another check runs, and thus
/// holds the lock of `.vernicia`, the copy stays.
#[test]
fn an_open_removes_the_copy_of_a_killed_check() {
    let lib = checked_library("old-check");
    let check = lib.join(DIR).join("check");
    fs::create_dir(&check).unwrap();
    fs::write(check.join("copy.db"), b"old").unwrap();
    fs::write(check.join("copy.db-wal"), b"old").unwrap();
    let lock = fs::File::open(lib.join(DIR)).unwrap();
    lock.lock().unwrap();
    drop(open(&lib).unwrap());
    assert!(check.join("copy.db").exists(), "a check runs");
    drop(lock);
    drop(open(&lib).unwrap());
    assert!(!check.exists());
}

/// LIB-048: `How::Rebuild` never moves a file that is not damaged. A lock of another program, a file with no permission,
/// a newer version, a database of another program and a symlink give their own error, also when a page of the newer or
/// the foreign database is damaged. No file changes and no folder `rebuild` shows. Control: the same page of a vernicia
/// database is `Corrupt`, and `How::Rebuild` sets that file aside.
#[test]
fn only_a_damaged_file_is_set_aside() {
    use db::How::{Existing, Rebuild};
    let header = |f: &Path, at: usize, v: u32| {
        let mut b = fs::read(f).unwrap();
        b[at..at + 4].copy_from_slice(&v.to_be_bytes());
        fs::write(f, b).unwrap();
    };
    // The first page after the file header: the page of the schema.
    let schema = |f: &Path| {
        let mut b = fs::read(f).unwrap();
        b[100..4096].fill(0xff);
        fs::write(f, b).unwrap();
    };
    // The offsets of the version and of the application id in the file header.
    const VERSION: usize = 60;
    const APP: usize = 68;
    for (name, want) in [
        ("locked", Kind::Sqlite),
        ("no-permission", Kind::Unsafe),
        ("symlink", Kind::Unsafe),
        ("newer", Kind::Newer),
        ("newer-damaged", Kind::Newer),
        ("foreign", Kind::Foreign),
        ("foreign-damaged", Kind::Foreign),
        ("no-id-damaged", Kind::Foreign),
        ("control", Kind::Corrupt),
    ] {
        let lib = checked_library(&format!("aside-{name}"));
        let f = db_path(&lib);
        let mut lock = None;
        match name {
            "locked" => {
                // No WAL mode: a lock for a write then keeps the readers away.
                let c = Connection::open(&f).unwrap();
                c.execute_batch("PRAGMA journal_mode = DELETE; BEGIN EXCLUSIVE")
                    .unwrap();
                lock = Some(c);
            }
            "no-permission" => {
                fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();
            }
            "symlink" => {
                fs::rename(&f, lib.join("real.db")).unwrap();
                std::os::unix::fs::symlink(lib.join("real.db"), &f).unwrap();
            }
            "newer" | "newer-damaged" => header(&f, VERSION, latest() as u32 + 1),
            "foreign" | "foreign-damaged" => header(&f, APP, 7),
            "no-id-damaged" => {
                header(&f, APP, 0);
                header(&f, VERSION, 0);
            }
            _ => {}
        }
        if name.ends_with("damaged") || name == "control" {
            schema(&f);
        }
        let bytes = fs::read(&f).ok();
        let how = |how| Db::open_with(&lib, &state(), how, &|| ()).map(drop);
        let e = how(Existing)
            .err()
            .unwrap_or_else(|| panic!("{name} opens"));
        assert_eq!(e.kind, want, "{name}: {e}");
        let again = how(Rebuild).err().map(|e| e.kind);
        let aside = lib.join(DIR).join(db::REBUILD);
        if name == "control" {
            assert_eq!(again, None);
            assert_eq!(fs::read(aside.join(FILE)).ok(), bytes);
            continue;
        }
        assert_eq!(again, Some(want), "{name}");
        assert_eq!(fs::read(&f).ok(), bytes, "{name}");
        assert!(!aside.exists(), "{name}");
        drop(lock);
    }
}

/// `Db::library_fd` gives the folder that the open checked. Another folder at the path later is not used.
/// Control: an open by path gives the new folder.
#[test]
fn the_library_fd_is_the_checked_folder() {
    use std::os::unix::fs::MetadataExt;
    let lib = library("lib-fd");
    let db = open(&lib).unwrap();
    let ino = fs::metadata(&lib).unwrap().ino();
    let moved = lib.with_file_name("db-lib-fd-moved");
    let _ = fs::remove_dir_all(&moved);
    fs::rename(&lib, &moved).unwrap();
    fs::create_dir(&lib).unwrap();
    let fd = db.library_fd().unwrap();
    assert_eq!(rustix::fs::fstat(&fd).unwrap().st_ino, ino);
    assert_ne!(fs::metadata(&lib).unwrap().ino(), ino, "control");
    drop(db);
}

/// The thumbnail namespace of a library (`thumbs::namespace` with `Db::library_id`): a reopen keeps it. A new library
/// at the same path (remove and make again) gets a new one, because its id file is new. A library that comes back at
/// the same path with its old `.vernicia` keeps it. A copy at another path gets another one. A damaged id file is
/// replaced. Control: the same id at the same path gives the same namespace, so the path and the id are the only
/// inputs.
#[test]
fn the_thumbnail_namespace_follows_the_library_id() {
    use vernicia_core::thumbs::namespace;
    let lib = library("ns");
    let ns = |db: &Db| namespace(db.library(), &db.library_id().unwrap());
    let db = open(&lib).unwrap();
    let first = ns(&db);
    assert_eq!(ns(&db), first, "a second call keeps the id");
    drop(db);
    let db = open(&lib).unwrap();
    assert_eq!(ns(&db), first, "a reopen keeps it");
    let id = fs::read(lib.join(".vernicia/library-id")).unwrap();
    assert_eq!(id.len(), 33);
    drop(db);
    // A backup of the library goes away and comes back at the same path: the same namespace.
    let saved = lib.with_file_name("db-ns-saved");
    let _ = fs::remove_dir_all(&saved);
    fs::rename(&lib, &saved).unwrap();
    fs::create_dir(&lib).unwrap();
    let db = open(&lib).unwrap();
    let new = ns(&db);
    assert_ne!(new, first, "a new library at the same path");
    drop(db);
    forget(&lib);
    fs::remove_dir_all(&lib).unwrap();
    fs::rename(&saved, &lib).unwrap();
    let db = open(&lib).unwrap();
    assert_eq!(ns(&db), first, "the old library at its path");
    drop(db);
    // A copy at another path.
    let copy = library("ns-copy");
    fs::remove_dir(&copy).unwrap();
    let status = std::process::Command::new("cp")
        .args(["-a"])
        .arg(&lib)
        .arg(&copy)
        .status()
        .unwrap();
    assert!(status.success());
    let db = open(&copy).unwrap();
    assert_eq!(fs::read(copy.join(".vernicia/library-id")).unwrap(), id);
    assert_ne!(ns(&db), first, "a copy at another path");
    drop(db);
    // A damaged id file and a symlink at the name are replaced with a new id.
    for bad in [&b"XYZ\n"[..], b""] {
        fs::write(lib.join(".vernicia/library-id"), bad).unwrap();
        let db = open(&lib).unwrap();
        assert_ne!(ns(&db), first);
        assert_eq!(
            fs::read(lib.join(".vernicia/library-id")).unwrap().len(),
            33
        );
        drop(db);
    }
    let target = lib.with_file_name("db-ns-target");
    fs::write(&target, &id).unwrap();
    fs::remove_file(lib.join(".vernicia/library-id")).unwrap();
    std::os::unix::fs::symlink(&target, lib.join(".vernicia/library-id")).unwrap();
    let db = open(&lib).unwrap();
    assert_ne!(ns(&db), first, "the symlink is not read");
    assert!(
        !fs::symlink_metadata(lib.join(".vernicia/library-id"))
            .unwrap()
            .is_symlink()
    );
    assert_eq!(fs::read(&target).unwrap(), id, "the target is not changed");
    drop(db);
    // Control: the inputs are the path and the id only.
    let p = Path::new("/x");
    assert_eq!(namespace(p, &[1; 16]), namespace(p, &[1; 16]));
    assert_ne!(namespace(p, &[1; 16]), namespace(p, &[2; 16]));
}

/// `Db::library_id` on a thread: `None` when it does not return in 5 s. Then the test opens the read end of each FIFO
/// in `.vernicia`, so that a blocked thread ends.
fn id_in_time(lib: &Path) -> Option<std::io::Result<[u8; 16]>> {
    let (tx, rx) = std::sync::mpsc::channel();
    let db = open(lib).unwrap();
    std::thread::spawn(move || {
        let r = db.library_id();
        drop(db);
        tx.send(r)
    });
    let r = rx.recv_timeout(Duration::from_secs(5)).ok();
    if r.is_none() {
        for e in fs::read_dir(lib.join(".vernicia")).unwrap() {
            let _ = rustix::fs::open(
                e.unwrap().path(),
                rustix::fs::OFlags::RDONLY | rustix::fs::OFlags::NONBLOCK,
                rustix::fs::Mode::empty(),
            );
        }
    }
    r
}

/// The text of the id file: 32 hex digits and a newline.
fn id_text(id: &[u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect::<String>() + "\n"
}

/// A file that another program put in `.vernicia` never gets the id written through it, and never stops the open:
/// a hard link and a symlink to a file outside the library, a FIFO and a folder at the old temp name
/// `library-id.tmp`. A FIFO at `library-id` is replaced. A folder at `library-id` cannot be replaced: each call
/// returns a new random id (only the thumbnails of the session are lost) and the folder stays. No temp file stays.
/// Control: the hard link shares the inode of the outside file, so a write through the link changes the outside
/// file.
#[test]
fn the_library_id_never_writes_through_a_planted_file() {
    use std::os::unix::fs::{MetadataExt, symlink};
    let outside = library("id-outside");
    let owner = "OWNER DATA ........................\n";
    let fresh = |name: &str| {
        let lib = library(name);
        drop(open(&lib).unwrap());
        assert!(!lib.join(".vernicia/library-id").exists());
        lib
    };
    let mkfifo = |p: &Path| {
        rustix::fs::mknodat(
            rustix::fs::CWD,
            p,
            rustix::fs::FileType::Fifo,
            rustix::fs::Mode::from_raw_mode(0o600),
            0,
        )
        .unwrap()
    };
    let temps = |lib: &Path| {
        fs::read_dir(lib.join(".vernicia"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with("library-id.") && n != "library-id.tmp")
            .collect::<Vec<_>>()
    };
    // A hard link at the temp name.
    let lib = fresh("id-hardlink");
    let target = outside.join("hard");
    fs::write(&target, owner).unwrap();
    let tmp = lib.join(".vernicia/library-id.tmp");
    fs::hard_link(&target, &tmp).unwrap();
    assert_eq!(
        fs::metadata(&target).unwrap().ino(),
        fs::metadata(&tmp).unwrap().ino(),
        "control"
    );
    let id = id_in_time(&lib).expect("no hang").unwrap();
    assert_eq!(
        fs::read_to_string(&target).unwrap(),
        owner,
        "the outside file is not changed"
    );
    assert_eq!(
        fs::read_to_string(lib.join(".vernicia/library-id")).unwrap(),
        id_text(&id)
    );
    assert_eq!(temps(&lib), Vec::<String>::new());
    // A symlink at the temp name.
    let lib = fresh("id-symlink");
    let target = outside.join("sym");
    fs::write(&target, owner).unwrap();
    symlink(&target, lib.join(".vernicia/library-id.tmp")).unwrap();
    let id = id_in_time(&lib).expect("no hang").unwrap();
    assert_eq!(fs::read_to_string(&target).unwrap(), owner);
    assert_eq!(
        fs::read_to_string(lib.join(".vernicia/library-id")).unwrap(),
        id_text(&id)
    );
    // A FIFO at the temp name and at the name.
    for name in ["library-id.tmp", "library-id"] {
        let lib = fresh("id-fifo");
        mkfifo(&lib.join(".vernicia").join(name));
        let id = id_in_time(&lib).expect("no hang").unwrap();
        assert_eq!(
            fs::read_to_string(lib.join(".vernicia/library-id")).unwrap(),
            id_text(&id),
            "{name}"
        );
    }
    // A folder at the temp name.
    let lib = fresh("id-tmpdir");
    fs::create_dir(lib.join(".vernicia/library-id.tmp")).unwrap();
    let id = id_in_time(&lib).expect("no hang").unwrap();
    assert_eq!(
        fs::read_to_string(lib.join(".vernicia/library-id")).unwrap(),
        id_text(&id)
    );
    // A folder at the name: a random id for each session, the library opens.
    let lib = fresh("id-dir");
    fs::create_dir(lib.join(".vernicia/library-id")).unwrap();
    let a = id_in_time(&lib).expect("no hang").unwrap();
    let b = id_in_time(&lib).expect("no hang").unwrap();
    assert_ne!(a, b);
    assert!(
        fs::metadata(lib.join(".vernicia/library-id"))
            .unwrap()
            .is_dir()
    );
    assert_eq!(temps(&lib), Vec::<String>::new());
}

/// A wait for the lock of `.vernicia` that never ends in a test: a slow disk never makes a caller go on without it.
const LONG: Duration = Duration::from_secs(60);

/// Two callers with the lock make the id of a library at once (two instances of the app): both get the id that the
/// file holds.
#[test]
fn two_callers_get_the_stored_library_id() {
    let lib = library("id-race");
    let db = std::sync::Arc::new(open(&lib).unwrap());
    let file = lib.join(".vernicia/library-id");
    for round in 0..100 {
        let _ = fs::remove_file(&file);
        let bar = std::sync::Arc::new(std::sync::Barrier::new(2));
        let ids: Vec<_> = (0..2)
            .map(|_| {
                let (db, bar) = (db.clone(), bar.clone());
                std::thread::spawn(move || {
                    bar.wait();
                    db.library_id_within(LONG).unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        let stored = fs::read_to_string(&file).unwrap();
        assert_eq!(id_text(&ids[0]), stored, "round {round}");
        assert_eq!(id_text(&ids[1]), stored, "round {round}");
    }
}

/// Two callers with the lock make the id of a library with a damaged id file at once: both get the id that the file
/// holds. A temp file that a crash left goes away.
#[test]
fn two_callers_replace_a_damaged_library_id_once() {
    let lib = library("id-damaged-race");
    let db = std::sync::Arc::new(open(&lib).unwrap());
    let file = lib.join(".vernicia/library-id");
    let stale = lib.join(".vernicia/library-id.0123456789abcdef.tmp");
    for round in 0..300 {
        fs::write(&file, "damaged\n").unwrap();
        fs::write(&stale, "x").unwrap();
        let bar = std::sync::Arc::new(std::sync::Barrier::new(2));
        let ids: Vec<_> = (0..2)
            .map(|_| {
                let (db, bar) = (db.clone(), bar.clone());
                std::thread::spawn(move || {
                    bar.wait();
                    db.library_id_within(LONG).unwrap()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        let stored = fs::read_to_string(&file).unwrap();
        assert_eq!(id_text(&ids[0]), stored, "round {round}");
        assert_eq!(id_text(&ids[1]), stored, "round {round}");
        assert!(!stale.exists(), "round {round}: the stale temp file stays");
    }
    // A valid id file: a stale temp file also goes, and the id stays.
    let id = db.library_id().unwrap();
    fs::write(&stale, "x").unwrap();
    fs::write(lib.join(".vernicia/library-id.keep"), "x").unwrap();
    assert_eq!(db.library_id().unwrap(), id);
    assert!(!stale.exists());
    assert!(
        lib.join(".vernicia/library-id.keep").exists(),
        "only the temp names of library_id go"
    );
}

/// Another holder of the lock of `.vernicia` (another descriptor, as another process has) does not stop the library
/// id, and a call without the lock changes no file. The call returns while the lock is held: the stored id, or a new
/// random id for each call when the file is damaged or missing. After the release, the next call stores an id.
/// Control: the lock blocks a second non-blocking lock of this test.
#[test]
fn a_held_lock_does_not_stop_the_library_id() {
    use rustix::fs::{FlockOperation, flock};
    let lib = library("id-held-lock");
    let db = std::sync::Arc::new(open(&lib).unwrap());
    let id = db.library_id().unwrap();
    let file = lib.join(".vernicia/library-id");
    let stale = lib.join(".vernicia/library-id.0123456789abcdef.tmp");
    fs::write(&stale, "x").unwrap();
    let holder = fs::File::open(lib.join(".vernicia")).unwrap();
    flock(&holder, FlockOperation::LockExclusive).unwrap();
    let other = fs::File::open(lib.join(".vernicia")).unwrap();
    assert!(
        flock(&other, FlockOperation::NonBlockingLockExclusive).is_err(),
        "control: the lock is held"
    );
    let call = || {
        let (tx, rx) = std::sync::mpsc::channel();
        let db = db.clone();
        std::thread::spawn(move || tx.send(db.library_id().unwrap()).unwrap());
        rx.recv_timeout(Duration::from_secs(10))
            .expect("library_id waits for the lock")
    };
    let names = || {
        let mut n: Vec<_> = fs::read_dir(lib.join(".vernicia"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        n.sort();
        n
    };
    assert_eq!(call(), id);
    fs::write(&file, "damaged\n").unwrap();
    let before = names();
    assert_ne!(call(), call(), "a random id for each session");
    assert_eq!(fs::read_to_string(&file).unwrap(), "damaged\n");
    assert_eq!(names(), before);
    fs::remove_file(&file).unwrap();
    let before = names();
    assert_ne!(call(), call(), "a random id for each session");
    assert_eq!(names(), before, "no id file and no temp file");
    // The release: the next call stores an id and removes the stale temp file.
    drop(holder);
    let id = db.library_id_within(LONG).unwrap();
    assert_eq!(id_text(&id), fs::read_to_string(&file).unwrap());
    assert!(!stale.exists());
}

/// IT-LIB-006: each value that an edit sets is the same after the database closed and opened again. The control: the
/// second item has no edit and keeps the defaults.
#[test]
fn each_edit_survives_a_restart() {
    let lib = library("edit-restart");
    let values = |db: &Db, item: i64| -> (Option<String>, Option<String>, i64, i64, i64, String) {
        db.reader()
            .unwrap()
            .query_row(
                "SELECT title, description, rating, favourite, hidden, (SELECT coalesce(group_concat(name), '') FROM \
                 (SELECT t.name FROM item_tag it JOIN tag t ON t.id = it.tag_id WHERE it.item_id = i.id \
                 ORDER BY t.name)) FROM item i WHERE i.id = ?1",
                [item],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap()
    };
    let db = open(&lib).expect("open");
    let [item, other] = write(&db, |c| {
        let ids = ["a.jpg", "b.jpg"].map(|n| add_item(c, n, 0, None));
        for e in [
            Edit::Title(Some("油桐花 & \"x\"".into())),
            Edit::Description(Some("two\nlines".into())),
            Edit::Rating(5),
            Edit::Favourite(true),
            Edit::Hidden(true),
            Edit::Tags(vec!["Taipei".into(), "beach".into()]),
        ] {
            apply_edit(c, ids[0], &e, Origin::Owner, None)
                .unwrap()
                .expect("a new value");
        }
        ids
    });
    drop(db);
    let db = open(&lib).expect("open again");
    let want = (
        Some("油桐花 & \"x\"".into()),
        Some("two\nlines".into()),
        5,
        1,
        1,
        "Taipei,beach".into(),
    );
    assert_eq!(values(&db, item), want);
    assert_eq!(values(&db, other), (None, None, 0, 0, 0, String::new()));
}

/// IT-LIB-005 (edit): a SIGKILL at a random time of a run of edits, 25 times on one library, or
/// `VERNICIA_RANDOM_POINTS` times. After each kill, the integrity check is `ok`, and the last history row of the title
/// and of the tags gives the value of the item and its search row: no edit is there in part. The control: each child
/// made at least one edit before its kill, and the edits of all children stay.
#[cfg(feature = "it")]
#[test]
fn edits_survive_a_kill_at_random_points() {
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    let var = |name: &str| std::env::var(name).ok().map(|v| v.parse::<u64>().unwrap());
    let points = var("VERNICIA_RANDOM_POINTS").unwrap_or(25);
    let seed = var("VERNICIA_RANDOM_SEED").unwrap_or_else(|| {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        now.unwrap().as_nanos() as u64
    });
    println!("VERNICIA_RANDOM_SEED={seed}");
    let mut random = seed | 1;
    let lib = library("edit-random-kill");
    let db = open(&lib).expect("open");
    write(&db, |c| add_item(c, "a.jpg", 0, None));
    drop(db);
    let mut before = 0;
    for point in 0..points {
        random ^= random << 13;
        random ^= random >> 7;
        random ^= random << 17;
        let delay = Duration::from_micros(random % 20_000);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "many_edits_child", "--nocapture"])
            .env(CHILD, &lib)
            .env("XDG_STATE_HOME", state())
            .env_remove(vernicia_failpoint::ENV)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains(EDITS_RUN) {
            line.clear();
            assert_ne!(out.read_line(&mut line).unwrap(), 0, "the child ended");
        }
        std::thread::sleep(delay);
        child.kill().unwrap();
        let status = child.wait().unwrap();
        assert!(!status.success(), "the child ended before the kill");

        let what = format!("point {point}, delay {delay:?}");
        let db = open(&lib).unwrap_or_else(|e| panic!("{what}: {e}"));
        let r = db.reader().unwrap();
        let text = |sql: &str| -> String { r.query_row(sql, [], |r| r.get(0)).unwrap() };
        assert_eq!(text("PRAGMA integrity_check"), "ok", "{what}");
        let last = |field: &str| {
            text(&format!(
                "SELECT new_value FROM history WHERE field = '{field}' ORDER BY id DESC LIMIT 1"
            ))
        };
        let (title, tag) = (last("title"), last("tags"));
        assert_eq!(text("SELECT title FROM item"), title, "{what}");
        let tags = "SELECT group_concat(t.name) FROM item_tag it JOIN tag t ON t.id = it.tag_id";
        assert_eq!(text(tags), tag, "{what}");
        let found = count(
            &r,
            &format!(
                "SELECT count(*) FROM item_fts WHERE item_fts MATCH 'title:{title} AND tags:{tag}'"
            ),
        );
        assert_eq!(found, 1, "{what}: the search row");
        let edits = count(&r, "SELECT count(*) FROM history");
        assert!(edits > before, "{what}: {edits} edits after {before}");
        before = edits;
    }
    println!("{points} kills, {before} edits");
}

/// The line of `many_edits_child` after its first two edits.
#[cfg(feature = "it")]
const EDITS_RUN: &str = "the edits run";

/// The child of `edits_survive_a_kill_at_random_points`: it sets the title and the tags of item 1 until its kill, or
/// until its parent is gone for a long time. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn many_edits_child() {
    let Some(lib) = std::env::var_os(CHILD) else {
        return;
    };
    let db = Db::open(Path::new(&lib)).expect("open");
    let end = Instant::now() + Duration::from_secs(60);
    let mut n = write(&db, |c| count(c, "SELECT count(*) FROM history"));
    while Instant::now() < end {
        for e in [
            Edit::Title(Some(format!("title{n}"))),
            Edit::Tags(vec![format!("tag{n}")]),
        ] {
            write(&db, move |c| apply_edit(c, 1, &e, Origin::Owner, None))
                .unwrap()
                .expect("a new value");
        }
        println!("{EDITS_RUN}");
        n += 1;
    }
}
