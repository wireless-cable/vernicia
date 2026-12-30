//! The locked view (VLT-021, VLT-023, VLT-024): the items of one picture lock in a database in memory, and their files
//! for the helpers. Nothing here writes to a disk. The view is read only: its database has no writer.
//!
//! In this database, each path starts with the store id of the item: `<store id>/<path>`. Thus two locked pictures
//! can have the same path, and a [`FileRef`] of the view tells its store file.

use std::collections::{HashMap, HashSet};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use rusqlite::Connection;
use vernicia_proto::PrivateSink;

use super::meta::Meta;
use super::moves::{self, Moved, Stop, sets};
use super::rows::{self, Home, sql};
use super::slots::{
    FreePassword, Slot, change_password, free_now, new_lock, prepare_library, run_all,
};
use super::{
    Blob, Digest, Error, Key, Kind, Part, SecretString, StoreId, Vault, check_cancel, err, std_io,
};
use crate::db::{self, Db};
use crate::grid::{self, Entry, FileRef};
use crate::import::{self, open_dotv};
use crate::thumbs::Thumbs;

/// VLT-024: the largest file that the view shows.
pub const FILE_MAX: u64 = 1 << 30;
/// The memory that the parser can need for one metadata file.
const PARSE_MEMORY: u64 = 300 << 20;
/// The metadata files of one step of the fill.
const STEP: usize = 64;
/// How long a close waits for a query or a read that runs.
const CLOSE_WAIT: Duration = Duration::from_secs(2);

/// What the open found. The caller shows a message when `complete` is false.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Found {
    pub items: usize,
    /// Items of this picture lock that vernicia cannot show, for example with damaged metadata.
    pub bad: usize,
    /// False when the picture lock has more items than the memory takes.
    pub complete: bool,
}

/// How a picture lock got its new password.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// The new password replaced the one that opened the view (VLT-013).
    Replaced,
    /// The recovery key opened the view. The old password stays (VLT-014).
    ByKey,
    /// The slot file of the view was gone or changed. The picture lock has one more slot file.
    SlotGone,
}

/// Where the fill of the database stops with the items that it has.
pub(super) struct Limits {
    /// The bytes of decrypted metadata: a cap for a hostile store.
    pub meta: u64,
    /// The free memory that stays.
    pub free: u64,
    /// The pages of the database, of 4 KiB. SQLite allows 1 GiB for a database in memory.
    pub pages: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            meta: 1 << 30,
            free: 512 << 20,
            pages: 1 << 18,
        }
    }
}

/// One item: its thumbnail and its files, by their number in the store.
struct Item {
    thumb: Option<Digest>,
    files: Vec<Digest>,
}

struct Open {
    vault: Vault,
    key: Key,
    items: HashMap<StoreId, Item>,
}

/// The open view of one picture lock. A drop closes it.
///
/// The files of the view go only to a `PrivateHelper` of `vernicia-platform`: a helper that did no work before, does no
/// other work after, and ends with the view. Thus [`View::thumb`] and [`View::file`] write only to a [`PrivateSink`].
/// Store none of the output of the helper, also no thumbnail. The only other place is a plain copy in memory after a command
/// of the user (VLT-025, `copies` of `vernicia-platform`).
///
/// No line of the log tells of an open or of its count: two opens with different counts would tell a reader of the log
/// that there are two picture locks.
pub struct View {
    db: Arc<Db>,
    stop: Arc<AtomicBool>,
    open: Mutex<Option<Arc<Open>>>,
    /// The slot file of the password of the view. None after a recovery key.
    slot: Mutex<Option<Slot>>,
    /// The items of `db` that an unlock for good moved into the library.
    gone: Mutex<HashSet<i64>>,
    /// After the close: what a read that runs still has.
    left: Mutex<Weak<Open>>,
    /// The view shows only a part of the picture lock: `Found::complete` is false.
    part: bool,
}

