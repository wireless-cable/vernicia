//! The development of a DNG with linear data (REQ-MED-014). rawler gives the samples and does not apply these parts of
//! the DNG specification: the gain maps of OpcodeList2, the ProfileGainTableMap, and the camera profile with
//! ForwardMatrix.
//!
//! The order: black and white level, gain maps, white balance and camera matrix, exposure, gain table (in RIMM
//! primaries), sRGB primaries, sRGB curve, the brightness of the preview (`tone`).
//!
//! The tags are hostile. [`Ops::read`] refuses a table whose length does not agree with its counts, and each gain,
//! level or matrix that is not a sane number. The work for a pixel is bounded: at most [`MAX_MAPS`] gain maps.

use image::RgbImage;
use rayon::prelude::*;
use std::io::{Read, Seek};

use crate::raw::{Ifd, Main, Raw};
use crate::tone::{self, Look};

/// The largest opcode list or gain table in bytes.
const MAX_TABLE: usize = 16 << 20;
/// The most steps to mix the curves of a gain table for all rows. A table of 64 x 48 points with 257 gains and a photo of
/// 8000 rows need 132 million.
const MAX_CURVE_STEPS: u64 = 1 << 30;
const MAX_MAPS: usize = 16;
/// The rows that one thread develops in one step. A photo of 3000 rows has 47 steps, enough to share the work between 8
/// threads, and each step is long against the cost to give it to a thread.
const BAND: usize = 64;
/// The largest factor of a gain map or a gain table.
const MAX_GAIN: f32 = 65536.0;
/// The largest exposure value in stops, up and down.
const MAX_STOPS: f64 = 16.0;

type M3 = [[f64; 3]; 3];

/// XYZ (D50) to linear RIMM, the space of the gain table.
const XYZ_RIMM: M3 = [
    [1.3459433, -0.2556075, -0.0511118],
    [-0.5445989, 1.5081673, 0.0205351],
    [0.0, 0.0, 1.2118128],
];
/// XYZ (D50) to linear sRGB (D65).
const XYZ_SRGB: M3 = [
    [3.1338561, -1.6168667, -0.4906146],
    [-0.9787684, 1.9161415, 0.0334540],
    [0.0719453, -0.2289914, 1.4052427],
];
const BRADFORD: M3 = [
    [0.8951, 0.2664, -0.1614],
    [-0.7502, 1.7135, 0.0367],
    [0.0389, -0.0685, 1.0296],
];
const D50: [f64; 3] = [0.9642, 1.0, 0.8249];

fn diag(v: [f64; 3]) -> M3 {
    [[v[0], 0.0, 0.0], [0.0, v[1], 0.0], [0.0, 0.0, v[2]]]
}

fn mul(a: &M3, b: &M3) -> M3 {
    a.map(|r| [0, 1, 2].map(|j| r[0] * b[0][j] + r[1] * b[1][j] + r[2] * b[2][j]))
}

fn mv(a: &M3, v: [f64; 3]) -> [f64; 3] {
    a.map(|r| r[0] * v[0] + r[1] * v[1] + r[2] * v[2])
}

/// The inverse. A matrix with no inverse gives values that are not finite: [`Ops::read`] refuses them.
fn inv(m: &M3) -> M3 {
    let [[a, b, c], [d, e, f], [g, h, i]] = *m;
    let det = a * (e * i - f * h) - b * (d * i - f * g) + c * (d * h - e * g);
    [
        [e * i - f * h, c * h - b * i, b * f - c * e],
        [f * g - d * i, a * i - c * g, c * d - a * f],
        [d * h - e * g, b * g - a * h, a * e - b * d],
    ]
    .map(|r| r.map(|x| x / det))
}

/// The place of the value `at` (0 to 1) on an axis of `n` points: the first point, the next point and the weight of
/// the next point.
fn place(at: f64, origin: f64, spacing: f64, n: usize) -> (usize, usize, f32) {
    if n == 1 {
        return (0, 0, 0.0);
    }
    let p = ((at - origin) / spacing).clamp(0.0, (n - 1) as f64);
    let i = p as usize;
    (i, (i + 1).min(n - 1), (p - i as f64) as f32)
}

