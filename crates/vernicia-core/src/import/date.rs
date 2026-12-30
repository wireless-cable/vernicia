//! The capture time of a video with no date that has its own clock (MED-031).
//!
//! The library keeps the time that a clock at the place showed, also for a photo. The header of a video has UTC by the
//! standard, and some cameras write their local time there. The name of the file often has the local time of the start.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use vernicia_proto::Video;

use super::group::stem_ext;

/// The largest distance of a local time from UTC, with a reserve: 15 hours.
const ZONE_MAX: i64 = 15 * 3600;

/// The local capture time of a video in seconds, when one is known:
///
/// 1. The time of the name when it can be the time of the header in any time zone. It is right at each place, and also
///    when the camera wrote its local time into the header.
/// 2. The header, as UTC, in the time zone of the system.
/// 3. The time of the name.
///
/// A `PXL_` name has UTC, so it is only a value for the header.
pub(super) fn video(v: &Video, name: &OsStr) -> Option<i64> {
    let ms = v.duration_ms.unwrap_or(0);
    choose(v.utc, ms, name.as_bytes(), system_time)
}

fn choose(
    header: Option<i64>,
    duration_ms: u64,
    name: &[u8],
    local: impl Fn(i64) -> Option<i64>,
) -> Option<i64> {
    let stem = stem_ext(name).0;
    let named = name_time(stem);
    if stem.starts_with(b"PXL_") {
        return header.or(named).and_then(local);
    }
    match (header, named) {
        // The header can have the time of the end.
        (Some(h), Some(n)) if h.abs_diff(n) <= (ZONE_MAX as u64) + duration_ms / 1000 => Some(n),
        (Some(h), _) => local(h),
        (None, n) => n,
    }
}

/// `utc` as the time that a clock in the time zone of the system shows. SQLite asks the C library for the zone.
fn system_time(utc: i64) -> Option<i64> {
    rusqlite::Connection::open_in_memory()
        .and_then(|c| {
            c.query_row(
                "SELECT CAST(strftime('%s', ?1, 'unixepoch', 'localtime') AS INTEGER)",
                [utc],
                |r| r.get(0),
            )
        })
        .ok()
        .flatten()
}

/// The first date with a time in a file name: `VID_20250412_152030`, `2025-04-12 15.20.30`,
/// `Video 2025-04-12 at 15.20.30`. A name with a date only gives none: a time of the day would be a guess.
fn name_time(name: &[u8]) -> Option<i64> {
    let starts = (0..name.len())
        .filter(|&i| name[i].is_ascii_digit() && (i == 0 || !name[i - 1].is_ascii_digit()));
    starts.into_iter().find_map(|i| {
        let mut rest = &name[i..];
        let mut n = [0i64; 6];
        for (k, v) in n.iter_mut().enumerate() {
            if k == 3 && rest.starts_with(b" at ") {
                rest = &rest[4..];
            } else if k > 0 && rest.first().is_some_and(|c| b"-_. :T".contains(c)) {
                rest = &rest[1..];
            }
            let digits = rest.get(..if k == 0 { 4 } else { 2 })?;
            if !digits.iter().all(u8::is_ascii_digit) {
                return None;
            }
            *v = digits.iter().fold(0, |n, d| n * 10 + i64::from(d - b'0'));
            rest = &rest[digits.len()..];
        }
        // Digits with a year before 1990 are probably no date of a video.
        seconds(n).filter(|_| n[0] >= 1990)
    })
}

/// The seconds since 1970-01-01 of the year, month, day, hour, minute and second `n`. `None` for a time that no clock shows,
/// and for a year that is not in 1970 to 2100.
pub(crate) fn seconds([y, m, d, h, min, s]: [i64; 6]) -> Option<i64> {
    let ok = (1970..=2100).contains(&y) && (1..=12).contains(&m);
    let ok = ok
        && [(h, 24), (min, 60), (s, 60)]
            .iter()
            .all(|(v, max)| (0..*max).contains(v));
    let day = ok.then(|| day_number(y, m, d)).flatten()?;
    Some(day * 86_400 + h * 3600 + min * 60 + s)
}

/// The day number since 1970-01-01, `None` for a day that the month does not have.
fn day_number(y: i64, m: i64, d: i64) -> Option<i64> {
    // Near the day, and then the exact one.
    let near = (y - 1970) * 365 + (y - 1969) / 4 + (m - 1) * 30 + d - 1;
    (near - 5..=near + 10).find(|&n| super::civil(n) == (y, m as u32, d as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2025-04-12 15:20:30 on a local clock.
    const LOCAL: i64 = 1_744_471_230;

    #[test]
    fn times_in_names() {
        for name in [
            "VID_20250412_152030",
            "20250412_152030",
            "20250412_152030(0)",
            "20250412_152030-1",
            "VID_20250412_152030123",
            "DJI_20250412152030_0001_D",
            "2025-04-12 15.20.30",
            "WhatsApp Video 2025-04-12 at 15.20.30",
            "signal-2025-04-12-15-20-30-123",
            "clip 12 of 2025-04-12T15:20:30",
        ] {
            assert_eq!(name_time(name.as_bytes()), Some(LOCAL), "{name}");
        }
        for name in [
            "",
            "MVI_1234",
            "VID-20250412-WA0001",
            "VID_20250412",
            "VID_20250231_152030",
            "VID_20251312_152030",
            "VID_20250412_252030",
            "1744471230123456",
            "18991231_120000",
            "19891231_120000",
        ] {
            assert_eq!(name_time(name.as_bytes()), None, "{name}");
        }
        // Each day has its number.
        for n in 7305..48_000 {
            let (y, m, d) = super::super::civil(n);
            assert_eq!(day_number(y, m.into(), d.into()), Some(n));
        }
    }

    #[test]
    fn the_header_the_name_and_the_zone() {
        // The system is 2 hours before UTC.
        let zone = |utc| Some(utc + 7200);
        let t = |header, ms, name: &str| choose(header, ms, name.as_bytes(), zone);
        let utc = LOCAL - 7200;
        assert_eq!(t(None, 0, "a.mp4"), None);
        assert_eq!(t(Some(utc), 0, "a.mp4"), Some(LOCAL));
        assert_eq!(t(None, 0, "VID_20250412_152030.mp4"), Some(LOCAL));
        // The header has the time of the end, and the name the time of the start.
        assert_eq!(
            t(Some(utc + 83), 83_000, "VID_20250412_152030.mp4"),
            Some(LOCAL)
        );
        // The camera wrote its local time into the header.
        assert_eq!(t(Some(LOCAL), 0, "VID_20250412_152030.mp4"), Some(LOCAL));
        // Made in Tokyo, 9 hours before UTC, and imported at home.
        assert_eq!(
            t(Some(LOCAL - 32_400), 0, "20250412_152030.mp4"),
            Some(LOCAL)
        );
        // The name has a UTC time.
        assert_eq!(
            t(Some(LOCAL), 0, "PXL_20250412_152030123.mp4"),
            Some(LOCAL + 7200)
        );
        assert_eq!(t(None, 0, "PXL_20250412_152030123.mp4"), Some(LOCAL + 7200));
        // The name is of another day.
        assert_eq!(t(Some(utc), 0, "copy 2020-01-01 10.00.00.mp4"), Some(LOCAL));
    }

    /// The time zone of the test system is not known, so the test has the bounds only.
    #[test]
    fn the_zone_of_the_system() {
        let local = system_time(LOCAL).unwrap();
        assert!(local.abs_diff(LOCAL) <= ZONE_MAX as u64 && (local - LOCAL) % 60 == 0);
    }
}
