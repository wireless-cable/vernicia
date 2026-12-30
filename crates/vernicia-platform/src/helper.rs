//! One helper slot of the main process: it starts a helper, checks its `Hello`, sends requests with a deadline,
//! and starts a new helper after a crash, a hang, an error or `MAX_REQUESTS` (ARC-011, AD-5).

use crate::channel::{ChannelError, Helper};
use crate::outbuf::{InputBuf, OutBuf, SealError, Sealed, SealedInput};
use rustix::fs::{FileType, FsWord, OFlags, PROC_SUPER_MAGIC, fcntl_getfl, fstat, fstatfs};
use rustix::process::{
    Pid, PidfdFlags, Signal, WaitId, WaitIdOptions, pidfd_open, pidfd_send_signal, waitid,
};
use std::io::{self, Read, Write};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use vernicia_proto::{
    Bounded, CachedItem, Checked, ErrKind, FdSlot, HelperError, MAX_BATCH, MAX_PIXELS, Motion, Op,
    Payload, PixelFormat, Request, Role, Size, check_reply, encode, jpeg_buf_len,
};

/// The deadline for one reply (ARC-011). A decode of a large image gets more: [`decode_deadline`].
pub const DEADLINE: Duration = Duration::from_secs(30);
/// The longest deadline of a decode: the one of an image of `MAX_PIXELS`.
pub const DECODE_DEADLINE_MAX: Duration = Duration::from_secs(120);
/// The time of [`decode_deadline`] for each pixel. The slowest measured decode takes 46 ns on a fast machine, so a
/// machine that is 4 times slower needs 184 ns.
const DECODE_NS_PER_PIXEL: u64 = 300;
/// [`decode_deadline`] counts at most this many pixels for each byte of the file. A larger image in a small file has
/// a very simple picture, which decodes fast.
const PIXELS_PER_BYTE: u64 = 8;
/// The text of a damaged part when the helper gave no usable reply for it.
pub const MOTION_STOPPED: &str = "vernicia could not read the video part to its end";
/// A helper serves this count of requests, then the slot starts a new one. The helper also ends by itself after
/// this count.
pub const MAX_REQUESTS: u32 = 256;
/// The most threads that a helper can have. The viewer helper has them when there are as many CPUs: with 8 threads, a
/// JPEG XL photo opens in 8 to 17 percent less time than with 4.
pub const MAX_THREADS: u8 = 8;
/// The argument of a helper with more than one thread. The next argument is the count.
pub const THREADS_ARG: &str = "--threads";

/// The threads of the viewer helper, for the raw data of a RAW photo: not more than the CPUs of this process.
pub fn viewer_threads() -> u8 {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_THREADS.into())) as u8
}

/// After the kill, the stderr reader of a helper gets this long to end. Then it is detached.
const LOG_JOIN: Duration = Duration::from_secs(1);
/// The reader keeps at most this many bytes of one stderr line. It drops the rest of the line. One byte more than
/// the log line cap, so that the log marks the line as cut.
pub const LOG_LINE_BYTES: usize = 1025;
/// The log budget of one slot, shared by each helper that the slot starts. Two token buckets: lines and bytes. A
/// bucket starts full, holds at most its burst and fills at its rate. Each stderr byte counts, also a byte of a cut
/// line, and each newline counts as a line. A sane helper logs a few lines for a failed file. The burst takes one
/// full log of `HelperLog` (1000 lines). The rates keep 8 slots below 80 lines and 32 KiB each second.
pub const LOG_BURST_LINES: u32 = 1000;
pub const LOG_BURST_BYTES: u32 = 256 << 10;
/// Lines each second.
pub const LOG_RATE_LINES: u32 = 10;
/// Bytes each second.
pub const LOG_RATE_BYTES: u32 = 4 << 10;
/// The reader reads stderr in chunks of this size.
const LOG_CHUNK: usize = 64 << 10;
/// After a crash, the slot waits this long before the next start. Each crash in a row doubles the wait, up to
/// `BACKOFF_MAX` (`backoff`).
pub const BACKOFF_FIRST: Duration = Duration::from_millis(10);
pub const BACKOFF_MAX: Duration = Duration::from_secs(1);
/// The crash count goes back to 0 only after this long without a crash. A reply does not reset it: a helper that
/// answers once and then floods or dies must not escape the backoff.
pub const BACKOFF_QUIET: Duration = Duration::from_secs(10);
/// `SYSFS_MAGIC` of linux/magic.h. rustix does not export it.
const SYSFS_MAGIC: FsWord = 0x6265_6572;
/// The prefix of each stderr line of a helper in the log sink. The `Hello` line of the slot starts with `hello: `,
/// so a helper cannot write a line that looks like it.
pub const STDERR_PREFIX: &[u8] = b"stderr: ";

/// The wait before a start after `crashes` crashes in a row: 0 for none, then `BACKOFF_FIRST`, doubled for each
/// crash, at most `BACKOFF_MAX`.
pub fn backoff(crashes: u32) -> Duration {
    match crashes {
        0 => Duration::ZERO,
        n => BACKOFF_FIRST
            .saturating_mul(1 << (n - 1).min(16))
            .min(BACKOFF_MAX),
    }
}

/// The deadline of the decode of an image of `pixels` from a file of `file_len` bytes: `DECODE_NS_PER_PIXEL` for each
/// pixel, at least `DEADLINE`, at most `DECODE_DEADLINE_MAX`. The pixel count comes from a hostile file. Thus a small
/// file that claims many pixels gets no more time (`PIXELS_PER_BYTE`).
pub fn decode_deadline(pixels: u64, file_len: u64) -> Duration {
    let pixels = pixels.min(file_len.saturating_mul(PIXELS_PER_BYTE));
    Duration::from_nanos(pixels.saturating_mul(DECODE_NS_PER_PIXEL))
        .clamp(DEADLINE, DECODE_DEADLINE_MAX)
}

/// The size of `file` in bytes. A file with no size gets the shortest deadline.
fn len_of(file: BorrowedFd) -> u64 {
    fstat(file).map_or(0, |st| u64::try_from(st.st_size).unwrap_or(0))
}

/// Receives each raw stderr line of one helper process, after `STDERR_PREFIX`, and one line from the slot with the
/// checked `Hello` when it differs from the last `Hello` of the slot. The main process gives `HelperLog::accept` of
/// `vernicia-core`, which escapes each line and caps the count of lines for the helper. The `Hello` line counts
/// against that cap.
pub type LogSink = Box<dyn FnMut(&[u8]) + Send>;
/// Makes the `LogSink` of each helper that a slot starts: one line budget for each helper process.
pub type LogFactory = Box<dyn FnMut() -> LogSink + Send>;
/// The answer of the helper to `Op::Thumb`: the JPEG bytes and the perceptual hash, or its `Err` reply.
pub type ThumbReply = Result<(Vec<u8>, [u8; 8]), HelperError>;
/// The answer of the helper to `Op::Full`: the image size and its RGBA8 pixels, or its `Err` reply.
pub type DecodedReply = Result<(Size, Vec<u8>), HelperError>;
/// The answer of the helper to `Op::DecodeCached`: each image in the order of the request, or one `Err` reply for all.
/// Only tests use it.
pub type BatchReply = Result<Vec<(Size, Vec<u8>)>, HelperError>;

