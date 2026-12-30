//! The real helper binary through `HelperProc`: Hello, Ping, PNG and JPEG thumbnails, crafted files, recycling and
//! the stderr log. With the feature `it`: IT-ARC-010 (connect and file writes after the sandbox) and IT-ARC-011
//! (hang and crash). Each test of a defence has a control that shows the same try working without the defence.

use image::{ImageFormat, RgbImage};
use std::fs::File;
use std::io::Cursor;
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::time::Duration;
use vernicia_platform::channel::{ChannelError, Helper};
use vernicia_platform::helper::{
    DEADLINE, DECODE_DEADLINE_MAX, HelperProc, LogFactory, MAX_REQUESTS, ProcError,
};
use vernicia_platform::outbuf::{OutBuf, Sealed};
use vernicia_proto::{
    Checked, ErrKind, FdSlot, Op, Payload, Reply, Request, Role, Size, decode, encode, jpeg_buf_len,
};
use vernicia_testkit::fixtures::png_chunk;

const BIN: &str = env!("CARGO_BIN_EXE_vernicia-helper");

fn sink() -> LogFactory {
    Box::new(|| Box::new(|_: &[u8]| {}))
}

fn slot(args: &[&str]) -> HelperProc {
    HelperProc::new(Path::new(BIN), args, Role::Image, sink()).unwrap()
}

fn tmp(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("helper");
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

/// A file with `bytes`, opened read-only.
fn input(name: &str, bytes: &[u8]) -> File {
    let path = tmp(name);
    std::fs::write(&path, bytes).unwrap();
    File::open(path).unwrap()
}

fn encoded(w: u32, h: u32, format: ImageFormat) -> Vec<u8> {
    let img = RgbImage::from_fn(w, h, |x, y| image::Rgb([x as u8, y as u8, 128]));
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, format).unwrap();
    out.into_inner()
}

fn thumb(
    p: &mut HelperProc,
    file: &File,
    edge: u32,
    timeout: Duration,
) -> Result<(Checked, Vec<Sealed>), ProcError> {
    let out = OutBuf::new(jpeg_buf_len(edge)).unwrap();
    let op = Op::Thumb {
        file: FdSlot(0),
        edge,
        out: FdSlot(1),
    };
    p.request(op, &[file.as_fd()], vec![out], timeout)
}

/// The checked JPEG size, and the JPEG bytes decoded again in the test.
fn jpeg_of(r: (Checked, Vec<Sealed>)) -> (Size, RgbImage) {
    let (checked, sealed) = r;
    let Ok(&Payload::Thumb { size, len, .. }) = checked.result() else {
        panic!("not a JPEG reply: {checked:?}");
    };
    let mut bytes = vec![0; len as usize];
    sealed[0].read_at(0, &mut bytes).unwrap();
    let img = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg)
        .unwrap()
        .into_rgb8();
    (size, img)
}

fn helper_err(r: Result<(Checked, Vec<Sealed>), ProcError>) -> ErrKind {
    match r.map(|(c, _)| c.into_result()) {
        Ok(Err(e)) => e.kind,
        other => panic!("want an Err reply: {other:?}"),
    }
}

#[test]
fn ping() {
    let mut p = slot(&[]);
    let (c, _) = p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    assert_eq!(c.result().unwrap(), &Payload::Empty);
    assert!(p.pid().is_some());
}

/// The helper process has the name `vernicia-helper` in `argv[0]` and in `comm`, not the number of the fd that
/// the slot executes.
#[test]
fn the_helper_process_has_its_name() {
    let mut p = slot(&[]);
    p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    let pid = p.pid().unwrap();
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap();
    assert_eq!(comm.trim_end(), "vernicia-helper");
    let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(cmdline.starts_with(b"vernicia-helper\0"), "{cmdline:?}");
}

#[test]
fn thumb_png_and_jpeg() {
    let mut p = slot(&[]);
    for (name, format) in [("in.png", ImageFormat::Png), ("in.jpg", ImageFormat::Jpeg)] {
        let file = input(name, &encoded(400, 200, format));
        let (size, img) = jpeg_of(thumb(&mut p, &file, 100, DEADLINE).unwrap());
        assert_eq!(
            size,
            Size {
                width: 100,
                height: 50
            },
            "{name}"
        );
        assert_eq!(img.dimensions(), (100, 50), "{name}");
    }
}

/// Without the feature `it` the helper ignores the test arguments and applies each layer. With it, the helper
/// applies no layer, and the main side refuses its `Hello`.
#[test]
fn no_sandbox_flag_only_with_it() {
    let mut p = slot(&["--it-no-sandbox"]);
    let got = p.request(Op::Ping, &[], vec![], DEADLINE);
    if cfg!(feature = "it") {
        assert!(
            matches!(
                got,
                Err(ProcError::Hello(vernicia_proto::Error::MissingLayer(_)))
            ),
            "{got:?}"
        );
    } else {
        assert!(got.is_ok(), "{got:?}");
    }
}

/// An input fd that is not read-only never reaches the helper: the helper could store into the file through a
/// shared mapping. Control: the same file opened read-only. `input_not_a_regular_file_refused` has the other cases.
#[test]
fn writable_input_refused() {
    let path = tmp("rdwr.png");
    std::fs::write(&path, encoded(8, 8, ImageFormat::Png)).unwrap();
    let mut p = slot(&[]);
    jpeg_of(thumb(&mut p, &File::open(&path).unwrap(), 8, DEADLINE).unwrap());
    let rw = File::options().read(true).write(true).open(&path).unwrap();
    let got = thumb(&mut p, &rw, 8, DEADLINE);
    assert!(matches!(got, Err(ProcError::Usage(_))), "{got:?}");
    let wo = File::options().write(true).open(&path).unwrap();
    assert!(matches!(
        thumb(&mut p, &wo, 8, DEADLINE),
        Err(ProcError::Usage(_))
    ));
}

/// An `O_PATH` fd has the access mode `O_RDONLY`. It, a folder, a FIFO and a regular file on procfs or sysfs never
/// reach the helper. `/proc/self/mem` would give the memory of the main process. Control: a regular file opened
/// `O_RDONLY` works in the same slot.
#[test]
fn input_not_a_regular_file_refused() {
    use rustix::fs::{CWD, FileType, FsWord, Mode, OFlags, fstatfs, mknodat, open};
    /// `SYSFS_MAGIC` of linux/magic.h. rustix does not export it.
    const SYSFS_MAGIC: FsWord = 0x6265_6572;
    let path = tmp("opath.png");
    std::fs::write(&path, encoded(8, 8, ImageFormat::Png)).unwrap();
    let fifo = tmp("input.fifo");
    let _ = std::fs::remove_file(&fifo);
    mknodat(CWD, &fifo, FileType::Fifo, Mode::from_raw_mode(0o600), 0).unwrap();
    let dir = tmp("");
    let proc = Path::new("/proc/self/environ");
    let mut cases = vec![
        ("O_PATH file", path.as_path(), OFlags::PATH),
        ("O_PATH folder", &dir, OFlags::PATH | OFlags::DIRECTORY),
        ("folder", &dir, OFlags::RDONLY | OFlags::DIRECTORY),
        ("FIFO", &fifo, OFlags::RDONLY | OFlags::NONBLOCK),
        ("O_WRONLY file", &path, OFlags::WRONLY),
        ("O_RDWR file", &path, OFlags::RDWR),
        ("procfs file", proc, OFlags::RDONLY),
    ];
    // The first regular sysfs file that is there. The build sandbox of the Flatpak has no such file in /sys.
    let sys = [
        "/sys/kernel/uevent_seqnum",
        "/sys/kernel/mm/transparent_hugepage/enabled",
        "/sys/power/state",
    ]
    .into_iter()
    .map(Path::new)
    .find(|p| File::open(p).is_ok_and(|f| fstatfs(&f).is_ok_and(|s| s.f_type == SYSFS_MAGIC)));
    match sys {
        Some(sys) => cases.push(("sysfs file", sys, OFlags::RDONLY)),
        None => eprintln!("SKIP: sysfs file case: /sys has no regular sysfs file of the list"),
    }
    let mut p = slot(&[]);
    for (name, path, flags) in cases {
        let fd = open(path, flags | OFlags::CLOEXEC, Mode::empty()).unwrap();
        let got = thumb(&mut p, &File::from(fd), 8, DEADLINE);
        assert!(matches!(got, Err(ProcError::Usage(_))), "{name}: {got:?}");
    }
    jpeg_of(thumb(&mut p, &File::open(&path).unwrap(), 8, DEADLINE).unwrap());
}

