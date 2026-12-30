//! The request `Motion` (LIB-047) through `HelperProc` and the real sandboxed helper. With the feature `it`: a helper
//! that sends a hostile reply, crashes or hangs.

use std::fs::{self, File};
use std::io::{Seek, SeekFrom};
use std::num::NonZero;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::Duration;
use vernicia_core::db::Db;
use vernicia_core::import::{self, MediaKind, Probe, ProbeError};
use vernicia_core::pool::Pool;
use vernicia_core::thumbs;
use vernicia_core::vault::Key;
use vernicia_core::vault::moves;
use vernicia_core::vault::slots::{FreePassword, new_lock, prepare_library};
use vernicia_core::vault::view::View;
use vernicia_platform::helper::{DEADLINE, HelperProc, ProcError};
use vernicia_proto::{Motion, Role};
use vernicia_testkit::fixtures::{
    Exif, Fixtures, VideoSpec, damaged, jpeg_bytes, motion_jpeg, motion_xmp, mp4, png_bytes,
    samsung_trailer, video_bytes,
};

fn slot(args: &[&str]) -> HelperProc {
    let bin = Path::new(env!("CARGO_BIN_EXE_vernicia-helper"));
    let sink = Box::new(|| Box::new(|_: &[u8]| {}) as _);
    HelperProc::new(bin, args, Role::Image, sink).unwrap()
}

fn open(fx: &Fixtures, name: &str, bytes: &[u8]) -> File {
    File::open(fx.write(name, bytes).unwrap()).unwrap()
}

/// The result for `file` with its own size. It is not a `Sandbox` or `Internal` reply.
fn motion(p: &mut HelperProc, file: &File, timeout: Duration) -> Result<Motion, ProcError> {
    p.motion(file.as_fd(), file.metadata().unwrap().len(), timeout)
        .map(Result::unwrap)
}

/// A motion photo with the structure of a Samsung phone and `before` at the start of its packet, and its part.
fn photo(before: &str) -> (Vec<u8>, Motion) {
    let video = mp4(&[
        (b"ftyp", b"mp42\0\0\0\0isommp42"),
        (b"mdat", &[0x5a; 300]),
        (b"moov", &[0x11; 64]),
    ]);
    let trailer = samsung_trailer(&[(0x0a01, b"Image_UTC_Data", b"1700000000000")]);
    let back = video.len() + trailer.len();
    let items = [
        ("image/jpeg", "Primary", "0", "0"),
        ("video/mp4", "MotionPhoto", &back.to_string(), "0"),
    ];
    let xmp = before.to_owned() + &motion_xmp(&items, "1500000");
    let file = motion_jpeg(&jpeg_bytes(8, 8, &Exif::default()), &xmp, &video, &trailer);
    let part = Motion::Part {
        offset: (file.len() - back) as u64,
        len: video.len() as u64,
        still_us: Some(1_500_000),
    };
    (file, part)
}

/// The real helper for the import and the thumbnails.
struct Helper(std::sync::Mutex<HelperProc>);

impl vernicia_core::import::Media for Helper {
    fn probe(&self, file: &File) -> Result<Probe, ProbeError> {
        let mut h = self.0.lock().unwrap();
        let info = h.probe(file.as_fd()).unwrap().unwrap();
        let video = info.video.is_some();
        let motion = motion(&mut h, file, DEADLINE).unwrap();
        Ok(Probe {
            kind: if video {
                MediaKind::Video
            } else {
                MediaKind::Photo
            },
            format: "image".into(),
            phash: None,
            subsec_ms: None,
            burst_id: None,
            seq_no: None,
            info,
            motion,
        })
    }
}

impl thumbs::Generator for Helper {
    fn thumb(
        &mut self,
        file: BorrowedFd<'_>,
        edge: u32,
    ) -> Result<thumbs::Thumb, thumbs::GenError> {
        let (jpeg, phash) = self.0.lock().unwrap().thumb(file, edge).unwrap().unwrap();
        Ok(thumbs::Thumb { jpeg, phash })
    }
}

