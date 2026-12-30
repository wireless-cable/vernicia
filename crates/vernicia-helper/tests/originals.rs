//! IT-LIB-010: no operation of vernicia changes an original. A fixture library of real JPEG files goes through each
//! operation that exists, with the real sandboxed helper for the thumbnail, the probe and the full image. After each
//! operation, each original has the same bytes, size, modification time and permission bits.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::num::NonZero;
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use vernicia_core::db::{Db, Edit, Origin, apply_edit};
use vernicia_core::import::{self, Media, Mode, Probe, ProbeError, Request};
use vernicia_core::pool::{Class, Pool};
use vernicia_core::thumbs::{self, GenError, Generator, Source, THUMB_EDGE, Thumb, Thumbs};
use vernicia_core::trash::{self, Desk};
use vernicia_core::{grid, item};
use vernicia_platform::helper::HelperProc;
use vernicia_proto::Role;
use vernicia_testkit::library::{Shot, make};

/// A guard against a hang. No pass waits for this time.
const LIMIT: Duration = Duration::from_secs(60);

struct Slot(HelperProc);

impl Generator for Slot {
    fn thumb(&mut self, file: BorrowedFd<'_>, edge: u32) -> Result<Thumb, GenError> {
        let (jpeg, phash) = self.0.thumb(file, edge).unwrap().unwrap();
        Ok(Thumb { jpeg, phash })
    }
}

fn helper() -> HelperProc {
    let log = Box::new(|| Box::new(|_: &[u8]| {}) as Box<dyn FnMut(&[u8]) + Send>);
    let bin = Path::new(env!("CARGO_BIN_EXE_vernicia-helper"));
    HelperProc::new(bin, &[], Role::Image, log).unwrap()
}

/// Each file is damaged, so the import takes it with no metadata (MED-004).
struct Damaged;

impl Media for Damaged {
    fn probe(&self, _: &File) -> Result<Probe, ProbeError> {
        Err(ProbeError::Damaged("test".into()))
    }
}

/// The bytes, the size, the modification time and the permission bits.
type State = (Vec<u8>, u64, i64, i64, u32);

/// Adds each file below `dir` to `out`, without `.vernicia`. The key is the path below `root`.
fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, State>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let m = fs::symlink_metadata(&p).unwrap();
        if m.is_dir() {
            if !p.ends_with(".vernicia") {
                walk(root, &p, out);
            }
        } else {
            let state = (
                fs::read(&p).unwrap(),
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.mode(),
            );
            out.insert(p.strip_prefix(root).unwrap().to_owned(), state);
        }
    }
}

fn files(root: &Path) -> BTreeMap<PathBuf, State> {
    let mut out = BTreeMap::new();
    walk(root, root, &mut out);
    out
}

const fn shot(name: &'static str, capture: i64, burst: Option<&'static str>) -> Shot {
    Shot {
        name,
        capture,
        seed: 0,
        burst,
    }
}

