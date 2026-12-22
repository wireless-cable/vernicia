//! The perceptual hash of LIB-015: a 64-bit DCT hash of a 32 x 32 grey image.

use image::DynamicImage;
use image::imageops::FilterType;

const N: usize = 32;
const K: usize = 8;

/// Scales `img` to 32 x 32 grey, takes the 8 x 8 lowest frequencies of its DCT-II, and sets one bit for each
/// coefficient above the median of the 63 coefficients without the DC term. Bit `8 * v + u` is the coefficient of
/// row frequency `v` and column frequency `u`. Bit 0 (the DC term) is always 0. This is version 1 of
/// `PHASH_VERSION` in `vernicia-proto`.
pub fn phash(img: &DynamicImage) -> u64 {
    let grey = img
        .resize_exact(N as u32, N as u32, FilterType::Triangle)
        .to_luma32f();
    let c: Vec<[f32; N]> = (0..K)
        .map(|u| {
            std::array::from_fn(|x| {
                (std::f32::consts::PI * (2 * x + 1) as f32 * u as f32 / (2 * N) as f32).cos()
            })
        })
        .collect();
    // The 1-D DCT of each row, then of each of the K columns.
    let rows: Vec<[f32; K]> = grey
        .rows()
        .map(|row| {
            let p: Vec<f32> = row.map(|l| l.0[0]).collect();
            std::array::from_fn(|u| (0..N).map(|x| p[x] * c[u][x]).sum())
        })
        .collect();
    let mut coef = [0f32; K * K];
    for v in 0..K {
        for u in 0..K {
            coef[K * v + u] = (0..N).map(|y| rows[y][u] * c[v][y]).sum();
        }
    }
    // The DC term is the mean brightness and much larger than the others: it stays out of the median.
    let mut ac = coef[1..].to_vec();
    ac.sort_by(f32::total_cmp);
    let median = ac[ac.len() / 2];
    coef.iter()
        .enumerate()
        .skip(1)
        .filter(|(_, v)| **v > median)
        .fold(0, |h, (i, _)| h | 1 << i)
}

/// The Hamming distance between two hashes, 0 to 64.
pub fn distance(a: u64, b: u64) -> u32 {
    (a ^ b).count_ones()
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;
    use image::codecs::jpeg::JpegEncoder;
    use vernicia_testkit::fixtures::scene;

    fn jpeg_again(img: &DynamicImage, quality: u8) -> DynamicImage {
        let mut out = Vec::new();
        JpegEncoder::new_with_quality(&mut out, quality)
            .encode_image(&img.to_rgb8())
            .unwrap();
        image::load_from_memory_with_format(&out, ImageFormat::Jpeg).unwrap()
    }

    /// Bit 0 is the DC term and stays 0, also for a bright image.
    #[test]
    fn dc_bit_is_0() {
        let bright = DynamicImage::ImageRgb8(image::RgbImage::from_fn(64, 64, |x, _| {
            image::Rgb([200 + (x % 50) as u8; 3])
        }));
        assert_eq!(phash(&bright) & 1, 0);
        assert_ne!(phash(&bright), 0);
    }

    #[test]
    fn same_image_distance_0() {
        let a = DynamicImage::ImageRgb8(scene(640, 480, 0));
        assert_eq!(distance(phash(&a), phash(&a.clone())), 0);
    }

    /// The distances go to stderr for the threshold spike (`cargo test -- --nocapture`). No threshold is chosen
    /// here: the bounds only show that a copy is near and another scene is far.
    #[test]
    fn copies_near_other_scene_far() {
        let a = DynamicImage::ImageRgb8(scene(640, 480, 0));
        let h = phash(&a);
        let q50 = distance(h, phash(&jpeg_again(&a, 50)));
        let half = distance(h, phash(&a.resize_exact(320, 240, FilterType::Triangle)));
        let other = distance(h, phash(&DynamicImage::ImageRgb8(scene(640, 480, 1))));
        eprintln!("phash distance: JPEG q50 {q50}, resize 50 % {half}, other scene {other}");
        assert!(q50 <= 4, "q50 {q50}");
        assert!(half <= 4, "half {half}");
        assert!(other >= 20, "other {other}");
    }
}
