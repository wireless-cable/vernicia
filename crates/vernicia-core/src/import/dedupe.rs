//! The perceptual duplicate rule of LIB-015 (rule 3) and the possible duplicates of LIB-017.
//!
//! The import loads the perceptual hash of each original (version `seq` 0) one time and compares in memory. A file
//! with a capture time is a duplicate of an item with the same capture second and a near hash. A file is compared for
//! the report with the items that the rule allows ([`Phashes::like`]). Two frames of one burst (LIB-046) are never a
//! match: see [`Frame::may_match`].

use std::collections::HashMap;

use super::Probe;

/// LIB-015: two perceptual hashes match when their Hamming distance is below this value. A default for a 64-bit DCT
/// hash. The threshold spike measures the false-match rate on a copy of the owner's library and sets the value.
pub const PHASH_DISTANCE: u32 = 10;

/// The longest burst identifier of a camera that the import keeps, in bytes.
pub const CAMERA_BURST_MAX: usize = 64;

/// True when the Hamming distance of two perceptual hashes is below [`PHASH_DISTANCE`] (LIB-015).
pub(super) fn near(a: u64, b: u64) -> bool {
    (a ^ b).count_ones() < PHASH_DISTANCE
}

/// The values that tell two frames of a burst apart. A recompressed copy keeps them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct Frame {
    pub subsec: Option<u16>,
    pub seq: Option<u32>,
    /// The burst identifier of the camera.
    pub burst: Option<String>,
}

impl Frame {
    /// The checked frame values of a probe. A value from a helper is hostile (B1): milliseconds above 999, the
    /// sequence number 0 (the helper and the reply check start at 1), an empty burst identifier, one longer than
    /// [`CAMERA_BURST_MAX`] bytes or one with a control character become `None`.
    pub fn of(probe: Option<&Probe>) -> Self {
        let Some(p) = probe else {
            return Self::default();
        };
        Self {
            subsec: p.subsec_ms.filter(|s| *s <= 999),
            seq: p.seq_no.filter(|n| *n >= 1),
            burst: p.burst_id.clone().filter(|b| {
                !b.is_empty()
                    && b.len() <= CAMERA_BURST_MAX
                    && b.bytes().all(|c| c.is_ascii_graphic())
            }),
        }
    }

    /// LIB-015 with LIB-046: false when the two can be two frames of one burst. That is the case when both have the
    /// same burst identifier, or other milliseconds, or another sequence number. A value that one of them does not
    /// have tells nothing.
    pub fn may_match(&self, other: &Frame) -> bool {
        fn differ<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
            matches!((a, b), (Some(x), Some(y)) if x != y)
        }
        let same_burst = matches!((&self.burst, &other.burst), (Some(x), Some(y)) if x == y);
        !(same_burst || differ(&self.subsec, &other.subsec) || differ(&self.seq, &other.seq))
    }
}

/// One original in the check.
struct Original {
    item: i64,
    ph: u64,
    frame: Frame,
}

/// The perceptual hashes of the originals (version `seq` 0) of the library, in memory for one import (LIB-015).
#[derive(Default)]
pub(super) struct Phashes {
    /// Items with a known capture time, by capture second.
    dated: HashMap<i64, Vec<Original>>,
    /// Items with no known capture time.
    undated: Vec<Original>,
    /// Originals with no perceptual hash: they never match.
    pub missing: usize,
}

/// The nearest original of `of` with a near hash and frame values that allow a match. The lower item id wins a tie.
fn nearest<'a>(of: impl Iterator<Item = &'a Original>, ph: u64, frame: &Frame) -> Option<i64> {
    of.filter(|o| near(o.ph, ph) && o.frame.may_match(frame))
        .min_by_key(|o| ((o.ph ^ ph).count_ones(), o.item))
        .map(|o| o.item)
}

/// `item.camera_burst`, read as bytes: a value that is not UTF-8, which only another program can write, is none.
pub fn burst_text(b: Option<Vec<u8>>) -> Option<String> {
    b.and_then(|b| String::from_utf8(b).ok())
}

