//! The database side of the import: the duplicate rules (LIB-014, LIB-016), the journal of IMP-010 (`import_job`,
//! `import_op`), the rows of an imported file, and the recovery of an unfinished job (IMP-011).
//!
//! A journal row tells the last step that completed. The import writes a step before the file operation that
//! depends on it:
//!
//! | Step | Written | Recovery |
//! |---|---|---|
//! | `planned` | before the temp file is made, with the temp path | nothing: the sweep removes the temp file |
//! | `verified` | after the copy was flushed and its sha256 checked, with the final path | when the final name is a hard link of the temp file, or the temp name is gone and the final name is there (a rename with no replace): as `renamed`; a sidecar whose file has a row gets its name from the checked temp file; a sidecar whose file was undone is undone too; else remove the temp file |
//! | `renamed` | after the hard link to the final name | check the sha256 of the final file, write its rows, remove the temp file |
//! | `recorded` | with the rows, in one transaction | nothing: the sweep removes the temp file |
//! | `source_deleted` | after the source was deleted (move mode) | nothing |
//!
//! The steps `copied` and `flushed` of the schema are not written: their recovery is the same as for `planned`.
//!
//! Each temp name is `<job>-<n>`. The columns `kind`, `file_op` and `stack_item` tell the kind of a row: a file, an
//! edited version or an export in the stack of the item `stack_item` (IMP-018), or a sidecar of the file of the row
//! `file_op` (IMP-017). The second file of a RAW and JPEG pair (LIB-050) becomes a version row in the transaction of
//! the step `verified`: only the probe tells that it is one.
//!
//! A sidecar row goes through the same steps as the row of its file, in the same transactions. Its recovery writes a
//! `sidecar` row for the file row of its file, or undoes it with its file. The recovery refuses each other sidecar row
//! whose `file_op` is not a recorded file row of the same job, and a version row whose item does not exist, with no
//! file operation.
//!
//! Only a missing name or folder means that a file is not there. After each other error of a file system call, for
//! example `EACCES`, the row waits: nothing of it is undone, and its job stays open for the next start.
//!
//! A row also waits when no helper gave a verdict on its file, or when the probes of the recovery used their time
//! before it. The recovery reads the rows in the order of their id. A row whose probe gave no verdict gets a new id
//! behind all other rows, so each row gets its probe after at most as many recoveries as there are rows before it.
//!
//! Each path that the recovery reads from the database is hostile (B7). A temp path must be `.vernicia/tmp/<name>`, a
//! final path a relative path of plain names. The recovery opens it below the library folder with no symlink
//! follow. A refused row is logged and has no file operation. The recovery never deletes a source file: the source
//! path is an absolute path from the database. A source of a move that a crash stopped after `recorded` stays, and
//! its file is in the library.

use std::collections::{HashMap, HashSet};
use std::os::fd::{AsFd, BorrowedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use rustix::fs::{AtFlags, FileType};
use rustix::io::Errno;
use vernicia_failpoint::failpoint;
use vernicia_proto::{MAX_STILL_US, MIN_MOTION_LEN, Motion};

use super::fsx;
use super::{Error, Group, Kind, Media, Probe};
use crate::db::{self, Db};
use crate::grid::FileRef;
use crate::log::{Level, log};

fn sql(e: rusqlite::Error) -> Error {
    Error::new(Kind::Database, e.to_string())
}

/// The most journal rows at `verified` or `renamed` that one recovery reads: each can cost a read of a library file.
/// A legitimate job has at most one batch of them; more come only from a crafted database. The rows at the other
/// steps need no file operation: the sweep of the temp folder and the delete of the rows cover them.
const RECOVERY_ROWS_MAX: usize = 10_000;

/// The most entries of [`Recovery::unrecorded`] and of [`Recovery::parts`]. [`Recovery::unrecorded_more`] and
/// [`Recovery::parts_more`] count the rest.
const UNRECORDED_MAX: usize = 100;

/// Why a file of the recovery waits after [`super::ProbeError::Stopped`]. It is true for each cause of the stop: the
/// recovery at the end of a cancelled import runs while the library is open.
const STOPPED: &str = "the import was cancelled or the library closed";

/// The time that the probes of one recovery can take together. The open of the library waits for the recovery, and a
/// helper that hangs takes its full deadline for each file. A probe that runs goes on to its end.
const PROBE_TIME_MAX: Duration = Duration::from_secs(300);

/// Refuses a library with a path longer than 4096 bytes in its rows ([`Db::long_paths`], B7). Each search of a path is
/// an index search, and an index search loads each long key on its way.
fn refuse_long_paths(db: &Db) -> Result<(), Error> {
    if db.long_paths() {
        return Err(Error::new(
            Kind::Database,
            format!(
                "{}: vernicia does not import into this library",
                crate::item::LONG_PATH
            ),
        ));
    }
    Ok(())
}

/// [`write`] for the import. It refuses a library with a long path ([`refuse_long_paths`]). Each import calls it before
/// its first search of a path: a copy and a move at the start of the job, adopt at the duplicate rules.
pub(super) fn call<R: Send + 'static>(
    db: &Db,
    f: impl FnOnce(&mut Connection) -> Result<R, Error> + Send + 'static,
) -> Result<R, Error> {
    refuse_long_paths(db)?;
    write(db, f)
}

/// Runs `f` on the writer thread and waits for its result.
fn write<R: Send + 'static>(
    db: &Db,
    f: impl FnOnce(&mut Connection) -> Result<R, Error> + Send + 'static,
) -> Result<R, Error> {
    db.writer()
        .call(f)
        .recv()
        .map_err(|_| Error::new(Kind::Database, "the database writer job failed"))?
}

pub(super) fn insert_job(
    c: &mut Connection,
    source: Vec<u8>,
    mode: &'static str,
    group: Option<Group>,
) -> Result<i64, Error> {
    c.execute(
        "INSERT INTO import_job (source, mode, started_ts, group_ts, group_id) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            source,
            mode,
            db::now_ms(),
            group.map(|g| g.started_ts),
            group.and_then(|g| g.id)
        ],
    )
    .map_err(sql)?;
    Ok(c.last_insert_rowid())
}

/// EVT-030: the count of the groups that stay.
pub const GROUPS_MAX: usize = 20;

/// The job of the journal row `op` and its group, for the recovery.
fn job_of(c: &Connection, op: i64) -> Result<(i64, Option<Group>), Error> {
    c.query_row(
        "SELECT id, group_id, group_ts FROM import_job WHERE id = (SELECT job_id FROM import_op WHERE id = ?1)",
        [op],
        |r| {
            let (id, ts): (_, Option<i64>) = (r.get(1)?, r.get(2)?);
            Ok((r.get(0)?, ts.map(|started_ts| Group { id, started_ts })))
        },
    )
    .map_err(sql)
}

/// The id of the group `g` for a new picture. A group with this id and another time is not the one of the import: a database
/// can come from a backup or from another program (B7). Then, and before the first picture, it makes the group and deletes the
/// oldest ones.
fn group_id(tx: &Connection, job: Option<i64>, g: &mut Group) -> Result<i64, Error> {
    if let Some(id) = g.id
        && tx
            .prepare_cached("SELECT 1 FROM import_group WHERE id = ?1 AND started_ts = ?2")
            .and_then(|mut s| s.exists([id, g.started_ts]))
            .map_err(sql)?
    {
        return Ok(id);
    }
    tx.execute(
        "INSERT INTO import_group (started_ts) VALUES (?1)",
        [g.started_ts],
    )
    .map_err(sql)?;
    let id = tx.last_insert_rowid();
    tx.execute(
        "DELETE FROM import_group WHERE id NOT IN (SELECT id FROM import_group ORDER BY id DESC LIMIT ?1)",
        [GROUPS_MAX as i64],
    )
    .map_err(sql)?;
    tx.execute(
        "UPDATE import_job SET group_id = ?2 WHERE id = ?1",
        params![job, id],
    )
    .map_err(sql)?;
    g.id = Some(id);
    Ok(id)
}

/// The kind of a journal row, with its parent.
enum OpKind {
    File,
    /// The item of the stack.
    Version(i64),
    /// The journal row of the file.
    Sidecar(i64),
}

/// The result of the duplicate rules for one file.
#[derive(Debug)]
pub(super) enum Decision {
    /// LIB-014: a file with this sha256 is in the library. The item of its lowest version, if any.
    Duplicate(Option<i64>),
    /// LIB-016: the sha256 was imported before. No file has it now, or only this item in the trash.
    DeletedBefore(Option<i64>),
    /// An earlier file of the same batch has this sha256. The file goes into the next batch, where rule LIB-014 sees
    /// the earlier file (LIB-017: the first file of an import wins).
    Later,
    /// Import the file. The journal row, when the mode copies, and the journal row of each sidecar.
    Accept(Option<i64>, Vec<i64>),
}

/// One file for [`decide`]: the sha256, the item of its stack for a version, and for a copy the source path and the
/// temp name. Also the source path, the temp name and the sha256 of each sidecar.
pub(super) struct Candidate {
    pub sha: [u8; 32],
    pub size: u64,
    pub stack: Option<i64>,
    pub journal: Option<(Vec<u8>, String)>,
    /// The source path, the temp name, the sha256 and the size.
    pub sides: Vec<(Vec<u8>, String, [u8; 32], u64)>,
}

/// Applies the duplicate rules to a batch in order, and writes the `planned` journal row of each accepted file in the
/// same transaction. `anyway` turns off rule LIB-016 (the action *Import anyway*).
pub(super) fn decide(
    c: &mut Connection,
    job: Option<i64>,
    files: Vec<Candidate>,
    anyway: bool,
) -> Result<Vec<Decision>, Error> {
    let tx = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        let dup = duplicate(&tx, &f.sha)?;
        let deleted_before = || {
            tx.prepare_cached("SELECT 1 FROM imported_hash WHERE sha256 = ?1")
                .and_then(|mut s| s.exists([&f.sha[..]]))
                .map_err(sql)
        };
        let d = if let Some((item, false)) = dup {
            Decision::Duplicate(item)
        } else if !anyway && (dup.is_some() || deleted_before()?) {
            Decision::DeletedBefore(dup.and_then(|d| d.0))
        } else if !seen.insert(f.sha) {
            Decision::Later
        } else {
            match (job, f.journal) {
                (Some(job), Some((source, temp))) => {
                    let insert = |source: Vec<u8>,
                                  temp: String,
                                  sha: &[u8],
                                  size: u64,
                                  kind: OpKind| {
                        let mut temp_path = fsx::tmp_prefix();
                        temp_path.extend_from_slice(temp.as_bytes());
                        let (kind, file_op, stack_item) = match kind {
                            OpKind::File => ("file", None, None),
                            OpKind::Version(item) => ("version", None, Some(item)),
                            OpKind::Sidecar(op) => ("sidecar", Some(op), None),
                        };
                        tx.prepare_cached(
                            "INSERT INTO import_op (job_id, source_path, temp_path, sha256, step, kind, file_op, \
                             stack_item, size) VALUES (?1, ?2, ?3, ?4, 'planned', ?5, ?6, ?7, ?8)",
                        )
                        .and_then(|mut s| {
                            s.execute(params![
                                job,
                                source,
                                temp_path,
                                sha,
                                kind,
                                file_op,
                                stack_item,
                                size as i64
                            ])
                        })
                        .map_err(sql)?;
                        Ok::<_, Error>(tx.last_insert_rowid())
                    };
                    let kind = f.stack.map_or(OpKind::File, OpKind::Version);
                    let op = insert(source, temp, &f.sha, f.size, kind)?;
                    let sides = f
                        .sides
                        .into_iter()
                        .map(|(source, temp, sha, size)| {
                            insert(source, temp, &sha, size, OpKind::Sidecar(op))
                        })
                        .collect::<Result<_, _>>()?;
                    Decision::Accept(Some(op), sides)
                }
                _ => Decision::Accept(None, Vec::new()),
            }
        };
        out.push(d);
    }
    tx.commit().map_err(sql)?;
    Ok(out)
}

/// Sets the step of each journal row, and its final path when given.
pub(super) fn set_step(
    c: &mut Connection,
    ops: Vec<(i64, Option<Vec<u8>>)>,
    step: &'static str,
) -> Result<(), Error> {
    set_step_in_stack(c, ops, step, Vec::new())
}

/// [`set_step`], and the journal rows `versions` become rows of a version in the stack of an item: each the row and the
/// item (LIB-050).
pub(super) fn set_step_in_stack(
    c: &mut Connection,
    ops: Vec<(i64, Option<Vec<u8>>)>,
    step: &'static str,
    versions: Vec<(i64, i64)>,
) -> Result<(), Error> {
    let tx = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    for (id, item) in versions {
        tx.execute(
            "UPDATE import_op SET kind = 'version', stack_item = ?2 WHERE id = ?1",
            [id, item],
        )
        .map_err(sql)?;
    }
    for (id, final_path) in ops {
        tx.prepare_cached(
            "UPDATE import_op SET step = ?2, final_path = coalesce(?3, final_path) WHERE id = ?1",
        )
        .and_then(|mut s| s.execute(params![id, step, final_path]))
        .map_err(sql)?;
    }
    tx.commit().map_err(sql)
}

/// The item whose file has the library path `rel`.
pub(super) fn item_at(c: &Connection, rel: &[u8]) -> Result<Option<i64>, Error> {
    c.prepare_cached(
        "SELECT v.item_id FROM file f JOIN version v ON v.file_id = f.id WHERE f.rel_path = ?1 LIMIT 1",
    )
    .and_then(|mut s| s.query_row([rel], |r| r.get(0)).optional())
    .map_err(sql)
}

/// A photo that can be the shot of a file (LIB-050).
pub(super) struct Partner {
    /// The photo has a place for the file: its original is a JPEG, it has no RAW file, and the file is a RAW file. Or its
    /// original is a RAW file, and the file is a JPEG.
    pub fits: bool,
    /// The library path of its original.
    pub path: PathBuf,
    /// The capture second, when known.
    pub ts: Option<i64>,
    pub trashed: bool,
    /// The make and the model of its camera, or empty texts.
    pub camera: [String; 2],
}

/// LIB-050: the photo `item` for the file `name`, which is a RAW file when `raw` is true. The caller compares the time,
/// the stem and the camera. B7: SQL loads the path only when it has at most [`fsx::DB_PATH_MAX`] bytes, and at most 256
/// characters of the camera. With no such path, and for a video, the result is `None`.
pub(super) fn partner(
    c: &Connection,
    item: i64,
    name: &std::ffi::OsStr,
    raw: bool,
) -> Result<Option<Partner>, Error> {
    type Values = (Option<Vec<u8>>, bool, bool, Option<i64>, bool, [String; 2]);
    let row: Option<Values> = c
        .prepare_cached(
            "SELECT CASE WHEN length(f.rel_path) <= ?2 THEN f.rel_path END, f.format = ?3, \
             EXISTS (SELECT 1 FROM version r JOIN file g ON g.id = r.file_id WHERE r.item_id = i.id AND g.format = ?3), \
             CASE WHEN i.date_known = 1 THEN i.capture_ts END, i.trashed_at IS NOT NULL, \
             CAST(substr(c.make, 1, 256) AS BLOB), CAST(substr(c.model, 1, 256) AS BLOB) \
             FROM item i JOIN version v ON v.item_id = i.id AND v.seq = 0 JOIN file f ON f.id = v.file_id \
             LEFT JOIN camera c ON c.id = i.camera_id \
             WHERE i.id = ?1 AND i.kind = 'photo'",
        )
        .and_then(|mut s| {
            s.query_row(params![item, fsx::DB_PATH_MAX as i64, super::RAW], |r| {
                let text = |n| -> rusqlite::Result<String> {
                    let b: Option<Vec<u8>> = r.get(n)?;
                    Ok(String::from_utf8_lossy(&b.unwrap_or_default()).into_owned())
                };
                let camera = [text(5)?, text(6)?];
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, camera))
            })
            .optional()
        })
        .map_err(sql)?;
    let Some((Some(path), original_raw, has_raw, ts, trashed, camera)) = row else {
        return Ok(None);
    };
    let Some(path) = fsx::db_rel(&path).map(Path::to_owned) else {
        return Ok(None);
    };
    let original = (fsx::split(&path).1, original_raw);
    let fits = !(raw && has_raw) && super::group::raw_and_jpeg(original, (name, raw));
    Ok(Some(Partner {
        fits,
        path,
        ts,
        trashed,
        camera,
    }))
}

