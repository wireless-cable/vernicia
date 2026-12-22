//! IT-LIB-012: the trash. Each test uses a private library folder and a private state folder below the build output,
//! never the home folder of the user. The rows come from SQL, so a test can write the hostile paths of another
//! program (B7).

use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use rusqlite::Connection;
use vernicia_core::db::Db;
use vernicia_core::item::{Moved, finish_trash, restore, trash};

fn library(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("trash-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(lib: &Path) -> Db {
    let state = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("trash-state");
    Db::open_at(lib, &state).unwrap()
}

fn write<R: Send + 'static>(db: &Db, f: impl FnOnce(&mut Connection) -> R + Send + 'static) -> R {
    db.writer().call(f).recv().expect("writer job")
}

/// Writes the file `rel` below `lib` with `bytes`, and the folders on the way.
fn put(lib: &Path, rel: &str, bytes: &[u8]) {
    let p = lib.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, bytes).unwrap();
}

/// Adds an item with a version for each path of `versions` (the first is the original) and a sidecar for each path
/// of `sidecars` on the original. The paths go into the rows as bytes, as another program can write them.
fn add(db: &Db, capture: i64, versions: &[&[u8]], sidecars: &[&[u8]]) -> i64 {
    let versions: Vec<Vec<u8>> = versions.iter().map(|v| v.to_vec()).collect();
    let sidecars: Vec<Vec<u8>> = sidecars.iter().map(|v| v.to_vec()).collect();
    write(db, move |c| {
        c.execute(
            "INSERT INTO item (kind, capture_ts, date_known, day) VALUES ('photo', ?1, 1, ?1 / 86400)",
            [capture],
        )
        .unwrap();
        let item = c.last_insert_rowid();
        let mut first = None;
        for (seq, rel) in versions.iter().enumerate() {
            let mut sha = [seq as u8; 32];
            sha[..8].copy_from_slice(&item.to_le_bytes());
            c.execute(
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, 'f', 1, 0, ?2, 'jpeg')",
                rusqlite::params![rel, sha],
            )
            .unwrap();
            let file = c.last_insert_rowid();
            first.get_or_insert(file);
            c.execute(
                "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, ?2, ?3, 0)",
                [item, seq as i64, file],
            )
            .unwrap();
        }
        for rel in &sidecars {
            c.execute(
                "INSERT INTO sidecar (file_id, rel_path) VALUES (?1, ?2)",
                rusqlite::params![first, rel],
            )
            .unwrap();
        }
        item
    })
}