/// The main process logs the checked `Hello` through the log sink of the slot: one line with the Landlock ABI and
/// the layers.
#[test]
fn hello_is_logged() {
    use std::sync::{Arc, Mutex};
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let all = lines.clone();
    let factory: LogFactory = Box::new(move || {
        let all = all.clone();
        Box::new(move |l: &[u8]| all.lock().unwrap().push(String::from_utf8_lossy(l).into()))
    });
    let mut p = HelperProc::new(Path::new(BIN), &[], Role::Image, factory).unwrap();
    p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    drop(p);
    let lines = lines.lock().unwrap();
    let hello: Vec<_> = lines.iter().filter(|l| l.starts_with("hello: ")).collect();
    assert_eq!(hello.len(), 1, "{lines:?}");
    assert!(
        hello[0].starts_with(&format!(
            "hello: protocol {}, role Image, threads 1, Landlock ABI ",
            vernicia_proto::PROTO_VERSION
        )) && hello[0].contains(", layers [")
            && hello[0].contains("Seccomp"),
        "{}",
        hello[0]
    );
}

/// The kernel shows the threads of a helper with 8 threads, and each one has the two seccomp filters and no new privileges. A
/// helper has one thread when the slot does not ask for more. The threads take little of the address space: with an arena of
/// `malloc` for each one, 8 threads take 448 MiB more.
#[test]
fn each_thread_of_the_viewer_helper_has_the_filter() {
    // The count of seccomp filters. This process can have filters too, for example in the build of the Flatpak package.
    let filters = |status: &str| -> u32 {
        let count = status.split("\nSeccomp_filters:").nth(1).unwrap();
        count.split_whitespace().next().unwrap().parse().unwrap()
    };
    let own = filters(&std::fs::read_to_string("/proc/self/status").unwrap());
    let mut space = vec![];
    for (mut p, count) in [(slot(&[]), 1), (slot(&[]).with_threads(8), 8)] {
        p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
        let tasks = std::fs::read_dir(format!("/proc/{}/task", p.pid().unwrap())).unwrap();
        let states: Vec<String> = tasks
            .map(|t| std::fs::read_to_string(t.unwrap().path().join("status")).unwrap())
            .collect();
        assert_eq!(states.len(), count);
        let peak = states[0].split("VmPeak:").nth(1).unwrap();
        space.push(
            peak.split_whitespace()
                .next()
                .unwrap()
                .parse::<u64>()
                .unwrap()
                >> 10,
        );
        for s in &states {
            assert!(s.contains("\nSeccomp:\t2\n"), "{s}");
            assert_eq!(filters(s), own + 2, "{s}");
            assert!(s.contains("\nNoNewPrivs:\t1\n"), "{s}");
        }
    }
    assert!(space[1] < space[0] + 128, "{space:?} MiB");
}

/// A helper whose `Hello` names another count of threads than the slot asked for gets no work: more threads, and fewer.
/// A count that is not valid gives no `Hello`.
#[test]
fn another_count_of_threads_is_refused() {
    use vernicia_proto::Error;
    let refused = |mut p: HelperProc| {
        let r = p.request(Op::Ping, &[], vec![], DEADLINE).map(drop);
        assert_eq!(p.pid(), None);
        r.unwrap_err()
    };
    // The helper takes the first of the two counts.
    for (p, n) in [
        (slot(&["--threads", "2"]), 2),
        (slot(&["--threads", "2"]).with_threads(4), 2),
        (slot(&["--threads", "4"]).with_threads(1), 4),
    ] {
        let e = refused(p);
        assert!(
            matches!(e, ProcError::Hello(Error::Threads(got)) if got == n),
            "{e:?}"
        );
    }
    for bad in ["0", "9", "x", "-1"] {
        let e = refused(slot(&["--threads", bad]));
        assert!(matches!(e, ProcError::Channel(_)), "{bad}: {e:?}");
    }
}

/// The helper reads with `pread`: the offset of the main process fd stays where it was.
#[test]
fn thumb_keeps_input_offset() {
    use std::io::Seek;
    let mut file = input("offset.png", &encoded(16, 16, ImageFormat::Png));
    let mut p = slot(&[]);
    jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
    assert_eq!(file.stream_position().unwrap(), 0);
    // A second request on the same fd reads the file from its start again.
    jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
}

/// A slot that names the output buffer as the input, and a slot past the fds: each gives an `Err` reply.
#[test]
fn bad_fd_slots() {
    let file = input("slots.png", &encoded(8, 8, ImageFormat::Png));
    let mut p = slot(&[]);
    for input_slot in [1, 7] {
        let out = OutBuf::new(jpeg_buf_len(8)).unwrap();
        let op = Op::Thumb {
            file: FdSlot(input_slot),
            edge: 8,
            out: FdSlot(1),
        };
        let got = p.request(op, &[file.as_fd()], vec![out], DEADLINE);
        assert_eq!(helper_err(got), ErrKind::Internal, "slot {input_slot}");
    }
    // Control: the right slots.
    jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
}

/// The kernel kills a helper before the main process when memory runs out.
#[test]
fn oom_score_adj_raised() {
    let mut p = slot(&[]);
    p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    let pid = p.pid().unwrap();
    let helper = std::fs::read_to_string(format!("/proc/{pid}/oom_score_adj")).unwrap();
    let own = std::fs::read_to_string("/proc/self/oom_score_adj").unwrap();
    assert_eq!(helper.trim(), "500", "main process: {}", own.trim());
}

/// A Thumb without an output buffer never reaches the helper.
#[test]
fn thumb_needs_matching_out_buffer() {
    let mut p = slot(&[]);
    let file = input("mismatch.png", &encoded(8, 8, ImageFormat::Png));
    let op = Op::Thumb {
        file: FdSlot(0),
        edge: 8,
        out: FdSlot(1),
    };
    let got = p.request(op, &[file.as_fd()], vec![], DEADLINE);
    assert!(matches!(got, Err(ProcError::Usage(_))), "{got:?}");
    assert_eq!(p.pid(), None);
}

/// A relative path that names the real binary: up from the working folder to `/`, then the absolute path.
fn relative_bin() -> PathBuf {
    let cwd = std::env::current_dir().unwrap();
    let up: PathBuf = cwd.components().skip(1).map(|_| "..").collect();
    up.join(Path::new(BIN).strip_prefix("/").unwrap())
}

#[test]
fn relative_path_refused() {
    let rel = relative_bin();
    assert!(rel.is_relative() && rel.exists(), "{}", rel.display());
    assert!(HelperProc::new(&rel, &[], Role::Image, sink()).is_err());
    assert!(Helper::spawn(&rel, &[], &[]).is_err());
    // Control: the absolute path starts.
    assert!(Helper::spawn(Path::new(BIN), &[], &[]).is_ok());
}

/// Raw channel: the frames of the helper side, without `HelperProc`.
fn raw_request(
    h: &mut Helper,
    req: &Request,
    fds: &[std::os::fd::BorrowedFd],
) -> Result<Reply, ChannelError> {
    h.send(&encode(req).unwrap(), fds)?;
    let frame = h.reply(DEADLINE, &|| false)?;
    Ok(decode::<Reply>(&frame).unwrap())
}

