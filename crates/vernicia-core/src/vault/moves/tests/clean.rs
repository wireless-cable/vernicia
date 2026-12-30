//! The clean of the backups (VLT-030, VLT-031). The backups are generated from the test library.

use std::ffi::OsStr;
use std::time::Duration;

use super::*;
use crate::db::{DIR, MIGRATIONS};
use crate::vault::clean::{Cleaned, clean_backups};

type Never = Arc<AtomicBool>;

fn never() -> Never {
    Arc::new(AtomicBool::new(false))
}

fn clean(o: &Open) -> Cleaned {
    clean_backups(&o.db, &o.thumbs, &never())
}

/// The clean ended, and it changed `n` files. No file stayed as it was.
#[track_caller]
fn clean_ok(o: &Open, n: usize) {
    let r = clean(o);
    assert!(r.waits.is_none() && r.never.is_empty(), "{:?}", r.never);
    assert!(r.note().is_none());
    assert_eq!(r.clean, n);
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_clean"), 0);
}

fn dotv(w: &World) -> PathBuf {
    w.lib().join(DIR)
}

fn backup(w: &World, name: &str) -> PathBuf {
    let dir = dotv(w).join("backup");
    fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

pub(super) fn raw(p: &Path) -> Connection {
    Connection::open(p).unwrap()
}

pub(super) fn strings(c: &Connection, q: &str) -> Vec<String> {
    let mut s = c.prepare(q).unwrap();
    s.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Writes the library as it is now to `to`, as a program with the schema `version` had it. The index of the words and
/// the free pages have the old title of each item: an older version left them there.
fn old_database(w: &World, to: &Path, version: usize) {
    let c = raw(to);
    for m in &MIGRATIONS[..version] {
        c.execute_batch(m).unwrap();
    }
    c.pragma_update(None, "user_version", version as i64)
        .unwrap();
    let triggers = strings(&c, "SELECT sql FROM sqlite_schema WHERE type = 'trigger'");
    for t in strings(&c, "SELECT name FROM sqlite_schema WHERE type = 'trigger'") {
        c.execute_batch(&format!("DROP TRIGGER {t}")).unwrap();
    }
    c.execute_batch(
        "PRAGMA foreign_keys = OFF; PRAGMA secure_delete = OFF; \
         CREATE TABLE junk (t TEXT); INSERT INTO junk VALUES ('secret old title'); DROP TABLE junk",
    )
    .unwrap();
    c.execute(
        "ATTACH ?1 AS lib",
        [rusqlite::types::ValueRef::Text(
            dotv(w).join("vernicia.db").as_os_str().as_bytes(),
        )],
    )
    .unwrap();
    let tables = strings(
        &c,
        "SELECT name FROM main.sqlite_schema WHERE type = 'table' AND name NOT LIKE 'item_fts_%' \
         AND name NOT LIKE 'item_geo_%' ORDER BY name",
    );
    for t in tables {
        let cols = |db: &str| {
            strings(
                &c,
                &format!("SELECT '\"' || name || '\"' FROM pragma_table_info('{t}', '{db}')"),
            )
        };
        let lib = cols("lib");
        let mut both = cols("main");
        both.retain(|n| lib.contains(n));
        if t == "item_fts" {
            both.push("rowid".into());
            c.execute_batch(
                "INSERT INTO item_fts (rowid, title) SELECT id, 'secret old title' FROM lib.item; DELETE FROM item_fts",
            )
            .unwrap();
        }
        let both = both.join(", ");
        c.execute_batch(&format!(
            "INSERT OR REPLACE INTO main.{t} ({both}) SELECT {both} FROM lib.{t}"
        ))
        .unwrap();
    }
    c.execute_batch(&triggers.join(";\n")).unwrap();
}

/// All rows of the tables with data, by the table.
fn dump(p: &Path) -> BTreeMap<String, Vec<String>> {
    let c = raw(p);
    let mut out = BTreeMap::new();
    for t in strings(
        &c,
        "SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'item_fts_%' AND name NOT LIKE 'item_geo_%'",
    ) {
        let cols = strings(
            &c,
            &format!("SELECT 'quote(\"' || name || '\")' FROM pragma_table_info('{t}')"),
        );
        let rows = strings(
            &c,
            &format!("SELECT {} FROM {t} ORDER BY 1", cols.join(" || ',' || ")),
        );
        out.insert(t, rows);
    }
    out
}

/// The markers of the item of [`rich`] that the raw file has.
fn traces(p: &Path) -> BTreeSet<&'static str> {
    let sha = |t| super::super::super::tests::sha256(&photo(MAY_1, t));
    let near = |v: f32| v.to_be_bytes();
    let markers: [(&str, Vec<u8>); 14] = [
        ("title", b"secret title".to_vec()),
        ("old title", b"secret old title".to_vec()),
        ("words", b"secret words".to_vec()),
        ("word in the index", b"secret".to_vec()),
        ("person", b"Secret Person".to_vec()),
        ("event", b"secret event".to_vec()),
        ("trip", b"secret trip".to_vec()),
        ("lens", b"secret lens".to_vec()),
        ("caption", b"secret caption".to_vec()),
        ("tag", b"only here".to_vec()),
        ("name", b"a_modified".to_vec()),
        ("sidecar", b"a.jpg.xmp".to_vec()),
        (
            "place",
            [near(1.5), near(1.5), near(2.5), near(2.5)].concat(),
        ),
        ("hash", sha("original").to_vec()),
    ];
    let b = fs::read(p).unwrap();
    let mut found = BTreeSet::new();
    for (n, m) in &markers {
        if has(&b, m) {
            found.insert(*n);
        }
    }
    found
}

/// The clean file at `p` lost only the rows of the item of [`rich`], and it opens with the newest version.
#[track_caller]
fn only_the_item_is_gone(was: &BTreeMap<String, Vec<String>>, p: &Path) {
    let now = dump(p);
    // The rows of the item of `rich` in each table. The album stays.
    let gone = BTreeMap::from([
        ("item", 1),
        ("version", 2),
        ("file", 2),
        ("sidecar", 1),
        ("sidecar_outbox", 1),
        ("item_tag", 2),
        ("album_item", 1),
        ("face", 2),
        ("embedding", 1),
        ("caption", 1),
        ("ai_state", 1),
        ("tag", 1),
        ("person", 2),
        ("lens", 1),
        ("event", 1),
        ("trip", 1),
        ("item_fts", 1),
        ("item_geo", 1),
        ("import_group_item", 1),
    ]);
    assert!(was.keys().eq(now.keys()));
    for (t, was) in was {
        let now = &now[t];
        let less = was.len() - now.len();
        match t.as_str() {
            "history" => assert!(less >= 1, "{t}"),
            "import_op" => {}
            t => assert_eq!(less, gone.get(t).copied().unwrap_or(0), "{t}"),
        }
        for r in now {
            let hash = t == "imported_hash" && r.ends_with(",NULL");
            assert!(hash || was.contains(r), "{t}: {r}");
        }
    }
    let mut c = Connection::open_in_memory().unwrap();
    c.restore(rusqlite::MAIN_DB, p, None::<fn(_)>).unwrap();
    let dir = p.with_extension("migrate");
    fs::create_dir(&dir).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    db::migrate(&mut c, &dir, MIGRATIONS).unwrap();
    fs::remove_dir_all(&dir).unwrap();
    let bad: i64 = c
        .query_row("SELECT count(*) FROM pragma_foreign_key_check", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(bad, 0);
}

/// No work file is there.
#[track_caller]
fn no_work_file(w: &World) {
    let left = names_below(&dotv(w));
    let left: Vec<_> = left
        .iter()
        .filter(|p| p.to_string_lossy().contains("vernicia-clean"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
}

fn age(p: &Path, days: u64) {
    let t = std::time::SystemTime::now() - Duration::from_secs(days * 86400);
    File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(t)
        .unwrap();
}

/// VLT-030: a backup of each schema version, and the files that a rebuild set aside. After the clean, the raw files have
/// no trace of the locked picture, and all other rows are the same.
#[test]
fn a_backup_of_each_version_is_clean() {
    let w = World::new("clean-versions");
    let o = w.open();
    let id = rich(&w, &o);
    let mut files = Vec::new();
    for v in 1..=MIGRATIONS.len() {
        let p = backup(&w, &format!("vernicia-v{v}.db"));
        old_database(&w, &p, v);
        age(&p, v as u64);
        files.push(p);
    }
    for dir in ["old-1", "old-2/backup", "rebuild/backup-1"] {
        fs::create_dir_all(dotv(&w).join(dir)).unwrap();
        let p = dotv(&w).join(dir).join("vernicia.db");
        old_database(&w, &p, 4);
        files.push(p);
    }
    let was: Vec<_> = files.iter().map(|p| dump(p)).collect();
    let times: Vec<_> = files
        .iter()
        .map(|p| fs::metadata(p).unwrap().modified().unwrap())
        .collect();
    for p in &files {
        assert_eq!(traces(p).len(), 14, "control: {p:?} {:?}", traces(p));
    }
    let key = w.new_lock(&o, PASSWORD);
    clean_ok(&o, 0);
    let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id], &go());
    assert_eq!(r.done.len(), 1);
    assert!(r.notes[0].0.starts_with(&format!(
        "Files with old copies of the database: {}.",
        files.len()
    )));
    clean_ok(&o, files.len());
    no_work_file(&w);
    for ((p, was), time) in files.iter().zip(&was).zip(times) {
        // `imported_hash` keeps the hash.
        assert_eq!(traces(p), BTreeSet::from(["hash"]), "{p:?}");
        only_the_item_is_gone(was, p);
        let m = fs::metadata(p).unwrap();
        assert_eq!((m.modified().unwrap(), m.mode() & 0o777), (time, 0o600));
    }
    // A second clean changes nothing.
    let was: Vec<_> = files.iter().map(|p| fs::read(p).unwrap()).collect();
    clean_ok(&o, 0);
    let now: Vec<_> = files.iter().map(|p| fs::read(p).unwrap()).collect();
    assert!(was == now);
}

/// The state right after the lock of the item of [`rich`]: the clean must run again.
fn again(o: &Open) {
    for tag in ["original", "edited"] {
        let h = hex(&crate::vault::tests::sha256(&photo(MAY_1, tag)));
        exec(
            &o.db,
            &format!("INSERT OR IGNORE INTO vault_clean VALUES (x'{h}')"),
        );
    }
}

/// A library with the locked item of [`rich`] and one backup of the version 4 from before the lock. Gives the path and
/// the bytes of the backup.
fn one_backup(w: &World) -> (Open, Opened, StoreId, PathBuf, Vec<u8>) {
    let o = w.open();
    let id = rich(w, &o);
    let p = backup(w, "vernicia-v4.db");
    old_database(w, &p, 4);
    let old = fs::read(&p).unwrap();
    let key = w.new_lock(&o, PASSWORD);
    let id = lock_ok(&o, &key, &[id])[0];
    (o, key, id, p, old)
}

/// VLT-031: the files that vernicia cannot clean stay as they are, and one message names all of them. The good backup is
/// clean, and the next call says nothing.
#[test]
fn a_file_that_cannot_be_cleaned_stays_and_has_a_name() {
    let w = World::new("clean-never");
    let (o, _key, _, good, old) = one_backup(&w);
    let put = |n: &str, b: &[u8]| {
        let p = backup(&w, n);
        fs::write(&p, b).unwrap();
        p
    };
    let change = |n: &str, q: &str| {
        let p = put(n, &old);
        raw(&p).execute_batch(q).unwrap();
    };
    let mut bad = old.clone();
    let at = bad.len() / 2 / 4096 * 4096;
    bad[at..at + 4096].fill(0x5a);
    put("damaged.db", &bad);
    put("short.db", &old[..old.len() / 2]);
    put("new\nline.db", b"x");
    change("newer.db", "PRAGMA user_version = 99");
    change(
        "trigger.db",
        "CREATE TRIGGER evil AFTER DELETE ON item BEGIN DELETE FROM file; END",
    );
    change("view.db", "CREATE VIEW evil AS SELECT * FROM item");
    put("notes.txt", b"my notes about a_modified.jpg");
    put("wal.db", &old);
    put("wal.db-wal", b"x");
    put("lone.db-journal", b"x");
    fs::set_permissions(put("read-only.db", &old), fs::Permissions::from_mode(0o400)).unwrap();
    let mut want = 10;
    if !rustix::process::geteuid().is_root() {
        fs::set_permissions(put("secret.db", &old), fs::Permissions::from_mode(0o200)).unwrap();
        want += 1;
    }
    let outside = w.root.join("outside.db");
    fs::write(&outside, &old).unwrap();
    symlink(&outside, backup(&w, "link.db")).unwrap();
    fs::hard_link(put("two.db", &old), w.root.join("two.db")).unwrap();
    rustix::fs::mkfifoat(
        rustix::fs::CWD,
        backup(&w, "fifo.db"),
        rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR,
    )
    .unwrap();
    fs::create_dir(backup(&w, "folder.db")).unwrap();
    symlink(&w.root, dotv(&w).join("old-7")).unwrap();
    want += 5;
    // An empty file holds nothing.
    put("empty.db", b"");
    let state = || -> BTreeMap<PathBuf, (u32, Option<Vec<u8>>)> {
        let all = fs::read_dir(dotv(&w).join("backup")).unwrap();
        all.map(|e| e.unwrap().path())
            .filter(|p| *p != good)
            .map(|p| {
                let m = fs::symlink_metadata(&p).unwrap();
                let bytes = m.is_file().then(|| fs::read(&p).ok()).flatten();
                (p, (m.mode(), bytes))
            })
            .collect()
    };
    let was = state();
    let r = clean(&o);
    assert_eq!((r.clean, r.never.len()), (1, want), "{:?}", r.never);
    assert!(r.waits.is_none());
    let note = r.note().unwrap().0;
    for (n, why) in [
        ("damaged.db", "it is damaged"),
        ("short.db", "it is damaged"),
        ("newer.db", "a newer version of vernicia made it"),
        ("trigger.db", "it is not a database of vernicia"),
        ("view.db", "it is not a database of vernicia"),
        ("notes.txt", "it is not a database of vernicia"),
        ("wal.db", "another program left work in its -wal file"),
        ("lone.db-journal", "it is not a database of vernicia"),
        ("read-only.db", "it is read-only"),
        ("link.db", "it has the wrong file type"),
        ("two.db", "it has more than one hard link"),
        ("fifo.db", "it has the wrong file type"),
        ("folder.db", "it has the wrong file type"),
    ] {
        let text = format!("{DIR}/backup/{n} ({why})");
        assert!(note.contains(&text), "{text}: {note}");
    }
    assert!(note.contains(&format!("{DIR}/old-7 (")), "{note}");
    assert!(!note.contains('\n') && note.contains("line.db ("), "{note}");
    assert!(state() == was);
    assert!(fs::read(&outside).unwrap() == old);
    assert_eq!(traces(&good), BTreeSet::from(["hash"]));
    no_work_file(&w);
    // The message was not on the screen, for example after a kill: the next start gives it again, and it can end.
    drop(r);
    let r = clean(&o);
    assert_eq!(r.never.len(), want);
    // A file that comes before the end gets a message of its own.
    put("late.txt", b"x");
    let r = r.confirm(&o.db, &o.thumbs, &never());
    assert_eq!((r.clean, r.never.len()), (0, 1), "{r:?}");
    assert!(r.note().unwrap().0.contains("late.txt"));
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_clean"), 2);
    let r = r.confirm(&o.db, &o.thumbs, &never());
    assert!(r.note().is_none() && r.waits.is_none(), "{r:?}");
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_clean"), 0);
    assert!(fs::read(&outside).unwrap() == old);
    clean_ok(&o, 0);
}

/// A second program puts a folder at the name of a work file: this backup fails for now. The message about another file
/// comes all the same. The hashes stay until the backup is clean.
#[test]
fn a_file_that_fails_now_does_not_hide_the_message() {
    let w = World::new("clean-fails-now");
    let (o, _key, _, p, old) = one_backup(&w);
    fs::write(backup(&w, "notes.txt"), b"x").unwrap();
    let work = p.with_file_name("vernicia-clean-2.tmp");
    let at = work.clone();
    DURING.set(Some((
        "clean-delete",
        Box::new(move || fs::create_dir(at).unwrap()),
    )));
    let r = clean(&o);
    assert!(DURING.take().is_none() && r.waits.is_some(), "{r:?}");
    assert!(r.note().unwrap().0.contains("notes.txt"));
    fs::remove_dir(&work).unwrap();
    assert!(fs::read(&p).unwrap() == old);
    let r = r.confirm(&o.db, &o.thumbs, &never());
    assert!(r.note().is_none() && r.waits.is_none(), "{r:?}");
    assert_eq!(r.clean, 1, "the backup got a new turn");
    assert_eq!(traces(&p), BTreeSet::from(["hash"]));
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_clean"), 0);
}

/// vernicia cannot use the folder of the backups. The message names it, and a confirm does not give it again.
#[test]
fn a_folder_that_vernicia_cannot_use_has_a_message() {
    let w = World::new("clean-folder");
    let (o, .., old) = one_backup(&w);
    let (dir, other) = (dotv(&w).join("backup"), w.root.join("other"));
    fs::rename(&dir, &other).unwrap();
    symlink(&other, &dir).unwrap();
    let r = clean(&o);
    let note = r.note().unwrap().0;
    assert!(note.contains(&format!("{DIR}/backup (")), "{note}");
    let r = r.confirm(&o.db, &o.thumbs, &never());
    assert!(r.note().is_none() && r.waits.is_some(), "{r:?}");
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_clean"), 2);
    assert!(fs::read(other.join("vernicia-v4.db")).unwrap() == old);
}

/// A file with a message goes, or a good one takes its name, before the end of the clean: no message.
#[test]
fn a_file_that_is_gone_or_good_needs_no_message() {
    for good in [false, true] {
        let w = World::new("clean-gone-later");
        let (o, _key, _, p, _) = one_backup(&w);
        let new = w.root.join("good.db");
        old_database(&w, &new, 4);
        let notes = backup(&w, "notes.txt");
        fs::write(&notes, b"x").unwrap();
        // The newest file comes first.
        age(&p, 3);
        DURING.set(Some((
            "clean-start",
            Box::new(move || match good {
                true => fs::rename(new, notes).unwrap(),
                false => fs::remove_file(notes).unwrap(),
            }),
        )));
        clean_ok(&o, 1);
        assert!(DURING.take().is_none());
    }
}

/// Each point of the clean, for the kills.
const CLEAN_POINTS: [&str; 8] = [
    "clean-copied",
    "clean-deleted",
    "clean-vacuumed",
    "clean-checked",
    "clean-before-rename",
    "clean-after-rename",
    "clean-before-end",
    "clean-after-end",
];

/// A kill at each step and at random times: each backup is the complete old file or the complete clean one, and the next
/// start ends the work.
#[test]
#[cfg(feature = "it")]
fn a_kill_during_the_clean_keeps_each_backup() {
    kills(20);
}

/// The long form, by hand.
#[test]
#[ignore = "runs for minutes"]
#[cfg(feature = "it")]
fn many_kills_during_the_clean() {
    kills(200);
}

/// A kill at each point, and `random` ones.
#[cfg(feature = "it")]
fn kills(random: usize) {
    let w = World::new("clean-kill");
    let (o, _key, _, p, old) = one_backup(&w);
    let q = backup(&w, "vernicia-v5.db");
    fs::write(&q, &old).unwrap();
    age(&q, 3);
    clean_ok(&o, 2);
    let good = dump(&p);
    let mut ends = [0; 2];
    let time = |n: u64| Duration::from_millis(60 + n * 37 % 400);
    for n in 0..CLEAN_POINTS.len() * 2 + random {
        // The end comes one time, and each other point in the turn of each file.
        if n % 2 == 1 && CLEAN_POINTS.get(n / 2).is_some_and(|p| p.ends_with("-end")) {
            continue;
        }
        for f in [&p, &q] {
            fs::write(f, &old).unwrap();
        }
        again(&o);
        let what = match CLEAN_POINTS.get(n / 2) {
            Some(point) => {
                let point = format!("{point}#{}", n % 2 + 1);
                w.killed("clean", &point);
                point
            }
            None => {
                let mut c = w
                    .command("clean", "")
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                std::thread::sleep(time(n as u64));
                c.kill().unwrap();
                c.wait().unwrap();
                format!("{:?}", time(n as u64))
            }
        };
        for f in [&p, &q] {
            let now = fs::read(f).unwrap();
            if now == old {
                ends[0] += 1;
            } else {
                ends[1] += 1;
                assert_eq!(traces(f), BTreeSet::from(["hash"]), "{what}");
                assert!(dump(f) == good, "{what}");
            }
        }
        let r = clean(&o);
        assert!(r.waits.is_none() && r.never.is_empty(), "{what}: {r:?}");
        no_work_file(&w);
        assert!(dump(&p) == good && dump(&q) == good, "{what}");
    }
    println!("old and clean files after a kill: {ends:?}");
    assert!(!ends.contains(&0), "control: {ends:?}");
}

/// What other programs do right before the rename. Each file of them stays, and the end is clean.
#[test]
fn a_change_of_the_backups_during_the_clean() {
    type Work = fn(&Path, &Path);
    // The file, and another state of it with the same size in another file. The last value is the number of clean files.
    let cases: [(&str, Work, usize); 6] = [
        // A maker of a backup, or a sync: another file at the name.
        (
            "replace",
            |p, old| {
                fs::copy(old, p.with_extension("new")).unwrap();
                fs::rename(p.with_extension("new"), p).unwrap();
            },
            1,
        ),
        // The same inode, size and time.
        (
            "write",
            |p, old| {
                let time = fs::metadata(p).unwrap().modified().unwrap();
                fs::write(p, fs::read(old).unwrap()).unwrap();
                File::options()
                    .write(true)
                    .open(p)
                    .unwrap()
                    .set_modified(time)
                    .unwrap();
            },
            1,
        ),
        // The delete of the oldest backup.
        ("delete", |p, _| fs::remove_file(p).unwrap(), 0),
        // A restore takes the file away, for example.
        (
            "rename",
            |p, _| fs::rename(p, p.with_file_name("other.db")).unwrap(),
            1,
        ),
        (
            "new",
            |p, old| {
                fs::copy(old, p.with_file_name("new.db")).unwrap();
            },
            2,
        ),
        // Another program opens the backup and writes to it.
        (
            "wal",
            |p, _| fs::write(format!("{}-wal", p.display()), b"x").unwrap(),
            0,
        ),
    ];
    // After the copy, before the rename and after it.
    let points = [
        "clean-start",
        "clean-copy",
        "clean-replace",
        "clean-renamed",
    ];
    for (point, (what, work, n)) in points.iter().flat_map(|p| cases.map(|c| (*p, c))) {
        let w = World::new("clean-change");
        let (o, _key, _, p, old) = one_backup(&w);
        let from = w.root.join("old.db");
        fs::write(&from, &old).unwrap();
        raw(&from)
            .execute_batch("UPDATE album SET name = upper(name)")
            .unwrap();
        let new = strings(&raw(&from), "SELECT name FROM album");
        assert_ne!(new, strings(&raw(&p), "SELECT name FROM album"), "control");
        assert_eq!(fs::metadata(&from).unwrap().len(), old.len() as u64);
        let at = p.clone();
        DURING.set(Some((point, Box::new(move || work(&at, &from)))));
        // A change after the rename finds one clean file more, or the same one.
        let after = point == "clean-renamed";
        let n = match what {
            "replace" | "write" if after => n + 1,
            "delete" | "wal" if after => 1,
            _ => n,
        };
        let r = clean(&o);
        assert!(DURING.take().is_none(), "the point was reached");
        assert_eq!(r.clean, n, "{point}: {what}");
        assert!(r.waits.is_none(), "{point}: {what}: {r:?}");
        no_work_file(&w);
        for e in fs::read_dir(dotv(&w).join("backup")).unwrap() {
            let f = e.unwrap().path();
            if what == "wal" {
                assert_eq!(r.never.len(), usize::from(!after));
                assert!(after || f != p || fs::read(&f).unwrap() == old);
            } else {
                assert!(r.never.is_empty(), "{what}: {r:?}");
                assert_eq!(
                    traces(&f),
                    BTreeSet::from(["hash"]),
                    "{point}: {what}: {f:?}"
                );
                // The data of the new state is there.
                let changed = what == "new" && f != p || ["replace", "write"].contains(&what);
                let name = strings(&raw(&f), "SELECT name FROM album");
                assert_eq!(name == new, changed, "{point}: {what}: {f:?}");
            }
        }
        assert_eq!(p.exists(), !["delete", "rename"].contains(&what), "{what}");
    }
}

/// A picture that is unlocked for good during the clean keeps its rows in the backup.
#[test]
fn an_unlock_during_the_clean_keeps_the_rows() {
    let w = World::new("clean-unlock");
    let (o, key, id, p, old) = one_backup(&w);
    let (db, root) = (o.db.clone(), w.root.clone());
    DURING.set(Some((
        "clean-replace",
        Box::new(move || {
            let pool = Arc::new(Pool::with_helpers(vec![Fake]).unwrap());
            let thumbs = Thumbs::open(&root.join("cache"), thumbs::DEFAULT_CAP, pool).unwrap();
            let r = unlock(&db, &thumbs, &key.key, &[id], &go());
            assert_eq!(r.done.len(), 1, "{r:?}");
        }),
    )));
    clean_ok(&o, 0);
    assert!(DURING.take().is_none());
    assert!(fs::read(&p).unwrap() == old);
}

/// A maker of a backup holds the lock of `.vernicia`: the clean waits for it before the rename. A stop ends the wait, and
/// it ends the work on a file.
#[test]
fn the_clean_waits_for_the_lock_and_stops_fast() {
    let w = World::new("clean-wait");
    let (o, _key, _, p, old) = one_backup(&w);
    let hold = {
        let d = dotv(&w);
        move || db::dir_lock(&File::open(&d).unwrap().into(), Duration::from_secs(5)).unwrap()
    };
    let stop = never();
    let lock = hold();
    std::thread::scope(|s| {
        let t = s.spawn(|| clean_backups(&o.db, &o.thumbs, &stop));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!t.is_finished());
        stop.store(true, Ordering::Relaxed);
        assert_eq!(t.join().unwrap().waits.unwrap().kind, Kind::Cancelled);
    });
    drop(lock);
    assert!(fs::read(&p).unwrap() == old);
    no_work_file(&w);
    // The holder writes a new backup and then lets the lock go.
    let (at, wrote) = (p.clone(), never());
    let done = wrote.clone();
    DURING.set(Some((
        "clean-replace",
        Box::new(move || {
            let lock = hold();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                fs::write(&at, &old).unwrap();
                done.store(true, Ordering::Relaxed);
                drop(lock);
            });
        }),
    )));
    clean_ok(&o, 1);
    assert!(wrote.load(Ordering::Relaxed));
    assert_eq!(traces(&p), BTreeSet::from(["hash"]));
}