/// LIB-047, VLT-001, VLT-004: a live picture of a Samsung phone goes through the import with the real helper, into a
/// picture lock and out again. It keeps its bytes with the video part, and the position of the part in its row.
#[test]
fn a_live_picture_goes_into_a_lock_and_back() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("live-lock");
    let _ = fs::remove_dir_all(&root);
    let (lib, src) = (root.join("lib"), root.join("src"));
    fs::create_dir_all(&lib).unwrap();
    fs::create_dir_all(&src).unwrap();
    let (bytes, part) = photo("");
    fs::write(src.join("live.jpg"), &bytes).unwrap();
    let db = Arc::new(Db::open_at(&lib, &root.join("state")).unwrap());
    let helper = || Helper(slot(&[]).into());
    let pool = Arc::new(Pool::with_helpers(vec![helper()]).unwrap());
    let cache = thumbs::Thumbs::open(&root.join("cache"), thumbs::DEFAULT_CAP, pool).unwrap();
    // As the program does at each open: it stores the id.
    cache.set_place(thumbs::Place::new(&lib, &db.library_id().unwrap()));
    let jobs = Arc::new(Pool::new(NonZero::new(2).unwrap()).unwrap());
    let req = import::Request::new(&src, import::folder_id(&src), import::Mode::Copy);
    let r = import::start(db.clone(), jobs, Arc::new(helper()), req, None);
    assert_eq!(r.unwrap().wait().counts().imported, 1);
    // The path, and the video part.
    let row = || {
        let c = db.reader().unwrap();
        c.query_row(
            "SELECT v.item_id, CAST(f.rel_path AS TEXT), f.motion_offset, f.motion_len, f.motion_still_us \
             FROM file f JOIN version v ON v.file_id = f.id",
            [],
            |r| {
                let part = Motion::Part {
                    offset: r.get::<_, i64>(2)? as u64,
                    len: r.get::<_, i64>(3)? as u64,
                    still_us: r.get(4)?,
                };
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, part))
            },
        )
    };
    let (item, rel, found) = row().unwrap();
    assert_eq!(found, part);
    let dotv = File::open(lib.join(".vernicia")).unwrap();
    let no = Arc::new(AtomicBool::new(false));
    let free = FreePassword::check(None, String::from("the live password").into(), &no).unwrap();
    let prepare = || prepare_library(&db, &cache, &no);
    let opened = new_lock(dotv.as_fd(), &Key::generate(), free, &prepare, &no)
        .unwrap()
        .opened;
    let stop = moves::Stop::default();
    let m = moves::lock(&db, &cache, &helper(), &opened, &[item], &stop);
    assert_eq!(m.done.len(), 1, "{m:?}");
    assert!(!lib.join(&rel).exists());
    assert!(row().is_err(), "no row");
    let m = moves::unlock(&db, &cache, &opened.key, &[m.done[0].1], &stop);
    assert_eq!(m.done.len(), 1, "{m:?}");
    let (_, now, found) = row().unwrap();
    assert_eq!((now, found), (rel.clone(), part));
    assert_eq!(fs::read(lib.join(rel)).unwrap(), bytes);
    let _ = fs::remove_dir_all(&root);
}

