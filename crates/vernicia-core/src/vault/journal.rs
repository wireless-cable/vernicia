//! The rows of the journal `vault_op` with their files. A row is hostile input (B7).

use std::collections::BTreeSet;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use rusqlite::{Connection, Transaction, params};

use super::meta::FILES_MAX;
use super::rows::sql;
use super::{Digest, Error, Part, StoreId};
use crate::import::db_rel;

/// The most journal rows that one recovery reads. vernicia writes one at a time, so more come only from a crafted
/// database.
const OPS_MAX: usize = 1000;

/// One file of an item in the journal.
#[derive(Clone)]
pub(super) struct OpFile {
    pub n: u32,
    pub rel: PathBuf,
    pub plain: Digest,
    pub cipher: Option<Digest>,
}

/// One journal row.
pub(super) struct Op {
    pub id: i64,
    pub lock: bool,
    /// The step is `deleting` or `recorded`: the store, or the library, was complete. At `verified`, vernicia deleted
    /// nothing, so it counts as `planned`.
    pub second: bool,
    pub item: Option<i64>,
    pub store: StoreId,
    /// `Vault::slots_hash` before the first delete, or before the first library copy.
    pub slots: Option<[u8; 32]>,
    pub files: Vec<OpFile>,
    /// The metadata and the thumbnail.
    pub others: Vec<(Part, Option<Digest>)>,
}

pub(super) fn part_text(p: Part) -> String {
    match p {
        Part::Meta => "m".into(),
        Part::Thumb => "t".into(),
        Part::File(n) => n.to_string(),
    }
}

/// Writes the file rows of the journal row `op`.
pub(super) fn write(
    tx: &Transaction<'_>,
    op: i64,
    files: &[OpFile],
    others: &[(Part, Option<Digest>)],
) -> Result<(), Error> {
    let mut s = tx
        .prepare(
            "INSERT INTO vault_op_file (op_id, part, rel_path, size, sha256, store_size, store_sha256) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )
        .map_err(sql)?;
    let size = |d: &Option<Digest>| d.map(|d| d.size as i64);
    let hash = |d: &Option<Digest>| d.map(|d| d.sha256.to_vec());
    for f in files {
        s.execute(params![
            op,
            part_text(Part::File(f.n)),
            f.rel.as_os_str().as_bytes(),
            f.plain.size as i64,
            &f.plain.sha256[..],
            size(&f.cipher),
            hash(&f.cipher),
        ])
        .map_err(sql)?;
    }
    for (part, d) in others {
        s.execute(params![
            op,
            part_text(*part),
            None::<Vec<u8>>,
            None::<i64>,
            None::<Vec<u8>>,
            size(d),
            hash(d),
        ])
        .map_err(sql)?;
    }
    Ok(())
}

/// The journal rows. `None` for a row that fails a check (B7): it gets no file operation.
pub(super) fn read(c: &Connection) -> Result<Vec<(i64, Option<Op>)>, Error> {
    let mut s = c
        .prepare(
            "SELECT id, direction = 'lock', step IN ('deleting', 'recorded'), item_id, store_id, slots_sha256 \
             FROM vault_op ORDER BY id LIMIT ?1",
        )
        .map_err(sql)?;
    let mut out = Vec::new();
    let ops = s
        .query_map([OPS_MAX as i64], |r| {
            let op = |r: &rusqlite::Row<'_>| {
                Ok(Op {
                    id: r.get(0)?,
                    lock: r.get(1)?,
                    second: r.get(2)?,
                    item: r.get(3)?,
                    store: StoreId(r.get(4)?),
                    slots: r.get(5)?,
                    files: Vec::new(),
                    others: Vec::new(),
                })
            };
            Ok((r.get(0)?, value(op(r))?))
        })
        .map_err(sql)?;
    for op in ops {
        let (id, op) = op.map_err(sql)?;
        out.push(match op {
            Some(mut op) => (id, read_files(c, &mut op)?.then_some(op)),
            None => (id, None),
        });
    }
    Ok(out)
}

/// `None` for a value of another type or length than the schema has. Such a row gets no file operation. Each other error
/// stays: the row can be good.
fn value<T>(r: rusqlite::Result<T>) -> rusqlite::Result<Option<T>> {
    use rusqlite::Error as E;
    match r {
        Ok(v) => Ok(Some(v)),
        Err(
            E::FromSqlConversionFailure(..)
            | E::InvalidColumnType(..)
            | E::IntegralValueOutOfRange(..),
        ) => Ok(None),
        Err(e) => Err(e),
    }
}

/// The columns of `vault_op_file`.
type FileRow = (
    String,
    Option<Vec<u8>>,
    Option<i64>,
    Option<[u8; 32]>,
    Option<i64>,
    Option<[u8; 32]>,
);

/// `false` when a row of a file fails a check.
fn read_files(c: &Connection, op: &mut Op) -> Result<bool, Error> {
    let mut s = c
        .prepare_cached(
            "SELECT part, rel_path, size, sha256, store_size, store_sha256 FROM vault_op_file \
             WHERE op_id = ?1 AND length(part) <= 20 LIMIT ?2",
        )
        .map_err(sql)?;
    // The metadata and the thumbnail come on top.
    let max = FILES_MAX + 2;
    let rows: Vec<Option<FileRow>> = s
        .query_map([op.id, max as i64 + 1], |r| {
            let row = |r: &rusqlite::Row<'_>| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            };
            value(row(r))
        })
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)?;
    let digest = |size: Option<i64>, sha256: Option<[u8; 32]>| {
        let size = u64::try_from(size?).ok()?;
        Some(Digest {
            size,
            sha256: sha256?,
        })
    };
    if rows.len() > max {
        return Ok(false);
    }
    let mut seen = BTreeSet::new();
    for row in rows {
        let Some((part, rel, size, sha, store_size, store_sha)) = row else {
            return Ok(false);
        };
        let (plain, cipher) = (digest(size, sha), digest(store_size, store_sha));
        match (part.as_str(), rel, plain) {
            ("m", None, None) => op.others.push((Part::Meta, cipher)),
            ("t", None, None) => op.others.push((Part::Thumb, cipher)),
            (n, Some(rel), Some(plain)) => {
                let (Ok(n), Some(rel)) = (n.parse(), db_rel(&rel).map(Path::to_owned)) else {
                    return Ok(false);
                };
                if !seen.insert(rel.clone()) {
                    return Ok(false);
                }
                op.files.push(OpFile {
                    n,
                    rel,
                    plain,
                    cipher,
                });
            }
            _ => return Ok(false),
        }
    }
    op.files.sort_by_key(|f| f.n);
    Ok(true)
}
