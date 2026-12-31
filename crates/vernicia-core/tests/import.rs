//! The import engine: IT-IMP-002, IT-IMP-003, IT-IMP-050, IT-IMP-010 to IT-IMP-019, IT-IMP-040, IT-LIB-002,
//! IT-LIB-013 to IT-LIB-017, and the B6 and B7 rows of the import: the journal, the temp folder, sidecars and
//! changes by another program during an import.
//!
//! Each test makes its source tree and its library below the build output, and opens the library with `Db::open_at` and
//! a state folder there. No test reads or writes a folder of the user. A fake `Media` reads the first line of a file:
//! `FAKE <capture time or -> <tag>` is a photo, `BAD` is a damaged file, each other file is not supported. A word
//! `ph=<hex>` in the first line is the perceptual hash of the photo. The words `sub=<ms>`, `seq=<n>` and `burst=<id>`
//! give the milliseconds of the capture time, the sequence number and the burst identifier of the camera, and
//! `cam=<model>` gives another camera model. The word `raw` makes the photo a RAW file. The word
//! `mp=<offset>:<length>:<still or ->` gives the video part of a motion photo, and `mp=cut` a damaged part. The word `vid=<header time or ->:<ms>`
//! makes the file a video.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs;
use std::io::Write;
use std::num::NonZero;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use sha2::{Digest, Sha256};
use vernicia_core::db::{Db, How};
use vernicia_core::import::{
    self, Media, MediaKind, Mode, Outcome, Probe, ProbeError, Report, Request, Skip,
};
use vernicia_core::pool::Pool;
use vernicia_core::trash::{self, Desk};
use vernicia_proto::{CaptureTime, Motion, ProbeInfo, Ratio, Size};

/// 2024-05-01 12:00:00 on the camera clock.
const MAY_1: i64 = 1_714_564_800;

struct Dirs {
    root: PathBuf,
    lib: PathBuf,
    src: PathBuf,
    state: PathBuf,
}

/// New empty folders for the test `name`.
fn dirs(name: &str) -> Dirs {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("import")
        .join(name);
    let _ = fs::remove_dir_all(&root);
    let d = Dirs {
        lib: root.join("lib"),
        src: root.join("src"),
        state: root.join("state"),
        root,
    };
    fs::create_dir_all(&d.lib).unwrap();
    fs::create_dir_all(&d.src).unwrap();
    d
}

fn open(d: &Dirs) -> Arc<Db> {
    Arc::new(Db::open_at(&d.lib, &d.state).expect("open"))
}

/// Four threads: the pool runs at most N - 1 = 3 import jobs at a time. A gated test needs two of them: one waits at
/// the gate, and one copies.
fn pool() -> Arc<Pool> {
    Arc::new(Pool::new(NonZero::new(4).unwrap()).unwrap())
}

/// A photo for the fake media: the capture time (or none) and a tag that makes the bytes unique.
fn photo(ts: Option<i64>, tag: &str) -> Vec<u8> {
    let ts = ts.map_or("-".to_owned(), |t| t.to_string());
    format!("FAKE {ts} {tag}\n{}", "x".repeat(100)).into_bytes()
}

fn sha(b: &[u8]) -> Vec<u8> {
    Sha256::digest(b).to_vec()
}

/// Writes `bytes` to `dir/rel`, with the parent folders.
fn put(dir: &Path, rel: impl AsRef<Path>, bytes: &[u8]) -> PathBuf {
    let p = dir.join(rel);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, bytes).unwrap();
    p
}

/// The start of a JPEG file. The open of a new library looks for it; the fake media skips it.
const JPEG: &[u8] = b"\xff\xd8\xff";

#[derive(Default)]
struct Fake {
    /// For a photo with the tag `WAIT`: the probe sends on the first channel, then waits on the second.
    gate: Option<(mpsc::Sender<()>, Mutex<mpsc::Receiver<()>>)>,
    /// The helper gives no answer for a photo with the word `mp=`.
    no_motion: bool,
}

impl Media for Fake {
    fn probe(&self, f: &fs::File) -> Result<Probe, ProbeError> {
        let mut head = [0u8; 64];
        let n = f
            .read_at(&mut head, 0)
            .map_err(|e| ProbeError::Damaged(e.to_string()))?;
        let head = head[..n].strip_prefix(JPEG).unwrap_or(&head[..n]);
        let text = String::from_utf8_lossy(head).into_owned();
        let line = text.lines().next().unwrap_or_default();
        let word = |key: &str| {
            line.split_whitespace()
                .find_map(|w| w.strip_prefix(key).map(str::to_owned))
        };
        let phash = word("ph=").and_then(|w| u64::from_str_radix(&w, 16).ok());
        let mut words = line.split_whitespace();
        match words.next() {
            Some("FAKE") => {}
            Some("BAD") => return Err(ProbeError::Damaged("bad header".into())),
            Some("HEIC") => return Err(ProbeError::NoHeic),
            _ => return Err(ProbeError::Unsupported),
        }
        if self.no_motion && word("mp=").is_some() {
            return Err(ProbeError::NotDone("no helper".into()));
        }
        let ts = words.next().and_then(|w| w.parse().ok());
        if words.next() == Some("WAIT")
            && let Some((reached, go)) = &self.gate
        {
            reached.send(()).unwrap();
            go.lock().unwrap().recv().unwrap();
        }
        let video = word("vid=").map(|w| {
            let (utc, ms) = w.split_once(':').unwrap();
            vernicia_proto::Video {
                duration_ms: ms.parse().ok(),
                utc: utc.parse().ok(),
                ..Default::default()
            }
        });
        Ok(Probe {
            kind: match video {
                Some(_) => MediaKind::Video,
                None => MediaKind::Photo,
            },
            format: match line.split_whitespace().any(|w| w == "raw") {
                true => import::RAW.into(),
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
                model: Some(word("cam=").unwrap_or_else(|| "Cam".into())),
                lens: None,
                exposure_time: Some(Ratio { num: 1, den: 100 }),
                // EXIF 0 values: the import writes NULL.
                f_number: Some(Ratio { num: 0, den: 1 }),
                focal_length: None,
                iso: Some(0),
                embedded_preview: None,
                raw: false,
                subsec_ms: None,
                burst_id: None,
                seq_no: None,
                single_shot: word("single").is_some(),
                body_serial: None,
                video,
            },
            phash,
            subsec_ms: word("sub=").and_then(|w| w.parse().ok()),
            burst_id: word("burst="),
            seq_no: word("seq=").and_then(|w| w.parse().ok()),
            motion: match word("mp=") {
                None => Motion::None,
                Some(w) if w == "cut" => Motion::Damaged("no <moov> box".into()),
                Some(w) => {
                    let n: Vec<_> = w.split(':').map(|n| n.parse().ok()).collect();
                    Motion::Part {
                        offset: n[0].unwrap(),
                        len: n[1].unwrap(),
                        still_us: n[2].map(|s: u64| s as u32),
                    }
                }
            },
        })
    }
}

/// How long a test waits for a gate or a condition before it fails. A pass never waits this long.
const PATIENCE: Duration = Duration::from_secs(120);

/// A fake media with a gate: each probe of a `WAIT` photo sends on `reached` and then waits for one `go`.
fn gated() -> (Arc<Fake>, mpsc::Receiver<()>, mpsc::Sender<()>) {
    let (reached_tx, reached) = mpsc::channel();
    let (go, go_rx) = mpsc::channel();
    let media = Arc::new(Fake {
        gate: Some((reached_tx, Mutex::new(go_rx))),
        ..Fake::default()
    });
    (media, reached, go)
}

/// Waits until `cond` is true.
fn wait_until(what: &str, mut cond: impl FnMut() -> bool) {
    let end = Instant::now() + PATIENCE;
    while !cond() {
        assert!(Instant::now() < end, "no {what}");
        std::thread::yield_now();
    }
}

/// A fixed old modification time, so that the time of a copy is not the time of its source by chance.
fn old_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)
}

fn set_old_time(p: &Path) {
    fs::File::options()
        .write(true)
        .open(p)
        .unwrap()
        .set_modified(old_time())
        .unwrap();
}

/// True when the temp file `name` of the import is a complete copy of a source of `len` bytes with [`old_time`].
fn temp_complete(lib: &Path, name: &str, len: u64) -> bool {
    fs::symlink_metadata(lib.join(".vernicia/tmp").join(name))
        .is_ok_and(|m| m.len() == len && m.modified().ok() == Some(old_time()))
}

/// The temp name of the journal row of the source `src/rel`. Waits until stage 2 wrote the row.
fn temp_of(db: &Db, src: &Path, rel: &str) -> String {
    let source = src.join(rel).as_os_str().as_bytes().to_vec();
    let mut temp: Option<Vec<u8>> = None;
    wait_until("the journal row", || {
        temp = db
            .reader()
            .unwrap()
            .query_row(
                "SELECT temp_path FROM import_op WHERE source_path = ?1",
                [&source],
                |r| r.get(0),
            )
            .ok();
        temp.is_some()
    });
    let temp = String::from_utf8(temp.unwrap()).unwrap();
    temp.strip_prefix(".vernicia/tmp/").unwrap().to_owned()
}

fn run_with(db: &Arc<Db>, media: Arc<dyn Media>, req: Request) -> Report {
    import::start(Arc::clone(db), pool(), media, req, None)
        .expect("start")
        .wait()
}

/// A request for the folder that is at `source` now.
fn request(source: impl Into<PathBuf>, mode: Mode) -> Request {
    let source = source.into();
    let id = import::folder_id(&source);
    Request::new(source, id, mode)
}

fn run(db: &Arc<Db>, req: Request) -> Report {
    run_with(db, Arc::new(Fake::default()), req)
}

/// Each file below the library folder, without `.vernicia`: the path bytes and the sha256.
fn library_files(lib: &Path) -> BTreeMap<Vec<u8>, Vec<u8>> {
    fn walk(dir: &Path, rel: &Path, out: &mut BTreeMap<Vec<u8>, Vec<u8>>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let r = rel.join(e.file_name());
            if r == Path::new(".vernicia") {
                continue;
            }
            let t = e.file_type().unwrap();
            if t.is_dir() {
                walk(&e.path(), &r, out);
            } else {
                out.insert(
                    r.as_os_str().as_bytes().to_vec(),
                    sha(&fs::read(e.path()).unwrap()),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(lib, Path::new(""), &mut out);
    out
}

/// The `file` rows: path and sha256.
fn file_rows(db: &Db) -> BTreeMap<Vec<u8>, Vec<u8>> {
    rows_of(db, "SELECT rel_path, sha256 FROM file")
}

/// The `file` and `sidecar` rows: path and sha256.
fn library_rows(db: &Db) -> BTreeMap<Vec<u8>, Vec<u8>> {
    rows_of(
        db,
        "SELECT rel_path, sha256 FROM file UNION ALL SELECT rel_path, sha256 FROM sidecar",
    )
}

fn rows_of(db: &Db, sql: &str) -> BTreeMap<Vec<u8>, Vec<u8>> {
    let r = db.reader().unwrap();
    let mut s = r.prepare(sql).unwrap();
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

fn count(db: &Db, sql: &str) -> i64 {
    db.reader()
        .unwrap()
        .query_row(sql, [], |r| r.get(0))
        .unwrap()
}

fn tmp_entries(lib: &Path) -> usize {
    fs::read_dir(lib.join(".vernicia/tmp")).map_or(0, |d| d.count())
}

/// The checks of each import: the library files are exactly the file and sidecar rows, no temp file stays, the
/// journal is closed, each item has one original, and each file has one version.
fn check_library(db: &Db, lib: &Path) {
    assert_eq!(
        library_files(lib),
        library_rows(db),
        "library files = file and sidecar rows"
    );
    assert_eq!(tmp_entries(lib), 0, "no temp file");
    assert_eq!(count(db, "SELECT count(*) FROM import_op"), 0);
    assert_eq!(
        count(db, "SELECT count(*) FROM import_job WHERE ended_ts IS NULL"),
        0
    );
    assert_eq!(
        count(db, "SELECT count(*) FROM item"),
        count(db, "SELECT count(*) FROM version WHERE seq = 0"),
        "one original for each item"
    );
    assert_eq!(
        count(db, "SELECT count(*) FROM version"),
        count(db, "SELECT count(*) FROM file"),
        "one version for each file"
    );
    assert_eq!(
        count(db, "SELECT count(*) FROM sidecar WHERE file_id IS NULL"),
        0,
        "the import writes no orphan sidecar row"
    );
}

/// TST-013, IMP-010: the hash of each file after an import that ended, stopped or crashed. `sources` is the source
/// folder and `old` the library folder before the import ([`library_files`]).
///
/// - Each file of `old` is in the library, unchanged.
/// - Each other file of the library has the bytes of a source, and the name of that source or its name with a number.
/// - Each file in the source folder is unchanged. Each source that is gone has its bytes in the library, with a row.
fn check_hashes(
    d: &Dirs,
    db: &Db,
    sources: &BTreeMap<Vec<u8>, Vec<u8>>,
    old: &BTreeMap<Vec<u8>, Vec<u8>>,
) {
    let text = |p: &[u8]| String::from_utf8_lossy(p).into_owned();
    // True when `lib` is the file name of `src`, or that name with `-<number>` before its first dot.
    let named = |lib: &[u8], src: &[u8]| {
        let (lib, src) = (text(lib), text(src));
        let name = |p: &str| p.rsplit('/').next().unwrap().to_owned();
        let (lib, src) = (name(&lib), name(&src));
        let (stem, ext) = src.split_once('.').unwrap();
        lib.strip_prefix(stem)
            .and_then(|l| l.strip_suffix(&format!(".{ext}")))
            .is_some_and(|n| {
                n.is_empty()
                    || n.strip_prefix('-')
                        .is_some_and(|n| n.split('-').all(|n| n.parse::<u32>().is_ok()))
            })
    };
    let mut new = library_files(&d.lib);
    for (rel, hash) in old {
        assert_eq!(
            new.remove(rel).as_ref(),
            Some(hash),
            "{}: lost or changed in the library",
            text(rel)
        );
    }
    for (rel, hash) in &new {
        assert!(
            sources.iter().any(|(s, h)| h == hash && named(rel, s)),
            "{}: not the bytes of its source",
            text(rel)
        );
    }
    let rows = library_rows(db);
    let left = library_files(&d.src);
    for rel in left.keys() {
        assert!(sources.contains_key(rel), "{}: a new source", text(rel));
    }
    for (rel, hash) in sources {
        match left.get(rel) {
            Some(h) => assert_eq!(h, hash, "{}: the source changed", text(rel)),
            None => assert!(
                new.iter()
                    .any(|(l, h)| h == hash && named(l, rel) && rows.get(l) == Some(hash)),
                "{}: lost",
                text(rel)
            ),
        }
    }
}

/// The sha256, the size, the modification time (seconds, nanoseconds) and the mode of a file.
type State = (Vec<u8>, u64, i64, i64, u32);

/// The state of each file below `dir`, with the paths of [`library_files`].
fn originals(dir: &Path) -> BTreeMap<Vec<u8>, State> {
    library_files(dir)
        .into_iter()
        .map(|(rel, sha)| {
            let m = fs::symlink_metadata(dir.join(OsStr::from_bytes(&rel))).unwrap();
            let v = (sha, m.len(), m.mtime(), m.mtime_nsec(), m.mode());
            (rel, v)
        })
        .collect()
}

/// Puts one file into the library with an import, before the import of a test.
fn import_old_file(d: &Dirs, db: &Arc<Db>) {
    let from = d.root.join("old");
    put(&from, "old.jpg", &photo(Some(MAY_1), "old"));
    assert_eq!(run(db, request(from, Mode::Copy)).counts().imported, 1);
}

fn check_counts(r: &Report, sources: usize) {
    let c = r.counts();
    assert_eq!(
        c.imported
            + c.duplicate
            + c.recorded
            + c.deleted_before
            + c.skipped
            + c.failed
            + c.not_done,
        sources,
        "{r:#?}"
    );
}

fn item_of(r: &Report, path: &str) -> i64 {
    match r.outcome(path) {
        Some(Outcome::Imported { item }) => *item,
        o => panic!("{path}: {o:?}"),
    }
}

/// IT-IMP-002, IT-IMP-003, IT-LIB-002, IT-LIB-011, IT-IMP-040, MED-003: copy mode imports a tree with three levels into
/// the date folders, keeps the bytes, the time and the mode of each source, and fills the rows. The control: the
/// unsupported file and the damaged file.
#[test]
fn copy_imports_a_tree() {
    let d = dirs("copy");
    let a = photo(Some(MAY_1), "a");
    let b = photo(None, "b");
    let c = photo(Some(MAY_1 + 86_400), "c");
    put(&d.src, "a.jpg", &a);
    put(&d.src, "one/b.jpg", &b);
    put(&d.src, "one/two/c.jpg", &c);
    put(&d.src, "one/two/notes.txt", b"not a photo");
    let bad = put(&d.src, "bad.jpg", b"BAD header");
    set_old_time(&bad);
    let before = originals(&d.src);
    let b_mtime = fs::metadata(d.src.join("one/b.jpg")).unwrap().mtime();
    let db = open(&d);
    let progress = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&progress);
    let r = import::start(
        Arc::clone(&db),
        pool(),
        Arc::new(Fake::default()),
        request(&d.src, Mode::Copy),
        Some(Box::new(move |p| seen.lock().unwrap().push(*p))),
    )
    .unwrap()
    .wait();
    assert_eq!(r.stopped, None);
    check_counts(&r, 5);
    let c_ = r.counts();
    assert_eq!((c_.imported, c_.skipped, c_.failed), (4, 1, 0), "{r:#?}");
    assert_eq!(
        r.outcome("one/two/notes.txt"),
        Some(&Outcome::Skipped(Skip::Unsupported))
    );
    let lib = library_files(&d.lib);
    assert_eq!(lib.get(&b"2024/05/01/a.jpg"[..]), Some(&sha(&a)));
    assert_eq!(lib.get(&b"2024/05/02/c.jpg"[..]), Some(&sha(&c)));
    assert_eq!(lib.get(&b"undated/b.jpg"[..]), Some(&sha(&b)));
    assert!(lib.contains_key(&b"undated/bad.jpg"[..]));
    assert_eq!(originals(&d.src), before, "copy mode keeps each source");
    check_library(&db, &d.lib);
    // The rows of the undated file: the file time and date_known 0. EXIF 0 values are NULL.
    let item = item_of(&r, "one/b.jpg");
    let (ts, known, iso, f, w, cam): (i64, i64, Option<i64>, Option<f64>, i64, Option<i64>) = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT capture_ts, date_known, iso, f_number, width, camera_id FROM item WHERE id = ?1",
            [item],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .unwrap();
    assert_eq!((ts, known, iso, f, w), (b_mtime, 0, None, None, 100));
    assert!(cam.is_some());
    let known: i64 = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT date_known FROM item WHERE id = ?1",
            [item_of(&r, "a.jpg")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(known, 1);
    // The library copy keeps the modification time of the source.
    assert_eq!(
        fs::metadata(d.lib.join("undated/b.jpg")).unwrap().mtime(),
        b_mtime
    );
    // MED-004: the damaged file has a failed mark.
    let state: String = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT state FROM file WHERE rel_path = CAST('undated/bad.jpg' AS BLOB)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(state, "failed");
    let fts: i64 = count(
        &db,
        "SELECT count(*) FROM item_fts WHERE item_fts MATCH 'a'",
    );
    assert_eq!(fts, 1, "the FTS row has the file name");
    let p = progress.lock().unwrap();
    let last = p.last().expect("notify");
    assert!(last.finished);
    assert_eq!((last.total, last.done(), last.left()), (5, 5, 0));
}

/// IT-IMP-003, IT-IMP-010: move mode deletes the source of each imported file. A skipped file stays. The control:
/// the duplicate, the empty file and the unsupported file stay at the source.
#[test]
fn move_deletes_imported_sources_only() {
    let d = dirs("move");
    let a = photo(Some(MAY_1), "a");
    let db = open(&d);
    put(&d.root, "first/a.jpg", &a);
    run(&db, request(d.root.join("first"), Mode::Copy));
    put(&d.src, "dup.jpg", &a);
    put(&d.src, "new.jpg", &photo(Some(MAY_1), "new"));
    put(&d.src, "empty.jpg", b"");
    put(&d.src, "notes.txt", b"text");
    let r = run(&db, request(&d.src, Mode::Move));
    check_counts(&r, 4);
    assert!(matches!(
        r.outcome("new.jpg"),
        Some(Outcome::Imported { .. })
    ));
    assert!(!d.src.join("new.jpg").exists());
    for kept in ["dup.jpg", "empty.jpg", "notes.txt"] {
        assert!(d.src.join(kept).exists(), "{kept}");
    }
    assert_eq!(fs::read(d.src.join("dup.jpg")).unwrap(), a);
    check_library(&db, &d.lib);
}

/// IT-IMP-050: adopt in place records each file of the `YYYY/MM/DD` tree and changes no file. A file outside the
/// layout stays and is in the report. The control: a second adopt finds that the file has its record.
#[test]
fn adopt_in_place() {
    let d = dirs("adopt");
    let a = put(&d.lib, "2024/05/01/a.jpg", &photo(Some(MAY_1), "a"));
    put(&d.lib, "2023/12/31/b b.jpg", &photo(None, "b"));
    put(&d.lib, "misc/c.jpg", &photo(None, "c"));
    let before = library_files(&d.lib);
    let meta = fs::metadata(&a).unwrap();
    let db = open(&d);
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(r.stopped, None, "{r:#?}");
    assert_eq!(
        r.outcome("misc/c.jpg"),
        Some(&Outcome::Skipped(Skip::OutsideLayout))
    );
    assert!(matches!(
        r.outcome("2024/05/01/a.jpg"),
        Some(Outcome::Imported { .. })
    ));
    assert!(matches!(
        r.outcome("2023/12/31/b b.jpg"),
        Some(Outcome::Imported { .. })
    ));
    assert_eq!(library_files(&d.lib), before, "no file changed");
    let after = fs::metadata(&a).unwrap();
    assert_eq!(
        (after.ino(), after.mtime(), after.mtime_nsec()),
        (meta.ino(), meta.mtime(), meta.mtime_nsec())
    );
    let rows = file_rows(&db);
    assert_eq!(rows.len(), 2);
    assert!(rows.contains_key(&b"2023/12/31/b b.jpg"[..]));
    assert!(!d.lib.join(".vernicia/tmp").exists() || tmp_entries(&d.lib) == 0);
    // Adopt of a subfolder gives library paths, not paths below the subfolder.
    let again = run(&db, request(d.lib.join("2024"), Mode::Adopt));
    assert_eq!(
        again.outcome("05/01/a.jpg"),
        Some(&Outcome::Recorded),
        "{again:#?}"
    );
    // A folder outside the library is refused.
    let out = run(&db, request(&d.src, Mode::Adopt));
    assert!(out.stopped.is_some());
}

/// IT-IMP-050: an adopt of each folder in the library gives the same rows as an adopt of the whole library folder. A
/// later adopt adds only the files with no record: a new file, and the files that a cancel left. It tells a file that
/// has its record from a second file with the same bytes, and from a file at the old path of a photo in the trash. No
/// file changes.
#[test]
fn a_second_adopt_adds_only_the_files_with_no_record() {
    let d = dirs("adopt-again");
    let twin = photo(Some(MAY_1), "twin");
    for (rel, b) in [
        ("2023/12/31/a.jpg", photo(None, "a")),
        ("2024/05/01/b.jpg", twin.clone()),
        ("2024/05/01/b.jpg.xmp", b"side".to_vec()),
        ("2024/05/01/darktable_exported/b.png", photo(None, "e")),
        ("undated/u.jpg", photo(Some(MAY_1), "u")),
    ] {
        set_old_time(&put(&d.lib, rel, &b));
    }
    let before = originals(&d.lib);
    let db = open(&d);
    assert_eq!(run(&db, request(&d.lib, Mode::Adopt)).counts().imported, 4);
    let whole = (item_rows(&db), library_rows(&db));
    assert_eq!(whole.1, library_files(&d.lib));
    drop(db);
    fs::rename(d.lib.join(".vernicia"), d.root.join("away")).unwrap();
    let db = open(&d);
    for (dir, n) in [("2023", 1), ("2024/05/01", 2), ("undated", 1)] {
        let r = run(&db, request(d.lib.join(dir), Mode::Adopt));
        assert_eq!(r.counts().imported, n, "{r:#?}");
    }
    assert_eq!((item_rows(&db), library_rows(&db)), whole);
    assert_eq!(originals(&d.lib), before);

    // A new file, a second file with the bytes of b.jpg, and a photo whose probe waits until the cancel.
    put(&d.lib, "2022/01/01/new.jpg", &photo(None, "new"));
    put(&d.lib, "2022/01/02/twin.jpg", &twin);
    put(&d.lib, "2025/01/01/w.jpg", &photo(None, "WAIT w"));
    let before = originals(&d.lib);
    let (media, reached, go) = gated();
    let only = |req: Request| Request {
        only: Some(vec!["w.jpg".into()]),
        ..req
    };
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        only(request(d.lib.join("2025/01/01"), Mode::Adopt)),
        None,
    )
    .unwrap();
    reached.recv().unwrap();
    imp.cancel();
    go.send(()).unwrap();
    assert!(imp.wait().cancelled);
    assert_eq!(originals(&d.lib), before, "a cancel changes no file");
    let left = !file_rows(&db).contains_key(&b"2025/01/01/w.jpg"[..]) as usize;
    let r = run(&db, request(&d.lib, Mode::Adopt));
    let c = r.counts();
    assert_eq!(
        (c.imported, c.recorded, c.duplicate, c.skipped),
        (1 + left, 5 - left, 1, 0),
        "{r:#?}"
    );
    assert_eq!(r.outcome("2024/05/01/b.jpg"), Some(&Outcome::Recorded));
    assert!(matches!(
        r.outcome("2022/01/02/twin.jpg"),
        Some(Outcome::Duplicate { item: Some(_) })
    ));
    assert_eq!(originals(&d.lib), before);

    // The owner puts a photo of the trash back by hand: it is not the file of the record.
    let item = item_of(&r, "2022/01/01/new.jpg");
    assert_eq!(
        trash::trash(&db, &Desk::none(), &[item]).unwrap().done,
        [item]
    );
    put(&d.lib, "2022/01/01/new.jpg", &photo(None, "new"));
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(
        r.outcome("2022/01/01/new.jpg"),
        Some(&Outcome::DeletedBefore)
    );
    assert_eq!(r.counts().imported, 0);
}

/// IT-IMP-050: another program changed files that have a record. A later adopt gives each its own outcome, for bytes
/// that are new, for the bytes of another file and for a file that no decoder reads. The records and the files stay.
/// A file at the path of a photo in the trash is never "recorded", also when the file in the trash is gone. Controls:
/// the file that did not change is recorded, and each file was recorded before the change.
#[test]
fn an_adopt_reports_changed_and_trashed_files() {
    let d = dirs("adopt-changed");
    let rel = |n: &str| format!("2024/05/01/{n}.jpg");
    for n in ["same", "new", "other", "text", "trash", "gone", "bin"] {
        put(&d.lib, rel(n), &photo(None, n));
    }
    let db = open(&d);
    let first = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(first.counts().imported, 7, "{first:#?}");
    assert_eq!(run(&db, request(&d.lib, Mode::Adopt)).counts().recorded, 7);
    let ids = ["trash", "gone", "bin"].map(|n| item_of(&first, &rel(n)));
    assert_eq!(
        trash::trash(&db, &Desk::none(), &ids).unwrap().done.len(),
        3
    );
    fs::remove_file(d.lib.join(".vernicia/trash/files/gone.jpg")).unwrap();
    put(&d.lib, rel("new"), &photo(None, "changed"));
    put(&d.lib, rel("other"), &photo(None, "same"));
    put(&d.lib, rel("text"), b"no photo");
    put(&d.lib, rel("trash"), &photo(None, "trash"));
    put(&d.lib, rel("gone"), &photo(None, "gone"));
    put(&d.lib, rel("bin"), &photo(None, "another"));
    let (rows, files) = (library_rows(&db), originals(&d.lib));
    let r = run(&db, request(&d.lib, Mode::Adopt));
    for (n, want) in [
        ("same", Outcome::Recorded),
        ("new", Outcome::Skipped(Skip::Changed)),
        ("other", Outcome::Skipped(Skip::Changed)),
        ("text", Outcome::Skipped(Skip::Changed)),
        ("trash", Outcome::DeletedBefore),
        ("gone", Outcome::DeletedBefore),
        ("bin", Outcome::Skipped(Skip::InLibrary)),
    ] {
        assert_eq!(r.outcome(rel(n)), Some(&want), "{n}");
    }
    assert_eq!((library_rows(&db), originals(&d.lib)), (rows, files));
}

/// IT-LIB-016: the bytes of a photo in the trash are "deleted before", not a duplicate. *Import anyway* makes a second photo with its own path. Then
/// the old one comes back to its first path, or its record goes: no file is replaced, and each photo keeps its rating. In move mode, the source
/// goes only for *Import anyway*. Control: with the photo out of the trash, the same bytes are a duplicate.
#[test]
fn a_photo_in_the_trash_is_deleted_before() {
    for (mode, back) in [(Mode::Copy, true), (Mode::Move, true), (Mode::Copy, false)] {
        let d = dirs(&format!("trashed-before-{mode:?}-{back}"));
        let bytes = photo(Some(MAY_1), "a");
        let src = put(&d.src, "a.jpg", &bytes);
        let db = open(&d);
        let desk = Desk::none();
        let old = item_of(&run(&db, request(&d.src, Mode::Copy)), "a.jpg");
        let rate = |item: i64, n: i64| {
            let q = "UPDATE item SET rating = ?2 WHERE id = ?1";
            let job = db.writer().call(move |c| c.execute(q, [item, n]));
            assert_eq!(job.recv().unwrap().unwrap(), 1);
        };
        rate(old, 4);
        assert_eq!(trash::trash(&db, &desk, &[old]).unwrap().done, [old]);
        let r = run(&db, request(&d.src, mode));
        assert_eq!(r.outcome("a.jpg"), Some(&Outcome::DeletedBefore));
        assert!(src.exists());
        let id = import::folder_id(&d.src);
        let r = run(&db, Request::import_anyway(&d.src, id, mode, "a.jpg"));
        let new = item_of(&r, "a.jpg");
        rate(new, 2);
        assert_eq!(src.exists(), mode == Mode::Copy);
        if !back {
            for p in ["files/a.jpg", "info/a.jpg.trashinfo"] {
                fs::remove_file(d.lib.join(".vernicia/trash").join(p)).unwrap();
            }
        }
        let r = trash::refresh(&db, &desk).unwrap();
        // The second photo has the same content, so the thumbnail stays.
        assert_eq!((r.moved.done.len(), r.gone.len()), (0, 0));
        let items = count(&db, "SELECT count(*) FROM item");
        assert_eq!(items, 1 + i64::from(back));
        if back {
            assert_eq!(trash::restore(&db, &desk, &[old]).unwrap().done, [old]);
        }
        let live = "SELECT count(*) FROM item WHERE trashed_at IS NULL AND rating = ";
        assert_eq!(count(&db, &format!("{live} 2")), 1);
        assert_eq!(count(&db, &format!("{live} 4")), i64::from(back));
        let files = library_files(&d.lib);
        assert_eq!(files.len(), 1 + usize::from(back), "{files:?}");
        assert_eq!(files, library_rows(&db));
        assert_eq!(files.contains_key(&b"2024/05/01/a.jpg"[..]), back);
        put(&d.src, "a.jpg", &bytes);
        let r = run(&db, request(&d.src, Mode::Copy));
        assert!(matches!(
            r.outcome("a.jpg"),
            Some(Outcome::Duplicate { .. })
        ));
    }
}

/// IT-IMP-050: an adopt of files of one folder (files that the owner dropped) records these files only. B7: it refuses
/// a file in `.vernicia`. Control: the other file of the folder has no record.
#[test]
fn adopt_of_one_file_records_it() {
    let d = dirs("adopt-one");
    put(&d.lib, "2024/05/01/a.jpg", &photo(None, "a"));
    put(&d.lib, "2024/05/01/b.jpg", &photo(None, "b"));
    let db = open(&d);
    let hidden = ".vernicia/2024/05/01/c.jpg";
    put(&d.lib, hidden, &photo(None, "c"));
    let before = originals(&d.lib);
    for (dir, name, want) in [
        ("2024/05/01", "a.jpg", 1),
        ("", "2024/05/01/a.jpg", 0),
        ("", hidden, 0),
        (".vernicia/2024/05/01", "c.jpg", 0),
    ] {
        let req = Request {
            only: Some(vec![name.into()]),
            ..request(d.lib.join(dir), Mode::Adopt)
        };
        let r = run(&db, req);
        assert_eq!(r.counts().imported, want, "{dir} {name}: {r:#?}");
    }
    let rows = file_rows(&db);
    assert_eq!(
        rows.keys().collect::<Vec<_>>(),
        [&b"2024/05/01/a.jpg".to_vec()]
    );
    assert_eq!(originals(&d.lib), before);
}

/// LIB-048: a rebuild ends when each file has its record from an earlier adopt, also with a file that no decoder
/// reads. Control: with no record, such a file keeps it open.
#[test]
fn a_rebuild_with_each_file_recorded_ends() {
    for recorded in [false, true] {
        let d = dirs(&format!("rebuild-recorded-{recorded}"));
        put(&d.lib, "2024/05/01/txt.jpg", b"no photo");
        if recorded {
            put(&d.lib, "2023/12/31/a.jpg", &photo(None, "a"));
        }
        let db = open(&d);
        db.library_id().unwrap();
        drop(db);
        fs::remove_file(d.lib.join(".vernicia/vernicia.db")).unwrap();
        let db = open_how(&d, How::Rebuild).unwrap();
        if recorded {
            run(&db, request(d.lib.join("2023"), Mode::Adopt));
        }
        assert!(db.rebuilding());
        let r = run(&db, request(&d.lib, Mode::Adopt));
        assert_eq!(r.counts().recorded, recorded as usize, "{r:#?}");
        assert_eq!(r.rebuild_open, !recorded, "{r:#?}");
    }
}

/// VIEW-016, LIB-001: a folder with photos becomes the library. Its photos are not new, also after a cancel or a stop and the
/// second try. Control: a later import gives a new picture.
#[test]
fn the_photos_of_an_existing_folder_are_not_new() {
    let d = dirs("existing-unseen");
    let new = |db: &Db| {
        let items = count(db, "SELECT count(*) FROM item");
        (
            items,
            count(db, "SELECT count(*) FROM item WHERE unseen = 1"),
        )
    };
    put(&d.lib, "2024/05/01/a.jpg", &photo(Some(MAY_1), "a"));
    // The open looks for the first bytes of a real photo.
    put(&d.lib, "2024/05/03/real.jpg", b"\xff\xd8\xff\xe0");
    let db = open_how(&d, How::New).unwrap();
    assert_eq!(new(&db), (0, 0));
    // The adopt of one folder is a part of it, and then the program stops.
    run(&db, request(d.lib.join("2024/05"), Mode::Adopt));
    assert_eq!(new(&db), (1, 0));
    drop(db);
    put(
        &d.lib,
        "2024/05/02/b.jpg",
        &photo(Some(MAY_1 + 86_400), "b"),
    );
    let db = open_how(&d, How::Rebuild).unwrap();
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert!(!r.rebuild_open, "{r:#?}");
    assert_eq!(new(&db), (2, 0));
    put(&d.src, "c.jpg", &photo(Some(MAY_1 + 9), "c"));
    run(&db, request(&d.src, Mode::Copy));
    assert_eq!(new(&db), (3, 1));
}

/// VIEW-016: the pictures of an import are new. After a rebuild of a lost database, no picture is new. The control: an
/// import after the rebuild gives a new picture.
#[test]
fn a_rebuild_shows_no_new_pictures() {
    use std::os::unix::fs::PermissionsExt;
    let d = dirs("rebuild-unseen");
    let unseen = |db: &Db| count(db, "SELECT count(*) FROM item WHERE unseen = 1");
    put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
    let db = open(&d);
    run(&db, request(&d.src, Mode::Copy));
    assert_eq!(unseen(&db), 1);
    db.library_id().unwrap();
    drop(db);
    fs::remove_file(d.lib.join(".vernicia/vernicia.db")).unwrap();
    let db = open_how(&d, How::Rebuild).unwrap();
    // A folder of the layout with no permission to read keeps the rebuild open.
    let items = |db: &Db| (count(db, "SELECT count(*) FROM item"), unseen(db));
    let closed = d.lib.join("2023");
    fs::create_dir(&closed).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let r = run(&db, request(&d.lib, Mode::Adopt));
    fs::remove_dir(&closed).unwrap();
    assert!(r.rebuild_open, "{r:#?}");
    assert_eq!(items(&db), (1, 0));
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert!(!r.rebuild_open, "{r:#?}");
    assert_eq!(items(&db), (1, 0));
    put(&d.src, "b.jpg", &photo(Some(MAY_1 + 9), "b"));
    run(&db, request(&d.src, Mode::Copy));
    assert_eq!(unseen(&db), 1);
}

/// LIB-048, IMP-050: a file that changed after its record has an item, so a file that no decoder reads next to it does
/// not keep the rebuild open. Control: `a_rebuild_with_each_file_recorded_ends` with no record.
#[test]
fn a_rebuild_with_a_changed_file_ends() {
    let d = dirs("rebuild-changed");
    put(&d.lib, "2024/05/01/txt.jpg", b"no photo");
    put(&d.lib, "2023/12/31/a.jpg", &photo(None, "a"));
    let db = open(&d);
    db.library_id().unwrap();
    drop(db);
    fs::remove_file(d.lib.join(".vernicia/vernicia.db")).unwrap();
    let db = open_how(&d, How::Rebuild).unwrap();
    run(&db, request(d.lib.join("2023"), Mode::Adopt));
    put(&d.lib, "2023/12/31/a.jpg", &photo(None, "changed"));
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(
        r.outcome("2023/12/31/a.jpg"),
        Some(&Outcome::Skipped(Skip::Changed))
    );
    assert!(!r.rebuild_open, "{r:#?}");
}

/// IMP-050, IMP-010: an adopt of another process records the library file of a move before the move writes its rows. A
/// trigger at the step `renamed` writes the rows of that adopt. The move reports the file as failed and keeps its
/// source. The library has the file one time, with one record. Control: the other file of the batch moves.
#[test]
fn an_adopt_next_to_a_move_loses_no_file() {
    let d = dirs("adopt-next-to-move");
    let bytes = photo(Some(MAY_1), "a");
    put(&d.src, "a.jpg", &bytes);
    put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
    let db = open(&d);
    db.writer()
        .call(|c| {
            c.execute_batch(
                "CREATE TEMP TRIGGER other_adopt AFTER UPDATE ON main.import_op
                 WHEN NEW.step = 'renamed' AND NEW.final_path = CAST('2024/05/01/a.jpg' AS BLOB) BEGIN
                 INSERT INTO item (kind, capture_ts, date_known, day) VALUES ('photo', 0, 1, 0);
                 INSERT INTO file (rel_path, name, size, mtime, sha256, format)
                 VALUES (NEW.final_path, 'a.jpg', NEW.size, 0, NEW.sha256, 'fake');
                 INSERT INTO version (item_id, seq, file_id, created_ts)
                 SELECT (SELECT max(id) FROM item), 0, (SELECT max(id) FROM file), 0; END;",
            )
        })
        .recv()
        .unwrap()
        .unwrap();
    let r = run(&db, request(&d.src, Mode::Move));
    assert!(
        matches!(r.outcome("a.jpg"), Some(Outcome::Failed(_))),
        "{r:#?}"
    );
    assert!(item_of(&r, "b.jpg") > 0);
    assert_eq!(fs::read(d.src.join("a.jpg")).unwrap(), bytes);
    assert!(!d.src.join("b.jpg").exists());
    check_library(&db, &d.lib);
    assert_eq!(count(&db, "SELECT count(*) FROM file"), 2);
}

/// The three columns of the video part of each file, by file name (LIB-047).
type Parts = BTreeMap<String, [Option<i64>; 3]>;

fn parts(db: &Db) -> Parts {
    let r = db.reader().unwrap();
    let mut s = r
        .prepare("SELECT name, motion_offset, motion_len, motion_still_us FROM file")
        .unwrap();
    s.query_map([], |r| Ok((r.get(0)?, [r.get(1)?, r.get(2)?, r.get(3)?])))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The byte count of [`motion`].
const MOTION_LEN: u64 = 200;

/// A photo of [`MOTION_LEN`] bytes for the fake media, with the word `mp=<part>`.
fn motion(tag: &str, part: &str) -> Vec<u8> {
    let mut b = photo(Some(MAY_1), &format!("{tag} mp={part}"));
    assert!(b.iter().position(|&c| c == b'\n').unwrap() < 64, "{part}");
    b.resize(MOTION_LEN as usize, b'x');
    b
}

/// IT-LIB-047, groups 1, 3, 4 and 7 (core): the import in each mode, and the adopt after a lost database, writes the
/// part of a motion photo with its file. A normal photo, a damaged part and a range outside the file give a normal
/// photo with no part and no failed mark. The report names the two bad ones, and each file is imported. A second import
/// finds each file as a duplicate. The bytes, the size and the time of each file are those of its source.
#[test]
fn it_lib_047_motion_photo() {
    let files = [
        ("whole.jpg", motion("w", "120:80:1500000")),
        ("normal.jpg", photo(Some(MAY_1), "n")),
        ("cut.jpg", motion("c", "cut")),
        ("outside.jpg", motion("o", "120:81:-")),
    ];
    let want: Parts = [
        ("whole.jpg", [Some(120), Some(80), Some(1_500_000)]),
        ("normal.jpg", [None; 3]),
        ("cut.jpg", [None; 3]),
        ("outside.jpg", [None; 3]),
    ]
    .map(|(n, p)| (n.to_owned(), p))
    .into();
    let check = |d: &Dirs, db: &Db, r: &Report| {
        assert_eq!((r.counts().imported, &r.stopped), (4, &None), "{r:#?}");
        assert_eq!(parts(db), want);
        let mut bad = r.parts.clone();
        bad.sort();
        let names: Vec<_> = bad.iter().map(|b| b.0.file_name().unwrap()).collect();
        assert_eq!(names, ["cut.jpg", "outside.jpg"]);
        assert_eq!(bad[0].1, "no <moov> box");
        assert!(bad[1].1.contains("not valid"), "{bad:?}");
        assert_eq!(
            count(db, "SELECT count(*) FROM file WHERE state != 'ok'"),
            0
        );
        assert_eq!(count(db, "SELECT count(*) FROM item WHERE width = 100"), 4);
        check_library(db, &d.lib);
    };
    for mode in [Mode::Copy, Mode::Move, Mode::Adopt] {
        let d = dirs(&format!("motion-{mode:?}"));
        let from = match mode {
            Mode::Adopt => d.lib.join("2024/05/01"),
            _ => d.src.clone(),
        };
        for (name, b) in &files {
            set_old_time(&put(&from, name, b));
        }
        let before: Vec<State> = originals(&from).into_values().collect();
        let db = open(&d);
        let r = run(&db, request(&from, mode));
        check(&d, &db, &r);
        let after: Vec<State> = originals(&d.lib).into_values().collect();
        assert_eq!(after, before, "{mode:?}");
        let again = d.root.join("again");
        for (name, b) in &files {
            put(&again, name, b);
        }
        let r = run(&db, request(&again, Mode::Copy));
        assert_eq!((r.counts().duplicate, r.parts.len()), (4, 0), "{r:#?}");
        assert_eq!(parts(&db), want);
        // A lost database: the adopt asks the helper for each part again.
        db.library_id().unwrap();
        drop(db);
        fs::remove_file(d.lib.join(".vernicia/vernicia.db")).unwrap();
        let db = open_how(&d, How::Rebuild).unwrap();
        let r = run(&db, request(&d.lib, Mode::Adopt));
        check(&d, &db, &r);
        assert!(!r.rebuild_open);
    }
}

/// B1: a hostile helper gives a range or a time that the CHECKs of the columns refuse. The import does not stop: each
/// photo is in the library with no part, and the report has its line. Controls: the values at each bound are stored.
#[test]
fn forged_motion_range_is_dropped() {
    let d = dirs("motion-forged");
    let good = [
        ("1:16:-", [Some(1), Some(16), None]),
        ("1:199:0", [Some(1), Some(199), Some(0)]),
        ("184:16:600000000", [Some(184), Some(16), Some(600_000_000)]),
    ];
    let max = u64::MAX;
    let bad = [
        "0:16:-".to_owned(),
        "1:15:-".into(),
        "1:200:-".into(),
        "185:16:-".into(),
        "201:16:-".into(),
        "1:16:600000001".into(),
        format!("1:{max}:-"),
        format!("{max}:16:-"),
        format!("{}:16:-", i64::MAX),
        format!("{}:{}:-", 1u64 << 63, 1u64 << 63),
    ];
    let mut want = Parts::new();
    for (i, (p, cols)) in good.iter().enumerate() {
        put(&d.src, format!("good{i}.jpg"), &motion("g", p));
        want.insert(format!("good{i}.jpg"), *cols);
    }
    for (i, p) in bad.iter().enumerate() {
        put(&d.src, format!("bad{i}.jpg"), &motion("b", p));
        want.insert(format!("bad{i}.jpg"), [None; 3]);
    }
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!((r.counts().imported, &r.stopped), (13, &None), "{r:#?}");
    assert_eq!(parts(&db), want);
    assert_eq!(r.parts.len(), bad.len(), "{:#?}", r.parts);
    assert!(
        r.parts
            .iter()
            .all(|p| p.0.to_str().unwrap().starts_with("bad"))
    );
    assert!(library_files(&d.src).is_empty());
    check_library(&db, &d.lib);
}

/// LIB-047: a helper that gives no answer says nothing about the file. The import skips the file in each mode, and it
/// stays at its source. A later import gets it with its part. Control: the photo with no mark.
#[test]
fn a_file_with_no_motion_answer_stays_at_its_source() {
    for mode in [Mode::Copy, Mode::Move, Mode::Adopt] {
        let d = dirs(&format!("motion-no-answer-{mode:?}"));
        let from = match mode {
            Mode::Adopt => d.lib.join("2024/05/01"),
            _ => d.src.clone(),
        };
        put(&from, "a.jpg", &motion("a", "120:80:-"));
        put(&from, "n.jpg", &photo(Some(MAY_1), "n"));
        let db = open(&d);
        let media = Arc::new(Fake {
            no_motion: true,
            ..Fake::default()
        });
        let r = run_with(&db, media, request(&from, mode));
        assert_eq!(r.outcome("a.jpg"), Some(&Outcome::Skipped(Skip::NoAnswer)));
        assert!(item_of(&r, "n.jpg") > 0);
        assert!(r.parts.is_empty());
        assert!(from.join("a.jpg").is_file());
        assert_eq!(count(&db, "SELECT count(*) FROM file"), 1);
        assert_eq!(tmp_entries(&d.lib), 0);
        let r = run(&db, request(&from, mode));
        assert!(item_of(&r, "a.jpg") > 0);
        assert_eq!(parts(&db)["a.jpg"], [Some(120), Some(80), None]);
        check_library(&db, &d.lib);
    }
}

/// MED-020: in a build with no HEVC decoder, a HEIC photo stays at its source in each mode, with its own reason and with no
/// row and no temp file. The rebuild of a lost database stays open for it. Control: the photo next to it imports.
#[test]
fn a_heic_photo_with_no_decoder_stays_at_its_source() {
    for mode in [Mode::Copy, Mode::Move, Mode::Adopt] {
        let d = dirs(&format!("no-heic-{mode:?}"));
        let from = match mode {
            Mode::Adopt => d.lib.join("2024/05/01"),
            _ => d.src.clone(),
        };
        put(&from, "a.heic", b"HEIC");
        put(&from, "n.jpg", &photo(Some(MAY_1), "n"));
        let db = open(&d);
        let r = run(&db, request(&from, mode));
        assert_eq!(r.outcome("a.heic"), Some(&Outcome::Skipped(Skip::NoHeic)));
        assert!(item_of(&r, "n.jpg") > 0);
        assert!(from.join("a.heic").is_file());
        assert_eq!(count(&db, "SELECT count(*) FROM file"), 1);
        assert_eq!(tmp_entries(&d.lib), 0);
    }
    let (d, _) = lost_library("no-heic-rebuild");
    put(&d.lib, "2024/05/09/a.heic", b"HEIC");
    let db = open_how(&d, How::Rebuild).unwrap();
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert!(r.counts().imported > 0 && db.rebuilding());
}

/// LIB-012: a motion photo goes to the trash and back with the same part, the same bytes and the same time.
#[test]
fn motion_photo_goes_to_the_trash_and_back() {
    let d = dirs("motion-trash");
    put(&d.src, "a.jpg", &motion("a", "120:80:7"));
    let db = open(&d);
    let item = item_of(&run(&db, request(&d.src, Mode::Copy)), "a.jpg");
    let (rows, files) = (parts(&db), originals(&d.lib));
    assert_eq!(rows["a.jpg"], [Some(120), Some(80), Some(7)]);
    let moved = trash::trash(&db, &Desk::none(), &[item]).unwrap();
    assert_eq!(moved.done, [item]);
    assert!(library_files(&d.lib).is_empty());
    assert_eq!(parts(&db), rows);
    let moved = trash::restore(&db, &Desk::none(), &[item]).unwrap();
    assert_eq!(moved.done, [item]);
    assert_eq!((parts(&db), originals(&d.lib)), (rows, files));
    check_library(&db, &d.lib);
}

/// LIB-046: two motion photos with one burst identifier are one set, and each frame keeps its own part.
#[test]
fn a_motion_photo_can_be_a_burst_frame() {
    let d = dirs("motion-burst");
    put(&d.src, "a.jpg", &motion("a burst=B", "120:80:-"));
    put(&d.src, "b.jpg", &motion("b burst=B", "130:70:-"));
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.bursts.len(), 1, "{r:#?}");
    assert_eq!(r.bursts[0].1, 2);
    assert_eq!(parts(&db)["a.jpg"], [Some(120), Some(80), None]);
    assert_eq!(parts(&db)["b.jpg"], [Some(130), Some(70), None]);
}

/// The values of each item that its file gives, by library path: each column of the import, with the names of the
/// camera. No id and no time of the import.
fn item_rows(db: &Db) -> BTreeMap<String, String> {
    let r = db.reader().unwrap();
    let mut s = r
        .prepare(
            "SELECT CAST(f.rel_path AS TEXT), json_array(i.kind, i.capture_ts, i.date_known, i.day, i.width, i.height, \
             c.make, c.model, i.exposure_time, i.f_number, i.iso, i.focal_length, i.lat, i.lon, i.subsec_ms, i.seq_no, \
             i.camera_burst, i.burst_frame, i.burst_id IS NULL, v.seq, f.size, f.mtime, hex(f.sha256), f.format, f.state, \
             f.fail_reason, f.phash) \
             FROM file f JOIN version v ON v.file_id = f.id JOIN item i ON i.id = v.item_id \
             LEFT JOIN camera c ON c.id = i.camera_id",
        )
        .unwrap();
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// IT-IMP-050: the folder `undated`. A copy import puts photos with no capture time into `undated`. An adopt of that
/// tree into a new database gives each item the same values as the copy import. A photo in `undated` with a date in
/// its metadata gets the values of a photo with no date: the modification time and the mark "date not known", also
/// when a photo of the same second and burst is in a date folder. No file changes. Control: the same photo in a date
/// folder has its date, and a folder with another name is in the report as outside the layout.
#[test]
fn adopt_reads_the_folder_undated() {
    let d = dirs("adopt-undated");
    let words = |ts, tag: &str| photo(ts, &format!("{tag} ph=ff00 sub=250 seq=7"));
    for (name, b) in [
        ("plain.jpg", words(None, "plain")),
        ("plain_modified.jpg", words(Some(MAY_1), "edit")),
        ("darktable_exported/plain.png", photo(None, "export")),
        ("dated.jpg", words(Some(MAY_1 + 60), "dated")),
        ("bad.jpg", b"BAD x".to_vec()),
    ] {
        set_old_time(&put(&d.src, name, &b));
    }
    put(&d.src, "plain.jpg.xmp", b"side");
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 5, "{r:#?}");
    let copied = item_rows(&db);
    assert!(copied.contains_key("undated/plain.jpg"), "{copied:#?}");
    assert!(copied.contains_key("undated/plain_modified.jpg"));
    let sides = library_rows(&db);
    drop(db);
    fs::rename(d.lib.join(".vernicia"), d.root.join("away")).unwrap();
    let before = originals(&d.lib);
    let db = open(&d);
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(r.counts().imported, 5, "{r:#?}");
    assert_eq!(item_rows(&db), copied);
    assert_eq!(library_rows(&db), sides, "the sidecar has its row too");

    // A date in the metadata: the folder wins.
    let with_date = photo(Some(MAY_1 + 60), "moved sub=250 cam=Cam");
    set_old_time(&put(&d.lib, "undated/moved.jpg", &with_date));
    let control = photo(Some(MAY_1 + 60), "control sub=250 cam=Cam");
    set_old_time(&put(&d.lib, "2024/05/01/control.jpg", &control));
    put(&d.lib, "undated/sub/deep.jpg", &photo(None, "deep"));
    let r = run(&db, request(d.lib.join("undated"), Mode::Adopt));
    assert!(
        matches!(r.outcome("moved.jpg"), Some(Outcome::Imported { .. })),
        "{r:#?}"
    );
    assert_eq!(
        r.outcome("sub/deep.jpg"),
        Some(&Outcome::Skipped(Skip::OutsideLayout))
    );
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(r.counts().imported, 1, "{r:#?}");
    let dates = |rel: &str| -> (i64, i64, Option<i64>, bool) {
        db.reader()
            .unwrap()
            .query_row(
                "SELECT i.capture_ts, i.date_known, i.subsec_ms, i.burst_id IS NULL FROM item i \
                 JOIN version v ON v.item_id = i.id JOIN file f ON f.id = v.file_id \
                 WHERE f.rel_path = CAST(?1 AS BLOB)",
                [rel],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .unwrap()
    };
    assert_eq!(
        dates("undated/moved.jpg"),
        (1_000_000_000, 0, Some(250), true)
    );
    let control = dates("2024/05/01/control.jpg");
    assert_eq!(
        (control.0, control.1, control.2),
        (MAY_1 + 60, 1, Some(250))
    );
    let after = originals(&d.lib);
    for (p, state) in &before {
        assert_eq!(after.get(p), Some(state), "{}", String::from_utf8_lossy(p));
    }
}

/// IT-LIB-014, IT-LIB-017: a file with the bytes of a library file is a duplicate of its item and makes no second
/// copy. Two equal files of one import: the first is imported, the second is its duplicate.
#[test]
fn exact_duplicates() {
    let d = dirs("dup");
    let a = photo(Some(MAY_1), "a");
    let db = open(&d);
    put(&d.root, "first/a.jpg", &a);
    let first = run(&db, request(d.root.join("first"), Mode::Copy));
    let item = item_of(&first, "a.jpg");
    let n = photo(None, "n");
    put(&d.src, "again/a-copy.jpg", &a);
    put(&d.src, "x1.jpg", &n);
    put(&d.src, "x2.jpg", &n);
    let r = run(&db, request(&d.src, Mode::Copy));
    check_counts(&r, 3);
    assert_eq!(
        r.outcome("again/a-copy.jpg"),
        Some(&Outcome::Duplicate { item: Some(item) })
    );
    let x1 = item_of(&r, "x1.jpg");
    assert_eq!(
        r.outcome("x2.jpg"),
        Some(&Outcome::Duplicate { item: Some(x1) })
    );
    let lib = library_files(&d.lib);
    assert_eq!(lib.values().filter(|s| **s == sha(&a)).count(), 1);
    assert_eq!(lib.values().filter(|s| **s == sha(&n)).count(), 1);
    check_library(&db, &d.lib);
}

/// IT-LIB-016, IT-LIB-017: a hash that was imported and whose file is gone is "deleted before". *Import anyway*
/// imports that one file. The control: a file that was never imported is imported in the same run.
#[test]
fn deleted_before_and_import_anyway() {
    let d = dirs("deleted");
    let b = photo(Some(MAY_1), "b");
    let c = photo(Some(MAY_1), "c");
    let db = open(&d);
    put(&d.root, "first/b.jpg", &b);
    put(&d.root, "first/c.jpg", &c);
    let first = run(&db, request(d.root.join("first"), Mode::Copy));
    let (ib, ic) = (item_of(&first, "b.jpg"), item_of(&first, "c.jpg"));
    // Delete both items and their files, as *Empty trash* does.
    db.writer()
        .call(move |c| c.execute("DELETE FROM item WHERE id IN (?1, ?2)", [ib, ic]))
        .recv()
        .unwrap()
        .unwrap();
    fs::remove_file(d.lib.join("2024/05/01/b.jpg")).unwrap();
    fs::remove_file(d.lib.join("2024/05/01/c.jpg")).unwrap();
    put(&d.src, "b.jpg", &b);
    put(&d.src, "c.jpg", &c);
    put(&d.src, "new.jpg", &photo(None, "new"));
    let r = run(&db, request(&d.src, Mode::Move));
    check_counts(&r, 3);
    assert_eq!(r.outcome("b.jpg"), Some(&Outcome::DeletedBefore));
    assert_eq!(r.outcome("c.jpg"), Some(&Outcome::DeletedBefore));
    assert!(matches!(
        r.outcome("new.jpg"),
        Some(Outcome::Imported { .. })
    ));
    assert!(d.src.join("b.jpg").exists() && d.src.join("c.jpg").exists());
    // The request takes only the file that the report showed. A file that is gone gives an empty report.
    let entry = r.entries.iter().find(|e| e.path == Path::new("b.jpg"));
    let shown = |mode| Request {
        file: entry.unwrap().file,
        ..Request::import_anyway(&d.src, import::folder_id(&d.src), mode, "b.jpg")
    };
    fs::rename(d.src.join("b.jpg"), d.root.join("b.jpg")).unwrap();
    let gone = run(&db, shown(Mode::Copy));
    let nothing = gone.entries.is_empty() && gone.not_done.is_empty();
    assert!(
        nothing && gone.stopped.is_none() && !gone.cancelled,
        "{gone:?}"
    );
    for mode in [Mode::Copy, Mode::Move] {
        put(&d.src, "b.jpg", &photo(Some(MAY_1), "other"));
        let other = run(&db, shown(mode));
        assert_eq!(
            other.outcome("b.jpg"),
            Some(&Outcome::Failed("the file changed after the report".into()))
        );
        assert!(d.src.join("b.jpg").exists());
    }
    fs::rename(d.root.join("b.jpg"), d.src.join("b.jpg")).unwrap();
    let anyway = run(&db, shown(Mode::Copy));
    assert_eq!(anyway.entries.len(), 1, "{anyway:#?}");
    let nb = item_of(&anyway, "b.jpg");
    let (rows_b, rows_c): (i64, i64) = (
        count(
            &db,
            "SELECT count(*) FROM imported_hash WHERE item_id IS NOT NULL",
        ),
        count(
            &db,
            "SELECT count(*) FROM imported_hash WHERE item_id IS NULL",
        ),
    );
    assert_eq!(
        (rows_b, rows_c),
        (2, 1),
        "b and new have an item, c is still deleted before"
    );
    let owner: i64 = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT item_id FROM imported_hash WHERE sha256 = ?1",
            [sha(&b)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(owner, nb);
    let again = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(again.outcome("c.jpg"), Some(&Outcome::DeletedBefore));
    check_library(&db, &d.lib);
}

/// IT-LIB-013, IT-IMP-014: a taken name gets a number and the library keeps both files. A file at the target name
/// with the same bytes and no rows makes the moved file a duplicate, and its source stays. The control: a new name
/// is not numbered.
#[test]
fn name_collisions() {
    let d = dirs("collision");
    let x1 = photo(Some(MAY_1), "x1");
    let x2 = photo(Some(MAY_1), "x2");
    let y = photo(Some(MAY_1), "y");
    let z = photo(Some(MAY_1), "z");
    put(&d.src, "one/x.jpg", &x1);
    put(&d.src, "two/x.jpg", &x2);
    put(&d.src, "y.jpg", &y);
    put(&d.src, "z.jpg", &z);
    put(&d.src, "w.jpg", &photo(Some(MAY_1), "w"));
    // Files that another program put in the library, with no rows.
    put(&d.lib, "2024/05/01/y.jpg", &y);
    put(&d.lib, "2024/05/01/z.jpg", b"other bytes");
    let (sources, old) = (library_files(&d.src), library_files(&d.lib));
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Move));
    check_counts(&r, 5);
    check_hashes(&d, &db, &sources, &old);
    let lib = library_files(&d.lib);
    assert_eq!(lib.get(&b"2024/05/01/x.jpg"[..]), Some(&sha(&x1)));
    assert_eq!(lib.get(&b"2024/05/01/x-1.jpg"[..]), Some(&sha(&x2)));
    assert_eq!(
        lib.get(&b"2024/05/01/z.jpg"[..]),
        Some(&sha(b"other bytes"))
    );
    assert_eq!(lib.get(&b"2024/05/01/z-1.jpg"[..]), Some(&sha(&z)));
    assert!(lib.contains_key(&b"2024/05/01/w.jpg"[..]));
    assert_eq!(r.outcome("y.jpg"), Some(&Outcome::Duplicate { item: None }));
    assert_eq!(
        fs::read(d.src.join("y.jpg")).unwrap(),
        y,
        "the duplicate stays"
    );
    assert!(!d.src.join("one/x.jpg").exists() && !d.src.join("two/x.jpg").exists());
}

/// IT-IMP-019, IT-L10N-004: names with spaces, `&`, brackets, ` (1)`, Chinese and Latin-1 bytes import with the
/// same bytes. `x (1).jpg` and `x (2).jpg` are two items.
#[test]
fn awkward_names() {
    let d = dirs("names");
    let names: [&[u8]; 6] = [
        b"a b & [c] {d}.jpg",
        b"x (1).jpg",
        b"x (2).jpg",
        "照片 一.jpg".as_bytes(),
        b"caf\xe9.jpg",
        b"q'uote\".jpg",
    ];
    for (i, n) in names.iter().enumerate() {
        put(
            &d.src,
            std::ffi::OsStr::from_bytes(n),
            &photo(Some(MAY_1), &i.to_string()),
        );
    }
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 6, "{r:#?}");
    let lib = library_files(&d.lib);
    for (i, n) in names.iter().enumerate() {
        let mut rel = b"2024/05/01/".to_vec();
        rel.extend_from_slice(n);
        assert_eq!(
            lib.get(&rel),
            Some(&sha(&photo(Some(MAY_1), &i.to_string())))
        );
    }
    check_library(&db, &d.lib);
}

/// IT-IMP-016, B6: an empty file, a hidden file, a file in a hidden folder, a symlink to a file, a symlink to a
/// folder and a FIFO are skipped and stay. The control: the target of the file symlink imports from its real place.
#[test]
fn skips_stay_at_the_source() {
    let d = dirs("skips");
    let outside = put(&d.root, "outside/real.jpg", &photo(Some(MAY_1), "real"));
    put(&d.src, "empty.jpg", b"");
    put(&d.src, ".~tmp.mp4", &photo(None, "hidden"));
    put(&d.src, ".hidden/in.jpg", &photo(None, "in-hidden"));
    std::os::unix::fs::symlink(&outside, d.src.join("link.jpg")).unwrap();
    std::os::unix::fs::symlink(outside.parent().unwrap(), d.src.join("linkdir")).unwrap();
    let fifo = rustix::fs::open(
        &d.src,
        rustix::fs::OFlags::DIRECTORY,
        rustix::fs::Mode::empty(),
    )
    .unwrap();
    rustix::fs::mknodat(
        &fifo,
        "pipe.jpg",
        rustix::fs::FileType::Fifo,
        rustix::fs::Mode::from_raw_mode(0o600),
        0,
    )
    .unwrap();
    let before: Vec<_> = fs::read_dir(&d.src)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Move));
    check_counts(&r, 6);
    assert_eq!(r.outcome("empty.jpg"), Some(&Outcome::Skipped(Skip::Empty)));
    assert_eq!(
        r.outcome(".~tmp.mp4"),
        Some(&Outcome::Skipped(Skip::Hidden))
    );
    assert_eq!(r.outcome(".hidden"), Some(&Outcome::Skipped(Skip::Hidden)));
    assert_eq!(
        r.outcome("link.jpg"),
        Some(&Outcome::Skipped(Skip::Symlink))
    );
    assert_eq!(r.outcome("linkdir"), Some(&Outcome::Skipped(Skip::Symlink)));
    assert_eq!(
        r.outcome("pipe.jpg"),
        Some(&Outcome::Skipped(Skip::NotRegular))
    );
    let after: Vec<_> = fs::read_dir(&d.src)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(before.len(), after.len(), "each skipped entry stays");
    assert!(file_rows(&db).is_empty());
    assert!(outside.exists());
    let control = run(&db, request(outside.parent().unwrap(), Mode::Copy));
    assert!(matches!(
        control.outcome("real.jpg"),
        Some(Outcome::Imported { .. })
    ));
}

/// A crafted journal row: temp path, final path, sha256, step.
type CraftedRow<'a> = (Option<Vec<u8>>, Option<Vec<u8>>, &'a Vec<u8>, &'a str);

/// B7: crafted journal rows with `../`, an absolute path and a symlink in the final path are refused. A row at
/// `planned` gets no file operation, so its temp path outside `.vernicia/tmp` is not used. No file outside the
/// library changes, and no row is written. The control: a good row of the same job is finished.
#[test]
fn crafted_journal_rows_are_refused() {
    let d = dirs("crafted");
    let victim = put(&d.root, "victim.jpg", &photo(Some(MAY_1), "victim"));
    let victim2 = put(&d.root, "outside/v2.jpg", &photo(Some(MAY_1), "v2"));
    std::os::unix::fs::symlink(d.root.join("outside"), d.lib.join("linkdir")).unwrap();
    let good = photo(Some(MAY_1), "good");
    put(&d.lib, "2024/05/01/good.jpg", &good);
    let db = open(&d);
    let abs = victim.as_os_str().as_bytes().to_vec();
    let v_sha = sha(&photo(Some(MAY_1), "victim"));
    let v2_sha = sha(&photo(Some(MAY_1), "v2"));
    let g_sha = sha(&good);
    db.writer()
        .call(move |c| {
            c.execute(
                "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'move', 0)",
                [],
            )?;
            let mut s = c.prepare(
                "INSERT INTO import_op (job_id, source_path, temp_path, final_path, sha256, step) \
                 VALUES (7, ?1, ?2, ?3, ?4, ?5)",
            )?;
            let rows: [CraftedRow; 7] = [
                (None, Some(b"../victim.jpg".to_vec()), &v_sha, "renamed"),
                (None, Some(abs.clone()), &v_sha, "renamed"),
                (Some(b".vernicia/tmp/../../../victim.jpg".to_vec()), None, &v_sha, "planned"),
                (Some(abs.clone()), None, &v_sha, "planned"),
                (None, Some(b"linkdir/v2.jpg".to_vec()), &v2_sha, "renamed"),
                (None, Some(b"2024/../../victim.jpg".to_vec()), &v_sha, "verified"),
                (None, Some(b"2024/05/01/good.jpg".to_vec()), &g_sha, "renamed"),
            ];
            for (temp, fin, sha, step) in rows {
                s.execute(rusqlite::params![b"/x".to_vec(), temp, fin, sha, step])?;
            }
            Ok::<_, rusqlite::Error>(())
        })
        .recv()
        .unwrap()
        .unwrap();
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(
        (rec.refused, rec.finished, rec.rolled_back),
        (4, 1, 2),
        "{rec:?}"
    );
    assert_eq!(fs::read(&victim).unwrap(), photo(Some(MAY_1), "victim"));
    assert_eq!(fs::read(&victim2).unwrap(), photo(Some(MAY_1), "v2"));
    let rows = file_rows(&db);
    assert_eq!(
        rows.keys().collect::<Vec<_>>(),
        [&b"2024/05/01/good.jpg".to_vec()]
    );
    assert_eq!(count(&db, "SELECT count(*) FROM import_op"), 0);
}

/// IT-IMP-013: a cancel during the copy of a file stops the import after the files that are in a copy. Each file
/// is imported or unchanged at the source, and no temp file stays. The control: the same tree with no cancel
/// imports each file.
#[test]
fn cancel_leaves_no_half_state() {
    let d = dirs("cancel");
    for i in 0..150 {
        let tag = if i == 10 {
            "WAIT".to_owned()
        } else {
            format!("f{i}")
        };
        put(&d.src, format!("{i:03}.jpg"), &photo(Some(MAY_1), &tag));
    }
    let before = library_files(&d.src);
    let db = open(&d);
    import_old_file(&d, &db);
    let old = library_files(&d.lib);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    imp.cancel();
    go.send(()).unwrap();
    let r = imp.wait();
    assert!(r.cancelled);
    check_counts(&r, 150);
    let c = r.counts();
    assert!(c.imported >= 1 && c.not_done >= 86, "{c:?}");
    assert!(
        matches!(r.outcome("010.jpg"), Some(Outcome::Imported { .. })),
        "the current file ends"
    );
    for p in &r.not_done {
        assert!(d.src.join(p).exists(), "{p:?}");
    }
    check_library(&db, &d.lib);
    check_hashes(&d, &db, &before, &old);
    let rest = run(&db, request(&d.src, Mode::Move));
    assert_eq!(rest.counts().imported, c.not_done);
    assert_eq!(file_rows(&db).len(), 151);
    check_library(&db, &d.lib);
    check_hashes(&d, &db, &before, &old);
}

/// IT-IMP-010: the sha256 of the library copy must equal the sha256 of the source. A source that changes after its
/// hash fails, its temp file goes, and in move mode it stays. The control: the other file of the run is moved.
#[test]
fn changed_source_fails_the_check() {
    let d = dirs("changed");
    let p = put(&d.src, "a.jpg", &photo(Some(MAY_1), "WAIT"));
    put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
    let db = open(&d);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    // Same inode, other bytes: the walk and the open still match.
    fs::OpenOptions::new()
        .append(true)
        .open(&p)
        .unwrap()
        .write_all(b"changed")
        .unwrap();
    go.send(()).unwrap();
    let r = imp.wait();
    assert!(
        matches!(r.outcome("a.jpg"), Some(Outcome::Failed(_))),
        "{r:#?}"
    );
    assert!(p.exists());
    assert!(matches!(r.outcome("b.jpg"), Some(Outcome::Imported { .. })));
    assert!(!d.src.join("b.jpg").exists());
    check_library(&db, &d.lib);
}

/// IT-IMP-013: a cancel during the copy of a large file stops that copy at its next unit. The file stays at the
/// source, unchanged, and no temp file stays. The gate holds the probe of the large file, which comes just before its
/// copy. The control: a small file of the same batch, in a copy at the cancel, ends (`cancel_leaves_no_half_state`).
#[test]
fn cancel_stops_a_large_file() {
    let d = dirs("cancel-large");
    let mut big = photo(Some(MAY_1), "WAIT");
    big.resize(4 << 20, b'b');
    put(&d.src, "big.jpg", &big);
    for i in 0..3 {
        put(
            &d.src,
            format!("s{i}.jpg"),
            &photo(Some(MAY_1), &format!("s{i}")),
        );
    }
    let sources = library_files(&d.src);
    let db = open(&d);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    imp.cancel();
    go.send(()).unwrap();
    let r = imp.wait();
    assert!(r.cancelled);
    check_counts(&r, 4);
    assert!(r.not_done.contains(&PathBuf::from("big.jpg")), "{r:#?}");
    assert_eq!(fs::read(d.src.join("big.jpg")).unwrap(), big);
    check_library(&db, &d.lib);
    check_hashes(&d, &db, &sources, &BTreeMap::new());
}

/// B7, IT-IMP-010: another program puts a hard link of an outside file with the same bytes, a symlink to it, or a
/// copy of it at the temp name after the copy. The import checks the copy through its open descriptor and compares
/// the new library name with that inode. The file fails, no row uses the foreign entry, and the move keeps the source.
/// The journal row goes back to `planned` before the temp name goes, so the end of the job does not take the foreign
/// copy (one name, the right sha256) as a rename of the import. The gate: the probe of `w.jpg` holds the batch until
/// the swap. The control: `w.jpg` of the same batch is moved.
#[test]
fn temp_swap_is_refused() {
    for plant in ["hardlink", "symlink", "copy"] {
        let d = dirs(&format!("temp-swap-{plant}"));
        let a = photo(Some(MAY_1), "a");
        let src = put(&d.src, "a.jpg", &a);
        set_old_time(&src);
        put(&d.src, "w.jpg", &photo(Some(MAY_1), "WAIT"));
        let foreign = put(&d.root, "outside/foreign.jpg", &a);
        let db = open(&d);
        let (media, reached, go) = gated();
        let imp = import::start(
            Arc::clone(&db),
            pool(),
            media,
            request(&d.src, Mode::Move),
            None,
        )
        .unwrap();
        reached.recv_timeout(PATIENCE).unwrap();
        let name = temp_of(&db, &d.src, "a.jpg");
        wait_until("copy of a.jpg", || {
            temp_complete(&d.lib, &name, a.len() as u64)
        });
        let temp = d.lib.join(".vernicia/tmp").join(&name);
        fs::remove_file(&temp).unwrap();
        match plant {
            "hardlink" => fs::hard_link(&foreign, &temp).unwrap(),
            "symlink" => std::os::unix::fs::symlink(&foreign, &temp).unwrap(),
            _ => drop(fs::copy(&foreign, &temp).unwrap()),
        }
        go.send(()).unwrap();
        let r = imp.wait();
        check_counts(&r, 2);
        assert!(
            matches!(r.outcome("a.jpg"), Some(Outcome::Failed(_))),
            "{plant}: {r:#?}"
        );
        assert_eq!(fs::read(&src).unwrap(), a, "{plant}: the source stays");
        assert!(matches!(r.outcome("w.jpg"), Some(Outcome::Imported { .. })));
        assert!(!d.src.join("w.jpg").exists());
        let rows = file_rows(&db);
        assert_eq!(
            rows.keys().collect::<Vec<_>>(),
            [&b"2024/05/01/w.jpg".to_vec()],
            "{plant}"
        );
        assert_eq!(fs::read(&foreign).unwrap(), a);
        assert_eq!(tmp_entries(&d.lib), 0);
        assert_eq!(count(&db, "SELECT count(*) FROM import_op"), 0);
        // The foreign entry stays where the import linked it: the import never removes what it did not make.
        let left = fs::symlink_metadata(d.lib.join("2024/05/01/a.jpg")).unwrap();
        assert_eq!(left.file_type().is_symlink(), plant == "symlink");
        // A start after the import does not record it.
        let rec = import::recover(&db, &Fake::default()).unwrap();
        assert_eq!(rec.finished + rec.refused, 0, "{rec:?}");
        assert_eq!(file_rows(&db).len(), 1);
    }
}

/// IT-IMP-010, B6: another program writes other bytes of the same size into the source after its copy, and sets the
/// modification time back. The copy has the bytes of the hash and is imported. The move keeps the changed source,
/// because its status change time changed. The gate: the probe of `w.jpg` holds the batch.
#[test]
fn move_keeps_a_source_written_in_place() {
    let d = dirs("in-place");
    let a = photo(Some(MAY_1), "aaaa");
    let newer = photo(Some(MAY_1), "bbbb");
    assert_eq!(a.len(), newer.len());
    let src = put(&d.src, "a.jpg", &a);
    set_old_time(&src);
    put(&d.src, "w.jpg", &photo(Some(MAY_1), "WAIT"));
    let db = open(&d);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    let name = temp_of(&db, &d.src, "a.jpg");
    wait_until("copy of a.jpg", || {
        temp_complete(&d.lib, &name, a.len() as u64)
    });
    let f = fs::File::options().write(true).open(&src).unwrap();
    f.write_all_at(&newer, 0).unwrap();
    f.set_modified(old_time()).unwrap();
    drop(f);
    go.send(()).unwrap();
    let r = imp.wait();
    check_counts(&r, 2);
    assert!(matches!(r.outcome("a.jpg"), Some(Outcome::Imported { .. })));
    assert_eq!(fs::read(&src).unwrap(), newer, "the changed source stays");
    assert!(
        r.notes
            .iter()
            .any(|n| n.starts_with("a.jpg: the source stays")),
        "{:?}",
        r.notes
    );
    assert_eq!(
        library_files(&d.lib).get(&b"2024/05/01/a.jpg"[..]),
        Some(&sha(&a))
    );
    assert!(!d.src.join("w.jpg").exists());
    check_library(&db, &d.lib);
}

/// IT-IMP-010: a program stops in the middle of a write of `a.jpg`, with the file open and an old modification time, and it ends the
/// write after the import. The import leaves the file with a reason, and the next import gets the full file. `b.jpg` is the same
/// with its sidecar. The controls: a program has `c.jpg` open for a read only, and the import takes it.
#[test]
fn a_source_that_a_program_still_writes_is_not_ready() {
    for mode in [Mode::Copy, Mode::Move] {
        let d = dirs(&format!("open-source-{mode:?}"));
        let db = open(&d);
        let full = photo(Some(MAY_1), "a-with-a-long-end");
        let (half, rest) = full.split_at(full.len() - 4);
        let a = put(&d.src, "a.jpg", half);
        let b = put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
        let side = put(&d.src, "b.jpg.xmp", b"<x/>");
        let c = put(&d.src, "c.jpg", &photo(Some(MAY_1), "c"));
        for p in [&a, &b, &side, &c] {
            set_old_time(p);
        }
        let append = |p: &Path| fs::File::options().append(true).open(p).unwrap();
        let (mut writer, side_writer) = (append(&a), append(&side));
        let _reader = fs::File::open(&c).unwrap();
        let r = run(&db, request(&d.src, mode));
        for name in ["a.jpg", "b.jpg"] {
            assert_eq!(r.outcome(name), Some(&Outcome::Skipped(Skip::Open)));
        }
        assert!(item_of(&r, "c.jpg") > 0);
        assert!(a.exists() && b.exists() && side.exists(), "{mode:?}");
        assert_eq!(c.exists(), mode == Mode::Copy);
        assert_eq!(library_files(&d.lib).len(), 1);
        writer.write_all(rest).unwrap();
        drop((writer, side_writer));
        let r = run(&db, request(&d.src, mode));
        assert!(item_of(&r, "a.jpg") > 0 && item_of(&r, "b.jpg") > 0);
        let library = library_files(&d.lib);
        assert_eq!(library.get(&b"2024/05/01/a.jpg"[..]), Some(&sha(&full)));
        assert_eq!(a.exists(), mode == Mode::Copy);
        check_library(&db, &d.lib);
    }
}

/// IT-IMP-010, IT-LIB-050, IMP-018: a program has one file of a RAW+JPEG pair open for a write. Both files and the edited version of
/// the JPEG stay at the source, and the next import makes one photo of them. The control: with no open file, the first import makes
/// it. `Y.jpg` is another photo, and each import takes it.
#[test]
fn a_pair_with_a_file_that_a_program_writes_waits_as_a_whole() {
    for mode in [Mode::Copy, Mode::Move] {
        for written in [None, Some("X.dng"), Some("X.JPG")] {
            let what = format!("{mode:?} {written:?}");
            let d = dirs(&format!("open-pair-{mode:?}-{}", written.unwrap_or("none")));
            let db = open(&d);
            let pair = ["X.dng", "X.JPG", "X_modified.jpg"];
            put(&d.src, pair[0], &raw_ph(MAY_1, "X", 1));
            put(&d.src, pair[1], &photo_ph(Some(MAY_1), "X", 0));
            put(&d.src, pair[2], &photo_ph(Some(MAY_1), "edit", 0));
            put(&d.src, "Y.jpg", &photo_ph(Some(MAY_1 + 5), "Y", 0));
            let writer = written.map(|name| {
                let path = d.src.join(name);
                fs::File::options().append(true).open(path).unwrap()
            });
            let r = run(&db, request(&d.src, mode));
            assert_eq!(r.entries.len(), 4, "{what} {r:#?}");
            assert!(item_of(&r, "Y.jpg") > 0, "{what}");
            for name in pair {
                let open = r.outcome(name) == Some(&Outcome::Skipped(Skip::Open));
                assert_eq!(open, written.is_some(), "{what} {name} {r:#?}");
                assert!(!open || d.src.join(name).exists(), "{what} {name}");
            }
            drop(writer);
            if written.is_some() {
                assert_eq!(library_files(&d.lib).len(), 1, "{what}");
                run(&db, request(&d.src, mode));
            }
            assert_eq!(count(&db, "SELECT count(*) FROM item"), 2, "{what}");
            assert_eq!(count(&db, "SELECT count(*) FROM version"), 4, "{what}");
            check_library(&db, &d.lib);
        }
    }
}

/// IT-IMP-010: a program opens `a.jpg` and the sidecar of `b.jpg` for a write after their copies, and it writes after the import.
/// The two photos are in the library, and the move keeps their sources with a note, so the write is not lost. The control:
/// `w.jpg` goes. The gate: the probe of `w.jpg` holds the batch.
#[test]
fn move_keeps_a_source_that_a_program_opens_after_the_copy() {
    let d = dirs("open-late");
    let bytes = photo(Some(MAY_1), "a");
    let a = put(&d.src, "a.jpg", &bytes);
    let b = put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
    let side = put(&d.src, "b.jpg.xmp", b"<x/>");
    put(&d.src, "w.jpg", &photo(Some(MAY_1), "WAIT"));
    let db = open(&d);
    let (media, reached, go) = gated();
    let req = request(&d.src, Mode::Move);
    let imp = import::start(Arc::clone(&db), pool(), media, req, None).unwrap();
    // The probe comes after the hash of each file of the batch, and so after the first question.
    reached.recv_timeout(PATIENCE).unwrap();
    let append = |p: &Path| fs::File::options().append(true).open(p).unwrap();
    let (mut writer, side_writer) = (append(&a), append(&side));
    go.send(()).unwrap();
    let r = imp.wait();
    for name in ["a.jpg", "b.jpg", "w.jpg"] {
        assert!(item_of(&r, name) > 0, "{name}");
    }
    let mut notes = r.notes.clone();
    notes.sort();
    assert_eq!(
        notes,
        [
            "a.jpg: the source stays: another program writes it now",
            "b.jpg: the source stays: the sidecar b.jpg.xmp: another program writes it now"
        ]
    );
    writer.write_all(b"more").unwrap();
    drop((writer, side_writer));
    assert_eq!(fs::read(&a).unwrap(), [&bytes[..], b"more"].concat());
    assert!(b.exists() && side.exists());
    assert!(!d.src.join("w.jpg").exists());
    check_library(&db, &d.lib);
}

/// IT-IMP-003, IT-IMP-010: the move deletes a source only when it is still the file of the hash. During its probe,
/// `t.jpg` gets only a new modification time (same bytes), and `i.jpg` is replaced by a new inode with the same
/// bytes. Both are imported, and both sources stay with a note. The control: `c.jpg` of the same batch is moved.
#[test]
fn move_keeps_a_source_with_a_new_time_or_inode() {
    let d = dirs("move-condition");
    let t = put(&d.src, "t.jpg", &photo(Some(MAY_1), "WAIT t"));
    let i = put(&d.src, "i.jpg", &photo(Some(MAY_1), "WAIT i"));
    put(&d.src, "c.jpg", &photo(Some(MAY_1), "c"));
    let db = open(&d);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    set_old_time(&t);
    let ino = fs::metadata(&i).unwrap().ino();
    put(&d.src, "i.new", &fs::read(&i).unwrap());
    fs::rename(d.src.join("i.new"), &i).unwrap();
    assert_ne!(fs::metadata(&i).unwrap().ino(), ino);
    go.send(()).unwrap();
    go.send(()).unwrap();
    let r = imp.wait();
    check_counts(&r, 3);
    for kept in ["t.jpg", "i.jpg"] {
        assert!(
            matches!(r.outcome(kept), Some(Outcome::Imported { .. })),
            "{r:#?}"
        );
        assert!(d.src.join(kept).exists(), "{kept} stays");
        assert!(
            r.notes
                .iter()
                .any(|n| n.starts_with(&format!("{kept}: the source stays"))),
            "{:?}",
            r.notes
        );
    }
    assert!(!d.src.join("c.jpg").exists());
    check_library(&db, &d.lib);
}

/// The library copy gets the permission bits of the source without the execute bits, as `cp` does: a private
/// source stays private. The day folder keeps its mode. The control: a source with mode 0644 gives 0644.
#[test]
fn library_copy_keeps_the_source_mode() {
    use std::os::unix::fs::PermissionsExt;
    let d = dirs("mode");
    let private = put(&d.src, "private.jpg", &photo(Some(MAY_1), "private"));
    let open_ = put(&d.src, "open.jpg", &photo(Some(MAY_1), "open"));
    fs::set_permissions(&private, fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(&open_, fs::Permissions::from_mode(0o644)).unwrap();
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 2, "{r:#?}");
    let mode = |rel: &str| fs::metadata(d.lib.join(rel)).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("2024/05/01/private.jpg"), 0o600);
    // The umask can only remove bits: 0644 with the usual umask 022 or 002.
    assert_eq!(mode("2024/05/01/open.jpg") & 0o600, 0o600);
    check_library(&db, &d.lib);
}

/// Inserts the job 7 and a journal row at `renamed` for each final path and sha256, in one transaction.
fn craft_renamed_rows(db: &Db, rows: Vec<(Vec<u8>, Vec<u8>)>) {
    db.writer()
        .call(move |c| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'copy', 0)",
                [],
            )?;
            for (path, sha) in rows {
                tx.execute(
                    "INSERT INTO import_op (job_id, source_path, final_path, sha256, step) \
                     VALUES (7, x'2f', ?1, ?2, 'renamed')",
                    rusqlite::params![path, sha],
                )?;
            }
            tx.commit()
        })
        .recv()
        .unwrap()
        .unwrap();
}

/// B7: a crafted database with 20,000 journal rows at `renamed`. The recovery uses the first 10,000 rows only,
/// refuses the rest with no file operation, and closes the job. The rows 1, 10,001 and 20,000 name library files
/// with the right sha256, the others name missing files. The control: row 1 is finished, so the recovery did use the
/// rows below the cap.
#[test]
fn recovery_reads_a_bounded_number_of_rows() {
    let d = dirs("many-rows");
    let db = open(&d);
    let mut rows = Vec::new();
    for i in 1..=20_000 {
        let path = format!("2024/05/01/r{i}.jpg");
        let sha = if [1, 10_001, 20_000].contains(&i) {
            let body = photo(Some(MAY_1), &format!("r{i}"));
            put(&d.lib, &path, &body);
            sha(&body)
        } else {
            sha(b"missing")
        };
        rows.push((path.into_bytes(), sha));
    }
    craft_renamed_rows(&db, rows);
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!((rec.finished, rec.refused), (1, 19_999), "{rec:?}");
    assert_eq!(
        file_rows(&db).keys().collect::<Vec<_>>(),
        [&b"2024/05/01/r1.jpg".to_vec()]
    );
    assert_eq!(count(&db, "SELECT count(*) FROM import_op"), 0);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM import_job WHERE ended_ts IS NULL"
        ),
        0
    );
}

/// IT-IMP-011: an import of 10,001 files that no decoder reads and one photo. Each unsupported file has a journal
/// row at `planned`. The end of the job removes these rows with no file operation for each row and closes the job.
/// The control: a later crash after `renamed` (a crafted job) is still recovered.
#[test]
fn many_unsupported_files_close_the_job() {
    let d = dirs("many-unsupported");
    for i in 0..10_001 {
        put(
            &d.src,
            format!("{:02}/doc{i}.txt", i / 500),
            format!("NOPE {i}\n").as_bytes(),
        );
    }
    put(&d.src, "ok.jpg", &photo(Some(MAY_1), "ok"));
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.stopped, None);
    assert!(r.notes.is_empty(), "{:?}", r.notes);
    let c = r.counts();
    assert_eq!((c.imported, c.skipped), (1, 10_001), "{c:?}");
    check_library(&db, &d.lib);
    let body = photo(Some(MAY_1), "crash");
    put(&d.lib, "2024/05/01/crash.jpg", &body);
    craft_renamed_rows(&db, vec![(b"2024/05/01/crash.jpg".to_vec(), sha(&body))]);
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!((rec.finished, rec.refused), (1, 0), "{rec:?}");
    check_library(&db, &d.lib);
}

/// B7: crafted rows that name 150 library files with a wrong sha256, the first one three times. Each refused file
/// is in `unrecorded` one time, at most 100 of them, and `unrecorded_more` counts the rest. The control: each
/// file stays with no row.
#[test]
fn unrecorded_list_is_bounded() {
    let d = dirs("unrecorded-bounded");
    let db = open(&d);
    let mut rows = Vec::new();
    for i in 0..150 {
        let path = format!("2024/05/01/u{i:03}.jpg");
        put(&d.lib, &path, &photo(Some(MAY_1), &format!("u{i}")));
        let n = if i == 0 { 3 } else { 1 };
        for _ in 0..n {
            rows.push((path.clone().into_bytes(), sha(b"wrong")));
        }
    }
    craft_renamed_rows(&db, rows);
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(rec.refused, 152, "{rec:?}");
    assert_eq!((rec.unrecorded.len(), rec.unrecorded_more), (100, 50));
    let unique: std::collections::BTreeSet<_> = rec.unrecorded.iter().collect();
    assert_eq!(unique.len(), 100);
    assert!(file_rows(&db).is_empty());
    assert_eq!(library_files(&d.lib).len(), 150);
}

/// B7, IMP-019: a source name with a line feed, an escape sequence and a bidi override. The write of the rows fails,
/// so the report names the library file that has no row. The note shows each control character escaped. The
/// control: the note names the file.
#[test]
fn report_notes_escape_control_characters() {
    let d = dirs("escaped-notes");
    let name = "a\nb\u{1b}[31m\u{202e}gpj.jpg";
    put(&d.src, name, &photo(Some(MAY_1), "a"));
    let db = open(&d);
    arm_record_failure(&db);
    let r = run(&db, request(&d.src, Mode::Copy));
    disarm_record_failure(&db);
    let note = r
        .notes
        .iter()
        .find(|n| n.contains("did not record"))
        .unwrap_or_else(|| panic!("{:?}", r.notes));
    assert!(
        note.starts_with(r"2024/05/01/a\nb\u{1b}[31m\u{202e}gpj.jpg: "),
        "{note:?}"
    );
    for n in &r.notes {
        assert!(
            !n.chars()
                .any(|c| c.is_control() || ('\u{202a}'..='\u{202e}').contains(&c)),
            "{n:?}"
        );
    }
}

/// B7: crafted journal rows that name one library file three times, and a file with a hard link outside the library.
/// The recovery reads each library file once and refuses a file with a name that the import did not make. Each
/// refused file without a row is in `unrecorded`. The control: the first row of `good.jpg` is finished.
#[test]
fn recovery_reads_each_file_once() {
    let d = dirs("one-read");
    let good = photo(Some(MAY_1), "good");
    let linked = photo(Some(MAY_1), "linked");
    put(&d.lib, "2024/05/01/good.jpg", &good);
    let outside = put(&d.root, "outside/linked.jpg", &linked);
    fs::hard_link(&outside, d.lib.join("2024/05/01/linked.jpg")).unwrap();
    let db = open(&d);
    let (g, l) = (sha(&good), sha(&linked));
    db.writer()
        .call(move |c| {
            c.execute(
                "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'copy', 0)",
                [],
            )?;
            for (path, sha) in [
                (&b"2024/05/01/good.jpg"[..], &g),
                (b"2024/05/01/good.jpg", &g),
                (b"2024/05/01/good.jpg", &g),
                (b"2024/05/01/linked.jpg", &l),
            ] {
                c.execute(
                    "INSERT INTO import_op (job_id, source_path, final_path, sha256, step) \
                     VALUES (7, x'2f', ?1, ?2, 'renamed')",
                    rusqlite::params![path, sha],
                )?;
            }
            Ok::<_, rusqlite::Error>(())
        })
        .recv()
        .unwrap()
        .unwrap();
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!((rec.finished, rec.refused), (1, 3), "{rec:?}");
    assert_eq!(rec.unrecorded, [PathBuf::from("2024/05/01/linked.jpg")]);
    assert_eq!(
        file_rows(&db).keys().collect::<Vec<_>>(),
        [&b"2024/05/01/good.jpg".to_vec()]
    );
    assert_eq!(fs::read(&outside).unwrap(), linked);
}

/// IT-IMP-002, B7: copy and move refuse a source folder in the library, and each mode refuses the `.vernicia` folder.
/// No file changes. The control: adopt in place of the library folder imports (`adopt_in_place`).
#[test]
fn source_in_the_library_is_refused() {
    let d = dirs("source-in-library");
    let db = open(&d);
    let backup = put(
        &d.lib,
        ".vernicia/backup/x.jpg",
        &photo(Some(MAY_1), "backup"),
    );
    put(&d.lib, "2024/05/01/a.jpg", &photo(Some(MAY_1), "a"));
    let before = library_files(&d.lib);
    for (src, mode) in [
        (d.lib.join(".vernicia"), Mode::Move),
        (d.lib.join(".vernicia/backup"), Mode::Copy),
        (d.lib.join(".vernicia"), Mode::Adopt),
        (d.lib.clone(), Mode::Move),
        (d.lib.join("2024"), Mode::Copy),
    ] {
        let r = run(&db, request(&src, mode));
        assert!(r.stopped.is_some(), "{src:?} {mode:?}: {r:#?}");
        assert!(r.entries.is_empty() && r.not_done.is_empty(), "{r:#?}");
    }
    // A symlink to the library is the library.
    std::os::unix::fs::symlink(&d.lib, d.root.join("liblink")).unwrap();
    let r = run(&db, request(d.root.join("liblink"), Mode::Move));
    assert!(r.stopped.is_some(), "{r:#?}");
    assert_eq!(fs::read(&backup).unwrap(), photo(Some(MAY_1), "backup"));
    assert_eq!(library_files(&d.lib), before);
    assert!(file_rows(&db).is_empty());
}

/// B7: another program replaces `.vernicia` after the open of the database. The import refuses the new folder before
/// it walks the source, and the recovery refuses it too. The control: the same import before the swap imports.
#[test]
fn swapped_database_folder_is_refused() {
    use std::os::unix::fs::DirBuilderExt;
    let d = dirs("swapped-dir");
    put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
    let db = open(&d);
    let control = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(control.counts().imported, 1);
    put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
    fs::rename(d.lib.join(".vernicia"), d.lib.join(".vernicia-away")).unwrap();
    fs::DirBuilder::new()
        .mode(0o700)
        .create(d.lib.join(".vernicia"))
        .unwrap();
    let r = run(&db, request(&d.src, Mode::Copy));
    assert!(r.stopped.is_some(), "{r:#?}");
    check_counts(&r, 0);
    assert!(!d.lib.join("2024/05/01/b.jpg").exists());
    assert!(!d.lib.join(".vernicia/tmp").exists());
    assert!(import::recover(&db, &Fake::default()).is_err());
    assert_eq!(file_rows(&db).len(), 1);
}

/// IMP-010 step 7, B7: after stage 5, another program removes the library file of `z.jpg` and makes new files until
/// one gets the free inode number, then renames it to the final name. The import keeps the checked copy open until
/// stage 7 ends, so the inode number is not free: the new file is another inode, and the source of `z.jpg` stays.
/// A second connection holds the write lock of the database at each write of the import after stage 3, and the
/// busy handler of the writer tells the test which write waits: `verified`, `renamed`, then the rows (stage 6). The
/// change happens while stage 6 waits. The control: the source of `a.jpg` in the same batch is deleted.
#[test]
fn move_keeps_the_source_when_the_library_file_is_replaced() {
    let d = dirs("replaced-after-check");
    let a = photo(Some(MAY_1), "a");
    let z = photo(Some(MAY_1), "WAIT");
    put(&d.src, "a.jpg", &a);
    put(&d.src, "z.jpg", &z);
    let db = open(&d);
    let (busy_tx, busy) = mpsc::channel();
    let (next, next_rx) = mpsc::channel::<()>();
    db.writer()
        .call(move |c| {
            c.busy_handler(Some(move |n: i32| {
                if n == 0 {
                    let _ = busy_tx.send(());
                    next_rx.recv_timeout(PATIENCE).is_ok()
                } else {
                    std::thread::sleep(Duration::from_millis(1));
                    n < 10_000
                }
            }))
        })
        .recv()
        .unwrap()
        .unwrap();
    let lock = Arc::new(Mutex::new(
        rusqlite::Connection::open(d.lib.join(".vernicia/vernicia.db")).unwrap(),
    ));
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    lock.lock()
        .unwrap()
        .execute_batch("BEGIN IMMEDIATE")
        .unwrap();
    go.send(()).unwrap();
    // The writes of `verified` and `renamed`: the writer takes the lock again before the next write of the import.
    for _ in 0..2 {
        busy.recv_timeout(PATIENCE).unwrap();
        let l = Arc::clone(&lock);
        let again = db
            .writer()
            .call(move |_| l.lock().unwrap().execute_batch("BEGIN IMMEDIATE"));
        lock.lock().unwrap().execute_batch("ROLLBACK").unwrap();
        next.send(()).unwrap();
        again.recv_timeout(PATIENCE).unwrap().unwrap();
    }
    // Stage 6 waits. Stage 5 is complete: no temp name, and the two rows are at `renamed`.
    busy.recv_timeout(PATIENCE).unwrap();
    assert_eq!(tmp_entries(&d.lib), 0);
    assert_eq!(
        count(&db, "SELECT count(*) FROM import_op WHERE step = 'renamed'"),
        2
    );
    let day = d.lib.join("2024/05/01");
    let fin = day.join("z.jpg");
    let ino = fs::symlink_metadata(&fin).unwrap().ino();
    fs::remove_file(&fin).unwrap();
    let mut made = Vec::new();
    for k in 0..500 {
        let p = day.join(format!("new{k}"));
        fs::write(&p, b"not the photo").unwrap();
        made.push(p);
        if fs::metadata(&made[k]).unwrap().ino() == ino {
            break;
        }
    }
    let last = made.pop().unwrap();
    println!(
        "inode number {ino} reused: {}",
        fs::metadata(&last).unwrap().ino() == ino
    );
    fs::rename(&last, &fin).unwrap();
    for p in made {
        fs::remove_file(p).unwrap();
    }
    lock.lock().unwrap().execute_batch("ROLLBACK").unwrap();
    next.send(()).unwrap();
    let r = imp.wait();
    assert_eq!(r.stopped, None, "{r:#?}");
    assert!(!d.src.join("a.jpg").exists(), "the control is moved");
    assert_eq!(fs::read(day.join("a.jpg")).unwrap(), a);
    assert_eq!(fs::read(d.src.join("z.jpg")).unwrap(), z, "{r:#?}");
    assert!(
        r.notes
            .iter()
            .any(|n| n.starts_with("z.jpg: the source stays")),
        "{:?}",
        r.notes
    );
}

/// IT-IMP-002, B7: a move of the folder that holds the library is refused, so the files of the library stay. The
/// control: the same request in copy mode of the source folder alone imports.
#[test]
fn source_that_holds_the_library_is_refused() {
    let d = dirs("source-holds-library");
    let db = open(&d);
    put(&d.lib, "misc/x.jpg", &photo(Some(MAY_1), "x"));
    put(&d.src, "new.jpg", &photo(Some(MAY_1), "new"));
    let before = library_files(&d.lib);
    for mode in [Mode::Move, Mode::Copy] {
        let r = run(&db, request(&d.root, mode));
        assert!(r.stopped.is_some(), "{mode:?}: {r:#?}");
        assert!(r.entries.is_empty() && r.not_done.is_empty(), "{r:#?}");
    }
    assert_eq!(library_files(&d.lib), before);
    assert!(file_rows(&db).is_empty());
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 1, "{r:#?}");
}

/// IT-IMP-001, B7: a dropped file next to the library folder imports with its sidecar, also in move mode. A request
/// with `only` reads no folder below its source folder, so the refusal of a source folder that holds the library
/// applies to a folder walk only. The files of the library stay, and the other file next to the library stays at its
/// source.
#[test]
fn a_file_next_to_the_library_imports() {
    let d = dirs("file-next-to-library");
    let db = open(&d);
    put(&d.lib, "misc/x.jpg", &photo(Some(MAY_1), "x"));
    let before = library_files(&d.lib);
    put(&d.root, "a.jpg", &photo(Some(MAY_1), "a"));
    put(&d.root, "a.xmp", b"<x:xmpmeta/>");
    put(&d.root, "b.jpg", &photo(Some(MAY_1 + 60), "b"));
    let r = run(
        &db,
        Request {
            only: Some(vec!["a.jpg".into()]),
            ..request(&d.root, Mode::Copy)
        },
    );
    assert!(r.stopped.is_none(), "{r:#?}");
    assert_eq!(r.counts().imported, 1, "{r:#?}");
    assert_eq!(r.entries.len(), 1, "{r:#?}");
    assert_eq!(r.entries[0].sidecars, [PathBuf::from("a.xmp")]);
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM sidecar WHERE file_id IS NOT NULL"
        ),
        1
    );
    let r = run(
        &db,
        Request {
            only: Some(vec!["b.jpg".into()]),
            ..request(&d.root, Mode::Move)
        },
    );
    assert_eq!(r.counts().imported, 1, "{r:#?}");
    assert!(!d.root.join("b.jpg").exists());
    assert!(d.root.join("a.jpg").is_file());
    let after = library_files(&d.lib);
    assert!(before.iter().all(|(k, v)| after.get(k) == Some(v)));
    assert_eq!(after.len(), before.len() + 3);
}

/// LIB-014, IMP-011: a file of an open job waits in the library folder with no file row. A new import of the same file
/// makes no second copy, also when the file has another name now: it reports a file that waits, and the source stays,
/// also in move mode. Control: with another file or no file at the library path, the import takes the source.
#[test]
fn a_new_import_sees_a_file_that_waits() {
    for (there, waits) in [
        (Some("a"), true),
        (Some("other size"), false),
        (None, false),
    ] {
        for mode in [Mode::Copy, Mode::Move] {
            let d = dirs(&format!("import-waiting-{there:?}-{mode:?}").replace('"', ""));
            let bytes = photo(Some(MAY_1), "a");
            put(&d.src, "a.jpg", &bytes);
            put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
            if let Some(tag) = there {
                put(&d.lib, "2024/05/01/old.jpg", &photo(Some(MAY_1), tag));
            }
            let db = open(&d);
            let (hash, size) = (sha(&bytes), bytes.len() as i64);
            db.writer()
                .call(move |c| {
                    c.execute_batch(
                        "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'copy', 0)",
                    )?;
                    c.execute(
                        "INSERT INTO import_op (job_id, source_path, final_path, sha256, step, size) \
                         VALUES (7, x'2f78', CAST('2024/05/01/old.jpg' AS BLOB), ?1, 'renamed', ?2)",
                        rusqlite::params![hash, size],
                    )
                })
                .recv()
                .unwrap()
                .unwrap();
            let r = run(&db, request(&d.src, mode));
            assert!(item_of(&r, "b.jpg") > 0);
            if !waits {
                assert!(item_of(&r, "a.jpg") > 0, "control: {r:#?}");
                continue;
            }
            assert_eq!(r.outcome("a.jpg"), Some(&Outcome::Waits));
            assert_eq!(r.counts().duplicate, 1);
            assert!(d.src.join("a.jpg").exists());
            assert_eq!(library_files(&d.lib).len(), 2, "a second copy");
            let rec = import::recover(&db, &Fake::default()).unwrap();
            assert_eq!((rec.finished, rec.refused), (1, 0), "{rec:?}");
            let r = run(&db, request(&d.src, mode));
            assert!(matches!(
                r.outcome("a.jpg"),
                Some(Outcome::Duplicate { item: Some(_) })
            ));
            check_library(&db, &d.lib);
        }
    }
}

/// A trigger on the write connection that fails each insert of an item while `temp.armed` has a row.
fn arm_record_failure(db: &Db) {
    db.writer()
        .call(|c| {
            c.execute_batch(
                "CREATE TEMP TABLE armed (x); INSERT INTO armed VALUES (1);
                 CREATE TEMP TRIGGER fail_item BEFORE INSERT ON main.item
                 WHEN EXISTS (SELECT 1 FROM temp.armed) BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
            )
        })
        .recv()
        .unwrap()
        .unwrap();
}

fn disarm_record_failure(db: &Db) {
    db.writer()
        .call(|c| c.execute("DELETE FROM temp.armed", []))
        .recv()
        .unwrap()
        .unwrap();
}

/// IT-IMP-040, IT-IMP-011: the write of the rows of a batch fails. The import runs the recovery of the batch at
/// once and reports each file as the database has it. Here the recovery records both files: the gate holds the
/// recovery probe of `a.jpg` until the test removes the failure. The import stops, and each source stays. The
/// control: the counts add up, and the library files are the file rows.
#[test]
fn record_error_reports_the_database_state() {
    let d = dirs("record-error");
    put(&d.src, "a.jpg", &photo(Some(MAY_1), "WAIT"));
    put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
    let db = open(&d);
    arm_record_failure(&db);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    // The probe of the copy stage, then the probe of the recovery.
    reached.recv_timeout(PATIENCE).unwrap();
    go.send(()).unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    disarm_record_failure(&db);
    go.send(()).unwrap();
    let r = imp.wait();
    assert!(r.stopped.is_some(), "{r:#?}");
    check_counts(&r, 2);
    let rows = file_rows(&db);
    for f in ["a.jpg", "b.jpg"] {
        let item = item_of(&r, f);
        assert!(item > 0);
        assert!(d.src.join(f).exists(), "{f}: the source stays after a stop");
    }
    assert_eq!(rows.len(), 2);
    check_library(&db, &d.lib);
}

/// IT-IMP-040, B7: the write of the rows fails, and the recovery cannot write them either. Each file is not done,
/// its source stays, and the report names each library file that has no row. The control: after the failure, adopt
/// in place of the library records the two files.
#[test]
fn unrecorded_files_are_in_the_report() {
    let d = dirs("unrecorded");
    put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
    put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
    let db = open(&d);
    arm_record_failure(&db);
    let r = run(&db, request(&d.src, Mode::Move));
    assert!(r.stopped.is_some(), "{r:#?}");
    check_counts(&r, 2);
    assert_eq!(r.counts().not_done, 2);
    for f in ["a.jpg", "b.jpg"] {
        assert!(d.src.join(f).exists());
        let lib = format!("2024/05/01/{f}");
        assert!(d.lib.join(&lib).exists());
        assert!(
            r.notes.iter().any(|n| n.starts_with(&lib)),
            "{f}: {:?}",
            r.notes
        );
    }
    assert!(file_rows(&db).is_empty());
    disarm_record_failure(&db);
    let adopt = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(adopt.counts().imported, 2, "{adopt:#?}");
    check_library(&db, &d.lib);
}

/// IT-LIB-014, IT-LIB-017: two equal files in two batches. The first is imported, the second is its duplicate. The
/// control: the 68 other files are imported.
#[test]
fn equal_pair_across_the_batch_boundary() {
    let d = dirs("batch-boundary");
    let same = photo(Some(MAY_1), "same");
    for i in 0..70 {
        let b = if i == 0 || i == 69 {
            same.clone()
        } else {
            photo(Some(MAY_1), &format!("f{i}"))
        };
        put(&d.src, format!("{i:03}.jpg"), &b);
    }
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Move));
    check_counts(&r, 70);
    let first = item_of(&r, "000.jpg");
    assert_eq!(
        r.outcome("069.jpg"),
        Some(&Outcome::Duplicate { item: Some(first) })
    );
    assert_eq!(r.counts().imported, 69);
    assert!(d.src.join("069.jpg").exists(), "the duplicate stays");
    check_library(&db, &d.lib);
}

/// IT-LIB-017: two equal files in one batch. The second waits for the next batch. The copy of the first fails,
/// because the source changes in its probe. Then the second is imported. The control: the failed first file stays.
#[test]
fn later_file_after_a_failed_first() {
    let d = dirs("later");
    let same = photo(Some(MAY_1), "WAIT");
    let a = put(&d.src, "a.jpg", &same);
    put(&d.src, "b.jpg", &same);
    let db = open(&d);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&a)
        .unwrap()
        .write_all(b"changed")
        .unwrap();
    go.send(()).unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    go.send(()).unwrap();
    let r = imp.wait();
    check_counts(&r, 2);
    assert!(
        matches!(r.outcome("a.jpg"), Some(Outcome::Failed(_))),
        "{r:#?}"
    );
    assert!(matches!(r.outcome("b.jpg"), Some(Outcome::Imported { .. })));
    assert!(a.exists());
    check_library(&db, &d.lib);
}

/// PERF-007 and the time of 10,000 files. Not in the gate: `cargo test --release -p vernicia-core --test import --
/// --ignored ten_thousand --nocapture`.
#[test]
#[ignore = "a measurement, run it with --release"]
fn ten_thousand_files() {
    let d = dirs("ten-thousand");
    for i in 0..10_000 {
        put(
            &d.src,
            format!("{:02}/{i:05}.jpg", i / 500),
            &photo(Some(MAY_1 + i * 3600), &i.to_string()),
        );
    }
    let db = open(&d);
    let pool = Arc::new(Pool::from_system().unwrap());
    let t = std::time::Instant::now();
    let imp = import::start(
        Arc::clone(&db),
        Arc::clone(&pool),
        Arc::new(Fake::default()),
        request(&d.src, Mode::Copy),
        None,
    )
    .unwrap();
    let mut worst = std::time::Duration::ZERO;
    while !imp.is_finished() {
        let p0 = std::time::Instant::now();
        let _ = imp.progress();
        worst = worst.max(p0.elapsed());
        std::thread::yield_now();
    }
    let r = imp.wait();
    let took = t.elapsed();
    assert_eq!(r.counts().imported, 10_000, "{:?}", r.stopped);
    println!(
        "10000 files: {:.2} s with {} pool threads; longest progress() call {:?}",
        took.as_secs_f64(),
        pool.threads(),
        worst
    );
    check_library(&db, &d.lib);
}

/// The environment variable that makes a test of this binary the child of a crash or full-disk test.
#[cfg(feature = "it")]
const CHILD: &str = "VERNICIA_IMPORT_TEST_CHILD";

/// The child of `crash_at_each_step`: a move of the source folder. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn crash_child() {
    let Some(root) = std::env::var_os(CHILD) else {
        return;
    };
    let root = PathBuf::from(root);
    let d = Dirs {
        lib: root.join("lib"),
        src: root.join("src"),
        state: root.join("state"),
        root,
    };
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.counts().imported, 3);
}

/// IT-IMP-010, IT-IMP-011: a kill at each step of the journal, then the open and the recovery. Each source exists
/// with its bytes, or the library has its file with the same sha256 and a row. No temp file and no duplicate row
/// stays. A second move then imports the rest. The child is this test binary; its failpoint makes it not dumpable
/// and aborts it. The control: the child with no failpoint moves each file and exits normally.
#[cfg(feature = "it")]
#[test]
fn crash_at_each_step() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    // The failpoint and the counts of the recovery: finished, rolled back.
    let points: [(Option<&str>, (usize, usize)); 9] = [
        (None, (0, 0)),
        (Some("import-after-planned"), (0, 3)),
        (Some("import-after-copy"), (0, 3)),
        (Some("import-after-flush"), (0, 3)),
        (Some("import-after-verified"), (0, 3)),
        (Some("import-after-link"), (1, 2)),
        (Some("import-after-renamed"), (3, 0)),
        (Some("import-after-recorded"), (3, 0)),
        (Some("import-after-source-delete"), (3, 0)),
    ];
    for (point, (finished, rolled_back)) in points {
        let d = dirs(&format!("crash-{}", point.unwrap_or("none")));
        let files: Vec<(String, Vec<u8>)> = (0..3)
            .map(|i| {
                (
                    format!("d{i}/p{i}.jpg"),
                    photo(Some(MAY_1 + i), &format!("p{i}")),
                )
            })
            .collect();
        for (rel, b) in &files {
            put(&d.src, rel, b);
        }
        import_old_file(&d, &open(&d));
        let (sources, old) = (library_files(&d.src), library_files(&d.lib));
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
            .env(CHILD, &d.root)
            .env_remove(vernicia_failpoint::ENV);
        if let Some(p) = point {
            cmd.env(vernicia_failpoint::ENV, p);
        }
        let out = cmd.output().unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr);
        match point {
            None => assert!(out.status.success(), "{:?} {stderr}", out.status),
            Some(p) => {
                assert_eq!(out.status.signal(), Some(6), "{p}: {stderr}");
                assert!(
                    stderr.contains(&format!("failpoint {p}: abort")),
                    "{stderr}"
                );
            }
        }
        let db = open(&d);
        let rec = import::recover(&db, &Fake::default()).unwrap();
        assert_eq!(
            (rec.finished, rec.rolled_back, rec.refused),
            (finished, rolled_back, 0),
            "{point:?} {rec:?}"
        );
        // EVT-030: the pictures that the import and the recovery added are in one group. The job of the import is gone.
        let added = file_rows(&db).len() as i64 - 1;
        let groups: Vec<u64> = groups(&db).iter().map(|g| g.pictures).collect();
        match added {
            0 => assert_eq!(groups, [1], "{point:?}"),
            n => assert_eq!(groups, [n as u64, 1], "{point:?}"),
        }
        assert_eq!(count(&db, "SELECT count(*) FROM import_job"), 0);
        check_library(&db, &d.lib);
        check_hashes(&d, &db, &sources, &old);
        // The second move finishes the import: each file is in the library once.
        let r = run(&db, request(&d.src, Mode::Move));
        assert_eq!(r.stopped, None);
        let rows = file_rows(&db);
        assert_eq!(rows.len(), 4, "{point:?}");
        for (_, b) in &files {
            assert_eq!(rows.values().filter(|s| **s == sha(b)).count(), 1);
        }
        check_library(&db, &d.lib);
        check_hashes(&d, &db, &sources, &old);
    }
}

/// IT-LIB-047, IT-IMP-011: a kill at each step of the journal of a move with a motion photo, a damaged part and a
/// normal photo, then the recovery and a second move. Each file is in the library once. The part of the motion photo is
/// in its row, also when the recovery wrote the row: it asks the helper again. Its report names the damaged part. When
/// the helper does not answer then, the row waits for the next recovery, and the photo has no file row until then.
/// Control: the child with no failpoint writes the same columns.
#[cfg(feature = "it")]
#[test]
fn motion_photo_is_recorded_by_the_recovery() {
    use std::process::Command;
    let want: Parts = [
        ("cut.jpg", [None; 3]),
        ("normal.jpg", [None; 3]),
        ("whole.jpg", [Some(120), Some(80), Some(1_500_000)]),
    ]
    .map(|(n, p)| (n.to_owned(), p))
    .into();
    // The failpoint, and the files that the recovery finishes. `recorded`: the import wrote the rows itself. `waits`:
    // the files with a mark that the recovery does not finish when the helper gives no answer.
    for (point, finished, recorded, waits) in [
        (None, 0, true, 0),
        (Some("import-after-planned"), 0, false, 0),
        (Some("import-after-copy"), 0, false, 0),
        (Some("import-after-flush"), 0, false, 0),
        (Some("import-after-verified"), 0, false, 0),
        (Some("import-after-link"), 1, false, 1),
        (Some("import-after-renamed"), 3, false, 2),
        (Some("import-after-recorded"), 3, true, 0),
        (Some("import-after-source-delete"), 3, true, 0),
    ] {
        for &no_motion in if waits > 0 {
            &[false, true][..]
        } else {
            &[false]
        } {
            let what = format!("{point:?}, no answer: {no_motion}");
            let d = dirs(&format!(
                "motion-crash-{}-{no_motion}",
                point.unwrap_or("none")
            ));
            put(&d.src, "cut.jpg", &motion("c", "cut"));
            put(&d.src, "normal.jpg", &photo(Some(MAY_1), "n"));
            put(&d.src, "whole.jpg", &motion("w", "120:80:1500000"));
            let sources = library_files(&d.src);
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", "sidecar_crash_child", "--nocapture"])
                .env(CHILD, &d.root)
                .env("VERNICIA_IMPORT_TEST_MODE", "move")
                .env_remove(vernicia_failpoint::ENV);
            if let Some(p) = point {
                cmd.env(vernicia_failpoint::ENV, p);
            }
            let out = cmd.output().unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            match point {
                None => assert!(out.status.success(), "{err}"),
                Some(p) => assert!(err.contains(&format!("failpoint {p}: abort")), "{err}"),
            }
            let db = open(&d);
            let mut finished = finished;
            if no_motion {
                let media = Fake {
                    no_motion,
                    ..Fake::default()
                };
                let rec = import::recover(&db, &media).unwrap();
                finished -= waits;
                assert_eq!(
                    (rec.finished, rec.waiting, rec.refused),
                    (finished, waits, 0),
                    "{what}: {rec:?}"
                );
                assert!(rec.waiting_why.contains("no helper"), "{what}: {rec:?}");
                assert!(rec.parts.is_empty(), "{what}: {rec:?}");
                let rows = "SELECT count(*) FROM file";
                assert_eq!(count(&db, rows), finished as i64, "{what}");
                finished = waits;
            }
            let rec = import::recover(&db, &Fake::default()).unwrap();
            assert_eq!(
                (rec.finished, rec.waiting, rec.refused),
                (finished, 0, 0),
                "{what}: {rec:?}"
            );
            check_library(&db, &d.lib);
            check_hashes(&d, &db, &sources, &BTreeMap::new());
            if recorded {
                assert!(rec.parts.is_empty(), "{what}: {rec:?}");
            } else if point == Some("import-after-renamed") {
                let cut = ("2024/05/01/cut.jpg".into(), "no <moov> box".into());
                assert_eq!(rec.parts, [cut], "{what}");
            }
            let r = run(&db, request(&d.src, Mode::Move));
            assert_eq!(r.stopped, None, "{what}");
            let failed = "SELECT count(*) FROM file WHERE state != 'ok'";
            assert_eq!(count(&db, failed), 0, "{what}");
            assert_eq!(parts(&db), want, "{what}");
            check_library(&db, &d.lib);
            check_hashes(&d, &db, &sources, &BTreeMap::new());
        }
    }
}

/// LIB-047, IMP-040: the write of the rows of a batch fails, and the recovery in the import records the file. The
/// report has a note that names the damaged part.
#[test]
fn a_damaged_part_after_a_record_error_is_in_the_report() {
    let d = dirs("motion-record-error");
    put(&d.src, "a.jpg", &motion("WAIT", "cut"));
    let db = open(&d);
    arm_record_failure(&db);
    let (media, reached, go) = gated();
    let req = request(&d.src, Mode::Copy);
    let imp = import::start(Arc::clone(&db), pool(), media, req, None).unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    go.send(()).unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    disarm_record_failure(&db);
    go.send(()).unwrap();
    let r = imp.wait();
    assert!(item_of(&r, "a.jpg") > 0);
    assert!(
        r.notes.contains(
            &"2024/05/01/a.jpg: in the library as a normal photo. Its video part is damaged: no <moov> box.".into()
        ),
        "{r:#?}"
    );
}

/// The child of `full_disk_stops_cleanly`: it runs in its own user and mount namespace, with a tmpfs of 8 MiB at
/// `<root>/lib`. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn full_disk_child() {
    let Some(root) = std::env::var_os(CHILD) else {
        return;
    };
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).unwrap();
    let root = PathBuf::from(root);
    let d = Dirs {
        lib: root.join("lib"),
        src: root.join("src"),
        state: root.join("state"),
        root,
    };
    let lib_dev = fs::metadata(&d.lib).unwrap().dev();
    assert_ne!(
        lib_dev,
        fs::metadata(&d.src).unwrap().dev(),
        "two file systems"
    );
    let db = open(&d);
    import_old_file(&d, &db);
    let (sources, old) = (library_files(&d.src), library_files(&d.lib));
    let r = run(&db, request(&d.src, Mode::Move));
    println!("report: {:?} {:?}", r.counts(), r.stopped);
    assert!(r.stopped.is_some(), "the import stops");
    let c = r.counts();
    assert_eq!(c.imported, 64, "the first batch is complete");
    assert_eq!(c.imported + c.not_done, 67);
    // IMP-015: the moved files are in the library with the sha256 of the source, and their sources are gone.
    for e in &r.entries {
        assert!(matches!(e.outcome, Outcome::Imported { .. }));
        assert!(!d.src.join(&e.path).exists());
    }
    for p in &r.not_done {
        assert!(d.src.join(p).exists(), "{p:?} stays");
    }
    check_library(&db, &d.lib);
    check_hashes(&d, &db, &sources, &old);
    println!("full disk child: ok");
}

/// IT-IMP-012, IT-IMP-015: the library is on a tmpfs of 8 MiB in a private mount namespace (`unshare -r -m`), the
/// source on the file system of the build output. The move of 64 small files and 3 large files fills the disk. The
/// import stops with a reason, the first batch is complete, each other source stays, and no temp or partial file
/// stays. The control: the child checks that the two folders are on two file systems.
#[cfg(feature = "it")]
#[test]
fn full_disk_stops_cleanly() {
    use std::process::Command;
    if no_unshare() {
        return;
    }
    let d = dirs("full-disk");
    for i in 0..64 {
        put(
            &d.src,
            format!("a{i:03}.jpg"),
            &photo(Some(MAY_1), &format!("{i}{}", "s".repeat(10_000))),
        );
    }
    // LIB-050: the first large file is the RAW file of the last small one. It stays when its JPEG is moved.
    for (name, tag) in [("a063.dng", "raw"), ("z1.jpg", "big1"), ("z2.jpg", "big2")] {
        let mut big = photo(Some(MAY_1), tag);
        big.resize(3 << 20, b'b');
        put(&d.src, name, &big);
    }
    let out = Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", "mount -t tmpfs -o size=8m tmpfs \"$1\" && exec \"$2\" --exact full_disk_child --nocapture --test-threads=1", "sh"])
        .arg(&d.lib)
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, &d.root)
        .env_remove(vernicia_failpoint::ENV)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.contains("full disk child: ok"), "{stdout}");
    println!("{stdout}");
}

/// The source folder of the tests with random points: more than one batch, with files of several units of 256 KiB,
/// sidecars, equal names in two folders, two equal files, and RAW files with their JPEG.
#[cfg(feature = "it")]
fn put_random_source(src: &Path) {
    for i in 0..150 {
        let mut b = photo(Some(MAY_1 + i % 3 * 86_400), &format!("r{i}"));
        if i % 30 == 0 {
            b.resize(1 << 20, b'b');
        }
        put(src, format!("d{}/p{}.jpg", i % 2, i / 2), &b);
        if i % 10 == 0 {
            put(
                src,
                format!("d{}/p{}.jpg.xmp", i % 2, i / 2),
                format!("side {i}").as_bytes(),
            );
        }
    }
    // LIB-050: RAW files with their JPEG, over the batches.
    for i in (5..150).step_by(15) {
        let raw = photo(Some(MAY_1 + i % 3 * 86_400), &format!("raw r{i}"));
        put(src, format!("d{}/p{}.dng", i % 2, i / 2), &raw);
    }
    put(src, "equal.jpg", &photo(Some(MAY_1), "r3"));
}

/// LIB-005: `PRAGMA integrity_check` gives `ok`.
fn check_integrity(db: &Db) {
    let first: String = db
        .reader()
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(first, "ok", "PRAGMA integrity_check");
}

/// Stops a move at random times, `VERNICIA_RANDOM_POINTS` times or `RANDOM_POINTS` times. `stop` gets the folders
/// and a delay. At least half of the stops come before the last source is gone, and at least one of these after the
/// first batch. It runs the move and stops it at that time after its start. It gives whether the stop came before
/// the end of the move, and the time of the move. With no delay it does not stop: this is the control, and its time
/// is the range of the delays. A stop after the end does not count. [`check_integrity`] applies after each stop,
/// before and after the recovery. [`check_library`] and [`check_hashes`] apply after the recovery. The last line of
/// the output of a failed test has the seed for `VERNICIA_RANDOM_SEED` and the delay. The seed gives the same delays,
/// but the speed of the machine sets the step that a delay reaches. The folder of the failed point stays.
#[cfg(feature = "it")]
fn at_random_points(name: &str, stop: impl Fn(&Dirs, Option<Duration>) -> (bool, Duration)) {
    /// The points of a run in the gate.
    const RANDOM_POINTS: usize = 25;
    let var = |name: &str| std::env::var(name).ok().map(|v| v.parse::<u64>().unwrap());
    let points = var("VERNICIA_RANDOM_POINTS").map_or(RANDOM_POINTS, |n| n as usize);
    let seed = var("VERNICIA_RANDOM_SEED").unwrap_or_else(|| {
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH);
        now.unwrap().as_nanos() as u64
    });
    // xorshift64. The state must not be 0.
    let mut state = seed | 1;
    let mut random = || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    // Each point starts from a copy of these folders.
    let first = dirs(&format!("{name}-first"));
    put_random_source(&first.src);
    import_old_file(&first, &open(&first));
    let (sources, old) = (library_files(&first.src), library_files(&first.lib));
    let mut span = None;
    let (mut hits, mut tries, mut early, mut partial) = (0, 0, 0, 0);
    while hits < points {
        tries += 1;
        assert!(tries <= 4 * points + 1, "{hits} of {tries} stops hit");
        let d = dirs(name);
        let copy = std::process::Command::new("cp")
            .arg("-a")
            .args([&first.lib, &first.src, &d.root])
            .status();
        assert!(copy.unwrap().success());
        // One random delay in each of `points` equal parts of the range, so the delays always cover all of it.
        let part = (tries % points) as f64 + (random() % 1000) as f64 / 1000.0;
        let delay = span.map(|s: Duration| s.mul_f64(part / points as f64));
        println!("{name}: seed {seed}, try {tries}, delay {delay:?} of {span:?}");
        let (hit, took) = stop(&d, delay);
        if !hit {
            span = Some(took);
        }
        let db = open(&d);
        check_integrity(&db);
        let rec = import::recover(&db, &Fake::default()).unwrap();
        assert_eq!(rec.refused, 0, "{rec:?}");
        check_integrity(&db);
        check_library(&db, &d.lib);
        check_hashes(&d, &db, &sources, &old);
        let left = library_files(&d.src).len();
        if delay.is_none() {
            assert!(!hit);
            assert_eq!(left, 1, "the control moves each file except the equal one");
        }
        hits += usize::from(hit);
        early += usize::from(hit && left > 1);
        partial += usize::from(hit && left > 1 && left < sources.len());
    }
    println!(
        "{name}: seed {seed}, {hits} stops in {tries} tries, {early} before the end of the move, {partial} of these \
         after its first batch"
    );
    assert!(
        2 * early >= hits,
        "{early} of {hits} stops came before the end of the move"
    );
    assert!(partial > 0, "no stop came after the first batch");
}

/// The line of `random_kill_child` before its import.
#[cfg(feature = "it")]
const STARTS: &str = "the import starts";

/// The child of `kill_at_random_points`: a move of the source folder. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn random_kill_child() {
    let Some(d) = child_dirs() else { return };
    let db = open(&d);
    println!("{STARTS}");
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!((r.stopped, r.not_done.len()), (None, 0));
}

/// IT-IMP-011, IT-LIB-005: a SIGKILL at a random time of a move, then the open and the recovery. No temp file stays.
/// Each source is unchanged, or the library has its bytes and a row. The control: the first child gets no signal and
/// moves each file.
#[cfg(feature = "it")]
#[test]
fn kill_at_random_points() {
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::process::ExitStatusExt;
    use std::process::{Command, Stdio};
    at_random_points("random-kill", |d, delay| {
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "random_kill_child", "--nocapture"])
            .env(CHILD, &d.root)
            .env_remove(vernicia_failpoint::ENV)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut out = BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        while !line.contains(STARTS) {
            line.clear();
            assert_ne!(out.read_line(&mut line).unwrap(), 0, "the child ended");
        }
        let start = Instant::now();
        if let Some(delay) = delay {
            std::thread::sleep(delay);
            child.kill().unwrap();
        }
        let mut rest = String::new();
        out.read_to_string(&mut rest).unwrap();
        let status = child.wait().unwrap();
        let killed = status.signal() == Some(9);
        assert!(killed || status.success(), "{status:?} {rest}");
        (killed, start.elapsed())
    });
}

/// IT-IMP-013: a cancel at a random time of a move. The import itself leaves no temp file and no open job: the check
/// runs before the recovery. Each source is unchanged, or the library has its bytes and a row. The control: the first
/// import gets no cancel and moves each file.
#[cfg(feature = "it")]
#[test]
fn cancel_at_random_points() {
    at_random_points("random-cancel", |d, delay| {
        let db = open(d);
        let sources = library_files(&d.src);
        let files = sources.keys().filter(|p| !p.ends_with(b".xmp")).count();
        let start = Instant::now();
        let imp = import::start(
            Arc::clone(&db),
            pool(),
            Arc::new(Fake::default()),
            request(&d.src, Mode::Move),
            None,
        )
        .unwrap();
        if let Some(delay) = delay {
            std::thread::sleep(delay);
            imp.cancel();
        }
        let r = imp.wait();
        let took = start.elapsed();
        assert_eq!(r.stopped, None);
        // A cancel during the walk ends before the files are known.
        if r.counts() != import::Counts::default() {
            check_counts(&r, files);
        }
        check_library(&db, &d.lib);
        (r.cancelled, took)
    });
}

/// IT-LIB-003: the database file is deleted. Each original of the library and of the trash stays, with the same
/// sha256, size, modification time and permission bits. The open then refuses the `.vernicia` folder, because it has
/// files but no database, and changes nothing. When `.vernicia` is moved away, the folder opens as a new library, and
/// an adopt in place gives each file its rows again. The control: the new database has no item
/// before the adopt.
#[test]
fn a_deleted_database_loses_no_original() {
    let d = dirs("no-database");
    put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
    put(&d.src, "a.jpg.xmp", b"side");
    put(&d.src, "b.jpg", &photo(Some(MAY_1 + 86_400), "b"));
    put(&d.src, "bin.jpg", &photo(Some(MAY_1), "bin"));
    put(&d.src, "undated.jpg", &photo(None, "undated"));
    let mut sources: Vec<_> = library_files(&d.src).into_values().collect();
    sources.sort();
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.counts().imported, 4, "{r:#?}");
    let bin = item_of(&r, "bin.jpg");
    assert_eq!(
        trash::trash(&db, &Desk::none(), &[bin]).unwrap().done,
        [bin]
    );
    drop(db);
    let dir = d.lib.join(".vernicia");
    let before = (originals(&d.lib), originals(&dir.join("trash/files")));
    assert_eq!((before.0.len(), before.1.len()), (4, 1));
    let mut kept: Vec<_> = (before.0.values().chain(before.1.values()))
        .map(|v| v.0.clone())
        .collect();
    kept.sort();
    assert_eq!(kept, sources, "each source is in the library once");

    fs::remove_file(dir.join("vernicia.db")).unwrap();
    let e = Db::open_at(&d.lib, &d.state).err().expect("no database");
    assert_eq!(e.kind, vernicia_core::db::Kind::Lost, "{e}");
    assert_eq!(
        (originals(&d.lib), originals(&dir.join("trash/files"))),
        before
    );

    let away = d.root.join("away");
    fs::rename(&dir, &away).unwrap();
    let db = open(&d);
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 0);
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(r.stopped, None);
    assert_eq!(
        (originals(&d.lib), originals(&away.join("trash/files"))),
        before
    );
    let files = library_files(&d.lib);
    assert_eq!(files.len(), 4);
    assert_eq!(library_rows(&db), files, "{r:#?}");
}

/// VLT-006, VLT-007: an import, the trash, an adopt and a rebuild of the database never read or change the folder of the
/// store, and the bytes of a locked picture are "deleted before". Here the files of the store have the plain bytes: an
/// adopt that read the folder would add them. The control: the same bytes in the library folder get a record.
#[test]
fn the_folder_of_the_store_stays_as_it_is() {
    let d = dirs("store");
    let locked = photo(Some(MAY_1), "locked");
    put(&d.src, "locked.jpg", &locked);
    put(&d.src, "other.jpg", &photo(Some(MAY_1), "other"));
    let db = open(&d);
    let first = run(&db, request(&d.src, Mode::Copy));
    let (id, other) = (item_of(&first, "locked.jpg"), item_of(&first, "other.jpg"));
    // What a lock leaves: no row of the item, no plain file, and the files of the store.
    db.writer()
        .call(move |c| c.execute("DELETE FROM item WHERE id = ?1", [id]))
        .recv()
        .unwrap()
        .unwrap();
    fs::remove_file(d.lib.join("2024/05/01/locked.jpg")).unwrap();
    let store = d.lib.join(".vernicia/vault");
    put(&store, "format", b"vernicia-vault 1\n");
    put(&store, "slots/00", b"slot");
    for f in ["tmp/00", "00/00.m", "00/00.0", "2024/05/01/locked.jpg"] {
        put(&store, f, &locked);
    }
    let before = originals(&store);
    assert_eq!(before.len(), 6);

    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.outcome("locked.jpg"), Some(&Outcome::DeletedBefore));
    assert_eq!(
        trash::trash(&db, &Desk::none(), &[other]).unwrap().done,
        [other]
    );
    assert_eq!(
        trash::restore(&db, &Desk::none(), &[other]).unwrap().done,
        [other]
    );
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!((r.counts().imported, r.counts().recorded), (0, 1), "{r:#?}");
    drop(db);
    assert_eq!(originals(&store), before);

    fs::remove_file(d.lib.join(".vernicia/vernicia.db")).unwrap();
    let db = open_how(&d, How::Rebuild).expect("rebuild");
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(r.counts().imported, 1, "{r:#?}");
    assert!(!db.rebuilding());
    assert_eq!(originals(&store), before);
    put(&d.lib, "2024/05/01/locked.jpg", &locked);
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(r.counts().imported, 1, "the control: {r:#?}");
}

/// Opens the library of `d` with `how`.
fn open_how(d: &Dirs, how: How) -> Result<Arc<Db>, vernicia_core::db::Error> {
    Db::open_with(&d.lib, &d.state, how, &|| ()).map(Arc::new)
}

/// Each file below `.vernicia` that is not a file of the new database: the path, the bytes, the modification time and
/// the mode. The files of `rebuild` and `old-<n>` have the path that they had before the rebuild set them aside.
fn old_files(d: &Dirs) -> BTreeMap<Vec<u8>, State> {
    originals(&d.lib.join(".vernicia"))
        .into_iter()
        .filter_map(|(p, s)| {
            let text = String::from_utf8(p).unwrap();
            let aside = text.starts_with("rebuild/") || text.starts_with("old-");
            let rest = if aside {
                text.split_once('/')?.1
            } else {
                &text
            };
            let new = !aside && rest.starts_with("vernicia.db");
            (!new).then(|| (rest.as_bytes().to_vec(), s))
        })
        .collect()
}

/// A library that lost its database: photos in date folders and in `undated`, a sidecar, an item with a rating, a
/// tag and a title, and one photo in the trash. `.vernicia` also has an old temp file, an old backup and a `-wal`,
/// `-shm` and `-journal` of the old database. The `-wal` is a real one: SQLite applies it to a database next to it.
/// Gives the path of the file in the trash below the library folder. `<root>/kept.db` is a copy of the database.
fn lost_library(name: &str) -> (Dirs, String) {
    use vernicia_core::db::{Edit, Origin, apply_edit};
    let d = dirs(name);
    for i in 0..70 {
        let b = photo(Some(MAY_1 + i), &format!("p{i}"));
        put(&d.src, format!("p{i:02}.jpg"), &b);
    }
    put(&d.src, "p00.jpg.xmp", b"side");
    put(&d.src, "none.jpg", &photo(None, "none"));
    put(&d.src, "bin.jpg", &photo(Some(MAY_1), "bin"));
    let db = open(&d);
    db.library_id().unwrap();
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 72, "{r:#?}");
    let (bin, item) = (item_of(&r, "bin.jpg"), item_of(&r, "p00.jpg"));
    assert_eq!(
        trash::trash(&db, &Desk::none(), &[bin]).unwrap().done,
        [bin]
    );
    let dir = d.lib.join(".vernicia");
    db.writer()
        .call(move |c| {
            for e in [
                Edit::Rating(5),
                Edit::Tags(vec!["OldTag".into()]),
                Edit::Title(Some("OldTitle".into())),
            ] {
                apply_edit(c, item, &e, Origin::Owner, None).unwrap();
            }
        })
        .recv()
        .unwrap();
    // The -wal of the open database: the close would delete it.
    let side = |s: &str| dir.join(format!("vernicia.db{s}"));
    let kept = ["-wal", "-shm"].map(|s| (side(s), fs::read(side(s)).unwrap()));
    assert!(kept[0].1.len() > 4096, "the -wal has pages");
    drop(db);
    fs::rename(side(""), d.root.join("kept.db")).unwrap();
    for (p, b) in kept {
        fs::write(p, b).unwrap();
    }
    fs::write(side("-journal"), b"old journal").unwrap();
    put(&dir, "tmp/7-1", b"old temp file");
    put(&dir, "backup/vernicia-v3.db", b"old backup");
    put(&dir, "library-id.0123456789abcdef.tmp", b"old id");
    put(&dir, "notes.txt", b"of the owner");
    // The numbered folder of an older version.
    let rel = format!(".vernicia/trash/{bin}/2024/05/01/bin.jpg");
    fs::create_dir_all(d.lib.join(&rel).parent().unwrap()).unwrap();
    fs::rename(dir.join("trash/files/bin.jpg"), d.lib.join(&rel)).unwrap();
    fs::remove_file(dir.join("trash/info/bin.jpg.trashinfo")).unwrap();
    assert!(d.lib.join(&rel).is_file());
    (d, rel)
}

/// The names and the changes of a damaged database file: SQLite cannot read it, or the integrity check finds it.
type Damage = (&'static str, fn(&mut Vec<u8>));
const DAMAGES: [Damage; 4] = [
    ("no-database", |b| b.fill(0xff)),
    ("first-page", |b| b[..4096].fill(0)),
    ("half", |b| b.truncate(b.len() / 2)),
    ("last-pages", |b| {
        let n = b.len();
        b[n - 8 * 4096..].fill(0xff);
    }),
];

/// [`lost_library`] with a damaged database file and its `-wal`. The `-wal` has no valid frame, so that SQLite does not
/// read good pages from it. Gives the bytes of the two files.
fn damaged_library(name: &str, damage: fn(&mut Vec<u8>)) -> (Dirs, [Vec<u8>; 2]) {
    let (d, _) = lost_library(name);
    let dir = d.lib.join(".vernicia");
    let mut b = fs::read(d.root.join("kept.db")).unwrap();
    damage(&mut b);
    fs::remove_file(dir.join("vernicia.db-journal")).unwrap();
    fs::remove_file(dir.join("vernicia.db-shm")).unwrap();
    let wal = vec![1u8; 5000];
    fs::write(dir.join("vernicia.db"), &b).unwrap();
    fs::write(dir.join("vernicia.db-wal"), &wal).unwrap();
    (d, [b, wal])
}

/// The bytes of the database file `name` and of its `-wal` in `dir`.
fn database_files(dir: &Path, name: &str) -> [Vec<u8>; 2] {
    ["", "-wal"].map(|s| fs::read(dir.join(format!("{name}{s}"))).unwrap_or_default())
}

/// The checks after a complete rebuild: one record for each file of the library folder, nothing of the old database,
/// and each old file still has its bytes.
fn check_rebuilt(d: &Dirs, old: &BTreeMap<Vec<u8>, State>, photos: &BTreeMap<Vec<u8>, State>) {
    let db = open_how(d, How::Existing).expect("a complete library opens");
    assert!(!db.rebuilding());
    assert_eq!(library_rows(&db), library_files(&d.lib), "one record each");
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 71);
    for sql in [
        "SELECT count(*) FROM item WHERE rating > 0 OR title IS NOT NULL OR trashed_at IS NOT NULL",
        "SELECT count(*) FROM tag",
        "SELECT count(*) FROM history",
    ] {
        assert_eq!(count(&db, sql), 0, "{sql}");
    }
    check_integrity(&db);
    assert_eq!(originals(&d.lib), *photos, "no original changed");
    let now = old_files(d);
    for (p, s) in old {
        let name = String::from_utf8_lossy(p);
        assert_eq!(now.get(p), Some(s), "{name}");
    }
}

/// IT-LIB-048 (core): the rebuild of a lost database. The open refuses the library and changes nothing: that is the
/// control run with the declined offer. `How::Rebuild` makes the new database, and the adopt in place records each
/// file. The old files keep their bytes, the trash keeps its paths, and the recoveries of the start and a new trash do
/// not touch them. A new item gets an id that no old folder in the trash has.
#[test]
fn a_lost_database_is_made_again() {
    let (d, bin) = lost_library("rebuild");
    let dir = d.lib.join(".vernicia");
    let (photos, old) = (originals(&d.lib), originals(&dir));
    let id = fs::read(dir.join("library-id")).unwrap();
    for how in [How::New, How::Existing] {
        let e = open_how(&d, how).err().expect("the control");
        assert_eq!(e.kind, vernicia_core::db::Kind::Lost, "{e}");
        assert_eq!(
            (originals(&d.lib), originals(&dir)),
            (photos.clone(), old.clone())
        );
    }
    let db = open_how(&d, How::Rebuild).expect("rebuild");
    assert!(db.rebuilding());
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 0, "no old -wal");
    // The recoveries of the start of a library.
    assert_eq!(db.library_id().unwrap().len(), 16);
    assert_eq!(
        trash::refresh(&db, &Desk::none()).unwrap().moved.done,
        [0i64; 0]
    );
    import::recover(&db, &Fake::default()).unwrap();
    // An adopt of one folder does not end the rebuild.
    run(&db, request(d.lib.join("undated"), Mode::Adopt));
    assert!(db.rebuilding());
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(
        (r.counts().imported, r.counts().recorded),
        (70, 1),
        "{r:#?}"
    );
    assert_eq!(r.outcome(".vernicia"), None, "no news for the owner");
    assert!(!r.rebuild_open);
    // The old temp file `tmp/7-1` can be the only copy of a photo.
    let note = r.notes.iter().find(|n| n.contains("/.vernicia/old-1/tmp "));
    assert!(note.is_some(), "{:?}", r.notes);
    assert!(!db.rebuilding());
    drop(db);
    check_rebuilt(&d, &old, &photos);
    assert!(dir.join("old-1/vernicia.db-wal").is_file());
    assert_eq!(fs::read(dir.join("library-id")).unwrap(), id);
    assert!(d.lib.join(&bin).is_file());

    // A new trash. The old folder is `trash/72`.
    let db = open(&d);
    let first = count(&db, "SELECT min(id) FROM item");
    let old_id: i64 = bin.split('/').nth(2).unwrap().parse().unwrap();
    assert!(first > old_id, "{first} {old_id}");
    assert_eq!(
        trash::trash(&db, &Desk::none(), &[first]).unwrap().done,
        [first]
    );
    assert_eq!(
        trash::restore(&db, &Desk::none(), &[first]).unwrap().done,
        [first]
    );
    drop(db);
    check_rebuilt(&d, &old, &photos);

    // The database is lost a second time: the files of the first time stay.
    fs::remove_file(dir.join("vernicia.db")).unwrap();
    let db = open_how(&d, How::Rebuild).unwrap();
    run(&db, request(&d.lib, Mode::Adopt));
    drop(db);
    check_rebuilt(&d, &old, &photos);
}

/// LIB-048: a damaged database. The open gives `Corrupt` and changes nothing: that is the control run with the declined
/// offer. `How::Rebuild` sets the file and its `-wal` aside with their bytes, and the adopt in place records each file. A
/// second damage gets its own folder. Control: the same database with no damage opens, and `How::Rebuild` moves nothing.
#[test]
fn a_damaged_database_is_made_again() {
    use vernicia_core::db::Kind;
    for (name, damage) in DAMAGES {
        let (d, files) = damaged_library(&format!("damaged-{name}"), damage);
        let dir = d.lib.join(".vernicia");
        let (photos, old) = (originals(&d.lib), old_files(&d));
        for how in [How::New, How::Existing, How::Finish] {
            let e = open_how(&d, how).err().expect("the control");
            assert_eq!(e.kind, Kind::Corrupt, "{name}: {e}");
            assert_eq!(database_files(&dir, "vernicia.db"), files, "{name}");
            assert_eq!(
                (originals(&d.lib), old_files(&d)),
                (photos.clone(), old.clone())
            );
            assert!(!dir.join("rebuild").exists());
        }
        for n in [1, 2] {
            let db = open_how(&d, How::Rebuild).expect("rebuild");
            assert!(db.rebuilding(), "{name}");
            assert_eq!(count(&db, "SELECT count(*) FROM item"), 0, "{name}");
            let aside = dir.join("rebuild");
            assert_eq!(database_files(&aside, "vernicia.db"), files, "{name}");
            let r = run(&db, request(&d.lib, Mode::Adopt));
            assert!(!r.rebuild_open, "{name}: {r:#?}");
            // The library is open, and a copy of the database file alone has each photo.
            let copy = d.root.join("copy.db");
            fs::copy(dir.join("vernicia.db"), &copy).unwrap();
            let c = rusqlite::Connection::open(&copy).unwrap();
            let rows = c.query_row("SELECT count(*) FROM item", [], |r| r.get::<_, i64>(0));
            assert_eq!(rows, Ok(71), "{name}");
            drop(c);
            drop(db);
            check_rebuilt(&d, &old, &photos);
            for n in 1..=n {
                let aside = dir.join(format!("old-{n}"));
                assert_eq!(database_files(&aside, "vernicia.db"), files, "{name} {n}");
            }
            if n == 1 {
                fs::write(dir.join("vernicia.db"), &files[0]).unwrap();
                fs::write(dir.join("vernicia.db-wal"), &files[1]).unwrap();
            }
        }
    }
    let (d, _) = damaged_library("damaged-control", |_| ());
    let db = open_how(&d, How::Rebuild).expect("a good library");
    assert!(!db.rebuilding());
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 72);
    assert!(!d.lib.join(".vernicia/rebuild").exists());
}

/// LIB-048: the new database is damaged before its rebuild ended. The second damaged file goes next to the first one,
/// with a name that its `-wal` keeps. A stop between the two moves does not mix the files.
#[test]
fn a_damaged_database_replaces_no_older_one() {
    use vernicia_core::db::Kind;
    let (d, first) = damaged_library("damaged-twice", |b| b.fill(0xff));
    let dir = d.lib.join(".vernicia");
    let photos = originals(&d.lib);
    drop(open_how(&d, How::Rebuild).expect("rebuild"));
    let second = [vec![0xee; 9000], vec![2; 6000]];
    let put_second = |s: &str, b: &[u8]| fs::write(dir.join(format!("vernicia.db{s}")), b).unwrap();
    put_second("", &second[0]);
    put_second("-wal", &second[1]);
    let e = open_how(&d, How::Existing).err().expect("damaged again");
    assert_eq!(e.kind, Kind::Corrupt, "{e}");
    drop(open_how(&d, How::Rebuild).expect("rebuild again"));
    let aside = dir.join("rebuild");
    assert_eq!(database_files(&aside, "vernicia.db"), first);
    assert_eq!(database_files(&aside, "vernicia.db-1"), second);
    // The state after a stop between the moves of a third file and its -wal.
    let third = [vec![0xdd; 9000], vec![3; 6000]];
    let _ = fs::remove_file(dir.join("vernicia.db-shm"));
    fs::remove_file(dir.join("vernicia.db")).unwrap();
    fs::write(aside.join("vernicia.db-2"), &third[0]).unwrap();
    put_second("-wal", &third[1]);
    let db = open_how(&d, How::Rebuild).expect("the third rebuild");
    assert_eq!(database_files(&aside, "vernicia.db"), first);
    assert_eq!(database_files(&aside, "vernicia.db-1"), second);
    assert_eq!(database_files(&aside, "vernicia.db-2"), third);
    assert!(!run(&db, request(&d.lib, Mode::Adopt)).rebuild_open);
    assert_eq!(originals(&d.lib), photos);
}

/// The files of a dated folder of another program, with a file outside the layout and a hidden one.
fn dated_folder(name: &str) -> Dirs {
    let d = dirs(name);
    for i in 0..70 {
        let b = [JPEG, &photo(Some(MAY_1 + i), &format!("p{i}"))].concat();
        put(&d.lib, format!("2024/05/01/p{i:02}.jpg"), &b);
    }
    put(&d.lib, "undated/u.jpg", &photo(None, "u"));
    put(&d.lib, "misc/x.jpg", &photo(Some(MAY_1), "x"));
    put(&d.lib, "2024/05/01/.hidden.jpg", b"hidden");
    d
}

/// B7, IMP-018: a crafted version with the highest number does not stop an import. The next version of the stack gets a
/// free number, and the other file of the batch imports too.
#[test]
fn a_crafted_version_number_does_not_stop_the_import() {
    let d = dirs("version-number");
    let db = open(&d);
    put(&d.src, "a/X.jpg", &photo(Some(MAY_1), "X"));
    put(&d.src, "a/X_modified.jpg", &photo(Some(MAY_1), "Xm"));
    assert_eq!(run(&db, request(&d.src, Mode::Copy)).stopped, None);
    db.writer()
        .call(|c| {
            c.execute(
                "UPDATE version SET seq = 9223372036854775807 WHERE seq = 1",
                [],
            )
        })
        .recv()
        .unwrap()
        .unwrap();
    put(
        &d.src,
        "a/darktable_exported/X.png",
        &photo(Some(MAY_1), "E"),
    );
    put(&d.src, "a/Y.jpg", &photo(Some(MAY_1), "Y"));
    put(&d.src, "a/Y_modified.jpg", &photo(Some(MAY_1), "Ym"));
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(
        (r.stopped.as_deref(), r.counts().imported),
        (None, 3),
        "{r:#?}"
    );
    let c = db.reader().unwrap();
    let mut s = c
        .prepare("SELECT seq FROM version ORDER BY item_id, seq")
        .unwrap();
    let got: Vec<i64> = s
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(got, [0, 1, i64::MAX, 0, 1]);
}

/// IMP-050: a dated folder that cannot be read also needs an adopt: the report then names it, and no empty library
/// shows with no word. Control: the same folder with no file and with the read permission needs none.
#[test]
fn a_new_library_with_an_unreadable_dated_folder_tells_it() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, tells) in [(0o000, true), (0o755, false)] {
        let d = dirs(&format!("first-unreadable-{mode:o}"));
        let year = d.lib.join("2024");
        fs::create_dir(&year).unwrap();
        fs::set_permissions(&year, fs::Permissions::from_mode(mode)).unwrap();
        let db = open(&d);
        let adopts = db.rebuilding();
        let r = tells.then(|| run(&db, request(&d.lib, Mode::Adopt)));
        // Before the checks: a run that fails must leave a folder that the next run can delete.
        fs::set_permissions(&year, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(adopts, tells);
        if let Some(r) = r {
            let named = r.outcome("2024");
            assert!(
                matches!(named, Some(Outcome::Skipped(Skip::Unreadable(_)))),
                "{r:#?}"
            );
            assert!(r.rebuild_open);
        }
    }
}

/// IMP-050: a new library in a folder with files in the layout needs an adopt in place. The adopt records each file and
/// changes none, and then the library opens as each other one. After a cancel, the next open tells it, and it never
/// opens a library with a part of the files with no word. Controls: an empty folder, folders with no file in the
/// layout, and folders whose files in the layout are no pictures, need no adopt, also at the next open.
#[test]
fn a_new_library_in_a_dated_folder_needs_an_adopt() {
    use vernicia_core::db::Kind;
    let d = dated_folder("first-dated");
    let photos = originals(&d.lib);
    let db = open(&d);
    assert!(db.rebuilding());
    assert_eq!(originals(&d.lib), photos);
    // A second window waits for the end of the adopt.
    let e = open_how(&d, How::New).err().expect("another window");
    assert_eq!(e.kind, Kind::Busy, "{e}");
    let req = || request(&d.lib, Mode::Adopt);
    let media = Arc::new(Fake::default());
    let job = import::start(Arc::clone(&db), pool(), media, req(), None).unwrap();
    job.cancel();
    let r = job.wait();
    assert!(r.cancelled && r.rebuild_open, "{r:#?}");
    drop(db);
    assert_eq!(originals(&d.lib), photos);
    for how in [How::New, How::Existing] {
        let e = open_how(&d, how).err().expect("not complete");
        assert_eq!(e.kind, Kind::Lost, "{e}");
    }
    let db = open_how(&d, How::Rebuild).unwrap();
    let r = run(&db, req());
    assert_eq!((r.counts().imported, r.rebuild_open), (71, false), "{r:#?}");
    assert_eq!(
        r.outcome("misc/x.jpg"),
        Some(&Outcome::Skipped(Skip::OutsideLayout))
    );
    drop(db);
    assert_eq!(originals(&d.lib), photos);
    let dir = d.lib.join(".vernicia");
    assert!(!dir.join("rebuild").exists() && !dir.join("old-1").exists());
    let db = open(&d);
    assert!(!db.rebuilding(), "the next open needs no adopt");
    assert_eq!(count(&db, "SELECT count(*) FROM file"), 71);

    let controls: [(&str, &[&str]); 6] = [
        ("text", &["2024/05/01/notes.txt"]),
        ("pdf", &["2024/05/01/invoice.pdf"]),
        ("empty", &[]),
        ("other", &["misc/x.jpg", "2024/x.jpg", "2024/5/1/x.jpg"]),
        ("hidden", &["2024/05/01/.x.jpg", ".2024/05/01/x.jpg"]),
        ("deep", &["2024/05/01/other/x.jpg", "old/2024/05/01/x.jpg"]),
    ];
    for (name, files) in controls {
        let d = dirs(&format!("first-{name}"));
        for f in files {
            let bytes: &[u8] = match f.rsplit_once('.').unwrap().1 {
                "txt" => b"some notes",
                "pdf" => b"%PDF-1.7 ",
                _ => JPEG,
            };
            put(&d.lib, f, bytes);
        }
        fs::create_dir_all(d.lib.join("2023/01/01")).unwrap();
        std::os::unix::fs::symlink(&d.lib, d.lib.join("undated")).unwrap();
        assert!(!open(&d).rebuilding(), "{name}");
        assert!(!open(&d).rebuilding(), "{name}");
        assert!(!d.lib.join(".vernicia/rebuild").exists(), "{name}");
    }
}

/// LIB-048: a rebuild that did not read each file stays open: a cancel, and a helper that reads no file. The next
/// open gives the offer again, and a second rebuild keeps the rows and what the owner did with them. Control: a
/// rebuild with a file that fails and others that do not is complete.
#[test]
fn a_rebuild_that_did_not_end_gives_the_offer_again() {
    struct Broken;
    impl Media for Broken {
        fn probe(&self, _: &fs::File) -> Result<Probe, ProbeError> {
            Err(ProbeError::Unsupported)
        }
    }
    let lost = |d: &Dirs| {
        let e = open_how(d, How::Existing).err().expect("the offer");
        assert_eq!(e.kind, vernicia_core::db::Kind::Lost, "{e}");
    };
    let (d, _) = lost_library("rebuild-stops");
    let dir = d.lib.join(".vernicia");
    let (photos, old) = (originals(&d.lib), originals(&dir));
    let db = open_how(&d, How::Rebuild).unwrap();
    let r = run_with(&db, Arc::new(Broken), request(&d.lib, Mode::Adopt));
    assert_eq!((r.counts().imported, &r.stopped), (0, &None));
    assert!(db.rebuilding());
    drop(db);
    lost(&d);
    // A cancel at the start: the walk stops, and the report has no file.
    let db = open_how(&d, How::Rebuild).unwrap();
    let req = request(&d.lib, Mode::Adopt);
    let job = import::start(
        Arc::clone(&db),
        pool(),
        Arc::new(Fake::default()),
        req,
        None,
    )
    .unwrap();
    job.cancel();
    assert!(job.wait().cancelled);
    assert!(db.rebuilding());
    drop(db);
    // A cancel after the first batch.
    let db = open_how(&d, How::Rebuild).unwrap();
    let (tx, rx) = mpsc::channel::<()>();
    let (seen, rx2) = mpsc::channel();
    let notify: import::Notify = Box::new(move |p| {
        if p.counts.imported > 0 && !p.finished && seen.send(()).is_ok() {
            let _ = rx.recv();
        }
    });
    let job = import::start(
        Arc::clone(&db),
        pool(),
        Arc::new(Fake::default()),
        request(&d.lib, Mode::Adopt),
        Some(notify),
    )
    .unwrap();
    rx2.recv().unwrap();
    job.cancel();
    drop((tx, rx2));
    let r = job.wait();
    assert!(r.cancelled && r.counts().imported == 64, "{:?}", r.counts());
    let kept = count(&db, "SELECT min(id) FROM item");
    drop(db);
    lost(&d);
    // Another file that fails: it is in the report, and the rebuild ends.
    put(&d.lib, "2024/05/09/txt.jpg", b"no photo");
    let db = open_how(&d, How::Rebuild).unwrap();
    assert_eq!(count(&db, "SELECT min(id) FROM item"), kept);
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(
        r.outcome("2024/05/09/txt.jpg"),
        Some(&Outcome::Skipped(Skip::Unsupported))
    );
    assert!(!db.rebuilding());
    drop(db);
    fs::remove_file(d.lib.join("2024/05/09/txt.jpg")).unwrap();
    check_rebuilt(&d, &old, &photos);
}

/// LIB-048: a folder that cannot be read keeps the rebuild open, and the next open gives the offer again with the count
/// and the first path. When the folder is readable again, the next rebuild is complete. When it stays as it is,
/// `How::Finish` opens the library without it, and the next open gives no offer. Controls: `How::Finish` with no list
/// refuses the library and changes nothing, also after a rebuild that started again.
#[test]
fn an_unreadable_folder_keeps_the_rebuild_open() {
    use std::os::unix::fs::PermissionsExt;
    use vernicia_core::db::{Kind, unread};
    for stays in [false, true] {
        let (d, _) = lost_library(&format!("rebuild-unreadable-{stays}"));
        let dir = d.lib.join(".vernicia");
        let lost = |how| {
            let e = open_how(&d, how).err().expect("the offer");
            assert_eq!(e.kind, Kind::Lost, "{e}");
        };
        put(&d.lib, "2023/01/01/q.jpg", &photo(Some(1_672_531_200), "q"));
        let before = originals(&dir);
        lost(How::Finish);
        assert_eq!(originals(&dir), before);
        // A rebuild that stopped before its adopt ended has no list.
        drop(open_how(&d, How::Rebuild).unwrap());
        lost(How::Finish);
        lost(How::Existing);
        let mode = |m| fs::set_permissions(d.lib.join("2023"), fs::Permissions::from_mode(m));
        // After a failed check, the next run of the test must be able to delete the folder.
        struct Open(PathBuf);
        impl Drop for Open {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let _open = Open(d.lib.join("2023"));
        mode(0o000).unwrap();
        for _ in 0..2 {
            let db = open_how(&d, How::Rebuild).unwrap();
            assert_eq!(unread(&d.lib), None, "the list goes before a new adopt");
            let r = run(&db, request(&d.lib, Mode::Adopt));
            assert!(matches!(
                r.outcome("2023"),
                Some(Outcome::Skipped(Skip::Unreadable(_)))
            ));
            assert!(r.rebuild_open && db.rebuilding());
            drop(db);
            assert_eq!(unread(&d.lib), Some((1, b"2023".to_vec())));
            lost(How::Existing);
        }
        let how = match stays {
            false => {
                mode(0o755).unwrap();
                let db = open_how(&d, How::Rebuild).unwrap();
                let r = run(&db, request(&d.lib, Mode::Adopt));
                assert!(!r.rebuild_open);
                How::Existing
            }
            true => How::Finish,
        };
        let db = open_how(&d, how).unwrap();
        assert!(!db.rebuilding());
        let temps = match stays {
            true => vec![dir.canonicalize().unwrap().join("old-1/tmp")],
            false => vec![],
        };
        assert_eq!(db.old_temps(), temps);
        assert_eq!(dir.join("old-1/unread.txt").exists(), stays);
        // The lock is shared again: a second open succeeds.
        let second = open_how(&d, How::Existing).expect("no offer");
        mode(0o755).unwrap();
        let items = 71 + i64::from(!stays);
        assert_eq!(count(&second, "SELECT count(*) FROM item"), items);
        check_integrity(&second);
    }
}

/// LIB-048: a folder that cannot be read and cannot be in the layout does not keep the rebuild open: `lost+found` at
/// the root of a drive. The report names it. Control: with `2023`, the rebuild stays open, and the list names `2023`
/// only.
#[test]
fn an_unreadable_folder_outside_the_layout_ends_the_rebuild() {
    use std::os::unix::fs::PermissionsExt;
    for control in [false, true] {
        let d = dirs(&format!("rebuild-lost-found-{control}"));
        fs::create_dir_all(d.lib.join(".vernicia/trash")).unwrap();
        put(&d.lib, "2024/05/01/a.jpg", &photo(Some(MAY_1), "a"));
        // The test gives the access back before the first check, so that the next run can delete the folders.
        let closed = ["lost+found", "2023"].map(|n| d.lib.join(n));
        let closed = &closed[..if control { 2 } else { 1 }];
        let mode = |m| {
            for p in closed {
                fs::set_permissions(p, fs::Permissions::from_mode(m)).unwrap();
            }
        };
        closed.iter().for_each(|p| fs::create_dir(p).unwrap());
        let db = open_how(&d, How::Rebuild).unwrap();
        mode(0o000);
        let r = run(&db, request(&d.lib, Mode::Adopt));
        mode(0o755);
        assert!(matches!(
            r.outcome("lost+found"),
            Some(Outcome::Skipped(Skip::Unreadable(_)))
        ));
        assert_eq!((r.counts().imported, r.rebuild_open), (1, control));
        drop(db);
        let list = vernicia_core::db::unread(&d.lib);
        assert_eq!(list, control.then(|| (1, b"2023".to_vec())));
        assert_eq!(open_how(&d, How::Existing).is_err(), control);
    }
}

/// LIB-048, LIB-047: a photo for which the helper gives no answer keeps the rebuild open, also when another photo has
/// an item. The next open gives the offer with its path. A rebuild with a helper that answers is then complete, with the
/// video part, or `How::Finish` opens the library without the photo.
#[test]
fn a_photo_with_no_answer_keeps_the_rebuild_open() {
    for finish in [false, true] {
        let d = dirs(&format!("rebuild-no-answer-{finish}"));
        put(&d.lib, "2024/05/01/m.jpg", &motion("m", "120:80:-"));
        put(&d.lib, "2024/05/01/n.jpg", &photo(Some(MAY_1), "n"));
        let db = open(&d);
        db.library_id().unwrap();
        drop(db);
        fs::remove_file(d.lib.join(".vernicia/vernicia.db")).unwrap();
        let db = open_how(&d, How::Rebuild).unwrap();
        let media = Arc::new(Fake {
            no_motion: true,
            ..Fake::default()
        });
        let r = run_with(&db, media, request(&d.lib, Mode::Adopt));
        assert!(item_of(&r, "2024/05/01/n.jpg") > 0);
        assert!(r.rebuild_open, "{r:#?}");
        drop(db);
        let list = vernicia_core::db::unread(&d.lib);
        assert_eq!(list, Some((1, b"2024/05/01/m.jpg".to_vec())));
        assert!(open_how(&d, How::Existing).is_err(), "no offer");
        if finish {
            drop(open_how(&d, How::Finish).unwrap());
        } else {
            let db = open_how(&d, How::Rebuild).unwrap();
            let r = run(&db, request(&d.lib, Mode::Adopt));
            assert!(!r.rebuild_open, "{r:#?}");
        }
        let db = open_how(&d, How::Existing).expect("no offer");
        let part = parts(&db).get("m.jpg").copied();
        assert_eq!(part, (!finish).then_some([Some(120), Some(80), None]));
    }
}

/// LIB-048: a library folder with files outside the layout only has nothing to adopt, so the rebuild ends. With files
/// that no decoder reads only, it stays open, and `How::Finish` opens the empty library.
#[test]
fn a_rebuild_with_no_photo_ends() {
    for outside in [true, false] {
        let d = dirs(&format!("rebuild-nothing-{outside}"));
        fs::create_dir_all(d.lib.join(".vernicia/trash")).unwrap();
        let name = if outside {
            "x/a.jpg"
        } else {
            "2024/05/01/a.jpg"
        };
        put(&d.lib, name, b"no photo");
        let db = open_how(&d, How::Rebuild).unwrap();
        let r = run(&db, request(&d.lib, Mode::Adopt));
        assert_eq!((r.counts().imported, r.counts().skipped), (0, 1), "{r:?}");
        assert_eq!(r.rebuild_open, !outside);
        drop(db);
        let how = if outside { How::Existing } else { How::Finish };
        drop(open_how(&d, how).expect("open"));
        drop(open_how(&d, How::Existing).expect("no offer"));
    }
}

/// LIB-048: no rebuild while the library is open, also when the open database was deleted: SQLite deletes the `-wal`
/// at the name of the old one when it closes. A second open is refused while a rebuild runs. Controls: after the
/// close, the rebuild runs, and after its end a second open succeeds.
#[test]
fn a_rebuild_needs_the_library_alone() {
    use vernicia_core::db::Kind;
    let d = dirs("rebuild-alone");
    put(&d.lib, "2024/05/01/a.jpg", &photo(Some(MAY_1), "a"));
    let old = open(&d);
    old.library_id().unwrap();
    let dir = d.lib.join(".vernicia");
    fs::remove_file(dir.join("vernicia.db")).unwrap();
    let before = originals(&dir);
    let busy = |how| open_how(&d, how).err().expect("busy").kind;
    assert_eq!(busy(How::Rebuild), Kind::Busy);
    assert_eq!(originals(&dir), before, "a refused rebuild changes nothing");
    drop(old);
    let db = open_how(&d, How::Rebuild).expect("the control");
    assert_eq!(busy(How::Rebuild), Kind::Busy);
    assert_eq!(busy(How::Existing), Kind::Busy);
    run(&db, request(&d.lib, Mode::Adopt));
    let second = open_how(&d, How::Existing).expect("the rebuild ended");
    assert_eq!(count(&second, "SELECT count(*) FROM item"), 1);
}

/// LIB-048: a rebuild never makes a library where none was: the folder went away after the offer, or `.vernicia` did.
/// A trash that is not a folder stops it before the first change. `How::Rebuild` on a good library opens it. A number in
/// the trash that is too high for an item id stops it before the first change.
#[test]
fn a_rebuild_makes_no_library_in_another_folder() {
    use vernicia_core::db::Kind;
    let d = dirs("rebuild-none");
    let kind = || open_how(&d, How::Rebuild).err().map(|e| e.kind);
    assert_eq!(kind(), Some(Kind::NoLibrary));
    assert_eq!(fs::read_dir(&d.lib).unwrap().count(), 0);
    fs::remove_dir(&d.lib).unwrap();
    assert_eq!(kind(), Some(Kind::NoLibrary));
    assert!(!d.lib.exists());
    let dir = d.lib.join(".vernicia");
    fs::create_dir_all(&dir).unwrap();
    std::os::unix::fs::symlink(&d.src, dir.join("trash")).unwrap();
    assert_eq!(kind(), Some(Kind::Unsafe));
    assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
    fs::remove_file(dir.join("trash")).unwrap();
    for name in ["x", "-5", "41", "007"] {
        fs::create_dir_all(dir.join("trash").join(name)).unwrap();
    }
    for name in [
        "4503599627370497",
        "9223372036854775807",
        "99999999999999999999999",
    ] {
        let high = dir.join("trash").join(name);
        fs::create_dir(&high).unwrap();
        let e = open_how(&d, How::Rebuild).err().expect("a high number");
        assert_eq!(e.kind, Kind::TrashId);
        assert!(e.text.contains(name), "{e}");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no change");
        fs::remove_dir(high).unwrap();
    }
    put(&d.lib, "2024/05/01/a.jpg", &photo(Some(MAY_1), "a"));
    let db = open_how(&d, How::Rebuild).unwrap();
    run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(count(&db, "SELECT id FROM item"), 42);
    drop(db);
    assert!(!dir.join("rebuild").exists() && !dir.join("old-1").exists());
    let db = open_how(&d, How::Rebuild).expect("a good library");
    assert!(!db.rebuilding());
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 1);
    drop(open(&d));
}

/// The child of the crash tests of the rebuild and of a new library in a dated folder. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn rebuild_child() {
    let Some(root) = std::env::var_os("VERNICIA_REBUILD_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    let d = Dirs {
        lib: root.join("lib"),
        src: root.join("src"),
        state: root.join("state"),
        root,
    };
    let how = match d.lib.join(".vernicia").exists() {
        true => How::Rebuild,
        false => How::New,
    };
    let db = open_how(&d, how).unwrap();
    db.library_id().unwrap();
    trash::refresh(&db, &Desk::none()).unwrap();
    import::recover(&db, &Fake::default()).unwrap();
    run(&db, request(&d.lib, Mode::Adopt));
}

/// Runs `rebuild_child` on the folders of `d`, with a kill at the failpoint `point`.
#[cfg(feature = "it")]
fn crash_in_a_rebuild(d: &Dirs, point: Option<&str>) {
    use std::os::unix::process::ExitStatusExt;
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args([
        "--exact",
        "rebuild_child",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("VERNICIA_REBUILD_CHILD", &d.root)
    .env_remove(vernicia_failpoint::ENV);
    if let Some(p) = point {
        cmd.env(vernicia_failpoint::ENV, p);
    }
    let out = cmd.output().unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    match point {
        None => assert!(out.status.success(), "{:?} {stderr}", out.status),
        Some(p) => {
            assert_eq!(out.status.signal(), Some(6), "{p}: {stderr}");
            let line = format!("failpoint {p}: abort");
            assert!(stderr.contains(&line), "{stderr}");
        }
    }
}

/// The failpoints of a rebuild from the new database file on, and whether the library is complete after each one.
#[cfg(feature = "it")]
const REBUILD_POINTS: [(Option<&str>, bool); 11] = [
    (None, true),
    (Some("rebuild-after-mark"), false),
    (Some("rebuild-after-file"), false),
    (Some("db-after-migration"), false),
    (Some("rebuild-after-migration"), false),
    (Some("rebuild-after-ids"), false),
    (Some("import-after-planned"), false),
    (Some("import-after-recorded"), false),
    (Some("import-before-bursts"), false),
    (Some("rebuild-before-end"), false),
    (Some("rebuild-after-end"), true),
];

/// LIB-048: a kill at each step of the rebuild of a lost and of a damaged database. The next open gives the offer
/// again, or the library is complete. It never opens a library with a part of the files, and never an empty one. After
/// a second rebuild, the library is complete, and each old file has its bytes: the damaged database is next to its
/// `-wal`. Control: the child with no failpoint ends the rebuild.
#[cfg(feature = "it")]
#[test]
fn a_crash_in_the_rebuild_gives_the_offer_again() {
    use vernicia_core::db::Kind;
    let moves = ["rebuild-after-move", "rebuild-after-moves"].map(|p| (Some(p), false));
    let first = (Some("rebuild-after-database"), false);
    for damaged in [false, true] {
        let points = REBUILD_POINTS.into_iter().chain(moves);
        for (point, complete) in points.chain(damaged.then_some(first)) {
            let name = format!("rebuild-crash-{damaged}-{}", point.unwrap_or("none"));
            let (d, files) = match damaged {
                true => damaged_library(&name, |b| b.fill(0xff)),
                false => (lost_library(&name).0, Default::default()),
            };
            let (photos, old) = (originals(&d.lib), old_files(&d));
            crash_in_a_rebuild(&d, point);
            for how in [How::New, How::Existing] {
                let got = open_how(&d, how).err().map(|e| e.kind);
                let want = match point {
                    _ if complete => None,
                    Some("rebuild-after-mark") if damaged => Some(Kind::Corrupt),
                    _ => Some(Kind::Lost),
                };
                assert_eq!(got, want, "{damaged} {point:?} {how:?}");
            }
            if !complete {
                let db = open_how(&d, How::Rebuild).expect("the second rebuild");
                import::recover(&db, &Fake::default()).unwrap();
                let r = run(&db, request(&d.lib, Mode::Adopt));
                assert_eq!(r.stopped, None);
                assert!(!db.rebuilding(), "{point:?}");
            }
            check_rebuilt(&d, &old, &photos);
            if damaged {
                let aside = d.lib.join(".vernicia/old-1");
                assert_eq!(database_files(&aside, "vernicia.db"), files, "{point:?}");
            }
        }
    }
}

/// IMP-050: a kill at each step of the first open of a dated folder and of its adopt. No file changes. The next open
/// gives the offer to go on, or the library is complete: never a library with a part of the files and no word. Control:
/// the child with no failpoint ends the adopt.
#[cfg(feature = "it")]
#[test]
fn a_crash_in_the_first_adopt_gives_the_offer() {
    use vernicia_core::db::Kind;
    for (point, complete) in REBUILD_POINTS {
        let d = dated_folder(&format!("first-crash-{}", point.unwrap_or("none")));
        let photos = originals(&d.lib);
        crash_in_a_rebuild(&d, point);
        assert_eq!(originals(&d.lib), photos, "{point:?}");
        for how in [How::New, How::Existing] {
            let got = open_how(&d, how).err().map(|e| e.kind);
            assert_eq!(got, (!complete).then_some(Kind::Lost), "{point:?} {how:?}");
        }
        if !complete {
            let db = open_how(&d, How::Rebuild).expect("go on");
            assert!(!run(&db, request(&d.lib, Mode::Adopt)).rebuild_open);
        }
        let db = open(&d);
        assert_eq!(count(&db, "SELECT count(*) FROM file"), 71, "{point:?}");
        assert_eq!(originals(&d.lib), photos, "{point:?}");
    }
}

/// The child of `library_by_bind_mount_is_refused`: it runs in its own user and mount namespace. `<root>/alt` is a
/// bind mount of the library, `<root>/src/inner` another one, and `<root>/whole` a bind mount of `<root>`. Does
/// nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn bind_mount_child() {
    let Some(root) = std::env::var_os(CHILD) else {
        return;
    };
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).unwrap();
    let root = PathBuf::from(root);
    let d = Dirs {
        lib: root.join("lib"),
        src: root.join("src"),
        state: root.join("state"),
        root,
    };
    let id = |p: &Path| {
        let m = fs::metadata(p).unwrap();
        (m.dev(), m.ino())
    };
    // The control: the bind mounts are there.
    assert_eq!(id(&d.root.join("alt")), id(&d.lib));
    assert_eq!(id(&d.src.join("inner")), id(&d.lib));
    assert_eq!(id(&d.root.join("whole")), id(&d.root));
    let db = open(&d);
    let before = library_files(&d.lib);
    for (src, mode) in [
        (d.root.join("alt"), Mode::Move),
        (d.root.join("alt/misc"), Mode::Move),
        (d.root.join("alt/.vernicia"), Mode::Adopt),
        (d.root.join("whole"), Mode::Move),
    ] {
        let r = run(&db, request(&src, mode));
        assert!(r.stopped.is_some(), "{src:?} {mode:?}: {r:#?}");
        assert!(r.entries.is_empty() && r.not_done.is_empty(), "{r:#?}");
    }
    assert_eq!(library_files(&d.lib), before);
    // The walk skips the library below the source: only `new.jpg` is imported.
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.stopped, None, "{r:#?}");
    assert_eq!(
        r.outcome("inner"),
        Some(&Outcome::Skipped(Skip::LibraryFolder))
    );
    assert_eq!(r.counts().imported, 1, "{r:#?}");
    assert!(d.lib.join("misc/x.jpg").exists());
    assert!(!d.src.join("new.jpg").exists());
    println!("bind mount child: ok");
}

/// IT-IMP-002, B7: the library at another path through a bind mount, in a private user and mount namespace
/// (`unshare -r -m`). Copy and move refuse the library, a folder in it and a folder that holds it, also by the other
/// path. The walk of a source with the library mounted in it skips that folder. Each file of the library stays.
/// The control: the child checks that each bind mount has the device and inode of its target.
#[cfg(feature = "it")]
#[test]
fn library_by_bind_mount_is_refused() {
    use std::process::Command;
    if no_unshare() {
        return;
    }
    let d = dirs("bind-mount");
    put(&d.lib, "misc/x.jpg", &photo(Some(MAY_1), "x"));
    put(&d.src, "new.jpg", &photo(Some(MAY_1), "new"));
    for p in [
        d.root.join("alt"),
        d.src.join("inner"),
        d.root.join("whole"),
    ] {
        fs::create_dir(p).unwrap();
    }
    let out = Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", "mount --bind \"$1/lib\" \"$1/alt\" && mount --bind \"$1/lib\" \"$1/src/inner\" && mount --bind \"$1\" \"$1/whole\" && exec \"$2\" --exact bind_mount_child --nocapture --test-threads=1", "sh"])
        .arg(&d.root)
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, &d.root)
        .env_remove(vernicia_failpoint::ENV)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.contains("bind mount child: ok"), "{stdout}");
    assert!(d.lib.join("misc/x.jpg").exists());
}

/// The child of `full_inodes_stop_at_the_day_folder`: a tmpfs of 64 inodes at `<root>/lib`. It uses each inode but
/// one, so the temp file gets the last one and the day folder gets none. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn full_inodes_child() {
    use std::os::unix::fs::DirBuilderExt;
    let Some(root) = std::env::var_os(CHILD) else {
        return;
    };
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).unwrap();
    let root = PathBuf::from(root);
    let d = Dirs {
        lib: root.join("lib"),
        src: root.join("src"),
        state: root.join("state"),
        root,
    };
    assert_ne!(
        fs::metadata(&d.lib).unwrap().dev(),
        fs::metadata(&d.src).unwrap().dev(),
        "two file systems"
    );
    let db = open(&d);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(d.lib.join(".vernicia/tmp"))
        .unwrap();
    let fill = d.lib.join(".vernicia/fill");
    fs::create_dir(&fill).unwrap();
    let mut n = 0;
    loop {
        match fs::File::create_new(fill.join(n.to_string())) {
            Ok(_) => n += 1,
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::NOSPC.raw_os_error()) => break,
            Err(e) => panic!("{e}"),
        }
    }
    assert!(n > 0, "the tmpfs has free inodes");
    fs::remove_file(fill.join((n - 1).to_string())).unwrap();
    let sources = library_files(&d.src);
    let r = run(&db, request(&d.src, Mode::Move));
    println!("report: {r:?}");
    assert!(
        r.stopped.as_deref().is_some_and(|s| s.contains("full")),
        "the import stops: {r:#?}"
    );
    assert_eq!(r.not_done, [PathBuf::from("a.jpg")]);
    assert!(r.entries.is_empty());
    assert!(d.src.join("a.jpg").exists());
    check_library(&db, &d.lib);
    check_hashes(&d, &db, &sources, &BTreeMap::new());
    println!("full inodes child: ok");
}

/// IT-IMP-012: the library file system has no free inode for the day folder. The import stops with a reason, the
/// source stays, and no temp file stays. The control: the child checks that the two folders are on two file systems
/// and that the tmpfs had a free inode before it was filled.
#[cfg(feature = "it")]
#[test]
fn full_inodes_stop_at_the_day_folder() {
    use std::process::Command;
    if no_unshare() {
        return;
    }
    let d = dirs("full-inodes");
    put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
    let out = Command::new("unshare")
        .args(["-r", "-m", "sh", "-c", "mount -t tmpfs -o size=8m,nr_inodes=64 tmpfs \"$1\" && exec \"$2\" --exact full_inodes_child --nocapture --test-threads=1", "sh"])
        .arg(&d.lib)
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, &d.root)
        .env_remove(vernicia_failpoint::ENV)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.contains("full inodes child: ok"), "{stdout}");
}

/// A photo for the fake media with the perceptual hash `ph`.
fn photo_ph(ts: Option<i64>, tag: &str, ph: u64) -> Vec<u8> {
    photo(ts, &format!("{tag} ph={ph:x}"))
}

/// Deletes the item `item` and its file, as *Empty trash* does.
fn empty_trash(db: &Db, lib: &Path, item: i64, rel: &str) {
    db.writer()
        .call(move |c| c.execute("DELETE FROM item WHERE id = ?1", [item]))
        .recv()
        .unwrap()
        .unwrap();
    fs::remove_file(lib.join(rel)).unwrap();
}

/// IT-LIB-015, IT-LIB-017, IT-IMP-040: the acceptance of LIB-017 with the fake perceptual hash, in move mode. The
/// library holds A, U with no capture time, N with no perceptual hash, and the deleted B. File 1 has the bytes of A
/// (LIB-014), file 2 other bytes with the capture second of A and a near hash (LIB-015), file 3 the bytes of B
/// (LIB-016), file 4 no capture time and a hash near A. Files 1, 2 and 3 stay at the source; file 4 is imported and
/// a possible duplicate of A. File 6 has a capture time and a hash near U: imported, a possible duplicate of U. Of two
/// near files of one import with one capture second, the second is a near duplicate of the first. *Import anyway*
/// imports file 2. The controls: file 5 has the capture second of A and a far hash, and is imported and not listed.
#[test]
fn perceptual_duplicates() {
    let d = dirs("phash");
    let db = open(&d);
    let a = photo_ph(Some(MAY_1), "A", 0);
    let b = photo_ph(Some(MAY_1 + 60), "B", 0x0f0f);
    put(&d.root, "first/a.jpg", &a);
    put(&d.root, "first/b.jpg", &b);
    put(&d.root, "first/u.jpg", &photo_ph(None, "U", 0xff00 << 48));
    put(&d.root, "first/n.jpg", &photo(Some(MAY_1 + 120), "N"));
    let first = run(&db, request(d.root.join("first"), Mode::Copy));
    let (ia, iu) = (item_of(&first, "a.jpg"), item_of(&first, "u.jpg"));
    empty_trash(&db, &d.lib, item_of(&first, "b.jpg"), "2024/05/01/b.jpg");
    let files = [
        ("1.jpg", a.clone()),
        ("2.jpg", photo_ph(Some(MAY_1), "A-recompressed", 0b111)),
        ("3.jpg", b.clone()),
        ("4.jpg", photo_ph(None, "A-no-date", 0b1)),
        ("5.jpg", photo_ph(Some(MAY_1), "control", 0xffff_ffff << 32)),
        (
            "6.jpg",
            photo_ph(Some(MAY_1 + 300), "near-U", (0xff00 << 48) | 1),
        ),
        (
            "p1.jpg",
            photo_ph(Some(MAY_1 + 600), "pair-1", 0x0fff_ffff << 32),
        ),
        (
            "p2.jpg",
            photo_ph(Some(MAY_1 + 600), "pair-2", (0x0fff_ffff << 32) | 3),
        ),
    ];
    for (rel, bytes) in &files {
        put(&d.src, rel, bytes);
    }
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.stopped, None, "{r:#?}");
    check_counts(&r, 8);
    let p1 = item_of(&r, "p1.jpg");
    for (rel, want) in [
        ("1.jpg", Outcome::Duplicate { item: Some(ia) }),
        ("2.jpg", Outcome::NearDuplicate { item: ia }),
        ("3.jpg", Outcome::DeletedBefore),
        ("p2.jpg", Outcome::NearDuplicate { item: p1 }),
    ] {
        assert_eq!(r.outcome(rel), Some(&want), "{rel}: {r:#?}");
    }
    for rel in ["4.jpg", "5.jpg", "6.jpg"] {
        item_of(&r, rel);
    }
    let mut possible = r.possible.clone();
    possible.sort();
    assert_eq!(
        possible,
        [(PathBuf::from("4.jpg"), ia), (PathBuf::from("6.jpg"), iu)]
    );
    assert_eq!(r.counts().possible, 2);
    assert!(
        r.notes
            .iter()
            .any(|n| n.starts_with("One photo of the library was not compared yet.")),
        "{:?}",
        r.notes
    );
    // LIB-017: each skipped file stays at the source with its bytes. The imported files are moved.
    for (rel, bytes) in &files {
        let kept = ["1.jpg", "2.jpg", "3.jpg", "p2.jpg"].contains(rel);
        let at_source = fs::read(d.src.join(rel)).ok();
        assert_eq!(at_source.is_some(), kept, "{rel}");
        if kept {
            assert_eq!(at_source.as_deref(), Some(&bytes[..]), "{rel}");
        }
    }
    let ph: i64 = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT f.phash FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1",
            [item_of(&r, "4.jpg")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ph, 1, "the file row keeps the perceptual hash");
    check_library(&db, &d.lib);
    let anyway = run(
        &db,
        Request::import_anyway(&d.src, import::folder_id(&d.src), Mode::Copy, "2.jpg"),
    );
    assert_eq!(anyway.entries.len(), 1, "{anyway:#?}");
    item_of(&anyway, "2.jpg");
    check_library(&db, &d.lib);
}

/// IT-IMP-017, B7: each sidecar goes next to its file, with its bytes: `X.jpg.xmp` of `X.jpg`, `X_modified.jpg.xmp`
/// of the version `X_modified.jpg`, and `Y.xmp` of `Y.jpg`. A file whose first name is taken gets a number, and its
/// sidecar the same name. The move deletes each source. The orphan `Z.xmp` and a sidecar over the size cap stay at
/// the source and are in the report, and no item has them. The control: `big.jpg` of the large sidecar is imported.
#[test]
fn sidecars_stay_with_their_file() {
    let d = dirs("sidecars");
    let db = open(&d);
    put(&d.root, "first/c.jpg", &photo(Some(MAY_1), "old-c"));
    run(&db, request(d.root.join("first"), Mode::Copy));
    let side = |t: &str| format!("<x:xmpmeta>{t}</x:xmpmeta>\n").into_bytes();
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("X.jpg", photo(Some(MAY_1), "X")),
        ("X.jpg.xmp", side("X")),
        ("X_modified.jpg", photo(Some(MAY_1), "Xm")),
        ("X_modified.jpg.xmp", side("Xm")),
        ("Y.jpg", photo(Some(MAY_1), "Y")),
        ("Y.xmp", side("Y")),
        ("Z.xmp", side("Z")),
        ("c.jpg", photo(Some(MAY_1), "c")),
        ("c.jpg.xmp", side("c")),
        ("big.jpg", photo(Some(MAY_1), "big")),
    ];
    for (rel, bytes) in &files {
        put(&d.src, rel, bytes);
    }
    fs::File::create(d.src.join("big.jpg.xmp"))
        .unwrap()
        .set_len(import::SIDECAR_MAX + 1)
        .unwrap();
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.stopped, None, "{r:#?}");
    check_counts(&r, 7);
    assert_eq!(r.outcome("Z.xmp"), Some(&Outcome::Skipped(Skip::Sidecar)));
    assert_eq!(
        r.outcome("big.jpg.xmp"),
        Some(&Outcome::Skipped(Skip::LargeSidecar))
    );
    let entry = r.entries.iter().find(|e| e.path == Path::new("X.jpg"));
    assert_eq!(
        entry.map(|e| e.sidecars.clone()),
        Some(vec![PathBuf::from("X.jpg.xmp")])
    );
    item_of(&r, "big.jpg");
    let lib = library_files(&d.lib);
    for (src, at) in [
        ("X.jpg", "X.jpg"),
        ("X.jpg.xmp", "X.jpg.xmp"),
        ("X_modified.jpg.xmp", "X_modified.jpg.xmp"),
        ("Y.xmp", "Y.xmp"),
        ("c.jpg", "c-1.jpg"),
        ("c.jpg.xmp", "c-1.jpg.xmp"),
    ] {
        let bytes = &files.iter().find(|f| f.0 == src).unwrap().1;
        assert_eq!(
            lib.get(format!("2024/05/01/{at}").as_bytes()),
            Some(&sha(bytes)),
            "{src}"
        );
        assert!(!d.src.join(src).exists(), "{src} is moved");
    }
    for kept in ["Z.xmp", "big.jpg.xmp"] {
        assert!(d.src.join(kept).exists(), "{kept} stays");
    }
    let owner: Vec<u8> = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT f.rel_path FROM sidecar s JOIN file f ON f.id = s.file_id \
             WHERE s.rel_path = CAST('2024/05/01/Y.xmp' AS BLOB)",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(owner, b"2024/05/01/Y.jpg");
    assert_eq!(count(&db, "SELECT count(*) FROM sidecar"), 4);
    // The old c, X with its version, Y, c and big. No item for a sidecar.
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 5);
    check_library(&db, &d.lib);
}

/// IT-IMP-018, IT-IMP-019: `X.jpg`, `X_modified.jpg`, `darktable_exported/X_modified.png` and
/// `darktable_exported/X_modified_01.png` give one item with four versions, and `X.jpg` is the original and the
/// current version. Each file keeps its bytes. The versions have the capture second and the hash of `X`, and LIB-015
/// does not skip them. `S_dng_shotwell_modified.jpg` is a version of the original `S_dng_shotwell.jpg`. An export with
/// no original is its own item and is in the report. A later export of `X` joins the stack of the library item.
/// The controls: `x (1).jpg` and `x (2).jpg` are two items.
#[test]
fn versions_join_the_stack() {
    let d = dirs("versions");
    let db = open(&d);
    let files: Vec<(&str, Vec<u8>)> = vec![
        ("day/X.jpg", photo_ph(Some(MAY_1), "X", 0)),
        ("day/X_modified.jpg", photo_ph(Some(MAY_1), "Xm", 0)),
        (
            "day/darktable_exported/X_modified.png",
            photo_ph(Some(MAY_1), "E1", 0),
        ),
        (
            "day/darktable_exported/X_modified_01.png",
            photo_ph(Some(MAY_1), "E2", 0),
        ),
        ("day/darktable_exported/Q.png", photo(Some(MAY_1), "Q")),
        ("day/S_dng_shotwell.jpg", photo(Some(MAY_1), "S")),
        ("day/S_dng_shotwell_modified.jpg", photo(Some(MAY_1), "Sm")),
        ("day/x (1).jpg", photo(Some(MAY_1), "x1")),
        ("day/x (2).jpg", photo(Some(MAY_1), "x2")),
    ];
    for (rel, bytes) in &files {
        put(&d.src, rel, bytes);
    }
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.stopped, None, "{r:#?}");
    check_counts(&r, 9);
    let ix = item_of(&r, "day/X.jpg");
    for v in &files[1..4] {
        assert_eq!(item_of(&r, v.0), ix, "{}", v.0);
    }
    let stack = |item: i64| -> Vec<(i64, Vec<u8>, Vec<u8>)> {
        let c = db.reader().unwrap();
        let mut s = c
            .prepare(
                "SELECT v.seq, f.rel_path, f.sha256 FROM version v JOIN file f ON f.id = v.file_id \
                 WHERE v.item_id = ?1 ORDER BY v.seq",
            )
            .unwrap();
        s.query_map([item], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    let want: Vec<(i64, Vec<u8>, Vec<u8>)> = [
        "2024/05/01/X.jpg",
        "2024/05/01/X_modified.jpg",
        "2024/05/01/darktable_exported/X_modified.png",
        "2024/05/01/darktable_exported/X_modified_01.png",
    ]
    .iter()
    .zip(&files)
    .enumerate()
    .map(|(i, (p, f))| (i as i64, p.as_bytes().to_vec(), sha(&f.1)))
    .collect();
    assert_eq!(stack(ix), want);
    let current: i64 = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT v.seq FROM item i JOIN version v ON v.id = i.current_version_id WHERE i.id = ?1",
            [ix],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(current, 0, "the original stays the current version");
    assert_ne!(item_of(&r, "day/darktable_exported/Q.png"), ix);
    assert!(
        r.notes.iter().any(|n| n.starts_with(
            "day/darktable_exported/Q.png: an edited version or an export with no original"
        )),
        "{:?}",
        r.notes
    );
    assert_eq!(
        item_of(&r, "day/S_dng_shotwell_modified.jpg"),
        item_of(&r, "day/S_dng_shotwell.jpg")
    );
    assert_ne!(item_of(&r, "day/x (1).jpg"), item_of(&r, "day/x (2).jpg"));
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 5);
    check_library(&db, &d.lib);
    // `X.jpg` is a duplicate now: the new export goes into the stack of its item.
    let e3 = photo(Some(MAY_1), "E3");
    put(&d.src, "day/darktable_exported/X_02.png", &e3);
    let again = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(item_of(&again, "day/darktable_exported/X_02.png"), ix);
    assert_eq!(
        stack(ix).last(),
        Some(&(
            4,
            b"2024/05/01/darktable_exported/X_02.png".to_vec(),
            sha(&e3)
        ))
    );
    check_library(&db, &d.lib);
}

/// The build sandbox of the Flatpak allows no `unshare`. Only there a test with private mounts skips: an `unshare`
/// failure on another system stays a failure.
#[cfg(feature = "it")]
fn no_unshare() -> bool {
    let skip = Path::new("/.flatpak-info").exists();
    if skip {
        eprintln!("SKIP: a test with private mounts: no unshare in the Flatpak build sandbox");
    }
    skip
}

/// Runs this test binary as the child `name` in a new user and mount namespace (`unshare -r -m`). `mounts` is the
/// shell text of the mounts; `$1` is `root`. `env` goes to the child. Gives the stdout.
#[cfg(feature = "it")]
fn ns_child(root: &Path, mounts: &str, name: &str, env: &[(&str, &str)]) -> String {
    use std::process::Command;
    let script = format!("{mounts} && exec \"$2\" --exact {name} --nocapture --test-threads=1");
    let mut cmd = Command::new("unshare");
    cmd.args(["-r", "-m", "sh", "-c", &script, "sh"])
        .arg(root)
        .arg(std::env::current_exe().unwrap())
        .env(CHILD, root)
        .env_remove(vernicia_failpoint::ENV)
        .env_remove("VERNICIA_IT_LINK_ERRNO");
    for (k, v) in env {
        cmd.env(k, v);
    }
    let out = cmd.output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    stdout
}

/// The folders of a child test, from the environment. `None` in a normal run.
#[cfg(feature = "it")]
fn child_dirs() -> Option<Dirs> {
    let root = PathBuf::from(std::env::var_os(CHILD)?);
    rustix::process::set_dumpable_behavior(rustix::process::DumpableBehavior::NotDumpable).unwrap();
    Some(Dirs {
        lib: root.join("lib"),
        src: root.join("src"),
        state: root.join("state"),
        root,
    })
}

/// The child of `no_hard_links_falls_back_to_rename`: a tmpfs at `<root>/lib`, and `VERNICIA_IT_LINK_ERRNO` makes
/// each `linkat` of the import fail with that error. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn no_links_child() {
    let Some(d) = child_dirs() else {
        return;
    };
    let errno = std::env::var("VERNICIA_IT_LINK_ERRNO").unwrap();
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Move));
    println!("report: {r:?}");
    check_counts(&r, 2);
    if errno == "18" {
        // The control: EXDEV is no sign of a file system with no hard links. The seam is reached and each file fails.
        for rel in ["a.jpg", "b.jpg"] {
            assert!(
                matches!(r.outcome(rel), Some(Outcome::Failed(why)) if why.starts_with("the final name")),
                "{rel}: {r:#?}"
            );
            assert!(d.src.join(rel).exists());
        }
        assert!(d.src.join("a.jpg.xmp").exists());
        assert!(library_files(&d.lib).is_empty());
    } else {
        for rel in ["a.jpg", "b.jpg"] {
            item_of(&r, rel);
            assert!(!d.src.join(rel).exists(), "{rel} is moved");
        }
        assert!(!d.src.join("a.jpg.xmp").exists());
        for rel in [
            "2024/05/01/a.jpg",
            "2024/05/01/a.jpg.xmp",
            "2024/05/01/b.jpg",
        ] {
            let m = fs::symlink_metadata(d.lib.join(rel)).unwrap();
            assert_eq!(m.nlink(), 1, "{rel}: a rename, not a link");
        }
    }
    check_library(&db, &d.lib);
    println!("no links child: ok");
}

/// IT-IMP-010, B7: a library file system with no hard links (exFAT, FAT). `linkat` fails with EPERM or EOPNOTSUPP,
/// and the import renames each checked temp file with RENAME_NOREPLACE. The move deletes each source, the sidecar goes
/// with its file, and no temp file stays. A user namespace cannot mount vfat or exfat, so the library is a tmpfs and
/// the seam `VERNICIA_IT_LINK_ERRNO` of the `it` build gives the error. The control: EXDEV fails each file, and each
/// source stays.
#[cfg(feature = "it")]
#[test]
fn no_hard_links_falls_back_to_rename() {
    if no_unshare() {
        return;
    }
    for errno in ["18", "1", "95"] {
        let d = dirs(&format!("no-links-{errno}"));
        put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
        put(&d.src, "a.jpg.xmp", b"<x:xmpmeta/>\n");
        put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
        let out = ns_child(
            &d.root,
            "mount -t tmpfs -o size=8m tmpfs \"$1/lib\"",
            "no_links_child",
            &[("VERNICIA_IT_LINK_ERRNO", errno)],
        );
        assert!(out.contains("no links child: ok"), "{errno}: {out}");
    }
}

/// IT-IMP-011: a crash after the rename of the first file on a file system with no hard links. The temp name is gone
/// and the final name is there with one name. The recovery checks its sha256 and records it, and undoes the other
/// two. The control: before the recovery, the temp file of the first file is gone, so the import renamed it.
#[cfg(feature = "it")]
#[test]
fn crash_after_a_rename() {
    use std::process::Command;
    let d = dirs("crash-rename");
    let files: Vec<(String, Vec<u8>)> = (0..3)
        .map(|i| {
            (
                format!("d{i}/p{i}.jpg"),
                photo(Some(MAY_1 + i), &format!("p{i}")),
            )
        })
        .collect();
    for (rel, b) in &files {
        put(&d.src, rel, b);
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
        .env(CHILD, &d.root)
        .env(vernicia_failpoint::ENV, "import-after-link")
        .env("VERNICIA_IT_LINK_ERRNO", "1")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("failpoint import-after-link: abort"),
        "{stderr}"
    );
    let m = fs::symlink_metadata(d.lib.join("2024/05/01/p0.jpg")).unwrap();
    assert_eq!(m.nlink(), 1);
    let db = open(&d);
    let name = temp_of(&db, &d.src, "d0/p0.jpg");
    assert!(
        !d.lib.join(".vernicia/tmp").join(name).exists(),
        "the temp file is renamed"
    );
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(
        (rec.finished, rec.rolled_back, rec.refused),
        (1, 2, 0),
        "{rec:?}"
    );
    assert_eq!(
        file_rows(&db).get(&b"2024/05/01/p0.jpg"[..]),
        Some(&sha(&files[0].1))
    );
    for (rel, b) in &files {
        assert_eq!(
            fs::read(d.src.join(rel)).unwrap(),
            *b,
            "{rel}: the recovery keeps each source"
        );
    }
    check_library(&db, &d.lib);
}

/// IT-IMP-011, IT-IMP-017: a crash after the link of a file and before the link of its sidecar. The recovery records
/// the file, gives the sidecar its name from the checked temp file and records it, and undoes the other files. The
/// control: the failpoint stops the child (signal 6) before the sidecar has its name.
#[cfg(feature = "it")]
#[test]
fn crash_between_a_file_and_its_sidecar() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    let d = dirs("crash-sidecar");
    let files: Vec<(String, Vec<u8>)> = (0..3)
        .map(|i| {
            (
                format!("d{i}/p{i}.jpg"),
                photo(Some(MAY_1 + i), &format!("p{i}")),
            )
        })
        .collect();
    for (rel, b) in &files {
        put(&d.src, rel, b);
    }
    let side = b"<x:xmpmeta>p0</x:xmpmeta>\n";
    put(&d.src, "d0/p0.jpg.xmp", side);
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "crash_child", "--nocapture", "--test-threads=1"])
        .env(CHILD, &d.root)
        .env(vernicia_failpoint::ENV, "import-after-file-link")
        .env_remove("VERNICIA_IT_LINK_ERRNO")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(6), "{stderr}");
    assert!(d.lib.join("2024/05/01/p0.jpg").exists());
    assert!(!d.lib.join("2024/05/01/p0.jpg.xmp").exists());
    let db = open(&d);
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(
        (rec.finished, rec.rolled_back, rec.refused),
        (2, 2, 0),
        "{rec:?}"
    );
    assert_eq!(
        library_files(&d.lib).get(&b"2024/05/01/p0.jpg.xmp"[..]),
        Some(&sha(side))
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM sidecar WHERE file_id IS NOT NULL"
        ),
        1
    );
    check_library(&db, &d.lib);
}

/// The child of `a_crash_with_sidecars_refuses_no_row`: an import of the source folder in the mode of
/// `VERNICIA_IMPORT_TEST_MODE`. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn sidecar_crash_child() {
    let Some(d) = child_dirs() else { return };
    let mode = match std::env::var("VERNICIA_IMPORT_TEST_MODE").as_deref() {
        Ok("move") => Mode::Move,
        _ => Mode::Copy,
    };
    run(&open(&d), request(&d.src, mode));
}

/// IT-IMP-011, IT-IMP-017: a crash at each step of a file with one and with two sidecars, in copy and in move mode.
/// The recovery finishes the file and each sidecar, or undoes all of them, and refuses no row. The same is true when
/// the recovery itself stops after its first row, again and again. When it finishes rows, each start finishes one
/// more. When it undoes them, they stay at `verified`, so each stop comes after the same first row. No source is lost.
/// A new import then adds each file that is not in the library. The control: each child stops at its failpoint.
#[cfg(feature = "it")]
#[test]
fn a_crash_with_sidecars_refuses_no_row() {
    use std::process::Command;
    // The failpoint, and true when the recovery finishes the file.
    let points = [
        ("import-after-planned", false),
        ("import-after-copy", false),
        ("import-after-flush", false),
        ("import-after-verified", false),
        ("import-after-file-link", true),
        ("import-after-link", true),
        ("import-after-renamed", true),
        ("import-after-recorded", true),
        ("import-after-source-delete", true),
    ];
    let child = |name: &str, env: &str, d: &Dirs, mode: &str, point: &str| {
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name, "--nocapture", "--test-threads=1"])
            .env(env, &d.root)
            .env("VERNICIA_IMPORT_TEST_MODE", mode)
            .env(vernicia_failpoint::ENV, point)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stderr).contains(&format!("failpoint {point}: abort"))
    };
    for (mode, sides, again) in [
        ("copy", 1, false),
        ("copy", 2, true),
        ("move", 1, true),
        ("move", 2, false),
        ("move", 2, true),
    ] {
        for (point, finishes) in points {
            if (mode, point) == ("copy", "import-after-source-delete") {
                continue;
            }
            let what = format!("{mode}, {sides} sidecars, {point}, recovery stops: {again}");
            let d = dirs("crash-sidecars");
            put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
            for name in ["a.jpg.xmp", "a.xmp"].iter().take(sides) {
                put(&d.src, name, name.as_bytes());
            }
            import_old_file(&d, &open(&d));
            let (sources, old) = (library_files(&d.src), library_files(&d.lib));
            assert!(
                child("sidecar_crash_child", CHILD, &d, mode, point),
                "{what}"
            );
            if again {
                let mut stops = 0;
                while stops <= sides
                    && child(
                        "recover_child",
                        "VERNICIA_RECOVER_CHILD",
                        &d,
                        mode,
                        "recovery-after-row",
                    )
                {
                    stops += 1;
                }
                // Only a row at `verified` or `renamed` stops the recovery. A finished row is not read again. An
                // undone row is read again at each start, so there the count is only the limit of this loop.
                let want = match point {
                    "import-after-verified"
                    | "import-after-file-link"
                    | "import-after-link"
                    | "import-after-renamed" => sides + 1,
                    _ => 0,
                };
                assert_eq!(stops, want, "{what}");
            }
            let db = open(&d);
            let rec = import::recover(&db, &Fake::default()).unwrap();
            let (finished, rolled_back) = match (finishes, again) {
                // The last start of the recovery before this one ended the job.
                (_, true) if rec == import::Recovery::default() => (0, 0),
                (true, _) => (sides + 1, 0),
                (false, _) => (0, sides + 1),
            };
            assert_eq!(
                (rec.finished, rec.rolled_back, rec.refused),
                (finished, rolled_back, 0),
                "{what}: {rec:?}"
            );
            assert!(rec.unrecorded.is_empty(), "{what}: {rec:?}");
            check_library(&db, &d.lib);
            check_hashes(&d, &db, &sources, &old);
            let added = library_files(&d.lib).len() - old.len();
            assert_eq!(added, if finishes { sides + 1 } else { 0 }, "{what}");
            let left = library_files(&d.src).len();
            let gone = point == "import-after-source-delete";
            assert_eq!(left, if gone { 0 } else { sides + 1 }, "{what}");
            run(&db, request(&d.src, Mode::Copy));
            assert_eq!(library_files(&d.lib).len() - old.len(), sides + 1, "{what}");
            check_library(&db, &d.lib);
            check_hashes(&d, &db, &sources, &old);
        }
    }
}

/// The child of `library_subfolder_by_bind_mount_is_refused`. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn bind_sub_child() {
    let Some(d) = child_dirs() else {
        return;
    };
    let id = |p: &Path| {
        let m = fs::metadata(p).unwrap();
        (m.dev(), m.ino())
    };
    // The control: the bind mounts are there.
    assert_eq!(id(&d.root.join("m_misc")), id(&d.lib.join("misc")));
    assert_eq!(id(&d.root.join("m_sub")), id(&d.lib.join(".vernicia/sub")));
    assert_eq!(id(&d.src.join("y")), id(&d.lib.join("2024")));
    assert_eq!(
        id(&d.lib.join("2024/05/02")),
        id(&d.lib.join(".vernicia/sub"))
    );
    assert_eq!(id(&d.root.join("libmnt")), id(&d.root.join("data/lib2")));
    let db = open(&d);
    let before = library_files(&d.lib);
    for src in ["m_misc", "m_sub"] {
        for mode in [Mode::Copy, Mode::Move] {
            let r = run(&db, request(d.root.join(src), mode));
            assert!(r.stopped.is_some(), "{src} {mode:?}: {r:#?}");
            assert!(r.entries.is_empty() && r.not_done.is_empty(), "{r:#?}");
        }
    }
    assert_eq!(library_files(&d.lib), before);
    assert!(d.lib.join(".vernicia/sub/b.jpg").exists());
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.stopped, None, "{r:#?}");
    for skipped in ["y", "v"] {
        assert_eq!(
            r.outcome(skipped),
            Some(&Outcome::Skipped(Skip::LibraryFolder)),
            "{r:#?}"
        );
    }
    assert_eq!(r.counts().imported, 1, "{r:#?}");
    assert!(d.lib.join("2024/05/01/r.jpg").exists());
    assert!(d.lib.join(".vernicia/sub/b.jpg").exists());
    // Adopt of a day folder that is a bind mount of a folder in `.vernicia`: no `..` goes into `.vernicia`.
    let r = run(&db, request(d.lib.join("2024/05/02"), Mode::Adopt));
    assert!(r.stopped.is_some(), "{r:#?}");
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM file WHERE rel_path LIKE '2024/05/02/%'"
        ),
        0
    );
    drop(db);
    // A library at a bind mount of `data/lib2`: a move of `data` would delete the files of that library.
    let db2 = Arc::new(Db::open_at(&d.root.join("libmnt"), &d.root.join("state2")).unwrap());
    for mode in [Mode::Copy, Mode::Move] {
        let r = run(&db2, request(d.root.join("data"), mode));
        assert!(r.stopped.is_some(), "{mode:?}: {r:#?}");
    }
    assert!(d.root.join("data/lib2/2024/05/01/l.jpg").exists());
    println!("bind sub child: ok");
}

/// IT-IMP-002, B7: a bind mount of a folder in the library or in `.vernicia` has no `..` into the library, so the
/// check of the device and inode of each folder up from it does not find the library. Copy and move refuse such a
/// source by its place in the file system (mount id and the mount root of `/proc/self/mountinfo`). The walk skips
/// such a mount below the source. Adopt refuses a day folder that is a bind mount of a folder in `.vernicia`. Copy and
/// move refuse a source that holds the library when the library path is a bind mount. Each file of the library stays.
/// The control: the child checks that each bind mount has the device and inode of its target.
#[cfg(feature = "it")]
#[test]
fn library_subfolder_by_bind_mount_is_refused() {
    if no_unshare() {
        return;
    }
    let d = dirs("bind-sub");
    put(&d.lib, "misc/x.jpg", &photo(Some(MAY_1), "x"));
    put(&d.lib, "2024/05/01/r.jpg", &photo(Some(MAY_1), "r"));
    put(&d.src, "new.jpg", &photo(Some(MAY_1), "new"));
    drop(open(&d));
    put(&d.lib, ".vernicia/sub/b.jpg", &photo(Some(MAY_1), "b"));
    put(
        &d.root,
        "data/lib2/2024/05/01/l.jpg",
        &photo(Some(MAY_1), "l"),
    );
    for p in [
        "m_misc",
        "m_sub",
        "src/y",
        "src/v",
        "lib/2024/05/02",
        "libmnt",
    ] {
        fs::create_dir(d.root.join(p)).unwrap();
    }
    let out = ns_child(
        &d.root,
        "mount --bind \"$1/lib/misc\" \"$1/m_misc\" && mount --bind \"$1/lib/.vernicia/sub\" \"$1/m_sub\" && \
         mount --bind \"$1/lib/2024\" \"$1/src/y\" && mount --bind \"$1/lib/.vernicia\" \"$1/src/v\" && \
         mount --bind \"$1/lib/.vernicia/sub\" \"$1/lib/2024/05/02\" && mount --bind \"$1/data/lib2\" \"$1/libmnt\"",
        "bind_sub_child",
        &[],
    );
    assert!(out.contains("bind sub child: ok"), "{out}");
    assert!(d.lib.join("misc/x.jpg").exists());
}

/// The peak resident memory of this process (`VmHWM`), in KiB.
#[cfg(feature = "it")]
fn peak_kib() -> u64 {
    let s = fs::read_to_string("/proc/self/status").unwrap();
    s.lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().trim_end_matches(" kB").trim().parse().ok())
        .unwrap()
}

/// The child of `long_journal_paths_are_not_loaded`. Does nothing in a normal run.
#[cfg(feature = "it")]
#[test]
fn long_paths_child() {
    let Some(d) = child_dirs() else {
        return;
    };
    let db = open(&d);
    let before = peak_kib();
    let rec = import::recover(&db, &Fake::default()).unwrap();
    let grew = peak_kib() - before;
    println!("peak memory grew by {grew} KiB: {rec:?}");
    assert_eq!((rec.refused, rec.finished), (2, 0), "{rec:?}");
    assert!(grew < 32 << 10, "a long path was loaded: {grew} KiB");
    println!("long paths child: ok");
}

/// B7: a journal row with a final path of 64 MiB at `renamed`, and one with a temp path of 64 MiB at `verified`. The
/// recovery checks the length in SQL and refuses each row before it loads the path, so the peak memory of the
/// recovery stays below 32 MiB. The second row is refused, not undone: with no path, it would be undone silently. The
/// child process measures its own peak (`VmHWM`); another test cannot change it.
#[cfg(feature = "it")]
#[test]
fn long_journal_paths_are_not_loaded() {
    let d = dirs("long-paths");
    let db = open(&d);
    db.writer()
        .call(move |c| {
            c.execute(
                "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'move', 0)",
                [],
            )?;
            c.execute(
                "INSERT INTO import_op (job_id, source_path, temp_path, final_path, sha256, step) VALUES \
                 (7, x'2f', NULL, zeroblob(67108864), zeroblob(32), 'renamed'), \
                 (7, x'2f', zeroblob(67108864), NULL, zeroblob(32), 'verified')",
                [],
            )
        })
        .recv()
        .unwrap()
        .unwrap();
    drop(db);
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "long_paths_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, &d.root)
        .env_remove(vernicia_failpoint::ENV)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{:?}\n{stdout}\n{stderr}", out.status);
    assert!(stdout.contains("long paths child: ok"), "{stdout}");
    println!(
        "{}",
        stdout
            .lines()
            .find(|l| l.contains("peak memory"))
            .unwrap_or("")
    );
}

/// IMP-017, B7: another program puts a hard link of an outside file, or a copy of it, at the temp name of a sidecar
/// after its copy. The import checks the sidecar copy through its open descriptor, and its new name is not that inode.
/// The file is recorded, the foreign entry gets no row, and the move keeps the source of the file and of its sidecar.
/// The sidecar row goes back to `planned` before its temp name goes, so the end of the job does not record the copy.
/// The gate: the probe of `w.jpg` holds the batch until the swap. The control: `w.jpg` of the same batch is moved.
#[test]
fn sidecar_temp_swap_keeps_the_sources() {
    for plant in ["hardlink", "copy"] {
        sidecar_temp_swap(plant);
    }
}

fn sidecar_temp_swap(plant: &str) {
    let d = dirs(&format!("sidecar-swap-{plant}"));
    let a = photo(Some(MAY_1), "a");
    let side = b"<x:xmpmeta>a</x:xmpmeta>\n";
    let src = put(&d.src, "a.jpg", &a);
    let src_side = put(&d.src, "a.jpg.xmp", side);
    set_old_time(&src_side);
    put(&d.src, "w.jpg", &photo(Some(MAY_1), "WAIT"));
    // The bytes of the sidecar: only the inode tells the foreign entry from the copy of the import.
    let foreign = put(&d.root, "outside/foreign.xmp", side);
    let db = open(&d);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    let name = temp_of(&db, &d.src, "a.jpg.xmp");
    wait_until("copy of a.jpg.xmp", || {
        temp_complete(&d.lib, &name, side.len() as u64)
    });
    let temp = d.lib.join(".vernicia/tmp").join(&name);
    fs::remove_file(&temp).unwrap();
    match plant {
        "hardlink" => fs::hard_link(&foreign, &temp).unwrap(),
        _ => drop(fs::copy(&foreign, &temp).unwrap()),
    }
    go.send(()).unwrap();
    let r = imp.wait();
    check_counts(&r, 2);
    item_of(&r, "a.jpg");
    assert_eq!(fs::read(&src).unwrap(), a, "the source of the file stays");
    assert_eq!(
        fs::read(&src_side).unwrap(),
        side,
        "the source of the sidecar stays"
    );
    assert!(
        r.notes
            .iter()
            .any(|n| n.starts_with("a.jpg: the sidecar a.jpg.xmp is not in the library")),
        "{:?}",
        r.notes
    );
    item_of(&r, "w.jpg");
    assert!(!d.src.join("w.jpg").exists());
    assert_eq!(count(&db, "SELECT count(*) FROM sidecar"), 0);
    assert_eq!(fs::read(&foreign).unwrap(), side);
    assert_eq!(tmp_entries(&d.lib), 0);
    assert_eq!(count(&db, "SELECT count(*) FROM import_op"), 0);
}

/// The grid query of schema version 2: one item for each burst, its cover.
const GRID: &str = "SELECT id FROM item WHERE trashed_at IS NULL AND hidden = 0 AND burst_frame = 0 \
     ORDER BY capture_ts DESC, id";

fn grid(db: &Db) -> Vec<i64> {
    let r = db.reader().unwrap();
    let mut s = r.prepare(GRID).unwrap();
    s.query_map([], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

/// Each burst set: its cover and its items in id order. The sets in the order of their covers.
fn burst_sets(db: &Db) -> Vec<(i64, Vec<i64>)> {
    let r = db.reader().unwrap();
    let mut s = r
        .prepare("SELECT b.id, b.cover_id, i.id FROM burst b JOIN item i ON i.burst_id = b.id ORDER BY b.id, i.id")
        .unwrap();
    let rows: Vec<(i64, i64, i64)> = s
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let mut out: Vec<(i64, i64, Vec<i64>)> = Vec::new();
    for (b, cover, item) in rows {
        match out.last_mut() {
            Some(last) if last.0 == b => last.2.push(item),
            _ => out.push((b, cover, vec![item])),
        }
    }
    let mut out: Vec<(i64, Vec<i64>)> = out.into_iter().map(|(_, c, i)| (c, i)).collect();
    out.sort();
    out
}

/// IT-LIB-046: a burst of 12 frames with the burst identifier of the camera, a burst of 5 frames by their time
/// alone (milliseconds 200 apart), and two bursts 2 s apart are one set each. The first frame by time is the cover,
/// and the grid shows the covers only. The controls: two files of one second with no milliseconds and no sequence
/// number stay apart, and a frame of another camera at the same time is in no set. A file with a burst identifier that
/// no other file has is a normal item, also when it is of the same camera and 50 ms after a frame of a set.
#[test]
fn bursts_by_tag_and_by_time() {
    let d = dirs("bursts");
    let mut want: Vec<Vec<&str>> = vec![Vec::new(); 4];
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    for i in 0..12 {
        // Frames 1 s apart and in the reverse name order: the tag alone joins them, and the cover is the first by time.
        let name = format!("t{:02}.jpg", 11 - i);
        files.push((name, photo(Some(MAY_1 + i), &format!("t{i} burst=AB12"))));
    }
    for i in 0..5 {
        files.push((
            format!("s{i}.jpg"),
            photo(Some(MAY_1 + 100), &format!("s{i} sub={}", i * 200)),
        ));
    }
    for (p, base) in [("u", 200), ("v", 202)] {
        for i in 0..3 {
            files.push((
                format!("{p}{i}.jpg"),
                photo(Some(MAY_1 + base), &format!("{p}{i} sub={}", i * 300)),
            ));
        }
    }
    files.push(("c0.jpg".into(), photo(Some(MAY_1 + 300), "c0")));
    files.push(("c1.jpg".into(), photo(Some(MAY_1 + 300), "c1")));
    files.push((
        "o0.jpg".into(),
        photo(Some(MAY_1 + 100), "o0 sub=100 cam=Other"),
    ));
    files.push((
        "l0.jpg".into(),
        photo(Some(MAY_1 + 100), "l0 sub=250 burst=LONE"),
    ));
    for (rel, bytes) in &files {
        put(&d.src, rel, bytes);
    }
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.stopped, None, "{r:#?}");
    check_counts(&r, files.len());
    assert_eq!(r.counts().imported, files.len());
    let names: Vec<String> = (0..12).map(|i| format!("t{i:02}.jpg")).collect();
    want[0] = names.iter().map(String::as_str).collect();
    want[1] = vec!["s0.jpg", "s1.jpg", "s2.jpg", "s3.jpg", "s4.jpg"];
    want[2] = vec!["u0.jpg", "u1.jpg", "u2.jpg"];
    want[3] = vec!["v0.jpg", "v1.jpg", "v2.jpg"];
    let mut expect: Vec<(i64, Vec<i64>)> = want
        .iter()
        .map(|g| {
            let mut items: Vec<i64> = g.iter().map(|n| item_of(&r, n)).collect();
            items.sort();
            (0, items)
        })
        .collect();
    // The covers: t11.jpg (the first by time), s0, u0 and v0.
    for (e, cover) in expect
        .iter_mut()
        .zip(["t11.jpg", "s0.jpg", "u0.jpg", "v0.jpg"])
    {
        e.0 = item_of(&r, cover);
    }
    expect.sort();
    assert_eq!(burst_sets(&db), expect);
    let mut shown = grid(&db);
    shown.sort();
    let mut want_grid: Vec<i64> = [
        "t11.jpg", "s0.jpg", "u0.jpg", "v0.jpg", "c0.jpg", "c1.jpg", "o0.jpg", "l0.jpg",
    ]
    .iter()
    .map(|n| item_of(&r, n))
    .collect();
    want_grid.sort();
    assert_eq!(
        shown, want_grid,
        "the grid shows the covers and the other items"
    );
    check_library(&db, &d.lib);
}

/// LIB-046: pictures that somebody took one after another are no burst. The camera tells that they are single shots, or there are
/// only two of them, or half a second is between them. A later import does not join the single shots, and a series that the user
/// split or made stays as it is. The controls: the same times without the word of the camera are a burst, and so are single
/// shots with one burst identifier.
#[test]
fn single_shots_are_no_burst() {
    let d = dirs("single-shots");
    let put_all = |dir: &str, base: i64, name: &str, ms: &[i64], more: &str| {
        for (i, ms) in ms.iter().enumerate() {
            let text = format!("{name}{i} sub={ms} {more}");
            put(
                &d.root,
                format!("{dir}/{name}{i}.jpg"),
                &photo(Some(MAY_1 + base), &text),
            );
        }
    };
    let fast = [0, 100, 200];
    put_all("1", 0, "s", &fast, "single");
    put_all("1", 100, "c", &fast, "");
    put_all("1", 200, "p", &[0, 100], "");
    put_all("1", 300, "g", &[0, 100, 600], "");
    put_all("1", 400, "t", &fast, "burst=T1 single");
    let db = open(&d);
    let r = run(&db, request(d.root.join("1"), Mode::Copy));
    let of = |n: &str| {
        (0..3)
            .map(|i| item_of(&r, &format!("{n}{i}.jpg")))
            .collect::<Vec<_>>()
    };
    let (c, t) = (of("c"), of("t"));
    let pair = [item_of(&r, "p0.jpg"), item_of(&r, "p1.jpg")];
    let set = |items: &[i64]| (items[0], items.to_vec());
    assert_eq!(burst_sets(&db), [set(&c), set(&t)]);

    vernicia_core::series::split(&db, vec![c[0]]).unwrap();
    vernicia_core::series::make(&db, pair.to_vec()).unwrap();
    // One frame near each: with a frame of the user, it would be a burst.
    put_all("2", 200, "u", &[150], "");
    put_all("2", 0, "w", &[150], "");
    put_all("2", 100, "v", &[150], "");
    let r = run(&db, request(d.root.join("2"), Mode::Copy));
    assert_eq!(r.counts().imported, 3, "{r:#?}");
    let mut want = [set(&pair), set(&t)];
    want.sort();
    assert_eq!(burst_sets(&db), want);
    check_library(&db, &d.lib);
}

/// IT-LIB-046: a burst of 5 frames with the files 63 to 67 of an import: the batch of 64 files ends in the burst.
/// The import groups it as one set. The control: the 62 other files, 10 s apart, are in no set.
#[test]
fn burst_over_a_batch_boundary() {
    let d = dirs("burst-batch");
    for i in 0..62 {
        put(
            &d.src,
            format!("a{i:02}.jpg"),
            &photo(Some(MAY_1 + 10 * i), &format!("a{i}")),
        );
    }
    for i in 0..5 {
        put(
            &d.src,
            format!("b{i}.jpg"),
            &photo(Some(MAY_1 + 5_000), &format!("b{i} sub={}", i * 100)),
        );
    }
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 67, "{r:#?}");
    let items: Vec<i64> = (0..5).map(|i| item_of(&r, &format!("b{i}.jpg"))).collect();
    assert_eq!(burst_sets(&db), [(items[0], items.clone())]);
    assert_eq!(grid(&db).len(), 63);
    check_library(&db, &d.lib);
}

/// IT-LIB-015 with LIB-046: a recompressed copy keeps the milliseconds and the sequence number, so it is a near
/// duplicate of the library item. A frame of a burst with other milliseconds or another sequence number, or with
/// the same burst identifier of the camera, is not a duplicate. The control: a file with no frame values and a near
/// hash is a near duplicate, so the hashes are near.
#[test]
fn burst_frames_are_not_duplicates() {
    let d = dirs("burst-dup");
    put(
        &d.root,
        "first/f.jpg",
        &photo_ph(Some(MAY_1), "f sub=200 seq=7", 0),
    );
    put(
        &d.root,
        "first/g.jpg",
        &photo_ph(Some(MAY_1 + 50), "g burst=B1", 0),
    );
    let db = open(&d);
    let first = run(&db, request(d.root.join("first"), Mode::Copy));
    let (f, g) = (item_of(&first, "f.jpg"), item_of(&first, "g.jpg"));
    put(
        &d.src,
        "copy.jpg",
        &photo_ph(Some(MAY_1), "copy sub=200 seq=7", 1),
    );
    put(
        &d.src,
        "next.jpg",
        &photo_ph(Some(MAY_1), "next sub=400 seq=9", 1),
    );
    put(&d.src, "seq.jpg", &photo_ph(Some(MAY_1), "seq seq=8", 1));
    put(
        &d.src,
        "g2.jpg",
        &photo_ph(Some(MAY_1 + 50), "g2 burst=B1", 1),
    );
    put(&d.src, "plain.jpg", &photo_ph(Some(MAY_1 + 50), "plain", 1));
    let r = run(&db, request(&d.src, Mode::Move));
    check_counts(&r, 5);
    assert_eq!(
        r.outcome("copy.jpg"),
        Some(&Outcome::NearDuplicate { item: f })
    );
    assert_eq!(
        r.outcome("plain.jpg"),
        Some(&Outcome::NearDuplicate { item: g })
    );
    for rel in ["next.jpg", "seq.jpg", "g2.jpg"] {
        item_of(&r, rel);
    }
    assert!(d.src.join("copy.jpg").exists() && d.src.join("plain.jpg").exists());
    assert!(r.possible.is_empty(), "{:?}", r.possible);
    check_library(&db, &d.lib);
}

/// IT-LIB-046: a second import of the same card. The frames that are in the library already are duplicates (LIB-014),
/// and the new frames join their set; the cover stays. A first import of one frame makes no set; a later import of
/// more frames of that burst makes one, with the first frame as the cover. The control: a frame 5 s later is in no
/// set.
#[test]
fn partial_reimport_joins_the_set() {
    let d = dirs("burst-again");
    let frame = |i: i64| photo(Some(MAY_1), &format!("f{i} sub={}", i * 150));
    for i in 0..3 {
        put(&d.root, format!("card1/f{i}.jpg"), &frame(i));
    }
    let db = open(&d);
    let r1 = run(&db, request(d.root.join("card1"), Mode::Copy));
    let first: Vec<i64> = (0..3).map(|i| item_of(&r1, &format!("f{i}.jpg"))).collect();
    assert_eq!(burst_sets(&db), [(first[0], first.clone())]);
    for i in 0..5 {
        put(&d.root, format!("card2/f{i}.jpg"), &frame(i));
    }
    put(
        &d.root,
        "card2/late.jpg",
        &photo(Some(MAY_1 + 5), "late sub=0"),
    );
    let r2 = run(&db, request(d.root.join("card2"), Mode::Copy));
    for (i, item) in first.iter().enumerate() {
        assert_eq!(
            r2.outcome(format!("f{i}.jpg")),
            Some(&Outcome::Duplicate { item: Some(*item) })
        );
    }
    let mut all = first.clone();
    all.extend((3..5).map(|i| item_of(&r2, &format!("f{i}.jpg"))));
    assert_eq!(burst_sets(&db), [(first[0], all)]);
    item_of(&r2, "late.jpg");
    // One frame first, then the burst.
    let e = |i: i64| photo(Some(MAY_1 + 900), &format!("e{i} sub={}", i * 100));
    put(&d.root, "card3/e0.jpg", &e(0));
    let r3 = run(&db, request(d.root.join("card3"), Mode::Copy));
    let e0 = item_of(&r3, "e0.jpg");
    assert_eq!(burst_sets(&db).len(), 1);
    for i in 1..3 {
        put(&d.root, format!("card3/e{i}.jpg"), &e(i));
    }
    let r4 = run(&db, request(d.root.join("card3"), Mode::Copy));
    let es = vec![e0, item_of(&r4, "e1.jpg"), item_of(&r4, "e2.jpg")];
    assert_eq!(burst_sets(&db)[1], (e0, es));
    check_library(&db, &d.lib);
}

/// IT-IMP-050, LIB-015: adopt in place never skips a supported file in the library. A near file of the same capture
/// second gets its rows, and the report lists it as a possible duplicate. The control: a copy import of the same
/// bytes skips it as a near duplicate.
#[test]
fn adopt_lists_a_near_file() {
    let d = dirs("adopt-near");
    put(&d.lib, "2024/05/01/a.jpg", &photo_ph(Some(MAY_1), "A", 0));
    put(&d.lib, "2024/05/01/b.jpg", &photo_ph(Some(MAY_1), "B", 1));
    let db = open(&d);
    let r = run(&db, request(&d.lib, Mode::Adopt));
    let a = item_of(&r, "2024/05/01/a.jpg");
    item_of(&r, "2024/05/01/b.jpg");
    assert_eq!(r.possible, [(PathBuf::from("2024/05/01/b.jpg"), a)]);
    assert_eq!(
        file_rows(&db).len(),
        2,
        "each file in the library has its rows"
    );
    put(&d.src, "c.jpg", &photo_ph(Some(MAY_1), "C", 0));
    let copy = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(
        copy.outcome("c.jpg"),
        Some(&Outcome::NearDuplicate { item: a })
    );
}

/// B1, IT-LIB-015: a forged perceptual hash makes `X.jpg` match a library item. The move skips the file as a near
/// duplicate, its source stays, and the report names the item. An edited version follows only an original with the
/// same bytes: `X_modified.jpg` imports as its own photo, with a note, and the stack of the library item does not
/// change. The control: an original with the same bytes as the library item takes the version into its stack.
#[test]
fn forged_phash_skips_only_the_file() {
    let d = dirs("forged-phash");
    let victim = photo_ph(Some(MAY_1), "victim", 0);
    put(&d.root, "first/victim.jpg", &victim);
    let db = open(&d);
    let first = run(&db, request(d.root.join("first"), Mode::Copy));
    let v = item_of(&first, "victim.jpg");
    let x = photo_ph(Some(MAY_1), "X", 1);
    put(&d.src, "X.jpg", &x);
    put(&d.src, "X_modified.jpg", &photo(Some(MAY_1), "Xm"));
    let r = run(&db, request(&d.src, Mode::Move));
    check_counts(&r, 2);
    assert_eq!(
        r.outcome("X.jpg"),
        Some(&Outcome::NearDuplicate { item: v })
    );
    assert_eq!(fs::read(d.src.join("X.jpg")).unwrap(), x);
    assert_ne!(item_of(&r, "X_modified.jpg"), v);
    assert!(
        r.notes.iter().any(|n| n
            == &format!("X_modified.jpg: its original looks like item {v}, but it has other bytes; it imports as its own photo")),
        "{:?}",
        r.notes
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM version WHERE item_id = {v}")
        ),
        1
    );
    put(&d.root, "same/victim.jpg", &victim);
    put(
        &d.root,
        "same/victim_modified.jpg",
        &photo(Some(MAY_1), "Vm"),
    );
    let control = run(&db, request(d.root.join("same"), Mode::Copy));
    assert_eq!(item_of(&control, "victim_modified.jpg"), v);
    check_library(&db, &d.lib);
}

/// IMP-014, IMP-018: the original `X.jpg` is a file at its library name with no rows, so it is a duplicate with no
/// item. Its version imports as its own photo, and the note tells why. The control: the note for an original that no
/// decoder reads.
#[test]
fn version_of_an_original_with_no_item() {
    let d = dirs("version-no-item");
    let x = photo(Some(MAY_1), "X");
    put(&d.lib, "2024/05/01/X.jpg", &x);
    put(&d.src, "X.jpg", &x);
    put(&d.src, "X_modified.jpg", &photo(Some(MAY_1), "Xm"));
    put(&d.src, "B.jpg", b"not a photo\n");
    put(&d.src, "B_modified.jpg", &photo(Some(MAY_1), "Bm"));
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.outcome("X.jpg"), Some(&Outcome::Duplicate { item: None }));
    item_of(&r, "X_modified.jpg");
    assert!(
        r.notes.iter().any(|n| n
            == "X_modified.jpg: its original is a file in the library that has no item; it imports as its own photo"),
        "{:?}",
        r.notes
    );
    assert!(
        r.notes
            .iter()
            .any(|n| n
                == "B_modified.jpg: its original was not imported; it imports as its own photo"),
        "{:?}",
        r.notes
    );
}

/// B7: orphan rows with paths of 16 MiB in `file` and `sidecar`. Each path check of the import is an index search that
/// loads such keys, so the import and the recovery of an open job refuse the library with a clear message. Each file
/// stays, and the journal row stays for a later open. The recovery with no open job gives no error. Control: after
/// the long rows are gone, the recovery finishes the row and the import takes the file.
#[test]
fn long_library_paths_refuse_the_import() {
    let d = dirs("long-library-paths");
    let db = open(&d);
    db.writer()
        .call(|c| {
            for (n, k) in ["2024/05/01/a", "2024/05/01/m", "2024/05/01/z"].iter().enumerate() {
                c.execute(
                    "INSERT INTO sidecar (file_id, rel_path) \
                     VALUES (NULL, CAST(CAST(?1 AS BLOB) || zeroblob(16777216) AS BLOB))",
                    [k],
                )?;
                c.execute(
                    "INSERT INTO file (rel_path, name, size, mtime, sha256, format) \
                     VALUES (CAST(CAST(?1 AS BLOB) || zeroblob(16777216) AS BLOB), 'long', 1, 0, ?2, 'jpeg')",
                    rusqlite::params![k, vec![n as u8; 32]],
                )?;
            }
            Ok::<_, rusqlite::Error>(())
        })
        .recv()
        .unwrap()
        .unwrap();
    drop(db);
    let db = open(&d);
    let want = "a file path longer than 4096 bytes";
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!((rec.finished, rec.refused), (0, 0), "no open job");

    put(&d.src, "new.jpg", &photo(Some(MAY_1), "new"));
    let there = photo(Some(MAY_1), "there");
    put(&d.lib, "2024/05/01/there.jpg", &there);
    for req in [request(&d.src, Mode::Move), request(&d.lib, Mode::Adopt)] {
        let r = run(&db, req);
        assert!(
            r.stopped.as_ref().is_some_and(|e| e.contains(want)),
            "{r:#?}"
        );
        assert_eq!(r.counts().imported, 0);
    }
    assert!(d.src.join("new.jpg").exists());
    assert_eq!(count(&db, "SELECT count(*) FROM import_job"), 0);

    craft_renamed_rows(&db, vec![(b"2024/05/01/there.jpg".to_vec(), sha(&there))]);
    let e = import::recover(&db, &Fake::default()).unwrap_err();
    assert!(e.to_string().contains(want), "{e}");
    assert_eq!(count(&db, "SELECT count(*) FROM import_op"), 1);
    assert!(d.lib.join("2024/05/01/there.jpg").exists());
    // The empty temp path marks a recorded row that an earlier recovery counted. It does not turn the check off.
    let set = |sql: &'static str| {
        db.writer()
            .call(move |c| c.execute_batch(sql))
            .recv()
            .unwrap()
            .unwrap();
    };
    set("UPDATE import_op SET step = 'recorded', temp_path = x''");
    let e = import::recover(&db, &Fake::default()).unwrap_err();
    assert!(e.to_string().contains(want), "marked row: {e}");
    set("UPDATE import_op SET step = 'renamed', temp_path = NULL");

    db.writer()
        .call(|c| c.execute_batch("DELETE FROM sidecar; DELETE FROM file WHERE name = 'long';"))
        .recv()
        .unwrap()
        .unwrap();
    drop(db);
    let db = open(&d);
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!((rec.finished, rec.refused), (1, 0), "control: {rec:?}");
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.counts().imported, 1, "control: {r:#?}");
    check_library(&db, &d.lib);
}

/// IT-IMP-011: the limit of a library path is 4,096 bytes. With a path of 4,097 bytes in `file` or in `sidecar`, the
/// recovery gives the error for the message, changes no file and no row, and the import stays open. Control: a path of
/// 4,096 bytes is no exception, and the recovery finishes the import.
#[test]
fn a_library_path_of_4096_bytes_is_the_limit() {
    let there = photo(Some(MAY_1), "there");
    for (table, len) in [
        ("file", 4_096),
        ("file", 4_097),
        ("sidecar", 4_096),
        ("sidecar", 4_097),
    ] {
        let d = dirs("path-limit");
        let db = open(&d);
        let long = [b"2024/05/01/".as_slice(), &vec![b'a'; len - 11]].concat();
        assert_eq!(long.len(), len);
        let sql = match table {
            "file" => {
                "INSERT INTO file (rel_path, name, size, mtime, sha256, format) \
                 VALUES (?1, 'long', 1, 0, zeroblob(32), 'jpeg')"
            }
            _ => "INSERT INTO sidecar (file_id, rel_path, sha256) VALUES (NULL, ?1, zeroblob(32))",
        };
        db.writer()
            .call(move |c| c.execute(sql, [long]))
            .recv()
            .unwrap()
            .unwrap();
        put(&d.lib, "2024/05/01/there.jpg", &there);
        craft_renamed_rows(&db, vec![(b"2024/05/01/there.jpg".to_vec(), sha(&there))]);
        drop(db);
        let db = open(&d);
        let state = || {
            let journal = "SELECT CAST(id || step AS BLOB), final_path FROM import_op";
            let open_jobs = "SELECT count(*) FROM import_job WHERE ended_ts IS NULL";
            (
                originals(&d.lib),
                library_rows(&db),
                rows_of(&db, journal),
                count(&db, open_jobs),
            )
        };
        let before = state();
        let rec = import::recover(&db, &Fake::default());
        if len > 4_096 {
            let e = rec.unwrap_err().to_string();
            assert!(e.contains(vernicia_core::item::LONG_PATH), "{table}: {e}");
            assert_eq!(state(), before, "{table}: no change");
            assert_eq!(before.3, 1, "{table}: the import is open");
        } else {
            let rec = rec.unwrap_or_else(|e| panic!("{table} {len}: {e}"));
            assert_eq!((rec.finished, rec.refused), (1, 0), "{table}: {rec:?}");
            assert_eq!(state().3, 0, "{table}: the import ended");
        }
    }
}

/// B6: a FIFO in a dropped folder, and a dropped file that another program replaced by a FIFO, do not block the
/// import. An open of a FIFO for a read waits for a writer, so the FIFO comes at three times: before the walk, at the
/// name of a dropped file, and between the walk and the read of the file. The gate: the probe of the first file holds
/// the first batch of 64 files, and `z.jpg` is in the second batch. The FIFO stays. The control: the import gets each
/// photo.
#[test]
fn a_fifo_does_not_block_the_import() {
    let fifo = |p: &Path| {
        let mode = rustix::fs::Mode::from_raw_mode(0o600);
        rustix::fs::mknodat(rustix::fs::CWD, p, rustix::fs::FileType::Fifo, mode, 0).unwrap();
    };
    for when in ["before the walk", "dropped file", "after the walk"] {
        let d = dirs("fifo");
        for i in 0..70 {
            let tag = if i == 0 { "WAIT" } else { "p" };
            let bytes = photo(Some(MAY_1 + i), &format!("{tag} {i}"));
            put(&d.src, format!("p{i:02}.jpg"), &bytes);
        }
        let pipe = put(&d.src, "z.jpg", &photo(Some(MAY_1), "z"));
        let swap = || {
            fs::remove_file(&pipe).unwrap();
            fifo(&pipe);
        };
        let mut req = request(&d.src, Mode::Move);
        let mut photos = 70;
        if when == "dropped file" {
            req.only = Some(vec!["p00.jpg".into(), "z.jpg".into()]);
            photos = 1;
        }
        if when != "after the walk" {
            swap();
        }
        let db = open(&d);
        let (media, reached, go) = gated();
        let imp = import::start(Arc::clone(&db), pool(), media, req, None).unwrap();
        reached.recv_timeout(PATIENCE).unwrap();
        if when == "after the walk" {
            swap();
        }
        go.send(()).unwrap();
        // A thread waits, so an import that blocks fails the test.
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || drop(tx.send(imp.wait())));
        let r = rx
            .recv_timeout(PATIENCE)
            .unwrap_or_else(|_| panic!("{when}: the FIFO blocks the import"));
        assert_eq!(r.stopped, None, "{when}");
        check_counts(&r, photos + 1);
        assert_eq!(r.counts().imported, photos, "{when}: {r:#?}");
        // The walk saw a photo at the name of a late FIFO, so this is a failure of the file.
        let want = match when {
            "after the walk" => Outcome::Failed("not a regular file".into()),
            _ => Outcome::Skipped(Skip::NotRegular),
        };
        assert_eq!(r.outcome("z.jpg"), Some(&want), "{when}");
        assert!(pipe.symlink_metadata().is_ok(), "{when}: the FIFO stays");
        check_library(&db, &d.lib);
    }
}

/// IMP-011, LIB-012: a refused journal row names a new file at the old path of an item in the trash. The file row of
/// that path is of the file in the trash, so the new file goes into `unrecorded`. Control: a refused row at the path
/// of an item in the library is not listed.
#[test]
fn a_file_at_the_path_of_a_trashed_item_is_unrecorded() {
    let d = dirs("unrecorded-trashed");
    put(&d.src, "gone.jpg", &photo(Some(MAY_1), "gone"));
    put(&d.src, "here.jpg", &photo(Some(MAY_1), "here"));
    let db = open(&d);
    let r = run(&db, request(&d.src, Mode::Copy));
    let gone = item_of(&r, "gone.jpg");
    let m = trash::trash(&db, &Desk::none(), &[gone]).unwrap();
    assert_eq!(m.done, [gone]);
    let new = photo(Some(MAY_1), "new");
    put(&d.lib, "2024/05/01/gone.jpg", &new);
    craft_renamed_rows(
        &db,
        vec![
            (b"2024/05/01/gone.jpg".to_vec(), sha(&new)),
            (b"2024/05/01/here.jpg".to_vec(), sha(b"wrong")),
        ],
    );
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(rec.refused, 2, "{rec:?}");
    assert_eq!(rec.unrecorded, [PathBuf::from("2024/05/01/gone.jpg")]);
    assert_eq!(fs::read(d.lib.join("2024/05/01/gone.jpg")).unwrap(), new);
}

/// B7: a refused journal row names the file of an item in the library, and the version that the recovery reads is of an
/// item with `trashed_at`. The file is not in the trash folder of that item, so it is not another file at an old path,
/// and it is not in `unrecorded`. Two cases: the item itself has the mark and its file is at its path, or the version
/// of an item in the trash points to the file of a visible item. Control:
/// `a_file_at_the_path_of_a_trashed_item_is_unrecorded`.
#[test]
fn a_file_that_is_not_in_the_trash_is_not_unrecorded() {
    for shared in [false, true] {
        let d = dirs(&format!("not-unrecorded-{shared}"));
        put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
        put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
        let db = open(&d);
        let r = run(&db, request(&d.src, Mode::Copy));
        let (a, b) = (item_of(&r, "a.jpg"), item_of(&r, "b.jpg"));
        db.writer()
            .call(move |c| {
                if shared {
                    // The version with the lower id is the one of the item in the trash.
                    c.execute(
                        "UPDATE version SET file_id = (SELECT file_id FROM version WHERE item_id = ?1)",
                        [b],
                    )?;
                }
                c.execute(
                    "UPDATE item SET trashed_at = 5 WHERE id = ?1",
                    [if shared { a.min(b) } else { b }],
                )
            })
            .recv()
            .unwrap()
            .unwrap();
        craft_renamed_rows(&db, vec![(b"2024/05/01/b.jpg".to_vec(), sha(b"wrong"))]);
        let rec = import::recover(&db, &Fake::default()).unwrap();
        assert_eq!(rec.refused, 1, "{rec:?}");
        assert_eq!(rec.unrecorded, Vec::<PathBuf>::new(), "{shared}");
        assert!(d.lib.join("2024/05/01/b.jpg").exists());
    }
}

/// IMP-018, B7: the original of an export is a duplicate of a library item whose file path in the database is longer
/// than 4096 bytes. The SQL does not load that path, and the export goes into `darktable_exported` of its date
/// folder, in the stack of the item. The control: with a readable path, the export goes below the folder of the
/// original.
#[test]
fn export_with_an_unreadable_original_folder() {
    let d = dirs("export-long-path");
    let x = photo(Some(MAY_1), "X");
    put(&d.root, "first/X.jpg", &x);
    let db = open(&d);
    let first = run(&db, request(d.root.join("first"), Mode::Copy));
    let ix = item_of(&first, "X.jpg");
    put(&d.src, "X.jpg", &x);
    put(
        &d.src,
        "darktable_exported/X.png",
        &photo(Some(MAY_1 + 86_400), "E"),
    );
    let control = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(item_of(&control, "darktable_exported/X.png"), ix);
    assert!(d.lib.join("2024/05/01/darktable_exported/X.png").exists());
    let long = format!("{}/X.jpg", "d".repeat(5000));
    db.writer()
        .call(move |c| {
            c.execute(
                "UPDATE file SET rel_path = ?1 WHERE rel_path = x'323032342f30352f30312f582e6a7067'",
                [long.as_bytes()],
            )
        })
        .recv()
        .unwrap()
        .unwrap();
    put(
        &d.src,
        "darktable_exported/X_01.png",
        &photo(Some(MAY_1 + 86_400), "E1"),
    );
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(item_of(&r, "darktable_exported/X_01.png"), ix);
    assert!(
        d.lib
            .join("2024/05/02/darktable_exported/X_01.png")
            .exists(),
        "{:?}",
        library_files(&d.lib)
            .keys()
            .map(|k| String::from_utf8_lossy(k).into_owned())
            .collect::<Vec<_>>()
    );
}

/// B7, IMP-017: a sidecar grows after its hash and before its copy, to more than `SIDECAR_MAX`. The copy reads at
/// most `SIDECAR_MAX + 1` bytes and fails, so the file fails and both sources stay. The gate: the probe of `a.jpg`,
/// which comes after the hash of its sidecar and before its copy. The control: `b.jpg` with its sidecar is moved.
#[test]
fn sidecar_that_grows_is_not_copied() {
    let d = dirs("sidecar-grows");
    let a = photo(Some(MAY_1), "WAIT");
    put(&d.src, "a.jpg", &a);
    let side = put(&d.src, "a.jpg.xmp", b"<x/>\n");
    put(&d.src, "b.jpg", &photo(Some(MAY_1), "b"));
    put(&d.src, "b.jpg.xmp", b"<b/>\n");
    let db = open(&d);
    let (media, reached, go) = gated();
    let imp = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    let f = fs::File::options().append(true).open(&side).unwrap();
    f.set_len(import::SIDECAR_MAX + 4096).unwrap();
    drop(f);
    go.send(()).unwrap();
    let r = imp.wait();
    match r.outcome("a.jpg") {
        Some(Outcome::Failed(why)) => assert!(why.contains("larger than"), "{why}"),
        o => panic!("{o:?}"),
    }
    assert_eq!(fs::read(d.src.join("a.jpg")).unwrap(), a);
    assert!(side.exists());
    item_of(&r, "b.jpg");
    assert!(!d.src.join("b.jpg.xmp").exists());
    check_library(&db, &d.lib);
}

/// Inserts the rows `rows` (SQL values after the job id) into `import_op` in one transaction, with the jobs `jobs`.
fn craft_ops(db: &Db, jobs: &'static [i64], rows: Vec<String>) {
    let lib = db.library().to_owned();
    db.writer()
        .call(move |c| {
            let tx = c.transaction()?;
            for j in jobs {
                tx.execute(
                    "INSERT INTO import_job (id, source, mode, started_ts) VALUES (?1, x'2f', 'copy', 0)",
                    [j],
                )?;
            }
            for r in rows {
                tx.execute(
                    &format!(
                        "INSERT INTO import_op (id, job_id, source_path, temp_path, final_path, sha256, step, kind, \
                         file_op, stack_item) VALUES ({r})"
                    ),
                    [],
                )?;
            }
            // Each sidecar row and version row of the import has a size: the size of its temp file, else of its
            // final file.
            let sizes: Vec<(i64, Option<i64>)> = tx
                .prepare("SELECT id, temp_path, final_path FROM import_op WHERE kind != 'file'")?
                .query_map([], |r| {
                    let paths: [Option<Vec<u8>>; 2] = [r.get(1)?, r.get(2)?];
                    let size = paths.into_iter().flatten().find_map(|p| {
                        fs::symlink_metadata(lib.join(std::ffi::OsStr::from_bytes(&p)))
                            .ok()
                            .map(|m| m.len() as i64)
                    });
                    Ok((r.get(0)?, size))
                })?
                .collect::<Result<_, _>>()?;
            for (id, size) in sizes {
                tx.execute(
                    "UPDATE import_op SET size = ?2 WHERE id = ?1",
                    rusqlite::params![id, size],
                )?;
            }
            tx.commit()
        })
        .recv()
        .unwrap()
        .unwrap();
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// B7, IMP-011: the recovery reads the kind and the parent of a journal row from its columns. A sidecar row whose
/// file row is in another job and a version row whose item does not exist are refused with no file operation: the
/// sidecar gets no name, and the version file gets no row. The controls: the same rows with a good parent are
/// finished.
#[test]
fn journal_rows_with_bad_parents_are_refused() {
    let d = dirs("bad-parents");
    put(&d.root, "first/a.jpg", &photo(Some(MAY_1), "a"));
    let db = open(&d);
    let first = run(&db, request(d.root.join("first"), Mode::Copy));
    let ia = item_of(&first, "a.jpg");
    let side = b"<x/>\n";
    put(&d.lib, ".vernicia/tmp/7-2", side);
    put(&d.lib, ".vernicia/tmp/7-3", side);
    put(&d.lib, ".vernicia/tmp/7-6", side);
    let v = photo(Some(MAY_1), "v");
    let w = photo(Some(MAY_1), "w");
    let z = photo(Some(MAY_1), "z");
    let big = photo(Some(MAY_1), "size");
    put(&d.lib, "2024/05/01/v.jpg", &v);
    put(&d.lib, "2024/05/01/w.jpg", &w);
    put(&d.lib, "2024/06/01/z.jpg", &z);
    put(&d.lib, "2024/05/01/size.jpg", &big);
    let path = |p: &str| format!("x'{}'", hex(p.as_bytes()));
    let s = |b: &[u8]| format!("x'{}'", hex(&sha(b)));
    let a_sha = s(&photo(Some(MAY_1), "a"));
    craft_ops(
        &db,
        &[7, 8],
        vec![
            // The file row of job 7, and a file row of job 8.
            format!(
                "1, 7, x'2f', NULL, {}, {a_sha}, 'recorded', 'file', NULL, NULL",
                path("2024/05/01/a.jpg")
            ),
            format!(
                "9, 8, x'2f', NULL, {}, {a_sha}, 'planned', 'file', NULL, NULL",
                path("2024/05/01/a.jpg")
            ),
            format!(
                "2, 7, x'2f', {}, {}, {}, 'verified', 'sidecar', 9, NULL",
                path(".vernicia/tmp/7-2"),
                path("2024/05/01/bad.xmp"),
                s(side)
            ),
            format!(
                "3, 7, x'2f', {}, {}, {}, 'verified', 'sidecar', 1, NULL",
                path(".vernicia/tmp/7-3"),
                path("2024/05/01/good.xmp"),
                s(side)
            ),
            format!(
                "4, 7, x'2f', NULL, {}, {}, 'renamed', 'version', NULL, 999",
                path("2024/05/01/v.jpg"),
                s(&v)
            ),
            format!(
                "5, 7, x'2f', NULL, {}, {}, 'renamed', 'version', NULL, {ia}",
                path("2024/05/01/w.jpg"),
                s(&w)
            ),
            // A file row of job 7 that is not recorded, and a sidecar of it.
            format!("10, 7, x'2f', NULL, NULL, {a_sha}, 'planned', 'file', NULL, NULL"),
            format!(
                "6, 7, x'2f', {}, {}, {}, 'verified', 'sidecar', 10, NULL",
                path(".vernicia/tmp/7-6"),
                path("2024/05/01/early.xmp"),
                s(side)
            ),
            // A version of item `ia` in another folder than its original.
            format!(
                "11, 7, x'2f', NULL, {}, {}, 'renamed', 'version', NULL, {ia}",
                path("2024/06/01/z.jpg"),
                s(&z)
            ),
            // A file with the sha256 of the journal and another size.
            format!(
                "12, 7, x'2f', NULL, {}, {}, 'renamed', 'file', NULL, NULL",
                path("2024/05/01/size.jpg"),
                s(&big)
            ),
        ],
    );
    db.writer()
        .call(|c| c.execute("UPDATE import_op SET size = 1 WHERE id = 12", []))
        .recv()
        .unwrap()
        .unwrap();
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!((rec.refused, rec.finished), (5, 3), "{rec:?}");
    assert!(!d.lib.join("2024/05/01/early.xmp").exists());
    let rows = file_rows(&db);
    assert!(!rows.contains_key(&b"2024/06/01/z.jpg"[..]));
    assert!(!rows.contains_key(&b"2024/05/01/size.jpg"[..]));
    assert!(
        !d.lib.join("2024/05/01/bad.xmp").exists(),
        "no name for the refused sidecar"
    );
    assert_eq!(fs::read(d.lib.join("2024/05/01/good.xmp")).unwrap(), side);
    let rows = file_rows(&db);
    assert!(!rows.contains_key(&b"2024/05/01/v.jpg"[..]));
    assert!(rows.contains_key(&b"2024/05/01/w.jpg"[..]));
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM version WHERE item_id = {ia}")
        ),
        2,
        "the good version is in the stack"
    );
    assert_eq!(count(&db, "SELECT count(*) FROM sidecar"), 1);
}

/// B7, IMP-011: a sidecar row of a file that the recovery undoes is undone too, but only when its own values are good.
/// Refused with no file operation: a sidecar of an undone file of another job, one with no size, one with a bad temp
/// path, one at `renamed`, one with its row before the row of the file, and one whose final path has a file. That
/// file stays, and the list for the owner has it. The control: the good row is undone.
#[test]
fn sidecar_rows_of_an_undone_file() {
    let d = dirs("undone-file");
    let db = open(&d);
    let side = b"<x/>\n";
    let path = |p: &str| format!("x'{}'", hex(p.as_bytes()));
    let good = format!("x'{}'", hex(&sha(side)));
    put(&d.lib, "2024/05/01/there.xmp", side);
    let file = |id: i64, job: i64| {
        format!(
            "{id}, {job}, x'2f', {}, {}, {good}, 'verified', 'file', NULL, NULL",
            path(&format!(".vernicia/tmp/{job}-{id}")),
            path(&format!("2024/05/01/f{id}.jpg")),
        )
    };
    let mut rows = vec![file(10, 7), file(11, 8)];
    for (id, name, temp, step, parent) in [
        (9, "before", ".vernicia/tmp/7-9", "verified", 10),
        (20, "good", ".vernicia/tmp/7-20", "verified", 10),
        (21, "job", ".vernicia/tmp/7-21", "verified", 11),
        (22, "size", ".vernicia/tmp/7-22", "verified", 10),
        (23, "temp", "2024/05/01/there.xmp", "verified", 10),
        (24, "step", ".vernicia/tmp/7-24", "renamed", 10),
        (25, "there", ".vernicia/tmp/7-25", "verified", 10),
    ] {
        if id != 23 {
            put(&d.lib, temp, side);
        }
        rows.push(format!(
            "{id}, 7, x'2f', {}, {}, {good}, '{step}', 'sidecar', {parent}, NULL",
            path(temp),
            path(&format!("2024/05/01/{name}.xmp")),
        ));
    }
    let before = library_files(&d.lib);
    craft_ops(&db, &[7, 8], rows);
    db.writer()
        .call(|c| c.execute("UPDATE import_op SET size = NULL WHERE id = 22", []))
        .recv()
        .unwrap()
        .unwrap();
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(
        (rec.rolled_back, rec.refused, rec.finished),
        (3, 6, 0),
        "two files and the good sidecar are undone: {rec:?}"
    );
    assert_eq!(rec.unrecorded, [PathBuf::from("2024/05/01/there.xmp")]);
    assert_eq!(library_files(&d.lib), before, "no name and no delete");
    assert!(library_rows(&db).is_empty());
    assert_eq!(tmp_entries(&d.lib), 0);
}

/// B7, IMP-011: a sidecar row and a version row with no size are refused with no file operation. Only a file row
/// of schema version 1 has no size. The control: the same rows with their size are finished.
#[test]
fn journal_rows_with_no_size_are_refused() {
    for sized in [true, false] {
        let d = dirs(if sized { "sized-rows" } else { "no-size-rows" });
        put(&d.root, "first/a.jpg", &photo(Some(MAY_1), "a"));
        let db = open(&d);
        let first = run(&db, request(d.root.join("first"), Mode::Copy));
        let ia = item_of(&first, "a.jpg");
        let side = b"<x/>\n";
        put(&d.lib, ".vernicia/tmp/7-2", side);
        let v = photo(Some(MAY_1), "v");
        put(&d.lib, "2024/05/01/v.jpg", &v);
        let path = |p: &str| format!("x'{}'", hex(p.as_bytes()));
        let s = |b: &[u8]| format!("x'{}'", hex(&sha(b)));
        craft_ops(
            &db,
            &[7],
            vec![
                format!(
                    "1, 7, x'2f', NULL, {}, {}, 'recorded', 'file', NULL, NULL",
                    path("2024/05/01/a.jpg"),
                    s(&photo(Some(MAY_1), "a"))
                ),
                format!(
                    "2, 7, x'2f', {}, {}, {}, 'verified', 'sidecar', 1, NULL",
                    path(".vernicia/tmp/7-2"),
                    path("2024/05/01/a.jpg.xmp"),
                    s(side)
                ),
                format!(
                    "3, 7, x'2f', NULL, {}, {}, 'renamed', 'version', NULL, {ia}",
                    path("2024/05/01/v.jpg"),
                    s(&v)
                ),
            ],
        );
        if !sized {
            db.writer()
                .call(|c| c.execute("UPDATE import_op SET size = NULL WHERE kind != 'file'", []))
                .recv()
                .unwrap()
                .unwrap();
        }
        let rec = import::recover(&db, &Fake::default()).unwrap();
        let rows = file_rows(&db);
        if sized {
            assert_eq!((rec.refused, rec.finished), (0, 3), "the control: {rec:?}");
            assert_eq!(fs::read(d.lib.join("2024/05/01/a.jpg.xmp")).unwrap(), side);
            assert!(rows.contains_key(&b"2024/05/01/v.jpg"[..]));
        } else {
            assert_eq!((rec.refused, rec.finished), (2, 1), "{rec:?}");
            assert!(!d.lib.join("2024/05/01/a.jpg.xmp").exists());
            assert!(!rows.contains_key(&b"2024/05/01/v.jpg"[..]));
            assert_eq!(count(&db, "SELECT count(*) FROM sidecar"), 0);
        }
    }
}

/// The child of `journal_rows_read_a_temp_file_once`: the recovery of the library below `$VERNICIA_RECOVER_CHILD`.
/// The parent reads its log lines.
#[test]
fn recover_child() {
    let Some(root) = std::env::var_os("VERNICIA_RECOVER_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    let db = Arc::new(Db::open_at(&root.join("lib"), &root.join("state")).unwrap());
    let rec = import::recover(&db, &Fake::default()).unwrap();
    println!("recover child: {rec:?}");
}

/// IT-IMP-011: a crash after the final names, then a recovery that cannot read the day folder (`EACCES`). It undoes
/// nothing, gives the path and the error, and the job stays open with each temp file. A new import in another folder
/// works, and it leaves the temp files of the open job. When the folder can be read again, the next recovery finishes
/// the job. The control: a symlink in the place of the day folder refuses the rows and ends the job, and no file
/// behind it changes.
#[cfg(feature = "it")]
#[test]
fn an_unreadable_folder_keeps_the_job_open() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::process::Command;
    const OPEN_JOBS: &str = "SELECT count(*) FROM import_job WHERE ended_ts IS NULL";
    for (point, mode, link) in [
        ("import-after-file-link", "copy", false),
        ("import-after-link", "copy", false),
        ("import-after-link", "move", false),
        ("import-after-renamed", "copy", false),
        ("import-after-link", "copy", true),
        ("import-after-renamed", "copy", true),
    ] {
        let what = format!("{point}, {mode}, symlink: {link}");
        let d = dirs("unreadable-folder");
        put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
        put(&d.src, "a.jpg.xmp", b"side");
        let sources = library_files(&d.src);
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "sidecar_crash_child", "--nocapture"])
            .env(CHILD, &d.root)
            .env("VERNICIA_IMPORT_TEST_MODE", mode)
            .env(vernicia_failpoint::ENV, point)
            .output()
            .unwrap();
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(&format!("failpoint {point}: abort")), "{what}");
        let day = d.lib.join("2024/05/01");
        let db = open(&d);
        if link {
            let away = d.root.join("away");
            fs::rename(&day, &away).unwrap();
            symlink(&away, &day).unwrap();
            let before = library_files(&away);
            let rec = import::recover(&db, &Fake::default()).unwrap();
            let got = (rec.finished, rec.rolled_back, rec.refused, rec.waiting);
            assert_eq!(got, (0, 0, 2, 0), "{what}: {rec:?}");
            assert_eq!(count(&db, OPEN_JOBS), 0, "{what}");
            assert_eq!(library_files(&away), before, "{what}");
            assert!(library_rows(&db).is_empty(), "{what}");
            continue;
        }
        let temps = tmp_entries(&d.lib);
        assert!(temps > 0, "{what}");
        let other = d.root.join("other");
        put(&other, "b.jpg", &photo(Some(MAY_1 - 86_400), "b"));
        // The checks come after the mode is back: a failed test must not leave a folder that no one can delete.
        fs::set_permissions(&day, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable = fs::read_dir(&day).is_err();
        // The second recovery: the rows that wait are still there.
        let recs = [(); 2].map(|()| {
            let rec = import::recover(&db, &Fake::default());
            (rec, count(&db, OPEN_JOBS), tmp_entries(&d.lib))
        });
        let r = run(&db, request(&other, Mode::Copy));
        fs::set_permissions(&day, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(unreadable, "the user of this test can read each folder");
        for (rec, jobs, left) in recs {
            let rec = rec.unwrap();
            let got = (rec.finished, rec.rolled_back, rec.refused, rec.waiting);
            assert_eq!(got, (0, 0, 0, 2), "{what}: {rec:?}");
            assert!(
                rec.waiting_why.starts_with("2024/05/01/a.jpg: ")
                    && rec.waiting_why.contains("Permission denied"),
                "{what}: {rec:?}"
            );
            assert_eq!((jobs, left), (1, temps), "{what}");
        }
        assert_eq!(r.counts().imported, 1, "{what}: {r:#?}");
        assert_eq!(tmp_entries(&d.lib), temps, "{what}");

        let rec = import::recover(&db, &Fake::default()).unwrap();
        let got = (rec.finished, rec.rolled_back, rec.refused, rec.waiting);
        assert_eq!(got, (2, 0, 0, 0), "{what}: {rec:?}");
        check_library(&db, &d.lib);
        assert_eq!(library_rows(&db).len(), 3, "{what}");
        assert_eq!(library_files(&d.src), sources, "{what}");
    }
}

/// IT-IMP-011, IT-IMP-017: only the temp file of a sidecar cannot be read. The recovery finishes its file, and the
/// sidecar waits. The next recovery finds the row of the file and finishes the sidecar.
#[cfg(feature = "it")]
#[test]
fn a_sidecar_that_waits_stays_with_its_file() {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Command;
    let d = dirs("sidecar-waits");
    put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
    put(&d.src, "a.jpg.xmp", b"side");
    let point = "import-after-file-link";
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sidecar_crash_child", "--nocapture"])
        .env(CHILD, &d.root)
        .env(vernicia_failpoint::ENV, point)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains(&format!("failpoint {point}: abort")), "{err}");
    let temp = fs::read_dir(d.lib.join(".vernicia/tmp"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| fs::read(p).unwrap() == b"side")
        .unwrap();
    let db = open(&d);
    fs::set_permissions(&temp, fs::Permissions::from_mode(0o000)).unwrap();
    // The second recovery does not count the file again.
    for finished in [1, 0] {
        let rec = import::recover(&db, &Fake::default()).unwrap();
        let got = (rec.finished, rec.rolled_back, rec.refused, rec.waiting);
        assert_eq!(got, (finished, 0, 0, 1), "{rec:?}");
    }
    assert_eq!(file_rows(&db).len(), 1);
    fs::set_permissions(&temp, fs::Permissions::from_mode(0o600)).unwrap();
    let rec = import::recover(&db, &Fake::default()).unwrap();
    let got = (rec.finished, rec.rolled_back, rec.refused, rec.waiting);
    assert_eq!(got, (1, 0, 0, 0), "{rec:?}");
    check_library(&db, &d.lib);
    assert_eq!(library_rows(&db).len(), 2);
}

/// Runs the import of `sidecar_crash_child` in `mode` and stops it at the failpoint `point`.
#[cfg(feature = "it")]
fn crash_import(d: &Dirs, mode: &str, point: &str) {
    crash_import_at(d, mode, point, 1);
}

/// [`crash_import`], at the time number `times` that the import comes to the failpoint.
#[cfg(feature = "it")]
fn crash_import_at(d: &Dirs, mode: &str, point: &str, times: u32) {
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "sidecar_crash_child", "--nocapture"])
        .env(CHILD, &d.root)
        .env("VERNICIA_IMPORT_TEST_MODE", mode)
        .env(vernicia_failpoint::ENV, format!("{point}#{times}"))
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(&format!("failpoint {point}: abort")),
        "{mode}: {err}"
    );
}

/// IT-IMP-011, IT-IMP-017: the rows of a file and its sidecar wait, and a new import of the same folder records both.
/// The next recovery undoes the old rows, and it does not list the sidecar: the sidecar has a row. The control: a file
/// of another program at the name of the sidecar has no row, so the recovery refuses the sidecar and lists the file.
#[cfg(feature = "it")]
#[test]
fn a_new_import_records_a_sidecar_that_waits() {
    use std::os::unix::fs::PermissionsExt;
    for (mode, again) in [("copy", true), ("move", true), ("copy", false)] {
        let what = format!("{mode}, new import: {again}");
        let d = dirs("import-while-waiting");
        put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
        put(&d.src, "a.jpg.xmp", b"side");
        crash_import(&d, mode, "import-after-verified");
        let day = d.lib.join("2024/05/01");
        let db = open(&d);
        fs::set_permissions(&day, fs::Permissions::from_mode(0o000)).unwrap();
        let rec = import::recover(&db, &Fake::default());
        fs::set_permissions(&day, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(rec.unwrap().waiting, 2, "{what}");
        let (want, listed) = if again {
            let mode = match mode {
                "move" => Mode::Move,
                _ => Mode::Copy,
            };
            let r = run(&db, request(&d.src, mode));
            assert_eq!(r.counts().imported, 1, "{what}: {r:#?}");
            assert_eq!(library_rows(&db).len(), 2, "{what}");
            ((0, 2, 0, 0), vec![])
        } else {
            put(&day, "a.jpg.xmp", b"other");
            ((0, 1, 1, 0), vec![PathBuf::from("2024/05/01/a.jpg.xmp")])
        };
        let files = library_files(&d.lib);
        let rec = import::recover(&db, &Fake::default()).unwrap();
        let got = (rec.finished, rec.rolled_back, rec.refused, rec.waiting);
        assert_eq!((got, &rec.unrecorded), (want, &listed), "{what}: {rec:?}");
        assert_eq!(library_files(&d.lib), files, "{what}");
        assert_eq!(tmp_entries(&d.lib), 0, "{what}");
        if again {
            check_library(&db, &d.lib);
        }
    }
}

/// IT-IMP-011: two errors of `linkat` that stay for all time do not make the row of a sidecar wait. With `EMLINK`, the
/// sidecar gets its name by a rename. With `EXDEV`, its row is refused. Its source stays in each case.
#[cfg(feature = "it")]
#[test]
fn a_lasting_link_error_does_not_wait() {
    use rustix::io::Errno;
    for (errno, want) in [
        (
            Errno::MLINK,
            "rolled_back: 0, finished: 2, refused: 0, temps_removed: 0,",
        ),
        (
            Errno::XDEV,
            "rolled_back: 0, finished: 1, refused: 1, temps_removed: 1,",
        ),
    ] {
        let d = dirs("link-errors");
        put(&d.src, "a.jpg", &photo(Some(MAY_1), "a"));
        put(&d.src, "a.jpg.xmp", b"side");
        crash_import(&d, "copy", "import-after-file-link");
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recover_child", "--nocapture"])
            .env("VERNICIA_RECOVER_CHILD", &d.root)
            .env("VERNICIA_IT_LINK_ERRNO", errno.raw_os_error().to_string())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains(want), "{errno}: {text}");
        assert!(text.contains("waiting: 0,"), "{errno}: {text}");
        check_library(&open(&d), &d.lib);
        assert_eq!(library_files(&d.src).len(), 2, "{errno}");
    }
}

/// IT-IMP-011: a second instance opens the library during an import. Its recovery does nothing to the job, the journal
/// rows and the temp files, and the import ends as normal. The control: the import has a complete temp file then.
#[test]
fn a_recovery_does_not_touch_a_running_import() {
    let d = dirs("recover-while-importing");
    let a = photo(Some(MAY_1), "a");
    set_old_time(&put(&d.src, "a.jpg", &a));
    put(&d.src, "b.jpg", &photo(Some(MAY_1), "WAIT"));
    let db = open(&d);
    let (media, reached, go) = gated();
    let import = import::start(
        Arc::clone(&db),
        pool(),
        media,
        request(&d.src, Mode::Move),
        None,
    )
    .unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    let temp = temp_of(&db, &d.src, "a.jpg");
    wait_until("the temp file", || {
        temp_complete(&d.lib, &temp, a.len() as u64)
    });
    let state = || {
        (
            count(
                &db,
                "SELECT count(*) FROM import_job WHERE ended_ts IS NULL",
            ),
            count(&db, "SELECT count(*) FROM import_op"),
            temp_complete(&d.lib, &temp, a.len() as u64),
        )
    };
    let before = state();
    let rec = import::recover(&open(&d), &Fake::default());
    let after = state();
    go.send(()).unwrap();
    let r = import.wait();
    assert_eq!(rec.unwrap(), import::Recovery::default());
    assert_eq!(after, before);
    assert_eq!((r.counts().imported, &r.stopped), (2, &None), "{r:#?}");
    assert_eq!(library_files(&d.src).len(), 0);
    check_library(&db, &d.lib);
}

/// IT-IMP-011: an import and an adopt do not start while the recovery of a second instance runs, and no file changes. The
/// control: the same import works after the end of the recovery.
#[cfg(feature = "it")]
#[test]
fn an_import_does_not_start_during_a_recovery() {
    let d = dirs("import-while-recovering");
    put(&d.src, "a.jpg", &photo(Some(MAY_1), "WAIT"));
    crash_import(&d, "copy", "import-after-link");
    let other = d.root.join("other");
    put(&other, "b.jpg", &photo(Some(MAY_1), "b"));
    let db = open(&d);
    let (media, reached, go) = gated();
    let second = open(&d);
    let recovery = std::thread::spawn(move || import::recover(&second, &*media));
    reached.recv_timeout(PATIENCE).unwrap();
    let r = run(&db, request(&other, Mode::Move));
    let adopt = run(&db, request(&d.lib, Mode::Adopt));
    go.send(()).unwrap();
    let rec = recovery.join().unwrap().unwrap();
    let why = r.stopped.clone().unwrap_or_default();
    assert!(why.contains("works with this library now"), "{r:#?}");
    let why = adopt.stopped.clone().unwrap_or_default();
    assert!(why.contains("works with this library now"), "{adopt:#?}");
    assert_eq!(library_files(&other).len(), 1);
    assert_eq!(rec.finished, 1, "{rec:?}");
    let adopt = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(adopt.counts().recorded, 1, "{adopt:#?}");
    let r = run(&db, request(&other, Mode::Move));
    assert_eq!(r.counts().imported, 1, "{r:#?}");
    check_library(&db, &d.lib);
}

/// B7: six crafted sidecar rows name the same temp file with a wrong sha256. The recovery hashes the temp file one
/// time: each other row is refused before a read. The control: the first row is refused for its sha256.
#[test]
fn journal_rows_read_a_temp_file_once() {
    use std::process::Command;
    let d = dirs("temp-once");
    put(&d.root, "first/a.jpg", &photo(Some(MAY_1), "a"));
    {
        let db = open(&d);
        let first = run(&db, request(d.root.join("first"), Mode::Copy));
        item_of(&first, "a.jpg");
        put(&d.lib, ".vernicia/tmp/7-9", b"<x/>\n");
        let path = |p: &str| format!("x'{}'", hex(p.as_bytes()));
        let a_sha = format!("x'{}'", hex(&sha(&photo(Some(MAY_1), "a"))));
        let mut rows = vec![format!(
            "1, 7, x'2f', NULL, {}, {a_sha}, 'recorded', 'file', NULL, NULL",
            path("2024/05/01/a.jpg")
        )];
        for i in 2..8 {
            rows.push(format!(
                "{i}, 7, x'2f', {}, {}, x'{}', 'verified', 'sidecar', 1, NULL",
                path(".vernicia/tmp/7-9"),
                path(&format!("2024/05/01/s{i}.xmp")),
                hex(&sha(b"other"))
            ));
        }
        craft_ops(&db, &[7], rows);
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "recover_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("VERNICIA_RECOVER_CHILD", &d.root)
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("refused: 6"), "{stdout}\n{stderr}");
    assert_eq!(
        stderr.matches("another sha256 than the journal").count(),
        1,
        "{stderr}"
    );
    assert_eq!(
        stderr
            .matches("another journal row has the same temp file")
            .count(),
        5,
        "{stderr}"
    );
}

/// The fault seam `VERNICIA_IT_LINK_ERRNO` of `linkat` is in the binary only with the feature `it`. The control: the
/// scan finds a literal that each build has.
#[test]
fn link_seam_only_with_it() {
    let bin = fs::read(std::env::current_exe().unwrap()).unwrap();
    let has = |n: &str| bin.windows(n.len()).any(|w| w == n.as_bytes());
    assert!(
        has("library files = file and sidecar rows"),
        "the control literal"
    );
    // Made at run time: a literal here would put the name into each build.
    let seam: String = "ONRRE_KNIL_TI_AICINREV".chars().rev().collect();
    assert_eq!(has(&seam), cfg!(feature = "it"));
}

/// UT-LIB-004, IT-LIB-004: a version 1 library with the rows that the import of commit c116c60 wrote
/// (`tests/fixtures/v1-library.sql`) migrates to the newest version. The backup has version 1, the rows stay, the
/// new columns have their defaults, and the grid shows each item. The open journal of version 1 (a row at `renamed`
/// with the temp name `2-1`) is a file row, and the recovery records it. The control: the database has version 1
/// before the open.
#[test]
fn v1_library_migrates() {
    let d = dirs("v1-migration");
    put(&d.lib, "2024/05/01/a.jpg", &photo(Some(MAY_1), "a"));
    put(
        &d.lib,
        "2024/05/02/b.jpg",
        &photo(Some(MAY_1 + 86_400), "b"),
    );
    put(&d.lib, "undated/c.jpg", &photo(None, "c"));
    let dj = put(&d.lib, "2024/05/01/d.jpg", &photo(Some(MAY_1 + 60), "d"));
    fs::create_dir_all(d.lib.join(".vernicia/tmp")).unwrap();
    fs::hard_link(&dj, d.lib.join(".vernicia/tmp/2-1")).unwrap();
    let dir = d.lib.join(".vernicia");
    {
        let mut c = rusqlite::Connection::open(dir.join("vernicia.db")).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        vernicia_core::db::migrate(&mut c, &dir, &vernicia_core::db::MIGRATIONS[..1]).unwrap();
        // One transaction: the foreign key of `item.current_version_id` is checked at the commit.
        let tx = c.transaction().unwrap();
        tx.execute_batch(include_str!("fixtures/v1-library.sql"))
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(vernicia_core::db::user_version(&c).unwrap(), 1);
    }
    let files = originals(&d.lib);
    let db = open(&d);
    assert_eq!(originals(&d.lib), files, "LIB-010: the migration");
    let r = db.reader().unwrap();
    assert_eq!(
        vernicia_core::db::user_version(&r).unwrap(),
        vernicia_core::db::latest()
    );
    let backup = rusqlite::Connection::open(dir.join("backup/vernicia-v1.db")).unwrap();
    assert_eq!(vernicia_core::db::user_version(&backup).unwrap(), 1);
    assert_eq!(
        backup
            .query_row("SELECT count(*) FROM item", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        3
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM item WHERE burst_id IS NULL AND burst_frame = 0"
        ),
        3
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM import_op WHERE kind = 'file'"),
        1
    );
    // Item 3 has no capture time: the fixture keeps its file time, so the run date does not change the order.
    assert_eq!(grid(&db), [3, 2, 1]);
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(
        (rec.finished, rec.refused, rec.rolled_back),
        (1, 0, 0),
        "{rec:?}"
    );
    assert_eq!(grid(&db), [3, 2, 4, 1]);
    check_library(&db, &d.lib);
    // A burst import into the migrated library.
    put(&d.src, "f0.jpg", &photo(Some(MAY_1 + 7), "f0 sub=0 seq=1"));
    put(
        &d.src,
        "f1.jpg",
        &photo(Some(MAY_1 + 7), "f1 sub=500 seq=2"),
    );
    let imp = run(&db, request(&d.src, Mode::Copy));
    let f0 = item_of(&imp, "f0.jpg");
    assert_eq!(burst_sets(&db), [(f0, vec![f0, item_of(&imp, "f1.jpg")])]);
    check_library(&db, &d.lib);
}

/// LIB-004, LIB-046: a version 2 library with the rows of the import of commit 6ca148b
/// (`tests/fixtures/v2-library.sql`) migrates to the newest version: two burst sets, a sidecar, an edited version and
/// an open job with a row at `renamed`. The backup has version 2, the rows and the sets stay, and the new indexes are
/// there. The recovery finishes the open job, and a later frame with the burst identifier of a set joins it. The
/// control: the fixture has version 2 before the open.
#[test]
fn v2_library_migrates() {
    let d = dirs("v2-migration");
    let day = "2024/05/01";
    for i in 0..3 {
        put(
            &d.lib,
            format!("{day}/b{i}.jpg"),
            &photo(Some(MAY_1), &format!("b{i} sub={}", i * 300)),
        );
    }
    put(
        &d.lib,
        format!("{day}/t0.jpg"),
        &photo(Some(MAY_1 + 100), "t0 burst=TAG1"),
    );
    put(
        &d.lib,
        format!("{day}/t1.jpg"),
        &photo(Some(MAY_1 + 104), "t1 burst=TAG1"),
    );
    put(
        &d.lib,
        format!("{day}/s.jpg"),
        &photo(Some(MAY_1 + 200), "s"),
    );
    put(&d.lib, format!("{day}/s.jpg.xmp"), b"<x:xmpmeta/>\n");
    put(
        &d.lib,
        format!("{day}/e.jpg"),
        &photo(Some(MAY_1 + 300), "e"),
    );
    put(
        &d.lib,
        format!("{day}/e_modified.jpg"),
        &photo(Some(MAY_1 + 300), "e edit"),
    );
    put(&d.lib, "undated/u.jpg", &photo(None, "u"));
    let k = put(
        &d.lib,
        format!("{day}/k.jpg"),
        &photo(Some(MAY_1 + 400), "k"),
    );
    fs::create_dir_all(d.lib.join(".vernicia/tmp")).unwrap();
    fs::hard_link(&k, d.lib.join(".vernicia/tmp/2-1")).unwrap();
    let dir = d.lib.join(".vernicia");
    {
        let mut c = rusqlite::Connection::open(dir.join("vernicia.db")).unwrap();
        c.pragma_update(None, "journal_mode", "WAL").unwrap();
        vernicia_core::db::migrate(&mut c, &dir, &vernicia_core::db::MIGRATIONS[..2]).unwrap();
        // One transaction: the foreign key of `item.current_version_id` is checked at the commit.
        let tx = c.transaction().unwrap();
        tx.execute_batch(include_str!("fixtures/v2-library.sql"))
            .unwrap();
        tx.commit().unwrap();
        assert_eq!(
            vernicia_core::db::user_version(&c).unwrap(),
            2,
            "the control"
        );
    }
    let files = originals(&d.lib);
    let db = open(&d);
    assert_eq!(originals(&d.lib), files, "LIB-010: the migration");
    let r = db.reader().unwrap();
    assert_eq!(
        vernicia_core::db::user_version(&r).unwrap(),
        vernicia_core::db::latest()
    );
    let backup = rusqlite::Connection::open(dir.join("backup/vernicia-v2.db")).unwrap();
    assert_eq!(vernicia_core::db::user_version(&backup).unwrap(), 2);
    assert_eq!(
        backup
            .query_row("SELECT count(*) FROM burst", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM sqlite_schema WHERE name IN ('item_camera_time', 'item_burst_frame')"
        ),
        2
    );
    assert_eq!(
        count(
            &db,
            "SELECT count(*) FROM sqlite_schema WHERE name = 'item_camera'"
        ),
        0
    );
    assert_eq!(burst_sets(&db), [(1, vec![1, 2, 3]), (6, vec![6, 7])]);
    assert_eq!(count(&db, "SELECT count(*) FROM sidecar"), 1);
    assert_eq!(
        count(&db, "SELECT count(*) FROM version WHERE item_id = 4"),
        2
    );
    assert_eq!(grid(&db), [8, 4, 5, 6, 1]);
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(
        (rec.finished, rec.refused, rec.rolled_back),
        (1, 0, 0),
        "{rec:?}"
    );
    assert_eq!(grid(&db), [8, 9, 4, 5, 6, 1]);
    check_library(&db, &d.lib);
    put(&d.src, "t2.jpg", &photo(Some(MAY_1 + 108), "t2 burst=TAG1"));
    let imp = run(&db, request(&d.src, Mode::Copy));
    let t2 = item_of(&imp, "t2.jpg");
    assert_eq!(imp.bursts, [(6, 3)]);
    assert_eq!(burst_sets(&db), [(1, vec![1, 2, 3]), (6, vec![6, 7, t2])]);
    check_library(&db, &d.lib);
}

/// LIB-046: a later import joins a set of the library with no file of the set in it. A new frame that comes less
/// than 1 s after a library frame of the same camera joins its set, and so does a new frame with the burst identifier
/// of a set. The report lists each set with its cover and frame count. The controls: a frame 2 s after the last
/// library frame and a frame of another camera at the same time are in no set.
#[test]
fn later_frames_join_a_library_set() {
    let d = dirs("burst-join");
    for i in 0..4 {
        put(
            &d.root,
            format!("card1/f{i}.jpg"),
            &photo(Some(MAY_1), &format!("f{i} sub={}", i * 200)),
        );
        put(
            &d.root,
            format!("card1/t{i}.jpg"),
            &photo(Some(MAY_1 + 100 + i), &format!("t{i} burst=T1")),
        );
    }
    let db = open(&d);
    let r1 = run(&db, request(d.root.join("card1"), Mode::Copy));
    let f0 = item_of(&r1, "f0.jpg");
    let t0 = item_of(&r1, "t0.jpg");
    assert_eq!(r1.bursts, [(f0, 4), (t0, 4)]);
    // The acceptance: the group again and one new frame.
    for i in 0..5 {
        put(
            &d.root,
            format!("card2/f{i}.jpg"),
            &photo(Some(MAY_1), &format!("f{i} sub={}", i * 200)),
        );
    }
    let r2 = run(&db, request(d.root.join("card2"), Mode::Copy));
    let f4 = item_of(&r2, "f4.jpg");
    assert_eq!(r2.bursts, [(f0, 5)]);
    // New frames only: a chain to the library frame f4 (0.8 s), and the tag of the T1 set 50 s later.
    put(
        &d.root,
        "card3/f5.jpg",
        &photo(Some(MAY_1 + 1), "f5 sub=299"),
    );
    put(
        &d.root,
        "card3/t9.jpg",
        &photo(Some(MAY_1 + 150), "t9 burst=T1"),
    );
    put(
        &d.root,
        "card3/late.jpg",
        &photo(Some(MAY_1 + 3), "late sub=500"),
    );
    put(
        &d.root,
        "card3/other.jpg",
        &photo(Some(MAY_1 + 1), "other sub=600 cam=Other"),
    );
    let r3 = run(&db, request(d.root.join("card3"), Mode::Copy));
    assert_eq!(r3.bursts, [(f0, 6), (t0, 5)]);
    let set = |item: i64| -> Option<i64> {
        db.reader()
            .unwrap()
            .query_row("SELECT burst_id FROM item WHERE id = ?1", [item], |r| {
                r.get(0)
            })
            .unwrap()
    };
    assert_eq!(set(item_of(&r3, "f5.jpg")), set(f4));
    assert_eq!(set(item_of(&r3, "t9.jpg")), set(t0));
    assert_eq!(set(item_of(&r3, "late.jpg")), None);
    assert_eq!(set(item_of(&r3, "other.jpg")), None);
    check_library(&db, &d.lib);
}

/// LIB-046: a new frame between two sets of the library chains them, so the sets merge. The set with the lower id
/// and its cover win, and the other set row goes. The control: before the frame, the gap of 1.2 s keeps two sets.
#[test]
fn a_bridge_frame_merges_two_sets() {
    let d = dirs("burst-merge");
    for (seq, (name, ms)) in (1..).zip([("a0", 0), ("a1", 200), ("b0", 1400), ("b1", 1600)]) {
        put(
            &d.root,
            format!("card1/{name}.jpg"),
            &photo(
                Some(MAY_1 + ms / 1000),
                &format!("{name} sub={} seq={seq}", ms % 1000),
            ),
        );
    }
    let db = open(&d);
    let r1 = run(&db, request(d.root.join("card1"), Mode::Copy));
    let (a0, b0) = (item_of(&r1, "a0.jpg"), item_of(&r1, "b0.jpg"));
    assert_eq!(r1.bursts, [(a0, 2), (b0, 2)], "the control: two sets");
    let first_set: i64 = db
        .reader()
        .unwrap()
        .query_row("SELECT burst_id FROM item WHERE id = ?1", [a0], |r| {
            r.get(0)
        })
        .unwrap();
    put(
        &d.root,
        "card2/m.jpg",
        &photo(Some(MAY_1), "m sub=800 seq=9"),
    );
    let r2 = run(&db, request(d.root.join("card2"), Mode::Copy));
    assert_eq!(r2.bursts, [(a0, 5)]);
    assert_eq!(count(&db, "SELECT count(*) FROM burst"), 1);
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM item WHERE burst_id = {first_set}")
        ),
        5
    );
    assert_eq!(grid(&db), [a0]);
}

/// LIB-046: the grouping fails (a test trigger refuses each new set). The import records each file, and a note says
/// that the burst pictures are not grouped. A new import of the same folder groups them. The control: the second
/// import with no trigger makes the set.
#[test]
fn a_failed_grouping_is_a_note() {
    let d = dirs("burst-fail");
    for i in 0..3 {
        put(
            &d.src,
            format!("f{i}.jpg"),
            &photo(Some(MAY_1), &format!("f{i} sub={}", i * 100)),
        );
    }
    let db = open(&d);
    let set = |db: &Db, sql: &'static str| {
        db.writer()
            .call(move |c| c.execute_batch(sql))
            .recv()
            .unwrap()
            .unwrap()
    };
    set(
        &db,
        "CREATE TEMP TRIGGER no_burst BEFORE INSERT ON burst BEGIN SELECT RAISE(ABORT, 'test refusal'); END",
    );
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 3);
    assert!(r.bursts.is_empty());
    assert!(
        r.notes.iter().any(
            |n| n.starts_with("the burst pictures of this import are not grouped")
                && n.contains("test refusal")
        ),
        "{:?}",
        r.notes
    );
    assert_eq!(count(&db, "SELECT count(*) FROM burst"), 0);
    set(&db, "DROP TRIGGER temp.no_burst");
    let again = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(again.bursts, [(item_of(&r, "f0.jpg"), 3)]);
}

/// N5, N6, LIB-046: a burst identifier that is not UTF-8 (only another program can write one) is no identifier: the
/// import runs. A burst mark that does not agree with the set is put right by the recovery at the start. The
/// control: the import before the change makes a set with the right marks.
#[test]
fn foreign_burst_values_are_put_right() {
    let d = dirs("burst-foreign");
    for i in 0..3 {
        put(
            &d.root,
            format!("first/f{i}.jpg"),
            &photo(Some(MAY_1), &format!("f{i} sub={}", i * 100)),
        );
    }
    put(
        &d.root,
        "first/lone.jpg",
        &photo_ph(Some(MAY_1 + 50), "lone", 0xffff_ffff),
    );
    let db = open(&d);
    let r = run(&db, request(d.root.join("first"), Mode::Copy));
    let (f0, f1, lone) = (
        item_of(&r, "f0.jpg"),
        item_of(&r, "f1.jpg"),
        item_of(&r, "lone.jpg"),
    );
    assert_eq!(grid(&db), [lone, f0], "the control");
    db.writer()
        .call(move |c| {
            c.execute_batch(&format!(
                "UPDATE item SET camera_burst = CAST(x'ff41' AS TEXT) WHERE id = {lone}; \
                 DROP TRIGGER item_burst_change; \
                 UPDATE item SET burst_frame = 1 WHERE id IN ({lone}, {f0}); \
                 UPDATE item SET burst_frame = 0 WHERE id = {f1};"
            ))
        })
        .recv()
        .unwrap()
        .unwrap();
    assert_eq!(grid(&db), [f1]);
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(rec.refused, 0);
    assert_eq!(grid(&db), [lone, f0]);
    put(&d.src, "g.jpg", &photo_ph(Some(MAY_1 + 50), "g", 0));
    let r2 = run(&db, request(&d.src, Mode::Copy));
    item_of(&r2, "g.jpg");
    assert!(
        !r2.notes.iter().any(|n| n.contains("not grouped")),
        "{:?}",
        r2.notes
    );
}

/// Runs `sql_text` on the database of `db` as another program can: with no foreign keys and no triggers of the items
/// and the sets. Then the triggers come back with the same text, so the schema stays the schema of vernicia.
fn craft_raw(db: &Db, sql_text: String) {
    db.writer()
        .call(move |c| {
            c.pragma_update(None, "foreign_keys", false)?;
            let triggers: Vec<(String, String)> = c
                .prepare(
                    "SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' \
                     AND tbl_name IN ('item', 'burst')",
                )?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<Result<_, _>>()?;
            for (name, _) in &triggers {
                c.execute_batch(&format!("DROP TRIGGER {name}"))?;
            }
            c.execute_batch(&sql_text)?;
            for (_, sql) in &triggers {
                c.execute_batch(sql)?;
            }
            c.pragma_update(None, "foreign_keys", true)
        })
        .recv()
        .unwrap()
        .unwrap();
}

/// B7, LIB-046: sets that another program wrote: a set whose cover does not exist, a set whose cover is not a
/// frame of it, and an item in a set that does not exist. The recovery at the start dissolves them, so the grid shows
/// each item. An import of a frame next to such an item then makes a set with no foreign key error, and the library
/// frame is the cover. The control: before the recovery, the grid hides the frames of the crafted sets.
#[test]
fn crafted_burst_sets_are_dissolved() {
    let d = dirs("burst-crafted");
    for i in 0..6 {
        put(
            &d.root,
            format!("first/p{i}.jpg"),
            &photo(Some(MAY_1 + 100 * i), &format!("p{i} sub=0 seq=1")),
        );
    }
    let db = open(&d);
    let r = run(&db, request(d.root.join("first"), Mode::Copy));
    let p: Vec<i64> = (0..6).map(|i| item_of(&r, &format!("p{i}.jpg"))).collect();
    craft_raw(
        &db,
        format!(
            "INSERT INTO burst (id, cover_id) VALUES (1, 777), (2, {p5}); \
             UPDATE item SET burst_id = 1, burst_frame = 1 WHERE id IN ({p0}, {p1}); \
             UPDATE item SET burst_id = 2, burst_frame = 1 WHERE id IN ({p2}, {p4}); \
             UPDATE item SET burst_id = 55, burst_frame = 1 WHERE id = {p3};",
            p0 = p[0],
            p1 = p[1],
            p2 = p[2],
            p3 = p[3],
            p4 = p[4],
            p5 = p[5],
        ),
    );
    assert_eq!(
        grid(&db),
        [p[5]],
        "the control: the crafted sets hide five items"
    );
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(rec.refused, 0);
    let mut all = p.clone();
    all.reverse();
    assert_eq!(grid(&db), all);
    assert_eq!(count(&db, "SELECT count(*) FROM burst"), 0);
    assert_eq!(
        count(&db, "SELECT count(*) FROM item WHERE burst_id IS NOT NULL"),
        0
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM pragma_foreign_key_check"),
        0
    );
    // A frame 0.5 s after p3.
    put(
        &d.src,
        "n.jpg",
        &photo(Some(MAY_1 + 300), "n sub=500 seq=2"),
    );
    let r2 = run(&db, request(&d.src, Mode::Copy));
    assert!(
        !r2.notes.iter().any(|n| n.contains("not grouped")),
        "{:?}",
        r2.notes
    );
    assert_eq!(r2.bursts, [(p[3], 2)]);
    check_library(&db, &d.lib);
}

/// LIB-046: a new set gets its first frame in capture order as the cover, also when that frame is a new file and an
/// item of the library is a later frame. This is the accepted risk of a forged capture time (section 3.3): the library
/// frame stays in the set. The control: a set of new files only gets its first frame as the cover too.
#[test]
fn a_new_set_gets_its_first_frame_as_the_cover() {
    let d = dirs("burst-first-cover");
    put(
        &d.root,
        "first/a.jpg",
        &photo(Some(MAY_1), "a sub=500 seq=2"),
    );
    let db = open(&d);
    let r1 = run(&db, request(d.root.join("first"), Mode::Copy));
    let a = item_of(&r1, "a.jpg");
    assert!(r1.bursts.is_empty());
    put(
        &d.root,
        "second/f.jpg",
        &photo(Some(MAY_1), "f sub=100 seq=1"),
    );
    put(
        &d.root,
        "second/g0.jpg",
        &photo(Some(MAY_1 + 50), "g0 sub=100 seq=1"),
    );
    put(
        &d.root,
        "second/g1.jpg",
        &photo(Some(MAY_1 + 50), "g1 sub=300 seq=2"),
    );
    let r2 = run(&db, request(d.root.join("second"), Mode::Copy));
    let (f, g0) = (item_of(&r2, "f.jpg"), item_of(&r2, "g0.jpg"));
    assert_eq!(r2.bursts, [(f, 2), (g0, 2)]);
    assert_eq!(
        burst_sets(&db),
        [(f, vec![a, f]), (g0, vec![g0, item_of(&r2, "g1.jpg")])]
    );
    assert_eq!(grid(&db), [g0, f]);
}

/// LIB-046: the report gives the count of the frames out of the trash. A frame in the trash stays in its set, and it
/// counts for the cap of BURST_MAX frames, as a restore brings it back. The control: before the trash, the set has
/// three frames.
#[test]
fn report_counts_the_frames_out_of_the_trash() {
    let d = dirs("burst-trash-count");
    for i in 0..3 {
        put(
            &d.root,
            format!("first/f{i}.jpg"),
            &photo(Some(MAY_1), &format!("f{i} sub={}", i * 200)),
        );
    }
    let db = open(&d);
    let r1 = run(&db, request(d.root.join("first"), Mode::Copy));
    let f0 = item_of(&r1, "f0.jpg");
    let f2 = item_of(&r1, "f2.jpg");
    assert_eq!(r1.bursts, [(f0, 3)], "the control");
    db.writer()
        .call(move |c| c.execute("UPDATE item SET trashed_at = 1 WHERE id = ?1", [f2]))
        .recv()
        .unwrap()
        .unwrap();
    put(&d.root, "second/f3.jpg", &photo(Some(MAY_1), "f3 sub=600"));
    let r2 = run(&db, request(d.root.join("second"), Mode::Copy));
    assert_eq!(r2.bursts, [(f0, 3)]);
    assert_eq!(
        count(
            &db,
            &format!(
                "SELECT count(*) FROM item WHERE burst_id = (SELECT burst_id FROM item WHERE id = {f0})"
            )
        ),
        4
    );
}

/// LIB-046, VIEW-032: the other pictures of a series go to the trash, and the user makes a new series of the main picture and another
/// photo. The Undo of the trash and a later import of one more frame with the same tag change nothing in this series. The frames
/// are in the library again. It is the same when the user made also the first series, and when the other photo is a frame that came
/// back before the Undo.
#[test]
fn an_undo_leaves_a_new_series_of_the_user() {
    use vernicia_core::series::make;
    use vernicia_core::work::Count;
    for (made, frame) in [(false, false), (true, false), (false, true)] {
        let d = dirs(&format!("burst-undo-{made}-{frame}"));
        for i in 0..4 {
            let text = format!("f{i} burst=AB12");
            put(
                &d.root,
                format!("{}/f{i}.jpg", if i < 3 { "first" } else { "second" }),
                &photo(Some(MAY_1 + i), &text),
            );
        }
        put(&d.root, "first/w.jpg", &photo(Some(MAY_1 + 500), "w"));
        let db = open(&d);
        let r = run(&db, request(d.root.join("first"), Mode::Copy));
        let [main, f1, f2, w] = ["f0", "f1", "f2", "w"].map(|n| item_of(&r, &format!("{n}.jpg")));
        assert_eq!(burst_sets(&db), [(main, vec![main, f1, f2])]);
        if made {
            make(&db, vec![main, f1, f2]).unwrap();
        }
        let (desk, count) = (Desk::none(), Count::default());
        let m = trash::trash_others(&db, &desk, main, &count).unwrap();
        let (mut ids, mut other) = (m.done, w);
        if frame {
            other = ids.remove(0);
            trash::restore(&db, &desk, &[other]).unwrap();
        }
        make(&db, vec![main, other]).unwrap();
        let series = m.series.unwrap();
        let back = trash::restore_others(&db, &desk, &ids, &series, &count).unwrap();
        assert_eq!((back.done, back.failed), (ids, vec![]));
        let new = (main, vec![main, other]);
        assert_eq!(
            burst_sets(&db),
            std::slice::from_ref(&new),
            "{made} {frame}"
        );
        run(&db, request(d.root.join("second"), Mode::Copy));
        assert!(burst_sets(&db).contains(&new), "{made} {frame}");
    }
}

/// The child of `crash_before_the_grouping`: a move of the folder below `$VERNICIA_BURST_CHILD`.
#[test]
fn burst_crash_child() {
    let Some(root) = std::env::var_os("VERNICIA_BURST_CHILD") else {
        return;
    };
    let root = PathBuf::from(root);
    let d = Dirs {
        lib: root.join("lib"),
        src: root.join("src"),
        state: root.join("state"),
        root,
    };
    let db = open(&d);
    run(&db, request(&d.src, Mode::Move));
}

/// IT-IMP-011, LIB-046: a kill between the rows and the grouping of a move. The sources are gone, so no new import
/// finds the files. The recovery at the next start groups the items of the journal rows. The control: the child
/// aborted at the failpoint, and the library has no set before the recovery.
#[cfg(feature = "it")]
#[test]
fn crash_before_the_grouping() {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;
    let d = dirs("burst-crash");
    for i in 0..3 {
        put(
            &d.src,
            format!("f{i}.jpg"),
            &photo(Some(MAY_1), &format!("f{i} sub={}", i * 100)),
        );
    }
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "burst_crash_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("VERNICIA_BURST_CHILD", &d.root)
        .env(vernicia_failpoint::ENV, "import-before-bursts")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.signal(), Some(6), "{stderr}");
    assert!(
        stderr.contains("failpoint import-before-bursts: abort"),
        "{stderr}"
    );
    for i in 0..3 {
        assert!(!d.src.join(format!("f{i}.jpg")).exists());
    }
    let db = open(&d);
    assert_eq!(count(&db, "SELECT count(*) FROM burst"), 0, "the control");
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(rec.finished, 3, "{rec:?}");
    assert_eq!(count(&db, "SELECT count(*) FROM burst"), 1);
    assert_eq!(
        count(&db, "SELECT count(*) FROM item WHERE burst_id IS NOT NULL"),
        3
    );
    assert_eq!(grid(&db).len(), 1);
    check_library(&db, &d.lib);
}

/// The RAW file of a shot for the fake media, with the perceptual hash `ph`.
fn raw_ph(ts: i64, tag: &str, ph: u64) -> Vec<u8> {
    photo_ph(Some(ts), &format!("raw {tag}"), ph)
}

/// The stack of `item`: the number and the library path of each version, and true for the current one.
fn stack_of(db: &Db, item: i64) -> Vec<(i64, String, bool)> {
    let c = db.reader().unwrap();
    let mut s = c
        .prepare(
            "SELECT v.seq, CAST(f.rel_path AS TEXT), v.id IS i.current_version_id FROM item i \
             JOIN version v ON v.item_id = i.id JOIN file f ON f.id = v.file_id WHERE i.id = ?1 ORDER BY v.seq",
        )
        .unwrap();
    s.query_map([item], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
}

/// The one photo with the JPEG `jpeg` as its original and its current version and the RAW file `raw`, both below the
/// day folder. Gives its item.
fn check_pair(db: &Db, jpeg: &str, raw: &str) -> i64 {
    let day = "2024/05/01";
    let path = format!("{day}/{jpeg}");
    let item: i64 = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT v.item_id FROM version v JOIN file f ON f.id = v.file_id WHERE f.rel_path = CAST(?1 AS BLOB)",
            [&path],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        stack_of(db, item),
        [(0, path.clone(), true), (1, format!("{day}/{raw}"), false)]
    );
    let rows = vernicia_core::grid::rows(&db.reader().unwrap(), &[item]).unwrap();
    let marks = (rows[0].versions, rows[0].raw);
    assert_eq!(marks, (1, true), "the RAW file is no version");
    let file = rows[0].file.as_ref().unwrap();
    assert_eq!(file.rel_path, Path::new(&path), "the grid shows the JPEG");
    item
}

/// IT-LIB-050, IMP-017: a RAW file and the JPEG of the same shot become one photo that shows the JPEG, in each order:
/// both in one import, the JPEG first, and the RAW file first. In copy and in move mode. `X.dng.xmp` and `X.xmp` belong
/// to the RAW file, and `X.JPG.xmp` to the JPEG. A move deletes each source. A new import finds both files as
/// duplicates of the one photo. The control: `Y.jpg`, a photo of another second, is its own item.
#[test]
fn a_raw_file_and_its_jpeg_are_one_photo() {
    let files = [
        ("X.dng", raw_ph(MAY_1, "X", 1)),
        ("X.dng.xmp", b"dng side".to_vec()),
        ("X.xmp", b"side".to_vec()),
        ("X.JPG", photo_ph(Some(MAY_1), "X", 0)),
        ("X.JPG.xmp", b"jpg side".to_vec()),
        ("Y.jpg", photo_ph(Some(MAY_1 + 5), "Y", 0)),
    ];
    for mode in [Mode::Copy, Mode::Move] {
        // The files of each import.
        for (order, parts) in [
            ("both", vec![&files[..]]),
            ("jpeg-first", vec![&files[3..], &files[..3]]),
            ("raw-first", vec![&files[..3], &files[3..]]),
        ] {
            let what = format!("{mode:?} {order}");
            let d = dirs(&format!("pair-{mode:?}-{order}"));
            let db = open(&d);
            let mut all = BTreeMap::new();
            for part in parts {
                for (rel, bytes) in part {
                    put(&d.src, rel, bytes);
                }
                all.extend(library_files(&d.src));
                let r = run(&db, request(&d.src, mode));
                assert_eq!((&r.stopped, r.counts().failed), (&None, 0), "{what} {r:#?}");
                assert!(r.possible.is_empty(), "{what} {r:#?}");
                check_library(&db, &d.lib);
                check_hashes(&d, &db, &all, &BTreeMap::new());
            }
            let left = library_files(&d.src).len();
            assert_eq!(left, if mode == Mode::Move { 0 } else { 6 }, "{what}");
            let item = check_pair(&db, "X.JPG", "X.dng");
            assert_eq!(count(&db, "SELECT count(*) FROM item"), 2, "{what}");
            let sides = rows_of(
                &db,
                "SELECT s.rel_path, f.rel_path FROM sidecar s JOIN file f ON f.id = s.file_id",
            );
            for (side, file) in [
                ("X.dng.xmp", "X.dng"),
                ("X.xmp", "X.dng"),
                ("X.JPG.xmp", "X.JPG"),
            ] {
                let at = |n: &str| format!("2024/05/01/{n}").into_bytes();
                assert_eq!(sides.get(&at(side)), Some(&at(file)), "{what} {side}");
            }
            for (rel, bytes) in &files {
                put(&d.src, rel, bytes);
            }
            let again = run(&db, request(&d.src, mode));
            for rel in ["X.dng", "X.JPG"] {
                let want = Outcome::Duplicate { item: Some(item) };
                assert_eq!(again.outcome(rel), Some(&want), "{what} {rel}");
            }
            assert_eq!(library_files(&d.src).len(), 6, "{what}");
            check_library(&db, &d.lib);
        }
    }
}

/// IT-LIB-050, LIB-015: the files that are no pair follow the other rules, and no file goes to a wrong photo. The
/// library has the JPEG files `A.jpg` and `B.jpg`. In a later import, these files stay at the source as near
/// duplicates: a RAW file with another name, a file with the name of a RAW file that is none, and a second RAW file of
/// one photo. These become their own photo: a RAW file of another second, one with a far hash, and one with other
/// milliseconds. The control: `A.arw` joins `A.jpg`.
#[test]
fn a_raw_file_of_another_shot_joins_no_photo() {
    let d = dirs("pair-controls");
    let db = open(&d);
    let first = d.root.join("first");
    put(&first, "A.jpg", &photo_ph(Some(MAY_1), "A sub=100", 0));
    put(&first, "B.jpg", &photo_ph(Some(MAY_1 + 9), "B", 0));
    let r = run(&db, request(&first, Mode::Copy));
    let (a, b) = (item_of(&r, "A.jpg"), item_of(&r, "B.jpg"));
    for (rel, bytes) in [
        ("1/A.arw", raw_ph(MAY_1, "a1 sub=100", 1)),
        ("2/A.dng", raw_ph(MAY_1, "a2", 1)),
        ("3/A.dng", raw_ph(MAY_1, "a3 sub=200", 0b1110)),
        ("4/C.dng", raw_ph(MAY_1 + 9, "c", 1)),
        ("5/B.dng", photo_ph(Some(MAY_1 + 9), "no-r", 1)),
        ("6/B.dng", raw_ph(MAY_1 + 10, "b6", 1)),
        ("7/B.dng", raw_ph(MAY_1 + 9, "b7", u64::MAX)),
    ] {
        put(&d.src, rel, &bytes);
    }
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.stopped, None, "{r:#?}");
    check_counts(&r, 7);
    assert_eq!(item_of(&r, "1/A.arw"), a);
    for (rel, item) in [("2/A.dng", a), ("4/C.dng", b), ("5/B.dng", b)] {
        assert_eq!(
            r.outcome(rel),
            Some(&Outcome::NearDuplicate { item }),
            "{rel}"
        );
        assert!(d.src.join(rel).exists(), "{rel}");
    }
    for rel in ["3/A.dng", "6/B.dng", "7/B.dng"] {
        assert!(![a, b].contains(&item_of(&r, rel)), "{rel}");
    }
    check_pair(&db, "A.jpg", "A.arw");
    assert_eq!(stack_of(&db, b).len(), 1);
    // A second JPEG with the name of the pair does not replace the first one.
    put(
        &d.src,
        "8/A.jpg",
        &photo_ph(Some(MAY_1), "small sub=100", 3),
    );
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(
        r.outcome("8/A.jpg"),
        Some(&Outcome::NearDuplicate { item: a })
    );
    check_pair(&db, "A.jpg", "A.arw");
    check_library(&db, &d.lib);
}

/// IT-LIB-050: in one folder, the names and the capture second tell the pair, also with far hashes. The controls: with
/// another second, with no RAW data or with no capture time, the two are two photos.
#[test]
fn the_names_tell_a_pair_in_one_folder() {
    let d = dirs("pair-folder");
    let db = open(&d);
    for (dir, jpeg, other) in [
        (
            "1",
            photo_ph(Some(MAY_1), "1", 0),
            raw_ph(MAY_1, "1", u64::MAX),
        ),
        (
            "2",
            photo_ph(Some(MAY_1 + 10), "2", 0),
            raw_ph(MAY_1 + 11, "2", 0),
        ),
        (
            "3",
            photo_ph(Some(MAY_1 + 20), "3", 0),
            photo_ph(Some(MAY_1 + 20), "n3", u64::MAX),
        ),
        ("4", photo(None, "4"), photo(None, "raw 4")),
    ] {
        put(&d.src, format!("{dir}/P{dir}.jpeg"), &jpeg);
        put(&d.src, format!("{dir}/P{dir}.DNG"), &other);
    }
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 8, "{r:#?}");
    check_pair(&db, "P1.jpeg", "P1.DNG");
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 7);
    check_library(&db, &d.lib);
}

/// IT-LIB-050, LIB-046: the frames of a burst have one second and near hashes. Each RAW file joins the JPEG with its
/// name, in one folder, in two folders of one import and in a later import. The set has one frame for each shot. The
/// control: a frame with only a RAW file is its own photo in the set.
#[test]
fn raw_files_of_a_burst_join_their_own_frame() {
    for tag in ["burst=U", "seq"] {
        for order in ["one-folder", "two-folders", "jpeg-first", "raw-first"] {
            let d = dirs(&format!("pair-burst-{}-{order}", tag.len()));
            let db = open(&d);
            let (jpegs, raws) = match order {
                "one-folder" => ("src", "src"),
                "two-folders" => ("src/a", "src/b"),
                _ => ("jpegs", "raws"),
            };
            let word = |i: u64| match tag {
                "seq" => format!("seq={}", i + 1),
                tag => tag.to_owned(),
            };
            for i in 0..5 {
                let raw = raw_ph(MAY_1, &format!("{i} {}", word(i)), i);
                put(&d.root.join(raws), format!("F{i}.dng"), &raw);
                if i < 4 {
                    let jpeg = photo_ph(Some(MAY_1), &format!("{i} {}", word(i)), i);
                    put(&d.root.join(jpegs), format!("F{i}.jpg"), &jpeg);
                }
            }
            for dir in match order {
                "jpeg-first" => vec![jpegs, raws],
                "raw-first" => vec![raws, jpegs],
                _ => vec!["src"],
            } {
                let r = run(&db, request(d.root.join(dir), Mode::Copy));
                assert_eq!(r.counts().duplicate, 0, "{tag} {order} {r:#?}");
            }
            for i in 0..4 {
                check_pair(&db, &format!("F{i}.jpg"), &format!("F{i}.dng"));
            }
            assert_eq!(count(&db, "SELECT count(*) FROM item"), 5, "{tag} {order}");
            let sets = burst_sets(&db);
            assert_eq!(sets.len(), 1, "{tag} {order}");
            assert_eq!(sets[0].1.len(), 5, "{tag} {order}");
            check_library(&db, &d.lib);
        }
    }
}

/// IT-LIB-050, LIB-013: other photos have the names of the pair. Both files of the pair get the same number, and also
/// the sidecar. The control: the other photos stay as they are.
#[test]
fn a_pair_with_taken_names_keeps_one_stem() {
    let d = dirs("pair-names");
    let db = open(&d);
    let first = d.root.join("first");
    put(&first, "X.jpg", &photo_ph(Some(MAY_1 + 50), "other", 0));
    run(&db, request(&first, Mode::Copy));
    put(&d.src, "X.jpg", &photo_ph(Some(MAY_1), "X", 0));
    put(&d.src, "X.dng", &raw_ph(MAY_1, "X", 0));
    put(&d.src, "X.xmp", b"side");
    let old = library_files(&d.lib);
    let sources = library_files(&d.src);
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.counts().imported, 2, "{r:#?}");
    check_pair(&db, "X-1.jpg", "X-1.dng");
    assert!(d.lib.join("2024/05/01/X-1.xmp").exists());
    check_library(&db, &d.lib);
    check_hashes(&d, &db, &sources, &old);
}

/// IT-LIB-050, IMP-018: the edits and the exports of each file of a pair go into its one stack, and the JPEG stays the
/// original and the current version. The same is true when the RAW file with an export was in the library first.
#[test]
fn versions_of_a_pair_join_its_stack() {
    let d = dirs("pair-versions");
    let db = open(&d);
    let first = d.root.join("first");
    let dng = raw_ph(MAY_1, "X", 0);
    let export = photo_ph(Some(MAY_1), "export", 0);
    put(&first, "X.dng", &dng);
    put(&first, "darktable_exported/X.jpg", &export);
    let r = run(&db, request(&first, Mode::Copy));
    let item = item_of(&r, "X.dng");
    let day = |n: &str| format!("2024/05/01/{n}");
    assert_eq!(
        stack_of(&db, item),
        [
            (0, day("X.dng"), true),
            (1, day("darktable_exported/X.jpg"), false)
        ],
        "an export is not the JPEG of the camera"
    );
    put(&d.src, "X.dng", &dng);
    put(&d.src, "X.jpg", &photo_ph(Some(MAY_1), "X", 0));
    put(&d.src, "X_modified.jpg", &photo_ph(Some(MAY_1), "Xm", 0));
    put(&d.src, "X_modified.dng", &raw_ph(MAY_1, "Xr", 0));
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 3, "{r:#?}");
    assert_eq!(
        stack_of(&db, item),
        [
            (0, day("X.jpg"), true),
            (1, day("darktable_exported/X.jpg"), false),
            (2, day("X.dng"), false),
            (3, day("X_modified.dng"), false),
            (4, day("X_modified.jpg"), false),
        ]
    );
    check_library(&db, &d.lib);
    // Control: an edit of a copy of the export goes into the stack of the RAW file. It has another stem, so it is not
    // the JPEG of the camera.
    let d = dirs("pair-versions-edit");
    let db = open(&d);
    let first = d.root.join("first");
    put(&first, "X.dng", &dng);
    put(&first, "darktable_exported/X.jpg", &export);
    let item = item_of(&run(&db, request(&first, Mode::Copy)), "X.dng");
    put(&d.src, "Z.jpg", &export);
    put(&d.src, "Z_modified.jpg", &photo_ph(Some(MAY_1), "Zm", 0));
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(item_of(&r, "Z_modified.jpg"), item);
    assert_eq!(stack_of(&db, item)[0], (0, day("X.dng"), true));
    // Both files are new, and the versions name the two of them.
    let d = dirs("pair-versions-new");
    let db = open(&d);
    for (rel, bytes) in [
        ("X.dng", dng),
        ("X.jpg", photo_ph(Some(MAY_1), "X", 0)),
        ("X_modified.dng", raw_ph(MAY_1, "Xr", 0)),
        ("X_modified.jpg", photo_ph(Some(MAY_1), "Xm", 0)),
        ("darktable_exported/X.jpg", export),
    ] {
        put(&d.src, rel, &bytes);
    }
    let r = run(&db, request(&d.src, Mode::Copy));
    let item = item_of(&r, "X.jpg");
    assert_eq!(stack_of(&db, item).len(), 5, "{r:#?}");
    assert_eq!(stack_of(&db, item)[0], (0, day("X.jpg"), true));
    check_library(&db, &d.lib);
}

/// IT-LIB-050, LIB-012, LIB-016: the trash and the restore move both files. A RAW file does not join a photo in the
/// trash: it stays at the source, and the trash keeps its photo at the next start. After *Empty trash*, a new import
/// lists both files as deleted before. *Import anyway* on each gives the one photo again, in each order.
#[test]
fn a_pair_goes_to_the_trash_and_back() {
    let (jpeg, raw) = (photo_ph(Some(MAY_1), "X", 0), raw_ph(MAY_1, "X", 0));
    for order in [["X.jpg", "X.dng"], ["X.dng", "X.jpg"]] {
        let d = dirs("pair-trash");
        let db = open(&d);
        put(&d.src, "X.jpg", &jpeg);
        put(&d.src, "X.dng", &raw);
        run(&db, request(&d.src, Mode::Copy));
        let item = check_pair(&db, "X.jpg", "X.dng");
        let files = library_files(&d.lib);
        assert_eq!(
            trash::trash(&db, &Desk::none(), &[item]).unwrap().done,
            [item]
        );
        assert!(library_files(&d.lib).is_empty());
        assert_eq!(
            trash::restore(&db, &Desk::none(), &[item]).unwrap().done,
            [item]
        );
        assert_eq!(library_files(&d.lib), files);
        check_pair(&db, "X.jpg", "X.dng");
        trash::trash(&db, &Desk::none(), &[item]).unwrap();
        db.writer()
            .call(move |c| c.execute("DELETE FROM item WHERE id = ?1", [item]))
            .recv()
            .unwrap()
            .unwrap();
        let r = run(&db, request(&d.src, Mode::Move));
        for rel in order {
            assert_eq!(r.outcome(rel), Some(&Outcome::DeletedBefore), "{rel}");
        }
        for rel in order {
            let id = import::folder_id(&d.src);
            let r = run(&db, Request::import_anyway(&d.src, id, Mode::Copy, rel));
            assert_eq!(r.counts().imported, 1, "{r:#?}");
        }
        check_pair(&db, "X.jpg", "X.dng");
        check_library(&db, &d.lib);
    }
    let d = dirs("pair-in-trash");
    let db = open(&d);
    put(&d.src, "X.jpg", &jpeg);
    let r = run(&db, request(&d.src, Mode::Move));
    let item = item_of(&r, "X.jpg");
    trash::trash(&db, &Desk::none(), &[item]).unwrap();
    put(&d.src, "X.dng", &raw);
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(r.outcome("X.dng"), Some(&Outcome::NearDuplicate { item }));
    assert!(d.src.join("X.dng").exists());
    assert_eq!(
        trash::refresh(&db, &Desk::none()).unwrap().moved,
        Default::default()
    );
    assert_eq!(
        count(&db, "SELECT count(*) FROM item WHERE trashed_at IS NULL"),
        0
    );
}

/// IT-LIB-050, IMP-050, LIB-048: adopt in place makes one photo of a pair in one folder, also when only one file has
/// its record already. After the loss of the database, the new one has the same photo. No file changes. The control:
/// the photos of an older version, one for each file, stay as they are.
#[test]
fn adopt_and_a_rebuild_find_a_pair() {
    let d = dirs("pair-adopt");
    let day = d.lib.join("2024/05/01");
    let (jpeg, raw) = (photo_ph(Some(MAY_1), "X", 0), raw_ph(MAY_1, "X", 0));
    let adopt = |db: &Arc<Db>| run(db, request(&d.lib, Mode::Adopt));
    for order in [["X.jpg", "X.dng"], ["X.dng", "X.jpg"]] {
        let _ = fs::remove_dir_all(&d.lib);
        let _ = fs::remove_dir_all(&d.state);
        fs::create_dir_all(&d.lib).unwrap();
        let db = open(&d);
        for rel in order {
            put(&day, rel, if rel == "X.jpg" { &jpeg } else { &raw });
            let r = adopt(&db);
            assert!(r.possible.is_empty(), "{r:#?}");
        }
        check_pair(&db, "X.jpg", "X.dng");
        assert_eq!(count(&db, "SELECT count(*) FROM item"), 1);
        check_library(&db, &d.lib);
    }
    let old = originals(&d.lib);
    fs::remove_dir_all(d.lib.join(".vernicia")).unwrap();
    fs::remove_dir_all(&d.state).unwrap();
    let db = open(&d);
    adopt(&db);
    check_pair(&db, "X.jpg", "X.dng");
    assert_eq!(originals(&d.lib), old);
    // Two photos, as an older version recorded them.
    db.writer()
        .call(|c| {
            c.execute_batch(
                "INSERT INTO item (kind, capture_ts, date_known, day) SELECT kind, capture_ts, 1, day FROM item; \
                 UPDATE version SET item_id = (SELECT max(id) FROM item), seq = 0 WHERE seq = 1;",
            )
        })
        .recv()
        .unwrap()
        .unwrap();
    let r = adopt(&db);
    assert_eq!(r.counts().recorded, 2, "{r:#?}");
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 2);
}

/// IT-LIB-050, IT-IMP-040: the write of the rows of a batch fails. The recovery of the batch can write the RAW file of
/// a pair, but not the other new photo. The report has the RAW file as imported into its photo, and its source stays.
/// The control: the other photo is not done.
#[test]
fn a_record_error_reports_the_raw_file_of_a_pair() {
    let d = dirs("pair-record-error");
    let db = open(&d);
    put(&d.src, "X.jpg", &photo_ph(Some(MAY_1), "X", 0));
    let item = item_of(&run(&db, request(&d.src, Mode::Move)), "X.jpg");
    put(&d.src, "X.dng", &raw_ph(MAY_1, "X", 0));
    put(&d.src, "b.jpg", &photo(Some(MAY_1 + 9), "b"));
    arm_record_failure(&db);
    let r = run(&db, request(&d.src, Mode::Move));
    disarm_record_failure(&db);
    assert!(r.stopped.is_some(), "{r:#?}");
    assert_eq!(r.outcome("X.dng"), Some(&Outcome::Imported { item }));
    assert_eq!(r.not_done, [PathBuf::from("b.jpg")]);
    check_counts(&r, 2);
    assert_eq!(library_files(&d.src).len(), 2);
    check_pair(&db, "X.jpg", "X.dng");
}

/// IT-LIB-050, IMP-013: a cancel after the JPEG of a pair is in the library and before its RAW file. In move mode, the
/// source of the RAW file stays. The next import gives the one photo.
#[test]
fn a_cancel_between_the_files_of_a_pair_loses_none() {
    let d = dirs("pair-cancel");
    let db = open(&d);
    put(&d.src, "X.jpg", &photo_ph(Some(MAY_1), "X", 0));
    // The copy of a file of more than one unit stops at a cancel.
    let mut raw = photo_ph(Some(MAY_1), "WAIT raw X", 0);
    raw.resize(1 << 20, b'r');
    put(&d.src, "X.dng", &raw);
    let sources = library_files(&d.src);
    let (media, reached, go) = gated();
    let req = request(&d.src, Mode::Move);
    let imp = import::start(Arc::clone(&db), pool(), media, req, None).unwrap();
    reached.recv_timeout(PATIENCE).unwrap();
    assert!(!d.src.join("X.jpg").exists(), "the JPEG is moved first");
    imp.cancel();
    go.send(()).unwrap();
    let r = imp.wait();
    assert!(r.cancelled);
    assert_eq!(r.not_done, [PathBuf::from("X.dng")], "{r:#?}");
    check_library(&db, &d.lib);
    check_hashes(&d, &db, &sources, &BTreeMap::new());
    run(&db, request(&d.src, Mode::Move));
    check_pair(&db, "X.jpg", "X.dng");
    check_hashes(&d, &db, &sources, &BTreeMap::new());
}

/// IT-LIB-050, IT-IMP-010, IT-IMP-011: a crash at each step of a move with the second file of a pair, then the recovery
/// and a second move. The library or the source has each file after each step, and the end is one photo that shows the
/// JPEG. `first` is in the library before the move: with none, the move has both files, and the crash comes in the
/// batch of the JPEG or in the batch of the RAW file. The control: each child stops at its failpoint.
#[cfg(feature = "it")]
#[test]
fn a_crash_at_each_step_of_a_pair_loses_no_file() {
    // The failpoint, and true when the recovery finishes the batch.
    let points = [
        ("import-after-planned", false),
        ("import-after-copy", false),
        ("import-after-flush", false),
        ("import-after-verified", false),
        ("import-after-file-link", true),
        ("import-after-link", true),
        ("import-after-renamed", true),
        ("import-after-recorded", true),
        ("import-after-source-delete", true),
    ];
    let files = [
        ("X.jpg", photo_ph(Some(MAY_1), "X", 0)),
        ("X.dng", raw_ph(MAY_1, "X", 0)),
    ];
    for (first, batch) in [(Some(0), 1), (Some(1), 1), (None, 1), (None, 2)] {
        for (point, finishes) in points {
            let what = format!("{first:?} batch {batch} {point}");
            let d = dirs("pair-crash");
            let db = open(&d);
            if let Some(i) = first {
                put(&d.src, files[i].0, &files[i].1);
                run(&db, request(&d.src, Mode::Move));
            }
            drop(db);
            let old = library_files(&d.lib);
            for (i, (rel, bytes)) in files.iter().enumerate() {
                if first != Some(i) {
                    put(&d.src, rel, bytes);
                    put(&d.src, format!("{rel}.xmp"), rel.as_bytes());
                }
            }
            let sources = library_files(&d.src);
            // The copies and the checks of the pool come to their failpoint one time for each file and each sidecar.
            let times = match (batch, point) {
                (1, _) => 1,
                (_, "import-after-copy") => 3,
                _ => 2,
            };
            crash_import_at(&d, "move", point, times);
            let db = open(&d);
            let rec = import::recover(&db, &Fake::default()).unwrap();
            assert_eq!((rec.refused, rec.waiting), (0, 0), "{what} {rec:?}");
            assert!(rec.unrecorded.is_empty(), "{what} {rec:?}");
            check_library(&db, &d.lib);
            check_hashes(&d, &db, &sources, &old);
            assert_eq!(
                count(&db, "SELECT count(*) FROM item"),
                i64::from(finishes || first.is_some() || batch == 2),
                "{what}"
            );
            if finishes && (first.is_some() || batch == 2) {
                check_pair(&db, "X.jpg", "X.dng");
            }
            let r = run(&db, request(&d.src, Mode::Move));
            assert_eq!(r.stopped, None, "{what}");
            check_pair(&db, "X.jpg", "X.dng");
            assert_eq!(count(&db, "SELECT count(*) FROM item"), 1, "{what}");
            check_library(&db, &d.lib);
            check_hashes(&d, &db, &sources, &old);
        }
    }
}

/// IT-LIB-050, LIB-012: a crash leaves a RAW file at `renamed`, and its photo goes to the trash before the recovery.
/// The RAW file becomes its own photo, and the photo stays in the trash at the next start. The control is
/// `a_crash_at_each_step_of_a_pair_loses_no_file`: with the photo out of the trash, the RAW file joins it.
#[cfg(feature = "it")]
#[test]
fn a_recovered_raw_file_leaves_the_trash_alone() {
    let d = dirs("pair-crash-trash");
    let db = open(&d);
    put(&d.src, "X.jpg", &photo_ph(Some(MAY_1), "X", 0));
    let r = run(&db, request(&d.src, Mode::Move));
    let item = item_of(&r, "X.jpg");
    drop(db);
    put(&d.src, "X.dng", &raw_ph(MAY_1, "X", 0));
    crash_import_at(&d, "move", "import-after-renamed", 1);
    let db = open(&d);
    trash::trash(&db, &Desk::none(), &[item]).unwrap();
    let rec = import::recover(&db, &Fake::default()).unwrap();
    assert_eq!(rec.finished, 1, "{rec:?}");
    assert_eq!(
        trash::refresh(&db, &Desk::none()).unwrap().moved,
        Default::default()
    );
    assert_eq!(stack_of(&db, item).len(), 1);
    assert_eq!(
        count(&db, "SELECT count(*) FROM item WHERE trashed_at IS NULL"),
        1
    );
    assert_eq!(library_files(&d.lib).len(), 1);
}

/// The stacks of the library: the file names of each item, sorted. The first one is the original.
fn stacks_of(db: &Db) -> Vec<Vec<String>> {
    let c = db.reader().unwrap();
    let mut s = c.prepare("SELECT id FROM item").unwrap();
    let ids: Vec<i64> = s
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let name = |p: String| p.rsplit('/').next().unwrap().to_owned();
    let mut out: Vec<Vec<String>> = ids
        .into_iter()
        .map(|id| stack_of(db, id).into_iter().map(|v| name(v.1)).collect())
        .collect();
    out.sort();
    out
}

/// Loses the database of `d` and makes it again from the library folder (LIB-048).
fn rebuild(d: &Dirs, db: Arc<Db>) -> Arc<Db> {
    drop(db);
    fs::remove_dir_all(d.lib.join(".vernicia")).unwrap();
    fs::remove_dir_all(&d.state).unwrap();
    let db = open(d);
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(r.stopped, None, "{r:#?}");
    db
}

/// IT-LIB-050: one source folder has 70 pairs with far hashes, so the pairs go over the batches. The order of the files
/// does not change the photos: both in one import, the JPEG files first, or the RAW files first. In copy mode and in
/// adopt in place. The control: `Z.jpg` has another second than `Z.dng`, so the two are two photos.
#[test]
fn far_pairs_of_one_folder_join_in_each_order() {
    for mode in [Mode::Copy, Mode::Adopt] {
        for first in [None, Some("jpg"), Some("dng")] {
            let what = format!("{mode:?} {first:?}");
            let d = dirs("pair-far");
            let db = open(&d);
            let (root, day) = match mode {
                Mode::Adopt => (&d.lib, "2024/05/01/"),
                _ => (&d.src, ""),
            };
            for ext in first.into_iter().chain([""]) {
                for i in 0..70 {
                    if ext != "dng" {
                        let jpeg = photo_ph(Some(MAY_1 + i), &i.to_string(), 0);
                        put(root, format!("{day}P{i}.jpg"), &jpeg);
                    }
                    if ext != "jpg" {
                        let raw = raw_ph(MAY_1 + i, &i.to_string(), u64::MAX);
                        put(root, format!("{day}P{i}.dng"), &raw);
                    }
                }
                if ext != "dng" {
                    put(
                        root,
                        format!("{day}Z.jpg"),
                        &photo_ph(Some(MAY_1 + 100), "Z", 0),
                    );
                }
                if ext != "jpg" {
                    put(root, format!("{day}Z.dng"), &raw_ph(MAY_1 + 101, "Z", 0));
                }
                let r = run(&db, request(root, mode));
                assert_eq!((&r.stopped, r.counts().failed), (&None, 0), "{what} {r:#?}");
            }
            assert_eq!(count(&db, "SELECT count(*) FROM item"), 72, "{what}");
            for i in 0..70 {
                check_pair(&db, &format!("P{i}.jpg"), &format!("P{i}.dng"));
            }
            check_library(&db, &d.lib);
        }
    }
}

/// IT-LIB-050, LIB-013, LIB-048: one file of a pair has a number in the library, because another photo or another
/// sidecar had its name. A new database after a loss has the same photos. The control: the other photos stay on their
/// own.
#[test]
fn a_rebuild_finds_a_pair_with_a_number() {
    let jpeg = photo_ph(Some(MAY_1), "X", 0);
    let raw = raw_ph(MAY_1, "X", 1);
    let other = |ext: &str| (format!("X.{ext}"), photo_ph(Some(MAY_1 + 50), "o", 0));
    // The files of the library before, then the two files of the pair in order, and the names of the pair.
    for (before, pair, names) in [
        (vec![other("dng")], ["jpg", "dng"], ["X.jpg", "X-1.dng"]),
        (vec![other("jpg")], ["dng", "jpg"], ["X-1.jpg", "X.dng"]),
        (
            vec![other("png"), ("X.xmp".into(), b"other".to_vec())],
            ["jpg", "dng"],
            ["X.jpg", "X-1.dng"],
        ),
    ] {
        let d = dirs("pair-rebuild-number");
        let db = open(&d);
        let mut parts = vec![before];
        for ext in pair {
            let bytes = if ext == "jpg" { &jpeg } else { &raw };
            let mut part = vec![(format!("X.{ext}"), bytes.clone())];
            if ext == "dng" {
                part.push(("X.xmp".into(), b"side".to_vec()));
            }
            parts.push(part);
        }
        for part in parts {
            for (name, bytes) in part {
                put(&d.src, name, &bytes);
            }
            let r = run(&db, request(&d.src, Mode::Move));
            assert_eq!(library_files(&d.src).len(), 0, "{r:#?}");
        }
        let stacks = stacks_of(&db);
        assert_eq!(stacks.len(), 2);
        assert!(
            stacks.contains(&names.map(str::to_owned).to_vec()),
            "{stacks:?}"
        );
        let db = rebuild(&d, db);
        assert_eq!(stacks_of(&db), stacks);
        check_library(&db, &d.lib);
    }
}

/// IT-LIB-050, LIB-013: a library JPEG has a number in its name. The RAW file with the name of the camera joins it in a
/// later import. The controls join no photo: a RAW file of a burst frame with a numbered name, one with another
/// sequence number, and one that fits two numbered photos.
#[test]
fn a_numbered_name_finds_its_photo_and_no_burst_frame() {
    let d = dirs("pair-number");
    let db = open(&d);
    let import = |files: &[(&str, Vec<u8>)]| {
        let _ = fs::remove_dir_all(&d.src);
        for (name, bytes) in files {
            put(&d.src, name, bytes);
        }
        let r = run(&db, request(&d.src, Mode::Copy));
        assert_eq!(r.stopped, None, "{r:#?}");
        r
    };
    import(&[("X.jpg", photo_ph(Some(MAY_1 + 50), "other", 0))]);
    let item = item_of(
        &import(&[("X.jpg", photo_ph(Some(MAY_1), "X", 0))]),
        "X.jpg",
    );
    let r = import(&[("X.dng", raw_ph(MAY_1, "X", 1))]);
    assert_eq!(item_of(&r, "X.dng"), item);
    check_pair(&db, "X-1.jpg", "X-1.dng");
    for (n, tag) in [(1, ["burst=U", "burst=U"]), (2, ["seq=1", "seq=2"])] {
        let ts = MAY_1 + 100 * n;
        let (jpeg, raw) = (format!("F{n}.jpg"), format!("F{n}-1.dng"));
        let r = import(&[(&jpeg, photo_ph(Some(ts), tag[0], 0))]);
        let frame = item_of(&r, &jpeg);
        let r = import(&[(&raw, raw_ph(ts, tag[1], 1))]);
        assert_ne!(item_of(&r, &raw), frame, "{tag:?}");
    }
    let ts = MAY_1 + 300;
    import(&[
        ("T-1.jpg", photo_ph(Some(ts), "a sub=100", 0)),
        ("T-2.jpg", photo_ph(Some(ts), "b sub=200", 0)),
    ]);
    let r = import(&[("T.dng", raw_ph(ts, "t", 1))]);
    assert!(
        matches!(r.outcome("T.dng"), Some(Outcome::NearDuplicate { .. })),
        "{r:#?}"
    );
    check_library(&db, &d.lib);
}

/// IT-LIB-050: two files that name different cameras are no pair, in one folder and in a later import. The controls
/// join: the maker in the name of the model, and the same camera.
#[test]
fn files_of_two_cameras_are_no_pair() {
    let d = dirs("pair-cameras");
    let db = open(&d);
    for (n, cam) in [(1, "cam=A7"), (2, "cam=Maker-A7"), (3, "cam=B9")] {
        let ts = MAY_1 + n * 10;
        put(
            &d.src,
            format!("P{n}.jpg"),
            &photo_ph(Some(ts), "cam=A7", 0),
        );
        put(&d.src, format!("P{n}.dng"), &raw_ph(ts, cam, u64::MAX));
        put(
            &d.root.join("jpegs"),
            format!("Q{n}.jpg"),
            &photo_ph(Some(ts + 1000), "cam=A7", 0),
        );
        put(
            &d.root.join("raws"),
            format!("Q{n}.dng"),
            &raw_ph(ts + 1000, cam, 1),
        );
    }
    run(&db, request(&d.src, Mode::Copy));
    run(&db, request(d.root.join("jpegs"), Mode::Copy));
    run(&db, request(d.root.join("raws"), Mode::Copy));
    let pair = |n: &str| vec![format!("{n}.jpg"), format!("{n}.dng")];
    let one = |n: &str| vec![n.to_owned()];
    assert_eq!(
        stacks_of(&db),
        [
            one("P3.dng"),
            pair("P1"),
            pair("P2"),
            one("P3.jpg"),
            pair("Q1"),
            pair("Q2"),
            one("Q3.jpg")
        ]
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
    );
}

/// IT-LIB-050, LIB-015: the JPEG joins its RAW file, and the hashes are far. Then a copy of the JPEG is a near
/// duplicate of the photo, in the same import and in a later one. The control: a photo with a far hash imports.
#[test]
fn a_copy_of_the_jpeg_of_a_pair_is_a_near_duplicate() {
    let d = dirs("pair-copy");
    let db = open(&d);
    put(&d.src, "X.dng", &raw_ph(MAY_1, "X", u64::MAX));
    let item = item_of(&run(&db, request(&d.src, Mode::Copy)), "X.dng");
    put(&d.src, "X.jpg", &photo_ph(Some(MAY_1), "X", 0));
    put(&d.src, "Y.jpg", &photo_ph(Some(MAY_1), "copy", 1));
    put(&d.src, "Z.jpg", &photo_ph(Some(MAY_1), "far", 0xffff_ffff));
    for _ in 0..2 {
        let r = run(&db, request(&d.src, Mode::Copy));
        assert_eq!(
            r.outcome("Y.jpg"),
            Some(&Outcome::NearDuplicate { item }),
            "{r:#?}"
        );
    }
    check_pair(&db, "X.jpg", "X.dng");
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 2);
}

/// IT-LIB-050: 64 pairs are two full batches: the JPEG files, then the RAW files. The child stops after the rows of the
/// second batch. The control: it comes to this batch.
#[cfg(feature = "it")]
#[test]
fn pairs_fill_the_batches() {
    let d = dirs("pair-batches");
    drop(open(&d));
    for i in 0..64 {
        put(
            &d.src,
            format!("P{i}.jpg"),
            &photo_ph(Some(MAY_1 + i), &i.to_string(), 0),
        );
        put(
            &d.src,
            format!("P{i}.dng"),
            &raw_ph(MAY_1 + i, &i.to_string(), 0),
        );
    }
    crash_import_at(&d, "copy", "import-after-recorded", 2);
    let db = open(&d);
    assert_eq!(count(&db, "SELECT count(*) FROM file"), 128);
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 64);
}

/// IMP-018, LIB-012: the original of an edited version is in the trash. The version stays at the source with a note,
/// and the photo stays in the trash at the next start. Adopt in place skips no file of the library, so there the
/// version is its own photo. The control: after the restore, the version joins the photo.
#[test]
fn a_version_of_a_photo_in_the_trash_stays_at_the_source() {
    let d = dirs("version-trash");
    let db = open(&d);
    let (original, edit) = (
        photo_ph(Some(MAY_1), "X", 0),
        photo_ph(Some(MAY_1), "Xm", 0),
    );
    put(&d.src, "X.jpg", &original);
    let item = item_of(&run(&db, request(&d.src, Mode::Copy)), "X.jpg");
    trash::trash(&db, &Desk::none(), &[item]).unwrap();
    put(&d.src, "X_modified.jpg", &edit);
    let r = run(&db, request(&d.src, Mode::Move));
    assert_eq!(
        r.outcome("X_modified.jpg"),
        Some(&Outcome::NearDuplicate { item }),
        "{r:#?}"
    );
    assert!(d.src.join("X_modified.jpg").exists());
    assert!(
        r.notes
            .iter()
            .any(|n| n.contains("X_modified.jpg") && n.contains("trash")),
        "{r:#?}"
    );
    let live = "SELECT count(*) FROM item WHERE trashed_at IS NULL";
    assert_eq!(
        trash::refresh(&db, &Desk::none()).unwrap().moved,
        Default::default()
    );
    assert_eq!(count(&db, live), 0);
    trash::restore(&db, &Desk::none(), &[item]).unwrap();
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(item_of(&r, "X_modified.jpg"), item);
    let d = dirs("version-trash-adopt");
    let db = open(&d);
    put(&d.src, "X.jpg", &original);
    let item = item_of(&run(&db, request(&d.src, Mode::Copy)), "X.jpg");
    trash::trash(&db, &Desk::none(), &[item]).unwrap();
    put(&d.lib, "2024/05/01/X.jpg", &original);
    put(&d.lib, "2024/05/01/X_modified.jpg", &edit);
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_ne!(item_of(&r, "2024/05/01/X_modified.jpg"), item);
    assert_eq!(count(&db, live), 1);
}

/// The mode of an import, and the name and the bytes of each file.
type Step<'a> = (Mode, Vec<(&'a str, Vec<u8>)>);

/// Imports each set of files from its own folder, one after the other.
fn import_steps(db: &Arc<Db>, d: &Dirs, steps: &[Step]) -> Vec<Report> {
    let _ = fs::remove_dir_all(d.root.join("steps"));
    let mut out = Vec::new();
    for (i, (mode, files)) in steps.iter().enumerate() {
        let src = d.root.join(format!("steps/{i}"));
        for (name, bytes) in files {
            put(&src, name, bytes);
        }
        let r = run(db, request(&src, *mode));
        assert_eq!((&r.stopped, r.counts().failed), (&None, 0), "{r:#?}");
        check_counts(&r, files.len());
        out.push(r);
    }
    check_library(db, &d.lib);
    out
}

/// IT-LIB-050: the library has the RAW file with another name. The source folder has the same RAW file with the name of
/// its JPEG. The JPEG becomes the original and the current version, also when the recovery writes its rows after a crash.
/// The control is `versions_of_a_pair_join_its_stack`: an edited version does not become the original.
#[test]
fn the_jpeg_is_the_original_with_another_name() {
    let raw = raw_ph(MAY_1, "X", 0);
    let setup = || {
        let d = dirs("pair-other-name");
        let db = open(&d);
        import_steps(&db, &d, &[(Mode::Copy, vec![("R.dng", raw.clone())])]);
        put(&d.src, "X.dng", &raw);
        put(&d.src, "X.jpg", &photo_ph(Some(MAY_1), "X", 1));
        (d, db)
    };
    let (d, db) = setup();
    run(&db, request(&d.src, Mode::Copy));
    check_pair(&db, "X.jpg", "R.dng");
    #[cfg(feature = "it")]
    {
        let (d, db) = setup();
        drop(db);
        crash_import_at(&d, "copy", "import-after-renamed", 1);
        let db = open(&d);
        assert_eq!(import::recover(&db, &Fake::default()).unwrap().finished, 1);
        check_pair(&db, "X.jpg", "R.dng");
    }
}

/// IT-LIB-050, LIB-015: the RAW file has no perceptual hash. After its JPEG joins it, a copy of the JPEG in the same
/// import is a near duplicate. The control: a photo with a far hash imports.
#[test]
fn the_jpeg_of_a_raw_file_with_no_hash_is_in_the_check() {
    let d = dirs("pair-no-hash");
    let db = open(&d);
    put(&d.src, "X.dng", &photo(Some(MAY_1), "raw X"));
    let item = item_of(&run(&db, request(&d.src, Mode::Copy)), "X.dng");
    put(&d.src, "X.jpg", &photo_ph(Some(MAY_1), "X", 0));
    put(&d.src, "Y.jpg", &photo_ph(Some(MAY_1), "copy", 1));
    put(&d.src, "Z.jpg", &photo_ph(Some(MAY_1), "far", u64::MAX));
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(
        r.outcome("Y.jpg"),
        Some(&Outcome::NearDuplicate { item }),
        "{r:#?}"
    );
    check_pair(&db, "X.jpg", "X.dng");
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 2);
}

/// IT-LIB-050, LIB-015: a photo of the library is near a RAW file, and the JPEG of the RAW file is in the same batch. The
/// RAW file waits for its JPEG and joins it. The control: a RAW file with no JPEG is a near duplicate of the library
/// photo.
#[test]
fn a_raw_file_waits_for_the_jpeg_of_its_batch() {
    let d = dirs("pair-wait");
    let db = open(&d);
    let r = import_steps(
        &db,
        &d,
        &[
            (
                Mode::Copy,
                vec![("C.jpg", photo_ph(Some(MAY_1), "c sub=2", 0))],
            ),
            (
                Mode::Copy,
                vec![
                    ("a/A.jpg", photo_ph(Some(MAY_1), "a sub=1", 0)),
                    ("b/A.dng", raw_ph(MAY_1, "a", 0)),
                    ("b/D.dng", raw_ph(MAY_1, "d", 0)),
                ],
            ),
        ],
    );
    check_pair(&db, "A.jpg", "A.dng");
    assert!(matches!(
        r[1].outcome("b/D.dng"),
        Some(Outcome::NearDuplicate { .. })
    ));
}

/// IT-LIB-050, LIB-046: a file goes into no stack of another frame because of a number in a name. The frames have near
/// hashes and one second. In each case the last file stays at the source as a near duplicate, and the photo with the
/// number has one file:
///
/// - the number is in the name of the new file, and not in the library;
/// - the other file with its name is beside it, or in another folder of the import;
/// - the photo with the name of the file has a RAW file already;
/// - the photo with the name of the file is in the trash.
///
/// The control: with no such photo or file, the RAW file joins the photo with the number.
#[test]
fn a_number_never_joins_another_frame() {
    let j = |tag: &str, ph| photo_ph(Some(MAY_1), tag, ph);
    let r = |tag: &str, ph| raw_ph(MAY_1, tag, ph);
    let (c, m) = (Mode::Copy, Mode::Move);
    let one = |n: &str| vec![n.to_owned()];
    let two = |a: &str, b: &str| vec![a.to_owned(), b.to_owned()];
    for (what, steps, file, stacks) in [
        (
            "number in the source",
            vec![
                (c, vec![("F1.jpg", j("a", 0))]),
                (m, vec![("F1-1.dng", r("b", 1))]),
            ],
            "F1-1.dng",
            vec![one("F1.jpg")],
        ),
        (
            "number in the source of a JPEG",
            vec![
                (c, vec![("F1.dng", r("a", 0))]),
                (m, vec![("F1-1.jpg", j("b", 1))]),
            ],
            "F1-1.jpg",
            vec![one("F1.dng")],
        ),
        (
            "own JPEG beside",
            vec![(
                m,
                vec![
                    ("F1-1.jpg", j("a", 0)),
                    ("F1.jpg", j("b", 1)),
                    ("F1.dng", r("c", 1)),
                ],
            )],
            "F1.dng",
            vec![one("F1-1.jpg")],
        ),
        (
            "own RAW file beside",
            vec![
                (c, vec![("F1-1.dng", r("a sub=1", 0))]),
                (
                    m,
                    vec![("F1.jpg", j("b", 1)), ("F1.dng", r("c sub=2", u64::MAX))],
                ),
            ],
            "F1.jpg",
            vec![one("F1-1.dng"), one("F1.dng")],
        ),
        (
            "full",
            vec![
                (
                    c,
                    vec![
                        ("F1.jpg", j("a sub=1", 0)),
                        ("F1.dng", r("a", 0)),
                        ("F1-1.jpg", j("b sub=2", 1)),
                    ],
                ),
                (m, vec![("F1.dng", r("a2", 0))]),
            ],
            "F1.dng",
            vec![one("F1-1.jpg"), two("F1.jpg", "F1.dng")],
        ),
        (
            "full, with a second JPEG",
            vec![
                (
                    c,
                    vec![
                        ("F1.jpg", j("a sub=1", 0)),
                        ("F1.dng", r("a", 0)),
                        ("F1-1.dng", r("b sub=2", 1)),
                    ],
                ),
                (m, vec![("F1.jpg", j("a2", 0))]),
            ],
            "F1.jpg",
            vec![one("F1-1.dng"), two("F1.jpg", "F1.dng")],
        ),
    ] {
        let d = dirs("pair-frames");
        let db = open(&d);
        let last = import_steps(&db, &d, &steps).pop().unwrap();
        assert_eq!(stacks_of(&db), stacks, "{what} {last:#?}");
        let near = matches!(last.outcome(file), Some(Outcome::NearDuplicate { .. }));
        assert!(near, "{what} {last:#?}");
        let left = d.root.join(format!("steps/{}", steps.len() - 1)).join(file);
        assert!(left.exists(), "{what}");
    }
    // The JPEG comes from another folder of the same import, before or after its RAW file.
    for (jpeg, raw) in [("a/F1.jpg", "b/F1.dng"), ("b/F1.jpg", "a/F1.dng")] {
        let d = dirs("pair-frames-folders");
        let db = open(&d);
        let r = import_steps(
            &db,
            &d,
            &[
                (c, vec![("F1-1.jpg", j("a sub=1", 0))]),
                (c, vec![(jpeg, j("b sub=2", 1)), (raw, r("c", 1))]),
            ],
        );
        let stacks = stacks_of(&db);
        assert!(stacks.contains(&one("F1-1.jpg")), "{stacks:?} {r:#?}");
    }
    let d = dirs("pair-frames-trash");
    let db = open(&d);
    let first = vec![("F1.jpg", j("a sub=1", 0)), ("F1-1.jpg", j("b sub=2", 1))];
    let r1 = import_steps(&db, &d, &[(c, first)]);
    trash::trash(&db, &Desk::none(), &[item_of(&r1[0], "F1.jpg")]).unwrap();
    // The files of the trash are not in the folders of `check_library`.
    put(&d.src, "F1.dng", &r("a", 0));
    let r2 = run(&db, request(&d.src, m));
    assert!(d.src.join("F1.dng").exists());
    assert!(
        matches!(r2.outcome("F1.dng"), Some(Outcome::NearDuplicate { .. })),
        "{r2:#?}"
    );
    assert_eq!(stack_of(&db, item_of(&r1[0], "F1-1.jpg")).len(), 1);
    // The control.
    let d = dirs("pair-frames-control");
    let db = open(&d);
    import_steps(
        &db,
        &d,
        &[
            (c, vec![("F1-1.jpg", j("a", 0))]),
            (m, vec![("F1.dng", r("a", 1))]),
        ],
    );
    assert_eq!(stacks_of(&db), [two("F1-1.jpg", "F1-1.dng")]);
}

/// IT-LIB-050, LIB-048: a new database after a loss. `X.dng` belongs to `X.jpg`, and `X-1.dng` is another frame with no
/// JPEG. The equal names go first, so `X-1.dng` does not take the place of `X.dng`.
#[test]
fn a_rebuild_joins_equal_names_first() {
    for ph in [0, u64::MAX] {
        let d = dirs("pair-rebuild-first");
        let db = open(&d);
        let day = d.lib.join("2024/05/01");
        put(&day, "X.jpg", &photo_ph(Some(MAY_1), "X", 0));
        put(&day, "X.dng", &raw_ph(MAY_1, "X", ph));
        put(&day, "X-1.dng", &raw_ph(MAY_1, "frame", 1));
        run(&db, request(&d.lib, Mode::Adopt));
        assert_eq!(stacks_of(&db), [vec!["X-1.dng"], vec!["X.jpg", "X.dng"]]);
    }
}

/// MED-031: the values of a video in the rows. The capture time is the date with its own clock, else the time of the
/// name, else the header in the time zone of the system. A video is no frame of a burst, no near duplicate, and no
/// photo with no perceptual hash. The rebuild of the database gives the same rows.
#[test]
fn videos_get_their_date_and_length() {
    let d = dirs("videos");
    let db = open(&d);
    let local: i64 = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT CAST(strftime('%s', ?1, 'unixepoch', 'localtime') AS INTEGER)",
            [MAY_1],
            |r| r.get(0),
        )
        .unwrap();
    let vid = |line: &str| format!("FAKE {line}\n").into_bytes();
    put(
        &d.src,
        "a.mov",
        &vid(&format!("{MAY_1} a vid=5:83400 burst=B sub=1 seq=1")),
    );
    put(
        &d.src,
        "b.jpg",
        &vid(&format!("{MAY_1} b ph=1 burst=B sub=2 seq=2")),
    );
    put(
        &d.src,
        "VID_20240501_120001.mp4",
        &vid(&format!("- c vid={}:-", MAY_1 - 7200)),
    );
    put(&d.src, "d.mp4", &vid(&format!("- d vid={MAY_1}:1000")));
    put(&d.src, "e.mp4", &vid("- e vid=-:1000"));
    put(&d.src, "f.mp4", b"BAD");
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().imported, 6, "{r:?}");
    assert_eq!((r.bursts.len(), r.possible.len()), (0, 0));
    type Item = (String, String, i64, bool, Option<f64>, String);
    let items = |db: &Db| -> Vec<Item> {
        let c = db.reader().unwrap();
        let mut s = c
            .prepare(
                "SELECT f.name, i.kind, i.capture_ts, i.date_known, i.duration, CAST(f.rel_path AS TEXT) FROM item i \
                 JOIN version v ON v.item_id = i.id JOIN file f ON f.id = v.file_id ORDER BY f.name",
            )
            .unwrap();
        s.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap()
    };
    let got = items(&db);
    let short: Vec<_> = got
        .iter()
        .map(|i| (i.0.as_str(), i.1.as_str(), i.3.then_some(i.2), i.4))
        .collect();
    let want = [
        ("VID_20240501_120001.mp4", "video", Some(MAY_1 + 1), None),
        ("a.mov", "video", Some(MAY_1), Some(83.4)),
        ("b.jpg", "photo", Some(MAY_1), None),
        ("d.mp4", "video", Some(local), Some(1.0)),
        ("e.mp4", "video", None, Some(1.0)),
        ("f.mp4", "video", None, None),
    ];
    assert_eq!(short, want);
    assert_eq!(got[1].5, "2024/05/01/a.mov");
    assert_eq!(got[4].5, "undated/e.mp4");
    // The video and the photo of the same second are next to each other in the grid.
    let c = db.reader().unwrap();
    let order: Vec<i64> = vernicia_core::grid::entries(&c)
        .unwrap()
        .iter()
        .map(|e| e.id)
        .collect();
    let rows = vernicia_core::grid::rows(&c, &order).unwrap();
    let at = |n: &str| {
        let is = |f: &vernicia_core::grid::FileRef| f.rel_path.ends_with(n);
        rows.iter()
            .position(|r| r.file.as_ref().is_some_and(is))
            .unwrap()
    };
    assert_eq!(at("a.mov").abs_diff(at("b.jpg")), 1);
    let row = &rows[at("a.mov")];
    assert_eq!((row.video, row.seconds, row.frames), (true, Some(83), 0));
    drop(c);
    // A second import finds each video by its hash.
    let r = run(&db, request(&d.src, Mode::Copy));
    assert_eq!(r.counts().duplicate, 6, "{r:?}");
    assert!(!r.notes.iter().any(|n| n.contains("perceptual")), "{r:?}");
    // A new database of the same library.
    db.library_id().unwrap();
    drop(db);
    fs::remove_file(d.lib.join(".vernicia/vernicia.db")).unwrap();
    let db = open_how(&d, How::Rebuild).unwrap();
    let r = run(&db, request(&d.lib, Mode::Adopt));
    assert_eq!(r.counts().imported, 6, "{r:?}");
    let again =
        |v: Vec<Item>| -> Vec<_> { v.into_iter().map(|i| (i.0, i.1, i.3, i.4, i.5)).collect() };
    let times = |v: &[Item]| -> Vec<i64> { v.iter().filter(|i| i.3).map(|i| i.2).collect() };
    assert_eq!(times(&items(&db)), times(&got));
    assert_eq!(again(items(&db)), again(got));
}

/// MED-030: a Matroska, WebM or AVI video stays at the source with its own reason. A sidecar and an export of a stem that
/// a photo and a video share go to the photo.
#[test]
fn later_videos_and_shared_stems() {
    let d = dirs("later-videos");
    let db = open(&d);
    put(&d.src, "a.mkv", b"\x1a\x45\xdf\xa3 matroska");
    put(&d.src, "b.avi", b"RIFF\x10\0\0\0AVI LIST");
    put(&d.src, "c.txt", b"a text");
    let ts = MAY_1;
    put(
        &d.src,
        "IMG_1.MOV",
        format!("FAKE {ts} m vid=-:1\n").as_bytes(),
    );
    put(&d.src, "IMG_1.NEF", format!("FAKE {ts} n raw\n").as_bytes());
    put(&d.src, "IMG_1.xmp", b"<x/>");
    put(
        &d.src,
        "IMG_2.MOV",
        format!("FAKE {ts} v vid=-:1\n").as_bytes(),
    );
    put(&d.src, "IMG_2.heic", format!("FAKE {ts} h\n").as_bytes());
    put(&d.src, "IMG_2.xmp", b"<y/>");
    put(
        &d.src,
        "darktable_exported/IMG_1.png",
        format!("FAKE {ts} e\n").as_bytes(),
    );
    let r = run(&db, request(&d.src, Mode::Copy));
    let why = |n: &str| {
        let e = r.entries.iter().find(|e| e.path == Path::new(n)).unwrap();
        e.outcome.clone()
    };
    assert_eq!(why("a.mkv"), Outcome::Skipped(Skip::LaterVideo));
    assert_eq!(why("b.avi"), Outcome::Skipped(Skip::LaterVideo));
    assert_eq!(why("c.txt"), Outcome::Skipped(Skip::Unsupported));
    let nef = r
        .entries
        .iter()
        .find(|e| e.path == Path::new("IMG_1.NEF"))
        .unwrap();
    assert_eq!(nef.sidecars, [PathBuf::from("IMG_1.xmp")]);
    assert_eq!(why("darktable_exported/IMG_1.png"), nef.outcome);
    assert_ne!(why("IMG_1.MOV"), nef.outcome);
    // The two files of a Live Photo are two items.
    let sides = |n: &str| {
        let e = r.entries.iter().find(|e| e.path == Path::new(n)).unwrap();
        e.sidecars.clone()
    };
    assert_eq!(sides("IMG_2.heic"), [PathBuf::from("IMG_2.xmp")]);
    assert!(sides("IMG_2.MOV").is_empty());
    assert_ne!(item_of(&r, "IMG_2.heic"), item_of(&r, "IMG_2.MOV"));
}

/// LIB-050, MED-031: a video with the name of a JPEG is no part of a RAW+JPEG pair, in each order and in one import. The
/// control: a photo with this name and this second joins the RAW file.
#[test]
fn a_video_with_the_name_of_a_jpeg_joins_no_raw_file() {
    let jpg = |word: &str| [JPEG, format!("FAKE {MAY_1} j {word}\n").as_bytes()].concat();
    let raw = raw_ph(MAY_1, "r", 0);
    for (word, items) in [("vid=-:1000", 2), ("ph=0", 1)] {
        for order in [
            &[&["jpg"][..], &["dng"]][..],
            &[&["dng"], &["jpg"]],
            &[&["jpg", "dng"]],
        ] {
            let d = dirs("pair-video");
            let db = open(&d);
            for part in order {
                for ext in *part {
                    let bytes = if *ext == "jpg" { &jpg(word) } else { &raw };
                    put(&d.src, format!("F.{ext}"), bytes);
                }
                run(&db, request(&d.src, Mode::Copy));
            }
            let stacks = stacks_of(&db);
            assert_eq!(stacks.len(), items, "{word} {order:?} {stacks:?}");
            let db = rebuild(&d, db);
            assert_eq!(stacks_of(&db).len(), items, "rebuild {word} {order:?}");
        }
    }
}

/// IMP-018: an export of a picture is no version of a video. With only a video of its stem, it is its own photo, and the
/// report names it. The control: an exported video is a version of the video.
#[test]
fn an_export_is_no_version_of_a_video() {
    let d = dirs("export-video");
    let db = open(&d);
    let fake = |tag: &str| format!("FAKE {MAY_1} {tag}\n").into_bytes();
    put(&d.src, "IMG_1.MOV", &fake("m vid=-:1"));
    put(&d.src, "darktable_exported/IMG_1.jpg", &fake("e"));
    put(&d.src, "darktable_exported/IMG_1.mp4", &fake("v vid=-:1"));
    let r = run(&db, request(&d.src, Mode::Copy));
    let video = item_of(&r, "IMG_1.MOV");
    assert_ne!(item_of(&r, "darktable_exported/IMG_1.jpg"), video);
    assert_eq!(item_of(&r, "darktable_exported/IMG_1.mp4"), video);
    let note = "darktable_exported/IMG_1.jpg: an edited version or an export with no original";
    assert!(r.notes.iter().any(|n| n.starts_with(note)), "{r:#?}");
}

/// LIB-050, LIB-013: a video with the stem of a JPEG does not hide the JPEG from its RAW file with a number in the
/// library. The rebuild finds the pair again. The control: the same files with no video.
#[test]
fn a_video_does_not_stop_a_pair_with_a_number() {
    for video in [false, true] {
        let d = dirs("pair-number-video");
        let db = open(&d);
        let other = photo_ph(Some(MAY_1 + 50), "o", 0);
        for files in [
            vec![("X.dng", other)],
            vec![("X.dng", raw_ph(MAY_1, "X", 1))],
            vec![("X.jpg", photo_ph(Some(MAY_1), "X", 0))],
        ] {
            let _ = fs::remove_dir_all(&d.src);
            for (name, bytes) in &files {
                put(&d.src, name, bytes);
                if video && *name == "X.jpg" {
                    put(
                        &d.src,
                        "X.mov",
                        format!("FAKE {MAY_1} m vid=-:1\n").as_bytes(),
                    );
                }
            }
            run(&db, request(&d.src, Mode::Copy));
        }
        let stacks = stacks_of(&db);
        let pair = ["X-1.jpg", "X-1.dng"].map(str::to_owned).to_vec();
        assert!(stacks.contains(&pair), "{video} {stacks:?}");
        assert_eq!(stacks.len(), 2 + usize::from(video), "{video} {stacks:?}");
        let db = rebuild(&d, db);
        assert_eq!(stacks_of(&db), stacks, "{video}");
        // The same for library files that have only the number on the RAW file, which an earlier adopt took.
        let d = dirs("pair-number-video-adopt");
        put(&d.lib, "2024/05/01/X-1.dng", &raw_ph(MAY_1, "X", 1));
        let db = open(&d);
        run(&db, request(&d.lib, Mode::Adopt));
        put(&d.lib, "2024/05/01/X.jpg", &photo_ph(Some(MAY_1), "X", 0));
        if video {
            let mov = format!("FAKE {MAY_1} m vid=-:1\n");
            put(&d.lib, "2024/05/01/X.mov", mov.as_bytes());
        }
        run(&db, request(&d.lib, Mode::Adopt));
        let stacks = stacks_of(&db);
        let pair = ["X.jpg", "X-1.dng"].map(str::to_owned).to_vec();
        assert!(stacks.contains(&pair), "adopt {video} {stacks:?}");
        assert_eq!(
            stacks.len(),
            1 + usize::from(video),
            "adopt {video} {stacks:?}"
        );
    }
}

/// IT-LIB-051: the import of an unknown photo from the trash. The library gets a copy with the first name, and then the file and its
/// info file leave the trash. A neighbour in the trash that looks like an edited version stays there and does not join the photo.
/// A photo that the library has already, and a file that is no photo, stay in the trash with a reason. A file that a program has
/// open for a write at the import, or after it, also stays. The imported photos are in no group.
#[test]
fn an_import_from_the_trash_takes_the_file_out_of_it() {
    let d = dirs("from-trash");
    let db = open(&d);
    let first = photo(Some(MAY_1), "first");
    put(&d.src, "first.jpg", &first);
    run(&db, request(&d.src, Mode::Copy));
    let trash_dir = d.root.join("data/Trash");
    let toss = |name: &str, from: &str, bytes: &[u8]| {
        put(&trash_dir, format!("files/{name}"), bytes);
        let text = format!("[Trash Info]\nPath=/x/{from}\nDeletionDate=2026-01-02T03:04:05\n");
        put(
            &trash_dir,
            format!("info/{name}.trashinfo"),
            text.as_bytes(),
        );
    };
    let new = photo(Some(MAY_1), "new");
    toss("a.2.jpg", "a.jpg", &new);
    toss(
        "a.2_modified.jpg",
        "a_modified.jpg",
        &photo(Some(MAY_1), "edited"),
    );
    toss("same.jpg", "same.jpg", &first);
    toss("text.jpg", "text.jpg", b"no photo");
    toss("half.jpg", "half.jpg", &photo(Some(MAY_1), "half"));
    toss("late.jpg", "late.jpg", &photo(Some(MAY_1), "late"));
    let writer = |name: &str| {
        let path = trash_dir.join("files").join(name);
        fs::File::options().append(true).open(path).unwrap()
    };
    let page = trash::open(
        &db,
        &Desk::new(d.root.join("data"), None),
        &Default::default(),
        &mut Default::default(),
    );
    let page = page.unwrap().unwrap();
    let import = |name: &str| {
        let i = page.entries.iter().position(|e| e.name == name).unwrap();
        let report = run(&db, page.import(i).unwrap());
        assert_eq!(report.entries.len(), 1, "{report:#?}");
        trash::imported(&db, &page, i, &report)
    };
    assert_eq!(import("a.jpg"), Ok(()));
    assert_eq!(fs::read(d.lib.join("2024/05/01/a.jpg")).unwrap(), new);
    assert!(import("same.jpg").unwrap_err().contains("same content"));
    assert_eq!(
        import("text.jpg").unwrap_err(),
        "vernicia cannot read this file"
    );
    let half = writer("half.jpg");
    assert_eq!(
        import("half.jpg").unwrap_err(),
        "another program writes this file now, or it wrote it some seconds ago. Try again when it is ready"
    );
    drop(half);
    let i = page.entries.iter().position(|e| e.name == "late.jpg");
    let report = run(&db, page.import(i.unwrap()).unwrap());
    let late = writer("late.jpg");
    assert_eq!(
        trash::imported(&db, &page, i.unwrap(), &report).unwrap_err(),
        "the library has the picture now, but the file stays in the trash: another program writes it now"
    );
    drop(late);
    let left = |dir: &str| library_files(&trash_dir.join(dir)).len();
    assert_eq!((left("files"), left("info")), (5, 5));
    assert!(!trash_dir.join("files/a.2.jpg").exists());
    assert!(!trash_dir.join("info/a.2.jpg.trashinfo").exists());
    assert_eq!(library_files(&d.lib).len(), 3);
    check_library(&db, &d.lib);
    // EVT-030: only the first import has a group.
    let groups = groups(&db);
    assert_eq!((groups.len(), groups[0].pictures), (1, 1));
}

/// IMP-041: the report opens a source file again only while it is the file that the import read. A new file at the name, a
/// change with the old size and time, a symlink at the name or in the path, a path out of the folder and another source folder
/// each give an error. The open changes nothing. Control: the file that did not change opens and has its bytes.
#[test]
fn the_report_opens_only_the_file_that_the_import_read() {
    use std::io::Read;
    use vernicia_core::db::Kind;
    let d = dirs("open_source");
    let db = open(&d);
    import_old_file(&d, &db);
    let same = photo(Some(MAY_1), "old");
    for rel in [
        "a/same.jpg",
        "a/new.jpg",
        "a/other.jpg",
        "a/link.jpg",
        "a/gone.jpg",
    ] {
        set_old_time(&put(&d.src, rel, &same));
    }
    put(&d.src, "notes.txt", b"no photo");
    let req = request(&d.src, Mode::Copy);
    let (dir, id) = (req.source.clone(), req.source_id);
    let r = run(&db, req);
    let file = |rel: &str| {
        let e = r.entries.iter().find(|e| e.path == Path::new(rel)).unwrap();
        assert!(matches!(e.outcome, Outcome::Duplicate { .. }), "{e:?}");
        e.file.expect("the identity of a file that the import read")
    };
    let kind = |rel: &str, file: Option<&import::SourceFile>| {
        let r = import::open_source(&dir, id, Path::new(rel), file);
        r.map(drop).map_err(|e| e.kind)
    };
    let was = file("a/same.jpg");
    let before = fs::metadata(d.src.join("a/same.jpg")).unwrap();
    let (mut f, now) = import::open_source(&dir, id, Path::new("a/same.jpg"), Some(&was)).unwrap();
    let mut bytes = Vec::new();
    f.read_to_end(&mut bytes).unwrap();
    assert_eq!(
        (bytes, now, now.size),
        (same.clone(), was, same.len() as u64)
    );
    let after = fs::metadata(d.src.join("a/same.jpg")).unwrap();
    assert_eq!(after.modified().unwrap(), before.modified().unwrap());

    // The same bytes and the same time, in another file. The old file stays, so its inode number is not free.
    let new = d.src.join("a/new.jpg");
    fs::rename(&new, d.root.join("old.jpg")).unwrap();
    set_old_time(&put(&d.src, "a/new.jpg", &same));
    assert_eq!(
        kind("a/new.jpg", Some(&file("a/new.jpg"))),
        Err(Kind::Unsafe)
    );
    assert_eq!(kind("a/new.jpg", None), Ok(()));
    put(
        &d.src,
        "a/other.jpg",
        b"longer than before, so the size is another one",
    );
    assert_eq!(
        kind("a/other.jpg", Some(&file("a/other.jpg"))),
        Err(Kind::Unsafe)
    );
    let link = d.src.join("a/link.jpg");
    fs::remove_file(&link).unwrap();
    std::os::unix::fs::symlink("same.jpg", &link).unwrap();
    assert_eq!(
        kind("a/link.jpg", Some(&file("a/link.jpg"))),
        Err(Kind::Unsafe)
    );
    assert_eq!(kind("a/link.jpg", None), Err(Kind::Unsafe));
    std::os::unix::fs::symlink("a", d.src.join("b")).unwrap();
    assert_eq!(kind("b/same.jpg", Some(&was)), Err(Kind::Io));
    assert_eq!(kind("../src/a/same.jpg", None), Err(Kind::Io));
    fs::remove_file(d.src.join("a/gone.jpg")).unwrap();
    assert_eq!(kind("a/gone.jpg", None), Err(Kind::Io));

    // Another folder at the path, with the same file.
    fs::rename(&d.src, d.root.join("moved")).unwrap();
    fs::create_dir_all(d.src.join("a")).unwrap();
    fs::hard_link(d.root.join("moved/a/same.jpg"), d.src.join("a/same.jpg")).unwrap();
    assert_eq!(kind("a/same.jpg", Some(&was)), Err(Kind::Io));
}

/// The groups of the last imports, newest first.
fn groups(db: &Db) -> Vec<vernicia_core::grid::Import> {
    vernicia_core::grid::imports(&db.reader().unwrap()).unwrap()
}

/// The cells of the group `id`.
fn cells(db: &Db, id: i64) -> Vec<i64> {
    let e = vernicia_core::grid::import_entries(&db.reader().unwrap(), id).unwrap();
    e.iter().map(|e| e.id).collect()
}

fn exec(db: &Db, sql: impl Into<String>) {
    let sql = sql.into();
    let r = db.writer().call(move |c| c.execute_batch(&sql)).recv();
    r.unwrap().unwrap();
}

/// Imports one new picture with this tag and gives its item.
fn import_one(d: &Dirs, db: &Arc<Db>, tag: &str) -> i64 {
    let src = d.root.join("one").join(tag);
    put(&src, format!("{tag}.jpg"), &photo(Some(MAY_1), tag));
    item_of(&run(db, request(src, Mode::Copy)), &format!("{tag}.jpg"))
}

/// IT-EVT-030: 21 imports with one new picture each, then one with duplicates only. The last 20 groups stay, newest first, also
/// after a restart, and no picture goes.
#[test]
fn the_last_20_imports_are_groups() {
    let d = dirs("groups");
    let db = open(&d);
    let items: Vec<i64> = (0..21)
        .map(|i| import_one(&d, &db, &format!("n{i}")))
        .collect();
    let again = run(&db, request(d.root.join("one/n0"), Mode::Copy));
    assert_eq!(
        (again.counts().duplicate, again.group.unwrap().id),
        (1, None)
    );
    let all = groups(&db);
    let first: Vec<Vec<i64>> = all.iter().map(|g| g.first.clone()).collect();
    let want: Vec<Vec<i64>> = items[1..].iter().rev().map(|i| vec![*i]).collect();
    assert_eq!(first, want);
    assert!(
        all.iter()
            .all(|g| g.pictures == 1 && cells(&db, g.id) == g.first)
    );
    assert!(all.is_sorted_by(|a, b| a.started_ts >= b.started_ts));
    assert_eq!(count(&db, "SELECT count(*) FROM item"), 21);
    check_library(&db, &d.lib);
    drop(db);
    assert_eq!(groups(&open(&d)), all);
}

/// EVT-030: a wrong clock and a full list of crafted groups do not delete the group of the import that runs.
#[test]
fn the_order_of_the_groups_is_not_the_clock() {
    let d = dirs("groups-clock");
    let db = open(&d);
    for i in 0..30 {
        exec(
            &db,
            format!(
                "INSERT INTO import_group (started_ts) VALUES ({})",
                i64::MAX - i
            ),
        );
    }
    let item = import_one(&d, &db, "a");
    assert_eq!(count(&db, "SELECT count(*) FROM import_group"), 20);
    let all = groups(&db);
    assert_eq!(
        (all.len(), &all[0].first),
        (1, &vec![item]),
        "an empty group does not show"
    );
}

/// EVT-030: a group with all its pictures in the trash does not show, and a restore brings it back, but not after 20 newer
/// groups. A hidden picture does not count.
#[test]
fn a_restore_brings_the_group_back() {
    let d = dirs("groups-trash");
    let db = open(&d);
    let old = import_one(&d, &db, "old");
    let item = import_one(&d, &db, "a");
    let was = groups(&db);
    let trash = |i| assert_eq!(trash::trash(&db, &Desk::none(), &[i]).unwrap().done, [i]);
    let restore = |i| assert_eq!(trash::restore(&db, &Desk::none(), &[i]).unwrap().done, [i]);
    trash(old);
    trash(item);
    assert_eq!(groups(&db), []);
    restore(item);
    restore(old);
    assert_eq!(groups(&db), was);
    exec(&db, format!("UPDATE item SET hidden = 1 WHERE id = {item}"));
    assert_eq!(groups(&db), was[1..]);
    trash(old);
    for i in 0..19 {
        import_one(&d, &db, &format!("n{i}"));
    }
    restore(old);
    assert_eq!(groups(&db).len(), 19, "the old one is number 21");
    assert!(!groups(&db).iter().any(|g| g.first == [old]));
    // The delete of the last picture takes the group.
    let last = groups(&db)[0].clone();
    exec(
        &db,
        format!("DELETE FROM item WHERE id = {}", last.first[0]),
    );
    assert_eq!(
        count(
            &db,
            &format!("SELECT count(*) FROM import_group WHERE id = {}", last.id)
        ),
        0
    );
}

/// EVT-030: each frame of a burst counts, and the burst is one cell. A new version of a picture of the library is no new picture.
#[test]
fn a_group_counts_pictures_and_not_cells() {
    let d = dirs("groups-burst");
    let db = open(&d);
    let frame = |i: i64| photo(Some(MAY_1), &format!("f{i} sub={}", i * 150));
    for i in 0..3 {
        put(&d.root, format!("card1/f{i}.jpg"), &frame(i));
    }
    put(
        &d.root,
        "card1/late.jpg",
        &photo_ph(Some(MAY_1 + 9), "late", 1),
    );
    let r = run(&db, request(d.root.join("card1"), Mode::Copy));
    let (cover, late) = (item_of(&r, "f0.jpg"), item_of(&r, "late.jpg"));
    let one = groups(&db);
    assert_eq!((one.len(), one[0].pictures), (1, 4));
    assert_eq!(cells(&db, one[0].id), [late, cover]);
    assert_eq!(one[0].first, [late, cover]);
    // Two new frames of the same burst: their group shows the burst.
    for i in 3..5 {
        put(&d.root, format!("card2/f{i}.jpg"), &frame(i));
    }
    run(&db, request(d.root.join("card2"), Mode::Copy));
    let two = groups(&db);
    assert_eq!((two[0].pictures, cells(&db, two[0].id)), (2, vec![cover]));
    assert_eq!(two[1..], one);
    // The RAW file of a picture of the library.
    put(&d.root, "card3/late.dng", &raw_ph(MAY_1 + 9, "late raw", 1));
    let r = run(&db, request(d.root.join("card3"), Mode::Copy));
    assert_eq!(item_of(&r, "late.dng"), late, "control");
    assert_eq!(groups(&db), two);
    // A RAW file and its JPEG in one import are one picture.
    put(&d.root, "card4/p.dng", &raw_ph(MAY_1 + 99, "p raw", 1));
    put(
        &d.root,
        "card4/p.jpg",
        &photo_ph(Some(MAY_1 + 99), "p jpg", 1),
    );
    let r = run(&db, request(d.root.join("card4"), Mode::Copy));
    assert_eq!(r.counts().imported, 2, "control");
    assert_eq!(groups(&db)[0].pictures, 1);
}

/// EVT-030: the folders of one import and *Import anyway* use the group of their report. A group with this id and another time is
/// the one of another import. No group: a request without one, and a rebuild.
#[test]
fn a_report_has_one_group() {
    let d = dirs("groups-report");
    let db = open(&d);
    let other = import_one(&d, &db, "other");
    let go = |tag: &str, group| {
        let src = d.root.join(tag);
        put(&src, "p.jpg", &photo(Some(MAY_1), tag));
        let r = run(
            &db,
            Request {
                group,
                ..request(src, Mode::Copy)
            },
        );
        (item_of(&r, "p.jpg"), r.group)
    };
    let (a, group) = go(
        "a",
        Some(import::Group {
            id: None,
            started_ts: 5,
        }),
    );
    let (b, same) = go("b", group);
    assert_eq!(same, group);
    let (none, no) = go("none", None);
    assert_eq!(no, None);
    let now = groups(&db);
    assert_eq!((now[0].pictures, now[0].started_ts, now.len()), (2, 5, 2));
    assert_eq!(cells(&db, now[0].id), [a, b]);
    // The id of another import, as a restored database can give it.
    let wrong = import::Group {
        id: Some(now[1].id),
        started_ts: 5,
    };
    let (c, new) = go("c", Some(wrong));
    let now = groups(&db);
    assert_eq!(new.unwrap().id, Some(now[0].id));
    let all: Vec<_> = now.iter().map(|g| g.first.clone()).collect();
    assert_eq!(all, [vec![c], vec![a, b], vec![other]]);
    assert!(!all.concat().contains(&none));
}

/// EVT-030, B7: the job of the journal names the group of another import. The recovery makes a new group with the time of the job.
/// Control: with the right time, the picture goes into that group. A job of an older version has no group.
#[test]
fn the_recovery_does_not_trust_the_group_of_a_job() {
    for (what, set, want) in [
        ("right", "group_id = 1, group_ts = 5", vec![2]),
        ("wrong time", "group_id = 1, group_ts = 6", vec![1, 1]),
        ("no such group", "group_id = 99, group_ts = 5", vec![1, 1]),
        ("before the first picture", "group_ts = 6", vec![1, 1]),
        ("old job", "group_id = 1", vec![1]),
    ] {
        let d = dirs("groups-job");
        let db = open(&d);
        import_one(&d, &db, "other");
        exec(&db, "UPDATE import_group SET started_ts = 5");
        let there = photo(Some(MAY_1), "there");
        put(&d.lib, "2024/05/01/there.jpg", &there);
        craft_renamed_rows(&db, vec![(b"2024/05/01/there.jpg".to_vec(), sha(&there))]);
        exec(&db, format!("UPDATE import_job SET {set}"));
        let rec = import::recover(&db, &Fake::default()).unwrap();
        assert_eq!(rec.finished, 1, "{what}: {rec:?}");
        let now = groups(&db);
        let counts: Vec<u64> = now.iter().map(|g| g.pictures).collect();
        assert_eq!(counts, want, "{what}");
        assert_eq!(count(&db, "SELECT count(*) FROM import_job"), 0, "{what}");
    }
}
