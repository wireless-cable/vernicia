//! The store of locked pictures, `.vernicia/vault` (ARCHITECTURE.md, section 3.12).
//!
//! Each file of the store is one file in the `age` format. A picture lock is one identity (a key). Its slot file in
//! `slots/` holds the identity under a password ([`slots`]). Each other file is encrypted for one identity: the
//! metadata of an item ([`meta`]), its originals, versions and sidecars, and its thumbnail.
//!
//! The files are hostile input (boundary B9). Plain data goes only to memory or to the sink of the caller, and the caller
//! gets the sink back only after the check of the full stream. An error text of this module, of [`slots`] and of [`meta`]
//! has no name and no path of a picture. [`moves`] moves an item between the library and the store, and its texts name
//! a file for the user. Only `plain` deletes a plain file or a store file of an item.

use std::fmt;
use std::fs::File;
use std::io::{BufReader, Read, Write};
use std::iter::once;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use age::{Decryptor, Encryptor, pq};
use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;
use sha2::{Digest as _, Sha256};
use unicode_normalization::UnicodeNormalization;
use vernicia_failpoint::failpoint;
use zeroize::{Zeroize, Zeroizing};

pub use age::secrecy::{ExposeSecret, SecretString};

use crate::import::{file_id, place_file};
use crate::pinned;
use crate::previews::hex;

pub mod clean;
mod journal;
pub mod meta;
pub mod moves;
mod plain;
mod rows;
pub mod slots;
#[cfg(test)]
mod tests;
pub mod view;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Io,
    /// The file system has no space, or the user has no quota left.
    Full,
    /// The computer has not enough free memory for the work.
    Memory,
    Cancelled,
    /// A file or folder of the store is a symlink, has the wrong type, belongs to another user or has a second link.
    Unsafe,
    /// A newer version of vernicia made the store. Nothing changes.
    Version,
    /// The file is not complete, or its bytes changed.
    Damaged,
    /// The key does not open the header: the file belongs to another picture lock, or the header is damaged. The two
    /// cases look the same.
    NotOurs,
    Missing,
    /// The password already opens a picture lock.
    InUse,
    /// The new password has no character.
    Empty,
    /// The store has [`slots::SLOTS_MAX`] slot files or more.
    TooMany,
    /// Another process works with the store or the trash now.
    Busy,
    /// The file system has no `flock`.
    NoLock,
    /// The metadata breaks a cap or a rule.
    BadMeta,
    /// The metadata of an item is too large for the store. The item stays in the library.
    TooLarge,
    /// The slot file of the open picture lock is gone or changed.
    SlotGone,
    /// Another program changed a file or a row during the work.
    Changed,
    /// An earlier lock or unlock did not end, and the state of its files is not known now. No other item moves before it.
    Waits,
    /// This item cannot move, for example because it is in the trash.
    Refused,
}

pub type Error = crate::error::Error<Kind>;

/// The folder of the store below `.vernicia`.
pub const DIR: &str = "vault";
const SLOTS: &str = "slots";
const TMP: &str = "tmp";
const FORMAT: &str = "format";
const FORMAT_NAME: &str = "vernicia-vault ";
const FORMAT_TEXT: &str = "vernicia-vault 1\n";
/// The header of a picture file must end in its first 4 KiB. The time of the parser of `age` is quadratic: a header
/// of 256 KiB needs more than a minute.
const HEADER_MAX: usize = 4096;
/// The first bytes of each picture file: version 1 of `age`, and the recipient of ML-KEM-768 with X25519.
const HEADER_START: &[u8] = b"age-encryption.org/v1\n-> mlkem768x25519 ";
/// The nonce after the header.
const NONCE: usize = 16;
/// The plain bytes of one chunk of `age`.
const CHUNK: usize = 64 * 1024;
/// The most names that vernicia takes from one folder of the store.
const NAMES_MAX: usize = 100_000;
/// The most items of one store.
const IDS_MAX: usize = 1_000_000;
/// The stand-in for the path in an error text of [`pinned`].
const SHOWN: &str = "a file or folder in the folder of the locked pictures";

