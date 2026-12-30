//! LIB-046: the user takes a series apart, or makes one of the pictures that he selected. Only the database has the series, so no
//! file changes. Each item of such a command gets the mark `burst_fixed`: no later import puts it in another series.

use rusqlite::{Transaction, TransactionBehavior, params};

use crate::db::{Db, Error, Kind, sql};
use crate::import::BURST_MAX;

/// The series of the items before a command, for [`undo`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Before(Vec<Old>);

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
