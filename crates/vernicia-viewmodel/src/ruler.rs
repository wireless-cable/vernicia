//! The date ruler of the grid (VIEW-004): the date at the top of the view and the rows where a new day, month or year
//! starts. [`Grid::ruler`](crate::grid::Grid::ruler) makes it from the rows near the view only. The glue draws it.
//!
//! While the ruler is pressed, it is a scrollbar (VIEW-007): an [`Axis`] over the library, from the first to the last
//! item. The axis goes by rows and only its labels go by time. So a time with no item takes no place, and each row of a
//! day with thousands of items has its own place. A row where a new date starts has more room than the other rows. So the
//! part of the axis that the grid shows is high with many dates and thin with one.

use vernicia_core::grid::Entry;
use vernicia_core::import::civil;

use crate::layout::Layout;

/// The part of the date that changes at a mark. The order is the importance: a year is more than a month.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Day,
    Month,
    Year,
}

impl Kind {
    /// The change from the date `before` to `date`. The first item starts a year. `None` on the same day.
    pub(crate) fn of_change(before: Option<&Date>, date: &Date) -> Option<Self> {
        match before {
            Some(b) if b.year == date.year && b.month == date.month => {
                (b.day != date.day).then_some(Self::Day)
            }
            Some(b) if b.year == date.year => Some(Self::Month),
            _ => Some(Self::Year),
        }
    }
}

/// A capture time in the parts that the ruler shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Date {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
}

impl Date {
    pub fn new(capture_ts: i64) -> Self {
        let (year, month, day) = civil(capture_ts.div_euclid(86_400));
        let minute = (capture_ts.rem_euclid(86_400) / 60) as u32;
        Self {
            year,
            month,
            day,
            hour: minute / 60,
            minute: minute % 60,
        }
    }
}

/// A place in the ruler where a new date starts.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Mark {
    /// The place of the line of the date from the top of the view, or the place on an axis.
    pub y: f64,
    pub kind: Kind,
    pub date: Date,
}

/// The part of the ruler that belongs to one month.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Band {
    /// Its two ends from the top of the view. They can be out of the view.
    pub top: f64,
    pub bottom: f64,
    pub date: Date,
    /// The months of the library change between `true` and `false`, so two months next to each other look different.
    pub odd: bool,
}

/// What the ruler shows for one scroll position.
#[derive(Debug, Clone, PartialEq)]
pub struct Ruler {
    /// The first item of the first full row in view.
    pub now: Date,
    /// The marks in view, from the top to the bottom. Two marks have at least the height of a row between them.
    pub marks: Vec<Mark>,
    /// The months in view, from the top to the bottom.
    pub bands: Vec<Band>,
    /// The height of a row.
    pub row: f64,
    /// The scroll position and the height of the view.
    pub value: f64,
    pub page: f64,
}

impl Ruler {
    /// `entries` in the grid order at the places of `layout`. The view has `page` pixels from `value`. `None` when there
    /// is no item.
    pub fn new(entries: &[Entry], layout: &Layout, value: f64, page: f64) -> Option<Self> {
        if entries.is_empty() || layout.row <= 0.0 {
            return None;
        }
        let first = layout.row_at(value).min(entries.len() - 1);
        let month = |date, odd: usize, top| Band {
            top,
            bottom: page,
            date,
            odd: odd % 2 == 1,
        };
        let mut bands = Vec::new();
        bands.extend(layout.start(first).map(|s| month(s.date, s.month, 0.0)));
        let mut marks = Vec::new();
        for (y, starts) in layout.marks(value, page) {
            let y = y - value;
            // The most important date. With the same kind, the last one: the row below the line starts with it.
            let most = starts.iter().max_by_key(|s| s.kind);
            let (Some(most), Some(last)) = (most, starts.last()) else {
                continue;
            };
            if (0.0..page).contains(&y) {
                marks.push(Mark {
                    y,
                    kind: most.kind,
                    date: most.date,
                });
            }
            if y > 0.0 && y < page && most.kind > Kind::Day {
                if let Some(b) = bands.last_mut() {
                    b.bottom = y;
                }
                bands.push(month(last.date, last.month, y));
            } else if y <= 0.0 {
                bands.clear();
                bands.push(month(last.date, last.month, 0.0));
            }
        }
        let now = entries[layout.first_full(value)];
        Some(Self {
            now: Date::new(now.capture_ts),
            marks,
            bands,
            row: layout.row,
            value,
            page,
        })
    }

    /// The marks that show below the current date, which takes `header` pixels. Each comes with its strength from
    /// [`FAINT`] to 1 at `line` pixels below it. A mark that reaches the current date goes away and never lies under it.
    pub fn labels(&self, header: f64, line: f64) -> impl Iterator<Item = (Mark, f64)> {
        let marks = self.marks.iter().filter(move |m| m.y > header);
        marks.map(move |m| (*m, ((m.y - header) / line).clamp(FAINT, 1.0)))
    }
}