/// The item of the file with this sha256, as [`decide`] finds it. It can be in the trash.
pub(super) fn item_of(c: &Connection, sha: &[u8; 32]) -> Result<Option<i64>, Error> {
    Ok(duplicate(c, sha)?.and_then(|d| d.0))
}

/// LIB-014: `Some` when a file has this sha256, with the item of its lowest version, and true when each such item is in the trash.
fn duplicate(c: &Connection, sha: &[u8; 32]) -> Result<Option<(Option<i64>, bool)>, Error> {
    c.prepare_cached(
        "SELECT v.item_id, i.trashed_at IS NOT NULL FROM file f LEFT JOIN version v ON v.file_id = f.id \
         LEFT JOIN item i ON i.id = v.item_id WHERE f.sha256 = ?1 ORDER BY 2, v.seq LIMIT 1",
    )
    .and_then(|mut s| {
        s.query_row([&sha[..]], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()
    })
    .map_err(sql)
}

/// True when the item is in the trash (LIB-012).
pub(super) fn trashed(c: &Connection, item: i64) -> Result<bool, Error> {
    c.prepare_cached("SELECT 1 FROM item WHERE id = ?1 AND trashed_at IS NOT NULL")
        .and_then(|mut s| s.exists([item]))
        .map_err(sql)
}

/// True when a sidecar row has the library path `rel`.
pub(super) fn sidecar_taken(c: &Connection, rel: &[u8]) -> Result<bool, Error> {
    c.prepare_cached("SELECT 1 FROM sidecar WHERE rel_path = ?1")
        .and_then(|mut s| s.exists([rel]))
        .map_err(sql)
}

/// True when a file row has the library path `rel`.
pub(super) fn rel_path_taken(c: &Connection, rel: &[u8]) -> Result<bool, Error> {
    c.prepare_cached("SELECT 1 FROM file WHERE rel_path = ?1")
        .and_then(|mut s| s.exists([rel]))
        .map_err(sql)
}

/// True when a file row, or a sidecar row with a file, has the library path `rel`.
pub(crate) fn has_owner(c: &Connection, rel: &Path) -> Result<bool, Error> {
    let b = rel.as_os_str().as_bytes();
    c.query_row(
        "SELECT EXISTS (SELECT 1 FROM file WHERE rel_path = ?1) \
         OR EXISTS (SELECT 1 FROM sidecar WHERE rel_path = ?1 AND file_id IS NOT NULL)",
        [b],
        |r| r.get(0),
    )
    .map_err(sql)
}

/// True when a file row or a sidecar row has the library path `rel`.
pub(crate) fn has_row(c: &Connection, rel: &Path) -> Result<bool, Error> {
    let b = rel.as_os_str().as_bytes();
    Ok(rel_path_taken(c, b)? || sidecar_taken(c, b)?)
}

/// IMP-050: the file row at the library path `rel`, when its item is not in the trash: `Some(true)` when it has the
/// bytes `sha`. `None` with no such row and for a row with no item. One version decides: a crafted file can have many.
pub(super) fn recorded_at(
    c: &Connection,
    rel: &Path,
    sha: &[u8; 32],
) -> Result<Option<bool>, Error> {
    c.prepare_cached(
        "SELECT (SELECT CASE WHEN i.trashed_at IS NULL THEN f.sha256 = ?2 END FROM version v \
         JOIN item i ON i.id = v.item_id WHERE v.file_id = f.id LIMIT 1) FROM file f WHERE f.rel_path = ?1",
    )
    .and_then(|mut s| {
        s.query_row(params![rel.as_os_str().as_bytes(), &sha[..]], |r| r.get(0))
            .optional()
    })
    .map(Option::flatten)
    .map_err(sql)
}

/// True when a file row or a sidecar row has the library path `rel`, and the file at that path can be the file of the
/// row. It is another file when the item of the row is in the trash: with a row in `trash_file`, when the file at the path
/// has another size or time, else when the file is in the numbered folder in the library folder `lib`. One version decides:
/// a crafted file can have many. A failed search counts as no row.
fn live_row_at(c: &Connection, lib: BorrowedFd<'_>, rel: &Path) -> rustix::io::Result<bool> {
    let row: Option<Option<i64>> = c
        .prepare_cached(
            "SELECT (SELECT CASE WHEN i.trashed_at IS NOT NULL THEN i.id END FROM version v \
             JOIN item i ON i.id = v.item_id WHERE v.file_id = f.id LIMIT 1) \
             FROM (SELECT id FROM file WHERE rel_path = ?1 \
             UNION ALL SELECT file_id FROM sidecar WHERE rel_path = ?1) f LIMIT 1",
        )
        .and_then(|mut s| {
            s.query_row([rel.as_os_str().as_bytes()], |r| r.get(0))
                .optional()
        })
        .unwrap_or_default();
    Ok(match row {
        Some(Some(trashed)) => {
            let key: Option<(i64, i64)> = c
                .prepare_cached(
                    "SELECT size, mtime FROM trash_file WHERE item_id = ?1 AND rel_path = ?2",
                )
                .and_then(|mut s| {
                    let at = params![trashed, rel.as_os_str().as_bytes()];
                    s.query_row(at, |r| Ok((r.get(0)?, r.get(1)?))).optional()
                })
                .unwrap_or_default();
            match key {
                Some(key) => {
                    let st = fsx::stat_beneath(lib, rel)?;
                    (st.st_size, fsx::mtime_ns(&st)) == key
                }
                None => !crate::item::in_trash(lib, trashed, rel)?,
            }
        }
        row => row.is_some(),
    })
}

/// The rows of one library file.
pub(super) struct Record {
    pub rel: Vec<u8>,
    /// The bytes that the hash read.
    pub size: u64,
    pub mtime_ns: i64,
    pub sha: [u8; 32],
    /// The probe, or the reason why the helper could not read the file (MED-004: the file gets a failed mark).
    pub probe: Result<Probe, String>,
    pub op: Option<i64>,
    /// IMP-018: the item of the stack of an edited version or an export.
    pub stack: Option<i64>,
    /// The item gets the orange dot (VIEW-016). False during a rebuild: the pictures of the lost database are not new.
    pub unseen: bool,
    pub sides: Vec<SideRecord>,
}

/// The row of one sidecar in the library (IMP-017).
pub(super) struct SideRecord {
    pub rel: Vec<u8>,
    pub mtime_ns: i64,
    pub sha: [u8; 32],
    pub op: Option<i64>,
}

fn set_recorded(tx: &Connection, op: Option<i64>) -> Result<(), Error> {
    if let Some(op) = op {
        tx.prepare_cached("UPDATE import_op SET step = 'recorded' WHERE id = ?1")
            .and_then(|mut s| s.execute([op]))
            .map_err(sql)?;
    }
    Ok(())
}

/// The sidecar row of the file `file`. A row with the same path stays: the import chose a name with no row.
fn insert_side(tx: &Connection, file: i64, s: &SideRecord) -> Result<(), Error> {
    tx.prepare_cached(
        "INSERT INTO sidecar (file_id, rel_path, mtime, sha256) VALUES (?1, ?2, ?3, ?4) \
         ON CONFLICT (rel_path) DO NOTHING",
    )
    .and_then(|mut st| st.execute(params![file, s.rel, s.mtime_ns, &s.sha[..]]))
    .map_err(sql)?;
    set_recorded(tx, s.op)
}

/// Writes the item, its original version, the file, the imported hash and the FTS row of each record, and sets each
/// journal row to `recorded`, in one transaction. A record with a stack gets a new version of that item instead, when
/// the item exists. It gets its own item when the photo went to the trash in the meantime: a file at its library path
/// would take the photo out of the trash at the next start. The sidecar
/// rows follow their file. Gives the item id, or `None` when a file row already has the path.
///
/// EVT-030: each new item goes into `group`. A new version of an item is no new picture.
pub(super) fn record(
    c: &mut Connection,
    recs: Vec<Record>,
    job: Option<i64>,
    group: &mut Option<Group>,
) -> Result<Vec<Option<i64>>, Error> {
    let tx = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let now = db::now_ms();
    let mut in_group = None;
    let mut out = Vec::with_capacity(recs.len());
    for r in recs {
        if rel_path_taken(&tx, &r.rel)? {
            out.push(None);
            continue;
        }
        let stack = match r.stack {
            Some(item) => tx
                .prepare_cached("SELECT 1 FROM item WHERE id = ?1 AND trashed_at IS NULL")
                .and_then(|mut s| s.exists([item]))
                .map_err(sql)?
                .then_some(item),
            None => None,
        };
        let rel = Path::new(std::ffi::OsStr::from_bytes(&r.rel));
        let raw = r.probe.as_ref().is_ok_and(|p| p.format == super::RAW);
        // An export of a RAW file can be a JPEG too, but it is in another folder.
        let pair = match stack {
            Some(item) => partner(&tx, item, fsx::split(rel).1, raw)?
                .filter(|p| p.fits && p.path.parent() == rel.parent()),
            None => None,
        };
        // The JPEG becomes the original. An edited version of the RAW file can be a JPEG too: its name tells it. The library
        // name of the RAW file tells nothing: it can come from another source folder.
        let first = pair.is_some_and(|p| {
            let stem = |p: &Path| {
                super::group::stem_ext(fsx::split(p).1.as_bytes())
                    .0
                    .to_owned()
            };
            let (own, its) = (stem(rel), stem(&p.path));
            !raw && (own == its || !super::group::is_edit(&own))
        });
        let (item, file) = match stack {
            Some(item) => (item, insert_version(&tx, &r, item, now, first)?),
            None => {
                let new = insert_item(&tx, &r, now)?;
                if let Some(g) = group {
                    let id = match in_group {
                        Some(id) => id,
                        None => *in_group.insert(group_id(&tx, job, g)?),
                    };
                    tx.prepare_cached(
                        "INSERT INTO import_group_item (item_id, group_id) VALUES (?1, ?2)",
                    )
                    .and_then(|mut s| s.execute([new.0, id]))
                    .map_err(sql)?;
                }
                new
            }
        };
        out.push(Some(item));
        set_recorded(&tx, r.op)?;
        for s in &r.sides {
            insert_side(&tx, file, s)?;
        }
    }
    tx.commit().map_err(sql)?;
    Ok(out)
}

/// The columns of a photo for [`bursts`], with the start of its condition. A video is never a frame, and neither is a photo with
/// the mark `burst_fixed`: the camera or the user decided.
const COLS: &str = "SELECT i.id, coalesce(c.make, ''), coalesce(c.model, ''), i.camera_id, i.capture_ts, \
     i.date_known, i.subsec_ms, i.seq_no, CAST(i.camera_burst AS BLOB), i.burst_id \
     FROM item i LEFT JOIN camera c ON c.id = i.camera_id WHERE i.kind = 'photo' AND i.trashed_at IS NULL \
     AND i.burst_fixed = 0 AND ";
/// The library frames of one camera (`?1`) in one capture second (`?2`), at most `?3`.
const NEAR_SECOND: &str = "i.camera_id = ?1 AND i.date_known = 1 AND i.capture_ts = ?2 LIMIT ?3";
/// The library frames of one camera (`?1`) with one burst identifier (`?2`), at most `?3`. `+i.camera_id`: the index
/// of the burst identifier finds the few items, the index of the camera would read each item of the camera.
const NEAR_TAG: &str = "+i.camera_id = ?1 AND i.camera_burst = ?2 LIMIT ?3";

/// LIB-046: groups the items `seeds` and the library items that can be frames of the same burst into sets, in one
/// transaction ([`super::group::bursts`]). It reads the values that the items keep: the camera, the capture time, the
/// milliseconds, the sequence number and the burst identifier of the camera. The library frames of a seed are the
/// items of its camera with its burst identifier, and the items of its camera with a capture time 1 s or less away
/// from it. An item in the trash takes no part. A camera second or a burst identifier of a camera with more than
/// [`super::group::BURST_MAX`] items takes no part. Each such key is read one time, so the work grows with the count
/// of seeds and keys, not with their product. A burst joins the set that its items are in. When they are in more than
/// one set, the sets merge into the set with the lowest id, and its cover stays. Else it gets a new set, and its first
/// frame in capture order is the cover. A set never gets more than
/// [`super::group::BURST_MAX`] frames, also in the trash. Gives the cover and the count of the frames out of the trash
/// of each set that got a frame.
pub(crate) fn bursts(c: &mut Connection, mut seeds: Vec<i64>) -> Result<Vec<(i64, usize)>, Error> {
    use super::group::{BURST_MAX, Shot};
    seeds.sort_unstable();
    seeds.dedup();
    let tx = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    struct Row {
        shot: Shot,
        camera: Option<i64>,
        set: Option<i64>,
    }
    let read = |sql_text: &str, p: &[&dyn rusqlite::ToSql]| -> Result<Vec<Row>, Error> {
        let mut s = tx
            .prepare_cached(&format!("{COLS}{sql_text}"))
            .map_err(sql)?;
        let rows = s
            .query_map(p, |r| {
                Ok(Row {
                    shot: Shot {
                        item: r.get(0)?,
                        make: r.get(1)?,
                        model: r.get(2)?,
                        capture_ts: r.get(4)?,
                        ts: r.get::<_, bool>(5)?.then_some(r.get(4)?),
                        subsec: r.get(6)?,
                        seq: r.get(7)?,
                        burst: super::dedupe::burst_text(r.get(8)?),
                    },
                    camera: r.get(3)?,
                    set: r.get(9)?,
                })
            })
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        Ok(rows)
    };
    let max = BURST_MAX as i64 + 1;
    let mut rows: HashMap<i64, Row> = HashMap::new();
    // Each (camera, second) and each (camera, burst identifier) is read once for each grouping. A key with more
    // items than a burst can have is full: its items take no part, also the seeds of the import.
    let mut read_seconds = HashSet::new();
    let mut read_tags = HashSet::new();
    let mut full_seconds = HashSet::new();
    let mut full_tags = HashSet::new();
    for seed in seeds {
        let Some(row) = read("i.id = ?1", &[&seed])?.pop() else {
            continue;
        };
        let (Some(camera), false) = (row.camera, row.shot.model.is_empty()) else {
            continue;
        };
        let mut near = Vec::new();
        if let Some(ts) = row.shot.ts {
            for second in ts.saturating_sub(1)..=ts.saturating_add(1) {
                if read_seconds.insert((camera, second)) {
                    let found = read(NEAR_SECOND, &[&camera, &second, &max])?;
                    if found.len() > BURST_MAX {
                        full_seconds.insert((camera, second));
                    } else {
                        near.extend(found);
                    }
                }
            }
        }
        if let Some(b) = &row.shot.burst
            && read_tags.insert((camera, b.clone()))
        {
            let found = read(NEAR_TAG, &[&camera, b, &max])?;
            if found.len() > BURST_MAX {
                full_tags.insert((camera, b.clone()));
            } else {
                near.extend(found);
            }
        }
        rows.insert(seed, row);
        for r in near {
            rows.entry(r.shot.item).or_insert(r);
        }
    }
    rows.retain(|_, r| {
        let Some(camera) = r.camera else {
            return false;
        };
        !(r.shot
            .ts
            .is_some_and(|ts| full_seconds.contains(&(camera, ts)))
            || r.shot
                .burst
                .as_ref()
                .is_some_and(|b| full_tags.contains(&(camera, b.clone()))))
    });
    let set_of: HashMap<i64, Option<i64>> = rows.iter().map(|(i, r)| (*i, r.set)).collect();
    // The frames of a set: each frame for the cap, also a frame in the trash, which comes back to its set at a
    // restore. The report gives the frames out of the trash.
    let count = |set: i64, live: bool| -> Result<usize, Error> {
        let sql_text = if live {
            "SELECT count(*) FROM item WHERE burst_id = ?1 AND trashed_at IS NULL"
        } else {
            "SELECT count(*) FROM item WHERE burst_id = ?1"
        };
        tx.prepare_cached(sql_text)
            .and_then(|mut s| s.query_row([set], |r| r.get::<_, i64>(0)))
            .map(|n| n as usize)
            .map_err(sql)
    };
    let mut changed = Vec::new();
    // A set that a merge deleted, and the set that took its frames. [`merged_into`] follows the chain.
    let mut merged: HashMap<i64, i64> = HashMap::new();
    for burst in super::group::bursts(rows.into_values().map(|r| r.shot).collect()) {
        let mut sets: Vec<i64> = Vec::new();
        for s in burst.iter().filter_map(|i| set_of[i]) {
            sets.push(merged_into(&mut merged, s));
        }
        sets.sort_unstable();
        sets.dedup();
        let free: Vec<i64> = burst
            .iter()
            .copied()
            .filter(|i| set_of[i].is_none())
            .collect();
        if free.is_empty() && sets.len() < 2 {
            continue;
        }
        let mut total = free.len();
        for s in &sets {
            total += count(*s, false)?;
        }
        if total > BURST_MAX {
            continue;
        }
        let set = match sets.first() {
            Some(set) => *set,
            None => {
                tx.prepare_cached("INSERT INTO burst (cover_id) VALUES (?1)")
                    .and_then(|mut s| s.execute([burst[0]]))
                    .map_err(sql)?;
                tx.last_insert_rowid()
            }
        };
        // A merge: the delete of a set takes each frame out of it, then the frames join `set`.
        let mut join = free;
        for other in sets.iter().skip(1) {
            let mut s = tx
                .prepare_cached("SELECT id FROM item WHERE burst_id = ?1")
                .map_err(sql)?;
            let members = s
                .query_map([other], |r| r.get::<_, i64>(0))
                .map_err(sql)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql)?;
            join.extend(members);
            tx.prepare_cached("DELETE FROM burst WHERE id = ?1")
                .and_then(|mut s| s.execute([other]))
                .map_err(sql)?;
            merged.insert(*other, set);
        }
        for item in join {
            tx.prepare_cached("UPDATE item SET burst_id = ?2 WHERE id = ?1")
                .and_then(|mut s| s.execute([item, set]))
                .map_err(sql)?;
        }
        changed.push(set);
    }
    changed.sort_unstable();
    changed.dedup();
    changed.retain(|s| !merged.contains_key(s));
    let mut out = Vec::with_capacity(changed.len());
    for set in changed {
        let cover: i64 = tx
            .prepare_cached("SELECT cover_id FROM burst WHERE id = ?1")
            .and_then(|mut s| s.query_row([set], |r| r.get(0)))
            .map_err(sql)?;
        out.push((cover, count(set, true)?));
    }
    tx.commit().map_err(sql)?;
    out.sort_unstable();
    Ok(out)
}

