//! LIB-046: the user takes a series apart, or makes one of the pictures that he selected. Only the database has the series, so no
//! file changes. Each item of such a command gets the mark `burst_fixed`: no later import puts it in another series.

use std::collections::HashSet;

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use crate::db::{Db, Error, Kind, sql};
use crate::import::BURST_MAX;

/// The series of the items before a command, for [`undo`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Before(Vec<Old>);

impl Before {
    /// The main picture of the first series.
    pub(crate) fn main(&self) -> Option<i64> {
        self.0.iter().find_map(|o| o.cover)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Old {
    item: i64,
    /// The cover of its series.
    cover: Option<i64>,
    fixed: bool,
}

/// What a command did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Done {
    pub before: Before,
    /// The count of the series that [`split`] took apart, or of the pictures of the series that [`make`] made.
    pub count: usize,
}

fn refuse(why: &str) -> Error {
    Error::new(Kind::NoItem, why)
}

fn json(ids: impl IntoIterator<Item = i64>) -> String {
    let ids: Vec<String> = ids.into_iter().map(|i| i.to_string()).collect();
    format!("[{}]", ids.join(","))
}

fn run<T: Send + 'static>(
    db: &Db,
    f: impl FnOnce(&Transaction<'_>) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let done = db.writer().call(move |c| {
        let tx = c
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql)?;
        let out = f(&tx)?;
        tx.commit().map_err(sql)?;
        Ok(out)
    });
    done.recv()
        .map_err(|_| Error::new(Kind::Writer, "the writer job stopped"))?
}

/// The items `ids` (a JSON list) with each frame of their series, also in the trash.
const WHOLE: &str = "SELECT value FROM json_each(?1) \
     UNION SELECT id FROM item WHERE burst_id IN (SELECT burst_id FROM item WHERE id IN (SELECT value FROM json_each(?1)))";

/// The state of [`WHOLE`] of `ids`. The call fails while a lock moves one of these pictures.
fn before(tx: &Transaction<'_>, ids: &str) -> Result<Before, Error> {
    let busy = format!("SELECT EXISTS (SELECT 1 FROM vault_op WHERE item_id IN ({WHOLE}))");
    if tx.query_row(&busy, [ids], |r| r.get(0)).map_err(sql)? {
        return Err(refuse("vernicia locks or unlocks one of the pictures"));
    }
    let text = format!(
        "SELECT i.id, b.cover_id, i.burst_fixed FROM item i LEFT JOIN burst b ON b.id = i.burst_id \
         WHERE i.id IN ({WHOLE}) ORDER BY i.id"
    );
    let mut s = tx.prepare(&text).map_err(sql)?;
    let rows = s.query_map([ids], |r| {
        Ok(Old {
            item: r.get(0)?,
            cover: r.get(1)?,
            fixed: r.get(2)?,
        })
    });
    let rows = rows.map_err(sql)?.collect::<Result<_, _>>();
    rows.map(Before).map_err(sql)
}

/// Deletes the series of the items `all`. The delete of a series takes each frame out of it. Gives the count of the series.
fn dissolve(tx: &Transaction<'_>, all: &str) -> Result<usize, Error> {
    tx.execute(
        "DELETE FROM burst WHERE id IN (SELECT burst_id FROM item WHERE id IN (SELECT value FROM json_each(?1)))",
        [all],
    )
    .map_err(sql)
}

/// Makes one series of the items `all`, which are in none. The first item of `covers` in capture order that is not in the trash
/// is its main picture. With less than two such items, it makes none.
fn unite(tx: &Transaction<'_>, all: &str, covers: &str) -> Result<(), Error> {
    let live = "FROM item WHERE id IN (SELECT value FROM json_each(?1)) AND trashed_at IS NULL";
    let n: i64 = tx
        .query_row(&format!("SELECT count(*) {live}"), [all], |r| r.get(0))
        .map_err(sql)?;
    if n < 2 {
        return Ok(());
    }
    let text = format!(
        "INSERT INTO burst (cover_id) SELECT id {live} ORDER BY id NOT IN (SELECT value FROM json_each(?2)), \
         capture_ts, coalesce(subsec_ms, 0), coalesce(seq_no, 0), id LIMIT 1"
    );
    tx.execute(&text, [all, covers]).map_err(sql)?;
    let set = tx.last_insert_rowid();
    tx.execute(
        "UPDATE item SET burst_id = ?2 WHERE id IN (SELECT value FROM json_each(?1))",
        params![all, set],
    )
    .map_err(sql)?;
    Ok(())
}

fn fix(tx: &Transaction<'_>, all: &str) -> Result<(), Error> {
    tx.execute(
        "UPDATE item SET burst_fixed = 1 WHERE id IN (SELECT value FROM json_each(?1))",
        [all],
    )
    .map(drop)
    .map_err(sql)
}

/// Takes the series of `items` apart. Each picture is then on its own. An item in no series does not change.
pub fn split(db: &Db, items: Vec<i64>) -> Result<Done, Error> {
    run(db, move |tx| {
        let mut before = before(tx, &json(items))?;
        before.0.retain(|o| o.cover.is_some());
        let all = json(before.0.iter().map(|o| o.item));
        let count = dissolve(tx, &all)?;
        if count == 0 {
            return Err(refuse("the pictures are in no series"));
        }
        fix(tx, &all)?;
        Ok(Done { before, count })
    })
}

