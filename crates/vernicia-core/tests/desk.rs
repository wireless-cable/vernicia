//! IT-LIB-012 and IT-LIB-051: the move of items to the trash of the desktop and back, the look at what the file manager did, and
//! the delete for good. Each test has its own data folder, mount table, library and state folder below the build output. It
//! never reads or writes a trash of the user.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use vernicia_core::db::{Db, Kind};
use vernicia_core::item::{Moved, set_cover};
use vernicia_core::trash::{
    self, Desk, Refreshed, refresh, restore, restore_others, restore_with, trash_others, trash_with,
};
use vernicia_core::work::Count;

static NO: AtomicBool = AtomicBool::new(false);

/// The folders of one test: the data folder of the user, the library folder and the top folder of a drive around them.
struct Fix {
    root: PathBuf,
    lib: PathBuf,
}

impl Fix {
    fn new(name: &str) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("desk-{name}"));
        let _ = fs::set_permissions(&root, fs::Permissions::from_mode(0o700));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("lib")).unwrap();
        let root = root.canonicalize().unwrap();
        Self {
            lib: root.join("lib"),
            root,
        }
    }

    fn db(&self) -> Db {
        Db::open_at(&self.lib, &self.root.join("state")).unwrap()
    }

    /// A desktop with a data folder and no drive.
    fn desk(&self) -> Desk {
        Desk::new(self.root.join("data"), None)
    }

    /// A desktop with no data folder. The folder `top` is the mount point of a drive.
    fn drive(&self, top: &Path) -> Desk {
        let file = self.root.join("mounts");
        let line = format!("{} 1 8:1 / {} rw - ext4 x rw\n", mnt_id(top), top.display());
        fs::write(&file, line).unwrap();
        Desk::new("", Some(file))
    }

    fn files(&self) -> PathBuf {
        self.root.join("data/Trash/files")
    }

    fn info(&self) -> PathBuf {
        self.root.join("data/Trash/info")
    }

    /// The names in the home trash: the files and the info files.
    fn names(&self) -> (Vec<String>, Vec<String>) {
        (names(&self.files()), names(&self.info()))
    }

    /// Writes the library file `rel`.
    fn put(&self, rel: &str, bytes: &[u8]) {
        put(&self.lib.join(rel), bytes);
    }

    fn bytes(&self, rel: &str) -> Option<Vec<u8>> {
        fs::read(self.lib.join(rel)).ok()
    }

    /// The file manager: the file `name` goes from the trash to `to`, and its info file goes.
    fn take(&self, name: &str, to: &Path) {
        fs::rename(self.files().join(name), to).unwrap();
        fs::remove_file(self.info().join(format!("{name}.trashinfo"))).unwrap();
    }

    /// The file manager: the file `path` goes to the trash with the name `name`.
    fn toss(&self, path: &Path, name: &str) {
        fs::create_dir_all(self.files()).unwrap();
        fs::create_dir_all(self.info()).unwrap();
        self.write_info(name, &path.display().to_string());
        fs::rename(path, self.files().join(name)).unwrap();
    }

    fn write_info(&self, name: &str, first: &str) {
        let text = format!("[Trash Info]\nPath={first}\nDeletionDate=2026-01-02T03:04:05\n");
        fs::write(self.info().join(format!("{name}.trashinfo")), text).unwrap();
    }

    /// The file manager empties the trash.
    fn empty(&self) {
        for dir in [self.files(), self.info()] {
            for n in names(&dir) {
                fs::remove_file(dir.join(n)).unwrap();
            }
        }
    }
}

fn mnt_id(dir: &Path) -> u64 {
    use std::os::fd::AsRawFd;
    let f = fs::File::open(dir).unwrap();
    let info = fs::read_to_string(format!("/proc/self/fdinfo/{}", f.as_raw_fd())).unwrap();
    let id = info.lines().find_map(|l| l.strip_prefix("mnt_id:"));
    id.unwrap().trim().parse().unwrap()
}

fn uid() -> u32 {
    fs::metadata(env!("CARGO_TARGET_TMPDIR")).unwrap().uid()
}

fn put(p: &Path, bytes: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, bytes).unwrap();
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir).map_or(Vec::new(), |d| {
        d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    });
    v.sort();
    v
}

fn write<R: Send + 'static>(db: &Db, f: impl FnOnce(&mut Connection) -> R + Send + 'static) -> R {
    db.writer().call(f).recv().expect("writer job")
}

/// Adds an item with the rating 4 and the rows of the files that are there: a version for each path of `versions`, and a sidecar
/// of the first one for each path of `sides`.
fn add(f: &Fix, db: &Db, versions: &[&str], sides: &[&str]) -> i64 {
    let stat = |rel: &&str| {
        let p = f.lib.join(rel);
        let m = fs::metadata(&p).unwrap();
        let sha: [u8; 32] = Sha256::digest(fs::read(&p).unwrap()).into();
        let mtime = m.mtime() * 1_000_000_000 + m.mtime_nsec();
        (rel.as_bytes().to_vec(), m.len() as i64, mtime, sha)
    };
    let versions: Vec<_> = versions.iter().map(stat).collect();
    let sides: Vec<_> = sides.iter().map(stat).collect();
    write(db, move |c| {
        let q = "INSERT INTO item (kind, capture_ts, date_known, day, rating) VALUES ('photo', 9, 1, 0, 4)";
        c.execute(q, []).unwrap();
        let item = c.last_insert_rowid();
        let mut first = None;
        for (seq, (rel, size, mtime, sha)) in versions.iter().enumerate() {
            let q = "INSERT INTO file (rel_path, name, size, mtime, sha256, format) VALUES (?1, 'f', ?2, ?3, ?4, 'jpeg')";
            c.execute(q, params![rel, size, mtime, sha]).unwrap();
            let file = c.last_insert_rowid();
            first.get_or_insert(file);
            let q =
                "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, ?2, ?3, 0)";
            c.execute(q, params![item, seq as i64, file]).unwrap();
            let q = "INSERT INTO imported_hash VALUES (?1, 0, ?2)";
            c.execute(q, params![sha, item]).unwrap();
        }
        for (rel, _, mtime, sha) in &sides {
            let q =
                "INSERT INTO sidecar (file_id, rel_path, mtime, sha256) VALUES (?1, ?2, ?3, ?4)";
            c.execute(q, params![first, rel, mtime, sha]).unwrap();
        }
        item
    })
}

fn number(db: &Db, q: &str) -> i64 {
    db.reader().unwrap().query_row(q, [], |r| r.get(0)).unwrap()
}

/// The rating of the item `id` in the grid. `None` when the grid does not show it.
fn rating(db: &Db, id: i64) -> Option<i64> {
    let r = db.reader().unwrap();
    let shown = vernicia_core::grid::entries(&r).unwrap();
    shown.iter().find(|e| e.id == id)?;
    r.query_row("SELECT rating FROM item WHERE id = ?1", [id], |r| r.get(0))
        .unwrap()
}

fn done(ids: &[i64]) -> Moved {
    Moved {
        done: ids.to_vec(),
        failed: vec![],
        ..Default::default()
    }
}

fn page(db: &Db, desk: &Desk) -> trash::Page {
    look(db, desk).0
}

/// The page and what its open changed.
fn look(db: &Db, desk: &Desk) -> (trash::Page, trash::Refreshed) {
    let mut seen = Default::default();
    let page = trash::open(db, desk, &NO, &mut seen).unwrap();
    (page.expect("no cancel"), seen)
}

/// The regular files below `dir` with their bytes.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in fs::read_dir(dir).into_iter().flatten() {
        let e = e.unwrap();
        match e.file_type().unwrap() {
            t if t.is_dir() => out.append(&mut tree(&e.path())),
            _ => drop(out.insert(e.path(), fs::read(e.path()).unwrap())),
        }
    }
    out
}

/// Each file of an item goes to the home trash with an info file that names its first path, and the grid does not show the item.
/// The new folders have mode 0700. The restore gives each file its first path with the same bytes and inode, and the info files
/// go. The rating is there again. Control: another item stays.
#[test]
fn an_item_goes_to_the_trash_of_the_desktop_and_back() {
    let f = Fix::new("move");
    let db = f.db();
    let rels = ["2024/a.jpg", "2024/a_modified.jpg", "2024/a.jpg.xmp"];
    for r in rels {
        f.put(r, r.as_bytes());
    }
    f.put("2024/b.jpg", b"other");
    let a = add(&f, &db, &rels[..2], &rels[2..]);
    let b = add(&f, &db, &["2024/b.jpg"], &[]);
    let ino = |p: PathBuf| fs::metadata(p).unwrap().ino();
    let before = rels.map(|r| ino(f.lib.join(r)));
    let desk = f.desk();
    assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
    assert_eq!((rating(&db, a), rating(&db, b)), (None, Some(4)));
    for (r, was) in rels.iter().zip(before) {
        let name = Path::new(r).file_name().unwrap().to_str().unwrap();
        assert!(!f.lib.join(r).exists(), "{r}");
        assert_eq!(ino(f.files().join(name)), was, "{r}");
        let info = fs::read_to_string(f.info().join(format!("{name}.trashinfo"))).unwrap();
        let mut lines = info.lines();
        assert_eq!(lines.next(), Some("[Trash Info]"));
        let path = f.lib.join(r).display().to_string();
        assert_eq!(lines.next(), Some(&*format!("Path={path}")));
        let date = lines.next().unwrap().strip_prefix("DeletionDate=").unwrap();
        assert_eq!((date.len(), &date[4..5], &date[10..11]), (19, "-", "T"));
    }
    for d in ["Trash", "Trash/files", "Trash/info"] {
        let mode = fs::metadata(f.root.join("data").join(d)).unwrap().mode();
        assert_eq!(mode & 0o777, 0o700, "{d}");
    }
    assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]), "again");
    assert_eq!(refresh(&db, &desk).unwrap(), Refreshed::default());
    assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]));
    for (r, was) in rels.iter().zip(before) {
        assert_eq!(ino(f.lib.join(r)), was, "{r}");
    }
    assert_eq!(rating(&db, a), Some(4));
    assert_eq!(f.names(), (vec![], vec![]));
    assert_eq!(number(&db, "SELECT count(*) FROM trash_file"), 0);
    assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]), "again");
}

/// A name that another file has in the trash gets a number, also when only an info file has the name. The other files stay. The path
/// in the info file is escaped, and the reader of the trash gives the same path back. A name of 255 bytes gets a shorter one with its
/// extension. Each file comes back to its own path.
#[test]
fn names_in_the_trash_never_collide() {
    let f = Fix::new("names");
    let db = f.db();
    put(&f.files().join("a.jpg"), b"foreign");
    fs::create_dir_all(f.info()).unwrap();
    f.write_info("a.2", "/x");
    f.write_info("a.2.jpg", "/x");
    let long = format!("l/{}.jpg", "é".repeat(125));
    let odd = "o/a b%41 é#?.jpg";
    let rels = ["d/a.jpg", "e/a.jpg", &long, odd];
    let ids = rels.map(|r| {
        f.put(r, r.as_bytes());
        add(&f, &db, &[r], &[])
    });
    let desk = f.desk();
    let m = trash::trash(&db, &desk, &ids).unwrap();
    assert_eq!(m, done(&ids));
    assert_eq!(fs::read(f.files().join("a.jpg")).unwrap(), b"foreign");
    assert_eq!(fs::read(f.files().join("a.3.jpg")).unwrap(), b"d/a.jpg");
    assert_eq!(fs::read(f.files().join("a.4.jpg")).unwrap(), b"e/a.jpg");
    let p = page(&db, &desk);
    for (r, id) in rels.iter().zip(ids) {
        let e = p.entries.iter().find(|e| e.item == Some(id)).unwrap();
        assert_eq!(e.first.as_deref(), Some(&*f.lib.join(r)));
    }
    let text = fs::read_to_string(f.info().join("a b%41 é#?.jpg.trashinfo")).unwrap();
    assert!(
        text.contains("/o/a%20b%2541%20%C3%A9%23%3F.jpg\n"),
        "{text}"
    );
    drop(p);
    assert_eq!(restore(&db, &desk, &ids).unwrap(), done(&ids));
    for r in rels {
        assert_eq!(f.bytes(r).as_deref(), Some(r.as_bytes()));
    }
    assert_eq!(names(&f.files()), ["a.jpg"]);
}

