//! The slot files of the store: one `age` file with a passphrase for each picture lock, and the dummies.
//!
//! All slot files have the same length and work factor, a random name and the same times. No code deletes a slot file
//! in `slots/`, and a new picture lock changes no byte of another slot file. Only a change of a password replaces one: the
//! file that the old password opened (`change_password`).

use std::collections::{BTreeMap, HashSet};
use std::io::Read;
use std::iter::once;
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use age::{Decryptor, Encryptor, scrypt};
use rustix::fs::{AtFlags, Mode, RenameFlags, Timespec, Timestamps};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;
use zeroize::Zeroizing;

use super::{
    DIR, Error, ExposeSecret, FORMAT, FORMAT_TEXT, Hasher, Key, Kind, SHOWN, SLOTS, SecretString,
    TMP, Vault, check_cancel, clean_stack, err, hex, io, names, nfc, open_dir, open_file, place,
    random, std_io, sync_dir, unhex, write_file,
};
use crate::db::{self, Db};
use crate::import::file_id;
use crate::log::{Level, log};
use crate::pinned;
use crate::thumbs::{self, Place, Thumbs};

/// The scrypt work factor of each slot file: 2^18, which is 256 MB of memory. Only the unit tests of this crate have
/// a smaller one, with the same length of the slot file.
pub const WORK: u8 = if cfg!(test) { 10 } else { 18 };
/// The memory of one try.
const TRY_MEMORY: u64 = 1024 << WORK;
/// The length of each slot file.
pub const SLOT_LEN: usize = 259;
/// vernicia makes no new picture lock when the store has this many slot files.
pub const SLOTS_MAX: usize = 16;
/// The most tries at the same time.
const AT_ONCE_MAX: usize = 16;
/// The store before its first picture lock is complete.
const NEW_DIR: &str = "vault.new";
/// This file marks a `vault.new` or a `vault` whose first picture lock did not end. It has no content.
pub(super) const NEW_MARK: &str = "unfinished";
pub(super) const LOCK_WAIT: Duration = Duration::from_secs(10);

/// The parts of a slot file with a fixed text: the offset and the text. The other bytes of the header are base64.
const FIXED: [(usize, &[u8]); 4] = [
    (0, b"age-encryption.org/v1\n-> scrypt "),
    (54, if cfg!(test) { b" 10\n" } else { b" 18\n" }),
    (101, b"\n--- "),
    (149, b"\n"),
];

/// A slot file has one length and one layout, so this check needs no parser. The work factor is at a fixed place.
fn is_slot(b: &[u8]) -> bool {
    b.len() == SLOT_LEN && FIXED.iter().all(|(at, t)| b[*at..].starts_with(t))
}

/// A slot file that a password opened: its name, and its bytes at that time.
pub struct Slot(pub(super) String, pub(super) Vec<u8>);

/// The name would show which slot file is a real one.
impl std::fmt::Debug for Slot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Slot")
    }
}

/// The key and the slot file that a password opened.
#[derive(Debug)]
pub struct Opened {
    pub key: Key,
    /// The name and the bytes of the slot file at the time of the try.
    pub slot: Slot,
    /// Another picture lock has the same password. A change of the password makes it reachable.
    pub second: bool,
}

/// The result of a password on all slot files.
#[derive(Debug)]
pub struct Tries {
    pub opened: Option<Opened>,
    /// The count of slot files that got a try.
    pub tried: usize,
}

/// A password for a new slot file that opened no slot file, with the slot files that it was tried on.
pub struct FreePassword {
    password: SecretString,
    tried: HashSet<Vec<u8>>,
}

pub(super) fn encrypt_slot(password: SecretString, key: &Key) -> Result<Vec<u8>, Error> {
    let bad = || Error::new(Kind::Io, "the encryption of a slot file failed");
    let mut recipient = scrypt::Recipient::new(password);
    recipient.set_work_factor(WORK);
    let mut out = Vec::with_capacity(SLOT_LEN);
    let mut w = Encryptor::with_recipients(once(&recipient as _))
        .map_err(|_| bad())?
        .wrap_output(&mut out)
        .map_err(|_| bad())?;
    std::io::Write::write_all(&mut w, key.recovery().expose_secret().as_bytes())
        .and_then(|()| w.finish().map(drop))
        .map_err(|_| bad())?;
    if is_slot(&out) { Ok(out) } else { Err(bad()) }
}