#[cfg(test)]
thread_local! {
    /// The steps of [`merged_into`] on this thread.
    static MERGE_STEPS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The set that holds the frames of the set `s` now: `s`, or the end of its chain in `merged`. Each step points a set
/// to the set two steps on (path halving), so the chains stay short and the work of all calls grows as n log n.
fn merged_into(merged: &mut HashMap<i64, i64>, mut s: i64) -> i64 {
    while let Some(&next) = merged.get(&s) {
        #[cfg(test)]
        MERGE_STEPS.with(|n| n.set(n.get() + 1));
        match merged.get(&next) {
            Some(&after) => {
                merged.insert(s, after);
                s = after;
            }
            None => return next,
        }
    }
    s
}

fn ratio(r: Option<vernicia_proto::Ratio>) -> Option<f64> {
    r.filter(|r| r.num > 0 && r.den > 0)
        .map(|r| f64::from(r.num) / f64::from(r.den))
}

/// The capture time in seconds and the date-known mark (MED-003). With no capture time: the modification time of the
/// file and 0.
pub(super) fn capture(probe: Option<&Probe>, mtime_ns: i64) -> (i64, bool) {
    let range = vernicia_proto::MIN_CAPTURE_TIME..=vernicia_proto::MAX_CAPTURE_TIME;
    match probe.and_then(|p| p.info.capture_time) {
        Some(t) if range.contains(&t.local) => (t.local, true),
        _ => (mtime_ns.div_euclid(1_000_000_000), false),
    }
}

/// LIB-047: the columns `motion_offset`, `motion_len` and `motion_still_us` of a file of `size` bytes. A value of the
/// probe is hostile (B1), so this is the check of the CHECKs of these columns: no range makes the INSERT fail. `Err`
/// gives the reason of a damaged part, and the columns are then NULL.
pub(super) fn part(probe: Option<&Probe>, size: u64) -> Result<[Option<i64>; 3], String> {
    match probe.map(|p| &p.motion) {
        None | Some(Motion::None) => Ok([None; 3]),
        Some(Motion::Damaged(why)) => Err(why.clone()),
        Some(&Motion::Part {
            offset,
            len,
            still_us,
        }) => {
            let inside = offset
                .checked_add(len)
                .is_some_and(|end| end <= size.min(i64::MAX as u64));
            if offset == 0
                || len < MIN_MOTION_LEN
                || !inside
                || still_us.is_some_and(|t| t > MAX_STILL_US)
            {
                return Err("the range of the video is not valid for this file".into());
            }
            Ok([
                Some(offset as i64),
                Some(len as i64),
                still_us.map(i64::from),
            ])
        }
    }
}

fn named_id(tx: &Connection, table: &str, make: &str, model: &str) -> Result<i64, Error> {
    tx.prepare_cached(&format!(
        "INSERT INTO {table} (make, model) VALUES (?1, ?2) ON CONFLICT (make, model) DO NOTHING"
    ))
    .and_then(|mut s| s.execute([make, model]))
    .map_err(sql)?;
    tx.prepare_cached(&format!(
        "SELECT id FROM {table} WHERE make = ?1 AND model = ?2"
    ))
    .and_then(|mut s| s.query_row([make, model], |r| r.get(0)))
    .map_err(sql)
}

/// The columns `format`, `state`, `fail_reason` and `phash` of a file.
fn decoded(probe: &Result<Probe, String>) -> (&str, &str, Option<&str>, Option<i64>) {
    match probe {
        Ok(p) => (p.format.as_str(), "ok", None, p.phash.map(|h| h as i64)),
        Err(why) => ("unknown", "failed", Some(why.as_str()), None),
    }
}

/// What a changed file has.
#[expect(
    clippy::large_enum_variant,
    reason = "one value for each file, and no list of them"
)]
pub(crate) enum Found {
    /// The same bytes as before, with another time.
    Same,
    /// Other bytes, with the probe of [`Record`].
    New(Result<Probe, String>),
    /// Other bytes, and no helper gave an answer about them.
    Unread,
}

/// VIEW-016: another program changed the file of the library `old` to `new`. This writes it into the row of this version of
/// `item`, in one transaction. With [`Found::Unread`], the row keeps its format and its state. The row
/// must still have the values of `old`, and the item must not be in the trash or on its way into or out of a lock. Else nothing changes, and the
/// result is `None`. The date, the place in the library and the values that the owner can edit stay. `Some(true)`: the
/// bytes changed, and no file row has the old sha256 now.
///
/// The old sha256 stays in `imported_hash` with this item: a backup of the database can have the item with it, and the lock
/// gives it to the clean of the backups (VLT-030).
pub(crate) fn refresh(
    db: &Db,
    item: i64,
    old: &FileRef,
    new: &FileRef,
    found: Found,
) -> Result<Option<bool>, Error> {
    let (old, new) = (old.clone(), new.clone());
    call(db, move |c| refresh_in(c, item, &old, &new, &found))
}

/// A lock took the file `new` with [`Found::Unread`], and then it stopped. The row gets the hash, the size and the time of
/// `old` again, so the next scan reads the file and asks a helper.
pub(crate) fn unread(db: &Db, item: i64, old: FileRef, new: FileRef) -> Result<(), Error> {
    call(db, move |c| {
        c.execute(
            "UPDATE file SET sha256 = ?2, size = ?3, mtime = ?4 WHERE rel_path = ?1 AND sha256 = ?5 \
             AND NOT EXISTS (SELECT 1 FROM vault_op WHERE item_id = ?6)",
            params![
                old.rel_path.as_os_str().as_bytes(),
                &old.sha256[..],
                old.size as i64,
                old.mtime_ns,
                &new.sha256[..],
                item
            ],
        )
        .map(drop)
        .map_err(sql)
    })
}

fn refresh_in(
    c: &mut Connection,
    item: i64,
    old: &FileRef,
    new: &FileRef,
    found: &Found,
) -> Result<Option<bool>, Error> {
    let tx = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let file: Option<(i64, bool, bool)> = tx
        .query_row(
            "SELECT f.id, i.kind = 'video', v.id = coalesce(i.current_version_id, \
               (SELECT id FROM version WHERE item_id = i.id AND seq = 0)) \
             FROM item i JOIN version v ON v.item_id = i.id JOIN file f ON f.id = v.file_id \
             WHERE i.id = ?1 AND i.trashed_at IS NULL AND f.rel_path = ?2 AND f.sha256 = ?3 AND f.size = ?4 \
             AND f.mtime = ?5 AND NOT EXISTS (SELECT 1 FROM vault_op WHERE item_id = i.id)",
            params![
                item,
                old.rel_path.as_os_str().as_bytes(),
                &old.sha256[..],
                old.size as i64,
                old.mtime_ns
            ],
            |r| Ok((r.get(0)?, r.get::<_, Option<bool>>(1)? == Some(true), r.get(2)?)),
        )
        .optional()
        .map_err(sql)?;
    let Some((file, video, current)) = file else {
        return Ok(None);
    };
    // A photo stays a photo: its item can be a frame of a burst.
    let other = Err("another program put a file of another kind in its place".to_owned());
    let probe = match found {
        Found::Same => {
            tx.execute(
                "UPDATE file SET mtime = ?2 WHERE id = ?1",
                [file, new.mtime_ns],
            )
            .map_err(sql)?;
            tx.commit().map_err(sql)?;
            return Ok(Some(false));
        }
        Found::New(Ok(p)) if (p.kind == super::MediaKind::Video) != video => Some(&other),
        Found::New(p) => Some(p),
        Found::Unread => None,
    };
    let (format, state, reason, phash) = match probe.map(decoded) {
        Some((format, state, reason, phash)) => (Some(format), Some(state), reason, phash),
        None => (None, None, None, None),
    };
    let probe = probe.and_then(|p| p.as_ref().ok());
    let [offset, len, still_us] = part(probe, new.size).unwrap_or_default();
    tx.execute(
        "UPDATE file SET size = ?2, mtime = ?3, sha256 = ?4, format = coalesce(?5, format), state = coalesce(?6, state), \
         fail_reason = CASE WHEN ?6 IS NULL THEN fail_reason ELSE ?7 END, phash = ?8, \
         motion_offset = ?9, motion_len = ?10, motion_still_us = ?11 WHERE id = ?1",
        params![
            file,
            new.size as i64,
            new.mtime_ns,
            &new.sha256[..],
            format,
            state,
            reason,
            phash,
            offset,
            len,
            still_us
        ],
    )
    .map_err(sql)?;
    let info = probe.map(|p| &p.info);
    let side = |v: Option<u32>| v.filter(|v| *v > 0);
    let ms = info.and_then(|i| i.video.as_ref()?.duration_ms);
    tx.execute(
        "UPDATE item SET changed = 1, width = coalesce(?2, width), height = coalesce(?3, height), \
         duration = coalesce(?4, duration) WHERE id = ?1 AND ?5",
        params![
            item,
            side(info.map(|i| i.size.width)),
            side(info.map(|i| i.size.height)),
            ms.map(|ms| ms as f64 / 1000.0),
            current
        ],
    )
    .map_err(sql)?;
    let used = tx
        .prepare("SELECT 1 FROM file WHERE sha256 = ?1")
        .and_then(|mut s| s.exists([&old.sha256[..]]))
        .map_err(sql)?;
    let now = db::now_ms();
    tx.execute(
        "INSERT OR IGNORE INTO imported_hash (sha256, first_import_ts, item_id) VALUES (?1, ?2, ?3)",
        params![&new.sha256[..], now, item],
    )
    .map_err(sql)?;
    // Two items that both had these bytes before a change: the hash belongs to none, so a lock of one of them does not delete the
    // rows of the other one from a backup.
    tx.execute(
        "INSERT INTO imported_hash (sha256, first_import_ts, item_id) VALUES (?1, ?2, ?3) \
         ON CONFLICT (sha256) DO UPDATE SET item_id = \
           CASE WHEN ?4 OR ifnull(item_id, ?3) = ?3 THEN ?3 END",
        params![&old.sha256[..], now, item, used],
    )
    .map_err(sql)?;
    tx.commit().map_err(sql)?;
    Ok(Some(!used))
}

/// The file row of a record and its `imported_hash` row (LIB-016). Gives the file id.
fn insert_file(tx: &Connection, r: &Record, item: i64, now: i64) -> Result<i64, Error> {
    let name = Path::new(std::ffi::OsStr::from_bytes(&r.rel))
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (format, state, reason, phash) = decoded(&r.probe);
    let [offset, len, still_us] = part(r.probe.as_ref().ok(), r.size).unwrap_or_default();
    tx.prepare_cached(
        "INSERT INTO file (rel_path, name, size, mtime, sha256, format, state, fail_reason, phash, motion_offset, \
         motion_len, motion_still_us) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
    )
    .and_then(|mut s| {
        s.execute(params![
            r.rel,
            name,
            r.size as i64,
            r.mtime_ns,
            &r.sha[..],
            format,
            state,
            reason,
            phash,
            offset,
            len,
            still_us
        ])
    })
    .map_err(sql)?;
    let file = tx.last_insert_rowid();
    // *Import anyway* of a "deleted before" file keeps the first import time of the hash.
    tx.prepare_cached(
        "INSERT INTO imported_hash (sha256, first_import_ts, item_id) VALUES (?1, ?2, ?3) \
         ON CONFLICT (sha256) DO UPDATE SET item_id = excluded.item_id WHERE item_id IS NULL",
    )
    .and_then(|mut s| s.execute(params![&r.sha[..], now, item]))
    .map_err(sql)?;
    Ok(file)
}

