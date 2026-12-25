//! The viewer (VIEW-020, VIEW-021, VIEW-022, VIEW-023): one item of the grid order at a time, with next and previous
//! and the metadata panel. Plain Rust: [`crate::grid::GridModel`] runs it and gives the results.
//!
//! The open shows the decoded grid thumbnail at once when the grid has it, else it asks the cache for it. The full
//! image comes from the viewer helper outside the pool (AD-7) and replaces the thumbnail. Both are upright and have
//! the same aspect, and the picture fits both to the same box: the swap shows no jump (VIEW-023). Each item change
//! gives a new request number. A result of another request changes nothing.

use vernicia_core::item::Details;

use crate::grid::{Thumb, day_text};

/// The window actions of the viewer (VIEW-020). They are on only while the viewer is open
/// ([`crate::grid::GridModel::viewer_actions_enabled`]), so the arrow keys of the grid keep their work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Next,
    Previous,
    Close,
    ZoomIn,
    ZoomOut,
    /// The image fits the view again.
    ZoomFit,
}

/// Each viewer action: the action name and its keys.
pub const ACTIONS: [(Action, &str, &[&str]); 6] = [
    (Action::Next, "viewer-next", &["Right"]),
    (Action::Previous, "viewer-previous", &["Left"]),
    (Action::Close, "viewer-close", &["Escape"]),
    (
        Action::ZoomIn,
        "viewer-zoom-in",
        &["plus", "equal", "KP_Add"],
    ),
    (
        Action::ZoomOut,
        "viewer-zoom-out",
        &["minus", "KP_Subtract"],
    ),
    (Action::ZoomFit, "viewer-zoom-fit", &["0", "KP_0"]),
];

/// (detailed action name, accelerators) of the viewer actions.
pub fn shortcuts() -> Vec<(String, Vec<String>)> {
    ACTIONS
        .iter()
        .map(|(_, name, keys)| {
            (
                format!("win.{name}"),
                keys.iter().map(|k| (*k).to_owned()).collect(),
            )
        })
        .collect()
}

/// The largest full image of the viewer: 50 megapixels, 200 MiB of RGBA8. The window process holds a full image
/// about three times (the pixels, the texture and the copy of the GPU upload), so 50 megapixels stay inside the 768
/// MiB of PERF-006 with the grid. A larger image shows the thumbnail only.
// ponytail: the zoom tiles of VIEW-031 (`OpenSession`, `Tile`) show such an image later.
pub const FULL_MAX_PIXELS: u64 = 50_000_000;

/// The longest side of a full image of the viewer: 16,384 pixels. A GL texture has at most `GL_MAX_TEXTURE_SIZE`
/// pixels on each side. OpenGL 4.1 sets 16,384 as the lowest value of this limit, and llvmpipe has 16,384. GSK cuts a
/// larger texture into slices, and an image of 1,000,000 x 100 pixels then takes seconds for each frame. A longer side
/// shows the thumbnail only.
pub const MAX_FULL_SIDE: u32 = 16_384;

/// The reason of a full image that the viewer does not decode.
pub const TOO_LARGE: &str = "the image is too large for the viewer, it shows the thumbnail";

/// The upright size of the full image of the viewer: the stored size `w` x `h` with the EXIF orientation `o`. An
/// image with more than [`FULL_MAX_PIXELS`] or a side longer than [`MAX_FULL_SIDE`] gives [`TOO_LARGE`]. An image
/// with no pixels is an error.
pub fn full_size(w: u32, h: u32, o: u8) -> Result<(u32, u32), String> {
    let (w, h) = upright(w, h, o);
    if w == 0 || h == 0 {
        return Err("the image has no pixels".into());
    }
    if u64::from(w) * u64::from(h) > FULL_MAX_PIXELS || w > MAX_FULL_SIDE || h > MAX_FULL_SIDE {
        return Err(TOO_LARGE.into());
    }
    Ok((w, h))
}

/// The factor of one zoom step.
pub const ZOOM_STEP: f64 = 1.25;
/// The largest zoom: one pixel of the image on 8 x 8 pixels of the screen. The zoom never goes below the fit.
pub const MAX_PIXEL_SCALE: f64 = 8.0;

