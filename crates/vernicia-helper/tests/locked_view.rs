//! VLT-023: the files of the locked view go to the real sandboxed helper as sealed memory, with no name on a disk. A
//! close of the view ends a helper that hangs or works.

use std::fs;
use std::io::Write;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use vernicia_core::db::Db;
use vernicia_core::grid::FileRef;
use vernicia_core::pool::Pool;
use vernicia_core::thumbs::{DEFAULT_CAP, GenError, Generator, Thumb, Thumbs};
use vernicia_core::vault::moves::{self, Stop};
use vernicia_core::vault::slots::{FreePassword, new_lock, prepare_library};
use vernicia_core::vault::view::View;
use vernicia_core::vault::{Key, SecretString};
use vernicia_core::{grid, item};
use vernicia_platform::helper::{HelperProc, LogFactory, PrivateHelper};
use vernicia_platform::outbuf::{InputBuf, SealError};
use vernicia_proto::{Role, Size};
use vernicia_testkit::library::{NoMedia, SIZE, Shot, make};

struct Slot(HelperProc);

impl Generator for Slot {
    fn thumb(&mut self, file: BorrowedFd<'_>, edge: u32) -> Result<Thumb, GenError> {
        let (jpeg, phash) = self.0.thumb(file, edge).unwrap().unwrap();
        Ok(Thumb { jpeg, phash })
    }
}

fn quiet_log() -> LogFactory {
    Box::new(|| Box::new(|_: &[u8]| {}))
}

fn program() -> &'static Path {
    Path::new(env!("CARGO_BIN_EXE_vernicia-helper"))
}

/// A library with one locked picture, and its open view.
fn view(name: &str) -> (PathBuf, View, FileRef) {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("locked-view-{name}"));
    let _ = fs::remove_dir_all(&root);
    let dir = |n: &str| root.join(n);
    let shot = Shot {
        name: "a.jpg",
        capture: 1_714_564_800,
        seed: 1,
        burst: None,
    };
    make(&dir("lib"), &dir("src"), &dir("state"), &[shot]);
    let db = Db::open_at(&dir("lib"), &dir("state")).unwrap();
    // The app makes the id at the open.
    db.library_id().unwrap();
    let pool = Arc::new(
        Pool::with_helpers(vec![Slot(
            HelperProc::new(program(), &[], Role::Image, quiet_log()).unwrap(),
        )])
        .unwrap(),
    );
    let thumbs = Thumbs::open(&dir("cache"), DEFAULT_CAP, pool).unwrap();
    let dotv = fs::File::open(dir("lib/.vernicia")).unwrap();
    let never = Arc::new(AtomicBool::new(false));
    let free = FreePassword::check(None, SecretString::from("the password"), &never).unwrap();
    let prepare = || prepare_library(&db, &thumbs, &never);
    let key = new_lock(dotv.as_fd(), &Key::generate(), free, &prepare, &never).unwrap();
    let ids: Vec<_> = {
        let c = db.reader().unwrap();
        grid::entries(&c).unwrap().iter().map(|e| e.id).collect()
    };
    let r = moves::lock(&db, &thumbs, &NoMedia, &key.opened, &ids, &Stop::default());
    assert_eq!(r.done.len(), 1, "{r:?}");
    let (view, found) = View::open(&db, key.opened.key, Arc::default()).unwrap();
    assert!(found.complete && found.items == 1);
    let file = {
        let c = view.db().reader().unwrap();
        let id = grid::entries(&c).unwrap()[0].id;
        item::details(&c, id).unwrap().unwrap().file.unwrap()
    };
    (root, view, file)
}

