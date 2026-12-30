//! The tone curve that gives the developed raw data the brightness of the embedded preview (REQ-MED-014).
//!
//! The developed photo has only the sRGB curve. A camera adds a tone curve of its own, so its preview is often
//! brighter. [`Look::curve`] finds this curve from the brightness distribution of the two pictures: the same part of the
//! pixels is darker than a value before the curve and after it.
//!
//! The preview is hostile. It changes only the curve, and the curve has fixed bounds for each input.

use image::RgbImage;

/// The points of a [`Look`] on each side: about 1,000 for each of the [`PARTS`], at a small part of the decode time.
const SIDE: usize = 192;
/// The points of a block on each side, for the comparison of two pictures.
const BLOCK: usize = 8;
/// The most pixels of a preview that gives a curve: the limit of the viewer. The decode of a larger one can need more
/// memory or time than the helper has, and the photo must open without it.
pub const MAX_PREVIEW: u64 = 50_000_000;
/// The smallest long side of a preview: the one of an EXIF thumbnail (160 x 120).
const MIN_PREVIEW: u32 = 160;
/// The largest difference of the aspect ratios. A preview with black bars has another ratio.
const MAX_ASPECT: f64 = 0.03;
/// The smallest correlation of two pictures that show the same scene.
const MIN_SAME: f64 = 0.9;
/// The parts of the distribution that the curve matches.
const PARTS: usize = 32;
/// The steps of the curve.
const STEPS: usize = 1024;
/// The largest factor of an encoded value, up and down.
const MAX_GAIN: f32 = 3.0;
/// The largest slope of the curve: noise and the steps between two values grow at most by this factor.
const MAX_SLOPE: f32 = 4.0;

/// The brightness of a picture at [`SIDE`] x [`SIDE`] points: the encoded luminance, 0 to 1.
pub struct Look {
    size: (u32, u32),
    points: Vec<f32>,
}

/// The place of each point on a side of `len` pixels.
fn places(len: u32) -> impl Iterator<Item = usize> {
    (0..SIDE).map(move |i| (2 * i + 1) * len as usize / (2 * SIDE))
}

/// Adds the points of a row of `width` pixels to `points`. `at` gives a pixel in encoded values.
pub(crate) fn row(points: &mut Vec<f32>, width: u32, at: impl Fn(usize) -> [f32; 3]) {
    points.extend(places(width).map(|x| {
        let [r, g, b] = at(x).map(|v| v.clamp(0.0, 1.0));
        0.2126 * r + 0.7152 * g + 0.0722 * b
    }));
}

impl Look {
    /// `add` adds the points of the row that it gets, with [`row`]. A picture with fewer than [`SIDE`] rows repeats the
    /// points of a row, and `add` runs one time for it.
    pub(crate) fn new(size: (u32, u32), mut add: impl FnMut(&mut Vec<f32>, usize)) -> Self {
        let mut points = Vec::with_capacity(SIDE * SIDE);
        let mut last = None;
        for y in places(size.1) {
            match last == Some(y) {
                true => points.extend_from_within(points.len() - SIDE..),
                false => add(&mut points, y),
            }
            last = Some(y);
        }
        Self { size, points }
    }

    /// The brightness of an embedded preview. `None` when it is too small.
    pub fn of_preview(img: &RgbImage) -> Option<Self> {
        let (w, h) = img.dimensions();
        (w.max(h) >= MIN_PREVIEW).then(|| {
            Self::new((w, h), |points, y| {
                row(points, w, |x| {
                    let p = img.get_pixel(x as u32, y as u32).0;
                    p.map(|v| f32::from(v) / 255.0)
                })
            })
        })
    }

    /// A picture of `size` has the shape of this one.
    pub(crate) fn fits(&self, size: (u32, u32)) -> bool {
        let aspect = |s: (u32, u32)| f64::from(s.0) / f64::from(s.1);
        (aspect(self.size) / aspect(size) - 1.0).abs() <= MAX_ASPECT
    }