/// The zoom and the pan of the viewer (VIEW-020). The factor is relative to the fit: 1 is the fit. The thumbnail and
/// the full image have the same aspect, so a factor gives the same view of both, and the swap shows no jump
/// (VIEW-023). The center is the point of the image in the middle of the view, as a part of the width and the height.
/// The full image stays one texture: the glue makes the picture larger, in a scrolled view.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Zoom {
    factor: f64,
    center: (f64, f64),
}

impl Default for Zoom {
    fn default() -> Self {
        Self {
            factor: 1.0,
            center: (0.5, 0.5),
        }
    }
}

/// The scale of the fit of `image` into `view`. `None` when a size is 0.
fn fit_scale(view: (f64, f64), image: (u32, u32)) -> Option<f64> {
    let (iw, ih) = (f64::from(image.0), f64::from(image.1));
    let s = (view.0 / iw).min(view.1 / ih);
    (s.is_finite() && s > 0.0).then_some(s)
}

impl Zoom {
    pub fn is_fit(&self) -> bool {
        self.factor <= 1.0
    }

    /// The zoom in percent of the fit.
    pub fn percent(&self) -> u32 {
        (self.factor * 100.0).round() as u32
    }

    /// The size of the picture for the view `view` and the image `image` in pixels. `None` at the fit: the picture
    /// fits itself into the view. A view that grew after the zoom gives at most [`MAX_PIXEL_SCALE`] screen pixels
    /// for each image pixel, or the fit when the fit is larger.
    pub fn size(&self, view: (f64, f64), image: (u32, u32)) -> Option<(f64, f64)> {
        if self.is_fit() {
            return None;
        }
        let fit = fit_scale(view, image)?;
        let s = (fit * self.factor).min(MAX_PIXEL_SCALE.max(fit));
        Some((f64::from(image.0) * s, f64::from(image.1) * s))
    }

    /// Runs a zoom action. `view` and `image` set the largest factor. Returns `true` when the zoom changed.
    pub fn act(&mut self, action: Action, view: (f64, f64), image: Option<(u32, u32)>) -> bool {
        let max = image
            .and_then(|i| fit_scale(view, i))
            .map_or(1.0, |s| (MAX_PIXEL_SCALE / s).max(1.0));
        let old = *self;
        match action {
            Action::ZoomIn => self.factor = (self.factor * ZOOM_STEP).min(max),
            Action::ZoomOut => self.factor = (self.factor / ZOOM_STEP).max(1.0),
            Action::ZoomFit => *self = Self::default(),
            _ => {}
        }
        if self.is_fit() {
            *self = Self::default();
        }
        *self != old
    }

    /// A scroll of `dy` steps with Ctrl: up zooms in, down zooms out. Returns `true` when the zoom changed.
    pub fn scroll(&mut self, dy: f64, view: (f64, f64), image: Option<(u32, u32)>) -> bool {
        match dy {
            d if d < 0.0 => self.act(Action::ZoomIn, view, image),
            d if d > 0.0 => self.act(Action::ZoomOut, view, image),
            _ => false,
        }
    }

    /// True when a drag pans the picture: only a zoomed picture is larger than the view.
    pub fn pans(&self) -> bool {
        !self.is_fit()
    }

    /// The scroll value of one axis (0 is x, 1 is y) for a picture of length `upper` in a view of length `page`: the
    /// center stays in the middle of the view, inside the picture.
    pub fn value(&self, axis: usize, upper: f64, page: f64) -> f64 {
        let c = if axis == 0 {
            self.center.0
        } else {
            self.center.1
        };
        (c * upper - page / 2.0).clamp(0.0, (upper - page).max(0.0))
    }

    /// The view moved on one axis to `value` (a drag, a scroll bar): the center follows. A view that is not shorter
    /// than the picture keeps the middle.
    pub fn moved(&mut self, axis: usize, value: f64, upper: f64, page: f64) {
        let c = if upper > page && upper > 0.0 {
            ((value + page / 2.0) / upper).clamp(0.0, 1.0)
        } else {
            0.5
        };
        if axis == 0 {
            self.center.0 = c;
        } else {
            self.center.1 = c;
        }
    }

    /// The scroll value after a drag of `offset` pixels from the value `start` at the begin of the drag.
    pub fn drag(start: f64, offset: f64, upper: f64, page: f64) -> f64 {
        (start - offset).clamp(0.0, (upper - page).max(0.0))
    }
}