fn mix(a: f32, b: f32, f: f32) -> f32 {
    a * (1.0 - f) + b * f
}

/// The grid of a gain map or a gain table over the active area.
#[derive(Debug)]
struct Grid {
    v: usize,
    h: usize,
    spacing: [f64; 2],
    origin: [f64; 2],
}

impl Grid {
    fn new(v: u32, h: u32, spacing: [f64; 2], origin: [f64; 2]) -> Result<Self, String> {
        let ok = |n: u32, s: f64| n == 1 || n > 1 && s > 0.0 && s.is_finite();
        if !ok(v, spacing[0]) || !ok(h, spacing[1]) || !origin.iter().all(|o| o.is_finite()) {
            return Err("a gain map has a bad grid".into());
        }
        Ok(Self {
            v: v as usize,
            h: h as usize,
            spacing,
            origin,
        })
    }

    /// The place of row or column `i` of `len` on `axis` (0 is vertical).
    fn at(&self, axis: usize, i: usize, len: u32) -> (usize, usize, f32) {
        let n = [self.v, self.h][axis];
        let at = (i as f64 + 0.5) / f64::from(len);
        place(at, self.origin[axis], self.spacing[axis], n)
    }

    /// The `last` gains of each point in `b`: its length must be exact.
    fn gains(&self, last: u32, b: &[u8], f: fn([u8; 4]) -> f32) -> Result<Vec<f32>, String> {
        let want = (self.v.checked_mul(self.h))
            .and_then(|n| n.checked_mul(last as usize))
            .and_then(|n| n.checked_mul(4));
        if last == 0 || want != Some(b.len()) {
            return Err("a gain map has a bad length".into());
        }
        let v: Vec<f32> = b.as_chunks::<4>().0.iter().map(|&c| f(c)).collect();
        match v.iter().all(|g| (0.0..=MAX_GAIN).contains(g)) {
            true => Ok(v),
            false => Err("a gain map has a bad gain".into()),
        }
    }
}

/// Opcode 9 of OpcodeList2. The rows and columns count from the active area.
#[derive(Debug)]
struct GainMap {
    /// Top, left, bottom, right.
    area: [usize; 4],
    pitch: [usize; 2],
    /// The first colour and the count of colours.
    planes: (usize, usize),
    grid: Grid,
    map_planes: usize,
    gains: Vec<f32>,
}

impl GainMap {
    fn parse(p: &[u8]) -> Result<Self, String> {
        let (head, table) = p.split_at_checked(76).ok_or("a gain map is too short")?;
        let u = |o: usize| u32::from_be_bytes([head[o], head[o + 1], head[o + 2], head[o + 3]]);
        let d = |o: usize| f64::from_bits(u64::from(u(o)) << 32 | u64::from(u(o + 4)));
        let grid = Grid::new(u(32), u(36), [d(40), d(48)], [d(56), d(64)])?;
        if u(24) == 0 || u(28) == 0 {
            return Err("a gain map has a pitch of 0".into());
        }
        Ok(Self {
            area: [0, 4, 8, 12].map(|o| u(o) as usize),
            pitch: [u(24) as usize, u(28) as usize],
            planes: (u(16) as usize, u(20) as usize),
            gains: grid.gains(u(72), table, f32::from_be_bytes)?,
            map_planes: u(72) as usize,
            grid,
        })
    }

    /// Applies the map to row `y` of the active area, with 3 samples for each of its `size[0]` pixels.
    fn row(&self, row: &mut [f32], y: usize, size: [u32; 2]) {
        let [top, left, bottom, right] = self.area;
        if y < top || y >= bottom || !(y - top).is_multiple_of(self.pitch[0]) {
            return;
        }
        let (v0, v1, fv) = self.grid.at(0, y, size[1]);
        let (first, count) = self.planes;
        let right = right.min(row.len() / 3);
        for x in (left..right).step_by(self.pitch[1]) {
            let (h0, h1, fh) = self.grid.at(1, x, size[0]);
            for c in first..first.saturating_add(count).min(3) {
                let plane = (c - first).min(self.map_planes - 1);
                let g = |v, h| self.gains[(v * self.grid.h + h) * self.map_planes + plane];
                let top = mix(g(v0, h0), g(v0, h1), fh);
                let gain = mix(top, mix(g(v1, h0), g(v1, h1), fh), fv);
                let px = &mut row[x * 3 + c];
                *px = (*px * gain).min(1.0);
            }
        }
    }
}

