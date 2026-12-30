//! The places of the items in the grid. [`Layout`] is the only code that knows the three views (VIEW-008). A layout has
//! sections. Inside a section, the items fill each row. A section starts a new row after a gap. The view decides which
//! dates start a section: each date, each month, or only the first one.
//!
//! [`starts`] reads each item one time for each new order. After that, a layout has work for each date only, and each
//! question is a binary search over the dates or the sections.

use std::ops::Range;
use std::rc::Rc;

use vernicia_core::grid::Entry;

use crate::ruler::{Date, Kind};

/// The first item of a date.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Start {
    pub pos: usize,
    pub date: Date,
    pub kind: Kind,
    /// The number of its month in the library, from 0.
    pub month: usize,
}

/// The dates of `entries`, in the grid order.
pub fn starts(entries: &[Entry]) -> Vec<Start> {
    let mut out: Vec<Start> = Vec::new();
    let mut day = None;
    for (pos, e) in entries.iter().enumerate() {
        // The calendar costs more than the day number, and most items have the day of the item before.
        if day.replace(e.day()) == Some(e.day()) {
            continue;
        }
        let date = Date::new(e.capture_ts);
        let last = out.last();
        let kind = Kind::of_change(last.map(|s| &s.date), &date).unwrap_or(Kind::Day);
        let month = last.map_or(0, |s| s.month + usize::from(kind > Kind::Day));
        out.push(Start {
            pos,
            date,
            kind,
            month,
        });
    }
    out
}

/// The gap before a section that starts with a day, a month or a year, as a part of a row.
const GAPS: [f64; 3] = [0.12, 0.18, 0.26];

/// The most dates that [`Layout::date_rows`] reads on each side of a place. It counts dates and not rows, and many dates can
/// start in one row. Then these dates can be in fewer rows than one side of the axis of a pressed ruler can use. The other
/// rows have the weight of a row with no new date.
const NEAR: usize = 20_000;

/// A move of the focus with a key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Back,
    Forward,
    Up,
    Down,
    PageUp,
    PageDown,
    First,
    Last,
}

/// VIEW-018: a point of a picture that a new size of the pictures keeps in its place.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hold {
    pub pos: usize,
    /// The point, as a part of the height of the row.
    pub part: f64,
    /// Its distance from the top of the view.
    pub y: f64,
}

/// A piece of the line of a date: it is at `y` from the column `from` to the column `to`. At the column 0 it goes on
/// into the ruler.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Line {
    pub y: f64,
    pub from: usize,
    pub to: usize,
    pub kind: Kind,
}

/// The step of a line: at the left side of the column `at`, from `y` to `end`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Step {
    pub y: f64,
    pub end: f64,
    pub at: usize,
    pub kind: Kind,
}

/// The items of full rows, up to the next section.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Section {
    pos: usize,
    /// The top of its first row.
    top: f64,
    /// The place of the line of its first date: in the middle of the gap before it. The first section has no gap.
    line: f64,
}

/// The rows of the grid. A clone copies no list. All rows have the same height. A place is in pixels from the top of the first row.
#[derive(Debug, Clone, PartialEq)]
pub struct Layout {
    pub columns: usize,
    pub row: f64,
    /// The smallest change of the date that starts a section. `None` is the continuous view.
    pub split: Option<Kind>,
    len: usize,
    starts: Rc<[Start]>,
    sections: Rc<[Section]>,
}

impl Default for Layout {
    fn default() -> Self {
        Self::new(0, Rc::default(), 1, 1.0, None)
    }
}

