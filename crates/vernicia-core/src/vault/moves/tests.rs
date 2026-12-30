//! Tests with generated libraries in temporary folders. The import makes them, so the rows are the real ones.

// Only the feature `it` has the kills at the failpoints.
#![cfg_attr(not(feature = "it"), allow(dead_code, unused_imports))]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Read;
use std::os::fd::{AsRawFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Arc;

use age::secrecy::SecretString;
use rusqlite::Connection;
use rusqlite::types::Value as Sql;
use vernicia_proto::{CaptureTime, Motion, ProbeInfo, Size};

use super::super::NEVER;
use super::super::meta::Value;
use super::super::slots::{FreePassword, new_lock, prepare_library};
use super::*;
use crate::import::{Media, MediaKind, Mode as How, Probe, ProbeError, Request, SIDECAR_MAX};
use crate::pool::Pool;
use crate::thumbs::Place;

mod clean;
mod locked_view;
use clean::{raw, strings};

/// A child process of a test: the root folder. The next variable has its work.
const CHILD: &str = "VERNICIA_MOVES_TEST_CHILD";
const WORK: &str = "VERNICIA_MOVES_TEST_WORK";
const PASSWORD: &str = "the password";
/// 2024-05-01 12:00:00 on the camera clock.
const MAY_1: i64 = 1_714_564_800;

/// The helper of the thumbnails: the start of the file.
struct Fake;

impl thumbs::Generator for Fake {
    fn thumb(
        &mut self,
        file: std::os::fd::BorrowedFd<'_>,
        _: u32,
    ) -> Result<thumbs::Thumb, thumbs::GenError> {
        let mut b = Vec::new();
        File::from(file.try_clone_to_owned().unwrap())
            .take(60)
            .read_to_end(&mut b)
            .unwrap();
        if b.windows(5).any(|w| w == b"NOTHM") {
            return Err(thumbs::GenError::File("no thumbnail".into()));
        }
        Ok(thumbs::Thumb {
            jpeg: [b"THUMB ", &b[..]].concat(),
            phash: [1; 8],
        })
    }
}

/// No helper gives an answer.
struct NoAnswer;

impl Media for NoAnswer {
    fn probe(&self, _: &File) -> Result<Probe, ProbeError> {
        Err(ProbeError::NotDone("no helper".into()))
    }
}

/// The helper of the import. A photo starts with `FAKE <capture time> <tag>`.
impl Media for Fake {
    fn probe(&self, f: &File) -> Result<Probe, ProbeError> {
        use std::os::unix::fs::FileExt;
        let mut head = [0; 64];
        let n = f.read_at(&mut head, 0).unwrap();
        let text = String::from_utf8_lossy(&head[..n]).into_owned();
        let mut words = text.split_whitespace();
        if words.next() != Some("FAKE") {
            return Err(ProbeError::Unsupported);
        }
        let ts = words.next().and_then(|w| w.parse().ok());
        if words.next() == Some("HOLD")
            && let Some(root) = std::env::var_os(CHILD)
        {
            hold(Path::new(&root));
        }
        Ok(Probe {
            kind: MediaKind::Photo,
            format: match text.contains(" raw") {
                true => crate::import::RAW.into(),
                false => "fake".into(),
            },
            info: ProbeInfo {
                size: Size {
                    width: 100,
                    height: 80,
                },
                orientation: 1,
                capture_time: ts.map(|local| CaptureTime {
                    local,
                    offset: None,
                }),
                gps: None,
                make: Some("Maker".into()),
                model: Some("Cam".into()),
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
            phash: text.contains(" pair").then_some(0),
            subsec_ms: None,
            burst_id: None,
            seq_no: None,
            motion: Motion::None,
        })
    }
}

fn photo(ts: i64, tag: &str) -> Vec<u8> {
    format!("FAKE {ts} {tag}\n{}", tag.repeat(300)).into_bytes()
}

/// The folder of one test. `lib` is the library, `src` the source of the imports.
struct World {
    root: PathBuf,
    owner: bool,
}

impl Drop for World {
    fn drop(&mut self) {
        if self.owner && !std::thread::panicking() {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}

struct Open {
    db: Arc<Db>,
    thumbs: Thumbs,
    pool: Arc<Pool>,
}

impl World {
    fn new(name: &str) -> Self {
        // The sandbox scripts set TMPDIR. Without it, the folder is in the target folder.
        let base = std::env::var_os("TMPDIR").map(PathBuf::from).or_else(|| {
            let exe = std::env::current_exe().ok()?;
            // A folder above the test program, in the build output of cargo.
            Some(exe.ancestors().nth(3)?.join("tmp"))
        });
        let root = base
            .expect("a folder for the tests")
            .join(format!("vernicia-moves-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        for d in ["lib", "src", "cache", "state"] {
            fs::create_dir_all(root.join(d)).unwrap();
        }
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        Self { root, owner: true }
    }

    fn at(root: &Path) -> Self {
        Self {
            root: root.to_owned(),
            owner: false,
        }
    }

    fn lib(&self) -> PathBuf {
        self.root.join("lib")
    }

    fn open(&self) -> Open {
        let db = Arc::new(Db::open_at(&self.lib(), &self.root.join("state")).unwrap());
        let pool = Arc::new(Pool::with_helpers(vec![Fake]).unwrap());
        let cache = Thumbs::open(&self.root.join("cache"), thumbs::DEFAULT_CAP, pool).unwrap();
        cache.set_place(thumbs::Place::new(db.library(), &db.library_id().unwrap()));
        Open {
            db,
            thumbs: cache,
            pool: Arc::new(Pool::new(std::num::NonZero::new(2).unwrap()).unwrap()),
        }
    }

    /// Imports `files` as names below the source folder, and empties the source folder.
    fn import(&self, o: &Open, files: &[(&str, Vec<u8>)]) -> import::Report {
        let src = self.root.join("src");
        for (n, b) in files {
            let p = src.join(n);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, b).unwrap();
        }
        let req = Request::new(&src, import::folder_id(&src), How::Copy);
        let r = import::start(o.db.clone(), o.pool.clone(), Arc::new(Fake), req, None)
            .unwrap()
            .wait();
        fs::remove_dir_all(&src).unwrap();
        fs::create_dir(&src).unwrap();
        r
    }

    fn vault(&self) -> Vault {
        let dotv = File::open(self.lib().join(".vernicia")).unwrap();
        Vault::open(dotv.as_fd()).unwrap().expect("a store")
    }

    fn new_lock(&self, o: &Open, password: &str) -> Opened {
        let dotv = File::open(self.lib().join(".vernicia")).unwrap();
        let vault = Vault::open(dotv.as_fd()).unwrap();
        let free = FreePassword::check(vault.as_ref(), secret(password), &NEVER).unwrap();
        let never = Arc::new(AtomicBool::new(false));
        let prepare = || prepare_library(&o.db, &o.thumbs, &never);
        new_lock(dotv.as_fd(), &Key::generate(), free, &prepare, &NEVER)
            .unwrap()
            .opened
    }

    fn opened(&self, password: &str) -> Opened {
        let t = self.vault().try_password(&secret(password), &NEVER);
        t.unwrap().opened.expect("the password opens")
    }

    /// The bytes of each file of the library folder by path, without `.vernicia`.
    fn plains(&self) -> BTreeMap<PathBuf, Vec<u8>> {
        fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
            let Ok(all) = fs::read_dir(dir) else { return };
            for e in all.map(Result::unwrap) {
                let t = e.file_type().unwrap();
                if e.file_name() == ".vernicia" {
                } else if t.is_dir() {
                    walk(root, &e.path(), out);
                } else if t.is_file() {
                    let rel = e.path().strip_prefix(root).unwrap().to_owned();
                    out.insert(rel, fs::read(e.path()).unwrap());
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(&self.lib(), &self.lib(), &mut out);
        out
    }

    /// The decrypted files of each complete item of the store, for the first of `keys` that opens it.
    fn stored(&self, keys: &[&Key]) -> BTreeMap<String, Vec<Vec<u8>>> {
        let v = self.vault();
        let mut out = BTreeMap::new();
        for id in v.ids().unwrap() {
            for key in keys {
                let Ok(meta) = v.read_meta(key, id, &NEVER) else {
                    continue;
                };
                let files: Result<Vec<_>, _> = (0..)
                    .zip(&meta.files)
                    .map(|(n, f)| {
                        let b = Blob {
                            id,
                            part: Part::File(n),
                        };
                        v.read(key, b, &f.digest().unwrap(), Vec::new(), &NEVER)
                    })
                    .collect();
                if let Ok(files) = files {
                    out.insert(id.to_string(), files);
                }
            }
        }
        out
    }

    /// How many times each content is in the library folder and in the store.
    fn count(&self, keys: &[&Key]) -> BTreeMap<Vec<u8>, (usize, usize)> {
        let mut out: BTreeMap<Vec<u8>, (usize, usize)> = BTreeMap::new();
        for b in self.plains().into_values() {
            out.entry(b).or_default().0 += 1;
        }
        for b in self.stored(keys).into_values().flatten() {
            out.entry(b).or_default().1 += 1;
        }
        out
    }

    /// The names in a folder below `.vernicia`.
    fn names(&self, dir: &str) -> Vec<String> {
        let dir = self.lib().join(".vernicia").join(dir);
        fs::read_dir(dir).map_or(Vec::new(), |d| {
            d.map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
    }

    /// No temp file, no journal row, and each file of the store belongs to an item with metadata.
    fn clean(&self, o: &Open) {
        assert_eq!(self.names("vault/tmp"), Vec::<String>::new());
        let temps = self.names("tmp");
        assert!(!temps.iter().any(|n| n.starts_with(TEMP)), "{temps:?}");
        assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0);
        let v = self.vault();
        let ids: BTreeSet<_> = v.ids().unwrap().iter().map(|i| i.to_string()).collect();
        for n in 0..=255u8 {
            for f in self.names(&format!("vault/{}", hex(&[n]))) {
                assert!(ids.contains(f.split('.').next().unwrap()), "{f} has no .m");
            }
        }
    }

    /// Runs `work` in a new process.
    fn child(&self, work: &str, failpoint: &str) -> Output {
        self.command(work, failpoint).output().unwrap()
    }

    fn command(&self, work: &str, failpoint: &str) -> Command {
        let mut c = Command::new(std::env::current_exe().unwrap());
        c.args(["--exact", "vault::moves::tests::child", "--nocapture"])
            .env(CHILD, &self.root)
            .env(WORK, work)
            .env(vernicia_failpoint::ENV, failpoint);
        c
    }

    fn done(&self, work: &str) -> String {
        let out = self.child(work, "");
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success() && text.contains("child: done"),
            "{work}: {text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        quiet(work, &out.stderr);
        text
    }

    fn killed(&self, work: &str, failpoint: &str) {
        let out = self.child(work, failpoint);
        assert_eq!(
            out.status.signal(),
            Some(6),
            "{work} at {failpoint}: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        quiet(&format!("{work} at {failpoint}"), &out.stderr);
    }
}

/// Names, paths, texts and hashes of the pictures of these tests. The tests use no other ones in a file or a row.
fn marks() -> Vec<String> {
    let mut out: Vec<_> = [
        ".jpg",
        ".png",
        ".xmp",
        "2024/",
        "ecret",
        "only here",
        "also there",
        "the album",
        "FAKE",
        "a_modified",
    ]
    .map(str::to_owned)
    .into();
    for tag in ["original", "edited"] {
        out.push(hex(&super::super::tests::sha256(&photo(MAY_1, tag))));
    }
    out
}

/// The log goes to stderr. It has no name, path, text or hash of a picture.
fn quiet(what: &str, log: &[u8]) {
    let text = String::from_utf8_lossy(log);
    for m in marks() {
        assert!(!text.contains(&m), "{what}: the log has {m:?}:\n{text}");
    }
}

fn secret(s: &str) -> SecretString {
    SecretString::from(s.to_owned())
}

fn number(db: &Db, q: &str) -> i64 {
    db.reader().unwrap().query_row(q, [], |r| r.get(0)).unwrap()
}

fn exec(db: &Db, q: &str) {
    let q = q.to_owned();
    write(db, move |tx| tx.execute_batch(&q).map_err(sql)).unwrap();
}

/// The id of the item with a file at the name `name`.
fn item(db: &Db, name: &str) -> i64 {
    let q = format!(
        "SELECT v.item_id FROM version v JOIN file f ON f.id = v.file_id WHERE f.name = '{name}'"
    );
    number(db, &q)
}

fn items(db: &Db) -> Vec<i64> {
    let c = db.reader().unwrap();
    let mut s = c.prepare("SELECT id FROM item ORDER BY id").unwrap();
    s.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// The rows of an item with no value that an unlock changes: no row id and no reference.
fn view(db: &Db, id: i64) -> Vec<String> {
    let rows = rows::read(&db.reader().unwrap(), id).unwrap();
    let mut out = Vec::new();
    for (table, rows) in rows {
        for mut row in rows {
            row.retain(|n, _| n != "id" && (!n.ends_with("_id") || n == "model_id"));
            // An unlock clears the dots.
            row.retain(|n, _| n != "unseen" && n != "changed");
            // The faces task runs again, and a set gets a new number.
            if table != "ai_state" {
                out.push(format!("{table}: {row:?}"));
            }
        }
    }
    out.sort();
    out
}

fn go() -> Stop {
    Stop::default()
}

#[track_caller]
fn lock_ok(o: &Open, key: &Opened, ids: &[i64]) -> Vec<StoreId> {
    let r = lock(&o.db, &o.thumbs, &Fake, key, ids, &go());
    assert!(r.failed.is_empty() && r.stopped.is_none(), "{r:?}");
    r.done.into_iter().map(|d| d.1).collect()
}

#[track_caller]
fn unlock_ok(o: &Open, key: &Opened, ids: &[StoreId]) -> Vec<i64> {
    let r = unlock(&o.db, &o.thumbs, &key.key, ids, &go());
    assert!(r.failed.is_empty() && r.stopped.is_none(), "{r:?}");
    r.done.into_iter().map(|d| d.1).collect()
}

/// The one failure of a lock of `id`.
#[track_caller]
fn lock_fails(o: &Open, key: &Opened, id: i64) -> (Failure, Vec<Note>) {
    let mut r = lock(&o.db, &o.thumbs, &Fake, key, &[id], &go());
    assert!(r.done.is_empty(), "{r:?}");
    let e = r.stopped.or_else(|| r.failed.pop().map(|f| f.1));
    (e.expect("an error"), r.notes)
}

/// One picture with an edited version, a sidecar with a row and one without, and all kinds of rows.
fn rich(w: &World, o: &Open) -> i64 {
    w.import(
        o,
        &[
            ("a.jpg", photo(MAY_1, "original")),
            ("a_modified.jpg", photo(MAY_1, "edited")),
            ("a.jpg.xmp", b"<x>first sidecar</x>".to_vec()),
            ("z.jpg", photo(MAY_1 + 90, "other")),
        ],
    );
    let id = item(&o.db, "a.jpg");
    assert_eq!(id, item(&o.db, "a_modified.jpg"), "one item, two versions");
    fs::write(w.lib().join("2024/05/01/a.xmp"), b"<x>loose sidecar</x>").unwrap();
    let z = item(&o.db, "z.jpg");
    exec(
        &o.db,
        &format!(
            "INSERT INTO tag VALUES (1, 'only here'), (2, 'also there');
             INSERT INTO item_tag VALUES ({id}, 1, 'owner', NULL), ({id}, 2, 'model', 0.5), ({z}, 2, 'owner', NULL);
             INSERT INTO album VALUES (5, 'the album', 77);
             INSERT INTO album_item VALUES (5, {id});
             INSERT INTO trip (id, name, source) VALUES (3, 'secret trip', 'owner');
             INSERT INTO event (id, name, source, trip_id, start_ts) VALUES (4, 'secret event', 'owner', 3, 9);
             INSERT INTO lens VALUES (6, 'L', 'secret lens');
             UPDATE item SET title = 'secret title', description = 'secret words', rating = 4, lat = 1.5, lon = 2.5,
                 event_id = 4, lens_id = 6 WHERE id = {id};
             INSERT INTO person VALUES (8, 'Secret Person'), (9, NULL);
             INSERT INTO face VALUES
                 (1, {id}, 0.1, 0.1, 0.2, 0.2, 0.9, 8, 'accepted', x'0102', 'm'),
                 (2, {id}, 0.3, 0.1, 0.2, 0.2, 0.9, 9, 'proposed', x'0304', 'm');
             INSERT INTO embedding VALUES ({id}, 'm', x'05060708');
             INSERT INTO caption VALUES ({id}, 'm', 'secret caption');
             INSERT OR REPLACE INTO ai_state VALUES ({id}, 'faces', 'done', 'm', 5);
             INSERT INTO history (ts, item_id, field, old_value, new_value, origin) VALUES
                 (11, {id}, 'title', NULL, 'secret old title', 'owner'), (12, {z}, 'title', NULL, 'z', 'owner');
             UPDATE file SET motion_offset = 100, motion_len = 50, motion_still_us = 7 WHERE name = 'a.jpg';
             INSERT OR REPLACE INTO sidecar_outbox VALUES ({id}, 99);"
        ),
    );
    write(&o.db, move |tx| db::refresh_fts(tx, id).map_err(Into::into)).unwrap();
    id
}

const RICH_FILES: usize = 4;

fn fts(db: &Db, word: &str) -> i64 {
    number(
        db,
        &format!("SELECT count(*) FROM item_fts WHERE item_fts MATCH '{word}'"),
    )
}

/// The child processes. It does nothing in a normal run.
#[test]
fn child() {
    let Some(root) = std::env::var_os(CHILD) else {
        return;
    };
    let w = World::at(Path::new(&root));
    let work = std::env::var(WORK).unwrap();
    let (work, arg) = work.split_once(' ').unwrap_or((&work, ""));
    match work {
        "lock" => {
            let o = w.open();
            lock_ok(&o, &w.opened(PASSWORD), &[arg.parse().unwrap()]);
        }
        "unlock" => {
            let o = w.open();
            unlock_ok(&o, &w.opened(PASSWORD), &[StoreId::parse(arg).unwrap()]);
        }
        "recover" => {
            let o = w.open();
            println!(
                "notes: {:?}",
                recover(&o.db, &o.thumbs, &NEVER)
                    .unwrap()
                    .iter()
                    .map(|n| &n.0)
                    .collect::<Vec<_>>()
            );
        }
        "clean" => {
            let o = w.open();
            let r = super::super::clean::clean_backups(&o.db, &o.thumbs, &Arc::default());
            assert!(r.waits.is_none() && r.never.is_empty(), "{r:?}");
        }
        #[cfg(feature = "it")]
        "clean-full" => clean::full_disk_child(&w),
        "seen" => {
            // A picture of the test at least one time, before and after the recovery.
            w.vault().clean_up().unwrap();
            let key = w.opened(PASSWORD).key;
            let all = w.count(&[&key]);
            for f in fs::read_dir(w.root.join("want")).unwrap() {
                let b = fs::read(f.unwrap().path()).unwrap();
                let (lib, store) = all.get(&b).copied().unwrap_or_default();
                println!("copies: {lib} {store}");
            }
        }
        "view" => locked_view::view_child(&w, arg == "write"),
        "hold" => hold_child(&w, arg),
        "random" => random_child(&w, arg.parse().unwrap()),
        #[cfg(feature = "it")]
        "full" => full_disk_child(&w),
        #[cfg(feature = "it")]
        "mount" => mount_child(&w),
        x => panic!("{x}"),
    }
    println!("child: done");
}

/// The copies of each file of the item in the library and in the store, from a new process.
fn seen(w: &World) -> BTreeSet<(usize, usize)> {
    let text = w.done("seen");
    let lines: Vec<_> = text
        .lines()
        .filter_map(|l| l.split_once("copies: ").map(|l| l.1))
        .collect();
    assert_eq!(lines.len(), RICH_FILES, "{text}");
    lines
        .iter()
        .map(|l| {
            let (a, b) = l.split_once(' ').unwrap();
            (a.parse().unwrap(), b.parse().unwrap())
        })
        .collect()
}

/// Writes the files of the rich item to `want/`, for [`seen`].
fn want(w: &World) {
    let dir = w.root.join("want");
    fs::create_dir_all(&dir).unwrap();
    for (n, b) in w.plains().into_values().enumerate() {
        if !b.windows(5).any(|x| x == b"other") {
            fs::write(dir.join(n.to_string()), b).unwrap();
        }
    }
}

/// VLT-001, VLT-004, LIB-050: a RAW file and its JPEG go into the lock together and come back as one photo that shows
/// the JPEG. The locked thumbnail is the one of the JPEG. Here the JPEG came later, so its rows are the newer ones.
#[test]
fn a_raw_file_and_its_jpeg_lock_together() {
    let w = World::new("raw-pair");
    let o = w.open();
    w.import(&o, &[("X.dng", photo(MAY_1, "raw pair"))]);
    w.import(&o, &[("X.jpg", photo(MAY_1, "jpeg pair"))]);
    let id = item(&o.db, "X.dng");
    assert_eq!(id, item(&o.db, "X.jpg"));
    let shown = |id| {
        let c = o.db.reader().unwrap();
        let d = crate::item::details(&c, id).unwrap().unwrap();
        let names = d.versions.into_iter().map(|v| (v.seq, v.name));
        (d.name, names.collect::<Vec<_>>())
    };
    let before = shown(id);
    assert_eq!(before.0, "X.jpg");
    let files = w.plains();
    assert_eq!(files.len(), 2);
    let key = w.new_lock(&o, PASSWORD);
    let ids = lock_ok(&o, &key, &[id]);
    assert!(w.plains().is_empty());
    let v = w.vault();
    let meta = v.read_meta(&key.key, ids[0], &NEVER).unwrap();
    assert_eq!(meta.files.len(), 2);
    let part = Part::Thumb;
    let digest = meta.thumb.as_ref().unwrap().digest().unwrap();
    let thumb = v.read(
        &key.key,
        Blob { id: ids[0], part },
        &digest,
        Vec::new(),
        &NEVER,
    );
    let thumb = String::from_utf8(thumb.unwrap()).unwrap();
    assert!(thumb.contains("jpeg pair"), "{thumb}");
    let new = unlock_ok(&o, &key, &ids)[0];
    w.clean(&o);
    assert_eq!(w.plains(), files);
    assert_eq!(shown(new), before);
}

/// VLT-001 to VLT-004: the files and all rows go into the lock and come back.
#[test]
fn a_lock_and_an_unlock_give_the_item_back() {
    let w = World::new("round-trip");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let old = w.lib().join("2024/05/01/a.jpg");
    fs::set_permissions(&old, fs::Permissions::from_mode(0o640)).unwrap();
    let (before, files) = (view(&o.db, id), w.plains());
    let mtime = |p: &Path| {
        (
            fs::metadata(p).unwrap().mtime(),
            fs::metadata(p).unwrap().mtime_nsec(),
        )
    };
    let time = mtime(&old);
    assert_eq!(fts(&o.db, "secret"), 1);

    let ids = lock_ok(&o, &key, &[id]);
    w.clean(&o);
    assert_eq!(w.plains().len(), 1, "only the other picture is there");
    assert_eq!(
        w.count(&[&key.key]).values().filter(|c| c.1 == 1).count(),
        RICH_FILES
    );
    assert!(view(&o.db, id).is_empty());
    assert_eq!(fts(&o.db, "secret"), 0);
    let names: Vec<(&str, i64)> = vec![
        ("tag", 1),
        ("album", 1),
        ("person", 0),
        ("event", 0),
        ("trip", 0),
        ("lens", 0),
        ("camera", 1),
        ("history", 1),
        ("item_geo", 0),
        ("vault_clean", 2),
    ];
    for (t, n) in &names {
        assert_eq!(
            number(&o.db, &format!("SELECT count(*) FROM {t}")),
            *n,
            "{t}"
        );
    }
    let blob = |part| Blob { id: ids[0], part };
    let v = w.vault();
    let meta = v.read_meta(&key.key, ids[0], &NEVER).unwrap();
    let thumb = meta.thumb.as_ref().unwrap().digest().unwrap();
    let t = v.read(&key.key, blob(Part::Thumb), &thumb, Vec::new(), &NEVER);
    assert!(t.unwrap().starts_with(b"THUMB FAKE"));
    assert!(
        !meta.rows["face"]
            .iter()
            .any(|f| f.contains_key("embedding"))
    );
    // The schema is unchanged: the next open passes.
    let w2 = World::at(&w.root);
    drop(o);
    let o = w2.open();

    let new = unlock_ok(&o, &key, &ids)[0];
    w.clean(&o);
    assert!(w.vault().ids().unwrap().is_empty());
    assert_eq!(w.plains(), files);
    assert_eq!(view(&o.db, new), before);
    assert_eq!(fts(&o.db, "secret"), 1);
    assert_eq!(mtime(&old), time);
    assert_eq!(fs::metadata(&old).unwrap().mode() & 0o777, 0o640);
    for (q, n) in [
        ("SELECT count(*) FROM album_item WHERE album_id = 5", 1),
        ("SELECT count(*) FROM vault_clean", 0),
        ("SELECT count(*) FROM tag", 2),
        ("SELECT count(*) FROM person", 2),
        (
            "SELECT count(*) FROM event e JOIN trip t ON t.id = e.trip_id JOIN item i ON i.event_id = e.id",
            1,
        ),
        ("SELECT count(*) FROM item_geo", 1),
        (
            "SELECT count(*) FROM ai_state WHERE task = 'faces' AND state = 'pending'",
            1,
        ),
        (
            "SELECT count(*) FROM item i JOIN version v ON v.id = i.current_version_id WHERE v.item_id != i.id",
            0,
        ),
        (
            "SELECT count(*) FROM item WHERE current_version_id IS NULL",
            0,
        ),
        ("SELECT count(*) FROM pragma_foreign_key_check", 0),
    ] {
        assert_eq!(number(&o.db, q), n, "{q}");
    }
    // The item is a normal one again.
    let again = lock_ok(&o, &key, &[new]);
    assert_eq!(w.plains().len(), 1);
    unlock_ok(&o, &key, &again);
    assert_eq!(w.plains(), files);
}

/// VIEW-016: a picture in the locked view and a picture after its unlock show no dot. The control: it had both before the
/// lock.
#[test]
fn an_unlock_shows_no_dot() {
    let w = World::new("no-dot");
    let o = w.open();
    let id = rich(&w, &o);
    exec(
        &o.db,
        &format!("UPDATE item SET changed = 1 WHERE id = {id}"),
    );
    let dots = |db: &Db, id| {
        let r = crate::grid::rows(&db.reader().unwrap(), &[id]).unwrap();
        (r[0].unseen, r[0].changed)
    };
    assert_eq!(dots(&o.db, id), (true, true));
    let key = w.new_lock(&o, PASSWORD);
    let ids = lock_ok(&o, &key, &[id]);
    let (v, _) = super::super::view::View::open(&o.db, key.key.clone(), Arc::default()).unwrap();
    assert_eq!(dots(v.db(), items(v.db())[0]), (false, false));
    drop(v);
    let new = unlock_ok(&o, &key, &ids)[0];
    assert_eq!(dots(&o.db, new), (false, false));
}

/// Where the item of a kill test is after the recovery.
#[derive(Clone, Copy, PartialEq)]
enum At {
    Library,
    Store,
}

/// The kill points of the lock of [`rich`]: four plain files, the thumbnail and the metadata.
const LOCK_POINTS: [(&str, At); 19] = [
    ("vault-lock-planned", At::Library),
    ("vault-lock-encrypted#1", At::Library),
    ("vault-lock-encrypted#4", At::Library),
    ("vault-lock-all-encrypted", At::Library),
    ("vault-lock-journal", At::Library),
    ("vault-blob-after-link#1", At::Library),
    ("vault-blob-after-link#6", At::Library),
    ("vault-lock-placed#1", At::Library),
    ("vault-lock-placed#6", At::Library),
    ("vault-lock-read-back", At::Library),
    ("vault-lock-verified", At::Library),
    ("vault-lock-deleting", At::Library),
    ("vault-plain-deleted#1", At::Store),
    ("vault-plain-deleted#2", At::Store),
    ("vault-plain-deleted#4", At::Store),
    ("vault-lock-deleted", At::Store),
    ("vault-lock-thumbs", At::Store),
    ("vault-lock-rows", At::Store),
    ("vault-lock-end", At::Store),
];

/// Each kill point of the lock, the unlock and the recovery. After the kill, a new process finds each file complete at
/// least one time. After the recovery, each one is there exactly one time.
#[test]
#[cfg(feature = "it")]
fn a_kill_at_each_step_loses_no_file() {
    use At::{Library, Store};
    let unlock_points = [
        ("vault-unlock-planned", Store),
        ("vault-unlock-temp#1", Store),
        ("vault-unlock-temp#4", Store),
        ("vault-unlock-journal", Store),
        ("vault-unlock-linked#1", Store),
        ("vault-unlock-linked#4", Store),
        ("vault-unlock-placed#1", Store),
        ("vault-unlock-placed#4", Store),
        ("vault-unlock-recorded", Library),
        ("vault-store-file-deleted#1", Library),
        ("vault-store-file-deleted#3", Library),
        ("vault-store-file-deleted#6", Library),
        ("vault-before-row", Library),
    ];
    // A second kill, in the recovery after the first one.
    let twice = [
        (
            "lock",
            "vault-lock-placed#6",
            "vault-store-file-deleted#1",
            Library,
        ),
        (
            "lock",
            "vault-lock-deleting",
            "vault-store-file-deleted#5",
            Library,
        ),
        ("lock", "vault-lock-verified", "vault-before-row", Library),
        (
            "lock",
            "vault-plain-deleted#1",
            "vault-plain-deleted#1",
            Store,
        ),
        (
            "lock",
            "vault-plain-deleted#1",
            "vault-plain-deleted#3",
            Store,
        ),
        ("lock", "vault-plain-deleted#1", "vault-lock-thumbs", Store),
        ("lock", "vault-plain-deleted#1", "vault-lock-rows", Store),
        (
            "unlock",
            "vault-unlock-placed#4",
            "vault-plain-deleted#2",
            Store,
        ),
        ("unlock", "vault-unlock-placed#4", "vault-before-row", Store),
        (
            "unlock",
            "vault-unlock-recorded",
            "vault-store-file-deleted#2",
            Library,
        ),
        (
            "unlock",
            "vault-unlock-recorded",
            "vault-before-row",
            Library,
        ),
    ];
    let all = LOCK_POINTS
        .iter()
        .map(|p| ("lock", p.0, "", p.1))
        .chain(unlock_points.iter().map(|p| ("unlock", p.0, "", p.1)))
        .chain(twice);
    let w = World::new("kill");
    let o = w.open();
    let id = rich(&w, &o);
    w.new_lock(&o, PASSWORD);
    want(&w);
    let before = view(&o.db, id);
    let files = w.plains();
    drop(o);
    let mut at = Library;
    for (work, first, second, end) in all {
        // Brings the item to the start place.
        let start = if work == "lock" { Library } else { Store };
        let o = w.open();
        let key = w.opened(PASSWORD);
        if at != start {
            if start == Store {
                lock_ok(&o, &key, &[item(&o.db, "a.jpg")]);
            } else {
                unlock_ok(&o, &key, &w.vault().ids().unwrap());
            }
        }
        let arg = match start {
            Library => item(&o.db, "a.jpg").to_string(),
            Store => w.vault().ids().unwrap()[0].to_string(),
        };
        drop((o, key));
        let what = format!("{work} {first} {second}");
        w.killed(&format!("{work} {arg}"), first);
        assert!(seen(&w).iter().all(|c| c.0 + c.1 >= 1), "{what}");
        if !second.is_empty() {
            w.killed("recover", second);
            assert!(seen(&w).iter().all(|c| c.0 + c.1 >= 1), "{what}");
        }
        let text = w.done("recover");
        assert!(text.contains("notes: []"), "{what}: {text}");
        let copies = if end == Library { (1, 0) } else { (0, 1) };
        assert_eq!(seen(&w), BTreeSet::from([copies]), "{what}");
        let o = w.open();
        w.clean(&o);
        match end {
            Library => {
                assert_eq!(view(&o.db, item(&o.db, "a.jpg")), before, "{what}");
                assert_eq!(w.plains(), files, "{what}");
            }
            Store => {
                assert_eq!(items(&o.db).len(), 1, "{what}");
                assert_eq!(w.plains().len(), 1, "{what}");
            }
        }
        println!(
            "{what}: {}",
            if end == Library { "library" } else { "store" }
        );
        at = end;
    }
}

/// True when `bytes` has `m`. SQLite looks much faster than a loop in a test build.
fn has(bytes: &[u8], m: &[u8]) -> bool {
    thread_local!(static C: Connection = Connection::open_in_memory().unwrap());
    let q = "SELECT instr(?1, ?2) > 0";
    C.with(|c| c.query_row(q, [bytes, m], |r| r.get(0)).unwrap())
}

/// The data of the item of [`rich`] that a file below the folder of the test has.
fn scan(w: &World) -> BTreeSet<&'static str> {
    let mut found = BTreeSet::new();
    let sha = super::super::tests::sha256(&photo(MAY_1, "original"));
    // The box of the item in the tree of the places, as 32-bit numbers.
    let place: Vec<_> = [1.5f32, 1.5, 2.5, 2.5]
        .iter()
        .flat_map(|v| v.to_be_bytes())
        .collect();
    let markers: [(&str, &[u8]); 14] = [
        ("place", &place),
        ("title", b"secret title"),
        ("old title", b"secret old title"),
        ("words", b"secret words"),
        ("person", b"Secret Person"),
        ("event", b"secret event"),
        ("name", b"a_modified"),
        ("bytes", b"originaloriginal"),
        ("thumbnail", b"THUMB FAKE 1714564800 orig"),
        ("hash", &sha),
        ("edited bytes", b"editededited"),
        ("edited thumbnail", b"THUMB FAKE 1714564800 edit"),
        ("new bytes", b"rewrittenrewritten"),
        ("new thumbnail", b"THUMB FAKE 1714564800 rewr"),
    ];
    let mut dirs = vec![w.root.clone()];
    while let Some(d) = dirs.pop() {
        for e in fs::read_dir(d).unwrap().map(Result::unwrap) {
            if e.file_type().unwrap().is_dir() {
                dirs.push(e.path());
                continue;
            }
            let b = fs::read(e.path()).unwrap();
            for (n, m) in &markers {
                if has(&b, m) {
                    found.insert(*n);
                }
            }
        }
    }
    found
}

/// VLT-002: after a lock, no file of vernicia has a name, a text, a hash or bytes of the item. Control: before the lock,
/// the scan finds each marker.
#[test]
fn no_trace_stays_after_a_lock() {
    let w = World::new("scan");
    let o = w.open();
    let id = rich(&w, &o);
    let stage = |t: &str| {
        let found = scan(&w);
        println!("{t}: {found:?}");
        found
    };
    let key = w.new_lock(&o, PASSWORD);
    // The lock takes the thumbnail from the cache, or it makes one.
    let c = o.db.reader().unwrap();
    let file = crate::item::details(&c, id).unwrap().unwrap().file.unwrap();
    drop(c);
    let space = thumbs::namespace(o.db.library(), &o.db.library_id().unwrap());
    let (tx, rx) = std::sync::mpsc::channel();
    let path = w.lib().join(&file.rel_path);
    let source = Source::Path {
        path,
        size: file.size,
        mtime_ns: file.mtime_ns,
    };
    let thumb = thumbs::library_key(&space, &file.sha256);
    let _h = o
        .thumbs
        .request(thumb, source, Class::VisibleThumbnail, move |r| {
            tx.send(r.is_ok()).unwrap();
        });
    assert!(rx.recv().unwrap());
    assert!(stage("before").len() >= 9, "control");
    lock_ok(&o, &key, &[id]);
    // `imported_hash` and `vault_clean` keep the hash on purpose.
    assert_eq!(stage("after"), BTreeSet::from(["hash"]));
    drop(o);
    assert_eq!(stage("closed"), BTreeSet::from(["hash"]));
}

/// A plain file that is gone or empty, or a link in its place: nothing is deleted.
#[test]
fn a_missing_plain_file_stops_the_lock() {
    let w = World::new("changed");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let p = w.lib().join("2024/05/01/a_modified.jpg");
    let good = fs::read(&p).unwrap();
    let time = fs::metadata(&p).unwrap().modified().unwrap();
    let refused = |what: &str| {
        let before = w.plains();
        let (e, _) = lock_fails(&o, &key, id);
        assert!(e.text.contains("a_modified.jpg"), "{what}: {e:?}");
        assert_eq!(w.plains(), before, "{what}");
        assert!(w.vault().ids().unwrap().is_empty(), "{what}");
        w.clean(&o);
    };
    // A program can empty a file before it writes it.
    fs::write(&p, b"").unwrap();
    refused("empty");
    fs::remove_file(&p).unwrap();
    refused("missing");
    symlink("a.jpg", &p).unwrap();
    refused("a symlink");
    fs::remove_file(&p).unwrap();
    fs::write(&p, &good).unwrap();
    File::options()
        .write(true)
        .open(&p)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let dir = w.lib().join("2024/05/01");
    let moved = w.lib().join("2024/05/real");
    fs::rename(&dir, &moved).unwrap();
    symlink("real", &dir).unwrap();
    let (e, _) = lock_fails(&o, &key, id);
    assert!(e.text.contains("2024/05/01"), "{e:?}");
    assert!(w.vault().ids().unwrap().is_empty());
    fs::remove_file(&dir).unwrap();
    fs::rename(&moved, &dir).unwrap();
    lock_ok(&o, &key, &[id]);
}

/// Items that the lock refuses before a change.
#[test]
fn items_that_cannot_move_change_nothing() {
    let w = World::new("refused");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let before = (w.plains(), view(&o.db, id));
    let refused = |text: &str, kind| {
        let (e, _) = lock_fails(&o, &key, id);
        assert_eq!(e.kind, kind, "{e:?}");
        assert!(e.text.contains(text), "{e:?}");
        assert!(w.vault().ids().unwrap().is_empty());
        w.clean(&o);
    };
    exec(
        &o.db,
        &format!("UPDATE item SET trashed_at = 1 WHERE id = {id}"),
    );
    refused("trash", Kind::Refused);
    exec(
        &o.db,
        &format!("UPDATE item SET trashed_at = NULL WHERE id = {id}"),
    );
    exec(
        &o.db,
        &format!(
            "INSERT INTO import_job (id, source, mode, started_ts) VALUES (900, x'61', 'copy', 1);
             INSERT INTO import_op (id, job_id, source_path, step, kind, stack_item)
                 VALUES (900, 900, x'61', 'renamed', 'version', {id});"
        ),
    );
    refused("import", Kind::Refused);
    exec(&o.db, "DELETE FROM import_job WHERE id = 900");
    // One text above the limit of the metadata file.
    exec(
        &o.db,
        &format!(
            "INSERT INTO caption VALUES ({id}, 'large', printf('%.*c', {}, 'x'))",
            super::super::meta::META_MAX
        ),
    );
    refused("too large", Kind::TooLarge);
    exec(&o.db, "DELETE FROM caption WHERE model_id = 'large'");
    if !rustix::process::geteuid().is_root() {
        let dir = w.lib().join("2024/05/01");
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        refused("read-only", Kind::Refused);
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert_eq!((w.plains(), view(&o.db, id)), before);
    let gone = lock(&o.db, &o.thumbs, &Fake, &key, &[id + 1000], &go());
    assert_eq!(gone.failed[0].1.kind, Kind::Refused);
    lock_ok(&o, &key, &[id]);
}

/// The slot file goes away or gets other bytes: no more pictures move.
#[test]
fn a_lost_slot_file_stops_the_lock() {
    let w = World::new("slot");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let slot = w.lib().join(".vernicia/vault/slots").join(&key.slot.0);
    let bytes = fs::read(&slot).unwrap();
    fs::remove_file(&slot).unwrap();
    let before = w.plains();
    assert_eq!(lock_fails(&o, &key, id).0.kind, Kind::SlotGone);
    let mut other = bytes.clone();
    *other.last_mut().unwrap() ^= 1;
    fs::write(&slot, &other).unwrap();
    assert_eq!(lock_fails(&o, &key, id).0.kind, Kind::SlotGone);
    assert_eq!(w.plains(), before);
    w.clean(&o);
    fs::write(&slot, &bytes).unwrap();
    lock_ok(&o, &key, &[id]);
}

/// What another program does during a lock: the point and the work.
type During = Option<(&'static str, Box<dyn FnOnce()>)>;
thread_local! {
    static DURING: std::cell::RefCell<During> = const { std::cell::RefCell::new(None) };
}

pub(in crate::vault) fn during(point: &str) {
    let work = DURING.with(|d| d.borrow_mut().take_if(|w| w.0 == point));
    if let Some((_, work)) = work {
        work();
    }
}

thread_local! {
    static TRACE: std::cell::RefCell<Option<Trace>> = const { std::cell::RefCell::new(None) };
}

/// The events of the disk, and each random name in the order of its first use.
struct Trace {
    /// The slot file that the password opened.
    slot: String,
    names: Vec<String>,
    events: Vec<String>,
}

/// The events of `work`.
fn traced(key: &Opened, work: impl FnOnce()) -> Vec<String> {
    TRACE.set(Some(Trace {
        slot: key.slot.0.clone(),
        names: Vec::new(),
        events: Vec::new(),
    }));
    work();
    TRACE.take().unwrap().events
}

fn event(e: String) {
    TRACE.with_borrow_mut(|t| {
        if let Some(t) = t {
            t.events.push(e);
        }
    });
}

pub(super) fn trace_commit() {
    event("commit".into());
}

/// One event of the disk. A random name gets a number: `N1`, `N2`. The slot file that the password opened is `SLOT`, and
/// a folder of the store is `XX`.
pub(in crate::vault) fn trace(what: &str, at: BorrowedFd<'_>, name: &[u8]) {
    if TRACE.with_borrow(Option::is_none) {
        return;
    }
    let link = format!("/proc/self/fd/{}", at.as_raw_fd());
    let path = fs::read_link(link)
        .unwrap()
        .join(std::ffi::OsStr::from_bytes(name));
    let path = path.to_str().unwrap().trim_end_matches(" (deleted)");
    let path = path.rsplit_once("/lib/").map_or("", |p| p.1);
    let hex = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_hexdigit());
    let words = path.split('/').filter(|p| !p.is_empty()).map(|p| {
        let (stem, end) = p.split_once('.').map_or((p, None), |s| (s.0, Some(s.1)));
        match stem.len() {
            2 if hex(stem) && path.contains("vault/") => "XX".into(),
            _ if stem.len() == 32 && hex(stem) || p.starts_with(TEMP) => {
                TRACE.with_borrow_mut(|t| {
                    let t = t.as_mut().unwrap();
                    if stem == t.slot {
                        return "SLOT".into();
                    }
                    let n = t.names.iter().position(|n| n == stem).unwrap_or_else(|| {
                        t.names.push(stem.to_owned());
                        t.names.len() - 1
                    });
                    let end = end.map_or(String::new(), |e| format!(".{e}"));
                    format!("N{}{end}", n + 1)
                })
            }
            _ => p.to_owned(),
        }
    });
    let words: Vec<_> = words.collect();
    let path = if words.is_empty() {
        ".".into()
    } else {
        words.join("/")
    };
    event(format!("{what} {path}"));
}

/// Another program changes a plain file, a store file or the slot file after the read back or after `verified`. No plain
/// file goes before the checks right before the delete.
#[test]
fn a_change_during_the_lock_deletes_no_plain_file() {
    let w = World::new("during");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let dir = w.lib().join("2024/05/01");
    let vault = w.lib().join(".vernicia/vault");
    let slot = vault.join("slots").join(&key.slot.0);
    let slot_bytes = fs::read(&slot).unwrap();
    let good = w.plains();
    let run = |point, work: Box<dyn FnOnce()>| {
        DURING.set(Some((point, work)));
        let r = lock_fails(&o, &key, id);
        assert!(DURING.take().is_none(), "the point was reached");
        w.clean(&o);
        r
    };
    for point in ["read back", "verified"] {
        let s = slot.clone();
        let (e, _) = run(point, Box::new(move || fs::remove_file(s).unwrap()));
        assert_eq!(e.kind, Kind::SlotGone, "{point}");
        assert_eq!(w.plains(), good, "{point}");
        assert!(w.vault().ids().unwrap().is_empty(), "{point}");
        fs::write(&slot, &slot_bytes).unwrap();
    }
    // A store file goes away: the plain files are complete, so the rest of the store files goes too.
    let v = vault.clone();
    let lose = move || {
        let part = |p: &PathBuf| p.extension().is_some_and(|e| e == "0");
        fs::remove_file(names_below(&v).into_iter().find(part).unwrap()).unwrap();
    };
    assert_eq!(run("verified", Box::new(lose)).0.kind, Kind::Damaged);
    assert_eq!(w.plains(), good);
    // A store file gets other bytes with the same length and time.
    for point in ["verified", "deleting"] {
        let v = vault.clone();
        let change = move || {
            let id = names_below(&v)
                .into_iter()
                .find(|p| p.extension().is_some_and(|e| e == "0"));
            let id = id.unwrap();
            let time = fs::metadata(&id).unwrap().modified().unwrap();
            let mut b = fs::read(&id).unwrap();
            *b.last_mut().unwrap() ^= 1;
            fs::write(&id, b).unwrap();
            let f = File::options().write(true).open(&id).unwrap();
            f.set_modified(time).unwrap();
        };
        run(point, Box::new(change));
        assert_eq!(w.plains(), good, "{point}");
    }
    // A plain file goes away before the lock deleted one, and then also the slot file, or the owner stops the lock.
    let gone = dir.join("a_modified.jpg");
    for also in ["nothing", "the slot file", "a stop"] {
        let old = fs::read(&gone).unwrap();
        let time = fs::metadata(&gone).unwrap().modified().unwrap();
        let stop = go();
        let (g, s, now) = (gone.clone(), slot.clone(), stop.now.clone());
        let work = move || {
            fs::remove_file(g).unwrap();
            match also {
                "the slot file" => fs::remove_file(s).unwrap(),
                "a stop" => now.store(true, Ordering::Relaxed),
                _ => {}
            }
        };
        DURING.set(Some(("verified", Box::new(work))));
        let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id], &stop);
        assert!(r.done.is_empty(), "{also}");
        assert!(r.notes[0].0.contains("a_modified.jpg"), "{also}");
        assert_eq!(w.plains().len(), good.len() - 1, "{also}");
        assert_eq!(items(&o.db).len(), 2, "{also}");
        w.clean(&o);
        fs::write(&slot, &slot_bytes).unwrap();
        fs::write(&gone, old).unwrap();
        let f = File::options().write(true).open(&gone).unwrap();
        f.set_modified(time).unwrap();
    }
    let kept = w.stored(&[&key.key]).len();
    assert_eq!(kept, 3, "the copy in the store also stays");
    // A plain file changes after the lock deleted another one, so the lock goes on. The changed file stays.
    let p = dir.join("a_modified.jpg");
    let old = fs::read(&p).unwrap();
    let q = p.clone();
    let change = move || fs::write(q, b"half of a new fi").unwrap();
    DURING.set(Some(("deleting", Box::new(change))));
    let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id], &go());
    assert_eq!((r.done.len(), r.notes.len()), (1, 1), "{r:?}");
    assert!(r.notes[0].0.contains("a_modified.jpg"));
    assert_eq!(w.plains().len(), 2);
    w.clean(&o);
    assert_eq!(fs::read(&p).unwrap(), b"half of a new fi");
    // The store has the old bytes.
    let stored = w.stored(&[&key.key]);
    assert_eq!(stored.len(), kept + 1);
    assert!(stored.values().all(|f| f.contains(&old)));
}

/// VLT-001, VLT-003: another program writes a file of the picture during the lock. The lock starts again and takes the new
/// bytes. The copy of the first try stays in the store, and a note names the file. A file that changes in each try stops the
/// lock: the plain file has its last bytes, and the picture stays.
#[test]
fn a_change_during_the_lock_gives_a_new_try() {
    fn each_time(p: PathBuf, n: Arc<std::sync::atomic::AtomicUsize>) {
        let work = move || {
            let i = n.fetch_add(1, Ordering::Relaxed);
            fs::write(&p, photo(MAY_1, &format!("write {i}"))).unwrap();
            each_time(p, n);
        };
        DURING.set(Some(("verified", Box::new(work))));
    }
    let w = World::new("tries");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let p = w.lib().join("2024/05/01/a_modified.jpg");
    let n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    each_time(p.clone(), n.clone());
    let (e, _) = lock_fails(&o, &key, id);
    DURING.take();
    assert_eq!(n.load(Ordering::Relaxed), TRIES);
    assert_eq!(e.kind, Kind::Changed);
    assert!(e.text.contains("a_modified.jpg"), "{e:?}");
    let last = photo(MAY_1, &format!("write {}", TRIES - 1));
    assert_eq!(fs::read(&p).unwrap(), last);
    assert_eq!((items(&o.db).len(), w.plains().len()), (2, 5));
    w.clean(&o);

    for (i, point) in ["refreshed", "read back", "verified"].iter().enumerate() {
        let w = World::new(&format!("new-try-{i}"));
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        let new = photo(MAY_1, "rewritten");
        let (p, b) = (w.lib().join("2024/05/01/a_modified.jpg"), new.clone());
        DURING.set(Some((
            point,
            Box::new(move || {
                fs::write(p, b).unwrap();
            }),
        )));
        let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id], &go());
        assert!(DURING.take().is_none(), "the point was reached");
        assert!(r.failed.is_empty() && r.stopped.is_none(), "{point}: {r:?}");
        assert_eq!((r.done.len(), w.plains().len()), (1, 1), "{point}");
        // Before the first copy, there is nothing to keep.
        let kept = usize::from(i > 0);
        assert_eq!(r.notes.len(), kept, "{point}: {r:?}");
        let stored = w.stored(&[&key.key]);
        assert_eq!(stored.len(), 1 + kept, "{point}");
        assert!(stored[&r.done[0].1.to_string()].contains(&new), "{point}");
        w.clean(&o);
    }
}

/// VLT-003: an edit in another window that does not know the journal. The new try locks the new values.
#[test]
fn an_edit_during_the_lock_gives_a_new_try() {
    let w = World::new("edit-try");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let db = o.db.clone();
    let edit = move || exec(&db, "UPDATE item SET rating = 1");
    DURING.set(Some(("read back", Box::new(edit))));
    let store = lock_ok(&o, &key, &[id])[0];
    assert!(DURING.take().is_none(), "the point was reached");
    let meta = w.vault().read_meta(&key.key, store, &NEVER).unwrap();
    assert_eq!(meta.rows["item"][0]["rating"], Value::Int(1));
    assert_eq!(w.stored(&[&key.key]).len(), 1);
    w.clean(&o);
}

/// VLT-003: a program writes a file in its place, and it stops between two writes with the file open. It goes on after the
/// lock. No byte of it is lost: the lock does not start, or this file stays. Controls: a program that only reads the file, and
/// a program that closed it.
#[test]
fn a_file_that_a_program_still_writes_stays() {
    use std::io::Write;
    for (i, point) in [
        "before",
        "read back",
        "verified",
        "deleting",
        "reader",
        "closed",
    ]
    .into_iter()
    .enumerate()
    {
        let w = World::new(&format!("writer-{i}"));
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        let p = w.lib().join("2024/05/01/a_modified.jpg");
        let full = photo(MAY_1, "a slow copy of a new picture");
        let (one, two) = full.split_at(full.len() / 2);
        let file = std::rc::Rc::new(std::cell::RefCell::new(None));
        let (q, f, half) = (p.clone(), file.clone(), one.to_vec());
        let open = move || {
            // No write now: the times are the ones that the lock knows.
            f.replace(Some(File::options().append(true).open(&q).unwrap()));
        };
        match point {
            "before" | "closed" => {
                let mut f = File::create(&p).unwrap();
                f.write_all(&half).unwrap();
                if point == "closed" {
                    f.write_all(two).unwrap();
                } else {
                    file.replace(Some(f));
                }
            }
            "reader" => {
                fs::write(&p, &full).unwrap();
                file.replace(Some(File::open(&p).unwrap()));
            }
            point => {
                fs::write(&p, &half).unwrap();
                DURING.set(Some((point, Box::new(open))));
            }
        }
        let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id], &go());
        assert!(DURING.take().is_none(), "the point was reached");
        if ["reader", "closed"].contains(&point) {
            assert_eq!((r.done.len(), w.plains().len()), (1, 1), "{point}: {r:?}");
            let stored = w.stored(&[&key.key]);
            assert!(stored[&r.done[0].1.to_string()].contains(&full), "{point}");
            w.clean(&o);
            continue;
        }
        let mut f = file.take().unwrap();
        f.write_all(two).unwrap();
        drop(f);
        assert_eq!(fs::read(&p).unwrap(), full, "{point}: {r:?}");
        if point == "deleting" {
            // The other files are in the store. This one stays with a message.
            assert_eq!((r.done.len(), w.plains().len()), (1, 2), "{r:?}");
            assert!(r.notes[0].0.contains("a_modified.jpg"), "{r:?}");
        } else {
            assert_eq!(r.failed[0].1.kind, Kind::Changed, "{point}: {r:?}");
            assert!(r.failed[0].1.text.contains("a_modified.jpg"), "{point}");
            assert_eq!(w.plains().len(), 5, "{point}");
            lock_ok(&o, &key, &[id]);
        }
        w.clean(&o);
    }
}

/// VLT-001: no helper gives an answer about a changed RAW photo, and then the lock stops for another reason. The photo keeps
/// its RAW mark, and the next scan reads the file. The control: the scan with no helper takes nothing.
#[test]
fn a_file_that_no_helper_read_gets_a_new_scan() {
    let w = World::new("no-answer-stops");
    let o = w.open();
    w.import(&o, &[("a.jpg", photo(MAY_1, "one raw"))]);
    let id = items(&o.db)[0];
    let key = w.new_lock(&o, PASSWORD);
    let p = w.lib().join("2024/05/01/a.jpg");
    let new = photo(MAY_1, "two raw");
    fs::write(&p, &new).unwrap();
    let db = w.lib().join(".vernicia/vernicia.db");
    let state = || strings(&raw(&db), "SELECT format || ' ' || state FROM file");
    let slot = w.lib().join(".vernicia/vault/slots").join(&key.slot.0);
    DURING.set(Some((
        "verified",
        Box::new(move || fs::remove_file(slot).unwrap()),
    )));
    let r = lock(&o.db, &o.thumbs, &NoAnswer, &key, &[id], &go());
    assert_eq!(r.stopped.unwrap().kind, Kind::SlotGone);
    let want = [format!("{} ok", crate::import::RAW)];
    assert_eq!(state(), want);
    let root = o.db.library_fd().unwrap();
    let scan = |media: &dyn Media| {
        let mut all = Vec::new();
        crate::changed::scan(
            &o.db,
            root.as_fd(),
            media,
            &NEVER,
            &Default::default(),
            |n| all.extend(n),
        )
        .unwrap();
        all
    };
    assert!(scan(&NoAnswer).is_empty());
    let found = scan(&Fake);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].file.sha256, super::super::tests::sha256(&new));
    assert_eq!(state(), want);
    w.clean(&o);
}