#[derive(Debug)]
pub enum ProcError {
    /// The helper did not start, a request did not go out, or a signal of `END_SIGNALS` ended the helper. This says
    /// nothing about the file.
    Spawn(io::Error),
    /// The `Hello` of the helper failed `check_reply`, or it names another count of threads. The helper gets no work.
    Hello(vernicia_proto::Error),
    /// Crash, hang (`ChannelError::Timeout`) or a closed socket. The helper is killed.
    Channel(ChannelError),
    /// The reply failed `check_reply`.
    Reply(vernicia_proto::Error),
    Seal(SealError),
    /// The request does not match its fds and output buffers, it is `Op::Hello`, or an input fd is not a regular
    /// file open with `O_RDONLY` and without `O_PATH`, or it is on procfs or sysfs.
    Usage(&'static str),
    /// The helper spent the log budget of the slot. The reader closed the stderr pipe and killed the helper. The
    /// slot handles this as a crash.
    LogBudget,
    /// The caller stopped the request ([`HelperProc::stop`], [`HelperProc::stop_with`]). This says nothing about the
    /// file.
    Stopped,
}

/// Writes one warning line to stderr. A write that fails has no other place to report to. `eprintln!` panics on it, for
/// example on a full disk.
fn warn(text: &str) {
    let _ = writeln!(io::stderr(), "Warn platform: {text}");
}

/// SIGHUP, SIGINT and SIGTERM. Ctrl+C in a terminal, a hangup and the stop of a systemd scope send one of them to the
/// helpers too. A crash gives another signal.
const END_SIGNALS: [i32; 3] = [1, 2, 15];

/// The signal of `END_SIGNALS` that ended `helper`. The exit status decides, so the result does not depend on a signal
/// that this process got.
fn end_signal(helper: &mut Helper) -> Option<i32> {
    let signal = helper.try_wait().ok()??.signal();
    signal.filter(|n| END_SIGNALS.contains(n))
}

/// The error for `e`, after which `helper` is killed and reaped. A helper that ended before the kill keeps its own
/// status.
fn channel_error(helper: &mut Helper, e: ChannelError) -> ProcError {
    if matches!(e, ChannelError::Stopped) {
        return ProcError::Stopped;
    }
    match end_signal(helper) {
        Some(n) => ProcError::Spawn(io::Error::other(format!("signal {n} ended the helper"))),
        None => ProcError::Channel(e),
    }
}

/// True when failure `n` of a slot gets a log line: the first 5, then each power of two with its count. So a folder of
/// files that stop the helper writes a few lines, not one for each file.
fn logs_failure(n: u32) -> bool {
    n <= 5 || n.is_power_of_two()
}

struct Running {
    helper: Helper,
    /// The stderr reader, and the channel on which it reports its end.
    log: Option<(JoinHandle<()>, mpsc::Receiver<()>)>,
    /// The reader sets this when the helper spent the log budget, before it closes the pipe.
    log_spent: Arc<AtomicBool>,
    requests: u32,
}

impl Running {
    /// Kills and reaps the helper and closes the channel, then waits at most `LOG_JOIN` for the end of its stderr.
    /// Returns true when the helper spent the log budget, also when the reader saw it only now.
    ///
    /// The close comes before the wait: a frame that the helper sent and the main process did not read can carry
    /// an fd of the stderr pipe. That frame holds the write end open until the channel closes.
    fn stop(self) -> bool {
        let Running {
            helper,
            log,
            log_spent,
            ..
        } = self;
        drop(helper);
        if let Some((thread, done)) = log {
            match done.recv_timeout(LOG_JOIN) {
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    warn("the stderr reader of a helper did not end, detached");
                }
                // The reader sent its end, or it ended with a panic and dropped the sender.
                _ => drop(thread.join()),
            }
        }
        log_spent.load(Ordering::SeqCst)
    }
}

/// The state of the log budget of one slot.
struct LogBudget {
    lines: f64,
    bytes: f64,
    at: Instant,
    /// The reader logged that the budget is spent. A `take` that succeeds clears it.
    warned: bool,
}

impl LogBudget {
    fn new() -> Self {
        Self {
            lines: f64::from(LOG_BURST_LINES),
            bytes: f64::from(LOG_BURST_BYTES),
            at: Instant::now(),
            warned: false,
        }
    }

    /// Takes `bytes` and `lines` from the buckets. Returns false, and takes nothing, when a bucket has too few.
    fn take(&mut self, bytes: usize, lines: u32) -> bool {
        let now = Instant::now();
        let secs = now.duration_since(self.at).as_secs_f64();
        self.at = now;
        let fill = |have: f64, rate: u32, burst: u32| {
            (have + secs * f64::from(rate)).min(f64::from(burst))
        };
        self.lines = fill(self.lines, LOG_RATE_LINES, LOG_BURST_LINES);
        self.bytes = fill(self.bytes, LOG_RATE_BYTES, LOG_BURST_BYTES);
        let (lines, bytes) = (f64::from(lines), bytes as f64);
        if self.lines < lines || self.bytes < bytes {
            return false;
        }
        self.lines -= lines;
        self.bytes -= bytes;
        self.warned = false;
        true
    }
}

/// A helper slot. The helper starts at the first request.
pub struct HelperProc {
    /// `/proc/self/fd/<exe>`: each start executes the checked file, not the file that has the path now.
    program: PathBuf,
    _exe: OwnedFd,
    args: Vec<String>,
    role: Role,
    /// The threads that each helper of the slot must have.
    threads: u8,
    log: LogFactory,
    budget: Arc<Mutex<LogBudget>>,
    running: Option<Running>,
    seq: u32,
    /// Crashes in a row, for the backoff before the next start, and the time of the last crash.
    crashes: u32,
    last_crash: Option<Instant>,
    /// The last `Hello` line that went to the log.
    last_hello: Option<String>,
    /// The failures of `motion`, for the cap of its log lines.
    motion_failures: u32,
    /// The deadline of the last request.
    last_deadline: Duration,
    /// True stops the request that runs and each later request of this slot (ARC-011). The helper ends, and this is no
    /// crash.
    pub stop: Arc<AtomicBool>,
    /// The same for the requests of one [`HelperProc::stop_with`].
    job_stop: Option<Arc<AtomicBool>>,
}

