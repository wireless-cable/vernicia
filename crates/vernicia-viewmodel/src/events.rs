//! The Events page (EVT-030, EVT-031): its levels, its texts, and the places of the pictures in an object that stands for
//! many pictures.

use gio::glib;
use vernicia_core::import::GROUPS_MAX;
use vernicia_core::settings::ObjectDesign;

use crate::work::number;

/// The id of the page.
pub const PAGE: &str = "events";
/// The action group of the page and its action, which goes one level up.
pub const GROUP: &str = "events";
pub const BACK: &str = "back";

/// What the page shows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Level {
    /// The object *Imports*.
    #[default]
    Events,
    /// One object for each import.
    Imports,
    /// The pictures of the import with this id.
    Import(i64),
}

impl Level {
    /// The level above.
    pub fn up(self) -> Self {
        match self {
            Self::Events | Self::Imports => Self::Events,
            Self::Import(_) => Self::Imports,
        }
    }

    /// The text of the button that goes to this level.
    pub fn name(self) -> &'static str {
        match self {
            Self::Events => "Events",
            _ => "Imports",
        }
    }
}

/// The time of an import in `zone`. The year shows when it is not the one of `now`, or with `long`. B7: a database can have any
/// time.
fn time(ms: i64, now: i64, long: bool, zone: &glib::TimeZone) -> Option<String> {
    let local = |ms: i64| {
        let t = glib::DateTime::from_unix_utc(ms.div_euclid(1000)).ok()?;
        t.to_timezone(zone).ok()
    };
    let t = local(ms)?;
    let year = long || local(now).is_none_or(|n| n.year() != t.year());
    let format = if year {
        "%b %-d, %Y, %H:%M"
    } else {
        "%b %-d, %H:%M"
    };
    t.format(format).ok().map(Into::into)
}

fn now() -> i64 {
    glib::real_time() / 1000
}

/// The title of the object of an import.
pub fn import_title(started_ts: i64) -> String {
    let t = time(started_ts, now(), false, &glib::TimeZone::local());
    t.unwrap_or_else(|| "Unknown date".into())
}

/// The title of the page of an import.
pub fn import_page_title(started_ts: i64) -> String {
    match time(started_ts, now(), true, &glib::TimeZone::local()) {
        Some(t) => format!("Import of {t}"),
        None => "Import of an unknown date".into(),
    }
}

/// The count `n` of `one`, for example `1 picture` or `1,204 pictures`.
fn count(n: u64, one: &str) -> String {
    let s = if n == 1 { "" } else { "s" };
    format!("{} {one}{s}", number(n))
}

pub fn pictures(n: u64) -> String {
    count(n, "picture")
}

pub fn imports(n: usize) -> String {
    count(n as u64, "import")
}

/// The count next to the title of the level *Imports*.
pub fn imports_page(n: usize) -> String {
    match n {
        GROUPS_MAX => format!("The last {n} imports"),
        _ => imports(n),
    }
}

/// The place of a picture in an object. The unit is one side of the object, and the turn is in degrees.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Place {
    /// The number of the picture.
    pub picture: usize,
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub turn: f32,
}

/// The side of the object in the drawing that gives the numbers below.
const SIDE: f32 = 132.0;