/// The helper decodes the thumbnail and the full picture from sealed memory, also in the state of the process where
/// nobody can read its memory.
#[test]
fn the_helper_reads_a_locked_picture_from_sealed_memory() {
    use rustix::process::{DumpableBehavior, set_dumpable_behavior};
    let (root, view, file) = view("decode");
    set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
    let mut h = PrivateHelper::new(program(), view.stop()).unwrap();
    let thumb = view.thumb(&file, InputBuf::new).unwrap().seal().unwrap();
    let px = h.thumbs(vec![thumb], 512, 512).unwrap().unwrap();
    assert!(px[0].1.iter().any(|b| *b != 0));

    let full = view.file(&file, InputBuf::new).unwrap().seal().unwrap();
    let info = h.probe(&full).unwrap().unwrap();
    let size = Size {
        width: SIZE.0,
        height: SIZE.1,
    };
    assert_eq!(info.size, size);
    let (got, px) = h.full(&full, size).unwrap().unwrap();
    assert_eq!((got, px.len() as u32), (size, size.width * size.height * 4));
    set_dumpable_behavior(DumpableBehavior::Dumpable).unwrap();
    assert!(view.close(|| drop(h)));
    drop(view);
    fs::remove_dir_all(root).unwrap();
}

/// A buffer takes exactly its length.
#[test]
fn an_input_buffer_has_its_exact_length() {
    let mut b = InputBuf::new(4).unwrap();
    b.write_all(b"abc").unwrap();
    assert!(b.write_all(b"de").is_err());
    assert!(matches!(b.seal(), Err(SealError::Size(3))));
    let mut b = InputBuf::new(4).unwrap();
    b.write_all(b"abcd").unwrap();
    b.seal().unwrap();
}

/// A close while a helper of the view hangs, and while it uses the CPU as a long decode: the request ends, the process
/// is gone, and the close is complete.
#[test]
#[cfg(feature = "it")]
fn a_close_ends_a_helper_that_works() {
    use std::sync::mpsc;
    use vernicia_platform::helper::{DECODE_DEADLINE_MAX, ProcError};
    for action in ["hang", "busy"] {
        let (root, view, _) = view(action);
        let (tx, rx) = mpsc::channel();
        let log: LogFactory = Box::new(move || {
            let tx = tx.clone();
            Box::new(move |l: &[u8]| drop(tx.send(l.to_vec())))
        });
        let args = ["--it-ping", action];
        let mut h = PrivateHelper::with_args(program(), &args, Some(log), view.stop()).unwrap();
        let work = std::thread::spawn(move || h.ping(DECODE_DEADLINE_MAX));
        // The helper tells that the action starts. Both print this word.
        while !rx.recv().unwrap().ends_with(b"hang") {}
        let ended = view.close(|| {
            let (r, pid) = work.join().unwrap();
            assert!(matches!(r, Err(ProcError::Stopped)), "{r:?}");
            assert_eq!(pid, None, "the helper is gone");
        });
        assert!(ended, "{action}");
        assert!(view.db().reader().is_err());
        drop(view);
        fs::remove_dir_all(root).unwrap();
    }
}

/// No line of a helper of the view goes to the log. In the control, the same lines go to the sink of a normal log.
#[test]
#[cfg(feature = "it")]
fn the_log_has_no_line_of_a_helper_of_the_view() {
    let lines = |log: &str| {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "log_child", "--ignored"])
            .args(["--nocapture", "--test-threads=1"])
            .env("VERNICIA_TEST_LOG", log)
            .output()
            .unwrap();
        let all = [out.stdout, out.stderr].concat();
        let text = String::from_utf8_lossy(&all).into_owned();
        assert!(out.status.success() && text.contains("1 passed"), "{text}");
        text.contains("line 7")
    };
    assert!(lines("control"));
    assert!(!lines("view"));
}

#[test]
#[ignore = "the child of the_log_has_no_line_of_a_helper_of_the_view"]
#[cfg(feature = "it")]
fn log_child() {
    use vernicia_core::log::HelperLog;
    let normal: LogFactory = Box::new(|| {
        let mut l = HelperLog::new("control");
        Box::new(move |line: &[u8]| drop(l.accept(line)))
    });
    let log = (std::env::var("VERNICIA_TEST_LOG").as_deref() == Ok("control")).then_some(normal);
    let args = ["--it-ping", "log"];
    let mut h = PrivateHelper::with_args(program(), &args, log, &Arc::default()).unwrap();
    let (r, pid) = h.ping(vernicia_platform::helper::DEADLINE);
    assert!(r.unwrap().result().is_ok() && pid.is_some());
}
