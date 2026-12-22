//! `vm::library::open` on real folders below the build output, never the home folder of the user: the saved folder
//! of the settings (LIB-001), the canonical path, the warning for a shared folder and the start of the thumbnails.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use vernicia_core::db::{DIR, FILE};
use vernicia_viewmodel::ErrorMessage;
use vernicia_viewmodel::library::{Env, How, OpenError, Opened, cache_cap, open};

fn root(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("vm-library-{name}"));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(&d).unwrap();
    d.canonicalize().unwrap()
}

fn env(root: &Path) -> Env {
    Env {
        state_home: Some(root.join("state")),
        cache: Some(root.join("cache")),
        cache_cap: cache_cap(1),
    }
}

fn message(e: OpenError) -> ErrorMessage {
    match e {
        OpenError::Message(m) => m,
        OpenError::Lost(l) => panic!("an offer: {}", l.text()),
    }
}

/// A `start` that gives the cache folder and the cap.
fn start(
    db: std::sync::Arc<vernicia_core::db::Db>,
    cache: &Path,
    cap: u64,
) -> Result<(PathBuf, u64), String> {
    drop(db);
    Ok((cache.to_owned(), cap))
}

/// S4: a saved folder without `.vernicia/vernicia.db` does not open and stays unchanged. A missing saved folder
/// gives the message of a missing drive. Control: after a chosen open made the library, the saved folder opens.
#[test]
fn a_saved_folder_opens_only_with_a_library() {
    let r = root("saved");
    let lib = r.join("lib");
    fs::create_dir(&lib).unwrap();
    let e = open(&lib, How::Saved, &env(&r), &|| (), start)
        .err()
        .map(message)
        .expect("no library");
    assert!(e.what.contains("has no vernicia library"), "{e:?}");
    assert!(!lib.join(DIR).exists(), "the saved open made .vernicia");
    let e = open(&r.join("gone"), How::Saved, &env(&r), &|| (), start)
        .err()
        .map(message)
        .expect("no folder");
    assert!(e.what.contains("is not available"), "{e:?}");
    drop(open(&lib, How::Chosen, &env(&r), &|| (), start).unwrap());
    assert!(lib.join(DIR).join(FILE).is_file());
    let o = open(&lib, How::Saved, &env(&r), &|| (), start).unwrap();
    assert_eq!(o.library, (r.join("cache"), 1 << 20));
}

/// S4: the open gives the canonical folder, also through a symlink. `Create` makes the folder.
#[test]
fn the_open_gives_the_canonical_folder() {
    let r = root("canonical");
    let lib = r.join("made/lib");
    let o: Opened<_> = open(&lib, How::Create, &env(&r), &|| (), start).unwrap();
    assert_eq!(o.folder, lib);
    assert!(o.entries.is_empty());
    std::os::unix::fs::symlink(&lib, r.join("link")).unwrap();
    drop(o);
    let o = open(&r.join("link"), How::Saved, &env(&r), &|| (), start).unwrap();
    assert_eq!(o.folder, lib);
}

/// S3: a library folder that other users can write gives a warning for the owner. Control: mode 0755 gives none.
#[test]
fn a_shared_folder_gives_a_warning() {
    let r = root("shared");
    let lib = r.join("lib");
    fs::create_dir(&lib).unwrap();
    let o = open(&lib, How::Chosen, &env(&r), &|| (), start).unwrap();
    assert_eq!(o.warning, None);
    drop(o);
    fs::set_permissions(&lib, fs::Permissions::from_mode(0o777)).unwrap();
    let o = open(&lib, How::Chosen, &env(&r), &|| (), start).unwrap();
    let w = o.warning.expect("a warning");
    assert!(w.what.contains(&lib.display().to_string()), "{w:?}");
}

/// A failed start of the thumbnails and a missing cache folder give a message, and the database closes.
#[test]
fn the_thumbnail_start_errors_have_a_message() {
    let r = root("start");
    let lib = r.join("lib");
    fs::create_dir(&lib).unwrap();
    let e = open(&lib, How::Chosen, &env(&r), &|| (), |_, _, _| {
        Err::<(), _>("no helper".into())
    })
    .err()
    .map(message)
    .unwrap();
    assert!(e.what.contains("no helper"), "{e:?}");
    let no_cache = Env {
        cache: None,
        ..env(&r)
    };
    let e = open(&lib, How::Chosen, &no_cache, &|| (), start)
        .err()
        .unwrap();
    assert!(message(e.clone()).what.contains("no cache folder"), "{e:?}");
}

/// IMP-011: the grid order comes after `start`, so an item that the recovery of an old import records in `start`
/// is in the grid. Control: the same item written before the open is in the grid too.
#[test]
fn the_grid_order_has_the_items_of_the_start() {
    let r = root("order");
    let lib = r.join("lib");
    fs::create_dir(&lib).unwrap();
    let o = open(&lib, How::Chosen, &env(&r), &|| (), |db, _, _| {
        db.writer()
            .call(|c| {
                c.execute(
                    "INSERT INTO item (kind, capture_ts, date_known, day) VALUES ('photo', 86400, 1, 1)",
                    [],
                )
            })
            .recv()
            .unwrap()
            .map_err(|e| e.to_string())
    })
    .unwrap();
    assert_eq!(o.entries.len(), 1);
    drop(o);
    let o = open(&lib, How::Saved, &env(&r), &|| (), start).unwrap();
    assert_eq!(o.entries.len(), 1);
}