#[test]
fn hello_frame_refused() {
    let mut h = Helper::spawn(Path::new(BIN), &[], &[]).unwrap();
    h.reply(DEADLINE, &|| false).unwrap();
    let ping = Request {
        seq: 1,
        op: Op::Ping,
    };
    assert_eq!(
        raw_request(&mut h, &ping, &[]).unwrap().result,
        Ok(Payload::Empty)
    );
    let hello = Request {
        seq: 2,
        op: Op::Hello,
    };
    let got = raw_request(&mut h, &hello, &[]).unwrap();
    assert!(
        matches!(got.result, Err(ref e) if e.kind == ErrKind::Unsupported),
        "{got:?}"
    );
    // The main side refuses to send it.
    let mut p = slot(&[]);
    assert!(matches!(
        p.request(Op::Hello, &[], vec![], DEADLINE),
        Err(ProcError::Usage(_))
    ));
}

/// The slot starts a new helper after `MAX_REQUESTS`. The helper also ends by itself after that count.
#[test]
fn recycle_after_max_requests() {
    let mut p = slot(&[]);
    p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    let first = p.pid().unwrap();
    for _ in 1..MAX_REQUESTS - 1 {
        p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    }
    assert_eq!(p.pid(), Some(first), "control: same helper before the cap");
    p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    assert_eq!(p.pid(), None);
    p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    assert_ne!(p.pid(), Some(first));

    let mut h = Helper::spawn(Path::new(BIN), &[], &[]).unwrap();
    h.reply(DEADLINE, &|| false).unwrap();
    for seq in 1..=MAX_REQUESTS {
        let ping = Request { seq, op: Op::Ping };
        assert_eq!(
            raw_request(&mut h, &ping, &[]).unwrap().result,
            Ok(Payload::Empty)
        );
    }
    let ping = Request {
        seq: 0,
        op: Op::Ping,
    };
    assert!(matches!(
        raw_request(&mut h, &ping, &[]),
        Err(ChannelError::Closed)
    ));
}

#[test]
fn truncated_png_is_an_error() {
    let mut p = slot(&[]);
    let good = encoded(64, 64, ImageFormat::Png);
    let control = input("whole.png", &good);
    jpeg_of(thumb(&mut p, &control, 32, DEADLINE).unwrap());
    let file = input("truncated.png", &good[..good.len() / 2]);
    assert_eq!(
        helper_err(thumb(&mut p, &file, 32, Duration::from_secs(10))),
        ErrKind::Corrupt
    );
    // The error ends that helper. The next file works.
    assert_eq!(p.pid(), None);
    jpeg_of(thumb(&mut p, &control, 32, DEADLINE).unwrap());
}

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb8_8320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

/// A PNG header that states `w` x `h`, with a valid CRC. The pixel data stays 1 x 1 RGB8.
fn png_claiming(w: u32, h: u32) -> Vec<u8> {
    png_claiming_as(w, h, 8, 2)
}

/// As `png_claiming`, with the bit depth and the colour type of the header (6 is RGBA).
fn png_claiming_as(w: u32, h: u32, depth: u8, colour: u8) -> Vec<u8> {
    let mut png = encoded(1, 1, ImageFormat::Png);
    assert_eq!(&png[12..16], b"IHDR");
    png[16..20].copy_from_slice(&w.to_be_bytes());
    png[20..24].copy_from_slice(&h.to_be_bytes());
    png[24] = depth;
    png[25] = colour;
    let crc = crc32(&png[12..29]);
    png[29..33].copy_from_slice(&crc.to_be_bytes());
    png
}

#[test]
fn png_over_pixel_cap_is_refused() {
    let mut p = slot(&[]);
    // Control: the patch code keeps a valid PNG.
    let control = input("claim-1.png", &png_claiming(1, 1));
    jpeg_of(thumb(&mut p, &control, 32, DEADLINE).unwrap());
    let file = input("claim-huge.png", &png_claiming(100_000, 100_000));
    assert_eq!(
        helper_err(thumb(&mut p, &file, 32, Duration::from_secs(10))),
        ErrKind::TooLarge
    );
}

/// 400 MP in RGBA16 passes the pixel cap and has 3.2 GB of decoded bytes: the byte cap refuses it before the
/// decoder allocates. Control: 100 MP in RGBA16 (800 MB) goes to the decoder, which finds the data truncated.
#[test]
fn decoded_bytes_cap() {
    let mut p = slot(&[]);
    let control = input("rgba16-100mp.png", &png_claiming_as(10_000, 10_000, 16, 6));
    let got = helper_err(thumb(&mut p, &control, 32, Duration::from_secs(10)));
    assert_eq!(got, ErrKind::Corrupt);
    let file = input("rgba16-400mp.png", &png_claiming_as(20_000, 20_000, 16, 6));
    let got = helper_err(thumb(&mut p, &file, 32, Duration::from_secs(10)));
    assert_eq!(got, ErrKind::TooLarge);
}

#[cfg(feature = "it")]
mod it {
    use super::*;
    use std::os::unix::process::ExitStatusExt;
    use std::sync::{Arc, Mutex};
    use std::time::Instant;
    use vernicia_core::log::{CUT_MARK, HelperLog, LINE_MAX};
    use vernicia_platform::helper::{
        BACKOFF_MAX, LOG_BURST_BYTES, LOG_BURST_LINES, LOG_RATE_BYTES, LOG_RATE_LINES,
        MOTION_STOPPED, backoff,
    };

    const SIGSYS: i32 = 31;
    const SIGXFSZ: i32 = 25;
    const SIGKILL: i32 = 9;

    /// Starts a raw helper with `args`, sends one `Ping` with `fds`, and returns the reply and the exit signal.
    fn ping_raw(
        args: &[&str],
        fds: &[std::os::fd::BorrowedFd],
    ) -> (Result<Reply, ChannelError>, Option<i32>) {
        let mut h = Helper::spawn(Path::new(BIN), args, &[]).unwrap();
        h.reply(DEADLINE, &|| false).unwrap();
        let req = Request {
            seq: 1,
            op: Op::Ping,
        };
        let got = raw_request(&mut h, &req, fds);
        h.kill();
        let sig = h.try_wait().unwrap().and_then(|s| s.signal());
        (got, sig)
    }

    fn ok(r: &Result<Reply, ChannelError>) -> bool {
        matches!(
            r,
            Ok(Reply {
                result: Ok(Payload::Empty),
                ..
            })
        )
    }