/// The places of the pictures with the design `d`, the lowest first. `shapes` has the width and the height of each picture. No
/// place is empty: with fewer pictures, each one gets more room.
pub fn places(d: ObjectDesign, shapes: &[(f32, f32)]) -> Vec<Place> {
    let n = shapes.len();
    let at = |picture, x, y, w, h| Place {
        picture,
        x: x / SIDE,
        y: y / SIDE,
        w: w / SIDE,
        h: h / SIDE,
        turn: 0.0,
    };
    let all = || vec![at(0, 0.0, 0.0, SIDE, SIDE)];
    match (d, n) {
        (_, 0) => Vec::new(),
        (ObjectDesign::Fan, _) => fan(shapes),
        (ObjectDesign::Folder, 1) => vec![at(0, 9.0, 10.0, 114.0, 86.0)],
        (ObjectDesign::Folder, _) => {
            vec![at(1, 16.0, 8.0, 106.0, 80.0), at(0, 9.0, 18.0, 114.0, 86.0)]
        }
        (_, 1) => all(),
        (ObjectDesign::Stack, _) => {
            let top = stack_edge(n) * SIDE;
            vec![at(0, 0.0, top, SIDE, SIDE - top)]
        }
        (ObjectDesign::Tiles, 2) => vec![at(0, 0.0, 0.0, 65.0, SIDE), at(1, 67.0, 0.0, 65.0, SIDE)],
        (ObjectDesign::Tiles, 3) => vec![
            at(0, 0.0, 0.0, 65.0, SIDE),
            at(1, 67.0, 0.0, 65.0, 65.0),
            at(2, 67.0, 67.0, 65.0, 65.0),
        ],
        (ObjectDesign::Tiles, _) => vec![
            at(0, 0.0, 0.0, 65.0, 65.0),
            at(1, 67.0, 0.0, 65.0, 65.0),
            at(2, 0.0, 67.0, 65.0, 65.0),
            at(3, 67.0, 67.0, 65.0, 65.0),
        ],
        (ObjectDesign::OneLarge, _) => {
            let small = n.min(4) - 1;
            let h = (SIDE - 2.0 * (small - 1) as f32) / small as f32;
            let small = (0..small).map(|i| at(i + 1, 90.0, i as f32 * (h + 2.0), 42.0, h));
            [at(0, 0.0, 0.0, 88.0, SIDE)]
                .into_iter()
                .chain(small)
                .collect()
        }
        (ObjectDesign::Strip, _) => {
            let small = n.min(5) - 1;
            let w = (SIDE - 2.0 * (small - 1) as f32) / small as f32;
            let small = (0..small).map(|i| at(i + 1, i as f32 * (w + 2.0), 98.0, w, 34.0));
            [at(0, 0.0, 0.0, SIDE, 96.0)]
                .into_iter()
                .chain(small)
                .collect()
        }
    }
}

/// The height of the card edges above the picture of [`ObjectDesign::Stack`], one for each of up to two pictures behind it.
pub fn stack_edge(pictures: usize) -> f32 {
    pictures.saturating_sub(1).min(2) as f32 * 7.0 / SIDE
}

/// The bottom of the text of an object: the strip is below it.
pub fn text_bottom(d: ObjectDesign, pictures: usize) -> f32 {
    match d {
        ObjectDesign::Strip if pictures > 1 => 96.0 / SIDE,
        _ => 1.0,
    }
}