impl View {
    /// Reads the items of the picture lock `key` of the library `lib`. The view takes the key: the caller keeps no clone,
    /// because the close overwrites the key only when the clone of the view is the last one. True in `stop` ends this work, and later each
    /// query and each read of the view. Run it on a worker thread.
    pub fn open(lib: &Db, key: Key, stop: Arc<AtomicBool>) -> Result<(Self, Found), Error> {
        Self::open_with(lib, key, stop, &Limits::default())
    }

    pub(super) fn open_with(
        lib: &Db,
        key: Key,
        stop: Arc<AtomicBool>,
        limits: &Limits,
    ) -> Result<(Self, Found), Error> {
        let folder = lib.library_fd().map_err(|e| std_io(&e))?;
        let Some(vault) = Vault::open(open_dotv(folder.as_fd(), lib)?.as_fd())? else {
            return err(Kind::Missing, "the folder of the locked pictures is gone");
        };
        let mut open = Open {
            vault,
            key,
            items: HashMap::new(),
        };
        let mut found = Found {
            items: 0,
            bad: 0,
            complete: true,
        };
        let db = Db::memory(&stop, |c| open.fill(c, limits, &stop, &mut found))?;
        Ok((
            Self {
                db: Arc::new(db),
                stop,
                open: Mutex::new(Some(Arc::new(open))),
                slot: Mutex::default(),
                gone: Mutex::default(),
                left: Mutex::default(),
                part: !found.complete,
            },
            found,
        ))
    }

    /// The database of the view. After the close, `reader()` gives an error.
    pub fn db(&self) -> &Arc<Db> {
        &self.db
    }

    /// The flag that ends each work of the view. Give it to the requests of the helpers too.
    pub fn stop(&self) -> &Arc<AtomicBool> {
        &self.stop
    }

    /// Decrypts the thumbnail (JPEG) of the item with the file `f` into the sink that `sink` makes for its length. The
    /// caller gets the sink only when each byte is good.
    pub fn thumb<W: PrivateSink>(
        &self,
        f: &FileRef,
        sink: impl FnOnce(u64) -> std::io::Result<W>,
    ) -> Result<W, Error> {
        self.read(f, sink, |i| Some((Part::Thumb, i.thumb?)))
    }

    /// Decrypts the file `f` as [`View::thumb`] does. VLT-024: a file of more than [`FILE_MAX`] gives
    /// [`Kind::TooLarge`] before a read, and [`Kind::Memory`] when it needs more than half of the free memory.
    pub fn file<W: PrivateSink>(
        &self,
        f: &FileRef,
        sink: impl FnOnce(u64) -> std::io::Result<W>,
    ) -> Result<W, Error> {
        let want = Digest {
            size: f.size,
            sha256: f.sha256,
        };
        self.read(f, sink, |i| {
            let n = i.files.iter().position(|d| *d == want)?;
            Some((Part::File(n as u32), want))
        })
    }

    /// The open store and the key. The lock ends here: a close never waits for it, and two reads can run.
    fn opened(&self) -> Result<Arc<Open>, Error> {
        check_cancel(&self.stop)?;
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        match &*open {
            Some(o) => Ok(o.clone()),
            None => err(Kind::Cancelled, "the locked view is closed"),
        }
    }

