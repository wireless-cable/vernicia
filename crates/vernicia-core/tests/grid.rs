//! The grid queries (VIEW-001, VIEW-003, LIB-046) on a private library below the build output.

use std::fs;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, params};
use vernicia_core::db::Db;
use vernicia_core::grid::{self, Entry};

fn library(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("grid-{name}"));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn open(lib: &Path) -> Db {
    Db::open_at(
        lib,
        &PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("grid-state"),
    )
    .unwrap()
}

fn write<R: Send + 'static>(db: &Db, f: impl FnOnce(&mut Connection) -> R + Send + 'static) -> R {
    db.writer().call(f).recv().expect("writer job")
}

/// An item with an original file at `path`. Returns its id.
fn add(c: &Connection, path: &[u8], ts: i64) -> i64 {
    c.execute(
        "INSERT INTO item (kind, capture_ts, date_known, day) VALUES ('photo', ?1, 1, ?2)",
        params![ts, ts.div_euclid(86_400)],
    )
    .unwrap();
    let item = c.last_insert_rowid();
    c.execute(
        "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, 'n', 7, 9, ?2, 'jpeg')",
        params![path, [item as u8; 32]],
    )
    .unwrap();
    c.execute(
        "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, 0, ?2, 0)",
        [item, c.last_insert_rowid()],
    )
    .unwrap();
    item
}

/// One more version of `item` with the file `path`.
fn add_version(c: &Connection, item: i64, path: &[u8]) {
    c.execute(
        "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, 'v', 1, 0, ?2, 'jpeg')",
        params![path, [0xee_u8; 32]],
    )
    .unwrap();
    c.execute(
        "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, (SELECT max(seq) + 1 FROM version WHERE item_id = ?1), ?2, 0)",
        [item, c.last_insert_rowid()],
    )
    .unwrap();
}

/// VIEW-001: newest first, then by id. A trashed item, a hidden item and the frames of a burst that are not its
/// cover are not in the grid. The cover is (LIB-046).
#[test]
fn entries_are_newest_first_with_the_burst_cover_only() {
    let lib = library("order");
    let db = open(&lib);
    let ids = write(&db, |c| {
        let old = add(c, b"a.jpg", 100);
        let new = add(c, b"b.jpg", 300);
        let same1 = add(c, b"c.jpg", 200);
        let same2 = add(c, b"d.jpg", 200);
        let trashed = add(c, b"e.jpg", 400);
        let hidden = add(c, b"f.jpg", 500);
        c.execute("UPDATE item SET trashed_at = 1 WHERE id = ?1", [trashed])
            .unwrap();
        c.execute("UPDATE item SET hidden = 1 WHERE id = ?1", [hidden])
            .unwrap();
        let cover = add(c, b"g1.jpg", 250);
        let f2 = add(c, b"g2.jpg", 251);
        let f3 = add(c, b"g3.jpg", 252);
        c.execute("INSERT INTO burst (cover_id) VALUES (?1)", [cover])
            .unwrap();
        let set = c.last_insert_rowid();
        c.execute(
            "UPDATE item SET burst_id = ?1 WHERE id IN (?2, ?3, ?4)",
            [set, cover, f2, f3],
        )
        .unwrap();
        vec![new, cover, same1, same2, old]
    });
    let r = db.reader().unwrap();
    let got = grid::entries(&r).unwrap();
    assert_eq!(got.iter().map(|e| e.id).collect::<Vec<_>>(), ids);
    assert_eq!(
        got[0],
        Entry {
            id: ids[0],
            capture_ts: 300
        }
    );
    assert_eq!(
        Entry {
            id: 1,
            capture_ts: -1
        }
        .day(),
        -1
    );
    assert_eq!(
        Entry {
            id: 1,
            capture_ts: 86_400
        }
        .day(),
        1
    );
}

