//! The date ruler of the grid (VIEW-004): the date at the top of the view and the rows where a new day, month or year
//! starts. [`Grid::ruler`](crate::grid::Grid::ruler) makes it from the rows near the view only. The glue draws it.
//!
//! While the ruler is pressed, it is a scrollbar (VIEW-007): an [`Axis`] over the library, from the newest to the oldest
//! item. The axis goes by rows and only its labels go by time. So a time with no item takes no place, and each row of a
//! day with thousands of items has its own place.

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

/// One side of an axis: `pixels` from the start of the drag to the end of the axis. One pixel is one row at the start,
/// and the rows of a pixel grow with the distance by the factor `e` in each `pixels / growth` pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Side {
    pixels: f64,
    /// The rows from the start to the end of the axis.
    rows: f64,
    /// 0 when one pixel or more is there for each row: then each pixel has the same part of a row.
    growth: f64,
    /// The library has more rows than the axis.
    more: bool,
}

impl Side {
    /// `rows` up to the end of the library, and `view` rows in a view of the grid.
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
        // The rows for each pixel in the mean, (e^x - 1) / x, grow with x.
        let mean = |x: f64| if x < 1e-9 { 1.0 } else { x.exp_m1() / x };
        let most = (FAR_VIEWS * view.max(1.0) / HAND).ln();
        let most = most.min(pixels * FAR_PART / HAND).max(0.0);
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

    /// The rows at `d` pixels from the start.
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

    /// The pixels at `rows` from the start.
    fn pixels_at(&self, rows: f64) -> f64 {
        if rows <= 0.0 {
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
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Axis {
    /// The place of the press and the scroll position at the press.
    start: f64,
    value: f64,
    /// The height of a row of the grid.
    row: f64,
    up: Side,
    down: Side,
}

impl Axis {
    /// An axis from `top` to `bottom` for a press at `y`. The grid is at `value`. It ends at `end`, and its rows and its
    /// view have the heights `row` and `page`.
    pub fn new(
        y: f64,
        (top, bottom): (f64, f64),
        value: f64,
        end: f64,
        row: f64,
        page: f64,
    ) -> Self {
        let view = page / row;
        Self {
            start: y,
            value,
            row,
            up: Side::new(y - top, value / row, view),
            down: Side::new(bottom - y, (end - value) / row, view),
        }
    }

    /// The scroll position for the pointer at `y`.
    pub fn value_at(&self, y: f64) -> f64 {
        let d = y - self.start;
        if d < 0.0 {
            self.value - self.up.rows_at(-d) * self.row
        } else {
            self.value + self.down.rows_at(d) * self.row
        }
    }

    /// The place of the scroll position `value`, at most the end of the axis.
    pub fn y_at(&self, value: f64) -> f64 {
        let rows = (value - self.value) / self.row;
        if rows < 0.0 {
            self.start - self.up.pixels_at(-rows)
        } else {
            self.start + self.down.pixels_at(rows)
        }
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
        let ts_at = |y: f64| {
            let first = layout.first_full(self.value_at(y));
            entries.get(first).map(|e| e.capture_ts)
        };
        let mut marks = Vec::new();
        let mut before: Option<Date> = None;
        for i in 0..=(bottom - top).max(0.0) as usize {
            let y = top + i as f64;
            let Some(date) = ts_at(y).map(Date::new) else {
                break;
            };
            if let Some(kind) = Kind::of_change(before.as_ref(), &date) {
                marks.push(Mark { y, kind, date });
            }
            before = Some(date);
        }
        marks
    }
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
        let a = Axis::new(10.0, (10.0, 590.0), 0.0, end, row, page);
        let marks = a.marks(&e, &layout(&e, 10, row, None));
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
            let a = Axis::new(300.0, (0.0, 600.0), end / 2.0, end, 100.0, 600.0);
            let marks = a.marks(&e, &layout(&e, 5, 100.0, None));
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
        let a = Axis::new(10.0, (10.0, 590.0), 0.0, end, 100.0, 600.0);
        let kept = spaced(&a.marks(&e, &layout(&e, 5, 100.0, None)), 10.0, 20.0);
        let near = |k: Kind| {
            let far = kept.iter().skip(1).filter(|m| m.kind == k).map(|m| m.y);
            far.fold(f64::INFINITY, f64::min)
        };
        let (day, month, year) = (near(Kind::Day), near(Kind::Month), near(Kind::Year));
        assert!(
            day < month && month < year && year < 590.0,
            "{day} {month} {year}"
        );
        assert_eq!(kept[kept.len() - 1].kind, Kind::Year);
    }
}