fn err<T>(kind: Kind, text: &str) -> Result<T, Error> {
    Err(Error::new(kind, text))
}

fn io(e: Errno) -> Error {
    let kind = match e {
        Errno::NOSPC | Errno::DQUOT | Errno::FBIG => Kind::Full,
        Errno::NOENT => Kind::Missing,
        _ => Kind::Io,
    };
    Error::new(kind, format!("the folder of the locked pictures: {e}"))
}

/// Only the code of the system goes into the text. An error of `age` or of a source can have other text.
fn std_io(e: &std::io::Error) -> Error {
    match e.raw_os_error() {
        Some(n) => io(Errno::from_raw_os_error(n)),
        None => Error::new(Kind::Io, format!("read or write error: {:?}", e.kind())),
    }
}

impl From<pinned::Error> for Error {
    fn from(e: pinned::Error) -> Self {
        let kind = match e.kind {
            pinned::Kind::Full => Kind::Full,
            pinned::Kind::Unsafe => Kind::Unsafe,
            _ => Kind::Io,
        };
        Self::new(kind, e.text)
    }
}

impl From<crate::db::Error> for Error {
    fn from(e: crate::db::Error) -> Self {
        use crate::db::Kind as D;
        let kind = match e.kind {
            D::Full => Kind::Full,
            D::Memory => Kind::Memory,
            D::Cancelled => Kind::Cancelled,
            D::Busy => Kind::Busy,
            D::Unsafe => Kind::Unsafe,
            _ => Kind::Io,
        };
        Self::new(kind, e.text)
    }
}

/// For work that nobody can cancel.
static NEVER: AtomicBool = AtomicBool::new(false);

pub fn check_cancel(cancel: &AtomicBool) -> Result<(), Error> {
    if cancel.load(Ordering::Relaxed) {
        return err(Kind::Cancelled, "cancelled");
    }
    Ok(())
}

fn random<const N: usize>() -> Result<[u8; N], Error> {
    let mut b = [0; N];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| std_io(&e))?;
    Ok(b)
}

/// Lower case hex only: each value has one text.
fn unhex(s: &str) -> Option<Vec<u8>> {
    let digit = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    };
    let (pairs, rest) = s.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|&[a, b]| Some(digit(a)? << 4 | digit(b)?))
        .collect()
}

/// Runs `f` and then overwrites the part of the stack that it used, also at a panic. A move of a key leaves a copy on
/// the stack, and the drop of the key overwrites only its last place.
#[inline(never)]
fn clean_stack<T>(f: impl FnOnce() -> T) -> T {
    struct Wipe;
    impl Drop for Wipe {
        #[inline(never)]
        fn drop(&mut self) {
            let mut stack = [0u64; STACK / 8];
            stack.zeroize();
            std::hint::black_box(&mut stack);
        }
    }
    #[inline(never)]
    fn call<T>(f: impl FnOnce() -> T) -> T {
        f()
    }
    let _wipe = Wipe;
    call(f)
}

/// More bytes of the stack than the steps with a key use. A build with no optimization needs more.
const STACK: usize = if cfg!(debug_assertions) {
    256 << 10
} else {
    64 << 10
};

/// The password in the Unicode form NFC. Two keyboards can give one text in two forms. The file has the key for the
/// NFC form, so the standard tool needs it too.
fn nfc(password: &SecretString) -> SecretString {
    clean_stack(|| {
        let chars = || password.expose_secret().nfc();
        // The exact length: the text does not move, so no copy stays in memory.
        let mut s = String::with_capacity(chars().map(char::len_utf8).sum());
        s.extend(chars());
        SecretString::from(s)
    })
}