    #[test]
    fn it_arc_010_connect() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let action = format!("connect:{}", l.local_addr().unwrap().port());
        let (got, _) = ping_raw(&["--it-no-sandbox", "--it-ping", &action], &[]);
        assert!(ok(&got), "control: {got:?}");
        let (got, sig) = ping_raw(&["--it-ping", &action], &[]);
        assert!(matches!(got, Err(ChannelError::Closed)), "{got:?}");
        assert_eq!(sig, Some(SIGSYS));
    }

    #[test]
    fn it_arc_010_write_path() {
        let control = tmp("write-control");
        let path = tmp("write-sandboxed");
        let _ = std::fs::remove_file(&control);
        let _ = std::fs::remove_file(&path);
        let action = format!("write:{}", control.display());
        let (got, _) = ping_raw(&["--it-no-sandbox", "--it-ping", &action], &[]);
        assert!(ok(&got) && control.exists(), "control: {got:?}");
        let action = format!("write:{}", path.display());
        let (got, sig) = ping_raw(&["--it-ping", &action], &[]);
        assert!(matches!(got, Err(ChannelError::Closed)), "{got:?}");
        assert_eq!(sig, Some(SIGSYS));
        assert!(!path.exists());
    }

    /// A writable regular file that reaches the helper as an fd, past `HelperProc`: RLIMIT_FSIZE=0 stops a
    /// `write` that grows the file. It does not stop a store through a `MAP_SHARED` mapping of the fd, so
    /// `HelperProc::request` refuses each input fd that is not read-only (`writable_input_refused`).
    #[test]
    fn it_arc_010_write_fd() {
        let open = |name: &str| {
            let path = tmp(name);
            let f = File::options()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path);
            (f.unwrap(), path)
        };
        let (f, path) = open("write-fd-control");
        let (got, _) = ping_raw(&["--it-no-sandbox", "--it-ping", "write-fd"], &[f.as_fd()]);
        assert!(
            ok(&got) && std::fs::read(&path).unwrap() == b"x",
            "control: {got:?}"
        );
        let (f, path) = open("write-fd-sandboxed");
        let (got, sig) = ping_raw(&["--it-ping", "write-fd"], &[f.as_fd()]);
        assert!(matches!(got, Err(ChannelError::Closed)), "{got:?}");
        assert_eq!(sig, Some(SIGXFSZ));
        assert!(std::fs::read(&path).unwrap().is_empty());
    }

    /// An open for reading and the count of the CPUs do not end the helper, with 1 and with 8 threads: the same process
    /// answers the next request. The file stays closed. Control: with no layer, the open works.
    #[test]
    fn a_read_open_is_an_error_and_the_helper_lives() {
        let path = tmp("read-refused");
        std::fs::write(&path, b"x").unwrap();
        let read = format!("read-refused:{}", path.display());
        let (got, _) = ping_raw(&["--it-no-sandbox", "--it-ping", &read], &[]);
        assert!(format!("{got:?}").contains("the file opened"), "{got:?}");
        for threads in [1, 8] {
            for action in [read.as_str(), "cpus"] {
                let mut p = slot(&["--it-ping", action]).with_threads(threads);
                let pids = [(); 2].map(|()| {
                    let (got, _) = p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
                    got.into_result()
                        .unwrap_or_else(|e| panic!("{action}: {e:?}"));
                    p.pid().unwrap()
                });
                assert_eq!(pids[0], pids[1], "{action}");
            }
        }
    }

    /// The probes of IT-ARC-010 in each thread of the viewer helper, with the pool that decodes RAW files. The control is
    /// the same thread with no layer. A signal to itself is a violation too, and only `abort` works.
    #[test]
    fn it_arc_010_each_thread() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let connect = format!("connect:{}", l.local_addr().unwrap().port());
        let path = tmp("write-thread");
        let write = format!("write:{}", path.display());
        for k in ["0", "1", "2", "3", "4", "5", "6", "7"] {
            let run = |free: bool, action: &str| {
                let mut args = vec!["--threads", "8", "--it-thread", k, "--it-ping", action];
                args.extend(free.then_some("--it-no-sandbox"));
                let f = File::options()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(tmp("write-fd-thread"))
                    .unwrap();
                let (got, signal) = ping_raw(&args, &[f.as_fd()]);
                (ok(&got), signal)
            };
            for (action, signal) in [
                (connect.as_str(), SIGSYS),
                (write.as_str(), SIGSYS),
                ("write-fd", SIGXFSZ),
                ("raise:0", SIGSYS),
            ] {
                assert_eq!(run(true, action), (true, Some(SIGKILL)), "{k} {action}");
                assert_eq!(run(false, action), (false, Some(signal)), "{k} {action}");
            }
            const SIGABRT: i32 = 6;
            assert_eq!(run(false, "abort"), (false, Some(SIGABRT)), "{k}");
        }
    }

    /// A hung helper is killed at the deadline. The next file goes to a new helper.
    #[test]
    fn it_arc_011_hang() {
        let mut p = slot(&["--it-ping", "hang"]);
        let file = input("after-hang.png", &encoded(16, 16, ImageFormat::Png));
        jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
        let first = p.pid().unwrap();
        let ping = Op::Ping;
        let got = p.request(ping, &[], vec![], Duration::from_millis(500));
        assert!(
            matches!(got, Err(ProcError::Channel(ChannelError::Timeout))),
            "{got:?}"
        );
        assert_eq!(p.pid(), None);
        // Killed and reaped: no process with that id is our child now.
        let status = std::fs::read_to_string(format!("/proc/{first}/stat"));
        assert!(
            status.is_err() || !status.unwrap().contains(" Z "),
            "helper {first} not reaped"
        );
        jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
        assert_ne!(p.pid(), Some(first));
    }

    /// A stop ends the request that runs: the helper is killed, and no crash counts. Each later request is stopped too
    /// and starts no helper. After the stop of one job, the next request works. Control: a deadline counts as a crash.
    #[test]
    fn a_stop_ends_the_request_that_runs() {
        for of_job in [false, true] {
            let (tx, rx) = std::sync::mpsc::channel();
            // Each start of a helper asks for a log sink.
            let starts = std::sync::Arc::new(std::sync::atomic::AtomicU32::new(0));
            let n = starts.clone();
            let log = Box::new(move || {
                n.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let tx = tx.clone();
                Box::new(move |l: &[u8]| drop(tx.send(l.to_vec()))) as _
            });
            let mut p =
                HelperProc::new(Path::new(BIN), &["--it-ping", "hang"], Role::Image, log).unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            if !of_job {
                p.stop = stop.clone();
            }
            let set = stop.clone();
            let stopper = std::thread::spawn(move || {
                while !rx.recv().unwrap().ends_with(b"hang") {}
                set.store(true, std::sync::atomic::Ordering::Relaxed);
            });
            let ping = |p: &mut HelperProc, t| match of_job {
                true => p.stop_with(&stop, |p| p.request(Op::Ping, &[], vec![], t)),
                false => p.request(Op::Ping, &[], vec![], t),
            };
            let got = ping(&mut p, DEADLINE);
            assert!(matches!(got, Err(ProcError::Stopped)), "{got:?}");
            assert_eq!((p.pid(), p.crashes()), (None, 0));
            stopper.join().unwrap();
            let got = ping(&mut p, DEADLINE);
            assert!(matches!(got, Err(ProcError::Stopped)), "{got:?}");
            assert_eq!((p.pid(), p.crashes()), (None, 0));
            let starts = starts.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(starts, 1, "a helper started");
            if of_job {
                let file = input("after-stop.png", &encoded(16, 16, ImageFormat::Png));
                jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
                let got = p.request(Op::Ping, &[], vec![], Duration::from_millis(100));
                assert!(matches!(got, Err(ProcError::Channel(_))), "{got:?}");
                assert_eq!(p.crashes(), 1, "control");
            }
        }
    }

    /// A helper that sleeps or uses the CPU in a request ends when the process of the app ends: by an exit while
    /// another thread waits for the reply, as at the limit of the close, by SIGKILL, and by a crash. In a helper with 8
    /// threads, the last one uses the CPU.
    #[test]
    fn a_helper_that_hangs_ends_with_the_app() {
        use rustix::event::{PollFd, PollFlags, Timespec, poll};
        use rustix::process::{Pid, PidfdFlags, Signal, pidfd_open, pidfd_send_signal};
        use std::io::{BufRead, BufReader, Write};
        use std::process::{Command, Stdio};
        for (action, threads) in [("hang", "1"), ("busy", "1"), ("busy", "8")] {
            for end in ["exit", "kill", "abort"] {
                let mut app = Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "it::app_child", "--ignored"])
                    .args(["--nocapture", "--test-threads=1"])
                    .env("VERNICIA_TEST_ACTION", action)
                    .env("VERNICIA_TEST_END", end)
                    .env("VERNICIA_TEST_THREADS", threads)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let pid = BufReader::new(app.stdout.take().unwrap())
                    .lines()
                    .find_map(|l| l.unwrap().split_once("helper=")?.1.parse().ok())
                    .expect("the helper hangs");
                let helper = pidfd_open(Pid::from_raw(pid).unwrap(), PidfdFlags::empty()).unwrap();
                let ended = |t: i64| {
                    let t = Timespec {
                        tv_sec: t,
                        tv_nsec: 0,
                    };
                    let mut fds = [PollFd::new(&helper, PollFlags::IN)];
                    poll(&mut fds, Some(&t)).unwrap() > 0
                };
                assert!(!ended(0), "control: {action} {end}");
                match end {
                    "kill" => app.kill().unwrap(),
                    _ => app.stdin.take().unwrap().write_all(b"\n").unwrap(),
                }
                app.wait().unwrap();
                let ok = ended(30);
                let _ = pidfd_send_signal(&helper, Signal::KILL);
                assert!(ok, "{action} {end}: the helper runs after the app");
            }
        }
    }

    /// The app of `a_helper_that_hangs_ends_with_the_app`.
    #[test]
    #[ignore = "a child process of a_helper_that_hangs_ends_with_the_app"]
    fn app_child() {
        // The abort of this process writes no core file into the source folder.
        vernicia_platform::sandbox::no_core_file().unwrap();
        let action = std::env::var("VERNICIA_TEST_ACTION").unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let log = Box::new(move || {
            let tx = tx.clone();
            Box::new(move |l: &[u8]| {
                let _ = tx.send(l.ends_with(b"hang"));
            }) as _
        });
        let threads: u8 = (std::env::var("VERNICIA_TEST_THREADS").unwrap().parse()).unwrap();
        let last = (threads - 1).to_string();
        let args = ["--it-ping", &action, "--it-thread", &last];
        let mut p = HelperProc::new(Path::new(BIN), &args, Role::Image, log)
            .unwrap()
            .with_threads(threads);
        let file = input(
            &format!("app-{}.png", std::process::id()),
            &encoded(16, 16, ImageFormat::Png),
        );
        jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
        let pid = p.pid().unwrap();
        std::thread::spawn(move || p.request(Op::Ping, &[], vec![], DEADLINE).map(drop));
        while !rx.recv().unwrap() {}
        println!("helper={pid}");
        std::io::stdin().read_line(&mut String::new()).unwrap();
        if std::env::var("VERNICIA_TEST_END").unwrap() == "abort" {
            std::process::abort();
        }
        std::process::exit(0);
    }

    /// The end of the thread that started a helper does not end the helper.
    #[test]
    fn a_helper_outlives_the_thread_that_started_it() {
        for _ in 0..5 {
            let start = || {
                let mut p = slot(&[]);
                p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
                p
            };
            let mut p = std::thread::spawn(start).join().unwrap();
            let pid = p.pid();
            for _ in 0..20 {
                p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
            }
            assert_eq!((p.pid(), p.crashes()), (pid, 0));
        }
    }

    /// The raw helper dies by SIGKILL at the deadline, not by its own end.
    #[test]
    fn it_arc_011_hang_signal() {
        let mut h = Helper::spawn(Path::new(BIN), &["--it-ping", "hang"], &[]).unwrap();
        h.reply(DEADLINE, &|| false).unwrap();
        let req = Request {
            seq: 1,
            op: Op::Ping,
        };
        h.send(&encode(&req).unwrap(), &[]).unwrap();
        assert!(matches!(
            h.reply(Duration::from_millis(500), &|| false),
            Err(ChannelError::Timeout)
        ));
        assert_eq!(
            h.try_wait().unwrap().and_then(|s| s.signal()),
            Some(SIGKILL)
        );
    }

    /// A crash gives an error for that file. The next file works.
    #[test]
    fn it_arc_011_crash() {
        let mut p = slot(&["--it-ping", "abort"]);
        let ping = Op::Ping;
        let got = p.request(ping, &[], vec![], DEADLINE);
        assert!(
            matches!(got, Err(ProcError::Channel(ChannelError::Closed))),
            "{got:?}"
        );
        let file = input("after-crash.jpg", &encoded(16, 16, ImageFormat::Jpeg));
        jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
    }

    /// A helper cannot end itself by a signal that also goes to the app (`END_SIGNALS`): seccomp stops the call, and
    /// the end is a crash of the file. SIGABRT ends it as SIGABRT. Control: with no sandbox, each signal ends it.
    #[test]
    fn a_helper_that_signals_itself_is_a_crash() {
        const SIGABRT: i32 = 6;
        for n in [1, 2, 15, SIGABRT] {
            let action = format!("raise:{n}");
            let (got, sig) = ping_raw(&["--it-no-sandbox", "--it-ping", &action], &[]);
            assert!(matches!(got, Err(ChannelError::Closed)), "{got:?}");
            assert_eq!(sig, Some(n), "control");
            let (got, sig) = ping_raw(&["--it-ping", &action], &[]);
            assert!(matches!(got, Err(ChannelError::Closed)), "{got:?}");
            assert_eq!(sig, Some(if n == SIGABRT { n } else { SIGSYS }));
            let got = slot(&["--it-ping", &action]).request(Op::Ping, &[], vec![], DEADLINE);
            assert!(
                matches!(got, Err(ProcError::Channel(ChannelError::Closed))),
                "{got:?}"
            );
        }
    }

    /// The stderr lines of each helper are escaped and cut. Two helpers of one slot stay inside the log budget of
    /// the slot.
    #[test]
    fn helper_log_capped() {
        // For each helper: the count of raw lines, and the lines that the log accepted.
        type Logs = Arc<Mutex<Vec<(usize, Vec<String>)>>>;
        let helpers: Logs = Arc::default();
        let all = helpers.clone();
        let factory: LogFactory = Box::new(move || {
            let mut log = HelperLog::new("helper-1");
            let all = all.clone();
            let i = {
                let mut v = all.lock().unwrap();
                v.push((0, Vec::new()));
                v.len() - 1
            };
            Box::new(move |line: &[u8]| {
                let mut v = all.lock().unwrap();
                v[i].0 += 1;
                if let Some(l) = log.accept(line) {
                    v[i].1.push(l);
                }
            })
        });
        let mut p =
            HelperProc::new(Path::new(BIN), &["--it-ping", "log"], Role::Image, factory).unwrap();
        p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
        let first = p.pid();
        // An `Err` reply ends the helper. The next request goes to a second helper of the same slot.
        let text = input("not-an-image", b"text");
        assert_eq!(
            helper_err(thumb(&mut p, &text, 8, DEADLINE)),
            ErrKind::Unsupported
        );
        p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
        assert_ne!(p.pid(), first);
        // Drop waits for the end of the stderr of the helper.
        drop(p);
        let helpers = helpers.lock().unwrap();
        // Each helper sends 302 lines of its own, and the log keeps each line. Only the first helper gets the
        // `Hello` line of the slot: the second `Hello` is the same.
        assert_eq!(helpers.len(), 2, "two helpers started");
        for (i, (raw, lines)) in helpers.iter().enumerate() {
            let own = &lines[1 - i..];
            assert_eq!(*raw, 303 - i);
            assert_eq!(lines.len(), 303 - i);
            assert!(own[0].ends_with(CUT_MARK), "{}", &own[0][..40]);
            assert!(own[0].len() <= "helper-1: ".len() + LINE_MAX);
            // A helper cannot write a line that looks like the `Hello` line of the slot.
            assert_eq!(own[1], "helper-1: stderr: hello: protocol 1, forged");
            assert_eq!(own[2], "helper-1: stderr: line 0 \\u{1b}[2J\\u{202e}");
            assert!(own.iter().all(|l| l.starts_with("helper-1: stderr: ")));
            assert!(lines.iter().all(|l| !l.chars().any(char::is_control)));
        }
        assert!(helpers[0].1[0].starts_with(&format!(
            "helper-1: hello: protocol {}, role Image",
            vernicia_proto::PROTO_VERSION
        )));
    }

    /// Starts a slot with `args`, sends one `Ping`, and returns the time of the request, which includes the stop
    /// of the helper. Fails when the request does not return within 5 s.
    fn timed_ping(args: &'static [&'static str]) -> (Duration, String) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut p = slot(args);
            let t = std::time::Instant::now();
            let r = p.request(Op::Ping, &[], vec![], DEADLINE);
            let _ = tx.send((t.elapsed(), format!("{r:?}")));
        });
        rx.recv_timeout(Duration::from_secs(5))
            .expect("the request did not return: the stop of the helper hangs")
    }

    /// A frame that the main process never reads carries the stderr fd of the helper. The stop of the helper
    /// still ends: the channel closes before the wait for the stderr reader. Control: the same frame with no fd.
    #[test]
    fn stop_with_inflight_stderr_fd() {
        for (args, want) in [
            (&["--it-ping", "inflight:nofd"][..], "Ok((Checked(Err"),
            (&["--it-ping", "inflight"][..], "Ok((Checked(Err"),
            (&["--it-hello", "inflight:nofd"][..], "Err(Hello(Proto))"),
            (&["--it-hello", "inflight"][..], "Err(Hello(Proto))"),
        ] {
            let (took, got) = timed_ping(args);
            assert!(got.starts_with(want), "{args:?}: {got}");
            assert!(took < Duration::from_secs(1), "{args:?}: {took:?}");
        }
    }

    /// The lines and the bytes that reached the log sink of one slot, and the request results.
    struct Flood {
        lines: usize,
        bytes: usize,
        results: Vec<String>,
        took: Duration,
    }

    /// Sends `requests` pings to a slot whose helper runs the test action `action`.
    fn flood(action: &str, requests: usize, timeout: Duration) -> Flood {
        let count: Arc<Mutex<(usize, usize)>> = Arc::default();
        let all = count.clone();
        let factory: LogFactory = Box::new(move || {
            let all = all.clone();
            Box::new(move |l: &[u8]| {
                let mut c = all.lock().unwrap();
                c.0 += 1;
                c.1 += l.len() + 1;
            })
        });
        let mut p =
            HelperProc::new(Path::new(BIN), &["--it-ping", action], Role::Image, factory).unwrap();
        let t = Instant::now();
        let results = (0..requests)
            .map(|_| format!("{:?}", p.request(Op::Ping, &[], vec![], timeout)))
            .collect();
        drop(p);
        let took = t.elapsed();
        let (lines, bytes) = *count.lock().unwrap();
        Flood {
            lines,
            bytes,
            results,
            took,
        }
    }

    /// The most that the slot budget gives in `took`, from full: the burst, the refill, and the `Hello` line of each
    /// helper, which does not come from the pipe. A `Hello` line has less than 200 bytes.
    fn most(burst: u32, rate: u32, took: Duration, hellos: usize, hello_size: usize) -> f64 {
        f64::from(burst) + f64::from(rate) * took.as_secs_f64() + (hellos * hello_size) as f64 + 1.0
    }

    /// Each helper of a slot writes 10 MB of log (5000 lines of 2001 bytes) and replies `Err`, so the slot starts a
    /// new helper for each of the 8 requests. The log of the slot stays inside one budget across the recycles.
    /// Each helper that spends the budget is stopped as a crash. Without the budget, these 8 requests put 40,000
    /// lines and 41 MB into the log sink.
    #[test]
    fn slot_log_budget() {
        let f = flood("flood", 8, DEADLINE);
        let max_lines = most(LOG_BURST_LINES, LOG_RATE_LINES, f.took, 8, 1);
        let max_bytes = most(LOG_BURST_BYTES, LOG_RATE_BYTES, f.took, 8, 200);
        println!(
            "  flood: {} lines and {} bytes in {:?}, at most {max_lines} and {max_bytes}",
            f.lines, f.bytes, f.took
        );
        assert!(f.lines as f64 <= max_lines, "{} lines", f.lines);
        assert!(f.bytes as f64 <= max_bytes, "{} bytes", f.bytes);
        assert!(
            f.results.iter().all(|r| r == "Err(LogBudget)"),
            "{:?}",
            f.results
        );
    }

    /// A helper writes newlines without end and sends no reply. The reader stops at the budget and the slot kills
    /// the helper at once: the request does not wait for the deadline, and the main process does not read for 30 s.
    #[test]
    fn slot_log_budget_spin() {
        let f = flood("spin", 1, DEADLINE);
        let max_lines = most(LOG_BURST_LINES, LOG_RATE_LINES, f.took, 1, 1);
        println!("  spin: {} lines in {:?}", f.lines, f.took);
        assert_eq!(f.results, ["Err(LogBudget)"]);
        assert!(f.lines as f64 <= max_lines, "{} lines", f.lines);
        assert!(f.took < DEADLINE / 2, "{:?}", f.took);
    }

    /// Runs `thread_limit_child` in a new user namespace, where RLIMIT_NPROC counts only the tasks of the child.
    fn thread_limit_run(limit: &str) -> String {
        let out = std::process::Command::new("unshare")
            .arg("-U")
            .arg(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "it::thread_limit_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("VERNICIA_TEST_NPROC", limit)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(
            out.status.success(),
            "{text}{}",
            String::from_utf8_lossy(&out.stderr)
        );
        text
    }

    /// At the thread limit, the reader thread of a new helper cannot start. The request gives `Spawn` with the
    /// detail of the reader thread, and the helper is killed and reaped. Controls: the same child with no limit
    /// gets its reply, and with one task less the fork fails first, with no detail of the reader thread.
    #[test]
    fn thread_limit_is_a_spawn_error() {
        // The build sandbox of the Flatpak allows no `unshare`. Only there the test skips: an `unshare` failure on
        // another system stays a failure.
        if Path::new("/.flatpak-info").exists() {
            eprintln!("SKIP: thread limit test: no unshare in the Flatpak build sandbox");
            return;
        }
        assert!(thread_limit_run("none").contains("child: Ok"));
        let thread = thread_limit_run("thread");
        assert!(
            thread.contains("child: Err(Spawn(") && thread.contains("log reader thread"),
            "{thread}"
        );
        let fork = thread_limit_run("fork");
        assert!(
            fork.contains("child: Err(Spawn(") && !fork.contains("log reader thread"),
            "{fork}"
        );
    }

    #[test]
    #[ignore = "runs only in a new user namespace, as the child of thread_limit_is_a_spawn_error"]
    fn thread_limit_child() {
        use rustix::process::{
            DumpableBehavior, Resource, Rlimit, WaitId, WaitIdOptions, set_dumpable_behavior,
            setrlimit, waitid,
        };
        set_dumpable_behavior(DumpableBehavior::NotDumpable).unwrap();
        let tasks = || std::fs::read_dir("/proc/self/task").unwrap().count() as u64;
        // The first helper starts the thread that starts each helper, and that thread stays. The reader thread of this
        // helper can still end after the drop of the slot: it must not count.
        let before = tasks();
        slot(&[]).request(Op::Ping, &[], vec![], DEADLINE).unwrap();
        let end = Instant::now() + DEADLINE;
        while tasks() != before + 1 {
            assert!(Instant::now() < end, "{} tasks, {before} before", tasks());
            std::thread::sleep(Duration::from_millis(1));
        }
        // `thread`: one task more, for the fork of the helper. Then the reader thread is over the limit. `fork`: no
        // task more, so the fork fails.
        let extra = match std::env::var("VERNICIA_TEST_NPROC").as_deref() {
            Ok("thread") => Some(1),
            Ok("fork") => Some(0),
            _ => None,
        };
        if let Some(extra) = extra {
            let n = Some(tasks() + extra);
            setrlimit(
                Resource::Nproc,
                Rlimit {
                    current: n,
                    maximum: n,
                },
            )
            .unwrap();
        }
        let mut p = slot(&[]);
        let got = p.request(Op::Ping, &[], vec![], DEADLINE);
        match got {
            Ok(_) => println!("child: Ok"),
            Err(e) => println!("child: Err({e:?})"),
        }
        drop(p);
        // Each helper is reaped: this process has no child. Without __WNOTHREAD, waitid looks at the children of each
        // thread. __WALL also counts a clone child with another exit signal than SIGCHLD. NOWAIT reaps nothing. A
        // living child gives Ok(None) and a zombie gives Ok(Some).
        const WALL: WaitIdOptions = WaitIdOptions::from_bits_retain(0x4000_0000);
        let child = waitid(
            WaitId::All,
            WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT | WALL,
        );
        assert!(
            matches!(child, Err(rustix::io::Errno::CHILD)),
            "child left: {child:?}"
        );
    }

    /// `requests` pings to a slot whose helper runs `action`. Returns the time of each request.
    fn timed_requests(action: &str, requests: usize) -> Vec<Duration> {
        let mut p = slot(&["--it-ping", action]);
        (0..requests)
            .map(|_| {
                let t = Instant::now();
                let _ = p.request(Op::Ping, &[], vec![], DEADLINE);
                t.elapsed()
            })
            .collect()
    }

    /// Each crash in a row makes the next start wait longer: 9 crashes take at least the sum of the waits of
    /// crash 1 to 8. Control: 9 `Err` replies, a recycle and not a crash, take less than that sum.
    #[test]
    fn crash_backoff() {
        let waits: Duration = (1..=8).map(backoff).sum();
        let crashes: Duration = timed_requests("abort", 9).iter().sum();
        assert!(crashes >= waits, "{crashes:?} < {waits:?}");
        let recycles: Duration = timed_requests("inflight:nofd", 9).iter().sum();
        assert!(recycles < waits, "control: {recycles:?}");
    }

    /// Ends the idle helper of `p` with `signal`, and waits until it ended. It does not reap it.
    fn end_idle(p: &HelperProc, signal: rustix::process::Signal) {
        use rustix::process::{Pid, WaitId, WaitIdOptions, kill_process, waitid};
        let pid = Pid::from_raw(p.pid().unwrap() as i32).unwrap();
        kill_process(pid, signal).unwrap();
        let ended = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
        waitid(WaitId::Pid(pid), ended).unwrap();
    }

    /// SIGHUP, SIGINT and SIGTERM end a helper that works or that starts: the error says that the request did not go
    /// out. A helper that they end while it is idle gives no error: the request goes to a new one, also for a video
    /// part. Control: SIGKILL is a crash each time.
    #[test]
    fn a_signal_to_the_helper_is_no_crash() {
        use rustix::process::{Pid, Signal, kill_process};
        use vernicia_proto::Motion;
        let file = input("signal.png", &encoded(16, 16, ImageFormat::Png));
        let exe = std::env::current_exe().unwrap();
        for signal in [Signal::HUP, Signal::INT, Signal::TERM, Signal::KILL] {
            let crash = signal == Signal::KILL;
            let check = |what: &str, e: ProcError| match e {
                ProcError::Spawn(_) if !crash => {}
                ProcError::Channel(ChannelError::Closed) if crash => {}
                e => panic!("{what}, {signal:?}: {e:?}"),
            };
            let (tx, rx) = std::sync::mpsc::channel();
            let log: LogFactory = Box::new(move || {
                let tx = tx.clone();
                Box::new(move |line: &[u8]| {
                    let _ = tx.send(line.to_vec());
                })
            });
            let args = ["--it-ping", "hang"];
            let mut p = HelperProc::new(Path::new(BIN), &args, Role::Image, log).unwrap();
            jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
            let pid = Pid::from_raw(p.pid().unwrap() as i32).unwrap();
            let got = std::thread::scope(|s| {
                s.spawn(move || {
                    while rx.recv_timeout(DEADLINE).unwrap() != b"stderr: hang" {}
                    kill_process(pid, signal).unwrap();
                });
                p.request(Op::Ping, &[], vec![], DEADLINE)
            });
            check("a request", got.map(|_| ()).unwrap_err());

            let mut p = slot(&[]);
            jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
            end_idle(&p, signal);
            let size = file.metadata().unwrap().len();
            let want = match crash {
                true => Motion::Damaged(MOTION_STOPPED.into()),
                false => Motion::None,
            };
            let got = p.motion(file.as_fd(), size, DEADLINE).unwrap().unwrap();
            assert_eq!(got, want, "{signal:?}");
            jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
            end_idle(&p, signal);
            match thumb(&mut p, &file, 8, DEADLINE) {
                Ok(got) => {
                    jpeg_of(got);
                    assert!(!crash);
                }
                Err(e) => {
                    assert!(crash, "{signal:?}: {e:?}");
                    check("an idle helper", e);
                }
            }

            let n = signal.as_raw().to_string();
            let args = ["--exact", "it::ended_helper", "--ignored", &n];
            let mut p = HelperProc::new(&exe, &args, Role::Image, sink()).unwrap();
            let got = p.request(Op::Ping, &[], vec![], DEADLINE);
            check("a start", got.map(|_| ()).unwrap_err());
        }
    }

    /// The helper of `a_signal_to_the_helper_is_no_crash`: it ends by the signal of its last argument.
    #[test]
    #[ignore = "a child process of a_signal_to_the_helper_is_no_crash"]
    fn ended_helper() {
        use rustix::process::{Signal, getpid, kill_process};
        let n = std::env::args().next_back().unwrap().parse().unwrap();
        kill_process(getpid(), Signal::from_named_raw(n).unwrap()).unwrap();
        std::thread::sleep(DEADLINE);
    }

    /// A helper that ends by SIGTERM after each reply gets the same back-off as a crash, and no request fails.
    #[test]
    fn a_signal_keeps_the_backoff() {
        let file = input("signal-wait.png", &encoded(16, 16, ImageFormat::Png));
        let mut p = slot(&[]);
        let mut times = Duration::ZERO;
        for _ in 0..8 {
            let start = Instant::now();
            jpeg_of(thumb(&mut p, &file, 8, DEADLINE).unwrap());
            times += start.elapsed();
            end_idle(&p, rustix::process::Signal::TERM);
        }
        let waits: Duration = (1..=7).map(backoff).sum();
        assert!(times >= waits, "{times:?} < {waits:?}");
    }

    /// `okflood`: a helper that replies `Ok` once and then floods stderr. The reader kills it after the reply, which
    /// is a crash although the reply was good. The good replies do not reset the count, so the wait reaches
    /// `BACKOFF_MAX`. A helper serves at most 2 requests (the reply, then a request that finds it killed), so 18
    /// requests start at least 9 helpers after 8 crashes. `errflood`: a helper that spends the budget before its
    /// `Err` reply. Each such request is a crash, not a recycle.
    #[test]
    fn flood_after_reply_reaches_max_backoff() {
        for action in ["okflood", "errflood"] {
            let times = timed_requests(action, 18);
            let longest = times.iter().max().unwrap();
            println!("  {action}: longest request {longest:?}");
            assert!(*longest >= BACKOFF_MAX, "{action}: {times:?}");
        }
    }
}