fn trashed(db: &Db, id: i64) -> bool {
    db.reader()
        .unwrap()
        .query_row(
            "SELECT trashed_at IS NOT NULL FROM item WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
}

fn grid(db: &Db) -> Vec<i64> {
    vernicia_core::grid::entries(&db.reader().unwrap())
        .unwrap()
        .iter()
        .map(|e| e.id)
        .collect()
}

/// (bytes, inode) of the file at `p`, `None` when nothing is at the name.
fn file(p: &Path) -> Option<(Vec<u8>, u64)> {
    let m = fs::symlink_metadata(p).ok()?;
    Some((fs::read(p).unwrap(), m.ino()))
}

/// The trash path of the file `rel` of item `id`.
fn binned(lib: &Path, id: i64, rel: &str) -> PathBuf {
    lib.join(".vernicia/trash").join(id.to_string()).join(rel)
}

/// IT-LIB-012: a trash moves the file of each version and its sidecar to `.vernicia/trash/<id>/<path>` and takes the
/// item out of the grid. A restore moves each file back to its path with the same bytes and inode, and the item is in the
/// grid again. No file is deleted. A second trash and a second restore change nothing. Control: another item stays.
#[test]
fn trash_and_restore_move_each_file() {
    let lib = library("move");
    let db = open(&lib);
    let files = [
        "2024/05/01/a.jpg",
        "2024/05/01/a_modified.jpg",
        "2024/05/01/a.jpg.xmp",
    ];
    for (i, f) in files.iter().enumerate() {
        put(&lib, f, format!("bytes {i}").as_bytes());
    }
    put(&lib, "2024/05/01/b.jpg", b"other");
    let a = add(
        &db,
        100,
        &[files[0].as_bytes(), files[1].as_bytes()],
        &[files[2].as_bytes()],
    );
    let b = add(&db, 50, &[b"2024/05/01/b.jpg"], &[]);
    let before: Vec<_> = files.iter().map(|f| file(&lib.join(f)).unwrap()).collect();
    assert_eq!(grid(&db), [a, b]);

    let m = trash(&db, &[a]).unwrap();
    assert_eq!(
        m,
        Moved {
            done: vec![a],
            failed: vec![]
        }
    );
    assert!(trashed(&db, a));
    assert_eq!(grid(&db), [b]);
    for (f, was) in files.iter().zip(&before) {
        assert_eq!(file(&lib.join(f)), None, "{f} left the library");
        assert_eq!(file(&binned(&lib, a, f)).as_ref(), Some(was), "{f}");
    }
    assert_eq!(trash(&db, &[a]).unwrap().done, [a], "a second trash");
    assert!(file(&lib.join("2024/05/01/b.jpg")).is_some(), "control");

    let m = restore(&db, &[a]).unwrap();
    assert_eq!(
        m,
        Moved {
            done: vec![a],
            failed: vec![]
        }
    );
    assert!(!trashed(&db, a));
    assert_eq!(grid(&db), [a, b]);
    for (f, was) in files.iter().zip(&before) {
        assert_eq!(file(&lib.join(f)).as_ref(), Some(was), "{f}");
        assert_eq!(file(&binned(&lib, a, f)), None, "{f}");
    }
    assert_eq!(restore(&db, &[a]).unwrap().done, [a], "a second restore");
    assert_eq!(grid(&db), [a, b]);
}

/// LIB-013 in the trash: a file of another program at the trash path of an item stays. The item does not go to the
/// trash, its files stay at their paths, and the result names the file. Control: after the other file goes, the
/// trash moves the item.
#[test]
fn a_name_collision_in_the_trash_keeps_both_files() {
    let lib = library("collision");
    let db = open(&lib);
    put(&lib, "d/a.jpg", b"mine");
    put(&lib, "d/a.xmp", b"side");
    let a = add(&db, 1, &[b"d/a.jpg"], &[b"d/a.xmp"]);
    // The sidecar moves first or second: the collision is at the second file, so a moved file must come back.
    let foreign = format!(".vernicia/trash/{a}/d/a.xmp");
    put(&lib, &foreign, b"foreign");
    let m = trash(&db, &[a]).unwrap();
    assert_eq!(m.done, Vec::<i64>::new());
    assert_eq!(m.failed.len(), 1);
    assert!(
        m.failed[0].1.contains("another file is at the target path"),
        "{:?}",
        m.failed
    );
    assert!(!trashed(&db, a));
    assert_eq!(fs::read(lib.join("d/a.jpg")).unwrap(), b"mine");
    assert_eq!(fs::read(lib.join("d/a.xmp")).unwrap(), b"side");
    assert_eq!(fs::read(lib.join(&foreign)).unwrap(), b"foreign");
    assert!(!binned(&lib, a, "d/a.jpg").exists());
    assert_eq!(grid(&db), [a]);
    // The collision of a restore: a new file at the path of the item stays, and the item stays in the trash.
    fs::remove_file(lib.join(&foreign)).unwrap();
    assert_eq!(trash(&db, &[a]).unwrap().done, [a], "control");
    put(&lib, "d/a.jpg", b"new file");
    let m = restore(&db, &[a]).unwrap();
    assert_eq!(m.done, Vec::<i64>::new());
    assert!(trashed(&db, a));
    assert_eq!(fs::read(lib.join("d/a.jpg")).unwrap(), b"new file");
    assert_eq!(fs::read(binned(&lib, a, "d/a.jpg")).unwrap(), b"mine");
    assert_eq!(fs::read(binned(&lib, a, "d/a.xmp")).unwrap(), b"side");
    assert!(
        !lib.join("d/a.xmp").exists(),
        "the restored sidecar went back"
    );
}

/// B7: an item with a hostile path in its rows is not moved: an absolute path, a `..` path, a path into `.vernicia`
/// and a path through a symlinked folder. The files outside the library and in `.vernicia` stay, and each item stays
/// out of the trash. A symlink at the trash folder of an item is not followed. Control: an item with a plain path
/// moves in the same call.
#[test]
fn hostile_paths_are_refused() {
    let lib = library("hostile");
    let db = open(&lib);
    let outside = library("hostile-outside");
    fs::write(outside.join("x.jpg"), b"outside").unwrap();
    std::os::unix::fs::symlink(&outside, lib.join("linked")).unwrap();
    let abs = outside.join("x.jpg").into_os_string().into_encoded_bytes();
    let up = b"../trash-hostile-outside/x.jpg".to_vec();
    put(&lib, "ok.jpg", b"plain");
    let bad = [
        add(&db, 1, &[&abs], &[]),
        add(&db, 2, &[&up], &[]),
        add(&db, 3, &[b".vernicia/vernicia.db"], &[]),
        add(&db, 4, &[b"linked/x.jpg"], &[]),
    ];
    let ok = add(&db, 5, &[b"ok.jpg"], &[]);
    let db_bytes = fs::read(lib.join(".vernicia/vernicia.db")).unwrap().len();
    let mut ids = bad.to_vec();
    ids.push(ok);
    let m = trash(&db, &ids).unwrap();
    assert_eq!(m.done, [ok], "control: {:?}", m.failed);
    let mut failed: Vec<i64> = m.failed.iter().map(|f| f.0).collect();
    failed.sort_unstable();
    assert_eq!(failed, bad, "{:?}", m.failed);
    for id in bad {
        assert!(!trashed(&db, id), "{id}");
    }
    assert_eq!(fs::read(outside.join("x.jpg")).unwrap(), b"outside");
    assert!(lib.join(".vernicia/vernicia.db").is_file());
    assert!(fs::read(lib.join(".vernicia/vernicia.db")).unwrap().len() >= db_bytes);
    for id in bad {
        assert!(!lib.join(format!(".vernicia/trash/{id}/linked")).exists());
    }
    assert_eq!(fs::read(binned(&lib, ok, "ok.jpg")).unwrap(), b"plain");
    // A symlink at the trash folder of the item and at a folder in it: the trash does not follow them, and the item
    // stays out of the trash.
    put(&lib, "sub/ok2.jpg", b"plain 2");
    let ok2 = add(&db, 6, &[b"sub/ok2.jpg"], &[]);
    std::os::unix::fs::symlink(&outside, lib.join(format!(".vernicia/trash/{ok2}"))).unwrap();
    let m = trash(&db, &[ok2]).unwrap();
    assert_eq!(m.done, Vec::<i64>::new());
    assert!(!trashed(&db, ok2));
    assert!(
        !outside.join("sub").exists(),
        "no folder went out of the library"
    );
    fs::remove_file(lib.join(format!(".vernicia/trash/{ok2}"))).unwrap();
    fs::create_dir(lib.join(format!(".vernicia/trash/{ok2}"))).unwrap();
    std::os::unix::fs::symlink(&outside, lib.join(format!(".vernicia/trash/{ok2}/sub"))).unwrap();
    let m = trash(&db, &[ok2]).unwrap();
    assert_eq!(m.done, Vec::<i64>::new());
    assert!(!trashed(&db, ok2));
    assert_eq!(fs::read(lib.join("sub/ok2.jpg")).unwrap(), b"plain 2");
    assert!(
        !outside.join("ok2.jpg").exists(),
        "no file went out of the library"
    );
}

/// The child of `a_crash_between_the_steps_loses_no_file`: it trashes, restores or recovers the item of the library in
/// `VERNICIA_TRASH_CHILD`, as `VERNICIA_TRASH_CALL` says, and its failpoint aborts it.
#[cfg(feature = "it")]
#[test]
fn crash_child() {
    let Some(lib) = std::env::var_os("VERNICIA_TRASH_CHILD") else {
        return;
    };
    let db = open(Path::new(&lib));
    let id: i64 = db
        .reader()
        .unwrap()
        .query_row("SELECT id FROM item", [], |r| r.get(0))
        .unwrap();
    match std::env::var("VERNICIA_TRASH_CALL").unwrap().as_str() {
        "trash" => drop(trash(&db, &[id])),
        "restore" => drop(restore(&db, &[id])),
        _ => drop(finish_trash(&db)),
    }
}

/// IT-LIB-012: a crash at each step of the trash, of the restore and of the start recovery of an item with a sidecar.
/// After the crash, each file is at its path or at its trash path, with its bytes. After the next start recovery, each
/// file has one name only, with its bytes: in the trash when the crash came after the last move of the trash, else at
/// its path, with the item in the grid. A second recovery changes nothing. For a crash at the second file, the first
/// file is at its target before the call. Control: with no failpoint, the child ends normally.
#[cfg(feature = "it")]
#[test]
fn a_crash_between_the_steps_loses_no_file() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    const FILES: [(&str, &[u8]); 2] = [("d/a.jpg", b"photo"), ("d/a.xmp", b"side")];
    // The call, the failpoint, and the files that are in the trash before the call.
    for (n, (call, point, before)) in [
        ("trash", None, [false, false]),
        ("trash", Some("trash-after-mark"), [false, false]),
        ("trash", Some("trash-after-link"), [false, false]),
        ("trash", Some("trash-after-file"), [false, false]),
        ("trash", Some("trash-after-link"), [true, false]),
        ("trash", Some("trash-after-file"), [true, false]),
        ("restore", None, [true, true]),
        ("restore", Some("trash-after-link"), [true, true]),
        ("restore", Some("trash-after-file"), [true, true]),
        ("restore", Some("trash-after-link"), [false, true]),
        ("restore", Some("trash-after-file"), [false, true]),
        ("restore", Some("restore-after-move"), [true, true]),
        ("recovery", Some("trash-after-link"), [true, false]),
        ("recovery", Some("trash-after-file"), [true, false]),
    ]
    .into_iter()
    .enumerate()
    {
        let case = format!("{call} {point:?} {before:?}");
        let lib = library(&format!("crash-{n}"));
        let db = open(&lib);
        for (rel, bytes) in FILES {
            put(&lib, rel, bytes);
        }
        let a = add(&db, 1, &[b"d/a.jpg"], &[b"d/a.xmp"]);
        if call != "trash" {
            assert_eq!(trash(&db, &[a]).unwrap().done, [a]);
        }
        for ((rel, bytes), there) in FILES.into_iter().zip(before) {
            let (here, bin) = (lib.join(rel), binned(&lib, a, rel));
            match (there, here.exists()) {
                (true, true) => {
                    fs::create_dir_all(bin.parent().unwrap()).unwrap();
                    fs::rename(here, bin).unwrap();
                }
                (false, false) => fs::rename(bin, here).unwrap(),
                _ => assert_eq!(fs::read(if there { bin } else { here }).unwrap(), bytes),
            }
        }
        drop(db);
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env("VERNICIA_TRASH_CHILD", &lib)
            .env("VERNICIA_TRASH_CALL", call)
            .env_remove(vernicia_failpoint::ENV);
        if let Some(p) = point {
            cmd.env(vernicia_failpoint::ENV, p);
        }
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        match point {
            None => assert!(out.status.success(), "{:?} {stderr}", out.status),
            Some(p) => {
                assert_eq!(out.status.signal(), Some(6), "{case}: {stderr}");
                assert!(
                    stderr.contains(&format!("failpoint {p}: abort")),
                    "{stderr}"
                );
            }
        }
        for (rel, bytes) in FILES {
            let here = fs::read(lib.join(rel)).ok();
            let there = fs::read(binned(&lib, a, rel)).ok();
            assert!(
                here.as_deref() == Some(bytes) || there.as_deref() == Some(bytes),
                "{case} {rel}: lost"
            );
        }
        let db = open(&lib);
        let fin = finish_trash(&db).unwrap();
        assert!(fin.failed.is_empty(), "{case} {fin:?}");
        // Each file was in the trash folder only: the trash ended.
        let ended = call == "trash"
            && (point.is_none() || (point == Some("trash-after-file") && before[0]));
        assert_eq!(trashed(&db, a), ended, "{case}");
        let check = |trashed: bool| {
            for (rel, bytes) in FILES {
                let (mut at, mut gone) = (lib.join(rel), binned(&lib, a, rel));
                if trashed {
                    std::mem::swap(&mut at, &mut gone);
                }
                assert_eq!(fs::read(&at).unwrap(), bytes, "{case} {rel}");
                assert_eq!(fs::metadata(&at).unwrap().nlink(), 1, "{case} {rel}");
                assert!(!gone.exists(), "{case} {rel}: two names");
            }
            assert_eq!(grid(&db).is_empty(), trashed, "{case}");
        };
        check(ended);
        // The crash came before the first move: no folder of the item was made.
        if point == Some("trash-after-mark") {
            assert!(!lib.join(".vernicia/trash").join(a.to_string()).exists());
        }
        assert_eq!(finish_trash(&db).unwrap(), Moved::default(), "{case}");
        check(ended);
        assert_eq!(trash(&db, &[a]).unwrap().done, [a], "{case}");
        check(true);
        assert_eq!(restore(&db, &[a]).unwrap().done, [a], "{case}");
        check(false);
    }
}