/// The identity of one picture lock. It stays at one place on the heap, also when the `Key` moves or gets a clone. The
/// crate `age` overwrites it at the drop of the last clone.
#[derive(Clone)]
pub struct Key(Arc<pq::Identity>);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key")
    }
}

impl Key {
    pub fn generate() -> Self {
        clean_stack(|| Self(Arc::new(pq::Identity::generate())))
    }

    /// The recovery key: the identity as text.
    pub fn recovery(&self) -> SecretString {
        clean_stack(|| self.0.to_string())
    }

    /// `None` when `text` is no recovery key, also with one wrong character. White space around the text is ignored.
    pub fn from_recovery(text: &str) -> Option<Self> {
        clean_stack(|| Some(Self(Arc::new(text.trim().parse().ok()?))))
    }

    fn public(&self) -> pq::Recipient {
        clean_stack(|| self.0.to_public())
    }

    fn same(&self, other: &Self) -> bool {
        self.public() == other.public()
    }
}

/// The random id of one item in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StoreId([u8; 16]);

impl StoreId {
    pub fn random() -> Result<Self, Error> {
        Ok(Self(random()?))
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(Self(unhex(s)?.try_into().ok()?))
    }
}

impl fmt::Display for StoreId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex(&self.0))
    }
}

/// The folder `.vernicia` of the open library, which holds the store.
pub fn folder(db: &crate::db::Db) -> Result<OwnedFd, Error> {
    let lib = db.library_fd().map_err(|e| std_io(&e))?;
    Ok(crate::import::open_dotv(lib.as_fd(), db)?)
}

/// A typed text as a secret. It overwrites `text`.
pub fn secret(text: Vec<u8>) -> SecretString {
    let text = Zeroizing::new(text);
    SecretString::from(String::from_utf8_lossy(&text).into_owned())
}

/// One file of an item in the store.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    /// `<id>.m`
    Meta,
    /// `<id>.<n>`: an original, a version or a sidecar.
    File(u32),
    /// `<id>.t`
    Thumb,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Blob {
    pub id: StoreId,
    pub part: Part,
}

impl Blob {
    /// The folder `<aa>` and the file name.
    fn names(self) -> (String, String) {
        let id = self.id.to_string();
        let name = match self.part {
            Part::Meta => format!("{id}.m"),
            Part::File(n) => format!("{id}.{n}"),
            Part::Thumb => format!("{id}.t"),
        };
        (id[..2].to_owned(), name)
    }
}

/// The length and the hash of a byte stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Digest {
    pub size: u64,
    pub sha256: [u8; 32],
}

#[derive(Default)]
struct Hasher {
    size: u64,
    sha: Sha256,
}

impl Hasher {
    fn add(&mut self, b: &[u8]) {
        self.size += b.len() as u64;
        self.sha.update(b);
    }

    fn end(self) -> Digest {
        Digest {
            size: self.size,
            sha256: self.sha.finalize().into(),
        }
    }
}

/// Counts and hashes each byte that goes through it.
struct Tee<T> {
    inner: T,
    hash: Hasher,
}

impl<T> Tee<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            hash: Hasher::default(),
        }
    }
}

impl<T: Read> Read for Tee<T> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hash.add(&buf[..n]);
        Ok(n)
    }
}

