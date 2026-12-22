//! The pairs and groups of the import: sidecars with their file (IMP-017), edited versions and exports with their
//! original (IMP-018), and the frames of a burst (LIB-046).

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use super::{SIDECAR_MAX, Skip, fsx};

/// The folder of darktable exports (IMP-018, rule 2).
pub(super) const EXPORTED: &str = "darktable_exported";

pub(super) fn is_sidecar(rel: &Path) -> bool {
    rel.extension()
        .is_some_and(|e| e.as_bytes().eq_ignore_ascii_case(b"xmp"))
}

/// The stem and the extension of a file name: `a.b.jpg` gives `a.b` and `jpg`. A name with no dot, or with only a
/// leading dot, has no extension.
pub(super) fn stem_ext(name: &[u8]) -> (&[u8], Option<&[u8]>) {
    match name.iter().rposition(|c| *c == b'.') {
        Some(i) if i > 0 => (&name[..i], Some(&name[i + 1..])),
        _ => (name, None),
    }
}

/// A file of the walk with its sidecars (IMP-017). For an edited version or an export (IMP-018): the path of the
/// original of its stack, and true for a darktable export.
pub(super) struct Unit {
    pub f: fsx::Found,
    pub sides: Vec<fsx::Found>,
    pub of: Option<(PathBuf, bool)>,
}

/// What [`group`] gives: the units, the sidecars that stay at the source, and the version-like files with no original.
pub(super) struct Grouped {
    pub units: Vec<Unit>,
    pub skipped: Vec<(PathBuf, Skip)>,
    pub no_original: Vec<PathBuf>,
}

/// IMP-017: pairs each sidecar with its file. `<file>.xmp` is a sidecar of `<file>`, and `<stem>.xmp` is a sidecar
/// of the first file `<stem>.<ext>` in the same folder. A sidecar with no file, or larger than [`SIDECAR_MAX`], stays
/// at the source.
///
/// IMP-018: finds the original of each edited version and export. Rule 1: `X_modified.<ext>` is a version of
/// `X.<ext>` in the same folder (the extension in any case). Rule 2: `darktable_exported/<name>.<ext>` and
/// `darktable_exported/<name>_NN.<ext>` are versions of the first file with the stem `<name>` in the folder that
/// holds `darktable_exported`. A version of a version goes into the stack of the original. Rule 3 needs no code: a
/// name such as `X_dng_shotwell.jpg` matches no rule, so it is an original.
pub(super) fn group(files: Vec<fsx::Found>) -> Grouped {
    let (sides, media): (Vec<_>, Vec<_>) = files.into_iter().partition(|f| is_sidecar(&f.rel));
    let by_rel: HashMap<&Path, usize> = media
        .iter()
        .enumerate()
        .map(|(i, f)| (f.rel.as_path(), i))
        .collect();
    let mut by_stem: HashMap<(&Path, &[u8]), Vec<usize>> = HashMap::new();
    for (i, f) in media.iter().enumerate() {
        let (dir, name) = fsx::split(&f.rel);
        by_stem
            .entry((dir, stem_ext(name.as_bytes()).0))
            .or_default()
            .push(i);
    }
    let mut out = Grouped {
        units: Vec::new(),
        skipped: Vec::new(),
        no_original: Vec::new(),
    };
    let mut side_of: Vec<Vec<fsx::Found>> = media.iter().map(|_| Vec::new()).collect();
    for s in sides {
        let (dir, name) = fsx::split(&s.rel);
        let base = &name.as_bytes()[..name.len() - 4];
        let file = by_rel
            .get(dir.join(OsStr::from_bytes(base)).as_path())
            .copied()
            .or_else(|| by_stem.get(&(dir, base)).map(|v| v[0]));
        match file {
            _ if s.size > SIDECAR_MAX => out.skipped.push((s.rel, Skip::LargeSidecar)),
            Some(i) => side_of[i].push(s),
            None => out.skipped.push((s.rel, Skip::Sidecar)),
        }
    }
    // The direct original of each file, then the original at the end of the chain.
    let direct: Vec<Option<(usize, bool)>> = media
        .iter()
        .map(|f| {
            let (dir, name) = fsx::split(&f.rel);
            let (stem, ext) = stem_ext(name.as_bytes());
            if dir.file_name() == Some(OsStr::new(EXPORTED)) {
                let parent = dir.parent().unwrap_or(Path::new(""));
                return [Some(stem), export_short(stem)]
                    .into_iter()
                    .flatten()
                    .find_map(|s| by_stem.get(&(parent, s)))
                    .map(|v| (v[0], true));
            }
            let base = stem.strip_suffix(b"_modified")?;
            by_stem
                .get(&(dir, base))?
                .iter()
                .find(|j| {
                    let other = fsx::split(&media[**j].rel).1.as_bytes();
                    match (stem_ext(other).1, ext) {
                        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                        (a, b) => a == b,
                    }
                })
                .map(|j| (*j, false))
        })
        .collect();
    let looks_like_version = |f: &fsx::Found| {
        let (dir, name) = fsx::split(&f.rel);
        dir.file_name() == Some(OsStr::new(EXPORTED))
            || stem_ext(name.as_bytes()).0.ends_with(b"_modified")
    };
    for (i, (f, sides)) in media.iter().zip(side_of).enumerate() {
        let mut of = direct[i];
        // Each step goes to a file with a shorter stem or out of `darktable_exported`: the bound only guards.
        for _ in 0..8 {
            match of.and_then(|(j, _)| direct[j]) {
                Some((k, _)) => of = of.map(|(_, e)| (k, e)),
                None => break,
            }
        }
        if of.is_none() && looks_like_version(f) {
            out.no_original.push(f.rel.clone());
        }
        out.units.push(Unit {
            f: f.clone(),
            sides,
            of: of.map(|(j, e)| (media[j].rel.clone(), e)),
        });
    }
    out
}