/// What the viewer shows of the item.
#[derive(Debug, Clone, PartialEq)]
pub enum Stage {
    Loading,
    /// The grid thumbnail, until the full image comes.
    Preview,
    Full,
    /// No image, with the reason for the owner.
    Failed(String),
}

#[derive(Debug, Default)]
pub struct Viewer {
    /// The position in the grid order. `None` when the viewer is closed.
    pos: Option<u32>,
    request: u64,
    stage: Option<Stage>,
    details: Option<Details>,
    image: Option<Thumb>,
    /// The number of `image`: 0 for no image, else a number that no other image of the process had.
    image_gen: u64,
    zoom: Zoom,
    /// The reason of a full image that did not come, while the thumbnail shows.
    message: Option<String>,
    /// The viewer of the locked view: no line goes to the log (VLT-023).
    pub(crate) private: bool,
}

/// The last number of [`Viewer::image_generation`] in the process. One counter for each viewer, so that the image of
/// a new library never gets the number of an image of the old library.
static IMAGE_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

impl Viewer {
    pub fn is_open(&self) -> bool {
        self.pos.is_some()
    }

    pub fn pos(&self) -> Option<u32> {
        self.pos
    }

    pub fn zoom(&self) -> &Zoom {
        &self.zoom
    }

    /// Runs a zoom action ([`Zoom::act`]) with the size of the image that shows. Nothing while the viewer is closed.
    pub fn zoom_act(&mut self, action: Action, view: (f64, f64)) -> bool {
        let image = self.image.as_ref().map(|t| (t.width, t.height));
        self.pos.is_some() && self.zoom.act(action, view, image)
    }

    /// A Ctrl+scroll ([`Zoom::scroll`]).
    pub fn zoom_scroll(&mut self, dy: f64, view: (f64, f64)) -> bool {
        let image = self.image.as_ref().map(|t| (t.width, t.height));
        self.pos.is_some() && self.zoom.scroll(dy, view, image)
    }

    pub fn zoom_moved(&mut self, axis: usize, value: f64, upper: f64, page: f64) {
        self.zoom.moved(axis, value, upper, page);
    }

    pub fn image(&self) -> Option<&Thumb> {
        self.image.as_ref()
    }

    /// The number of the image that shows: 0 for no image. A new image gets a new number, a zoom keeps it. Thus the
    /// glue makes a new texture only for a new number.
    pub fn image_generation(&self) -> u64 {
        self.image_gen
    }

    fn set_image(&mut self, image: Option<Thumb>) {
        self.image_gen = match image {
            Some(_) => IMAGE_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
            None => 0,
        };
        self.image = image;
    }

    pub fn details(&self) -> Option<&Details> {
        self.details.as_ref()
    }

    /// Shows the item at `pos` of `len` items. Returns the number of the new request, `None` when `pos` is out of
    /// range.
    pub fn open(&mut self, pos: u32, len: u32) -> Option<u64> {
        if pos >= len {
            return None;
        }
        self.pos = Some(pos);
        self.request += 1;
        self.stage = Some(Stage::Loading);
        self.details = None;
        self.message = None;
        self.set_image(None);
        self.zoom = Zoom::default();
        Some(self.request)
    }

    /// The next (`delta` 1) or previous (`delta` -1) item. `None`, and no change, at the ends.
    pub fn step(&mut self, delta: i64, len: u32) -> Option<u64> {
        let to = i64::from(self.pos?) + delta;
        u32::try_from(to).ok().and_then(|p| self.open(p, len))
    }

    pub fn close(&mut self) {
        self.pos = None;
        self.request += 1;
        self.stage = None;
        self.details = None;
        self.message = None;
        self.set_image(None);
        self.zoom = Zoom::default();
    }

    /// The details of request `request` arrived. `false` for another request.
    pub fn details_done(&mut self, request: u64, details: Option<Details>) -> bool {
        if request != self.request || self.pos.is_none() {
            return false;
        }
        if details.is_none() {
            self.stage = Some(Stage::Failed("the item is not in the library".into()));
        }
        self.details = details;
        true
    }