impl<T: Write> Write for Tee<T> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hash.add(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Opens the file or folder `name` of the store to read. It follows no symlink and does not block on a FIFO. The entry
/// must have the type `want` and belong to this user. A file must have one hard link.
fn open_entry(dir: &OwnedFd, name: &str, want: FileType) -> Result<OwnedFd, Error> {
    let refuse = |why: String| Error::new(Kind::Unsafe, format!("{SHOWN}: {why}"));
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC;
    let fd = rustix::fs::openat(dir, name, flags, Mode::empty()).map_err(|e| match e {
        Errno::LOOP | Errno::NXIO => refuse(e.to_string()),
        e => io(e),
    })?;
    let st = rustix::fs::fstat(&fd).map_err(io)?;
    let euid = rustix::process::geteuid().as_raw();
    // st_nlink is u32 on some targets.
    #[allow(clippy::useless_conversion)]
    let why = pinned::refusal(
        FileType::from_raw_mode(st.st_mode) == want,
        st.st_uid,
        euid,
        u64::from(st.st_nlink),
        want == FileType::RegularFile,
    );
    if let Some(why) = why {
        return Err(refuse(why.to_owned()));
    }
    if st.st_mode & 0o077 != 0 {
        // A sync program can make the mode wider. On a read-only file system, the read goes on without the change.
        let _ = rustix::fs::fchmod(&fd, Mode::from_raw_mode(st.st_mode & 0o700));
    }
    Ok(fd)
}

fn open_file(dir: &OwnedFd, name: &str) -> Result<File, Error> {
    open_entry(dir, name, FileType::RegularFile).map(File::from)
}

/// `None` when the folder does not exist.
fn open_dir(dir: &OwnedFd, name: &str) -> Result<Option<OwnedFd>, Error> {
    match open_entry(dir, name, FileType::Directory) {
        Ok(d) => Ok(Some(d)),
        Err(e) if e.kind == Kind::Missing => Ok(None),
        Err(e) => Err(e),
    }
}

/// The names in `dir` that `keep` takes, at most [`NAMES_MAX`]. `keep` never gets `.` and `..`. A name that is not
/// UTF-8 has replacement characters.
fn names(dir: &OwnedFd, keep: impl Fn(&str) -> bool) -> Result<Vec<String>, Error> {
    names_max(dir, NAMES_MAX, keep)
}

fn names_max(dir: &OwnedFd, max: usize, keep: impl Fn(&str) -> bool) -> Result<Vec<String>, Error> {
    let mut out = Vec::new();
    for e in Dir::read_from(dir).map_err(io)? {
        let e = e.map_err(io)?;
        let n = e.file_name().to_string_lossy();
        if n != "." && n != ".." && keep(&n) {
            if out.len() == max {
                return err(Kind::Damaged, TOO_MANY);
            }
            out.push(n.into_owned());
        }
    }
    Ok(out)
}

const TOO_MANY: &str = "the folder of the locked pictures has too many files";

/// Flushes a folder.
fn sync_dir(dir: &OwnedFd) -> Result<(), Error> {
    #[cfg(test)]
    if let Some(e) = tests::SYNC_FAULT.get() {
        return Err(io(e));
    }
    rustix::fs::fsync(dir).map_err(io)?;
    trace("sync", dir.as_fd(), b"");
    Ok(())
}

fn sync_file(file: &File) -> Result<(), Error> {
    file.sync_all().map_err(|e| std_io(&e))?;
    trace("sync", file.as_fd(), b"");
    Ok(())
}

/// The tests compare the order of the flushes, the new names, the deletes and the commits: a kill of the process keeps the
/// page cache, so it does not show a flush that is missing.
fn trace(_what: &str, _at: BorrowedFd<'_>, _name: &[u8]) {
    #[cfg(test)]
    moves::tests::trace(_what, _at, _name);
}

/// Makes the file `name` in `dir` with these bytes, flushes it and compares it with a new read.
fn write_file(dir: &OwnedFd, name: &str, bytes: &[u8]) -> Result<File, Error> {
    let mut f: File = pinned::private_file(dir, name, Path::new(SHOWN), true)?.into();
    f.write_all(bytes).map_err(|e| std_io(&e))?;
    f.sync_all().map_err(|e| std_io(&e))?;
    let mut back = Vec::with_capacity(bytes.len() + 1);
    open_file(dir, name)?
        .take(bytes.len() as u64 + 1)
        .read_to_end(&mut back)
        .map_err(|e| std_io(&e))?;
    if back != bytes {
        return err(
            Kind::Damaged,
            "a new file in the folder of the locked pictures has other bytes than vernicia wrote",
        );
    }
    Ok(f)
}

/// An encrypted file in `tmp/` of the store. It has no final name yet. The drop deletes the file.
pub struct Pending {
    tmp: OwnedFd,
    temp: String,
    file: File,
    stored: Stored,
}

impl Pending {
    pub fn stored(&self) -> &Stored {
        &self.stored
    }
}

impl Drop for Pending {
    fn drop(&mut self) {
        // After the rename of a file system with no hard links, the temp name does not exist.
        let _ = rustix::fs::unlinkat(&self.tmp, self.temp.as_str(), AtFlags::empty());
    }
}

impl fmt::Debug for Pending {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Pending({:?})", self.stored.blob)
    }
}