/// The trash of a drive, in the order of the specification: `.Trash/<uid>` when `.Trash` has the sticky bit, else
/// `.Trash-<uid>`, which vernicia makes. With a top folder that vernicia cannot write, the photo goes to the own trash in the library.
/// A trash where other users can write is not used. The info file of a drive has a path from the mount point.
#[test]
fn a_drive_gets_its_own_trash() {
    let mode = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
    let uid = uid();
    let own = format!(".Trash-{uid}");
    for (case, at) in [
        ("none", own.clone()),
        ("sticky", format!(".Trash/{uid}")),
        ("not-sticky", own.clone()),
        ("closed", "lib/.vernicia/trash".into()),
        ("exposed", "lib/.vernicia/trash".into()),
    ] {
        let f = Fix::new(&format!("drive-{case}"));
        let db = f.db();
        f.put("d/a.jpg", b"photo");
        let a = add(&f, &db, &["d/a.jpg"], &[]);
        let desk = f.drive(&f.root);
        match case {
            "sticky" | "not-sticky" => {
                fs::create_dir(f.root.join(".Trash")).unwrap();
                let bit = if case == "sticky" { 0o1777 } else { 0o777 };
                mode(&f.root.join(".Trash"), bit);
            }
            "closed" => mode(&f.root, 0o555),
            "exposed" => {
                fs::create_dir(f.root.join(&own)).unwrap();
                mode(&f.root.join(&own), 0o777);
            }
            _ => {}
        }
        let m = trash::trash(&db, &desk, &[a]);
        mode(&f.root, 0o755);
        assert_eq!(m.unwrap(), done(&[a]), "{case}");
        let bin = f.root.join(&at);
        assert_eq!(
            fs::read(bin.join("files/a.jpg")).unwrap(),
            b"photo",
            "{case}"
        );
        assert_eq!(fs::metadata(&bin).unwrap().mode() & 0o777, 0o700, "{case}");
        let info = fs::read_to_string(bin.join("info/a.jpg.trashinfo")).unwrap();
        let first = if at.starts_with("lib") {
            "d/a.jpg"
        } else {
            "lib/d/a.jpg"
        };
        assert!(
            info.contains(&format!("\nPath={first}\n")),
            "{case}: {info}"
        );
        assert_eq!(refresh(&db, &desk).unwrap(), Refreshed::default(), "{case}");
        assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]), "{case}");
        assert_eq!(f.bytes("d/a.jpg").unwrap(), b"photo", "{case}");
        assert_eq!(names(&bin.join("info")), [""; 0], "{case}");
    }
}

/// The child of `a_file_never_goes_to_another_drive`, in its own mount namespace.
#[test]
fn drives_child() {
    let Some(root) = std::env::var_os("VERNICIA_DESK_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    let f = Fix {
        lib: root.join("lib"),
        root,
    };
    let db = f.db();
    let ids = ["rw/a.jpg", "ro/b.jpg", "d/c.jpg"].map(|r| add(&f, &db, &[r], &[]));
    // The mount table has only the two mounts of this test, never a mount of the system.
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let ours: String = table
        .lines()
        .filter(|l| {
            ["/lib/rw ", "/lib/ro "]
                .iter()
                .any(|e| l.contains(&format!("{}{e}", f.root.display())))
        })
        .map(|l| l.replace(" - tmpfs ", " - ext4 ") + "\n")
        .collect();
    assert_eq!(ours.lines().count(), 2, "{table}");
    fs::write(f.root.join("mounts"), ours).unwrap();
    let desk = Desk::new(f.root.join("data"), Some(f.root.join("mounts")));
    let m = trash::trash(&db, &desk, &ids).unwrap();
    assert_eq!(m.done, [ids[0], ids[2]], "{m:?}");
    assert_eq!(m.failed.len(), 1);
    assert_eq!(m.failed[0].0, ids[1]);
    let want = "ro/b.jpg: no trash is possible on its drive: the drive is read-only";
    assert_eq!(m.failed[0].1, want);
    assert_eq!(rating(&db, ids[1]), Some(4));
    assert_eq!(f.bytes("ro/b.jpg").unwrap(), b"b");
    let uid = rustix_uid();
    let own = f.lib.join(format!("rw/.Trash-{uid}/files"));
    assert_eq!(names(&own), ["a.jpg"]);
    assert_eq!(names(&f.files()), ["c.jpg"], "control");
    assert_eq!(
        restore(&db, &desk, &[ids[0], ids[2]]).unwrap().done,
        [ids[0], ids[2]]
    );
    // Without the mount table, no trash takes a file of the other drive: no copy.
    let desk = Desk::new(f.root.join("data"), None);
    let m = trash::trash(&db, &desk, &[ids[0]]).unwrap();
    assert_eq!(
        m.failed,
        [(ids[0], "rw/a.jpg: no trash is possible on its drive".into())]
    );
    assert_eq!(f.bytes("rw/a.jpg").unwrap(), b"a");
    // The list of the home trash has an entry that vernicia does not use: a file of another drive. The absent file of `c` is then no
    // proof of a delete. Control: with a complete list, the record goes.
    assert_eq!(
        trash::trash(&db, &desk, &[ids[2]]).unwrap(),
        done(&[ids[2]])
    );
    f.empty();
    let odd = f.files().join("odd.jpg");
    fs::write(&odd, b"").unwrap();
    let run = |args: &[&Path]| {
        let mut c = std::process::Command::new(args[0]);
        assert!(c.args(&args[1..]).status().unwrap().success());
    };
    run(&[
        Path::new("mount"),
        Path::new("--bind"),
        &f.lib.join("rw/a.jpg"),
        &odd,
    ]);
    assert_eq!(refresh(&db, &desk).unwrap().gone.len(), 0);
    run(&[Path::new("umount"), &odd]);
    assert_eq!(refresh(&db, &desk).unwrap().gone.len(), 1, "control");
    println!("the child did its work");
}

/// The user id in the namespace of the child.
fn rustix_uid() -> u32 {
    let status = fs::read_to_string("/proc/self/status").unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix("Uid:")).unwrap();
    line.split_whitespace().next().unwrap().parse().unwrap()
}