/// Up to three full pictures with their own shape, each turned around its middle.
fn fan(shapes: &[(f32, f32)]) -> Vec<Place> {
    let turns: &[(usize, f32, f32)] = match shapes.len() {
        1 => &[(0, 0.0, 0.0)],
        2 => &[(1, 8.0, 5.0), (0, -5.0, -5.0)],
        _ => &[(2, 11.0, 7.0), (1, -11.0, -7.0), (0, 0.0, 0.0)],
    };
    let place = |&(picture, turn, dx): &(usize, f32, f32)| {
        let (w, h) = shapes[picture];
        // The long side has 98, and a square stays above the text. A very thin picture still shows.
        let shape = (w.max(1.0) / h.max(1.0)).clamp(0.25, 4.0);
        let (long, short) = (shape.max(1.0 / shape), 1.0);
        let by = (98.0 / long).min(74.0 / short);
        let (w, h) = if shape >= 1.0 {
            (long * by, by)
        } else {
            (by, long * by)
        };
        let y = 14.0 - (h - 66.0) / 4.0;
        Place {
            picture,
            x: (SIDE / 2.0 - w / 2.0 + dx) / SIDE,
            y: y / SIDE,
            w: w / SIDE,
            h: h / SIDE,
            turn,
        }
    };
    turns.iter().map(place).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use vernicia_core::settings::OBJECT_DESIGNS;

    /// EVT-030: a time that no calendar has gives a text and no crash.
    #[test]
    fn the_title_has_the_local_time() {
        let utc = glib::TimeZone::utc();
        let dec_27 = 1_798_396_320_000;
        let t = |ms, now, long| time(ms, now, long, &utc);
        assert_eq!(t(dec_27, dec_27, false).unwrap(), "Dec 27, 18:32");
        assert_eq!(t(dec_27, dec_27, true).unwrap(), "Dec 27, 2026, 18:32");
        let next = dec_27 + 10 * 86_400_000;
        assert_eq!(t(dec_27, next, false).unwrap(), "Dec 27, 2026, 18:32");
        assert_eq!(t(-1, 0, false).unwrap(), "Dec 31, 1969, 23:59");
        for ms in [i64::MIN, i64::MAX] {
            assert_eq!(import_title(ms), "Unknown date");
            assert_eq!(import_page_title(ms), "Import of an unknown date");
        }
        assert_eq!(pictures(1), "1 picture");
        assert_eq!(pictures(1204), "1,204 pictures");
        assert_eq!(imports(20), "20 imports");
        assert_eq!(imports_page(20), "The last 20 imports");
        assert_eq!(imports_page(1), "1 import");
    }

    /// Back goes one level up and stays at the first one.
    #[test]
    fn back_goes_one_level_up() {
        assert_eq!(Level::Import(3).up(), Level::Imports);
        assert_eq!(Level::Imports.up(), Level::Events);
        assert_eq!(Level::Events.up(), Level::Events);
    }

    /// EVT-031: with each count of pictures, the pictures of a design that has no frame fill the object, up to gaps of 2.
    #[test]
    fn no_object_has_an_empty_place() {
        use ObjectDesign as D;
        for (name, d) in OBJECT_DESIGNS {
            assert_eq!(places(d, &[]), []);
            for n in [1, 2, 3, 4, 5, 248] {
                let shapes = vec![(4.0, 3.0); n];
                let all = places(d, &shapes);
                let most = match d {
                    D::Tiles | D::OneLarge => 4,
                    D::Stack => 1,
                    D::Fan => 3,
                    D::Strip => 5,
                    D::Folder => 2,
                };
                let mut shown: Vec<_> = all.iter().map(|p| p.picture).collect();
                shown.sort_unstable();
                let want: Vec<_> = (0..n.min(most)).collect();
                assert_eq!(shown, want, "{name} {n}");
                let end = 1.0 + 1e-4;
                let inside =
                    |p: &Place| p.x >= 0.0 && p.y >= 0.0 && p.x + p.w <= end && p.y + p.h <= end;
                assert!(all.iter().all(inside), "{name} {n}");
                if matches!(d, D::Fan | D::Folder) {
                    continue;
                }
                let area: f32 = all.iter().map(|p| p.w * p.h).sum();
                let least = 0.95 - stack_edge(if d == D::Stack { n } else { 1 });
                assert!(area > least && area < end, "{name} {n}: {area}");
            }
        }
    }

    /// A full picture keeps its shape, in each direction.
    #[test]
    fn the_fan_cuts_no_picture() {
        for (w, h) in [
            (4000.0, 3000.0),
            (3000.0, 4000.0),
            (100.0, 100.0),
            (1600.0, 900.0),
        ] {
            let p = places(ObjectDesign::Fan, &[(w, h)])[0];
            assert!((p.w / p.h - w / h).abs() < 1e-3, "{w} x {h}: {p:?}");
            assert!(p.y > 0.0 && p.w <= 0.75 && p.h <= 0.75);
        }
        // B7: a size with no sense gives no endless place.
        let p = places(ObjectDesign::Fan, &[(0.0, 1e9)])[0];
        assert!(p.w > 0.1 && p.h < 1.0);
    }
}