/// `None` when the password does not open the slot file, or when the slot file holds no identity.
pub(super) fn try_slot(bytes: &[u8], password: &SecretString) -> Option<Key> {
    #[cfg(test)]
    TRIES.set(TRIES.get() + 1);
    let mut identity = scrypt::Identity::new(password.clone());
    identity.set_max_work_factor(WORK);
    let mut stream = Decryptor::new_buffered(bytes)
        .and_then(|d| d.decrypt(once(&identity as _)))
        .ok()?;
    // More than the text of an identity: the buffer does not grow, and the read finds the end of the stream.
    let mut text = Zeroizing::new([0; SLOT_LEN]);
    let mut n = 0;
    loop {
        match stream.read(&mut text[n..]) {
            Ok(0) => break,
            Ok(more) => n += more,
            Err(_) => return None,
        }
    }
    Key::from_recovery(std::str::from_utf8(&text[..n]).ok()?)
}

/// The count of tries at the same time. Half of the free memory stays free.
pub(super) fn at_once(jobs: usize, cpus: usize, free: u64) -> usize {
    let memory = usize::try_from(free / 2 / TRY_MEMORY).unwrap_or(usize::MAX);
    jobs.min(cpus).min(memory).clamp(1, AT_ONCE_MAX)
}

/// The free memory in bytes: `MemAvailable`, or the rest of the memory limit of the cgroup or of a cgroup above it
/// when it is lower. `None` when it is not known.
pub(super) fn free_memory(proc: &Path, cgroups: &Path) -> Option<u64> {
    let read = |p: &Path| std::fs::read_to_string(p).ok();
    let number = |p: &Path| read(p)?.trim().parse::<u64>().ok();
    let text = read(&proc.join("meminfo"))?;
    let line = text.lines().find_map(|l| l.strip_prefix("MemAvailable:"))?;
    let kib: u64 = line.trim().strip_suffix(" kB")?.trim().parse().ok()?;
    let mut free = kib.checked_mul(1024)?;
    // ponytail: only version 2 of the cgroups. Version 1 gives MemAvailable.
    let own = read(&proc.join("self/cgroup"));
    if let Some(path) = own
        .as_deref()
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::/")))
    {
        let dir = cgroups.join(path);
        for d in dir.ancestors().take_while(|d| d.starts_with(cgroups)) {
            if let Some(max) = number(&d.join("memory.max")) {
                let used = number(&d.join("memory.current")).unwrap_or(max);
                free = free.min(max.saturating_sub(used));
            }
        }
    }
    Some(free)
}

/// [`free_memory`] of this process.
pub(crate) fn free_now() -> Option<u64> {
    free_memory(Path::new("/proc"), Path::new("/sys/fs/cgroup"))
}

/// Runs `f` on each job in at most `at_once` threads and returns the results in the order of the jobs. All jobs end
/// before the return, so the time does not show which one had a hit. A cancel lets the jobs that run end.
pub(super) fn run_all<T: Sync, R: Send>(
    jobs: &[T],
    at_once: usize,
    cancel: &AtomicBool,
    f: impl Fn(&T) -> R + Sync,
) -> Result<Vec<R>, Error> {
    let next = AtomicUsize::new(0);
    let results = Mutex::new(Vec::with_capacity(jobs.len()));
    let work = || {
        while !cancel.load(Ordering::Relaxed)
            && let i = next.fetch_add(1, Ordering::Relaxed)
            && let Some(job) = jobs.get(i)
        {
            let r = f(job);
            results.lock().unwrap().push((i, r));
        }
    };
    std::thread::scope(|s| {
        for _ in 1..at_once {
            // Without a new thread, the other threads and this one do the work.
            let _ = std::thread::Builder::new().spawn_scoped(s, work);
        }
        work();
    });
    check_cancel(cancel)?;
    let mut results = results.into_inner().unwrap();
    results.sort_unstable_by_key(|(i, _)| *i);
    Ok(results.into_iter().map(|(_, r)| r).collect())
}