/// A stop at each time of the work leaves the old file or the clean one, and no work file.
#[test]
fn a_stop_of_the_clean_keeps_the_backup() {
    let w = World::new("clean-stop");
    let (o, _key, _, p, old) = one_backup(&w);
    let mut stopped = 0;
    for ms in (0..60).map(|n| n * 5) {
        let stop = never();
        let r = std::thread::scope(|s| {
            s.spawn(|| {
                std::thread::sleep(Duration::from_millis(ms));
                stop.store(true, Ordering::Relaxed);
            });
            clean_backups(&o.db, &o.thumbs, &stop)
        });
        assert!(r.never.is_empty(), "{:?}", r.never);
        no_work_file(&w);
        if let Some(e) = &r.waits {
            assert_eq!(e.kind, Kind::Cancelled);
            let clean = traces(&p) == BTreeSet::from(["hash"]);
            assert!(clean || fs::read(&p).unwrap() == old);
            assert_eq!(r.clean == 1, clean, "{r:?}");
            stopped += 1;
        }
        fs::write(&p, &old).unwrap();
        again(&o);
    }
    assert!(stopped > 0, "control");
    clean_ok(&o, 1);
}

/// Two cleans at the same time: the second one waits, and all is done one time.
#[test]
fn two_cleans_work_one_after_the_other() {
    let w = World::new("clean-two");
    let (o, _key, _, p, _) = one_backup(&w);
    let o2 = w.open();
    let n: usize = std::thread::scope(|s| {
        let all = [&o, &o2].map(|o| s.spawn(|| clean(o)));
        all.map(|t| {
            let r = t.join().unwrap();
            assert!(r.waits.is_none() && r.never.is_empty(), "{r:?}");
            r.clean
        })
        .iter()
        .sum()
    });
    assert_eq!(n, 1);
    assert_eq!(traces(&p), BTreeSet::from(["hash"]));
}

