//! Output buffers. The main process makes and sizes each output memfd, because RLIMIT_FSIZE=0 in the helper stops
//! `ftruncate` and `write` on a memfd. The helper writes through a `MAP_SHARED` mapping (`OutMap`). After the reply,
//! the main process seals the memfd (`OutBuf::seal`), and only then makes a `SealedLen`.

use rustix::fs::{
    MemfdFlags, SealFlags, fcntl_add_seals, fcntl_get_seals, fstat, ftruncate, memfd_create,
};
use rustix::io::{Errno, pread};
use rustix::mm::{MapFlags, ProtFlags, mmap, munmap};
use std::io;
use std::ops::{Deref, DerefMut};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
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