/// The count of cores and the free memory.
fn computer() -> (usize, u64) {
    #[cfg(test)]
    if let Some(c) = COMPUTER.get() {
        return c;
    }
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    // When the free memory is not known, one try runs after the other.
    (cpus, free_now().unwrap_or(0))
}

#[cfg(test)]
thread_local! {
    /// The result of [`computer`] in a test.
    pub(super) static COMPUTER: std::cell::Cell<Option<(usize, u64)>> = const { std::cell::Cell::new(None) };
    /// The tries that this thread did.
    pub(super) static TRIES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// [`run_all`] with the count of threads for work that needs the memory of one try for each job.
fn run_scrypt<T: Sync, R: Send>(
    jobs: &[T],
    cancel: &AtomicBool,
    f: impl Fn(&T) -> R + Sync,
) -> Result<Vec<R>, Error> {
    let (cpus, free) = computer();
    run_all(jobs, at_once(jobs.len(), cpus, free), cancel, f)
}

/// The locks of a change of the store: the lock of the trash, and before it the lock of `.vernicia` for a new store.
pub(super) fn take_locks(
    dotv: &OwnedFd,
    new_store: bool,
    wait: Duration,
) -> Result<Vec<OwnedFd>, Error> {
    let trash = pinned::private_dir(dotv, crate::item::TRASH, Path::new(SHOWN))?;
    let mut held = Vec::new();
    for dir in new_store.then_some(dotv).into_iter().chain([&trash]) {
        #[cfg(test)]
        if let Some(e) = super::tests::LOCK_FAULT.get() {
            return Err(lock_error(e));
        }
        held.push(db::dir_lock(dir, wait).map_err(lock_error)?);
    }
    Ok(held)
}

pub(super) fn lock_error(e: Errno) -> Error {
    match e {
        Errno::WOULDBLOCK => Error::new(
            Kind::Busy,
            "another vernicia window or process works with the library now. Try again.",
        ),
        Errno::NOSYS | Errno::OPNOTSUPP | Errno::INVAL | Errno::NOLCK => Error::new(
            Kind::NoLock,
            format!("the file system of the library gives no file lock: {e}"),
        ),
        e => io(e),
    }
}

/// Deletes an unfinished `vault.new`. It first looks at all names, and it deletes nothing when a name is not from a new
/// store. A folder with entries and without the mark [`NEW_MARK`] can be a complete store that a person renamed.
fn delete_new_dir(dotv: &OwnedFd) -> Result<(), Error> {
    let Some(dir) = open_dir(dotv, NEW_DIR)? else {
        return Ok(());
    };
    let top = names(&dir, |_| true)?;
    let slots = open_dir(&dir, SLOTS)?;
    let tmp = open_dir(&dir, TMP)?;
    let list = |d: &Option<OwnedFd>| d.as_ref().map_or(Ok(Vec::new()), |d| names(d, |_| true));
    let slot_files = list(&slots)?;
    let ours = top.is_empty()
        || top.iter().any(|n| n == NEW_MARK)
            && top
                .iter()
                .all(|n| [NEW_MARK, FORMAT, SLOTS, TMP].contains(&n.as_str()))
            && list(&tmp)?.is_empty()
            && slot_files.iter().all(|n| is_slot_name(n));
    if !ours {
        return err(
            Kind::Unsafe,
            "the folder .vernicia/vault.new is not an unfinished folder of the locked pictures. Move it to another place.",
        );
    }
    let delete = |dir: &OwnedFd, n: &str, flags| match rustix::fs::unlinkat(dir, n, flags) {
        Ok(()) | Err(Errno::NOENT) => Ok(()),
        Err(e) => Err(io(e)),
    };
    for n in slot_files {
        delete(slots.as_ref().expect("it has files"), &n, AtFlags::empty())?;
    }
    delete(&dir, SLOTS, AtFlags::REMOVEDIR)?;
    delete(&dir, TMP, AtFlags::REMOVEDIR)?;
    delete(&dir, FORMAT, AtFlags::empty())?;
    // The mark goes last: after a stop here, the next try still knows the folder.
    delete(&dir, NEW_MARK, AtFlags::empty())?;
    delete(dotv, NEW_DIR, AtFlags::REMOVEDIR)
}

fn is_slot_name(n: &str) -> bool {
    n.len() == 32 && unhex(n).is_some()
}

impl FreePassword {
    /// Tries a new password on all slot files of the store. [`Kind::InUse`] when it opens one. Without a store, it
    /// only refuses an empty password. Each other password is good: the user decides about its length.
    pub fn check(
        vault: Option<&Vault>,
        password: SecretString,
        cancel: &AtomicBool,
    ) -> Result<Self, Error> {
        let password = nfc(&password);
        // The key of a password of only NUL characters is the key of the empty one: HMAC fills a short key with zeros.
        if password.expose_secret().chars().all(|c| c == '\0') {
            return err(Kind::Empty, "Type a password.");
        }
        let mut free = Self {
            password,
            tried: HashSet::new(),
        };
        if let Some(v) = vault {
            free.try_new_slots(v, cancel)?;
        }
        Ok(free)
    }

    /// Tries the password on each slot file that it was not tried on. A slot file with other bytes is a new one.
    fn try_new_slots(&mut self, vault: &Vault, cancel: &AtomicBool) -> Result<(), Error> {
        let mut slots: Vec<_> = vault.read_slots()?.into_iter().map(|(_, b)| b).collect();
        slots.retain(|b| !self.tried.contains(b));
        let hits = run_scrypt(&slots, cancel, |b| {
            clean_stack(|| try_slot(b, &self.password)).is_some()
        })?;
        if hits.contains(&true) {
            return err(Kind::InUse, "Choose another password.");
        }
        self.tried.extend(slots);
        Ok(())
    }
}

/// A slot file that exists now.
#[derive(Debug)]
pub struct Added {
    pub opened: Opened,
    /// The lock exists, but the last flush failed: a power loss can still undo it. The caller shows the recovery key
    /// in this case too. For a new store, the error can also be a failed open of `vault` after the rename. Then it is not
    /// known that the folder at the name is the new store: the caller opens the store again before it uses it.
    pub sync: Result<(), Error>,
}

/// VLT-013: replaces the slot file `old` of the picture lock `key` by one with the password `free`, in one step. No other
/// file changes, but all slot files get the same time. `dotv` and `prepare` are as for [`new_lock`].
///
/// When `old` is gone, or another program changed it, the new slot file gets a new name, and the value is false. Without
/// it, the open view would have the last key of the pictures. The file at the old name stays: it can have a password that
/// another computer set.
///
/// A stop at any point leaves the slot files as they were, or the complete new one in its place. The same is true for an
/// error. `old` must be a slot file of `key`: only `View` calls this, and it has the two together.
pub(super) fn change_password(
    dotv: BorrowedFd<'_>,
    key: &Key,
    old: &Slot,
    mut free: FreePassword,
    prepare: &dyn Fn() -> Result<(), Error>,
    cancel: &AtomicBool,
) -> Result<(Added, bool), Error> {
    let dotv = &dotv.try_clone_to_owned().map_err(|e| std_io(&e))?;
    // The slow work runs before the locks.
    let new = clean_stack(|| encrypt_slot(free.password.clone(), key))?;
    let _held = take_locks(dotv, false, LOCK_WAIT)?;
    let Some(vault) = Vault::open(dotv.as_fd())? else {
        return err(Kind::Missing, "the folder of the locked pictures is gone");
    };
    prepare()?;
    vault.clean_up()?;
    free.try_new_slots(&vault, cancel)?;
    let tmp = vault.tmp()?;
    let temp = hex(&random::<16>()?);
    let file = write_file(&tmp, &temp, &new)?;
    failpoint!("vault-slot-after-write");
    check_opens(&new, &free.password, key)?;
    check_cancel(cancel)?;
    failpoint!("vault-slot-before-rename");
    let replaces = vault.has_bytes(old);
    let (name, placed) = if replaces {
        rustix::fs::renameat(&tmp, temp.as_str(), &vault.slots, old.0.as_str()).map_err(io)?;
        (old.0.clone(), Ok(()))
    } else {
        vault.has_room()?;
        let placed = place(&tmp, &temp, &vault.slots, &temp, &file)?;
        (temp, placed)
    };
    failpoint!("vault-slot-after-rename");
    let sync = placed
        .and_then(|()| sync_dir(&vault.slots))
        .and_then(|()| sync_dir(&tmp));
    failpoint!("vault-slot-before-times");
    // The new file has a new time. The recovery sets the times again.
    if let Err(e) = vault.equal_times(true) {
        let text = format!("the times of the slot files: {}", e.text);
        log(Level::Warn, "vault", &text);
    }
    let opened = Opened {
        key: key.clone(),
        slot: Slot(name, new),
        second: false,
    };
    Ok((Added { opened, sync }, replaces))
}

/// Adds a slot file for `key` with the password `free`: a new picture lock, or a new password after a recovery key.
/// The first picture lock also makes the store. `dotv` is the folder `.vernicia`.
///
/// `prepare` runs with the locks held and before a change of the store. Its error stops the lock, and no new store is
/// there. Only [`prepare_library`] is safe here: it refuses while the journal has a row. With another function, the new
/// slot file changes the value that the recovery compares, and old text of the pictures can stay in the database.
///
/// A stop at any point leaves no store, the old store, or the store with the complete new slot file. An error means
/// that the slot file is not in the store.
pub fn new_lock(
    dotv: BorrowedFd<'_>,
    key: &Key,
    mut free: FreePassword,
    prepare: &dyn Fn() -> Result<(), Error>,
    cancel: &AtomicBool,
) -> Result<Added, Error> {
    let dotv = &dotv.try_clone_to_owned().map_err(|e| std_io(&e))?;
    let new_store = Vault::open(dotv.as_fd())?.is_none();
    // The slow work runs before the locks.
    let mut jobs = vec![(free.password.clone(), key.clone())];
    if new_store {
        let [n] = random::<1>()?;
        for _ in 0..2 + n % 4 {
            let password = Zeroizing::new(random::<32>()?);
            jobs.push((SecretString::from(hex(&*password)), Key::generate()));
        }
    }
    let files = run_scrypt(&jobs, cancel, |(p, k)| {
        clean_stack(|| encrypt_slot(p.clone(), k))
    })?;
    let files = files.into_iter().collect::<Result<Vec<_>, _>>()?;
    let own = files[0].clone();
    // Random names in their order: the order of the writes does not show the real slot file.
    let mut named = BTreeMap::new();
    for f in files {
        named.insert(hex(&random::<16>()?), f);
    }

    let _held = take_locks(dotv, new_store, LOCK_WAIT)?;
    let (vault, sync) = match Vault::open(dotv.as_fd())? {
        Some(v) => {
            prepare()?;
            // Another process can have made the store in the meantime. Then the dummies are not necessary.
            named.retain(|_, f| *f == own);
            v.clean_up()?;
            let sync = v.add_slot(key, &mut free, &named, cancel)?;
            (v, sync)
        }
        None if new_store => {
            delete_new_dir(dotv)?;
            prepare()?;
            check_cancel(cancel)?;
            make_store(dotv, key, &free, &named, &own)?
        }
        None => return err(Kind::Missing, "the folder of the locked pictures is gone"),
    };
    failpoint!("vault-slot-before-times");
    // The lock exists now. The recovery sets the times again.
    if let Err(e) = vault.equal_times(false) {
        log(
            Level::Warn,
            "vault",
            &format!("the times of the slot files: {}", e.text),
        );
    }
    let name = named.into_iter().find(|(_, f)| *f == own);
    let (name, own) = name.expect("the own slot file has a name");
    let opened = Opened {
        key: key.clone(),
        slot: Slot(name, own),
        second: false,
    };
    Ok(Added { opened, sync })
}

/// The work on the library before each lock of pictures, not only before the first one (VLT-002, VLT-010). It is fast when it is done already. The
/// free pages of an older database, its index and an older thumbnail cache can have parts of texts and pictures that
/// vernicia deleted before. A stop leaves a complete database, and a cache that is old, empty or partly full. With no
/// cache file, there is no old thumbnail.
pub fn prepare_library(db: &Db, thumbs: &Thumbs, cancel: &Arc<AtomicBool>) -> Result<(), Error> {
    // The recovery compares all slot files with their state before the first delete.
    let waits: bool = db
        .reader()?
        .query_row("SELECT EXISTS (SELECT 1 FROM vault_op)", [], |r| r.get(0))
        .map_err(super::rows::sql)?;
    if waits {
        return err(
            Kind::Waits,
            "vernicia did not end its last work on a picture. Open the library again. Then try again.",
        );
    }
    let emptied = db.drop_old_text(cancel)?;
    if !emptied {
        log(
            Level::Warn,
            "vault",
            "a reader holds the -wal of the database: its old pages stay until the next picture lock or the next open",
        );
    }
    check_cancel(cancel)?;
    thumbs
        .renew_old(Place::new(db.library(), &library_id(db)?))
        .map_err(|e| cache_error("vernicia cannot delete the old thumbnail cache", "", &e))
}

/// The error of a cache that keeps its files: `what` and `hint`. The user can repair an `Unsafe` cache, for example a
/// symlink in place of a folder, so its error names the folder.
pub(super) fn cache_error(what: &str, hint: &str, e: &thumbs::Error) -> Error {
    let text = match e.kind {
        thumbs::Kind::Unsafe => format!(
            "{what} ({}). Make sure that this is a folder of your user and not a link. Then try again.",
            e.text
        ),
        _ => format!("{what}{hint}"),
    };
    Error::new(Kind::Io, text)
}

/// The stored id of the library, which is in the keys of its thumbnails.
pub(super) fn library_id(db: &Db) -> Result<[u8; 16], Error> {
    let bad = || Error::new(Kind::Io, "vernicia cannot read the id of the library");
    let id = db.library_id().map_err(|_| bad())?;
    // Without a stored id, each call gives another one, and no key of the cache would match.
    if db.library_id().ok() != Some(id) {
        return Err(bad());
    }
    Ok(id)
}

/// Builds the store in `vault.new` and gives it its name in one step. No `vault.new` is there.
fn make_store(
    dotv: &OwnedFd,
    key: &Key,
    free: &FreePassword,
    named: &BTreeMap<String, Vec<u8>>,
    own: &[u8],
) -> Result<(Vault, Result<(), Error>), Error> {
    let shown = Path::new(SHOWN);
    // A folder that another program put there after the delete is not taken: its content is not known.
    rustix::fs::mkdirat(dotv, NEW_DIR, Mode::RWXU).map_err(|e| match e {
        Errno::EXIST => Error::new(
            Kind::Unsafe,
            "another program made the folder .vernicia/vault.new. Try again.",
        ),
        e => io(e),
    })?;
    let dir = pinned::private_dir(dotv, NEW_DIR, shown)?;
    failpoint!("vault-store-after-dir");
    write_file(&dir, NEW_MARK, b"")?;
    sync_dir(&dir)?;
    failpoint!("vault-store-after-mark");
    write_file(&dir, FORMAT, FORMAT_TEXT.as_bytes())?;
    let slots = pinned::private_dir(&dir, SLOTS, shown)?;
    let tmp = pinned::private_dir(&dir, TMP, shown)?;
    for (n, f) in named {
        write_file(&slots, n, f)?;
        failpoint!("vault-store-after-slot");
    }
    // `write_file` compared the bytes on the disk with these.
    check_opens(own, &free.password, key)?;
    for d in [&tmp, &slots, &dir] {
        sync_dir(d)?;
    }
    let vault = Vault { dir, slots };
    vault.equal_times(true)?;
    failpoint!("vault-store-before-rename");
    // A plain rename replaces an empty folder.
    rustix::fs::renameat_with(dotv, NEW_DIR, dotv, DIR, RenameFlags::NOREPLACE).map_err(io)?;
    failpoint!("vault-store-after-rename");
    let id = |d: &OwnedFd| rustix::fs::fstat(d).map(|st| file_id(&st)).map_err(io);
    // Another program can have put another folder at `vault.new` before the rename.
    let same = open_dir(dotv, DIR).and_then(|now| match now {
        Some(now) => Ok(id(&now)? == id(&vault.dir)?),
        None => Ok(false),
    });
    if same == Ok(false) {
        return err(
            Kind::Unsafe,
            "another program replaced the new folder of the locked pictures",
        );
    }
    let unmark = rustix::fs::unlinkat(&vault.dir, NEW_MARK, AtFlags::empty()).map_err(io);
    let sync = same
        .and(unmark)
        .and_then(|()| sync_dir(&vault.dir))
        .and_then(|()| sync_dir(dotv));
    Ok((vault, sync))
}

fn check_opens(slot: &[u8], password: &SecretString, key: &Key) -> Result<(), Error> {
    if clean_stack(|| try_slot(slot, password)).is_some_and(|k| k.same(key)) {
        return Ok(());
    }
    err(
        Kind::Damaged,
        "the password does not open the new slot file",
    )
}

/// The work after a stop: it clears `tmp/` of the store and sets one time on all slot files. It does nothing without
/// a store, and while another process works with the store or the trash.
pub fn recover(dotv: BorrowedFd<'_>) -> Result<(), Error> {
    let Some(vault) = Vault::open(dotv)? else {
        return Ok(());
    };
    let dotv = dotv.try_clone_to_owned().map_err(|e| std_io(&e))?;
    match take_locks(&dotv, false, Duration::ZERO) {
        Ok(_held) => vault.clean_up(),
        Err(e) if e.kind == Kind::Busy => Ok(()),
        Err(e) => Err(e),
    }
}

impl Vault {
    /// The names of the slot files in byte order. Each other name in `slots/` is ignored.
    fn slot_names(&self) -> Result<Vec<String>, Error> {
        let mut n = names(&self.slots, is_slot_name)?;
        n.sort_unstable();
        Ok(n)
    }

    /// The good slot files in the order of their names. A slot file with another length, layout or work factor, or
    /// one that fails the file checks, is left out before a try.
    pub(super) fn read_slots(&self) -> Result<Vec<(String, Vec<u8>)>, Error> {
        let all = self.slot_names()?;
        let count = all.len();
        let mut out = Vec::with_capacity(count);
        for n in all {
            let mut b = Vec::with_capacity(SLOT_LEN + 1);
            let read = open_file(&self.slots, &n).and_then(|f| {
                f.take(SLOT_LEN as u64 + 1)
                    .read_to_end(&mut b)
                    .map_err(|e| std_io(&e))
            });
            if read.is_ok() && is_slot(&b) {
                out.push((n, b));
            }
        }
        if out.len() < count {
            let n = count - out.len();
            log(Level::Warn, "vault", &format!("refused {n} slot files"));
        }
        Ok(out)
    }

    /// Tries the password on all slot files at the same time. All tries end before the result.
    pub fn try_password(
        &self,
        password: &SecretString,
        cancel: &AtomicBool,
    ) -> Result<Tries, Error> {
        let password = &nfc(password);
        let slots = self.read_slots()?;
        let keys = run_scrypt(&slots, cancel, |(_, b)| {
            clean_stack(|| try_slot(b, password))
        })?;
        let tried = keys.len();
        let mut hits = slots
            .into_iter()
            .zip(keys)
            .filter_map(|(s, k)| Some((s, k?)));
        // The first name in byte order wins.
        let opened = hits.next().map(|(slot, key)| Opened {
            second: hits.any(|(_, k)| !k.same(&key)),
            key,
            slot: Slot(slot.0, slot.1),
        });
        Ok(Tries { opened, tried })
    }

    /// True while the slot file that the password opened has the same bytes as at that time.
    pub fn has_slot(&self, opened: &Opened) -> bool {
        self.has_bytes(&opened.slot)
    }

    pub(super) fn has_bytes(&self, Slot(name, bytes): &Slot) -> bool {
        let mut now = Vec::with_capacity(SLOT_LEN + 1);
        open_file(&self.slots, name).is_ok_and(|f| {
            f.take(SLOT_LEN as u64 + 1).read_to_end(&mut now).is_ok() && now == *bytes
        })
    }

    /// One hash of the names and the bytes of all slot files. There is no hash of one slot file: this would show which one
    /// the owner uses. A file that fails the file checks counts with its name.
    pub(super) fn slots_hash(&self) -> Result<[u8; 32], Error> {
        let mut all = Hasher::default();
        for n in self.slot_names()? {
            let mut one = Hasher::default();
            match open_file(&self.slots, &n) {
                Ok(f) => {
                    let mut b = Vec::with_capacity(SLOT_LEN + 1);
                    f.take(SLOT_LEN as u64 + 1)
                        .read_to_end(&mut b)
                        .map_err(|e| std_io(&e))?;
                    one.add(&b);
                }
                Err(e) if e.kind == Kind::Unsafe => {}
                Err(e) => return Err(e),
            }
            all.add(n.as_bytes());
            all.add(&one.end().sha256);
        }
        Ok(all.end().sha256)
    }

    /// Flushes the slot file and its folders. The flush at the new lock can have failed (`Added::sync`).
    pub(super) fn flush_slot(&self, opened: &Opened) -> Result<(), Error> {
        super::sync_file(&open_file(&self.slots, &opened.slot.0)?)?;
        sync_dir(&self.slots)?;
        sync_dir(&self.dir)
    }

    fn has_room(&self) -> Result<(), Error> {
        if self.slot_names()?.len() < SLOTS_MAX {
            return Ok(());
        }
        err(
            Kind::TooMany,
            "This library has the largest possible number of locks.",
        )
    }

    /// Adds the one slot file of `named`. The caller holds the lock of the trash.
    fn add_slot(
        &self,
        key: &Key,
        free: &mut FreePassword,
        named: &BTreeMap<String, Vec<u8>>,
        cancel: &AtomicBool,
    ) -> Result<Result<(), Error>, Error> {
        self.has_room()?;
        free.try_new_slots(self, cancel)?;
        let tmp = self.tmp()?;
        let mut sync = Ok(());
        for (name, bytes) in named {
            let file = write_file(&tmp, name, bytes)?;
            failpoint!("vault-slot-after-write");
            check_opens(bytes, &free.password, key)?;
            failpoint!("vault-slot-before-link");
            sync = place(&tmp, name, &self.slots, name, &file)?;
        }
        failpoint!("vault-slot-after-link");
        Ok(sync.and_then(|()| sync_dir(&self.slots)))
    }

    /// Sets the same access and modification time on all slot files. Without `force`, it changes nothing when the
    /// modification times are equal.
    pub(super) fn equal_times(&self, force: bool) -> Result<(), Error> {
        // The checks of `open_file` leave out each file that is not a slot file of this user. Only one file is open
        // at a time: a hostile store can have more slot files than the process can open.
        let slots = self.slot_names()?;
        let files = || slots.iter().filter_map(|n| open_file(&self.slots, n).ok());
        let mut times = HashSet::new();
        for f in files() {
            times.insert(pinned::mtime_ns(&rustix::fs::fstat(&f).map_err(io)?));
        }
        if !force && times.len() < 2 {
            return Ok(());
        }
        let now = Timespec {
            tv_sec: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |d| d.as_secs() as i64),
            tv_nsec: 0,
        };
        let times = Timestamps {
            last_access: now,
            last_modification: now,
        };
        for f in files() {
            rustix::fs::futimens(&f, &times).map_err(io)?;
        }
        Ok(())
    }
}
