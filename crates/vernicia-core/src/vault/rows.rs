//! The database rows of one item: the copy for the metadata file, the delete at a lock and the insert at an unlock for
//! good. Each function runs in a transaction of the caller.

use std::collections::{BTreeMap, HashMap};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use rusqlite::config::DbConfig;
use rusqlite::types::{Value as Sql, ValueRef};
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};

use super::meta::{META_MAX, Meta, Row, Value};
use super::{Error, Kind, err};
use crate::db;
use crate::grid::FileRef;

pub(super) type Rows = BTreeMap<String, Vec<Row>>;

pub(super) fn sql(e: rusqlite::Error) -> Error {
    db::sql(e).into()
}

const FILES: &str = "SELECT file_id FROM version WHERE item_id = ?1";
/// Each table with rows for the metadata file, and the condition for the rows of the item `?1`. The tables after
/// `history` have the names and values that other items can use too.
pub(super) const TABLES: [(&str, &str); 20] = [
    ("item", "id = ?1"),
    ("version", "item_id = ?1"),
    ("file", "id IN ({FILES})"),
    ("sidecar", "file_id IN ({FILES})"),
    ("sidecar_outbox", "item_id = ?1"),
    ("item_tag", "item_id = ?1"),
    ("album_item", "item_id = ?1"),
    ("face", "item_id = ?1"),
    ("embedding", "item_id = ?1"),
    ("caption", "item_id = ?1"),
    ("ai_state", "item_id = ?1"),
    ("history", "item_id = ?1"),
    (
        "tag",
        "id IN (SELECT tag_id FROM item_tag WHERE item_id = ?1)",
    ),
    (
        "album",
        "id IN (SELECT album_id FROM album_item WHERE item_id = ?1)",
    ),
    (
        "person",
        "id IN (SELECT person_id FROM face WHERE item_id = ?1)",
    ),
    ("event", "id = (SELECT event_id FROM item WHERE id = ?1)"),
    (
        "trip",
        "id = (SELECT e.trip_id FROM event e JOIN item i ON i.event_id = e.id WHERE i.id = ?1)",
    ),
    ("camera", "id = (SELECT camera_id FROM item WHERE id = ?1)"),
    ("lens", "id = (SELECT lens_id FROM item WHERE id = ?1)"),
    // Also the old hashes of a file that another program changed.
    (
        "imported_hash",
        "item_id = ?1 OR sha256 IN (SELECT sha256 FROM file WHERE id IN ({FILES}))",
    ),
];