    /// VLT-004: moves the items `items` of the view into the library `lib` for good. An item of a burst takes the whole
    /// burst with it. True in `after_entry` ends the work after the current entry of the grid. The close of the view stops
    /// it at once. Run it on a worker thread, and show [`View::entries`] after it.
    pub fn unlock(
        &self,
        lib: &Db,
        thumbs: &Thumbs,
        items: &[i64],
        after_entry: &AtomicBool,
    ) -> Result<Moved<i64, i64>, Error> {
        let open = self.opened()?;
        let entries = moves::entries(&self.db, items)?;
        let stop = Stop {
            now: self.stop.clone(),
            ..Stop::default()
        };
        let mut out = Moved::default();
        for (_, mut frames) in entries {
            let gone = |id: &i64| self.gone().contains(id);
            frames.retain(|id| !gone(id));
            if after_entry.load(Ordering::Relaxed) {
                out.stopped = Some(Error::new(Kind::Cancelled, "cancelled").into());
                break;
            }
            let ids = match self.store_ids(&frames) {
                Ok(ids) => ids,
                Err(e) => {
                    out.stopped = Some(e.into());
                    break;
                }
            };
            let item = |id: StoreId| ids.iter().find(|i| i.0 == id).map_or(0, |i| i.1);
            let all: Vec<_> = ids.iter().map(|i| i.0).collect();
            let r = moves::unlock(lib, thumbs, &open.key, &all, &stop);
            out.done
                .extend(r.done.into_iter().map(|(id, new)| (item(id), new)));
            out.failed
                .extend(r.failed.into_iter().map(|(id, e)| (item(id), e)));
            out.notes.extend(r.notes);
            out.stopped = r.stopped;
            if out.stopped.is_some() {
                break;
            }
        }
        self.gone().extend(out.done.iter().map(|d| d.0));
        Ok(out)
    }

    /// The password that opened the view opened this slot file. [`View::set_password`] then replaces it.
    pub fn by_password(&self, slot: Slot) {
        *self.slot() = Some(slot);
    }

    /// False while only the recovery key opened the picture lock of the view.
    pub fn has_password(&self) -> bool {
        self.slot().is_some()
    }

    /// True when the slot file of the known password is gone, or another program changed it. Then the password of the view
    /// possibly does not open the picture lock again.
    pub fn slot_gone(&self) -> bool {
        let slot = self.slot();
        let Ok(open) = self.opened() else {
            return false;
        };
        slot.as_ref().is_some_and(|s| !open.vault.has_bytes(s))
    }

    /// [`Self::slot_gone`] in the store that the library has now. It also works after the close of the view. A store that
    /// is not there has its own error.
    fn slot_gone_in(&self, lib: &Db) -> bool {
        let store = || {
            let folder = lib.library_fd().map_err(|e| std_io(&e))?;
            Vault::open(open_dotv(folder.as_fd(), lib)?.as_fd())
        };
        match (&*self.slot(), store()) {
            (Some(s), Ok(Some(v))) => !v.has_bytes(s),
            _ => false,
        }
    }