/// The gain maps of an opcode list that change a pixel. An unknown opcode is an error, except when its flags make it
/// optional.
fn opcodes(b: &[u8]) -> Result<Vec<GainMap>, String> {
    let short = || "the opcode list is too short".to_owned();
    let mut at = b;
    let u32s = |at: &mut &[u8]| {
        let (v, rest) = at.split_first_chunk::<4>().ok_or_else(short)?;
        *at = rest;
        Ok::<_, String>(u32::from_be_bytes(*v))
    };
    let mut maps = Vec::new();
    // Each turn reads 16 bytes or fails, so the length of the list bounds the loop.
    for _ in 0..u32s(&mut at)? {
        let (id, _version) = (u32s(&mut at)?, u32s(&mut at)?);
        let (flags, len) = (u32s(&mut at)?, u32s(&mut at)? as usize);
        let (p, rest) = at.split_at_checked(len).ok_or_else(short)?;
        at = rest;
        match id {
            9 => {
                let m = GainMap::parse(p)?;
                if m.gains.iter().any(|&g| g != 1.0) {
                    maps.push(m);
                }
            }
            _ if flags & 1 == 1 => {}
            _ => return Err(format!("opcode {id} is not supported")),
        }
        if maps.len() > MAX_MAPS {
            return Err("too many gain maps".into());
        }
    }
    Ok(maps)
}

/// ProfileGainTableMap: a gain curve over the brightness at each point of a grid.
#[derive(Debug)]
struct GainTable {
    grid: Grid,
    /// The points of one curve.
    n: usize,
    /// The weights of red, green, blue, the smallest and the largest of them.
    weights: [f32; 5],
    gains: Vec<f32>,
}

impl GainTable {
    /// `height` is the height of the active area: [`GainTable::row`] runs for each row of it.
    fn parse(b: &[u8], t: crate::meta::Tiff, height: u32) -> Result<Self, String> {
        let (head, table) = b
            .split_at_checked(64)
            .ok_or("the gain table is too short")?;
        let u = |o: usize| t.u32(&head[o..]);
        let d = |o: usize| t.f64(&head[o..]);
        let grid = Grid::new(u(0), u(4), [d(8), d(16)], [d(24), d(32)])?;
        let weights = [44, 48, 52, 56, 60].map(|o| f32::from_bits(u(o)));
        if !weights.iter().all(|w| w.abs() <= MAX_GAIN) {
            return Err("the gain table has a bad weight".into());
        }
        let le = t.u16(&[1, 0]) == 1;
        let f = if le {
            f32::from_le_bytes
        } else {
            f32::from_be_bytes
        };
        let gains = grid.gains(u(40), table, f)?;
        // The length of `gains` bounds the first product.
        if grid.h as u64 * u64::from(u(40)) * u64::from(height) > MAX_CURVE_STEPS {
            return Err("the gain table is too large for the photo".into());
        }
        Ok(Self {
            n: u(40) as usize,
            gains,
            weights,
            grid,
        })
    }

    /// The curves of row `y` of `height`, one after the other: `grid.h * n` gains. [`MAX_CURVE_STEPS`] bounds all rows.
    fn row(&self, y: usize, height: u32) -> Vec<f32> {
        let (v0, v1, f) = self.grid.at(0, y, height);
        let len = self.grid.h * self.n;
        let line = |v: usize| &self.gains[v * len..(v + 1) * len];
        (line(v0).iter().zip(line(v1)))
            .map(|(&a, &b)| mix(a, b, f))
            .collect()
    }