/// LIB-046 and LIB-012: the trash of the cover of a burst set gives the cover to the next frame, so the grid shows
/// the set with it. The restore puts the frame back in its set, not as the cover. The trash of all frames but one
/// dissolves the set. Control: before the trash, the grid shows the first cover.
#[test]
fn the_trash_of_a_burst_cover_keeps_the_set() {
    let lib = library("burst");
    let db = open(&lib);
    let f: Vec<i64> = (0..3)
        .map(|i| {
            let rel = format!("b/f{i}.jpg");
            put(&lib, &rel, format!("frame {i}").as_bytes());
            add(&db, 100 + i, &[rel.as_bytes()], &[])
        })
        .collect();
    let ids = f.clone();
    write(&db, move |c| {
        c.execute("INSERT INTO burst (cover_id) VALUES (?1)", [ids[0]])
            .unwrap();
        let b = c.last_insert_rowid();
        for id in &ids {
            c.execute("UPDATE item SET burst_id = ?1 WHERE id = ?2", [b, *id])
                .unwrap();
        }
    });
    assert_eq!(grid(&db), [f[0]], "control");
    assert_eq!(trash(&db, &[f[0]]).unwrap().done, [f[0]]);
    assert_eq!(grid(&db), [f[1]], "the next frame is the cover");
    assert!(binned(&lib, f[0], "b/f0.jpg").is_file());
    assert_eq!(restore(&db, &[f[0]]).unwrap().done, [f[0]]);
    assert_eq!(grid(&db), [f[1]], "the restored frame is not the cover");
    assert_eq!(fs::read(lib.join("b/f0.jpg")).unwrap(), b"frame 0");
    assert_eq!(trash(&db, &[f[1], f[2]]).unwrap().done, [f[1], f[2]]);
    assert_eq!(grid(&db), [f[0]], "one frame left: the set dissolves");
}

