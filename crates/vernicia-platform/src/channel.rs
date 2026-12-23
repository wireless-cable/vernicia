//! The helper channel: a `SOCK_SEQPACKET` socketpair, one frame for each message, fds through SCM_RIGHTS
//! (AD-4). The helper end is stdin at the start of the helper, then fd 3. A reply carries no fd.

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::{DupFlags, Errno, dup3};
use rustix::net::{
    AddressFamily, RecvAncillaryBuffer, RecvAncillaryMessage, RecvFlags, ReturnFlags,
    SendAncillaryBuffer, SendAncillaryMessage, SendFlags, SocketFlags, SocketType, recvmsg,
    sendmsg, socketpair, sockopt,
};
use std::io::{self, IoSlice, IoSliceMut};
use std::mem::{ManuallyDrop, MaybeUninit};
use std::os::fd::{AsFd, BorrowedFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::process::CommandExt;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::process::{Child, ChildStderr, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError, mpsc};
use std::time::{Duration, Instant};
use vernicia_proto::{MAX_BATCH, MAX_FRAME};

/// The fd number of the channel in the helper.
pub const HELPER_FD: RawFd = 3;
/// A wait for a reply looks at the stop of its caller after each of these times.
const STOP_POLL: Duration = Duration::from_millis(50);
/// Maximum number of fds in one request frame: a `DecodeCached` batch has two for each item.
pub const MAX_FDS: usize = 2 * MAX_BATCH;

#[derive(Debug)]
pub enum ChannelError {
    Io(io::Error),
    /// The peer closed its end, or it sent an empty frame.
    Closed,
    /// The frame was longer than `MAX_FRAME`.
    Truncated,
    /// The frame had more fds than the receiver accepts, or other control data. A reply with any fd also gives
    /// this error. The fds that came are closed.
    ControlTruncated,
    /// No reply came before the deadline.
    Timeout,
    /// The caller stopped the wait.
    Stopped,
}

impl From<io::Error> for ChannelError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

impl From<Errno> for ChannelError {
    /// A peer that ends with unread frames gives ECONNRESET, and a send to an ended peer gives EPIPE.
    fn from(e: Errno) -> Self {
        match e {
            Errno::CONNRESET | Errno::PIPE => Self::Closed,
            e => Self::Io(e.into()),
        }
    }
}

/// One end of the channel.
#[derive(Debug)]
pub struct Channel(OwnedFd);

impl Channel {
    /// A new channel. The second value is the end for the helper. Both ends are close-on-exec.
    pub fn pair() -> io::Result<(Channel, OwnedFd)> {
        let (a, b) = socketpair(
            AddressFamily::UNIX,
            SocketType::SEQPACKET,
            SocketFlags::CLOEXEC,
            None,
        )?;
        Ok((Channel(a), b))
    }

    /// Helper side: takes the channel from stdin, where `Helper::spawn` puts it, and moves it to fd 3. Then stdin is
    /// /dev/null, and each fd above 3 that the main process leaked is closed. Stdin must be a `SOCK_SEQPACKET` socket.
    /// Call it before the process opens another fd. A second call fails.
    pub fn from_helper_fd() -> io::Result<Channel> {
        static TAKEN: AtomicBool = AtomicBool::new(false);
        if TAKEN.swap(true, Ordering::SeqCst) {
            return Err(io::Error::other("the channel is already taken"));
        }
        let stdin = io::stdin();
        if sockopt::socket_type(&stdin)? != SocketType::SEQPACKET {
            return Err(io::Error::other("stdin is not a SOCK_SEQPACKET socket"));
        }
        // SAFETY: the caller promises that the process owns no fd above 2, so a leaked fd 3 has no owner here.
        // `dup2` closes it. `TAKEN` makes `owned` the only owner of the new fd 3.
        #[expect(unsafe_code)]
        let mut owned = ManuallyDrop::new(unsafe { OwnedFd::from_raw_fd(HELPER_FD) });
        dup3(&stdin, &mut owned, DupFlags::CLOEXEC)?;
        let owned = ManuallyDrop::into_inner(owned);
        rustix::stdio::dup2_stdin(std::fs::File::open("/dev/null")?)?;
        // SAFETY: as above: no fd above 3 has an owner in this process.
        #[expect(unsafe_code)]
        let closed = unsafe { libc::syscall(libc::SYS_close_range, 4u32, u32::MAX, 0) };
        if closed != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Channel(owned))
    }

    /// Sends one frame with `fds`. It does not block: a full socket buffer is an error.
    pub fn send(&self, frame: &[u8], fds: &[BorrowedFd]) -> Result<(), ChannelError> {
        let mut space = vec![MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(fds.len()))];
        let mut control = SendAncillaryBuffer::new(&mut space);
        if !fds.is_empty() && !control.push(SendAncillaryMessage::ScmRights(fds)) {
            return Err(io::Error::other("control buffer too small").into());
        }
        let sent = sendmsg(
            &self.0,
            &[IoSlice::new(frame)],
            &mut control,
            SendFlags::DONTWAIT | SendFlags::NOSIGNAL,
        )?;
        if sent != frame.len() {
            return Err(ChannelError::Truncated);
        }
        Ok(())
    }

    /// Receives one frame and at most `max_fds` fds. It blocks until a frame comes. A frame that is longer than
    /// `MAX_FRAME`, or that has more than `max_fds` fds, is an error, and its fds are closed.
    pub fn recv(&self, max_fds: usize) -> Result<(Vec<u8>, Vec<OwnedFd>), ChannelError> {
        self.recv_flags(max_fds, RecvFlags::empty())
    }

    fn recv_flags(
        &self,
        max_fds: usize,
        flags: RecvFlags,
    ) -> Result<(Vec<u8>, Vec<OwnedFd>), ChannelError> {
        let mut buf = vec![0; MAX_FRAME];
        // No control buffer for `max_fds == 0`: the kernel installs no fd and sets MSG_CTRUNC when fds came.
        let len = if max_fds == 0 {
            0
        } else {
            rustix::cmsg_space!(ScmRights(max_fds))
        };
        let mut space = vec![MaybeUninit::uninit(); len];
        let mut control = RecvAncillaryBuffer::new(&mut space);
        let msg = recvmsg(
            &self.0,
            &mut [IoSliceMut::new(&mut buf)],
            &mut control,
            RecvFlags::CMSG_CLOEXEC | flags,
        )?;
        // Each error return drops `control`, which closes the fds that came.
        if msg.flags.contains(ReturnFlags::TRUNC) {
            return Err(ChannelError::Truncated);
        }
        if msg.flags.contains(ReturnFlags::CTRUNC) {
            return Err(ChannelError::ControlTruncated);
        }
        if msg.bytes == 0 {
            return Err(ChannelError::Closed);
        }
        let mut fds = Vec::new();
        for m in control.drain() {
            match m {
                RecvAncillaryMessage::ScmRights(r) => fds.extend(r),
                _ => return Err(ChannelError::ControlTruncated),
            }
        }
        // The control buffer is rounded up to the cmsg alignment, so it can hold more than `max_fds` fds.
        if fds.len() > max_fds {
            return Err(ChannelError::ControlTruncated);
        }
        buf.truncate(msg.bytes);
        Ok((buf, fds))
    }

    /// Waits until a frame can be read, at most until `deadline`, or until `stop` gives true.
    pub fn wait(&self, deadline: Instant, stop: &dyn Fn() -> bool) -> Result<(), ChannelError> {
        loop {
            if stop() {
                return Err(ChannelError::Stopped);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ChannelError::Timeout);
            }
            let left = left.min(STOP_POLL);
            let timeout = Timespec {
                tv_sec: left.as_secs().try_into().unwrap_or(i64::MAX),
                tv_nsec: left.subsec_nanos().into(),
            };
            let mut fds = [PollFd::new(&self.0, PollFlags::IN)];
            match poll(&mut fds, Some(&timeout)) {
                Ok(0) | Err(Errno::INTR) => continue,
                // POLLHUP and POLLERR also end the wait: `recv` then reports the closed socket.
                Ok(_) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Main side: receives one reply frame before `deadline` and before `stop` gives true. A reply that carries any fd
    /// is an error, and the kernel closes its fds: they never enter the fd table of the main process.
    pub fn recv_reply(
        &self,
        deadline: Instant,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, ChannelError> {
        self.wait(deadline, stop)?;
        // DONTWAIT: a wake-up with no frame gives EAGAIN, not a wait past the deadline.
        let (frame, fds) = self.recv_flags(0, RecvFlags::DONTWAIT)?;
        debug_assert!(fds.is_empty());
        Ok(frame)
    }
}

impl From<OwnedFd> for Channel {
    /// Any end of `pair`, for example both ends in one process.
    fn from(fd: OwnedFd) -> Self {
        Self(fd)
    }
}

impl AsFd for Channel {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

type Job = Box<dyn FnOnce() + Send>;

/// Starts `cmd` on a thread that lives as long as this process. The parent-death signal of a child belongs to the
/// thread that started it. Thus the end of a pool thread does not end a helper, and each end of the process does.
fn spawn_for_good(mut cmd: Command) -> io::Result<Child> {
    static STARTER: Mutex<Option<mpsc::Sender<Job>>> = Mutex::new(None);
    run_for_good(&STARTER, move || cmd.spawn())
}

/// Runs `f` on the thread of `starter`, and starts this thread when there is none or when it ended. A panic of `f` is
/// an error, and the thread goes on: its end would end each helper that it started.
///
/// The wait for the result has no deadline. A start that comes after a deadline would leave a child that nobody reaps,
/// and a start that hangs would hold each later start too.
fn run_for_good<T: Send + 'static>(
    starter: &Mutex<Option<mpsc::Sender<Job>>>,
    f: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    let (tx, rx) = mpsc::sync_channel(1);
    let job: Job = Box::new(move || {
        let _ = tx.send(f());
    });
    let mut starter = starter.lock().unwrap_or_else(PoisonError::into_inner);
    let unsent = match &*starter {
        Some(jobs) => jobs.send(job).err().map(|e| e.0),
        None => Some(job),
    };
    if let Some(job) = unsent {
        let (jobs, queue) = mpsc::channel::<Job>();
        std::thread::Builder::new()
            .name("helper-start".into())
            .spawn(move || {
                for job in queue {
                    let _ = catch_unwind(AssertUnwindSafe(job));
                }
            })?;
        // The new thread owns `queue`, so the send does not fail.
        let _ = jobs.send(job);
        *starter = Some(jobs);
    }
    drop(starter);
    rx.recv()
        .unwrap_or_else(|_| Err(io::Error::other("the start of the helper panicked")))
}

/// A helper process with its channel. A failed send, a reply error and a missed deadline kill the process and
/// reap it (AD-5). Drop does the same.
#[derive(Debug)]
pub struct Helper {
    child: Child,
    channel: Channel,
}

impl Helper {
    /// Starts `program` as a helper. `spawn` owns the helper's start state:
    /// - stdin is the helper end of a new channel. `Channel::from_helper_fd` moves it to fd 3, and closes each other
    ///   fd above 2 that a library opened with no close-on-exec flag;
    /// - the environment has only the variables of `env`;
    /// - stdout is /dev/null, and stderr is a pipe (`take_stderr`) for the capped log reader.
    ///
    /// The helper gets SIGKILL when the process of the caller ends ([`spawn_for_good`], `sandbox::apply`).
    ///
    /// No code runs between the fork and the exec (`pre_exec`): then the standard library uses `posix_spawn`, which
    /// does not copy the page tables. A `fork` of a window process with much memory takes some 10 ms, and it stops the
    /// UI thread for that time.
    ///
    /// `program` must be an absolute path: a relative path depends on the working folder and on `PATH`.
    pub fn spawn(program: &Path, args: &[&str], env: &[(&str, &str)]) -> io::Result<Helper> {
        if !program.is_absolute() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "helper path is not absolute",
            ));
        }
        let (channel, end) = Channel::pair()?;
        let mut cmd = Command::new(program);
        // `argv[0]` names the helper, not the path `/proc/self/fd/<n>` that the slot executes.
        cmd.arg0(crate::helper::HELPER_NAME);
        cmd.args(args)
            .env_clear()
            .envs(env.iter().copied())
            .stdin(end)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let child = spawn_for_good(cmd)?;
        Ok(Helper { child, channel })
    }

    /// The read end of the helper's stderr. `None` after the first call.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Sends one request frame with its fds.
    pub fn send(&mut self, frame: &[u8], fds: &[BorrowedFd]) -> Result<(), ChannelError> {
        self.channel.send(frame, fds).inspect_err(|_| self.kill())
    }

    /// Waits at most `timeout` for one reply frame. The wait also ends when `stop` gives true. The caller gives the
    /// frame to `check_reply`.
    pub fn reply(
        &mut self,
        timeout: Duration,
        stop: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>, ChannelError> {
        self.channel
            .recv_reply(Instant::now() + timeout, stop)
            .inspect_err(|_| self.kill())
    }

    /// SIGKILL, then reap.
    pub fn kill(&mut self) {
        // Both fail only when the child is already reaped.
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// The exit status when the child has ended and is reaped, else `None`.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A start that panics gives an error, and the thread lives on for the next start. When the thread is gone, the
    /// next start makes a new one.
    #[test]
    fn a_panic_of_a_start_does_not_stop_the_next_start() {
        let (gone, _) = mpsc::channel();
        let starter = Mutex::new(Some(gone));
        let id = || run_for_good(&starter, || Ok(std::thread::current().id()));
        let first = id().expect("a new thread for the one that ended");
        assert_ne!(first, std::thread::current().id());
        let e = run_for_good::<()>(&starter, || panic!("a panic of the test")).unwrap_err();
        assert!(e.to_string().contains("panicked"), "{e}");
        assert_eq!(id().unwrap(), first);
    }
}