/// B1: `HelperProc` starts only a helper file and a folder that belong to root or to this user, with no write
/// permission for the group and other users. Each start executes the checked file: another file at the same path
/// later does not start. Control: the same copy with mode 0755 in a folder with mode 0755 starts.
#[test]
fn the_helper_file_is_checked_and_kept_open() {
    use std::os::unix::fs::PermissionsExt;
    let mode =
        |p: &Path, m: u32| std::fs::set_permissions(p, std::fs::Permissions::from_mode(m)).unwrap();
    let dir = tmp("trusted");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir(&dir).unwrap();
    let exe = dir.join("vernicia-helper");
    // A child process writes the copy. With `fs::copy`, a process that another test starts at that time holds the
    // write descriptor until its exec, and the start of the copy fails with ETXTBSY.
    let cp = std::process::Command::new("cp")
        .arg(BIN)
        .arg(&exe)
        .status()
        .unwrap();
    assert!(cp.success());
    let new = || HelperProc::new(&exe, &[], Role::Image, sink());
    for (file, folder) in [
        (0o775, 0o755),
        (0o757, 0o755),
        (0o755, 0o775),
        (0o755, 0o757),
    ] {
        mode(&exe, file);
        mode(&dir, folder);
        let e = new()
            .err()
            .unwrap_or_else(|| panic!("{file:o} in {folder:o} starts"));
        assert_eq!(e.kind(), std::io::ErrorKind::PermissionDenied, "{e}");
    }
    mode(&exe, 0o755);
    mode(&dir, 0o755);
    let mut p = new().unwrap();
    let other = dir.join("other");
    std::fs::write(&other, b"#!/bin/sh\nexit 1\n").unwrap();
    mode(&other, 0o755);
    std::fs::rename(&other, &exe).unwrap();
    p.request(Op::Ping, &[], vec![], DEADLINE).unwrap();
    // A symlink at the name is refused.
    std::fs::remove_file(&exe).unwrap();
    std::os::unix::fs::symlink(BIN, &exe).unwrap();
    assert!(new().is_err());
}