fn columns(c: &Connection, table: &str) -> Result<Vec<String>, Error> {
    let mut s = c
        .prepare_cached("SELECT name FROM pragma_table_info(?1)")
        .map_err(sql)?;
    s.query_map([table], |r| r.get(0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
}

/// The rows of `item`, without the embedding of a face. The same item gives the same rows until a write changes it. The
/// lengths are checked before a value is loaded: a row of another program can have a value of any size (B7).
pub(super) fn read(c: &Connection, item: i64) -> Result<Rows, Error> {
    let too_large = || {
        err(
            Kind::TooLarge,
            "The data of this picture is too large for a lock, for example its description or its history.",
        )
    };
    let mut out = Rows::new();
    let mut total = 0;
    for (table, cond) in TABLES {
        let cond = cond.replace("{FILES}", FILES);
        let mut cols = columns(c, table)?;
        cols.retain(|n| (table, n.as_str()) != ("face", "embedding"));
        let len = |n: &String| format!("ifnull(octet_length({n}), 0)");
        let lens: Vec<_> = cols.iter().map(len).collect();
        let (bytes, count): (i64, i64) = c
            .query_row(
                &format!(
                    "SELECT coalesce(sum({}), 0), count(*) FROM {table} WHERE {cond}",
                    lens.join(" + ")
                ),
                [item],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(sql)?;
        // The text of a row has more than 16 bytes of names.
        total += bytes.saturating_add(count.saturating_mul(16));
        if total > META_MAX as i64 {
            return too_large();
        }
        let mut s = c
            .prepare(&format!(
                "SELECT {} FROM {table} WHERE {cond}",
                cols.join(", ")
            ))
            .map_err(sql)?;
        let mut found = s.query([item]).map_err(sql)?;
        let mut rows = Vec::new();
        while let Some(r) = found.next().map_err(sql)? {
            let mut row = Row::new();
            for (i, n) in cols.iter().enumerate() {
                let v = match r.get_ref(i).map_err(sql)? {
                    ValueRef::Null => continue,
                    ValueRef::Integer(v) => Value::Int(v),
                    ValueRef::Real(v) => Value::Real(v),
                    ValueRef::Text(b) => match std::str::from_utf8(b) {
                        Ok(t) => Value::Text(t.to_owned()),
                        // An unlock could not write it back.
                        Err(_) => {
                            return err(Kind::Refused, "A text of this picture is not valid.");
                        }
                    },
                    ValueRef::Blob(b) => Value::blob(b),
                };
                row.insert(n.clone(), v);
            }
            rows.push(row);
        }
        if !rows.is_empty() {
            out.insert(table.to_owned(), rows);
        }
    }
    Ok(out)
}

/// The file of each version of `item`.
pub(super) fn version_files(c: &Connection, item: i64) -> Result<Vec<FileRef>, Error> {
    let mut s = c
        .prepare_cached(&format!(
            "SELECT rel_path, sha256, size, mtime FROM file WHERE id IN ({FILES}) \
             AND length(rel_path) <= 4096 ORDER BY id LIMIT 1001"
        ))
        .map_err(sql)?;
    s.query_map([item], |r| {
        Ok(FileRef {
            rel_path: std::ffi::OsString::from_vec(r.get(0)?).into(),
            sha256: r.get(1)?,
            size: r.get::<_, i64>(2)? as u64,
            mtime_ns: r.get(3)?,
        })
    })
    .map_err(sql)?
    .collect::<Result<_, _>>()
    .map_err(sql)
}

/// The sha256 of each file of the item `?1`, also the ones before a change of another program ([`crate::changed`]).
const HASHES: &str = "SELECT sha256 FROM file WHERE id IN (SELECT file_id FROM version WHERE item_id = ?1) \
                      UNION SELECT sha256 FROM imported_hash WHERE item_id = ?1";

pub(super) fn hashes(c: &Connection, item: i64) -> Result<Vec<[u8; 32]>, Error> {
    let mut s = c.prepare_cached(HASHES).map_err(sql)?;
    s.query_map([item], |r| r.get(0))
        .map_err(sql)?
        .collect::<Result<_, _>>()
        .map_err(sql)
}

/// VLT-002: [`delete_item`] for a lock. The [`HASHES`] of `item` go into `vault_clean`, and the journal row `op` goes. The
/// files `stay` get their message.
pub(super) fn delete(tx: &Connection, item: i64, op: i64, stay: &[PathBuf]) -> Result<(), Error> {
    tx.execute(
        &format!("INSERT OR IGNORE INTO vault_clean (sha256) {HASHES}"),
        [item],
    )
    .map_err(sql)?;
    // A sidecar of the item whose row lost its file.
    tx.execute(
        "DELETE FROM sidecar WHERE file_id IS NULL \
         AND rel_path IN (SELECT rel_path FROM vault_op_file WHERE op_id = ?1)",
        [op],
    )
    .map_err(sql)?;
    // The caller calls `clear_places` after its last item. Until then, the row in `vault_clean` says that it is open.
    with_history(tx, || delete_item(tx, item))?;
    end(tx, op, stay)
}

/// VLT-003: the journal row `op` goes, and each file of `stay` gets a row in `vault_stay`: the user must hear of it, also
/// after a kill.
pub(super) fn end(tx: &Connection, op: i64, stay: &[PathBuf]) -> Result<(), Error> {
    for rel in stay {
        tx.execute(
            "INSERT INTO vault_stay (rel_path) VALUES (?1)",
            [rel.as_os_str().as_bytes()],
        )
        .map_err(sql)?;
    }
    tx.execute("DELETE FROM vault_op WHERE id = ?1", [op])
        .map(drop)
        .map_err(sql)
}

/// Runs `f` while a delete of a history row is possible. The history is append-only. The trigger comes back with the same
/// text, so the schema check of the open passes.
pub(super) fn with_history(
    tx: &Connection,
    f: impl FnOnce() -> Result<(), Error>,
) -> Result<(), Error> {
    let guard: String = tx
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'trigger' AND name = 'history_no_delete'",
            [],
            |r| r.get(0),
        )
        .map_err(sql)?;
    tx.execute_batch("DROP TRIGGER history_no_delete")
        .map_err(sql)?;
    f()?;
    tx.execute_batch(&guard).map_err(sql)
}

/// Writes zeros over the old places in the tree of `item_geo`. A node of an R*Tree is one value with its cells one after
/// the other. A delete moves the cells and counts them again, but the bytes after the last cell stay. `secure_delete`
/// and `VACUUM` do not see them.
pub(super) fn clear_places(tx: &Connection) -> Result<(), Error> {
    // The id as 8 bytes, and 4 numbers of 4 bytes.
    const CELL: usize = 24;
    let mut found = Vec::new();
    {
        let mut s = tx
            .prepare("SELECT nodeno, data FROM item_geo_node")
            .map_err(sql)?;
        let mut rows = s.query([]).map_err(sql)?;
        while let Some(r) = rows.next().map_err(sql)? {
            let ValueRef::Blob(b) = r.get_ref(1).map_err(sql)? else {
                continue;
            };
            // Bytes 2 and 3 have the count of the cells.
            let [_, _, high, low, ..] = *b else { continue };
            let end = 4 + usize::from(u16::from_be_bytes([high, low])) * CELL;
            if b.get(end..).is_some_and(|t| t.iter().any(|v| *v != 0)) {
                let mut b = b.to_vec();
                b[end..].fill(0);
                found.push((r.get::<_, i64>(0).map_err(sql)?, b));
            }
        }
    }
    if found.is_empty() {
        return Ok(());
    }
    // SQLite lets only the module of the tree write to its tables.
    let guard = |on| {
        tx.set_db_config(DbConfig::SQLITE_DBCONFIG_DEFENSIVE, on)
            .map_err(sql)
    };
    guard(false)?;
    let done = found.iter().try_for_each(|(n, b)| {
        tx.execute(
            "UPDATE item_geo_node SET data = ?2 WHERE nodeno = ?1",
            params![n, b],
        )
        .map(drop)
        .map_err(sql)
    });
    guard(true)?;
    done
}

/// Deletes all rows of `item`, and each tag, person, event, trip, camera and lens that no other item uses. An album
/// stays. It uses only tables of schema version 1, because the clean of a backup calls it too. The caller is
/// [`with_history`].
pub(super) fn delete_item(tx: &Connection, item: i64) -> Result<(), Error> {
    let run = |q: &str| {
        tx.execute(&q.replace("{FILES}", FILES), [item])
            .map_err(sql)
    };
    let ids = |q: &str| -> Result<Vec<i64>, Error> {
        let mut s = tx.prepare(q).map_err(sql)?;
        s.query_map([item], |r| r.get::<_, Option<i64>>(0))
            .map_err(sql)?
            .filter_map(Result::transpose)
            .collect::<Result<_, _>>()
            .map_err(sql)
    };
    // The id of each value that can be without an item after the delete, in the order of their references.
    let mut used = Vec::new();
    for (table, id, user) in [
        (
            "tag",
            "SELECT tag_id FROM item_tag WHERE item_id = ?1",
            "item_tag WHERE tag_id",
        ),
        (
            "person",
            "SELECT person_id FROM face WHERE item_id = ?1",
            "face WHERE person_id",
        ),
        (
            "camera",
            "SELECT camera_id FROM item WHERE id = ?1",
            "item WHERE camera_id",
        ),
        (
            "lens",
            "SELECT lens_id FROM item WHERE id = ?1",
            "item WHERE lens_id",
        ),
        (
            "event",
            "SELECT event_id FROM item WHERE id = ?1",
            "item WHERE event_id",
        ),
        (
            "trip",
            "SELECT e.trip_id FROM event e JOIN item i ON i.event_id = e.id WHERE i.id = ?1",
            "event WHERE trip_id",
        ),
    ] {
        used.push((table, ids(id)?, user));
    }
    run(
        "DELETE FROM import_op WHERE final_path IN (SELECT rel_path FROM file WHERE id IN ({FILES}) \
         UNION ALL SELECT rel_path FROM sidecar WHERE file_id IN ({FILES}))",
    )?;
    run("DELETE FROM sidecar WHERE file_id IN ({FILES})")?;
    run("DELETE FROM history WHERE item_id = ?1")?;
    // The other tables follow by their foreign keys and triggers.
    run("DELETE FROM item WHERE id = ?1")?;
    for (table, ids, user) in used {
        for id in ids {
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE id = ?1 AND NOT EXISTS (SELECT 1 FROM {user} = ?1)"
                ),
                [id],
            )
            .map_err(sql)?;
        }
    }
    Ok(())
}

