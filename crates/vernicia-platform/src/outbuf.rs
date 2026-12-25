//! Output buffers. The main process makes and sizes each output memfd, because RLIMIT_FSIZE=0 in the helper stops
//! `ftruncate` and `write` on a memfd. The helper writes through a `MAP_SHARED` mapping (`OutMap`). After the reply,
//! the main process seals the memfd (`OutBuf::seal`), and only then makes a `SealedLen`.

use rustix::fs::{
    FallocateFlags, MemfdFlags, Mode, OFlags, SealFlags, fallocate, fcntl_add_seals,
    fcntl_get_seals, fstat, ftruncate, memfd_create,
};
use rustix::io::{Errno, pread};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use std::fs::File;
use std::io::{self, Write};
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, OwnedFd};
use std::ptr::NonNull;
use vernicia_proto::SealedLen;

/// The seals of a finished output buffer.
pub const SEALS: SealFlags = SealFlags::SHRINK
    .union(SealFlags::GROW)
    .union(SealFlags::WRITE)
    .union(SealFlags::SEAL);

#[derive(Debug)]
pub enum SealError {
    /// F_SEAL_WRITE failed with EBUSY: a process still has a writable shared mapping of the buffer.
    Busy,
    Io(io::Error),
    /// F_GET_SEALS does not show all of `SEALS`.
    Seals(SealFlags),
    /// The size is not the size that the main process gave.
    Size(u64),
}

/// An output memfd of the main process, before the reply.
#[derive(Debug)]
pub struct OutBuf {
    fd: OwnedFd,
    len: u64,
}

impl OutBuf {
    /// A memfd of `len` bytes, with F_SEAL_SHRINK and F_SEAL_GROW already set: the helper cannot change its size.
    ///
    /// MFD_NOEXEC_SEAL (Linux 6.3 and later) makes the memfd not executable for good. An older kernel gives EINVAL
    /// for the flag, and the memfd is made without it.
    pub fn new(len: u64) -> io::Result<OutBuf> {
        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let fd = match memfd_create("vernicia-out", flags | MemfdFlags::NOEXEC_SEAL) {
            Err(Errno::INVAL) => memfd_create("vernicia-out", flags)?,
            fd => fd?,
        };
        ftruncate(&fd, len)?;
        fcntl_add_seals(&fd, SealFlags::SHRINK | SealFlags::GROW)?;
        Ok(OutBuf { fd, len })
    }

    /// Gives the first `len` bytes their memory now. Else the kernel does it at the first write of each page, in the
    /// time of the helper. An error changes only the speed.
    pub fn reserve(&self, len: u64) {
        let _ = fallocate(&self.fd, FallocateFlags::empty(), 0, len.min(self.len));
    }

    /// Adds all of `SEALS` and checks them. Fails closed: on an error the buffer is closed, and its content is
    /// never read.
    pub fn seal(self) -> Result<Sealed, SealError> {
        match fcntl_add_seals(&self.fd, SEALS) {
            Ok(()) => {}
            Err(Errno::BUSY) => return Err(SealError::Busy),
            Err(e) => return Err(SealError::Io(e.into())),
        }
        let seals = fcntl_get_seals(&self.fd).map_err(|e| SealError::Io(e.into()))?;
        if !seals.contains(SEALS) {
            return Err(SealError::Seals(seals));
        }
        let size = fstat(&self.fd)
            .map_err(|e| SealError::Io(e.into()))?
            .st_size;
        let size = u64::try_from(size).map_err(|_| SealError::Size(0))?;
        if size != self.len {
            return Err(SealError::Size(size));
        }
        Ok(Sealed {
            fd: self.fd,
            len: SealedLen::after_seal_check(size),
        })
    }
}

impl AsFd for OutBuf {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// A sealed output buffer: no process can change its content or its size.
#[derive(Debug)]
pub struct Sealed {
    fd: OwnedFd,
    len: SealedLen,
}

impl Sealed {
    pub fn len(&self) -> SealedLen {
        self.len
    }

    /// Fills `buf` from the bytes at `offset`, with `pread`. Not `read` and no `Read` impl: the file offset belongs
    /// to the open file description, which the helper shares, so the helper can move it at any time.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut done = 0;
        while done < buf.len() {
            let n = pread(&self.fd, &mut buf[done..], offset + done as u64)?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            done += n;
        }
        Ok(())
    }
}

impl AsFd for Sealed {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.fd.as_fd()
    }
}

/// The content of an input file in memory, before the seal. It has no name on a disk. Only this process has it, so no
/// other process sees a part of it.
#[derive(Debug)]
pub struct InputBuf {
    file: File,
    len: u64,
    rest: u64,
}

impl InputBuf {
    /// For a file of exactly `len` bytes. The memory comes with each write.
    pub fn new(len: u64) -> io::Result<InputBuf> {
        let flags = MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING;
        let fd = match memfd_create("vernicia-in", flags | MemfdFlags::NOEXEC_SEAL) {
            Err(Errno::INVAL) => memfd_create("vernicia-in", flags)?,
            fd => fd?,
        };
        Ok(InputBuf {
            file: fd.into(),
            len,
            rest: len,
        })
    }