/// VLT-001, VLT-004, MED-031: a video goes into a picture lock and out again. It keeps its bytes, its kind and its length.
/// The cache gets no request for a thumbnail, so it keeps no failed mark: a later version makes the thumbnail.
#[test]
fn a_video_goes_into_a_lock_and_back() {
    let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join("video-lock");
    let _ = fs::remove_dir_all(&root);
    let (lib, src) = (root.join("lib"), root.join("src"));
    fs::create_dir_all(&lib).unwrap();
    fs::create_dir_all(&src).unwrap();
    let bytes = video_bytes(&VideoSpec::default());
    fs::write(src.join("VID_20250412_152030.mp4"), &bytes).unwrap();
    let db = Arc::new(Db::open_at(&lib, &root.join("state")).unwrap());
    let helper = || Helper(slot(&[]).into());
    let asked = Arc::new(AtomicBool::new(false));
    let pool = Arc::new(Pool::with_helpers(vec![Asked(asked.clone())]).unwrap());
    let cache = thumbs::Thumbs::open(&root.join("cache"), thumbs::DEFAULT_CAP, pool).unwrap();
    cache.set_place(thumbs::Place::new(&lib, &db.library_id().unwrap()));
    let jobs = Arc::new(Pool::new(NonZero::new(2).unwrap()).unwrap());
    let req = import::Request::new(&src, import::folder_id(&src), import::Mode::Copy);
    let r = import::start(db.clone(), jobs, Arc::new(helper()), req, None);
    assert_eq!(r.unwrap().wait().counts().imported, 1);
    let row = || {
        let c = db.reader().unwrap();
        c.query_row(
            "SELECT i.id, CAST(f.rel_path AS TEXT), i.kind, i.duration, i.capture_ts FROM item i \
             JOIN version v ON v.item_id = i.id JOIN file f ON f.id = v.file_id",
            [],
            |r| {
                let values: (String, f64, i64) = (r.get(2)?, r.get(3)?, r.get(4)?);
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, values))
            },
        )
    };
    let (item, rel, values) = row().unwrap();
    assert_eq!(rel, "2025/04/12/VID_20250412_152030.mp4");
    assert_eq!(values, ("video".into(), 83.4, 1_744_471_230));
    let dotv = File::open(lib.join(".vernicia")).unwrap();
    let no = Arc::new(AtomicBool::new(false));
    let free = FreePassword::check(None, String::from("the video password").into(), &no).unwrap();
    let prepare = || prepare_library(&db, &cache, &no);
    let opened = new_lock(dotv.as_fd(), &Key::generate(), free, &prepare, &no)
        .unwrap()
        .opened;
    let stop = moves::Stop::default();
    let m = moves::lock(&db, &cache, &helper(), &opened, &[item], &stop);
    assert_eq!(m.done.len(), 1, "{m:?}");
    assert!(!lib.join(&rel).exists());
    assert!(row().is_err(), "no row");
    // The locked view has the kind and the length too.
    let (view, _) = View::open(&db, opened.key.clone(), Arc::default()).unwrap();
    let id = view.entries().unwrap()[0].id;
    let rows = vernicia_core::grid::rows(&view.db().reader().unwrap(), &[id]).unwrap();
    assert_eq!((rows[0].video, rows[0].seconds), (true, Some(83)));
    drop(view);
    let m = moves::unlock(&db, &cache, &opened.key, &[m.done[0].1], &stop);
    assert_eq!(m.done.len(), 1, "{m:?}");
    let (_, now, again) = row().unwrap();
    assert_eq!((now, again), (rel.clone(), values));
    assert_eq!(fs::read(lib.join(rel)).unwrap(), bytes);
    assert!(!asked.load(std::sync::atomic::Ordering::Relaxed));
    let _ = fs::remove_dir_all(&root);
}

/// A generator that keeps whether the cache asked for a thumbnail.
struct Asked(Arc<AtomicBool>);

impl thumbs::Generator for Asked {
    fn thumb(&mut self, _: BorrowedFd<'_>, _: u32) -> Result<thumbs::Thumb, thumbs::GenError> {
        self.0.store(true, std::sync::atomic::Ordering::Relaxed);
        Err(thumbs::GenError::File("no picture".into()))
    }
}

/// The sandboxed helper finds the part, also in a packet near the size of a segment with thousands of attributes.
/// The request does not move the file offset of the main process. Controls: a PNG, a JPEG with no packet and an empty
/// file have no part.
#[test]
fn it_lib_047_motion_op() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let (good, part) = photo("");
    let mut file = open(&fx, "good.jpg", &good);
    file.seek(SeekFrom::Start(5)).unwrap();
    assert_eq!(motion(&mut p, &file, DEADLINE).unwrap(), part);
    assert_eq!(file.stream_position().unwrap(), 5);

    let attrs: String = (0..6_000).map(|i| format!(" a{i:x}=\"\"")).collect();
    let (large, part) = photo(&format!("<a{attrs}/>"));
    let file = open(&fx, "large.jpg", &large);
    assert_eq!(motion(&mut p, &file, DEADLINE).unwrap(), part);

    let jpeg = jpeg_bytes(8, 8, &Exif::default());
    for (name, bytes) in [("png", png_bytes(8, 8)), ("jpeg", jpeg), ("empty", vec![])] {
        let file = open(&fx, name, &bytes);
        assert_eq!(
            motion(&mut p, &file, DEADLINE).unwrap(),
            Motion::None,
            "{name}"
        );
    }
}

/// 20 cut motion photos use one helper process: a damaged part is an `Ok` reply.
#[test]
fn a_damaged_part_keeps_the_helper() {
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let (good, part) = photo("");
    let file = open(&fx, "good.jpg", &good);
    assert_eq!(motion(&mut p, &file, DEADLINE).unwrap(), part);
    let pid = p.pid().unwrap();
    for i in 1..=20 {
        let file = open(&fx, "cut.jpg", &good[..good.len() - 10 * i]);
        let got = motion(&mut p, &file, DEADLINE).unwrap();
        assert!(
            matches!(&got, Motion::Damaged(t) if t.contains("MP4 header")),
            "{i}: {got:?}"
        );
    }
    for (name, bytes) in damaged(&good) {
        let file = open(&fx, "damaged.jpg", &bytes);
        motion(&mut p, &file, DEADLINE).unwrap_or_else(|e| panic!("{name}: {e:?}"));
    }
    assert_eq!(p.pid(), Some(pid));
}

