//! The plain files of an item in the library folder, and the only code that deletes one of them or a store file of an
//! item.
//!
//! The rule above all steps: no step deletes a plain file or a store file that can be the last complete copy. Each
//! delete takes a proof value. Only the checks of this module can make one:
//!
//! - [`Copied`] for a plain file: the store file was decrypted from the disk after its flush, and it had the bytes of
//!   the plain file. Without a key, the recovery has the hash of the store file from the journal in place of the
//!   decryption. The journal got this hash after the decryption.
//! - [`Complete`] for the store files of an item: each library file was read from the disk after its flush, and it
//!   has the bytes of the store file.
//!
//! [`delete_plain`] and [`Vault::remove`] compare the proof with the disk again right before the delete. Another program
//! can still replace a file between this compare and the delete: Linux has no delete of an inode.

use std::io::Read;
use std::os::fd::{AsFd, BorrowedFd};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use rustix::fs::{Advice, AtFlags, FileType, Stat};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;

use super::{
    Blob, Digest, Error, Hasher, Key, Kind, OTHER_BYTES, Part, StoreId, Stored, Vault,
    check_cancel, err, names, open_dir, read_some, std_io, sync_dir,
};
use crate::import::{ctime_ns, file_id, is_written, open_dirs, open_file, shown, split};
use crate::pinned::mtime_ns;

/// An error of a file system call on the library file `rel`. The text names the file for the user.
pub(super) fn at(rel: &Path, e: impl Into<std::io::Error>) -> Error {
    let e = e.into();
    Error::new(std_io(&e).kind, format!("{}: {e}", name(rel)))
}

/// The path for a text of the user, with control characters escaped. It never goes into the log.
pub(super) fn name(rel: &Path) -> String {
    use std::os::unix::ffi::OsStrExt;
    shown(rel.as_os_str().as_bytes())
}

/// The state of a library file at one time.
#[derive(Clone, Copy)]
pub(super) struct Seen(Stat);

impl Seen {
    pub fn of(st: Stat) -> Self {
        Self(st)
    }

    pub fn stat(&self) -> &Stat {
        &self.0
    }

    /// The same file with no write since then. The status change time finds a write that set the modification time
    /// back.
    pub fn same(&self, st: &Stat) -> bool {
        let was = &self.0;
        FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
            && file_id(st) == file_id(was)
            && st.st_size == was.st_size
            && mtime_ns(st) == mtime_ns(was)
            && ctime_ns(st) == ctime_ns(was)
    }
}

/// A library file that was read to its end.
#[derive(Clone)]
pub(super) struct Plain {
    pub rel: PathBuf,
    pub seen: Seen,
    pub digest: Digest,
}

/// What is at the path of a library file.
#[allow(clippy::large_enum_variant)]
pub(super) enum Now {
    Same(Plain),
    /// Another file, other bytes, a symlink or another file type.
    Changed,
    Missing,
}

/// What is at a path, with no symlink follow.
enum Entry {
    /// The folder of the path is not there, for example on a drive that is not mounted.
    NoFolder,
    Free,
    Found(Stat),
    /// A symlink or a file is in the place of a folder of the path.
    NotFolder,
}

/// An error means that it is not known.
fn entry(lib: BorrowedFd<'_>, rel: &Path) -> Result<Entry, Error> {
    let (parent, last) = split(rel);
    let dir = match open_dirs(lib, parent, false) {
        Ok(d) => d,
        Err(Errno::NOENT) => return Ok(Entry::NoFolder),
        Err(Errno::NOTDIR | Errno::LOOP) => return Ok(Entry::NotFolder),
        Err(e) => return Err(at(rel, e)),
    };
    match rustix::fs::statat(&dir, last, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) => Ok(Entry::Found(st)),
        Err(Errno::NOENT) => Ok(Entry::Free),
        Err(e) => Err(at(rel, e)),
    }
}

pub(super) fn no_folder(rel: &Path) -> Error {
    Error::new(
        Kind::Missing,
        format!(
            "{}: its folder is not there. Connect the drive of this folder, or make the folder again",
            name(rel)
        ),
    )
}