/// The library has a second file system and a read-only one in it. A photo of the second goes to the trash of that drive, never to the
/// home trash. A photo of the read-only one stays in the library, with a reason in plain words.
#[test]
fn a_file_never_goes_to_another_drive() {
    // The build sandbox of the Flatpak allows no `unshare`. A failure on another system stays a failure.
    if Path::new("/.flatpak-info").exists() {
        eprintln!("SKIP: no unshare in the Flatpak build sandbox");
        return;
    }
    let f = Fix::new("drives");
    f.put("d/c.jpg", b"c");
    fs::create_dir_all(f.lib.join("rw")).unwrap();
    fs::create_dir_all(f.lib.join("ro")).unwrap();
    let script = "mount -t tmpfs x \"$1/lib/rw\" && mount -t tmpfs x \"$1/lib/ro\" && \
                  printf a >\"$1/lib/rw/a.jpg\" && printf b >\"$1/lib/ro/b.jpg\" && \
                  mount -o remount,bind,ro \"$1/lib/ro\" && exec \"$2\" --exact drives_child --nocapture";
    let out = std::process::Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", script, "sh"])
        .arg(&f.root)
        .arg(std::env::current_exe().unwrap())
        .env("VERNICIA_DESK_CHILD", &f.root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{text}\n{err}");
    assert!(text.contains("the child did its work"), "{text}");
}

/// The second file of an item cannot leave its folder. The first one comes back, no info file stays, and the photo stays in the
/// library with a reason in plain words. Control: with an open folder, the item moves.
#[test]
fn an_item_that_cannot_move_keeps_each_file() {
    let f = Fix::new("undo");
    let db = f.db();
    f.put("d/a.jpg", b"photo");
    f.put("s/a.xmp", b"side");
    let a = add(&f, &db, &["d/a.jpg"], &["s/a.xmp"]);
    let mode = |m| fs::set_permissions(f.lib.join("s"), fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    let m = trash::trash(&db, &f.desk(), &[a]);
    mode(0o755);
    let m = m.unwrap();
    assert_eq!((m.done.len(), m.failed.len()), (0, 1), "{m:?}");
    let why = &m.failed[0].1;
    assert!(
        why.starts_with("s/a.xmp: ") && why.contains("permission"),
        "{why}"
    );
    assert!(!why.contains("os error"), "{why}");
    assert_eq!(rating(&db, a), Some(4));
    assert_eq!(f.bytes("d/a.jpg").unwrap(), b"photo");
    assert_eq!(f.bytes("s/a.xmp").unwrap(), b"side");
    assert_eq!(f.names(), (vec![], vec![]));
    assert_eq!(number(&db, "SELECT count(*) FROM trash_file"), 0);
    assert_eq!(
        trash::trash(&db, &f.desk(), &[a]).unwrap(),
        done(&[a]),
        "control"
    );
}

/// The child of the crash tests. Its failpoint aborts it.
#[cfg(feature = "it")]
#[test]
fn crash_child() {
    let Some(root) = std::env::var_os("VERNICIA_DESK_CRASH") else {
        return;
    };
    let root = PathBuf::from(root);
    let f = Fix {
        lib: root.join("lib"),
        root,
    };
    let (db, desk) = (f.db(), f.desk());
    let id = number(&db, "SELECT min(id) FROM item");
    match &*std::env::var("VERNICIA_DESK_CALL").unwrap() {
        "trash" => drop(trash::trash(&db, &desk, &[id])),
        "restore" => drop(restore(&db, &desk, &[id])),
        "others" => drop(trash_others(&db, &desk, id, &Count::default())),
        "delete" => {
            let p = page(&db, &desk);
            let all: Vec<usize> = (0..p.entries.len()).collect();
            drop(trash::delete(&db, &p, &all, &NO, |_| {}));
        }
        _ => drop(refresh(&db, &desk)),
    }
}

#[cfg(feature = "it")]
fn crash(f: &Fix, call: &str, point: &str, errno: Option<&str>) {
    use std::os::unix::process::ExitStatusExt;
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--exact", "crash_child", "--nocapture"])
        .env("VERNICIA_DESK_CRASH", &f.root)
        .env("VERNICIA_DESK_CALL", call)
        .env(vernicia_failpoint::ENV, point);
    if let Some(e) = errno {
        cmd.env("VERNICIA_IT_RENAME_ERRNO", e);
    }
    let out = cmd.output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(6), "{call} {point}: {err}");
}

/// A crash at each step of a move, of a restore and of the recovery of a stopped move. After the crash, each file has its bytes at one of its two places.
/// After the next start, the item is as a whole in the trash or as a whole in the library with its rating, no file is lost or has
/// two names, and no info file is without a file. A second start changes nothing. The cases with `22` have a file system without
/// the rename that never replaces a file.
#[cfg(feature = "it")]
#[test]
fn a_crash_at_each_step_loses_no_file_and_no_rating() {
    const RELS: [&str; 3] = ["d/a.jpg", "d/b.jpg", "d/a.jpg.xmp"];
    let mut cases = Vec::new();
    for (call, points) in [
        (
            "trash",
            &[
                "trash-after-mark",
                "trash-after-info",
                "trash-after-file",
                "trash-after-file#2",
                "trash-after-file#3",
            ][..],
        ),
        (
            "restore",
            &[
                "restore-after-file",
                "restore-after-info",
                "restore-after-file#2",
                "restore-after-file#3",
                "restore-after-move",
            ],
        ),
        ("recovery", &["restore-after-file", "restore-after-info"]),
    ] {
        cases.extend(points.iter().map(|p| (call, *p, None)));
    }
    for (call, p) in [
        ("trash", "trash-after-link"),
        ("trash", "trash-after-link#3"),
        ("restore", "trash-after-link"),
        ("restore", "trash-after-link#2"),
    ] {
        cases.push((call, p, Some("22")));
    }
    for (n, (call, point, errno)) in cases.into_iter().enumerate() {
        let case = format!("{call} {point}");
        let f = Fix::new(&format!("crash-{n}"));
        let db = f.db();
        for r in RELS {
            f.put(r, r.as_bytes());
        }
        let a = add(&f, &db, &RELS[..2], &RELS[2..]);
        if call == "restore" {
            assert_eq!(trash::trash(&db, &f.desk(), &[a]).unwrap(), done(&[a]));
        }
        drop(db);
        if call == "recovery" {
            crash(&f, "trash", "trash-after-file#2", None);
        }
        crash(&f, call, point, errno);
        let name = |r: &str| r.strip_prefix("d/").unwrap().to_owned();
        let places = |r: &str| {
            let there = fs::read(f.files().join(name(r))).ok();
            [f.bytes(r), there].map(|b| b.is_some_and(|b| b == r.as_bytes()))
        };
        for r in RELS {
            assert_ne!(places(r), [false; 2], "{case}: {r} is lost");
        }
        let db = f.db();
        let first = refresh(&db, &f.desk()).unwrap();
        assert!(
            first.moved.failed.is_empty() && first.gone.is_empty(),
            "{case}: {first:?}"
        );
        let ended = point == "trash-after-file#3";
        for r in RELS {
            assert_eq!(places(r), [!ended, ended], "{case}: {r}");
        }
        assert_eq!(rating(&db, a), (!ended).then_some(4), "{case}");
        let infos = f.names().1.len();
        assert_eq!(
            infos,
            if ended { 3 } else { 0 },
            "{case}: an info file with no file"
        );
        assert_eq!(
            number(&db, "SELECT count(*) FROM trash_file WHERE moving = 1"),
            0,
            "{case}"
        );
        assert_eq!(
            refresh(&db, &f.desk()).unwrap(),
            Refreshed::default(),
            "{case}"
        );
        let m = restore(&db, &f.desk(), &[a]).unwrap();
        assert_eq!((m, rating(&db, a)), (done(&[a]), Some(4)), "{case}");
        for r in RELS {
            assert_eq!(places(r), [true, false], "{case}: {r}");
            assert_eq!(fs::metadata(f.lib.join(r)).unwrap().nlink(), 1, "{case}");
        }
    }
}

/// VIEW-032: a crash at each step of the move of the other pictures of a series, in the first transaction and in the second one.
/// After the crash and after the next start, each picture is complete at one place, the database agrees, and the main picture is in
/// the library. The case with `22` has a file system without the rename that never replaces a file.
#[cfg(feature = "it")]
#[test]
fn a_crash_in_the_trash_of_the_others_loses_no_picture() {
    // More than one transaction of 64 items.
    const N: usize = 70;
    let cases = [
        ("trash-after-mark", None, 0),
        ("trash-after-info", None, 0),
        ("trash-after-file", None, 1),
        ("trash-after-file#64", None, 64),
        ("trash-after-mark#2", None, 64),
        ("trash-after-info#2", None, 64),
        ("trash-after-file#66", None, 66),
        ("trash-after-file#69", None, 69),
        ("trash-after-link#66", Some("22"), 65),
    ];
    for (n, (point, errno, moved)) in cases.into_iter().enumerate() {
        let f = Fix::new(&format!("crash-others-{n}"));
        let db = f.db();
        let name = |i: usize| format!("{i}.jpg");
        let ids: Vec<i64> = (0..N)
            .map(|i| {
                f.put(&name(i), name(i).as_bytes());
                add(&f, &db, &[&name(i)], &[])
            })
            .collect();
        let main = ids[0];
        write(&db, move |c| {
            let q = "INSERT INTO burst (id, cover_id) VALUES (1, ?1)";
            c.execute(q, [main]).unwrap();
            c.execute("UPDATE item SET burst_id = 1", []).unwrap();
        });
        drop(db);
        crash(&f, "others", point, errno);
        let places = |i: usize| {
            let there = fs::read(f.files().join(name(i))).ok();
            [f.bytes(&name(i)), there].map(|b| b.is_some_and(|b| b == name(i).as_bytes()))
        };
        for i in 0..N {
            assert_ne!(places(i), [false; 2], "{point}: {i} is lost");
        }
        let db = f.db();
        let first = refresh(&db, &f.desk()).unwrap();
        assert!(
            first.moved.failed.is_empty() && first.gone.is_empty(),
            "{point}: {first:?}"
        );
        assert_eq!(places(0), [true, false], "{point}: the main picture");
        let mut gone = 0;
        for (s, i) in sets(&db).iter().zip(0..) {
            assert_eq!(places(i), [!s.2, s.2], "{point}: {i}");
            gone += usize::from(s.2);
        }
        assert_eq!(gone, moved, "{point}: each complete move stays");
        assert_eq!(f.names().1.len(), gone, "{point}: an info file");
        let moving = "SELECT count(*) FROM trash_file WHERE moving = 1";
        assert_eq!(number(&db, moving), 0, "{point}");
        assert_eq!(
            refresh(&db, &f.desk()).unwrap(),
            Refreshed::default(),
            "{point}"
        );
    }
}

/// The file manager restores the original of an item. The next look puts the item into the grid with its rating, and its other files come
/// back too. The same holds when an editor changed the file after the restore.
#[test]
fn a_restore_of_the_file_manager_brings_the_item_back() {
    for edited in [false, true] {
        let f = Fix::new(&format!("files-restore-{edited}"));
        let db = f.db();
        for r in ["d/a.jpg", "d/b.jpg", "d/a.xmp"] {
            f.put(r, r.as_bytes());
        }
        let a = add(&f, &db, &["d/a.jpg", "d/b.jpg"], &["d/a.xmp"]);
        assert_eq!(trash::trash(&db, &f.desk(), &[a]).unwrap(), done(&[a]));
        f.take("a.jpg", &f.lib.join("d/a.jpg"));
        if edited {
            f.put("d/a.jpg", b"edited later");
        }
        let r = refresh(&db, &f.desk()).unwrap();
        assert_eq!((r.moved, r.gone.len()), (done(&[a]), 0));
        assert_eq!(rating(&db, a), Some(4));
        assert_eq!(f.bytes("d/b.jpg").unwrap(), b"d/b.jpg");
        assert_eq!(f.bytes("d/a.xmp").unwrap(), b"d/a.xmp");
        assert_eq!(f.names(), (vec![], vec![]));
        assert_eq!(number(&db, "SELECT count(*) FROM trash_file"), 0);
    }
}

/// Two times each version is in the trash and only the sidecar is in the library. After a move that stopped, the photo comes back, else its
/// sidecar stays in the library alone. After a restore of the sidecar by the file manager, the photo stays in the trash.
/// The files are the same, so only the mark `moving` of the rows tells the two apart.
#[cfg(feature = "it")]
#[test]
fn only_a_stopped_move_comes_back_for_a_sidecar() {
    const RELS: [&str; 3] = ["a.jpg", "b.jpg", "a.xmp"];
    for stopped in [true, false] {
        let f = Fix::new(&format!("sidecar-alone-{stopped}"));
        let db = f.db();
        for r in RELS {
            f.put(r, r.as_bytes());
        }
        let a = add(&f, &db, &RELS[..2], &RELS[2..]);
        if stopped {
            drop(db);
            crash(&f, "trash", "trash-after-file#2", None);
        } else {
            assert_eq!(trash::trash(&db, &f.desk(), &[a]).unwrap(), done(&[a]));
            f.take("a.xmp", &f.lib.join("a.xmp"));
        }
        let there = || RELS.map(|r| f.bytes(r).is_some());
        assert_eq!(there(), [false, false, true], "stopped: {stopped}");
        let db = f.db();
        let r = refresh(&db, &f.desk()).unwrap();
        assert!(r.moved.failed.is_empty() && r.gone.is_empty(), "{r:?}");
        assert_eq!(there(), [stopped, stopped, true], "stopped: {stopped}");
        assert_eq!(rating(&db, a), stopped.then_some(4));
    }
}

/// A move stopped, and a new file is at the path of the file that is in the trash. The photo does not come back with a part of its files: the
/// result tells the reason. After the new file is gone, the next look brings the photo back.
#[cfg(feature = "it")]
#[test]
fn a_stopped_move_comes_back_with_each_file_or_not_at_all() {
    let f = Fix::new("stopped-taken");
    let db = f.db();
    f.put("a.jpg", b"a");
    f.put("b.jpg", b"b");
    let a = add(&f, &db, &["a.jpg", "b.jpg"], &[]);
    drop(db);
    crash(&f, "trash", "trash-after-file", None);
    let [gone] = &f.names().0[..] else {
        panic!("{:?}", f.names());
    };
    f.put(gone, b"new file");
    let db = f.db();
    let r = refresh(&db, &f.desk()).unwrap().moved;
    assert!(r.done.is_empty() && r.failed.len() == 1, "{r:?}");
    assert_eq!(rating(&db, a), None);
    assert_eq!(f.bytes(gone).unwrap(), b"new file");
    fs::remove_file(f.lib.join(gone)).unwrap();
    assert_eq!(refresh(&db, &f.desk()).unwrap().moved, done(&[a]));
    assert_eq!(rating(&db, a), Some(4));
    assert_eq!(
        (f.bytes("a.jpg"), f.bytes("b.jpg")),
        (Some(b"a".into()), Some(b"b".into()))
    );
}

/// The file manager restores the original of an item, and a new file is at the path of its other version. The item is in the grid again.
/// The new file stays, and the other version stays in the trash.
#[test]
fn the_look_after_a_restore_replaces_no_file() {
    let f = Fix::new("files-restore-taken");
    let db = f.db();
    f.put("a.jpg", b"a");
    f.put("b.jpg", b"b");
    let a = add(&f, &db, &["a.jpg", "b.jpg"], &[]);
    assert_eq!(trash::trash(&db, &f.desk(), &[a]).unwrap(), done(&[a]));
    f.take("a.jpg", &f.lib.join("a.jpg"));
    f.put("b.jpg", b"new file");
    assert_eq!(refresh(&db, &f.desk()).unwrap().moved, done(&[a]));
    assert_eq!(rating(&db, a), Some(4));
    assert_eq!(f.bytes("b.jpg").unwrap(), b"new file");
    assert_eq!(fs::read(f.files().join("b.jpg")).unwrap(), b"b");
    assert_eq!(f.names().1, ["b.jpg.trashinfo"]);
}

/// The file manager empties the trash: the record of the item goes, its hash stays for "deleted before", and the result has the hashes for the
/// purge of the thumbnails. Control: an item in the library stays, and an item with one version left stays in the trash.
#[test]
fn the_record_goes_when_the_file_manager_empties_the_trash() {
    let f = Fix::new("files-empty");
    let db = f.db();
    for r in ["a.jpg", "a.xmp", "b.jpg", "c1.jpg", "c2.jpg"] {
        f.put(r, r.as_bytes());
    }
    let a = add(&f, &db, &["a.jpg"], &["a.xmp"]);
    let b = add(&f, &db, &["b.jpg"], &[]);
    let c = add(&f, &db, &["c1.jpg", "c2.jpg"], &[]);
    assert_eq!(
        trash::trash(&db, &f.desk(), &[a, c]).unwrap(),
        done(&[a, c])
    );
    let keep = f.root.join("keep.jpg");
    fs::rename(f.files().join("c2.jpg"), &keep).unwrap();
    f.empty();
    fs::rename(&keep, f.files().join("c2.jpg")).unwrap();
    let r = refresh(&db, &f.desk()).unwrap();
    assert_eq!(r.moved, Moved::default());
    assert_eq!(r.gone, [<[u8; 32]>::from(Sha256::digest(b"a.jpg"))]);
    let ids = format!("SELECT count(*) FROM item WHERE id IN ({b}, {c})");
    assert_eq!(
        (number(&db, "SELECT count(*) FROM item"), number(&db, &ids)),
        (2, 2)
    );
    assert_eq!(number(&db, "SELECT count(*) FROM imported_hash"), 4);
    assert_eq!(number(&db, "SELECT count(*) FROM sidecar"), 0);
    assert_eq!(rating(&db, b), Some(4), "control");
    let m = restore(&db, &f.desk(), &[a]).unwrap();
    assert_eq!(
        m.failed,
        [(a, "it is not in the trash now".into())],
        "an undo after it"
    );
    // No info file is left for the rest of `c`: the hash of the import tells that it is the file.
    assert_eq!(restore(&db, &f.desk(), &[c]).unwrap(), done(&[c]));
    assert_eq!(f.bytes("c2.jpg").unwrap(), b"c2.jpg");
}

/// An absent file is no proof of a delete. In each case the item keeps its record and its rating: the whole trash is away, a new
/// trash is at its place, another file has the name, the trash is closed, and the file manager restored the file and moved it to the trash
/// again. When the old state is back, the restore works. Control: with an empty trash, the record goes.
#[test]
fn an_absent_file_is_no_proof_of_a_delete() {
    for case in ["away", "new", "other", "closed", "again", "deleted"] {
        let f = Fix::new(&format!("absent-{case}"));
        let db = f.db();
        f.put("a.jpg", b"photo");
        let a = add(&f, &db, &["a.jpg"], &[]);
        let desk = f.desk();
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        let (bin, side) = (f.root.join("data/Trash"), f.root.join("data/side"));
        let mode = |m| fs::set_permissions(f.files(), fs::Permissions::from_mode(m)).unwrap();
        let keep = f.root.join("keep.jpg");
        match case {
            "away" | "new" => fs::rename(&bin, &side).unwrap(),
            "other" => {
                fs::rename(f.files().join("a.jpg"), &keep).unwrap();
                fs::write(f.files().join("a.jpg"), b"other bytes").unwrap();
            }
            "closed" => mode(0o000),
            "again" => {
                f.take("a.jpg", &f.lib.join("a.jpg"));
                f.toss(&f.lib.join("a.jpg"), "a.7.jpg");
            }
            _ => f.empty(),
        }
        if case == "new" {
            fs::create_dir_all(f.files()).unwrap();
            fs::create_dir_all(f.info()).unwrap();
        }
        let r = refresh(&db, &desk);
        if case == "closed" {
            mode(0o700);
        }
        assert_eq!(
            r.unwrap().gone.len(),
            usize::from(case == "deleted"),
            "{case}"
        );
        let left = number(&db, "SELECT count(*) FROM item");
        assert_eq!(left, i64::from(case != "deleted"), "{case}");
        match case {
            "deleted" => continue,
            "new" => fs::remove_dir_all(&bin).unwrap(),
            "other" => fs::rename(&keep, f.files().join("a.jpg")).unwrap(),
            _ => {}
        }
        if ["away", "new"].contains(&case) {
            fs::rename(&side, &bin).unwrap();
        }
        assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]), "{case}");
        assert_eq!(rating(&db, a), Some(4), "{case}");
        assert_eq!(f.bytes("a.jpg").unwrap(), b"photo", "{case}");
    }
}