/// Makes one series of `items`. An item that stands for a series brings each picture of it.
pub fn make(db: &Db, items: Vec<i64>) -> Result<Done, Error> {
    run(db, move |tx| {
        let ids = json(items);
        let bad: Option<bool> = tx
            .query_row(
                "SELECT max(i.kind IS NOT 'photo' OR i.trashed_at IS NOT NULL OR i.hidden) FROM json_each(?1) j \
                 LEFT JOIN item i ON i.id = j.value",
                [&ids],
                |r| r.get(0),
            )
            .map_err(sql)?;
        if bad != Some(false) {
            return Err(refuse("a series can only have photos of the library"));
        }
        let before = before(tx, &ids)?;
        let count = before.0.len();
        if !(2..=BURST_MAX).contains(&count) {
            return Err(refuse(&format!("a series has 2 to {BURST_MAX} photos")));
        }
        let all = json(before.0.iter().map(|o| o.item));
        dissolve(tx, &all)?;
        unite(tx, &all, &ids)?;
        fix(tx, &all)?;
        Ok(Done { before, count })
    })
}

/// VIEW-032: the pictures of the series with the main picture `main`, without `main`, hidden pictures and the ones in the trash.
/// Also the state of these pictures and of `main`, for [`rejoin`]. The call fails when `main` is not the main picture of its
/// series now, and while a lock moves a picture of the series.
pub(crate) fn others(db: &Db, main: i64) -> Result<(Vec<i64>, Before), Error> {
    run(db, move |tx| {
        let mut before = before(tx, &json([main]))?;
        // In a damaged database, two series can have one main picture.
        let mut s = tx
            .prepare(
                "SELECT i.id FROM burst b JOIN item i ON i.burst_id = b.id \
                 WHERE b.id = (SELECT burst_id FROM item WHERE id = ?1) AND b.cover_id = ?1 \
                 AND i.id <> ?1 AND i.trashed_at IS NULL AND i.hidden = 0",
            )
            .map_err(sql)?;
        let ids = s.query_map([main], |r| r.get(0)).map_err(sql)?;
        let ids = ids.collect::<Result<HashSet<i64>, _>>().map_err(sql)?;
        before.0.retain(|o| o.item == main || ids.contains(&o.item));
        match ids.is_empty() {
            true => Err(changed()),
            false => Ok((ids.into_iter().collect(), before)),
        }
    })
}

/// The series is not the one that the user saw.
pub(crate) fn changed() -> Error {
    refuse("the series changed")
}

/// VIEW-032: puts the pictures of `before` from [`others`] together again after the trash: the schema takes a series apart when it
/// has one picture out of the trash. When the main picture is in a series now, the others join it. A picture in the trash or in
/// a series does not join.
///
/// A choice of the user since then stays (LIB-046). A picture whose mark `burst_fixed` changed does not join. When the mark of
/// the main picture changed, or the user put it in a series with a picture that is not in `before`, no picture joins. No picture
/// joins also when the series gets more than [`BURST_MAX`] pictures.
pub(crate) fn rejoin(db: &Db, before: Before) -> Result<(), Error> {
    run(db, move |tx| {
        let all = json(before.0.iter().map(|o| o.item));
        // The check for a lock at work.
        self::before(tx, &all)?;
        let main = before.0.iter().find(|o| Some(o.item) == before.main());
        let Some(main) = main else { return Ok(()) };
        let now = tx
            .query_row(
                "SELECT burst_id, burst_fixed FROM item WHERE id = ?1",
                [main.item],
                |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, bool>(1)?)),
            )
            .optional()
            .map_err(sql)?;
        let Some((set, fixed)) = now.filter(|n| n.1 == main.fixed) else {
            return Ok(());
        };
        let mut s = tx
            .prepare("SELECT id FROM item WHERE burst_id = ?1")
            .map_err(sql)?;
        let own = s.query_map([set], |r| r.get(0)).map_err(sql)?;
        let own = own.collect::<Result<Vec<i64>, _>>().map_err(sql)?;
        if fixed && own.iter().any(|i| before.0.iter().all(|o| o.item != *i)) {
            return Ok(());
        }
        let mut s = tx
            .prepare(
                "SELECT EXISTS (SELECT 1 FROM item WHERE id = ?1 AND burst_fixed = ?2 AND burst_id IS NULL \
                 AND trashed_at IS NULL)",
            )
            .map_err(sql)?;
        let mut free = Vec::new();
        for o in &before.0 {
            let joins = s.query_row(params![o.item, o.fixed], |r| r.get(0));
            if joins.map_err(sql)? {
                free.push(o.item);
            }
        }
        if own.len() + free.len() > BURST_MAX {
            return Ok(());
        }
        let free = json(free);
        match set {
            Some(set) => tx
                .execute(
                    "UPDATE item SET burst_id = ?2 WHERE id IN (SELECT value FROM json_each(?1))",
                    params![free, set],
                )
                .map(drop)
                .map_err(sql),
            None => unite(tx, &free, &json([main.item])),
        }
    })
}

/// Gives the pictures the series of `before` again. A picture that is gone has no place in it.
pub fn undo(db: &Db, before: Before) -> Result<(), Error> {
    run(db, move |tx| {
        let all = json(before.0.iter().map(|o| o.item));
        // The check for a lock at work.
        self::before(tx, &all)?;
        dissolve(tx, &all)?;
        let mut frames: Vec<_> = before
            .0
            .iter()
            .filter_map(|o| Some((o.cover?, o.item)))
            .collect();
        frames.sort_unstable();
        for own in frames.chunk_by(|a, b| a.0 == b.0) {
            unite(tx, &json(own.iter().map(|f| f.1)), &json([own[0].0]))?;
        }
        let free = before.0.iter().filter(|o| !o.fixed).map(|o| o.item);
        tx.execute(
            "UPDATE item SET burst_fixed = 0 WHERE id IN (SELECT value FROM json_each(?1))",
            [json(free)],
        )
        .map_err(sql)?;
        Ok(())
    })
}