/// VLT-001: no helper gives an answer about the changed file, or no decoder reads it. The lock takes its bytes.
#[test]
fn a_changed_file_that_no_helper_reads_is_locked() {
    let all: [(&str, &dyn Media); 2] = [("no-answer", &NoAnswer), ("no-decoder", &Fake)];
    for (name, media) in all {
        let w = World::new(name);
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        fs::write(w.lib().join("2024/05/01/a.jpg"), b"other bytes").unwrap();
        let r = lock(&o.db, &o.thumbs, media, &key, &[id], &go());
        assert_eq!((r.done.len(), r.notes.len()), (1, 0), "{name}: {r:?}");
        let stored = w.stored(&[&key.key]);
        assert!(stored[&r.done[0].1.to_string()].contains(&b"other bytes".to_vec()));
        w.clean(&o);
    }
}

/// The lock stops for another reason after it took the changed file. The library has the picture with its new values.
#[test]
fn a_lock_that_stops_keeps_the_new_values() {
    let w = World::new("stops-late");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let p = w.lib().join("2024/05/01/a.jpg");
    let new = photo(MAY_1, "rewritten");
    fs::write(&p, &new).unwrap();
    let slot = w.lib().join(".vernicia/vault/slots").join(&key.slot.0);
    let lose = move || fs::remove_file(slot).unwrap();
    DURING.set(Some(("verified", Box::new(lose))));
    let (e, _) = lock_fails(&o, &key, id);
    assert_eq!(e.kind, Kind::SlotGone);
    assert_eq!(fs::read(&p).unwrap(), new);
    let row = crate::grid::rows(&o.db.reader().unwrap(), &[id]).unwrap();
    let sha = row[0].file.as_ref().unwrap().sha256;
    assert_eq!(sha, super::super::tests::sha256(&new));
    assert!(row[0].changed);
    w.clean(&o);
}