/// LIB-048: a lost database gives the offer, and it names the folder and the folder of the trash. The offer comes for
/// the folder of the settings and for a chosen folder, and it changes nothing. `How::Rebuild` opens the library and asks
/// for the adopt. Until the adopt ended, the next open gives the other offer. Controls: a missing drive, a newer
/// database and a folder that cannot be read give a message and no offer. A good library asks for no adopt.
#[test]
fn only_a_lost_database_gives_the_offer() {
    let r = root("lost");
    let lib = r.join("lib");
    fs::create_dir(&lib).unwrap();
    let o = open(&lib, How::Chosen, &env(&r), &|| (), |db, _, _| {
        db.library_id().map_err(|e| e.to_string())
    })
    .unwrap();
    assert_eq!(o.adopt, None);
    drop(o);
    let dir = lib.join(DIR);
    let file = dir.join(FILE);
    let offer = |how: How| match open(&lib, how, &env(&r), &|| (), start).err() {
        Some(OpenError::Lost(l)) => l,
        e => panic!("no offer: {e:?}"),
    };
    let db = fs::read(&file).unwrap();
    let mut newer = db.clone();
    // The schema version: a big-endian number at byte 60 of the file header.
    newer[60..64].copy_from_slice(&99u32.to_be_bytes());
    fs::write(&file, &newer).unwrap();
    let e = open(&lib, How::Saved, &env(&r), &|| (), start).err();
    assert!(message(e.unwrap()).what.contains("newer version"));
    fs::remove_file(&file).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let e = open(&lib, How::Saved, &env(&r), &|| (), start).err();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(message(e.unwrap()).what.contains("does not trust"));
    let away = r.join("away");
    fs::rename(&lib, &away).unwrap();
    let e = open(&lib, How::Saved, &env(&r), &|| (), start).err();
    assert!(message(e.unwrap()).what.contains("is not available"));
    let e = open(&lib, How::Rebuild, &env(&r), &|| (), start).err();
    assert!(message(e.unwrap()).what.contains("is not available"));
    assert!(!lib.exists());
    fs::rename(&away, &lib).unwrap();

    assert!(!offer(How::Saved).text().contains("trash"));
    fs::create_dir_all(dir.join("trash/1")).unwrap();
    for how in [How::Saved, How::Chosen] {
        let l = offer(how);
        assert_eq!(l.title(), "The Library Database Is Lost");
        let trash = dir.join("trash").display().to_string();
        assert!(l.text().contains(&trash), "{}", l.text());
        assert!(!file.exists() && !dir.join("rebuild").exists());
    }
    let o = open(&lib, How::Rebuild, &env(&r), &|| (), start).unwrap();
    assert_eq!(o.adopt, Some(vernicia_core::import::folder_id(&lib)));
    drop(o);
    assert_eq!(offer(How::Saved).rebuild_label(), "Continue");
}

/// LIB-048: the texts about a copy of `vernicia.db` tell to move the side files out first, when they exist: SQLite
/// applies an old `-wal` to the copy. A copy that the test puts in place as the text says opens with its bytes.
/// Control: with no side file, the text has no such step.
#[test]
fn the_restore_text_names_the_old_side_files() {
    let r = root("restore");
    let lib = r.join("lib");
    fs::create_dir(&lib).unwrap();
    let keep = |how| {
        open(&lib, how, &env(&r), &|| (), |db, _, _| {
            db.library_id().map_err(|e| e.to_string())
        })
    };
    drop(keep(How::Chosen).unwrap());
    let dir = lib.join(DIR);
    let file = dir.join(FILE);
    let copy = fs::read(&file).unwrap();
    let text = || match open(&lib, How::Saved, &env(&r), &|| (), start).err() {
        Some(OpenError::Lost(l)) => l.text(),
        Some(OpenError::Message(m)) => m.action,
        None => panic!("the library opened"),
    };
    let put = format!("Put the copy into the folder {}.", dir.display());
    let first = format!(
        "First move vernicia.db-wal and vernicia.db-shm out of the folder {}.",
        dir.display()
    );
    fs::remove_file(&file).unwrap();
    let t = text();
    assert!(t.contains(&put) && !t.contains("First move"), "{t}");
    for n in ["vernicia.db-wal", "vernicia.db-shm"] {
        fs::write(dir.join(n), [1u8; 64]).unwrap();
    }
    let t = text();
    assert!(t.contains(&first), "{t}");
    // A damaged database.
    for n in ["vernicia.db-wal", "vernicia.db-shm"] {
        fs::remove_file(dir.join(n)).unwrap();
    }
    let mut bad = copy.clone();
    let half = bad.len() / 2;
    bad[half..].fill(0xff);
    fs::write(&file, &bad).unwrap();
    fs::write(dir.join("vernicia.db-wal"), b"").unwrap();
    fs::write(dir.join("vernicia.db-shm"), b"").unwrap();
    let t = text();
    assert!(
        t.contains(&first) && t.contains("did not change the database"),
        "{t}"
    );
    for n in ["vernicia.db-wal", "vernicia.db-shm"] {
        fs::rename(dir.join(n), r.join(n)).unwrap();
    }
    fs::write(&file, &copy).unwrap();
    drop(keep(How::Saved).expect("the copy opens"));
}