/// The peak memory of this process (`VmHWM`) in bytes.
fn peak() -> u64 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let kb: u64 = status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .unwrap()
        .trim()
        .trim_end_matches(" kB")
        .parse()
        .unwrap();
    kb * 1024
}

/// B7: a sidecar path of 64 MiB in the rows is not loaded. The item does not move, the call ends fast, and the peak
/// memory of the process grows by much less than the path. Control: the query of the old code loads the path, and
/// the peak memory grows by at least its size.
#[test]
fn a_long_path_is_not_loaded() {
    const BIG: i64 = 64 << 20;
    let lib = library("long-path");
    let db = open(&lib);
    put(&lib, "a.jpg", b"photo");
    let a = add(&db, 1, &[b"a.jpg"], &[]);
    write(&db, move |c| {
        c.execute(
            "INSERT INTO sidecar (file_id, rel_path) SELECT file_id, zeroblob(?2) FROM version WHERE item_id = ?1",
            [a, BIG],
        )
        .unwrap()
    });
    let before = peak();
    let t = std::time::Instant::now();
    let m = trash(&db, &[a]).unwrap();
    let took = t.elapsed();
    let grew = peak() - before;
    assert!(grew < (BIG / 4) as u64, "the peak grew by {grew} bytes");
    assert!(took < std::time::Duration::from_secs(1), "{took:?}");
    assert_eq!(m.done, Vec::<i64>::new());
    assert!(m.failed[0].1.contains("longer than 4096 bytes"), "{m:?}");
    assert!(!trashed(&db, a));
    assert!(lib.join("a.jpg").is_file());
    // Control: the query of the old code.
    let old: Vec<Vec<u8>> = db
        .reader()
        .unwrap()
        .prepare(
            "SELECT f.rel_path FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1 \
             UNION SELECT s.rel_path FROM sidecar s JOIN version v ON v.file_id = s.file_id WHERE v.item_id = ?1 \
             LIMIT 1001",
        )
        .unwrap()
        .query_map([a], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(old.iter().any(|p| p.len() as i64 == BIG), "control");
    assert!(
        peak() - before >= BIG as u64,
        "control: the peak grew by less than the path"
    );
}

/// B7: an item with a file that is not only its own does not move: a version file of another item, a sidecar path
/// that is the path of another file, and a file path that is the path of a sidecar of another item. Each item on the
/// other side of such a pair also does not move. The files stay at their paths, and no item goes to the trash.
/// Control: an item with only its own files moves in the same call.
#[test]
fn a_file_of_another_item_is_not_moved() {
    let lib = library("shared");
    let db = open(&lib);
    for f in [
        "d/a.jpg", "d/b.jpg", "d/c.jpg", "d/e.jpg", "d/g.jpg", "d/h.jpg",
    ] {
        put(&lib, f, f.as_bytes());
    }
    let b = add(&db, 2, &[b"d/b.jpg"], &[]);
    let c = add(&db, 3, &[b"d/c.jpg"], &[]);
    let e = add(&db, 4, &[b"d/e.jpg"], &[b"d/e.xmp"]);
    // A: its own original, the file of B as a version, and the file of C as its sidecar.
    let a = add(&db, 1, &[b"d/a.jpg"], &[b"d/c.jpg"]);
    write(&db, move |c| {
        c.execute(
            "INSERT INTO version (item_id, seq, file_id, created_ts) \
             SELECT ?1, 1, file_id, 0 FROM version WHERE item_id = ?2",
            [a, b],
        )
        .unwrap()
    });
    // G: its file is at the path of the sidecar of E.
    write(&db, |c| {
        c.execute(
            "UPDATE sidecar SET rel_path = x'642f672e6a7067' WHERE rel_path = x'642f652e786d70'",
            [],
        )
        .unwrap()
    });
    let g = add(&db, 5, &[b"d/g.jpg"], &[]);
    let h = add(&db, 6, &[b"d/h.jpg"], &[]);
    let m = trash(&db, &[a, b, c, e, g, h]).unwrap();
    assert_eq!(m.done, [h], "control: {:?}", m.failed);
    let mut failed: Vec<i64> = m.failed.iter().map(|f| f.0).collect();
    failed.sort_unstable();
    assert_eq!(failed, [b, c, e, a, g], "{:?}", m.failed);
    assert!(
        m.failed
            .iter()
            .all(|f| f.1.contains("also a file of another item")),
        "{:?}",
        m.failed
    );
    for id in [a, b, c, e, g] {
        assert!(!trashed(&db, id), "{id}");
    }
    for f in ["d/a.jpg", "d/b.jpg", "d/c.jpg", "d/e.jpg", "d/g.jpg"] {
        assert_eq!(fs::read(lib.join(f)).unwrap(), f.as_bytes(), "{f}");
    }
    assert_eq!(files_below(&lib.join(".vernicia/trash")), 1);
    assert!(binned(&lib, h, "d/h.jpg").is_file(), "control");
}

/// Each trash has its own folder: a second item with the path of a file in the trash also goes to the trash, and a
/// file in the trash with the name of a folder of another item does not stop it. The items are an item whose rows
/// went (its file stays in the trash) and a new item at its path, and an item `x.jpg` and an item `x.jpg/y.jpg`. A
/// restore in each order keeps each file: an item whose path is taken stays in the trash.
#[test]
fn each_trash_has_its_own_folder() {
    for first_back in [false, true] {
        let lib = library(&format!("own-folder-{first_back}"));
        let db = open(&lib);
        // The same path: the rows of the first item go, its file stays in the trash.
        put(&lib, "p.jpg", b"old");
        let old = add(&db, 1, &[b"p.jpg"], &[]);
        assert_eq!(trash(&db, &[old]).unwrap().done, [old]);
        write(&db, move |c| {
            c.execute("DELETE FROM item WHERE id = ?1", [old]).unwrap();
            c.execute("DELETE FROM file WHERE rel_path = x'702e6a7067'", [])
                .unwrap();
        });
        put(&lib, "p.jpg", b"new");
        let new = add(&db, 2, &[b"p.jpg"], &[]);
        assert_eq!(trash(&db, &[new]).unwrap().done, [new]);
        assert_eq!(fs::read(binned(&lib, old, "p.jpg")).unwrap(), b"old");
        assert_eq!(fs::read(binned(&lib, new, "p.jpg")).unwrap(), b"new");
        assert_eq!(restore(&db, &[new]).unwrap().done, [new]);
        assert_eq!(fs::read(lib.join("p.jpg")).unwrap(), b"new");
        // A file and a folder of one name.
        put(&lib, "x.jpg", b"x");
        let x = add(&db, 3, &[b"x.jpg"], &[]);
        assert_eq!(trash(&db, &[x]).unwrap().done, [x]);
        put(&lib, "x.jpg/y.jpg", b"y");
        let y = add(&db, 4, &[b"x.jpg/y.jpg"], &[]);
        let m = trash(&db, &[y]).unwrap();
        assert_eq!(m.done, [y], "{:?}", m.failed);
        fs::remove_dir(lib.join("x.jpg")).unwrap();
        let order = if first_back { [x, y] } else { [y, x] };
        let first = restore(&db, &[order[0]]).unwrap();
        assert_eq!(first.done, [order[0]], "{first:?}");
        let second = restore(&db, &[order[1]]).unwrap();
        assert_eq!(
            second.done,
            Vec::<i64>::new(),
            "the path is taken: {second:?}"
        );
        assert!(trashed(&db, order[1]));
        let (rel, bytes) = if first_back {
            ("x.jpg/y.jpg", b"y")
        } else {
            ("x.jpg", b"x")
        };
        assert_eq!(fs::read(binned(&lib, order[1], rel)).unwrap(), bytes);
        let (rel, bytes) = if first_back {
            ("x.jpg", b"x")
        } else {
            ("x.jpg/y.jpg", b"y")
        };
        assert_eq!(fs::read(lib.join(rel)).unwrap(), bytes);
    }
}

/// The regular files below `dir`, with no symlink follow.
fn files_below(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |d| {
        d.map(|e| {
            let e = e.unwrap();
            match e.file_type().unwrap() {
                t if t.is_dir() => files_below(&e.path()),
                t if t.is_file() => 1,
                _ => 0,
            }
        })
        .sum()
    })
}