/// VIEW-017: the new pictures are the cells of the grid with the orange dot, in the grid order. The cover stands for its burst.
#[test]
fn the_new_pictures_are_the_cells_with_the_orange_dot() {
    let lib = library("unseen");
    let db = open(&lib);
    write(&db, |c| {
        for (i, ts) in [100, 300, 200, 200, 400, 500, 250, 251].iter().enumerate() {
            add(c, format!("{i}.jpg").as_bytes(), *ts);
        }
        let set = |sql: &str| c.execute_batch(sql).unwrap();
        // 5 is in the trash, 6 is hidden, 7 is the cover of 8, and somebody looked at 2.
        set(
            "UPDATE item SET unseen = 1 WHERE id <> 2; UPDATE item SET trashed_at = 1 WHERE id = 5;",
        );
        set("UPDATE item SET hidden = 1 WHERE id = 6; INSERT INTO burst (cover_id) VALUES (7);");
        set("UPDATE item SET burst_id = 1 WHERE id IN (7, 8);");
    });
    let new = || {
        let r = db.reader().unwrap();
        let all = grid::entries(&r).unwrap();
        let new = grid::unseen(&r).unwrap();
        assert!(new.iter().all(|n| all.contains(n)));
        let ids: Vec<i64> = new.iter().map(|e| e.id).collect();
        let dots = grid::rows(&r, &all.iter().map(|e| e.id).collect::<Vec<_>>()).unwrap();
        let dots = dots.iter().filter(|r| r.unseen).map(|r| r.id);
        assert_eq!(ids, dots.collect::<Vec<_>>());
        ids
    };
    assert_eq!(new(), [7, 3, 4, 1]);
    write(&db, |c| grid::look(c, &[(7, None), (3, None)]).unwrap());
    assert_eq!(new(), [4, 1]);
}