    /// An image of request `request` arrived: the thumbnail (`full` false) or the full image. A thumbnail after
    /// the full image changes nothing. A failed image keeps the thumbnail that shows. `false` when nothing changed.
    pub fn image_done(&mut self, request: u64, full: bool, result: Result<Thumb, String>) -> bool {
        if request != self.request || self.pos.is_none() || self.stage == Some(Stage::Full) {
            return false;
        }
        if let (Err(why), true, true) = (&result, full, self.private) {
            self.message = Some(why.clone());
        }
        match (result, full) {
            (Ok(t), _) => {
                self.set_image(Some(t));
                self.stage = Some(if full { Stage::Full } else { Stage::Preview });
            }
            (Err(_), _) if self.image.is_some() && self.private => {}
            (Err(why), _) if self.image.is_some() => {
                vernicia_core::log::log(
                    vernicia_core::log::Level::Warn,
                    "viewer",
                    &format!("{} image: {why}", if full { "full" } else { "small" }),
                );
            }
            (Err(why), _) => self.stage = Some(Stage::Failed(why)),
        }
        true
    }

    /// VLT-024: why the locked view shows only the thumbnail.
    pub fn message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    /// The accessible label of the picture: the kind, the file name and what shows.
    pub fn label(&self) -> String {
        let Some(stage) = &self.stage else {
            return String::new();
        };
        let kind = match &self.details {
            Some(d) if d.video => "Video",
            _ => "Photo",
        };
        let name = self
            .details
            .as_ref()
            .and_then(|d| text(&d.name))
            .unwrap_or_default();
        let what = match stage {
            Stage::Loading => "loading".to_owned(),
            Stage::Preview => "preview".to_owned(),
            Stage::Full => "full image".to_owned(),
            Stage::Failed(why) => format!("no image: {why}"),
        };
        let what = if self.zoom.is_fit() {
            what
        } else {
            format!("{what}, zoom {} %", self.zoom.percent())
        };
        if name.is_empty() {
            format!("{kind}, {what}")
        } else {
            format!("{kind}, {name}, {what}")
        }
    }

    /// The lines of the metadata panel (VIEW-022): file name, capture date, camera, exposure data, size, position
    /// and versions. A value that the item does not have, and a text that fails [`text`], shows as "Unknown".
    pub fn panel(&self) -> Vec<(&'static str, String)> {
        let Some(d) = &self.details else {
            return Vec::new();
        };
        let unknown = || "Unknown".to_owned();
        let date = match d.capture_ts {
            Some(ts) if d.date_known => date_time(ts),
            Some(ts) => format!("{} (file time, no capture date)", date_time(ts)),
            None => unknown(),
        };
        let mut exposure = Vec::new();
        if let Some(t) = d.exposure_time.filter(|t| *t > 0.0) {
            exposure.push(if t < 1.0 {
                format!("1/{:.0} s", 1.0 / t)
            } else {
                format!("{t} s")
            });
        }
        if let Some(f) = d.f_number {
            exposure.push(format!("f/{f:.1}"));
        }
        if let Some(i) = d.iso {
            exposure.push(format!("ISO {i}"));
        }
        if let Some(l) = d.focal_length {
            exposure.push(format!("{l:.0} mm"));
        }
        let mut size = match (d.width, d.height) {
            (Some(w), Some(h)) => format!("{w} × {h} pixels"),
            _ => String::new(),
        };
        if let Some(b) = d.bytes {
            if !size.is_empty() {
                size += ", ";
            }
            size += &format!("{:.1} MB", b as f64 / 1e6);
        }
        let versions = d
            .versions
            .iter()
            .map(|v| {
                let what = if v.seq == 0 { "original" } else { "edit" };
                format!("{} ({what})", text(&v.name).unwrap_or_else(unknown))
            })
            .collect::<Vec<_>>()
            .join(", ");
        vec![
            (
                "File",
                text(&d.name)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(unknown),
            ),
            ("Date", date),
            (
                "Camera",
                d.camera.as_deref().and_then(text).unwrap_or_else(unknown),
            ),
            (
                "Lens",
                d.lens.as_deref().and_then(text).unwrap_or_else(unknown),
            ),
            (
                "Exposure",
                Some(exposure.join(", "))
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(unknown),
            ),
            (
                "Size",
                Some(size).filter(|s| !s.is_empty()).unwrap_or_else(unknown),
            ),
            (
                "Position",
                d.position
                    .map(|(lat, lon)| format!("{lat:.5}, {lon:.5}"))
                    .unwrap_or_else(unknown),
            ),
            (
                "Versions",
                Some(versions)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(unknown),
            ),
        ]
    }
}