/// A burst that loses its cover gets a new one, and a burst with one frame left goes.
#[test]
fn a_burst_in_a_backup_stays_correct() {
    for frames in [2, 3] {
        let w = World::new("clean-burst");
        let o = w.open();
        let names: Vec<_> = (0..frames).map(|n| format!("b{n}.jpg")).collect();
        for (n, name) in names.iter().enumerate() {
            w.import(&o, &[(name, photo(MAY_1 + n as i64, &format!("frame{n}")))]);
        }
        let ids: Vec<_> = names.iter().map(|n| item(&o.db, n)).collect();
        // The backup has the burst. In the library, the cover is a single picture.
        exec(
            &o.db,
            &format!(
                "INSERT INTO burst (id, cover_id) VALUES (1, {}); UPDATE item SET burst_id = 1",
                ids[0]
            ),
        );
        let p = backup(&w, "vernicia-v4.db");
        old_database(&w, &p, 4);
        exec(
            &o.db,
            "UPDATE item SET burst_id = NULL WHERE burst_frame = 1; DELETE FROM burst",
        );
        let key = w.new_lock(&o, PASSWORD);
        lock_ok(&o, &key, &ids[..1]);
        clean_ok(&o, 1);
        let c = raw(&p);
        let one = |q: &str| c.query_row(q, [], |r| r.get::<_, i64>(0)).unwrap();
        let left = frames as i64 - 1;
        assert_eq!(one("SELECT count(*) FROM item"), left);
        let burst = i64::from(left > 1);
        assert_eq!(one("SELECT count(*) FROM burst"), burst);
        assert_eq!(one("SELECT count(*) FROM item WHERE burst_frame = 0"), 1);
        assert_eq!(
            one(
                "SELECT count(*) FROM burst b JOIN item i ON i.id = b.cover_id AND i.burst_id = b.id AND i.burst_frame = 0"
            ),
            burst
        );
    }
}