    /// The two pictures have the same shape and show the same scene. A flat picture shows no scene.
    fn same(&self, other: &Self) -> bool {
        if !self.fits(other.size) {
            return false;
        }
        let blocks = |l: &Self| {
            let n = SIDE / BLOCK;
            let mut v = vec![0f64; n * n];
            for (i, p) in l.points.iter().enumerate() {
                v[i / SIDE / BLOCK * n + i % SIDE / BLOCK] += f64::from(*p);
            }
            let mean = v.iter().sum::<f64>() / v.len() as f64;
            v.iter_mut().for_each(|v| *v -= mean);
            v
        };
        let (a, b) = (blocks(self), blocks(other));
        let dot = |a: &[f64], b: &[f64]| a.iter().zip(b).map(|(a, b)| a * b).sum::<f64>();
        // The result is not a number for a flat picture and for a point that is not a number: not above the limit.
        dot(&a, &b) / (dot(&a, &a) * dot(&b, &b)).sqrt() > MIN_SAME
    }

    /// The curve that gives this developed photo the brightness of `preview`. `None` when they are not the same picture.
    pub(crate) fn curve(&self, preview: &Self) -> Option<Curve> {
        self.same(preview)
            .then(|| Curve::fit(self.points.clone(), preview.points.clone()))
    }
}

/// A tone curve over encoded values from 0 to 1. It never goes down, and it keeps black and white.
pub(crate) struct Curve(Vec<f32>);

impl Curve {
    fn fit(mut from: Vec<f32>, mut to: Vec<f32>) -> Self {
        from.sort_unstable_by(f32::total_cmp);
        to.sort_unstable_by(f32::total_cmp);
        // The mean of each part of the distribution, between black and white.
        let part = from.len() / PARTS;
        let mean = |v: &[f32]| v.iter().sum::<f32>() / v.len() as f32;
        let knots = from.chunks(part).map(mean).zip(to.chunks(part).map(mean));
        let knots: Vec<_> = [(0.0, 0.0)]
            .into_iter()
            .chain(knots)
            .chain([(1.0, 1.0)])
            .collect();
        let x = |i: usize| i as f32 / STEPS as f32;
        let mut k = 0;
        let mut v: Vec<f32> = (0..=STEPS)
            .map(|i| {
                while k + 2 < knots.len() && knots[k + 1].0 <= x(i) {
                    k += 1;
                }
                let ((x0, y0), (x1, y1)) = (knots[k], knots[k + 1]);
                let f = if x1 > x0 {
                    (x(i) - x0) / (x1 - x0)
                } else {
                    1.0
                };
                y0 + (y1 - y0) * f.clamp(0.0, 1.0)
            })
            .collect();
        // The mean of the neighbours takes the corners out of the curve.
        let r = STEPS / PARTS;
        v = (0..=STEPS)
            .map(|i| {
                let r = r.min(i).min(STEPS - i);
                mean(&v[i - r..=i + r])
            })
            .collect();
        for (i, v) in v.iter_mut().enumerate() {
            *v = v.clamp(x(i) / MAX_GAIN, (x(i) * MAX_GAIN).min(1.0));
        }
        let step = MAX_SLOPE / STEPS as f32;
        for i in 1..=STEPS {
            v[i] = v[i].clamp(v[i - 1], v[i - 1] + step);
        }
        v[STEPS] = 1.0;
        for i in (0..STEPS).rev() {
            v[i] = v[i].max(v[i + 1] - step);
        }
        Self(v)
    }