    /// The gain of the colour `p` at the column place `h`, from the curves `row`.
    #[inline(always)]
    fn gain(&self, p: [f32; 3], (h0, h1, f): (usize, usize, f32), row: &[f32]) -> f32 {
        let w = &self.weights;
        let (min, max) = (p[0].min(p[1]).min(p[2]), p[0].max(p[1]).max(p[2]));
        let t = w[0] * p[0] + w[1] * p[1] + w[2] * p[2] + w[3] * min + w[4] * max;
        // A value that is not a number becomes index 0.
        let at = t.clamp(0.0, 1.0) * (self.n - 1) as f32;
        let i = (at as usize).min(self.n - 1);
        let (j, ft) = ((i + 1).min(self.n - 1), at - i as f32);
        let g = |h: usize| mix(row[h * self.n + i], row[h * self.n + j], ft);
        mix(g(h0), g(h1), f)
    }
}

/// The checked development values of a linear DNG.
#[derive(Debug)]
pub(crate) struct Ops {
    black: [f32; 3],
    /// The factor to 0..1 after the black level.
    scale: [f32; 3],
    maps: Vec<GainMap>,
    table: Option<GainTable>,
    /// Camera colours to linear RIMM, with the white balance and the exposure.
    to_rimm: [[f32; 3]; 3],
}

impl Ops {
    pub fn read<R: Read + Seek>(r: &mut R, raw: &Raw, m: &Main) -> Result<Self, String> {
        let bad = |what: &str| format!("the {what} of the DNG is not valid");
        let three = |v: Vec<f64>, what: &str| match v[..] {
            [a] => Ok([a; 3]),
            [a, b, c] => Ok([a, b, c]),
            _ => Err(bad(what)),
        };
        // BlackLevel: a value for each colour of each pixel of a small repeat pattern. The mean of the pattern.
        let black = match m.ifd.has(0xc61a) {
            false => [0.0; 3],
            true => {
                let v = (m.ifd.nums(r, 0xc61a, 192)).ok_or_else(|| bad("black level"))?;
                match v.len() {
                    n if n % 3 == 0 => {
                        [0, 1, 2].map(|c| v.iter().skip(c).step_by(3).sum::<f64>() / (n / 3) as f64)
                    }
                    _ => three(v, "black level")?,
                }
            }
        };
        let white = match m.ifd.has(0xc61d) {
            true => three(
                (m.ifd.nums(r, 0xc61d, 3)).ok_or_else(|| bad("white level"))?,
                "white level",
            )?,
            false => {
                let bits = m.ifd.num(r, 0x102).ok_or_else(|| bad("bit count"))?;
                [bits.exp2() - 1.0; 3]
            }
        };
        let scale = [0, 1, 2].map(|c| 1.0 / (white[c] - black[c]));
        if !scale.iter().all(|s| (0.0..=1.0).contains(s) && *s > 0.0)
            || !black.iter().all(|b| b.abs() <= 65536.0)
        {
            return Err(bad("black or white level"));
        }
        let table = |r: &mut R, tag: u16, what: &str| match m.ifd.has(tag) {
            true => (m.ifd.bytes(r, tag, MAX_TABLE).map(Some)).ok_or_else(|| bad(what)),
            false => Ok(None),
        };
        let maps = table(r, 0xc741, "opcode list")?.map_or(Ok(vec![]), |b| opcodes(&b))?;
        let table = table(r, 0xcd2d, "gain table")?
            .map(|b| GainTable::parse(&b, m.ifd.t, m.active.h))
            .transpose()?;
        let mut stops = 0.0;
        // BaselineExposure and BaselineExposureOffset.
        for tag in [0xc62a, 0xc7a5] {
            stops += raw.root.num(r, tag).unwrap_or(0.0);
        }
        if !(-MAX_STOPS..=MAX_STOPS).contains(&stops) {
            return Err(bad("exposure"));
        }
        let cam = camera_xyz(r, &raw.root).ok_or_else(|| bad("camera profile"))?;
        let to_rimm = mul(&XYZ_RIMM, &cam).map(|r| r.map(|x| (x * stops.exp2()) as f32));
        if !to_rimm.iter().flatten().all(|x| x.abs() <= 1e9) {
            return Err(bad("camera profile"));
        }
        Ok(Self {
            black: black.map(|x| x as f32),
            scale: scale.map(|x| x as f32),
            maps,
            table,
            to_rimm,
        })
    }