/// In the backup, a picture of the library is a version of the locked picture. A clean would delete its rows, so the
/// backup stays.
#[test]
fn a_backup_that_joins_a_locked_picture_with_another_one_stays() {
    let w = World::new("clean-joined");
    let o = w.open();
    let id = rich(&w, &o);
    let p = backup(&w, "vernicia-v4.db");
    old_database(&w, &p, 4);
    raw(&p)
        .execute_batch(&format!(
            "UPDATE version SET item_id = {id}, seq = 7 WHERE item_id <> {id}"
        ))
        .unwrap();
    let old = fs::read(&p).unwrap();
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[id]);
    DURING.set(Some(("clean-start", Box::new(|| ()))));
    let r = clean(&o);
    assert!(DURING.take().is_some(), "no copy at each start");
    assert_eq!((r.clean, r.never.len()), (0, 1), "{r:?}");
    assert!(
        r.never[0]
            .1
            .contains("a picture of the library is one entry")
    );
    assert!(fs::read(&p).unwrap() == old);
}

/// The library has a version of the item with other bytes than the backup: another program changed the file. Its path tells
/// that the backup joins the two pictures.
#[test]
fn a_changed_file_of_a_joined_picture_keeps_the_backup() {
    let w = World::new("clean-joined-path");
    let o = w.open();
    let id = rich(&w, &o);
    let p = backup(&w, "vernicia-v4.db");
    old_database(&w, &p, 4);
    raw(&p)
        .execute_batch(&format!(
            "UPDATE version SET item_id = {id}, seq = 7 WHERE item_id <> {id}; \
             UPDATE file SET sha256 = zeroblob(32) WHERE name = 'z.jpg'"
        ))
        .unwrap();
    let old = fs::read(&p).unwrap();
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[id]);
    let r = clean(&o);
    assert_eq!((r.clean, r.never.len()), (0, 1), "{r:?}");
    assert!(
        r.never[0]
            .1
            .contains("a picture of the library is one entry"),
        "{r:?}"
    );
    assert!(fs::read(&p).unwrap() == old);
}

/// Another program does not know the lock of `.vernicia`. A change of the new file or of the backup right before the
/// rename, or of the new file after its checks: never a file that no check saw.
#[test]
fn a_change_right_before_the_rename_never_gets_the_name() {
    type Work = fn(&Path, &Path, &Path);
    let cases: [(&str, &str, Work); 6] = [
        ("clean-rename", "another new file", |new, _, _| {
            let b = fs::read(new).unwrap();
            fs::remove_file(new).unwrap();
            fs::write(new, &b[..b.len() / 2]).unwrap();
        }),
        ("clean-rename", "a write to the new file", |new, _, _| {
            fs::write(new, b"other").unwrap();
        }),
        ("clean-checked", "a write to the new file", |new, _, _| {
            fs::write(new, b"other").unwrap();
        }),
        ("clean-rename", "a -wal of the new file", |new, _, _| {
            fs::write(format!("{}-wal", new.display()), b"x").unwrap();
            // Only a second turn takes it.
            DURING.set(Some(("clean-rename", Box::new(|| ()))));
        }),
        ("clean-rename", "another backup", |_, p, other| {
            fs::rename(other, p).unwrap();
        }),
        ("clean-turn", "a FIFO", |_, p, _| {
            fs::rename(p, p.with_file_name("moved.db")).unwrap();
            let mode = rustix::fs::Mode::RUSR | rustix::fs::Mode::WUSR;
            rustix::fs::mkfifoat(rustix::fs::CWD, p, mode).unwrap();
        }),
    ];
    for (point, what, work) in cases {
        let w = World::new("clean-rename");
        let (o, _key, _, p, old) = one_backup(&w);
        let other = w.root.join("other.db");
        fs::write(&other, &old).unwrap();
        raw(&other)
            .execute_batch("UPDATE album SET name = upper(name)")
            .unwrap();
        let (new, at) = (p.with_file_name("vernicia-clean-2.tmp"), p.clone());
        DURING.set(Some((point, Box::new(move || work(&new, &at, &other)))));
        let r = clean(&o);
        assert!(DURING.take().is_none(), "{what}: the point was reached");
        assert!(r.waits.is_none(), "{what}: {r:?}");
        assert_eq!(r.clean, 1, "{what}: {r:?}");
        no_work_file(&w);
        if what == "a FIFO" {
            assert_eq!(r.never[0].1, "it has the wrong file type");
            assert_eq!(
                traces(&p.with_file_name("moved.db")),
                BTreeSet::from(["hash"])
            );
            continue;
        }
        assert!(r.never.is_empty(), "{what}: {r:?}");
        assert_eq!(traces(&p), BTreeSet::from(["hash"]), "{what}");
        let name = strings(&raw(&p), "SELECT name FROM album").remove(0);
        assert_eq!(
            name == "THE ALBUM",
            what == "another backup",
            "{what}: {name}"
        );
        assert_eq!(
            strings(&raw(&p), "PRAGMA integrity_check"),
            ["ok"],
            "{what}"
        );
    }
}

/// A symlink takes the name of a work file before SQLite opens it. SQLite writes nothing at the other end of the link, and
/// the backup stays until the next start. The path of the library is not UTF-8.
#[test]
fn a_symlink_at_a_work_file_gets_no_data() {
    for (point, work) in [
        ("clean-made", "vernicia-clean-2.tmp"),
        ("clean-copy", "vernicia-clean-1.tmp"),
    ] {
        for exists in [false, true] {
            let mut w = World::new("clean-link");
            let root = w.root.with_file_name(OsStr::from_bytes(b"clean-link-\xff"));
            let _ = fs::remove_dir_all(&root);
            fs::rename(&w.root, &root).unwrap();
            w.root = root;
            let (o, _key, _, p, old) = one_backup(&w);
            let (at, outside) = (p.with_file_name(work), w.root.join("outside.db"));
            if exists {
                fs::write(&outside, b"").unwrap();
            }
            let to = outside.clone();
            DURING.set(Some((
                point,
                Box::new(move || {
                    fs::remove_file(&at).unwrap();
                    symlink(&to, &at).unwrap();
                }),
            )));
            let r = clean(&o);
            assert!(DURING.take().is_none(), "{work}: the point was reached");
            assert!(r.waits.is_some() && r.clean == 0, "{work}: {r:?}");
            let len = fs::metadata(&outside).ok().map(|m| m.len());
            assert_eq!(len, exists.then_some(0), "{work}");
            assert!(fs::read(&p).unwrap() == old, "{work}");
            no_work_file(&w);
            clean_ok(&o, 1);
        }
    }
}

/// The backup goes, or a symlink takes its name, between the list and its turn. The clean ends with no error.
#[test]
fn a_backup_that_goes_before_its_turn_is_no_error() {
    for link in [false, true] {
        let w = World::new("clean-gone");
        let (o, _key, _, p, old) = one_backup(&w);
        let (at, other) = (p.clone(), w.root.join("other.db"));
        fs::write(&other, &old).unwrap();
        DURING.set(Some((
            "clean-turn",
            Box::new(move || {
                fs::remove_file(&at).unwrap();
                if link {
                    symlink(&other, &at).unwrap();
                }
            }),
        )));
        let r = clean(&o);
        assert!(DURING.take().is_none());
        assert!(r.waits.is_none(), "{r:?}");
        assert_eq!((r.clean, r.never.len()), (0, usize::from(link)), "{r:?}");
        assert!(fs::read(w.root.join("other.db")).unwrap() == old);
    }
}

