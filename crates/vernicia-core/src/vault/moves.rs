//! The lock of items into an open picture lock, the unlock for good, and the recovery of their journal `vault_op`
//! (VLT-001 to VLT-004; ARCHITECTURE.md, section 3.12).
//!
//! Both work on one item after the other. For one item, [`Work`] holds the lock of `.vernicia/tmp` and the lock of the
//! trash. Thus no import, trash, restore, lock, unlock or recovery runs at the same time, also not in another process.
//!
//! The rule above all steps: no step deletes a plain file or a store file that can be the last complete copy. In doubt,
//! both stay, and a [`Note`] names the file. Only [`plain`] deletes one of them, and only with a proof value.
//!
//! After an error, the same code as after a kill puts the item right: [`Work::recover_op`]. An error text and a note name
//! a file for the user. The log gets only counts and store ids.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};
use rustix::fs::{AtFlags, Mode, Timespec, Timestamps};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;

use super::journal::{self, Op, OpFile, part_text};
use super::meta::{FILES_MAX, FileEntry, Meta, ThumbEntry};
use super::plain::{self, Complete, Copied, Now, Plain, Seen, at, in_file, name};
use super::rows::{self, Home, Rows, sql};
use super::slots::{self, LOCK_WAIT, Opened};
use super::{
    Blob, Digest, Error, Key, Kind, Part, Pending, SHOWN, StoreId, Stored, Vault, err, hex, random,
    std_io,
};
use crate::changed::{self, ForLock};
use crate::db::{self, Db};
use crate::grid::FileRef;
use crate::import::{
    self, Media, db_rel, file_id, open_dirs, open_dotv, open_file, place_file, split,
};
use crate::log::{Level, log};
use crate::pinned;
use crate::pool::Class;
use crate::thumbs::{self, Source, Thumbs};

/// The start of the name of a plain temp file in `.vernicia/tmp`.
const TEMP: &str = crate::import::VAULT_TEMP;

/// How many times a lock of an item starts when another program changes a file during it.
const TRIES: usize = 3;

/// The two ways to stop a lock or an unlock for good.
#[derive(Debug, Clone, Default)]
pub struct Stop {
    /// The owner cancels: the work ends after the current entry of the grid, never inside a burst.
    pub after_entry: Arc<AtomicBool>,
    /// For a suspend: the item stops at once while nothing is deleted. Else its last short steps end first.
    pub now: Arc<AtomicBool>,
}

/// A text for the user about a file or an item that did not move as planned. It can have the path of a file, so a log of
/// it does not have the text.
#[derive(Clone, PartialEq, Eq)]
pub struct Note(pub String);

impl fmt::Debug for Note {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Note")
    }
}

/// An error for the user. The text can have the path of a file, so a log of the error has only its kind.
#[derive(Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: Kind,
    pub text: String,
}

impl From<Error> for Failure {
    fn from(e: Error) -> Self {
        Self {
            kind: e.kind,
            text: e.text,
        }
    }
}

impl From<crate::db::Error> for Failure {
    fn from(e: crate::db::Error) -> Self {
        Error::from(e).into()
    }
}

impl fmt::Debug for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.kind)
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.kind)
    }
}

impl std::error::Error for Failure {}

/// The result of a lock (`From` is the item id, `To` the store id) or of an unlock for good. In the result of
/// `View::unlock`, `From` is the item id of the view.
#[derive(Debug)]
pub struct Moved<From, To> {
    pub done: Vec<(From, To)>,
    /// The items that did not move, each with the reason.
    pub failed: Vec<(From, Failure)>,
    pub notes: Vec<Note>,
    /// The reason when the work stopped before the last item, for example a full disk or a slot file that is gone. The
    /// items that remain did not move.
    pub stopped: Option<Failure>,
}

impl<F, T> Default for Moved<F, T> {
    fn default() -> Self {
        Self {
            done: Vec::new(),
            failed: Vec::new(),
            notes: Vec::new(),
            stopped: None,
        }
    }
}

/// An error that the next item would get too.
fn stops_all(e: &Error) -> bool {
    matches!(
        e.kind,
        Kind::Full
            | Kind::Memory
            | Kind::Cancelled
            | Kind::Busy
            | Kind::NoLock
            | Kind::SlotGone
            | Kind::Waits
            | Kind::Version
    )
}

/// The locks and the open folders for the work on one item.
struct Work<'a> {
    db: &'a Db,
    thumbs: &'a Thumbs,
    lib: OwnedFd,
    dotv: OwnedFd,
    tmp: OwnedFd,
    vault: Option<Vault>,
    /// True ends the recovery between two steps and in the read of a file.
    stop: &'a AtomicBool,
    notes: Vec<Note>,
    /// The rows that end with all files as they are. They go at the end of the recovery: after a stop, the next one gives
    /// their notes again.
    kept: Vec<i64>,
    /// The folders that an unlock made, the highest one first.
    new_dirs: Vec<PathBuf>,
    _locks: Vec<OwnedFd>,
}

/// Runs `f` in one transaction on the writer thread.
pub(super) fn write<R: Send + 'static>(
    db: &Db,
    f: impl FnOnce(&Transaction<'_>) -> Result<R, Error> + Send + 'static,
) -> Result<R, Error> {
    db.writer()
        .call(move |c| {
            let tx = c
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql)?;
            let r = f(&tx)?;
            tx.commit().map_err(sql)?;
            Ok(r)
        })
        .recv()
        .map_err(|_| Error::new(Kind::Io, "the database writer job failed"))?
        .inspect(|_| {
            #[cfg(test)]
            tests::trace_commit();
        })
}

/// VLT-001, VLT-003: moves the items `ids` into the picture lock `opened`. An item of a burst takes the whole burst with
/// it. A file that another program changed is locked as it is now, and `media` reads its new values. It is the caller of the
/// clean of the backups who reads `vault_clean` after this. Run it on a worker thread.
pub fn lock(
    db: &Db,
    thumbs: &Thumbs,
    media: &dyn Media,
    opened: &Opened,
    ids: &[i64],
    stop: &Stop,
) -> Moved<i64, StoreId> {
    let mut out = Moved::default();
    let entries = match entries(db, ids) {
        Ok(e) => e,
        Err(e) => {
            out.stopped = Some(e.into());
            return out;
        }
    };
    for (burst, frames) in entries {
        if stop.after_entry.load(Ordering::Relaxed) {
            out.stopped = Some(Error::new(Kind::Cancelled, "cancelled").into());
            break;
        }
        for item in frames {
            let mut notes = Vec::new();
            let r = Work::begin(db, thumbs).and_then(|mut w| {
                let r = w.lock_item(media, opened, item, burst, &stop.now);
                notes = std::mem::take(&mut w.notes);
                r
            });
            out.notes.append(&mut notes);
            match r {
                Ok(id) => out.done.push((item, id)),
                Err(e) if stops_all(&e) => {
                    out.stopped = Some(e.into());
                    break;
                }
                Err(e) => out.failed.push((item, e.into())),
            }
        }
        if out.stopped.is_some() {
            break;
        }
    }
    clear_old_places(db);
    if !out.done.is_empty() {
        out.notes.extend(old_text(db));
    }
    with_staying(db, &mut out.notes);
    report("lock", out.done.len(), out.failed.len(), &out.stopped);
    out
}

/// VLT-002: writes zeros over the old places in the tree of `item_geo`, one time after the last item: the tree of a large
/// library has 20 MB. A row in `vault_clean` says that a place can be left. Thus the recovery does it after a kill, and
/// the clean of the backups does it in the transaction that deletes the rows.
fn clear_old_places(db: &Db) {
    let work = || {
        let open: bool = db
            .reader()?
            .query_row("SELECT EXISTS (SELECT 1 FROM vault_clean)", [], |r| {
                r.get(0)
            })
            .map_err(sql)?;
        if open {
            write(db, |tx| rows::clear_places(tx))?;
        }
        Ok::<_, Error>(open)
    };
    match work() {
        // The old pages are in the `-wal`.
        Ok(true) => empty_wal(db),
        Ok(false) => {}
        Err(e) => log(
            Level::Warn,
            "vault",
            &format!(
                "the old places in the database stay until the next start: {:?}",
                e.kind
            ),
        ),
    }
}