/// What vernicia wrote for one file of an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stored {
    pub blob: Blob,
    pub plain: Digest,
    pub cipher: Digest,
}

/// The open store of one library.
#[derive(Debug)]
pub struct Vault {
    dir: OwnedFd,
    slots: OwnedFd,
}

impl Vault {
    /// Opens the store in the folder `.vernicia` (`dotv`). `None` when there is none.
    pub fn open(dotv: BorrowedFd<'_>) -> Result<Option<Self>, Error> {
        let dotv = &dotv.try_clone_to_owned().map_err(|e| std_io(&e))?;
        let Some(dir) = open_dir(dotv, DIR)? else {
            return Ok(None);
        };
        let mut text = Vec::new();
        open_file(&dir, FORMAT)?
            .take(64)
            .read_to_end(&mut text)
            .map_err(|e| std_io(&e))?;
        if text != FORMAT_TEXT.as_bytes() {
            return if text.starts_with(FORMAT_NAME.as_bytes()) {
                err(
                    Kind::Version,
                    "a newer version of vernicia made the folder of the locked pictures",
                )
            } else {
                err(
                    Kind::Damaged,
                    "the folder of the locked pictures has no valid format file",
                )
            };
        }
        let Some(slots) = open_dir(&dir, SLOTS)? else {
            return err(
                Kind::Damaged,
                "the folder of the locked pictures has no folder for the slot files",
            );
        };
        Ok(Some(Self { dir, slots }))
    }

    /// Opens `tmp/` for a write and makes it when it is not there: a sync program does not always copy an empty folder.
    fn tmp(&self) -> Result<OwnedFd, Error> {
        Ok(pinned::private_dir(&self.dir, TMP, Path::new(SHOWN))?)
    }

    /// Encrypts `source` for the picture lock `key` to a temp file of the store and flushes it. [`Vault::place`] gives
    /// it its name.
    pub fn encrypt(
        &self,
        key: &Key,
        blob: Blob,
        mut source: impl Read,
        cancel: &AtomicBool,
    ) -> Result<Pending, Error> {
        let temp = hex(&random::<16>()?);
        let tmp = self.tmp()?;
        let file: File = pinned::private_file(&tmp, &temp, Path::new(SHOWN), true)?.into();
        let empty = Hasher::default().end();
        let mut pending = Pending {
            tmp,
            temp,
            file,
            stored: Stored {
                blob,
                plain: empty,
                cipher: empty,
            },
        };
        let recipient = key.public();
        // This step makes the key of the file.
        let mut out = clean_stack(|| {
            Encryptor::with_recipients(once(&recipient as _))
                .map_err(|_| Error::new(Kind::Io, "the encryption did not start"))?
                .wrap_output(Tee::new(&pending.file))
                .map_err(|e| std_io(&e))
        })?;
        let mut plain = Hasher::default();
        let mut buf = Zeroizing::new(vec![0; CHUNK]);
        loop {
            check_cancel(cancel)?;
            let n = read_some(&mut source, &mut buf).map_err(|e| std_io(&e))?;
            if n == 0 {
                break;
            }
            plain.add(&buf[..n]);
            out.write_all(&buf[..n]).map_err(|e| std_io(&e))?;
        }
        let cipher = out.finish().map_err(|e| std_io(&e))?.hash.end();
        sync_file(&pending.file)?;
        pending.stored.plain = plain.end();
        pending.stored.cipher = cipher;
        failpoint!("vault-blob-after-flush");
        Ok(pending)
    }