/// A restore replaces no file, and it takes only the file of the row. With another file at the first path of one file, each file of
/// the item stays in the trash. A file with other bytes, or with an info file that names another path, does not come into the
/// library. Control: the same item comes back when the cause goes.
#[test]
fn a_restore_replaces_no_file_and_takes_no_other_file() {
    let f = Fix::new("no-replace");
    let db = f.db();
    f.put("d/a.jpg", b"photo");
    f.put("d/a.xmp", b"side");
    let a = add(&f, &db, &["d/a.jpg"], &["d/a.xmp"]);
    let desk = f.desk();
    assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
    let before = tree(&f.root.join("data"));
    f.put("d/a.xmp", b"new file");
    let m = restore(&db, &desk, &[a]).unwrap();
    assert_eq!(
        m.failed,
        [(a, "d/a.xmp: another file is at its first path".into())]
    );
    assert_eq!(f.bytes("d/a.xmp").unwrap(), b"new file");
    assert_eq!(f.bytes("d/a.jpg"), None);
    assert_eq!(tree(&f.root.join("data")), before);
    assert_eq!(refresh(&db, &desk).unwrap(), Refreshed::default());
    fs::remove_file(f.lib.join("d/a.xmp")).unwrap();

    let gone = [(a, "it is not in the trash now".to_owned())];
    f.write_info("a.jpg", "/etc/passwd");
    assert_eq!(restore(&db, &desk, &[a]).unwrap().failed, gone);
    f.write_info("a.jpg", &f.lib.join("d/a.jpg").display().to_string());
    let (name, keep) = (f.files().join("a.jpg"), f.root.join("keep.jpg"));
    fs::rename(&name, &keep).unwrap();
    fs::write(&name, b"PHOTO").unwrap();
    let later = SystemTime::now() + Duration::from_secs(5);
    fs::File::options()
        .write(true)
        .open(&name)
        .unwrap()
        .set_modified(later)
        .unwrap();
    assert_eq!(restore(&db, &desk, &[a]).unwrap().failed, gone);
    assert_eq!(f.bytes("d/a.jpg"), None);
    fs::rename(&keep, &name).unwrap();
    assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]), "control");
}

/// B7: a crafted row of `trash_file` with a path in the name or with the path of another item moves nothing and deletes nothing.
#[test]
fn a_crafted_row_moves_no_file() {
    let f = Fix::new("crafted");
    let db = f.db();
    f.put("a.jpg", b"photo");
    f.put("b.jpg", b"other");
    let a = add(&f, &db, &["a.jpg"], &[]);
    add(&f, &db, &["b.jpg"], &[]);
    let desk = f.desk();
    assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
    let before = tree(&f.root.join("data"));
    for q in [
        "UPDATE trash_file SET name = CAST('../info/a.jpg.trashinfo' AS BLOB)",
        "UPDATE trash_file SET name = CAST('a.jpg' AS BLOB), rel_path = CAST('b.jpg' AS BLOB)",
    ] {
        write(&db, |c| c.execute(q, []).unwrap());
        let m = restore(&db, &desk, &[a]).unwrap();
        assert!(
            m.done.is_empty() && m.failed[0].1.contains("wrong record"),
            "{m:?}"
        );
        let r = refresh(&db, &desk).unwrap();
        assert!(r.gone.is_empty() && r.moved.done.is_empty(), "{r:?}");
        assert_eq!(tree(&f.root.join("data")), before);
        assert_eq!(f.bytes("b.jpg").unwrap(), b"other");
    }
}

/// The page has one entry for a photo with all its files, one for each other picture and video, and none for a text file or a
/// folder. *Empty Trash* deletes only what the page had: a text file, a folder with a picture, a text file whose info file calls it
/// `x.jpg`, a file that changed and a file that came later stay, with a reason for each entry that stays. The record of the photo goes,
/// and its hash stays.
#[test]
fn empty_trash_deletes_only_the_entries_of_the_page() {
    let f = Fix::new("empty");
    let db = f.db();
    for r in ["a.jpg", "a.xmp"] {
        f.put(r, r.as_bytes());
    }
    let a = add(&f, &db, &["a.jpg"], &["a.xmp"]);
    let desk = f.desk();
    assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
    let out = f.root.join("home");
    for n in ["never.png", "clip.mp4", "note.txt", "changed.jpg", "secret"] {
        put(&out.join(n), n.as_bytes());
        f.toss(&out.join(n), n);
    }
    f.write_info("secret", "/x/x.jpg");
    put(&f.files().join("folder/p.jpg"), b"in a folder");
    let p = page(&db, &desk);
    let mut shown: Vec<_> = (p.entries.iter())
        .map(|e| (e.name.to_str().unwrap(), e.item, e.size, e.missing))
        .collect();
    shown.sort();
    let want = [
        ("a.jpg", Some(a), 10, 0),
        ("changed.jpg", None, 11, 0),
        ("clip.mp4", None, 8, 0),
        ("never.png", None, 9, 0),
        ("x.jpg", None, 6, 0),
    ];
    assert_eq!(shown, want);
    fs::write(f.files().join("changed.jpg"), b"new content").unwrap();
    put(&out.join("late.jpg"), b"late");
    f.toss(&out.join("late.jpg"), "late.jpg");
    let all: Vec<usize> = (0..p.entries.len()).collect();
    let mut turns = Vec::new();
    let d = trash::delete(&db, &p, &all, &NO, |n| turns.push(n)).unwrap();
    assert_eq!(turns, [1, 2, 3, 4, 5]);
    let mut failed: Vec<_> = (d.failed.iter())
        .map(|(i, why)| (p.entries[*i].name.to_str().unwrap(), &**why))
        .collect();
    failed.sort();
    assert_eq!(
        failed,
        [
            ("changed.jpg", "it changed after the page showed it"),
            (
                "x.jpg",
                "its name in the trash is not the name of a picture or a video"
            ),
        ]
    );
    assert_eq!((d.done.len(), d.cancelled), (3, false));
    assert_eq!(d.gone, [<[u8; 32]>::from(Sha256::digest(b"a.jpg"))]);
    let stay = ["changed.jpg", "folder", "late.jpg", "note.txt", "secret"];
    assert_eq!(names(&f.files()), stay);
    assert_eq!(names(&f.info()).len(), 4);
    assert_eq!(
        fs::read(f.files().join("folder/p.jpg")).unwrap(),
        b"in a folder"
    );
    assert_eq!(number(&db, "SELECT count(*) FROM item"), 0);
    assert_eq!(number(&db, "SELECT count(*) FROM imported_hash"), 1);
}

/// A cancel stops between two entries. A photo that the user or the file manager restored after the page opened is not deleted.
#[test]
fn a_delete_stops_between_two_entries_and_spares_a_restored_photo() {
    let f = Fix::new("cancel");
    let db = f.db();
    let ids = ["a.jpg", "b.jpg", "c.jpg", "d.jpg"].map(|r| {
        f.put(r, r.as_bytes());
        add(&f, &db, &[r], &[])
    });
    let desk = f.desk();
    assert_eq!(trash::trash(&db, &desk, &ids).unwrap(), done(&ids));
    let p = page(&db, &desk);
    let at = |id: i64| p.entries.iter().position(|e| e.item == Some(id)).unwrap();
    assert_eq!(restore(&db, &desk, &ids[..1]).unwrap(), done(&ids[..1]));
    f.take("b.jpg", &f.lib.join("b.jpg"));
    let stop = AtomicBool::new(false);
    let picks = ids.map(at);
    let d = trash::delete(&db, &p, &picks, &stop, |n| {
        stop.store(n == 3, std::sync::atomic::Ordering::Relaxed);
    })
    .unwrap();
    let why = "it changed after the page showed it".to_owned();
    assert_eq!(d.failed, [(picks[0], why.clone()), (picks[1], why)]);
    assert_eq!((d.done, d.cancelled), (vec![picks[2]], true));
    assert_eq!(f.names().0, ["d.jpg"]);
    assert_eq!(f.bytes("a.jpg").unwrap(), b"a.jpg");
    assert_eq!(f.bytes("b.jpg").unwrap(), b"b.jpg");
    assert_eq!(refresh(&db, &desk).unwrap().moved, done(&[ids[1]]));
    assert_eq!(rating(&db, ids[1]), Some(4));
}

/// A crash after the delete of one file of a photo: the photo does not come back into the library, its last file stays in the trash, and
/// a second delete ends the work.
#[cfg(feature = "it")]
#[test]
fn a_crash_in_a_delete_brings_nothing_back() {
    for (point, left) in [("delete-after-file", 1), ("delete-after-file#2", 0)] {
        let f = Fix::new(&format!("delete-crash-{left}"));
        let db = f.db();
        f.put("a.jpg", b"one");
        f.put("b.jpg", b"two");
        let a = add(&f, &db, &["a.jpg", "b.jpg"], &[]);
        assert_eq!(trash::trash(&db, &f.desk(), &[a]).unwrap(), done(&[a]));
        drop(db);
        crash(&f, "delete", point, None);
        let db = f.db();
        let r = refresh(&db, &f.desk()).unwrap();
        assert_eq!((r.moved, r.gone.len()), (Moved::default(), 2 * (1 - left)));
        assert_eq!(rating(&db, a), None);
        assert_eq!(
            tree(&f.lib)
                .keys()
                .filter(|p| p.extension() == Some("jpg".as_ref()))
                .count(),
            0
        );
        let p = page(&db, &f.desk());
        assert_eq!(p.entries.len(), left);
        if left == 1 {
            assert_eq!(p.entries[0].missing, 1);
            assert_eq!(trash::delete(&db, &p, &[0], &NO, |_| {}).unwrap().done, [0]);
        }
        assert_eq!(number(&db, "SELECT count(*) FROM item"), 0);
        assert_eq!(f.names().0, [""; 0]);
    }
}

/// A cancel of the open keeps no change back: the rows are gone, so no later look gives the hash for the purge again.
#[test]
fn a_cancel_of_the_open_loses_no_change() {
    let f = Fix::new("seen");
    let db = f.db();
    f.put("a.jpg", b"a");
    let id = add(&f, &db, &["a.jpg"], &[]);
    assert_eq!(trash::trash(&db, &f.desk(), &[id]).unwrap(), done(&[id]));
    let trash = f.root.join("data/Trash");
    fs::remove_file(trash.join("files/a.jpg")).unwrap();
    fs::remove_file(trash.join("info/a.jpg.trashinfo")).unwrap();
    let mut seen = Default::default();
    let stopped = trash::open(&db, &f.desk(), &AtomicBool::new(true), &mut seen);
    assert!(stopped.unwrap().is_none());
    assert_eq!(seen.gone.len(), 1);
    assert_eq!(number(&db, "SELECT count(*) FROM item"), 0);
}

/// An error in the delete of one entry stops no other entry, and the hashes of the others come for the purge.
#[test]
fn an_error_in_a_delete_loses_no_hash() {
    let f = Fix::new("delete-error");
    let db = f.db();
    let ids = ["a.jpg", "b.jpg", "c.jpg"].map(|r| {
        f.put(r, r.as_bytes());
        add(&f, &db, &[r], &[])
    });
    assert_eq!(trash::trash(&db, &f.desk(), &ids).unwrap(), done(&ids));
    let p = page(&db, &f.desk());
    let rename = |from: &str, to: &str| {
        let sql = format!("ALTER TABLE {from} RENAME TO {to}");
        write(&db, move |c| c.execute_batch(&sql)).unwrap();
    };
    // The database has an error only while the second entry has its turn.
    let step = |n| match n {
        1 => rename("trash_file", "away"),
        2 => rename("away", "trash_file"),
        _ => {}
    };
    let out = trash::delete(&db, &p, &[0, 1, 2], &NO, step).unwrap();
    assert_eq!((out.done, out.gone.len()), (vec![0, 2], 2));
    assert_eq!((out.failed.len(), out.failed[0].0), (1, 1));
}

/// The cache has one thumbnail for each content. It stays while the library has another photo with the content of the deleted one.
/// Control: the hash comes when the last photo with this content goes.
#[test]
fn a_photo_with_the_same_content_keeps_its_thumbnail() {
    let f = Fix::new("same-content");
    let db = f.db();
    let [a, b] = ["a.jpg", "b.jpg"].map(|r| {
        f.put(r, r.as_bytes());
        add(&f, &db, &[r], &[])
    });
    let same =
        "UPDATE file SET sha256 = (SELECT sha256 FROM file WHERE rel_path = CAST('a.jpg' AS BLOB))";
    assert_eq!(write(&db, |c| c.execute(same, [])).unwrap(), 2);
    for (id, hashes) in [(a, 0), (b, 1)] {
        assert_eq!(trash::trash(&db, &f.desk(), &[id]).unwrap(), done(&[id]));
        let out = trash::delete(&db, &page(&db, &f.desk()), &[0], &NO, |_| {}).unwrap();
        assert_eq!((out.done, out.gone.len()), (vec![0], hashes), "item {id}");
    }
}