impl Phashes {
    pub fn load(c: &rusqlite::Connection) -> rusqlite::Result<Self> {
        let mut out = Self::default();
        let mut s = c.prepare(
            "SELECT v.item_id, i.capture_ts, i.date_known, f.phash, i.subsec_ms, i.seq_no, CAST(i.camera_burst AS BLOB) \
             FROM version v JOIN item i ON i.id = v.item_id JOIN file f ON f.id = v.file_id WHERE v.seq = 0",
        )?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            match r.get::<_, Option<i64>>(3)? {
                Some(ph) => {
                    let frame = Frame {
                        subsec: r.get(4)?,
                        seq: r.get(5)?,
                        burst: burst_text(r.get(6)?),
                    };
                    out.add(r.get(0)?, r.get(1)?, r.get(2)?, ph as u64, frame);
                }
                None => out.missing += 1,
            }
        }
        Ok(out)
    }

    pub fn add(&mut self, item: i64, ts: i64, known: bool, ph: u64, frame: Frame) {
        let o = Original { item, ph, frame };
        match known {
            true => self.dated.entry(ts).or_default().push(o),
            false => self.undated.push(o),
        }
    }

    /// LIB-015 rule 3: an item with the capture second `ts` and a near hash. The import skips the file.
    pub fn same(&self, ts: i64, ph: u64, frame: &Frame) -> Option<i64> {
        nearest(self.dated.get(&ts)?.iter(), ph, frame)
    }

    /// LIB-015, LIB-017: the item that a file looks like, for the report. A file with no capture time is compared
    /// with each item. A file with one is compared with each item with no capture time, and with the items of its
    /// capture second, through the index by second.
    pub fn like(&self, ts: i64, known: bool, ph: u64, frame: &Frame) -> Option<i64> {
        match known {
            true => nearest(
                self.undated
                    .iter()
                    .chain(self.dated.get(&ts).into_iter().flatten()),
                ph,
                frame,
            ),
            false => nearest(
                self.dated.values().flatten().chain(&self.undated),
                ph,
                frame,
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(subsec: Option<u16>, seq: Option<u32>, burst: Option<&str>) -> Frame {
        Frame {
            subsec,
            seq,
            burst: burst.map(Into::into),
        }
    }

    /// A tie of two items at the same distance gives the lower item id, in each order of the rows. The frame values
    /// keep two frames of a burst apart. The control: with equal or absent values, the items match.
    #[test]
    fn rule_three() {
        let none = Frame::default();
        let mut p = Phashes::default();
        p.add(9, 100, true, 0b11, none.clone());
        p.add(4, 100, true, 0b101, none.clone());
        p.add(7, 0, false, 0b110, none.clone());
        assert_eq!(p.same(100, 0b1, &none), Some(4));
        assert_eq!(p.like(100, true, 0b1, &none), Some(4));
        assert_eq!(p.like(5, false, 0b1, &none), Some(4));
        assert_eq!(p.same(101, 0b1, &none), None);
        // A dated file: the undated items and its own second only.
        assert_eq!(p.like(101, true, 0b1, &none), Some(7));
        let mut q = Phashes::default();
        q.add(1, 100, true, 0, frame(Some(100), Some(5), Some("U")));
        assert_eq!(q.same(100, 0, &frame(Some(100), Some(5), None)), Some(1));
        assert_eq!(q.same(100, 0, &none), Some(1));
        assert_eq!(q.same(100, 0, &frame(Some(200), None, None)), None);
        assert_eq!(q.same(100, 0, &frame(None, Some(6), None)), None);
        assert_eq!(q.same(100, 0, &frame(None, None, Some("U"))), None);
        assert_eq!(q.like(100, true, 0, &frame(Some(200), None, None)), None);
    }

    /// A probe with the sequence number 0 gives no sequence number: the helper and the reply check start at 1. The
    /// control: the sequence number 1 stays.
    #[test]
    fn sequence_zero_is_none() {
        use vernicia_proto::{ProbeInfo, Size};
        let probe = |seq_no| Probe {
            kind: super::super::MediaKind::Photo,
            format: "jpeg".into(),
            info: ProbeInfo {
                size: Size {
                    width: 1,
                    height: 1,
                },
                orientation: 1,
                capture_time: None,
                gps: None,
                make: None,
                model: None,
                lens: None,
                exposure_time: None,
                f_number: None,
                focal_length: None,
                iso: None,
                embedded_preview: None,
                subsec_ms: None,
                burst_id: None,
                seq_no: None,
                body_serial: None,
            },
            phash: None,
            subsec_ms: None,
            burst_id: None,
            seq_no,
            motion: vernicia_proto::Motion::None,
        };
        assert_eq!(Frame::of(Some(&probe(Some(0)))).seq, None);
        assert_eq!(Frame::of(Some(&probe(Some(1)))).seq, Some(1));
    }
}