/// VLT-002, VLT-003: another program changed the file, and vernicia dies at each step of the lock. No file is lost. After the
/// recovery and one more lock, no file of vernicia has the old bytes, the new bytes or a thumbnail of them.
#[test]
#[cfg(feature = "it")]
fn a_kill_in_the_lock_of_a_changed_file_leaves_no_old_data() {
    let first = [("vault-lock-refreshed", At::Library)];
    for (point, end) in first.into_iter().chain(LOCK_POINTS) {
        let w = World::new("kill-changed");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        old_pictures(&o, id);
        assert!(scan(&w).contains("thumbnail"), "control");
        let new = photo(MAY_1, "rewritten");
        fs::write(w.lib().join("2024/05/01/a.jpg"), &new).unwrap();
        drop(o);
        w.killed(&format!("lock {id}"), point);
        let copies = |t: &str| {
            let (lib, store) = w.count(&[&key.key]).get(&new).copied().unwrap_or_default();
            assert!(lib + store >= 1, "{point} {t}: {lib} {store}");
            (lib, store)
        };
        copies("after the kill");
        let text = w.done("recover");
        assert!(text.contains("notes: []"), "{point}: {text}");
        let want = if end == At::Library { (1, 0) } else { (0, 1) };
        assert_eq!(copies("after the recovery"), want, "{point}");
        let o = w.open();
        if end == At::Library {
            lock_ok(&o, &key, &[id]);
        }
        assert_eq!(copies("at the end"), (0, 1), "{point}");
        assert_eq!(scan(&w), BTreeSet::from(["hash"]), "{point}");
        assert_eq!(previews_left(&w), 0, "{point}");
        w.clean(&o);
    }
}

/// Puts the thumbnail and the stored preview of each version of `item` into the cache.
fn old_pictures(o: &Open, item: i64) {
    let c = o.db.reader().unwrap();
    let space = thumbs::namespace(o.db.library(), &o.db.library_id().unwrap());
    for f in rows::version_files(&c, item).unwrap() {
        let key = thumbs::library_key(&space, &f.sha256);
        let (tx, rx) = std::sync::mpsc::channel();
        let source = Source::Path {
            path: o.db.library().join(&f.rel_path),
            size: f.size,
            mtime_ns: f.mtime_ns,
        };
        let _h = o
            .thumbs
            .request(key, source, Class::VisibleThumbnail, move |r| {
                tx.send(r.is_ok()).unwrap();
            });
        assert!(rx.recv().unwrap());
        let p = o.thumbs.previews();
        assert!(p.put(&key, 2560, b"\xff\xd8\xff\xd9", p.purges()).unwrap());
    }
}

/// The count of the stored previews.
fn previews_left(w: &World) -> usize {
    let edges = names_below(&w.root.join("cache/previews")).into_iter();
    edges.map(|d| fs::read_dir(d).unwrap().count()).sum()
}