/// True while no entry is at `rel`.
pub(super) fn is_free(lib: BorrowedFd<'_>, rel: &Path) -> Result<bool, Error> {
    Ok(matches!(entry(lib, rel)?, Entry::NoFolder | Entry::Free))
}

/// The mount of `dir`. A file gets no second name on another one, also when both have the same file system.
pub(super) fn mount(dir: impl AsFd) -> Result<(u32, u32, u64), Error> {
    use rustix::fs::{StatxFlags, statx};
    let flags = StatxFlags::BASIC_STATS | StatxFlags::MNT_ID;
    let st = statx(dir, "", AtFlags::EMPTY_PATH, flags).map_err(super::io)?;
    // An old kernel gives no mount id.
    let has = st.stx_mask & StatxFlags::MNT_ID.bits() != 0;
    Ok((
        st.stx_dev_major,
        st.stx_dev_minor,
        if has { st.stx_mnt_id } else { 0 },
    ))
}

/// Compares the library file `rel` with `want`. It reads the bytes from the disk, not from the page cache. An error means
/// that the state is not known, so no caller may delete something.
pub(super) fn now(
    lib: BorrowedFd<'_>,
    rel: &Path,
    want: &Digest,
    cancel: &AtomicBool,
) -> Result<Now, Error> {
    match entry(lib, rel)? {
        // The file can be there, only not now.
        Entry::NoFolder => {
            return Err(no_folder(rel));
        }
        Entry::Free => return Ok(Now::Missing),
        Entry::Found(st)
            if FileType::from_raw_mode(st.st_mode) == FileType::RegularFile
                && st.st_size as u64 == want.size => {}
        Entry::Found(_) | Entry::NotFolder => return Ok(Now::Changed),
    }
    let (file, st) = open_file(lib, rel, None).map_err(|e| at(rel, e))?;
    let _ = rustix::fs::fadvise(&file, 0, None, Advice::DontNeed);
    let digest = digest(file.take(want.size + 1), cancel).map_err(|e| in_file(rel, e))?;
    if digest != *want {
        return Ok(Now::Changed);
    }
    let plain = Plain {
        rel: rel.to_owned(),
        seen: Seen(st),
        digest,
    };
    Ok(if still(lib, &plain)? {
        Now::Same(plain)
    } else {
        Now::Changed
    })
}

/// Puts the name of the file before the text of `e`.
pub(super) fn in_file(rel: &Path, e: Error) -> Error {
    Error::new(e.kind, format!("{}: {}", name(rel), e.text))
}

/// The length and the hash of the rest of `r`.
pub(super) fn digest(mut r: impl Read, cancel: &AtomicBool) -> Result<Digest, Error> {
    let mut hash = Hasher::default();
    let mut buf = zeroize::Zeroizing::new(vec![0; super::CHUNK]);
    loop {
        check_cancel(cancel)?;
        match read_some(&mut r, &mut buf).map_err(|e| std_io(&e))? {
            0 => return Ok(hash.end()),
            n => hash.add(&buf[..n]),
        }
    }
}

/// True when the name still has the file of `p`, and nobody wrote to it.
pub(super) fn still(lib: BorrowedFd<'_>, p: &Plain) -> Result<bool, Error> {
    Ok(matches!(entry(lib, &p.rel)?, Entry::Found(st) if p.seen.same(&st)))
}

/// Flushes the folder of `rel` and each folder above it, up to the library folder.
pub(super) fn sync_dirs(lib: BorrowedFd<'_>, rel: &Path) -> Result<(), Error> {
    for dir in rel.ancestors().skip(1) {
        let fd = open_dirs(lib, dir, false).map_err(|e| at(rel, e))?;
        sync_dir(&fd)?;
    }
    Ok(())
}

/// The proof that the store has a complete copy of a plain file.
pub(super) struct Copied {
    plain: Plain,
    blob: Blob,
    /// The store file at the time of the check of its bytes.
    store: Seen,
}