fn to_sql(v: &Value) -> Result<Sql, Error> {
    Ok(match v {
        Value::Int(i) => Sql::Integer(*i),
        Value::Real(r) => Sql::Real(*r),
        Value::Text(t) => Sql::Text(t.clone()),
        Value::Blob(_) => Sql::Blob(v.to_bytes().ok_or_else(bad)?),
    })
}

fn bad() -> Error {
    Error::new(Kind::BadMeta, "the rows of a locked picture are not valid")
}

/// The values of `row` for a new row: without its id, and with `set` in the place of some of them. A null value has no
/// entry, so the new row gets the default of its column. A column that the table does not have is an error.
fn values(c: &Connection, table: &str, row: &Row, set: &[(&str, Sql)]) -> Result<Row2, Error> {
    let known = columns(c, table)?;
    let mut out = Vec::new();
    for (n, v) in row {
        if !known.contains(n) {
            return Err(bad());
        }
        if n != "id" && !set.iter().any(|(s, _)| s == n) {
            out.push((n.clone(), to_sql(v)?));
        }
    }
    out.extend(set.iter().map(|(n, v)| ((*n).to_owned(), v.clone())));
    Ok(out)
}

/// The columns and values of one row.
type Row2 = Vec<(String, Sql)>;

fn insert(c: &Connection, table: &str, row: &Row, set: &[(&str, Sql)]) -> Result<i64, Error> {
    let v = values(c, table, row, set)?;
    let names: Vec<_> = v.iter().map(|(n, _)| n.as_str()).collect();
    let marks = vec!["?"; v.len()];
    c.execute(
        &format!(
            "INSERT INTO {table} ({}) VALUES ({})",
            names.join(", "),
            marks.join(", ")
        ),
        params_from_iter(v.iter().map(|(_, v)| v)),
    )
    .map_err(sql)?;
    Ok(c.last_insert_rowid())
}