/// The least strength of a label near the current date: a weaker one is hard to read.
const FAINT: f64 = 0.4;

/// The precision of a hand on the ruler, in pixels.
const HAND: f64 = 2.5;
/// At the far end of an axis, a step of [`HAND`] passes at most this many views of the grid. The near part of the next
/// drag has enough range to correct such an error to the row.
const FAR_VIEWS: f64 = 100.0;
/// A step of [`HAND`] changes the distance to the start of the drag by at most about this part.
const FAR_PART: f64 = 0.1;

/// The weight of a row where a new date starts. Each other row has the weight 1.
const DATE: f64 = 6.0;

/// The most growth of a side with `pixels`, for `view` rows in a view of the grid.
fn growth(pixels: f64, view: f64) -> f64 {
    let most = (FAR_VIEWS * view.max(1.0) / HAND).ln();
    most.min(pixels * FAR_PART / HAND).max(0.0)
}

/// The rows for each pixel in the mean, (e^x - 1) / x. They grow with x.
fn mean(x: f64) -> f64 {
    if x < 1e-9 { 1.0 } else { x.exp_m1() / x }
}

/// The count of the dates that get their weight on a side with `pixels` and `rows`: the ones near the press, because far
/// away a pixel has many rows. They take a small part of the side, so the far end stays as exact as with no weight. Near an
/// end of the ruler, that part is too small for one view of the grid. There, the dates can take up to half of the side. A
/// library that fits with no weight must still fit.
fn weighed(pixels: f64, rows: f64, view: f64) -> usize {
    let pixels = pixels.max(0.0);
    let room = pixels * mean(growth(pixels, view));
    let mut free = (room / 20.0).max((DATE - 1.0) * view).min(room / 2.0);
    if rows <= room {
        free = free.min(room - rows);
    }
    // The small part is for the errors of the sums: the library must not go over the end.
    (free / (DATE - 1.0) - 1e-6).max(0.0) as usize
}

/// One side of an axis: `pixels` from the start of the drag to the end of the axis. One pixel is the weight of one row at
/// the start, and the weight of a pixel grows with the distance by the factor `e` in each `pixels / growth` pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Side {
    pixels: f64,
    /// The weight of the rows from the start to the end of the axis.
    rows: f64,
    /// 0 when one pixel or more is there for each row: then each pixel has the same weight.
    growth: f64,
    /// The library has more rows than the axis.
    more: bool,
}

impl Side {
    /// The weight `rows` up to the end of the library, and `view` rows in a view of the grid.
    fn new(pixels: f64, rows: f64, view: f64) -> Self {
        let pixels = pixels.max(0.0);
        let rows = rows.max(0.0);
        let linear = Self {
            pixels,
            rows,
            growth: 0.0,
            more: false,
        };
        if rows <= pixels {
            return linear;
        }
        let most = growth(pixels, view);
        if pixels * mean(most) < rows {
            return Self {
                rows: pixels * mean(most),
                growth: most,
                more: true,
                ..linear
            };
        }
        let (mut low, mut high) = (0.0, most);
        for _ in 0..60 {
            let x = (low + high) / 2.0;
            if pixels * mean(x) < rows {
                low = x;
            } else {
                high = x;
            }
        }
        Self {
            growth: high,
            ..linear
        }
    }

    /// The weight at `d` pixels from the start.
    fn rows_at(&self, d: f64) -> f64 {
        if d >= self.pixels {
            return self.rows;
        }
        if self.growth < 1e-9 {
            return self.rows * d / self.pixels;
        }
        let k = self.pixels / self.growth;
        (k * (d / k).exp_m1()).min(self.rows)
    }

    /// The pixels at the weight `rows` from the start.
    fn pixels_at(&self, rows: f64) -> f64 {
        // At an end of the library, there is no row on this side, and its pixels show nothing.
        if rows <= 0.0 || self.rows <= 0.0 {
            return 0.0;
        }
        if rows >= self.rows {
            return self.pixels;
        }
        if self.growth < 1e-9 {
            return self.pixels * rows / self.rows;
        }
        let k = self.pixels / self.growth;
        k * (rows / k).ln_1p()
    }
}

/// The scale of the pressed ruler. It stays the same during one drag, so a place of the pointer always has the same date.
#[derive(Debug, Clone, PartialEq)]
pub struct Axis {
    /// The place of the press and the scroll position at the press.
    start: f64,
    value: f64,
    /// The height of a row of the grid.
    row: f64,
    up: Side,
    down: Side,
    /// The rows near the press and below the axis where a new date starts, each with the weight of all rows before it. All
    /// are in rows from the top of the library.
    dates: Vec<(f64, f64)>,
}