/// The files in the folders of `dir`.
fn names_below(dir: &Path) -> Vec<PathBuf> {
    let sub = |d: PathBuf| {
        fs::read_dir(d)
            .into_iter()
            .flatten()
            .map(|f| f.unwrap().path())
    };
    sub(dir.to_owned())
        .filter(|d| d.is_dir())
        .flat_map(sub)
        .collect()
}

/// VLT-003: a file of the store has other bytes before the read back. The lock stops, and each plain file stays.
#[test]
fn a_copy_that_changes_before_the_read_back_stops_the_lock() {
    let w = World::new("read-back");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let good = w.plains();
    for part in ["0", "m", "t"] {
        let v = w.lib().join(".vernicia/vault");
        let change = move || {
            let mut all = names_below(&v).into_iter();
            let p = all.find(|p| p.extension().is_some_and(|e| e == part));
            let p = p.unwrap();
            let mut b = fs::read(&p).unwrap();
            *b.last_mut().unwrap() ^= 1;
            fs::write(&p, b).unwrap();
        };
        DURING.set(Some(("in the store", Box::new(change))));
        let (e, _) = lock_fails(&o, &key, id);
        assert!(DURING.take().is_none(), "the point was reached");
        assert_eq!(e.kind, Kind::Damaged, "{part}");
        assert_eq!(w.plains(), good, "{part}");
        w.clean(&o);
    }
    lock_ok(&o, &key, &[id]);
}

/// A second holder of the lock of the import or of the trash, and a stop by the owner.
#[test]
fn a_running_import_and_a_stop_keep_the_items() {
    let w = World::new("busy");
    let o = w.open();
    let id = rich(&w, &o);
    let z = item(&o.db, "z.jpg");
    let key = w.new_lock(&o, PASSWORD);
    let before = w.plains();
    for dir in ["tmp", "trash"] {
        let path = w.lib().join(".vernicia").join(dir);
        fs::create_dir_all(&path).unwrap();
        let fd = OwnedFd::from(File::open(path).unwrap());
        let held = db::dir_lock(&fd, Duration::ZERO).unwrap();
        let r = Work::open(&o.db, &o.thumbs, Duration::ZERO).and_then(Work::begun);
        assert_eq!(r.err().unwrap().kind, Kind::Busy, "{dir}");
        assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap(), Vec::new());
        drop(held);
    }
    let stop = go();
    stop.after_entry.store(true, Ordering::Relaxed);
    let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id, z], &stop);
    assert_eq!(
        (r.done.len(), r.stopped.unwrap().kind),
        (0, Kind::Cancelled)
    );
    let stop = go();
    stop.now.store(true, Ordering::Relaxed);
    let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id, z], &stop);
    assert_eq!(
        (r.done.len(), r.stopped.unwrap().kind),
        (0, Kind::Cancelled)
    );
    assert_eq!(w.plains(), before);
    w.clean(&o);
}

/// While a journal row names an item, no edit changes it, and it does not go into the trash or out of it.
#[test]
fn an_edit_or_the_trash_during_a_lock_is_refused() {
    let w = World::new("edit");
    let o = w.open();
    let id = rich(&w, &o);
    let edit = |id| {
        let e = db::Edit::Rating(5);
        let r =
            o.db.writer()
                .call(move |c| db::apply_edit(c, id, &e, db::Origin::Owner, None));
        r.recv().unwrap().map(drop)
    };
    exec(
        &o.db,
        &format!(
            "INSERT INTO vault_op VALUES (1, 'lock', {id}, x'{}', 'planned', NULL)",
            "11".repeat(16)
        ),
    );
    let e = edit(id).unwrap_err();
    assert_eq!(
        (e.kind, e.text.as_str()),
        (db::Kind::Busy, "This picture is in use. Try again.")
    );
    edit(item(&o.db, "z.jpg")).unwrap();
    let before = w.plains();
    let trashed =
        |r: crate::item::Moved| (r.failed.first().map(|f| f.1.clone()), w.plains() == before);
    let refused = (Some("This picture is in use. Try again.".to_owned()), true);
    assert_eq!(
        trashed(crate::trash::trash(&o.db, &crate::trash::Desk::none(), &[id]).unwrap()),
        refused
    );
    // An import could add a version to the item.
    let r = w.import(&o, &[("new.jpg", photo(MAY_1 + 70, "new"))]);
    assert!(r.stopped.unwrap().contains("did not end its last work"));
    // Another program put it into the trash.
    exec(
        &o.db,
        &format!("UPDATE item SET trashed_at = 5 WHERE id = {id}"),
    );
    assert_eq!(
        trashed(crate::trash::restore(&o.db, &crate::trash::Desk::none(), &[id]).unwrap()),
        refused
    );
    let _ = crate::trash::refresh(&o.db, &crate::trash::Desk::none()).unwrap();
    assert_eq!(w.plains(), before);
    exec(
        &o.db,
        &format!("UPDATE item SET trashed_at = NULL WHERE id = {id}"),
    );
    exec(&o.db, "DELETE FROM vault_op");
    edit(id).unwrap();
    assert_eq!(
        trashed(crate::trash::trash(&o.db, &crate::trash::Desk::none(), &[id]).unwrap()),
        (None, false),
        "control"
    );
}

/// The step to `verified` finds a write to the rows after the read of the metadata.
#[test]
fn a_changed_row_stops_the_lock() {
    let w = World::new("row");
    let o = w.open();
    let id = rich(&w, &o);
    w.new_lock(&o, PASSWORD);
    let work = Work::begin(&o.db, &o.thumbs).unwrap();
    let rows = rows::read(&o.db.reader().unwrap(), id).unwrap();
    exec(
        &o.db,
        &format!(
            "INSERT INTO vault_op VALUES (1, 'lock', {id}, x'{}', 'planned', NULL)",
            "11".repeat(16)
        ),
    );
    exec(
        &o.db,
        &format!("INSERT INTO caption VALUES ({id}, 'new', 'words')"),
    );
    let e = work.verified(1, id, rows.clone(), &[]).unwrap_err();
    assert_eq!(e.kind, Kind::Changed);
    exec(&o.db, "DELETE FROM caption WHERE model_id = 'new'");
    work.verified(1, id, rows, &[]).unwrap();
}

/// A burst moves as one entry, and it is a burst with the same cover again after the unlock.
#[test]
fn a_burst_moves_together() {
    let w = World::new("burst");
    let o = w.open();
    let files: Vec<_> = (0..4)
        .map(|n| {
            (
                format!("b{n}.jpg"),
                photo(MAY_1 + n * 1000, &format!("frame{n}")),
            )
        })
        .collect();
    let files: Vec<_> = files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    w.import(&o, &files);
    let ids = items(&o.db);
    let set = |cover: i64| {
        exec(
            &o.db,
            &format!("INSERT INTO burst (cover_id) VALUES ({cover})"),
        );
        exec(
            &o.db,
            &format!(
                "UPDATE item SET burst_id = (SELECT id FROM burst) WHERE id IN ({}, {}, {})",
                ids[0], ids[1], ids[2]
            ),
        );
    };
    set(ids[1]);
    let key = w.new_lock(&o, PASSWORD);
    let before = w.plains();
    let done = lock_ok(&o, &key, &[ids[1]]);
    assert_eq!(done.len(), 3);
    assert_eq!(items(&o.db), [ids[3]]);
    // The other order: only the mark in the rows tells the cover.
    let done: Vec<_> = done.into_iter().rev().collect();
    let new = unlock_ok(&o, &key, &done);
    assert_eq!(w.plains(), before);
    let cover = number(&o.db, "SELECT cover_id FROM burst");
    assert_eq!(cover, item(&o.db, "b1.jpg"));
    assert_eq!(
        number(
            &o.db,
            "SELECT count(*) FROM item WHERE burst_id IS NOT NULL"
        ),
        3
    );
    assert_eq!(new.len(), 3);
    // One frame of a burst alone is no set.
    let done = lock_ok(&o, &key, &[cover]);
    unlock_ok(&o, &key, &done[..1]);
    assert_eq!(number(&o.db, "SELECT count(*) FROM burst"), 0);
    unlock_ok(&o, &key, &done[1..]);
    assert_eq!(w.plains(), before);
}

/// LIB-013: taken names get one number for all files, also when only a row has the name. Very long names are cut.
#[test]
fn a_taken_name_gets_a_number() {
    let w = World::new("names");
    let o = w.open();
    let id = rich(&w, &o);
    let long = format!("{}.jpg", "ä".repeat(125));
    w.import(&o, &[(long.as_str(), photo(MAY_1, "long name"))]);
    let l = item(&o.db, &long);
    let key = w.new_lock(&o, PASSWORD);
    let before = w.plains();
    let ids = lock_ok(&o, &key, &[id, l]);
    let dir = w.lib().join("2024/05/01");
    fs::write(dir.join("a.jpg.xmp"), b"a new file").unwrap();
    // A file row whose file is gone: number 1 is taken too.
    exec(
        &o.db,
        "INSERT INTO file (rel_path, name, size, mtime, sha256, format)
             VALUES (CAST('2024/05/01/a_modified-1.jpg' AS BLOB), 'x', 1, 1, zeroblob(32), 'x')",
    );
    fs::write(dir.join(&long), b"another file").unwrap();
    unlock_ok(&o, &key, &ids);
    let after = w.plains();
    for (old, new) in [
        ("a.jpg", "a-2.jpg"),
        ("a_modified.jpg", "a_modified-2.jpg"),
        ("a.jpg.xmp", "a-2.jpg.xmp"),
        ("a.xmp", "a-2.xmp"),
    ] {
        let at = |n: &str| Path::new("2024/05/01").join(n);
        assert_eq!(after.get(&at(new)), before.get(&at(old)), "{new}");
    }
    assert_eq!(after[Path::new("2024/05/01/a.jpg.xmp")], b"a new file");
    let cut = after
        .iter()
        .find(|f| f.0.as_os_str().as_bytes().ends_with(b"-1.jpg"))
        .unwrap();
    assert_eq!(*cut.1, photo(MAY_1, "long name"));
    assert!(cut.0.to_str().is_some() && cut.0.file_name().unwrap().len() <= 251);
    w.clean(&o);
}

/// IMP-017: a sidecar with no row goes with its picture when its owner is clear. Else it stays, and a note names it.
#[test]
fn an_unclear_sidecar_stays() {
    let w = World::new("sidecars");
    let o = w.open();
    w.import(
        &o,
        &[
            ("p.jpg", photo(MAY_1, "first p")),
            ("p.png", photo(MAY_1 + 500, "second p")),
        ],
    );
    let dir = w.lib().join("2024/05/01");
    for n in ["p.jpg.xmp", "p.png.xmp", "p.xmp", "p_01.jpg.xmp", "q.xmp"] {
        fs::write(dir.join(n), n).unwrap();
    }
    // A row without a file: the sidecar still belongs to the picture, and its row goes too.
    exec(
        &o.db,
        "INSERT INTO sidecar (rel_path) VALUES (CAST('2024/05/01/p.jpg.xmp' AS BLOB))",
    );
    let key = w.new_lock(&o, PASSWORD);
    let r = lock(
        &o.db,
        &o.thumbs,
        &Fake,
        &key,
        &[item(&o.db, "p.jpg")],
        &go(),
    );
    assert_eq!(number(&o.db, "SELECT count(*) FROM sidecar"), 0);
    let names: Vec<_> = r
        .notes
        .iter()
        .map(|n| n.0.split(':').next().unwrap())
        .collect();
    assert_eq!(names, ["2024/05/01/p.xmp", "2024/05/01/p_01.jpg.xmp"]);
    let left: Vec<_> = w.plains().into_keys().collect();
    let want = ["p.png", "p.png.xmp", "p.xmp", "p_01.jpg.xmp", "q.xmp"];
    assert_eq!(left, want.map(|n| Path::new("2024/05/01").join(n)));
    // The other picture: `p.xmp` is clear now. A sidecar above the limit stays.
    let big = File::create(dir.join("p.png.xmp")).unwrap();
    big.set_len(SIDECAR_MAX + 1).unwrap();
    let r = lock(
        &o.db,
        &o.thumbs,
        &Fake,
        &key,
        &[item(&o.db, "p.png")],
        &go(),
    );
    assert_eq!((r.done.len(), r.notes.len()), (1, 1), "{r:?}");
    assert!(r.notes[0].0.contains("p.png.xmp"));
    assert!(!dir.join("p.xmp").exists());
}

/// An item whose thumbnail the helper refuses goes into the lock without one.
#[test]
fn a_picture_without_a_thumbnail_moves() {
    let w = World::new("no-thumbnail");
    let o = w.open();
    w.import(&o, &[("n.jpg", photo(MAY_1, "NOTHM"))]);
    let key = w.new_lock(&o, PASSWORD);
    let ids = lock_ok(&o, &key, &items(&o.db));
    assert!(
        w.vault()
            .read_meta(&key.key, ids[0], &NEVER)
            .unwrap()
            .thumb
            .is_none()
    );
    unlock_ok(&o, &key, &ids);
    assert_eq!(w.plains().len(), 1);
}

/// A damaged store file: the unlock changes nothing, and the store files stay.
#[test]
fn a_damaged_store_file_stops_the_unlock() {
    let w = World::new("damaged");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let ids = lock_ok(&o, &key, &[id]);
    let (sub, name) = Blob {
        id: ids[0],
        part: Part::File(1),
    }
    .names();
    let p = w.lib().join(".vernicia/vault").join(sub).join(name);
    let good = fs::read(&p).unwrap();
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    fs::write(&p, &bad).unwrap();
    let before = w.plains();
    let r = unlock(&o.db, &o.thumbs, &key.key, &ids, &go());
    assert!(r.done.is_empty() && r.failed.len() == 1, "{r:?}");
    assert_eq!(w.plains(), before);
    assert_eq!(fs::read(&p).unwrap(), bad);
    // Another key opens nothing.
    fs::write(&p, &good).unwrap();
    let other = w.new_lock(&o, "another password");
    let r = unlock(&o.db, &o.thumbs, &other.key, &ids, &go());
    assert_eq!((r.done.len(), r.failed.len()), (0, 1));
    unlock_ok(&o, &key, &ids);
    assert_eq!(w.plains().len(), 1 + RICH_FILES);
}

/// The table of the recovery: the state that another program leaves after a kill, and what the recovery does with it.
#[test]
#[cfg(feature = "it")]
fn the_recovery_follows_its_table() {
    type Change = fn(&World);
    let lib = |w: &World, n: &str| w.lib().join("2024/05/01").join(n);
    fn store_file(w: &World, part: Part) -> PathBuf {
        let o = w.open();
        let c = o.db.reader().unwrap();
        let id = c
            .query_row("SELECT store_id FROM vault_op", [], |r| r.get(0))
            .unwrap();
        let (sub, name) = Blob {
            id: StoreId(id),
            part,
        }
        .names();
        w.lib().join(".vernicia/vault").join(sub).join(name)
    }
    fn change_plain(w: &World) {
        fs::write(w.lib().join("2024/05/01/a_modified.jpg"), b"a changed file").unwrap();
    }
    fn delete_plain_file(w: &World) {
        fs::remove_file(w.lib().join("2024/05/01/a_modified.jpg")).unwrap();
    }
    fn delete_all_plain(w: &World) {
        for n in ["a.jpg", "a_modified.jpg", "a.jpg.xmp", "a.xmp"] {
            let _ = fs::remove_file(w.lib().join("2024/05/01").join(n));
        }
    }
    fn damage_store(w: &World) {
        let p = store_file(w, Part::File(0));
        let mut b = fs::read(&p).unwrap();
        *b.last_mut().unwrap() ^= 1;
        fs::write(p, b).unwrap();
    }
    fn delete_meta(w: &World) {
        fs::remove_file(store_file(w, Part::Meta)).unwrap();
    }
    fn move_store_away(w: &World) {
        fs::rename(w.lib().join(".vernicia/vault"), w.root.join("away")).unwrap();
    }
    fn other_item(w: &World) {
        // As after the restore of another database: the id is another picture.
        let o = w.open();
        let z = item(&o.db, "z.jpg");
        exec(&o.db, &format!("UPDATE vault_op SET item_id = {z}"));
    }
    fn no_files(w: &World) {
        exec(
            &w.open().db,
            "DELETE FROM vault_op_file WHERE rel_path IS NOT NULL",
        );
    }
    // A row of another program: the CHECK of the table did not run.
    fn unchecked(w: &World, q: &'static str) {
        let o = w.open();
        let job = move |c: &mut Connection| {
            c.execute_batch(&format!(
                "PRAGMA ignore_check_constraints = ON; {q}; PRAGMA ignore_check_constraints = OFF"
            ))
        };
        o.db.writer().call(job).recv().unwrap().unwrap();
    }
    fn wrong_length(w: &World) {
        unchecked(
            w,
            "UPDATE vault_op_file SET sha256 = x'00' WHERE part = '1'",
        );
    }
    fn wrong_id(w: &World) {
        unchecked(w, "UPDATE vault_op SET store_id = x'00'");
    }
    // The work, the kill, the change, then: the plain files of the item stay, the store files stay, a note.
    let cases: [(&str, &str, &str, Change, bool, bool, bool); 22] = [
        (
            "changed at planned",
            "lock",
            "vault-lock-placed#6",
            change_plain,
            true,
            true,
            true,
        ),
        (
            "missing at planned",
            "lock",
            "vault-lock-placed#6",
            delete_plain_file,
            true,
            true,
            true,
        ),
        (
            "no files in the row",
            "lock",
            "vault-lock-placed#6",
            no_files,
            true,
            true,
            true,
        ),
        (
            "damaged store at planned",
            "lock",
            "vault-lock-placed#6",
            damage_store,
            true,
            false,
            false,
        ),
        (
            "changed at verified",
            "lock",
            "vault-lock-verified",
            change_plain,
            true,
            true,
            true,
        ),
        (
            "missing at verified",
            "lock",
            "vault-lock-verified",
            delete_plain_file,
            true,
            true,
            true,
        ),
        (
            "changed at deleting",
            "lock",
            "vault-lock-deleting",
            change_plain,
            true,
            true,
            true,
        ),
        (
            "missing at deleting",
            "lock",
            "vault-lock-deleting",
            delete_plain_file,
            false,
            true,
            false,
        ),
        (
            "rows of a wrong length",
            "lock",
            "vault-lock-deleting",
            wrong_length,
            true,
            true,
            false,
        ),
        (
            "store id of a wrong length",
            "lock",
            "vault-lock-deleting",
            wrong_id,
            true,
            true,
            false,
        ),
        (
            "damaged at verified, one gone",
            "lock",
            "vault-plain-deleted#1",
            damage_store,
            true,
            true,
            true,
        ),
        (
            "no .m, one gone",
            "lock",
            "vault-plain-deleted#1",
            delete_meta,
            true,
            true,
            true,
        ),
        (
            "another item, one gone",
            "lock",
            "vault-plain-deleted#1",
            other_item,
            true,
            true,
            true,
        ),
        (
            "store away, one gone",
            "lock",
            "vault-plain-deleted#1",
            move_store_away,
            true,
            true,
            true,
        ),
        (
            "store away at verified",
            "lock",
            "vault-lock-verified",
            move_store_away,
            true,
            true,
            false,
        ),
        (
            "damaged at unlock",
            "unlock",
            "vault-unlock-placed#4",
            damage_store,
            true,
            true,
            true,
        ),
        (
            "no .m at unlock",
            "unlock",
            "vault-unlock-placed#4",
            delete_meta,
            true,
            true,
            true,
        ),
        (
            "missing at unlock",
            "unlock",
            "vault-unlock-placed#4",
            delete_all_plain,
            false,
            true,
            false,
        ),
        (
            "store away at unlock",
            "unlock",
            "vault-unlock-placed#4",
            move_store_away,
            true,
            true,
            true,
        ),
        (
            "changed at recorded",
            "unlock",
            "vault-unlock-recorded",
            change_plain,
            true,
            true,
            true,
        ),
        (
            "missing at recorded",
            "unlock",
            "vault-unlock-recorded",
            delete_plain_file,
            true,
            true,
            true,
        ),
        (
            "store away at recorded",
            "unlock",
            "vault-unlock-recorded",
            move_store_away,
            true,
            true,
            false,
        ),
    ];
    for (name, work, kill, change, plain, store, note) in cases {
        let w = World::new("table");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        let arg = match work {
            "lock" => id.to_string(),
            _ => lock_ok(&o, &key, &[id])[0].to_string(),
        };
        drop(o);
        w.killed(&format!("{work} {arg}"), kill);
        change(&w);
        let away = w.root.join("away");
        let place = |w: &World| match away.exists() {
            true => away.clone(),
            false => w.lib().join(".vernicia/vault"),
        };
        fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
            let mut out = BTreeMap::new();
            for n in 0..=255u8 {
                for f in fs::read_dir(dir.join(hex(&[n]))).into_iter().flatten() {
                    let p = f.unwrap().path();
                    out.insert(p.clone(), fs::read(p).unwrap());
                }
            }
            out
        }
        let before = (w.plains(), tree(&place(&w)));
        let o = w.open();
        let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
        let after = (w.plains(), tree(&place(&w)));
        assert_eq!(!notes.is_empty(), note, "{name}: {notes:?}");
        if note && name.starts_with("changed") {
            assert!(notes[0].0.contains("a_modified.jpg"), "{name}: {notes:?}");
        }
        assert_eq!(
            after.1,
            if store { before.1 } else { BTreeMap::new() },
            "{name}"
        );
        if plain {
            assert_eq!(after.0, before.0, "{name}");
        } else {
            assert_eq!(after.0.len(), 1, "{name}: only the other picture");
            assert!(lib(&w, "z.jpg").exists(), "{name}");
        }
        assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0, "{name}");
        assert_eq!(
            recover(&o.db, &o.thumbs, &NEVER).unwrap(),
            Vec::new(),
            "{name}: it converges"
        );
    }
}