    fn slot(&self) -> MutexGuard<'_, Option<Slot>> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Gives the picture lock the password `new`. It replaces the slot file of the password that opened the view (VLT-013).
    /// After a recovery key, it adds one (VLT-014): vernicia does not know which slot file has the forgotten password. It
    /// also adds one when the known slot file is gone: the view can have the last key of the pictures. The inner value is
    /// an error when the last flush failed: a power loss can then undo the change. Run it on a worker thread.
    pub fn set_password(
        &self,
        lib: &Db,
        thumbs: &Thumbs,
        new: SecretString,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(How, Result<(), Error>), Error> {
        let r = self.new_password(lib, thumbs, new, cancel);
        r.map_err(|e| {
            if self.slot_gone_in(lib) {
                let why = (e.kind != Kind::Cancelled).then_some(e.text);
                let next = if self.part { SAVE_PART } else { SAVE_ALL };
                let all: Vec<_> = why
                    .as_deref()
                    .into_iter()
                    .chain([SLOT_GONE, next])
                    .collect();
                return Error::new(Kind::SlotGone, all.join(" "));
            }
            match e.kind {
                Kind::TooMany => Error::new(e.kind, format!("{} Keep the recovery key.", e.text)),
                _ => e,
            }
        })
    }

    fn new_password(
        &self,
        lib: &Db,
        thumbs: &Thumbs,
        new: SecretString,
        cancel: &Arc<AtomicBool>,
    ) -> Result<(How, Result<(), Error>), Error> {
        let open = self.opened()?;
        let folder = lib.library_fd().map_err(|e| std_io(&e))?;
        let dotv = open_dotv(folder.as_fd(), lib)?;
        // Without this check, `new_lock` would make a new store.
        let Some(vault) = Vault::open(dotv.as_fd())? else {
            return err(Kind::Missing, "the folder of the locked pictures is gone");
        };
        let free = FreePassword::check(Some(&vault), new, cancel)?;
        let prepare = || prepare_library(lib, thumbs, cancel);
        let mut slot = self.slot();
        let (added, how) = match &*slot {
            Some(old) => {
                let (added, replaced) =
                    change_password(dotv.as_fd(), &open.key, old, free, &prepare, cancel)?;
                (
                    added,
                    if replaced {
                        How::Replaced
                    } else {
                        How::SlotGone
                    },
                )
            }
            None => {
                let added = new_lock(dotv.as_fd(), &open.key, free, &prepare, cancel)?;
                (added, How::ByKey)
            }
        };
        *slot = Some(added.opened.slot);
        Ok((how, added.sync))
    }

    fn gone(&self) -> MutexGuard<'_, HashSet<i64>> {
        self.gone.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The store id of each item: the first part of the path of its files.
    fn store_ids(&self, items: &[i64]) -> Result<Vec<(StoreId, i64)>, Error> {
        let c = self.db.reader()?;
        let mut s = c
            .prepare(
                "SELECT CAST(substr(f.rel_path, 1, 32) AS TEXT) FROM version v JOIN file f ON f.id = v.file_id \
                 WHERE v.item_id = ?1 LIMIT 1",
            )
            .map_err(sql)?;
        let id = |&item: &i64| {
            let id: String = s.query_row([item], |r| r.get(0)).map_err(sql)?;
            let id = StoreId::parse(&id);
            let id = id.ok_or_else(|| Error::new(Kind::Missing, "an item of the view has no file"));
            Ok((id?, item))
        };
        items.iter().map(id).collect()
    }

    /// The entries of the grid, without the items that an unlock for good moved. A burst whose cover moved shows another
    /// frame that is still locked.
    pub fn entries(&self) -> Result<Vec<Entry>, Error> {
        let c = self.db.reader()?;
        let gone = self.gone();
        let mut out = grid::entries(&c)?;
        if gone.is_empty() {
            return Ok(out);
        }
        let mut frames = c
            .prepare(
                "SELECT f.id FROM item i JOIN item f ON f.burst_id = i.burst_id WHERE i.id = ?1 \
                 ORDER BY f.burst_frame, f.id",
            )
            .map_err(sql)?;
        let mut bad = None;
        out.retain_mut(|e| {
            if !gone.contains(&e.id) {
                return true;
            }
            let all = frames.query_map([e.id], |r| r.get(0));
            match all.and_then(Iterator::collect::<Result<Vec<i64>, _>>) {
                Ok(all) => match all.into_iter().find(|id| !gone.contains(id)) {
                    Some(id) => {
                        e.id = id;
                        true
                    }
                    None => false,
                },
                Err(e) => {
                    bad = Some(sql(e));
                    false
                }
            }
        });
        bad.map_or(Ok(out), Err)
    }

    fn read<W: PrivateSink>(
        &self,
        f: &FileRef,
        sink: impl FnOnce(u64) -> std::io::Result<W>,
        part: impl FnOnce(&Item) -> Option<(Part, Digest)>,
    ) -> Result<W, Error> {
        let open = self.opened()?;
        let id = f.rel_path.iter().next().and_then(|n| n.to_str());
        let found = id.and_then(StoreId::parse).and_then(|id| {
            let (part, want) = part(open.items.get(&id)?)?;
            Some((Blob { id, part }, want))
        });
        let Some((blob, want)) = found else {
            return err(Kind::Missing, "the locked view does not have this file");
        };
        if want.size > FILE_MAX {
            return err(
                Kind::TooLarge,
                "The locked view cannot show a file of more than 1 GiB. Unlock the item for good to see it.",
            );
        }
        let memory = || {
            Error::new(
                Kind::Memory,
                "The computer has not enough free memory to show this file. Close other programs. Then try again.",
            )
        };
        if want.size > free()? / 2 {
            return Err(memory());
        }
        let sink = sink(want.size).map_err(|_| memory())?;
        open.vault
            .read(&open.key, blob, &want, sink, &self.stop)
            // Only the sink writes.
            .map_err(|e| if e.kind == Kind::Full { memory() } else { e })
    }

    /// Closes the view. The caller first dropped its pictures and its descriptors. The order: each query and each read
    /// gets a stop, `kill` ends the helpers of the view, the database goes, and then the key. The crate `age` overwrites
    /// the key.
    ///
    /// `false`: a query or a read did not end in time, for example on a disk that gives no answer. It keeps its part
    /// of the memory and the key until it ends. No new work can start. The caller shows an empty page at once and keeps
    /// the process protected. It opens no file dialog, and it ends the process when [`View::ended`] stays false.
    pub fn close(&self, kill: impl FnOnce()) -> bool {
        self.stop.store(true, Ordering::Relaxed);
        kill();
        let db = self.db.close_memory(CLOSE_WAIT);
        let open = self
            .open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(o) = open {
            *self.left.lock().unwrap_or_else(PoisonError::into_inner) = Arc::downgrade(&o);
            db::alone(&o, CLOSE_WAIT);
        }
        db && self.ended()
    }

    /// True after a close, when no work of the view has a part of the key or of the database.
    pub fn ended(&self) -> bool {
        let open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let left = self.left.lock().unwrap_or_else(PoisonError::into_inner);
        open.is_none() && left.strong_count() == 0 && self.db.close_memory(Duration::ZERO)
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.close(|| ());
    }
}

impl std::fmt::Debug for View {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("View")
    }
}