impl Axis {
    /// An axis from `top` to `bottom` for a press at `y`. The grid is at `value`. It ends at `end`, and its rows and its
    /// view have the heights `row` and `page`. `dates` are the places of the rows where a new date starts
    /// ([`Layout::date_rows`]).
    pub fn new(
        y: f64,
        (top, bottom): (f64, f64),
        value: f64,
        end: f64,
        row: f64,
        page: f64,
        dates: &[f64],
    ) -> Self {
        let (view, at) = (page / row, value / row);
        // The dates nearest to the press get their weight: there, one pixel has less than one row.
        let above = weighed(y - top, at, view);
        let below = weighed(bottom - y, end / row - at, view);
        let from = dates.partition_point(|d| *d < value).saturating_sub(above);
        let to = dates.partition_point(|d| d + row <= value) + below;
        let to = to.min(dates.len());
        let near = dates.get(from..to).unwrap_or_default();
        let weight = |(i, d): (usize, &f64)| (d / row, d / row + i as f64 * (DATE - 1.0));
        let none = Side::new(0.0, 0.0, view);
        let mut axis = Self {
            start: y,
            value,
            row,
            up: none,
            down: none,
            dates: near.iter().enumerate().map(weight).collect(),
        };
        let now = axis.weight(at);
        axis.up = Side::new(y - top, now, view);
        axis.down = Side::new(bottom - y, axis.weight(end / row) - now, view);
        // The view can go over the end of the axis. The dates there take no room on it, so each one has its weight.
        let last = axis.rows(now + axis.down.rows) * row;
        let over = dates[to..].iter().skip_while(|d| **d < last);
        let over = over.take_while(|d| **d < last + page);
        axis.dates = near.iter().chain(over).enumerate().map(weight).collect();
        axis
    }

    /// The weight of the first `rows` rows.
    fn weight(&self, rows: f64) -> f64 {
        match self.dates[..self.dates.partition_point(|d| d.0 <= rows)].last() {
            Some((top, weight)) => weight + (rows - top) + (rows - top).min(1.0) * (DATE - 1.0),
            None => rows,
        }
    }

    /// The count of rows with the weight `weight`: the reverse of [`Axis::weight`].
    fn rows(&self, weight: f64) -> f64 {
        match self.dates[..self.dates.partition_point(|d| d.1 <= weight)].last() {
            Some((top, before)) => {
                let more = weight - before;
                top + (more / DATE).max(more - (DATE - 1.0))
            }
            None => weight,
        }
    }

    /// The scroll position for the pointer at `y`.
    pub fn value_at(&self, y: f64) -> f64 {
        let (d, now) = (y - self.start, self.weight(self.value / self.row));
        if d == 0.0 {
            // With no calculation: a press moves nothing.
            self.value
        } else if d < 0.0 {
            self.rows(now - self.up.rows_at(-d)) * self.row
        } else {
            self.rows(now + self.down.rows_at(d)) * self.row
        }
    }

    /// The place of the scroll position `value`, at most the end of the axis.
    pub fn y_at(&self, value: f64) -> f64 {
        let rows = self.weight(value / self.row) - self.weight(self.value / self.row);
        if rows < 0.0 {
            self.start - self.up.pixels_at(-rows)
        } else {
            self.start + self.down.pixels_at(rows)
        }
    }

    /// The two ends of the part that a view of `page` pixels shows at the scroll position `value`. They are full pixels,
    /// so an end at a date is at the mark of the date. The axis ends at the last scroll position, or before it, and the view
    /// can go over that end. Then the part starts higher by the weight of the rows that have no place below. So it keeps
    /// the size of its dates.
    pub fn shown(&self, value: f64, page: f64) -> (f64, f64) {
        let last = self.weight(self.value / self.row) + self.down.rows;
        let over = (self.weight((value + page) / self.row) - last).max(0.0);
        let top = self.rows(self.weight(value / self.row) - over) * self.row;
        (pixel(self.y_at(top)), pixel(self.y_at(value + page)))
    }

    /// The place of the press.
    pub fn start(&self) -> f64 {
        self.start
    }

    /// The two ends. An end at the start of the drag has no items on its side.
    pub fn ends(&self) -> (f64, f64) {
        let used = |s: &Side| if s.rows > 0.0 { s.pixels } else { 0.0 };
        (self.start - used(&self.up), self.start + used(&self.down))
    }

    /// The library goes on above and below the axis.
    pub fn more(&self) -> (bool, bool) {
        (self.up.more, self.down.more)
    }