impl HelperProc {
    /// `program` must be an absolute path: a relative path depends on the working folder. `log` makes the stderr
    /// sink of each helper that the slot starts. The file and its folder must pass `trusted`. The slot keeps the
    /// file open and starts each helper from that open file.
    pub fn new(
        program: &Path,
        args: &[&str],
        role: Role,
        log: LogFactory,
    ) -> io::Result<HelperProc> {
        if !program.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper path is not absolute",
            ));
        }
        let exe = open_program(program)?;
        Ok(HelperProc {
            program: PathBuf::from(format!("/proc/self/fd/{}", exe.as_raw_fd())),
            _exe: exe,
            args: args.iter().map(|&a| a.to_owned()).collect(),
            role,
            threads: 1,
            log,
            budget: Arc::new(Mutex::new(LogBudget::new())),
            running: None,
            seq: 0,
            crashes: 0,
            last_crash: None,
            last_hello: None,
            motion_failures: 0,
            last_deadline: DEADLINE,
            stop: Arc::default(),
            job_stop: None,
        })
    }

    /// Each helper of this slot gets `n` threads (1 to `MAX_THREADS`) for the raw data of a RAW photo. The slot refuses a
    /// helper whose `Hello` names another count. Without this call, a helper has one thread.
    pub fn with_threads(mut self, n: u8) -> HelperProc {
        self.threads = n;
        self.args.extend([THREADS_ARG.into(), n.to_string()]);
        self
    }

    /// The process id of the running helper.
    pub fn pid(&self) -> Option<u32> {
        self.running.as_ref().map(|r| r.helper.id())
    }

    /// The deadline of the last request, for the tests.
    pub fn last_deadline(&self) -> Duration {
        self.last_deadline
    }

    /// The crashes in a row, for the tests.
    pub fn crashes(&self) -> u32 {
        self.crashes
    }

    /// Runs `job` with this slot. True in `stop` ends the requests of `job` only.
    pub fn stop_with<T>(&mut self, stop: &Arc<AtomicBool>, job: impl FnOnce(&mut Self) -> T) -> T {
        /// A panic of `job` must not leave its flag for the later requests of the slot.
        struct Clear<'a>(&'a mut HelperProc);
        impl Drop for Clear<'_> {
            fn drop(&mut self) {
                self.0.job_stop = None;
            }
        }
        self.job_stop = Some(Arc::clone(stop));
        job(Clear(self).0)
    }

    /// The check of both stops, for a wait that does not borrow the slot.
    fn stopped(&self) -> impl Fn() -> bool + use<> {
        let stops = [Some(Arc::clone(&self.stop)), self.job_stop.clone()];
        move || stops.iter().flatten().any(|s| s.load(Ordering::Relaxed))
    }

    fn start(&mut self, timeout: Duration) -> Result<Running, ProcError> {
        let args: Vec<&str> = self.args.iter().map(String::as_str).collect();
        // glibc gives each thread 64 MiB of the address space for its own `malloc` arena, which a large photo needs. When an
        // allocation fails, it can also ask for the CPU count, and seccomp kills the process at this system call. With one
        // arena, it does neither, and the decode takes the same time.
        let env: &[_] = match self.threads {
            1 => &[],
            _ => &[("MALLOC_ARENA_MAX", "1")],
        };
        let mut helper = Helper::spawn(&self.program, &args, env).map_err(ProcError::Spawn)?;
        let sink = Arc::new(Mutex::new((self.log)()));
        let log_spent = Arc::new(AtomicBool::new(false));
        // An early return drops `helper`, which kills and reaps it.
        let log = match helper.take_stderr() {
            Some(pipe) => {
                // Opened before the first reap of the child, so the pidfd names this helper. `None` on a kernel
                // before 5.3: then the deadline stops a helper that keeps running.
                // `waitid` fails with ECHILD when the pidfd names a process that is not a child of this process.
                let child = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
                let pidfd = Pid::from_raw(helper.id() as i32)
                    .and_then(|pid| pidfd_open(pid, PidfdFlags::empty()).ok())
                    .filter(|fd| waitid(WaitId::PidFd(fd.as_fd()), child).is_ok());
                let reader = Reader {
                    sink: sink.clone(),
                    budget: self.budget.clone(),
                    spent: log_spent.clone(),
                    pidfd,
                };
                let started = reader.spawn(pipe).map_err(|e| {
                    ProcError::Spawn(io::Error::new(e.kind(), format!("log reader thread: {e}")))
                })?;
                Some(started)
            }
            None => None,
        };
        let mut running = Running {
            helper,
            log,
            log_spent,
            requests: 0,
        };
        let hello = Request {
            seq: 0,
            op: Op::Hello,
        };
        let checked = running
            .helper
            .reply(timeout, &self.stopped())
            .map_err(|e| channel_error(&mut running.helper, e))
            .and_then(|f| {
                let checked = check_reply(&hello, &f, self.role, &[]).map_err(ProcError::Hello)?;
                match checked.result() {
                    Ok(Payload::Hello(h)) if h.threads != self.threads => {
                        Err(ProcError::Hello(vernicia_proto::Error::Threads(h.threads)))
                    }
                    _ => Ok(checked),
                }
            });
        match checked {
            Ok(c) => {
                if let Ok(Payload::Hello(h)) = c.result() {
                    let line = format!(
                        "hello: protocol {}, role {:?}, threads {}, Landlock ABI {}, layers {:?}",
                        h.proto,
                        h.role,
                        h.threads,
                        h.landlock_abi,
                        &h.layers[..]
                    );
                    if self.last_hello.as_ref() != Some(&line) {
                        (sink.lock().unwrap_or_else(PoisonError::into_inner))(line.as_bytes());
                        self.last_hello = Some(line);
                    }
                }
                Ok(running)
            }
            Err(e) => {
                running.stop();
                Err(e)
            }
        }
    }

    /// Sends one request and waits at most `timeout` for the reply, and as long again, at most `DEADLINE`, for a new
    /// helper's `Hello`.
    /// The fds of the frame are `inputs`, then `outs`: `op` names an input by its index in `inputs`, and output
    /// buffer i (in the order of `Op::out_slots`) as slot `inputs.len() + i`. On success the buffers come back
    /// sealed.
    ///
    /// Each input must be a regular file, open read-only (`O_RDONLY`) and without `O_PATH`. A writable fd would let
    /// the helper change the file through a shared mapping, and RLIMIT_FSIZE does not stop a store to a mapping. An
    /// `O_PATH` fd has the access mode `O_RDONLY`, but the helper could use it as a folder fd or a path handle. A
    /// file on procfs or sysfs is refused: `/proc/self/mem` would give the memory of the main process. The
    /// helper reads each input with `pread` only. The main process also uses only `pread` on an input fd that it
    /// gave to a helper: the file offset belongs to the open file description, which the helper shares.
    ///
    /// Each error, and each `Err` reply of the helper, ends the helper. The next request starts a new one. Each
    /// error other than `Usage` and `Stopped` is a crash, and so is a helper that spent the log budget after a good
    /// reply. The next start waits `backoff` of the crash count. The count goes back to 0 after `BACKOFF_QUIET`
    /// without a crash.
    pub fn request(
        &mut self,
        op: Op,
        inputs: &[BorrowedFd],
        outs: Vec<OutBuf>,
        timeout: Duration,
    ) -> Result<(Checked, Vec<Sealed>), ProcError> {
        if op == Op::Hello {
            return Err(ProcError::Usage("Hello is not a request"));
        }
        let slots = op.out_slots();
        let matches = slots.len() == outs.len()
            && slots
                .iter()
                .enumerate()
                .all(|(i, s)| usize::from(s.0) == inputs.len() + i);
        if !matches {
            return Err(ProcError::Usage("output buffers do not match the slots"));
        }
        let read_only = |fd: &BorrowedFd| {
            fcntl_getfl(fd)
                .is_ok_and(|f| f & OFlags::ACCMODE == OFlags::RDONLY && !f.contains(OFlags::PATH))
                && fstat(fd).is_ok_and(|st| FileType::from_raw_mode(st.st_mode).is_file())
                && fstatfs(fd)
                    .is_ok_and(|f| f.f_type != PROC_SUPER_MAGIC && f.f_type != SYSFS_MAGIC)
        };
        if !inputs.iter().all(read_only) {
            return Err(ProcError::Usage(
                "an input fd is not a read-only regular file",
            ));
        }
        let stopped = self.stopped();
        if stopped() {
            return Err(ProcError::Stopped);
        }
        self.last_deadline = timeout;
        self.seq = self.seq.wrapping_add(1);
        let req = Request { seq: self.seq, op };
        let frame = encode(&req).map_err(|_| ProcError::Usage("request frame too large"))?;
        let fds: Vec<BorrowedFd> = inputs
            .iter()
            .copied()
            .chain(outs.iter().map(AsFd::as_fd))
            .collect();
        // Each image of a batch counts, so one helper never sees more than `MAX_REQUESTS` files.
        let files = match &req.op {
            Op::DecodeCached { items, .. } => items.len().max(1) as u32,
            _ => 1,
        };
        // A helper with too few requests left for the batch ends before the send. This is no crash, but `stop` can
        // report a spent log budget.
        if let Some(r) = self
            .running
            .take_if(|r| r.requests + files > MAX_REQUESTS && !r.log_spent.load(Ordering::SeqCst))
            && r.stop()
        {
            self.crash();
        }
        // A kept helper that spent the log budget after its reply is a crash. A kept helper that a signal of
        // `END_SIGNALS` ended counts as one for the back-off, and the request goes to a new helper.
        if let Some(r) = self
            .running
            .take_if(|r| r.log_spent.load(Ordering::SeqCst) || end_signal(&mut r.helper).is_some())
        {
            r.stop();
            self.crash();
        }
        let mut running = match self.running.take() {
            Some(r) => r,
            None => {
                std::thread::sleep(self.next_wait());
                let started = self.start(timeout.min(DEADLINE));
                if matches!(&started, Err(e) if !matches!(e, ProcError::Stopped)) {
                    self.crash();
                }
                started?
            }
        };
        let result = running
            .helper
            .send(&frame, &fds)
            .and_then(|()| running.helper.reply(timeout, &stopped))
            .map_err(|e| channel_error(&mut running.helper, e))
            .and_then(|reply| {
                let sealed = outs
                    .into_iter()
                    .map(OutBuf::seal)
                    .collect::<Result<Vec<_>, _>>()
                    .map_err(ProcError::Seal)?;
                let lens: Vec<_> = sealed.iter().map(Sealed::len).collect();
                let checked =
                    check_reply(&req, &reply, self.role, &lens).map_err(ProcError::Reply)?;
                Ok((checked, sealed))
            });
        let result = match result {
            Err(ProcError::Stopped) => Err(ProcError::Stopped),
            _ if running.log_spent.load(Ordering::SeqCst) => Err(ProcError::LogBudget),
            r => r,
        };
        running.requests += files;
        let keep =
            matches!(&result, Ok((c, _)) if c.result().is_ok()) && running.requests < MAX_REQUESTS;
        // The reader can see the overflow only after the reply: `stop` reports it.
        let spent_late = if keep {
            self.running = Some(running);
            false
        } else {
            running.stop()
        };
        if spent_late || matches!(&result, Err(e) if !matches!(e, ProcError::Stopped)) {
            self.crash();
        }
        result
    }

    /// Sends `Op::Thumb` for `file` with an output buffer of `jpeg_buf_len(edge)` and the deadline of
    /// [`decode_deadline`]. A file above 12.5 MB gets an `Op::Probe` first, for the pixel count. Returns the JPEG bytes
    /// of the checked reply and the perceptual hash, or the `Err` reply of the helper.
    pub fn thumb(&mut self, file: BorrowedFd, edge: u32) -> Result<ThumbReply, ProcError> {
        let op = Op::Thumb {
            file: FdSlot(0),
            edge,
            out: FdSlot(1),
        };
        self.jpeg(file, edge, op)
    }

    /// Sends `Op::Preview` for `file`, as [`HelperProc::thumb`]. Returns the JPEG of the stored preview (VIEW-014), or the
    /// `Err` reply of the helper.
    pub fn stored_preview(
        &mut self,
        file: BorrowedFd,
        edge: u32,
    ) -> Result<Result<Vec<u8>, HelperError>, ProcError> {
        let op = Op::Preview {
            file: FdSlot(0),
            edge,
            out: FdSlot(1),
        };
        Ok(self.jpeg(file, edge, op)?.map(|(jpeg, _)| jpeg))
    }

    /// Sends `op`, which reads `file` in slot 0 and writes a JPEG of `edge` into slot 1.
    fn jpeg(&mut self, file: BorrowedFd, edge: u32, op: Op) -> Result<ThumbReply, ProcError> {
        let len = len_of(file);
        let mut deadline = decode_deadline(MAX_PIXELS, len);
        if deadline > DEADLINE {
            let size = match self.probe(file)? {
                Ok(p) => p.size,
                Err(e) => return Ok(Err(e)),
            };
            deadline = decode_deadline(u64::from(size.width) * u64::from(size.height), len);
        }
        // A failed memfd means that the request did not go out.
        let out = OutBuf::new(jpeg_buf_len(edge)).map_err(ProcError::Spawn)?;
        let (checked, sealed) = self.request(op, &[file], vec![out], deadline)?;
        let (len, phash) = match checked.into_result() {
            Ok(Payload::Thumb { len, phash, .. }) => (len, phash),
            Ok(Payload::Jpeg { len, .. }) => (len, [0; 8]),
            Ok(_) => unreachable!("check_reply gives the payload of the operation"),
            Err(e) => return Ok(Err(e)),
        };
        // check_reply proved len <= the buffer length, so it fits in usize.
        let mut jpeg = vec![0; len as usize];
        sealed[0]
            .read_at(0, &mut jpeg)
            .map_err(|e| ProcError::Seal(SealError::Io(e)))?;
        Ok(Ok((jpeg, phash)))
    }

    /// Sends the request of `batch`, with the deadline `DEADLINE`. Gives the checked and sealed images, or the `Err`
    /// reply of the helper: one bad image fails them all.
    pub fn decode_batch(
        &mut self,
        batch: Batch,
    ) -> Result<Result<Decoded, HelperError>, ProcError> {
        let Batch { op, srcs, outs } = batch;
        let inputs: Vec<_> = srcs.iter().map(SealedInput::as_fd).collect();
        let (checked, sealed) = self.request(op, &inputs, outs, DEADLINE)?;
        Ok(match checked.into_result() {
            Ok(Payload::Batch(sizes)) => Ok(Decoded { sizes, sealed }),
            Ok(_) => unreachable!("check_reply gives a Batch payload for Op::DecodeCached"),
            Err(e) => Err(e),
        })
    }

    /// [`Batch::new`], [`HelperProc::decode_batch`] and [`Decoded::read`] in one call. Only tests use it.
    pub fn decode_cached(
        &mut self,
        jpegs: &[&[u8]],
        edge: u32,
        cover: u32,
    ) -> Result<BatchReply, ProcError> {
        match self.decode_batch(Batch::new(jpegs, edge, cover)?)? {
            Ok(images) => images.read().map(Ok),
            Err(e) => Ok(Err(e)),
        }
    }

    /// Sends `Op::Probe` for `file` with the deadline `DEADLINE`. Returns the checked probe, or the `Err` reply of the
    /// helper. The first bytes of the file decide whether it is a video: a probe that says something else is a bad
    /// reply.
    pub fn probe(
        &mut self,
        file: BorrowedFd,
    ) -> Result<Result<vernicia_proto::ProbeInfo, HelperError>, ProcError> {
        let (checked, _) =
            self.request(Op::Probe { file: FdSlot(0) }, &[file], vec![], DEADLINE)?;
        match checked.into_result() {
            Ok(Payload::Probe(p)) => {
                let mut head = [0; 12];
                let full = rustix::io::pread(file, &mut head, 0) == Ok(head.len());
                if p.video.is_some() != (full && vernicia_proto::is_video(&head)) {
                    return Err(self.bad_reply(vernicia_proto::Error::WrongPayload));
                }
                Ok(Ok(*p))
            }
            Ok(_) => unreachable!("check_reply gives a Probe payload for Op::Probe"),
            Err(e) => Ok(Err(e)),
        }
    }

    /// Sends `Op::Motion` for `file`. The app uses the deadline `DEADLINE`. `size` is the size of the file that the
    /// main process read itself: a part that is not inside it is a bad reply.
    ///
    /// A crash, a hang, a bad reply and an `Err` reply are about this part only, so each one gives
    /// `Motion::Damaged(MOTION_STOPPED)`, and the next request works. The slot counts an `Err` reply as a crash here: a
    /// good helper sends none. The log gets the first failures of the slot and then a count (`logs_failure`).
    ///
    /// A `Sandbox` or `Internal` reply (the helper could not work) goes to the caller. It says nothing about the file.
    /// An error says nothing about it either: `Usage`, `Stopped`, or a helper that does not start, fails its `Hello`
    /// check or ends by a signal of `END_SIGNALS`.
    pub fn motion(
        &mut self,
        file: BorrowedFd,
        size: u64,
        timeout: Duration,
    ) -> Result<Result<Motion, HelperError>, ProcError> {
        let op = Op::Motion { file: FdSlot(0) };
        let failed = match self.request(op, &[file], vec![], timeout) {
            Ok((checked, _)) => match checked.into_result() {
                // check_reply proved that the sum does not overflow.
                Ok(Payload::Motion(Motion::Part { offset, len, .. })) if offset + len > size => {
                    self.bad_reply(vernicia_proto::Error::Motion)
                }
                Ok(Payload::Motion(m)) => return Ok(Ok(m)),
                Ok(_) => self.bad_reply(vernicia_proto::Error::WrongPayload),
                Err(e) => {
                    self.crash();
                    return Ok(match e.kind {
                        ErrKind::Sandbox | ErrKind::Internal => Err(e),
                        _ => Ok(self.motion_failed(&format!("{:?}: {}", e.kind, e.text))),
                    });
                }
            },
            Err(
                e @ (ProcError::Usage(_)
                | ProcError::Spawn(_)
                | ProcError::Hello(_)
                | ProcError::Stopped),
            ) => return Err(e),
            Err(e) => e,
        };
        Ok(Ok(self.motion_failed(&format!("{failed:?}"))))
    }

    /// The damaged part of a request that failed because of `why`, with a log line when `logs_failure` allows it.
    fn motion_failed(&mut self, why: &str) -> Motion {
        self.motion_failures = self.motion_failures.saturating_add(1);
        let n = self.motion_failures;
        if logs_failure(n) {
            warn(&format!(
                "{MOTION_STOPPED}: {why} (failure {n} of this slot)"
            ));
        }
        Motion::Damaged(MOTION_STOPPED.into())
    }

    /// Sends `Op::Full` for `file` with an output buffer of `size` in RGBA8, the upright size of the image, and the
    /// deadline `DEADLINE`: the viewer asks for at most 50 megapixels. Returns the size and the tightly packed RGBA8
    /// pixels of the checked reply, or the `Err` reply of the helper. `check_reply` proves that the buffer length is
    /// width x height x 4 of the reply. A reply with another size than `size` is a bad reply (`Dims`), also when its
    /// area is the same: a forged shape such as 50,000,000 x 2 would pass the area cap of `check_reply`. A size whose
    /// buffer length does not fit in `u64` and `usize` is `Usage`.
    pub fn full(&mut self, file: BorrowedFd, size: Size) -> Result<DecodedReply, ProcError> {
        self.pixels(file, size, false)
    }

    /// As [`HelperProc::full`], for the embedded preview of a RAW file: `size` is its upright size.
    pub fn preview(&mut self, file: BorrowedFd, size: Size) -> Result<DecodedReply, ProcError> {
        self.pixels(file, size, true)
    }

    fn pixels(
        &mut self,
        file: BorrowedFd,
        size: Size,
        preview: bool,
    ) -> Result<DecodedReply, ProcError> {
        let len = u64::from(size.width)
            .checked_mul(u64::from(size.height))
            .and_then(|a| a.checked_mul(4))
            .filter(|&l| usize::try_from(l).is_ok())
            .ok_or(ProcError::Usage("the full image size overflows"))?;
        let out = OutBuf::new(len).map_err(ProcError::Spawn)?;
        let op = Op::Full {
            file: FdSlot(0),
            format: PixelFormat::Rgba8,
            preview,
            out: FdSlot(1),
        };
        let (checked, sealed) = self.request(op, &[file], vec![out], DEADLINE)?;
        let got = match checked.into_result() {
            Ok(Payload::Pixels(got)) => got,
            Ok(_) => return Err(self.bad_reply(vernicia_proto::Error::WrongPayload)),
            Err(e) => return Ok(Err(e)),
        };
        if got != size {
            return Err(self.bad_reply(vernicia_proto::Error::Dims));
        }
        let mut px = vec![0; len as usize];
        sealed[0]
            .read_at(0, &mut px)
            .map_err(|e| ProcError::Seal(SealError::Io(e)))?;
        Ok(Ok((size, px)))
    }

    /// Stops the helper after a reply that passed `check_reply` and fails a check of the caller, as `request` does for
    /// a reply that fails `check_reply`.
    fn bad_reply(&mut self, e: vernicia_proto::Error) -> ProcError {
        if let Some(r) = self.running.take() {
            r.stop();
        }
        self.crash();
        ProcError::Reply(e)
    }

    fn crash(&mut self) {
        self.crashes = self.crashes.saturating_add(1);
        self.last_crash = Some(Instant::now());
    }

    /// The wait before the next start. After `BACKOFF_QUIET` without a crash, the crash count goes back to 0.
    fn next_wait(&mut self) -> Duration {
        if self
            .last_crash
            .is_some_and(|t| t.elapsed() >= BACKOFF_QUIET)
        {
            self.crashes = 0;
            self.last_crash = None;
        }
        backoff(self.crashes)
    }
}