/// IMP-018: the file of `r` as the next version of `item`. The current version stays. Gives the file id.
///
/// LIB-050: with `first`, the file is the JPEG of a RAW file. It becomes the original, and the RAW file gets the next
/// number. The JPEG becomes the current version when the RAW file was it: a version that the user chose stays.
///
/// The next `seq` is one more than the highest one that has a free number above it. That is the highest one of the item,
/// but a crafted row (B7) can have the highest integer.
fn insert_version(
    tx: &Connection,
    r: &Record,
    item: i64,
    now: i64,
    first: bool,
) -> Result<i64, Error> {
    let file = insert_file(tx, r, item, now)?;
    let next: i64 = tx
        .prepare_cached(
            "SELECT coalesce((SELECT v.seq + 1 FROM version v WHERE v.item_id = ?1 AND v.seq < 9223372036854775807 \
             AND NOT EXISTS (SELECT 1 FROM version n WHERE n.item_id = ?1 AND n.seq = v.seq + 1) \
             ORDER BY v.seq DESC LIMIT 1), 0)",
        )
        .and_then(|mut s| s.query_row([item], |r| r.get(0)))
        .map_err(sql)?;
    let seq = if first { 0 } else { next };
    if first {
        tx.execute(
            "UPDATE version SET seq = ?2 WHERE item_id = ?1 AND seq = 0",
            [item, next],
        )
        .map_err(sql)?;
    }
    tx.prepare_cached(
        "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, ?2, ?3, ?4)",
    )
    .and_then(|mut s| s.execute(params![item, seq, file, now]))
    .map_err(sql)?;
    if first {
        let version = tx.last_insert_rowid();
        let size = r.probe.as_ref().ok().map(|p| p.info.size);
        let side = |v: Option<u32>| v.filter(|v| *v > 0);
        // The item has the size of the picture that it shows.
        tx.execute(
            "UPDATE item SET current_version_id = ?2, width = coalesce(?4, width), height = coalesce(?5, height) \
             WHERE id = ?1 AND (current_version_id IS NULL \
             OR current_version_id = (SELECT id FROM version WHERE item_id = ?1 AND seq = ?3))",
            params![
                item,
                version,
                next,
                side(size.map(|s| s.width)),
                side(size.map(|s| s.height))
            ],
        )
        .map_err(sql)?;
    }
    db::refresh_fts(tx, item).map_err(|e| Error::new(Kind::Database, e.to_string()))?;
    Ok(file)
}

/// The item of `r`, its original version and its file. Gives the item id and the file id.
fn insert_item(tx: &Connection, r: &Record, now: i64) -> Result<(i64, i64), Error> {
    let probe = r.probe.as_ref().ok();
    let info = probe.map(|p| &p.info);
    let (capture_ts, known) = capture(probe, r.mtime_ns);
    let nonzero = |v: Option<u32>| v.filter(|v| *v > 0);
    let camera = match info
        .and_then(|i| i.model.as_deref())
        .filter(|m| !m.is_empty())
    {
        Some(model) => Some(named_id(
            tx,
            "camera",
            info.and_then(|i| i.make.as_deref()).unwrap_or(""),
            model,
        )?),
        None => None,
    };
    let lens = match info
        .and_then(|i| i.lens.as_deref())
        .filter(|m| !m.is_empty())
    {
        Some(model) => Some(named_id(tx, "lens", "", model)?),
        None => None,
    };
    let gps = info
        .and_then(|i| i.gps)
        .filter(|g| (-90.0..=90.0).contains(&g.lat) && (-180.0..=180.0).contains(&g.lon));
    let kind = match probe.map(|p| p.kind) {
        Some(super::MediaKind::Video) => "video",
        None if super::video_name(std::ffi::OsStr::from_bytes(&r.rel)) => "video",
        _ => "photo",
    };
    // The proto check bounds the length.
    let duration = info
        .and_then(|i| i.video.as_ref()?.duration_ms)
        .map(|ms| ms as f64 / 1000.0);
    let frame = super::Frame::of(probe);
    // A burst identifier is the better evidence.
    let single = frame.burst.is_none() && info.is_some_and(|i| i.single_shot);
    tx.prepare_cached(
        "INSERT INTO item (kind, capture_ts, date_known, day, width, height, camera_id, lens_id, exposure_time, \
         f_number, iso, focal_length, lat, lon, subsec_ms, seq_no, camera_burst, duration, unseen, burst_fixed) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)",
    )
    .and_then(|mut s| {
        s.execute(params![
            kind,
            capture_ts,
            known,
            capture_ts.div_euclid(86_400),
            nonzero(info.map(|i| i.size.width)),
            nonzero(info.map(|i| i.size.height)),
            camera,
            lens,
            ratio(info.and_then(|i| i.exposure_time)),
            ratio(info.and_then(|i| i.f_number)),
            nonzero(info.and_then(|i| i.iso)),
            ratio(info.and_then(|i| i.focal_length)),
            gps.map(|g| g.lat),
            gps.map(|g| g.lon),
            frame.subsec,
            frame.seq,
            frame.burst,
            duration,
            r.unseen,
            single,
        ])
    })
    .map_err(sql)?;
    let item = tx.last_insert_rowid();
    let file = insert_file(tx, r, item, now)?;
    tx.prepare_cached(
        "INSERT INTO version (item_id, seq, file_id, created_ts) VALUES (?1, 0, ?2, ?3)",
    )
    .and_then(|mut s| s.execute(params![item, file, now]))
    .map_err(sql)?;
    let version = tx.last_insert_rowid();
    tx.prepare_cached("UPDATE item SET current_version_id = ?2 WHERE id = ?1")
        .and_then(|mut s| s.execute(params![item, version]))
        .map_err(sql)?;
    db::refresh_fts(tx, item).map_err(|e| Error::new(Kind::Database, e.to_string()))?;
    Ok((item, file))
}

/// What the recovery did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Recovery {
    /// Journal rows whose import was undone: the temp file is gone, the source stays.
    pub rolled_back: usize,
    /// Journal rows whose import was finished: the library file got its rows.
    pub finished: usize,
    /// Journal rows with a path or a value that failed the check. Each is in the log, and no file operation used it.
    pub refused: usize,
    /// Files that the recovery removed from `.vernicia/tmp`.
    pub temps_removed: usize,
    /// Library paths of refused rows whose final name has an entry, each one time, at most 100. The recovery did not
    /// record it, and the journal row is gone: this list is the only trace for the owner. Show a path with
    /// [`shown`]: it can have control characters.
    pub unrecorded: Vec<PathBuf>,
    /// The number of other such paths that are not in `unrecorded`.
    pub unrecorded_more: usize,
    /// Journal rows that wait for the next recovery: a file system call failed, no helper gave a verdict on their file,
    /// or the probes before them took too long. Nothing of them is undone, and their job stays open.
    pub waiting: usize,
    /// The path and the cause of the first row of `waiting`, with control characters escaped. A row with a file system
    /// error goes before a row with another cause.
    pub waiting_why: String,
    /// True when the cause in `waiting_why` is a file system error, which the owner can remove.
    pub waiting_io: bool,
    /// LIB-047: the library paths of files of `finished` whose video part is damaged, each with the reason, at most
    /// 100. Each is a normal photo. Show a path with [`shown`], and the reason as plain text.
    pub parts: Vec<(PathBuf, String)>,
    /// The number of other such files that are not in `parts`.
    pub parts_more: usize,
}

/// Why the recovery did not finish or undo a journal row.
#[derive(Debug)]
enum Stop {
    /// The row failed a check. The journal row goes.
    Refused(String),
    /// A file system call or a probe failed for a reason that can go away. The journal row stays for the next recovery.
    /// `io`: a file system call failed.
    Waits { why: String, io: bool },
}

/// The [`Stop`] of a row with no file system error that waits because of `why`.
fn later(why: impl Into<String>) -> Stop {
    let why = why.into();
    Stop::Waits { why, io: false }
}

impl From<String> for Stop {
    fn from(why: String) -> Self {
        Self::Refused(why)
    }
}

impl From<&str> for Stop {
    fn from(why: &str) -> Self {
        Self::Refused(why.into())
    }
}

/// The [`Stop`] of a failed file system call. These errors tell about the path or its entry, and a later try gives them
/// again: the row is refused. Each other error, for example `EACCES` or `EIO`, tells nothing about the file.
fn io_stop(what: &str, e: std::io::Error) -> Stop {
    let why = format!("{what}: {e}");
    match Errno::from_io_error(&e) {
        None
        | Some(
            Errno::NOENT
            | Errno::NOTDIR
            | Errno::ISDIR
            | Errno::EXIST
            | Errno::LOOP
            | Errno::NAMETOOLONG
            | Errno::INVAL
            // The temp folder and the final folder are on two file systems, or the file can have no more names.
            | Errno::XDEV
            | Errno::MLINK,
        ) => Stop::Refused(why),
        Some(_) => Stop::Waits { why, io: true },
    }
}

/// The probe time that is left for a recovery, the journal rows whose probe gave no verdict, and the files of
/// [`Recovery::parts`] with the number of the others.
struct Probes {
    left: Duration,
    no_verdict: Vec<i64>,
    parts: Vec<(PathBuf, String)>,
    parts_more: usize,
}

/// A path or a name from a hostile source for a log line or a report note: control characters, bidi controls and
/// bytes that are not UTF-8 are escaped (`\n`, `\u{202e}`, `\xff`). Quotes stay: `Ann's Photos` is a usual name.
pub fn shown(bytes: &[u8]) -> String {
    let mut out = String::new();
    for c in bytes.utf8_chunks() {
        // `escape_debug` puts a backslash before each quote, and no other quote is in its output.
        let text = c.valid().escape_debug().to_string();
        out.push_str(&text.replace("\\'", "'").replace("\\\"", "\""));
        for b in c.invalid() {
            out.push_str(&format!("\\x{b:02x}"));
        }
    }
    out
}

struct Op {
    id: i64,
    job: i64,
    temp: Option<Vec<u8>>,
    final_path: Option<Vec<u8>>,
    sha: Option<Vec<u8>>,
    step: String,
    /// A path is longer than [`fsx::DB_PATH_MAX`]. SQL checks the length, so a long path is never loaded.
    long: bool,
    kind: String,
    file_op: Option<i64>,
    stack_item: Option<i64>,
    /// Null in a row of schema version 1.
    size: Option<u64>,
}

/// IMP-011: finishes or undoes each unfinished import job, then removes each file in `.vernicia/tmp`. Call it after
/// [`Db::open_at`] and before an import starts, on a thread that is not the UI thread. While an import or a recovery of
/// the same library runs, also in another process, it does nothing: the next open tries again.
pub fn recover(db: &Db, media: &dyn Media) -> Result<Recovery, Error> {
    recover_job(db, media, None)
}

/// [`recover`] for the job `job`, or for each unfinished job.
pub(super) fn recover_job(db: &Db, media: &dyn Media, job: Option<i64>) -> Result<Recovery, Error> {
    recover_within(db, media, job, PROBE_TIME_MAX)
}