/// The file manager moves a photo from the library folder to the trash. The page knows the photo, and its restore gives the rating back.
/// Control: a photo with one version left in the library, and a photo with another content, stay as they are.
#[test]
fn a_photo_that_the_file_manager_deleted_comes_back_with_its_rating() {
    let f = Fix::new("claim");
    let db = f.db();
    for r in ["a.jpg", "b1.jpg", "b2.jpg", "c.jpg"] {
        f.put(r, r.as_bytes());
    }
    let a = add(&f, &db, &["a.jpg"], &[]);
    let b = add(&f, &db, &["b1.jpg", "b2.jpg"], &[]);
    let c = add(&f, &db, &["c.jpg"], &[]);
    f.put("c.jpg", b"new content");
    for n in ["a.jpg", "b1.jpg", "c.jpg"] {
        f.toss(&f.lib.join(n), n);
    }
    let (p, seen) = look(&db, &f.desk());
    let known: Vec<_> = p.entries.iter().filter_map(|e| e.item).collect();
    assert_eq!((known, p.entries.len()), (vec![a], 3));
    // The library shows its grid again only when a photo left it.
    assert!(seen.claimed && !look(&db, &f.desk()).1.claimed);
    assert_eq!(
        (rating(&db, a), rating(&db, b), rating(&db, c)),
        (None, Some(4), Some(4))
    );
    assert_eq!(restore(&db, &f.desk(), &[a]).unwrap(), done(&[a]));
    assert_eq!(rating(&db, a), Some(4));
    assert_eq!(f.bytes("a.jpg").unwrap(), b"a.jpg");
}

/// The numbered folder of an older version stays as it is next to the new trash, and its item comes back from there with its rating.
#[test]
fn an_item_in_the_old_folder_comes_back() {
    let f = Fix::new("old");
    let db = f.db();
    f.put("d/a.jpg", b"old");
    f.put("d/b.jpg", b"new");
    let a = add(&f, &db, &["d/a.jpg"], &[]);
    let b = add(&f, &db, &["d/b.jpg"], &[]);
    let old = f.lib.join(format!(".vernicia/trash/{a}/d/a.jpg"));
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::rename(f.lib.join("d/a.jpg"), &old).unwrap();
    write(&db, move |c| {
        c.execute("UPDATE item SET trashed_at = 5 WHERE id = ?1", [a])
            .unwrap()
    });
    let desk = Desk::none();
    assert_eq!(trash::trash(&db, &desk, &[b]).unwrap(), done(&[b]));
    assert_eq!(names(&f.lib.join(".vernicia/trash/files")), ["b.jpg"]);
    assert_eq!(refresh(&db, &desk).unwrap(), Refreshed::default());
    let p = page(&db, &desk);
    assert_eq!(
        p.entries.iter().map(|e| e.item).collect::<Vec<_>>(),
        [Some(b)]
    );
    assert_eq!(fs::read(&old).unwrap(), b"old");
    let mut m = restore(&db, &desk, &[a, b]).unwrap();
    m.done.sort_unstable();
    assert_eq!(m, done(&[a, b]));
    assert_eq!((rating(&db, a), rating(&db, b)), (Some(4), Some(4)));
    assert_eq!(f.bytes("d/a.jpg").unwrap(), b"old");
}

/// The user moves a photo from the numbered folder of an older version back to its path. The next start shows it with its rating.
/// Control: before that, a start changes nothing.
#[test]
fn a_photo_that_the_user_takes_out_of_the_old_folder_is_in_the_grid() {
    let f = Fix::new("old-by-hand");
    let db = f.db();
    f.put("d/a.jpg", b"old");
    let a = add(&f, &db, &["d/a.jpg"], &[]);
    let old = f.lib.join(format!(".vernicia/trash/{a}/d/a.jpg"));
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::rename(f.lib.join("d/a.jpg"), &old).unwrap();
    write(&db, move |c| {
        let q = "UPDATE item SET trashed_at = 5 WHERE id = ?1";
        c.execute(q, [a]).unwrap()
    });
    refresh(&db, &f.desk()).unwrap();
    assert_eq!((rating(&db, a), old.is_file()), (None, true), "control");
    fs::rename(&old, f.lib.join("d/a.jpg")).unwrap();
    refresh(&db, &f.desk()).unwrap();
    assert_eq!(rating(&db, a), Some(4));
}

/// With no item in the trash, the look at the start makes no folder and opens no trash: a data folder that cannot be read gives no
/// message.
#[test]
fn a_start_with_nothing_in_the_trash_touches_no_trash() {
    let f = Fix::new("idle");
    let db = f.db();
    f.put("a.jpg", b"a");
    add(&f, &db, &["a.jpg"], &[]);
    assert_eq!(refresh(&db, &f.desk()).unwrap(), Refreshed::default());
    assert!(!f.root.join("data").exists());
}

/// The user empties the trash on the page.
fn delete_all(db: &Db, p: &trash::Page) -> trash::Deleted {
    let all: Vec<usize> = (0..p.entries.len()).collect();
    trash::delete(db, p, &all, &NO, |_| {}).unwrap()
}

/// *Empty Trash* keeps the record of a photo when it is not known where one of its files is: the whole trash is away, the trash is closed,
/// or another file has the name of one version. The entry has a reason, and the entry after it goes. When the old state is back,
/// the restore gives the rating back. Control: with each file in the trash, the record goes.
#[test]
fn empty_trash_keeps_the_record_of_a_file_that_it_cannot_find() {
    for case in ["away", "closed", "part", "deleted"] {
        let f = Fix::new(&format!("unknown-{case}"));
        let db = f.db();
        for r in ["a.jpg", "b.jpg", "a.xmp"] {
            f.put(r, r.as_bytes());
        }
        let a = add(&f, &db, &["a.jpg", "b.jpg"], &["a.xmp"]);
        let desk = f.desk();
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        put(&f.root.join("x.png"), b"x");
        f.toss(&f.root.join("x.png"), "x.png");
        let (bin, side) = (f.root.join("data/Trash"), f.root.join("data/side"));
        let mode = |m| fs::set_permissions(f.files(), fs::Permissions::from_mode(m)).unwrap();
        let keep = f.root.join("keep");
        match case {
            "away" => fs::rename(&bin, &side).unwrap(),
            "closed" => mode(0o000),
            "part" => {
                fs::rename(f.files().join("b.jpg"), &keep).unwrap();
                fs::write(f.files().join("b.jpg"), b"the bytes of another file").unwrap();
            }
            _ => {}
        }
        let p = page(&db, &desk);
        let d = delete_all(&db, &p);
        if case == "closed" {
            mode(0o700);
        }
        let left = number(&db, "SELECT count(*) FROM item");
        assert_eq!(left, i64::from(case != "deleted"), "{case}: {d:?}");
        if case == "deleted" {
            assert_eq!((d.done.len(), d.failed.len()), (2, 0));
            assert_eq!(f.names().0, [""; 0]);
            continue;
        }
        let i = p.entries.iter().position(|e| e.item == Some(a)).unwrap();
        assert_eq!(d.failed.len(), 1, "{case}");
        assert_eq!(d.failed[0].0, i, "{case}");
        assert_eq!(d.done.len(), p.entries.len() - 1, "{case}: the others go");
        match case {
            "away" => fs::rename(&side, &bin).unwrap(),
            "part" => fs::rename(&keep, f.files().join("b.jpg")).unwrap(),
            _ => {}
        }
        assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]), "{case}");
        assert_eq!(rating(&db, a), Some(4), "{case}");
        assert_eq!(f.bytes("b.jpg").unwrap(), b"b.jpg", "{case}");
    }
}

/// The name of a row is free, and the photo is still there. The file manager restored it, and then:
///
/// - `folder`: its folder went to the trash.
/// - `nameless`: its folder went to the trash, and the info file of the folder is bad.
/// - `edited`: a program changed it, and it went to the trash again with another name.
/// - `moved`: the folder of the library had another place, so the photo is at its old path.
/// - `bad`: it went to the trash again with another name and a bad info file.
///
/// In each case the look at the start and *Empty Trash* keep the record. When the photo is at its path again, the item is in the grid with
/// its rating. Control: with nothing of this, the record goes.
#[test]
fn a_photo_that_left_its_name_in_the_trash_keeps_its_record() {
    for case in ["folder", "nameless", "edited", "moved", "bad", "gone"] {
        for page_first in [false, true] {
            let mut f = Fix::new(&format!("left-{case}-{page_first}"));
            let db = f.db();
            put(&f.root.join("a.jpg"), b"foreign");
            f.toss(&f.root.join("a.jpg"), "a.jpg");
            f.put("2024/a.jpg", b"photo");
            f.put("2024/b.jpg", b"second");
            // With the page, one version stays in the trash: the look at the start keeps the item, and only the delete can drop it.
            let rels = ["2024/a.jpg", "2024/b.jpg"];
            let a = add(&f, &db, &rels[..1 + usize::from(page_first)], &[]);
            let desk = f.desk();
            assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
            if !page_first {
                fs::remove_file(f.lib.join("2024/b.jpg")).unwrap();
            }
            fs::remove_file(f.files().join("a.jpg")).unwrap();
            fs::remove_file(f.info().join("a.jpg.trashinfo")).unwrap();
            let old = f.lib.join("2024/a.jpg");
            f.take("a.2.jpg", &old);
            let mut db = db;
            match case {
                "folder" | "nameless" => {
                    f.toss(&f.lib.join("2024"), "2024");
                    if case == "nameless" {
                        fs::write(f.info().join("2024.trashinfo"), b"?").unwrap();
                    }
                }
                "edited" => {
                    fs::write(&old, b"edited later").unwrap();
                    f.toss(&old, "a.jpg");
                }
                "bad" => {
                    f.toss(&old, "a.7.jpg");
                    fs::write(f.info().join("a.7.jpg.trashinfo"), b"?").unwrap();
                }
                "moved" => {
                    drop(db);
                    let new = f.root.join("new");
                    fs::rename(&f.lib, &new).unwrap();
                    fs::create_dir_all(old.parent().unwrap()).unwrap();
                    fs::rename(new.join("2024/a.jpg"), &old).unwrap();
                    f.lib = new;
                    db = f.db();
                }
                _ => fs::remove_file(&old).unwrap(),
            }
            match page_first {
                true => {
                    let p = page(&db, &desk);
                    let i = p.entries.iter().position(|e| e.item == Some(a)).unwrap();
                    let d = trash::delete(&db, &p, &[i], &NO, |_| {}).unwrap();
                    assert_eq!(d.done.len(), usize::from(case == "gone"), "{case}");
                    assert_eq!(f.files().join("b.jpg").exists(), case != "gone", "{case}");
                }
                false => drop(refresh(&db, &desk).unwrap()),
            }
            let left = number(&db, "SELECT count(*) FROM item");
            assert_eq!(left, i64::from(case != "gone"), "{case} {page_first}");
            let now = f.lib.join("2024/a.jpg");
            fs::create_dir_all(now.parent().unwrap()).unwrap();
            match case {
                "folder" | "nameless" => fs::rename(f.files().join("2024/a.jpg"), &now).unwrap(),
                "edited" => fs::rename(f.files().join("a.jpg"), &now).unwrap(),
                "bad" => fs::rename(f.files().join("a.7.jpg"), &now).unwrap(),
                "moved" => fs::rename(&old, &now).unwrap(),
                _ => continue,
            }
            assert_eq!(refresh(&db, &desk).unwrap().moved, done(&[a]), "{case}");
            assert_eq!(rating(&db, a), Some(4), "{case}");
        }
    }
}

