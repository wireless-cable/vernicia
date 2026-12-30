//! Can another program still write to a file? A program can have a file open, and stop between two writes for a long
//! time. Its descriptor writes to the inode, also after the delete of the name, so a delete would lose the rest of the file.
//!
//! The kernel gives a read lease (`F_SETLEASE`) only for a file that nobody has open for a write. It gives none for a file of
//! another user, and not on each file system. On NFS and SMB, "no" can also mean that the server gave no promise for the file. Then only a file whose modification time is older than [`QUIET`] counts as closed:
//! a program that waits longer between two writes is not found. The modification time and not the status change time, because
//! some file systems give the present time for it, and a copy gets the time of its source only at the end.

use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use libc::c_int;
use rustix::io::Errno;

use crate::pinned::mtime_ns;

/// Not in `libc` for each target. The number is the same on each Linux target.
const F_SETSIG: c_int = 10;
/// Without a lease: the time after the last write in which a file counts as open.
const QUIET: Duration = Duration::from_secs(10);

/// True when a program has the regular file `file` open for a write, or can have it. `file` must be open for a read only.
pub(crate) fn is_written(file: impl AsFd) -> rustix::io::Result<bool> {
    let fd = file.as_fd();
    // A program that opens the file during the lease sends a signal to this process. SIGIO, the default, ends the process.
    // SIGURG does nothing. The program waits until the lease is gone.
    fcntl(&fd, F_SETSIG, libc::SIGURG)?;
    let ask = || fcntl(&fd, libc::F_SETLEASE, libc::F_RDLCK);
    let mut lease = ask();
    // A child process that the writer starts has a copy of the descriptor for a moment, also after the writer closed it.
    for _ in 0..3 {
        if lease == Err(Errno::AGAIN) {
            std::thread::sleep(Duration::from_millis(10));
            lease = ask();
        }
    }
    match lease {
        Ok(()) => {
            fcntl(&fd, libc::F_SETLEASE, libc::F_UNLCK)?;
            Ok(false)
        }
        Err(Errno::AGAIN) if !on_server(rustix::fs::fstatfs(fd)?.f_type as u32) => Ok(true),
        Err(_) => {
            let st = rustix::fs::fstat(fd)?;
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            Ok(is_new(mtime_ns(&st), now.unwrap_or_default()))
        }
    }
}

/// The kernel type numbers of NFS, SMB 1 and SMB 2 or later. There, the client asks the server before it gives a lease.
fn on_server(fs_type: u32) -> bool {
    matches!(fs_type, 0x6969 | 0xFF53_4D42 | 0xFE53_4D42)
}

/// The clock of a file server can be a little ahead.
fn is_new(mtime_ns: i64, now: Duration) -> bool {
    i128::from(mtime_ns).abs_diff(now.as_nanos() as i128) < QUIET.as_nanos()
}

fn fcntl(fd: &impl AsFd, cmd: c_int, arg: c_int) -> rustix::io::Result<()> {
    // SAFETY: the descriptor is open during the call. The commands of this module take a number and no pointer.
    #[expect(unsafe_code)]
    let r = unsafe { libc::fcntl(fd.as_fd().as_raw_fd(), cmd, arg) };
    match r {
        -1 => Err(Errno::from_io_error(&std::io::Error::last_os_error()).unwrap_or(Errno::IO)),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    /// A file that a program has open for a write, also with no write now. Controls: a reader, and the time after the close.
    #[test]
    fn an_open_writer_is_found() {
        let p = std::env::temp_dir().join(format!("vernicia-lease-{}", std::process::id()));
        let mut w = File::create(&p).unwrap();
        w.write_all(b"half").unwrap();
        let (f, reader) = (File::open(&p).unwrap(), File::open(&p).unwrap());
        assert!(is_written(&f).unwrap());
        drop(w);
        // A child that another test starts can have a copy of the descriptor for a moment.
        let is_closed = || {
            (0..100).any(|_| {
                let closed = !is_written(&f).unwrap();
                if !closed {
                    std::thread::sleep(Duration::from_millis(10));
                }
                closed
            })
        };
        assert!(is_closed());
        // The lease is gone: this open does not wait, and it sends no signal.
        drop(File::options().write(true).open(&p).unwrap());
        assert!(is_closed());
        drop(reader);
        std::fs::remove_file(&p).unwrap();
    }

    /// A file system with no lease: only the time of the last write decides.
    #[test]
    fn without_a_lease_a_new_file_waits() {
        // `/proc` gives no lease, and this file is as new as the process.
        assert!(is_written(File::open("/proc/self/status").unwrap()).unwrap());
        let (s, ns) = (Duration::from_secs(1), 1_000_000_000);
        for (age, new) in [(0, true), (9, true), (11, false), (-9, true), (-11, false)] {
            assert_eq!(is_new((100 - age) * ns, 100 * s), new, "{age}");
        }
    }
}