/// `VACUUM` gives a damaged file, for example on a bad disk: the backup stays.
#[test]
fn a_damaged_new_file_never_gets_the_name() {
    let w = World::new("clean-new-damaged");
    let (o, _key, _, p, old) = one_backup(&w);
    let new = p.with_file_name("vernicia-clean-2.tmp");
    DURING.set(Some((
        "clean-vacuumed",
        Box::new(move || {
            // The compare does not read this index.
            raw(&new)
                .execute_batch(
                    "PRAGMA writable_schema = ON; \
                     UPDATE sqlite_schema SET rootpage = (SELECT rootpage FROM sqlite_schema WHERE name = 'item_day') \
                     WHERE name = 'face_person'",
                )
                .unwrap();
        }),
    )));
    let r = clean(&o);
    assert!(DURING.take().is_none());
    assert!(r.waits.is_some() && r.clean == 0, "{r:?}");
    assert!(fs::read(&p).unwrap() == old);
    no_work_file(&w);
    clean_ok(&o, 1);
}

/// During a clean, an unlock for good takes a picture out, a backup has its turn, and a new lock puts the picture back.
#[test]
fn an_unlock_and_a_new_lock_during_the_clean_are_not_forgotten() {
    let w = World::new("clean-relock");
    let (o, key, id, p, _) = one_backup(&w);
    lock_ok(&o, &key, &[item(&o.db, "z.jpg")]);
    let (db, root) = (o.db.clone(), w.root.clone());
    let cache = move || {
        let pool = Arc::new(Pool::with_helpers(vec![Fake]).unwrap());
        Thumbs::open(&root.join("cache"), thumbs::DEFAULT_CAP, pool).unwrap()
    };
    DURING.set(Some((
        "clean-replace",
        Box::new(move || {
            let r = unlock(&db, &cache(), &key.key, &[id], &go());
            let item = r.done[0].1;
            // The second turn of the file knows only the other picture.
            DURING.set(Some((
                "clean-replace",
                Box::new(move || {
                    let r = lock(&db, &cache(), &Fake, &key, &[item], &go());
                    assert_eq!(r.done.len(), 1, "{r:?}");
                }),
            )));
        }),
    )));
    let r = clean(&o);
    assert!(DURING.take().is_none());
    assert!(r.waits.is_none() && r.never.is_empty(), "{r:?}");
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_clean"), 0);
    assert_eq!(traces(&p), BTreeSet::from(["hash"]));
}

/// A work file is a full copy of a database. It goes at the next start, also with no picture to clean.
#[test]
fn a_left_work_file_goes_at_the_next_start() {
    let w = World::new("clean-left");
    let (o, .., old) = one_backup(&w);
    clean_ok(&o, 1);
    for n in [
        "vernicia-clean-1.tmp",
        "vernicia-clean-2.tmp",
        "vernicia-clean-2.tmp-journal",
    ] {
        fs::write(backup(&w, n), &old).unwrap();
    }
    clean_ok(&o, 0);
    no_work_file(&w);
}

/// The lock writes zeros over the old places one time at its end. After a kill before it, the recovery does it, and the
/// clean does it before the last sign goes. The tree of the library is good after each of them.
#[test]
#[cfg(feature = "it")]
fn a_kill_before_the_places_go_leaves_a_sign() {
    let place = |w: &World| {
        let all = ["vernicia.db", "vernicia.db-wal"]
            .map(|n| fs::read(dotv(w).join(n)).unwrap_or_default());
        let want: Vec<_> = [1.5f32, 1.5, 2.5, 2.5]
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        all.iter().any(|b| b.windows(16).any(|x| x == want))
    };
    for way in ["", "recover", "clean"] {
        let w = World::new("clean-places-kill");
        let o = w.open();
        let id = rich(&w, &o);
        w.new_lock(&o, PASSWORD);
        drop(o);
        let work = format!("lock {id}");
        if way.is_empty() {
            w.done(&work);
        } else {
            w.killed(&work, "vault-lock-end");
            assert!(place(&w), "control");
            w.done(way);
        }
        assert!(!place(&w), "{way:?}");
        let c = raw(&dotv(&w).join("vernicia.db"));
        assert_eq!(strings(&c, "SELECT rtreecheck('item_geo')"), ["ok"]);
    }
}

/// The compare finds each kind of loss in each table: a row that is gone, a changed value and a new row.
#[test]
fn the_compare_finds_a_loss_in_each_table() {
    let w = World::new("clean-compare");
    let o = w.open();
    rich(&w, &o);
    exec(
        &o.db,
        "INSERT OR IGNORE INTO sidecar_outbox SELECT id, 5 FROM item; \
         INSERT INTO import_job (id, source, mode, started_ts) VALUES (77, x'01', 'copy', 1); \
         INSERT INTO import_op (id, job_id, source_path, step) VALUES (88, 77, x'01', 'recorded'); \
         INSERT INTO burst (id, cover_id) SELECT 1, min(id) FROM item; UPDATE item SET burst_id = 1",
    );
    let all = [w.root.join("a.db"), w.root.join("b.db")];
    old_database(&w, &all[0], MIGRATIONS.len());
    let differs = |change: &str| {
        fs::copy(&all[0], &all[1]).unwrap();
        let [a, b] = [&all[0], &all[1]].map(|p| raw(p));
        b.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA writable_schema = ON; DELETE FROM sqlite_schema WHERE type = 'trigger'; PRAGMA writable_schema = RESET")
            .unwrap();
        b.execute_batch(change).unwrap();
        crate::vault::clean::compare(&a, &b).unwrap()
    };
    assert_eq!(differs(""), None, "control");
    let c = raw(&all[0]);
    let tables = dump(&all[0]);
    let mut empty = Vec::new();
    for (t, rows) in &tables {
        if rows.is_empty() {
            empty.push(t.as_str());
            continue;
        }
        let found = Some(t.clone());
        let first = strings(
            &c,
            &format!("SELECT name FROM pragma_table_info('{t}') LIMIT 1"),
        )
        .remove(0);
        // A subquery on a virtual table would lock it.
        let value = strings(&c, &format!("SELECT quote({first}) FROM {t} LIMIT 1")).remove(0);
        let cond = format!("{first} IS {value}");
        assert_eq!(
            differs(&format!("DELETE FROM {t} WHERE {cond}")),
            found,
            "a row less"
        );
        for col in strings(&c, &format!("SELECT name FROM pragma_table_info('{t}')")) {
            // A value that each column takes, or the schema refuses it.
            for v in [
                "1",
                "'x'",
                "x'00'",
                "NULL",
                "2",
                "0.5",
                "zeroblob(32)",
                "'model'",
                "'done'",
            ] {
                let q = format!(
                    "PRAGMA ignore_check_constraints = ON; UPDATE {t} SET {col} = {v} WHERE {cond}"
                );
                fs::copy(&all[0], &all[1]).unwrap();
                let b = raw(&all[1]);
                b.execute_batch("PRAGMA foreign_keys = OFF; PRAGMA writable_schema = ON; DELETE FROM sqlite_schema WHERE type = 'trigger'; PRAGMA writable_schema = RESET")
                    .unwrap();
                if b.execute_batch(&q).is_err() {
                    continue;
                }
                drop(b);
                let same = dump(&all[1])[t] == tables[t];
                let [a, b] = [&all[0], &all[1]].map(|p| raw(p));
                let r = crate::vault::clean::compare(&a, &b).unwrap();
                assert_eq!(
                    r.as_deref(),
                    (!same).then_some(t.as_str()),
                    "{t}.{col} = {v}"
                );
                // One change of each column is enough.
                if !same {
                    break;
                }
            }
        }
    }
    assert_eq!(
        empty,
        [
            "trash_file",
            "vault_clean",
            "vault_op",
            "vault_op_file",
            "vault_stay"
        ]
    );
}

/// VLT-003, VLT-030: a backup from the time before the user saw the message about a changed file. The clean empties the
/// table of the messages, also with no other hit.
#[test]
fn a_backup_keeps_no_message_about_a_changed_file() {
    let w = World::new("clean-stay");
    let (o, ..) = one_backup(&w);
    clean_ok(&o, 1);
    let p = backup(&w, "vernicia-v7.db");
    old_database(&w, &p, 7);
    again(&o);
    // The control: the backup has no other hit.
    clean_ok(&o, 0);
    raw(&p)
        .execute_batch("INSERT INTO vault_stay (rel_path) VALUES (CAST('stays/here.jpg' AS BLOB))")
        .unwrap();
    let has = || {
        let b = fs::read(&p).unwrap();
        b.windows(14).any(|b| b == b"stays/here.jpg")
    };
    assert!(has(), "control");
    again(&o);
    clean_ok(&o, 1);
    assert!(!has());
    assert_eq!(strings(&raw(&p), "SELECT id FROM vault_stay").len(), 0);
}

/// LIB-012, VLT-030: a backup from the time when the picture was in the trash of the desktop. After a restore and a lock, the
/// backup has no first path of the picture. The row of another picture stays.
#[test]
fn a_backup_keeps_no_place_in_the_trash() {
    let w = World::new("clean-trash");
    let o = w.open();
    let id = rich(&w, &o);
    let other = number(&o.db, &format!("SELECT min(id) FROM item WHERE id <> {id}"));
    let p = backup(&w, "vernicia-v8.db");
    old_database(&w, &p, 8);
    for (item, path) in [(id, "/was/here/secret.jpg"), (other, "/stays/here.jpg")] {
        raw(&p)
            .execute(
                "INSERT INTO trash_file (item_id, rel_path, place, name, first_path, size, mtime, moving) \
                 VALUES (?1, x'61', 0, x'61', CAST(?2 AS BLOB), 1, 1, 0)",
                rusqlite::params![item, path],
            )
            .unwrap();
    }
    let has = |t: &[u8]| fs::read(&p).unwrap().windows(t.len()).any(|b| b == t);
    assert!(has(b"/was/here/secret.jpg"), "control");
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[id]);
    clean_ok(&o, 1);
    assert!(!has(b"/was/here/secret.jpg"));
    assert_eq!(
        strings(&raw(&p), "SELECT CAST(first_path AS TEXT) FROM trash_file"),
        ["/stays/here.jpg"]
    );
}