/// [`recover_job`] with the time that its probes can take together.
fn recover_within(
    db: &Db,
    media: &dyn Media,
    job: Option<i64>,
    probe_time: Duration,
) -> Result<Recovery, Error> {
    let lib = db.library().to_owned();
    let lib_fd = fsx::open_root(&lib)
        .map_err(|e| Error::new(Kind::Library, format!("{}: {e}", lib.display())))?;
    let tmp =
        fsx::tmp_dir(lib_fd.as_fd(), db).map_err(|e| Error::new(Kind::Library, e.to_string()))?;
    // The end of an import has the lock of the import.
    let _lock = match job {
        Some(_) => None,
        None => match db::dir_lock(&tmp, LOCK_WAIT) {
            Err(Errno::WOULDBLOCK) => {
                log(
                    Level::Warn,
                    "import",
                    "another window or process imports into this library: the next open does the recovery",
                );
                return Ok(Recovery::default());
            }
            // A file system with no flock: the recovery runs without the lock.
            lock => lock.ok(),
        },
    };
    // Only the rows at `verified` and `renamed` read a file, so only they are read and capped. The other rows are
    // only counted.
    let (undone, recorded, done, open, ops) = write(db, move |c| {
        // A finished row with an empty temp path was counted by an earlier recovery, which kept it for a sidecar.
        let (undone, recorded, done, open): (i64, i64, i64, i64) = c
            .query_row(
                "SELECT coalesce(sum(o.step IN ('planned', 'copied', 'flushed')), 0), \
                 coalesce(sum(o.step IN ('recorded', 'source_deleted')), 0), \
                 coalesce(sum(o.step IN ('recorded', 'source_deleted') AND coalesce(length(o.temp_path), 1) > 0), 0), \
                 coalesce(sum(o.step IN ('verified', 'renamed')), 0) \
                 FROM import_op o JOIN import_job j ON j.id = o.job_id \
                 WHERE j.ended_ts IS NULL AND (?1 IS NULL OR j.id = ?1)",
                [job],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .map_err(sql)?;
        // B7: `length` of a BLOB reads no content, so a path longer than the cap is never loaded.
        let mut s = c
            .prepare(
                "SELECT o.id, o.job_id, CASE WHEN length(o.temp_path) <= ?3 THEN o.temp_path END, \
                 CASE WHEN length(o.final_path) <= ?3 THEN o.final_path END, \
                 CASE WHEN length(o.sha256) = 32 THEN o.sha256 END, o.step, \
                 coalesce(length(o.temp_path) > ?3, 0) OR coalesce(length(o.final_path) > ?3, 0), \
                 o.kind, o.file_op, o.stack_item, o.size FROM import_op o JOIN import_job j ON j.id = o.job_id \
                 WHERE j.ended_ts IS NULL AND (?1 IS NULL OR j.id = ?1) \
                 AND o.step IN ('verified', 'renamed') ORDER BY o.id LIMIT ?2",
            )
            .map_err(sql)?;
        let ops = s
            .query_map(
                params![job, RECOVERY_ROWS_MAX as i64, fsx::DB_PATH_MAX as i64],
                |r| {
                    Ok(Op {
                        id: r.get(0)?,
                        job: r.get(1)?,
                        temp: r.get(2)?,
                        final_path: r.get(3)?,
                        sha: r.get(4)?,
                        step: r.get(5)?,
                        long: r.get(6)?,
                        kind: r.get(7)?,
                        file_op: r.get(8)?,
                        stack_item: r.get(9)?,
                        size: r.get::<_, Option<i64>>(10)?.map(|s| s as u64),
                    })
                },
            )
            .map_err(sql)?
            .collect::<Result<Vec<_>, _>>()
            .map_err(sql)?;
        Ok((undone, recorded, done, open, ops))
    })?;
    // These rows need a search of their path, also a row that an earlier recovery counted. The job stays open for a
    // later start.
    if recorded + open > 0 {
        refuse_long_paths(db)?;
    }
    let over = (open as usize).saturating_sub(ops.len());
    if over > 0 {
        log(
            Level::Error,
            "import",
            &format!(
                "more than {RECOVERY_ROWS_MAX} unfinished import journal rows at verified or renamed: {over} rows \
                 refused, no file operation"
            ),
        );
    }
    let mut out = Recovery {
        rolled_back: undone as usize,
        finished: done as usize,
        refused: over,
        ..Recovery::default()
    };
    let mut seen = HashSet::new();
    // The job and the id of each file row and version row that this recovery undid.
    let mut undone = HashSet::new();
    let mut listed = HashSet::new();
    let mut probes = Probes {
        left: probe_time,
        no_verdict: Vec::new(),
        parts: Vec::new(),
        parts_more: 0,
    };
    let reader = db.reader().ok();
    // The items that this recovery recorded for file rows.
    let mut items = Vec::new();
    // The rows at `waiting`, the same rows with the rows of their files, and the temp files that they need.
    let mut waits = HashSet::new();
    let mut kept = HashSet::new();
    let mut kept_temps = HashSet::new();
    for op in ops {
        let r = if op.file_op.is_some_and(|f| waits.contains(&f)) {
            Err(later("the file of the sidecar waits"))
        } else {
            match undone_sidecar(db, reader.as_deref(), lib_fd.as_fd(), &op, &undone) {
                Ok(true) => Ok(None),
                Ok(false) => recover_op(
                    db,
                    media,
                    lib_fd.as_fd(),
                    tmp.as_fd(),
                    &op,
                    &mut seen,
                    &mut probes,
                ),
                Err(stop) => Err(stop),
            }
        };
        // A final path of a refused row that passed the check and has an entry with no row of a live item: the owner
        // gets the path. When that is not known, the row waits.
        let r = match (r, op.final_path.as_deref().and_then(fsx::db_rel)) {
            (Err(Stop::Refused(why)), Some(rel)) if !listed.contains(rel) => {
                match unrecorded(reader.as_deref(), lib_fd.as_fd(), rel) {
                    Err(waits @ Stop::Waits { .. }) => Err(waits),
                    Ok(true) => {
                        listed.insert(rel.to_owned());
                        if out.unrecorded.len() < UNRECORDED_MAX {
                            out.unrecorded.push(rel.to_owned());
                        } else {
                            out.unrecorded_more += 1;
                        }
                        Err(Stop::Refused(why))
                    }
                    Ok(false) | Err(Stop::Refused(_)) => Err(Stop::Refused(why)),
                }
            }
            (r, _) => r,
        };
        match r {
            Ok(Some(item)) => {
                out.finished += 1;
                items.extend(item);
            }
            Ok(None) => {
                out.rolled_back += 1;
                if op.kind != "sidecar" {
                    undone.insert((op.job, op.id));
                }
            }
            Err(Stop::Waits { why, io }) => {
                let path = op.final_path.as_deref().map(shown).unwrap_or_default();
                log(
                    Level::Warn,
                    "import",
                    &format!(
                        "journal row {} waits for the next start: {path}: {why}",
                        op.id
                    ),
                );
                if out.waiting == 0 || (io && !out.waiting_io) {
                    out.waiting_io = io;
                    out.waiting_why = format!("{path}: {why}");
                }
                out.waiting += 1;
                waits.insert(op.id);
                kept.insert(op.id);
                kept.extend(op.file_op);
                kept_temps.extend(op.temp);
            }
            Err(Stop::Refused(why)) => {
                out.refused += 1;
                log(
                    Level::Error,
                    "import",
                    &format!(
                        "journal row {} refused, no file operation: {why} (temp {:?}, final {:?})",
                        op.id,
                        op.temp.as_deref().map(shown),
                        op.final_path.as_deref().map(shown),
                    ),
                );
            }
        }
        failpoint!("recovery-after-row");
    }
    (out.parts, out.parts_more) = (probes.parts, probes.parts_more);
    // Before the database write: a full disk can make it fail, and the temp files must go.
    out.temps_removed = sweep(tmp.as_fd(), job, &kept_temps);
    // LIB-046: the items that this recovery recorded go into bursts. At the start (no `job`), also the items of each
    // recorded row: the import groups its items before the end of its job, so a crash before that leaves them here.
    // One query for all rows: it reads at most RECORDED_ROWS_MAX rows, each path one time, and each item one time.
    let grouped = write(db, move |c| {
        if job.is_none() {
            let rows: i64 = c
                .query_row(
                    &format!("SELECT count(*) FROM (SELECT 1 {RECORDED_ROWS} LIMIT ?1)"),
                    [RECORDED_ROWS_MAX as i64 + 1],
                    |r| r.get(0),
                )
                .map_err(sql)?;
            if rows as usize > RECORDED_ROWS_MAX {
                log(
                    Level::Error,
                    "import",
                    &format!(
                        "more than {RECORDED_ROWS_MAX} recorded import journal rows: the items of the other rows \
                         are not grouped into bursts"
                    ),
                );
            }
            let mut s = c.prepare(&recorded_items()).map_err(sql)?;
            let mut rows = s.query([RECORDED_ROWS_MAX as i64]).map_err(sql)?;
            while let Some(r) = rows.next().map_err(sql)? {
                items.push(r.get::<_, i64>(0).map_err(sql)?);
            }
            drop(rows);
            drop(s);
            // Before the grouping: a set that another program wrote must not stop it.
            if let Err(e) = repair_bursts(c) {
                log(
                    Level::Error,
                    "import",
                    &format!("the burst sets are not repaired: {e}"),
                );
            }
        }
        bursts(c, items)
    });
    if let Err(e) = grouped {
        log(
            Level::Error,
            "import",
            &format!("the burst pictures of an unfinished import are not grouped: {e}"),
        );
    }
    write(db, move |c| {
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let json = |ids: &[i64]| {
            let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
            format!("[{}]", ids.join(","))
        };
        tx.execute(
            "DELETE FROM import_op WHERE job_id IN \
             (SELECT id FROM import_job WHERE ended_ts IS NULL AND (?1 IS NULL OR id = ?1)) \
             AND id NOT IN (SELECT value FROM json_each(?2))",
            params![job, json(&Vec::from_iter(kept))],
        )
        .map_err(sql)?;
        if !probes.no_verdict.is_empty() {
            tx.execute(TO_THE_END, [json(&probes.no_verdict)])
                .map_err(sql)?;
        }
        // Only the rows of a waiting sidecar are left. The next recovery does not count its finished file again.
        tx.execute(
            "UPDATE import_op SET temp_path = x'' WHERE step IN ('recorded', 'source_deleted') AND job_id IN \
             (SELECT id FROM import_job WHERE ended_ts IS NULL AND (?1 IS NULL OR id = ?1))",
            [job],
        )
        .map_err(sql)?;
        tx.execute(
            "DELETE FROM import_job WHERE ended_ts IS NULL AND (?1 IS NULL OR id = ?1) \
             AND id NOT IN (SELECT job_id FROM import_op)",
            [job],
        )
        .map_err(sql)?;
        tx.commit().map_err(sql)
    })?;
    Ok(out)
}

/// Gives the journal rows `?1` and the rows of their sidecars new ids behind all other rows, in the same order. The
/// next recovery reads the other rows first. B7: no change when a crafted id leaves no room.
const TO_THE_END: &str = "WITH moved AS MATERIALIZED (
         SELECT id AS old, (SELECT max(id) FROM import_op) + row_number() OVER (ORDER BY id) AS new FROM import_op
         WHERE id IN (SELECT value FROM json_each(?1)) OR file_op IN (SELECT value FROM json_each(?1)))
     UPDATE import_op SET id = moved.new, file_op = (SELECT f.new FROM moved f WHERE f.old = import_op.file_op)
     FROM moved WHERE import_op.id = moved.old AND (SELECT max(new) FROM moved) < 1 << 62";

/// The sha256 of each file of another open job that waits in the library folder with no file row: the final path has
/// a file of the size of the journal. A new import of the same file must not make a second copy.
pub(super) fn waiting(
    c: &Connection,
    lib: BorrowedFd<'_>,
    job: i64,
) -> Result<HashSet<[u8; 32]>, Error> {
    let mut s = c
        .prepare(
            "SELECT o.sha256, o.final_path, o.size FROM import_job j JOIN import_op o ON o.job_id = j.id \
             WHERE j.ended_ts IS NULL AND j.id <> ?1 AND o.kind <> 'sidecar' AND o.step IN ('verified', 'renamed') \
             AND length(o.sha256) = 32 AND length(o.final_path) <= ?2 LIMIT ?3",
        )
        .map_err(sql)?;
    let args = params![job, fsx::DB_PATH_MAX as i64, RECOVERY_ROWS_MAX as i64];
    let rows = s.query_map(args, |r| {
        let path: Vec<u8> = r.get(1)?;
        let there = fsx::db_rel(&path).and_then(|p| stat(lib, p).ok().flatten());
        let size: Option<i64> = r.get(2)?;
        let waits = there.is_some_and(|st| size.is_none_or(|s| s == st.st_size));
        Ok(waits.then_some(r.get(0)?))
    });
    let rows = rows.map_err(sql)?.filter_map(Result::transpose);
    rows.collect::<Result<_, _>>().map_err(sql)
}

/// The wait of the recovery and of an import for the lock of `.vernicia/tmp`.
pub(super) const LOCK_WAIT: Duration = Duration::from_secs(1);

/// The most journal rows at `recorded` or `source_deleted` that the recovery at the start reads for the grouping. A
/// crash of a larger import leaves the items of the other rows out of the bursts.
const RECORDED_ROWS_MAX: usize = 100_000;

/// The file rows at `recorded` or `source_deleted` of each unfinished job.
const RECORDED_ROWS: &str = "FROM import_op o JOIN import_job j ON j.id = o.job_id \
     WHERE j.ended_ts IS NULL AND o.kind = 'file' AND o.step IN ('recorded', 'source_deleted')";

/// The items of the first `?1` rows of [`RECORDED_ROWS`], each one time. B7: many rows can have one final path, and
/// many versions one file. `IN` reads each path one time, and `DISTINCT` gives each item one time, so the work grows
/// with the count of rows and versions, not with their product.
fn recorded_items() -> String {
    format!(
        "SELECT DISTINCT v.item_id FROM file f JOIN version v ON v.file_id = f.id \
         WHERE f.rel_path IN (SELECT o.final_path {RECORDED_ROWS} LIMIT ?1)"
    )
}

/// The statements of [`repair_bursts`], in order. Each reads the sets, or the items in a set or with the mark 1
/// through an index, with one search of `burst` for each such item. Thus the work grows with the count of sets and
/// of items in a set, not with the count of all items.
const REPAIR: [&str; 5] = [
    // A set whose cover is not a frame of it out of the trash. The delete takes each frame out of it.
    "DELETE FROM burst WHERE NOT EXISTS (SELECT 1 FROM item WHERE id = burst.cover_id AND burst_id = burst.id \
     AND trashed_at IS NULL)",
    // A set with more frames than a burst can have (BURST_MAX), also in the trash.
    "DELETE FROM burst WHERE (SELECT count(*) FROM item WHERE burst_id = burst.id) > 1000",
    // An item in a set that does not exist.
    "UPDATE item SET burst_id = NULL WHERE burst_id IS NOT NULL \
     AND NOT EXISTS (SELECT 1 FROM burst WHERE id = item.burst_id)",
    "UPDATE item SET burst_frame = 0 WHERE burst_frame = 1 \
     AND (burst_id IS NULL OR id IS (SELECT cover_id FROM burst WHERE id = item.burst_id))",
    // Without `INDEXED BY`, the plan with no statistics scans the items: the index has no `burst_frame`.
    "UPDATE item INDEXED BY item_burst SET burst_frame = 1 WHERE burst_id IS NOT NULL AND burst_frame = 0 \
     AND id IS NOT (SELECT cover_id FROM burst WHERE id = item.burst_id)",
];

const _: () = assert!(
    super::group::BURST_MAX == 1000,
    "the second statement of REPAIR"
);

/// LIB-046: puts right the burst sets that another program changed, in one transaction. It deletes each set whose
/// cover is not a frame of it out of the trash, and each set with more than [`super::group::BURST_MAX`] frames. It
/// takes each item out of a set that does not exist. Then each frame that is not the cover of its set has
/// `burst_frame` 1, and each other item has 0. Thus such a set does not hide an item from the grid, and it does not
/// stop the grouping with a foreign key error.
fn repair_bursts(c: &mut Connection) -> Result<(), Error> {
    let tx = c
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    for s in REPAIR {
        tx.execute(s, []).map_err(sql)?;
    }
    tx.commit().map_err(sql)
}