    /// The photo from the samples `data`: 3 for each pixel of `m.width` x `m.height`. It gets the brightness of `preview`.
    pub fn render(
        &self,
        data: &[u16],
        m: &Main,
        preview: Option<&Look>,
    ) -> Result<RgbImage, String> {
        if data.len() != m.width as usize * 3 * m.height as usize {
            return Err("the raw data has a bad length".into());
        }
        let (w, h) = (m.crop.w, m.crop.h);
        let tone = preview.filter(|p| p.fits((w, h))).and_then(|preview| {
            let look = Look::new((w, h), |points, y| {
                self.rows(data, m, y..y + 1, |line| {
                    tone::row(points, w, |x| line[x].map(|v| srgb(v.clamp(0.0, 1.0))));
                });
            });
            look.curve(preview)
        });
        // The tone curve can lift dark values: more steps, so that it makes no bands.
        let last = if tone.is_some() { 65535.0 } else { 4095.0 };
        let curve: Vec<u8> = (0..=last as u32)
            .map(|i| {
                let y = srgb(i as f32 / last);
                (tone.as_ref().map_or(y, |t| t.at(y)) * 255.0).round() as u8
            })
            .collect();
        let mut out = RgbImage::new(w, h);
        let width = w as usize * 3;
        // Each thread works in the global pool on one band, with a buffer of one row.
        let bands = out.par_chunks_mut(width * BAND).enumerate();
        bands.for_each(|(i, band)| {
            let from = i * BAND;
            let rows = from..from + band.len() / width;
            let mut lines = band.chunks_exact_mut(width);
            self.rows(data, m, rows, |line| {
                let out = lines
                    .next()
                    .into_iter()
                    .flat_map(|l| l.as_chunks_mut::<3>().0);
                for (o, p) in out.zip(line) {
                    // `as` makes an index of 0 from a value that is not a number.
                    *o = p.map(|x| curve[(x.clamp(0.0, 1.0) * last) as usize]);
                }
            });
        });
        Ok(out)
    }

    /// Develops the rows `ys` of the photo and gives each one to `put`, in linear sRGB.
    fn rows(
        &self,
        data: &[u16],
        m: &Main,
        ys: std::ops::Range<usize>,
        mut put: impl FnMut(&[[f32; 3]]),
    ) {
        let stride = m.width as usize * 3;
        let (a, c) = (m.active, m.crop);
        let to_srgb = mul(&XYZ_SRGB, &inv(&XYZ_RIMM)).map(|r| r.map(|x| x as f32));
        // The part of an active row that the photo shows.
        let (skip, take) = ((c.x - a.x) as usize, c.w as usize);
        let places: Vec<_> = match &self.table {
            Some(t) => (skip..skip + take).map(|x| t.grid.at(1, x, a.w)).collect(),
            None => vec![(0, 0, 0.0); take],
        };
        let mut row = vec![0f32; a.w as usize * 3];
        for y in ys {
            let y = y + (c.y - a.y) as usize;
            let from = (a.y as usize + y) * stride + a.x as usize * 3;
            let src = &data[from..from + row.len()];
            for (d, s) in (row.as_chunks_mut::<3>().0.iter_mut()).zip(src.as_chunks::<3>().0) {
                *d = [0, 1, 2].map(|k| (f32::from(s[k]) - self.black[k]) * self.scale[k]);
            }
            for map in &self.maps {
                map.row(&mut row, y, [a.w, a.h]);
            }
            let curves = self.table.as_ref().map(|t| (t, t.row(y, a.h)));
            let cells = &mut row.as_chunks_mut::<3>().0[skip..skip + take];
            for (cell, place) in cells.iter_mut().zip(&places) {
                let apply = |m: &[[f32; 3]; 3], v: [f32; 3]| {
                    m.map(|r| r[0] * v[0] + r[1] * v[1] + r[2] * v[2])
                };
                let mut p = apply(&self.to_rimm, *cell);
                if let Some((t, curves)) = &curves {
                    let g = t.gain(p, *place, curves);
                    p = p.map(|x| x * g);
                }
                *cell = apply(&to_srgb, p);
            }
            put(cells);
        }
    }
}