/// The date and the time of `ts` (the wall-clock time of the camera, stored as seconds).
fn date_time(ts: i64) -> String {
    let s = ts.rem_euclid(86_400);
    format!(
        "{} {:02}:{:02}:{:02}",
        day_text(ts.div_euclid(86_400)),
        s / 3600,
        s / 60 % 60,
        s % 60
    )
}

/// A text from the database for the screen (B7): at most 256 characters, with the text rule of the reply check
/// (`vernicia_core::item::screen_text`). `None` when the text fails the rule.
pub fn text(s: &str) -> Option<String> {
    vernicia_core::item::screen_text(s, 256)
}

/// The upright pixel size of an image with the stored size `w` x `h` and the EXIF orientation `o`.
pub fn upright(w: u32, h: u32, o: u8) -> (u32, u32) {
    if (5..=8).contains(&o) { (h, w) } else { (w, h) }
}

/// The cap of the preload budget (VIEW-013): 4 GiB of system memory, or 8 GiB with the setting *Use more memory*
/// (SET-006).
pub fn preload_cap(use_more_memory: bool) -> u64 {
    if use_more_memory { 8 << 30 } else { 4 << 30 }
}

/// The longest side of a preloaded image (VIEW-013), also on a 5K monitor.
pub const PRELOAD_EDGE: u32 = 3840;