/// An unlock at `planned`: a file that another item of the library names now is not deleted.
#[test]
#[cfg(feature = "it")]
fn the_recovery_keeps_a_file_with_a_row() {
    let w = World::new("own-row");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let store = lock_ok(&o, &key, &[id])[0];
    drop(o);
    w.killed(&format!("unlock {store}"), "vault-unlock-placed#4");
    let o = w.open();
    exec(
        &o.db,
        "INSERT INTO file (rel_path, name, size, mtime, sha256, format)
             VALUES (CAST('2024/05/01/a.jpg' AS BLOB), 'x', 1, 1, zeroblob(32), 'x')",
    );
    recover(&o.db, &o.thumbs, &NEVER).unwrap();
    let left: Vec<_> = w.plains().into_keys().collect();
    assert_eq!(
        left,
        ["a.jpg", "z.jpg"].map(|n| Path::new("2024/05/01").join(n))
    );
    assert_eq!(w.stored(&[&key.key]).len(), 1);
}

/// B7: crafted journal rows move no file, and they go.
#[test]
fn crafted_rows_move_no_file() {
    let w = World::new("crafted");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let z = item(&o.db, "z.jpg");
    let store = lock_ok(&o, &key, &[z])[0];
    let outside = w.root.join("outside.jpg");
    fs::write(&outside, b"outside").unwrap();
    let before = (w.plains(), w.stored(&[&key.key]));
    let sha = hex(&super::super::tests::sha256(b"outside"));
    for path in [
        "../outside.jpg",
        "/etc/passwd",
        ".vernicia/library.db",
        "2024/./x.jpg",
    ] {
        let slots = format!("x'{}'", hex(&w.vault().slots_hash().unwrap()));
        for (dir, step, item, slots) in [
            ("lock", "verified", id.to_string(), "NULL"),
            ("lock", "deleting", id.to_string(), &slots),
            ("unlock", "planned", "NULL".into(), &slots),
        ] {
            exec(
                &o.db,
                &format!(
                    "INSERT INTO vault_op VALUES (1, '{dir}', {item}, x'{store}', '{step}', {slots});
                     INSERT INTO vault_op_file VALUES (1, '0', CAST('{path}' AS BLOB), 7, x'{sha}', 9, x'{sha}');"
                ),
            );
            recover(&o.db, &o.thumbs, &NEVER).unwrap();
            assert!(outside.exists(), "{path}");
            assert_eq!((w.plains(), w.stored(&[&key.key])), before, "{path}");
            assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0);
        }
    }
}

/// A folder that nobody can read: the state is not known, so the row stays, nothing moves, and no other lock starts.
#[test]
#[cfg(feature = "it")]
fn an_unknown_state_keeps_the_row() {
    if rustix::process::geteuid().is_root() {
        return;
    }
    let w = World::new("unknown");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    drop(o);
    w.killed(&format!("lock {id}"), "vault-plain-deleted#1");
    let dir = w.lib().join("2024/05/01");
    let before = (w.plains(), w.stored(&[&key.key]));
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o000)).unwrap();
    let o = w.open();
    let e = recover(&o.db, &o.thumbs, &NEVER).unwrap_err();
    // The text names the picture and tells what to do.
    assert_eq!(e.kind, Kind::Waits);
    assert!(e.text.starts_with("2024/05/01/a.jpg: "), "{e:?}");
    assert!(
        e.text.contains("Then open the library again."),
        "{}",
        e.text
    );
    let r = lock(
        &o.db,
        &o.thumbs,
        &Fake,
        &key,
        &[item(&o.db, "z.jpg")],
        &go(),
    );
    assert!(r.done.is_empty() && r.failed.is_empty());
    assert_eq!(r.stopped.unwrap().text, e.text);
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 1);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!((w.plains(), w.stored(&[&key.key])), before);
    assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap(), Vec::new());
    assert_eq!(w.plains().len(), 1);
}

/// A database from the time before the lock: its item has no files, and the unlock makes a second item with other
/// names. No file is lost.
#[test]
fn a_restored_database_loses_no_file() {
    let w = World::new("restored");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let files = w.plains();
    let copy = w.root.join("copy.db");
    let to = copy.to_str().unwrap().to_owned();
    o.db.writer()
        .call(move |c| c.execute("VACUUM INTO ?1", [to]).map(drop))
        .recv()
        .unwrap()
        .unwrap();
    let ids = lock_ok(&o, &key, &[id]);
    let db = o.db.path().to_owned();
    drop(o);
    for end in ["-wal", "-shm"] {
        let _ = fs::remove_file(format!("{}{end}", db.display()));
    }
    fs::copy(&copy, &db).unwrap();
    let o = w.open();
    assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap(), Vec::new());
    lock_fails(&o, &key, id);
    assert_eq!(w.stored(&[&key.key]).len(), 1);
    unlock_ok(&o, &key, &ids);
    let mut now: Vec<_> = w.plains().into_values().collect();
    let mut was: Vec<_> = files.into_values().collect();
    now.sort();
    was.sort();
    assert_eq!(now, was);
}

/// Every amount of free space from none to enough: a lock and an unlock end or change nothing.
#[test]
#[cfg(feature = "it")]
fn a_full_disk_loses_no_file() {
    if Path::new("/.flatpak-info").exists() {
        eprintln!("SKIP: no unshare in the Flatpak build sandbox");
        return;
    }
    let w = World::new("full");
    let script = "mount -t tmpfs -o size=90m tmpfs \"$1/lib\" && exec \"$2\" --exact vault::moves::tests::child --nocapture";
    let out = Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", script, "sh"])
        .arg(&w.root)
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, &w.root)
        .env(WORK, "full")
        .env_remove(vernicia_failpoint::ENV)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success() && text.contains("child: done"),
        "{text}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    quiet("full disk", &out.stderr);
    println!("{text}");
}

#[cfg(feature = "it")]
fn full_disk_child(w: &World) {
    let o = w.open();
    let id = rich(w, &o);
    let big = |t: &str| [photo(MAY_1 + 7, t), vec![b'x'; 700_000]].concat();
    w.import(&o, &[("big.jpg", big("big"))]);
    let key = w.new_lock(&o, PASSWORD);
    let all: Vec<_> = w.plains().into_values().collect();
    let fill = w.root.join("lib/.vernicia/fill");
    let mut results = BTreeMap::new();
    let mut place = vec![id, item(&o.db, "big.jpg")];
    let mut store = Vec::new();
    for free in (0..60u64).map(|n| n * 32 * 1024) {
        for work in ["lock", "unlock"] {
            let st = rustix::fs::statvfs(w.lib()).unwrap();
            let room = st.f_bavail * st.f_frsize;
            fs::write(&fill, vec![0; room.saturating_sub(free) as usize]).unwrap();
            let (done, failed) = if work == "lock" {
                let r = lock(&o.db, &o.thumbs, &Fake, &key, &place, &go());
                (
                    r.done.len(),
                    r.failed.len() + usize::from(r.stopped.is_some()),
                )
            } else {
                let r = unlock(&o.db, &o.thumbs, &key.key, &store, &go());
                (
                    r.done.len(),
                    r.failed.len() + usize::from(r.stopped.is_some()),
                )
            };
            let count = w.count(&[&key.key]);
            assert!(
                all.iter()
                    .all(|b| count.get(b).is_some_and(|c| c.0 + c.1 >= 1)),
                "{work} {free}"
            );
            fs::remove_file(&fill).unwrap();
            // With space again, the recovery ends each open work.
            recover(&o.db, &o.thumbs, &NEVER).unwrap();
            w.clean(&o);
            let count = w.count(&[&key.key]);
            assert!(
                all.iter()
                    .all(|b| count.get(b).is_some_and(|c| c.0 + c.1 == 1)),
                "{work} {free}"
            );
            *results.entry((work, done, failed)).or_insert(0) += 1;
            place = items(&o.db);
            place.retain(|i| *i != item(&o.db, "z.jpg"));
            store = w.vault().ids().unwrap();
        }
    }
    println!("full disk: {results:?}");
    assert!(
        results.keys().any(|r| r.2 > 0),
        "control: the disk was full"
    );
    assert!(results.keys().any(|r| r.0 == "lock" && r.1 > 0 && r.2 == 0));
}

/// Another process reads the thumbnail cache. Before the first delete, all files stay. After it, the row stays, the text
/// tells that the picture is locked, and the next recovery ends the lock.
#[test]
fn a_failed_delete_of_the_thumbnails_waits() {
    let w = World::new("thumbs-busy");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let reader = std::rc::Rc::new(std::cell::RefCell::new(None));
    let hold = |point| {
        let (r, path) = (reader.clone(), w.root.join("cache/thumbs.db"));
        let work = move || {
            let c = Connection::open(path).unwrap();
            c.execute_batch("BEGIN; SELECT count(*) FROM thumb;")
                .unwrap();
            *r.borrow_mut() = Some(c);
        };
        DURING.set(Some((point, Box::new(work))));
    };
    let before = w.plains();
    hold("verified");
    let (e, _) = lock_fails(&o, &key, id);
    assert!(e.text.contains("thumbnails"), "{}", e.text);
    reader.borrow_mut().take();
    assert_eq!(w.plains(), before);
    w.clean(&o);
    hold("deleting");
    let (e, _) = lock_fails(&o, &key, id);
    assert_eq!(e.kind, Kind::Waits);
    assert!(
        e.text
            .starts_with("2024/05/01/a.jpg: this picture is locked, but"),
        "{}",
        e.text
    );
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 1);
    assert_eq!(w.stored(&[&key.key]).len(), 1);
    reader.borrow_mut().take();
    assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap(), Vec::new());
    w.clean(&o);
    assert_eq!((w.plains().len(), items(&o.db).len()), (1, 1));
}

/// VLT-002: a lock deletes the stored previews of all versions of the picture, also the mark of a failed one. Control: the
/// preview of the other picture stays.
#[test]
fn a_lock_deletes_the_stored_previews() {
    let w = World::new("previews");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let library = o.db.library_id().unwrap();
    o.thumbs.set_place(Place::new(o.db.library(), &library));
    let space = thumbs::namespace(o.db.library(), &library);
    let files = rows::version_files(&o.db.reader().unwrap(), id).unwrap();
    let locked = files.iter().map(|f| thumbs::library_key(&space, &f.sha256));
    let other = thumbs::library_key(&space, &[9; 32]);
    let previews = o.thumbs.previews();
    for (i, k) in locked.chain([other]).enumerate() {
        let jpeg: &[u8] = if i == 1 { b"" } else { b"\xff\xd8\xff\xd9" };
        assert!(previews.put(&k, 2560, jpeg, previews.purges()).unwrap());
    }
    let edges = || names_below(&w.root.join("cache/previews")).into_iter();
    let count = || {
        edges()
            .map(|d| fs::read_dir(d).unwrap().count())
            .sum::<usize>()
    };
    assert_eq!(count(), files.len() + 1);
    assert!(files.len() > 1, "a picture with versions");
    // A link in place of the folder: the lock stops before the first delete and names the folder.
    let (folder, away) = (w.root.join("cache/previews"), w.root.join("away"));
    let before = w.plains();
    fs::rename(&folder, &away).unwrap();
    symlink(&away, &folder).unwrap();
    let (e, _) = lock_fails(&o, &key, id);
    assert!(e.text.contains(folder.to_str().unwrap()), "{}", e.text);
    assert!(!e.text.contains("windows"), "{}", e.text);
    assert_eq!(w.plains(), before);
    fs::remove_file(&folder).unwrap();
    fs::rename(&away, &folder).unwrap();
    w.clean(&o);
    lock_ok(&o, &key, &[id]);
    assert!(previews.get(&other).is_some());
    assert_eq!(count(), 1);
}

/// The log of each error of these tests has no name, path, text or hash of a picture. The kill tests check the log of
/// each of their processes. Controls: the scan finds a mark, and the log has the lines of the module.
#[test]
fn the_log_names_no_picture() {
    let found = std::panic::catch_unwind(|| quiet("control", b"Warn vault: 2024/05/01/a"));
    assert!(found.is_err(), "control");
    let mut lines = 0;
    for name in [
        "a_missing_plain_file_stops_the_lock",
        "a_change_during_the_lock_gives_a_new_try",
        "a_lock_that_stops_keeps_the_new_values",
        "items_that_cannot_move_change_nothing",
        "a_lost_slot_file_stops_the_lock",
        "a_running_import_and_a_stop_keep_the_items",
        "a_change_during_the_lock_deletes_no_plain_file",
        "a_picture_without_a_thumbnail_moves",
        "a_damaged_store_file_stops_the_unlock",
        "an_unclear_sidecar_stays",
        "a_taken_name_gets_a_number",
        "crafted_rows_move_no_file",
        "a_failed_delete_of_the_thumbnails_waits",
        "a_failed_flush_before_the_delete_stops_the_lock",
        "an_unlock_tells_about_the_place_of_the_folder",
        "a_hard_link_gives_a_note",
        "an_album_comes_back_by_its_id_and_time",
        #[cfg(feature = "it")]
        "the_recovery_keeps_only_a_changed_file",
        #[cfg(feature = "it")]
        "the_recovery_deletes_nothing_after_a_change_of_the_slot_files",
        #[cfg(feature = "it")]
        "the_way_out_needs_no_open_store",
        #[cfg(feature = "it")]
        "a_missing_folder_or_a_locked_folder_waits",
        #[cfg(feature = "it")]
        "the_recovery_follows_its_table",
        #[cfg(feature = "it")]
        "an_unknown_state_keeps_the_row",
    ] {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                &format!("vault::moves::tests::{name}"),
                "--nocapture",
            ])
            .env_remove(vernicia_failpoint::ENV)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("1 passed"),
            "{name}: {text}"
        );
        quiet(name, &out.stderr);
        lines += String::from_utf8_lossy(&out.stderr)
            .matches(" vault: ")
            .count();
    }
    println!("{lines} log lines of the module");
    assert!(lines > 20, "control: {lines}");
}

/// How long a test waits for another process before it fails. A pass never waits this long.
const PATIENCE: Duration = Duration::from_secs(120);

fn wait_for(p: &Path) {
    let start = std::time::Instant::now();
    while !p.exists() {
        assert!(start.elapsed() < PATIENCE, "{p:?} does not come");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Tells the other process that this one is at its point, and waits for its answer.
fn hold(root: &Path) {
    fs::write(root.join("at"), b"").unwrap();
    wait_for(&root.join("go"));
}

/// `lock <point> <item>`, `unlock <point> <store id>` or `import`: it stops at the point and waits.
fn hold_child(w: &World, arg: &str) {
    let o = w.open();
    let words: Vec<_> = arg.split(' ').collect();
    let root = w.root.clone();
    if words[0] == "import" {
        let r = w.import(&o, &[("i.jpg", photo(MAY_1 + 9000, "HOLD"))]);
        assert_eq!(r.counts().imported, 1);
        return;
    }
    let point = ["read back", "deleting", "placed"]
        .into_iter()
        .find(|p| p.replace(' ', "-") == words[1])
        .unwrap();
    DURING.set(Some((point, Box::new(move || hold(&root)))));
    if words[0] == "lock" {
        lock_ok(&o, &w.opened(PASSWORD), &[words[2].parse().unwrap()]);
    } else {
        unlock_ok(
            &o,
            &w.opened(PASSWORD),
            &[StoreId::parse(words[2]).unwrap()],
        );
    }
}

/// Two processes: one is in the middle of a lock, an unlock or an import. The other one imports, edits, trashes, locks and
/// recovers. It changes no file of the first one, and the first one ends as if it was alone.
#[test]
fn a_second_process_waits_or_stops() {
    let w = World::new("two");
    let o = w.open();
    rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let z = item(&o.db, "z.jpg");
    let edit = |id, n| {
        let e = db::Edit::Rating(n);
        let r =
            o.db.writer()
                .call(move |c| db::apply_edit(c, id, &e, db::Origin::Owner, None));
        r.recv().unwrap().map(drop).map_err(|e| e.kind)
    };
    for (n, work) in ["lock read-back", "unlock placed", "lock deleting", "import"]
        .iter()
        .enumerate()
    {
        let arg = match *work {
            "import" => String::new(),
            "unlock placed" => format!(" {}", w.vault().ids().unwrap()[0]),
            _ => format!(" {}", item(&o.db, "a.jpg")),
        };
        let is_lock = work.starts_with("lock");
        let mut c = w
            .command(&format!("hold {work}{arg}"), "")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for(&w.root.join("at"));
        assert!(
            c.try_wait().unwrap().is_none(),
            "{work}: the other process waits"
        );
        let state = || {
            (
                w.plains(),
                w.stored(&[&key.key]),
                number(&o.db, "SELECT count(*) FROM vault_op"),
            )
        };
        let before = state();
        assert_eq!(before.2, i64::from(*work != "import"), "{work}");
        // The recovery at an open.
        assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap(), Vec::new());
        import::recover(&o.db, &Fake).unwrap();
        edit(z, n as u8 + 1).unwrap();
        if is_lock {
            let id = item(&o.db, "a.jpg");
            assert_eq!(edit(id, 1), Err(db::Kind::Busy), "{work}");
            assert!(
                crate::trash::trash(&o.db, &crate::trash::Desk::none(), &[id]).is_err(),
                "{work}"
            );
        }
        if *work == "import" {
            // The full wait of a lock, one time.
            let r = lock(&o.db, &o.thumbs, &Fake, &key, &[z], &go());
            assert_eq!((r.done.len(), r.stopped.unwrap().kind), (0, Kind::Busy));
        } else {
            let e = Work::open(&o.db, &o.thumbs, Duration::ZERO)
                .and_then(Work::begun)
                .err()
                .unwrap();
            assert_eq!(e.kind, Kind::Busy, "{work}");
            let r = w.import(&o, &[("new.jpg", photo(MAY_1 + 7000, "refused"))]);
            assert_eq!(r.counts().imported, 0, "{work}");
            assert!(r.stopped.unwrap().contains("works with this library now"));
        }
        assert_eq!(state(), before, "{work}");
        fs::write(w.root.join("go"), b"").unwrap();
        let out = c.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && text.contains("child: done"),
            "{work}: {text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        quiet(work, &out.stderr);
        fs::remove_file(w.root.join("at")).unwrap();
        fs::remove_file(w.root.join("go")).unwrap();
        w.clean(&o);
        assert_eq!(
            w.stored(&[&key.key]).len(),
            usize::from(*work != "unlock placed"),
            "{work}"
        );
    }
    assert_eq!(items(&o.db).len(), 2);
    assert_eq!(w.plains().len(), 2);
}

/// VLT-006: the import skips the bytes of a locked picture as "deleted before". Control: other bytes import.
#[test]
fn the_bytes_of_a_locked_picture_are_not_imported_again() {
    let w = World::new("again");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[id]);
    let new = photo(MAY_1 + 5000, "new");
    let r = w.import(
        &o,
        &[("copy.jpg", photo(MAY_1, "original")), ("new.jpg", new)],
    );
    let skip = import::Outcome::DeletedBefore;
    assert_eq!(r.outcome("copy.jpg"), Some(&skip));
    assert_eq!(r.counts().imported, 1);
}

