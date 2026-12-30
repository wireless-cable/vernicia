//! Fixture folders in `TMPDIR` or in the target folder only. Each test finds its trash folders through [`Fix::find`], which proves that no
//! other folder is in the result.

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

use super::*;

static NO_CANCEL: AtomicBool = AtomicBool::new(false);
const GO: &AtomicBool = &NO_CANCEL;

type Hook = Box<dyn FnMut(&str)>;

thread_local! {
    /// What another program does at a named place of the code, in this thread.
    static HOOK: std::cell::RefCell<Option<Hook>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn hook(at: &str) {
    if let Some(mut f) = HOOK.take() {
        f(at);
        HOOK.set(Some(f));
    }
}

/// `data` is the data folder, and `drive` is the top folder of a drive.
struct Fix {
    root: PathBuf,
    uid: u32,
}

impl Drop for Fix {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Fix {
    fn new(name: &str) -> Self {
        // The sandbox scripts set TMPDIR. Without it, the folder is in the target folder.
        let base = std::env::var_os("TMPDIR").map(PathBuf::from).or_else(|| {
            let exe = std::env::current_exe().ok()?;
            Some(exe.ancestors().nth(3)?.join("tmp"))
        });
        let id = std::process::id();
        let root = base.unwrap().join(format!("vernicia-dtrash-{name}-{id}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("data")).unwrap();
        fs::create_dir_all(root.join("drive")).unwrap();
        fs::create_dir_all(root.join("lib")).unwrap();
        let uid = fs::metadata(&root).unwrap().uid();
        Self { root, uid }
    }

    fn drive(&self) -> Drive {
        let point = self.root.join("drive");
        let id = import::mnt_id(import::open_root(&point).unwrap().as_fd()).unwrap();
        Drive { id, point }
    }

    /// The control of each test: each open folder is in the fixture.
    fn find(&self) -> Trashes {
        self.find_on(vec![self.drive()])
    }

    fn find_on(&self, list: Vec<Drive>) -> Trashes {
        let drives = Drives {
            list,
            left_out: Vec::new(),
        };
        let t = Trashes::find(
            &self.root.join("data"),
            self.uid,
            &drives,
            Some(&self.root.join("lib")),
        );
        for x in &t.list {
            assert!(x.top.starts_with(&self.root), "{:?}", x.top);
            for fd in [Some(&x.files), x.info.as_ref()].into_iter().flatten() {
                let p = fs::read_link(format!("/proc/self/fd/{}", fd.as_raw_fd())).unwrap();
                assert!(
                    p.starts_with(fs::canonicalize(&self.root).unwrap()),
                    "{p:?}"
                );
            }
        }
        t
    }

    /// Makes the trash `rel` with its two folders.
    fn trash(&self, rel: &str) -> PathBuf {
        let dir = self.root.join(rel);
        fs::create_dir_all(dir.join("files")).unwrap();
        fs::create_dir_all(dir.join("info")).unwrap();
        dir
    }

    fn home(&self) -> PathBuf {
        self.trash("data/Trash")
    }

    fn own(&self) -> PathBuf {
        self.trash(&format!("drive/.Trash-{}", self.uid))
    }
}

fn info(path: &str, date: &str) -> String {
    format!("[Trash Info]\nPath={path}\nDeletionDate={date}\n")
}

fn put(trash: &Path, name: &str, info: &str) {
    fs::write(trash.join("files").join(name), name).unwrap();
    fs::write(trash.join(format!("info/{name}.trashinfo")), info).unwrap();
}

fn names(l: &Listing) -> Vec<&str> {
    l.entries
        .iter()
        .map(|e| e.name().to_str().unwrap())
        .collect()
}

/// The sums of `others`, `refused` and `left_out`.
fn counts(l: &Listing) -> (u64, u64, u64) {
    assert!(l.parts.iter().all(|p| p.failed.is_none()), "{:?}", l.parts);
    let sum = |f: fn(&Part) -> u64| l.parts.iter().map(f).sum();
    (sum(|p| p.others), sum(|p| p.refused), sum(|p| p.left_out))
}

fn reasons(t: &Trashes) -> Vec<&str> {
    t.refused.iter().map(|r| r.1.as_str()).collect()
}

#[test]
fn the_list_has_the_pictures_of_each_trash_newest_first() {
    let f = Fix::new("list");
    let home = f.home();
    put(
        &home,
        "a.jpg",
        &info("/data/u/a%20b/%C3%A4.JPG", "2026-01-02T03:04:05"),
    );
    // The first name decides, not the name in the trash.
    put(
        &home,
        "x.txt",
        &info("/data/u/clip.mp4", "2026-01-03T00:00:00"),
    );
    put(
        &home,
        "y.jpg",
        &info("/data/u/notes.txt", "2026-01-04T00:00:00"),
    );
    // A name of the first path that is not UTF-8.
    put(&home, "raw.dng", &info("/p/%FF.dng", "2025-01-01T00:00:00"));
    fs::write(home.join("files/lone.2.jpg"), "no info file").unwrap();
    fs::write(
        home.join("info/ghost.jpg.trashinfo"),
        info("/ghost.jpg", "2026-01-01T00:00:00"),
    )
    .unwrap();
    fs::create_dir(home.join("files/folder.jpg")).unwrap();
    fs::write(home.join("files/folder.jpg/in.jpg"), "in").unwrap();
    symlink("a.jpg", home.join("files/link.jpg")).unwrap();
    rustix::fs::mknodat(
        rustix::fs::CWD,
        home.join("files/fifo.jpg"),
        FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    put(
        &f.own(),
        "d.png",
        &info("pictures/d.png", "2026-01-02T12:00:00"),
    );
    fs::create_dir(f.root.join("drive/.Trash")).unwrap();
    fs::set_permissions(
        f.root.join("drive/.Trash"),
        fs::Permissions::from_mode(0o1777),
    )
    .unwrap();
    let shared = f.trash(&format!("drive/.Trash/{}", f.uid));
    put(&shared, "s.heic", &info("s.heic", "2026-01-05T00:00:00"));

    let t = f.find();
    assert_eq!(
        t.list.iter().map(|t| t.place).collect::<Vec<_>>(),
        [Place::Home, Place::Drive, Place::Drive]
    );
    assert!(t.refused.is_empty(), "{:?}", t.refused);
    let l = t.list(GO).unwrap();
    assert_eq!(
        names(&l),
        ["s.heic", "x.txt", "d.png", "a.jpg", "raw.dng", "lone.2.jpg"]
    );
    assert_eq!(counts(&l), (3, 0, 0));
    assert_eq!(l.entries[1].kind, MediaKind::Video);
    assert_eq!(l.entries[2].kind, MediaKind::Photo);
    let full = |i: usize| {
        let e = &l.entries[i];
        t.list[e.trash].top.join(e.first.as_ref().unwrap())
    };
    assert_eq!(full(2), f.root.join("drive/pictures/d.png"));
    assert_eq!(full(3), Path::new("/data/u/a b/ä.JPG"));
    assert_eq!(full(4).as_os_str().as_bytes(), b"/p/\xff.dng");
    assert_eq!(l.entries[3].deleted, Some(1_767_323_045));
    assert_eq!((&l.entries[5].first, l.entries[5].deleted), (&None, None));
    let m = fs::metadata(home.join("files/a.jpg")).unwrap();
    let id = Identity {
        dev: m.dev(),
        ino: m.ino(),
        size: 5,
        mtime_ns: m.mtime() * 1_000_000_000 + m.mtime_nsec(),
        ctime_ns: m.ctime() * 1_000_000_000 + m.ctime_nsec(),
    };
    assert_eq!(l.entries[3].id, id);
    // A cancel gives no list, because a part of it looks like the whole trash.
    assert!(t.list(&AtomicBool::new(true)).is_none());
}

#[test]
fn an_info_file_has_strict_paths_and_dates() {
    let p = |home, v: &str| parse(info(v, "").as_bytes(), home).0;
    for good in ["/a", "/a/.b/c%2Fd.jpg", "/a b", "/a/..b", "/%41"] {
        assert!(p(true, good).is_some(), "{good}");
        assert!(p(false, &good[1..]).is_some(), "{good}");
        assert!(
            p(true, &good[1..]).is_none(),
            "relative in the home trash: {good}"
        );
        assert!(
            p(false, good).is_none(),
            "absolute in the trash of a drive: {good}"
        );
    }
    for bad in [
        "",
        "/",
        "/..",
        "/a/../b",
        "/a/%2e%2E/b",
        "/a%2F..%2fb",
        "/a/./b",
        "/a//b",
        "/a/",
        "/a%00b",
        "/a\0b",
        "/a%",
        "/a%4",
        "/a%zz",
        "/a%+1",
    ] {
        assert_eq!(p(true, bad), None, "{bad:?}");
        assert_eq!(
            p(false, bad.strip_prefix('/').unwrap_or("..")),
            None,
            "{bad:?}"
        );
    }
    assert_eq!(p(false, "%2Fetc/a.jpg"), None);
    let long = |n: usize| format!("/{}", "a".repeat(n - 1));
    assert!(p(true, &long(4096)).is_some());
    assert!(p(true, &long(4097)).is_none());

    let d = |v: &str| parse(info("/a", v).as_bytes(), true).1;
    assert_eq!(d("1970-01-02T00:00:01"), Some(86_401));
    assert_eq!(d("20040831T22:32:08"), d("2004-08-31T22:32:08"));
    assert_eq!(d("2004-08-31T22:32:08"), Some(1_093_991_528));
    for bad in [
        "",
        "T",
        "2026-01-02",
        "2026-02-30T00:00:00",
        "2026-13-01T00:00:00",
        "2026-01-01T24:00:00",
        "2026-01-01T00:60:00",
        "2026-01-01T00:00:60",
        "2026-01-01T00:00:00Z",
        "2026-01-01 00:00:00",
        "9999-01-01T00:00:00",
        "2101-01-01T00:00:00",
        "1969-12-31T23:59:59",
        "-026-01-01T00:00:00",
        "2026-01-01T0a:00:00",
        "ä26-01-01T00:00:00",
    ] {
        assert_eq!(d(bad), None, "{bad:?}");
    }

    // The first line of each key counts, and other lines have no meaning.
    let text = b"[Trash Info]\nX=1\nPath=/one\nPath=/two\n[Other]\nDeletionDate=1970-01-01T00:00:01\nDeletionDate=1970-01-01T00:00:02";
    assert_eq!(parse(text, true), (Some("/one".into()), Some(1)));
    // A bad first line of a key does not give the place to the second one.
    assert_eq!(parse(b"[Trash Info]\nPath=/..\nPath=/two", true).0, None);
    for bad in [
        "",
        "Path=/a",
        "\n[Trash Info]\nPath=/a",
        "[Trash Info] \nPath=/a",
        "[trash info]\nPath=/a",
    ] {
        assert_eq!(parse(bad.as_bytes(), true), (None, None), "{bad:?}");
    }
}

/// A bad info file takes the first path and the date away, and a bad path only the first path. Each file stays in the list by
/// its own name.
#[test]
fn a_hostile_info_file_stops_no_list() {
    let f = Fix::new("info");
    let home = f.home();
    let good = info("/a/good.jpg", "2026-01-01T00:00:00");
    put(&home, "good.jpg", &good);
    put(
        &home,
        "fits.jpg",
        &format!("{good}{}", "x".repeat(16 * 1024 - good.len())),
    );
    put(
        &home,
        "long.jpg",
        &format!("{good}{}", "x".repeat(16 * 1024 + 1 - good.len())),
    );
    put(
        &home,
        "dots.jpg",
        &info("/a/../../etc/x.jpg", "2026-01-01T00:00:00"),
    );
    for (name, i) in [("link.jpg", 0), ("fifo.jpg", 1), ("dir.jpg", 2)] {
        put(&home, name, "");
        let at = home.join(format!("info/{name}.trashinfo"));
        fs::remove_file(&at).unwrap();
        match i {
            0 => symlink("good.jpg.trashinfo", &at).unwrap(),
            1 => rustix::fs::mknodat(
                rustix::fs::CWD,
                &at,
                FileType::Fifo,
                rustix::fs::Mode::from_raw_mode(0o600),
                0,
            )
            .unwrap(),
            _ => fs::create_dir(&at).unwrap(),
        }
    }
    // With the extension of the info file, this name is too long for the file system.
    let long_name = format!("{}.jpg", "n".repeat(251));
    fs::write(home.join("files").join(&long_name), "x").unwrap();
    let l = f.find().list(GO).unwrap();
    assert_eq!(l.entries.len(), 8);
    assert_eq!(counts(&l), (0, 0, 0));
    let first: Vec<&str> = l
        .entries
        .iter()
        .filter(|e| e.first.is_some())
        .map(|e| e.name().to_str().unwrap())
        .collect();
    assert_eq!(first, ["fits.jpg", "good.jpg"]);
    // The date of a bad path is still the date of the delete.
    let dots = l.entries.iter().find(|e| e.name() == "dots.jpg").unwrap();
    assert!(dots.deleted.is_some());
}

#[test]
fn a_link_or_a_wrong_owner_gives_no_trash() {
    // Each link goes to a good trash.
    let own = |f: &Fix| f.own();
    let link = |f: &Fix, at: &Path| {
        let to = f.root.join("moved");
        fs::rename(at, &to).unwrap();
        symlink(&to, at).unwrap();
    };
    for case in [
        "none",
        "trash",
        "files",
        "info",
        "home",
        "shared",
        "shared-uid",
    ] {
        let f = Fix::new(&format!("link-{case}"));
        let shared = f.root.join("drive/.Trash");
        let dir = match case {
            "home" => f.home(),
            "shared" | "shared-uid" => {
                let t = f.trash(&format!("drive/.Trash/{}", f.uid));
                fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
                t
            }
            _ => own(&f),
        };
        put(&dir, "a.jpg", &info("a.jpg", "2026-01-01T00:00:00"));
        assert_eq!(f.find().list.len(), 1, "control: {case}");
        match case {
            "none" => {}
            "files" | "info" => link(&f, &dir.join(case)),
            "shared" => link(&f, &shared),
            _ => link(&f, &dir),
        }
        let t = f.find();
        let want: &[&str] = if case == "none" {
            &[]
        } else {
            &["it is a link or no folder"]
        };
        assert_eq!(reasons(&t), want, "{case}");
        assert_eq!(t.list.len(), usize::from(case == "none"), "{case}");
    }
    // Another user: the names of the folders are right, and the owner is not.
    let f = Fix::new("owner");
    f.home();
    let other = Fix {
        root: f.root.clone(),
        uid: f.uid + 1,
    };
    other.own();
    let t = other.find();
    assert!(t.list.is_empty());
    assert_eq!(reasons(&t), [OTHER_USER, OTHER_USER]);
    std::mem::forget(other);
}

/// The folder `.Trash` with no sticky bit is not used, and `.Trash-<uid>` still is.
#[test]
fn a_shared_trash_needs_the_sticky_bit() {
    let f = Fix::new("sticky");
    let shared = f.trash(&format!("drive/.Trash/{}", f.uid));
    put(&shared, "s.jpg", &info("s.jpg", "2026-01-01T00:00:00"));
    put(&f.own(), "o.jpg", &info("o.jpg", "2026-01-01T00:00:00"));
    fs::set_permissions(
        f.root.join("drive/.Trash"),
        fs::Permissions::from_mode(0o777),
    )
    .unwrap();
    let t = f.find();
    assert_eq!(reasons(&t), ["it has no sticky bit"]);
    assert_eq!(names(&t.list(GO).unwrap()), ["o.jpg"]);
    fs::set_permissions(
        f.root.join("drive/.Trash"),
        fs::Permissions::from_mode(0o1777),
    )
    .unwrap();
    assert_eq!(
        names(&f.find().list(GO).unwrap()),
        ["s.jpg", "o.jpg"],
        "control"
    );
}

#[test]
fn a_trash_can_be_absent_or_not_complete() {
    let f = Fix::new("absent");
    let t = f.find();
    assert!(t.list.is_empty() && t.refused.is_empty());
    assert!(
        !f.root.join("data/Trash").exists(),
        "the search makes no folder"
    );
    // An absent data folder is no error. Each other folder that does not open has a reason.
    let data = f.root.join("data");
    fs::remove_dir(&data).unwrap();
    assert!(f.find().refused.is_empty());
    for (dir, why) in [
        ("data", "it is a link or no folder"),
        ("lib", "No such file"),
        ("drive", "No such file"),
    ] {
        let dir = f.root.join(dir);
        let drive = f.drive();
        match why.starts_with("No") {
            true => fs::remove_dir(&dir).unwrap(),
            false => fs::write(&dir, "a file").unwrap(),
        }
        let t = f.find_on(vec![drive]);
        assert_eq!(t.refused.len(), 1, "{:?}", t.refused);
        assert!(
            t.refused[0].0 == dir && t.refused[0].1.contains(why),
            "{:?}",
            t.refused
        );
        let _ = fs::remove_file(&dir);
        fs::create_dir(&dir).unwrap();
    }
    // No folder `info`: each file is there with no first path.
    let home = f.home();
    put(&home, "a.jpg", &info("/a.jpg", "2026-01-01T00:00:00"));
    fs::remove_dir_all(home.join("info")).unwrap();
    let l = f.find().list(GO).unwrap();
    assert_eq!((names(&l), &l.entries[0].first), (vec!["a.jpg"], &None));
    fs::remove_dir_all(home.join("files")).unwrap();
    let t = f.find();
    assert!(t.list.is_empty());
    assert_eq!(reasons(&t), ["it has no folder “files”"]);
    fs::remove_dir(&home).unwrap();
    // One drive at two mount points, and a drive that another one replaced.
    f.own();
    let d = f.drive();
    assert_eq!(f.find_on(vec![d.clone(), d.clone()]).list.len(), 1);
    let t = f.find_on(vec![Drive { id: d.id + 1, ..d }]);
    assert!(t.list.is_empty());
    assert_eq!(reasons(&t), ["another drive is there now"]);
}

#[test]
fn an_open_gives_the_file_of_the_list_only() {
    let f = Fix::new("open");
    let home = f.home();
    let at = home.join("files/a.jpg");
    let fresh = || {
        let _ = fs::remove_file(&at);
        put(&home, "a.jpg", &info("/a.jpg", "2026-01-01T00:00:00"));
        let t = f.find();
        let e = t.list(GO).unwrap().entries.remove(0);
        (t, e)
    };
    let refused = |t: &Trashes, e: &Entry, why: &str| {
        let err = t.open(e).unwrap_err();
        assert!(err.text.contains(why), "{err}");
        err.kind
    };
    let (t, e) = fresh();
    let mut s = String::new();
    t.open(&e).unwrap().read_to_string(&mut s).unwrap();
    assert_eq!(s, "a.jpg", "control");

    // The same bytes and time in another file.
    let time = fs::metadata(&at).unwrap().modified().unwrap();
    fs::rename(&at, home.join("old")).unwrap();
    fs::write(&at, "a.jpg").unwrap();
    File::options()
        .write(true)
        .open(&at)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert_eq!(refused(&t, &e, "changed"), Kind::Unsafe);
    // The same file through a link.
    fs::remove_file(&at).unwrap();
    symlink(home.join("old"), &at).unwrap();
    assert_eq!(refused(&t, &e, "not a regular file"), Kind::Unsafe);
    fs::remove_file(&at).unwrap();
    assert_eq!(refused(&t, &e, "No such file"), Kind::Io);

    let (t, e) = fresh();
    fs::write(&at, "other").unwrap();
    File::options()
        .write(true)
        .open(&at)
        .unwrap()
        .set_modified(time - std::time::Duration::from_secs(5))
        .unwrap();
    assert_eq!(refused(&t, &e, "changed in the trash"), Kind::Unsafe);
    let (mut t, mut e) = fresh();
    t.uid += 1;
    assert_eq!(refused(&t, &e, OTHER_USER), Kind::Unsafe);
    e.trash = 7;
    assert_eq!(refused(&t, &e, "not there now"), Kind::Io);
}

/// Each value of the identity counts.
#[test]
fn an_open_compares_each_value() {
    let f = Fix::new("identity");
    put(&f.home(), "a.jpg", "");
    let t = f.find();
    let e = t.list(GO).unwrap().entries.remove(0);
    t.open(&e).expect("control");
    let changes: [fn(&mut Identity); 5] = [
        |i| i.dev += 1,
        |i| i.ino += 1,
        |i| i.size += 1,
        |i| i.mtime_ns += 1,
        |i| i.ctime_ns += 1,
    ];
    for (n, change) in changes.iter().enumerate() {
        let mut e = e.clone();
        change(&mut e.id);
        assert!(
            t.open(&e)
                .unwrap_err()
                .text
                .contains("changed in the trash"),
            "{n}"
        );
    }
}

/// A file of another user in a trash of this user: no entry. The info file of another user has no meaning.
#[test]
fn a_file_of_another_user_is_not_listed() {
    let f = Fix::new("file-owner");
    put(&f.home(), "a.jpg", &info("/a.jpg", "2026-01-01T00:00:00"));
    let mut t = f.find();
    let l = t.list(GO).unwrap();
    assert_eq!((l.entries.len(), counts(&l).1), (1, 0), "control");
    assert!(t.list[0].info(OsStr::new("a.jpg"), f.uid).0.is_some());
    t.uid += 1;
    let l = t.list(GO).unwrap();
    assert_eq!((l.entries.len(), counts(&l).1), (0, 1));
    assert_eq!(t.list[0].info(OsStr::new("a.jpg"), t.uid), (None, None));
}

/// The memory of the entries: the room of the `Vec` while it grows, and the room of each text.
fn memory(l: &Listing) -> usize {
    let texts = |e: &Entry| e.name.capacity() + e.first.as_ref().map_or(0, PathBuf::capacity);
    l.entries.capacity() * size_of::<Entry>() * 3 / 2 + l.entries.iter().map(texts).sum::<usize>()
}

/// One cap holds for all trash folders together, for long escaped paths and for many short names.
#[test]
fn a_very_large_trash_has_a_cap() {
    let f = Fix::new("cap");
    for (max, path) in [(40_000, "%61".repeat(3000)), (10_000, "a".into())] {
        for (dir, path) in [
            (f.home(), format!("/{path}.jpg")),
            (f.own(), format!("{path}.jpg")),
        ] {
            for i in 0..40 {
                put(
                    &dir,
                    &format!("{i}.jpg"),
                    &info(&path, "2026-01-01T00:00:00"),
                );
            }
        }
        let t = f.find();
        let l = t.list_max(GO, max).unwrap();
        assert!(memory(&l) <= max, "{} of {max}", memory(&l));
        let n = l.entries.len() as u64;
        assert!(n > 5 && l.parts[0].left_out > 0, "{:?}", l.parts);
        assert_eq!((l.parts[1].left_out, counts(&l)), (40, (0, 0, 80 - n)));
        assert_eq!(
            t.list_max(GO, usize::MAX).unwrap().entries.len(),
            80,
            "control"
        );
    }
}

/// The read of an info file stops after the cap. The reader fails the test when the code asks it for more.
#[test]
fn a_very_long_info_file_is_not_read() {
    struct Endless(u64);
    impl Read for Endless {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.0 += b.len() as u64;
            assert!(self.0 <= INFO_MAX + 1, "it reads too much");
            b.fill(b'x');
            Ok(b.len())
        }
    }
    assert_eq!(read_info(Endless(0)), None);
    assert_eq!(read_info(&b"text"[..]).unwrap(), b"text", "control");
    let f = Fix::new("sparse");
    let home = f.home();
    put(&home, "a.jpg", &info("/a.jpg", "2026-01-01T00:00:00"));
    let file = File::options()
        .write(true)
        .open(home.join("info/a.jpg.trashinfo"))
        .unwrap();
    file.set_len(1 << 40).unwrap();
    let l = f.find().list(GO).unwrap();
    assert_eq!((names(&l), &l.entries[0].first), (vec!["a.jpg"], &None));
}

/// The file manager empties the trash while vernicia reads it: the names that are gone are no error and have no count.
#[test]
fn a_file_that_goes_during_the_list_is_no_error() {
    let f = Fix::new("gone");
    let home = f.home();
    for i in 0..5 {
        put(&home, &format!("{i}.jpg"), "");
    }
    let t = f.find();
    assert_eq!(t.list(GO).unwrap().entries.len(), 5, "control");
    let files = home.join("files");
    HOOK.set(Some(Box::new(move |at| {
        assert_eq!(at, "entry");
        for e in fs::read_dir(&files).unwrap() {
            fs::remove_file(e.unwrap().path()).unwrap();
        }
    })));
    let l = t.list(GO).unwrap();
    HOOK.set(None);
    assert_eq!((l.entries.len(), counts(&l)), (0, (0, 0, 0)));
}

/// Another user puts a folder with no sticky bit at the name `.Trash` directly after the check. The trash comes from the
/// folder that had the check.
#[test]
fn a_shared_trash_that_changes_after_its_check_is_not_used() {
    let f = Fix::new("swap");
    let at = f.root.join("drive/.Trash");
    put(&f.trash(&format!("drive/.Trash/{}", f.uid)), "good.jpg", "");
    fs::set_permissions(&at, fs::Permissions::from_mode(0o1777)).unwrap();
    put(&f.trash(&format!("drive/other/{}", f.uid)), "bad.jpg", "");
    let drive = f.root.join("drive");
    HOOK.set(Some(Box::new(move |place| {
        if place == "sticky" {
            fs::rename(drive.join(".Trash"), drive.join("checked")).unwrap();
            fs::rename(drive.join("other"), drive.join(".Trash")).unwrap();
        }
    })));
    let t = f.find();
    HOOK.set(None);
    assert!(
        !f.root.join("drive/other").exists(),
        "control: the change ran"
    );
    assert_eq!(names(&t.list(GO).unwrap()), ["good.jpg"]);
}

/// A trash where another user can change the names has the mark.
#[test]
fn a_trash_that_others_can_write_has_a_mark() {
    let f = Fix::new("exposed");
    let own = f.own();
    assert!(!f.find().list[0].exposed, "control");
    for dir in ["", "files", "info"] {
        for mode in [0o720, 0o702] {
            let dir = own.join(dir);
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            assert!(f.find().list[0].exposed, "{dir:?} {mode:o}");
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        }
    }
    let shared = f.root.join("drive/.Trash");
    f.trash(&format!("drive/.Trash/{}", f.uid));
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
    let t = f.find();
    assert_eq!(t.list[0].path, shared.join(f.uid.to_string()));
    assert_eq!(t.list[1].path, own);
    assert!(!t.list[0].exposed, "the user owns the shared folder");
    // A test cannot give a folder to another user.
    assert!(owner_is_other(1001, 1000));
    assert!(!owner_is_other(1000, 1000) && !owner_is_other(0, 1000));
}

/// A trash that does not open during the list has its reason, and the other trash is complete.
#[test]
fn a_trash_that_fails_has_its_reason() {
    let f = Fix::new("failed");
    put(&f.home(), "a.jpg", "");
    put(&f.own(), "b.jpg", "");
    let t = f.find();
    let files = f.home().join("files");
    fs::set_permissions(&files, fs::Permissions::from_mode(0o000)).unwrap();
    let l = t.list(GO).unwrap();
    fs::set_permissions(&files, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(names(&l), ["b.jpg"]);
    assert!(
        l.parts[0]
            .failed
            .as_ref()
            .unwrap()
            .contains("Permission denied"),
        "{:?}",
        l.parts
    );
    assert_eq!(l.parts[1], Part::default());
}

/// The mounts that can wait with no end are not in the list, and no path of a drive goes through one.
#[test]
fn drives_that_can_hang_are_left_out() {
    let text = b"\
1 0 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
2 1 0:5 / /run rw - tmpfs tmpfs rw
3 2 8:2 / /run/media/u/a\\040b rw shared:2 master:1 - vfat /dev/sdb1 rw
4 1 0:6 / /srv/nfs rw - nfs4 host:/x rw,hard
5 4 8:3 / /srv/nfs/usb rw - ext4 /dev/sdc1 rw
6 1 8:4 / /srv/nfs-local rw - xfs /dev/sdd1 rw
7 1 8:5 / /mnt/under rw - ext4 /dev/sde1 rw
8 7 0:7 / /mnt/under rw - fuse.sshfs h: rw
9 1 8:6 / /mnt/holds rw - btrfs /dev/sdf1 rw
10 9 0:8 / /mnt/holds/.Trash-1000 rw - cifs //h/x rw
11 1 8:7 / /mnt/normal rw - ntfs3 /dev/sdg1 rw
12 11 0:9 / /mnt/normal/share rw - cifs //h/x rw
13 1 0:10 / /mnt/auto rw - autofs systemd-1 rw
14 13 8:8 / /mnt/auto rw - fuseblk /dev/sdh1 rw
15 1 0:11 / /mnt/new rw - netfs9 x rw
16 1 0:12 / /proc rw - proc proc rw
17 1 8:9 / /mnt/cut rw
18 1 8:10 / /mnt/waits rw - ext4 /dev/sdi1 rw
19 18 0:13 / /mnt/waits/.Trash rw - autofs systemd-1 rw
x 1 8:9 / /mnt/bad rw - ext4 /dev/x rw

";
    let found = drives(text);
    let points: Vec<_> = found.list.into_iter().map(|d| (d.id, d.point)).collect();
    let want = [
        (1, "/"),
        (3, "/run/media/u/a b"),
        (6, "/srv/nfs-local"),
        (11, "/mnt/normal"),
        (14, "/mnt/auto"),
    ];
    assert_eq!(points, want.map(|(i, p)| (i, PathBuf::from(p))));
    // Each other mount has a reason, but not the ones of the system.
    let left: Vec<_> = found
        .left_out
        .iter()
        .map(|l| (l.0.to_str().unwrap(), l.1.starts_with("its path")))
        .collect();
    let want = [
        ("/srv/nfs", false),
        ("/srv/nfs/usb", true),
        ("/mnt/under", true),
        ("/mnt/under", false),
        ("/mnt/holds", true),
        ("/mnt/holds/.Trash-1000", false),
        ("/mnt/normal/share", false),
        ("/mnt/new", false),
        ("/mnt/cut", false),
        ("/mnt/waits", true),
    ];
    assert_eq!(left, want);
    let f = Fix::new("left-out");
    let left = Drives {
        left_out: vec![("/x".into(), "why".into())],
        ..Drives::default()
    };
    let t = Trashes::find(&f.root, f.uid, &left, None);
    assert_eq!(t.refused, left.left_out);
    assert_eq!(drives(b""), Drives::default());
}

const CHILD: &str = "VERNICIA_DTRASH_TEST_CHILD";

/// The child of [`a_real_second_file_system`], in its own mount namespace.
#[test]
fn second_file_system_child() {
    let Some(root) = std::env::var_os(CHILD).map(PathBuf::from) else {
        return;
    };
    let uid = fs::metadata(&root).unwrap().uid();
    let f = std::mem::ManuallyDrop::new(Fix { root, uid });
    // The mount table of the child has the real mount. Only its lines of the fixture count, with a type that has a trash.
    let table = fs::read_to_string("/proc/self/mountinfo").unwrap();
    let line = |p: &str| {
        let at = f.root.join(p);
        let l = table.lines().find(|l| l.split(' ').nth(4) == at.to_str());
        l.expect("the mount is there").to_owned()
    };
    let text = line("drive").replace(" - tmpfs ", " - ext4 ");
    assert_eq!(
        drives(line("drive").as_bytes()),
        Drives::default(),
        "a tmpfs has no trash"
    );
    let d = drives(text.as_bytes()).list;
    assert_eq!(d, [f.drive()]);
    let dev = |p: &str| fs::metadata(f.root.join(p)).unwrap().dev();
    assert_ne!(dev("drive"), dev("data"), "control: two file systems");

    put(&f.home(), "h.jpg", &info("/h.jpg", "2026-01-02T00:00:00"));
    let own = f.own();
    put(&own, "d.jpg", &info("d.jpg", "2026-01-01T00:00:00"));
    // A mount in the trash: one file, and then a folder.
    let bind = |from: &Path, to: &Path| {
        let s = std::process::Command::new("mount")
            .arg("--bind")
            .args([from, to])
            .status();
        assert!(s.unwrap().success());
    };
    fs::write(own.join("files/m.jpg"), "").unwrap();
    bind(
        &f.root.join("data/Trash/files/h.jpg"),
        &own.join("files/m.jpg"),
    );
    let t = f.find_on(d.clone());
    let l = t.list(GO).unwrap();
    assert_eq!((names(&l), counts(&l).1), (vec!["h.jpg", "d.jpg"], 1));
    t.open(&l.entries[1]).unwrap();
    bind(&f.root.join("data/Trash/info"), &own.join("info"));
    let t = f.find_on(d.clone());
    assert_eq!(
        (t.list.len(), reasons(&t)),
        (1, vec!["another drive is mounted in it"])
    );
    let umount = |at: &Path| {
        let s = std::process::Command::new("umount").arg(at).status();
        assert!(s.unwrap().success());
    };
    umount(&own.join("info"));
    // A good trash of another file system in each place that a trash can have.
    let good = f.trash("data/good");
    put(&good, "g.jpg", "");
    let shared = f.root.join("data/shared");
    f.trash(&format!("data/shared/{uid}"));
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o1777)).unwrap();
    let at = f.root.join("drive/.Trash");
    let both = f.trash(&format!("drive/.Trash/{uid}"));
    fs::set_permissions(&at, fs::Permissions::from_mode(0o1777)).unwrap();
    let lib = f.trash("lib/.vernicia/trash");
    let all = f.find_on(d.clone());
    assert_eq!((all.list.len(), all.refused.len()), (4, 0), "control");
    let places = [
        (&good, &own),
        (&good.join("files"), &own.join("files")),
        (&shared, &at),
        (&good, &both),
        (&good, &lib),
        (&good.join("files"), &lib.join("files")),
    ];
    for (from, to) in places {
        bind(from, to);
        let t = f.find_on(d.clone());
        assert_eq!(
            (t.list.len(), reasons(&t)),
            (3, vec!["another drive is mounted in it"]),
            "{to:?}"
        );
        umount(to);
    }
    println!("child: done");
}

/// A drive with a real mount, in a private user and mount namespace. The trash of the drive must be on the drive.
#[test]
fn a_real_second_file_system() {
    // The build sandbox of the Flatpak allows no `unshare`. A failure on another system stays a failure.
    if Path::new("/.flatpak-info").exists() {
        eprintln!("SKIP: no unshare in the Flatpak build sandbox");
        return;
    }
    let f = Fix::new("mount");
    let out = std::process::Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", "mount -t tmpfs tmpfs \"$1/drive\" && exec \"$2\" --exact desktop_trash::tests::second_file_system_child --nocapture", "sh"])
        .arg(&f.root)
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, &f.root)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(text.contains("child: done"), "{text}");
}