/// One `Op::DecodeCached` request with its buffers. The making of the buffers and the read of the images need no helper,
/// so one thread can do them while the helper works for another thread.
pub struct Batch {
    op: Op,
    srcs: Vec<SealedInput>,
    outs: Vec<OutBuf>,
}

impl Batch {
    /// [`Batch::sealed`] for thumbnails of the cache.
    pub fn new(jpegs: &[&[u8]], edge: u32, cover: u32) -> Result<Batch, ProcError> {
        // One item above the limit is enough for the refusal.
        let jpegs = jpegs.iter().take(MAX_BATCH + 1);
        let srcs = jpegs.map(|j| sealed_input(j)).collect::<Result<_, _>>()?;
        Self::sealed(srcs, edge, cover)
    }

    /// The sealed thumbnails `srcs` (at most `MAX_BATCH`), and for each an output buffer of `edge` x `edge` RGBA8 pixels. The
    /// helper makes an image smaller, but not below `cover` pixels on a side.
    fn sealed(srcs: Vec<SealedInput>, edge: u32, cover: u32) -> Result<Batch, ProcError> {
        let n = srcs.len();
        // One item above the limit is enough for the refusal of `Bounded::new`, and each index fits in the `u8` of a slot.
        let items = (0..n.min(MAX_BATCH + 1))
            .map(|i| CachedItem {
                src: FdSlot(i as u8),
                out: FdSlot((n + i) as u8),
            })
            .collect();
        let items = Bounded::new(items).ok_or(ProcError::Usage("too many images in a batch"))?;
        let len = u64::from(edge) * u64::from(edge) * 4;
        Ok(Batch {
            op: Op::DecodeCached {
                items,
                edge,
                cover,
                format: PixelFormat::Rgba8,
            },
            srcs,
            outs: (0..n)
                .map(|_| {
                    let out = OutBuf::new(len)?;
                    // An image with sides of 4:3 that is less than 2 times too large for `cover`.
                    out.reserve((u64::from(cover) * u64::from(cover)).saturating_mul(8));
                    Ok(out)
                })
                .collect::<io::Result<_>>()
                .map_err(ProcError::Spawn)?,
        })
    }
}