    /// Gives an encrypted file its final name and flushes the folders. It never replaces a file. After an error, the
    /// file can have its final name: the plain file must stay, and the recovery of the caller deletes the store file.
    pub fn place(&self, pending: Pending) -> Result<Stored, Error> {
        let (sub, name) = pending.stored.blob.names();
        let dir = pinned::private_dir(&self.dir, &sub, Path::new(SHOWN))?;
        place(&pending.tmp, &pending.temp, &dir, &name, &pending.file)??;
        failpoint!("vault-blob-after-link");
        sync_dir(&dir)?;
        sync_dir(&self.dir)?;
        Ok(pending.stored)
    }

    fn open_blob(&self, blob: Blob) -> Result<File, Error> {
        let (sub, name) = blob.names();
        match open_dir(&self.dir, &sub)? {
            Some(dir) => open_file(&dir, &name),
            None => Err(io(Errno::NOENT)),
        }
    }

    /// Reads a placed file to its end, decrypts it and compares it with what [`Vault::encrypt`] wrote. An error means
    /// that the plain file must stay.
    pub fn read_back(&self, key: &Key, stored: &Stored, cancel: &AtomicBool) -> Result<(), Error> {
        let file = self.open_blob(stored.blob)?;
        // Without this, the read shows only the page cache. The kernel gives no answer when it keeps a page.
        let _ = rustix::fs::fadvise(&file, 0, None, rustix::fs::Advice::DontNeed);
        let found = decrypt(file, key, stored.plain.size, &mut std::io::sink(), cancel)?;
        if found != (stored.plain, stored.cipher) {
            return err(Kind::Damaged, OTHER_BYTES);
        }
        Ok(())
    }

    /// Decrypts a file into `sink`. The caller gets the sink back only when the file is complete and has the length
    /// and the hash `expect` of the metadata. At an error, the sink is dropped: a sink with a name on the disk is an
    /// unfinished file.
    pub fn read<W: Write>(
        &self,
        key: &Key,
        blob: Blob,
        expect: &Digest,
        sink: W,
        cancel: &AtomicBool,
    ) -> Result<W, Error> {
        self.read_with(key, blob, expect, sink, cancel).map(|r| r.0)
    }

    /// [`Vault::read`], also with the length and the hash of the encrypted file.
    fn read_with<W: Write>(
        &self,
        key: &Key,
        blob: Blob,
        expect: &Digest,
        mut sink: W,
        cancel: &AtomicBool,
    ) -> Result<(W, Digest), Error> {
        let file = self.open_blob(blob)?;
        let (plain, cipher) = decrypt(file, key, expect.size, &mut sink, cancel)?;
        if plain != *expect {
            return err(Kind::Damaged, OTHER_BYTES);
        }
        sink.flush().map_err(|e| std_io(&e))?;
        Ok((sink, cipher))
    }

    /// Reads, decrypts and checks the metadata of one item.
    pub fn read_meta(
        &self,
        key: &Key,
        id: StoreId,
        cancel: &AtomicBool,
    ) -> Result<meta::Meta, Error> {
        self.read_meta_len(key, id, cancel).map(|m| m.0)
    }

    /// [`Vault::read_meta`], also with the length of the text.
    fn read_meta_len(
        &self,
        key: &Key,
        id: StoreId,
        cancel: &AtomicBool,
    ) -> Result<(meta::Meta, usize), Error> {
        let file = self.open_blob(Blob {
            id,
            part: Part::Meta,
        })?;
        let text = read_to_memory(file, key, meta::META_MAX, cancel)?;
        Ok((meta::Meta::parse(&text, id)?, text.len()))
    }