/// ARC-011: the deadline of a thumbnail comes from the pixel count of the header and the size of the file. A PNG that
/// claims 400 megapixels in a file of 64 MB gets the maximum, for the thumbnail and not for its probe. Controls: the
/// same header in a small file, and a small image in a file of 64 MB, get 30 s. The files are sparse, and no file
/// decodes 400 megapixels.
#[test]
fn the_deadline_of_a_decode_grows() {
    const MAX: Duration = DECODE_DEADLINE_MAX;
    const LEN: u64 = 64_000_000;
    let small = encoded(16, 16, ImageFormat::Png);
    // The IHDR chunk is at byte 8, and its data starts at byte 16: the width, the height and 5 more bytes.
    let side = 20_000u32.to_be_bytes();
    let ihdr = png_chunk(b"IHDR", &[&side, &side, &small[24..29]].concat());
    let large = [&small[..8], &ihdr, &small[33..]].concat();
    let mut p = slot(&[]);
    for (name, bytes, len, ok, want) in [
        ("deadline-large.png", &large, LEN, false, MAX),
        (
            "deadline-claim.png",
            &large,
            large.len() as u64,
            false,
            DEADLINE,
        ),
        ("deadline-small.png", &small, LEN, true, DEADLINE),
    ] {
        drop(input(name, bytes));
        let path = tmp(name);
        let file = File::options().write(true).open(&path).unwrap();
        file.set_len(len).unwrap();
        drop(file);
        let file = File::open(&path).unwrap();
        let got = p.thumb(file.as_fd(), 64).unwrap();
        assert_eq!(got.is_ok(), ok, "{name}");
        assert_eq!(p.last_deadline(), want, "{name}");
        p.probe(file.as_fd()).unwrap().unwrap();
        assert_eq!(p.last_deadline(), DEADLINE, "{name}");
        // The viewer has a fixed deadline, also for a file whose thumbnail gets more.
        p.thumb(file.as_fd(), 64).unwrap().ok();
        assert_eq!(p.last_deadline(), want, "{name}");
        let size = Size {
            width: 16,
            height: 16,
        };
        assert_eq!(p.full(file.as_fd(), size).unwrap().is_ok(), ok, "{name}");
        assert_eq!(p.last_deadline(), Duration::from_secs(30), "{name}");
    }
}