/// The parent of the journal row `op`, from its columns. A sidecar: the file id of the library file of its file row,
/// when that has a file row. `Err` when the caller must refuse the row with no file operation:
///
/// - a sidecar whose parent is not a file row or a version row of the same job at `recorded` or `source_deleted`.
///   The recovery reads the rows in id order, so the row of the file is done before the row of its sidecar. The
///   sidecar of a file that the recovery undid does not come here ([`undone_with_file`]).
/// - a version whose item does not exist, or whose final path is not in the folder of the original of the item or in
///   `darktable_exported` below it. When the path of the original is not known (longer than [`fsx::DB_PATH_MAX`]
///   bytes), the final path must be in a `darktable_exported` folder, as the import puts it then.
fn parent(db: &Db, op: &Op) -> Result<Parent, String> {
    let r = db.reader().map_err(|e| e.to_string())?;
    match (op.kind.as_str(), op.file_op, op.stack_item) {
        ("file", None, None) => Ok(Parent::None),
        ("version", None, Some(item)) => {
            let original: Option<Option<Vec<u8>>> = r
                .query_row(
                    "SELECT (SELECT CASE WHEN length(f.rel_path) <= ?2 THEN f.rel_path END FROM version v \
                     JOIN file f ON f.id = v.file_id WHERE v.item_id = i.id ORDER BY v.seq LIMIT 1) \
                     FROM item i WHERE i.id = ?1",
                    params![item, fsx::DB_PATH_MAX as i64],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            let Some(original) = original else {
                return Err(format!("the item {item} of the version does not exist"));
            };
            let dir = op
                .final_path
                .as_deref()
                .and_then(fsx::db_rel)
                .and_then(Path::parent)
                .ok_or("the version has no final path")?;
            let exported = dir.file_name() == Some(std::ffi::OsStr::new(super::EXPORTED));
            let fits = match original
                .as_deref()
                .and_then(fsx::db_rel)
                .and_then(Path::parent)
            {
                Some(o) => dir == o || (exported && dir.parent() == Some(o)),
                None => exported,
            };
            if !fits {
                return Err(format!(
                    "the final path of the version is not in the folder of the original of item {item}"
                ));
            }
            Ok(Parent::Stack(item))
        }
        ("sidecar", Some(file_op), None) => {
            let file: Option<Option<i64>> = r
                .query_row(
                    "SELECT (SELECT f.id FROM file f WHERE f.rel_path = o.final_path) FROM import_op o \
                     WHERE o.id = ?1 AND o.job_id = ?2 AND o.kind IN ('file', 'version') \
                     AND o.step IN ('recorded', 'source_deleted')",
                    params![file_op, op.job],
                    |r| r.get(0),
                )
                .optional()
                .map_err(|e| e.to_string())?;
            file.map(Parent::Side)
                .ok_or_else(|| "the sidecar has no recorded file row of its job".into())
        }
        _ => Err("the kind and the parent columns do not agree".into()),
    }
}

/// True when the sidecar row `op` is undone: its own values pass the checks of [`recover_op`], and one of these is
/// true. The row gets no file operation: the sweep removes the temp file.
///
/// - Its `file_op` is a row of the same job in `undone`, and no file has its final name. The import gives the file its
///   name before the sidecar, so the sidecar has no name yet.
/// - Its final name has the sidecar row of a later import.
///
/// Each other sidecar row goes to [`recover_op`], which refuses it when its file has no row.
fn undone_sidecar(
    db: &Db,
    reader: Option<&Connection>,
    lib: BorrowedFd<'_>,
    op: &Op,
    undone: &HashSet<(i64, i64)>,
) -> Result<bool, Stop> {
    let good = op.kind == "sidecar"
        && !op.long
        && op.stack_item.is_none()
        && op.size.is_some()
        && op.sha.is_some()
        && op.temp.as_deref().and_then(fsx::db_temp).is_some();
    let Some(rel) = op
        .final_path
        .as_deref()
        .and_then(fsx::db_rel)
        .filter(|_| good)
    else {
        return Ok(false);
    };
    let with_file = op.file_op.is_some_and(|f| undone.contains(&(op.job, f)));
    if with_file && op.step == "verified" && stat(lib, rel)?.is_none() {
        return Ok(true);
    }
    let Some(c) = reader else { return Ok(false) };
    Ok(
        sidecar_taken(c, rel.as_os_str().as_bytes()).unwrap_or(false)
            && live_row_at(c, lib, rel).map_err(|e| io_stop("the trash folder", e.into()))?
            && (with_file || parent(db, op).is_ok()),
    )
}

/// The parent of a journal row ([`parent`]).
enum Parent {
    None,
    /// A version: the item of its stack.
    Stack(i64),
    /// A sidecar: the file id of its file, when its file has a file row.
    Side(Option<i64>),
}

/// The entry `rel` below the folder `root`, with no symlink follow. `None` only when no entry is there: the name or a
/// folder of the path does not exist, or a file is in the place of a folder. A symlink in the place of a folder is
/// refused: the open gives `ENOTDIR` for it too, and the file can be behind it.
fn stat(root: BorrowedFd<'_>, rel: &Path) -> Result<Option<rustix::fs::Stat>, Stop> {
    let at = |rel: &Path| {
        let (parent, name) = fsx::split(rel);
        fsx::open_dirs(root, parent, false)
            .and_then(|d| rustix::fs::statat(&d, name, AtFlags::SYMLINK_NOFOLLOW))
    };
    let is_link = |dir: &Path| {
        at(dir).is_ok_and(|st| FileType::from_raw_mode(st.st_mode) == FileType::Symlink)
    };
    match at(rel) {
        Ok(st) => Ok(Some(st)),
        Err(Errno::NOTDIR) if rel.ancestors().skip(1).any(is_link) => {
            Err("a symlink is in the place of a folder".into())
        }
        Err(Errno::NOENT | Errno::NOTDIR) => Ok(None),
        Err(e) => Err(io_stop("the state of the file is not known", e.into())),
    }
}

/// True when the library folder has an entry at `rel`, and no row of a live item has the path ([`live_row_at`]).
fn unrecorded(reader: Option<&Connection>, lib: BorrowedFd<'_>, rel: &Path) -> Result<bool, Stop> {
    if stat(lib, rel)?.is_none() {
        return Ok(false);
    }
    let live = reader.map_or(Ok(false), |c| live_row_at(c, lib, rel));
    live.map(|live| !live)
        .map_err(|e| io_stop("the trash folder", e.into()))
}

/// Gives a sidecar the library name `rel` from its temp file, as stage 5 does, when the temp file has the sha256
/// `sha`, one name and at most [`super::SIDECAR_MAX`] bytes. The new name must be the inode of the checked temp file.
/// The inode goes into `seen` before the hash: a second row of the same temp file is refused with no read. Gives the
/// device and inode.
fn place_temp(
    lib: BorrowedFd<'_>,
    tmp: BorrowedFd<'_>,
    temp: &std::ffi::OsStr,
    rel: &Path,
    sha: &[u8; 32],
    want: Option<u64>,
    seen: &mut HashSet<(u64, u64)>,
) -> Result<(u64, u64), Stop> {
    let fd = rustix::fs::openat(
        tmp,
        temp,
        rustix::fs::OFlags::RDONLY
            | rustix::fs::OFlags::NOFOLLOW
            | rustix::fs::OFlags::NONBLOCK
            | rustix::fs::OFlags::CLOEXEC,
        rustix::fs::Mode::empty(),
    )
    .map_err(|e| io_stop("the temp file", e.into()))?;
    let st = rustix::fs::fstat(&fd).map_err(|e| io_stop("the temp file", e.into()))?;
    #[allow(clippy::useless_conversion)]
    if FileType::from_raw_mode(st.st_mode) != FileType::RegularFile || u64::from(st.st_nlink) != 1 {
        return Err("the temp file is not a regular file with one name".into());
    }
    let id = fsx::file_id(&st);
    if !seen.insert(id) {
        return Err("another journal row has the same temp file".into());
    }
    let size = st.st_size as u64;
    if want.is_some_and(|w| w != size) {
        return Err("the temp file has another size than the journal".into());
    }
    let file = std::fs::File::from(fd);
    if fsx::sha256_max(&file, super::SIDECAR_MAX, &fsx::NO_CANCEL)
        .map_err(|e| io_stop("the temp file", e))?
        .0
        != *sha
    {
        return Err("the temp file has another sha256 than the journal".into());
    }
    let (parent, name) = fsx::split(rel);
    let dir =
        fsx::open_dirs(lib, parent, false).map_err(|e| io_stop("the day folder", e.into()))?;
    match fsx::place_file(tmp, temp, dir.as_fd(), name, id) {
        Ok(true) => Ok(id),
        Ok(false) => Err("another file has the final name".into()),
        Err(e) => Err(io_stop("the final name", e.into())),
    }
}

/// Finishes (`Some`) or undoes (`None`) one journal row. A finished file row gives the item that it got. An error is
/// a refusal, or the row waits ([`Stop`]): no file operation took place, except a name that [`place_temp`] gave before
/// a later check failed.
/// `seen` holds the library files that this recovery read: a second row of the same file is refused.
fn recover_op(
    db: &Db,
    media: &dyn Media,
    lib: BorrowedFd<'_>,
    tmp: BorrowedFd<'_>,
    op: &Op,
    seen: &mut HashSet<(u64, u64)>,
    probes: &mut Probes,
) -> Result<Option<Option<i64>>, Stop> {
    if op.long {
        return Err(format!("a path is longer than {} bytes", fsx::DB_PATH_MAX).into());
    }
    // Only a file row of schema version 1 has no size. Each sidecar and version row of the import has one.
    if op.size.is_none() && op.kind != "file" {
        return Err(format!("the {} row has no size", op.kind).into());
    }
    let temp = match &op.temp {
        Some(b) => Some(fsx::db_temp(b).ok_or("the temp path is not a name in .vernicia/tmp")?),
        None => None,
    };
    let final_path = match &op.final_path {
        Some(b) => Some(fsx::db_rel(b).ok_or("the final path is not a relative library path")?),
        None => None,
    };
    // Before each file operation: a row whose kind and parent columns do not agree is refused.
    let parent = parent(db, op)?;
    let unlink_temp = || {
        if let Some(t) = temp {
            let _ = rustix::fs::unlinkat(tmp, t, AtFlags::empty());
        }
    };
    let temp_stat = || temp.map_or(Ok(None), |t| stat(tmp, Path::new(t)));
    let final_stat = || final_path.map_or(Ok(None), |f| stat(lib, f));
    let linked = || -> Result<bool, Stop> {
        Ok(matches!((temp_stat()?, final_stat()?), (Some(a), Some(b))
            if FileType::from_raw_mode(a.st_mode) == FileType::RegularFile
                && fsx::file_id(&a) == fsx::file_id(&b)))
    };
    let sha = || -> Result<[u8; 32], String> {
        op.sha
            .as_deref()
            .and_then(|s| s.try_into().ok())
            .ok_or_else(|| "no sha256".into())
    };
    let mut placed = None;
    // The caller gives rows at `verified` and `renamed` only.
    if op.step == "verified" && !linked()? {
        let temp_exists = temp_stat()?.is_some();
        // With no hard links, the import renames the temp file: the temp name is gone and the final name is there.
        // A row whose new name failed its check is at `planned` again, so this never takes a file of another program.
        let renamed = !temp_exists && final_stat()?.is_some();
        match (renamed, &parent, final_path) {
            (true, _, _) => {}
            // A sidecar whose file is in the library gets its name now, so it stays with its file (IMP-017).
            (false, Parent::Side(Some(_)), Some(f)) if temp_exists => {
                placed = Some(place_temp(
                    lib,
                    tmp,
                    temp.unwrap_or_default(),
                    f,
                    &sha()?,
                    op.size,
                    seen,
                )?);
            }
            _ => {
                unlink_temp();
                return Ok(None);
            }
        }
    }
    let f = final_path.ok_or("no final path")?;
    let sha = sha()?;
    // The final file has one name, or two when the temp name is its second one. A third name is a link that another
    // program made, for example of a file outside the library.
    let links = if linked()? { 2 } else { 1 };
    let target = match parent {
        Parent::Side(Some(file)) => Target::Side(file),
        Parent::Side(None) => return Err("the file of the sidecar has no row".into()),
        Parent::Stack(item) => Target::File(Some(item)),
        Parent::None => Target::File(None),
    };
    let fin = Finish {
        rel: f,
        sha,
        size: op.size,
        op: op.id,
        links,
        target,
        placed,
    };
    let item = finish(db, media, lib, fin, seen, probes)?;
    unlink_temp();
    Ok(Some(item))
}

/// What [`finish`] records: a file, with the item of its stack for a version, or a sidecar of a file row.
enum Target {
    File(Option<i64>),
    Side(i64),
}

/// One library file for [`finish`]: its path, the sha256 and the size of the journal row `op`, its most names, what
/// to record, and the file that [`place_temp`] gave the name.
struct Finish<'a> {
    rel: &'a Path,
    sha: [u8; 32],
    size: Option<u64>,
    op: i64,
    links: u64,
    target: Target,
    placed: Option<(u64, u64)>,
}

/// Writes the rows of the library file `f.rel` when it has the sha256 `f.sha` and the size of the journal (when the
/// journal has one, checked before the read), it has at most `f.links` names, no other row of this recovery read it,
/// and no file row has its path. `f.placed` is in `seen` already. When `probes` has no time left, a file that needs a
/// probe waits. Gives the item of a new file row with no stack.
fn finish(
    db: &Db,
    media: &dyn Media,
    lib: BorrowedFd<'_>,
    f: Finish<'_>,
    seen: &mut HashSet<(u64, u64)>,
    probes: &mut Probes,
) -> Result<Option<i64>, Stop> {
    let Finish {
        rel,
        sha,
        size,
        op,
        links,
        target,
        placed,
    } = f;
    let (mut file, st) =
        fsx::open_file(lib, rel, None).map_err(|e| io_stop("the final file", e))?;
    #[allow(clippy::useless_conversion)]
    if u64::from(st.st_nlink) > links {
        return Err("the final file has a name that the import did not make".into());
    }
    let id = fsx::file_id(&st);
    if placed != Some(id) && !seen.insert(id) {
        return Err("another journal row has the same final file".into());
    }
    if size.is_some_and(|s| s != st.st_size as u64) {
        return Err("the final file has another size than the journal".into());
    }
    if matches!(target, Target::File(_)) && probes.left.is_zero() {
        return Err(later("the files before it took too long"));
    }
    // B7: a sidecar has at most SIDECAR_MAX bytes, so a larger file is not read to its end.
    let max = match target {
        Target::Side(_) => super::SIDECAR_MAX,
        Target::File(_) => u64::MAX,
    };
    let (got, read) = fsx::sha256_max(&mut file, max, &fsx::NO_CANCEL)
        .map_err(|e| io_stop("the final file", e))?;
    if got != sha {
        return Err("the final file has another sha256 than the journal".into());
    }
    let path = rel;
    let rel = rel.as_os_str().as_bytes().to_vec();
    let mtime_ns = fsx::mtime_ns(&st);
    let stack = match target {
        Target::Side(file_id) => {
            let s = SideRecord {
                rel,
                mtime_ns,
                sha,
                op: Some(op),
            };
            return call(db, move |c| {
                let tx = c
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(sql)?;
                if sidecar_taken(&tx, &s.rel)? {
                    return Err(Error::new(Kind::Database, "a sidecar row has the path"));
                }
                insert_side(&tx, file_id, &s)?;
                tx.commit().map_err(sql)
            })
            .map(|()| None)
            .map_err(|e| e.to_string().into());
        }
        Target::File(stack) => stack,
    };
    let start = Instant::now();
    let probe = super::probe(media, &file, fsx::split(path).1, probes.left);
    probes.left = probes.left.saturating_sub(start.elapsed());
    let probe = probe.map_err(|why| {
        probes.no_verdict.push(op);
        later(why.unwrap_or_else(|| {
            // A cancel, or the library closes: the other files wait, with no hash of each one.
            probes.left = Duration::ZERO;
            STOPPED.into()
        }))
    })?;
    let damaged = part(probe.as_ref().ok(), read).err();
    let rec = Record {
        rel,
        size: read,
        mtime_ns,
        sha,
        probe,
        op: Some(op),
        stack,
        unseen: !db.rebuilding(),
        sides: Vec::new(),
    };
    let item = call(db, move |c| {
        let (job, mut group) = job_of(c, op)?;
        record(c, vec![rec], Some(job), &mut group)
    })
    .map_err(|e| e.to_string())?
    .into_iter()
    .flatten()
    .next()
    .ok_or("a file row has the path")?;
    match damaged {
        Some(why) if probes.parts.len() < UNRECORDED_MAX => {
            probes.parts.push((path.to_owned(), why));
        }
        damaged => probes.parts_more += usize::from(damaged.is_some()),
    }
    Ok(stack.is_none().then_some(item))
}