    /// True when `key` opens the header of the metadata file: the item belongs to its picture lock, also when the rest of the
    /// file is damaged.
    fn owns(&self, key: &Key, id: StoreId) -> bool {
        let part = Part::Meta;
        // `decrypt` looks at the cancel for the first time after it opened the header.
        let after_header = AtomicBool::new(true);
        self.open_blob(Blob { id, part })
            .and_then(|f| decrypt(f, key, 0, &mut std::io::sink(), &after_header))
            .is_err_and(|e| e.kind == Kind::Cancelled)
    }

    /// The ids of all items that have a metadata file, of each picture lock. The names are not checked further.
    pub fn ids(&self) -> Result<Vec<StoreId>, Error> {
        let mut out = Vec::new();
        for n in 0..=255u8 {
            let sub = hex(&[n]);
            let Some(dir) = open_dir(&self.dir, &sub)? else {
                continue;
            };
            let id = |f: &str| {
                let id = StoreId::parse(f.strip_suffix(".m")?)?;
                (id.0[0] == n).then_some(id)
            };
            let found = names(&dir, |f| id(f).is_some())?;
            if out.len() + found.len() > IDS_MAX {
                return err(Kind::Damaged, TOO_MANY);
            }
            out.extend(found.iter().filter_map(|f| id(f)));
        }
        out.sort_unstable();
        Ok(out)
    }

    /// Deletes what a stop can leave: the unfinished files in `tmp/` and the mark of a new store. Then it sets one time
    /// on all slot files. The caller holds the lock of the trash.
    fn clean_up(&self) -> Result<(), Error> {
        delete(&self.dir, slots::NEW_MARK)?;
        clear_tmp(&self.dir)?;
        self.equal_times(false)
    }
}

/// Deletes the unfinished files in `tmp/` of the store `dir`.
fn clear_tmp(dir: &OwnedFd) -> Result<(), Error> {
    match open_dir(dir, TMP)? {
        Some(tmp) => clear(&tmp, |_| true),
        None => Ok(()),
    }
}

fn clear(dir: &OwnedFd, which: impl Fn(&str) -> bool) -> Result<(), Error> {
    for n in names(dir, which)? {
        delete(dir, &n)?;
    }
    Ok(())
}

fn delete(dir: &OwnedFd, n: &str) -> Result<(), Error> {
    match rustix::fs::unlinkat(dir, n, AtFlags::empty()) {
        // vernicia makes no folder there.
        Ok(()) | Err(Errno::NOENT | Errno::ISDIR | Errno::PERM) => Ok(()),
        Err(e) => Err(io(e)),
    }
}

const OTHER_BYTES: &str =
    "a file in the folder of the locked pictures has other bytes than its metadata says";

/// [`place_file`] and the delete of the temp name. The new name must be the file that `file` has open. The inner error
/// means that the new name exists.
fn place(
    tmp: &OwnedFd,
    temp: &str,
    dir: &OwnedFd,
    name: &str,
    file: &File,
) -> Result<Result<(), Error>, Error> {
    let id = file_id(&rustix::fs::fstat(file).map_err(io)?);
    let ours = place_file(tmp.as_fd(), temp.as_ref(), dir.as_fd(), name.as_ref(), id);
    if !ours.map_err(io)? {
        return err(
            Kind::Unsafe,
            "another program replaced a new file in the folder of the locked pictures",
        );
    }
    trace("link", dir.as_fd(), name.as_bytes());
    // A stop here leaves two names, and the file checks refuse the file until the recovery clears `tmp/`.
    failpoint!("vault-place-two-names");
    Ok(match rustix::fs::unlinkat(tmp, temp, AtFlags::empty()) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(io(e)),
    })
}

fn read_some(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    loop {
        match r.read(buf) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            r => return r,
        }
    }
}