/// A version was not in the library folder at the move, so it has no row. It comes back, and the file manager empties the trash: the
/// item is in the grid again with its rating. When it comes back while the page is open, *Empty Trash* does not delete the item. When it is still
/// away, only *Empty Trash* deletes the record, and the page tells that one file is missing. When the file manager moved it to the trash too,
/// the first *Empty Trash* keeps the photo.
#[test]
fn a_version_with_no_row_keeps_the_record() {
    for case in ["start", "page", "tossed", "away"] {
        let f = Fix::new(&format!("no-row-{case}"));
        let db = f.db();
        f.put("a.jpg", b"photo");
        f.put("a.dng", b"raw");
        let a = add(&f, &db, &["a.jpg", "a.dng"], &[]);
        let (raw, side) = (f.lib.join("a.dng"), f.root.join("a.dng"));
        fs::rename(&raw, &side).unwrap();
        let desk = f.desk();
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        match case {
            "start" => {
                fs::rename(&side, &raw).unwrap();
                f.empty();
                let r = refresh(&db, &desk).unwrap();
                assert_eq!((r.moved, r.gone.len()), (done(&[a]), 0));
            }
            "page" => {
                let p = page(&db, &desk);
                assert_eq!(p.entries[0].missing, 1);
                fs::rename(&side, &raw).unwrap();
                let d = delete_all(&db, &p);
                assert_eq!(d.done, []);
                assert_eq!(
                    d.failed,
                    [(0, "it changed after the page showed it".into())]
                );
                assert_eq!(f.names().0, ["a.jpg"]);
                drop(page(&db, &desk));
                assert_eq!(f.bytes("a.jpg").unwrap(), b"photo");
            }
            "tossed" => {
                fs::rename(&side, &raw).unwrap();
                f.toss(&raw, "a.dng");
                let d = delete_all(&db, &page(&db, &desk));
                assert_eq!((d.done.len(), d.failed.len()), (1, 1));
                assert_eq!(f.names().0, ["a.jpg"], "the RAW file has its own entry");
                assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]));
            }
            _ => {
                f.empty();
                assert_eq!(refresh(&db, &desk).unwrap(), Refreshed::default());
                let p = page(&db, &desk);
                assert_eq!(p.entries[0].missing, 2);
                assert_eq!(delete_all(&db, &p).done, [0]);
                assert_eq!(number(&db, "SELECT count(*) FROM item"), 0);
                continue;
            }
        }
        assert_eq!(rating(&db, a), Some(4), "{case}");
    }
}

/// The file manager moved one version to the trash, and the other version is at neither place. The page does not give the item the mark: the
/// photo is an entry with no item, and its delete keeps the record. When the other version comes back, the rating is there.
#[test]
fn a_photo_with_a_version_at_neither_place_gets_no_mark() {
    let f = Fix::new("claim-part");
    let db = f.db();
    f.put("a.jpg", b"photo");
    f.put("a.dng", b"raw");
    let a = add(&f, &db, &["a.jpg", "a.dng"], &[]);
    fs::rename(f.lib.join("a.dng"), f.root.join("a.dng")).unwrap();
    f.toss(&f.lib.join("a.jpg"), "a.jpg");
    let p = page(&db, &f.desk());
    let items: Vec<_> = p.entries.iter().map(|e| e.item).collect();
    assert_eq!(items, [None]);
    assert_eq!(delete_all(&db, &p).done, [0]);
    fs::rename(f.root.join("a.dng"), f.lib.join("a.dng")).unwrap();
    assert_eq!(refresh(&db, &f.desk()).unwrap(), Refreshed::default());
    assert_eq!(rating(&db, a), Some(4));
}

/// Another file has the name of one version in the trash. The restore brings the other version back and names the one that stays. Its row
/// stays too. When its file is there again, the next look brings it to its path. A second delete of the photo before that also keeps the row.
#[test]
fn a_version_that_the_restore_cannot_find_comes_back_later() {
    for again in [false, true] {
        let f = Fix::new(&format!("later-{again}"));
        let db = f.db();
        f.put("a.jpg", b"photo");
        f.put("b.jpg", b"second");
        let a = add(&f, &db, &["a.jpg", "b.jpg"], &[]);
        let desk = f.desk();
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        let (name, keep) = (f.files().join("b.jpg"), f.root.join("keep.jpg"));
        fs::rename(&name, &keep).unwrap();
        fs::write(&name, b"the bytes of another file").unwrap();
        let m = restore(&db, &desk, &[a]).unwrap();
        assert_eq!(m.done, [a]);
        assert_eq!(rating(&db, a), Some(4));
        assert_eq!(number(&db, "SELECT count(*) FROM trash_file"), 1);
        assert!(
            m.failed.len() == 1 && m.failed[0].1.starts_with("b.jpg: "),
            "{m:?}"
        );
        refresh(&db, &desk).unwrap();
        assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]), "again");
        assert_eq!(number(&db, "SELECT count(*) FROM trash_file"), 1);
        let p = page(&db, &desk);
        assert!(
            p.entries.iter().all(|e| e.item.is_none()),
            "{:?}",
            p.entries
        );
        drop(p);
        if again {
            assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
            assert_eq!(number(&db, "SELECT count(*) FROM trash_file"), 2);
        }
        fs::rename(&keep, &name).unwrap();
        match again {
            true => assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a])),
            false => drop(refresh(&db, &desk).unwrap()),
        }
        assert_eq!(f.bytes("a.jpg").unwrap(), b"photo");
        assert_eq!(f.bytes("b.jpg").unwrap(), b"second");
        assert_eq!(number(&db, "SELECT count(*) FROM trash_file"), 0);
        assert_eq!(rating(&db, a), Some(4));
    }
}

/// The file manager moved a photo and its sidecar to the trash, after another program changed the sidecar. The page has one entry with the two
/// files, and the restore brings the newest sidecar back. Control: an older sidecar with the same first path and a sidecar of no photo stay in
/// the trash.
#[test]
fn a_sidecar_that_the_file_manager_deleted_goes_with_its_photo() {
    let f = Fix::new("claim-side");
    let db = f.db();
    for r in ["a.jpg", "a.xmp", "z.xmp"] {
        f.put(r, r.as_bytes());
    }
    let a = add(&f, &db, &["a.jpg"], &["a.xmp"]);
    f.toss(&f.lib.join("a.xmp"), "a.xmp");
    let info = f.info().join("a.xmp.trashinfo");
    let old = fs::read_to_string(&info).unwrap().replace("2026-", "2025-");
    fs::write(&info, old).unwrap();
    f.put("a.xmp", b"new text");
    for (n, name) in [("a.jpg", "a.jpg"), ("a.xmp", "a.2.xmp"), ("z.xmp", "z.xmp")] {
        f.toss(&f.lib.join(n), name);
    }
    let p = page(&db, &f.desk());
    assert_eq!((p.entries.len(), p.entries[0].item), (1, Some(a)));
    assert_eq!((p.entries[0].size, p.entries[0].missing), (13, 0));
    assert_eq!(restore(&db, &f.desk(), &[a]).unwrap(), done(&[a]));
    assert_eq!(f.bytes("a.xmp").unwrap(), b"new text");
    assert_eq!(f.names().0, ["a.xmp", "z.xmp"]);
    assert_eq!(rating(&db, a), Some(4));
}

/// Something happened to the sidecar of a photo in the trash: the file manager restored it, a program changed it, its info file names another
/// path, or a folder has its name. The delete on the page deletes the photo and its record, and the sidecar stays where it is.
#[test]
fn a_sidecar_does_not_stop_the_delete_of_its_photo() {
    for case in ["restored", "edited", "info", "folder"] {
        let f = Fix::new(&format!("side-{case}"));
        let db = f.db();
        f.put("a.jpg", b"photo");
        f.put("a.xmp", b"side");
        let a = add(&f, &db, &["a.jpg"], &["a.xmp"]);
        let desk = f.desk();
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        let side = f.files().join("a.xmp");
        match case {
            "restored" => f.take("a.xmp", &f.lib.join("a.xmp")),
            "edited" => fs::write(&side, b"longer than before").unwrap(),
            "info" => f.write_info("a.xmp", "/other/a.xmp"),
            _ => {
                fs::remove_file(&side).unwrap();
                put(&side.join("in.txt"), b"in a folder");
            }
        }
        assert_eq!(refresh(&db, &desk).unwrap(), Refreshed::default(), "{case}");
        let mut before = tree(&f.root);
        let d = delete_all(&db, &page(&db, &desk));
        assert_eq!((d.done.len(), d.failed.len()), (1, 0), "{case}");
        assert_eq!(number(&db, "SELECT count(*) FROM item"), 0, "{case}");
        let after = tree(&f.root);
        before.retain(|p, _| {
            !p.starts_with(f.lib.join(".vernicia")) && !p.starts_with(f.root.join("state"))
        });
        let gone: Vec<_> = before
            .iter()
            .filter(|(p, b)| after.get(*p) != Some(b))
            .map(|(p, _)| p.clone())
            .collect();
        assert_eq!(
            gone,
            [f.files().join("a.jpg"), f.info().join("a.jpg.trashinfo")],
            "{case}"
        );
    }
}

/// Another program changes the first file of a photo, or its info file, after the page opened. The delete then deletes no file of the
/// photo. A new page has the new state, and its delete works. Control: with no change, the first delete works.
#[test]
fn a_delete_that_stops_deletes_no_file_of_the_photo() {
    for case in ["none", "mode", "link", "info", "no info", "date"] {
        let f = Fix::new(&format!("whole-{case}"));
        let db = f.db();
        let (versions, sides) = (["b.jpg", "b_mod.jpg", "b.dng"], ["b.xmp"]);
        for name in versions.iter().chain(&sides) {
            f.put(name, name.as_bytes());
        }
        let a = add(&f, &db, &versions, &sides);
        let desk = f.desk();
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        let old = page(&db, &desk);
        let (file, info) = (f.files().join("b.jpg"), f.info().join("b.jpg.trashinfo"));
        match case {
            "mode" => fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap(),
            "link" => fs::hard_link(&file, f.root.join("backup.jpg")).unwrap(),
            "info" => fs::write(&info, "garbage").unwrap(),
            "no info" => fs::remove_file(&info).unwrap(),
            "date" => {
                let text = fs::read_to_string(&info).unwrap();
                fs::write(&info, text.replace("DeletionDate=", "DeletionDate=X")).unwrap();
            }
            _ => {}
        }
        if case != "none" {
            let before = f.names();
            let d = delete_all(&db, &old);
            let why = "it changed after the page showed it".to_owned();
            assert_eq!((d.done, d.failed), (vec![], vec![(0, why)]), "{case}");
            assert_eq!(f.names(), before, "{case}");
        }
        let new = page(&db, &desk);
        assert_eq!(new.entries.len(), 1, "{case}");
        let d = delete_all(&db, if case == "none" { &old } else { &new });
        assert_eq!((d.done, d.failed), (vec![0], vec![]), "{case}");
        assert!(f.names().0.is_empty(), "{case}");
        assert_eq!(number(&db, "SELECT count(*) FROM item"), 0, "{case}");
    }
}

/// A program gives the original of a photo another first path. The page then shows it as an entry of its own, and *Empty Trash* deletes it.
/// The entry of the photo stays, and its reason does not say that nothing of the photo is deleted.
#[test]
fn the_reason_of_a_photo_that_stays_is_true() {
    let f = Fix::new("part-as-other");
    let (db, desk) = (f.db(), f.desk());
    f.put("a.jpg", b"a");
    f.put("a_mod.jpg", b"edited");
    let a = add(&f, &db, &["a.jpg", "a_mod.jpg"], &[]);
    assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
    f.write_info("a.jpg", "/other/a.jpg");
    let p = page(&db, &desk);
    let at = |item| p.entries.iter().position(|e| e.item == item).unwrap();
    let d = delete_all(&db, &p);
    let why = "vernicia cannot find each file of this photo, so this entry stays".to_owned();
    assert_eq!(
        (d.done, d.failed),
        (vec![at(None)], vec![(at(Some(a)), why)])
    );
    assert_eq!(f.names().0, ["a_mod.jpg"]);
}

/// A copy of a photo in the trash is at its library path, with the same size and time. The delete keeps the record and the file, because
/// the copy would lose its rating. It also keeps them when it cannot read the folder of the copy. Control: without the copy, the delete works.
#[test]
fn a_copy_in_the_library_keeps_the_record() {
    let f = Fix::new("copy-back");
    let (db, desk) = (f.db(), f.desk());
    f.put("d/a.jpg", b"a");
    let a = add(&f, &db, &["d/a.jpg"], &[]);
    assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
    let (from, copy) = (f.files().join("a.jpg"), f.lib.join("d/a.jpg"));
    fs::create_dir_all(f.lib.join("d")).unwrap();
    fs::copy(&from, &copy).unwrap();
    let time = fs::metadata(&from).unwrap().modified().unwrap();
    let file = fs::File::options().write(true).open(&copy).unwrap();
    file.set_modified(time).unwrap();
    let d = delete_all(&db, &page(&db, &desk));
    assert!(d.done.is_empty(), "{d:?}");
    assert!(d.failed[0].1.contains("a copy of this photo"), "{d:?}");
    assert!(from.exists() && copy.exists());
    let mode = |m| fs::set_permissions(f.lib.join("d"), fs::Permissions::from_mode(m)).unwrap();
    mode(0);
    let d = delete_all(&db, &page(&db, &desk));
    mode(0o700);
    assert!(d.done.is_empty() && from.exists(), "{d:?}");
    assert!(
        d.failed[0].1.starts_with("d/a.jpg: ") && !d.failed[0].1.contains("os error"),
        "{d:?}"
    );
    assert_eq!(number(&db, "SELECT count(*) FROM item"), 1);
    fs::remove_file(&copy).unwrap();
    assert_eq!(delete_all(&db, &page(&db, &desk)).done, [0]);
    assert_eq!(number(&db, "SELECT count(*) FROM item"), 0);
}