    pub fn at(&self, v: f32) -> f32 {
        let at = v.clamp(0.0, 1.0) * STEPS as f32;
        let i = (at as usize).min(STEPS - 1);
        self.0[i] + (self.0[i + 1] - self.0[i]) * (at - i as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A grey picture of `f` over the place on each side, 0 to 1.
    fn look(size: (u32, u32), f: impl Fn(f32, f32) -> f32) -> Look {
        let img = RgbImage::from_fn(size.0, size.1, |x, y| {
            let v = f(x as f32 / size.0 as f32, y as f32 / size.1 as f32);
            image::Rgb([(v * 255.0).round() as u8; 3])
        });
        Look::of_preview(&img).unwrap()
    }

    fn scene(x: f32, y: f32) -> f32 {
        (x + y * y) / 2.0
    }

    /// The curve of a camera, brighter and darker, is found again from two pictures of another size.
    #[test]
    fn a_known_curve_is_found() {
        for power in [0.6, 0.8, 1.0, 1.5] {
            let curve = |v: f32| v.powf(power);
            let raw = look((1200, 800), scene);
            let c = raw.curve(&look((600, 400), |x, y| curve(scene(x, y))));
            let c = c.unwrap();
            for i in 10..=100 {
                let v = i as f32 / 100.0;
                let d = (c.at(v) - curve(v)).abs();
                assert!(d < 0.025, "{power} at {v}: {d}");
            }
        }
    }

    /// Each pair of distributions gives a curve inside the bounds: it never goes down, keeps black and white, and has a
    /// limit for the gain and the slope.
    #[test]
    fn hostile_distributions_keep_the_bounds() {
        type F = fn(usize) -> f32;
        let n = SIDE * SIDE;
        let all: [F; 8] = [
            |_| 0.0,
            |_| 1.0,
            |_| 0.5,
            |_| 0.004,
            |i| (i % 2) as f32,
            |i| 0.4 + 0.01 * (i % 2) as f32,
            |i| i as f32 / (SIDE * SIDE) as f32,
            |i| if i == 0 { 1.0 } else { 0.0 },
        ];
        for (a, from) in all.iter().enumerate() {
            for (b, to) in all.iter().enumerate() {
                let c = Curve::fit((0..n).map(from).collect(), (0..n).map(to).collect());
                assert_eq!((c.at(0.0), c.at(1.0)), (0.0, 1.0), "{a} {b}");
                assert_eq!((c.at(-1.0), c.at(2.0)), (0.0, 1.0), "{a} {b}");
                for i in 1..=5000 {
                    let (v, before) = (i as f32 / 5000.0, (i - 1) as f32 / 5000.0);
                    let step = c.at(v) - c.at(before);
                    let most = MAX_SLOPE / 5000.0 + 1e-5;
                    assert!((0.0..=most).contains(&step), "{a} {b} at {v}: {step}");
                    assert!(c.at(v) <= v * MAX_GAIN + 1e-5, "{a} {b} at {v}");
                    assert!(c.at(v) >= v / MAX_GAIN - 1e-5, "{a} {b} at {v}");
                }
            }
        }
    }

    /// A picture with few rows gives each row one time, and the points repeat it.
    #[test]
    fn a_low_picture_reads_each_row_one_time() {
        for (height, reads) in [(1, 1), (100, 100), (192, 192), (5000, 192)] {
            let mut rows = vec![];
            let look = Look::new((40, height), |points, y| {
                rows.push(y);
                row(points, 40, |_| [y as f32 / height as f32; 3]);
            });
            assert_eq!(look.points.len(), SIDE * SIDE);
            assert!(look.points.is_sorted(), "{height}");
            assert_eq!(rows.len(), reads, "{height}");
        }
    }

    /// Another scene, the negative, a flat picture and another shape give no curve, and a small preview has no look.
    /// Control: the same scene gives one.
    #[test]
    fn another_picture_gives_no_curve() {
        let raw = look((300, 200), scene);
        assert!(raw.curve(&look((300, 200), scene)).is_some());
        for (what, other) in [
            ("scene", look((300, 200), |x, y| (1.0 - x + y) / 2.0)),
            ("negative", look((300, 200), |x, y| 1.0 - scene(x, y))),
            ("flat", look((300, 200), |_, _| 0.7)),
            ("shape", look((300, 225), scene)),
            ("turned", look((200, 300), scene)),
        ] {
            assert!(raw.curve(&other).is_none(), "{what}");
            assert!(other.curve(&raw).is_none(), "{what}");
        }
        assert!(look((300, 200), |_, _| 0.7).curve(&raw).is_none());
        let mut odd = look((300, 200), scene);
        odd.points[7] = f32::NAN;
        assert!(odd.curve(&raw).is_none());
        assert!(Look::of_preview(&RgbImage::new(159, 100)).is_none());
        assert!(Look::of_preview(&RgbImage::new(0, 0)).is_none());
    }
}