/// An old place of a picture stays in no node of the tree: after a move of the picture, and after its delete. The other
/// pictures keep their places.
#[test]
fn the_tree_of_the_places_keeps_no_old_place() {
    let p = World::new("clean-places");
    let file = p.root.join("places.db");
    let mut c = raw(&file);
    c.execute_batch("PRAGMA secure_delete = ON; CREATE VIRTUAL TABLE item_geo USING rtree (id, min_lat, max_lat, min_lon, max_lon)")
        .unwrap();
    let place = |n: i64| (n * 7919 % 1801) as f32 * 0.1 - 90.0 + 0.012_3;
    let put = |c: &Connection, id: i64, n: i64| {
        c.execute(
            "INSERT INTO item_geo VALUES (?1, ?2, ?2, ?3, ?3)",
            rusqlite::params![id, place(n), place(n + 5000)],
        )
        .unwrap();
    };
    let cell = |n: i64| -> Vec<u8> {
        [place(n), place(n), place(n + 5000), place(n + 5000)]
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect()
    };
    let left = |of: &dyn Fn(i64) -> bool| {
        let b = fs::read(&file).unwrap();
        let cells: BTreeSet<_> = b.windows(16).map(<[u8]>::to_vec).collect();
        (1..=600)
            .filter(|n| of(*n) && cells.contains(&cell(*n)))
            .count()
    };
    for n in 1..=600 {
        put(&c, n, n);
    }
    // One third moves, one third goes.
    for n in 1..=600 {
        if n % 3 != 0 {
            c.execute("DELETE FROM item_geo WHERE id = ?1", [n])
                .unwrap();
        }
        if n % 3 == 1 {
            put(&c, n, n + 600);
        }
    }
    assert!(left(&|n| n % 3 != 0) > 0, "control");
    let was = strings(
        &c,
        "SELECT id || ' ' || min_lat || ' ' || min_lon FROM item_geo ORDER BY id",
    );
    let tx = c.transaction().unwrap();
    rows::clear_places(&tx).unwrap();
    tx.commit().unwrap();
    assert_eq!(left(&|n| n % 3 != 0), 0);
    assert_eq!(left(&|n| n % 3 == 0), 200);
    let now = strings(
        &c,
        "SELECT id || ' ' || min_lat || ' ' || min_lon FROM item_geo ORDER BY id",
    );
    assert_eq!((now.len(), now), (400, was));
    assert_eq!(strings(&c, "SELECT rtreecheck('item_geo')"), ["ok"]);
    assert!(
        c.db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_DEFENSIVE)
            .unwrap()
    );
}

/// The new file and the time in it are on the disk before it gets the name, and the folder after it.
#[test]
fn the_new_file_is_flushed_before_its_name() {
    let w = World::new("clean-flush");
    let (o, key, ..) = one_backup(&w);
    let events = traced(&key, || clean_ok(&o, 1));
    let dir = format!("{DIR}/backup");
    let want = [
        format!("sync {dir}/vernicia-clean-2.tmp"),
        "commit".into(),
        format!("rename {dir}/vernicia-v4.db"),
        format!("sync {dir}"),
        "commit".into(),
    ];
    assert_eq!(events, want);
}

/// An error in the delete: the compare finds it, and the backup stays.
#[test]
fn a_wrong_delete_never_replaces_the_backup() {
    for (change, table) in [
        ("DELETE FROM history WHERE new_value = 'z'", "history"),
        ("UPDATE item SET rating = 5", "item"),
        (
            "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (x'01', 'a', 1, 1, zeroblob(32), 'f')",
            "file",
        ),
        // A locked picture that the delete left.
        (
            &format!(
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (x'01', 'a', 1, 1, x'{}', 'f')",
                crate::vault::hex(&super::super::super::tests::sha256(&photo(
                    MAY_1, "original"
                )))
            ),
            "file",
        ),
    ] {
        let change = change.to_owned();
        let w = World::new("clean-wrong");
        let (o, _key, _, p, old) = one_backup(&w);
        let copy = p.with_file_name("vernicia-clean-1.tmp");
        DURING.set(Some((
            "clean-delete",
            Box::new(move || {
                let c = raw(&copy);
                let guard = "SELECT sql FROM sqlite_schema WHERE name = 'history_no_delete'";
                let guard = strings(&c, guard).remove(0);
                c.execute_batch(&format!(
                    "DROP TRIGGER history_no_delete; {change}; {guard}"
                ))
                .unwrap();
            }),
        )));
        let r = clean(&o);
        assert!(DURING.take().is_none());
        assert_eq!((r.clean, r.never.len()), (0, 1), "{r:?}");
        assert!(
            r.never[0].1.ends_with(&format!("in the table {table}")),
            "{r:?}"
        );
        assert!(fs::read(&p).unwrap() == old);
        no_work_file(&w);
    }
}

/// A damaged backup without a locked picture in its tables stays, and it gets a name: the damaged part can have one.
#[test]
fn a_damaged_backup_without_a_hit_gets_a_name() {
    let w = World::new("clean-damaged");
    let (o, key, ..) = one_backup(&w);
    clean_ok(&o, 1);
    let bad = backup(&w, "bad.db");
    old_database(&w, &bad, 4);
    raw(&bad)
        .execute_batch(
            // Only the check of the database finds this damage: the clean does not read the index.
            "PRAGMA writable_schema = ON; \
             UPDATE sqlite_schema SET rootpage = (SELECT rootpage FROM sqlite_schema WHERE name = 'face_person') \
             WHERE name = 'import_op_job'",
        )
        .unwrap();
    let was = fs::read(&bad).unwrap();
    let z = item(&o.db, "z.jpg");
    lock_ok(&o, &key, &[z]);
    // The backup does not have the file of this hash.
    exec(
        &o.db,
        "DELETE FROM vault_clean; INSERT INTO vault_clean VALUES (zeroblob(32))",
    );
    let r = clean(&o);
    assert_eq!((r.clean, r.never.len()), (0, 1), "{r:?}");
    assert_eq!(r.never[0].1, "it is damaged");
    assert!(fs::read(&bad).unwrap() == was);
}

/// A sidecar row without a file goes when its name belongs only to the locked picture. A name that can also belong to
/// another picture stays.
#[test]
fn a_sidecar_without_a_file_goes_by_its_name() {
    let w = World::new("clean-sidecar");
    let o = w.open();
    let id = rich(&w, &o);
    let p = backup(&w, "vernicia-v4.db");
    old_database(&w, &p, 4);
    raw(&p)
        .execute_batch(
            "INSERT INTO sidecar (rel_path) SELECT CAST('2024/05/01/' || column1 AS BLOB) FROM \
                 (VALUES ('a.xmp'), ('a_modified.xmp'), ('z.xmp'), ('a.jpg.x.xmp'), ('a_modified.jpg.xmp')); \
             UPDATE file SET rel_path = CAST('2024/05/01/a_modified.png' AS BLOB) WHERE name = 'z.jpg'",
        )
        .unwrap();
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[id]);
    clean_ok(&o, 1);
    let left = strings(
        &raw(&p),
        "SELECT CAST(rel_path AS TEXT) FROM sidecar ORDER BY rel_path",
    );
    let want = ["a.jpg.x.xmp", "a_modified.xmp", "z.xmp"];
    assert_eq!(left, want.map(|n| format!("2024/05/01/{n}")));
}

/// A backup from the middle of an import has the picture only in the journal of the import, with its path on the card.
#[test]
fn a_row_of_an_import_goes_by_its_hash() {
    let w = World::new("clean-import");
    let (o, _key, _, p, _) = one_backup(&w);
    clean_ok(&o, 1);
    let mark = &crate::vault::hex(&super::super::super::tests::sha256(&photo(
        MAY_1, "original",
    )));
    raw(&p)
        .execute_batch(&format!(
            "INSERT INTO import_job (id, source, mode, started_ts) VALUES (77, x'2f', 'copy', 1); \
             INSERT INTO import_op (job_id, source_path, sha256, step) VALUES \
                 (77, CAST('/card/a_modified.jpg' AS BLOB), x'{0}', 'copied'), \
                 (77, CAST('/card/other.jpg' AS BLOB), zeroblob(32), 'copied'); ",
            mark
        ))
        .unwrap();
    assert!(traces(&p).contains("name"), "control");
    exec(
        &o.db,
        &format!("INSERT INTO vault_clean VALUES (x'{}')", mark),
    );
    clean_ok(&o, 1);
    assert_eq!(traces(&p), BTreeSet::from(["hash"]));
    let left = strings(
        &raw(&p),
        "SELECT CAST(source_path AS TEXT) FROM import_op WHERE job_id = 77",
    );
    assert_eq!(left, ["/card/other.jpg"]);
}

/// The newest backup is clean first: a restore offers it first.
#[test]
fn the_newest_backup_comes_first() {
    let w = World::new("clean-order");
    let (o, _key, _, p, old) = one_backup(&w);
    let new = backup(&w, "a-new.db");
    fs::write(&new, &old).unwrap();
    age(&p, 5);
    let (stop, flag) = (never(), never());
    let (at, seen) = (new.clone(), flag.clone());
    // The end of the first turn is the start of the second one.
    std::thread::scope(|s| {
        s.spawn(|| {
            while fs::read(&at).unwrap() == old && fs::read(&p).unwrap() == old {
                std::thread::sleep(Duration::from_millis(1));
            }
            seen.store(fs::read(&p).unwrap() == old, Ordering::Relaxed);
            stop.store(true, Ordering::Relaxed);
        });
        clean_backups(&o.db, &o.thumbs, &stop);
    });
    assert!(flag.load(Ordering::Relaxed));
    assert_eq!(traces(&new), BTreeSet::from(["hash"]));
}