/// VLT-004: an album with a new name gets the item back. An album that is gone does not come back, also when another one
/// has its id.
#[test]
fn an_album_comes_back_by_its_id_and_time() {
    let w = World::new("album");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let ids = lock_ok(&o, &key, &[id]);
    exec(&o.db, "UPDATE album SET name = 'a new name'");
    let new = unlock_ok(&o, &key, &ids);
    assert_eq!(number(&o.db, "SELECT count(*) FROM album_item"), 1);
    let ids = lock_ok(&o, &key, &new);
    exec(
        &o.db,
        "DELETE FROM album; INSERT INTO album VALUES (5, 'another', 78)",
    );
    let r = unlock(&o.db, &o.thumbs, &key.key, &ids, &go());
    assert!(r.notes[0].0.contains("the album \"a new name\" is gone"));
    // A log of a result or of an error has no name.
    let e = Failure::from(Error::new(Kind::Io, "a.jpg"));
    let log = format!("{r:?} {e:?} {e}");
    assert!(
        !log.contains("a new name") && !log.contains(".jpg"),
        "{log}"
    );
    assert_eq!(number(&o.db, "SELECT count(*) FROM album_item"), 0);
    assert_eq!(number(&o.db, "SELECT count(*) FROM album"), 1);
}

/// The proof values: a damaged store file gives none, and a file that changed after the proof stays.
#[test]
fn a_delete_needs_a_good_copy_and_an_unchanged_file() {
    let w = World::new("proof");
    let o = w.open();
    w.import(&o, &[("p.jpg", photo(MAY_1, "proof"))]);
    let key = w.new_lock(&o, PASSWORD).key;
    let v = w.vault();
    let lib = File::open(w.lib()).unwrap();
    let rel = PathBuf::from("2024/05/01/p.jpg");
    let path = w.lib().join(&rel);
    let blob = Blob {
        id: StoreId::random().unwrap(),
        part: Part::File(0),
    };
    let bytes = photo(MAY_1, "proof");
    let stored = v
        .place(v.encrypt(&key, blob, &bytes[..], &NEVER).unwrap())
        .unwrap();
    let state = || match plain::now(lib.as_fd(), &rel, &stored.plain, &NEVER).unwrap() {
        Now::Same(p) => p,
        _ => panic!("the file is unchanged"),
    };
    let proof = || Copied::read_back(&stored, v.checked(&key, &stored, &NEVER)?, state());
    let (sub, name) = blob.names();
    let store = w.lib().join(".vernicia/vault").join(sub).join(name);
    let good = fs::read(&store).unwrap();
    let mut bad = good.clone();
    *bad.last_mut().unwrap() ^= 1;
    fs::write(&store, &bad).unwrap();
    assert!(proof().is_err(), "a damaged copy");
    let journal = || Copied::from_journal(&v, state(), blob, stored.cipher).unwrap();
    assert!(journal().is_none());
    fs::write(&store, &good).unwrap();
    assert!(journal().is_some(), "control");
    // A good copy of another file is no proof.
    let b = Blob {
        id: StoreId::random().unwrap(),
        part: Part::File(0),
    };
    let another = v.encrypt(&key, b, &b"another file"[..], &NEVER).unwrap();
    let another = v.place(another).unwrap();
    let seen = v.checked(&key, &another, &NEVER).unwrap();
    let e = Copied::read_back(&another, seen, state()).err();
    assert_eq!(e.unwrap().kind, Kind::Damaged);
    // The copy goes away after the proof.
    let p = proof().unwrap();
    fs::rename(&store, w.root.join("copy")).unwrap();
    assert!(plain::delete_plain(lib.as_fd(), &v, &p).is_err());
    fs::rename(w.root.join("copy"), &store).unwrap();
    assert!(plain::delete_plain(lib.as_fd(), &v, &p).is_err());
    let p = proof().unwrap();
    // Another file with the same bytes, size and time takes the name.
    let time = fs::metadata(&path).unwrap().modified().unwrap();
    let other = w.root.join("other");
    fs::write(&other, &bytes).unwrap();
    File::options()
        .write(true)
        .open(&other)
        .unwrap()
        .set_modified(time)
        .unwrap();
    let old = w.root.join("old");
    fs::rename(&path, &old).unwrap();
    fs::rename(&other, &path).unwrap();
    assert!(!plain::delete_plain(lib.as_fd(), &v, &p).unwrap());
    // The same file with a write that keeps the size and the time.
    let p = proof().unwrap();
    fs::write(&path, &bytes).unwrap();
    File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(time)
        .unwrap();
    assert!(!plain::delete_plain(lib.as_fd(), &v, &p).unwrap());
    // The store files: a library file that changed after the proof stops the delete.
    let plains = [state()];
    let want = [(rel.clone(), stored.plain)];
    assert!(Complete::new(&[], &want).is_none() && Complete::new(&[], &[]).is_none());
    fs::write(&path, b"changed").unwrap();
    let all = Complete::new(&plains, &want).unwrap();
    assert!(!v.remove(lib.as_fd(), blob.id, &all).unwrap());
    assert!(store.exists());
    // Control.
    fs::write(&path, &bytes).unwrap();
    assert!(plain::delete_plain(lib.as_fd(), &v, &proof().unwrap()).unwrap());
    assert!(!path.exists());
}

/// A kill keeps the page cache, so this compares the order of the flushes with the new names, the deletes and the commits.
/// Each new name of the store is on the disk before the commit of `deleting`, and that commit is before the first delete.
#[test]
fn the_flushes_are_in_order() {
    let w = World::new("order");
    let o = w.open();
    w.import(
        &o,
        &[
            ("a.jpg", photo(MAY_1, "original")),
            ("a.jpg.xmp", b"<x>1</x>".to_vec()),
        ],
    );
    let key = w.new_lock(&o, PASSWORD);
    let sync = |c: &mut Connection| c.query_row("PRAGMA synchronous", [], |r| r.get::<_, i64>(0));
    assert_eq!(
        o.db.writer().call(sync).recv().unwrap().unwrap(),
        2,
        "a commit is on the disk"
    );
    let id = item(&o.db, "a.jpg");
    let lock = traced(&key, || drop(lock_ok(&o, &key, &[id])));
    let row = |s: &str| {
        s.lines()
            .map(|l| l.trim().to_owned())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
    };
    let placed = |part| {
        format!(
            "link .vernicia/vault/XX/N5.{part}\nsync .vernicia/vault/XX\nsync .vernicia/vault\n"
        )
    };
    // The files, the thumbnail and the metadata.
    let want = [
        "commit\n".into(),
        (1..=4)
            .map(|n| format!("sync .vernicia/vault/tmp/N{n}\n"))
            .collect::<String>(),
        "commit\n".into(),
        ["0", "1", "t", "m"].map(placed).concat(),
        "commit
         sync .vernicia/vault/slots/SLOT
         sync .vernicia/vault/slots
         sync .vernicia/vault
         sync .vernicia
         commit
         unlink 2024/05/01/a.jpg
         sync 2024/05/01
         unlink 2024/05/01/a.jpg.xmp
         sync 2024/05/01
         commit
         commit"
            .into(),
    ];
    assert_eq!(lock, row(&want.concat()));
    let store = w.vault().ids().unwrap();
    let unlock = traced(&key, || drop(unlock_ok(&o, &key, &store)));
    let folders = "sync 2024/05/01\nsync 2024/05\nsync 2024\nsync .\n".repeat(2);
    let want = [
        "commit\n",
        "sync .vernicia/tmp/N1\nsync .vernicia/tmp/N2\n",
        &folders,
        "commit
         link 2024/05/01/a.jpg
         link 2024/05/01/a.jpg.xmp\n",
        &folders,
        "commit
         unlink .vernicia/vault/XX/N3.m
         unlink .vernicia/vault/XX/N3.0
         unlink .vernicia/vault/XX/N3.1
         unlink .vernicia/vault/XX/N3.t
         sync .vernicia/vault/XX
         commit",
    ];
    assert_eq!(unlock, row(&want.concat()));
}

/// The same order for the recovery after a kill.
#[test]
#[cfg(feature = "it")]
fn the_recovery_flushes_in_order() {
    let w = World::new("order-recovery");
    let o = w.open();
    let sidecar = b"<x>1</x>".to_vec();
    w.import(
        &o,
        &[("a.jpg", photo(MAY_1, "original")), ("a.jpg.xmp", sidecar)],
    );
    let key = w.new_lock(&o, PASSWORD);
    drop(o);
    let trace = |work: &str, point: &str| {
        w.killed(work, point);
        let o = w.open();
        traced(&key, || {
            assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap(), Vec::new())
        })
    };
    let folders = ["sync 2024/05/01", "sync 2024/05", "sync 2024", "sync ."];
    let id = item(&w.open().db, "a.jpg");
    // Back to the library: no plain file moved, so there is nothing to flush there.
    let undo = trace(&format!("lock {id}"), "vault-lock-deleting");
    let store = ["m", "0", "1", "t"].map(|p| format!("unlink .vernicia/vault/XX/N1.{p}"));
    assert_eq!(undo[..4], store);
    assert_eq!(undo[4..], ["sync .vernicia/vault/XX", "commit"]);
    // Into the store: also the folder of the file that the killed process deleted.
    let go = trace(&format!("lock {id}"), "vault-plain-deleted#1");
    let gone = ["unlink 2024/05/01/a.jpg.xmp", "sync 2024/05/01"];
    assert_eq!(go, [&gone[..], &folders, &folders, &["commit"; 2]].concat());
    let ids = w.vault().ids().unwrap();
    let back = trace(&format!("unlock {}", ids[0]), "vault-unlock-placed#2");
    let both = ["unlink 2024/05/01/a.jpg", "sync 2024/05/01"];
    assert_eq!(
        back,
        [&both[..], &gone, &folders, &folders, &["commit"; 2]].concat()
    );
    assert_eq!(w.stored(&[&key.key]).len(), 1);
}

/// The flush of a folder of the store fails before the first delete: all plain files stay.
#[test]
fn a_failed_flush_before_the_delete_stops_the_lock() {
    let w = World::new("flush");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let before = w.plains();
    let fault = &super::super::tests::SYNC_FAULT;
    DURING.set(Some(("verified", Box::new(|| fault.set(Some(Errno::IO))))));
    let (e, _) = lock_fails(&o, &key, id);
    fault.set(None);
    assert_eq!(e.kind, Kind::Waits, "the recovery had the same error");
    assert_eq!(w.plains(), before);
    recover(&o.db, &o.thumbs, &NEVER).unwrap();
    assert_eq!(w.plains(), before);
    w.clean(&o);
}

/// B7: a row with the right hashes and good store files names one more file: a file of another item, or a library file
/// with no row. Nothing goes. Control: the same row without the extra file ends the lock.
#[test]
#[cfg(feature = "it")]
fn a_row_with_a_file_of_another_item_deletes_nothing() {
    for extra in ["z.jpg", "free.jpg", "free.jpg.xmp", ""] {
        let w = World::new("extra");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        let dir = w.lib().join("2024/05/01");
        for n in ["free.jpg", "free.jpg.xmp"] {
            fs::write(dir.join(n), photo(MAY_1, n)).unwrap();
        }
        drop(o);
        w.killed(&format!("lock {id}"), "vault-plain-deleted#1");
        let o = w.open();
        if !extra.is_empty() {
            let store = names_below(&w.lib().join(".vernicia/vault"));
            let zero = store
                .iter()
                .find(|p| p.extension().is_some_and(|e| e == "0"))
                .unwrap();
            fs::copy(zero, zero.with_extension("9")).unwrap();
            let b = fs::read(dir.join(extra)).unwrap();
            let sha = hex(&super::super::tests::sha256(&b));
            exec(
                &o.db,
                &format!(
                    "INSERT INTO vault_op_file SELECT op_id, '9', CAST('2024/05/01/{extra}' AS BLOB), {}, x'{sha}',
                         store_size, store_sha256 FROM vault_op_file WHERE part = '0'",
                    b.len()
                ),
            );
        }
        let before = w.plains();
        let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
        assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0, "{extra}");
        if extra.is_empty() {
            assert_eq!((notes.len(), w.plains().len()), (0, 3), "control");
        } else {
            assert_eq!((notes.len(), w.plains()), (1, before), "{extra}");
        }
        assert_eq!(w.stored(&[&key.key]).len(), 1);
    }
}

/// One file is gone, one changed, and the others are good: the recovery deletes only the good ones.
#[test]
#[cfg(feature = "it")]
fn the_recovery_keeps_only_a_changed_file() {
    for work in ["lock", "unlock"] {
        let w = World::new("mixed");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        let (arg, kill) = match work {
            "lock" => (id.to_string(), "vault-plain-deleted#1"),
            _ => (
                lock_ok(&o, &key, &[id])[0].to_string(),
                "vault-unlock-placed#4",
            ),
        };
        drop(o);
        w.killed(&format!("{work} {arg}"), kill);
        let dir = w.lib().join("2024/05/01");
        let p = [dir.join("a_modified.jpg"), dir.join("a.jpg")];
        let p = p.into_iter().find(|p| p.exists()).unwrap();
        fs::write(&p, b"changed").unwrap();
        let o = w.open();
        let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
        assert_eq!(notes.len(), 1, "{work}");
        assert!(
            notes[0]
                .0
                .starts_with(&name(p.strip_prefix(w.lib()).unwrap()))
        );
        let left: Vec<_> = w.plains().into_values().collect();
        assert_eq!(
            left.len(),
            2,
            "{work}: the other picture and the changed file"
        );
        assert!(left.contains(&b"changed".to_vec()));
        assert_eq!(w.stored(&[&key.key]).len(), 1, "{work}");
        w.clean(&o);
    }
}

/// VLT-003: another program changes a file, and the lock or the recovery ends with the picture in the store. The program
/// stops before the user saw the message: each next start gives it again, until [`told`]. Then the path is in no file of
/// the database.
#[test]
#[cfg(feature = "it")]
fn a_message_about_a_changed_file_waits_for_the_user() {
    let deleted = "vault-plain-deleted#1";
    for (work, first, second) in [
        ("lock", deleted, "vault-lock-rows"),
        ("lock", deleted, "vault-lock-end"),
        ("unlock", "vault-unlock-placed#4", ""),
        ("no kill", "", ""),
    ] {
        let w = World::new("stay");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        let dir = w.lib().join("2024/05/01");
        let own = [dir.join("a_modified.jpg"), dir.join("a.jpg")];
        if work == "no kill" {
            let p = own[0].clone();
            let change = move || fs::write(p, b"changed").unwrap();
            DURING.set(Some(("deleting", Box::new(change))));
            // The end of the row fails: the message has no row before the end.
            let on_writer =
                |q: &'static str| write(&o.db, move |tx| tx.execute_batch(q).map_err(sql));
            on_writer(
                "CREATE TEMP TRIGGER full BEFORE DELETE ON main.vault_op \
                 BEGIN SELECT RAISE(ABORT, 'full'); END",
            )
            .unwrap();
            let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id], &go());
            assert_eq!(r.stopped.unwrap().kind, Kind::Waits);
            assert_eq!(r.notes.len(), 0);
            assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 1);
            assert_eq!(number(&o.db, "SELECT count(*) FROM vault_stay"), 0);
            on_writer("DROP TRIGGER temp.full").unwrap();
            drop(o);
        } else {
            let arg = match work {
                "lock" => id.to_string(),
                _ => lock_ok(&o, &key, &[id])[0].to_string(),
            };
            drop(o);
            w.killed(&format!("{work} {arg}"), first);
            fs::write(own.iter().find(|p| p.exists()).unwrap(), b"changed").unwrap();
            if !second.is_empty() {
                w.killed("recover", second);
            }
        }
        let path = own.iter().find(|p| p.exists()).unwrap();
        let rel = path.strip_prefix(w.lib()).unwrap();
        let in_database = || {
            let files =
                ["vernicia.db", "vernicia.db-wal"].map(|n| w.lib().join(".vernicia").join(n));
            let all = files.map(|p| fs::read(p).unwrap_or_default()).concat();
            let rel = rel.as_os_str().as_bytes();
            all.windows(rel.len()).any(|b| b == rel)
        };
        let vault = w.lib().join(".vernicia/vault");
        let away = w.root.join("away");
        // The message does not need the store.
        for store in [true, false] {
            if !store {
                fs::rename(&vault, &away).unwrap();
            }
            let o = w.open();
            let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
            if !store {
                fs::rename(&away, &vault).unwrap();
            }
            assert_eq!(notes.len(), 1, "{work} {second} {store}");
            assert!(notes[0].0.starts_with(&name(rel)), "{}", notes[0].0);
            assert!(notes[0].0.contains("still readable"));
            assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0);
        }
        assert!(in_database(), "control");
        let o = w.open();
        told(&o.db, staying(&o.db).unwrap()).unwrap();
        assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap().len(), 0);
        drop(o);
        assert!(!in_database(), "{work} {second}");
        assert_eq!(fs::read(path).unwrap(), b"changed");
        assert_eq!(w.stored(&[&key.key]).len(), 1);
    }
}

/// The window closes during the recovery: it ends with the row, before a file changes. The next one ends the lock.
#[test]
#[cfg(feature = "it")]
fn a_stop_of_the_recovery_keeps_the_row() {
    let w = World::new("stop");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    drop(o);
    w.killed(&format!("lock {id}"), "vault-plain-deleted#1");
    let before = (w.plains(), w.stored(&[&key.key]));
    let o = w.open();
    let e = recover(&o.db, &o.thumbs, &AtomicBool::new(true)).unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled);
    assert_eq!((w.plains(), w.stored(&[&key.key])), before);
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 1);
    recover(&o.db, &o.thumbs, &NEVER).unwrap();
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0);
    assert_eq!(items(&o.db).len(), 1);
}

/// VLT-003: the window closes after the recovery of one row with a message. Nobody saw the message, so the next recovery
/// gives it again.
#[test]
fn a_stop_after_a_message_gives_it_again() {
    let w = World::new("kept");
    let o = w.open();
    rich(&w, &o);
    w.new_lock(&o, PASSWORD);
    write(&o.db, |tx| {
        for id in 1..=2 {
            tx.execute(
                "INSERT INTO vault_op (id, direction, store_id, step) VALUES (?1, 'unlock', ?2, 'planned')",
                params![id, [id as u8; 16]],
            )
            .map_err(sql)?;
            tx.execute(
                "INSERT INTO vault_op_file (op_id, part, rel_path, size, sha256) VALUES (?1, '0', ?2, 1, zeroblob(32))",
                params![id, format!("gone{id}.jpg").as_bytes()],
            )
            .map_err(sql)?;
        }
        Ok(())
    })
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let s = stop.clone();
    DURING.set(Some((
        "kept",
        Box::new(move || s.store(true, Ordering::Relaxed)),
    )));
    let e = recover(&o.db, &o.thumbs, &stop).unwrap_err();
    assert_eq!(e.kind, Kind::Cancelled);
    // The disk is full at the delete of the rows: they wait, and the window can offer the way out.
    let on_writer = |q: &'static str| write(&o.db, move |tx| tx.execute_batch(q).map_err(sql));
    on_writer(
        "CREATE TEMP TRIGGER full BEFORE DELETE ON main.vault_op WHEN old.id = 2 \
         BEGIN SELECT RAISE(ABORT, 'full'); END",
    )
    .unwrap();
    for _ in 0..2 {
        let e = recover(&o.db, &o.thumbs, &NEVER).unwrap_err();
        assert_eq!(e.kind, Kind::Waits);
        assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 1);
        assert_eq!(keep_both(&o.db, &o.thumbs).unwrap_err().kind, Kind::Waits);
    }
    on_writer(
        "DROP TRIGGER temp.full; \
         INSERT INTO vault_op (id, direction, store_id, step) VALUES (1, 'unlock', zeroblob(16), 'planned'); \
         INSERT INTO vault_op_file (op_id, part, rel_path, size, sha256) \
         VALUES (1, '0', CAST('gone1.jpg' AS BLOB), 1, zeroblob(32))",
    )
    .unwrap();
    let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
    assert_eq!(notes.len(), 2, "{notes:?}");
    assert!(notes[0].0.starts_with("gone1.jpg: "), "{notes:?}");
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0);
}

