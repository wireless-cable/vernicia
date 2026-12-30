//! The pairs and groups of the import: sidecars with their file (IMP-017), edited versions and exports with their
//! original (IMP-018), a RAW file with the JPEG of its shot (LIB-050), and the frames of a burst (LIB-046).

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use super::{SIDECAR_MAX, Skip, fsx};

/// The folder of darktable exports (IMP-018, rule 2).
pub(super) const EXPORTED: &str = "darktable_exported";

pub(crate) fn is_sidecar(rel: &Path) -> bool {
    rel.extension()
        .is_some_and(|e| e.as_bytes().eq_ignore_ascii_case(b"xmp"))
}

/// The stem and the extension of a file name: `a.b.jpg` gives `a.b` and `jpg`. A name with no dot, or with only a
/// leading dot, has no extension.
pub(crate) fn stem_ext(name: &[u8]) -> (&[u8], Option<&[u8]>) {
    match name.iter().rposition(|c| *c == b'.') {
        Some(i) if i > 0 => (&name[..i], Some(&name[i + 1..])),
        _ => (name, None),
    }
}

/// True when `stem` is `base` with one number of [`fsx::numbered`] or more.
pub(super) fn is_numbered(stem: &[u8], base: &[u8]) -> bool {
    (stem.strip_prefix(base).and_then(|s| s.strip_prefix(b"-"))).is_some_and(|n| {
        n.split(|c| *c == b'-')
            .all(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
    })
}

/// IMP-018: true for the stem of an edited version, also when the name got a number (LIB-013).
pub(super) fn is_edit(stem: &[u8]) -> bool {
    let text = stem.iter().rposition(|c| !c.is_ascii_digit() && *c != b'-');
    text.is_some_and(|i| stem[..=i].ends_with(b"_modified"))
}

/// LIB-050: true when one of the two stems is the other one with a number.
pub(super) fn one_is_numbered(a: &[u8], b: &[u8]) -> bool {
    is_numbered(a, b) || is_numbered(b, a)
}

/// LIB-050: true when both files name their camera, and the two are different cameras. Each has the make and the model.
/// A maker can write its name in different ways in a RAW file and in a JPEG, and also in the model. So only the letters
/// and digits of the models count, and one model can have more text before it.
pub(super) fn other_camera(a: [&str; 2], b: [&str; 2]) -> bool {
    let plain = |s: &str| -> String {
        let letters = s.chars().filter(|c| c.is_alphanumeric());
        letters.flat_map(char::to_lowercase).collect()
    };
    let [a, b] = [a.map(plain), b.map(plain)];
    let named = a.iter().chain(&b).all(|s| !s.is_empty());
    named && !(a[1].ends_with(&b[1]) || b[1].ends_with(&a[1]))
}

/// True for the name of a JPEG file.
pub(super) fn is_jpeg_name(name: &OsStr) -> bool {
    stem_ext(name.as_bytes())
        .1
        .is_some_and(|e| e.eq_ignore_ascii_case(b"jpg") || e.eq_ignore_ascii_case(b"jpeg"))
}

/// LIB-050: true when one of the files is a RAW file and the other one a JPEG. Each has its name and the answer of the
/// probe: true for a RAW file.
pub(super) fn raw_and_jpeg(a: (&OsStr, bool), b: (&OsStr, bool)) -> bool {
    let is = |raw: (&OsStr, bool), jpeg: (&OsStr, bool)| {
        raw.1 && !is_jpeg_name(raw.0) && !jpeg.1 && is_jpeg_name(jpeg.0)
    };
    is(a, b) || is(b, a)
}

/// A file of the walk with its sidecars (IMP-017). For an edited version or an export (IMP-018): the path of the
/// original of its stack, and true for a darktable export.
pub(super) struct Unit {
    pub f: fsx::Found,
    pub sides: Vec<fsx::Found>,
    pub of: Option<(PathBuf, bool)>,
    /// LIB-050: the JPEG in the same folder whose name differs only in the extension. `None` for a JPEG, a video and a
    /// version. The probe tells later whether this file is a RAW file.
    pub jpeg: Option<PathBuf>,
}

/// What [`group`] gives: the units, the sidecars that stay at the source, and the version-like files with no original.
pub(super) struct Grouped {
    pub units: Vec<Unit>,
    pub skipped: Vec<(PathBuf, Skip)>,
    pub no_original: Vec<PathBuf>,
}

/// IMP-017: pairs each sidecar with its file. `<file>.xmp` is a sidecar of `<file>`, and `<stem>.xmp` is a sidecar of
/// the first file `<stem>.<ext>` in the same folder. When a RAW file and a JPEG have this stem, it is a sidecar of the
/// RAW file (LIB-050): a RAW editor writes this name, and a JPEG holds its own XMP data. A sidecar with no file, or
/// larger than [`SIDECAR_MAX`], stays at the source.
///
/// IMP-018: finds the original of each edited version and export. Rule 1: `X_modified.<ext>` is a version of
/// `X.<ext>` in the same folder (the extension in any case). Rule 2: `darktable_exported/<name>.<ext>` and
/// `darktable_exported/<name>_NN.<ext>` are versions of the first file with the stem `<name>` in the folder that
/// holds `darktable_exported`. A picture is no version of a video, and a video is none of a picture. A version of a
/// version goes into the stack of the original. Rule 3 needs no code: a name such as `X_dng_shotwell.jpg` matches no
/// rule, so it is an original.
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
    let is_video = |i: usize| super::video_name(fsx::split(&media[i].rel).1);
    // A camera can give a video the stem of a photo. The sidecar of this stem belongs to the photo.
    for v in by_stem.values_mut() {
        v.sort_by_key(|i| is_video(*i));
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
            .or_else(|| {
                let v = by_stem.get(&(dir, base))?;
                let name = |i: usize| fsx::split(&media[i].rel).1;
                // The probe comes later, so here the extension tells a RAW file.
                let raw = v.iter().find(|i| super::raw_extension(name(**i)));
                match v.iter().any(|i| is_jpeg_name(name(*i))) {
                    true => raw.or(v.first()).copied(),
                    false => v.first().copied(),
                }
            });
        match file {
            _ if s.size > SIDECAR_MAX => out.skipped.push((s.rel, Skip::LargeSidecar)),
            Some(i) => side_of[i].push(s),
            None => out.skipped.push((s.rel, Skip::Sidecar)),
        }
    }
    // The direct original of each file, then the original at the end of the chain.
    let direct: Vec<Option<(usize, bool)>> = media
        .iter()
        .enumerate()
        .map(|(i, f)| {
            let (dir, name) = fsx::split(&f.rel);
            let (stem, ext) = stem_ext(name.as_bytes());
            if dir.file_name() == Some(OsStr::new(EXPORTED)) {
                let parent = dir.parent().unwrap_or(Path::new(""));
                return [Some(stem), export_short(stem)]
                    .into_iter()
                    .flatten()
                    .filter_map(|s| by_stem.get(&(parent, s)))
                    .find_map(|v| v.iter().find(|j| is_video(**j) == is_video(i)))
                    .map(|j| (*j, true));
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
        let (dir, name) = fsx::split(&f.rel);
        let jpeg = by_stem
            .get(&(dir, stem_ext(name.as_bytes()).0))
            .filter(|_| direct[i].is_none() && !is_jpeg_name(name) && !is_video(i))
            .and_then(|v| {
                let mut same = v.iter().filter(|j| direct[**j].is_none());
                same.find(|j| is_jpeg_name(fsx::split(&media[**j].rel).1))
            })
            .map(|j| media[*j].rel.clone());
        out.units.push(Unit {
            f: f.clone(),
            sides,
            of: of.map(|(j, e)| (media[j].rel.clone(), e)),
            jpeg,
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

/// The library paths `olds` of the files of one item with the number `n` (LIB-013), and unchanged with 0. A sidecar
/// follows the name of its file. A long name gets a shorter stem, so that its sidecar also fits into 255 bytes.
pub(crate) fn numbered_group(olds: &[PathBuf], n: u32) -> Vec<PathBuf> {
    if n == 0 {
        return olds.to_vec();
    }
    let new = |name: &OsStr| {
        let (stem, ext) = stem_ext(name.as_bytes());
        // The dot, the number with its hyphen, and `.xmp`.
        let rest = ext.map_or(0, |e| e.len() + 1) + 1 + n.to_string().len() + 4;
        let mut end = stem.len().min(255usize.saturating_sub(rest)).max(1);
        // Not inside a character of UTF-8.
        while end > 1 && end < stem.len() && stem[end] & 0xc0 == 0x80 {
            end -= 1;
        }
        let short = [&stem[..end], &name.as_bytes()[stem.len()..]].concat();
        fsx::numbered(OsStr::from_bytes(&short), n)
    };
    let files: Vec<_> = olds.iter().filter(|p| !is_sidecar(p)).collect();
    olds.iter()
        .map(|old| {
            let (dir, name) = fsx::split(old);
            let of = |full: bool| {
                files.iter().map(|f| fsx::split(f)).find(|(d, f)| {
                    *d == dir
                        && match full {
                            true => name.as_bytes()[..name.len() - 4] == *f.as_bytes(),
                            false => stem_ext(f.as_bytes()).0 == stem_ext(name.as_bytes()).0,
                        }
                })
            };
            let file = match is_sidecar(old) {
                true => of(true).or_else(|| of(false)),
                false => None,
            };
            dir.join(match file {
                Some((_, f)) => side_name(f, name, &new(f)),
                None => new(name),
            })
        })
        .collect()
}

/// IMP-017: true when `rel` is `<file>.xmp` or `<stem>.xmp` of a file of `own`.
pub(crate) fn is_side_name(rel: &Path, own: &[PathBuf]) -> bool {
    let (dir, name) = fsx::split(rel);
    is_sidecar(rel)
        && own.iter().map(|o| fsx::split(o)).any(|(d, o)| {
            let base = &name.as_bytes()[..name.len() - 4];
            d == dir && (base == o.as_bytes() || base == stem_ext(o.as_bytes()).0)
        })
}

/// The sidecars on the disk that no row gives to a file, for the files of one item.
#[derive(Debug, Default)]
pub(crate) struct Loose {
    /// The sidecars of this item by the rules of IMP-017.
    pub ours: Vec<PathBuf>,
    /// The sidecars that can belong to this item or to another one, and the ones that are too large.
    pub unclear: Vec<PathBuf>,
}

/// IMP-017: finds each sidecar next to the files `own` of one item that has no row, or a row without a file.
/// `<file>.xmp` belongs to its file.
/// `<stem>.xmp` belongs to the item only when each file with this stem in the folder is a file of the item. A name such
/// as `<stem>_01.<ext>.xmp`, which darktable gives to a duplicate, has no file of its own, so it is not clear.
pub(crate) fn loose_sidecars(
    c: &rusqlite::Connection,
    lib: std::os::fd::BorrowedFd<'_>,
    own: &[PathBuf],
) -> Result<Loose, (PathBuf, std::io::Error)> {
    let mut dirs: BTreeMap<&Path, Vec<&[u8]>> = BTreeMap::new();
    for p in own {
        let (dir, name) = fsx::split(p);
        dirs.entry(dir).or_default().push(name.as_bytes());
    }
    let mut out = Loose::default();
    for (dir, own) in dirs {
        let err = |e: rustix::io::Errno| (dir.to_owned(), e.into());
        let fd = fsx::open_dirs(lib, dir, false).map_err(err)?;
        let mut sides = Vec::new();
        let mut media = Vec::new();
        for e in rustix::fs::Dir::read_from(&fd).map_err(err)? {
            let name = e.map_err(err)?.file_name().to_bytes().to_vec();
            if name.starts_with(b".") {
                continue;
            }
            match is_sidecar(Path::new(OsStr::from_bytes(&name))) {
                true => sides.push(name),
                false => media.push(name),
            }
        }
        sides.sort_unstable();
        for side in sides {
            let base = &side[..side.len() - 4];
            // The file itself can be gone after a stop.
            let clear = if own.contains(&base) {
                true
            } else if media.iter().any(|m| m == base) {
                continue;
            } else if own.iter().any(|o| stem_ext(o).0 == base) {
                media
                    .iter()
                    .filter(|m| stem_ext(m).0 == base)
                    .all(|m| own.contains(&&m[..]))
            } else {
                let (stem, ext) = stem_ext(base);
                let copy_of =
                    |o: &&[u8]| (Some(stem_ext(o).0), stem_ext(o).1) == (export_short(stem), ext);
                match own.iter().any(copy_of) {
                    true => false,
                    false => continue,
                }
            };
            let rel = dir.join(OsStr::from_bytes(&side));
            let sql = |e: super::Error| (rel.clone(), std::io::Error::other(e.text));
            if super::has_owner(c, &rel).map_err(sql)? {
                continue;
            }
            let st = rustix::fs::statat(
                &fd,
                OsStr::from_bytes(&side),
                rustix::fs::AtFlags::SYMLINK_NOFOLLOW,
            )
            .map_err(err)?;
            let regular = rustix::fs::FileType::from_raw_mode(st.st_mode)
                == rustix::fs::FileType::RegularFile;
            if clear && regular && st.st_size as u64 <= SIDECAR_MAX {
                out.ours.push(rel);
            } else {
                out.unclear.push(rel);
            }
        }
    }
    Ok(out)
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

    /// LIB-046: `next` comes less than half a second after `self`, or less than 1 s when the camera gives both a sequence
    /// number and the numbers differ. The second of the capture time alone does not tell that: both need the
    /// milliseconds. With the numbers and no milliseconds, the two must have the same second. Two files of the same
    /// second with neither are not a burst: they can be copies.
    fn chains(&self, next: &Shot) -> bool {
        let (Some(a), Some(b)) = (self.ts, next.ts) else {
            return false;
        };
        match (self.subsec, next.subsec) {
            (Some(x), Some(y)) => {
                let ms = |s: i64, sub: u16| s.saturating_mul(1000).saturating_add(i64::from(sub));
                let limit = if self.is_numbered(next) { 1000 } else { 500 };
                (0..limit).contains(&ms(b, y).saturating_sub(ms(a, x)))
            }
            _ => self.is_numbered(next) && a == b,
        }
    }

    /// The camera gives both a sequence number, and the numbers differ.
    fn is_numbered(&self, next: &Shot) -> bool {
        matches!((self.seq, next.seq), (Some(a), Some(b)) if a != b)
    }
}

/// The most frames of one burst. A longer group is no burst: a time lapse or a forged burst identifier must not make
/// a set that each trash and each import of a frame reads.
pub(crate) const BURST_MAX: usize = 1000;

/// LIB-046: the bursts of `shots`, each in capture order, with 2 to [`BURST_MAX`] items. Items with the same burst
/// identifier of the camera and the same make and model are one burst. The other items of one camera (make and model)
/// form a chain when each comes soon after the one before ([`Shot::chains`]). A hand can take two pictures as fast as that, so a
/// chain with a frame that has no sequence number needs 3 frames. An item with no model is in no burst.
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
    let is_burst = |c: &[Shot]| c.len() > 2 || c.windows(2).all(|w| w[0].is_numbered(&w[1]));
    let mut end = |chain: Vec<Shot>| out.extend(Some(chain).filter(|c| is_burst(c)));
    for mut cam in timed.into_values() {
        cam.sort_by_key(Shot::order);
        let mut chain: Vec<Shot> = Vec::new();
        for s in cam {
            if chain.last().is_some_and(|l| !l.chains(&s)) {
                end(std::mem::take(&mut chain));
            }
            chain.push(s);
        }
        end(chain);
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

    /// LIB-013: a name can get a number again. The controls: another text after the stem is no number.
    #[test]
    fn a_stem_can_have_two_numbers() {
        for (stem, base) in [("X-1", "X"), ("X-1-1", "X"), ("X-1-1", "X-1")] {
            assert!(is_numbered(stem.as_bytes(), base.as_bytes()), "{stem}");
        }
        for other in ["X", "X-", "X-1-", "X--1", "X-a", "X-1a", "X1", "Y-1"] {
            assert!(!is_numbered(other.as_bytes(), b"X"), "{other}");
        }
    }

    /// LIB-050: the name tells an edited version, also with a number. The controls: other names.
    #[test]
    fn an_edit_with_a_number_is_an_edit() {
        assert!(is_edit(b"X_modified") && is_edit(b"X_modified-1") && is_edit(b"X_modified-1-2"));
        assert!(
            !is_edit(b"X") && !is_edit(b"X-1") && !is_edit(b"X_modified2b") && !is_edit(b"1-2")
        );
    }

    /// LIB-050: the camera of a RAW file and of its JPEG. The controls: two models of one maker are two cameras.
    #[test]
    fn a_camera_has_more_than_one_spelling() {
        let other = other_camera;
        assert!(!other(["NIKON CORPORATION", "NIKON D90"], ["Nikon", "D90"]));
        assert!(!other(["Canon", "EOS 5D"], ["Canon Inc.", "Canon EOS-5D"]));
        assert!(!other(["", "D90"], ["Canon", "EOS 5D"]));
        assert!(!other(["Canon", "EOS 5D"], ["Canon", " "]));
        assert!(other(["Sony", "A7"], ["Sony", "A77"]));
        assert!(other(["Sony", "A7"], ["Nikon", "D90"]));
    }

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
        // Two frames, a gap of half a second and two files with the same number are no burst. Controls: a third frame, and two
        // frames with a number each.
        let two = || {
            vec![
                shot(1, t, Some(0), None, None),
                shot(2, t, Some(100), None, None),
            ]
        };
        assert!(bursts(two()).is_empty());
        let third = |ms| [two(), vec![shot(3, t, Some(ms), None, None)]].concat();
        assert!(bursts(third(600)).is_empty());
        assert_eq!(bursts(third(599)), [vec![1, 2, 3]]);
        let numbered = |a, b, ms| {
            vec![
                shot(1, t, Some(0), Some(a), None),
                shot(2, t, Some(ms), Some(b), None),
            ]
        };
        assert_eq!(bursts(numbered(1, 2, 900)), [vec![1, 2]]);
        assert!(bursts(numbered(1, 1, 900)).is_empty());
        assert!(bursts(numbered(1, 1, 100)).is_empty());
        // Another camera, or no model: no burst.
        for model in ["D", ""] {
            let mut frames = third(200);
            frames[1].model = model.into();
            assert!(bursts(frames).is_empty(), "{model}");
        }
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