    /// The places where a new date starts, at most one for each pixel. It reads one item for each pixel, not the
    /// library.
    pub fn marks(&self, entries: &[Entry], layout: &Layout) -> Vec<Mark> {
        let (top, bottom) = self.ends();
        let at = |y: f64| {
            let first = layout.first_full(self.value_at(y));
            Some((first, Date::new(entries.get(first)?.capture_ts)))
        };
        let mut marks = Vec::new();
        let mut before: Option<Date> = None;
        for i in 0..=(bottom - top).max(0.0) as usize {
            let y = top + i as f64;
            let Some((first, date)) = at(y) else {
                break;
            };
            if let Some(kind) = Kind::of_change(before.as_ref(), &date) {
                // The row above can have many pixels, and they all go to this row. The mark is at the row itself.
                let y = pixel(self.y_at(layout.place(first).0)).max(y);
                marks.push(Mark { y, kind, date });
            }
            before = Some(date);
        }
        marks
    }
}

/// The full pixel of `y`. A very small error of a calculation does not give the pixel before it.
fn pixel(y: f64) -> f64 {
    (y + 1e-6).floor()
}

/// The marks of `marks` that have `space` pixels to each other. A year goes before a month and a month before a day.
/// With the same kind, the one nearer to `start` goes first.
pub fn spaced(marks: &[Mark], start: f64, space: f64) -> Vec<Mark> {
    let mut order: Vec<&Mark> = marks.iter().collect();
    order.sort_by(|a, b| {
        let far = |m: &Mark| (m.y - start).abs();
        b.kind.cmp(&a.kind).then(far(a).total_cmp(&far(b)))
    });
    let mut kept: Vec<Mark> = Vec::new();
    for m in order {
        if kept.iter().all(|k| (k.y - m.y).abs() >= space) {
            kept.push(*m);
        }
    }
    kept.sort_by(|a, b| a.y.total_cmp(&b.y));
    kept
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::starts;

    /// Midday of the days after 1970-01-01, newest first.
    fn entries(days: &[i64]) -> Vec<Entry> {
        let entry = |(i, d): (usize, &i64)| Entry {
            id: i as i64,
            capture_ts: d * 86_400 + 43_200 + 90,
        };
        days.iter().enumerate().map(entry).collect()
    }

    /// 2024-01-01.
    const YEAR: i64 = 19_723;

    fn layout(e: &[Entry], columns: usize, row: f64, split: Option<Kind>) -> Layout {
        Layout::new(e.len(), starts(e).into(), columns, row, split)
    }

    /// VIEW-004: a line has its most important date, and a row with no new day has no mark.
    #[test]
    fn a_line_has_its_most_important_date() {
        let e = entries(&[
            YEAR + 1,
            YEAR + 1, // the first row of the library
            YEAR + 1,
            YEAR + 1, // the same day
            YEAR,
            YEAR - 1, // a new day above the row, and a new year under it
            YEAR - 31,
            YEAR - 32, // 2023-12-01 joins the year. 2023-11-30: a month under the row
            YEAR - 33,
            YEAR - 34, // a day joins the month, and a day under the row
            YEAR - 35,
        ]);
        let r = Ruler::new(&e, &layout(&e, 2, 100.0, None), 0.0, 700.0).unwrap();
        let date = |d: Date| (d.year, d.month, d.day);
        let marks = r.marks.iter().map(|m| (m.y, m.kind, date(m.date)));
        assert_eq!(
            marks.collect::<Vec<_>>(),
            [
                (0.0, Kind::Year, (2024, 1, 2)),
                (200.0, Kind::Day, (2024, 1, 1)),
                (300.0, Kind::Year, (2023, 12, 31)),
                (400.0, Kind::Month, (2023, 11, 30)),
                (500.0, Kind::Day, (2023, 11, 27)),
            ]
        );
        let bands = r.bands.iter().map(|b| (b.top, b.bottom, b.date.month));
        let want = [(0.0, 300.0, 1), (300.0, 400.0, 12), (400.0, 700.0, 11)];
        assert_eq!(bands.collect::<Vec<_>>(), want);
        assert_eq!((r.now.hour, r.now.minute), (12, 1));
    }

    /// VIEW-004: the current date is the one of the first full row, also at the end of the library.
    #[test]
    fn the_current_date_is_the_first_full_row() {
        let e = entries(&(0..50).map(|i| YEAR + 40 - i).collect::<Vec<_>>());
        let l = layout(&e, 1, 100.0, None);
        let day = |value| {
            let now = Ruler::new(&e, &l, value, 300.0).unwrap().now;
            let same = |x: &Entry| Date::new(x.capture_ts) == now;
            e.iter().position(same).unwrap()
        };
        assert_eq!([day(0.0), day(1.0), day(100.0), day(101.0)], [0, 1, 1, 2]);
        assert_eq!(day(4_700.0), 47);
        assert_eq!(day(9_999.0), 49);
        let empty = layout(&[], 1, 100.0, None);
        assert_eq!(Ruler::new(&[], &empty, 0.0, 300.0), None);
    }

    /// VIEW-004: at each scroll position, no label is under the current date, and each one has the room of a row. The
    /// bands fill the view, and a band keeps its look during the scroll.
    #[test]
    fn the_labels_and_the_bands_never_overlap() {
        let e = entries(&(0..400).map(|i| YEAR + 40 - i).collect::<Vec<_>>());
        for split in [None, Some(Kind::Month), Some(Kind::Day)] {
            let l = layout(&e, 3, 100.0, split);
            let mut looks = std::collections::HashMap::new();
            for value in 0..9_000 {
                let r = Ruler::new(&e, &l, f64::from(value), 900.0).unwrap();
                let mut end = 80.0;
                for (m, strength) in r.labels(80.0, 20.0) {
                    assert!(m.y >= end, "{value}: {} is above {end}", m.y);
                    assert!((FAINT..=1.0).contains(&strength));
                    end = m.y + 100.0;
                }
                assert!(end > 80.0, "control: {value} has labels");
                let mut end = 0.0;
                for b in &r.bands {
                    assert!(b.top == end && b.bottom > end, "{value}: {:?}", r.bands);
                    end = b.bottom;
                    let look = looks.entry((b.date.year, b.date.month)).or_insert(b.odd);
                    assert_eq!(*look, b.odd, "{value}");
                }
                assert_eq!(end, 900.0);
                assert!(r.bands.windows(2).all(|b| b[0].odd != b[1].odd));
            }
        }
    }

    /// The work follows the view, not the library: a scroll reads only the rows in view.
    #[test]
    fn a_large_library_gives_the_rows_in_view_only() {
        let e = entries(&(0..500_000).map(|i| 20_000 - i).collect::<Vec<_>>());
        let l = layout(&e, 10, 100.0, None);
        let r = Ruler::new(&e, &l, 2_000_050.0, 1_000.0).unwrap();
        assert_eq!((r.marks.len(), r.marks[0].y), (10, 50.0));
    }

    /// VIEW-007: over many sizes, a press moves nothing, the position follows the pointer in one direction, each place
    /// comes back, and each end is reached or marked.
    #[test]
    fn the_axis_goes_both_ways() {
        let (row, height) = (136.0, 600.0);
        let mut seen = [0, 0, 0];
        for rows in [1.0, 4.0, 40.0, 300.0, 5_000.0, 71_000.0, 5e6] {
            let end = f64::max(rows * row - height, 0.0);
            for part in [0.0, 0.001, 0.3, 0.5, 0.999, 1.0] {
                for y in [0.0, 11.0, 200.0, 300.5, 590.0, 600.0] {
                    let value = (end * part).round();
                    let a = Axis::new(
                        y,
                        (10.0f64.min(y), 590.0f64.max(y)),
                        value,
                        end,
                        row,
                        height,
                        &[],
                    );
                    assert_eq!(a.value_at(y), value, "a press alone");
                    let (top, bottom) = a.ends();
                    let mut last = -1.0;
                    for i in 0..=600 {
                        let y = f64::from(i);
                        let v = a.value_at(y);
                        assert!(
                            v >= last && v >= -1e-6 && v <= end + 1e-6,
                            "{v} after {last}"
                        );
                        last = v;
                        if y >= top && y <= bottom {
                            assert!((a.y_at(v) - y).abs() < 1.0, "{y} gives {}", a.y_at(v));
                        }
                    }
                    let (up, down) = a.more();
                    assert_eq!(a.value_at(top) > 0.5, up, "{rows} {value} {y}");
                    assert_eq!(a.value_at(bottom) < end - 0.5, down, "{rows} {value} {y}");
                    // Near the press, the hand moves by some rows only.
                    assert!((a.value_at(y + HAND) - value).abs() <= 2.0 * HAND * row);
                    // At the ends, it moves by at most `FAR_VIEWS` views.
                    let step = a.value_at(bottom) - a.value_at(bottom - HAND);
                    assert!(step <= FAR_VIEWS * height * 1.01, "{step}");
                    seen[0] += usize::from(up || down);
                    seen[1] += usize::from(a.down.growth > 0.0 && !down);
                    seen[2] += usize::from(a.down.growth == 0.0);
                }
            }
        }
        assert!(seen.iter().all(|&n| n > 5), "control: {seen:?}");
    }

    /// A long empty time takes no place, and each view of a day with many items can be reached.
    #[test]
    fn the_axis_goes_by_rows() {
        // 10,000 items of one day, and one item 100 years before.
        let mut days = vec![YEAR; 10_000];
        days.push(YEAR - 36_525);
        let (e, row, page) = (entries(&days), 100.0, 600.0);
        let end = 1001.0 * row - page;
        let l = layout(&e, 10, row, None);
        let a = Axis::new(10.0, (10.0, 590.0), 0.0, end, row, page, &l.date_rows(0.0));
        let marks = a.marks(&e, &l);
        assert_eq!(
            marks.len(),
            1,
            "the last row is in the last view: {marks:?}"
        );
        // Each pixel moves the grid, and near the press by less than a view.
        for y in 10..590 {
            let step = a.value_at(f64::from(y) + 1.0) - a.value_at(f64::from(y));
            assert!(step > 0.0 && (y > 200 || step < page), "{y}: {step}");
        }
    }

    /// Crafted dates give an axis with sorted marks and no panic.
    #[test]
    fn crafted_dates_have_an_axis() {
        let first = -62_135_596_800; // 0001-01-01
        let last = 253_402_300_799; // 9999-12-31
        let list = |n: i64, f: &dyn Fn(i64) -> i64| -> Vec<Entry> {
            let entry = |id| Entry {
                id,
                capture_ts: f(id),
            };
            (0..n).map(entry).collect()
        };
        let lists = [
            list(0, &|_| 0),
            list(1, &|_| first),
            list(5_000, &|_| 1_700_000_000),
            list(5_000, &|i| last - (last - first) / 4_999 * i),
            list(5_000, &|i| i64::MAX / 2 - i),
        ];
        for e in lists {
            let end = (e.len() as f64 / 5.0 * 100.0 - 600.0).max(0.0);
            let l = layout(&e, 5, 100.0, None);
            let dates = l.date_rows(end / 2.0);
            let a = Axis::new(300.0, (0.0, 600.0), end / 2.0, end, 100.0, 600.0, &dates);
            let marks = a.marks(&e, &l);
            assert!(marks.is_sorted_by(|a, b| a.y < b.y) && marks.len() <= 601);
            assert_eq!(marks.is_empty(), e.is_empty());
            let kept = spaced(&marks, 300.0, 20.0);
            assert!(kept.windows(2).all(|m| m[1].y - m[0].y >= 20.0));
        }
    }

    /// The labels near the press are days, then come months, and far away years.
    #[test]
    fn the_labels_follow_the_scale() {
        // 11 years with 25 items each day.
        let e = entries(&(0..100_000).map(|i| YEAR - i / 25).collect::<Vec<_>>());
        let end = 100_000.0 / 5.0 * 100.0 - 600.0;
        let l = layout(&e, 5, 100.0, None);
        let dates = l.date_rows(0.0);
        let a = Axis::new(10.0, (10.0, 590.0), 0.0, end, 100.0, 600.0, &dates);
        let kept = spaced(&a.marks(&e, &l), 10.0, 20.0);
        let near = |k: Kind| {
            let far = kept.iter().skip(1).filter(|m| m.kind == k).map(|m| m.y);
            far.fold(f64::INFINITY, f64::min)
        };
        let (day, month, year) = (near(Kind::Day), near(Kind::Month), near(Kind::Year));
        assert!(
            day < month && month < year && year < 590.0,
            "{day} {month} {year}"
        );
        // The last label can be a month, when the end of the axis has room for it.
        assert!(kept[kept.len() - 1].kind >= Kind::Month, "{kept:?}");
        let far: Vec<_> = kept[..kept.len() - 1]
            .iter()
            .filter(|m| m.y > 450.0)
            .collect();
        assert!(
            far.len() > 3 && far.iter().all(|m| m.kind == Kind::Year),
            "{far:?}"
        );
    }

    /// 2,000 dates with one row each, then 10,000 rows of one day, then 2,000 dates with one row each, in rows of 5 items.
    fn mixed() -> Vec<Entry> {
        let one = |from: i64| (0..10_000).map(move |i| from - i / 5);
        let days = one(YEAR).chain(vec![YEAR - 2_000; 50_000]);
        entries(&days.chain(one(YEAR - 2_001)).collect::<Vec<_>>())
    }

    const SPLITS: [Option<Kind>; 3] = [None, Some(Kind::Month), Some(Kind::Day)];

    /// VIEW-007: the part that the grid shows is high with many dates and thin with one. A taller window makes it higher,
    /// and its size changes during a drag.
    #[test]
    fn the_shown_part_follows_the_dates() {
        let e = mixed();
        for split in SPLITS {
            let l = layout(&e, 5, 100.0, split);
            let (page, dates) = (1_000.0, l.date_rows(0.0));
            let end = l.height() - page;
            let axis = |item: usize| {
                let value = l.place(item).0;
                Axis::new(300.0, (10.0, 590.0), value, end, 100.0, page, &dates)
            };
            let size = |a: &Axis, value, page| {
                let (top, bottom) = a.shown(value, page);
                bottom - top
            };
            let (many, one) = (axis(5_000), axis(35_000));
            let tall = size(&many, many.value, page);
            let thin = size(&one, one.value, page);
            assert!(
                (28.0..=60.0).contains(&tall),
                "{split:?}: ten dates have {tall}"
            );
            assert!(
                (5.0..=12.0).contains(&thin),
                "{split:?}: one day has {thin}"
            );
            assert!(size(&many, many.value, 1.5 * page) > 1.25 * tall);
            assert!(size(&one, one.value, 1.5 * page) > 1.25 * thin);
            // A drag from the dates into the large day.
            let near = axis(9_950);
            let day = l.place(10_000).0;
            let (before, after) = (
                size(&near, near.value, page),
                size(&near, day + 100.0, page),
            );
            assert!(before > 2.0 * after, "{split:?}: {before} {after}");
        }
    }

    /// VIEW-007: where the view goes over the end of the axis, the shown part keeps the size of its dates and stays in the
    /// ruler, with the place of the grid in it. That is so for a press and for a drag.
    #[test]
    fn the_shown_part_keeps_its_size_at_the_end() {
        let many = mixed();
        let day = vec![YEAR - 2_000; 50_000];
        let one = entries(
            &(0..10_000)
                .map(|i| YEAR - i / 5)
                .chain(day)
                .collect::<Vec<_>>(),
        );
        for (e, sizes, views) in [(many, 28.0..=66.0, 6.0), (one, 5.0..=12.0, 30.0)] {
            for split in SPLITS {
                let l = layout(&e, 5, 100.0, split);
                let page = 1_000.0;
                let end = l.height() - page;
                let check = |y: f64, value: f64, to: f64| {
                    let dates = l.date_rows(value);
                    let a = Axis::new(y, (10.0, 590.0), value, end, 100.0, page, &dates);
                    assert_eq!(a.value_at(y), value);
                    let ((top, bottom), at) = (a.shown(to, page), pixel(a.y_at(to)));
                    let what = format!("{split:?} {y} {value} {to}: {top} {bottom}");
                    assert!(sizes.contains(&(bottom - top)), "{what}");
                    assert!(top >= 10.0 && bottom <= 590.0, "{what}");
                    assert!((top..=bottom).contains(&at), "{what}: {at}");
                };
                for y in [150.0, 300.0, 580.0, 590.0] {
                    check(y, end, end);
                }
                check(590.0, end - 0.5 * page, end - 0.5 * page);
                check(590.0, end - 3.0 * page, end - 3.0 * page);
                // A drag to the end, and to a place less than one view before it. From there to the end, the rows have more
                // weight than the axis has pixels, so the scale is not larger than at the press.
                for (y, views) in [(300.0, views), (450.0, views / 2.0)] {
                    for part in [0.0, 0.3, 0.9] {
                        check(y, end - views * page, end - part * page);
                    }
                }
            }
        }
    }

    /// VIEW-007: with dates, each place still comes back, the position goes in one direction, and an end of the shown
    /// part at a date is at the mark of the date. The mark goes to its date.
    #[test]
    fn the_axis_with_dates_goes_both_ways() {
        let e = mixed();
        let mut marked = 0;
        for split in SPLITS {
            let l = layout(&e, 5, 100.0, split);
            let (page, dates) = (1_000.0, l.date_rows(0.0));
            let end = l.height() - page;
            for item in [0, 1_000, 5_000, 9_990, 35_000, 60_020, 69_900] {
                for y in [10.0, 40.0, 300.0, 589.0] {
                    let value = (l.place(item).0 + 30.0).min(end);
                    let a = Axis::new(y, (10.0, 590.0), value, end, 100.0, page, &dates);
                    assert_eq!(a.value_at(y), value);
                    let mut last = -1.0;
                    for i in 0..=580 {
                        let y = 10.0 + f64::from(i);
                        let v = a.value_at(y);
                        assert!(v >= last && v <= end + 1e-3, "{y}: {v} after {last}");
                        assert!((a.y_at(v) - y).abs() < 1e-3 || v == last || v >= end - 1.0);
                        last = v;
                    }
                    let marks = a.marks(&e, &l);
                    assert!(marks.is_sorted_by(|a, b| a.y < b.y));
                    for m in &marks {
                        let first = l.first_full(a.value_at(m.y));
                        assert_eq!(Date::new(e[first].capture_ts).day, m.date.day);
                        // Near the press, each date has its mark. A view that goes over the end of the axis starts higher.
                        let top = l.place(first).0;
                        if (top - value).abs() < page && top + page <= a.value_at(590.0) {
                            assert_eq!(a.shown(top, page).0, m.y);
                            marked += 1;
                        }
                    }
                }
            }
        }
        assert!(marked > 200, "control: {marked}");
    }

    /// VIEW-007: the weight of the dates takes no library out of the axis that fits with no weight, and a longer one keeps
    /// most of its reach.
    #[test]
    fn the_dates_leave_the_ends() {
        let mut seen = [0, 0];
        for rows in [
            3, 20, 200, 580, 1_000, 3_000, 9_000, 10_000, 10_700, 14_000, 100_000,
        ] {
            let dates: Vec<f64> = (0..rows).map(|i| f64::from(i) * 100.0).collect();
            let end = f64::from(rows) * 100.0 - 200.0;
            for part in [0.0, 0.3, 0.5, 0.999, 1.0] {
                for y in [10.0, 11.0, 60.0, 300.0, 580.0, 590.0] {
                    let at =
                        |dates| Axis::new(y, (10.0, 590.0), end * part, end, 100.0, 1_000.0, dates);
                    let (with, none) = (at(&dates), at(&[]));
                    assert_eq!(with.more(), none.more(), "{rows} {part} {y}");
                    let reach =
                        |a: &Axis| (a.value_at(590.0) - a.value, a.value - a.value_at(10.0));
                    let ((d, u), (nd, nu)) = (reach(&with), reach(&none));
                    let (up, down) = none.more();
                    for (more, have, before) in [(down, d, nd), (up, u, nu)] {
                        assert!(
                            have >= 0.49 * before - 1.0,
                            "{rows} {part} {y}: {have} {before}"
                        );
                        assert!(more || (have - before).abs() < 1.0);
                        if y == 300.0 {
                            assert!(
                                have >= 0.94 * before - 1.0,
                                "{rows} {part}: {have} {before}"
                            );
                        }
                        seen[usize::from(more)] += 1;
                    }
                }
            }
        }
        assert!(seen.iter().all(|&n| n > 20), "control: {seen:?}");
    }

    /// VIEW-017: with the oldest item first, the ruler and its axis go from the oldest to the newest date. Each view of the grid has
    /// its marks at the first item of a date, and a drag to a mark goes to this item.
    #[test]
    fn the_ruler_goes_from_the_oldest_date() {
        let mut e = entries(&(0..4_000).map(|i| YEAR + 40 - i / 9).collect::<Vec<_>>());
        e.reverse();
        let first = |d: &Date| e.iter().position(|x| Date::new(x.capture_ts) == *d);
        for split in SPLITS {
            let l = layout(&e, 7, 100.0, split);
            let end = l.height() - 600.0;
            let r = Ruler::new(&e, &l, end / 2.0, 600.0).unwrap();
            assert!(r.marks.len() > 2 && r.marks[0].date.year >= r.now.year);
            for m in &r.marks {
                let at = l.place(first(&m.date).unwrap()).0;
                let near = (at - (m.y + end / 2.0)).abs();
                assert!(near <= 100.0, "{split:?}: {m:?} is {near} from its row");
            }
            let value = end / 3.0;
            let a = Axis::new(
                300.0,
                (10.0, 590.0),
                value,
                end,
                100.0,
                600.0,
                &l.date_rows(value),
            );
            assert_eq!(a.value_at(300.0), value);
            let marks = a.marks(&e, &l);
            let key = |d: &Date| (d.year, d.month, d.day);
            assert!(marks.len() > 20, "{split:?}: {} marks", marks.len());
            assert!(
                marks
                    .windows(2)
                    .all(|m| key(&m[0].date) < key(&m[1].date) && m[0].y < m[1].y)
            );
        }
    }

    /// The time of a press: `cargo test --release -p vernicia-viewmodel -- --ignored a_press_is_fast --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn a_press_is_fast() {
        for (name, items) in [("25 items a day", 25), ("each item its own day", 1)] {
            let e = entries(&(0..500_000).map(|i| -i / items).collect::<Vec<_>>());
            for split in SPLITS {
                let l = layout(&e, 7, 136.0, split);
                let end = l.height() - 1_000.0;
                let mut most = std::time::Duration::ZERO;
                for i in 0..50 {
                    let t = std::time::Instant::now();
                    let value = end * f64::from(i) / 49.0;
                    let a = Axis::new(
                        300.0,
                        (10.0, 590.0),
                        value,
                        end,
                        136.0,
                        1_000.0,
                        &l.date_rows(value),
                    );
                    let marks = a.marks(&e, &l);
                    most = most.max(t.elapsed());
                    assert!(!marks.is_empty());
                }
                println!("{name}, {split:?}: at most {most:?}");
            }
        }
    }
}