/// A helper for the files of the locked view, and for nothing else (VLT-023). It has its own process, which starts for it
/// and ends at its drop. It takes only a [`SealedInput`], and no other helper takes one: a helper that a locked picture
/// took over cannot put its pixels into the output of a normal request, which goes to the thumbnail cache.
///
/// Store none of its output. The only exception is the JPEG of [`PrivateHelper::stored_preview`], which goes to a copy of
/// [`crate::copies`].
pub struct PrivateHelper(HelperProc);

impl PrivateHelper {
    /// As [`HelperProc::new`]. True in `stop` ends each request. The lines of the helper go nowhere: a line can have text
    /// of the locked picture.
    pub fn new(program: &Path, stop: &Arc<AtomicBool>) -> io::Result<PrivateHelper> {
        Self::start(program, &[], Self::no_log(), stop)
    }

    fn no_log() -> LogFactory {
        Box::new(|| Box::new(|_| {}))
    }

    /// For the tests: the arguments of the test mode of the helper, and a sink for its lines in place of
    /// the normal one.
    #[cfg(feature = "it")]
    pub fn with_args(
        program: &Path,
        args: &[&str],
        log: Option<LogFactory>,
        stop: &Arc<AtomicBool>,
    ) -> io::Result<PrivateHelper> {
        Self::start(program, args, log.unwrap_or_else(Self::no_log), stop)
    }