/// The viewer decode: `Op::Full` gives the image at its full size in RGBA8, sized from the probe. A buffer of
/// another size gives an `Err` reply, and no pixels. Control: the probe size works.
#[test]
fn full_image_for_the_viewer() {
    let mut p = slot(&[]);
    let file = input("full.png", &encoded(3, 2, ImageFormat::Png));
    let probe = p.probe(file.as_fd()).unwrap().unwrap();
    assert_eq!((probe.size.width, probe.size.height), (3, 2));
    let (size, px) = p.full(file.as_fd(), probe.size).unwrap().unwrap();
    assert_eq!((size.width, size.height, px.len()), (3, 2, 24));
    // Pixel (1, 1) of `encoded`: x, y, 128 and an opaque alpha.
    assert_eq!(&px[16..20], &[1, 1, 128, 255]);
    let wrong = Size {
        width: 4,
        height: 4,
    };
    let e = p.full(file.as_fd(), wrong).unwrap().unwrap_err();
    assert_eq!(e.kind, ErrKind::TooLarge, "{e:?}");
}

/// The helper compares the declared size of the decoder, turned upright, with the buffer before the decode. A file
/// whose pixel data is cut gives `TooLarge` with a buffer of another size, so the decode did not start. Control: the
/// buffer of the right size starts the decode, and the cut data fails it.
#[test]
fn full_checks_the_buffer_before_the_decode() {
    let mut p = slot(&[]);
    let png = encoded(64, 64, ImageFormat::Png);
    let file = input("full-cut.png", &png[..png.len() / 2]);
    let wrong = Size {
        width: 32,
        height: 32,
    };
    let e = p.full(file.as_fd(), wrong).unwrap().unwrap_err();
    assert_eq!(e.kind, ErrKind::TooLarge, "{e:?}");
    let right = Size {
        width: 64,
        height: 64,
    };
    let e = p.full(file.as_fd(), right).unwrap().unwrap_err();
    assert_ne!(e.kind, ErrKind::TooLarge, "{e:?}");
}