/// A file that another program changed while vernicia moved its picture. It is still readable in the library folder.
pub struct Stay {
    id: i64,
    rel: Vec<u8>,
    pub note: Note,
}

/// The most messages of [`staying`]: a crafted database can have any count. The others come after these.
const STAY_MAX: i64 = 1000;

/// VLT-003: each changed file whose message no user saw yet. Call [`told`] when the user closes them.
pub fn staying(db: &Db) -> Result<Vec<Stay>, Failure> {
    let c = db.reader().map_err(Error::from)?;
    let mut s = c
        .prepare("SELECT id, rel_path FROM vault_stay ORDER BY id LIMIT ?1")
        .map_err(sql)?;
    let all = s
        .query_map([STAY_MAX], |r| {
            let rel: Vec<u8> = r.get(1)?;
            let note = Note(format!(
                "{}: another program changed or moved this file during the lock or the unlock, so vernicia did not delete it. \
                 It is not encrypted, and it is still readable. The locked picture has the file as it was before.",
                name(Path::new(OsStr::from_bytes(&rel)))
            ));
            Ok(Stay {
                id: r.get(0)?,
                rel,
                note,
            })
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    Ok(all)
}

/// The user saw the messages of `all`: their rows go. Run it on a worker thread.
pub fn told(db: &Db, all: Vec<Stay>) -> Result<(), Failure> {
    if all.is_empty() {
        return Ok(());
    }
    write(db, move |tx| {
        for s in &all {
            // Another process can have deleted the row, and then the id can have another file.
            tx.execute(
                "DELETE FROM vault_stay WHERE id = ?1 AND rel_path = ?2",
                params![s.id, s.rel],
            )
            .map_err(sql)?;
        }
        Ok(())
    })?;
    empty_wal(db);
    Ok(())
}

/// Puts the messages of [`staying`] before `notes`: a report cuts its end.
fn with_staying(db: &Db, notes: &mut Vec<Note>) {
    match staying(db) {
        Ok(all) => drop(notes.splice(0..0, all.into_iter().map(|s| s.note))),
        Err(e) => log(
            Level::Warn,
            "vault",
            &format!("the messages about changed files wait: {:?}", e.kind),
        ),
    }
}

/// The backups still have the rows of the pictures that a lock moved now, until [`super::clean::clean_backups`] ends.
fn old_text(db: &Db) -> Option<Note> {
    let dotv = open_dotv(library(db).ok()?.as_fd(), db).ok()?;
    match super::clean::count(&dotv) {
        0 => None,
        n => Some(Note(format!(
            "Files with old copies of the database: {n}. They can still have the names, dates and places of these \
             pictures. vernicia deletes this data in the background now. This can take some minutes."
        ))),
    }
}

/// VLT-004: moves the items `ids` out of the picture lock `key` for good. The frames of a burst that this call moves are
/// a burst again at its end. Run it on a worker thread.
pub fn unlock(
    db: &Db,
    thumbs: &Thumbs,
    key: &Key,
    ids: &[StoreId],
    stop: &Stop,
) -> Moved<StoreId, i64> {
    let mut out = Moved::default();
    // The frames of each burst, and which one was the cover.
    let mut bursts: BTreeMap<StoreId, Vec<(i64, bool)>> = BTreeMap::new();
    for &id in ids {
        if stop.after_entry.load(Ordering::Relaxed) {
            out.stopped = Some(Error::new(Kind::Cancelled, "cancelled").into());
            break;
        }
        let mut notes = Vec::new();
        let r = Work::begin(db, thumbs).and_then(|mut w| {
            let r = w.unlock_item(key, id, &stop.now);
            notes = std::mem::take(&mut w.notes);
            r
        });
        out.notes.append(&mut notes);
        match r {
            Ok((item, burst)) => {
                if let Some((burst, cover)) = burst {
                    bursts.entry(burst).or_default().push((item, cover));
                }
                out.done.push((id, item));
            }
            Err(e) if stops_all(&e) => {
                out.stopped = Some(e.into());
                break;
            }
            Err(e) => out.failed.push((id, e.into())),
        }
    }
    if let Err(e) = group(db, bursts.into_values().collect()) {
        log(
            Level::Warn,
            "vault",
            &format!("the frames of a burst are not grouped: {:?}", e.kind),
        );
    }
    with_staying(db, &mut out.notes);
    report("unlock", out.done.len(), out.failed.len(), &out.stopped);
    out
}

fn report(what: &str, done: usize, failed: usize, stopped: &Option<Failure>) {
    let stopped = stopped.as_ref().map(|e| e.kind);
    log(
        Level::Info,
        "vault",
        &format!("{what}: {done} items moved, {failed} did not, stopped: {stopped:?}"),
    );
}

/// The recovery of the journal (section 3.12, *Recovery of `vault_op`*). It needs no password. Call it after the open of
/// the library. It also runs before each lock and unlock. While another process works with the library, it does nothing.
/// Gives the texts for the user. It reads each file that a row names, so a crafted library makes it long: true in `stop`
/// ends it before the next change of a file, with [`Kind::Cancelled`], and the row stays.
pub fn recover(db: &Db, thumbs: &Thumbs, stop: &AtomicBool) -> Result<Vec<Note>, Failure> {
    let lib = library(db)?;
    let dotv = open_dotv(lib.as_fd(), db)?;
    let has_row: bool = db
        .reader()
        .map_err(Error::from)?
        .query_row("SELECT EXISTS (SELECT 1 FROM vault_op)", [], |r| r.get(0))
        .map_err(sql)?;
    let mut notes = Vec::new();
    // A plain file of a stopped unlock can be there with no row and no store: each start names it.
    let temps = match super::open_dir(&dotv, import::TMP)? {
        Some(tmp) => !super::names(&tmp, |n| n.starts_with(TEMP))?.is_empty(),
        None => false,
    };
    if !has_row && !temps && super::open_dir(&dotv, super::DIR)?.is_none() {
        with_staying(db, &mut notes);
        return Ok(notes);
    }
    let r = Work::open(db, thumbs, Duration::ZERO).and_then(|mut w| {
        w.stop = stop;
        w.begun()
    });
    clear_old_places(db);
    match r {
        Ok(w) => notes = w.notes,
        Err(e) if e.kind == Kind::Busy => {}
        Err(e) => return Err(e.into()),
    }
    with_staying(db, &mut notes);
    Ok(notes)
}

/// The way out when the recovery can never end a row, for example on a damaged disk or with a damaged store. It runs the
/// recovery one more time, and then it forgets each lock and unlock that still waits. For these, it deletes no file and
/// no row of an item. Each note names the files that stay: they can be in the library and in a picture lock. Only the
/// owner starts it.
pub fn keep_both(db: &Db, thumbs: &Thumbs) -> Result<Vec<Note>, Failure> {
    let mut w = Work::open(db, thumbs, LOCK_WAIT)?;
    // Without an open store, no check of the recovery can run.
    match w.open_store() {
        Ok(()) if w.recover().is_ok() => {
            clear_old_places(db);
            with_staying(db, &mut w.notes);
            return Ok(w.notes);
        }
        Ok(()) => {}
        Err(_) => w.name_temps()?,
    }
    for (id, op) in journal::read(&*db.reader().map_err(Error::from)?)? {
        match op {
            // The recovery above has a note about it.
            _ if w.kept.contains(&id) => {}
            Some(op) => {
                let all: Vec<_> = op.files.iter().map(|f| f.rel.clone()).collect();
                w.keep(
                    &op,
                    &all,
                    "vernicia forgot a lock or an unlock that did not end.",
                )?;
            }
            None => w.end(id)?,
        }
    }
    w.end_kept()?;
    with_staying(db, &mut w.notes);
    Ok(w.notes)
}

/// The rows of an item are gone. A reader can still hold the old pages in the `-wal`: the next lock and the next open try
/// again.
fn empty_wal(db: &Db) {
    if !matches!(db.empty_wal(), Ok(true)) {
        log(
            Level::Warn,
            "vault",
            "the -wal of the database is not empty: the next lock or the next open tries again",
        );
    }
}

fn library(db: &Db) -> Result<OwnedFd, Error> {
    db.library_fd()
        .map_err(|e| Error::new(std_io(&e).kind, format!("the library folder: {e}")))
}

/// The entries of the grid for `ids`: the frames of a burst are one entry, with a random value for it. The cover goes
/// last: while other frames are there, each one has the mark of a frame, so its rows tell which one was the cover.
#[allow(clippy::type_complexity)]
pub(super) fn entries(db: &Db, ids: &[i64]) -> Result<Vec<(Option<StoreId>, Vec<i64>)>, Error> {
    let c = db.reader()?;
    let mut seen: BTreeSet<i64> = BTreeSet::new();
    let mut out = Vec::new();
    for &id in ids {
        if seen.contains(&id) {
            continue;
        }
        let mut s = c
            .prepare_cached(
                "SELECT f.id FROM item i JOIN item f ON f.burst_id = i.burst_id \
                 WHERE i.id = ?1 AND i.trashed_at IS NULL AND f.trashed_at IS NULL \
                 ORDER BY f.burst_frame DESC, f.id LIMIT 1000",
            )
            .map_err(sql)?;
        let frames: Vec<i64> = s
            .query_map([id], |r| r.get(0))
            .map_err(sql)?
            .collect::<Result<_, _>>()
            .map_err(sql)?;
        let entry = if frames.contains(&id) {
            (Some(StoreId::random()?), frames)
        } else {
            (None, vec![id])
        };
        seen.extend(&entry.1);
        out.push(entry);
    }
    Ok(out)
}

/// Makes a set of the frames of each burst. A frame has its item id, and true for the cover.
pub(super) fn sets(tx: &Transaction<'_>, bursts: &[Vec<(i64, bool)>]) -> Result<(), Error> {
    for frames in bursts.iter().filter(|b| b.len() > 1) {
        let cover = frames.iter().find(|f| f.1).unwrap_or(&frames[0]).0;
        tx.execute("INSERT INTO burst (cover_id) VALUES (?1)", [cover])
            .map_err(sql)?;
        let set = tx.last_insert_rowid();
        for (item, _) in frames {
            tx.execute(
                "UPDATE item SET burst_id = ?2 WHERE id = ?1",
                params![item, set],
            )
            .map_err(sql)?;
        }
    }
    Ok(())
}

/// LIB-046: makes a set of the frames of each burst again.
fn group(db: &Db, bursts: Vec<Vec<(i64, bool)>>) -> Result<(), Error> {
    if bursts.is_empty() {
        return Ok(());
    }
    let seeds = bursts.iter().flatten().map(|f| f.0).collect();
    write(db, move |tx| sets(tx, &bursts))?;
    // The frames of an earlier call, by the rules of the import.
    db.writer()
        .call(move |c| import::group_bursts(c, seeds))
        .recv()
        .map_err(|_| Error::new(Kind::Io, "the database writer job failed"))?
        .map(drop)
        .map_err(|e| Error::new(Kind::Io, e.text))
}

/// A file of the item that the lock read.
struct Source1 {
    rel: PathBuf,
    file: File,
    seen: Seen,
    /// The size and the hash in the database, for the file of a version.
    want: Option<Digest>,
}

impl<'a> Work<'a> {
    /// Takes the locks, and then runs the recovery.
    fn begin(db: &'a Db, thumbs: &'a Thumbs) -> Result<Self, Error> {
        Self::open(db, thumbs, LOCK_WAIT)?.begun()
    }

    fn begun(mut self) -> Result<Self, Error> {
        self.open_store()?;
        self.recover()?;
        Ok(self)
    }

    /// Takes the locks. The store is not open yet.
    fn open(db: &'a Db, thumbs: &'a Thumbs, wait: Duration) -> Result<Self, Error> {
        if db.long_paths() {
            return err(
                Kind::Refused,
                "The library database has a file path longer than 4096 bytes: vernicia does not lock pictures in this \
                 library.",
            );
        }
        let lib = library(db)?;
        let dotv = open_dotv(lib.as_fd(), db)?;
        let tmp = pinned::private_dir(&dotv, import::TMP, Path::new(SHOWN))?;
        // An import holds this lock shared until its end.
        let import = db::dir_lock(&tmp, wait).map_err(|e| match slots::lock_error(e) {
            e if e.kind == Kind::Busy => Error::new(
                Kind::Busy,
                "An import runs now, or another vernicia window works with the library. Try again after it.",
            ),
            e => e,
        })?;
        let mut locks = slots::take_locks(&dotv, false, wait)?;
        locks.push(import);
        Ok(Self {
            db,
            thumbs,
            lib,
            tmp,
            vault: None,
            stop: &super::NEVER,
            dotv,
            notes: Vec::new(),
            kept: Vec::new(),
            new_dirs: Vec::new(),
            _locks: locks,
        })
    }

    fn open_store(&mut self) -> Result<(), Error> {
        self.vault = Vault::open(self.dotv.as_fd())?;
        Ok(())
    }

    /// Names the plain temp files. Without a store that opens, they can be the last readable copies, so they stay.
    fn name_temps(&mut self) -> Result<(), Error> {
        let temps = super::names(&self.tmp, |n| n.starts_with(TEMP))?;
        if !temps.is_empty() {
            self.note(format!(
                "The folder of the locked pictures does not open. These files in .vernicia/tmp can be the last readable copies of \
                 a locked picture, and they are not encrypted: {}. Copy them to a safe folder. vernicia deletes them when \
                 the folder opens again.",
                temps.join(", ")
            ));
        }
        Ok(())
    }

    fn vault(&self) -> Result<&Vault, Error> {
        self.vault
            .as_ref()
            .ok_or_else(|| Error::new(Kind::Missing, "the folder of the locked pictures is gone"))
    }

    fn note(&mut self, text: impl Into<String>) {
        // A new try of a lock can give the same note.
        let note = Note(text.into());
        if !self.notes.contains(&note) {
            self.notes.push(note);
        }
    }

    // The lock.

    fn lock_item(
        &mut self,
        media: &dyn Media,
        opened: &Opened,
        item: i64,
        burst: Option<StoreId>,
        stop: &Arc<AtomicBool>,
    ) -> Result<StoreId, Error> {
        self.has_slot(opened)?;
        slots::prepare_library(self.db, self.thumbs, stop)?;
        let (mut n, mut unread) = (1, Vec::new());
        let r = loop {
            // A file can have other bytes with the size and the time of its row. Only a try that failed tells it.
            let r = (self.refresh(media, item, n > 1, &mut unread, stop))
                .and_then(|()| self.try_lock(opened, item, burst, stop));
            match r {
                Err(e) if e.kind == Kind::Changed && n < TRIES => n += 1,
                r => break r,
            }
        };
        if r.is_err() {
            for (old, new) in unread.into_iter().rev() {
                if import::unread(self.db, item, old, new).is_err() {
                    let text = "a changed file that no helper read keeps its new values";
                    log(Level::Warn, "vault", text);
                }
            }
        }
        r
    }

    /// VLT-003: an error when another program can still write to the file `rel` ([`import::is_written`]). A file that does not open gives no
    /// error here: the other checks find it.
    fn closed(&self, rel: &Path) -> Result<(), Error> {
        let Ok((f, _)) = open_file(self.lib.as_fd(), rel, None) else {
            return Ok(());
        };
        if import::is_written(&f).map_err(|e| at(rel, e))? {
            return Err(Error::new(
                Kind::Changed,
                format!(
                    "{}: another program writes this file now, or it wrote it some seconds ago. Wait until it is ready. Then \
                     lock the picture again.",
                    name(rel)
                ),
            ));
        }
        Ok(())
    }

    /// VLT-001: takes each file of `item` that another program changed into its row ([`changed::take`]). The thumbnail and the
    /// stored preview of the old bytes go. After a kill between the two, [`Self::purge`] finds the old hash.
    fn refresh(
        &self,
        media: &dyn Media,
        item: i64,
        read: bool,
        unread: &mut Vec<(FileRef, FileRef)>,
        stop: &AtomicBool,
    ) -> Result<(), Error> {
        let files = rows::version_files(&*self.db.reader()?, item)?;
        for f in files {
            super::check_cancel(stop)?;
            self.closed(&f.rel_path)?;
            let how = Some(ForLock {
                read,
                unread: &mut *unread,
            });
            let new = changed::take(self.db, self.lib.as_fd(), media, item, &f, how, stop)?;
            failpoint!("vault-lock-refreshed");
            if let Some(old) = new.and_then(|n| n.gone) {
                self.purge_hashes(&[old])?;
            }
        }
        #[cfg(test)]
        tests::during("refreshed");
        Ok(())
    }

    fn try_lock(
        &mut self,
        opened: &Opened,
        item: i64,
        burst: Option<StoreId>,
        stop: &Arc<AtomicBool>,
    ) -> Result<StoreId, Error> {
        // Before the journal row: an item that cannot move changes nothing.
        let sources = self.sources(item)?;
        let id = StoreId::random()?;
        let op = write(self.db, move |tx| {
            tx.execute(
                "INSERT INTO vault_op (direction, item_id, store_id, step) VALUES ('lock', ?1, ?2, 'planned')",
                params![item, &id.0[..]],
            )
            .map_err(sql)?;
            Ok(tx.last_insert_rowid())
        })?;
        failpoint!("vault-lock-planned");
        match self.lock_files(opened, op, item, id, burst, sources, stop) {
            Ok(()) => Ok(id),
            Err(e) => {
                let e = self.undo(op, e);
                let c = self.db.reader()?;
                // The recovery ended the lock when the delete had started.
                let stays = c
                    .query_row("SELECT 1 FROM item WHERE id = ?1", [item], |_| Ok(()))
                    .optional()
                    .map_err(sql)?;
                if stays.is_some() { Err(e) } else { Ok(id) }
            }
        }
    }

    /// The recovery of the journal row `op` after the error `e`. Gives the error for the user.
    fn undo(&mut self, op: i64, e: Error) -> Error {
        // A stopped encryption leaves no temp file: its value deletes it. The same is true for a plain temp file.
        match self.recover_ops(Some(op)) {
            Ok(()) => e,
            // It tells where the picture is and what the user can do.
            Err(r) => r,
        }
    }

    fn has_slot(&self, opened: &Opened) -> Result<(), Error> {
        if self.vault()?.has_slot(opened) {
            return Ok(());
        }
        err(
            Kind::SlotGone,
            "The file of this lock is gone, or another program changed it. No more pictures are locked. Enter the \
             password again.",
        )
    }

    /// An unlock gives a file from `.vernicia/tmp` its name. This works only on the same mount.
    fn is_same_mount(&self, dir: &OwnedFd) -> Result<bool, Error> {
        Ok(plain::mount(dir)? == plain::mount(&self.tmp)?)
    }

    /// Opens each file of `item`: the file of each version, each sidecar, and the sidecars on the disk that no row names
    /// (IMP-017). It checks everything that can stop the lock and that needs no read of a file.
    fn sources(&mut self, item: i64) -> Result<Vec<Source1>, Error> {
        let c = self.db.reader()?;
        let refuse = |why: &str| err(Kind::Refused, why);
        let trashed: Option<bool> = c
            .query_row(
                "SELECT trashed_at IS NOT NULL FROM item WHERE id = ?1",
                [item],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql)?;
        match trashed {
            None => return refuse("The picture is not in the library now."),
            Some(true) => return refuse("A picture in the trash cannot be locked."),
            Some(false) => {}
        }
        let mut rels = crate::item::files(&c, item)?.map_err(|e| Error::new(Kind::Refused, e))?;
        // The recovery of the import finishes these rows at the next open.
        let waits: bool = c
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM import_op o WHERE o.step NOT IN ('recorded', 'source_deleted') \
                 AND (o.stack_item = ?1 OR o.file_op IN (SELECT p.id FROM import_op p WHERE p.final_path IN \
                 (SELECT f.rel_path FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1))))",
                [item],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if waits {
            return refuse("An import of this picture did not end. Start vernicia again.");
        }
        let versions = rows::version_files(&c, item)?;
        if versions.is_empty() {
            return refuse("The picture has no file.");
        }
        let own: Vec<_> = versions.iter().map(|v| v.rel_path.clone()).collect();
        let loose =
            import::loose_sidecars(&c, self.lib.as_fd(), &own).map_err(|(rel, e)| at(&rel, e))?;
        rels.extend(loose.ours);
        for rel in loose.unclear {
            self.note(format!(
                "{}: this sidecar stays in the library. It can belong to another picture.",
                name(&rel)
            ));
        }
        if rels.len() > FILES_MAX {
            return refuse("The picture has too many files.");
        }
        let mut out = Vec::new();
        for rel in rels {
            let dir = open_dirs(self.lib.as_fd(), split(&rel).0, false).map_err(|e| at(&rel, e))?;
            if !self.is_same_mount(&dir)? {
                return refuse(&format!(
                    "{}: this folder is on another drive or mount than the library folder. vernicia cannot lock a picture \
                     there.",
                    name(&rel)
                ));
            }
            if !plain::is_writable(self.lib.as_fd(), &rel)? {
                return refuse(&format!("{}: the folder is read-only.", name(&rel)));
            }
            let row = versions.iter().find(|v| v.rel_path == rel);
            let (file, st) = match row {
                Some(want) => {
                    let f = crate::item::open(self.lib.as_fd(), want)
                        .map_err(|e| Error::new(Kind::Changed, e.text))?;
                    let st = rustix::fs::fstat(&f).map_err(|e| at(&rel, e))?;
                    (f, st)
                }
                None => match open_file(self.lib.as_fd(), &rel, None) {
                    // Another program deleted the sidecar. The lock moves the other files.
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    r => r.map_err(|e| at(&rel, e))?,
                },
            };
            if st.st_nlink > 1 {
                self.note(format!(
                    "{}: this file has one more name on the disk (a hard link). The picture is still readable there after \
                     the lock.",
                    name(&rel)
                ));
            }
            out.push(Source1 {
                want: row.map(|f| Digest {
                    size: f.size,
                    sha256: f.sha256,
                }),
                rel,
                file,
                seen: Seen::of(st),
            });
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn lock_files(
        &mut self,
        opened: &Opened,
        op: i64,
        item: i64,
        id: StoreId,
        burst: Option<StoreId>,
        sources: Vec<Source1>,
        stop: &Arc<AtomicBool>,
    ) -> Result<(), Error> {
        let key = &opened.key;
        let vault = self.vault()?;
        // Steps 2 and 3: the encrypted files in `tmp/` of the store.
        let mut pending: Vec<Pending> = Vec::new();
        let mut plains = Vec::new();
        for (n, s) in (0..).zip(sources) {
            let part = Part::File(n);
            let p = vault
                .encrypt(key, Blob { id, part }, &s.file, stop)
                .map_err(|e| in_file(&s.rel, e))?;
            let digest = p.stored().plain;
            let now = rustix::fs::fstat(&s.file).map_err(|e| at(&s.rel, e))?;
            if s.want.is_some_and(|w| w != digest) || !s.seen.same(&now) {
                return Err(Error::new(
                    Kind::Changed,
                    format!("{}: the file changed outside vernicia", name(&s.rel)),
                ));
            }
            plains.push(Plain {
                rel: s.rel,
                seen: s.seen,
                digest,
            });
            pending.push(p);
            failpoint!("vault-lock-encrypted");
        }
        let mut thumb = None;
        if let Some(jpeg) = self.thumbnail(item, stop)? {
            let part = Part::Thumb;
            let p = vault.encrypt(key, Blob { id, part }, &jpeg[..], stop)?;
            thumb = Some(ThumbEntry::new(&p.stored().plain));
            pending.push(p);
        }
        let rows = rows::read(&*self.db.reader()?, item)?;
        let entries = plains
            .iter()
            .map(|p| {
                let st = p.seen.stat();
                // st_mode is u16 on some targets.
                #[allow(clippy::useless_conversion)]
                let mode = u32::from(st.st_mode);
                FileEntry::new(&p.rel, &p.digest, pinned::mtime_ns(st), mode)
            })
            .collect();
        let schema = u32::try_from(db::latest()).expect("a small number");
        let meta = Meta::new(id, schema, burst, entries, thumb, rows.clone());
        let part = Part::Meta;
        let text = meta.to_toml(id)?;
        pending.push(vault.encrypt(key, Blob { id, part }, text.as_bytes(), stop)?);
        drop(text);
        failpoint!("vault-lock-all-encrypted");

        let files: Vec<_> = (0..)
            .zip(&plains)
            .map(|(n, p)| OpFile {
                n,
                rel: p.rel.clone(),
                plain: p.digest,
                cipher: None,
            })
            .collect();
        write(self.db, move |tx| journal::write(tx, op, &files, &[]))?;
        failpoint!("vault-lock-journal");
        let mut stored = Vec::new();
        for p in pending {
            super::check_cancel(stop)?;
            stored.push(vault.place(p)?);
            failpoint!("vault-lock-placed");
        }
        #[cfg(test)]
        tests::during("in the store");

        // Step 4: the read back. Each plain file gets its proof.
        let mut proofs = Vec::new();
        let mut store = Vec::new();
        let mut plains = plains.into_iter();
        for s in &stored {
            let seen = vault.checked(key, s, stop)?;
            store.push((s.blob, seen));
            if let Part::File(_) = s.blob.part {
                let p = plains.next().expect("one plain file for each store file");
                proofs.push(Copied::read_back(s, seen, p)?);
            }
        }
        if vault.read_meta(key, id, stop)? != meta {
            return err(Kind::Damaged, super::OTHER_BYTES);
        }
        failpoint!("vault-lock-read-back");
        #[cfg(test)]
        tests::during("read back");
        // Step 5.
        self.unchanged(&proofs)?;
        // Step 6: also the rows are still the ones of the metadata.
        self.verified(op, item, rows, &stored)?;
        failpoint!("vault-lock-verified");
        #[cfg(test)]
        tests::during("verified");

        // Step 7: right before the first delete. An error up to `deleting` leaves all plain files in place.
        self.purge(item)?;
        super::check_cancel(stop)?;
        // First: a slot file that goes after `has_slot` gives another value at the recovery.
        let slots = vault.slots_hash()?;
        self.has_slot(opened)?;
        vault.flush_slot(opened)?;
        super::sync_dir(&self.dotv)?;
        for (blob, seen) in &store {
            if !vault.has(*blob, seen)? {
                return err(
                    Kind::Damaged,
                    "a new file in the folder of the locked pictures is gone or changed",
                );
            }
        }
        self.unchanged(&proofs)?;
        // Only from here on can the recovery end the lock.
        write(self.db, move |tx| {
            tx.execute(
                "UPDATE vault_op SET step = 'deleting', slots_sha256 = ?2 WHERE id = ?1",
                params![op, &slots[..]],
            )
            .map(drop)
            .map_err(sql)
        })?;
        failpoint!("vault-lock-deleting");
        #[cfg(test)]
        tests::during("deleting");
        let mut changed = Vec::new();
        for p in &proofs {
            if !plain::delete_plain(self.lib.as_fd(), vault, p)? {
                changed.push(p.plain().rel.clone());
            }
        }
        if changed.len() == proofs.len() {
            // Nothing was deleted. The recovery decides from the disk.
            return Err(Error::new(
                Kind::Changed,
                format!(
                    "{}: another program changed or moved the file",
                    name(&changed[0])
                ),
            ));
        }
        failpoint!("vault-lock-deleted");
        self.finish_lock(op, item, &proofs[0].plain().rel, changed)
    }

    /// Step 5: no plain file changed since its read, and no program can still write to one.
    fn unchanged(&self, proofs: &[Copied]) -> Result<(), Error> {
        for p in proofs {
            if !plain::still(self.lib.as_fd(), p.plain())? {
                return Err(Error::new(
                    Kind::Changed,
                    format!(
                        "{}: another program changed or moved the file during the lock",
                        name(&p.plain().rel)
                    ),
                ));
            }
            self.closed(&p.plain().rel)?;
        }
        Ok(())
    }

    /// The journal row at `verified`, when the rows of the item are still `rows`.
    fn verified(&self, op: i64, item: i64, rows: Rows, stored: &[Stored]) -> Result<(), Error> {
        let ciphers: Vec<_> = stored.iter().map(|s| (s.blob.part, s.cipher)).collect();
        write(self.db, move |tx| {
            if rows::read(tx, item)? != rows {
                return err(
                    Kind::Changed,
                    "The data of the picture changed during the lock. Try again.",
                );
            }
            for (part, d) in ciphers {
                let row = params![op, part_text(part), d.size as i64, &d.sha256[..]];
                let q = match part {
                    Part::File(_) => {
                        "UPDATE vault_op_file SET store_size = ?3, store_sha256 = ?4 WHERE op_id = ?1 AND part = ?2"
                    }
                    Part::Meta | Part::Thumb => {
                        "INSERT INTO vault_op_file (op_id, part, store_size, store_sha256) VALUES (?1, ?2, ?3, ?4)"
                    }
                };
                if tx.execute(q, row).map_err(sql)? != 1 {
                    return err(Kind::Io, "the journal of the lock is not complete");
                }
            }
            tx.execute("UPDATE vault_op SET step = 'verified' WHERE id = ?1", [op])
                .map(drop)
                .map_err(sql)
        })
    }

    /// Steps 8 and 9: the thumbnails and the rows of the item go. Each plain file is gone, or it is another file now.
    /// `first` is a file of the item, for the text of an error. The files `stay` get their message.
    fn finish_lock(
        &self,
        op: i64,
        item: i64,
        first: &Path,
        stay: Vec<PathBuf>,
    ) -> Result<(), Error> {
        self.forget(op, item, stay).map_err(|e| {
            Error::new(
                Kind::Waits,
                format!(
                    "{}: this picture is locked, but vernicia cannot delete its thumbnail and its data from the library \
                     now ({}). Close other vernicia windows. Then open the library again: vernicia does the rest.",
                    name(first),
                    e.text
                ),
            )
        })
    }

    /// Deletes the thumbnails and the stored previews of the item in the cache, also the ones from before a change of another
    /// program.
    fn purge(&self, item: i64) -> Result<(), Error> {
        self.purge_hashes(&rows::hashes(&*self.db.reader()?, item)?)
    }

    fn purge_hashes(&self, hashes: &[[u8; 32]]) -> Result<(), Error> {
        let space = self.namespace()?;
        let keys = hashes.iter().map(|h| thumbs::library_key(&space, h));
        self.thumbs.purge(keys.collect()).map_err(|e| {
            let what = "vernicia cannot delete the thumbnails of the picture";
            slots::cache_error(what, ". Close other vernicia windows. Then try again.", &e)
        })
    }

    fn forget(&self, op: i64, item: i64, stay: Vec<PathBuf>) -> Result<(), Error> {
        // Again: a program can have made one since step 7.
        self.purge(item)?;
        failpoint!("vault-lock-thumbs");
        write(self.db, move |tx| rows::delete(tx, item, op, &stay))?;
        failpoint!("vault-lock-rows");
        empty_wal(self.db);
        failpoint!("vault-lock-end");
        Ok(())
    }

    fn namespace(&self) -> Result<[u8; 32], Error> {
        Ok(thumbs::namespace(
            self.db.library(),
            &slots::library_id(self.db)?,
        ))
    }

    /// The JPEG of the thumbnail of the current version, from the cache or from the helper. `None` when the helper gives
    /// none, and for a video, which has no reader for a picture: the item gets no thumbnail in the store. No request goes
    /// out for a video, so the cache keeps no failed mark for it.
    fn thumbnail(&self, item: i64, stop: &AtomicBool) -> Result<Option<Vec<u8>>, Error> {
        let details = crate::item::details(&*self.db.reader()?, item)?;
        let Some(file) = details.filter(|d| !d.video).and_then(|d| d.file) else {
            return Ok(None);
        };
        let key = thumbs::library_key(&self.namespace()?, &file.sha256);
        let root = self.lib.try_clone().map_err(|e| std_io(&e))?;
        let source = Source::Below {
            root: Arc::new(root),
            rel: file.rel_path,
            size: file.size,
            mtime_ns: file.mtime_ns,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = self
            .thumbs
            .request(key, source, Class::VisibleThumbnail, move |r| {
                let _ = tx.send(r);
            });
        loop {
            if let Err(e) = super::check_cancel(stop) {
                handle.cancel();
                return Err(e);
            }
            // The helper has its own deadline.
            match rx.recv_timeout(Duration::from_millis(100)) {
                Ok(r) => return Ok(r.ok().map(|t| t.jpeg.clone())),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            }
        }
    }

    // The unlock for good.

    #[allow(clippy::type_complexity)]
    fn unlock_item(
        &mut self,
        key: &Key,
        id: StoreId,
        stop: &AtomicBool,
    ) -> Result<(i64, Option<(StoreId, bool)>), Error> {
        // The recovery key opens the picture also when a slot file is damaged. Without the value, the recovery deletes no
        // library copy.
        let slots = self.vault()?.slots_hash().ok();
        self.new_dirs.clear();
        let op = write(self.db, move |tx| {
            tx.execute(
                "INSERT INTO vault_op (direction, store_id, step, slots_sha256) VALUES ('unlock', ?1, 'planned', ?2)",
                params![&id.0[..], slots.as_ref().map(|s| &s[..])],
            )
            .map_err(sql)?;
            Ok(tx.last_insert_rowid())
        })?;
        failpoint!("vault-unlock-planned");
        self.unlock_files(key, op, id, stop).map_err(|e| {
            let e = self.undo(op, e);
            // While the row waits, a folder that is not there would be an unknown state.
            if e.kind != Kind::Waits {
                self.remove_new_dirs();
            }
            e
        })
    }

    /// Removes the folders that this unlock made. One with a file stays.
    fn remove_new_dirs(&mut self) {
        // The deepest one first.
        for dir in std::mem::take(&mut self.new_dirs).into_iter().rev() {
            let (parent, last) = split(&dir);
            if let Ok(fd) = open_dirs(self.lib.as_fd(), parent, false) {
                let _ = rustix::fs::unlinkat(&fd, last, AtFlags::REMOVEDIR);
            }
        }
    }

    /// Makes the folder of `rel`, on the disk. It keeps the name of each new folder.
    fn make_dir(&mut self, rel: &Path) -> Result<(), Error> {
        let mut dirs: Vec<_> = split(rel).0.ancestors().collect();
        dirs.reverse();
        for dir in dirs {
            if let Err(Errno::NOENT) = open_dirs(self.lib.as_fd(), dir, false) {
                self.new_dirs.push(dir.to_owned());
            }
        }
        open_dirs(self.lib.as_fd(), split(rel).0, true).map_err(|e| at(rel, e))?;
        plain::sync_dirs(self.lib.as_fd(), rel)
    }

    #[allow(clippy::type_complexity)]
    fn unlock_files(
        &mut self,
        key: &Key,
        op: i64,
        id: StoreId,
        stop: &AtomicBool,
    ) -> Result<(i64, Option<(StoreId, bool)>), Error> {
        let vault = self.vault()?;
        let part = Part::Meta;
        let meta = vault.read_meta(key, id, stop)?;
        if i64::from(meta.schema) > db::latest() {
            return err(
                Kind::Version,
                "A newer version of vernicia locked this picture.",
            );
        }
        let mut others = vec![(part, Some(vault.cipher(Blob { id, part }, &super::NEVER)?))];
        if meta.thumb.is_some() {
            let part = Part::Thumb;
            others.push((part, Some(vault.cipher(Blob { id, part }, &super::NEVER)?)));
        }
        // Step 2.
        let mut temps = Vec::new();
        for (n, f) in (0..).zip(&meta.files) {
            let rel = f.path().expect("the metadata is checked");
            let t = self
                .decrypt_file(
                    key,
                    Blob {
                        id,
                        part: Part::File(n),
                    },
                    f,
                    stop,
                )
                .map_err(|e| in_file(&rel, e))?;
            temps.push((rel, t));
            failpoint!("vault-unlock-temp");
        }
        // Step 3.
        let news = self.free_names(&meta)?;
        // Before the journal names them: a folder that is not there later is on a drive that is not there.
        for rel in &news {
            self.make_dir(rel)?;
        }
        let files: Vec<_> = (0..)
            .zip(news.iter().zip(&temps))
            .map(|(n, (rel, (_, t)))| OpFile {
                n,
                rel: rel.clone(),
                plain: t.digest,
                cipher: Some(t.cipher),
            })
            .collect();
        let row = files.clone();
        write(self.db, move |tx| journal::write(tx, op, &row, &others))?;
        failpoint!("vault-unlock-journal");
        let mut plains = Vec::new();
        let mut homes = Vec::new();
        for (new, (old, t)) in news.into_iter().zip(temps) {
            super::check_cancel(stop)?;
            let digest = t.digest;
            let st = self.place(t, &new)?;
            homes.push(Home {
                old,
                new: new.clone(),
                mtime_ns: pinned::mtime_ns(&st),
                size: digest.size,
                sha256: digest.sha256,
            });
            plains.push(Plain {
                rel: new,
                seen: Seen::of(st),
                digest,
            });
            failpoint!("vault-unlock-placed");
        }
        for p in &plains {
            plain::sync_dirs(self.lib.as_fd(), &p.rel)?;
        }
        #[cfg(test)]
        tests::during("placed");
        // Step 4.
        let burst = meta.burst().map(|b| (b, meta.is_cover()));
        let (item, albums) = write(self.db, move |tx| rows::restore(tx, &meta, &homes, op))?;
        for a in albums {
            self.note(format!(
                "{}: the album \"{a}\" is gone, so the picture is not in it now.",
                name(&plains[0].rel)
            ));
        }
        failpoint!("vault-unlock-recorded");
        // Step 5. On a difference, the recovery reads the files and tells the user.
        let want: Vec<_> = files.into_iter().map(|f| (f.rel, f.plain)).collect();
        let gone = match Complete::new(&plains, &want) {
            Some(proof) => self.vault()?.remove(self.lib.as_fd(), id, &proof),
            None => Ok(false),
        };
        // The item is in the library with its rows, so an error here is no error of the unlock.
        if !matches!(gone, Ok(true)) || self.end(op).is_err() {
            self.undo(op, Error::new(Kind::Changed, ""));
        }
        Ok((item, burst))
    }

    /// Decrypts one file to a plain temp file with its time and mode, flushes it, and reads it back from the disk.
    fn decrypt_file(
        &self,
        key: &Key,
        blob: Blob,
        f: &FileEntry,
        stop: &AtomicBool,
    ) -> Result<Temp, Error> {
        let want = f.digest().expect("the metadata is checked");
        let temp = format!("{TEMP}{}", hex(&random::<16>()?));
        let file: File = pinned::private_file(&self.tmp, &temp, Path::new(SHOWN), true)?.into();
        let mut t = Temp {
            tmp: self.tmp.try_clone().map_err(|e| std_io(&e))?,
            temp,
            file,
            digest: want,
            cipher: want,
        };
        t.cipher = self.vault()?.read_with(key, blob, &want, &t.file, stop)?.1;
        let io = |e: Errno| std_io(&e.into());
        match rustix::fs::fchmod(&t.file, Mode::from_raw_mode(f.mode & 0o777)) {
            // A file system with no permission bits.
            Ok(()) | Err(Errno::PERM | Errno::OPNOTSUPP | Errno::INVAL) => {}
            Err(e) => return Err(io(e)),
        }
        let when = Timespec {
            tv_sec: f.mtime.div_euclid(1_000_000_000),
            tv_nsec: f.mtime.rem_euclid(1_000_000_000) as _,
        };
        let when = Timestamps {
            last_access: when,
            last_modification: when,
        };
        rustix::fs::futimens(&t.file, &when).map_err(io)?;
        super::sync_file(&t.file)?;
        let _ = rustix::fs::fadvise(&t.file, 0, None, rustix::fs::Advice::DontNeed);
        std::io::Seek::rewind(&mut &t.file).map_err(|e| std_io(&e))?;
        if plain::digest((&t.file).take(want.size + 1), stop)? != want {
            return err(
                Kind::Damaged,
                "the disk gives other bytes than vernicia wrote",
            );
        }
        Ok(t)
    }

    /// LIB-013: a free library path for each file, with one number for all files of the item. A free path has no entry on
    /// the disk and no row: a file row can name a file that is not there now.
    fn free_names(&self, meta: &Meta) -> Result<Vec<PathBuf>, Error> {
        let c = self.db.reader()?;
        let olds: Vec<PathBuf> = meta
            .files
            .iter()
            .map(|f| f.path().expect("the metadata is checked"))
            .collect();
        for rel in &olds {
            let folder = |why: &str| err(Kind::Refused, &format!("{}: {why}", name(rel)));
            // The unlock makes the folders that are not there, in the last one that is there.
            let mut up = split(rel).0.ancestors();
            let dir = loop {
                match open_dirs(self.lib.as_fd(), up.next().unwrap_or(Path::new("")), false) {
                    Err(Errno::NOENT) => {}
                    r => break r,
                }
            };
            match dir {
                Err(Errno::NOTDIR | Errno::LOOP) => {
                    return folder(
                        "a file or a link is in the place of its folder. Move it away. Then try again.",
                    );
                }
                Err(e) => return Err(at(rel, e)),
                Ok(dir) if self.is_same_mount(&dir)? => {}
                Ok(_) => {
                    return folder(
                        "its folder is now on another drive or mount than the library folder. Unmount it. Then try again.",
                    );
                }
            }
        }
        // Longer names than a file system takes are cut before the number.
        'next: for n in 0..10_000 {
            let news = import::numbered_group(&olds, n);
            let mut seen = BTreeSet::new();
            for rel in &news {
                if db_rel(rel.as_os_str().as_bytes()).is_none()
                    || !seen.insert(rel)
                    || import::has_row(&c, rel).map_err(|e| Error::new(Kind::Io, e.text))?
                    || !plain::is_free(self.lib.as_fd(), rel)?
                {
                    continue 'next;
                }
            }
            return Ok(news);
        }
        err(
            Kind::Refused,
            "The library has no free name for the picture.",
        )
    }

    /// Gives the temp file its library path `rel`, and never replaces a file.
    fn place(&self, t: Temp, rel: &Path) -> Result<rustix::fs::Stat, Error> {
        let (parent, last) = split(rel);
        let e = |e: Errno| match e {
            Errno::EXIST => Error::new(
                Kind::Changed,
                format!(
                    "{}: another program made this file now. Try again.",
                    name(rel)
                ),
            ),
            e => at(rel, e),
        };
        let dir = open_dirs(self.lib.as_fd(), parent, true).map_err(e)?;
        let id = file_id(&rustix::fs::fstat(&t.file).map_err(e)?);
        if !place_file(self.tmp.as_fd(), t.temp.as_ref(), dir.as_fd(), last, id).map_err(e)? {
            return Err(e(Errno::EXIST));
        }
        super::trace("link", dir.as_fd(), last.as_bytes());
        failpoint!("vault-unlock-linked");
        match rustix::fs::unlinkat(&self.tmp, t.temp.as_str(), AtFlags::empty()) {
            Ok(()) | Err(Errno::NOENT) => {}
            Err(x) => return Err(e(x)),
        }
        rustix::fs::fstat(&t.file).map_err(e)
    }

    // The recovery.

    /// Clears the temp files, and then ends or undoes each journal row. A row whose state is not known stays.
    fn recover(&mut self) -> Result<(), Error> {
        match &self.vault {
            Some(v) => {
                v.clean_up()?;
                super::clear(&self.tmp, |n| n.starts_with(TEMP))?;
            }
            None => self.name_temps()?,
        }
        self.recover_ops(None)
    }

    /// The recovery of the journal row `only`, or of each one.
    fn recover_ops(&mut self, only: Option<i64>) -> Result<(), Error> {
        let mut ops = journal::read(&*self.db.reader()?)?;
        ops.retain(|(id, _)| only.is_none_or(|o| o == *id));
        let mut waits = None;
        for (id, op) in ops {
            super::check_cancel(self.stop)?;
            let first = op.as_ref().and_then(|o| Some(name(&o.files.first()?.rel)));
            let r = match op {
                Some(op) => self.recover_op(&op),
                None => {
                    self.log_op(id, None, "refused, no file operation");
                    self.end(id)
                }
            };
            if let Err(e) = r {
                // No answer of the user can help here.
                super::check_cancel(self.stop)?;
                self.log_op(id, None, "waits for the next recovery");
                waits = Some(waiting(first, e));
            }
        }
        // Another item must not move while the state of one is not known: its files can be the same.
        if let Some(e) = waits {
            return Err(e);
        }
        self.end_kept()
    }

    fn end_kept(&mut self) -> Result<(), Error> {
        while let Some(&id) = self.kept.first() {
            // The row stays, so the next recovery gives its note again.
            self.end(id).map_err(|e| waiting(None, e))?;
            self.kept.remove(0);
        }
        Ok(())
    }

    fn log_op(&self, id: i64, store: Option<StoreId>, what: &str) {
        let store = store.map(|s| s.to_string()).unwrap_or_default();
        log(
            Level::Warn,
            "vault",
            &format!("journal row {id} {store}: {what}"),
        );
    }

    /// Deletes the journal row.
    fn end(&self, op: i64) -> Result<(), Error> {
        self.end_with(op, Vec::new())
    }

    /// [`Self::end`]. The files `stay` get their message.
    fn end_with(&self, op: i64, stay: Vec<PathBuf>) -> Result<(), Error> {
        failpoint!("vault-before-row");
        write(self.db, move |tx| rows::end(tx, op, &stay))
    }

    /// All files stay, the row goes, and a note names the files `odd`. With none, it names the item by its first file.
    fn keep(&mut self, op: &Op, odd: &[PathBuf], why: &str) -> Result<(), Error> {
        self.log_op(op.id, Some(op.store), "all files stay");
        let first = op.files.first().map(|f| f.rel.clone());
        let odd = if odd.is_empty() {
            first.as_slice()
        } else {
            odd
        };
        let what = match odd {
            [] => format!("The locked picture {}", op.store),
            _ => odd.iter().map(|p| name(p)).collect::<Vec<_>>().join(", "),
        };
        self.note(format!(
            "{what}: {why} vernicia leaves all files as they are now. The picture can be in the library and in the lock."
        ));
        self.kept.push(op.id);
        #[cfg(test)]
        tests::during("kept");
        Ok(())
    }

    /// The table of section 3.12.
    fn recover_op(&mut self, op: &Op) -> Result<(), Error> {
        let store_files = match &self.vault {
            Some(v) => v.files_of(op.store)?,
            None => Vec::new(),
        };
        if op.lock && !op.second && store_files.is_empty() {
            // The lock wrote nothing and deleted nothing.
            return self.end(op.id);
        }
        if op.files.is_empty() {
            if op.lock {
                return self.keep(op, &[], "the lock stopped, and its files are not known.");
            }
            // The unlock made no library file yet.
            return self.end(op.id);
        }
        // For an unlock at `planned`, the item has no rows yet.
        let odd = match op.item {
            Some(item) => self.other_item(op, item)?,
            None if op.lock || op.second => Some(NO_ITEM),
            None => None,
        };
        if let Some(why) = odd {
            return self.keep(op, &[], why);
        }
        let mut same = Vec::new();
        let (mut changed, mut gone) = (Vec::new(), Vec::new());
        for f in &op.files {
            match plain::now(self.lib.as_fd(), &f.rel, &f.plain, self.stop)? {
                Now::Same(p) => same.push((f.clone(), p)),
                Now::Changed => changed.push(f.rel.clone()),
                Now::Missing => gone.push(f.rel.clone()),
            }
        }
        let missing = !gone.is_empty();
        let whole = changed.is_empty() && !missing;
        let odd = [changed.clone(), gone].concat();
        if store_files.is_empty() {
            // The delete of the store files ended, or the owner moved the store away. No file moves.
            return if whole && op.item.is_some() {
                self.end(op.id)
            } else {
                self.keep(
                    op,
                    &[],
                    "the folder of the locked pictures does not have it.",
                )
            };
        }
        match (op.lock, op.second) {
            // While each plain file is there, nothing was deleted. The item stays in the library.
            (true, _) if whole => self.remove_store_files(op, same),
            // The delete had started, so the slot file was good a moment before it.
            (true, true) if missing && self.good_store_files(op)? => {
                if !self.same_slots(op)? {
                    if !same.is_empty() {
                        return self.keep(
                            op,
                            &[],
                            "the lock stopped, and then the passwords of the locked pictures changed.",
                        );
                    }
                    // Nothing is left to delete. The rows alone would be a picture with no file.
                    self.note(format!(
                        "{}: this picture is locked, but the passwords of the locked pictures changed during the lock. Open \
                         the lock and check the picture. When no password opens it, use the recovery key.",
                        name(&op.files[0].rel)
                    ));
                }
                changed.append(&mut self.delete_plains(op, same)?);
                let item = op.item.unwrap_or_default();
                self.finish_lock(op.id, item, &op.files[0].rel, changed)
            }
            (true, true) if missing => self.keep(op, &[], "a file of the lock is damaged."),
            (true, _) => self.keep(
                op,
                &odd,
                "the lock stopped, and a file changed or is missing.",
            ),
            // The library has the item with its rows.
            (false, true) if whole => self.remove_store_files(op, same),
            (false, true) => self.keep(op, &odd, "a file changed or is missing after the unlock."),
            // The store has the item.
            (false, false) if self.good_store_files(op)? => {
                if !same.is_empty() && !self.same_slots(op)? {
                    return self.keep(
                        op,
                        &[],
                        "the unlock stopped, and vernicia cannot compare the passwords of the locked pictures with \
                         their state before it. Some or all files of the picture are now in the library folder. The complete \
                         picture is still in the lock.",
                    );
                }
                // A file with a row belongs to another item of the library: it had the name before.
                let mut ours = Vec::new();
                {
                    let c = self.db.reader()?;
                    for (f, p) in same {
                        if !import::has_row(&c, &f.rel).map_err(|e| Error::new(Kind::Io, e.text))? {
                            ours.push((f, p));
                        }
                    }
                }
                changed.append(&mut self.delete_plains(op, ours)?);
                self.end_with(op.id, changed)
            }
            (false, false) => self.keep(op, &[], "a file of the lock is damaged."),
        }
    }

    fn remove_store_files(&mut self, op: &Op, same: Vec<(OpFile, Plain)>) -> Result<(), Error> {
        let plains: Vec<_> = same.into_iter().map(|s| s.1).collect();
        let want: Vec<_> = op.files.iter().map(|f| (f.rel.clone(), f.plain)).collect();
        let gone = match Complete::new(&plains, &want) {
            Some(proof) => self.vault()?.remove(self.lib.as_fd(), op.store, &proof)?,
            None => false,
        };
        if gone {
            self.end(op.id)
        } else {
            self.keep(op, &[], "a file changed during the recovery.")
        }
    }

    /// Gives the files that stay, because another program changed or moved them.
    fn delete_plains(
        &mut self,
        op: &Op,
        files: Vec<(OpFile, Plain)>,
    ) -> Result<Vec<PathBuf>, Error> {
        let mut stay = Vec::new();
        for (f, p) in files {
            let Some(cipher) = f.cipher else { continue };
            let part = Part::File(f.n);
            let Some(proof) =
                Copied::from_journal(self.vault()?, p, Blob { id: op.store, part }, cipher)?
            else {
                return Err(Error::new(
                    Kind::Damaged,
                    format!(
                        "{}: its copy in the folder of the locked pictures is gone or differs",
                        name(&f.rel)
                    ),
                ));
            };
            if !plain::delete_plain(self.lib.as_fd(), self.vault()?, &proof)? {
                stay.push(f.rel);
            }
        }
        // Also for a file that went just before a kill: after a power loss, it must not come back.
        for f in &op.files {
            plain::sync_dirs(self.lib.as_fd(), &f.rel)?;
        }
        Ok(stay)
    }

    /// True when each store file of the row has the length and the hash of the row.
    fn good_store_files(&self, op: &Op) -> Result<bool, Error> {
        let v = self.vault()?;
        let files = op.files.iter().map(|f| (Part::File(f.n), f.cipher));
        let mut meta = false;
        for (part, cipher) in files.chain(op.others.iter().copied()) {
            let blob = Blob { id: op.store, part };
            let Some(cipher) = cipher else {
                return Ok(false);
            };
            if v.good(blob, &cipher, self.stop)?.is_none() {
                return Ok(false);
            }
            meta |= part == Part::Meta;
        }
        Ok(meta)
    }

    /// B7: `None` when the library has the item of the row out of the trash, each file of a version is in the row with
    /// the same hash, and each other file of the row is a sidecar of the item. Else the text for the user. Thus a row of
    /// another database, or a crafted one, moves no file and no row of another item.
    fn other_item(&self, op: &Op, item: i64) -> Result<Option<&'static str>, Error> {
        let c = self.db.reader()?;
        let trashed: Option<bool> = c
            .query_row(
                "SELECT trashed_at IS NOT NULL FROM item WHERE id = ?1",
                [item],
                |r| r.get(0),
            )
            .optional()
            .map_err(sql)?;
        if trashed == Some(true) {
            return Ok(Some(
                "the lock stopped, and the picture is in the trash now.",
            ));
        }
        let versions = rows::version_files(&c, item)?;
        let known = match crate::item::files(&c, item)? {
            Ok(f) if !versions.is_empty() => f,
            _ => return Ok(Some(NO_ITEM)),
        };
        if !versions.iter().all(|v| {
            op.files
                .iter()
                .any(|f| f.rel == v.rel_path && f.plain.sha256 == v.sha256)
        }) {
            return Ok(Some(NO_ITEM));
        }
        // A file that is gone has only its name.
        let own: Vec<_> = versions.into_iter().map(|v| v.rel_path).collect();
        let loose =
            import::loose_sidecars(&c, self.lib.as_fd(), &own).map_err(|(rel, e)| {
                match e.kind() {
                    std::io::ErrorKind::NotFound => plain::no_folder(&op.files[0].rel),
                    _ => at(&rel, e),
                }
            })?;
        for f in &op.files {
            let ours = known.contains(&f.rel)
                || loose.ours.contains(&f.rel)
                || import::is_side_name(&f.rel, &own) && plain::is_free(self.lib.as_fd(), &f.rel)?;
            if !ours {
                return Ok(Some(
                    "the lock stopped, and one of its sidecars can belong to another picture now.",
                ));
            }
        }
        Ok(None)
    }

    /// True while all slot files are as in the row. Else a password of the store can be gone, and a plain file could be the
    /// last copy that somebody can read. An error means that it is not known.
    fn same_slots(&self, op: &Op) -> Result<bool, Error> {
        match op.slots {
            Some(s) => Ok(self.vault()?.slots_hash()? == s),
            None => Ok(false),
        }
    }
}

/// The error of a journal row that stays. `first` is the first file of its item.
fn waiting(first: Option<String>, e: Error) -> Error {
    if e.kind == Kind::Waits {
        return e;
    }
    Error::new(
        Kind::Waits,
        format!(
            "{}: the last lock or unlock of this picture did not end ({}). No file is lost, but no other picture can move \
             before it ends. Make sure that vernicia can write this file and its folder, and that the disk has free space. \
             Then open the library again.",
            first.unwrap_or_else(|| "A picture".into()),
            e.text
        ),
    )
}

const NO_ITEM: &str = "the library does not have the picture of this lock.";

/// A plain temp file of an unlock. The drop deletes its temp name.
struct Temp {
    tmp: OwnedFd,
    temp: String,
    file: File,
    digest: Digest,
    cipher: Digest,
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = rustix::fs::unlinkat(&self.tmp, self.temp.as_str(), AtFlags::empty());
    }
}

#[cfg(test)]
pub(super) mod tests;