/// The sRGB curve of a linear value from 0 to 1.
fn srgb(x: f32) -> f32 {
    let x = f64::from(x);
    let y = match x <= 0.0031308 {
        true => 12.92 * x,
        false => 1.055 * x.powf(1.0 / 2.4) - 0.055,
    };
    y as f32
}

/// Camera colours to XYZ (D50), with the white balance: ForwardMatrix, or else ColorMatrix with a Bradford adaptation.
// ponytail: one calibration, no interpolation by the colour temperature of the photo. Neutral colours are exact, and
// saturated colours in warm light shift a little. Upgrade: the interpolation of the DNG specification, chapter 6.
fn camera_xyz<R: Read + Seek>(r: &mut R, root: &Ifd) -> Option<M3> {
    let m3 = |r: &mut R, tag| -> Option<M3> {
        let v = root.nums(r, tag, 9).filter(|v| v.len() == 9)?;
        Some([[v[0], v[1], v[2]], [v[3], v[4], v[5]], [v[6], v[7], v[8]]])
    };
    // The second calibration when the first one is for tungsten light (17, 3 or 24).
    let warm = matches!(root.num(r, 0xc65a), Some(3.0 | 17.0 | 24.0));
    let k = u16::from(warm && (root.has(0xc715) || root.has(0xc622)));
    let neutral = match root.nums(r, 0xc628, 3) {
        Some(v) if v.len() == 3 && v.iter().all(|x| *x > 0.0) => [v[0], v[1], v[2]],
        _ if root.has(0xc628) => return None,
        _ => [1.0; 3],
    };
    let calibration = match root.has(0xc623 + k) {
        true => inv(&m3(r, 0xc623 + k)?),
        false => diag([1.0; 3]),
    };
    let m = match m3(r, 0xc714 + k) {
        Some(forward) => {
            let white = mv(&calibration, neutral).map(|x| 1.0 / x);
            mul(&forward, &mul(&diag(white), &calibration))
        }
        None => {
            let xyz = mul(&inv(&m3(r, 0xc621 + k)?), &calibration);
            let (from, to) = (mv(&BRADFORD, mv(&xyz, neutral)), mv(&BRADFORD, D50));
            // The white of the photo gets a brightness of 1.
            let adapt = diag([0, 1, 2].map(|i| to[i] / from[i]));
            mul(&inv(&BRADFORD), &mul(&adapt, &mul(&BRADFORD, &xyz)))
        }
    };
    m.iter().flatten().all(|x| x.is_finite()).then_some(m)
}

#[cfg(test)]
mod tests {
    use crate::raw::Raw;
    use image::{Rgb, RgbImage};
    use std::io::Cursor;
    use vernicia_testkit::raw::{Data, Dng, Tag, gain_map, gain_table, long, rational};

    const GREY: u8 = 100;

    fn develop(tags: Vec<Tag>) -> Result<RgbImage, String> {
        let img = RgbImage::from_pixel(32, 32, Rgb([GREY; 3]));
        let dng = Dng {
            img: &img,
            data: Data::Linear,
            preview: None,
            orientation: 1,
            date: None,
            tags,
        };
        let file = dng.build().0;
        let raw = Raw::read(&mut Cursor::new(&file), file.len() as u64).unwrap();
        raw.develop(file, None).map(|i| i.into_rgb8())
    }

    /// The sRGB value of the grey with a linear `gain`.
    fn grey(gain: f64) -> u8 {
        let l = ((f64::from(GREY) / 255.0 + 0.055) / 1.055).powf(2.4) * gain;
        ((1.055 * l.min(1.0).powf(1.0 / 2.4) - 0.055) * 255.0).round() as u8
    }