/// Removes the files in `.vernicia/tmp`, without the temp paths `kept`. With `job`, only the files of that job: a row
/// of another open job can need its temp file. The files of an unlock stay: they can be the last readable copies, and only the
/// recovery of the locked pictures knows. Gives the number of removed files.
fn sweep(tmp: BorrowedFd<'_>, job: Option<i64>, kept: &HashSet<Vec<u8>>) -> usize {
    let Ok(dir) = rustix::fs::Dir::read_from(tmp) else {
        return 0;
    };
    let prefix = job.map_or(String::new(), |j| format!("{j}-"));
    let kept: HashSet<_> = kept
        .iter()
        .filter_map(|t| fsx::db_temp(t))
        .map(OsStrExt::as_bytes)
        .collect();
    // The names first: an unlink during the read of the folder can make the read skip an entry.
    let names: Vec<_> = dir
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_owned())
        .filter(|n| !matches!(n.to_bytes(), b"." | b".."))
        .filter(|n| !n.to_bytes().starts_with(fsx::VAULT_TEMP.as_bytes()))
        .filter(|n| n.to_bytes().starts_with(prefix.as_bytes()) && !kept.contains(n.to_bytes()))
        .collect();
    names
        .iter()
        .filter(|n| rustix::fs::unlinkat(tmp, n.as_c_str(), AtFlags::empty()).is_ok())
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A plain file of a stopped unlock stays for the recovery of the locked pictures. Control: a file of an import goes.
    #[test]
    fn the_sweep_keeps_the_files_of_an_unlock() {
        let tmp = std::env::temp_dir().join(format!("vernicia-sweep-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let (unlock, import) = (tmp.join("vault-00ff"), tmp.join("7-photo"));
        std::fs::write(&unlock, "bytes").unwrap();
        std::fs::write(&import, "bytes").unwrap();
        let dir = std::fs::File::open(&tmp).unwrap();
        assert_eq!(sweep(dir.as_fd(), None, &HashSet::new()), 1);
        assert!(unlock.exists() && !import.exists());
        std::fs::remove_dir_all(&tmp).unwrap();
    }
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// A media that reads no file: each file that the recovery records gets the failed mark.
    struct NoMedia;

    impl Media for NoMedia {
        fn probe(&self, _: &std::fs::File) -> Result<Probe, super::super::ProbeError> {
            Err(super::super::ProbeError::Unsupported)
        }
    }

    /// The SQLite virtual machine steps of `f` on `c`, in units of 100.
    fn steps<R>(c: &mut Connection, f: impl FnOnce(&mut Connection) -> R) -> (R, u64) {
        let n = Arc::new(AtomicU64::new(0));
        let m = Arc::clone(&n);
        c.progress_handler(
            100,
            Some(move || {
                m.fetch_add(1, Ordering::Relaxed);
                false
            }),
        )
        .unwrap();
        let r = f(c);
        c.progress_handler(100, None::<fn() -> bool>).unwrap();
        (r, n.load(Ordering::Relaxed))
    }

    /// A database in memory with each migration and the pragmas of the library.
    fn memory() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA foreign_keys = ON; PRAGMA recursive_triggers = ON;")
            .unwrap();
        for m in db::MIGRATIONS {
            c.execute_batch(m).unwrap();
        }
        c
    }

    /// The plan of `sql_text`: one line for each step.
    fn plan(c: &Connection, sql_text: &str) -> Vec<String> {
        let mut s = c
            .prepare(&format!("EXPLAIN QUERY PLAN {sql_text}"))
            .unwrap();
        let nulls = std::iter::repeat_n(rusqlite::types::Null, s.parameter_count());
        s.query_map(rusqlite::params_from_iter(nulls), |r| r.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn a_shown_name_keeps_its_quotes_and_no_control_character() {
        assert_eq!(shown(b"Ann's \"Photos\""), "Ann's \"Photos\"");
        // A backslash stays doubled, also before a quote.
        assert_eq!(shown(b"a\\'b\\n"), "a\\\\'b\\\\n");
        assert_eq!(shown("x\n\u{202e}y".as_bytes()), "x\\n\\u{202e}y");
        assert_eq!(shown(b"z\xff'"), "z\\xff'");
    }

    /// LIB-046: the reads of the library frames of a seed search an index: the camera and the capture second, or
    /// the burst identifier. No read scans the items.
    #[test]
    fn burst_reads_use_an_index() {
        let c = memory();
        let second = plan(&c, &format!("{COLS}{NEAR_SECOND}"));
        assert!(
            second.iter().any(|l| l.starts_with(
                "SEARCH i USING INDEX item_camera_time (camera_id=? AND capture_ts=?)"
            )),
            "{second:?}"
        );
        let tag = plan(&c, &format!("{COLS}{NEAR_TAG}"));
        assert!(
            tag.iter()
                .any(|l| l.starts_with("SEARCH i USING INDEX item_camera_burst (camera_burst=?)")),
            "{tag:?}"
        );
        for l in second.iter().chain(&tag) {
            assert!(!l.starts_with("SCAN"), "{l}");
        }
    }

    /// LIB-046, IMP-011: the repair of the burst sets at each start and the read of the recorded rows read no table of
    /// items, files or versions from start to end. The repair reads the sets, and the items in a set or with the mark 1
    /// through an index: a range search of `item_burst` or a scan of the partial index `item_burst_frame`. Each other
    /// read of an item or a set is a search.
    #[test]
    fn start_repair_scans_no_items() {
        let c = memory();
        for s in REPAIR {
            for l in plan(&c, s) {
                let item = l.starts_with("SEARCH item ")
                    || l.starts_with("SCAN item ") && l.ends_with("INDEX item_burst_frame");
                let other =
                    l == "SCAN burst" || l.starts_with("SEARCH burst ") || l.contains("SUBQUERY");
                assert!(item || other, "{s}: {l}");
            }
        }
        for l in plan(&c, &recorded_items()) {
            assert!(!["SCAN f", "SCAN v"].contains(&l.as_str()), "{l}");
        }
    }

    /// `n` items of one camera in one capture second, each with other milliseconds: a chain of one burst.
    fn same_second(c: &Connection, n: i64) -> Vec<i64> {
        c.execute(
            "INSERT OR IGNORE INTO camera (id, make, model) VALUES (1, 'M', 'C')",
            [],
        )
        .unwrap();
        let mut ids = Vec::new();
        for i in 0..n {
            c.execute(
                "INSERT INTO item (kind, capture_ts, date_known, day, camera_id, subsec_ms) \
                 VALUES ('photo', 1000, 1, 0, 1, ?1)",
                [i % 1000],
            )
            .unwrap();
            ids.push(c.last_insert_rowid());
        }
        ids
    }

    /// LIB-046: 1,000 and 3,000 seeds of one camera second. The grouping reads each key one time, so its work grows
    /// with the count of seeds. The control: 1,000 seeds make one burst, and 3,000 make none, as a burst has at most
    /// BURST_MAX frames.
    #[test]
    fn grouping_reads_each_key_once() {
        let mut c = memory();
        let ids = same_second(&c, 1000);
        let (sets, n1000) = steps(&mut c, |c| bursts(c, ids).unwrap());
        assert_eq!(sets.len(), 1, "{sets:?}");
        assert_eq!(sets[0].1, 1000);
        let mut c = memory();
        let ids = same_second(&c, 3000);
        let (sets, n3000) = steps(&mut c, |c| bursts(c, ids).unwrap());
        assert!(sets.is_empty(), "{sets:?}");
        eprintln!("grouping steps x100: 1000 seeds {n1000}, 3000 seeds {n3000}");
        // At most 2,000,000 steps, about 700 for each seed. A read of the window for each seed reads 1,000 rows for
        // each seed: about 29,000,000 steps for 1,000 seeds and 87,000,000 for 3,000 seeds.
        assert!(
            n1000 < 20_000 && n3000 < 20_000,
            "1000 seeds: {n1000}, 3000 seeds: {n3000}"
        );
    }

    /// IMP-011: the end of a job after a stop with many journal rows. The recovery finishes 200 rows at `renamed`
    /// in a job with 20,000 rows at `recorded`. Its work grows with the count of rows, not with their product. The
    /// control: the recovery finishes each row, so the count is not from a recovery that did nothing.
    #[test]
    fn recovery_of_a_large_job_is_linear() {
        let root =
            std::env::temp_dir().join(format!("vernicia-recovery-linear-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lib = root.join("lib");
        std::fs::create_dir_all(lib.join("2024/05/01")).unwrap();
        let db = Db::open_at(&lib, &root.join("state")).unwrap();
        let (renamed, recorded) = (200usize, 20_000usize);
        let mut rows = Vec::new();
        for i in 0..renamed {
            let bytes = format!("file {i}").into_bytes();
            let rel = format!("2024/05/01/r{i}.jpg");
            std::fs::write(lib.join(&rel), &bytes).unwrap();
            let sha = <sha2::Sha256 as sha2::Digest>::digest(&bytes).to_vec();
            rows.push((rel, sha, bytes.len() as i64));
        }
        let w = db
            .writer()
            .call(move |c| {
                let tx = c.transaction().unwrap();
                tx.execute(
                    "INSERT INTO import_job (id, source, mode, started_ts) VALUES (1, x'2f73', 'copy', 0)",
                    [],
                )
                .unwrap();
                for i in 0..recorded {
                    tx.execute(
                        "INSERT INTO import_op (job_id, source_path, final_path, step, size) \
                         VALUES (1, x'2f73', ?1, 'recorded', 1)",
                        [format!("2024/05/01/gone{i}.jpg").into_bytes()],
                    )
                    .unwrap();
                }
                for (i, (rel, sha, size)) in rows.into_iter().enumerate() {
                    tx.execute(
                        "INSERT INTO import_op (job_id, source_path, temp_path, final_path, sha256, step, size) \
                         VALUES (1, x'2f73', ?1, ?2, ?3, 'renamed', ?4)",
                        params![format!(".vernicia/tmp/1-{i}").into_bytes(), rel.into_bytes(), sha, size],
                    )
                    .unwrap();
                }
                tx.commit().unwrap();
            })
            .recv();
        w.unwrap();
        let n = Arc::new(AtomicU64::new(0));
        let m = Arc::clone(&n);
        db.writer()
            .call(move |c| {
                c.progress_handler(
                    100,
                    Some(move || {
                        m.fetch_add(1, Ordering::Relaxed);
                        false
                    }),
                )
                .unwrap()
            })
            .recv()
            .unwrap();
        let r = recover_job(&db, &NoMedia, Some(1)).unwrap();
        db.writer()
            .call(|c| c.progress_handler(100, None::<fn() -> bool>).unwrap())
            .recv()
            .unwrap();
        assert_eq!((r.finished, r.refused), (recorded + renamed, 0), "{r:?}");
        let n = n.load(Ordering::Relaxed);
        eprintln!("recovery steps x100: {n}");
        // A query of the job's rows for each finished row reads 200 x 20,200 rows.
        assert!(n < 200_000, "{n}");
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A media that keeps the content of each file that it gets. Each call takes some time. A file with the content
    /// `0` or `1` gets no verdict, the probe of `s` is stopped, and each other file is damaged.
    #[derive(Default)]
    struct Slow(std::sync::Mutex<String>);

    impl Media for Slow {
        fn probe(&self, f: &std::fs::File) -> Result<Probe, super::super::ProbeError> {
            let mut b = [0];
            std::os::unix::fs::FileExt::read_exact_at(f, &mut b, 0).unwrap();
            self.0.lock().unwrap().push(b[0].into());
            let start = Instant::now();
            while start.elapsed().is_zero() {}
            match b[0] {
                b'0' | b'1' => Err(super::super::ProbeError::NotDone("no helper".into())),
                b's' => Err(super::super::ProbeError::Stopped),
                _ => Err(super::super::ProbeError::Damaged("slow".into())),
            }
        }
    }

    /// IMP-011: with time for one probe, each recovery probes one file, and the others wait with no row and no failed
    /// mark. A file with no verdict goes behind the others with its sidecar. Thus each of the 5 files gets its probe in
    /// the first 5 recoveries, also when the first files never get a verdict. A probe that uses the time gets no second
    /// try. The control: with time left, one recovery probes each file, and a damaged file does not stop the probes.
    #[test]
    fn recovery_stops_slow_probes() {
        for (time, calls) in [
            (
                Duration::from_nanos(1),
                &["0", "1", "2", "3", "4", "0", "1"][..],
            ),
            (PROBE_TIME_MAX, &["0011234", "0011"]),
        ] {
            let (root, db) = temp_library("recovery-slow-probes");
            let mut sql_text = String::from(
                "INSERT INTO import_job (id, source, mode, started_ts) VALUES (1, x'2f73', 'copy', 0);",
            );
            let sha = |text: &str| -> String {
                <sha2::Sha256 as sha2::Digest>::digest(text)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect()
            };
            for i in 0..5 {
                std::fs::write(root.join(format!("lib/{i}.jpg")), i.to_string()).unwrap();
                sql_text += &format!(
                    "INSERT INTO import_op (id, job_id, source_path, final_path, sha256, step, size) \
                     VALUES ({i} + 1, 1, x'2f73', CAST('{i}.jpg' AS BLOB), x'{}', 'renamed', 1);",
                    sha(&i.to_string())
                );
            }
            std::fs::write(root.join("lib/0.jpg.xmp"), "side").unwrap();
            sql_text += &format!(
                "INSERT INTO import_op (id, job_id, source_path, final_path, sha256, step, size, kind, file_op) \
                 VALUES (6, 1, x'2f73', CAST('0.jpg.xmp' AS BLOB), x'{}', 'renamed', 4, 'sidecar', 1);",
                sha("side")
            );
            write(&db, sql_text);
            let count = |q: &str| -> i64 {
                let c = db.reader().unwrap();
                c.query_row(q, [], |r| r.get(0)).unwrap()
            };
            let mut finished = 0;
            for want in calls {
                let media = Slow::default();
                let r = recover_within(&db, &media, None, time).unwrap();
                assert_eq!(*media.0.lock().unwrap(), *want, "{r:?}");
                finished += want.chars().filter(|c| *c > '1').count();
                // The sidecar waits with its file.
                assert_eq!((r.waiting, r.refused), (6 - finished, 0), "{r:?}");
                assert_eq!(count("SELECT count(*) FROM file"), finished as i64);
                let side = "SELECT count(*) FROM import_op s JOIN import_op f ON f.id = s.file_op AND f.id < s.id \
                            WHERE f.final_path = CAST('0.jpg' AS BLOB)";
                assert_eq!(count(side), 1);
            }
            let failed =
                "SELECT count(*) FROM file WHERE state = 'failed' AND fail_reason = 'slow'";
            assert_eq!(count(failed), 3);
            drop(db);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// After a stopped probe, the recovery probes no other file. The stopped file goes behind the others, so a file
    /// that hangs each time does not hold them.
    #[test]
    fn a_stopped_probe_ends_the_probes() {
        let (root, db) = temp_library("recovery-stopped");
        let mut rows = String::from(
            "INSERT INTO import_job (id, source, mode, started_ts) VALUES (1, x'2f73', 'copy', 0);",
        );
        for text in ["s", "2", "3"] {
            std::fs::write(root.join(format!("lib/{text}.jpg")), text).unwrap();
            let sha: String = <sha2::Sha256 as sha2::Digest>::digest(text)
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            rows += &format!(
                "INSERT INTO import_op (job_id, source_path, final_path, sha256, step, size) \
                 VALUES (1, x'2f73', CAST('{text}.jpg' AS BLOB), x'{sha}', 'renamed', 1);"
            );
        }
        write(&db, rows);
        for (want, waiting) in [("s", 3), ("23s", 1)] {
            let media = Slow::default();
            let r = recover(&db, &media).unwrap();
            assert_eq!(*media.0.lock().unwrap(), want, "{r:?}");
            assert_eq!((r.waiting, r.refused), (waiting, 0), "{r:?}");
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A probe that no helper did gets a second try, and the file then gets its rows. When the second try is not done
    /// either, the row waits: no file row, no failed mark, and the job stays open. The next recovery finishes it. A
    /// HEIC photo in a build with no decoder waits too. A probe that was stopped gets no second try, and the recovery probes no other file. Control: an unsupported file
    /// gets the failed mark after one probe.
    #[test]
    fn a_probe_that_is_not_done_waits() {
        use super::super::ProbeError::{self, Damaged, NoHeic, NotDone, Stopped, Unsupported};
        struct Fails(AtomicU64, u64, ProbeError);
        impl Media for Fails {
            fn probe(&self, _: &std::fs::File) -> Result<Probe, ProbeError> {
                match self.0.fetch_add(1, Ordering::Relaxed) < self.1 {
                    true => Err(self.2.clone()),
                    false => Err(Damaged("read".into())),
                }
            }
        }
        for (e, times, calls, reason) in [
            (NotDone("no helper".into()), 1, 2, Some("read")),
            (NotDone("no helper".into()), 2, 2, None),
            (Unsupported, 1, 1, Some("no decoder reads the file")),
            (NoHeic, 1, 1, None),
            (Stopped, 1, 1, None),
        ] {
            let (root, db) = temp_library("recovery-not-done");
            std::fs::write(root.join("lib/a.jpg"), "file").unwrap();
            let sha: String = <sha2::Sha256 as sha2::Digest>::digest("file")
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            write(
                &db,
                format!(
                    "INSERT INTO import_job (id, source, mode, started_ts) VALUES (1, x'2f73', 'copy', 0); \
                     INSERT INTO import_op (job_id, source_path, final_path, sha256, step, size) \
                     VALUES (1, x'2f73', CAST('a.jpg' AS BLOB), x'{sha}', 'renamed', 4);"
                ),
            );
            let reasons = || -> Vec<String> {
                let c = db.reader().unwrap();
                let mut s = c.prepare("SELECT fail_reason FROM file").unwrap();
                s.query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<Result<_, _>>()
                    .unwrap()
            };
            let waits = match e {
                Stopped => "the import was cancelled or the library closed",
                NoHeic => super::super::NO_HEIC,
                _ => "no helper",
            };
            let media = Fails(AtomicU64::new(0), times, e);
            let r = recover(&db, &media).unwrap();
            assert_eq!(media.0.load(Ordering::Relaxed), calls, "{r:?}");
            assert_eq!(reasons(), Vec::from_iter(reason));
            assert_eq!(r.waiting, usize::from(reason.is_none()), "{r:?}");
            if reason.is_none() {
                assert!(r.waiting_why.contains(waits), "{r:?}");
                assert_eq!(recover(&db, &media).unwrap().finished, 1);
                assert_eq!(reasons(), ["read"]);
            }
            assert_eq!(recover(&db, &media).unwrap(), Recovery::default());
            drop(db);
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// The message for the owner names the file with a file system error, also when a file with another cause is before
    /// it. Control: with no such error, it names the first file.
    #[test]
    fn a_file_system_error_is_the_first_cause() {
        use std::os::unix::fs::PermissionsExt;
        let (root, db) = temp_library("recovery-causes");
        let sha = |text: &str| -> String {
            let sha = <sha2::Sha256 as sha2::Digest>::digest(text);
            sha.iter().map(|b| format!("{b:02x}")).collect()
        };
        std::fs::create_dir(root.join("lib/d")).unwrap();
        let mut sql_text = String::from(
            "INSERT INTO import_job (id, source, mode, started_ts) VALUES (1, x'2f73', 'copy', 0);",
        );
        for (path, text) in [("0.jpg", "0"), ("d/1.jpg", "1")] {
            std::fs::write(root.join("lib").join(path), text).unwrap();
            sql_text += &format!(
                "INSERT INTO import_op (job_id, source_path, final_path, sha256, step, size) \
                 VALUES (1, x'2f73', CAST('{path}' AS BLOB), x'{}', 'renamed', 1);",
                sha(text)
            );
        }
        write(&db, sql_text);
        let mode = |m| {
            std::fs::set_permissions(root.join("lib/d"), std::fs::Permissions::from_mode(m))
                .unwrap()
        };
        mode(0o000);
        let r = recover(&db, &Slow::default());
        mode(0o755);
        let r = r.unwrap();
        assert!(
            r.waiting_io && r.waiting_why.starts_with("d/1.jpg: "),
            "{r:?}"
        );
        assert_eq!(r.waiting, 2);
        let r = recover(&db, &Slow::default()).unwrap();
        assert_eq!((r.waiting, r.waiting_io), (2, false), "{r:?}");
        assert!(r.waiting_why.ends_with(".jpg: no helper"), "{r:?}");
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A new library in the temp folder. Gives its root folder (remove it at the end) and the database.
    fn temp_library(name: &str) -> (std::path::PathBuf, Db) {
        let root = std::env::temp_dir().join(format!("vernicia-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let lib = root.join("lib");
        std::fs::create_dir_all(&lib).unwrap();
        let db = Db::open_at(&lib, &root.join("state")).unwrap();
        (root, db)
    }

    /// Runs `sql_text` on the writer of `db`.
    fn write(db: &Db, sql_text: String) {
        db.writer()
            .call(move |c| c.execute_batch(&sql_text))
            .recv()
            .unwrap()
            .unwrap();
    }

    /// The recovery at the start on `db`, and its SQLite virtual machine steps on the writer, in units of 100.
    fn recovery_steps(db: &Db) -> (Recovery, u64) {
        let n = Arc::new(AtomicU64::new(0));
        let m = Arc::clone(&n);
        db.writer()
            .call(move |c| {
                c.progress_handler(
                    100,
                    Some(move || {
                        m.fetch_add(1, Ordering::Relaxed);
                        false
                    }),
                )
                .unwrap()
            })
            .recv()
            .unwrap();
        let r = recover_job(db, &NoMedia, None).unwrap();
        db.writer()
            .call(|c| c.progress_handler(100, None::<fn() -> bool>).unwrap())
            .recv()
            .unwrap();
        (r, n.load(Ordering::Relaxed))
    }

    /// B7: 1,000 recorded rows with one final path, and 1,000 versions of its file. The recovery at the start reads
    /// the path and each version one time: its work grows with the count of rows and versions, not with their
    /// product. The control: the recovery counts each row.
    #[test]
    fn recorded_rows_of_one_path_are_read_once() {
        let (root, db) = temp_library("recorded-one-path");
        let n = 1000;
        write(
            &db,
            format!(
                "INSERT INTO import_job (id, source, mode, started_ts) VALUES (1, x'2f', 'copy', 0); \
                 INSERT INTO item (id, kind, capture_ts, date_known, day) VALUES (1, 'photo', 1000, 1, 0); \
                 INSERT INTO file (id, rel_path, name, size, mtime, sha256, format) \
                   VALUES (1, CAST('f/1' AS BLOB), 'x', 1, 0, zeroblob(32), 'fake'); \
                 WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < {n} - 1) \
                   INSERT INTO version (item_id, seq, file_id, created_ts) SELECT 1, i, 1, 0 FROM n; \
                 WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < {n} - 1) \
                   INSERT INTO import_op (job_id, source_path, final_path, step) \
                   SELECT 1, x'2f78', CAST('f/1' AS BLOB), 'recorded' FROM n;"
            ),
        );
        let (r, steps) = recovery_steps(&db);
        assert_eq!((r.finished, r.refused), (n, 0), "{r:?}");
        eprintln!("recovery steps x100, {n} rows of one path x {n} versions: {steps}");
        // The join of each row with each version reads 1,000,000 rows.
        assert!(steps < 2_000, "{steps}");
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// B7: the read of the recorded items stops after `?1` journal rows, and gives each item one time. The control:
    /// with a higher cap, it gives each item.
    #[test]
    fn recorded_items_stop_at_the_cap() {
        let c = memory();
        c.execute_batch(
            "INSERT INTO import_job (id, source, mode, started_ts) VALUES (1, x'2f', 'copy', 0); \
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 5) \
               INSERT INTO item (id, kind, capture_ts, date_known, day) SELECT i, 'photo', 1000, 1, 0 FROM n; \
             INSERT INTO file (id, rel_path, name, size, mtime, sha256, format) \
               SELECT id, CAST('f/' || id AS BLOB), 'x', 1, 0, zeroblob(32), 'fake' FROM item; \
             INSERT INTO version (item_id, seq, file_id, created_ts) SELECT id, 0, id, 0 FROM file; \
             INSERT INTO import_op (job_id, source_path, final_path, step) \
               SELECT 1, x'2f78', rel_path, 'recorded' FROM file;",
        )
        .unwrap();
        let items = |cap: i64| -> Vec<i64> {
            c.prepare(&recorded_items())
                .unwrap()
                .query_map([cap], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(items(3).len(), 3);
        assert_eq!(items(10).len(), 5, "the control");
    }

    /// B7: forged statistics of another program in the database (`sqlite_stat1`). The open drops them, so each read
    /// of the import has the plan with no statistics: the burst reads search their index, and the recovery at the
    /// start of 1,000 recorded rows and 2,000 items has about the work of the same library with no statistics. The
    /// control: the forged statistics turn the plan of the burst read into a scan of the items before the open.
    #[test]
    fn forged_statistics_are_dropped() {
        let n = 1000;
        let setup = |name: &str| -> (std::path::PathBuf, std::path::PathBuf) {
            let (root, db) = temp_library(name);
            write(
                &db,
                format!(
                    "INSERT INTO camera (id, make, model) VALUES (1, 'M', 'A'), (2, 'M', 'B'); \
                     INSERT INTO import_job (id, source, mode, started_ts) VALUES (1, x'2f', 'copy', 0); \
                     WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 2 * {n}) \
                       INSERT INTO item (id, kind, capture_ts, date_known, day, camera_id) \
                       SELECT i, 'photo', 1000 + 10 * i, 1, 0, CASE WHEN i <= {n} THEN 2 ELSE 1 END FROM n; \
                     INSERT INTO file (id, rel_path, name, size, mtime, sha256, format) \
                       SELECT id, CAST('f/' || id AS BLOB), 'x', 1, 0, zeroblob(32), 'fake' FROM item \
                       WHERE camera_id = 1; \
                     INSERT INTO version (item_id, seq, file_id, created_ts) SELECT id, 0, id, 0 FROM file; \
                     INSERT INTO import_op (job_id, source_path, final_path, step) \
                       SELECT 1, x'2f78', rel_path, 'recorded' FROM file;"
                ),
            );
            drop(db);
            (root.clone(), root.join("lib"))
        };
        let reopen =
            |root: &std::path::Path| Db::open_at(&root.join("lib"), &root.join("state")).unwrap();
        let near_second = format!("{COLS}{NEAR_SECOND}");
        let near_tag = format!("{COLS}{NEAR_TAG}");

        let (plain_root, _) = setup("stat-none");
        let db = reopen(&plain_root);
        let (r, plain) = recovery_steps(&db);
        assert_eq!(r.finished, n, "{r:?}");
        drop(db);
        let _ = std::fs::remove_dir_all(&plain_root);

        let (root, lib) = setup("stat-forged");
        {
            let path = lib.join(".vernicia/vernicia.db");
            let c = Connection::open(&path).unwrap();
            c.execute_batch("ANALYZE").unwrap();
            // sqlite_stat4 exists only when SQLite has STAT4. Its samples come before sqlite_stat1.
            let _ = c.execute_batch("DELETE FROM sqlite_stat4");
            c.execute_batch(
                "DELETE FROM sqlite_stat1; INSERT INTO sqlite_stat1 (tbl, idx, stat) \
                 SELECT tbl_name, name, '9000000 9000000 9000000 9000000 9000000 9000000' FROM sqlite_schema \
                 WHERE type = 'index';",
            )
            .unwrap();
            drop(c);
            let c = Connection::open(&path).unwrap();
            let p = plan(&c, &near_second);
            assert!(p.iter().any(|l| l == "SCAN i"), "the control: {p:?}");
        }
        let db = reopen(&root);
        let checks = move |c: &Connection| {
            let stats: i64 = c
                .query_row(
                    "SELECT count(*) FROM sqlite_schema WHERE name LIKE 'sqlite_stat%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stats, 0);
            let second = plan(c, &near_second);
            assert!(
                second.iter().any(|l| l.starts_with(
                    "SEARCH i USING INDEX item_camera_time (camera_id=? AND capture_ts=?)"
                )),
                "{second:?}"
            );
            let tag = plan(c, &near_tag);
            assert!(
                tag.iter()
                    .any(|l| l
                        .starts_with("SEARCH i USING INDEX item_camera_burst (camera_burst=?)")),
                "{tag:?}"
            );
            for l in plan(c, &recorded_items()) {
                assert!(!["SCAN f", "SCAN v"].contains(&l.as_str()), "{l}");
            }
        };
        checks(&db.reader().unwrap());
        let c2 = checks.clone();
        db.writer()
            .call(move |c| {
                c2(c);
                Ok::<_, Error>(())
            })
            .recv()
            .unwrap()
            .unwrap();
        let (r, forged) = recovery_steps(&db);
        assert_eq!(r.finished, n, "{r:?}");
        eprintln!(
            "recovery steps x100, {n} rows: no statistics {plain}, forged statistics {forged}"
        );
        // With the forged statistics, each burst read scans 2,000 items: about 3,000 scans for 1,000 seeds.
        assert!(
            forged < 2 * plain + 1_000,
            "no statistics {plain}, forged {forged}"
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// LIB-046, B7: 2,000 pairs of sets, each pair one burst. The grouping merges each pair. The lookup of a merged
    /// set follows its chain, with no pass over each merged set at each merge: the steps of the lookups grow with the
    /// count of merges. The control: the sets merge, 4,000 sets become 2,000.
    #[test]
    fn merges_follow_the_chain() {
        let mut c = memory();
        let k = 2000;
        c.execute_batch(&format!(
            "INSERT INTO camera (id, make, model) VALUES (1, 'M', 'A'); \
             WITH RECURSIVE n(i) AS (SELECT 0 UNION ALL SELECT i + 1 FROM n WHERE i < 4 * {k} - 1) \
               INSERT INTO item (id, kind, capture_ts, date_known, day, camera_id, subsec_ms) \
               SELECT i + 1, 'photo', 1000 + 10 * (i / 4), 1, 0, 1, 200 * (i % 4) FROM n; \
             INSERT INTO burst (id, cover_id) SELECT (id + 1) / 2, id FROM item WHERE id % 2 = 1; \
             UPDATE item SET burst_id = (id + 1) / 2;"
        ))
        .unwrap();
        let seeds: Vec<i64> = (0..k).map(|i| 4 * i + 1).collect();
        let sets = |c: &Connection| -> i64 {
            c.query_row("SELECT count(*) FROM burst", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(sets(&c), 2 * k);
        MERGE_STEPS.with(|n| n.set(0));
        let (out, steps) = steps(&mut c, |c| bursts(c, seeds).unwrap());
        let merge_steps = MERGE_STEPS.with(|n| n.get());
        assert_eq!(sets(&c), k, "the control");
        assert_eq!(out.len(), k as usize);
        eprintln!("merge of {k} pairs: lookup steps {merge_steps}, SQLite steps x100 {steps}");
        // A pass over each merged set at each merge: about k * k / 2 = 2,000,000 steps.
        assert!(merge_steps <= k as u64, "{merge_steps}");
    }

    /// LIB-046, B7: the repair at the start dissolves a set with more frames than a burst can have
    /// ([`super::super::group::BURST_MAX`]), and its items show in the grid. The control: a set with
    /// BURST_MAX frames stays.
    #[test]
    fn oversized_sets_are_dissolved() {
        use super::super::group::BURST_MAX;
        let mut c = memory();
        let (big, max) = (BURST_MAX as i64 + 1, BURST_MAX as i64);
        c.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {big} + {max}) \
               INSERT INTO item (id, kind, capture_ts, date_known, day) SELECT i, 'photo', i, 1, 0 FROM n; \
             INSERT INTO burst (id, cover_id) VALUES (1, 1), (2, {big} + 1); \
             UPDATE item SET burst_id = CASE WHEN id <= {big} THEN 1 ELSE 2 END;"
        ))
        .unwrap();
        repair_bursts(&mut c).unwrap();
        let q = |sql_text: &str| -> i64 { c.query_row(sql_text, [], |r| r.get(0)).unwrap() };
        assert_eq!(q("SELECT count(*) FROM burst WHERE id = 1"), 0);
        assert_eq!(
            q("SELECT count(*) FROM item WHERE burst_id IS NULL AND burst_frame = 0"),
            big
        );
        assert_eq!(
            q("SELECT count(*) FROM burst WHERE id = 2"),
            1,
            "the control"
        );
        assert_eq!(q("SELECT count(*) FROM item WHERE burst_id = 2"), max);
    }
}