/// A small GIF with a 5 x 3 screen and a frame of 20,000 x 20,000 pixels: the probe says 5 x 3, so the buffer
/// passes the size check. The allocation limit of the decoder (twice the declared bytes and 64 MiB) refuses the frame
/// buffer of 1.6 GB before the allocation: `TooLarge`, fast. The thumbnail path has the same limit. Control: the
/// same GIF with a 5 x 3 frame decodes.
#[test]
fn a_gif_frame_larger_than_its_screen_is_refused() {
    let gif = encoded(5, 3, ImageFormat::Gif);
    let at = gif
        .windows(9)
        .position(|w| w == [0x2c, 0, 0, 0, 0, 5, 0, 3, 0])
        .expect("the image descriptor of the 5 x 3 frame");
    let mut lie = gif.clone();
    lie[at + 5..at + 9].copy_from_slice(&[0x20, 0x4e, 0x20, 0x4e]);
    let screen = Size {
        width: 5,
        height: 3,
    };
    let mut p = slot(&[]);
    let control = input("frame-5x3.gif", &gif);
    let (size, _) = p.full(control.as_fd(), screen).unwrap().unwrap();
    assert_eq!(size, screen);
    let file = input("frame-20000.gif", &lie);
    let probe = p.probe(file.as_fd()).unwrap().unwrap();
    assert_eq!(probe.size, screen);
    let t = std::time::Instant::now();
    let e = p.full(file.as_fd(), screen).unwrap().unwrap_err();
    assert_eq!(e.kind, ErrKind::TooLarge, "{e:?}");
    assert!(t.elapsed() < Duration::from_secs(1), "{:?}", t.elapsed());
    assert_eq!(
        helper_err(thumb(&mut p, &file, 32, Duration::from_secs(10))),
        ErrKind::TooLarge
    );
}

/// The probe of a 1,000,000 x 100 PNG (100 megapixels in a few hundred bytes) gives its size without a decode. The
/// viewer refuses a side above `MAX_FULL_SIDE` with this size before `Full` (`vernicia_viewmodel::viewer`).
#[test]
fn the_probe_gives_the_size_of_an_extreme_png() {
    let mut out = Cursor::new(Vec::new());
    image::ImageEncoder::write_image(
        image::codecs::png::PngEncoder::new_with_quality(
            &mut out,
            image::codecs::png::CompressionType::Best,
            image::codecs::png::FilterType::NoFilter,
        ),
        &vec![0u8; 1_000_000 * 100],
        1_000_000,
        100,
        image::ExtendedColorType::L8,
    )
    .unwrap();
    let mut p = slot(&[]);
    let file = input("extreme.png", out.get_ref());
    let probe = p.probe(file.as_fd()).unwrap().unwrap();
    assert_eq!(
        (probe.size.width, probe.size.height, probe.orientation),
        (1_000_000, 100, 1)
    );
}

/// B1: a compromised helper replies to `Full` with another shape of the same area: 8 x 2 for a request of 4 x 4.
/// `check_reply` accepts it, because the buffer length is width x height x 4. `HelperProc::full` refuses it as a
/// bad reply and stops the helper. Control: the reply with the requested shape passes. A size whose buffer length
/// overflows is `Usage` and starts no helper.
#[cfg(feature = "it")]
#[test]
fn full_refuses_a_forged_shape() {
    let file = input("forged.png", &encoded(4, 4, ImageFormat::Png));
    let four = Size {
        width: 4,
        height: 4,
    };
    let mut p = slot(&["--it-full", "8x2"]);
    let e = p.full(file.as_fd(), four).unwrap_err();
    assert!(
        matches!(e, ProcError::Reply(vernicia_proto::Error::Dims)),
        "{e:?}"
    );
    assert!(p.pid().is_none(), "the helper stopped");
    let mut p = slot(&["--it-full", "4x4"]);
    let (size, px) = p.full(file.as_fd(), four).unwrap().unwrap();
    assert_eq!((size, px.len()), (four, 64));
    let huge = Size {
        width: u32::MAX,
        height: u32::MAX,
    };
    let mut p = slot(&[]);
    assert!(matches!(
        p.full(file.as_fd(), huge),
        Err(ProcError::Usage(_))
    ));
    assert!(p.pid().is_none());
}