    /// For the tests: a request with no file, and the process of the helper after it.
    #[cfg(feature = "it")]
    pub fn ping(&mut self, deadline: Duration) -> (Result<Checked, ProcError>, Option<u32>) {
        let r = self.0.request(Op::Ping, &[], vec![], deadline);
        (r.map(|(c, _)| c), self.0.pid())
    }

    fn start(
        program: &Path,
        args: &[&str],
        log: LogFactory,
        stop: &Arc<AtomicBool>,
    ) -> io::Result<PrivateHelper> {
        let mut h = HelperProc::new(program, args, Role::Image, log)?;
        h.stop = Arc::clone(stop);
        Ok(PrivateHelper(h))
    }

    /// The images of the thumbnails `srcs`, as [`Batch::new`], [`HelperProc::decode_batch`] and [`Decoded::read`].
    pub fn thumbs(
        &mut self,
        srcs: Vec<SealedInput>,
        edge: u32,
        cover: u32,
    ) -> Result<BatchReply, ProcError> {
        match self.0.decode_batch(Batch::sealed(srcs, edge, cover)?)? {
            Ok(images) => images.read().map(Ok),
            Err(e) => Ok(Err(e)),
        }
    }

    /// As [`HelperProc::probe`].
    pub fn probe(
        &mut self,
        file: &SealedInput,
    ) -> Result<Result<vernicia_proto::ProbeInfo, HelperError>, ProcError> {
        self.0.probe(file.as_fd())
    }

    /// As [`HelperProc::full`].
    pub fn full(&mut self, file: &SealedInput, size: Size) -> Result<DecodedReply, ProcError> {
        self.0.full(file.as_fd(), size)
    }

    /// As [`HelperProc::preview`].
    pub fn preview(&mut self, file: &SealedInput, size: Size) -> Result<DecodedReply, ProcError> {
        self.0.preview(file.as_fd(), size)
    }

    /// As [`HelperProc::stored_preview`].
    pub fn stored_preview(
        &mut self,
        file: &SealedInput,
        edge: u32,
    ) -> Result<Result<Vec<u8>, HelperError>, ProcError> {
        self.0.stored_preview(file.as_fd(), edge)
    }
}

/// The images of a checked `Op::DecodeCached` reply, in sealed buffers.
pub struct Decoded {
    sizes: Bounded<Size, MAX_BATCH>,
    sealed: Vec<Sealed>,
}

impl Decoded {
    /// The size and the tightly packed RGBA8 pixels of each image, in the order of the request.
    pub fn read(self) -> Result<Vec<(Size, Vec<u8>)>, ProcError> {
        self.sizes
            .iter()
            .zip(&self.sealed)
            .map(|(&size, out)| {
                // check_reply proved that the pixels fit in the buffer.
                let mut px = vec![0; size.width as usize * size.height as usize * 4];
                out.read_at(0, &mut px)
                    .map_err(|e| ProcError::Seal(SealError::Io(e)))?;
                Ok((size, px))
            })
            .collect()
    }
}

/// Opens the helper program with `O_PATH`, after the checks of [`trusted`] on its folder and on the file. The file
/// must be a regular file, and its name is not a symlink. Its folder can be the target of a symlink. The checked
/// folder lets no other user put another file at the name before the open. The descriptor is above 3: the start of a
/// helper replaces the standard streams before the exec of `/proc/self/fd/<fd>`.
fn open_program(program: &Path) -> io::Result<OwnedFd> {
    let (Some(dir), Some(name)) = (program.parent(), program.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the helper path has no file name",
        ));
    };
    let dir = rustix::fs::open(
        dir,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    trusted(&fstat(&dir)?, program)?;
    let fd = rustix::fs::openat(
        &dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )?;
    let st = fstat(&fd)?;
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile {
        return Err(io::Error::other(format!(
            "{}: the helper is not a regular file",
            program.display()
        )));
    }
    trusted(&st, program)?;
    Ok(rustix::io::fcntl_dupfd_cloexec(&fd, 4)?)
}