/// An error at the removal of the old name after the link: the new name in the trash goes again, so no file is at
/// both names, and the files that moved go back. The removal fails because the folder of the sidecar is read-only.
/// Control: after the folder is writable again, the trash moves the item.
#[test]
fn an_error_after_the_link_leaves_one_name() {
    use std::os::unix::fs::PermissionsExt;
    let lib = library("after-link");
    let db = open(&lib);
    put(&lib, "d1/a.jpg", b"photo");
    put(&lib, "d2/a.xmp", b"side");
    let a = add(&db, 1, &[b"d1/a.jpg"], &[b"d2/a.xmp"]);
    let ro = |mode| fs::set_permissions(lib.join("d2"), fs::Permissions::from_mode(mode)).unwrap();
    ro(0o555);
    assert!(
        fs::write(lib.join("d2/probe"), b"").is_err(),
        "control: the folder must be read-only for this process"
    );
    let m = trash(&db, &[a]);
    ro(0o755);
    let m = m.unwrap();
    assert_eq!(m.done, Vec::<i64>::new());
    assert!(m.failed[0].1.contains("the old name"), "{m:?}");
    assert!(!trashed(&db, a));
    assert_eq!(fs::read(lib.join("d1/a.jpg")).unwrap(), b"photo");
    assert_eq!(fs::read(lib.join("d2/a.xmp")).unwrap(), b"side");
    assert_eq!(fs::metadata(lib.join("d2/a.xmp")).unwrap().nlink(), 1);
    assert_eq!(files_below(&lib.join(".vernicia/trash")), 0);
    assert_eq!(trash(&db, &[a]).unwrap().done, [a], "control");
    assert_eq!(files_below(&lib.join(".vernicia/trash")), 2);
}