impl Copied {
    /// `store` is from [`Vault::checked`] of `stored`, and `plain` is the file that the lock read.
    pub fn read_back(stored: &Stored, store: Seen, plain: Plain) -> Result<Self, Error> {
        if stored.plain != plain.digest {
            return err(Kind::Damaged, OTHER_BYTES);
        }
        Ok(Self {
            plain,
            blob: stored.blob,
            store,
        })
    }

    /// For the recovery, which has no key: `plain` was read just now and has the bytes of the journal row, and `cipher`
    /// is the hash of the store file in this row. This reads the store file. `None`: it is not good.
    pub fn from_journal(
        vault: &Vault,
        plain: Plain,
        blob: Blob,
        cipher: Digest,
    ) -> Result<Option<Self>, Error> {
        let store = vault.good(blob, &cipher, &super::NEVER)?;
        Ok(store.map(|store| Self { plain, blob, store }))
    }

    pub fn plain(&self) -> &Plain {
        &self.plain
    }
}

/// The only delete of a plain file. `false`: the name has no file, another file or other bytes now, or a program can still
/// write to the file, and nothing goes. An error also means that the file stays.
pub(super) fn delete_plain(
    lib: BorrowedFd<'_>,
    vault: &Vault,
    proof: &Copied,
) -> Result<bool, Error> {
    let p = &proof.plain;
    if !vault.has(proof.blob, &proof.store)? {
        return Err(Error::new(
            Kind::Damaged,
            format!(
                "{}: its copy in the folder of the locked pictures is gone or differs",
                name(&p.rel)
            ),
        ));
    }
    let (parent, last) = split(&p.rel);
    let dir = match open_dirs(lib, parent, false) {
        Ok(d) => d,
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => return Ok(false),
        Err(e) => return Err(at(&p.rel, e)),
    };
    // Before the compare: the compare then finds each write of a program that closed the file before the lease.
    let file = open_file(lib, &p.rel, None);
    if let Ok((f, _)) = &file
        && is_written(f).map_err(|e| at(&p.rel, e))?
    {
        return Ok(false);
    }
    match rustix::fs::statat(&dir, last, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(st) if p.seen.same(&st) => {}
        Ok(_) | Err(Errno::NOENT) => return Ok(false),
        Err(e) => return Err(at(&p.rel, e)),
    }
    // The file is the one of the proof, but nobody knows if a program still writes to it.
    let (_, st) = file.map_err(|e| at(&p.rel, e))?;
    if !p.seen.same(&st) {
        return Ok(false);
    }
    rustix::fs::unlinkat(&dir, last, AtFlags::empty()).map_err(|e| at(&p.rel, e))?;
    super::trace("unlink", dir.as_fd(), last.as_encoded_bytes());
    failpoint!("vault-plain-deleted");
    // After a power loss, a file with no row must not come back.
    sync_dir(&dir)?;
    Ok(true)
}

/// The proof that the library has each file of an item.
pub(super) struct Complete<'a>(&'a [Plain]);

impl<'a> Complete<'a> {
    /// `plains` must be all files `want` of the item, in the same order. Each one was read from the disk.
    pub fn new(plains: &'a [Plain], want: &[(PathBuf, Digest)]) -> Option<Self> {
        let same = |(p, w): (&Plain, &(PathBuf, Digest))| p.rel == w.0 && p.digest == w.1;
        let all = plains.len() == want.len() && plains.iter().zip(want).all(same);
        (all && !want.is_empty()).then_some(Self(plains))
    }
}

impl Vault {
    /// The names of the store files of the item `id`, the metadata first.
    pub(super) fn files_of(&self, id: StoreId) -> Result<Vec<String>, Error> {
        let (sub, meta) = Blob {
            id,
            part: Part::Meta,
        }
        .names();
        let Some(dir) = open_dir(&self.dir, &sub)? else {
            return Ok(Vec::new());
        };
        let prefix = format!("{id}.");
        let mut found = names(&dir, |n| n.starts_with(&prefix))?;
        found.sort_unstable_by_key(|n| (*n != meta, n.clone()));
        Ok(found)
    }