/// After the page opened, the file manager restores a version of a photo and moves it to the trash of the drive. This trash did not exist
/// before (`new`), or its drive is not there at the delete (`unplugged`). The delete keeps the record. Control: the version is deleted.
#[test]
fn a_delete_sees_a_trash_that_came_after_the_page() {
    for case in ["new", "unplugged", "deleted"] {
        let f = Fix::new(&format!("late-trash-{case}"));
        let db = f.db();
        f.drive(&f.root);
        let desk = Desk::new(f.root.join("data"), Some(f.root.join("mounts")));
        f.put("a.jpg", b"a");
        f.put("a_mod.jpg", b"edited");
        let a = add(&f, &db, &["a.jpg", "a_mod.jpg"], &[]);
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        let own = f.root.join(format!(".Trash-{}", uid()));
        let make = || {
            for d in ["files", "info", ""] {
                fs::create_dir_all(own.join(d)).unwrap();
                fs::set_permissions(own.join(d), fs::Permissions::from_mode(0o700)).unwrap();
            }
        };
        if case == "unplugged" {
            make();
        }
        let p = page(&db, &desk);
        make();
        f.take("a_mod.jpg", &own.join("files/a_mod.jpg"));
        let text = "[Trash Info]\nPath=lib/a_mod.jpg\nDeletionDate=2026-01-02T03:04:05\n";
        fs::write(own.join("info/a_mod.jpg.trashinfo"), text).unwrap();
        match case {
            "deleted" => {
                fs::remove_file(own.join("files/a_mod.jpg")).unwrap();
                fs::remove_file(own.join("info/a_mod.jpg.trashinfo")).unwrap();
            }
            "unplugged" => fs::write(f.root.join("mounts"), "").unwrap(),
            _ => {}
        }
        let deleted = case == "deleted";
        let d = delete_all(&db, &p);
        assert_eq!(d.done.len(), usize::from(deleted), "{case}: {d:?}");
        let items = number(&db, "SELECT count(*) FROM item");
        assert_eq!(items, i64::from(!deleted), "{case}");
        assert_eq!(f.files().join("a.jpg").exists(), !deleted, "{case}");
    }
}

/// A photo is in `.Trash-<uid>` of a drive, and this folder is closed. The drive also has an open `.Trash/<uid>` with no file of this name. The
/// delete keeps the record. Control: with both folders open, the delete works.
#[test]
fn a_closed_trash_next_to_an_open_one_keeps_the_record() {
    for closed in [true, false] {
        let f = Fix::new(&format!("closed-next-{closed}"));
        let db = f.db();
        let desk = f.drive(&f.root);
        f.put("a.jpg", b"a");
        let a = add(&f, &db, &["a.jpg"], &[]);
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        let own = f.root.join(format!(".Trash-{}/files", uid()));
        assert!(own.join("a.jpg").exists());
        let mode = |p: &Path, m| fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
        let shared = f.root.join(".Trash");
        let mine = shared.join(uid().to_string());
        for d in ["files", "info"] {
            fs::create_dir_all(mine.join(d)).unwrap();
            mode(&mine.join(d), 0o700);
        }
        mode(&mine, 0o700);
        mode(&shared, 0o1777);
        if closed {
            mode(&own, 0);
        }
        let d = delete_all(&db, &page(&db, &desk));
        mode(&own, 0o700);
        assert_eq!(d.done.len(), usize::from(!closed), "{d:?}");
        let items = number(&db, "SELECT count(*) FROM item");
        assert_eq!(items, i64::from(closed));
        assert_eq!(own.join("a.jpg").exists(), closed);
        // The user can look into the folder of the reason.
        assert!(d.failed.iter().all(|f| f.1.contains("/.Trash-")), "{d:?}");
    }
}

/// The user deleted the trash folder, and a program made a new one. The look at the start keeps the record, and a delete on the page drops it.
/// Controls: with no trash folder, and with the photo in the new trash under another name and size, the delete keeps the record.
#[test]
fn a_new_trash_folder_does_not_keep_a_record_for_ever() {
    for case in ["new", "none", "again"] {
        let f = Fix::new(&format!("new-trash-{case}"));
        let db = f.db();
        f.put("a.jpg", b"photo");
        f.put("a.xmp", b"side");
        let a = add(&f, &db, &["a.jpg"], &["a.xmp"]);
        let desk = f.desk();
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        fs::remove_dir_all(f.root.join("data/Trash")).unwrap();
        if case != "none" {
            fs::create_dir_all(f.files()).unwrap();
            fs::create_dir_all(f.info()).unwrap();
        }
        if case == "again" {
            f.put("a.jpg", b"photo with an edit");
            f.toss(&f.lib.join("a.jpg"), "a.2.jpg");
        }
        assert_eq!(refresh(&db, &desk).unwrap(), Refreshed::default(), "{case}");
        let p = page(&db, &desk);
        let i = p.entries.iter().position(|e| e.item == Some(a)).unwrap();
        let d = trash::delete(&db, &p, &[i], &NO, |_| {}).unwrap();
        assert_eq!(d.done.len(), usize::from(case == "new"), "{case}: {d:?}");
        let left = number(&db, "SELECT count(*) FROM item");
        assert_eq!(left, i64::from(case != "new"), "{case}");
    }
}

/// A file system with no birth time cannot tell that the trash is the one of the row. The look at the start keeps the record, and a delete
/// on the page drops it. Control: the library folder has another place, so the page keeps the record too.
#[test]
fn a_delete_works_with_no_birth_time() {
    for moved in [false, true] {
        let mut f = Fix::new(&format!("no-birth-{moved}"));
        let mut db = f.db();
        f.put("a.jpg", b"photo");
        let a = add(&f, &db, &["a.jpg"], &[]);
        let desk = f.desk();
        assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
        write(&db, |c| {
            c.execute("UPDATE trash_file SET folder = NULL", [])
                .unwrap()
        });
        f.empty();
        if moved {
            drop(db);
            let new = f.root.join("new");
            fs::rename(&f.lib, &new).unwrap();
            f.lib = new;
            db = f.db();
        }
        assert_eq!(refresh(&db, &desk).unwrap(), Refreshed::default());
        let d = delete_all(&db, &page(&db, &desk));
        assert_eq!(d.done.len(), usize::from(!moved), "{d:?}");
        let left = number(&db, "SELECT count(*) FROM item");
        assert_eq!(left, i64::from(moved));
    }
}

/// Other users can change the trash folder after the move. The restore and the delete then change nothing and tell the reason. Control: with the
/// old mode, the restore works.
#[test]
fn a_trash_that_others_can_change_later_is_not_used() {
    let f = Fix::new("exposed-later");
    let db = f.db();
    f.put("a.jpg", b"photo");
    let a = add(&f, &db, &["a.jpg"], &[]);
    let desk = f.desk();
    assert_eq!(trash::trash(&db, &desk, &[a]).unwrap(), done(&[a]));
    let mode = |m| fs::set_permissions(f.files(), fs::Permissions::from_mode(m)).unwrap();
    mode(0o777);
    let before = tree(&f.root.join("data"));
    let why = "other users can change its trash folder";
    let m = restore(&db, &desk, &[a]).unwrap();
    assert_eq!(m.failed, [(a, format!("a.jpg: {why}"))]);
    let d = delete_all(&db, &page(&db, &desk));
    assert_eq!(d.failed, [(0, why.to_owned())]);
    assert_eq!(tree(&f.root.join("data")), before);
    mode(0o700);
    assert_eq!(restore(&db, &desk, &[a]).unwrap(), done(&[a]), "control");
    assert_eq!(rating(&db, a), Some(4));
}

/// The page tells beside its entries: the places with no look, the counts of each trash and what the look at the start changed. It opens the
/// picture of an entry.
#[test]
fn the_page_tells_what_it_read() {
    let f = Fix::new("page-parts");
    let db = f.db();
    for r in ["a.jpg", "b.jpg"] {
        f.put(r, r.as_bytes());
    }
    let ids = ["a.jpg", "b.jpg"].map(|r| add(&f, &db, &[r], &[]));
    fs::create_dir(f.root.join(".Trash")).unwrap();
    let desk = f.drive(&f.root);
    assert_eq!(trash::trash(&db, &desk, &ids).unwrap(), done(&ids));
    let own = f.root.join(format!(".Trash-{}", uid()));
    fs::rename(own.join("files/b.jpg"), f.lib.join("b.jpg")).unwrap();
    put(&own.join("files/note.txt"), b"note");
    let (p, seen) = look(&db, &desk);
    let no_look = [(f.root.join(".Trash"), "it has no sticky bit".to_owned())];
    assert_eq!(p.refused(), no_look);
    let parts: Vec<_> = p.parts.iter().map(|(at, p)| (&**at, p.others)).collect();
    assert_eq!(parts, [(&*own, 1)]);
    assert_eq!(seen.moved, done(&ids[1..]));
    let mut bytes = String::new();
    std::io::Read::read_to_string(&mut p.open(0).unwrap(), &mut bytes).unwrap();
    assert_eq!((bytes.as_str(), p.entries.len()), ("a.jpg", 1));
}

/// The page shows the current version of a photo, and it gives the place of the file only while the file is the one of the page. The hash
/// of the import comes only with the content of the import. A file that the library does not know has no hash.
#[test]
fn the_page_gives_the_place_of_the_file_that_it_shows() {
    let f = Fix::new("page-place");
    let (db, desk) = (f.db(), f.desk());
    for r in ["a.jpg", "a_edit.jpg", "b.jpg", "c.jpg"] {
        f.put(r, r.as_bytes());
    }
    let a = add(&f, &db, &["a.jpg", "a_edit.jpg"], &[]);
    let b = add(&f, &db, &["b.jpg"], &[]);
    write(&db, move |c| {
        let q = "UPDATE item SET current_version_id = (SELECT id FROM version WHERE item_id = ?1 AND seq = 1) WHERE id = ?1";
        c.execute(q, [a]).unwrap()
    });
    f.put("b.jpg", b"an edit after the import");
    assert_eq!(trash::trash(&db, &desk, &[a, b]).unwrap(), done(&[a, b]));
    f.toss(&f.lib.join("c.jpg"), "c.jpg");
    let p = page(&db, &desk);
    let at = |item, name: &str| {
        let found = |e: &trash::Shown| e.item == item && e.name == name;
        p.entries.iter().position(found).unwrap()
    };
    let (a, b, c) = (
        at(Some(a), "a.jpg"),
        at(Some(b), "b.jpg"),
        at(None, "c.jpg"),
    );
    let sha: [u8; 32] = Sha256::digest(b"a_edit.jpg").into();
    let hash = [a, b, c].map(|i| p.entries[i].sha256);
    assert_eq!(hash, [Some(sha), None, None]);
    let real = f.files().canonicalize().unwrap();
    for (i, name) in [(a, "a_edit.jpg"), (b, "b.jpg"), (c, "c.jpg")] {
        assert_eq!(p.location(i).unwrap(), real.join(name));
        assert_eq!(p.front(i).unwrap().1.name(), name);
    }
    let kind = |i: usize| p.location(i).unwrap_err().kind;
    fs::write(f.files().join("a_edit.jpg"), b"other").unwrap();
    assert_eq!(kind(a), Kind::Unsafe);
    fs::rename(f.files().join("b.jpg"), f.root.join("b.jpg")).unwrap();
    assert_eq!(kind(b), Kind::Io);
    std::os::unix::fs::symlink(f.root.join("b.jpg"), f.files().join("b.jpg")).unwrap();
    assert_eq!(kind(b), Kind::Unsafe);
    assert_eq!(p.location(c).unwrap(), real.join("c.jpg"), "control");
}

/// By hand: the time of the page with many entries, half of them photos of the library.
#[test]
#[ignore = "a measurement"]
fn time_of_the_page() {
    const N: usize = 10_000;
    let f = Fix::new("page-time");
    let (db, desk) = (f.db(), f.desk());
    let (files, info, lib) = (f.files(), f.info(), f.lib.clone());
    write(&db, move |c| {
        let tx = c.transaction().unwrap();
        for id in 1..=N as i64 {
            let rel = format!("2024/{:03}/{id}.jpg", id % 365);
            let name = format!("{id}.jpg");
            put(&files.join(&name), rel.as_bytes());
            let path = lib.join(&rel);
            let text = format!(
                "[Trash Info]\nPath={}\nDeletionDate=2026-01-02T03:04:05\n",
                path.display()
            );
            put(&info.join(format!("{name}.trashinfo")), text.as_bytes());
            if id % 2 == 0 {
                continue;
            }
            let m = fs::metadata(files.join(&name)).unwrap();
            let mtime = m.mtime() * 1_000_000_000 + m.mtime_nsec();
            let q = "INSERT INTO item (id, kind, capture_ts, date_known, day) VALUES (?1, 'photo', 9, 1, 0)";
            tx.execute(q, [id]).unwrap();
            let sha: [u8; 32] = Sha256::digest(&rel).into();
            let q = "INSERT INTO file (id, rel_path, name, size, mtime, sha256, format) VALUES (?1, ?2, 'f', ?3, ?4, ?5, 'jpeg')";
            tx.execute(q, params![id, rel.as_bytes(), m.len() as i64, mtime, sha])
                .unwrap();
            let q = "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, 0, ?1, 0)";
            tx.execute(q, [id]).unwrap();
        }
        tx.commit().unwrap();
    });
    for what in ["with the record of each photo", "again"] {
        let start = std::time::Instant::now();
        let p = page(&db, &desk);
        println!("TIME open {what} {:?}", start.elapsed());
        assert_eq!(p.entries.len(), N);
        assert_eq!(p.entries.iter().filter(|e| e.item.is_some()).count(), N / 2);
    }
}