/// The module takes each folder from its caller: it has no word that leads to the trash of the user.
#[test]
fn the_module_finds_no_folder_by_itself() {
    let code = include_str!("../desktop_trash.rs");
    let code: String = code
        .lines()
        .filter(|l| !l.trim_start().starts_with("//"))
        .collect();
    for word in [
        "std::env", "env::var", "\"/proc", "geteuid", "getuid", ".local",
    ] {
        assert!(!code.contains(word), "{word}");
    }
    assert!(code.contains("data_home"), "control");
}

/// The own trash in the library has the same layout. The numbered folders of the old layout next to it do not show, and a
/// link in the place of a folder gives no trash.
#[test]
fn the_own_trash_of_a_library_is_a_third_place() {
    let f = Fix::new("own");
    let old = f.root.join("lib/.vernicia/trash/7/2024/05/01");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("old.jpg"), "old").unwrap();
    let t = f.find();
    assert!(t.list.is_empty(), "control: only the old layout");
    assert_eq!(reasons(&t), [""; 0], "the old layout is no fault");
    let own = f.trash("lib/.vernicia/trash");
    put(
        &own,
        "a.jpg",
        &info("2024/05/01/a.jpg", "2026-01-01T00:00:00"),
    );
    put(&own, "b.jpg", &info("/etc/b.jpg", "2026-01-01T00:00:00"));
    let t = f.find();
    assert_eq!(t.list[0].place, Place::Library);
    let l = t.list(GO).unwrap();
    assert_eq!(names(&l), ["a.jpg", "b.jpg"]);
    let first = l.entries[0].first.as_ref().unwrap();
    assert_eq!(
        t.list[0].top.join(first),
        f.root.join("lib/2024/05/01/a.jpg")
    );
    assert_eq!(l.entries[1].first, None, "an absolute path");
    t.open(&l.entries[0]).unwrap();
    let dotv = f.root.join("lib/.vernicia");
    fs::rename(&dotv, f.root.join("moved")).unwrap();
    symlink(f.root.join("moved"), &dotv).unwrap();
    let t = f.find();
    assert!(t.list.is_empty());
    assert_eq!(reasons(&t), ["it is a link or no folder"]);
}

/// The time of a list with 100,000 entries. Run it by hand: `--ignored --nocapture`.
#[test]
#[ignore = "a measurement"]
fn a_list_of_100000() {
    let f = Fix::new("many");
    let home = f.home();
    for i in 0..100_000 {
        put(
            &home,
            &format!("IMG_{i}.jpg"),
            &info(
                &format!("/data/user/Pictures/2024/IMG_{i}.jpg"),
                "2026-01-01T00:00:00",
            ),
        );
    }
    let t = f.find();
    let start = std::time::Instant::now();
    let l = t.list(GO).unwrap();
    println!("{} entries in {:?}", l.entries.len(), start.elapsed());
    assert_eq!(l.entries.len(), 100_000);
}