/// The preload budget of VIEW-013 in bytes: one RGBA image of `image` pixels (the screen size of the image, with at
/// most [`PRELOAD_EDGE`] on the long side) for each of `cells` visible cells, at most [`preload_cap`].
// ponytail: no preload reads this budget yet, only its test. The preload of VIEW-013 calls it when it lands.
pub fn preload_budget(cells: usize, image: (u32, u32), use_more_memory: bool) -> u64 {
    let (w, h) = image;
    let long = w.max(h).max(1);
    let scale = f64::from(PRELOAD_EDGE.min(long)) / f64::from(long);
    let px = (f64::from(w) * scale).round() as u64 * (f64::from(h) * scale).round() as u64;
    (cells as u64)
        .saturating_mul(px * 4)
        .min(preload_cap(use_more_memory))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gio::glib;
    use vernicia_core::item::Version;

    fn thumb(w: u32) -> Thumb {
        Thumb {
            width: w,
            height: 1,
            pixels: glib::Bytes::from_owned(vec![0u8; w as usize * 4]),
        }
    }

    fn details() -> Details {
        Details {
            id: 1,
            name: "IMG_1.jpg".into(),
            capture_ts: Some(19_860 * 86_400 + 3600 + 62),
            date_known: true,
            camera: Some("Samsung SM-S918B".into()),
            exposure_time: Some(1.0 / 250.0),
            f_number: Some(1.8),
            iso: Some(100),
            focal_length: Some(6.3),
            width: Some(4000),
            height: Some(3000),
            bytes: Some(2_500_000),
            position: Some((25.0339, 121.5645)),
            versions: vec![
                Version {
                    seq: 0,
                    name: "IMG_1.jpg".into(),
                },
                Version {
                    seq: 1,
                    name: "IMG_1_edit.jpg".into(),
                },
            ],
            ..Details::default()
        }
    }

    /// VIEW-020: next and previous stop at the ends, and close ends the viewer. Each change is a new request.
    #[test]
    fn next_previous_and_close() {
        let mut v = Viewer::default();
        assert_eq!(v.open(3, 3), None);
        let r1 = v.open(1, 3).unwrap();
        let r2 = v.step(1, 3).unwrap();
        assert!(r2 > r1);
        assert_eq!(v.pos(), Some(2));
        assert_eq!(v.step(1, 3), None, "the last item");
        assert_eq!(v.pos(), Some(2));
        v.step(-1, 3);
        v.step(-1, 3);
        assert_eq!(v.step(-1, 3), None, "the first item");
        assert_eq!(v.pos(), Some(0));
        v.close();
        assert!(!v.is_open());
        assert_eq!(v.step(1, 3), None);
    }

    /// VLT-024: the locked view shows the reason in place of the full image, in each order of the results. Control: the
    /// normal viewer keeps only the thumbnail.
    #[test]
    fn a_full_image_that_fails_has_a_message_in_the_locked_view() {
        let t = || Thumb::new(1, 1, vec![0; 4]);
        for thumb_first in [true, false] {
            let mut v = Viewer {
                private: true,
                ..Viewer::default()
            };
            let r = v.open(0, 2).unwrap();
            if thumb_first {
                v.image_done(r, false, Ok(t()));
            }
            v.image_done(r, true, Err("too large".into()));
            if !thumb_first {
                v.image_done(r, false, Ok(t()));
            }
            assert_eq!(v.message(), Some("too large"));
            assert!(v.image().is_some());
            v.step(1, 2);
            assert_eq!(v.message(), None);
        }
        // Control: the library has no message.
        let mut v = Viewer::default();
        let r = v.open(0, 1).unwrap();
        v.image_done(r, false, Ok(t()));
        v.image_done(r, true, Err("too large".into()));
        assert_eq!(v.message(), None);
    }

    /// VIEW-021 and VIEW-023: the thumbnail shows first, the full image replaces it. A thumbnail after the full
    /// image, and a result of an older request, change nothing. A failed full image keeps the thumbnail.
    #[test]
    fn the_full_image_replaces_the_thumbnail() {
        let mut v = Viewer::default();
        let old = v.open(0, 2).unwrap();
        let r = v.step(1, 2).unwrap();
        assert!(!v.image_done(old, true, Ok(thumb(9))), "an old request");
        assert!(v.details_done(r, Some(details())));
        assert_eq!(v.label(), "Photo, IMG_1.jpg, loading");
        assert!(v.image_done(r, false, Ok(thumb(2))));
        assert_eq!(v.label(), "Photo, IMG_1.jpg, preview");
        assert!(v.image_done(r, true, Ok(thumb(8))));
        assert_eq!(v.label(), "Photo, IMG_1.jpg, full image");
        assert!(!v.image_done(r, false, Ok(thumb(2))), "a late thumbnail");
        assert_eq!(v.image().unwrap().width, 8);
        let r = v.step(-1, 2).unwrap();
        v.image_done(r, false, Ok(thumb(2)));
        v.image_done(r, true, Err("too large".into()));
        assert_eq!(v.image().unwrap().width, 2, "the thumbnail stays");
        let r = v.step(1, 2).unwrap();
        v.image_done(r, true, Err("bad file".into()));
        assert_eq!(v.label(), "Photo, no image: bad file");
        let r = v.step(-1, 2).unwrap();
        v.details_done(r, None);
        assert!(
            v.label()
                .ends_with("no image: the item is not in the library")
        );
    }

    /// VIEW-022: the panel has each value of the fixture. A missing value shows as "Unknown".
    #[test]
    fn the_panel_has_the_values() {
        let mut v = Viewer::default();
        assert!(v.panel().is_empty());
        let r = v.open(0, 1).unwrap();
        v.details_done(r, Some(details()));
        let p = v.panel();
        let get = |k: &str| p.iter().find(|l| l.0 == k).unwrap().1.clone();
        assert_eq!(get("File"), "IMG_1.jpg");
        assert_eq!(get("Date"), "2024-05-17 01:01:02");
        assert_eq!(get("Camera"), "Samsung SM-S918B");
        assert_eq!(get("Lens"), "Unknown");
        assert_eq!(get("Exposure"), "1/250 s, f/1.8, ISO 100, 6 mm");
        assert_eq!(get("Size"), "4000 × 3000 pixels, 2.5 MB");
        assert_eq!(get("Position"), "25.03390, 121.56450");
        assert_eq!(
            get("Versions"),
            "IMG_1.jpg (original), IMG_1_edit.jpg (edit)"
        );
        let r = v.open(0, 1).unwrap();
        v.details_done(
            r,
            Some(Details {
                date_known: false,
                capture_ts: Some(0),
                ..Details::default()
            }),
        );
        let p = v.panel();
        assert!(
            p.iter()
                .find(|l| l.0 == "Date")
                .unwrap()
                .1
                .ends_with("no capture date)")
        );
        assert_eq!(p.iter().filter(|l| l.1 == "Unknown").count(), 7);
        // A capture time outside the range of the probe check (`item::details` gives `None`).
        let r = v.open(0, 1).unwrap();
        v.details_done(r, Some(Details::default()));
        assert_eq!(v.panel().iter().filter(|l| l.1 == "Unknown").count(), 8);
    }

    /// B7: a text of the database shows at most 256 characters. Each control, format, bidirectional, blank and
    /// private use character becomes U+FFFD. A run of more than 8 combining marks gives no text: the panel shows
    /// "Unknown". Control: a plain name and a run of 8 marks pass.
    #[test]
    fn database_texts_are_cleaned() {
        assert_eq!(text("a\u{202E}b\nc").unwrap(), "a\u{FFFD}b\u{FFFD}c");
        assert_eq!(text("a\u{E000}b\u{3164}").unwrap(), "a\u{FFFD}b\u{FFFD}");
        assert_eq!(text(&"x".repeat(1000)).unwrap().chars().count(), 256);
        let marks = |n| format!("a{}", "\u{301}".repeat(n));
        assert_eq!(text(&marks(9)), None);
        assert_eq!(text(&marks(8)), Some(marks(8)), "control");
        assert_eq!(text("IMG_1.jpg").unwrap(), "IMG_1.jpg", "control");
        let mut v = Viewer::default();
        let r = v.open(0, 1).unwrap();
        v.details_done(
            r,
            Some(Details {
                name: marks(20),
                camera: Some("Cam\u{E000}".into()),
                ..details()
            }),
        );
        let p = v.panel();
        let get = |k: &str| p.iter().find(|l| l.0 == k).unwrap().1.clone();
        assert_eq!(get("File"), "Unknown");
        assert_eq!(get("Camera"), "Cam\u{FFFD}");
    }

    /// The viewer decodes at most 50 megapixels and at most 16,384 pixels on each side, after the turn.
    /// Control: the largest sizes inside the limits pass.
    #[test]
    fn full_sizes_have_limits() {
        assert_eq!(full_size(1_000_000, 100, 1), Err(TOO_LARGE.into()));
        assert_eq!(full_size(16_385, 100, 1), Err(TOO_LARGE.into()));
        assert_eq!(full_size(100, 16_385, 6), Err(TOO_LARGE.into()));
        assert_eq!(full_size(10_000, 5_001, 1), Err(TOO_LARGE.into()));
        assert!(full_size(0, 0, 1).is_err() && full_size(0, 7, 6).is_err());
        assert_eq!(full_size(16_384, 3_051, 1), Ok((16_384, 3_051)));
        assert_eq!(full_size(10_000, 5_000, 1), Ok((10_000, 5_000)));
        assert_eq!(full_size(3_000, 4_000, 8), Ok((4_000, 3_000)));
    }

    /// VIEW-020: the zoom goes in steps of 1.25 from the fit to 8 screen pixels for each image pixel, and never below
    /// the fit. 0 goes back to the fit. A new item starts at the fit. The label names the zoom. Control: the fit gives
    /// no size, so the picture fits itself.
    #[test]
    fn the_zoom_has_limits_and_resets() {
        let view = (1000.0, 500.0);
        let mut v = Viewer::default();
        assert!(!v.zoom_act(Action::ZoomIn, view), "a closed viewer");
        let r = v.open(0, 2).unwrap();
        v.details_done(r, Some(details()));
        // 2000 x 1000 pixels: the fit scale is 0.5, so the largest factor is 16.
        v.image_done(r, true, Ok(thumb2(2000, 1000)));
        assert!(!v.zoom_act(Action::ZoomOut, view), "no zoom below the fit");
        assert_eq!(v.zoom().size(view, (2000, 1000)), None);
        assert!(v.zoom_act(Action::ZoomIn, view));
        assert_eq!(v.zoom().percent(), 125);
        assert_eq!(v.zoom().size(view, (2000, 1000)), Some((1250.0, 625.0)));
        assert!(
            v.label().ends_with("full image, zoom 125 %"),
            "{}",
            v.label()
        );
        assert!(v.zoom().pans());
        for _ in 0..40 {
            v.zoom_act(Action::ZoomIn, view);
        }
        assert_eq!(v.zoom().percent(), 1600, "8 screen pixels for each pixel");
        assert!(!v.zoom_act(Action::ZoomIn, view));
        assert!(v.zoom_scroll(1.0, view), "Ctrl+scroll down");
        assert_eq!(v.zoom().percent(), 1280);
        assert!(v.zoom_act(Action::ZoomFit, view));
        assert!(v.zoom().is_fit() && !v.zoom().pans());
        assert!(v.label().ends_with("full image"));
        v.zoom_act(Action::ZoomIn, view);
        v.step(1, 2);
        assert!(v.zoom().is_fit(), "a new item starts at the fit");
        // A small image: the fit already shows more than 8 screen pixels for each pixel.
        let r = v.step(-1, 2).unwrap();
        v.image_done(r, true, Ok(thumb2(10, 5)));
        assert!(!v.zoom_act(Action::ZoomIn, view));
    }

    /// The largest zoom of a small view stays at 8 screen pixels for each image pixel when the view grows: the size
    /// takes the scale of the current view. A view that grows past 8 screen pixels gives the fit size. Control: the
    /// small view keeps its size.
    #[test]
    fn a_larger_view_keeps_the_zoom_limit() {
        let image = (1000, 1000);
        let mut z = Zoom::default();
        // The fit scale of the small view is 0.1, so the largest factor is 80.
        while z.act(Action::ZoomIn, (100.0, 100.0), Some(image)) {}
        assert_eq!(z.size((100.0, 100.0), image), Some((8000.0, 8000.0)));
        assert_eq!(z.size((1000.0, 1000.0), image), Some((8000.0, 8000.0)));
        assert_eq!(
            z.size((10_000.0, 10_000.0), image),
            Some((10_000.0, 10_000.0))
        );
    }

    /// The pan keeps the zoom center in the middle of the view, inside the picture. A drag moves the view against the
    /// pointer, inside the picture.
    #[test]
    fn the_pan_keeps_the_center() {
        let mut z = Zoom::default();
        assert_eq!(z.value(0, 2000.0, 1000.0), 500.0);
        z.moved(0, 0.0, 2000.0, 1000.0);
        assert_eq!(z.value(0, 2000.0, 1000.0), 0.0);
        assert_eq!(
            z.value(0, 4000.0, 1000.0),
            500.0,
            "the center stays at a quarter"
        );
        z.moved(1, 0.0, 500.0, 1000.0);
        assert_eq!(
            z.value(1, 500.0, 1000.0),
            0.0,
            "a picture shorter than the view"
        );
        assert_eq!(Zoom::drag(500.0, 100.0, 2000.0, 1000.0), 400.0);
        assert_eq!(Zoom::drag(500.0, -900.0, 2000.0, 1000.0), 1000.0);
        assert_eq!(Zoom::drag(500.0, 900.0, 2000.0, 1000.0), 0.0);
    }

    fn thumb2(w: u32, h: u32) -> Thumb {
        Thumb::new(w, h, vec![0; (w * h * 4) as usize])
    }

    #[test]
    fn upright_sizes() {
        assert_eq!(upright(4, 3, 1), (4, 3));
        assert_eq!(upright(4, 3, 6), (3, 4));
        assert_eq!(upright(4, 3, 3), (4, 3));
    }

    /// UT-SET-006: the cap is 4 GiB, and 8 GiB with *Use more memory*. 150 cells at 3840 x 2880 need about
    /// 6.2 GiB (ARCHITECTURE.md, section 3.4): the switch off gives the 4 GiB cap, on gives more than 4 GiB and at
    /// most 8 GiB. Control: 70 cells at 2560 x 1920 stay below each cap, about 1.3 GiB with both values. A larger
    /// image is scaled to the edge.
    #[test]
    fn the_preload_budget_follows_use_more_memory() {
        const GIB: u64 = 1 << 30;
        assert_eq!(preload_cap(false), 4 * GIB);
        assert_eq!(preload_cap(true), 8 * GIB);
        let many = (150, (3840, 2880));
        assert_eq!(preload_budget(many.0, many.1, false), 4 * GIB);
        let on = preload_budget(many.0, many.1, true);
        assert!(on > 4 * GIB && on <= 8 * GIB, "{on}");
        assert_eq!(on, 150 * 3840 * 2880 * 4);
        let few = preload_budget(70, (2560, 1920), false);
        assert_eq!(few, 70 * 2560 * 1920 * 4);
        assert_eq!(few, preload_budget(70, (2560, 1920), true));
        assert_eq!(preload_budget(1, (5120, 3840), false), 3840 * 2880 * 4);
        assert_eq!(preload_budget(10_000, (5120, 3840), true), 8 * GIB);
    }
}