    /// Adds all of `SEALS`, checks them and the length, and opens the file again for reads only: `HelperProc::request`
    /// accepts only such an input. On an error the memory is free again.
    pub fn seal(self) -> Result<SealedInput, SealError> {
        let io = |e: Errno| SealError::Io(e.into());
        fcntl_add_seals(&self.file, SEALS).map_err(io)?;
        let seals = fcntl_get_seals(&self.file).map_err(io)?;
        if !seals.contains(SEALS) {
            return Err(SealError::Seals(seals));
        }
        let size = fstat(&self.file).map_err(io)?.st_size as u64;
        if size != self.len {
            return Err(SealError::Size(size));
        }
        let link = format!("/proc/self/fd/{}", self.file.as_raw_fd());
        rustix::fs::open(
            link.as_str(),
            OFlags::RDONLY | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map(SealedInput)
        .map_err(io)
    }
}

impl vernicia_proto::PrivateSink for InputBuf {}

impl Write for InputBuf {
    /// A write above the length is an error.
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() as u64 > self.rest {
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let n = self.file.write(buf)?;
        self.rest -= n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A sealed input file in memory, open for reads only: no process can change its content or its size.
#[derive(Debug)]
pub struct SealedInput(OwnedFd);

impl SealedInput {
    /// Only for this crate: `helper::PrivateHelper` is the only way of a locked picture to a helper.
    pub(crate) fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::FileExt;

    /// VLT-023: what a helper gets has the bytes, is open for reads only, has no path, and nobody can change it.
    #[test]
    fn a_sealed_input_has_no_path_and_no_way_to_change() {
        let mut b = InputBuf::new(4).unwrap();
        b.write_all(b"abcd").unwrap();
        let s = b.seal().unwrap();
        let link = format!("/proc/self/fd/{}", s.as_fd().as_raw_fd());
        let name = std::fs::read_link(&link).unwrap();
        assert!(name.to_string_lossy().starts_with("/memfd:vernicia-in"));
        let flags = rustix::fs::fcntl_getfl(s.as_fd()).unwrap();
        assert_eq!(flags & OFlags::ACCMODE, OFlags::RDONLY);
        let f = File::from(s.as_fd().try_clone_to_owned().unwrap());
        let mut now = [0; 5];
        assert_eq!(f.read_at(&mut now, 0).unwrap(), 4);
        assert_eq!(&now, b"abcd\0");
        assert!(f.write_at(b"x", 0).is_err());
        // A process can open its own descriptor again. The seals stop it.
        let again = File::options().write(true).open(&link).unwrap();
        assert!(again.write_at(b"x", 0).is_err());
        assert!(again.set_len(1).is_err() && again.set_len(1 << 20).is_err());
    }
}

/// Helper side: a writable shared mapping of an output memfd, of its full size. Drop it before the reply: the
/// main process cannot seal the buffer while the mapping exists.
#[derive(Debug)]
pub struct OutMap {
    ptr: NonNull<u8>,
    len: usize,
}

impl OutMap {
    /// Fails when the memfd does not have F_SEAL_SHRINK and F_SEAL_GROW: a shrink under the mapping would end the
    /// helper with SIGBUS.
    pub fn new(fd: BorrowedFd) -> io::Result<OutMap> {
        if !fcntl_get_seals(fd)?.contains(SealFlags::SHRINK | SealFlags::GROW) {
            return Err(io::Error::other("output buffer without size seals"));
        }
        let len = usize::try_from(fstat(fd)?.st_size).map_err(io::Error::other)?;
        if len == 0 {
            return Err(io::Error::other("empty output buffer"));
        }
        // SAFETY: a new mapping at an address that the kernel chooses overlaps no Rust object.
        #[expect(unsafe_code)]
        let ptr = unsafe {
            mmap(
                std::ptr::null_mut(),
                len,
                ProtFlags::READ | ProtFlags::WRITE,
                MapFlags::SHARED,
                fd,
                0,
            )
        }?;
        let ptr = NonNull::new(ptr.cast()).ok_or_else(|| io::Error::other("mmap gave null"))?;
        Ok(OutMap { ptr, len })
    }
}

impl Deref for OutMap {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: the mapping is `len` bytes, readable, and lives until drop. The main process sealed the size, so
        // no page of it goes away. Another process can change the bytes, which are plain `u8`.
        #[expect(unsafe_code)]
        unsafe {
            std::slice::from_raw_parts(self.ptr.as_ptr(), self.len)
        }
    }
}

impl DerefMut for OutMap {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as `deref`, and `&mut self` makes this the only reference into the mapping.
        #[expect(unsafe_code)]
        unsafe {
            std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len)
        }
    }
}

impl Drop for OutMap {
    fn drop(&mut self) {
        // SAFETY: `ptr` and `len` are the mapping of `new`, and no reference into it outlives `self`.
        #[expect(unsafe_code)]
        let _ = unsafe { munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}