/// The start recovery: an item with `trashed_at`, one file in the trash and one file at its path (a trash that stopped
/// after its first move) gets its files back and leaves the trash. An item with each file in the trash and a new file
/// of another program at its old path does not change: the new file stays. An item with one file in the trash and one
/// file at neither name stays in the trash too. A second recovery changes nothing. Control: an item out of the trash
/// stays.
#[test]
fn the_recovery_undoes_a_stopped_trash() {
    let lib = library("finish");
    let db = open(&lib);
    put(&lib, "d/a.jpg", b"photo");
    put(&lib, "d/a.xmp", b"side");
    put(&lib, "d/b.jpg", b"done");
    put(&lib, "d/c.jpg", b"stays");
    put(&lib, "d/e.jpg", b"no sidecar");
    let a = add(&db, 1, &[b"d/a.jpg"], &[b"d/a.xmp"]);
    let b = add(&db, 2, &[b"d/b.jpg"], &[]);
    let c = add(&db, 3, &[b"d/c.jpg"], &[]);
    let e = add(&db, 4, &[b"d/e.jpg"], &[b"d/e.xmp"]);
    assert_eq!(trash(&db, &[a, b, e]).unwrap().done, [a, b, e]);
    put(&lib, "d/b.jpg", b"new file");
    fs::rename(binned(&lib, a, "d/a.xmp"), lib.join("d/a.xmp")).unwrap();
    let m = finish_trash(&db).unwrap();
    assert_eq!(
        m,
        Moved {
            done: vec![a],
            failed: vec![]
        }
    );
    assert_eq!(fs::read(lib.join("d/a.jpg")).unwrap(), b"photo");
    assert_eq!(fs::read(lib.join("d/a.xmp")).unwrap(), b"side");
    assert_eq!(files_below(&lib.join(format!(".vernicia/trash/{a}"))), 0);
    assert_eq!(fs::read(binned(&lib, b, "d/b.jpg")).unwrap(), b"done");
    assert_eq!(fs::read(lib.join("d/b.jpg")).unwrap(), b"new file");
    assert_eq!(fs::read(binned(&lib, e, "d/e.jpg")).unwrap(), b"no sidecar");
    assert!(!trashed(&db, a) && trashed(&db, b) && trashed(&db, e));
    assert_eq!(finish_trash(&db).unwrap(), Moved::default());
    assert!(!trashed(&db, c), "control");
    assert_eq!(fs::read(lib.join("d/c.jpg")).unwrap(), b"stays");
}

/// B7: another program gives the versions of two live items to an item in the trash. The recovery moves no live file:
/// the item gets its own file back and leaves the trash. With a new file at the path of the trashed file, the recovery
/// fails for the item: each file stays where it is, and the mark stays. A restore of the user then moves no live file
/// to the trash either. Control: before the change of the rows, the item has its file in the trash.
#[test]
fn a_crafted_version_moves_no_live_file() {
    for taken in [false, true] {
        let lib = library(&format!("crafted-version-{taken}"));
        let db = open(&lib);
        for (rel, bytes) in [
            ("t/old.jpg", b"OLD"),
            ("live/0.jpg", b"LV0"),
            ("live/1.jpg", b"LV1"),
        ] {
            put(&lib, rel, bytes);
        }
        let t = add(&db, 1, &[b"t/old.jpg"], &[]);
        add(&db, 2, &[b"live/0.jpg"], &[]);
        add(&db, 3, &[b"live/1.jpg"], &[]);
        assert_eq!(trash(&db, &[t]).unwrap().done, [t]);
        assert_eq!(
            fs::read(binned(&lib, t, "t/old.jpg")).unwrap(),
            b"OLD",
            "control"
        );
        // The live files come before the file in the trash in the list of the item.
        write(&db, move |c| {
            c.execute("UPDATE version SET seq = 100 WHERE item_id = ?1", [t])
                .unwrap();
            c.execute(
                "UPDATE version SET seq = file_id, item_id = ?1 WHERE item_id != ?1",
                [t],
            )
            .unwrap();
        });
        if taken {
            put(&lib, "t/old.jpg", b"NEW");
        }
        drop(db);
        let db = open(&lib);
        let live = || {
            for (n, want) in [b"LV0", b"LV1"].iter().enumerate() {
                let rel = format!("live/{n}.jpg");
                assert_eq!(
                    fs::read(lib.join(&rel)).ok().as_deref(),
                    Some(&want[..]),
                    "{taken} {rel}"
                );
            }
        };
        let m = finish_trash(&db).unwrap();
        live();
        assert_eq!(trashed(&db, t), taken);
        if !taken {
            assert_eq!(m.done, [t]);
            assert_eq!(fs::read(lib.join("t/old.jpg")).unwrap(), b"OLD");
            assert_eq!(files_below(&lib.join(".vernicia/trash")), 0);
            continue;
        }
        for m in [m, finish_trash(&db).unwrap(), restore(&db, &[t]).unwrap()] {
            assert_eq!((m.done.len(), m.failed[0].0), (0, t), "{m:?}");
            assert!(m.failed[0].1.contains("another file"), "{m:?}");
            live();
            assert_eq!(fs::read(lib.join("t/old.jpg")).unwrap(), b"NEW");
            assert_eq!(fs::read(binned(&lib, t, "t/old.jpg")).unwrap(), b"OLD");
            assert!(trashed(&db, t));
        }
    }
}