/// The thumbnail that a job of another process wrote after the lock goes.
#[test]
fn the_clean_deletes_a_late_thumbnail() {
    let w = World::new("clean-thumb");
    let (o, ..) = one_backup(&w);
    let space = thumbs::namespace(o.db.library(), &o.db.library_id().unwrap());
    let bytes = photo(MAY_1, "original");
    let sha = super::super::super::tests::sha256(&bytes);
    let path = w.root.join("late.jpg");
    fs::write(&path, &bytes).unwrap();
    let m = fs::metadata(&path).unwrap();
    let source = Source::Path {
        path,
        size: m.len(),
        mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let _h = o.thumbs.request(
        thumbs::library_key(&space, &sha),
        source,
        Class::VisibleThumbnail,
        move |r| tx.send(r.is_ok()).unwrap(),
    );
    assert!(rx.recv().unwrap());
    let has = || {
        fs::read_dir(w.root.join("cache"))
            .unwrap()
            .map(|e| e.unwrap().path())
            .chain(names_below(&w.root.join("cache")))
            .any(|p| {
                let b = fs::read(p).unwrap_or_default();
                b.windows(10).any(|x| x == b"THUMB FAKE")
            })
    };
    assert!(has(), "control");
    clean_ok(&o, 1);
    assert!(!has());
}

/// VLT-041: a restore of a backup, and a picture that was unlocked for good before it. The adopt finds the file, says
/// "deleted before" and leaves it. *Import anyway* brings it into the library. It is the same for a backup from before
/// the lock that is clean now, and for a backup that was made while the picture was locked.
#[test]
fn a_restore_finds_a_picture_that_was_unlocked_for_good() {
    for made in ["before", "while"] {
        let w = World::new("clean-restore");
        let (o, key, id, p, _) = one_backup(&w);
        clean_ok(&o, 1);
        if made == "while" {
            fs::remove_file(&p).unwrap();
            let to = p.to_str().unwrap().to_owned();
            let f = move |c: &mut Connection| c.execute("VACUUM INTO ?1", [to]).map(drop);
            o.db.writer().call(f).recv().unwrap().unwrap();
        }
        unlock_ok(&o, &key, &[id]);
        let files = w.plains();
        let db = o.db.path().to_owned();
        drop(o);
        for end in ["-wal", "-shm"] {
            let _ = fs::remove_file(format!("{}{end}", db.display()));
        }
        fs::copy(&p, &db).unwrap();
        let o = w.open();
        assert!(recover(&o.db, &o.thumbs, &NEVER).unwrap().is_empty());
        assert_eq!(items(&o.db).len(), 1, "{made}");
        let adopt = |req| {
            import::start(o.db.clone(), o.pool.clone(), Arc::new(Fake), req, None)
                .unwrap()
                .wait()
        };
        let (lib, at) = (w.lib(), import::folder_id(&w.lib()));
        let r = adopt(Request::new(&lib, at, How::Adopt));
        let before = |n: &str| matches!(r.outcome(n), Some(import::Outcome::DeletedBefore));
        let rel = ["2024/05/01/a.jpg", "2024/05/01/a_modified.jpg"];
        assert!(rel.iter().all(|n| before(n)), "{made}: {r:?}");
        assert!(w.plains() == files, "{made}");
        for n in rel {
            let r = adopt(Request::import_anyway(&lib, at, How::Adopt, n));
            assert!(
                matches!(r.outcome(n), Some(import::Outcome::Imported { .. })),
                "{made}: {r:?}"
            );
        }
        assert!(w.plains() == files, "{made}");
        let n = "SELECT count(*) FROM file WHERE rel_path IN (CAST('2024/05/01/a.jpg' AS BLOB), \
                 CAST('2024/05/01/a_modified.jpg' AS BLOB))";
        assert_eq!(number(&o.db, n), 2, "{made}");
    }
}

/// The disk is full at the start or in the middle of the work: no message, the backup is the old one, and the next call
/// with free space cleans it.
#[test]
#[cfg(feature = "it")]
fn a_full_disk_during_the_clean_keeps_the_backup() {
    if Path::new("/.flatpak-info").exists() {
        eprintln!("SKIP: no unshare in the Flatpak build sandbox");
        return;
    }
    let w = World::new("clean-full");
    let script = "mount -t tmpfs -o size=90m tmpfs \"$1/lib\" && exec \"$2\" --exact vault::moves::tests::child --nocapture";
    let out = Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", script, "sh"])
        .arg(&w.root)
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, &w.root)
        .env(WORK, "clean-full")
        .env_remove(vernicia_failpoint::ENV)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("child: done"),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    println!("{text}");
}

/// Leaves `free` bytes on the disk of the library.
#[cfg(feature = "it")]
fn leave(w: &World, fill: &Path, free: u64) {
    let st = rustix::fs::statvfs(w.lib()).unwrap();
    let room = st.f_bavail * st.f_frsize;
    fs::write(fill, vec![0; room.saturating_sub(free) as usize]).unwrap();
}

#[cfg(feature = "it")]
pub(super) fn full_disk_child(w: &World) {
    let (o, _key, _, p, old) = one_backup(w);
    let fill = w.lib().join("fill");
    leave(w, &fill, 1 << 20);
    let r = clean(&o);
    assert_eq!(r.waits.as_ref().unwrap().kind, Kind::Full);
    assert!(r.note().is_none());
    assert!(fs::read(&p).unwrap() == old);
    let mut ends = [0; 2];
    for (point, free) in ["clean-start", "clean-copy", "clean-delete"]
        .into_iter()
        .flat_map(|p| (0..24u64).map(move |n| (p, n * 32 * 1024)))
    {
        fs::remove_file(&fill).unwrap();
        fs::write(&p, &old).unwrap();
        again(&o);
        let (root, at) = (w.root.clone(), fill.clone());
        DURING.set(Some((
            point,
            Box::new(move || leave(&World::at(&root), &at, free)),
        )));
        let r = clean(&o);
        assert!(DURING.take().is_none(), "the point was reached");
        assert!(r.never.is_empty(), "{point} {free}: {r:?}");
        no_work_file(w);
        match r.waits {
            Some(e) => {
                ends[0] += 1;
                assert!(
                    r.clean == 1 || fs::read(&p).unwrap() == old,
                    "{point} {free} {e:?}"
                );
            }
            None => {
                ends[1] += 1;
                assert_eq!(traces(&p), BTreeSet::from(["hash"]));
            }
        }
    }
    println!("clean with a full disk: failed and clean: {ends:?}");
    assert!(!ends.contains(&0), "control");
    fs::remove_file(&fill).unwrap();
    fs::write(&p, &old).unwrap();
    again(&o);
    clean_ok(&o, 1);
}

/// Another program writes `bytes` to `rel`, and vernicia takes the new file for `item` (VIEW-016).
fn change(w: &World, o: &Open, item: i64, rel: &str, bytes: &[u8]) {
    fs::write(w.lib().join(rel), bytes).unwrap();
    let rows = crate::grid::rows(&o.db.reader().unwrap(), &[item]).unwrap();
    let (root, file) = (o.db.library_fd().unwrap(), rows[0].file.clone().unwrap());
    let new = crate::changed::check(&o.db, root.as_fd(), &Fake, item, &file, &NEVER).unwrap();
    assert!(new.is_some(), "the change of {rel}");
}

/// VLT-001, VLT-002, VIEW-016: another program changed a file of the picture, and then the owner locks it. The lock takes the
/// file as it is now. No file of vernicia keeps the old bytes, the new bytes, a thumbnail or a stored preview of them, or a row
/// of the picture in a backup.
#[test]
fn a_changed_file_is_locked_as_it_is_now() {
    // `scan`: vernicia took a first change before the lock, and the file changed one more time after it. `quiet`: the size and
    // the time are the old ones, so only the hash tells the change.
    for (name, scan_first, quiet) in [
        ("a.jpg", false, false),
        ("a_modified.jpg", false, false),
        ("a.jpg", true, false),
        ("a.jpg", false, true),
        ("a_modified.jpg", false, true),
    ] {
        let what = format!("{name}, scan {scan_first}, quiet {quiet}");
        let w = World::new("now");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        old_pictures(&o, id);
        let mut backups = vec![backup(&w, "old.db")];
        old_database(&w, &backups[0], MIGRATIONS.len());
        let rel = format!("2024/05/01/{name}");
        let p = w.lib().join(&rel);
        let before = fs::read(&p).unwrap();
        let time = fs::metadata(&p).unwrap().modified().unwrap();
        if scan_first {
            change(&w, &o, id, &rel, &photo(MAY_1, "changed a"));
            old_pictures(&o, id);
            backups.push(backup(&w, "middle.db"));
            old_database(&w, &backups[1], MIGRATIONS.len());
        }
        let found = scan(&w);
        let known = ["thumbnail", "bytes", "edited bytes", "name", "hash"];
        assert!(
            known.iter().all(|k| found.contains(k)),
            "control: {found:?}"
        );
        let mut new = photo(MAY_1, "rewritten");
        if quiet {
            new.resize(before.len(), b'x');
        }
        fs::write(&p, &new).unwrap();
        if quiet {
            let f = File::options().write(true).open(&p).unwrap();
            f.set_modified(time).unwrap();
        }
        let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id], &go());
        assert!(r.failed.is_empty() && r.stopped.is_none(), "{what}: {r:?}");
        // The note tells about the backups.
        assert_eq!((r.done.len(), r.notes.len()), (1, 1), "{what}: {r:?}");
        let stored = w.stored(&[&key.key]);
        assert_eq!(stored.len(), 1, "{what}");
        let files = stored.values().next().unwrap();
        assert!(files.contains(&new) && !files.contains(&before), "{what}");
        assert_eq!(w.plains().len(), 1, "{what}");
        assert_eq!(previews_left(&w), 0, "{what}");
        clean_ok(&o, backups.len());
        w.clean(&o);
        // `imported_hash` keeps the hashes on purpose.
        assert_eq!(scan(&w), BTreeSet::from(["hash"]), "{what}");
        drop(o);
        assert_eq!(scan(&w), BTreeSet::from(["hash"]), "{what}, closed");
    }
}