/// A folder that is not there, for example on a drive that is not mounted, is not a deleted file. A file that nobody can
/// delete waits, and the text names it. The way out forgets the row and moves nothing.
#[test]
#[cfg(feature = "it")]
fn a_missing_folder_or_a_locked_folder_waits() {
    let w = World::new("folder");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    drop(o);
    w.killed(&format!("lock {id}"), "vault-plain-deleted#1");
    let (dir, away) = (w.lib().join("2024/05/01"), w.root.join("drive"));
    let before = (w.plains(), w.stored(&[&key.key]));
    let o = w.open();
    fs::rename(&dir, &away).unwrap();
    let e = recover(&o.db, &o.thumbs, &NEVER).unwrap_err();
    assert_eq!(e.kind, Kind::Waits);
    assert!(
        e.text
            .contains("its folder is not there. Connect the drive"),
        "{}",
        e.text
    );
    assert_eq!(items(&o.db).len(), 2);
    fs::rename(&away, &dir).unwrap();
    assert_eq!((w.plains(), w.stored(&[&key.key])), before);
    if !rustix::process::geteuid().is_root() {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o500)).unwrap();
        let e = recover(&o.db, &o.thumbs, &NEVER).unwrap_err();
        assert_eq!(e.kind, Kind::Waits);
        let first = "did not end (2024/05/01/a_modified.jpg: Permission denied";
        assert!(e.text.contains(first), "{}", e.text);
        assert!(
            e.text
                .contains("Make sure that vernicia can write this file"),
            "{}",
            e.text
        );
        assert_eq!((w.plains(), w.stored(&[&key.key])), before);
    }
    let notes = keep_both(&o.db, &o.thumbs).unwrap();
    assert!(
        notes[0].0.starts_with("2024/05/01/a.jpg, "),
        "{}",
        notes[0].0
    );
    assert_eq!((w.plains(), w.stored(&[&key.key])), before);
    assert_eq!(
        (
            items(&o.db).len(),
            number(&o.db, "SELECT count(*) FROM vault_op")
        ),
        (2, 0)
    );
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let z = lock_ok(&o, &key, &[item(&o.db, "z.jpg")])[0];
    drop(o);
    // The files of an unlock that stopped can also be on that drive.
    w.killed(&format!("unlock {z}"), "vault-unlock-placed#1");
    let o = w.open();
    fs::rename(&dir, &away).unwrap();
    let e = recover(&o.db, &o.thumbs, &NEVER).unwrap_err();
    assert_eq!(e.kind, Kind::Waits);
    assert!(e.text.contains("its folder is not there"), "{}", e.text);
    fs::rename(&away, &dir).unwrap();
    assert!(recover(&o.db, &o.thumbs, &NEVER).unwrap().is_empty());
    assert!(!dir.join("z.jpg").exists());
}

/// A file or a symlink is in the place of the folder of a locked picture.
#[test]
fn an_unlock_tells_about_the_place_of_the_folder() {
    let w = World::new("no-folder");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let ids = lock_ok(&o, &key, &[id]);
    let (dir, away) = (w.lib().join("2024/05/01"), w.root.join("away"));
    fs::rename(&dir, &away).unwrap();
    for link in [false, true] {
        if link {
            symlink(&away, &dir).unwrap();
        } else {
            fs::write(&dir, b"").unwrap();
        }
        let r = unlock(&o.db, &o.thumbs, &key.key, &ids, &go());
        let text = &r.failed[0].1.text;
        assert!(
            text.contains("in the place of its folder. Move it away."),
            "{text}"
        );
        fs::remove_file(&dir).unwrap();
        w.clean(&o);
    }
    unlock_ok(&o, &key, &ids);
}

/// A second name of a file gives a note, and it stays.
#[test]
fn a_hard_link_gives_a_note() {
    let w = World::new("link");
    let o = w.open();
    let id = rich(&w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let other = w.root.join("other.jpg");
    fs::hard_link(w.lib().join("2024/05/01/a.jpg"), &other).unwrap();
    let r = lock(&o.db, &o.thumbs, &Fake, &key, &[id], &go());
    assert_eq!((r.done.len(), r.notes.len()), (1, 1));
    assert!(r.notes[0].0.starts_with("2024/05/01/a.jpg: ") && r.notes[0].0.contains("hard link"));
    assert_eq!(fs::read(other).unwrap(), photo(MAY_1, "original"));
}

/// A name that is not UTF-8 comes back with the same bytes.
#[test]
fn a_name_that_is_not_utf8_comes_back() {
    let w = World::new("bytes");
    let o = w.open();
    let n = std::ffi::OsStr::from_bytes(b"b\xff\xfe.jpg");
    fs::write(w.root.join("src").join(n), photo(MAY_1, "bytes")).unwrap();
    w.import(&o, &[]);
    let key = w.new_lock(&o, PASSWORD);
    let before = w.plains();
    assert_eq!(before.keys().next().unwrap().file_name(), Some(n));
    let ids = lock_ok(&o, &key, &items(&o.db));
    assert!(w.plains().is_empty());
    unlock_ok(&o, &key, &ids);
    assert_eq!(w.plains(), before);
}

/// A folder of the library is another mount. The lock refuses the picture before a change. An unlock refuses it with the
/// store complete, and it works after the unmount.
#[test]
#[cfg(feature = "it")]
fn a_folder_on_another_mount_is_refused() {
    if Path::new("/.flatpak-info").exists() {
        eprintln!("SKIP: no unshare in the Flatpak build sandbox");
        return;
    }
    let w = World::new("mount");
    let out = Command::new("unshare")
        .args(["-r", "-m"])
        .arg(std::env::current_exe().unwrap())
        .args(["--exact", "vault::moves::tests::child", "--nocapture"])
        .env(CHILD, &w.root)
        .env(WORK, "mount")
        .env_remove(vernicia_failpoint::ENV)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success() && text.contains("child: done"),
        "{text}\n{log}"
    );
}

#[cfg(feature = "it")]
fn mount_child(w: &World) {
    let run = |c: &str, args: &[&Path]| {
        assert!(
            Command::new(c).args(args).status().unwrap().success(),
            "{c} {args:?}"
        );
    };
    let o = w.open();
    let id = rich(w, &o);
    let key = w.new_lock(&o, PASSWORD);
    let (dir, real) = (w.lib().join("2024"), w.root.join("real"));
    let before = w.plains();
    let bind = |on: &dyn Fn()| {
        // The same file system with a second mount, and then another file system.
        run("mount", &[Path::new("--bind"), &dir, &dir]);
        on();
        run("umount", &[&dir]);
        run("cp", &[Path::new("-a"), &dir, &real]);
        run(
            "mount",
            &["-t", "tmpfs", "tmpfs"]
                .map(Path::new)
                .into_iter()
                .chain([&*dir])
                .collect::<Vec<_>>(),
        );
        run("cp", &[Path::new("-a"), &real.join("05"), &dir]);
        on();
        run("umount", &[&dir]);
        fs::remove_dir_all(&real).unwrap();
    };
    bind(&|| {
        let (e, _) = lock_fails(&o, &key, id);
        assert_eq!(e.kind, Kind::Refused, "{}", e.text);
        assert!(e.text.contains("on another drive or mount"), "{}", e.text);
        assert_eq!(w.plains(), before);
        assert!(w.vault().ids().unwrap().is_empty());
        w.clean(&o);
    });
    let ids = lock_ok(&o, &key, &[id]);
    bind(&|| {
        let r = unlock(&o.db, &o.thumbs, &key.key, &ids, &go());
        let e = &r.failed[0].1;
        assert_eq!(e.kind, Kind::Refused, "{}", e.text);
        assert!(e.text.contains("on another drive or mount"), "{}", e.text);
        assert_eq!(w.stored(&[&key.key]).len(), 1);
        w.clean(&o);
    });
    // The mount has no folder of the picture yet: the unlock makes none there.
    let moved = w.root.join("moved");
    fs::rename(dir.join("05"), &moved).unwrap();
    run(
        "mount",
        &["-t".as_ref(), "tmpfs".as_ref(), "tmpfs".as_ref(), &dir],
    );
    let r = unlock(&o.db, &o.thumbs, &key.key, &ids, &go());
    let text = &r.failed[0].1.text;
    assert!(text.contains("on another drive or mount"), "{text}");
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
    run("umount", &[&dir]);
    fs::rename(&moved, dir.join("05")).unwrap();
    unlock_ok(&o, &key, &ids);
    assert_eq!(w.plains(), before);
}

/// After an unlock that stops, no new empty folder stays.
#[test]
fn a_stopped_unlock_leaves_no_new_folder() {
    let w = World::new("new-folder");
    let o = w.open();
    w.import(&o, &[("a.jpg", photo(MAY_1, "original"))]);
    let key = w.new_lock(&o, PASSWORD);
    let before = w.plains();
    let ids = lock_ok(&o, &key, &items(&o.db));
    fs::remove_dir_all(w.lib().join("2024")).unwrap();
    let stop = "CREATE TRIGGER stop BEFORE INSERT ON item BEGIN SELECT RAISE(ABORT, 'stop'); END";
    exec(&o.db, stop);
    let r = unlock(&o.db, &o.thumbs, &key.key, &ids, &go());
    assert_eq!(r.failed.len() + usize::from(r.stopped.is_some()), 1);
    exec(&o.db, "DROP TRIGGER stop");
    assert!(!w.lib().join("2024").exists());
    w.clean(&o);
    unlock_ok(&o, &key, &ids);
    assert_eq!(w.plains(), before);
}

/// The slot files changed while a journal row waited: another program deleted one, wrote to one or added one. The
/// recovery deletes no plain file and no store file. `the_recovery_follows_its_table` is the control.
#[test]
#[cfg(feature = "it")]
fn the_recovery_deletes_nothing_after_a_change_of_the_slot_files() {
    for work in ["lock", "unlock"] {
        for change in [
            "own gone",
            "other gone",
            "other changed",
            "one added",
            "not readable",
        ] {
            if change == "not readable" && (work == "lock" || rustix::process::geteuid().is_root())
            {
                continue;
            }
            let what = format!("{work}, {change}");
            let w = World::new("slots");
            let o = w.open();
            let id = rich(&w, &o);
            let key = w.new_lock(&o, PASSWORD);
            let slots = w.lib().join(".vernicia/vault/slots");
            let own = slots.join(&key.slot.0);
            let other = names_below(slots.parent().unwrap())
                .into_iter()
                .find(|p| p.parent() == Some(&slots) && *p != own)
                .unwrap();
            let (arg, kill) = match work {
                "lock" => (id.to_string(), "vault-plain-deleted#1"),
                _ => (
                    lock_ok(&o, &key, &[id])[0].to_string(),
                    "vault-unlock-placed#4",
                ),
            };
            drop(o);
            let mode = |m| fs::set_permissions(&other, fs::Permissions::from_mode(m)).unwrap();
            if change == "not readable" {
                mode(0o000);
            }
            w.killed(&format!("{work} {arg}"), kill);
            let o = w.open();
            let row: Option<Vec<u8>> =
                o.db.reader()
                    .unwrap()
                    .query_row("SELECT slots_sha256 FROM vault_op", [], |r| r.get(0))
                    .unwrap();
            match change {
                "own gone" => fs::remove_file(&own).unwrap(),
                "other gone" => fs::remove_file(&other).unwrap(),
                "other changed" => {
                    let mut b = fs::read(&other).unwrap();
                    *b.last_mut().unwrap() ^= 1;
                    fs::write(&other, b).unwrap();
                }
                "one added" => {
                    fs::copy(&other, slots.join("ab".repeat(16))).unwrap();
                }
                // Now it is readable, but the row has no value.
                _ => mode(0o600),
            }
            assert_eq!(row.is_none(), change == "not readable", "{what}");
            let before = (w.plains(), w.stored(&[&key.key]));
            let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
            assert_eq!((w.plains(), w.stored(&[&key.key])), before, "{what}");
            assert_eq!(
                items(&o.db).len(),
                if work == "lock" { 2 } else { 1 },
                "{what}"
            );
            assert_eq!(notes.len(), 1, "{what}");
            let text = if work == "lock" {
                "and then the passwords of the locked pictures changed"
            } else {
                "Some or all files of the picture are now in the library folder. The complete picture is"
            };
            assert!(notes[0].0.contains(text), "{what}: {}", notes[0].0);
            w.clean(&o);
        }
    }
}

/// The slot files changed after the delete of all unchanged plain files: only the rows are left, and `.m` has them. The
/// lock ends with a message when the store files are good. A changed plain file stays. With a damaged store file, the
/// rows stay too.
#[test]
#[cfg(feature = "it")]
fn a_lock_with_no_plain_file_left_ends_after_a_change_of_the_slot_files() {
    for case in ["good", "changed", "damaged"] {
        let w = World::new("slots-end");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        drop(o);
        w.killed(&format!("lock {id}"), "vault-plain-deleted#4");
        fs::remove_file(w.lib().join(".vernicia/vault/slots").join(&key.slot.0)).unwrap();
        let p = w.lib().join("2024/05/01/a.jpg");
        if case == "changed" {
            fs::write(&p, b"changed").unwrap();
        }
        if case == "damaged" {
            let all = names_below(&w.lib().join(".vernicia/vault"));
            let f = all.iter().find(|p| p.extension().is_some_and(|e| e == "m"));
            let mut b = fs::read(f.unwrap()).unwrap();
            *b.last_mut().unwrap() ^= 1;
            fs::write(f.unwrap(), b).unwrap();
        }
        let o = w.open();
        let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
        if case == "damaged" {
            assert!(
                notes[0].0.contains("a file of the lock is damaged"),
                "{}",
                notes[0].0
            );
            assert_eq!(items(&o.db).len(), 2);
            continue;
        }
        let text =
            "Open the lock and check the picture. When no password opens it, use the recovery key.";
        let locked = &notes.last().unwrap().0;
        assert!(locked.starts_with("2024/05/01/a.jpg: this picture is locked"));
        assert!(locked.ends_with(text), "{locked}");
        assert_eq!(items(&o.db).len(), 1, "{case}");
        assert_eq!(w.stored(&[&key.key]).len(), 1, "{case}");
        assert_eq!(notes.len(), if case == "changed" { 2 } else { 1 });
        if case == "changed" {
            assert!(
                notes[0]
                    .0
                    .starts_with("2024/05/01/a.jpg: another program changed")
            );
            assert_eq!(fs::read(&p).unwrap(), b"changed");
        }
        w.clean(&o);
    }
}

/// The journal has one value for all slot files. No value of the row tells which slot file the owner uses. A new lock
/// does not start while the row waits.
#[test]
#[cfg(feature = "it")]
fn the_journal_names_no_slot_file() {
    let w = World::new("slot-value");
    let o = w.open();
    let id = rich(&w, &o);
    w.new_lock(&o, PASSWORD);
    drop(o);
    w.killed(&format!("lock {id}"), "vault-lock-deleting");
    let slots = w.lib().join(".vernicia/vault/slots");
    let o = w.open();
    let c = o.db.reader().unwrap();
    let dump: String = ["vault_op", "vault_op_file"]
        .iter()
        .flat_map(|t| {
            let mut s = c.prepare(&format!("SELECT * FROM {t}")).unwrap();
            let n = s.column_count();
            let row = |r: &rusqlite::Row<'_>| {
                Ok((0..n)
                    .map(|i| match r.get::<_, Sql>(i).unwrap() {
                        Sql::Blob(b) => hex(&b),
                        v => format!("{v:?}"),
                    })
                    .collect::<Vec<_>>()
                    .join(" "))
            };
            s.query_map([], row)
                .unwrap()
                .map(Result::unwrap)
                .collect::<Vec<_>>()
        })
        .collect();
    let sha = super::super::tests::sha256;
    let mut all = Vec::new();
    for f in fs::read_dir(&slots).unwrap().map(Result::unwrap) {
        let (n, b) = (
            f.file_name().into_string().unwrap(),
            fs::read(f.path()).unwrap(),
        );
        for one in [
            hex(&sha(&b)),
            hex(&sha(&[n.as_bytes(), &sha(&b)].concat())),
            n.clone(),
        ] {
            assert!(!dump.contains(&one), "a value of one slot file");
        }
        all.push((n, sha(&b)));
    }
    all.sort();
    let all: Vec<u8> = all
        .iter()
        .flat_map(|(n, h)| [n.as_bytes(), h].concat())
        .collect();
    assert!(
        dump.contains(&hex(&sha(&all))),
        "control: the value of all slot files"
    );
    drop(c);
    let never = Arc::new(AtomicBool::new(false));
    let e = prepare_library(&o.db, &o.thumbs, &never).unwrap_err();
    assert_eq!(e.kind, Kind::Waits);
    recover(&o.db, &o.thumbs, &NEVER).unwrap();
    prepare_library(&o.db, &o.thumbs, &never).unwrap();
}

/// The way out with a store that does not open: each file of the row and each plain temp file is in a note, and nothing
/// moves. With a good store, it ends the work as the recovery does.
#[test]
#[cfg(feature = "it")]
fn the_way_out_needs_no_open_store() {
    for case in ["format", "newer", "slots", "good"] {
        if case == "slots" && rustix::process::geteuid().is_root() {
            continue;
        }
        let w = World::new("way-out");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        drop(o);
        w.killed(&format!("lock {id}"), "vault-plain-deleted#1");
        let dotv = w.lib().join(".vernicia");
        let temps = [
            dotv.join("tmp").join(format!("{TEMP}1")),
            dotv.join("vault/tmp/1"),
        ];
        for t in &temps {
            fs::write(t, b"plain").unwrap();
        }
        let (format, slots) = (dotv.join("vault/format"), dotv.join("vault/slots"));
        let good = fs::read(&format).unwrap();
        let before = (w.plains(), w.stored(&[&key.key]));
        match case {
            "format" => fs::write(&format, b"?").unwrap(),
            "newer" => fs::write(&format, [&good[..], b"2"].concat()).unwrap(),
            "slots" => fs::set_permissions(&slots, fs::Permissions::from_mode(0o000)).unwrap(),
            _ => {}
        }
        let o = w.open();
        if case != "good" {
            recover(&o.db, &o.thumbs, &NEVER).unwrap_err();
        }
        let notes = keep_both(&o.db, &o.thumbs).unwrap();
        fs::write(&format, good).unwrap();
        fs::set_permissions(&slots, fs::Permissions::from_mode(0o700)).unwrap();
        // The plain ones can be the last readable copies.
        assert!(
            temps.iter().all(|t| t.exists() == (case != "good")),
            "{case}"
        );
        assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0, "{case}");
        assert_eq!(w.stored(&[&key.key]), before.1, "{case}");
        if case == "good" {
            assert_eq!(
                (notes.len(), w.plains().len(), items(&o.db).len()),
                (0, 1, 1)
            );
            continue;
        }
        assert_eq!((notes.len(), items(&o.db).len()), (2, 2), "{case}");
        assert!(notes[0].0.contains(": vault-1. Copy"), "{}", notes[0].0);
        for n in ["a.jpg, ", "a_modified.jpg", "a.jpg.xmp", "a.xmp"] {
            assert!(
                notes[1].0.contains(&format!("2024/05/01/{n}")),
                "{case}: {}",
                notes[1].0
            );
        }
        assert_eq!(w.plains(), before.0, "{case}");
    }
}