impl Open {
    /// Writes the rows of each item of the picture lock to `c`, up to `limits`.
    fn fill(
        &mut self,
        c: &mut Connection,
        limits: &Limits,
        stop: &AtomicBool,
        found: &mut Found,
    ) -> Result<(), Error> {
        c.pragma_update(None, "max_page_count", limits.pages)
            .map_err(sql)?;
        rows::add_indexes(c)?;
        let mut total = 0;
        // The items of one step, after its commit.
        let mut done = Vec::new();
        let mut bursts: HashMap<StoreId, Vec<(i64, bool)>> = HashMap::new();
        let mut seeds = Vec::new();
        for ids in self.vault.ids()?.chunks(STEP) {
            let now = free()?;
            if now < limits.free {
                if found.items == 0 {
                    return err(
                        Kind::Memory,
                        "The computer has not enough free memory to open the locked pictures. Close other programs. Then \
                         try again.",
                    );
                }
                found.complete = false;
                break;
            }
            let cpus = std::thread::available_parallelism().map_or(1, usize::from);
            let threads = usize::try_from(now / 2 / PARSE_MEMORY).unwrap_or(usize::MAX);
            let metas = run_all(ids, threads.min(cpus).clamp(1, 4), stop, |id| {
                let r = self.vault.read_meta_len(&self.key, *id, stop);
                r.map_err(|e| {
                    let ours = e.kind == Kind::Damaged && self.vault.owns(&self.key, *id);
                    (e, ours)
                })
            })?;
            let tx = c.transaction().map_err(sql)?;
            done.clear();
            let mut full = false;
            for (id, meta) in ids.iter().zip(metas) {
                check_cancel(stop)?;
                let (meta, len) = match meta {
                    Ok(m) => m,
                    // Each other picture lock, or a damaged header: nothing tells the two cases apart.
                    Err((e, false))
                        if matches!(e.kind, Kind::NotOurs | Kind::Damaged | Kind::Missing) =>
                    {
                        continue;
                    }
                    Err((e, _)) if e.kind == Kind::Cancelled => return Err(e),
                    Err(_) => {
                        found.bad += 1;
                        continue;
                    }
                };
                // The map of the files counts too.
                total += (len + size_of::<Item>() + size_of_val(&*meta.files)) as u64;
                if total > limits.meta {
                    found.complete = false;
                    break;
                }
                let homes = homes(*id, &meta);
                // The index of the words writes its data at a savepoint and at its release.
                let one = || {
                    tx.execute_batch("SAVEPOINT item").map_err(sql)?;
                    let item = rows::restore(&tx, &meta, &homes, 0)?.0;
                    tx.execute_batch("RELEASE item").map_err(sql)?;
                    Ok::<_, Error>(item)
                };
                let item = match one() {
                    Ok(item) => item,
                    Err(e) => {
                        check_cancel(stop)?;
                        if e.kind == Kind::Full {
                            full = true;
                            break;
                        }
                        tx.execute_batch("ROLLBACK TO item; RELEASE item")
                            .map_err(sql)?;
                        found.bad += 1;
                        continue;
                    }
                };
                let files = homes.iter().map(|h| Digest {
                    size: h.size,
                    sha256: h.sha256,
                });
                let one = Item {
                    thumb: meta.thumb.as_ref().and_then(|t| t.digest()),
                    files: files.collect(),
                };
                done.push((*id, item, meta.burst().map(|b| (b, meta.is_cover())), one));
            }
            // A full database can have ended the transaction. Then this step goes, and the steps before it stay.
            if !full {
                match tx.commit().map_err(sql) {
                    Err(e) if e.kind == Kind::Full => full = true,
                    r => r?,
                }
            }
            if full {
                found.complete = false;
                break;
            }
            for (id, item, burst, one) in done.drain(..) {
                found.items += 1;
                seeds.push(item);
                if let Some((b, cover)) = burst {
                    bursts.entry(b).or_default().push((item, cover));
                }
                self.items.insert(id, one);
            }
            if !found.complete {
                break;
            }
        }
        let sets = group(c, bursts, seeds);
        check_cancel(stop)?;
        match sets {
            // Without the sets, the view shows each frame.
            Err(_) if !found.complete => Ok(()),
            r => r,
        }
    }
}