/// The grid order reads the partial index `item_grid` alone, with no table row: the list of 500,000 items needs no
/// full table read. Control: the same query without the burst condition cannot use the index.
#[test]
fn entries_read_the_grid_index_only() {
    let lib = library("plan");
    let db = open(&lib);
    let r = db.reader().unwrap();
    let plan = |sql: &str| -> String {
        let mut s = r.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        s.query_map([], |row| row.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
            .join("; ")
    };
    let p = plan(grid::ENTRIES_SQL);
    assert!(p.contains("COVERING INDEX item_grid"), "{p}");
    assert!(!p.contains("TEMP B-TREE"), "{p}");
    let control = plan(
        "SELECT id, capture_ts FROM item WHERE trashed_at IS NULL AND hidden = 0 ORDER BY capture_ts DESC, id",
    );
    assert!(!control.contains("item_grid"), "{control}");
}

/// VIEW-003 and LIB-046: the version count and the frame count of the set. The row follows the order of the ids,
/// and an id with no item is left out.
#[test]
fn rows_have_the_marks_and_the_file() {
    let lib = library("rows");
    let db = open(&lib);
    let (plain, stacked, cover, f2, pair, alone) = write(&db, |c| {
        let plain = add(c, b"2024/05/01/a.jpg", 100);
        let stacked = add(c, b"2024/05/01/b.jpg", 101);
        add_version(c, stacked, b"2024/05/01/b_modified.jpg");
        let cover = add(c, b"2024/05/01/c1.jpg", 102);
        let f2 = add(c, b"2024/05/01/c2.jpg", 103);
        let f3 = add(c, b"2024/05/01/c3.jpg", 104);
        c.execute("INSERT INTO burst (cover_id) VALUES (?1)", [cover])
            .unwrap();
        let set = c.last_insert_rowid();
        c.execute(
            "UPDATE item SET burst_id = ?1 WHERE id IN (?2, ?3, ?4)",
            [set, cover, f2, f3],
        )
        .unwrap();
        c.execute("UPDATE item SET unseen = 1 WHERE id = ?1", [cover])
            .unwrap();
        c.execute("UPDATE item SET changed = 1 WHERE id = ?1", [stacked])
            .unwrap();
        // A pair of a RAW file and a JPEG with an edited version, and a RAW file alone.
        let pair = add(c, b"2024/05/01/d.jpg", 105);
        add_version(c, pair, b"2024/05/01/d.dng");
        add_version(c, pair, b"2024/05/01/d_modified.jpg");
        let alone = add(c, b"2024/05/01/e.dng", 106);
        c.execute(
            "UPDATE file SET format = 'raw' WHERE rel_path LIKE '%.dng'",
            [],
        )
        .unwrap();
        (plain, stacked, cover, f2, pair, alone)
    });
    let r = db.reader().unwrap();
    let raws = grid::rows(&r, &[plain, stacked, pair, alone]).unwrap();
    let raws: Vec<_> = raws.iter().map(|r| (r.versions, r.raw)).collect();
    assert_eq!(raws, [(1, false), (2, false), (2, true), (0, true)]);
    let rows = grid::rows(&r, &[cover, 999_999, stacked, plain]).unwrap();
    assert_eq!(
        rows.iter().map(|r| r.id).collect::<Vec<_>>(),
        [cover, stacked, plain]
    );
    assert_eq!((rows[0].versions, rows[0].frames), (1, 3));
    assert_eq!((rows[1].versions, rows[1].frames), (2, 0));
    assert_eq!((rows[2].versions, rows[2].frames), (1, 0));
    let dots: Vec<_> = rows.iter().map(|r| (r.unseen, r.changed)).collect();
    assert_eq!(dots, [(true, false), (false, true), (false, false)]);
    let f = rows[2].file.as_ref().unwrap();
    assert_eq!(f.rel_path, Path::new("2024/05/01/a.jpg"));
    assert_eq!((f.size, f.mtime_ns, f.sha256), (7, 9, [plain as u8; 32]));
    assert!(!rows[2].video);
    // A frame in the trash leaves the count.
    write(&db, move |c| {
        c.execute("UPDATE item SET trashed_at = 1 WHERE id = ?1", [f2])
    })
    .unwrap();
    assert_eq!(grid::rows(&r, &[cover]).unwrap()[0].frames, 2);
}

/// B7: a path from the database that is absolute, goes up, goes into `.vernicia` or is longer than 4096 bytes gives
/// no file. The thumbnail request never gets it. Control: a plain relative path gives its file.
#[test]
fn hostile_paths_give_no_file() {
    let lib = library("paths");
    let db = open(&lib);
    let long = vec![b'a'; 4097];
    let ids = write(&db, move |c| {
        [
            &b"/etc/passwd"[..],
            b"../x.jpg",
            b"2024/../../x.jpg",
            b".vernicia/vernicia.db",
            b"a//b.jpg",
            &long,
            b"2024/05/01/ok.jpg",
        ]
        .iter()
        .enumerate()
        .map(|(i, p)| add(c, p, i as i64))
        .collect::<Vec<_>>()
    });
    let r = db.reader().unwrap();
    let rows = grid::rows(&r, &ids).unwrap();
    let files: Vec<_> = rows.iter().map(|r| r.file.is_some()).collect();
    assert_eq!(files, [false, false, false, false, false, false, true]);
}

/// VIEW-022: the details of an item: the camera, the exposure, the size, the position and each version. A hostile
/// path gives no file (B7). Control: an id with no item gives `None`.
#[test]
fn details_of_an_item() {
    let lib = library("details");
    let db = open(&lib);
    let (id, bad) = write(&db, |c| {
        let id = add(c, b"2024/a.jpg", 19_860 * 86_400);
        add_version(c, id, b"2024/a_edit.jpg");
        c.execute(
            "INSERT INTO camera (make, model) VALUES ('Samsung', 'SM-S918B')",
            [],
        )
        .unwrap();
        c.execute(
            "UPDATE item SET camera_id = ?1, exposure_time = 0.004, f_number = 1.8, iso = 100, \
             focal_length = 6.3, width = 4000, height = 3000, lat = 25.0, lon = 121.5 WHERE id = ?2",
            [c.last_insert_rowid(), id],
        )
        .unwrap();
        (id, add(c, b"../x.jpg", 0))
    });
    let r = db.reader().unwrap();
    let d = vernicia_core::item::details(&r, id).unwrap().unwrap();
    assert_eq!(d.camera.as_deref(), Some("Samsung SM-S918B"));
    assert_eq!(d.lens, None);
    assert_eq!(
        (d.exposure_time, d.f_number, d.iso),
        (Some(0.004), Some(1.8), Some(100))
    );
    assert_eq!(
        (d.width, d.height, d.bytes),
        (Some(4000), Some(3000), Some(7))
    );
    assert_eq!(d.position, Some((25.0, 121.5)));
    assert_eq!(d.file.unwrap().rel_path, Path::new("2024/a.jpg"));
    let v: Vec<_> = d
        .versions
        .iter()
        .map(|v| (v.seq, v.name.as_str()))
        .collect();
    assert_eq!(v, [(0, "n"), (1, "v")]);
    assert!(
        vernicia_core::item::details(&r, bad)
            .unwrap()
            .unwrap()
            .file
            .is_none()
    );
    assert!(vernicia_core::item::details(&r, 999_999).unwrap().is_none());
}

/// B7: each text length is in bytes, also after a NUL. A kind of any length is no video. Each number outside
/// the range of the probe check gives `None`. Control: the values in range load.
#[test]
fn details_refuse_long_texts_and_numbers_out_of_range() {
    let lib = library("details-bounds");
    let db = open(&lib);
    let (good, bad) = write(&db, |c| {
        let good = add(c, b"a.jpg", 19_860 * 86_400);
        c.execute(
            "UPDATE item SET kind = 'video', exposure_time = 0.004, f_number = 1.8, iso = 100, \
             focal_length = 6.3, lat = 25.0, lon = 121.5, width = 4000, height = 3000 WHERE id = ?1",
            [good],
        )
        .unwrap();
        let bad = add(c, b"b.jpg", vernicia_proto::MAX_CAPTURE_TIME + 1);
        // Another program that writes the database file does not keep the CHECK constraints of the schema.
        c.execute_batch("PRAGMA ignore_check_constraints = ON")
            .unwrap();
        c.execute(
            "UPDATE item SET kind = 'video' || char(0) || 'x', exposure_time = 9999.0, \
             f_number = 0.1, iso = 0, focal_length = 99999.0, lat = 91.0, lon = 0.0, width = -5, \
             height = 4294967296 WHERE id = ?1",
            [bad],
        )
        .unwrap();
        c.execute(
            "UPDATE file SET size = -1 WHERE id = (SELECT file_id FROM version WHERE item_id = ?1)",
            [bad],
        )
        .unwrap();
        c.execute(
            "UPDATE file SET name = 'a' || char(0) || ?1 \
             WHERE id = (SELECT file_id FROM version WHERE item_id = ?2)",
            params!["x".repeat(2000), bad],
        )
        .unwrap();
        (good, bad)
    });
    let r = db.reader().unwrap();
    let d = vernicia_core::item::details(&r, bad).unwrap().unwrap();
    assert_eq!(d.name, "", "a name of more than 1024 bytes after a NUL");
    assert!(!d.video);
    assert_eq!(d.capture_ts, None);
    assert_eq!(
        (
            d.exposure_time,
            d.f_number,
            d.iso,
            d.focal_length,
            d.position
        ),
        (None, None, None, None, None)
    );
    assert_eq!((d.width, d.height, d.bytes), (None, None, None));
    let d = vernicia_core::item::details(&r, good).unwrap().unwrap();
    assert_eq!(
        (d.width, d.height, d.bytes),
        (Some(4000), Some(3000), Some(7))
    );
    assert_eq!(d.name, "n");
    assert!(d.video);
    assert_eq!(d.capture_ts, Some(19_860 * 86_400));
    assert_eq!(
        (
            d.exposure_time,
            d.f_number,
            d.iso,
            d.focal_length,
            d.position
        ),
        (
            Some(0.004),
            Some(1.8),
            Some(100),
            Some(6.3),
            Some((25.0, 121.5))
        )
    );
}

/// B7: `item::open` opens a file of the database below the library folder only when it is the same regular file. A
/// changed size or modification time, a symlinked folder or last name, a path with `..` and a FIFO give `Unsafe`. A
/// missing file gives `Io`. The symlinked names and the `..` paths have the size and the time of the file that they
/// name, so only the path rule refuses them: an open that follows the path refuses none of them. Control: the good
/// file opens and reads.
#[test]
fn item_open_refuses_each_unsafe_file() {
    use std::io::Read;
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    use vernicia_core::db::Kind;
    use vernicia_core::grid::FileRef;
    use vernicia_core::item::{location, open as open_item};
    let lib = library("item-open");
    fs::create_dir(lib.join("real")).unwrap();
    fs::write(lib.join("real/a.jpg"), b"photo").unwrap();
    let outside = lib.with_file_name("grid-item-open-outside.jpg");
    fs::write(&outside, b"outside").unwrap();
    std::os::unix::fs::symlink("real", lib.join("link")).unwrap();
    std::os::unix::fs::symlink("real/a.jpg", lib.join("s.jpg")).unwrap();
    let fifo = std::process::Command::new("mkfifo")
        .arg(lib.join("p.jpg"))
        .status()
        .unwrap();
    assert!(fifo.success());
    let m = fs::metadata(lib.join("real/a.jpg")).unwrap();
    let mtime_ns = m.mtime() * 1_000_000_000 + m.mtime_nsec();
    let file = |rel: &str| FileRef {
        rel_path: rel.into(),
        sha256: [0; 32],
        size: 5,
        mtime_ns,
    };
    // The size and the time of `path` after each symlink.
    let like = |rel: &str, path: &Path| {
        let m = fs::metadata(path).unwrap();
        FileRef {
            rel_path: rel.into(),
            sha256: [0; 32],
            size: m.size(),
            mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        }
    };
    let root = fs::File::open(&lib).unwrap();
    let kind = |f: FileRef| open_item(root.as_fd(), &f).map(drop).unwrap_err().kind;
    let mut text = String::new();
    open_item(root.as_fd(), &file("real/a.jpg"))
        .expect("the good file")
        .read_to_string(&mut text)
        .unwrap();
    assert_eq!(text, "photo");
    let cases = [
        (
            "size",
            FileRef {
                size: 6,
                ..file("real/a.jpg")
            },
        ),
        (
            "mtime",
            FileRef {
                mtime_ns: mtime_ns + 1,
                ..file("real/a.jpg")
            },
        ),
        ("symlinked folder", file("link/a.jpg")),
        ("symlinked last name", file("s.jpg")),
        ("..", like("../grid-item-open-outside.jpg", &outside)),
        ("folder and ..", file("real/../real/a.jpg")),
        ("FIFO", like("p.jpg", &lib.join("p.jpg"))),
    ];
    let wrong: Vec<_> = cases
        .into_iter()
        .filter(|(_, f)| {
            open_item(root.as_fd(), f).map(drop).map_err(|e| e.kind) != Err(Kind::Unsafe)
        })
        .map(|(what, _)| what)
        .collect();
    assert_eq!(wrong, Vec::<&str>::new(), "not refused");
    assert_eq!(kind(file("real/none.jpg")), Kind::Io, "a missing file");

    // `location` has the same checks of the path, and it follows a library folder with a new name.
    let place = |f: FileRef| location(root.as_fd(), &f).map_err(|e| e.kind);
    let real = lib.canonicalize().unwrap();
    assert_eq!(place(file("real/a.jpg")), Ok(real.join("real/a.jpg")));
    for bad in ["link/a.jpg", "s.jpg", "real/../real/a.jpg"] {
        assert_eq!(place(file(bad)), Err(Kind::Unsafe), "{bad}");
    }
    let out = like("../grid-item-open-outside.jpg", &outside);
    assert_eq!(place(out), Err(Kind::Unsafe));
    assert_eq!(place(file("real/none.jpg")), Err(Kind::Io));
    let moved = library("item-open-moved");
    fs::rename(&lib, &moved).unwrap();
    let moved = moved.canonicalize().unwrap();
    assert_eq!(place(file("real/a.jpg")), Ok(moved.join("real/a.jpg")));
}

/// A file that another program changed after the import has its location. Control: `open` refuses each change. A symlink,
/// a FIFO and a folder in its place have no location.
#[test]
fn a_changed_file_has_its_location() {
    use std::os::fd::AsFd;
    use std::os::unix::fs::MetadataExt;
    use vernicia_core::db::Kind;
    use vernicia_core::grid::FileRef;
    use vernicia_core::item::{location, open as open_item};
    let lib = library("item-changed").canonicalize().unwrap();
    let path = lib.join("a.jpg");
    fs::write(&path, b"photo").unwrap();
    let m = fs::metadata(&path).unwrap();
    let file = FileRef {
        rel_path: "a.jpg".into(),
        sha256: [0; 32],
        size: 5,
        mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
    };
    let root = fs::File::open(&lib).unwrap();
    let opens = || open_item(root.as_fd(), &file).map(drop).map_err(|e| e.kind);
    let place = || location(root.as_fd(), &file).map_err(|e| e.kind);
    let time = |t| {
        let f = fs::File::options().write(true).open(&path).unwrap();
        f.set_modified(t).unwrap();
    };
    let before = m.modified().unwrap();
    assert_eq!((opens(), place()), (Ok(()), Ok(path.clone())));

    time(before + std::time::Duration::from_secs(9));
    assert_eq!((opens(), place()), (Err(Kind::Unsafe), Ok(path.clone())));
    fs::write(&path, b"longer photo").unwrap();
    time(before);
    assert_eq!((opens(), place()), (Err(Kind::Unsafe), Ok(path.clone())));
    let new = lib.join("new.jpg");
    fs::write(&new, b"another photo").unwrap();
    fs::rename(&new, &path).unwrap();
    assert_eq!((opens(), place()), (Err(Kind::Unsafe), Ok(path.clone())));

    let other = lib.join("other.jpg");
    fs::rename(&path, &other).unwrap();
    assert_eq!(place(), Err(Kind::Io), "a missing file");
    std::os::unix::fs::symlink(&other, &path).unwrap();
    assert_eq!(place(), Err(Kind::Unsafe), "a symlink");
    fs::remove_file(&path).unwrap();
    let fifo = std::process::Command::new("mkfifo").arg(&path).status();
    assert!(fifo.unwrap().success());
    assert_eq!(place(), Err(Kind::Unsafe), "a FIFO");
    fs::remove_file(&path).unwrap();
    fs::create_dir(&path).unwrap();
    assert_eq!(place(), Err(Kind::Unsafe), "a folder");
}

/// VIEW-032: a series has its frames in the order of the capture, with no frame of the trash and no hidden one. The versions
/// have no RAW file, and the current one stands for the item. Another version gives its own file. Control: a photo with
/// neither has no set, and a version of another item gives no file.
#[test]
fn the_sets_of_an_item() {
    use vernicia_core::item::{self, Pic};
    let lib = library("sets");
    let db = open(&lib);
    let ids = write(&db, |c| {
        let ids = [500, 300, 400, 100, 200].map(|ts| add(c, format!("{ts}.jpg").as_bytes(), ts));
        c.execute("INSERT INTO burst (cover_id) VALUES (?1)", [ids[0]])
            .unwrap();
        c.execute("UPDATE item SET burst_id = 1 WHERE id < ?1 + 5", [ids[0]])
            .unwrap();
        c.execute("UPDATE item SET trashed_at = 1 WHERE id = ?1", [ids[3]])
            .unwrap();
        c.execute("UPDATE item SET hidden = 1 WHERE id = ?1", [ids[4]])
            .unwrap();
        for path in [&b"edit.jpg"[..], b"raw.dng", b"last.jpg"] {
            add_version(c, ids[0], path);
        }
        c.execute_batch(
            "UPDATE file SET format = 'raw' WHERE rel_path = CAST('raw.dng' AS BLOB); \
             UPDATE item SET width = 4, height = 3; \
             UPDATE item SET current_version_id = (SELECT v.id FROM version v JOIN file f ON f.id = v.file_id \
             WHERE f.rel_path = CAST('edit.jpg' AS BLOB)) WHERE burst_frame = 0 AND burst_id = 1",
        )
        .unwrap();
        let single = add(c, b"single.jpg", 9);
        [ids[0], ids[1], ids[2], single]
    });
    let r = db.reader().unwrap();
    let read = |pic: Pic| {
        let mut d = item::details(&r, pic).unwrap().unwrap();
        item::sets(&r, &mut d).unwrap();
        d
    };
    let path = |f: &Option<grid::FileRef>| f.as_ref().unwrap().rel_path.display().to_string();
    let d = read(ids[0].into());
    let series: Vec<i64> = d.series.iter().map(|p| p.pic.item).collect();
    assert_eq!(series, [ids[1], ids[2], ids[0]]);
    let edits: Vec<_> = d.edits.iter().map(|p| path(&p.file)).collect();
    assert_eq!(edits, ["500.jpg", "edit.jpg", "last.jpg"]);
    assert_eq!(d.edits[1].pic, Pic::from(ids[0]));
    assert_eq!((path(&d.file), d.width), ("edit.jpg".into(), Some(4)));
    let other = read(d.edits[2].pic);
    assert_eq!((path(&other.file), other.width), ("last.jpg".into(), None));
    let single = read(ids[3].into());
    assert!(single.series.is_empty() && single.edits.is_empty());
    let wrong = Pic {
        item: ids[3],
        version: d.edits[2].pic.version,
    };
    assert_eq!(read(wrong).file, None);
}