/// The start recovery of an item with two files in the trash and one at its path, when another file has the path of the
/// second file. The other file does not change, the file that moved is in the trash again, the mark stays, and the item
/// is in `failed`. Control: without the other file, the next recovery gives each file back.
#[test]
fn an_undo_that_fails_puts_its_files_back() {
    let lib = library("undo-fails");
    let db = open(&lib);
    for (rel, bytes) in [
        ("d/1.jpg", b"one"),
        ("d/2.jpg", b"two"),
        ("d/3.jpg", b"thr"),
    ] {
        put(&lib, rel, bytes);
    }
    let a = add(&db, 1, &[b"d/1.jpg", b"d/2.jpg", b"d/3.jpg"], &[]);
    assert_eq!(trash(&db, &[a]).unwrap().done, [a]);
    fs::rename(binned(&lib, a, "d/3.jpg"), lib.join("d/3.jpg")).unwrap();
    put(&lib, "d/2.jpg", b"OTHER");
    let other = file(&lib.join("d/2.jpg"));
    for _ in 0..2 {
        let m = finish_trash(&db).unwrap();
        assert_eq!((m.done.len(), m.failed.len()), (0, 1), "{m:?}");
        assert_eq!(m.failed[0].0, a);
        assert!(m.failed[0].1.contains("d/2.jpg: another file"), "{m:?}");
        assert!(trashed(&db, a));
        assert_eq!(file(&lib.join("d/2.jpg")), other);
        assert_eq!(fs::read(binned(&lib, a, "d/1.jpg")).unwrap(), b"one");
        assert!(!lib.join("d/1.jpg").exists());
        assert_eq!(fs::read(binned(&lib, a, "d/2.jpg")).unwrap(), b"two");
        assert_eq!(fs::read(lib.join("d/3.jpg")).unwrap(), b"thr");
    }
    fs::remove_file(lib.join("d/2.jpg")).unwrap();
    drop(db);
    let db = open(&lib);
    assert_eq!(finish_trash(&db).unwrap().done, [a], "control");
    for (rel, bytes) in [
        ("d/1.jpg", b"one"),
        ("d/2.jpg", b"two"),
        ("d/3.jpg", b"thr"),
    ] {
        assert_eq!(fs::read(lib.join(rel)).unwrap(), bytes);
    }
    assert_eq!(files_below(&lib.join(".vernicia/trash")), 0);
    assert_eq!(grid(&db), [a]);
}

/// The start recovery when it cannot read a folder: an error is not "no file". The item is in `failed`, its mark stays,
/// and no file moves. This holds for the folder of the item in the trash and for the library folder of a file. Control:
/// with the folder readable again, the recovery gives no failure.
#[test]
fn an_unreadable_folder_keeps_the_mark() {
    use std::os::unix::fs::PermissionsExt;
    for in_trash in [true, false] {
        let lib = library(&format!("unreadable-{in_trash}"));
        let db = open(&lib);
        put(&lib, "d/a.jpg", b"photo");
        put(&lib, "s/a.xmp", b"side");
        let a = add(&db, 1, &[b"d/a.jpg"], &[b"s/a.xmp"]);
        assert_eq!(trash(&db, &[a]).unwrap().done, [a]);
        let closed = if in_trash {
            lib.join(format!(".vernicia/trash/{a}"))
        } else {
            fs::rename(binned(&lib, a, "s/a.xmp"), lib.join("s/a.xmp")).unwrap();
            lib.join("s")
        };
        let mode = |m| fs::set_permissions(&closed, fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        let readable = fs::read_dir(&closed).is_ok();
        let m = finish_trash(&db);
        mode(0o700);
        assert!(
            !readable,
            "control: the folder must be closed for this process"
        );
        let m = m.unwrap();
        assert!(trashed(&db, a), "{m:?}");
        assert_eq!((m.done.len(), m.failed.len()), (0, 1), "{m:?}");
        assert_eq!(m.failed[0].0, a);
        assert_eq!(fs::read(binned(&lib, a, "d/a.jpg")).unwrap(), b"photo");
        assert!(!lib.join("d/a.jpg").exists());
        let m = finish_trash(&db).unwrap();
        assert!(m.failed.is_empty(), "control: {m:?}");
        assert_eq!(trashed(&db, a), in_trash);
    }
}

/// The names below `dir`, sorted. An absent folder has none.
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir).map_or(Vec::new(), |d| {
        d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    });
    v.sort();
    v
}

/// B7: another program sets `trashed_at` of live items. Their files are at their paths, and none is in the trash
/// folder. The recovery clears the marks and moves nothing: each file stays, no folder is made, and the items are in
/// the grid again. Control: an item with one of its two files in the trash folder gets it back in the same call.
#[test]
fn a_crafted_mark_moves_no_file() {
    let lib = library("crafted-mark");
    let db = open(&lib);
    let live: Vec<i64> = (0..3)
        .map(|n| {
            let rel = format!("live/{n}.jpg");
            put(&lib, &rel, b"LIVE");
            add(&db, n, &[rel.as_bytes()], &[])
        })
        .collect();
    put(&lib, "d/x.jpg", b"x");
    put(&lib, "d/x.xmp", b"side");
    let x = add(&db, 9, &[b"d/x.jpg"], &[b"d/x.xmp"]);
    assert_eq!(trash(&db, &[x]).unwrap().done, [x]);
    fs::rename(binned(&lib, x, "d/x.xmp"), lib.join("d/x.xmp")).unwrap();
    let ids = live.clone();
    write(&db, move |c| {
        for id in ids {
            c.execute("UPDATE item SET trashed_at = 5 WHERE id = ?1", [id])
                .unwrap();
        }
    });
    assert!(grid(&db).is_empty(), "control: the marks hide the items");
    let m = finish_trash(&db).unwrap();
    assert_eq!(
        m,
        Moved {
            done: vec![x],
            failed: vec![]
        }
    );
    for (n, id) in live.iter().enumerate() {
        assert_eq!(
            fs::read(lib.join(format!("live/{n}.jpg"))).unwrap(),
            b"LIVE"
        );
        assert!(!trashed(&db, *id));
    }
    assert_eq!(names(&lib.join(".vernicia/trash")), [x.to_string()]);
    let mut want = live.clone();
    want.push(x);
    want.reverse();
    assert_eq!(grid(&db), want);
    assert_eq!(fs::read(lib.join("d/x.jpg")).unwrap(), b"x", "control");
    assert_eq!(fs::read(lib.join("d/x.xmp")).unwrap(), b"side", "control");
}