/// For a database in memory: an index with all columns for each search of [`same_or_new`] that has none. Without it, a
/// crafted store makes the time grow with the square of its rows.
pub(super) fn add_indexes(c: &Connection) -> Result<(), Error> {
    for t in ["trip", "event", "person"] {
        let mut names = columns(c, t)?;
        names.retain(|n| n != "id");
        let names = names.join(", ");
        c.execute_batch(&format!("CREATE INDEX same_{t} ON {t} ({names})"))
            .map_err(sql)?;
    }
    Ok(())
}

/// The id of the row of `table` with exactly the values of `row`, else of a new one.
fn same_or_new(c: &Connection, table: &str, row: &Row, set: &[(&str, Sql)]) -> Result<i64, Error> {
    let v = values(c, table, row, set)?;
    let cond: Vec<_> = columns(c, table)?
        .into_iter()
        .filter(|n| n != "id")
        .map(|n| match v.iter().position(|(m, _)| *m == n) {
            Some(i) => format!("{n} IS ?{}", i + 1),
            None => format!("{n} IS NULL"),
        })
        .collect();
    let found = c
        .query_row(
            &format!(
                "SELECT id FROM {table} WHERE {} ORDER BY id LIMIT 1",
                cond.join(" AND ")
            ),
            params_from_iter(v.iter().map(|(_, v)| v)),
            |r| r.get(0),
        )
        .optional()
        .map_err(sql)?;
    match found {
        Some(id) => Ok(id),
        None => insert(c, table, row, set),
    }
}