/// The stem `<name>` of the export `<name>_NN` (IMP-018, rule 2).
fn export_short(stem: &[u8]) -> Option<&[u8]> {
    match stem.len().checked_sub(3).map(|n| stem.split_at(n)) {
        Some((s, nn)) if nn[0] == b'_' && nn[1..].iter().all(u8::is_ascii_digit) => Some(s),
        _ => None,
    }
}

/// The folders and the name prefixes that [`group`] reads for the files `only` (IMP-017, IMP-018): each file, its
/// sidecars, the other files with its stem, and its originals. The walk of the entries with these prefixes in these
/// folders gives [`group`] the same unit for each file of `only` as the walk of the whole source folder.
pub(super) fn near(only: &[PathBuf]) -> BTreeMap<PathBuf, Vec<Vec<u8>>> {
    fn original(mut stem: &[u8]) -> &[u8] {
        while let Some(s) = stem.strip_suffix(b"_modified") {
            stem = s;
        }
        stem
    }
    let mut out: BTreeMap<PathBuf, Vec<Vec<u8>>> = BTreeMap::new();
    for rel in only {
        let (dir, name) = fsx::split(rel);
        let name = name.as_bytes();
        if name.is_empty() {
            continue;
        }
        let base = match is_sidecar(rel) {
            true => &name[..name.len() - 4],
            false => name,
        };
        let stem = stem_ext(base).0;
        out.entry(dir.to_owned())
            .or_default()
            .push(original(stem).to_vec());
        if dir.file_name() == Some(OsStr::new(EXPORTED)) {
            let short = export_short(stem).unwrap_or(stem);
            out.entry(dir.parent().unwrap_or(Path::new("")).to_owned())
                .or_default()
                .push(original(short).to_vec());
        }
    }
    out
}

/// The name of a sidecar next to its file at the library name `final_name`: `X.jpg.xmp` of `X.jpg` becomes
/// `<final_name>.xmp`, and `X.xmp` becomes `<stem of final_name>.xmp`. The case of the sidecar extension stays.
pub(super) fn side_name(file: &OsStr, side: &OsStr, final_name: &OsStr) -> std::ffi::OsString {
    let (file, side, fin) = (file.as_bytes(), side.as_bytes(), final_name.as_bytes());
    let mut out = match side.strip_prefix(file) {
        Some(rest) => [fin, rest].concat(),
        None => {
            let stem = stem_ext(side).0;
            [stem_ext(fin).0, &side[stem.len()..]].concat()
        }
    };
    out.shrink_to_fit();
    std::ffi::OsString::from_vec(out)
}

/// What the burst rule reads of one item: the camera, the capture time when known, and the frame values.
#[derive(Debug, Clone)]
pub(super) struct Shot {
    pub item: i64,
    pub make: String,
    pub model: String,
    /// `item.capture_ts`: the capture time in seconds, else the file time.
    pub capture_ts: i64,
    /// The capture time in seconds, when known.
    pub ts: Option<i64>,
    pub subsec: Option<u16>,
    pub seq: Option<u32>,
    /// The burst identifier of the camera.
    pub burst: Option<String>,
}

impl Shot {
    /// The capture order of the frames of a burst. The triggers of `db/0002_v2.sql` and the index `item_burst_order`
    /// have the same order: a change of one needs the same change of the others.
    fn order(&self) -> (i64, u16, u32, i64) {
        (
            self.capture_ts,
            self.subsec.unwrap_or(0),
            self.seq.unwrap_or(0),
            self.item,
        )
    }

    /// LIB-046: `next` comes less than 1 s after `self`. The second of the capture time alone does not tell that:
    /// both need the milliseconds, or the camera gives both a sequence number and the numbers differ. Then the two
    /// must have the same second. Two files of the same second with neither are not a burst: they can be copies.
    fn chains(&self, next: &Shot) -> bool {
        let (Some(a), Some(b)) = (self.ts, next.ts) else {
            return false;
        };
        match (self.subsec, next.subsec, self.seq, next.seq) {
            (Some(x), Some(y), ..) => {
                let ms = |s: i64, sub: u16| s.saturating_mul(1000).saturating_add(i64::from(sub));
                (0..1000).contains(&ms(b, y).saturating_sub(ms(a, x)))
            }
            (.., Some(x), Some(y)) => x != y && a == b,
            _ => false,
        }
    }
}