#[cfg(test)]
thread_local! {
    /// The dates that the questions looked at.
    static READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// A question looks at one date.
fn read<T>(date: T) -> T {
    #[cfg(test)]
    READS.set(READS.get() + 1);
    date
}

impl Layout {
    /// `len` items with the dates `starts`, in rows of `columns` items and `row` pixels.
    pub fn new(
        len: usize,
        starts: Rc<[Start]>,
        columns: usize,
        row: f64,
        split: Option<Kind>,
    ) -> Self {
        let mut l = Self {
            columns: columns.max(1),
            row,
            split,
            len,
            starts,
            sections: Rc::default(),
        };
        let mut sections: Vec<Section> = Vec::new();
        for s in l.starts.iter().map(read) {
            let (mut top, mut line) = (0.0, 0.0);
            if let Some(last) = sections.last() {
                if split.is_none_or(|k| s.kind < k) {
                    continue;
                }
                let gap = l.gap(s.kind);
                top = last.top + l.rows(last.pos..s.pos) as f64 * row + gap;
                line = top - gap / 2.0;
            }
            let pos = s.pos;
            sections.push(Section { pos, top, line });
        }
        l.sections = sections.into();
        l
    }

    /// The count of the items.
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The gap before a date of `kind`: full steps of 4 pixels, as the size of a cell.
    fn gap(&self, kind: Kind) -> f64 {
        (self.row * GAPS[kind as usize] / 4.0).round() * 4.0
    }

    /// The items of the section `i`.
    fn items(&self, i: usize) -> Range<usize> {
        let start = |i: usize| self.sections.get(i).map(read).map_or(self.len, |s| s.pos);
        start(i)..start(i + 1)
    }

    fn top(&self, i: usize) -> f64 {
        self.sections.get(i).map_or(0.0, |s| s.top)
    }

    fn rows(&self, items: Range<usize>) -> usize {
        items.len().div_ceil(self.columns)
    }

    /// The section of the item `pos`.
    fn section(&self, pos: usize) -> usize {
        self.sections
            .partition_point(|s| read(s).pos <= pos)
            .saturating_sub(1)
    }

    /// The index of the date of the item `pos`.
    fn start_at(&self, pos: usize) -> usize {
        self.starts
            .partition_point(|s| read(s).pos <= pos)
            .saturating_sub(1)
    }

    /// The date of the item `pos`.
    pub fn start(&self, pos: usize) -> Option<&Start> {
        self.starts.get(self.start_at(pos))
    }

    /// The height of all rows.
    pub fn height(&self) -> f64 {
        let last = self.sections.len().saturating_sub(1);
        self.top(last) + self.rows(self.items(last)) as f64 * self.row
    }

    /// The top of the row of the item `pos`, and its column.
    pub fn place(&self, pos: usize) -> (f64, usize) {
        let i = self.section(pos);
        let n = pos - self.items(i).start;
        let y = self.top(i) + (n / self.columns) as f64 * self.row;
        (y, n % self.columns)
    }

    /// The first item of the row that `round` gives for the rows from the top of a section to `y`, or of the next
    /// section when this one has no such row. The count of the items when no row is left.
    fn find(&self, y: f64, round: fn(f64) -> f64) -> usize {
        let i = self
            .sections
            .partition_point(|s| read(s).top <= y)
            .saturating_sub(1);
        let items = self.items(i);
        // The cast of a large or negative number stops at the ends of the type.
        let row = round((y - self.top(i)) / self.row) as usize;
        match row < self.rows(items.clone()) {
            true => items.start + row * self.columns,
            false => items.end,
        }
    }

    /// The first item of the row at `y`. In a gap, it is the row after it.
    pub fn row_at(&self, y: f64) -> usize {
        self.find(y, f64::floor)
    }

    /// The first item of the first row that starts at `y` or after it.
    pub fn row_from(&self, y: f64) -> usize {
        // A position from a calculation can be a very small part above the row.
        self.find(y, |r| (r - 1e-6).ceil())
    }

    /// The first item of the first row that is in view with its full height at the scroll position `value`, or else of
    /// the last row. The library has at least one item.
    pub fn first_full(&self, value: f64) -> usize {
        let last = self.len.saturating_sub(1);
        self.row_from(value).min(last - self.place(last).1)
    }

    /// The items of the rows from `y` to `end`.
    pub fn between(&self, y: f64, end: f64) -> Range<usize> {
        self.row_at(y)..self.row_from(end)
    }

    /// The scroll position that keeps the item `pos` at `below` pixels from the top of the view.
    pub fn keep(&self, pos: usize, below: f64, page: f64) -> f64 {
        let end = (self.height() - page).max(0.0);
        (self.place(pos).0 - below).clamp(0.0, end)
    }

    /// The point at `y` in the view of the scroll position `value`, `across` cells from the first column. Next to the pictures,
    /// it is the nearest point of one. The library has at least one item.
    pub fn hold(&self, value: f64, y: f64, across: f64) -> Hold {
        let pos = self.near(value + y, across);
        let top = self.place(pos).0;
        let part = ((value + y - top) / self.row).clamp(0.0, 1.0);
        let y = top + part * self.row - value;
        Hold { pos, part, y }
    }

    /// The middle of the item `pos`, when a part of it is in the view of `page` pixels from `value`.
    pub fn hold_item(&self, pos: usize, value: f64, page: f64) -> Option<Hold> {
        let y = self.place(pos).0 - value;
        let part = 0.5;
        (y + self.row > 0.0 && y < page).then_some(Hold {
            pos,
            part,
            y: y + part * self.row,
        })
    }

    /// The scroll position that keeps `hold`. It goes from `low`, which is below 0 when a row can be over the first pictures.
    pub fn held(&self, hold: &Hold, low: f64, page: f64) -> f64 {
        let value = self.place(hold.pos).0 - hold.y + hold.part * self.row;
        value.min(self.height() - page).max(low).round()
    }

    /// The item that a key goes to from the item `pos`. A row with fewer items gives its last one. `page` is the height
    /// of the view. The library has at least one item.
    pub fn go(&self, pos: usize, to: Move, page: f64) -> usize {
        let last = self.len.saturating_sub(1);
        let (y, column) = self.place(pos);
        // The item at the column of `pos` in the row that starts with `first`.
        let across = |first: usize| {
            let end = self.items(self.section(first)).end;
            (first + column).min(end - 1)
        };
        // A page keeps one row of the view, and it goes at least one row.
        let page = (page - self.row).max(self.row);
        let row = pos - column;
        match to {
            Move::Back => pos.saturating_sub(1),
            Move::Forward => (pos + 1).min(last),
            Move::First => 0,
            Move::Last => last,
            Move::Up | Move::PageUp if row == 0 => pos,
            Move::Up => across(self.first_of_row(row - 1)),
            Move::PageUp => across(self.first_full(y - page).min(self.first_of_row(row - 1))),
            Move::Down | Move::PageDown => {
                let next = self.row_from(y + self.row);
                if next > last {
                    return pos;
                }
                match to {
                    Move::Down => across(next),
                    _ => across(self.row_at(y + page).clamp(next, self.first_of_row(last))),
                }
            }
        }
    }

    fn first_of_row(&self, pos: usize) -> usize {
        pos - self.place(pos).1
    }

    /// The items in the rectangle from `y` to `end` and from `left` to `right`, in cells: one range for each row.
    pub fn inside(&self, (y, end): (f64, f64), (left, right): (f64, f64)) -> Vec<Range<usize>> {
        let mut out = Vec::new();
        let mut first = self.row_at(y.max(0.0));
        while first < self.len && self.place(first).0 <= end {
            let next = (first + self.columns).min(self.items(self.section(first)).end);
            let from = first + left.max(0.0) as usize;
            let to = (first + (right.max(-1.0).floor() + 1.0) as usize).min(next);
            if from < to {
                out.push(from..to);
            }
            first = next;
        }
        out
    }

    /// The item at `y` and at `across` cells from the first column, or the last one before this place in its row. In a gap,
    /// it is an item of the row after it. The library has at least one item.
    pub fn near(&self, y: f64, across: f64) -> usize {
        let first = self.row_at(y.max(0.0)).min(self.len.saturating_sub(1));
        let first = self.first_of_row(first);
        let end = (first + self.columns).min(self.items(self.section(first)).end);
        (first + across.max(0.0) as usize).min(end - 1)
    }

    /// VIEW-009: the lines of the dates in the view of `page` pixels from `value`, from the top to the bottom. Where two
    /// lines are at one place, the more important one shows. The first date has no line. In the first and in the last row
    /// of a section, the line of a date joins the line of the section above or below.
    pub fn lines(&self, value: f64, page: f64) -> (Vec<Line>, Vec<Step>) {
        let (mut lines, mut steps) = (Vec::new(), Vec::new());
        // One more row on each side: the line of a date can be under its row or above it.
        let view = self.between(value - self.row, value + page + self.row);
        let from = self
            .starts
            .partition_point(|s| read(s).pos < view.start.max(1));
        let starts = self.starts[from..].iter();
        let starts = starts.take_while(|s| read(s).pos < view.end);
        // The most important line of each column at the top of one row and at its bottom.
        let empty = vec![None; self.columns];
        let (mut y, mut top, mut bottom) = (0.0, empty.clone(), empty.clone());
        let mut flush = |y: f64, at: &[Option<Kind>]| {
            let mut from = 0;
            for run in at.chunk_by(|a, b| a == b) {
                let to = from + run.len();
                lines.extend(run[0].map(|kind| Line { y, from, to, kind }));
                from = to;
            }
        };
        for s in starts {
            let (row, column) = self.place(s.pos);
            if row != y {
                flush(y, &top);
                top = std::mem::replace(&mut bottom, empty.clone());
                if row != y + self.row {
                    flush(y + self.row, &top);
                    top.fill(None);
                }
                y = row;
            }
            let i = self.section(s.pos);
            let section = self.sections[i];
            if s.pos == section.pos {
                flush(section.line, &vec![Some(s.kind); self.columns]);
                continue;
            }
            let (mut from, end) = (row, self.under(i, row));
            if i > 0 && row == section.top {
                from = section.line;
            } else {
                for c in &mut top[column..] {
                    *c = (*c).max(Some(s.kind));
                }
            }
            if end == row + self.row {
                for c in &mut bottom[..column] {
                    *c = (*c).max(Some(s.kind));
                }
            }
            if column > 0 {
                steps.push(Step {
                    y: from,
                    end,
                    at: column,
                    kind: s.kind,
                });
            }
        }
        flush(y, &top);
        flush(y + self.row, &bottom);
        (lines, steps)
    }

    /// The place of a line under the row at `y` of the section `i`: under the last row, it is the line of the next section.
    fn under(&self, i: usize, y: f64) -> f64 {
        let end = y + self.row;
        let next = self.sections.get(i + 1).map(read);
        // The gap is smaller than a row.
        next.filter(|n| n.top < end + self.row)
            .map_or(end, |n| n.line)
    }

    /// The tops of the rows whose first item is the first one with a new date, from the top to the bottom. A date that
    /// starts inside a row is new in the next row. It reads only [`NEAR`] dates on each side of the place `y`.
    pub fn date_rows(&self, y: f64) -> Vec<f64> {
        let mut out: Vec<f64> = Vec::new();
        let at = self.start_at(self.row_at(y));
        let to = (at + NEAR).min(self.starts.len());
        let near = &self.starts[at.saturating_sub(NEAR)..to];
        let mut i = near.first().map_or(0, |s| self.section(s.pos));
        let mut items = self.items(i);
        for s in near.iter().map(read) {
            while s.pos >= items.end && i + 1 < self.sections.len() {
                i += 1;
                items = self.items(i);
            }
            let row = (s.pos - items.start).div_ceil(self.columns);
            let y = self.top(i) + row as f64 * self.row;
            // The next section has its own first date.
            if row < self.rows(items.clone()) && out.last() != Some(&y) {
                out.push(y);
            }
        }
        out
    }

    /// The dates whose lines reach the ruler at the scroll position `value`: the place of the line, and the dates that
    /// start there. The first date is at 0.
    pub fn marks(&self, value: f64, page: f64) -> Vec<(f64, &[Start])> {
        let view = self.between(value - self.row, value + page + self.row);
        let from = self.starts.partition_point(|s| read(s).pos < view.start);
        let to = self.starts.partition_point(|s| read(s).pos < view.end);
        let line = |s: &Start| {
            let i = self.section(s.pos);
            match self.place(s.pos) {
                _ if s.pos == self.sections[i].pos => self.sections[i].line,
                (y, 0) => y,
                (y, _) => self.under(i, y),
            }
        };
        self.starts[from..to]
            .chunk_by(|a, b| line(a) == line(b))
            .map(|s| (line(&s[0]), s))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2024-01-01.
    const YEAR: i64 = 19_723;

    const VIEWS: [Option<Kind>; 3] = [None, Some(Kind::Month), Some(Kind::Day)];

    /// `(day, items)` pairs, newest first.
    fn entries(days: &[(i64, usize)]) -> Vec<Entry> {
        let all = days.iter().flat_map(|&(d, n)| std::iter::repeat_n(d, n));
        let entry = |(i, d): (usize, i64)| Entry {
            id: i as i64,
            capture_ts: d * 86_400 + 43_200,
        };
        all.enumerate().map(entry).collect()
    }

    fn layout(days: &[(i64, usize)], columns: usize, split: Option<Kind>) -> Layout {
        let e = entries(days);
        Layout::new(e.len(), starts(&e).into(), columns, 100.0, split)
    }

    /// 2024-01-02, 2024-01-01, 2023-12-31, 2023-12-30 and 2023-11-30.
    const DAYS: [(i64, usize); 5] = [
        (YEAR + 1, 5),
        (YEAR, 2),
        (YEAR - 1, 3),
        (YEAR - 2, 1),
        (YEAR - 32, 7),
    ];

    #[test]
    fn each_date_has_its_first_item() {
        let got: Vec<_> = starts(&entries(&DAYS))
            .iter()
            .map(|s| (s.pos, s.date.day, s.kind, s.month))
            .collect();
        use Kind::{Day, Month, Year};
        assert_eq!(
            got,
            [
                (0, 2, Year, 0),
                (5, 1, Day, 0),
                (7, 31, Year, 1),
                (10, 30, Day, 1),
                (11, 30, Month, 2)
            ]
        );
    }

    /// VIEW-008: a date starts a new row, and the gap is larger at a month and at a year.
    #[test]
    fn a_date_starts_a_row_after_a_gap() {
        let l = layout(&DAYS, 3, Some(Kind::Day));
        let y = |pos| l.place(pos);
        assert_eq!((y(0), y(2), y(3)), ((0.0, 0), (0.0, 2), (100.0, 0)));
        assert_eq!([y(5), y(7)], [(212.0, 0), (340.0, 0)]);
        assert_eq!([y(10), y(11)], [(452.0, 0), (572.0, 0)]);
        assert_eq!(l.height(), 872.0);
        let c = layout(&DAYS, 3, None);
        assert_eq!((c.place(5), c.height()), ((100.0, 2), 600.0));
        // By month, the rows of 7 + 4 + 7 items are full, and a day starts no row.
        let m = layout(&DAYS, 3, Some(Kind::Month));
        assert_eq!([m.place(5), m.place(7)], [(100.0, 2), (328.0, 0)]);
        assert_eq!([m.place(10), m.place(11)], [(428.0, 0), (548.0, 0)]);
        assert_eq!(m.height(), 848.0);
    }

    /// VIEW-018: at each size and in each view, the point of a picture stays at its place in the view, also after a row of
    /// sizes. Only the ends of the library move it. A cell has the same gaps at each size.
    #[test]
    fn a_new_size_keeps_the_point_of_a_picture() {
        let days: Vec<_> = (0..400).map(|d| (YEAR - d, 1 + d as usize % 37)).collect();
        let e = entries(&days);
        let (page, width) = (900.0, 1900.0);
        let at = |cell: f64, split| {
            let columns = (width / cell) as usize;
            Layout::new(e.len(), starts(&e).into(), columns, cell, split)
        };
        for split in VIEWS {
            let first = at(136.0, split);
            let value = (first.height() / 2.0).round();
            for y in [0.0, 333.0, 899.0] {
                let hold = first.hold(value, y, 7.3);
                assert_eq!(first.held(&hold, 0.0, page), value, "the same size");
                assert!((0.0..=1.0).contains(&hold.part));
                for cell in [72.0, 100.0, 136.0, 268.0, 400.0, 532.0] {
                    let l = at(cell, split);
                    let v = l.held(&hold, 0.0, page);
                    let now = l.place(hold.pos).0 + hold.part * cell - v;
                    assert!((now - hold.y).abs() <= 0.5, "{split:?} {cell} {y}: {now}");
                }
                assert_eq!(first.held(&hold, 0.0, page), value, "the way back");
            }
            // The top of the library stays at the top, and the end does not leave the view.
            let top = first.hold(0.0, 10.0, 0.0);
            assert_eq!(at(72.0, split).held(&top, 0.0, page), 0.0);
            // Room for a row over the first pictures.
            let top = first.hold(-40.0, 50.0, 0.0);
            assert_eq!(at(72.0, split).held(&top, -40.0, page), -40.0);
            let end = first.height() - page;
            let last = first.hold(end, page - 1.0, 0.0);
            let l = at(72.0, split);
            assert!(l.held(&last, 0.0, page) <= l.height() - page);
            let pos = first.first_full(value);
            let hold = first.hold_item(pos, value, page).unwrap();
            assert!(hold.y > 0.0 && hold.y < page && hold.part == 0.5);
            assert_eq!(first.hold_item(0, value, page), None, "out of view");
        }
    }

    /// Over all positions of the three views, each question gives the same as a search over all items.
    #[test]
    fn each_answer_is_the_one_of_a_full_search() {
        for split in VIEWS {
            for columns in 1..9 {
                let l = layout(&DAYS, columns, split);
                let all: Vec<_> = (0..18).map(|p| (p, l.place(p))).collect();
                let first = |f: &dyn Fn(f64) -> bool| {
                    all.iter().find(|(_, (y, _))| f(*y)).map_or(18, |(p, _)| *p)
                };
                for y in -150..2_000 {
                    let y = f64::from(y);
                    assert_eq!(l.row_at(y), first(&|t| t + 100.0 > y), "{split:?} {y}");
                    assert_eq!(l.row_from(y), first(&|t| t >= y), "{split:?} {y}");
                    let rect = l.inside((y, y + 130.0), (1.5, 3.2));
                    let got: Vec<usize> = rect.into_iter().flatten().collect();
                    let y = y.max(0.0);
                    let hit = |&&(_, (t, c)): &&(usize, (f64, usize))| {
                        t + 100.0 > y && t <= y + 130.0 && (1..4).contains(&c)
                    };
                    if y > 0.0 {
                        let want: Vec<usize> = all.iter().filter(hit).map(|(p, _)| *p).collect();
                        assert_eq!(got, want, "{split:?} {columns} {y}");
                    }
                }
            }
        }
    }

    /// Each place in a cell gives its item. A place outside of the cells gives an item next to it.
    #[test]
    fn each_place_has_a_near_item() {
        for split in VIEWS {
            let l = layout(&[(9, 7), (8, 1), (3, 5)], 3, split);
            for pos in 0..l.len() {
                let (y, column) = l.place(pos);
                assert_eq!(l.near(y + 1.0, column as f64 + 0.5), pos);
            }
            assert_eq!(l.near(-5.0, -1.0), 0);
            assert_eq!(l.near(1e9, 9.0), l.len() - 1);
        }
        // The row of the date ends before the place, and a gap belongs to the row after it.
        let l = layout(&[(9, 7), (8, 1), (3, 5)], 3, Some(Kind::Day));
        assert_eq!(l.near(l.place(6).0 + 1.0, 2.5), 6);
        assert_eq!(l.near(l.place(8).0 - 1.0, 1.5), 9);
    }

    /// VIEW-008: the arrow keys go to the row above and below in the same column, or to the last item of a short row.
    /// Each item comes back with Home, and no key leaves the library.
    #[test]
    fn the_keys_follow_the_rows() {
        let l = layout(&DAYS, 3, Some(Kind::Day));
        let go = |pos, to| l.go(pos, to, 250.0);
        assert_eq!([go(2, Move::Down), go(4, Move::Down)], [4, 6]);
        assert_eq!([go(9, Move::Down), go(10, Move::Down)], [10, 11]);
        assert_eq!([go(9, Move::Up), go(13, Move::Up)], [6, 10]);
        assert_eq!([go(1, Move::Up), go(17, Move::Down)], [1, 17]);
        assert_eq!([go(4, Move::Forward), go(5, Move::Back)], [5, 4]);
        for split in VIEWS {
            for columns in 1..9 {
                let l = layout(&DAYS, columns, split);
                for (key, back) in [(Move::Down, Move::Up), (Move::PageDown, Move::PageUp)] {
                    for (key, end) in [(key, 17), (back, 0)] {
                        let row = |p| l.place(p).0;
                        let mut pos = 17 - end;
                        while row(pos) != row(end) {
                            let next = l.go(pos, key, 250.0);
                            assert!(next != pos && next < 18, "{key:?} stops at {pos}");
                            let way = (row(next) - row(pos)).abs();
                            assert!(way <= 230.0, "{key:?} from {pos} to {next}");
                            pos = next;
                        }
                        assert_eq!(l.go(pos, key, 250.0), pos);
                    }
                }
            }
        }
    }

    /// VIEW-009: a date in the middle of a row has a line under the older row part, a step and a line above its items.
    #[test]
    fn a_line_has_a_step_at_the_first_item() {
        let l = layout(&DAYS, 3, None);
        // The rows: 0..3, 3..6 (5 is a day), 6..9 (7 is a year), 9..12 (10 a day, 11 a month), 12..15, 15..18.
        let (lines, steps) = l.lines(0.0, 600.0);
        use Kind::{Day, Month, Year};
        let line = |y, from, to, kind| Line { y, from, to, kind };
        assert_eq!(
            lines,
            [
                line(100.0, 2, 3, Day),
                line(200.0, 0, 1, Day),
                line(200.0, 1, 3, Year),
                line(300.0, 0, 1, Year),
                line(300.0, 1, 2, Day),
                line(300.0, 2, 3, Month),
                line(400.0, 0, 2, Month),
            ]
        );
        let step = |y, at, kind| {
            let end = y + 100.0;
            Step { y, end, at, kind }
        };
        assert_eq!(
            steps,
            [
                step(100.0, 2, Day),
                step(200.0, 1, Year),
                step(300.0, 1, Day),
                step(300.0, 2, Month)
            ]
        );
        // A date at the start of a row has one straight line.
        let (lines, steps) = layout(&DAYS, 5, None).lines(0.0, 90.0);
        assert_eq!(lines[0], line(100.0, 0, 2, Day));
        assert_eq!(steps[0], step(100.0, 2, Year));
        let (lines, steps) = layout(&DAYS, 3, Some(Kind::Day)).lines(0.0, 900.0);
        let y: Vec<_> = lines.iter().map(|l| (l.y, l.from, l.to, l.kind)).collect();
        assert_eq!(
            y,
            [
                (206.0, 0, 3, Day),
                (326.0, 0, 3, Year),
                (446.0, 0, 3, Day),
                (562.0, 0, 3, Month)
            ]
        );
        assert!(steps.is_empty());

        // By month, the line of a month is in the gap over all columns. The lines of the days have their steps. In the last
        // row before a gap and in the first row after it, they join the line of the month: 2 days are in each of these rows.
        let days = [(58, 1), (57, 4), (56, 1), (30, 1), (29, 5), (28, 2)];
        let l = layout(&days, 3, Some(Kind::Month));
        // The rows: 0..3 (1 is a day), 3..6 (5 a day), 6..9 (7 a day), 9..12, 12..14 (12 a day).
        assert_eq!(l.place(6), (220.0, 0));
        let (lines, steps) = l.lines(0.0, 900.0);
        assert_eq!(
            lines,
            [
                line(0.0, 1, 3, Day),
                line(100.0, 0, 1, Day),
                line(100.0, 2, 3, Day),
                line(210.0, 0, 3, Month),
                line(320.0, 0, 1, Day),
                line(420.0, 0, 3, Day),
            ]
        );
        let step = |y, end, at| Step {
            y,
            end,
            at,
            kind: Day,
        };
        let want = [
            step(0.0, 100.0, 1),
            step(100.0, 210.0, 2),
            step(210.0, 320.0, 1),
        ];
        assert_eq!(steps, want);
        // The ruler has one mark for the month and for the day above it. Two marks never have less than a row between them.
        let marks: Vec<_> = l
            .marks(0.0, 900.0)
            .iter()
            .map(|m| (m.0, m.1.len()))
            .collect();
        assert_eq!(
            marks,
            [(0.0, 1), (100.0, 1), (210.0, 2), (320.0, 1), (420.0, 1)]
        );
    }

    /// VIEW-009: at each scroll position, the lines in view are the same as in a view of the full library.
    #[test]
    fn the_lines_do_not_depend_on_the_view() {
        for split in VIEWS {
            for columns in 1..9 {
                let l = layout(&DAYS, columns, split);
                let (all, steps) = l.lines(0.0, 2_000.0);
                assert!(!all.is_empty(), "control");
                for value in 0..1_000 {
                    let value = f64::from(value);
                    let shown = |y: f64| y > value && y < value + 250.0;
                    let (lines, part) = l.lines(value, 250.0);
                    let want: Vec<_> = all.iter().filter(|l| shown(l.y)).collect();
                    let got: Vec<_> = lines.iter().filter(|l| shown(l.y)).collect();
                    assert_eq!(got, want, "{split:?} {columns} {value}");
                    assert!(
                        steps
                            .iter()
                            .filter(|s| shown(s.y))
                            .all(|s| part.contains(s))
                    );
                    // Each line at the ruler has its date.
                    let marks = l.marks(value, 250.0);
                    for line in want.iter().filter(|l| l.from == 0) {
                        let mark = marks.iter().find(|m| m.0 == line.y);
                        let kind = mark.and_then(|m| m.1.iter().map(|s| s.kind).max());
                        assert_eq!(kind, Some(line.kind), "{split:?} {columns} {value}");
                    }
                }
            }
        }
    }

    /// The questions of a frame look at a few dates only, also in a library of 500,000 items and 5,000 dates. Control: a
    /// new layout looks at each date.
    #[test]
    fn a_large_library_answers_from_its_dates() {
        let days: Vec<_> = (0..5_000).map(|d| (YEAR - d, 100)).collect();
        for split in VIEWS {
            READS.set(0);
            let l = layout(&days, 7, split);
            assert!(READS.get() >= 5_000, "{}", READS.get());
            for i in 0..2_000 {
                let value = f64::from(i) * 3_000.0;
                READS.set(0);
                let (lines, _) = l.lines(value, 2_000.0);
                let marks = l.marks(value, 2_000.0);
                let items = l.between(value, value + 2_000.0);
                let first = l.first_full(value);
                l.go(first, Move::PageDown, 2_000.0);
                assert!(lines.len() < 9 && marks.len() < 5 && items.len() <= 7 * 22);
                assert!(READS.get() < 1_000, "{} at {value}", READS.get());
            }
        }
    }

    #[test]
    fn an_empty_library_has_no_rows() {
        for split in VIEWS {
            let l = layout(&[], 3, split);
            assert_eq!((l.height(), l.between(0.0, 500.0)), (0.0, 0..0));
            assert!(l.lines(0.0, 500.0).0.is_empty() && l.marks(0.0, 500.0).is_empty());
        }
    }
}