/// IT-LIB-010. The control: the edits, the trash and the thumbnails have their effect, so each operation ran. The
/// trash and the restore move the whole file (LIB-012).
#[test]
fn no_operation_changes_an_original() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("originals");
    let _ = fs::remove_dir_all(&root);
    let (lib, state) = (root.join("lib"), root.join("state"));
    const DAY: i64 = 19_860 * 86_400;
    let shots = [
        shot("a.jpg", DAY, None),
        shot("d.jpg", DAY + 200, None),
        shot("d_modified.jpg", DAY + 200, None),
        shot("b1.jpg", DAY + 300, Some("FIX-1")),
        shot("b2.jpg", DAY + 301, Some("FIX-1")),
    ];
    let report = make(&lib, &root.join("src"), &state, &shots);
    assert_eq!(report.counts().imported, 5, "{report:?}");
    // Other permission bits than the umask gives to a new file.
    for (i, rel) in files(&lib).keys().enumerate() {
        let mode = [0o400, 0o640, 0o755][i % 3];
        fs::set_permissions(lib.join(rel), fs::Permissions::from_mode(mode)).unwrap();
    }
    let before = files(&lib);
    assert_eq!(before.len(), 5);
    // Each original is the same. An import can add a file.
    let same = |what: &str| {
        let now = files(&lib);
        for (rel, was) in &before {
            let is = now
                .get(rel)
                .unwrap_or_else(|| panic!("{what}: {rel:?} is gone"));
            assert!(is.0 == was.0, "{what}: the bytes of {rel:?} changed");
            let meta = |s: &State| (s.1, s.2, s.3, s.4);
            assert_eq!(meta(is), meta(was), "{what}: {rel:?}");
        }
        now.len()
    };

    let db = Arc::new(Db::open_at(&lib, &state).unwrap());
    import::recover(&db, &Damaged).unwrap();
    trash::refresh(&db, &Desk::none()).unwrap();
    same("open and recovery");

    let reader = db.reader().unwrap();
    let ids: Vec<i64> = grid::entries(&reader)
        .unwrap()
        .iter()
        .map(|e| e.id)
        .collect();
    let rows = grid::rows(&reader, &ids).unwrap();
    assert_eq!(rows.len(), 3);
    same("grid");

    let pool = Arc::new(Pool::with_helpers(vec![Slot(helper())]).unwrap());
    let cache = Thumbs::open(&root.join("cache"), thumbs::DEFAULT_CAP, pool).unwrap();
    let lib_fd = Arc::new(db.library_fd().unwrap());
    let mut viewer = helper();
    for row in &rows {
        let file = row.file.clone().unwrap();
        let (tx, rx) = mpsc::channel();
        cache.request(
            file.sha256,
            Source::Below {
                root: Arc::clone(&lib_fd),
                rel: file.rel_path.clone(),
                size: file.size,
                mtime_ns: file.mtime_ns,
            },
            Class::VisibleThumbnail,
            move |r| tx.send(r).unwrap(),
        );
        let thumb = rx.recv_timeout(LIMIT).unwrap().unwrap();
        viewer
            .decode_cached(&[&thumb.jpeg], THUMB_EDGE, THUMB_EDGE)
            .unwrap()
            .unwrap();
        same("thumbnail");

        assert!(item::details(&reader, row.id).unwrap().is_some());
        let f = item::open(lib_fd.as_fd(), &file).unwrap();
        let probe = viewer.probe(f.as_fd()).unwrap().unwrap();
        viewer.full(f.as_fd(), probe.size).unwrap().unwrap();
        same("view");
    }

    let id = ids[0];
    for edit in [
        Edit::Title(Some("title".into())),
        Edit::Description(Some("text".into())),
        Edit::Rating(4),
        Edit::Favourite(true),
        Edit::Tags(vec!["tag".into()]),
        Edit::Hidden(true),
        Edit::Hidden(false),
    ] {
        let what = format!("{edit:?}");
        let done = db
            .writer()
            .call(move |c| apply_edit(c, id, &edit, Origin::Owner, None))
            .recv()
            .unwrap()
            .unwrap();
        assert!(done.is_some(), "{what}");
        same(&what);
    }

    // The imports: first the sources of the originals as duplicates, then a new file in copy mode and in move mode,
    // then an adopt that reads each file of the library.
    let more = root.join("more");
    fs::create_dir_all(&more).unwrap();
    for (i, (rel, mode)) in [
        (root.join("src"), Mode::Copy),
        (more.clone(), Mode::Copy),
        (more.clone(), Mode::Move),
        (lib.clone(), Mode::Adopt),
    ]
    .into_iter()
    .enumerate()
    {
        fs::write(more.join("a.jpg"), format!("new {i}")).unwrap();
        let r = import::start(
            Arc::clone(&db),
            Arc::new(Pool::new(NonZero::new(2).unwrap()).unwrap()),
            Arc::new(Damaged),
            Request::new(&rel, import::folder_id(&rel), mode),
            None,
        )
        .unwrap()
        .wait();
        assert_eq!(r.stopped, None);
        let n = same(&format!("import {mode:?} of {}", rel.display()));
        assert_eq!(n, [5, 6, 7, 7][i], "{r:?}");
    }

    let moved = trash::trash(&db, &Desk::none(), &ids).unwrap();
    assert_eq!(moved.done, ids);
    let left = files(&lib);
    for row in &rows {
        assert!(!left.contains_key(&row.file.as_ref().unwrap().rel_path));
    }
    trash::refresh(&db, &Desk::none()).unwrap();
    assert_eq!(trash::restore(&db, &Desk::none(), &ids).unwrap().done, ids);
    same("trash and restore");
}