const SLOT_GONE: &str = "The file of this lock is gone, or another program changed it. Your password possibly does not open \
    the lock again.";
const SAVE_ALL: &str = "Do not close the view. Unlock the pictures for good first.";
const SAVE_PART: &str = "The view shows only a part of the lock, and an unlock does not save the other pictures. Unlock these \
    pictures for good. Then set a new password when the library has room for one more file of a lock. Close the view only \
    after that. Keep the recovery key.";

/// VLT-025: [`Kind::TooLarge`] when one of the files with these sizes has more than [`FILE_MAX`].
pub fn check_copies(sizes: &[u64]) -> Result<(), Error> {
    match sizes.iter().any(|s| *s > FILE_MAX) {
        true => err(Kind::TooLarge, "a file has more than 1 GiB"),
        false => Ok(()),
    }
}

/// The free memory. Without it, the view has no limit, so it does not open.
pub fn free() -> Result<u64, Error> {
    free_now().ok_or_else(|| {
        Error::new(
            Kind::Io,
            "vernicia cannot read the free memory of the computer from /proc/meminfo. Thus it cannot show locked pictures.",
        )
    })
}

/// LIB-046: the sets of the frames of each burst.
fn group(
    c: &mut Connection,
    bursts: HashMap<StoreId, Vec<(i64, bool)>>,
    seeds: Vec<i64>,
) -> Result<(), Error> {
    let tx = c.transaction().map_err(sql)?;
    sets(&tx, &bursts.into_values().collect::<Vec<_>>())?;
    tx.commit().map_err(sql)?;
    import::group_bursts(c, seeds)
        .map(drop)
        .map_err(|e| Error::new(Kind::Io, e.text))
}

/// The files of the item with their paths in the view.
fn homes(id: StoreId, meta: &Meta) -> Vec<Home> {
    let dir = PathBuf::from(id.to_string());
    let home = |f: &super::meta::FileEntry| {
        let old = f.path().expect("the metadata is checked");
        let d = f.digest().expect("the metadata is checked");
        Home {
            new: dir.join(Path::new(&old)),
            old,
            mtime_ns: f.mtime,
            size: d.size,
            sha256: d.sha256,
        }
    };
    meta.files.iter().map(home).collect()
}