/// The most frames of one burst. A longer group is no burst: a time lapse or a forged burst identifier must not make
/// a set that each trash and each import of a frame reads.
pub(super) const BURST_MAX: usize = 1000;

/// LIB-046: the bursts of `shots`, each in capture order, with 2 to [`BURST_MAX`] items. Items with the same burst
/// identifier of the camera and the same make and model are one burst. The other items of one camera (make and model)
/// form a chain when each comes less than 1 s after the one before ([`Shot::chains`]). An item with no model is in no
/// burst.
pub(super) fn bursts(shots: Vec<Shot>) -> Vec<Vec<i64>> {
    let mut tagged: HashMap<(String, String, String), Vec<Shot>> = HashMap::new();
    let mut timed: HashMap<(String, String), Vec<Shot>> = HashMap::new();
    for s in shots.into_iter().filter(|s| !s.model.is_empty()) {
        match s.burst.clone() {
            Some(b) => tagged
                .entry((s.make.clone(), s.model.clone(), b))
                .or_default()
                .push(s),
            None => timed
                .entry((s.make.clone(), s.model.clone()))
                .or_default()
                .push(s),
        }
    }
    let mut out = Vec::new();
    for mut g in tagged.into_values() {
        g.sort_by_key(Shot::order);
        out.push(g);
    }
    for mut cam in timed.into_values() {
        cam.sort_by_key(Shot::order);
        let mut chain: Vec<Shot> = Vec::new();
        for s in cam {
            if chain.last().is_some_and(|l| !l.chains(&s)) {
                out.push(std::mem::take(&mut chain));
            }
            chain.push(s);
        }
        out.push(chain);
    }
    let mut out: Vec<Vec<i64>> = out
        .into_iter()
        .filter(|g| (2..=BURST_MAX).contains(&g.len()))
        .map(|g| g.iter().map(|s| s.item).collect())
        .collect();
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shot(
        item: i64,
        ts: i64,
        subsec: Option<u16>,
        seq: Option<u32>,
        burst: Option<&str>,
    ) -> Shot {
        Shot {
            item,
            make: "M".into(),
            model: "C".into(),
            capture_ts: ts,
            ts: Some(ts),
            subsec,
            seq,
            burst: burst.map(Into::into),
        }
    }

    /// The tag joins frames of any time; the time chain needs the milliseconds or two sequence numbers. The control:
    /// two files of one second with neither stay apart, and a gap of 1 s or more ends a chain.
    #[test]
    fn burst_rules() {
        let t = 1_000;
        assert_eq!(
            bursts(vec![
                shot(1, t, None, None, Some("U")),
                shot(2, t + 5, None, None, Some("U")),
                shot(3, t, None, None, Some("V")),
            ]),
            [vec![1, 2]]
        );
        // 0.0, 0.4, 0.8, 1.2 s: one chain. Then 2.2 s: 1.0 s after 1.2 s, a new start with no partner.
        assert_eq!(
            bursts(vec![
                shot(4, t + 1, Some(200), None, None),
                shot(1, t, Some(0), None, None),
                shot(2, t, Some(400), None, None),
                shot(3, t, Some(800), None, None),
                shot(5, t + 2, Some(200), None, None),
            ]),
            [vec![1, 2, 3, 4]]
        );
        assert_eq!(
            bursts(vec![
                shot(1, t, None, Some(7), None),
                shot(2, t, None, Some(8), None)
            ]),
            [vec![1, 2]]
        );
        assert!(
            bursts(vec![
                shot(1, t, None, None, None),
                shot(2, t, None, None, None)
            ])
            .is_empty()
        );
        assert!(
            bursts(vec![
                shot(1, t, None, Some(7), None),
                shot(2, t, None, Some(7), None)
            ])
            .is_empty()
        );
        assert!(
            bursts(vec![
                shot(1, t, None, Some(7), None),
                shot(2, t + 1, None, Some(8), None)
            ])
            .is_empty()
        );
        // Another camera, or no model: no burst.
        let mut other = shot(2, t, Some(100), None, None);
        other.model = "D".into();
        assert!(bursts(vec![shot(1, t, Some(0), None, None), other]).is_empty());
        let mut none = shot(2, t, Some(100), None, None);
        none.model = String::new();
        assert!(bursts(vec![shot(1, t, Some(0), None, None), none]).is_empty());
        // At most BURST_MAX frames: a longer group is no burst.
        let tag = |n: i64| {
            (1..=n)
                .map(|i| shot(i, t + i, None, None, Some("L")))
                .collect::<Vec<_>>()
        };
        assert_eq!(bursts(tag(BURST_MAX as i64))[0].len(), BURST_MAX);
        assert!(bursts(tag(BURST_MAX as i64 + 1)).is_empty());
        // A frame with no capture time has the file time in `capture_ts`, as the SQL order has it.
        let mut a = shot(1, t + 9, None, None, Some("W"));
        let mut b = shot(2, t, None, None, Some("W"));
        a.ts = None;
        b.ts = None;
        assert_eq!(bursts(vec![a, b]), [vec![2, 1]]);
    }
}