/// The helper file and its folder belong to root, to this user or to the owner of the program file of this process
/// (`/proc/self/exe`), and no group or other user can write them. In a Flatpak, the files of the app show the
/// overflow uid, and the program of this process has the same owner. No other owner counts: an overflow uid alone
/// is not trusted, because any file of another user outside the namespace shows it.
fn trusted(st: &rustix::fs::Stat, program: &Path) -> io::Result<()> {
    let euid = rustix::process::geteuid().as_raw();
    let exe = std::fs::metadata("/proc/self/exe").map(|m| std::os::unix::fs::MetadataExt::uid(&m));
    let owner_ok = st.st_uid == 0 || st.st_uid == euid || exe.is_ok_and(|u| u == st.st_uid);
    if !owner_ok || st.st_mode & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{}: the helper or its folder has owner {} and mode {:o}: it must belong to root or to this user, \
                 with no write permission for the group and other users",
                program.display(),
                st.st_uid,
                st.st_mode & 0o7777
            ),
        ));
    }
    Ok(())
}

/// The name of each helper process: `argv[0]` and the thread name (`/proc/<pid>/comm`). The start executes
/// `/proc/self/fd/<n>`, and without this name `ps` and `top` would show only the number.
pub const HELPER_NAME: &str = "vernicia-helper";

/// Sets the thread name of the calling process to [`HELPER_NAME`] (`PR_SET_NAME`). The helper calls it before the
/// sandbox: the seccomp list does not allow `prctl`.
pub fn set_helper_name() -> io::Result<()> {
    rustix::thread::set_name(c"vernicia-helper")?;
    Ok(())
}

/// `bytes` as a sealed input.
fn sealed_input(bytes: &[u8]) -> Result<SealedInput, ProcError> {
    let mut buf = InputBuf::new(bytes.len() as u64).map_err(ProcError::Spawn)?;
    buf.write_all(bytes).map_err(ProcError::Spawn)?;
    buf.seal().map_err(ProcError::Seal)
}

impl Drop for HelperProc {
    fn drop(&mut self) {
        if let Some(r) = self.running.take() {
            r.stop();
        }
    }
}

/// The stderr reader of one helper process.
struct Reader {
    sink: Arc<Mutex<LogSink>>,
    budget: Arc<Mutex<LogBudget>>,
    spent: Arc<AtomicBool>,
    pidfd: Option<OwnedFd>,
}

impl Reader {
    /// Starts the reader thread. It reports its end on the channel. A failed thread start, for example at the
    /// thread limit, is an error and not a panic.
    fn spawn(
        self,
        mut pipe: impl Read + Send + 'static,
    ) -> io::Result<(JoinHandle<()>, mpsc::Receiver<()>)> {
        let (tx, rx) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("helper-log".into())
            .spawn(move || {
                let mut sink = |line: &[u8]| {
                    let prefixed = [STDERR_PREFIX, line].concat();
                    (self.sink.lock().unwrap_or_else(PoisonError::into_inner))(&prefixed)
                };
                if read_log(&mut pipe, &mut sink, &self.budget) {
                    // The flag comes before the close: the helper sees EPIPE only after the slot can see the flag.
                    self.spent.store(true, Ordering::SeqCst);
                    // One warning until the budget gives a line again: the warning is not a free log channel.
                    let mut budget = self.budget.lock().unwrap_or_else(PoisonError::into_inner);
                    if !std::mem::replace(&mut budget.warned, true) {
                        warn("a helper spent the log budget of its slot, the slot stops it");
                    }
                    drop(budget);
                    if let Some(fd) = &self.pidfd {
                        let _ = pidfd_send_signal(fd, Signal::KILL);
                    }
                }
                drop(pipe);
                let _ = tx.send(());
            })?;
        Ok((thread, rx))
    }
}