/// A part that is inside the file of the helper, and not inside the size that the main process gives. The helper ends,
/// and the next request works. Control: the exact end of the part as the size.
#[test]
fn the_size_of_the_main_process_decides() {
    use vernicia_platform::helper::MOTION_STOPPED;
    let fx = Fixtures::new().unwrap();
    let mut p = slot(&[]);
    let (good, part) = photo("");
    let file = open(&fx, "good.jpg", &good);
    let Motion::Part { offset, len, .. } = part else {
        unreachable!()
    };
    let end = offset + len;
    assert_eq!(
        p.motion(file.as_fd(), end, DEADLINE).unwrap(),
        Ok(part.clone())
    );
    for size in [end - 1, 0] {
        let got = p.motion(file.as_fd(), size, DEADLINE).unwrap().unwrap();
        assert_eq!(got, Motion::Damaged(MOTION_STOPPED.into()));
        assert_eq!(p.pid(), None);
        assert_eq!(motion(&mut p, &file, DEADLINE).unwrap(), part);
    }
}

/// A request that does not go out is an error, not a damaged part: it says nothing about the file.
#[test]
fn a_usage_error_is_not_a_damaged_part() {
    let fx = Fixtures::new().unwrap();
    let path = fx.write("rw.jpg", &photo("").0).unwrap();
    let file = File::options().read(true).write(true).open(path).unwrap();
    let got = motion(&mut slot(&[]), &file, DEADLINE);
    assert!(matches!(got, Err(ProcError::Usage(_))), "{got:?}");
}

#[cfg(feature = "it")]
mod it {
    use super::*;
    use std::time::Instant;
    use vernicia_platform::helper::MOTION_STOPPED;
    use vernicia_proto::ErrKind;

    /// The result of the helper reply `action` for a file of 1000 bytes. Then the same slot must probe the next file
    /// and find its part. A good reply keeps the helper, and each other reply ends it.
    fn hostile(action: &str, timeout: Duration) -> Motion {
        let fx = Fixtures::new().unwrap();
        let mut p = slot(&["--it-motion", action]);
        let (good, part) = photo("");
        let next = open(&fx, "next.jpg", &good);
        // The helper runs before the hostile request, so a short deadline is not the deadline of a start.
        assert_eq!(motion(&mut p, &next, DEADLINE).unwrap(), part, "{action}");
        let pid = p.pid();
        let file = open(&fx, "hostile", &[b'!'; 1000]);
        let got = motion(&mut p, &file, timeout).unwrap();
        let stopped = got == Motion::Damaged(MOTION_STOPPED.into());
        assert_eq!(p.pid(), if stopped { None } else { pid }, "{action}");
        assert!(p.probe(next.as_fd()).unwrap().is_ok(), "{action}");
        assert_eq!(motion(&mut p, &next, DEADLINE).unwrap(), part, "{action}");
        got
    }

    /// The first bytes of the file, which the main process reads itself, decide whether it is a video. A helper that says
    /// something else ends. Control: the same files with a good helper.
    #[test]
    fn a_probe_that_lies_about_a_video_is_a_bad_reply() {
        let fx = Fixtures::new().unwrap();
        let video = video_bytes(&VideoSpec::default());
        for (name, bytes) in [("a.jpg", photo("").0), ("a.mp4", video)] {
            let file = open(&fx, name, &bytes);
            assert!(slot(&[]).probe(file.as_fd()).unwrap().is_ok(), "{name}");
            let mut p = slot(&["--it-probe-lie"]);
            let got = p.probe(file.as_fd());
            assert!(matches!(got, Err(ProcError::Reply(_))), "{name}: {got:?}");
            assert_eq!(p.pid(), None, "{name}");
        }
    }