    /// The length and the hash of a store file, read from the disk.
    pub(super) fn cipher(&self, blob: Blob, cancel: &AtomicBool) -> Result<Digest, Error> {
        let file = self.open_blob(blob)?;
        let _ = rustix::fs::fadvise(&file, 0, None, Advice::DontNeed);
        digest(file, cancel)
    }

    /// The state of a store file. `None` only when it is gone or fails the file checks. An error means that it is not
    /// known.
    fn seen(&self, blob: Blob) -> Result<Option<Seen>, Error> {
        match self.open_blob(blob) {
            Ok(f) => Ok(Some(Seen(rustix::fs::fstat(&f).map_err(super::io)?))),
            Err(e) if matches!(e.kind, Kind::Missing | Kind::Unsafe) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// True when nobody wrote to the store file or replaced it since `store`.
    pub(super) fn has(&self, blob: Blob, store: &Seen) -> Result<bool, Error> {
        Ok(self.seen(blob)?.is_some_and(|now| store.same(now.stat())))
    }

    /// Reads the store file back from the disk, decrypts it and compares it with what the lock wrote.
    pub(super) fn checked(
        &self,
        key: &Key,
        stored: &Stored,
        cancel: &AtomicBool,
    ) -> Result<Seen, Error> {
        let before = self.seen(stored.blob)?;
        self.read_back(key, stored, cancel)?;
        match before {
            Some(s) if self.has(stored.blob, &s)? => Ok(s),
            _ => err(Kind::Damaged, OTHER_BYTES),
        }
    }

    /// Reads the store file from the disk. `None` when it is not there or has another length or hash than `want`.
    pub(super) fn good(
        &self,
        blob: Blob,
        want: &Digest,
        cancel: &AtomicBool,
    ) -> Result<Option<Seen>, Error> {
        let Some(s) = self.seen(blob)? else {
            return Ok(None);
        };
        let same = s.stat().st_size as u64 == want.size && self.cipher(blob, cancel)? == *want;
        Ok((same && self.has(blob, &s)?).then_some(s))
    }

    /// The only delete of the store files of an item. `false`: a library file changed, and nothing goes. The metadata
    /// goes first: after a stop, the locked view does not show the item.
    pub(super) fn remove(
        &self,
        lib: BorrowedFd<'_>,
        id: StoreId,
        proof: &Complete<'_>,
    ) -> Result<bool, Error> {
        let (sub, _) = Blob {
            id,
            part: Part::Meta,
        }
        .names();
        let files = self.files_of(id)?;
        for p in proof.0 {
            if !still(lib, p)? {
                return Ok(false);
            }
        }
        let Some(dir) = open_dir(&self.dir, &sub)? else {
            return Ok(true);
        };
        for f in files {
            match rustix::fs::unlinkat(&dir, f.as_str(), AtFlags::empty()) {
                Ok(()) | Err(Errno::NOENT) => {}
                Err(e) => return Err(super::io(e)),
            }
            super::trace("unlink", dir.as_fd(), f.as_bytes());
            failpoint!("vault-store-file-deleted");
        }
        sync_dir(&dir)?;
        Ok(true)
    }
}

/// True when this user can delete the file `rel` and make a file next to it.
pub(super) fn is_writable(lib: BorrowedFd<'_>, rel: &Path) -> Result<bool, Error> {
    use rustix::fs::Access;
    let dir = open_dirs(lib, split(rel).0, false).map_err(|e| at(rel, e))?;
    match rustix::fs::accessat(
        dir.as_fd(),
        ".",
        Access::WRITE_OK | Access::EXEC_OK,
        AtFlags::EACCESS,
    ) {
        Ok(()) => Ok(true),
        Err(Errno::ACCESS | Errno::PERM | Errno::ROFS) => Ok(false),
        Err(e) => Err(at(rel, e)),
    }
}