/// The index after the header in `b`. The header must have the recipient of the store, and it must end in `b`.
fn header_end(b: &[u8]) -> Option<usize> {
    let mac = b.windows(5).position(|w| w == b"\n--- ")? + 5;
    let end = mac + b.get(mac..)?.iter().position(|c| *c == b'\n')? + 1;
    b.starts_with(HEADER_START).then_some(end)
}

/// Decrypts `file` into `sink` and returns the digests of the plain and of the encrypted bytes. The bytes in `sink`
/// are not good before this function returns `Ok`: `age` gives out the good chunks before a bad one.
fn decrypt(
    file: impl Read,
    key: &Key,
    max: u64,
    sink: &mut impl Write,
    cancel: &AtomicBool,
) -> Result<(Digest, Digest), Error> {
    let bad = || {
        Error::new(
            Kind::Damaged,
            "a file in the folder of the locked pictures is damaged",
        )
    };
    let read = |e: std::io::Error| match e.raw_os_error() {
        Some(_) => std_io(&e),
        None => bad(),
    };
    let mut file = Tee::new(file);
    let mut head = Vec::with_capacity(HEADER_MAX);
    (&mut file)
        .take(HEADER_MAX as u64)
        .read_to_end(&mut head)
        .map_err(read)?;
    let end = header_end(&head).ok_or_else(bad)? + NONCE;
    if end > head.len() {
        let missing = (end - head.len()) as u64;
        (&mut file)
            .take(missing)
            .read_to_end(&mut head)
            .map_err(read)?;
    }
    // The parser reads more input until its header ends. This first run on the header alone shows that the header ends
    // for the parser too, so the second run does not read a long header from the file.
    let header = head.get(..end).ok_or_else(bad)?;
    Decryptor::new_buffered(header).map_err(|_| bad())?;
    let input = head
        .as_slice()
        .chain(BufReader::with_capacity(CHUNK, &mut file));
    let open = || Decryptor::new_buffered(input).and_then(|d| d.decrypt(once(&*key.0 as _)));
    let mut stream = clean_stack(open).map_err(|e| match e {
        age::DecryptError::NoMatchingKeys => Error::new(
            Kind::NotOurs,
            "the key does not open a file in the folder of the locked pictures",
        ),
        age::DecryptError::Io(e) => read(e),
        _ => bad(),
    })?;
    let mut plain = Hasher::default();
    let mut buf = Zeroizing::new(vec![0; CHUNK]);
    loop {
        check_cancel(cancel)?;
        let n = read_some(&mut stream, &mut buf).map_err(read)?;
        if n == 0 {
            break;
        }
        plain.add(&buf[..n]);
        if plain.size > max {
            return err(
                Kind::Damaged,
                "a file in the folder of the locked pictures is too long",
            );
        }
        sink.write_all(&buf[..n]).map_err(|e| std_io(&e))?;
    }
    drop(stream);
    Ok((plain.end(), file.hash.end()))
}

/// [`decrypt`] into memory that is overwritten at the drop. It refuses a file that is too long before the work.
fn read_to_memory(
    file: File,
    key: &Key,
    max: usize,
    cancel: &AtomicBool,
) -> Result<Zeroizing<Vec<u8>>, Error> {
    let size = file.metadata().map_err(|e| std_io(&e))?.len();
    // The header, the nonce and 16 bytes for each chunk come on top of the plain bytes.
    if size > (max + max / CHUNK * 16 + HEADER_MAX + 2 * NONCE) as u64 {
        return err(
            Kind::Damaged,
            "a metadata file in the folder of the locked pictures is too long",
        );
    }
    // The buffer never grows, so no part of the data stays in memory that the allocator took back.
    let mut out = Zeroizing::new(vec![0; size as usize]);
    let mut rest = out.as_mut_slice();
    decrypt(file, key, max as u64, &mut rest, cancel)?;
    let len = size as usize - rest.len();
    out.truncate(len);
    Ok(out)
}