    fn near(got: &RgbImage, x: u32, y: u32, want: u8) {
        let p = got.get_pixel(x, y).0;
        assert!(
            p.iter().all(|c| c.abs_diff(want) <= 2),
            "{x},{y}: {p:?}, want {want}"
        );
    }

    fn map(points: (u32, u32), gains: &[f32]) -> Vec<Tag> {
        vec![Tag(0xc741, 7, gain_map(32, 32, points, gains))]
    }

    fn table(points: (u32, u32), n: u32, gains: &[f32]) -> Vec<Tag> {
        vec![Tag(0xcd2d, 7, gain_table(points, n, gains))]
    }

    /// A long row of curves for a high photo. Control: the same table for a common height.
    #[test]
    fn a_gain_table_with_too_much_work_is_refused() {
        let b = gain_table((1, 100), 100, &[1.0; 10_000]);
        let t = crate::meta::Tiff::header(b"II*\0\x08\0\0\0").unwrap().0;
        assert!(super::GainTable::parse(&b, t, 8_000).is_ok());
        let e = super::GainTable::parse(&b, t, 1_000_000).unwrap_err();
        assert_eq!(e, "the gain table is too large for the photo");
    }

    /// Control: no table gives the grey. A gain map with 1 on the left and 3 on the right rises over the width. A map of
    /// one point and an exposure of 1 stop double the light.
    #[test]
    fn gain_map_and_exposure() {
        near(&develop(vec![]).unwrap(), 16, 16, GREY);
        let out = develop(map((1, 2), &[1.0, 3.0])).unwrap();
        for x in [0, 15, 31] {
            near(&out, x, 5, grey(1.0 + 2.0 * (f64::from(x) + 0.5) / 32.0));
        }
        let out = develop(map((2, 1), &[1.0, 3.0])).unwrap();
        near(&out, 5, 31, grey(1.0 + 2.0 * 31.5 / 32.0));
        near(&develop(map((1, 1), &[2.0])).unwrap(), 9, 9, grey(2.0));
        near(
            &develop(vec![rational(0xc62a, &[1.0])]).unwrap(),
            9,
            9,
            grey(2.0),
        );
    }

    /// The gain table takes its gain at the brightness of the pixel, and over the width.
    #[test]
    fn gain_table_by_brightness_and_place() {
        let l = ((f64::from(GREY) / 255.0 + 0.055) / 1.055).powf(2.4);
        let out = develop(table((1, 1), 2, &[1.0, 5.0])).unwrap();
        near(&out, 3, 3, grey(1.0 + 4.0 * l));
        let out = develop(table((1, 2), 1, &[1.0, 3.0])).unwrap();
        near(&out, 0, 3, grey(1.0 + 2.0 * 0.5 / 32.0));
        near(&out, 31, 3, grey(1.0 + 2.0 * 31.5 / 32.0));
    }