/// VLT-030, VIEW-016: another program changed the file of the picture before its lock. A backup from before the change has
/// only the old hash, and the clean finds it. An unlock takes the old hash too.
#[test]
fn the_clean_finds_a_picture_by_its_old_hash() {
    let w = World::new("clean-old-hash");
    let o = w.open();
    let id = rich(&w, &o);
    let old = backup(&w, "old.db");
    old_database(&w, &old, 8);
    // The two versions of the item have other bytes now, so only an old hash finds the item in the backup.
    change(&w, &o, id, "2024/05/01/a.jpg", &photo(MAY_1, "changed"));
    exec(
        &o.db,
        &format!(
            "UPDATE item SET current_version_id = (SELECT id FROM version WHERE seq = 1) WHERE id = {id}"
        ),
    );
    let edit = photo(MAY_1, "changed too");
    change(&w, &o, id, "2024/05/01/a_modified.jpg", &edit);
    let new = backup(&w, "new.db");
    old_database(&w, &new, MIGRATIONS.len());
    let was = [&old, &new].map(|p| dump(p));
    assert_eq!(traces(&old).len(), 14, "control: {:?}", traces(&old));
    let hashes = |db: &Db| {
        let q = "SELECT count(*) FROM imported_hash WHERE item_id = ";
        number(
            db,
            &format!("{q}(SELECT max(item_id) FROM version WHERE seq = 1)"),
        )
    };
    assert_eq!(hashes(&o.db), 4);

    let key = w.new_lock(&o, PASSWORD);
    let ids = lock_ok(&o, &key, &[id]);
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_clean"), 4);
    clean_ok(&o, 2);
    for (p, was) in [&old, &new].into_iter().zip(&was) {
        assert_eq!(traces(p), BTreeSet::from(["hash"]), "{p:?}");
        only_the_item_is_gone(was, p);
    }

    exec(
        &o.db,
        "INSERT INTO vault_clean SELECT sha256 FROM imported_hash WHERE item_id IS NULL",
    );
    unlock_ok(&o, &key, &ids);
    assert_eq!(hashes(&o.db), 4);
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_clean"), 0);
}

/// VLT-002, VIEW-016: another program changed a picture, and a second item has the new bytes. The list of the clean then has only
/// the old hash of the first one. An unlock directly before the rename keeps its rows in the backup.
#[test]
fn an_unlock_of_a_changed_picture_before_the_rename_keeps_its_rows() {
    let w = World::new("old-unlock");
    let o = w.open();
    w.import(&o, &[("a.jpg", photo(MAY_1, "original"))]);
    let a = item(&o.db, "a.jpg");
    let old = backup(&w, "old.db");
    old_database(&w, &old, MIGRATIONS.len());
    let was = dump(&old);
    let new = photo(MAY_1, "changed a");
    change(&w, &o, a, "2024/05/01/a.jpg", &new);
    let key = w.new_lock(&o, PASSWORD);
    let id = lock_ok(&o, &key, &[a])[0];
    let src = w.root.join("src");
    fs::write(src.join("b.jpg"), &new).unwrap();
    let at = import::folder_id(&src);
    let req = Request::import_anyway(&src, at, How::Copy, "b.jpg");
    let r = import::start(o.db.clone(), o.pool.clone(), Arc::new(Fake), req, None)
        .unwrap()
        .wait();
    assert_eq!(r.counts().imported, 1, "{r:?}");
    let (db, root) = (o.db.clone(), w.root.clone());
    DURING.set(Some((
        "clean-replace",
        Box::new(move || {
            let pool = Arc::new(Pool::with_helpers(vec![Fake]).unwrap());
            let thumbs = Thumbs::open(&root.join("cache"), thumbs::DEFAULT_CAP, pool).unwrap();
            let r = unlock(&db, &thumbs, &key.key, &[id], &go());
            assert_eq!(r.done.len(), 1, "{r:?}");
        }),
    )));
    clean_ok(&o, 0);
    assert!(DURING.take().is_none(), "control: the clean had work");
    assert_eq!(dump(&old), was);
}

/// VLT-002, VIEW-016: another program changed a picture, and a new item has its old bytes. The new item locks, also after a
/// change of its own. An old backup has the first picture with these bytes, and the clean keeps its rows there.
#[test]
fn a_lock_keeps_another_picture_with_the_old_bytes_in_a_backup() {
    for both in [false, true] {
        let w = World::new("old-bytes");
        let o = w.open();
        let a = rich(&w, &o);
        let old = backup(&w, "old.db");
        old_database(&w, &old, MIGRATIONS.len());
        let was = dump(&old);
        change(&w, &o, a, "2024/05/01/a.jpg", &photo(MAY_1, "changed a"));
        fs::write(w.root.join("src/b.jpg"), photo(MAY_1, "original")).unwrap();
        let src = w.root.join("src");
        let at = import::folder_id(&src);
        let req = Request::import_anyway(&src, at, How::Copy, "b.jpg");
        let r = import::start(o.db.clone(), o.pool.clone(), Arc::new(Fake), req, None)
            .unwrap()
            .wait();
        assert_eq!(r.counts().imported, 1, "{r:?}");
        let b = number(&o.db, "SELECT max(id) FROM item");
        if both {
            change(&w, &o, b, "2024/05/01/b.jpg", &photo(MAY_1, "changed b"));
        }
        let key = w.new_lock(&o, PASSWORD);
        lock_ok(&o, &key, &[b]);
        clean_ok(&o, 0);
        assert_eq!(dump(&old), was, "both: {both}");
    }
}

/// EVT-030: a lock takes the picture out of its group, and the last one takes the time of the import with it: from the database,
/// from a backup, and from the job of an import that did not end. The group of the other pictures stays. An unlock for good
/// brings no picture back into a group.
#[test]
fn a_locked_picture_leaves_its_group() {
    let w = World::new("clean-groups");
    let o = w.open();
    w.import(&o, &[("a.jpg", photo(MAY_1, "original"))]);
    let more = [
        ("b.jpg", photo(MAY_1 + 50, "b")),
        ("c.jpg", photo(MAY_1 + 90, "c")),
    ];
    w.import(&o, &more);
    let [a, b, c] = ["a.jpg", "b.jpg", "c.jpg"].map(|n| item(&o.db, n));
    const TIME: i64 = 0x0123_4567_89ab_cdef;
    exec(
        &o.db,
        &format!(
            "UPDATE import_group SET started_ts = {TIME} WHERE id = (SELECT group_id FROM import_group_item WHERE item_id = {a})"
        ),
    );
    let group = number(
        &o.db,
        &format!("SELECT group_id FROM import_group_item WHERE item_id = {c}"),
    );
    let p = backup(&w, "vernicia-v10.db");
    old_database(&w, &p, MIGRATIONS.len());
    let old = raw(&p);
    // Job 1: only the locked picture. Job 2: another picture waits. Job 3: the other group.
    old.execute_batch(&format!(
        "INSERT INTO import_job (id, source, mode, started_ts, group_ts, group_id) \
         SELECT 1, x'2f', 'copy', {TIME}, {TIME}, group_id FROM import_group_item WHERE item_id = {a}; \
         INSERT INTO import_job (id, source, mode, started_ts, group_ts, group_id) \
         SELECT 2, x'2f', 'copy', 1, 1, group_id FROM import_group_item WHERE item_id = {a}; \
         INSERT INTO import_job (id, source, mode, started_ts, group_ts, group_id) VALUES (3, x'2f', 'copy', 2, 2, {group}); \
         INSERT INTO import_op (job_id, source_path, final_path, step) \
         SELECT 1, x'2f', rel_path, 'recorded' FROM file WHERE name = 'a.jpg'; \
         INSERT INTO import_op (job_id, source_path, final_path, step) VALUES (2, x'2f', x'78', 'renamed')"
    ))
    .unwrap();
    drop(old);
    let traces = || {
        let files = [names_below(&w.lib()), names_below(&dotv(&w))].concat();
        let files = files.into_iter().filter(|p| p.is_file());
        files
            .filter(|p| has(&fs::read(p).unwrap(), &TIME.to_be_bytes()))
            .count()
    };
    assert!(
        traces() >= 2,
        "control: the database or its log, and the backup"
    );
    let key = w.new_lock(&o, PASSWORD);
    let ids = lock_ok(&o, &key, &[a, b]);
    clean_ok(&o, 1);
    assert_eq!(traces(), 0);
    let now = "SELECT group_concat(group_id || ':' || item_id) FROM import_group_item";
    for c in [raw(&dotv(&w).join("vernicia.db")), raw(&p)] {
        assert_eq!(strings(&c, now), [format!("{group}:{}", items(&o.db)[0])]);
        assert_eq!(
            strings(&c, "SELECT CAST(id AS TEXT) FROM import_group"),
            [group.to_string()]
        );
    }
    let jobs = "SELECT id || ':' || ifnull(group_id, '-') FROM import_job ORDER BY id";
    assert_eq!(
        strings(&raw(&p), jobs),
        ["2:-".to_owned(), format!("3:{group}")]
    );
    unlock_ok(&o, &key, &ids);
    assert_eq!(items(&o.db).len(), 3);
    assert_eq!(number(&o.db, "SELECT count(*) FROM import_group_item"), 1);
}