/// A file of the item in the library again.
#[derive(Clone)]
pub(super) struct Home {
    /// The path in the metadata.
    pub old: PathBuf,
    pub new: PathBuf,
    pub mtime_ns: i64,
    pub size: u64,
    pub sha256: [u8; 32],
}

fn int(row: &Row, n: &str) -> Option<i64> {
    match row.get(n) {
        Some(Value::Int(i)) => Some(*i),
        _ => None,
    }
}

/// VLT-004: writes the rows of `meta` again and sets the journal row `op` to `recorded`. Gives the new item id, and the name of each
/// album that is gone. The
/// input is hostile (B9): the values of each file come from the files themselves, and the checks of the schema
/// apply to the other values.
pub(super) fn restore(
    tx: &Connection,
    meta: &Meta,
    homes: &[Home],
    op: i64,
) -> Result<(i64, Vec<String>), Error> {
    let all = |t: &str| meta.rows.get(t).map_or(&[][..], Vec::as_slice);
    let home = |row: &Row| {
        let path = row.get("rel_path").and_then(Value::to_bytes)?;
        homes.iter().find(|h| h.old.as_os_str().as_bytes() == path)
    };
    // The new id for the id in the metadata.
    let map = |t: &str, set: &dyn Fn(&Row) -> Vec<(&'static str, Sql)>| {
        let mut ids = HashMap::new();
        for row in all(t) {
            let new = same_or_new(tx, t, row, &set(row))?;
            ids.insert(int(row, "id").ok_or_else(bad)?, new);
        }
        Ok::<_, Error>(ids)
    };
    let none = |_: &Row| Vec::new();
    let of = |ids: &HashMap<i64, i64>, row: &Row, n: &str| {
        int(row, n)
            .and_then(|i| ids.get(&i))
            .map_or(Sql::Null, |i| Sql::Integer(*i))
    };
    let (cameras, lenses) = (map("camera", &none)?, map("lens", &none)?);
    let trips = map("trip", &none)?;
    let events = map("event", &|r| vec![("trip_id", of(&trips, r, "trip_id"))])?;
    let tags = map("tag", &none)?;
    let mut people = HashMap::new();
    for row in all("person") {
        // Two people without a name are not the same person.
        let new = match row.get("name") {
            Some(_) => same_or_new(tx, "person", row, &[])?,
            None => insert(tx, "person", row, &[("name", Sql::Null)])?,
        };
        people.insert(int(row, "id").ok_or_else(bad)?, new);
    }

    let [item] = all("item") else {
        return Err(bad());
    };
    let new = insert(
        tx,
        "item",
        item,
        &[
            ("current_version_id", Sql::Null),
            ("trashed_at", Sql::Null),
            ("burst_id", Sql::Null),
            ("burst_frame", Sql::Integer(0)),
            ("unseen", Sql::Integer(0)),
            ("changed", Sql::Integer(0)),
            ("event_id", of(&events, item, "event_id")),
            ("camera_id", of(&cameras, item, "camera_id")),
            ("lens_id", of(&lenses, item, "lens_id")),
        ],
    )?;
    let own = ("item_id", Sql::Integer(new));
    let imported = |sha: &[u8; 32], first: i64| {
        tx.execute(
            "INSERT INTO imported_hash (sha256, first_import_ts, item_id) VALUES (?1, ?2, ?3) \
             ON CONFLICT (sha256) DO UPDATE SET item_id = excluded.item_id WHERE item_id IS NULL",
            params![&sha[..], first, new],
        )
        .map(drop)
        .map_err(sql)
    };
    let mut files = HashMap::new();
    for row in all("file") {
        let h = home(row).ok_or_else(bad)?;
        let name = h.new.file_name().unwrap_or_default().to_string_lossy();
        let id = insert(
            tx,
            "file",
            row,
            &[
                ("rel_path", Sql::Blob(h.new.as_os_str().as_bytes().to_vec())),
                ("name", Sql::Text(name.into_owned())),
                ("size", Sql::Integer(h.size as i64)),
                ("mtime", Sql::Integer(h.mtime_ns)),
                ("sha256", Sql::Blob(h.sha256.to_vec())),
            ],
        )?;
        files.insert(int(row, "id").ok_or_else(bad)?, id);
        tx.execute("DELETE FROM vault_clean WHERE sha256 = ?1", [&h.sha256[..]])
            .map_err(sql)?;
        let first = all("imported_hash")
            .iter()
            .find(|r| r.get("sha256").and_then(Value::to_bytes).as_deref() == Some(&h.sha256[..]))
            .and_then(|r| int(r, "first_import_ts"))
            .unwrap_or_else(db::now_ms);
        imported(&h.sha256, first)?;
    }
    // The hashes from before a change of another program.
    for row in all("imported_hash") {
        let sha = row.get("sha256").and_then(Value::to_bytes);
        let sha: [u8; 32] = sha.and_then(|s| s.try_into().ok()).ok_or_else(bad)?;
        if !homes.iter().any(|h| h.sha256 == sha) {
            tx.execute("DELETE FROM vault_clean WHERE sha256 = ?1", [&sha[..]])
                .map_err(sql)?;
            imported(&sha, int(row, "first_import_ts").ok_or_else(bad)?)?;
        }
    }
    let mut current = None;
    for row in all("version") {
        let file = of(&files, row, "file_id");
        if file == Sql::Null {
            return Err(bad());
        }
        let id = insert(tx, "version", row, &[own.clone(), ("file_id", file)])?;
        if int(row, "id") == int(item, "current_version_id") {
            current = Some(id);
        }
    }
    if files.is_empty() || all("version").is_empty() {
        return Err(bad());
    }
    tx.execute(
        "UPDATE item SET current_version_id = ?2 WHERE id = ?1",
        params![new, current],
    )
    .map_err(sql)?;
    for row in all("sidecar") {
        // The file of the sidecar was gone before the lock.
        let Some(h) = home(row) else { continue };
        let path = Sql::Blob(h.new.as_os_str().as_bytes().to_vec());
        let set = [("rel_path", path), ("file_id", of(&files, row, "file_id"))];
        insert(tx, "sidecar", row, &set)?;
    }
    for t in [
        "sidecar_outbox",
        "embedding",
        "caption",
        "ai_state",
        "history",
    ] {
        for row in all(t) {
            insert(tx, t, row, std::slice::from_ref(&own))?;
        }
    }
    for row in all("item_tag") {
        let tag = of(&tags, row, "tag_id");
        insert(tx, "item_tag", row, &[own.clone(), ("tag_id", tag)])?;
    }
    for row in all("face") {
        let person = of(&people, row, "person_id");
        insert(tx, "face", row, &[own.clone(), ("person_id", person)])?;
    }
    if !all("face").is_empty() {
        // The metadata has no embedding of a face, so the faces task runs again.
        tx.execute(
            "INSERT INTO ai_state (item_id, task, state, updated_ts) VALUES (?1, 'faces', 'pending', ?2) \
             ON CONFLICT (item_id, task) DO UPDATE SET state = 'pending', updated_ts = excluded.updated_ts",
            params![new, db::now_ms()],
        )
        .map_err(sql)?;
    }
    let mut gone = Vec::new();
    for row in all("album") {
        let back = tx
            .execute(
                "INSERT INTO album_item (album_id, item_id) SELECT id, ?3 FROM album WHERE id = ?1 AND created_ts = ?2",
                params![int(row, "id"), int(row, "created_ts"), new],
            )
            .map_err(sql)?;
        if let (0, Some(Value::Text(n))) = (back, row.get("name")) {
            gone.push(n.clone());
        }
    }
    db::refresh_fts(tx, new)?;
    tx.execute(
        "UPDATE vault_op SET step = 'recorded', item_id = ?2 WHERE id = ?1",
        params![op, new],
    )
    .map_err(sql)?;
    Ok((new, gone))
}