    /// A gain of 0 gives black and the largest gain gives white. A gain that is not a number, not finite, negative or
    /// above the limit is an error.
    #[test]
    fn odd_gains_have_a_defined_result() {
        for (gain, want) in [(0.0, 0), (super::MAX_GAIN, 255)] {
            near(&develop(map((1, 1), &[gain])).unwrap(), 1, 1, want);
            near(&develop(table((1, 1), 1, &[gain])).unwrap(), 1, 1, want);
        }
        for gain in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0, f32::MAX] {
            assert!(develop(map((1, 1), &[gain])).is_err(), "{gain}");
            assert!(develop(table((1, 1), 1, &[gain])).is_err(), "{gain}");
        }
    }

    /// Counts, sizes and spacings that do not agree with the bytes are errors, with no panic and no large allocation.
    #[test]
    fn odd_tables_are_refused() {
        let good = gain_map(32, 32, (2, 2), &[1.0, 2.0, 3.0, 4.0]);
        assert!(develop(vec![Tag(0xc741, 7, good.clone())]).is_ok());
        let max = u32::MAX.to_be_bytes().to_vec();
        let nan = f64::NAN.to_be_bytes().to_vec();
        // The parameters of the opcode start at byte 20.
        let changes = [
            (0, max.clone()),                 // The count of the opcodes.
            (16, max.clone()),                // The length of the parameters.
            (20 + 24, vec![0; 4]),            // The row pitch.
            (20 + 32, max.clone()),           // The points down.
            (20 + 32, vec![0; 8]),            // No points.
            (20 + 72, max.clone()),           // The planes of the map.
            (20 + 72, vec![0; 4]),            // No plane.
            (20 + 40, nan.clone()),           // The spacing.
            (20 + 40, vec![0; 8]),            // The spacing 0.
            (20 + 56, nan),                   // The origin.
            (4, 200u32.to_be_bytes().into()), // An unknown opcode that is not optional.
        ];
        for (at, bytes) in changes {
            let mut b = good.clone();
            b[at..at + bytes.len()].copy_from_slice(&bytes);
            assert!(develop(vec![Tag(0xc741, 7, b)]).is_err(), "byte {at}");
        }
        for len in 0..good.len() {
            let cut = Tag(0xc741, 7, good[..len].to_vec());
            assert!(develop(vec![cut]).is_err(), "{len} bytes");
        }
        // An area outside the picture, and a plane above the colours, change nothing outside the picture.
        for (at, v) in [
            (20, 40),
            (20 + 8, u32::MAX),
            (20 + 16, u32::MAX),
            (20 + 20, u32::MAX),
        ] {
            let mut b = good.clone();
            b[at..at + 4].copy_from_slice(&u32::to_be_bytes(v));
            assert!(develop(vec![Tag(0xc741, 7, b)]).is_ok(), "byte {at}");
        }
        // An unknown opcode with the flag for optional is skipped.
        let mut b = good.clone();
        b[4..8].copy_from_slice(&200u32.to_be_bytes());
        b[12..16].copy_from_slice(&1u32.to_be_bytes());
        near(&develop(vec![Tag(0xc741, 7, b)]).unwrap(), 31, 31, GREY);

        let good = gain_table((2, 2), 2, &[1.0; 8]);
        assert!(develop(vec![Tag(0xcd2d, 7, good.clone())]).is_ok());
        let nan = f32::NAN.to_le_bytes();
        for (at, bytes) in [
            (0, [0xff; 4]),
            (0, [0; 4]),
            (40, [0xff; 4]),
            (40, [0; 4]),
            (44, nan),
        ] {
            let mut b = good.clone();
            b[at..at + 4].copy_from_slice(&bytes);
            assert!(develop(vec![Tag(0xcd2d, 7, b)]).is_err(), "byte {at}");
        }
        for len in [0, 10, 64, good.len() - 1] {
            let cut = Tag(0xcd2d, 7, good[..len].to_vec());
            assert!(develop(vec![cut]).is_err(), "{len} bytes");
        }
    }

    /// A profile, a level or an exposure that is not sane is an error. A ForwardMatrix gives the same grey as the
    /// ColorMatrix.
    #[test]
    fn odd_colour_tags_are_refused() {
        // Linear sRGB to XYZ (D50).
        let forward = [
            0.4361, 0.3851, 0.1431, 0.2225, 0.7169, 0.0606, 0.0139, 0.0971, 0.7141,
        ];
        near(
            &develop(vec![rational(0xc714, &forward)]).unwrap(),
            2,
            2,
            GREY,
        );
        let zero_den = Tag(0xc628, 10, [[1u8, 0, 0, 0, 0, 0, 0, 0]; 3].concat());
        for tag in [
            rational(0xc621, &[1.0; 8]),
            rational(0xc621, &[0.0; 9]),
            rational(0xc623, &[0.0; 9]),
            rational(0xc628, &[0.0, 1.0, 1.0]),
            rational(0xc628, &[1.0]),
            zero_den,
            rational(0xc62a, &[100.0]),
            long(0xc61d, &[0]),
            long(0xc61a, &[65535; 3]),
            long(0xc61a, &[0; 193]),
        ] {
            let what = format!("{tag:?}");
            assert!(develop(vec![tag]).is_err(), "{what}");
        }
    }
}