/// Runs `f` and cancels it when `n` items are done.
fn cancel_at<R>(n: u64, f: impl FnOnce(&Count) -> R) -> R {
    let count = Count::default();
    std::thread::scope(|s| {
        s.spawn(|| {
            while count.get().is_none_or(|(done, _)| done < n) {
                std::thread::yield_now();
            }
            count.cancel_flag().store(true, Ordering::Relaxed);
        });
        f(&count)
    })
}

/// UI-008, LIB-012: a cancel of a move to the trash and of a restore stops between two photos. Each photo, with its version and
/// its sidecar, is complete at one place, and the database agrees. The result names the photos that moved and the others. Control:
/// with no cancel, all of them move.
#[test]
fn a_cancel_stops_between_two_photos() {
    const N: usize = 400;
    let f = Fix::new("cancel-moves");
    let (db, desk) = (f.db(), f.desk());
    let names = |i: usize| ["jpg", "dng", "xmp"].map(|e| format!("2024/{i}.{e}"));
    let ids: Vec<i64> = (0..N)
        .map(|i| {
            let [jpg, dng, xmp] = names(i);
            for rel in [&jpg, &dng, &xmp] {
                f.put(rel, rel.as_bytes());
            }
            add(&f, &db, &[&jpg, &dng], &[&xmp])
        })
        .collect();
    // The number of the photos in the library.
    let agree = |here: &[i64]| {
        for (i, id) in ids.iter().enumerate() {
            let there = names(i).map(|n| f.lib.join(n).exists());
            assert_eq!(there, [here.contains(id); 3], "{i}");
            assert_eq!(rating(&db, *id).is_some(), here.contains(id), "{i}");
        }
        assert_eq!(f.names().0.len(), (N - here.len()) * 3);
        assert_eq!(number(&db, "SELECT count(*) FROM vault_op"), 0);
    };
    let split = |m: &Moved, all: &[i64]| {
        assert!(m.failed.is_empty(), "{:?}", m.failed);
        assert!(!m.done.is_empty() && !m.left.is_empty(), "no cancel");
        assert_eq!([&m.done[..], &m.left].concat(), all);
    };
    let m = cancel_at(1, |c| trash_with(&db, &desk, &ids, c)).unwrap();
    split(&m, &ids);
    agree(&m.left);
    let back = cancel_at(1, |c| restore_with(&db, &desk, &m.done, c)).unwrap();
    split(&back, &m.done);
    agree(&[&m.left[..], &back.done].concat());
    assert_eq!(restore(&db, &desk, &back.left).unwrap(), done(&back.left));
    agree(&ids);
    let all = trash_with(&db, &desk, &ids, &Count::default()).unwrap();
    assert_eq!(all, done(&ids), "control");
}

/// A series of the pictures 0 to 5 with the main picture 2. The picture 4 is in the trash, and 5 is hidden. The picture 6 is in no
/// series.
fn series_of_six(f: &Fix, db: &Db) -> Vec<i64> {
    let ids: Vec<i64> = (0..7)
        .map(|i| {
            let rel = format!("d{i}/{i}.jpg");
            f.put(&rel, rel.as_bytes());
            add(f, db, &[&rel], &[])
        })
        .collect();
    let set = ids[..6].to_vec();
    write(db, move |c| {
        let q = "INSERT INTO burst (id, cover_id) VALUES (1, ?1)";
        c.execute(q, [set[0]]).unwrap();
        for id in &set {
            let q = "UPDATE item SET burst_id = 1 WHERE id = ?1";
            c.execute(q, [id]).unwrap();
        }
        let q = "UPDATE item SET hidden = 1 WHERE id = ?1";
        c.execute(q, [set[5]]).unwrap();
    });
    set_cover(db, ids[2], ids[0]).unwrap();
    trash::trash(db, &f.desk(), &[ids[4]]).unwrap();
    ids
}

/// Each item with the main picture of its series, 0 for no series, and if it is in the trash.
fn sets(db: &Db) -> Vec<(i64, i64, bool)> {
    let r = db.reader().unwrap();
    let q = "SELECT i.id, coalesce(b.cover_id, 0), i.trashed_at IS NOT NULL FROM item i \
             LEFT JOIN burst b ON b.id = i.burst_id ORDER BY i.id";
    let mut s = r.prepare(q).unwrap();
    let rows = s.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)));
    rows.unwrap().map(Result::unwrap).collect()
}

/// VIEW-032: the other pictures of a series go to the trash, and the main picture stays in the library. A hidden picture stays too.
/// The Undo brings them back into the series with the same main picture. A picture that cannot move stays in the series, with its
/// reason. A frame that came into the series after the trash keeps its place at the Undo. A picture that was in the trash before the
/// command does not join a series again, and no picture joins a series that gets too large. Control: a restore with no series
/// leaves each picture on its own.
#[test]
fn the_other_pictures_of_a_series_go_and_come_back() {
    let f = Fix::new("others");
    let (db, desk) = (f.db(), f.desk());
    let ids = series_of_six(&f, &db);
    let before = (sets(&db), tree(&f.lib.join("d2")));
    let others = [ids[0], ids[1], ids[3]];
    let count = Count::default();

    let mut m = trash_others(&db, &desk, ids[2], &count).unwrap();
    m.done.sort_unstable();
    assert_eq!((&m.done[..], m.failed.len()), (&others[..], 0));
    assert_eq!(f.names().0, ["0.jpg", "1.jpg", "3.jpg", "4.jpg"]);
    for i in [2, 5, 6] {
        assert!(f.bytes(&format!("d{i}/{i}.jpg")).is_some(), "{i}");
    }
    let series = m.series.unwrap();
    let back = restore_others(&db, &desk, &m.done, &series, &count).unwrap();
    assert_eq!(back, done(&others));
    assert_eq!((sets(&db), tree(&f.lib.join("d2"))), before);

    // The hidden picture must not hold the series together.
    write(&db, |c| {
        c.execute("DELETE FROM item WHERE hidden = 1", []).unwrap()
    });
    let mut before = sets(&db);
    before[4] = (ids[4], 0, false);
    let m = trash_others(&db, &desk, ids[2], &count).unwrap();
    restore(&db, &desk, &m.done).unwrap();
    assert!(sets(&db).iter().all(|s| s.1 == 0), "control");
    let again = trash_with(&db, &desk, &m.done, &count).unwrap();
    restore(&db, &desk, &[ids[4]]).unwrap();
    let series = m.series.unwrap();
    restore_others(&db, &desk, &again.done, &series, &count).unwrap();
    assert_eq!(sets(&db), before);

    let mode = |m| fs::set_permissions(f.lib.join("d1"), fs::Permissions::from_mode(m)).unwrap();
    mode(0o555);
    let m = trash_others(&db, &desk, ids[2], &count);
    mode(0o755);
    let mut m = m.unwrap();
    m.done.sort_unstable();
    assert_eq!(m.done, [ids[0], ids[3]]);
    assert_eq!((m.failed.len(), m.failed[0].0), (1, ids[1]), "{m:?}");
    let now = sets(&db);
    let place = |i: usize| now.iter().find(|s| s.0 == ids[i]).unwrap();
    assert_eq!([place(1).1, place(2).1], [ids[2]; 2], "still a series");
    let series = m.series.unwrap();
    restore_others(&db, &desk, &m.done, &series, &count).unwrap();
    assert_eq!(sets(&db), before);

    let m = trash_others(&db, &desk, ids[2], &count).unwrap();
    let (main, late) = (ids[2], ids[6]);
    write(&db, move |c| {
        let q = "INSERT INTO burst (id, cover_id) VALUES (9, ?1)";
        c.execute(q, [main]).unwrap();
        let q = "UPDATE item SET burst_id = 9 WHERE id IN (?1, ?2)";
        c.execute(q, [main, late]).unwrap();
    });
    let series = m.series.unwrap();
    restore_others(&db, &desk, &m.done, &series, &count).unwrap();
    let all = sets(&db);
    assert!(
        all.iter().all(|s| (s.1 == main) == (s.0 != ids[4])),
        "{all:?}"
    );

    let m = trash_others(&db, &desk, main, &count).unwrap();
    write(&db, move |c| {
        let q = "INSERT INTO burst (id, cover_id) VALUES (10, ?1)";
        c.execute(q, [main]).unwrap();
        c.execute("UPDATE item SET burst_id = 10 WHERE id = ?1", [main])
            .unwrap();
        let q = "WITH RECURSIVE n (i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 998) \
                 INSERT INTO item (kind, capture_ts, date_known, day, burst_id) SELECT 'photo', 9, 1, 0, 10 FROM n";
        c.execute(q, []).unwrap();
    });
    let series = m.series.unwrap();
    let back = restore_others(&db, &desk, &m.done, &series, &count).unwrap();
    assert_eq!(back, done(&m.done));
    let full = "SELECT count(*) FROM item WHERE burst_id IS NOT NULL";
    assert_eq!(number(&db, full), 999, "too large");
}

/// VIEW-032: the command takes nothing when the series is not the one that the user saw: another main picture, a picture that is in
/// no series, and a lock at work on the main picture or on a frame. It is the same when the change comes after the read of the
/// frames and before the first move. No file moves, and the database stays. A second series with the same main picture, which only
/// a damaged database has, keeps its picture. Control: with no change, the frames go.
#[test]
fn a_changed_series_loses_no_picture() {
    let f = Fix::new("others-changed");
    let (db, desk) = (Arc::new(f.db()), f.desk());
    let ids = series_of_six(&f, &db);
    let (files, before) = (tree(&f.root), sets(&db));
    let same = |what: &str| {
        let now = tree(&f.lib);
        let old = files.iter().filter(|(p, _)| p.starts_with(&f.lib));
        let photo = |p: &&PathBuf| p.extension().is_some_and(|e| e == "jpg");
        assert!(
            now.keys().filter(photo).eq(old.map(|o| o.0).filter(photo)),
            "{what}"
        );
        assert_eq!(f.names().0, ["4.jpg"], "{what}");
    };
    for wrong in [ids[0], ids[6], ids[4], 99_999] {
        assert!(trash_others(&db, &desk, wrong, &Count::default()).is_err());
        same("no main picture");
    }
    let lock = |i: usize| {
        format!(
            "INSERT INTO vault_op (direction, item_id, store_id, step) VALUES ('lock', {}, zeroblob(16), 'planned')",
            ids[i]
        )
    };
    let unlock = "DELETE FROM vault_op";
    let cover = |i: usize| format!("UPDATE burst SET cover_id = {}", ids[i]);
    let leave = format!("UPDATE item SET burst_id = NULL WHERE id = {}", ids[1]);
    let join = format!("UPDATE item SET burst_id = 1 WHERE id = {}", ids[1]);
    for (on, off) in [
        (cover(0), cover(2)),
        (lock(2), unlock.into()),
        (lock(1), unlock.into()),
        (leave, join),
    ] {
        let sql = |db: &Db, q: String| write(db, move |c| c.execute_batch(&q).unwrap());
        // The count starts after the read of the frames.
        let count = Count::default();
        let (d, q) = (Arc::clone(&db), on.clone());
        count.on_start(move || sql(&d, q.clone()));
        let r = trash_others(&db, &desk, ids[2], &count);
        assert!(r.is_err(), "{on}: {r:?}");
        same(&on);
        sql(&db, off);
        assert_eq!(sets(&db), before, "{on}");
    }
    let (main, other) = (ids[2], ids[6]);
    write(&db, move |c| {
        c.execute_batch("DROP TRIGGER burst_insert_check").unwrap();
        let q = "INSERT INTO burst (id, cover_id) VALUES (2, ?1)";
        c.execute(q, [main]).unwrap();
        c.execute("UPDATE item SET burst_id = 2 WHERE id = ?1", [other])
            .unwrap();
    });
    let mut m = trash_others(&db, &desk, ids[2], &Count::default()).unwrap();
    m.done.sort_unstable();
    assert_eq!(m.done, [ids[0], ids[1], ids[3]], "control");
}