/// The store is gone while a plain temp file of an unlock is there: the file stays, and a note names it.
#[test]
#[cfg(feature = "it")]
fn a_temp_file_stays_when_the_store_is_gone() {
    let w = World::new("gone");
    let o = w.open();
    w.import(&o, &[("a.jpg", photo(MAY_1, "a"))]);
    let key = w.new_lock(&o, PASSWORD);
    let id = lock_ok(&o, &key, &[item(&o.db, "a.jpg")])[0];
    drop(o);
    w.killed(&format!("unlock {id}"), "vault-unlock-planned");
    let dotv = w.lib().join(".vernicia");
    let temp = dotv.join("tmp").join(format!("{TEMP}1"));
    fs::write(&temp, b"plain").unwrap();
    let (store, away) = (dotv.join("vault"), w.root.join("vault"));
    fs::rename(&store, &away).unwrap();
    let o = w.open();
    let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
    assert!(notes[0].0.contains(": vault-1. Copy"), "{notes:?}");
    assert!(temp.exists());
    fs::rename(&away, &store).unwrap();
    assert!(recover(&o.db, &o.thumbs, &NEVER).unwrap().is_empty());
    assert!(!temp.exists());
    // The same with no row of the journal.
    assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0);
    fs::rename(&store, &away).unwrap();
    assert!(recover(&o.db, &o.thumbs, &NEVER).unwrap().is_empty());
    fs::write(&temp, b"plain").unwrap();
    let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
    assert!(notes[0].0.contains(": vault-1. Copy"), "{notes:?}");
    assert!(temp.exists());
}

/// While the lock waited, the picture went into the trash, or a new picture made one of its sidecars unclear: nothing
/// goes, and the text tells it.
#[test]
#[cfg(feature = "it")]
fn a_row_that_does_not_fit_its_item_deletes_nothing() {
    for case in ["trash", "sidecar"] {
        let w = World::new("fit");
        let o = w.open();
        let id = rich(&w, &o);
        let key = w.new_lock(&o, PASSWORD);
        drop(o);
        w.killed(&format!("lock {id}"), "vault-plain-deleted#1");
        let o = w.open();
        let text = if case == "trash" {
            exec(
                &o.db,
                &format!("UPDATE item SET trashed_at = 5 WHERE id = {id}"),
            );
            "the picture is in the trash now"
        } else {
            fs::write(w.lib().join("2024/05/01/a.png"), photo(MAY_1, "png")).unwrap();
            "one of its sidecars can belong to another picture now"
        };
        let before = (w.plains(), w.stored(&[&key.key]));
        let notes = recover(&o.db, &o.thumbs, &NEVER).unwrap();
        assert_eq!(notes.len(), 1, "{case}");
        assert!(notes[0].0.contains(text), "{case}: {}", notes[0].0);
        assert_eq!((w.plains(), w.stored(&[&key.key])), before, "{case}");
        assert_eq!(items(&o.db).len(), 2, "{case}");
        assert_eq!(number(&o.db, "SELECT count(*) FROM vault_op"), 0, "{case}");
    }
}

/// VLT-041: the owner moves the folder of the store away, and the next lock makes a new store. Later, the old store comes
/// back with its picture. No file of a store has the public key of its lock.
#[test]
fn a_store_that_moved_away_comes_back() {
    let w = World::new("new-start");
    let o = w.open();
    let first = rich(&w, &o);
    let second = items(&o.db).into_iter().find(|i| *i != first).unwrap();
    let key = w.new_lock(&o, PASSWORD);
    lock_ok(&o, &key, &[first]);
    let vault = w.lib().join(".vernicia/vault");
    let [old, new] = ["old", "new"].map(|n| w.root.join(n));
    let before = locked_view::files_below(&vault);
    drop(o);
    fs::rename(&vault, &old).unwrap();

    let o = w.open();
    assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap().len(), 0);
    let other = w.new_lock(&o, "the second password");
    lock_ok(&o, &other, &[second]);
    assert_eq!(w.stored(&[&key.key, &other.key]).len(), 1);
    drop(o);
    fs::rename(&vault, &new).unwrap();
    fs::rename(&old, &vault).unwrap();
    let o = w.open();
    assert_eq!(recover(&o.db, &o.thumbs, &NEVER).unwrap().len(), 0);
    assert!(locked_view::files_below(&vault) == before);
    unlock_ok(&o, &w.opened(PASSWORD), &w.vault().ids().unwrap());
    assert_eq!(items(&o.db).len(), 1);

    let public = key.key.public().to_string();
    assert!(
        public.starts_with("age1pq") && public.len() > 1000,
        "control"
    );
    for b in before.values() {
        let (parts, _) = public.as_bytes().as_chunks::<40>();
        assert!(!parts.iter().any(|p| b.windows(40).any(|b| b == p)));
    }
}

/// Each table of the schema goes into the metadata file, or it is in this list with a reason.
fn all_tables(o: &Open) {
    let c = o.db.reader().unwrap();
    let mut s = c
        .prepare("SELECT name FROM sqlite_schema WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap();
    let all = s
        .query_map([], |r| r.get::<_, String>(0))
        .unwrap()
        .map(Result::unwrap);
    // The index of the search and of the map comes from the rows of the item. A burst goes by the metadata of its
    // frames. The rows of an import do not come back. The others are of the locked pictures themselves.
    let no = [
        "burst",
        "import_group",
        "import_group_item",
        "import_job",
        "import_op",
        "vault_op",
        "vault_op_file",
        "vault_clean",
        "vault_stay",
        "trash_file",
    ];
    let mut left: BTreeSet<_> = all
        .filter(|n| {
            !n.starts_with("item_fts") && !n.starts_with("item_geo") && !no.contains(&&n[..])
        })
        .collect();
    for (t, _) in rows::TABLES {
        assert!(left.remove(t), "{t} is not in the schema");
    }
    assert!(left.is_empty(), "not in TABLES: {left:?}");
}

/// A small random generator with a fixed start: xorshift.
struct Random(u64);

impl Random {
    fn next(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 11) as usize % n.max(1)
    }
}

const POINTS: [&str; 29] = [
    "vault-lock-planned",
    "vault-lock-encrypted",
    "vault-lock-all-encrypted",
    "vault-lock-journal",
    "vault-blob-after-link",
    "vault-lock-placed",
    "vault-lock-read-back",
    "vault-lock-verified",
    "vault-lock-deleting",
    "vault-plain-deleted",
    "vault-plain-deleted",
    "vault-lock-deleted",
    "vault-lock-thumbs",
    "vault-lock-rows",
    "vault-lock-end",
    "vault-unlock-planned",
    "vault-unlock-temp",
    "vault-unlock-journal",
    "vault-unlock-linked",
    "vault-unlock-placed",
    "vault-unlock-recorded",
    "vault-store-file-deleted",
    "vault-store-file-deleted",
    "vault-before-row",
    "vault-before-row",
    "import-after-planned",
    "import-after-copy",
    "import-after-link",
    "none",
];

const TWO: [&str; 2] = [PASSWORD, "the second password"];

/// One process of the random test: some random works, until a failpoint kills it or all are done.
fn random_child(w: &World, seed: u64) {
    let mut r = Random(seed);
    let o = w.open();
    import::recover(&o.db, &Fake).unwrap();
    recover(&o.db, &o.thumbs, &NEVER).unwrap();
    let keys = TWO.map(|p| w.opened(p));
    for _ in 0..3 {
        let key = &keys[r.next(2)];
        let ids = items(&o.db);
        match r.next(8) {
            0..=3 if !ids.is_empty() => {
                let some: Vec<_> = (0..1 + r.next(4)).map(|_| ids[r.next(ids.len())]).collect();
                let m = lock(&o.db, &o.thumbs, &Fake, key, &some, &go());
                println!("lock: {} done", m.done.len());
                assert!(m.stopped.is_none() && m.failed.is_empty(), "{m:?}");
            }
            4..=6 => {
                // The store ids are random, so the paths give the order: a seed does the same works again.
                let vault = w.vault();
                let path = |id| {
                    let m = vault.read_meta(&key.key, id, &NEVER).ok()?;
                    Some((m.files[0].path().unwrap(), id))
                };
                let mut v: Vec<_> = vault.ids().unwrap().into_iter().filter_map(path).collect();
                v.sort();
                let one = r.next(v.len());
                let v: Vec<_> = (0..)
                    .zip(v)
                    .filter(|(n, _)| *n == one || r.next(4) == 0)
                    .map(|(_, v)| v.1)
                    .collect();
                let m = unlock(&o.db, &o.thumbs, &key.key, &v, &go());
                println!("unlock: {} done", m.done.len());
                assert!(m.stopped.is_none() && m.failed.is_empty(), "{m:?}");
            }
            _ => {
                let n = r.next(1 << 30);
                let (name, bytes) = new_photo(n);
                let src = w.root.join("src");
                // A kill can come in `World::import` before it makes the source folder again.
                fs::create_dir_all(src.join(n.to_string())).unwrap();
                fs::write(src.join(&name), bytes).unwrap();
                // The parent counts the picture from the line `import`. After a kill before this line, the source is
                // there, or the library has the picture.
                println!("start: {n}");
                // The source of a killed import can be there too.
                let all: Vec<_> = fs::read_dir(&src)
                    .unwrap()
                    .map(|e| e.unwrap().file_name())
                    .collect();
                let m = w.import(&o, &[]);
                assert!(m.stopped.is_none(), "{:?}", m.stopped);
                for n in all {
                    let n = n.to_str().unwrap();
                    if let Some(import::Outcome::Imported { .. }) =
                        m.outcome(&new_photo(n.parse().unwrap()).0)
                    {
                        println!("import: 1 {n}");
                    }
                }
            }
        }
    }
}

/// The picture `n` of the random imports: its path below the source folder and its bytes.
fn new_photo(n: usize) -> (String, Vec<u8>) {
    let bytes = photo(MAY_1 + (n % 3) as i64, &format!("new{n}"));
    (format!("{n}/n{}.jpg", n % 5), bytes)
}

/// The rows of each item in the library and in the store by the hash of its first file: title, tags, times, names and
/// all other values that a lock keeps. A name has no number: a new name gets one.
fn facts(w: &World, o: &Open, keys: &[&Key]) -> BTreeMap<Vec<u8>, Vec<String>> {
    let c = o.db.reader().unwrap();
    let mut all: Vec<_> = items(&o.db)
        .into_iter()
        .map(|i| rows::read(&c, i).unwrap())
        .collect();
    let v = w.vault();
    for id in v.ids().unwrap() {
        let meta = keys.iter().find_map(|k| v.read_meta(k, id, &NEVER).ok());
        all.push(meta.expect("one key opens it").rows.clone());
    }
    let short = |n: &str| {
        n.chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect::<String>()
    };
    let mut out = BTreeMap::new();
    for rows in all {
        let mut sha = Vec::new();
        let mut text = Vec::new();
        for (table, rows) in rows {
            for mut row in rows {
                if table == "file" {
                    let n = match row.get("name") {
                        Some(Value::Text(n)) => short(n),
                        _ => panic!("a name"),
                    };
                    row.insert("name".into(), Value::Text(n));
                    sha.push(row["sha256"].to_bytes().unwrap());
                }
                row.retain(|n, _| {
                    n != "id" && n != "rel_path" && n != "burst_frame" && !n.ends_with("_id")
                });
                // An unlock clears the dots.
                row.retain(|n, _| n != "unseen" && n != "changed");
                if table != "ai_state" {
                    text.push(format!("{table}: {row:?}"));
                }
            }
        }
        text.sort();
        sha.sort();
        out.insert(sha.swap_remove(0), text);
    }
    out
}

/// Runs random works in child processes, with random kills. The model has each content of a picture that was ever in
/// the library, from the time when the child told the end of its import, and the rows of each item. After each process,
/// each one is there one time or more. After each recovery, it is there exactly one time, and the rows agree with the
/// files.
fn random_run(seed: u64, rounds: usize) -> [usize; 5] {
    let mut r = Random(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let w = World::new(&format!("random-{seed}"));
    let o = w.open();
    let mut files = Vec::new();
    for n in 0..8 {
        files.push((
            format!("p{n}.jpg"),
            photo(MAY_1 + n * 1000, &format!("random{n}")),
        ));
        if n % 3 == 0 {
            files.push((
                format!("p{n}_modified.jpg"),
                photo(MAY_1, &format!("edited{n}")),
            ));
            files.push((format!("p{n}.jpg.xmp"), format!("<x>{n}</x>").into_bytes()));
        }
    }
    let files: Vec<_> = files.iter().map(|(n, b)| (n.as_str(), b.clone())).collect();
    w.import(&o, &files);
    let (a, b) = (item(&o.db, "p1.jpg"), item(&o.db, "p2.jpg"));
    exec(
        &o.db,
        &format!(
            "INSERT INTO burst (cover_id) VALUES ({a});
             UPDATE item SET burst_id = (SELECT id FROM burst) WHERE id IN ({a}, {b});"
        ),
    );
    exec(
        &o.db,
        "UPDATE item SET title = 'title ' || id, rating = id % 5, capture_ts = capture_ts + id;
         INSERT INTO tag VALUES (1, 'one'), (2, 'two');
         INSERT INTO item_tag SELECT id, 1 + id % 2, 'owner', NULL FROM item;",
    );
    for i in items(&o.db) {
        write(&o.db, move |tx| db::refresh_fts(tx, i).map_err(Into::into)).unwrap();
    }
    let keys = TWO.map(|p| w.new_lock(&o, p).key);
    let keys: Vec<_> = keys.iter().collect();
    let mut known = facts(&w, &o, &keys);
    all_tables(&o);
    drop(o);
    // The imports whose end is not known: a kill can come between the record and the line of the child.
    let mut started: Vec<usize> = Vec::new();
    let mut model: BTreeSet<Vec<u8>> = w.plains().into_values().collect();
    assert_eq!(model.len(), files.len());
    // The kills, the items or files that a lock, an unlock and an import moved, and the imports that were taken back.
    let mut sums = [0; 5];
    for round in 0..rounds {
        let what = format!("seed {seed}, round {round}");
        let point = format!("{}#{}", POINTS[r.next(POINTS.len())], 1 + r.next(5));
        // Now and then, also the recovery of the last kill gets one.
        let work = match r.next(4) {
            0 => "recover".to_owned(),
            _ => format!("random {}", 1 + r.next(1 << 40)),
        };
        // One third of the processes get a kill at a random time, not at a failpoint.
        let time = (r.next(3) == 0).then(|| Duration::from_millis(100 + r.next(500) as u64));
        let out = match time {
            None => w.child(&work, &point),
            Some(t) => {
                let mut c = w
                    .command(&work, "")
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                std::thread::sleep(t);
                c.kill().unwrap();
                c.wait_with_output().unwrap()
            }
        };
        let point = time.map_or(point, |t| format!("{t:?}"));
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let killed = matches!(out.status.signal(), Some(6 | 9));
        // The import can name a picture that is not locked. A panic of a failed child has the names too.
        let log = String::from_utf8_lossy(&out.stderr);
        if killed || out.status.success() {
            for l in log
                .lines()
                .filter(|l| l.contains(" vault: ") || l.contains(" thumbs: "))
            {
                quiet(&what, l.as_bytes());
            }
        }
        sums[0] += usize::from(killed);
        for (n, what) in ["lock: ", "unlock: ", "import: "].iter().enumerate() {
            for l in text.lines().filter_map(|l| l.strip_prefix(what)) {
                sums[n + 1] += l.split(' ').next().unwrap().parse::<usize>().unwrap();
            }
        }
        assert!(
            killed || text.contains("child: done"),
            "{what}: {work} at {point}: {text}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        for l in text.lines() {
            if let Some(n) = l.strip_prefix("start: ") {
                started.push(n.parse().unwrap());
            } else if let Some(n) = l.strip_prefix("import: 1 ") {
                let n = n.parse().unwrap();
                started.retain(|s| *s != n);
                model.insert(new_photo(n).1);
            }
        }
        let v = w.vault();
        if r.next(2) == 0 {
            v.clean_up().unwrap();
            let count = w.count(&keys);
            for b in &model {
                let c = count.get(b).copied().unwrap_or_default();
                assert!(
                    c.0 + c.1 >= 1,
                    "{what}: a picture is gone after {work} at {point}"
                );
            }
        }
        if r.next(3) != 0 {
            continue;
        }
        let o = w.open();
        import::recover(&o.db, &Fake).unwrap();
        assert_eq!(
            recover(&o.db, &o.thumbs, &NEVER).unwrap(),
            Vec::new(),
            "{what}"
        );
        w.clean(&o);
        let count = w.count(&keys);
        // The recovery ended a killed import, or it took it back. Then the source is still there.
        for n in started.drain(..) {
            let (name, bytes) = new_photo(n);
            if !count.contains_key(&bytes) {
                let source = fs::read(w.root.join("src").join(&name)).unwrap_or_default();
                assert!(
                    source == bytes,
                    "{what}: {name} is gone after {work} at {point}"
                );
                sums[4] += 1;
                continue;
            }
            model.insert(bytes);
        }
        for b in &model {
            let c = count.get(b).copied().unwrap_or_default();
            assert_eq!(c.0 + c.1, 1, "{what}: after {work} at {point}");
        }
        // The rows and the files agree, and each picture is one of the model.
        let c = o.db.reader().unwrap();
        let mut s = c
            .prepare(
                "SELECT rel_path, sha256 FROM file UNION ALL SELECT rel_path, NULL FROM sidecar",
            )
            .unwrap();
        let mut rows = BTreeMap::new();
        let mut q = s.query([]).unwrap();
        while let Some(row) = q.next().unwrap() {
            let p = PathBuf::from(std::ffi::OsStr::from_bytes(
                &row.get::<_, Vec<u8>>(0).unwrap(),
            ));
            rows.insert(p, row.get::<_, Sql>(1).unwrap());
        }
        let plains = w.plains();
        for (p, b) in &plains {
            let row = rows
                .remove(p)
                .unwrap_or_else(|| panic!("{what}: {p:?} has no row"));
            if let Sql::Blob(sha) = row {
                assert_eq!(sha, super::super::tests::sha256(b), "{what}: {p:?}");
            }
        }
        assert!(rows.is_empty(), "{what}: rows without a file {rows:?}");
        assert_eq!(
            count.len(),
            model.len(),
            "{what}: a picture that no import recorded"
        );
        let now = facts(&w, &o, &keys);
        for (sha, want) in &known {
            assert_eq!(now.get(sha), Some(want), "{what}: the rows of an item");
        }
        known = now;
        // The source of a killed import.
        let _ = fs::remove_dir_all(w.root.join("src"));
        fs::create_dir(w.root.join("src")).unwrap();
    }
    sums
}

/// The short form of the random test, with fixed seeds.
#[test]
#[cfg(feature = "it")]
fn random_works_with_kills_lose_no_file() {
    let mut all = [0; 5];
    for seed in 1..=3 {
        let sums = random_run(seed, 15);
        println!("seed {seed}: kills, locked, unlocked, imported, taken back: {sums:?}");
        all.iter_mut().zip(sums).for_each(|(a, s)| *a += s);
    }
    assert!(!all.contains(&0), "control: {all:?}");
}

/// The long form, by hand: `VERNICIA_MOVES_SEEDS=<first>:<count>`.
#[test]
#[ignore = "runs for minutes"]
#[cfg(feature = "it")]
fn random_works_long() {
    let env = std::env::var("VERNICIA_MOVES_SEEDS").unwrap();
    let (first, count) = env.split_once(':').unwrap();
    let first: u64 = first.parse().unwrap();
    let mut all = [0; 5];
    for seed in first..first + count.parse::<u64>().unwrap() {
        let sums = random_run(seed, 40);
        all.iter_mut().zip(sums).for_each(|(a, s)| *a += s);
        println!("random: seed {seed} ok; kills, locked, unlocked, imported, taken back: {all:?}");
    }
}