/// The recovery converges: items with `trashed_at` whose files are at no path (rows only) lose the mark, and the call
/// makes no folder. The second call does nothing. Control: the rows are there and marked before the call.
#[test]
fn the_recovery_makes_no_folder_and_converges() {
    let lib = library("converge");
    let db = open(&lib);
    let n = write(&db, |c| {
        let tx = c.transaction().unwrap();
        for i in 0..500i64 {
            tx.execute(
                "INSERT INTO item (kind, capture_ts, date_known, day, trashed_at) VALUES ('photo', ?1, 1, 0, 5)",
                [i],
            )
            .unwrap();
            let item = tx.last_insert_rowid();
            let mut sha = [0u8; 32];
            sha[..8].copy_from_slice(&i.to_le_bytes());
            tx.execute(
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, 'f', 1, 0, ?2, 'jpeg')",
                rusqlite::params![format!("p/{i}.jpg").into_bytes(), sha],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, 0, ?2, 0)",
                [item, tx.last_insert_rowid()],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        marked(c)
    });
    assert_eq!(n, 500, "control");
    assert!(grid(&db).is_empty(), "control");
    assert_eq!(finish_trash(&db).unwrap(), Moved::default());
    assert_eq!(grid(&db).len(), 500);
    assert_eq!(names(&lib.join(".vernicia/trash")), Vec::<String>::new());
    assert_eq!(finish_trash(&db).unwrap(), Moved::default());
}

fn marked(c: &Connection) -> i64 {
    c.query_row(
        "SELECT count(*) FROM item WHERE trashed_at IS NOT NULL",
        [],
        |r| r.get(0),
    )
    .unwrap()
}

/// LIB-012: a holder of the lock of `.vernicia/trash` (here a second open of the folder, as a second process or a
/// running restore has) stops the recovery and refuses a trash and a restore. The recovery moves nothing, and the
/// trash and the restore end within a bound. Control: after the holder lets go, the recovery gives the item back.
#[test]
fn a_held_trash_lock_stops_the_recovery() {
    let lib = library("lock");
    let db = open(&lib);
    put(&lib, "d/a.jpg", b"photo");
    put(&lib, "d/a.xmp", b"side");
    let a = add(&db, 1, &[b"d/a.jpg"], &[b"d/a.xmp"]);
    assert_eq!(trash(&db, &[a]).unwrap().done, [a]);
    // A restore of another holder is under way: one file is back at its path.
    fs::rename(binned(&lib, a, "d/a.jpg"), lib.join("d/a.jpg")).unwrap();
    let holder = fs::File::open(lib.join(".vernicia/trash")).unwrap();
    holder.lock().unwrap();
    let t = std::time::Instant::now();
    assert_eq!(finish_trash(&db).unwrap(), Moved::default());
    assert!(lib.join("d/a.jpg").is_file(), "the recovery moved a file");
    for e in [
        trash(&db, &[a]).unwrap_err(),
        restore(&db, &[a]).unwrap_err(),
    ] {
        assert!(e.to_string().contains("Try again"), "{e}");
    }
    assert!(
        t.elapsed() < std::time::Duration::from_secs(10),
        "{:?}",
        t.elapsed()
    );
    assert!(lib.join("d/a.jpg").is_file() && binned(&lib, a, "d/a.xmp").is_file());
    drop(holder);
    assert_eq!(finish_trash(&db).unwrap().done, [a], "control");
    assert_eq!(fs::read(lib.join("d/a.jpg")).unwrap(), b"photo");
    assert_eq!(fs::read(lib.join("d/a.xmp")).unwrap(), b"side");
    assert!(!trashed(&db, a));
}

/// B7: orphan sidecar rows with paths of 16 MiB. The open finds them in one scan, and the trash, the restore and the
/// recovery refuse the library with a clear message, fast. Without the scan, the shared-path check of an item with
/// 1,000 files does an index search through the long keys for each file, and each search loads them (a mutation
/// control: with the scan off, the trash below took far more than the bound). The rest of the library still opens
/// and reads.
#[test]
fn long_paths_in_the_rows_refuse_the_trash() {
    const BIG: i64 = 16 << 20;
    let lib = library("long-rows");
    let db = open(&lib);
    let a = write(&db, |c| {
        let tx = c.transaction().unwrap();
        tx.execute(
            "INSERT INTO item (kind, capture_ts, date_known, day) VALUES ('photo', 1, 1, 0)",
            [],
        )
        .unwrap();
        let a = tx.last_insert_rowid();
        for i in 0..1000i64 {
            let mut sha = [0u8; 32];
            sha[..8].copy_from_slice(&i.to_le_bytes());
            tx.execute(
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, 'f', 1, 0, ?2, 'jpeg')",
                rusqlite::params![format!("q/{i}.jpg").into_bytes(), sha],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, ?2, ?3, 0)",
                [a, i, tx.last_insert_rowid()],
            )
            .unwrap();
        }
        for k in ["a", "q", "z"] {
            tx.execute(
                "INSERT INTO sidecar (file_id, rel_path) VALUES (NULL, CAST(CAST(?1 AS BLOB) || zeroblob(?2) AS BLOB))",
                rusqlite::params![format!("{k}/~"), BIG],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        a
    });
    assert!(!db.long_paths(), "control: the open came before the rows");
    drop(db);
    let bound = std::time::Duration::from_secs(2);
    let t = std::time::Instant::now();
    let db = open(&lib);
    assert!(t.elapsed() < bound, "the open: {:?}", t.elapsed());
    assert!(db.long_paths());
    let want = "a file path longer than 4096 bytes";
    // The arguments run in order: the clock starts before the call.
    let check = |name: &str, t: std::time::Instant, r: Result<Moved, vernicia_core::db::Error>| {
        assert!(t.elapsed() < bound, "{name}: {:?}", t.elapsed());
        let e = r.unwrap_err();
        assert!(e.to_string().contains(want), "{name}: {e}");
    };
    check("trash", std::time::Instant::now(), trash(&db, &[a]));
    check("restore", std::time::Instant::now(), restore(&db, &[a]));
    check("finish_trash", std::time::Instant::now(), finish_trash(&db));
    assert!(!trashed(&db, a));
    assert_eq!(grid(&db), [a]);
}