    /// Each bad reply of a helper gives a damaged part with the fixed text. Controls: the replies at each bound.
    #[test]
    fn a_hostile_motion_reply_is_a_damaged_part() {
        let part = |offset, len, still_us| Motion::Part {
            offset,
            len,
            still_us,
        };
        for (action, want) in [
            ("none", Motion::None),
            ("1:16", part(1, 16, None)),
            ("984:16", part(984, 16, None)),
            ("1:999:600000000", part(1, 999, Some(600_000_000))),
            ("text:1024", Motion::Damaged("a".repeat(1024))),
        ] {
            assert_eq!(hostile(action, DEADLINE), want, "{action}");
        }
        for action in [
            "985:16",
            "1:1000",
            "1001:16",
            "0:16",
            "1:15",
            "1:0",
            "1:18446744073709551615",
            "18446744073709551615:16",
            "9223372036854775791:16",
            "9223372036854775807:9223372036854775807",
            "1:16:600000001",
            "1:16:4294967295",
            "text:1025",
            "text:65000",
            "text:70000",
            "escape",
            "kind",
            "err",
        ] {
            let got = hostile(action, DEADLINE);
            assert_eq!(got, Motion::Damaged(MOTION_STOPPED.into()), "{action}");
        }
    }

    /// A crash and a hang on the part give a damaged part, and the next file works. Control: the first request of
    /// `hostile` in the same helper.
    #[test]
    fn a_crash_or_a_hang_is_a_damaged_part() {
        let stopped = Motion::Damaged(MOTION_STOPPED.into());
        assert_eq!(hostile("abort", DEADLINE), stopped);
        let start = Instant::now();
        assert_eq!(hostile("hang", Duration::from_millis(500)), stopped);
        assert!(start.elapsed() >= Duration::from_millis(500));
        assert!(start.elapsed() < DEADLINE);
    }

    /// A `Sandbox` or `Internal` reply means that the helper could not work. The caller gets it, and it is not a
    /// damaged part. Control: the reply `err` of `a_hostile_motion_reply_is_a_damaged_part`.
    #[test]
    fn a_helper_that_cannot_work_is_not_a_damaged_part() {
        let fx = Fixtures::new().unwrap();
        let mut bytes = photo("").0;
        bytes.push(b'!');
        let file = open(&fx, "marked.jpg", &bytes);
        let size = bytes.len() as u64;
        for (reply, kind) in [
            ("internal", ErrKind::Internal),
            ("sandbox", ErrKind::Sandbox),
        ] {
            let got = slot(&["--it-motion", reply]).motion(file.as_fd(), size, DEADLINE);
            assert_eq!(got.unwrap().unwrap_err().kind, kind);
        }
    }

    /// A helper that fails its `Hello` check never saw the file: an error, not a damaged part.
    #[test]
    fn a_bad_hello_is_not_a_damaged_part() {
        let fx = Fixtures::new().unwrap();
        let file = open(&fx, "good.jpg", &photo("").0);
        let got = motion(&mut slot(&["--it-hello", "x"]), &file, DEADLINE);
        assert!(matches!(got, Err(ProcError::Hello(_))), "{got:?}");
    }

    /// A warning of the slot does not panic when stderr is on a full device. Each warning runs in a child process: a
    /// crash, an `Err` reply, and a spent log budget, which the thread of the stderr reader reports.
    #[test]
    fn a_full_stderr_does_not_panic() {
        let full = || File::options().write(true).open("/dev/full").unwrap();
        // Control: a write to this device fails.
        assert!(std::io::Write::write_all(&mut full(), b"x").is_err());
        for action in ["abort", "err", "flood"] {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "it::full_stderr_child", "--ignored"])
                .args(["--nocapture", "--test-threads=1"])
                .env("VERNICIA_TEST_ACTION", action)
                .stderr(full())
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && text.contains("child: no panic"),
                "{action}: {text}"
            );
        }
    }

    /// The child of `a_full_stderr_does_not_panic`. The panic hook sees a panic of each thread.
    #[test]
    #[ignore = "a child process of a_full_stderr_does_not_panic"]
    fn full_stderr_child() {
        use std::sync::Mutex;
        static PANIC: Mutex<Option<String>> = Mutex::new(None);
        std::panic::set_hook(Box::new(|p| {
            PANIC.lock().unwrap().get_or_insert(p.to_string());
        }));
        let action = std::env::var("VERNICIA_TEST_ACTION").unwrap();
        if action == "flood" {
            let mut p = slot(&["--it-ping", "errflood"]);
            let got = p.request(vernicia_proto::Op::Ping, &[], vec![], DEADLINE);
            assert!(matches!(got, Err(ProcError::LogBudget)), "{got:?}");
        } else {
            let stopped = Motion::Damaged(MOTION_STOPPED.into());
            assert_eq!(hostile(&action, DEADLINE), stopped);
        }
        // The end of `hostile` and of the slot above waits for the stderr reader.
        match PANIC.lock().unwrap().take() {
            None => println!("child: no panic"),
            Some(p) => println!("child: {p}"),
        }
    }
}