/// Reads the stderr pipe of one helper until it closes, or until the slot budget is spent. Each line goes to
/// `sink`, cut at `LOG_LINE_BYTES`. The reader keeps reading after the sink drops lines: a full pipe would block the
/// helper. Returns true when the budget is spent. The caller then closes the pipe, so the helper gets EPIPE.
fn read_log(pipe: &mut impl Read, sink: &mut dyn FnMut(&[u8]), budget: &Mutex<LogBudget>) -> bool {
    let take = |bytes, lines| {
        budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take(bytes, lines)
    };
    let mut line = Vec::new();
    let mut buf = vec![0; LOG_CHUNK];
    loop {
        let n = match pipe.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        let mut chunk = &buf[..n];
        while !chunk.is_empty() {
            let newline = chunk.iter().position(|&b| b == b'\n');
            let part = &chunk[..newline.unwrap_or(chunk.len())];
            let used = part.len() + usize::from(newline.is_some());
            if !take(used, u32::from(newline.is_some())) {
                return true;
            }
            let room = LOG_LINE_BYTES.saturating_sub(line.len());
            line.extend_from_slice(&part[..part.len().min(room)]);
            if newline.is_some() {
                sink(&line);
                line.clear();
            }
            chunk = &chunk[used..];
        }
    }
    if !line.is_empty() {
        if !take(0, 1) {
            return true;
        }
        sink(&line);
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    /// 1,000 failed parts of one slot write 11 lines: the first 5, then one at each power of two. The last line has
    /// the count 512.
    #[test]
    fn the_log_of_failed_parts_is_capped() {
        let lines: Vec<u32> = (1..=1000).filter(|&n| logs_failure(n)).collect();
        assert_eq!(lines, [1, 2, 3, 4, 5, 8, 16, 32, 64, 128, 256, 512]);
    }

    /// ARC-011: a small image keeps 30 s, and the deadline grows with the pixel count up to 120 s at the pixel cap. The
    /// margin: `SLOW_NS` for each pixel, 4 times the slowest measured decode, fits at each count. A small file that
    /// claims the pixel cap gets no more time. No count gives more than the maximum.
    #[test]
    fn the_decode_deadline_grows_with_the_pixels() {
        const MP: u64 = 1_000_000;
        const SLOW_NS: u64 = 184;
        let secs = |pixels, len| decode_deadline(pixels, len).as_secs_f64();
        for (mp, want) in [
            (0, 30.0),
            (12, 30.0),
            (100, 30.0),
            (200, 60.0),
            (400, 120.0),
        ] {
            assert_eq!(secs(mp * MP, mp * MP), want, "{mp} megapixels");
            assert!((mp * MP * SLOW_NS) as f64 / 1e9 < want);
        }
        assert_eq!(
            DECODE_DEADLINE_MAX.as_secs_f64(),
            secs(MAX_PIXELS, u64::MAX)
        );
        assert_eq!(decode_deadline(u64::MAX, u64::MAX), DECODE_DEADLINE_MAX);
        assert_eq!(secs(400 * MP, 12 * MP), 30.0, "a small file");
        assert_eq!(secs(400 * MP, 25 * MP), 60.0);
        assert_eq!(secs(400 * MP, 50 * MP), 120.0);
    }

    /// The lines of `input`, and true when the budget ran out.
    fn read(input: &[u8], budget: &Mutex<LogBudget>) -> (Vec<Vec<u8>>, bool) {
        let mut got = Vec::new();
        let spent = read_log(
            &mut Cursor::new(input),
            &mut |l: &[u8]| got.push(l.to_vec()),
            budget,
        );
        (got, spent)
    }

    fn lines(input: &[u8]) -> Vec<Vec<u8>> {
        let (got, spent) = read(input, &Mutex::new(LogBudget::new()));
        assert!(!spent);
        got
    }

    /// The most that the budget can give in `secs` seconds from full: the burst, the refill and one line or one
    /// chunk of rounding.
    fn most(burst: u32, rate: u32, secs: f64) -> f64 {
        f64::from(burst) + f64::from(rate) * secs + 1.0
    }

    #[test]
    fn read_log_cuts_long_lines() {
        let mut input = vec![b'a'; LOG_LINE_BYTES];
        input.push(b'\n');
        input.extend(vec![b'b'; 100_000]);
        input.extend(b"\nnext\nlast");
        let got = lines(&input);
        assert_eq!(got.len(), 4);
        assert_eq!(got[0], vec![b'a'; LOG_LINE_BYTES]);
        // A line past the cap keeps its first `LOG_LINE_BYTES` bytes. The next line starts after its newline.
        assert_eq!(got[1], vec![b'b'; LOG_LINE_BYTES]);
        assert_eq!(got[2], b"next");
        // End of file without a newline still gives the last line.
        assert_eq!(got[3], b"last");
    }

    #[test]
    fn read_log_empty() {
        assert!(lines(b"").is_empty());
        assert_eq!(lines(b"\n"), vec![Vec::<u8>::new()]);
    }

    /// A newline flood spends the line budget: the reader stops, and the next reader of the same slot gets no new
    /// burst. Control: a flood of the burst size with a full budget passes each line.
    #[test]
    fn read_log_line_budget() {
        let flood = vec![b'\n'; 3000];
        let budget = Mutex::new(LogBudget::new());
        let t = Instant::now();
        let (first, spent) = read(&flood, &budget);
        assert!(spent);
        let (second, spent) = read(&flood, &budget);
        assert!(spent);
        let secs = t.elapsed().as_secs_f64();
        let total = (first.len() + second.len()) as f64;
        assert!(first.len() >= LOG_BURST_LINES as usize, "{}", first.len());
        assert!(
            total <= most(LOG_BURST_LINES, LOG_RATE_LINES, secs),
            "{total} in {secs} s"
        );
        let burst = vec![b'\n'; LOG_BURST_LINES as usize];
        assert_eq!(lines(&burst).len(), LOG_BURST_LINES as usize);
    }

    /// An endless line spends the byte budget, also when the reader keeps none of its bytes.
    #[test]
    fn read_log_byte_budget() {
        let line = vec![b'a'; 4 * LOG_BURST_BYTES as usize];
        let budget = Mutex::new(LogBudget::new());
        let t = Instant::now();
        let (got, spent) = read(&line, &budget);
        let left = budget.lock().unwrap().bytes;
        assert!(spent);
        assert!(got.is_empty());
        let secs = t.elapsed().as_secs_f64();
        assert!(
            left < most(0, LOG_RATE_BYTES, secs) + LOG_CHUNK as f64,
            "{left}"
        );
    }

    #[test]
    fn log_budget_refills_at_the_rate() {
        let mut b = LogBudget::new();
        assert!(b.take(LOG_BURST_BYTES as usize, LOG_BURST_LINES));
        assert!(!b.take(0, 2));
        b.at -= Duration::from_secs(1);
        assert!(b.take(0, LOG_RATE_LINES));
        assert!(!b.take(0, 2));
        b.at -= Duration::from_secs(3600);
        assert!(b.take(LOG_BURST_BYTES as usize, LOG_BURST_LINES));
        assert!(!b.take(0, 2));
    }

    #[test]
    fn backoff_doubles_to_the_cap() {
        assert_eq!(backoff(0), Duration::ZERO);
        assert_eq!(backoff(1), Duration::from_millis(10));
        assert_eq!(backoff(2), Duration::from_millis(20));
        assert_eq!(backoff(7), Duration::from_millis(640));
        assert_eq!(backoff(8), BACKOFF_MAX);
        assert_eq!(backoff(17), BACKOFF_MAX);
        assert_eq!(backoff(u32::MAX), BACKOFF_MAX);
    }

    /// The owner rule: root, this user and the owner of `/proc/self/exe` pass. Another uid fails, also the
    /// overflow uid. Control: the same file with the uid of this process passes.
    #[test]
    fn only_trusted_owners_pass() {
        let exe = std::env::current_exe().unwrap();
        let mut st = rustix::fs::stat(&exe).unwrap();
        assert!(trusted(&st, &exe).is_ok());
        let euid = rustix::process::geteuid().as_raw();
        let exe_uid = st.st_uid;
        for uid in [0, euid, exe_uid] {
            st.st_uid = uid;
            assert!(trusted(&st, &exe).is_ok(), "{uid}");
        }
        for uid in [65534, 12345] {
            if uid == euid || uid == exe_uid {
                continue;
            }
            st.st_uid = uid;
            assert!(trusted(&st, &exe).is_err(), "{uid}");
        }
        st.st_uid = euid;
        st.st_mode |= 0o002;
        assert!(trusted(&st, &exe).is_err());
    }

    /// The flag of `stop_with` ends with its job, also when the job panics. Control: the flag stops the slot in the job.
    #[test]
    fn a_panic_of_a_job_clears_its_stop() {
        let exe = std::env::current_exe().unwrap();
        let mut p =
            HelperProc::new(&exe, &[], Role::Image, Box::new(|| Box::new(|_: &[u8]| {}))).unwrap();
        let stop = Arc::new(AtomicBool::new(true));
        let job = std::panic::AssertUnwindSafe(|| {
            p.stop_with(&stop, |p| {
                assert!(p.stopped()(), "control");
                std::panic::resume_unwind(Box::new("the panic of the job"));
            })
        });
        let e = std::panic::catch_unwind(job).unwrap_err();
        assert_eq!(e.downcast_ref(), Some(&"the panic of the job"));
        assert!(!p.stopped()());
    }

    /// The crash count stays until `BACKOFF_QUIET` passes without a crash. Control: a crash just now keeps it.
    #[test]
    fn backoff_resets_only_after_quiet() {
        // A program of this user: in the namespace of tools/test-it.sh, a file of root such as /bin/false shows the
        // overflow uid and is not trusted.
        let exe = std::env::current_exe().unwrap();
        let mut p =
            HelperProc::new(&exe, &[], Role::Image, Box::new(|| Box::new(|_: &[u8]| {}))).unwrap();
        for _ in 0..5 {
            p.crash();
        }
        assert_eq!(p.next_wait(), backoff(5));
        p.last_crash = Some(Instant::now() - BACKOFF_QUIET + Duration::from_secs(1));
        assert_eq!(p.next_wait(), backoff(5));
        p.last_crash = Some(Instant::now() - BACKOFF_QUIET);
        assert_eq!(p.next_wait(), Duration::ZERO);
        assert_eq!(p.crashes, 0);
    }
}
