//! The viewer (VIEW-020, VIEW-021, VIEW-022, VIEW-023): one item of the grid order at a time, with next and previous
//! and the metadata panel. Plain Rust: [`crate::grid::GridModel`] runs it and gives the results.
//!
//! The open shows the decoded grid thumbnail at once when the grid has it, else it asks the cache for it. The full
//! image comes from the viewer helper outside the pool (AD-7) and replaces the thumbnail. Both are upright and have
//! the same aspect, and the picture fits both to the same box: the swap shows no jump (VIEW-023). Each item change
//! gives a new request number. A result of another request changes nothing.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use gio::glib;
use vernicia_core::item::{Details, Part, Pic};

use crate::grid::{Thumb, length_text};

/// The window actions of the viewer (VIEW-020). They are on only while the viewer is open
/// ([`crate::grid::GridModel::viewer_actions_enabled`]), so the arrow keys of the grid keep their work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Next,
    Previous,
    /// The picture with this index in the series or in the versions (VIEW-032). It has no window action.
    FlipTo(usize),
    Close,
    ZoomIn,
    ZoomOut,
    /// The image fits the view again.
    ZoomFit,
}

/// Each viewer action: the action name and its keys.
pub const ACTIONS: [(Action, &str, &[&str]); 6] = [
    (
        Action::Next,
        "viewer-next",
        &["Right", "Page_Down", "KP_Page_Down"],
    ),
    (
        Action::Previous,
        "viewer-previous",
        &["Left", "Page_Up", "KP_Page_Up"],
    ),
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

/// The window action that shows and hides the metadata panel (VIEW-022). Its state is true while the panel shows. It is
/// on together with [`ACTIONS`].
pub const DETAILS: &str = "viewer-details";

/// The window action that shows the viewer on the full screen and brings the window back. It is on together with
/// [`ACTIONS`].
pub const FULLSCREEN: &str = "viewer-fullscreen";
/// Its keys. In the grid, they open the photo with the focus on the full screen.
pub const FULLSCREEN_KEYS: &[&str] = &["F11", "f"];

/// (detailed action name, accelerators) of the viewer actions.
pub fn shortcuts() -> Vec<(String, Vec<String>)> {
    let actions = ACTIONS.iter().map(|(_, name, keys)| (*name, *keys));
    actions
        .chain([(DETAILS, &["F9"][..]), (FULLSCREEN, FULLSCREEN_KEYS)])
        .map(|(name, keys)| {
            (
                format!("win.{name}"),
                keys.iter().map(|k| (*k).to_owned()).collect(),
            )
        })
        .collect()
}

/// The largest full image of the viewer: 50 megapixels, 200 MiB of RGBA8. With the grid, it stays inside
/// the 768 MiB of PERF-006. A larger image shows the thumbnail only.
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

/// The line below a picture that is the embedded preview of a RAW file (MED-013).
pub const PREVIEW_ONLY: &str =
    "Preview only: this is the JPEG copy that the camera put into the file, not its raw data";

/// The full image of a file with the stored size `size` and the EXIF orientation `o`. `decode` gives the image with an
/// upright size. Its last argument asks for the embedded preview of a RAW file in place of the raw data.
///
/// When the raw data gives no image, also after a crash of the helper or when it is above the limits, the second request
/// asks for the preview of the size `preview` (MED-013). A preview that gives no image either gives the reason of the
/// raw data. `stopped` is the flag of the request: a request that nobody waits for gets no second decode.
pub fn full_or_preview(
    size: (u32, u32),
    o: u8,
    preview: Option<(u32, u32)>,
    stopped: &AtomicBool,
    mut decode: impl FnMut(u32, u32, bool) -> Result<Thumb, String>,
) -> Result<Thumb, String> {
    let why = match full_size(size.0, size.1, o).and_then(|(w, h)| decode(w, h, false)) {
        Ok(t) => return Ok(t),
        Err(why) => why,
    };
    if stopped.load(Ordering::Relaxed) {
        return Err(why);
    }
    let preview = preview.and_then(|(w, h)| full_size(w, h, o).ok());
    match preview.map(|(w, h)| decode(w, h, true)) {
        Some(Ok(t)) => Ok(Thumb {
            preview_only: true,
            ..t
        }),
        _ => Err(why),
    }
}

/// The line above the neutral picture of a video, after the name of its file.
pub const NO_PLAYBACK: &str = "This version of vernicia does not play videos.";

/// The factor of one zoom step.
pub const ZOOM_STEP: f64 = 1.25;
/// Two fingers with Ctrl on a touchpad move this many pixels for one zoom step.
pub const PIXELS_EACH_STEP: f64 = 30.0;
/// The largest zoom: one pixel of the image on 8 x 8 pixels of the display.
pub const MAX_PIXEL_SCALE: f64 = 8.0;
/// The smallest zoom: 10 pixels of the image on one pixel of the display, or the fit when the fit is smaller.
pub const MIN_PIXEL_SCALE: f64 = 0.1;
/// The longest side of a photo for the limits of the zoom. The database can have any number, and GTK has no larger widget
/// than 2^31.
const LONGEST: f64 = 65_535.0;

/// The zoom and the pan of the viewer (VIEW-020). The factor is relative to the fit: 1 is the fit. Below it, the picture is
/// in the middle of the view and nothing pans. The argument `image` of the functions is the size of the photo at 100 percent
/// in units of the view ([`Viewer::real`]). The thumbnail and the full image have the same aspect, so a factor gives the same view
/// of both, and the swap shows no jump (VIEW-023). The center is the point of the image in the middle of the view, as a
/// part of the width and the height.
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
fn fit_scale(view: (f64, f64), image: (f64, f64)) -> Option<f64> {
    let s = (view.0 / image.0).min(view.1 / image.1);
    (s.is_finite() && s > 0.0).then_some(s)
}

/// The smallest and the largest factor when the fit has the scale `fit`.
fn ends(fit: f64) -> (f64, f64) {
    (
        (MIN_PIXEL_SCALE / fit).min(1.0),
        (MAX_PIXEL_SCALE / fit).max(1.0),
    )
}

fn pair(size: (u32, u32)) -> (f64, f64) {
    (size.0.into(), size.1.into())
}

/// The scale of the picture for the slider ([`Viewer::percent`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Percent {
    /// The size of the photo is not here yet. The old scale can stay.
    Unknown,
    /// No picture shows and none comes, or its size does not come, or it is the neutral picture of a video.
    Without,
    /// The scale and the one of the fit. At 100, one pixel of the full image fills one pixel of the display.
    Of(f64, f64),
}

impl Zoom {
    pub fn is_fit(&self) -> bool {
        self.factor == 1.0
    }

    /// The zoom in percent of the fit.
    pub fn percent(&self) -> u32 {
        (self.factor * 100.0).round() as u32
    }

    /// The size that the picture needs in the view `view`. `None` at the fit and below it: the picture fits itself into the
    /// view, and draws itself smaller there ([`Zoom::part`]). A view that grew after the zoom gives at most
    /// [`MAX_PIXEL_SCALE`], or the fit when the fit is larger.
    pub fn size(&self, view: (f64, f64), image: (f64, f64)) -> Option<(f64, f64)> {
        let fit = fit_scale(view, image).filter(|_| self.pans())?;
        let s = fit * self.range(view, image)?.0;
        Some((image.0 * s, image.1 * s))
    }

    /// The part of the fit that a picture below the fit has: 1 at the fit and above it.
    pub fn part(&self, view: (f64, f64), image: (f64, f64)) -> f64 {
        self.range(view, image).map_or(1.0, |r| r.0.min(1.0))
    }

    /// Sets the factor. The fit is the exact factor 1, and the sum of some steps is not exactly 1.
    fn set(&mut self, factor: f64) {
        self.factor = if (factor - 1.0).abs() < 1e-9 {
            1.0
        } else {
            factor
        };
        if !self.pans() {
            self.center = Self::default().center;
        }
    }

    /// Runs a zoom action. `view` and `image` set the largest factor. Returns `true` when the zoom changed.
    pub fn act(&mut self, action: Action, view: (f64, f64), image: Option<(f64, f64)>) -> bool {
        let fit = image.and_then(|i| fit_scale(view, i));
        let (min, max) = fit.map_or((1.0, 1.0), ends);
        let old = *self;
        let to = match action {
            Action::ZoomIn => self.factor * ZOOM_STEP,
            Action::ZoomOut => self.factor / ZOOM_STEP,
            Action::ZoomFit => 1.0,
            _ => return false,
        };
        self.set(to.clamp(min, max));
        *self != old
    }

    /// The factor, the smallest one and the largest one for the view `view` and the image `image`.
    pub fn range(&self, view: (f64, f64), image: (f64, f64)) -> Option<(f64, f64, f64)> {
        let (min, max) = ends(fit_scale(view, image)?);
        Some((self.factor.clamp(min, max), min, max))
    }

    /// Makes the picture `by` times as large. The point of the image at `from` in the view goes to `to`, as far as the edges
    /// of the picture let it. Returns `true` when something changed.
    pub fn at(
        &mut self,
        by: f64,
        from: (f64, f64),
        to: (f64, f64),
        view: (f64, f64),
        image: Option<(f64, f64)>,
    ) -> bool {
        let Some((image, fit)) = image.and_then(|i| Some((i, fit_scale(view, i)?))) else {
            return false;
        };
        let (min, max) = ends(fit);
        if !(by.is_finite() && by > 0.0) {
            return false;
        }
        let old = *self;
        let now = self.factor.clamp(min, max);
        let size = |factor: f64| (image.0 * fit * factor, image.1 * fit * factor);
        self.set((now * by).clamp(min, max));
        if !self.pans() {
            return *self != old;
        }
        let (before, after) = (size(now), size(self.factor));
        let center = |axis: usize, before: f64, after: f64, from: f64, to: f64, page: f64| {
            if after <= page {
                return 0.5;
            }
            // The place of the edge of the picture in the view.
            let edge = match before > page {
                true => -old.value(axis, before, page),
                false => (page - before) / 2.0,
            };
            let point = ((from - edge) / before).clamp(0.0, 1.0);
            let half = page / 2.0 / after;
            (point + (page / 2.0 - to) / after).clamp(half, 1.0 - half)
        };
        self.center = (
            center(0, before.0, after.0, from.0, to.0, view.0),
            center(1, before.1, after.1, from.1, to.1, view.1),
        );
        *self != old
    }

    /// True when a drag pans the picture: only a zoomed picture is larger than the view.
    pub fn pans(&self) -> bool {
        self.factor > 1.0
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
    /// A video: a neutral picture.
    Video,
    /// No image, with the reason for the owner.
    Failed(String),
}

/// The pictures of a slideshow, which starts again at its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Round {
    All,
    /// The ones at these positions of the grid, in rising order.
    Of(Vec<u32>),
}

/// What the pictures of a [`Set`] are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetKind {
    /// The pictures of a burst series (LIB-046).
    Series,
    /// The original and its edits, with no RAW file.
    Versions,
}

/// The pictures that belong to the shown photo (VIEW-032): at least two.
#[derive(Debug, Clone, PartialEq)]
pub struct Set {
    pub kind: SetKind,
    pub parts: Vec<Part>,
    /// The index of the picture that shows.
    pub at: usize,
    /// The index of the main picture of a series: the one in the grid (VIEW-032).
    pub main: Option<usize>,
}

impl Set {
    fn new(kind: SetKind, parts: Vec<Part>, at: usize) -> Self {
        Self {
            kind,
            parts,
            at,
            main: (kind == SetKind::Series).then_some(at),
        }
    }

    /// The index of the picture `by` steps after the shown one. `None` past the ends.
    pub fn next(&self, by: isize) -> Option<usize> {
        let to = self.at.checked_add_signed(by);
        to.filter(|&to| to < self.parts.len())
    }

    /// The place in the row, for example "3 of 12".
    pub fn place(&self) -> String {
        format!("{} of {}", self.at + 1, self.parts.len())
    }

    /// The accessible name of the row.
    pub fn title(&self) -> String {
        let what = match self.kind {
            SetKind::Series => "Series",
            SetKind::Versions => "Versions",
        };
        format!("{what}, {}", self.place())
    }

    /// The accessible name of the picture `i` of the row.
    pub fn label(&self, i: usize) -> String {
        let mut place = format!("{} of {}", i + 1, self.parts.len());
        if self.main == Some(i) {
            place += ", main picture";
        }
        match part_name(&self.parts[i]) {
            Some(name) => format!("{place}, {name}"),
            None => place,
        }
    }

    /// The indexes of at most `room` pictures with the shown one in the middle, or nearer to an end of the row.
    pub fn window(&self, room: usize) -> Range<usize> {
        let (len, room) = (self.parts.len(), room.max(1));
        let first = self.at.saturating_sub(room / 2);
        let first = first.min(len.saturating_sub(room));
        first..(first + room).min(len)
    }
}

/// The file name of `part` for the screen.
pub fn part_name(part: &Part) -> Option<String> {
    text(&part.name).filter(|n| !n.is_empty())
}

/// The most versions that a menu names.
pub const MENU_VERSIONS: usize = 20;

/// The commands of a menu that show the versions `parts` by name: the text, and the index of the version. A menu reads `_`
/// as the mark of a key, so each one is there two times.
pub fn version_items(parts: &[Part]) -> Vec<(String, usize)> {
    let one = |(i, p): (usize, &Part)| Some((part_name(p)?.replace('_', "__"), i));
    let all = parts.iter().enumerate().take(MENU_VERSIONS);
    all.filter_map(one).collect()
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
    /// The number of the first image of the photo that shows: 0 for no image.
    photo: u64,
    zoom: Zoom,
    /// The pixels of the display for each unit of the view. 0 before the first size of the view.
    pub(crate) scale: f64,
    /// [`PREVIEW_ONLY`], or the reason of a full image that did not come, while the thumbnail shows.
    message: Option<String>,
    /// The sha256 of the file of `image` while a neighbour picture shows ([`Viewer::show_neighbour`]).
    sharp: Option<[u8; 32]>,
    /// No better picture comes for the item ([`Viewer::is_settled`]).
    settled: bool,
    /// The pictures of the slideshow. `None` with no slideshow.
    round: Option<Round>,
    /// The series and the versions of the item at `pos`, from its details. The first one is the one that shows.
    sets: Vec<Set>,
    /// What to show when the details of the item come: a set, and the index of a picture in it.
    wanted: Option<(SetKind, Option<usize>)>,
    /// The last step went through a set, and to the previous picture.
    flipped: Option<bool>,
    /// The details take long ([`Viewer::details_late`]).
    pub(crate) late: bool,
    /// The viewer of the locked view: no line goes to the log (VLT-023).
    pub(crate) private: bool,
    /// The viewer of the page of the trash.
    pub(crate) in_trash: bool,
    /// The viewer of one file: it has no series and no versions.
    pub(crate) single: bool,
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

    /// The size of the photo at 100 percent in units of the view: one pixel of the full image fills one pixel of the display,
    /// also while a smaller image shows. `None` with no image.
    pub fn real(&self) -> Option<(f64, f64)> {
        let image = self.image.as_ref()?;
        let (w, h) = pair((image.width, image.height));
        let details = self.details.as_ref();
        // The upright size has the same longer side as the stored one.
        let stored = details.and_then(|d| Some(d.width?.max(d.height?) as f64));
        let stored = stored.filter(|_| self.stage != Some(Stage::Full));
        let by = stored.map_or(1.0, |s| (s.min(LONGEST) / w.max(h)).max(1.0));
        let scale = if self.scale > 0.0 { self.scale } else { 1.0 };
        Some((w * by / scale, h * by / scale))
    }

    /// The scale of the picture in the view `view`.
    pub fn percent(&self, view: (f64, f64)) -> Percent {
        let without = match self.stage {
            Some(Stage::Failed(_)) => self.settled,
            Some(Stage::Video) => true,
            _ => false,
        };
        if self.pos.is_none() || without {
            return Percent::Without;
        }
        let details = self.details.as_ref();
        let sized = details.is_some_and(|d| d.width.is_some() && d.height.is_some());
        if self.stage != Some(Stage::Full) && !sized {
            return match self.settled && details.is_some() {
                true => Percent::Without,
                false => Percent::Unknown,
            };
        }
        let of = |real| Some((fit_scale(view, real)?, self.zoom.range(view, real)?.0));
        (self.real().and_then(of)).map_or(Percent::Unknown, |(fit, factor)| {
            Percent::Of(fit * factor * 100.0, fit * 100.0)
        })
    }

    /// Runs a zoom action ([`Zoom::act`]) with the size of the photo. Nothing while the viewer is closed.
    pub fn zoom_act(&mut self, action: Action, view: (f64, f64)) -> bool {
        let image = self.real();
        self.pos.is_some() && self.zoom.act(action, view, image)
    }

    /// A zoom at a point of the view ([`Zoom::at`]).
    pub fn zoom_at(&mut self, by: f64, from: (f64, f64), to: (f64, f64), view: (f64, f64)) -> bool {
        let image = self.real();
        self.pos.is_some() && self.zoom.at(by, from, to, view, image)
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

    /// The number of the photo of the image: a better image of the same photo keeps it, and another photo gets a new one.
    pub fn photo(&self) -> u64 {
        self.photo
    }

    fn set_image(&mut self, image: Option<Thumb>) {
        self.image_gen = match image {
            Some(_) => IMAGE_GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1,
            None => 0,
        };
        if self.photo == 0 || image.is_none() {
            self.photo = self.image_gen;
        }
        self.image = image;
    }

    pub fn stage(&self) -> Option<&Stage> {
        self.stage.as_ref()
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
        self.sets.clear();
        self.wanted = None;
        self.flipped = None;
        Some(self.start())
    }

    /// Starts the request for another picture.
    fn start(&mut self) -> u64 {
        self.request += 1;
        self.stage = Some(Stage::Loading);
        self.details = None;
        self.late = false;
        self.message = None;
        self.sharp = None;
        self.settled = false;
        self.set_image(None);
        self.zoom = Zoom::default();
        self.request
    }

    /// The set of the shown photo that the viewer goes through. A slideshow shows only the photo of the grid.
    pub fn set(&self) -> Option<&Set> {
        self.sets.first().filter(|_| self.round.is_none())
    }

    /// The versions of the photo.
    pub fn versions(&self) -> &[Part] {
        let mut all = self.sets.iter();
        let versions = all.find(|s| s.kind == SetKind::Versions);
        versions.map_or(&[], |s| &s.parts)
    }

    /// The kinds of the sets that the photo has.
    pub fn has_set(&self, kind: SetKind) -> bool {
        self.round.is_none() && self.sets.iter().any(|s| s.kind == kind)
    }

    /// The picture that shows when it is not the one of the grid.
    pub fn flipped_to(&self, id: i64) -> Option<Pic> {
        let set = self.set()?;
        let pic = set.parts.get(set.at)?.pic;
        (pic != Pic::from(id)).then_some(pic)
    }

    /// Takes the sets of the details of the photo of the grid. Gives the request for the picture that the user chose before
    /// the details came.
    pub fn take_sets(&mut self, series: Vec<Part>, versions: Vec<Part>, id: i64) -> Option<u64> {
        if self.sets.is_empty() && !self.single {
            for (kind, parts) in [(SetKind::Series, series), (SetKind::Versions, versions)] {
                // The photo can leave its set between two reads.
                if let Some(at) = parts.iter().position(|p| p.pic == Pic::from(id)) {
                    self.sets.push(Set::new(kind, parts, at));
                }
            }
        }
        let (kind, index) = self.wanted.take()?;
        self.show_set(kind, index, id)
    }

    /// Goes through the set `kind` from now on, and shows its picture `index`, or without it the photo `id` of the grid. Before
    /// the details come, it only keeps this. Gives the request when another picture shows.
    pub fn show_set(&mut self, kind: SetKind, index: Option<usize>, id: i64) -> Option<u64> {
        self.pos?;
        if self.details.is_none() && self.sets.is_empty() {
            self.wanted = Some((kind, index));
            return None;
        }
        let before = self.flipped_to(id);
        let to = self.sets.iter().position(|s| s.kind == kind)?;
        self.sets.swap(0, to);
        for set in &mut self.sets {
            let own = set.parts.iter().position(|p| p.pic == Pic::from(id));
            set.at = own.unwrap_or_default();
        }
        let set = &mut self.sets[0];
        set.at = index.filter(|&i| i < set.parts.len()).unwrap_or(set.at);
        (self.flipped_to(id) != before).then(|| self.start())
    }

    /// Shows the picture `to` of the set. `None`, and no change, for the picture that shows and past the ends.
    pub fn flip(&mut self, to: usize) -> Option<u64> {
        let old = self.set()?.at;
        let set = self.sets.first_mut()?;
        if to == old || to >= set.parts.len() {
            return None;
        }
        set.at = to;
        self.flipped = Some(to < old);
        Some(self.start())
    }

    /// The picture `item` can become the main one of the series: it is in it, and it is not the main one now.
    pub fn can_be_main(&self, pic: Pic) -> bool {
        let mut sets = self.sets.iter().filter(|_| self.round.is_none());
        let series = sets.find(|s| s.kind == SetKind::Series);
        series.is_some_and(|s| {
            let at = s.parts.iter().position(|p| p.pic == pic);
            at.is_some() && at != s.main
        })
    }

    /// The grid has a new order, and the photo is at `pos` now. The picture that shows stays.
    pub fn moved(&mut self, pos: u32) {
        self.pos = Some(pos);
    }

    /// The photo of the grid is now the picture `id` of the series, with its `versions`. Gives a request when the viewer went
    /// through the versions of the photo before: it then shows the new one.
    pub fn set_main(&mut self, id: i64, versions: Vec<Part>) -> Option<u64> {
        let series = self.sets.first().is_some_and(|s| s.kind == SetKind::Series);
        self.sets.retain(|s| s.kind == SetKind::Series);
        let own = |parts: &[Part]| parts.iter().position(|p| p.pic == Pic::from(id));
        for s in &mut self.sets {
            s.main = own(&s.parts);
        }
        if let Some(at) = own(&versions) {
            self.sets.push(Set::new(SetKind::Versions, versions, at));
        }
        if series {
            return None;
        }
        self.sets.clear();
        Some(self.start())
    }

    /// The next (`delta` 1) or previous (`delta` -1) item. `None`, and no change, at the ends. A slideshow has no end: the
    /// first of its pictures follows the last one.
    pub fn step(&mut self, delta: i64, len: u32) -> Option<u64> {
        let (at, count) = self.place(len)?;
        let to = self.at(i64::from(at) + delta, count)?;
        (Some(to) != self.pos).then(|| self.open(to, len))?
    }

    pub fn has_round(&self) -> bool {
        self.round.is_some()
    }

    /// Starts or ends the walk through the pictures of a slideshow.
    pub fn set_round(&mut self, round: Option<Round>) {
        self.round = round;
    }

    /// The place of the shown item and the count of the items that next and previous go through: the ones of the slideshow,
    /// else the `len` items of the grid.
    pub fn place(&self, len: u32) -> Option<(u32, u32)> {
        let pos = self.pos?;
        match &self.round {
            Some(Round::Of(all)) => {
                let at = all.binary_search(&pos).ok()?;
                Some((at as u32, all.len() as u32))
            }
            _ => Some((pos, len)),
        }
    }

    /// The position in the grid of the place `at` of `count` places.
    fn at(&self, at: i64, count: u32) -> Option<u32> {
        let at = match &self.round {
            Some(_) => at.checked_rem_euclid(count.into())?,
            None => at,
        };
        let at = u32::try_from(at).ok().filter(|&a| a < count)?;
        match &self.round {
            Some(Round::Of(all)) => all.get(at as usize).copied(),
            _ => Some(at),
        }
    }

    /// The positions whose pictures must be ready ([`neighbours`]).
    pub fn near(&self, len: u32, back: bool) -> Vec<u32> {
        let Some((at, count)) = self.place(len) else {
            return Vec::new();
        };
        let mut near: Vec<u32> = Vec::new();
        for p in neighbours(at, back).filter_map(|at| self.at(at, count)) {
            // A short slideshow comes to the same picture from both sides.
            if !near.contains(&p) {
                near.push(p);
            }
        }
        near
    }

    /// The pictures that must be ready, the most important one first, at most as many as [`Viewer::near`] gives. `id` gives the
    /// item of a position. The pictures of the set and the other photos take turns, and the kind of the last step is first.
    pub fn near_pics(&self, len: u32, back: bool, id: impl Fn(u32) -> Option<i64>) -> Vec<Pic> {
        let near = self.near(len, back);
        let shown = self.pos.and_then(&id);
        let photos = near.into_iter().filter_map(&id);
        let (Some(set), Some(shown)) = (self.set(), shown) else {
            return photos.map(Pic::from).collect();
        };
        let photos = photos.filter(|p| *p != shown).map(Pic::from);
        let parts = neighbours(set.at as u32, self.flipped == Some(true))
            .filter_map(|i| Some(set.parts.get(usize::try_from(i).ok()?)?.pic))
            .take_while(|p| *p != set.parts[set.at].pic);
        let (mut photos, mut parts) = (photos.fuse(), parts.fuse());
        let mut all = Vec::new();
        for _ in 0..2 * NEIGHBOURS {
            let next = match self.flipped {
                Some(_) => [parts.next(), photos.next()],
                None => [photos.next(), parts.next()],
            };
            all.extend(next.into_iter().flatten());
        }
        all.truncate(2 * NEIGHBOURS);
        // The shown one, for a step away and back.
        all.push(set.parts[set.at].pic);
        all
    }

    /// True when no better picture comes: the full image, a neighbour picture in the size of the window, a video, or an
    /// error.
    pub fn is_settled(&self) -> bool {
        self.settled
    }

    pub fn close(&mut self) {
        self.pos = None;
        self.sets.clear();
        self.wanted = None;
        self.round = None;
        self.settled = false;
        self.request += 1;
        self.stage = None;
        self.details = None;
        self.message = None;
        self.sharp = None;
        self.set_image(None);
        self.zoom = Zoom::default();
    }

    /// True while a neighbour picture shows: it has the pixels of the window, so it needs no thumbnail.
    pub fn is_sharp(&self) -> bool {
        self.sharp.is_some()
    }

    /// Shows the picture `image` of the file `file` from the neighbours, until the full image comes. `false` when nothing
    /// changed: the full image or a video shows, or the item is gone or has another file now.
    pub fn show_neighbour(&mut self, file: [u8; 32], image: Thumb) -> bool {
        let other = |d: &Details| d.file.as_ref().is_none_or(|f| f.sha256 != file);
        let gone = self.details.is_none() && matches!(self.stage, Some(Stage::Failed(_)));
        if self.pos.is_none()
            || gone
            || matches!(self.stage, Some(Stage::Full | Stage::Video))
            || self.details.as_ref().is_some_and(other)
        {
            return false;
        }
        self.message = image.preview_only.then(|| PREVIEW_ONLY.into());
        self.sharp = Some(file);
        self.settled = true;
        self.set_image(Some(image));
        self.stage = Some(Stage::Preview);
        true
    }

    /// The panel does not wait longer for the details: it must not show the lines of another picture below this one.
    /// `false` when the details are there.
    pub fn details_late(&mut self) -> bool {
        self.late = self.details.is_none();
        self.late
    }

    /// The details of request `request` arrived. `false` for another request.
    pub fn details_done(&mut self, request: u64, details: Option<Details>) -> bool {
        if request != self.request || self.pos.is_none() {
            return false;
        }
        match &details {
            None => {
                if self.sharp.take().is_some() {
                    self.message = None;
                    self.set_image(None);
                }
                self.stage = Some(Stage::Failed("the item is not in the library".into()));
            }
            Some(d) if d.video => {
                self.stage = Some(Stage::Video);
                let name = text(&d.name).filter(|n| !n.is_empty());
                self.message = Some(match name {
                    Some(n) => format!("{n}: {NO_PLAYBACK}"),
                    None => NO_PLAYBACK.into(),
                });
            }
            // An import gave the item another file after the preload.
            Some(d) if self.sharp.is_some() && self.sharp != d.file.as_ref().map(|f| f.sha256) => {
                self.sharp = None;
                self.settled = false;
                self.message = None;
                self.set_image(None);
                self.stage = Some(Stage::Loading);
            }
            Some(_) => {}
        }
        self.settled |= matches!(self.stage, Some(Stage::Video | Stage::Failed(_)));
        self.details = details;
        true
    }

    /// An image of request `request` arrived: the full image, or with `full` false the thumbnail or the stored preview. These
    /// two change nothing after the full image, after a neighbour picture, or after a larger one. A failed image keeps the picture that shows. `false` when
    /// nothing changed.
    pub fn image_done(&mut self, request: u64, full: bool, result: Result<Thumb, String>) -> bool {
        if request != self.request
            || self.pos.is_none()
            || self.stage == Some(Stage::Full)
            || (!full && self.is_sharp())
            || matches!((&result, &self.image), (Ok(t), Some(i)) if !full && i.width.max(i.height) > t.width.max(t.height))
        {
            return false;
        }
        self.settled |= full;
        if let (Err(why), true, true) = (&result, full, self.private) {
            self.message = Some(why.clone());
        }
        match (result, full) {
            (Ok(t), _) => {
                if full {
                    self.message = t.preview_only.then(|| PREVIEW_ONLY.into());
                }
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

    /// The mark of a preview (MED-013), the line of a video, or why the locked view shows only the thumbnail (VLT-024).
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
            Stage::Full if self.image.as_ref().is_some_and(|t| t.preview_only) => {
                "preview only".to_owned()
            }
            Stage::Full => "full image".to_owned(),
            Stage::Video => "no playback in this version".to_owned(),
            Stage::Failed(why) => format!("no image: {why}"),
        };
        let what = if self.zoom.is_fit() {
            what
        } else {
            format!("{what}, zoom {} % of the fit", self.zoom.percent())
        };
        if name.is_empty() {
            format!("{kind}, {what}")
        } else {
            format!("{kind}, {name}, {what}")
        }
    }

    /// The cards of the metadata panel (VIEW-022): the file and its folder, the versions, the time and the place, the
    /// camera, and the format. A line keeps its place in its card. It has an empty value when the item has no value or
    /// when the text fails [`text`], and then it does not show. No cards for a closed viewer and for an item that is
    /// gone. `None` until the details arrive or are late: the panel keeps its lines until then, so it does not flash at a
    /// step.
    pub fn panel(&self) -> Option<Vec<Card>> {
        let Some(d) = &self.details else {
            let wait =
                self.is_open() && !self.late && !matches!(self.stage, Some(Stage::Failed(_)));
            return (!wait).then(Vec::new);
        };
        let shown = |s: &str| text(s).unwrap_or_default();
        let shown_or = |s: &Option<String>| s.as_deref().map(shown).unwrap_or_default();
        // In the locked view, the path is the one of the encrypted file.
        let path = d.file.as_ref().filter(|_| !self.private);
        let folder = path.and_then(|f| f.rel_path.parent());
        let folder = folder.map(|p| match p.to_string_lossy() {
            p if p.is_empty() => "Library Folder".into(),
            p => {
                let cut = if p.chars().count() > 256 { "…" } else { "" };
                let p = text(&p).unwrap_or_default();
                // The first folder of a file that is not in the library can be anywhere.
                match p.starts_with('/') {
                    true => p + cut,
                    false => p.replace('/', " / ") + cut,
                }
            }
        });
        let mut exposure = Vec::new();
        if let Some(t) = d.exposure_time.filter(|t| *t > 0.0) {
            exposure.push(if t < 1.0 {
                format!("1/{:.0} s", 1.0 / t)
            } else {
                format!("{t} s")
            });
        }
        exposure.extend(d.f_number.map(|f| format!("f/{f:.1}")));
        exposure.extend(d.iso.map(|i| format!("ISO {i}")));
        exposure.extend(d.focal_length.map(|l| format!("{l:.0} mm")));
        let size = match (d.width, d.height) {
            (Some(w), Some(h)) => {
                let mp = w as f64 * h as f64 / 1e6;
                match mp {
                    _ if d.video || mp < 0.1 => format!("{w} × {h}"),
                    ..9.95 => format!("{w} × {h} ({mp:.1} MP)"),
                    _ => format!("{w} × {h} ({mp:.0} MP)"),
                }
            }
            _ => String::new(),
        };
        let bytes = d.bytes.and_then(|b| u64::try_from(b).ok());
        let position = d.position.map(|(lat, lon)| format!("{lat:.5}, {lon:.5}"));
        let taken = match d.date_known {
            true => "Taken",
            false => "File Time (no capture date)",
        };
        let from = match self.in_trash {
            true => "Deleted From",
            false => "Folder",
        };
        Some(vec![
            vec![("File", shown(&d.name)), (from, folder.unwrap_or_default())],
            versions(d),
            vec![
                (taken, d.capture_ts.map(date_time).unwrap_or_default()),
                ("Length", d.seconds.map(length_text).unwrap_or_default()),
                ("Position", position.unwrap_or_default()),
            ],
            vec![
                ("Camera", shown_or(&d.camera)),
                ("Lens", shown_or(&d.lens)),
                ("Exposure", exposure.join(" · ")),
            ],
            vec![
                (if d.video { "Video Size" } else { "Image Size" }, size),
                ("Format", format_text(d).unwrap_or_default()),
                (
                    "File Size",
                    bytes
                        .map(|b| gio::glib::format_size(b).into())
                        .unwrap_or_default(),
                ),
            ],
        ])
    }
}

/// A line of the metadata panel: the caption and the value.
pub type Line = (&'static str, String);
/// Lines that belong together.
pub type Card = Vec<Line>;

/// The most lines of the card with the versions. The rows of the panel stay, so a hostile item must not make many.
const VERSION_LINES: usize = 20;

/// The files of an item that has more than one: the edits with the newest first, the RAW files, and the original. The one
/// that shows has a mark. Two files with its name get no mark, because the name does not tell which one shows. Above
/// [`VERSION_LINES`], the last lines go, but not the one with the mark.
fn versions(d: &Details) -> Card {
    if d.versions.len() < 2 {
        return Vec::new();
    }
    let same = d.versions.iter().filter(|v| v.name == d.name).count();
    let mut lines: Vec<_> = d
        .versions
        .iter()
        .rev()
        .map(|v| {
            let (order, what) = match (v.seq, v.raw) {
                (0, _) => (2, "Original"),
                (_, true) => (1, "RAW"),
                _ => (0, "Edit"),
            };
            let marked = same == 1 && v.name == d.name;
            let mark = if marked { " (shown)" } else { "" };
            let name = text(&v.name).filter(|n| !n.is_empty());
            let line = (what, name.map(|n| n + mark).unwrap_or_default());
            (order, marked, line)
        })
        .collect();
    lines.sort_by_key(|l| l.0);
    if let Some(at) = lines.iter().skip(VERSION_LINES).position(|l| l.1) {
        lines.swap(VERSION_LINES - 1, VERSION_LINES + at);
    }
    lines.truncate(VERSION_LINES);
    lines.into_iter().map(|l| l.2).collect()
}

/// The format of the file that shows, by the ending of its name.
// ponytail: a file with a wrong ending shows a wrong format. The database has only `image`, `raw` and the code of a
// video. When the import stores the real format, show that one.
fn format_text(d: &Details) -> Option<String> {
    let name = text(&d.name)?;
    let ext = name.rsplit_once('.')?.1.to_ascii_lowercase();
    let known = match ext.as_str() {
        "jpg" | "jpeg" | "jpe" | "jfif" => "JPEG",
        "tif" | "tiff" => "TIFF",
        "webp" => "WebP",
        "heif" | "hif" => "HEIF",
        "m4v" => "MP4",
        "mov" | "qt" => "QuickTime",
        "3gp" | "3g2" => "3GPP",
        "png" | "gif" | "bmp" | "heic" | "avif" | "mp4" => return Some(ext.to_uppercase()),
        _ if !ext.bytes().all(|b| b.is_ascii_alphanumeric()) => return None,
        // The import takes only known endings for a RAW file.
        _ if d.versions.iter().any(|v| v.raw && v.name == d.name) => {
            return Some(ext.to_uppercase());
        }
        _ => return None,
    };
    Some(known.into())
}

/// L10N-003: the date and the time of `ts` (the wall-clock time of the camera, stored as seconds) in the format of the locale. The
/// year has four digits, also when the locale has two.
fn date_time(ts: i64) -> String {
    let text = |ts: i64, format: &str| {
        let t = glib::DateTime::from_unix_utc(ts).and_then(|t| t.format(format));
        t.map(String::from).unwrap_or_default()
    };
    let mut date = text(ts, "%x");
    // A date with the year 2099 shows the place of the two digits: 2099-01-02.
    let probe = text(4_070_995_200, "%x");
    let year = probe.find("99").map(|at| at..at + 2);
    if let (false, Some(year)) = (probe.contains("2099"), year)
        && date.get(year.clone()) == Some(&*text(ts, "%y"))
    {
        date.replace_range(year, &text(ts, "%Y"));
    }
    format!("{date} {}", text(ts, "%X"))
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
pub const fn preload_cap(use_more_memory: bool) -> u64 {
    if use_more_memory { 8 << 30 } else { 4 << 30 }
}

/// The longest side of a preloaded image (VIEW-013), also on a 5K monitor.
pub const PRELOAD_EDGE: u32 = vernicia_core::previews::EDGE_MAX;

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

/// VIEW-026: the pictures of this many items on each side of the shown one are ready.
pub const NEIGHBOURS: usize = 10;

/// At most this many neighbour pictures decode at the same time.
pub const NEIGHBOUR_WORKERS: usize = 4;

/// The most neighbour requests at the same time in a pool with `threads` threads. One thread stays for the visible
/// thumbnails and the import. A pool with one thread runs them in the order of its queue.
pub fn neighbour_workers(threads: usize) -> usize {
    threads.saturating_sub(1).clamp(1, NEIGHBOUR_WORKERS)
}

// The largest memory of the neighbours stays inside the cap of the preload: each picture has at most `PRELOAD_EDGE` on
// both sides, and each decode holds a full image in the buffer of the helper and in a copy.
const _: () = {
    let edge = PRELOAD_EDGE as u64;
    let ready = (2 * NEIGHBOURS as u64 + 1) * edge * edge * 4;
    let decodes = NEIGHBOUR_WORKERS as u64 * 2 * FULL_MAX_PIXELS * 4;
    assert!(ready + decodes <= preload_cap(false));
};

/// The places whose pictures must be ready while the viewer shows the one at `at`, the most important one first: the next
/// one in the direction of the last step (`back`: to the previous items), then the other side, by distance. The shown item
/// comes last, for a step away and back. A place can be before the first one or after the last one.
fn neighbours(at: u32, back: bool) -> impl Iterator<Item = i64> {
    let (at, sides) = (i64::from(at), if back { [-1, 1] } else { [1, -1] });
    let near = (1..=NEIGHBOURS as i64).flat_map(move |d| sides.map(|s| at + s * d));
    near.chain([at])
}

/// The size of a neighbour picture: `image` in the view `view` (pixels of the display), at most [`PRELOAD_EDGE`] on the
/// long side and never larger than `image`.
pub fn neighbour_size(image: (u32, u32), view: (u32, u32)) -> (u32, u32) {
    let edge = PRELOAD_EDGE;
    let room = (view.0.min(edge).into(), view.1.min(edge).into());
    let scale = fit_scale(room, pair(image)).unwrap_or(1.0).min(1.0);
    let side = |s: u32| ((f64::from(s) * scale).round() as u32).max(1);
    (side(image.0), side(image.1))
}

/// True when the stored preview with the size `preview` is as sharp as the photo in the view `view`: it has the pixels of
/// the view, or it is not smaller than its photo. `edge` is the edge that its photo was made smaller to.
pub fn covers(preview: (u32, u32), edge: u32, view: (u32, u32)) -> bool {
    let room = (
        view.0.min(PRELOAD_EDGE).into(),
        view.1.min(PRELOAD_EDGE).into(),
    );
    preview.0.max(preview.1) < edge || fit_scale(room, pair(preview)).is_none_or(|s| s <= 1.0)
}

/// `image` in the size `to`, which is not larger on either side. Each new pixel is the mean of the area that it covers,
/// and a transparent pixel gives no colour. An image that already has this size stays as it is.
pub fn shrink(image: Thumb, to: (u32, u32)) -> Thumb {
    let (w, h) = (image.width as usize, image.height as usize);
    let (tw, th) = (to.0 as usize, to.1 as usize);
    if (tw, th) == (w, h) || tw == 0 || th == 0 || tw > w || th > h {
        return image;
    }
    // For each old column or row: the new one where it starts, and its part in that one. The rest is in the next one.
    let parts = |from: usize, to: usize| -> Vec<(usize, f32)> {
        let scale = to as f64 / from as f64;
        let part = |i: usize| {
            let (a, b) = (i as f64 * scale, (i + 1) as f64 * scale);
            let at = (a as usize).min(to - 1);
            let inside = if at + 1 < to {
                b.min((at + 1) as f64) - a
            } else {
                b - a
            };
            (at, (inside / scale) as f32)
        };
        (0..from).map(part).collect()
    };
    let (columns, rows) = (parts(w, tw), parts(h, th));
    // The sums of the new row that fills and of the one after it: the colours times the alpha, and the alpha.
    let mut sums = vec![[0f32; 4]; tw + 1];
    let mut next = sums.clone();
    let mut line = sums.clone();
    // The weight of a full new pixel.
    let area = (w as f32 / tw as f32) * (h as f32 / th as f32);
    let mut out = Vec::with_capacity(tw * th * 4);
    let mut flush = |sums: &mut Vec<[f32; 4]>| {
        for s in &sums[..tw] {
            let colour = |c: f32| {
                if s[3] > 0.0 {
                    (c / s[3] + 0.5) as u8
                } else {
                    0
                }
            };
            let alpha = (s[3] / area + 0.5) as u8;
            out.extend([colour(s[0]), colour(s[1]), colour(s[2]), alpha]);
        }
        sums.fill([0.0; 4]);
    };
    let mut at = 0;
    for (row, &(y, inside)) in image.pixels.chunks_exact(w * 4).zip(&rows) {
        if y > at {
            flush(&mut sums);
            std::mem::swap(&mut sums, &mut next);
            at = y;
        }
        line.fill([0.0; 4]);
        for (px, &(x, part)) in row.as_chunks::<4>().0.iter().zip(&columns) {
            let a = f32::from(px[3]);
            let px = [px[0], px[1], px[2]].map(|c| f32::from(c) * a);
            for (c, v) in [px[0], px[1], px[2], a].into_iter().enumerate() {
                line[x][c] += v * part;
                line[x + 1][c] += v * (1.0 - part);
            }
        }
        for ((s, n), l) in sums.iter_mut().zip(&mut next).zip(&line) {
            for c in 0..4 {
                s[c] += l[c] * inside;
                n[c] += l[c] * (1.0 - inside);
            }
        }
    }
    flush(&mut sums);
    Thumb {
        preview_only: image.preview_only,
        ..Thumb::new(to.0, to.1, out)
    }
}

/// Stops a request.
type Stop = Box<dyn FnOnce()>;

/// A picture that is ready, or `None` for an item with no picture: a video, or a file that does not decode. It gets no
/// second try while the viewer is open.
struct Ready {
    /// The view that it was made for.
    view: (u32, u32),
    /// The sha256 of its file, and the picture.
    image: Option<([u8; 32], Thumb)>,
}

impl Ready {
    /// The picture for the view `to` has the same size: another request would give the same pixels. This is so for a picture
    /// that is as high as both views when only the width changes, and for an original that is smaller than both.
    fn fits(&self, to: (u32, u32)) -> bool {
        let edge = |v: (u32, u32)| (v.0.min(PRELOAD_EDGE), v.1.min(PRELOAD_EDGE));
        let (old, new) = (edge(self.view), edge(to));
        self.view == to
            || self.image.as_ref().is_some_and(|(_, t)| {
                let original = t.width < old.0 && t.height < old.1;
                let full = t.width == new.0 || t.height == new.1;
                t.width <= new.0 && t.height <= new.1 && (original || full)
            })
    }
}

struct Running {
    id: Pic,
    number: u64,
    view: (u32, u32),
    stop: Option<Stop>,
    /// Nobody waits for the picture. The request still has its memory and its thread until its end.
    stopped: bool,
}

/// The pictures around the shown one (VIEW-026) by [`Pic`], in the size of the view, and the requests for them. The item
/// and the sha256 of its file are the key, so a new grid order never gives a wrong picture.
#[derive(Default)]
pub struct Neighbours {
    /// The view of the picture in pixels of the display. (0, 0) before the first layout: then nothing starts.
    pub view: (u32, u32),
    /// The last step went to the previous item.
    pub back: bool,
    /// No request runs and no picture stays: a lock of pictures deletes files.
    pub held: bool,
    ready: HashMap<Pic, Ready>,
    running: Vec<Running>,
    last: u64,
}

impl Neighbours {
    /// The ready picture of `id` with the sha256 of its file.
    pub fn image(&self, id: Pic) -> Option<([u8; 32], Thumb)> {
        self.ready.get(&id)?.image.clone()
    }

    pub fn loads(&self) -> bool {
        !self.running.is_empty()
    }

    /// The next work for the items `wanted` ([`neighbours`]), with at most `workers` requests at the same time. A
    /// stopped request counts until its end. Gives the requests to stop, and the items to load with the numbers of their
    /// requests. A picture of another view stays until its new one is ready. The pictures of all other items go.
    pub fn plan(&mut self, wanted: &[Pic], workers: usize) -> (Vec<Stop>, Vec<(Pic, u64)>) {
        let (view, mut stops, mut starts) = (self.view, Vec::new(), Vec::new());
        self.ready
            .retain(|id, r| r.image.is_none() || wanted.contains(id));
        for r in &mut self.running {
            if r.view != view || !wanted.contains(&r.id) {
                r.stopped = true;
                stops.extend(r.stop.take());
            }
        }
        for &id in wanted.iter().filter(|_| view.0 > 0 && view.1 > 0) {
            if self.running.len() >= workers {
                break;
            }
            let done = |r: &Ready| r.image.is_none() || r.fits(view);
            let runs = self.running.iter().any(|r| r.id == id && !r.stopped);
            if runs || self.ready.get(&id).is_some_and(done) {
                continue;
            }
            self.last += 1;
            let number = self.last;
            self.running.push(Running {
                id,
                number,
                view,
                stop: None,
                stopped: false,
            });
            starts.push((id, number));
        }
        (stops, starts)
    }

    /// Keeps the stop of request `number`. A request that ended or stopped during its start gives it back.
    pub fn started(&mut self, number: u64, stop: Stop) -> Option<Stop> {
        match self.running.iter_mut().find(|r| r.number == number) {
            Some(r) if !r.stopped => {
                r.stop = Some(stop);
                None
            }
            _ => Some(stop),
        }
    }

    /// Request `number` ended. `false` for a stopped request.
    pub fn done(&mut self, number: u64, image: Option<([u8; 32], Thumb)>) -> bool {
        let Some(i) = self.running.iter().position(|r| r.number == number) else {
            return false;
        };
        let r = self.running.swap_remove(i);
        if !r.stopped {
            let view = r.view;
            self.ready.insert(r.id, Ready { view, image });
        }
        !r.stopped
    }

    /// The item `id` has the file `file` now, or none: a picture of another file goes.
    pub fn check(&mut self, id: Pic, file: Option<[u8; 32]>) {
        let same = |r: &Ready| r.image.as_ref().is_none_or(|(f, _)| Some(*f) == file);
        self.ready.retain(|i, r| *i != id || same(r));
    }

    /// The viewer closed, or a lock of pictures starts: all pictures go. Gives the requests to stop.
    pub fn close(&mut self) -> Vec<Stop> {
        self.ready.clear();
        self.back = false;
        let stop = |r: &mut Running| {
            r.stopped = true;
            r.stop.take()
        };
        self.running.iter_mut().filter_map(stop).collect()
    }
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
            preview_only: false,
        }
    }

    /// The window of the row keeps the shown picture in its middle, and it is full at both ends. The name of a file is safe in a
    /// menu.
    #[test]
    fn the_window_of_the_row() {
        let part = |name: &str| Part {
            pic: 1.into(),
            name: name.into(),
            file: None,
        };
        let set = |at, len| Set {
            main: None,
            kind: SetKind::Series,
            parts: vec![part("a"); len],
            at,
        };
        let window = |at, len, room| set(at, len).window(room);
        assert_eq!(window(50, 100, 5), 48..53);
        assert_eq!((window(0, 100, 5), window(99, 100, 5)), (0..5, 95..100));
        assert_eq!((window(1, 3, 5), window(2, 3, 0)), (0..3, 2..3));
        assert_eq!(set(1, 3).label(0), "1 of 3, a");
        let all = [part("a_b.jpg"), part(""), part("c\u{202e}\n.jpg")];
        let want = [("a__b.jpg".into(), 0), ("c\u{fffd}\u{fffd}.jpg".into(), 2)];
        assert_eq!(version_items(&all), want);
    }

    /// VIEW-026: the size fits the view, keeps the shape, and is never above the image or [`PRELOAD_EDGE`].
    #[test]
    fn a_neighbour_has_the_size_of_the_view() {
        for (image, view, want) in [
            ((4000, 3000), (2560, 1440), (1920, 1440)),
            ((3000, 4000), (2560, 1440), (1080, 1440)),
            ((800, 600), (2560, 1440), (800, 600)),
            ((8000, 6000), (7680, 4320), (3840, 2880)),
            ((16_000, 1), (1000, 1000), (1000, 1)),
        ] {
            assert_eq!(neighbour_size(image, view), want, "{image:?} in {view:?}");
        }
        let near = |pos, len, back| {
            let mut v = Viewer::default();
            v.open(pos, len);
            v.near(len, back)
        };
        assert_eq!(near(1, 4, false), [2, 0, 3, 1]);
        assert_eq!(near(1, 4, true), [0, 2, 3, 1]);
        assert_eq!(near(500, 1000, false).len(), 2 * NEIGHBOURS + 1);
    }

    /// Each new pixel is the mean of its area, also when an old pixel is in two or four new ones. A transparent pixel gives
    /// no colour. An equal or a larger size changes nothing.
    #[test]
    fn a_smaller_image_has_the_mean_of_each_area() {
        let image = |w, h, px: &[[u8; 4]]| Thumb::new(w, h, px.concat());
        let grey = |v: u8| [v, v, v, 255];
        let t = shrink(image(2, 2, &[10, 20, 30, 40].map(grey)), (1, 1));
        assert_eq!((t.width, t.height, &t.pixels[..]), (1, 1, &grey(25)[..]));
        // 3 to 2: 2/3 of an outer pixel and 1/3 of the middle one.
        let t = shrink(image(3, 1, &[0, 90, 240].map(grey)), (2, 1));
        assert_eq!(&t.pixels[..], [grey(30), grey(190)].concat());
        let t = shrink(image(1, 3, &[0, 90, 240].map(grey)), (1, 2));
        assert_eq!(&t.pixels[..], [grey(30), grey(190)].concat());
        let t = shrink(image(2, 1, &[[200, 0, 0, 255], [0, 99, 0, 0]]), (1, 1));
        assert_eq!(t.pixels[..], [200, 0, 0, 128]);
        // One colour stays one colour at each size.
        let one = image(97, 61, &[[7, 130, 255, 255]; 97 * 61]);
        for to in [(96, 60), (50, 31), (13, 61), (1, 1)] {
            let t = shrink(one.clone(), to);
            assert_eq!(t.pixels.len(), (to.0 * to.1 * 4) as usize);
            assert!(
                t.pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .all(|p| *p == [7, 130, 255, 255])
            );
        }
        for to in [(97, 61), (98, 61), (97, 62), (0, 5)] {
            assert_eq!(shrink(one.clone(), to).pixels, one.pixels);
        }
    }

    /// MED-013: a preview of a RAW file has a visible line and an accessible label that say so. Control: a full image
    /// has neither, and the next item has no line.
    #[test]
    fn a_preview_has_a_mark() {
        let mut v = Viewer::default();
        let r = v.open(0, 2).unwrap();
        assert!(v.image_done(r, false, Ok(thumb(1))));
        assert_eq!((v.message(), v.label().as_str()), (None, "Photo, preview"));
        let mut t = thumb(2);
        t.preview_only = true;
        assert!(v.image_done(r, true, Ok(t)));
        assert_eq!(v.message(), Some(PREVIEW_ONLY));
        assert_eq!(v.label(), "Photo, preview only");
        let r = v.step(1, 2).unwrap();
        assert_eq!(v.message(), None);
        assert!(v.image_done(r, true, Ok(thumb(2))));
        assert_eq!(
            (v.message(), v.label().as_str()),
            (None, "Photo, full image")
        );
    }

    /// MED-013: the preview comes only after the raw data gave no image, with its own upright size. A preview that fails
    /// or is above the limits gives the reason of the raw data. Control: good raw data asks for no preview.
    #[test]
    fn the_preview_comes_after_the_raw_data() {
        let run = |size, preview, raw_ok: bool, preview_ok: bool| {
            let mut calls = Vec::new();
            let got = full_or_preview(size, 6, preview, &AtomicBool::new(false), |w, h, p| {
                calls.push((w, h, p));
                match if p { preview_ok } else { raw_ok } {
                    true => Ok(thumb(1)),
                    false => Err(if p { "preview" } else { "raw" }.into()),
                }
            });
            (got.map(|t| t.preview_only), calls)
        };
        let (raw, small) = ((40, 30), Some((20, 15)));
        let (first, second) = ((30, 40, false), (15, 20, true));
        assert_eq!(run(raw, small, true, true), (Ok(false), vec![first]));
        assert_eq!(
            run(raw, small, false, true),
            (Ok(true), vec![first, second])
        );
        assert_eq!(
            run(raw, small, false, false),
            (Err("raw".into()), vec![first, second])
        );
        assert_eq!(
            run(raw, None, false, true),
            (Err("raw".into()), vec![first])
        );
        // The owner went to another photo during the first decode.
        let stopped = AtomicBool::new(false);
        let mut calls = 0;
        let got = full_or_preview(raw, 6, small, &stopped, |_, _, _| {
            calls += 1;
            stopped.store(true, Ordering::Relaxed);
            Err("raw".into())
        });
        assert_eq!((got.map(drop), calls), (Err("raw".into()), 1));
        let large = (20_000, 100);
        assert_eq!(run(large, small, true, true), (Ok(true), vec![second]));
        assert_eq!(
            run(large, Some(large), true, true),
            (Err(TOO_LARGE.into()), vec![])
        );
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
                    raw: false,
                },
                Version {
                    seq: 1,
                    name: "IMG_1_edit.jpg".into(),
                    raw: false,
                },
                Version {
                    seq: 2,
                    name: "IMG_1.dng".into(),
                    raw: true,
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

    /// VIEW-028: a slideshow goes through all pictures or only through the selected ones, and starts again at its end. The
    /// pictures around the shown one are the ones of the slideshow. Control: without it, the last picture is the end.
    #[test]
    fn a_slideshow_goes_around() {
        let mut v = Viewer::default();
        v.open(8, 10);
        v.set_round(Some(Round::All));
        let mut seen = Vec::new();
        for _ in 0..3 {
            assert!(v.step(1, 10).is_some());
            seen.push(v.pos().unwrap());
        }
        assert_eq!(seen, [9, 0, 1]);
        assert_eq!(v.near(10, false)[..4], [2, 0, 3, 9]);
        v.step(-1, 10);
        v.step(-1, 10);
        assert_eq!((v.pos(), v.place(10)), (Some(9), Some((9, 10))));

        v.open(2, 10);
        v.set_round(Some(Round::Of(vec![2, 5, 7])));
        let mut seen = Vec::new();
        for _ in 0..3 {
            v.step(1, 10);
            seen.push((v.pos().unwrap(), v.place(10).unwrap()));
        }
        assert_eq!(seen, [(5, (1, 3)), (7, (2, 3)), (2, (0, 3))]);
        assert_eq!(v.near(10, false), [5, 7, 2]);

        // One picture has no other one.
        v.set_round(Some(Round::Of(vec![2])));
        assert_eq!(v.step(1, 10), None);
        assert_eq!(v.near(10, false), [2]);

        v.set_round(None);
        v.open(9, 10);
        assert_eq!(v.step(1, 10), None);
        v.set_round(Some(Round::All));
        v.close();
        v.open(9, 10);
        assert_eq!(v.step(1, 10), None, "the close ends the slideshow");
    }

    /// VIEW-028: the time of a picture starts when no better one comes: a neighbour picture, the full image, an error or a
    /// video. A thumbnail and a stored preview are not enough.
    #[test]
    fn a_picture_is_settled_when_no_better_one_comes() {
        let mut v = Viewer::default();
        let r = v.open(0, 2).unwrap();
        v.image_done(r, false, Ok(thumb(30)));
        v.details_done(r, Some(details()));
        v.image_done(r, false, Err("no preview".into()));
        assert!(!v.is_settled());
        v.image_done(r, true, Ok(thumb(300)));
        assert!(v.is_settled());

        let r = v.step(1, 2).unwrap();
        assert!(!v.is_settled(), "the next picture");
        v.image_done(r, false, Ok(thumb(30)));
        v.image_done(r, true, Err("damaged".into()));
        assert!(v.is_settled(), "the thumbnail stays");

        v.step(-1, 2);
        assert!(v.show_neighbour([1; 32], thumb(100)));
        assert!(v.is_settled());

        let r = v.step(1, 2).unwrap();
        let video = Details {
            video: true,
            ..details()
        };
        v.details_done(r, Some(video));
        assert!(v.is_settled());

        let r = v.step(-1, 2).unwrap();
        v.details_done(r, None);
        assert!(v.is_settled(), "the item is gone");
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

    /// VIEW-014: the stored preview takes the place of the thumbnail, and a thumbnail that comes after it changes nothing.
    /// Then the full image comes.
    #[test]
    fn a_late_thumbnail_does_not_replace_the_stored_preview() {
        let mut v = Viewer::default();
        let r = v.open(0, 2).unwrap();
        v.details_done(r, Some(details()));
        assert!(v.image_done(r, false, Ok(thumb(2))));
        assert!(v.image_done(r, false, Ok(thumb(7))));
        assert!(!v.image_done(r, false, Ok(thumb(2))), "a late thumbnail");
        assert_eq!(v.image().unwrap().width, 7);
        // The full image counts, also when it is smaller.
        assert!(v.image_done(r, true, Ok(thumb(5))));
        assert_eq!(v.label(), "Photo, IMG_1.jpg, full image");
    }

    /// A stored preview is good for a view with at most its pixels. A photo below the edge has no more pixels.
    #[test]
    fn a_stored_preview_covers_a_view() {
        assert!(covers((2560, 1920), 2560, (2560, 1440)));
        assert!(!covers((2560, 1920), 2560, (3840, 2160)));
        assert!(covers((2000, 1500), 2560, (3840, 2160)), "a small photo");
        assert!(covers((3840, 2880), 3840, (5120, 2880)), "a 5K view");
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
        let (photo, image) = (v.photo(), v.image_generation());
        assert!(v.image_done(r, true, Ok(thumb(8))));
        assert_eq!(v.label(), "Photo, IMG_1.jpg, full image");
        assert!(v.photo() == photo && v.image_generation() != image);
        assert!(!v.image_done(r, false, Ok(thumb(2))), "a late thumbnail");
        assert_eq!(v.image().unwrap().width, 8);
        let r = v.step(-1, 2).unwrap();
        assert_eq!(v.photo(), 0);
        v.image_done(r, false, Ok(thumb(2)));
        assert!(v.photo() > photo, "another photo");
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

    /// The lines that the panel shows for `d`, with an empty line between two cards.
    fn panel_of(d: Details, private: bool) -> Vec<String> {
        let mut v = Viewer {
            private,
            ..Viewer::default()
        };
        let r = v.open(0, 1).unwrap();
        assert_eq!(v.panel(), None, "the old lines stay until the details come");
        v.details_done(r, Some(d));
        let cards = v.panel().unwrap().into_iter().filter_map(|c| {
            let lines = c.into_iter().filter(|l| !l.1.is_empty());
            let lines: Vec<_> = lines.map(|(k, v)| format!("{k}: {v}")).collect();
            (!lines.is_empty()).then_some(lines)
        });
        cards.collect::<Vec<_>>().join(&String::new())
    }

    fn file(path: &str) -> Option<vernicia_core::grid::FileRef> {
        Some(vernicia_core::grid::FileRef {
            rel_path: path.into(),
            sha256: [0; 32],
            size: 1,
            mtime_ns: 0,
        })
    }

    /// VIEW-022: the panel has each value of the fixture in its card, and no line for a value that the photo does not have.
    /// The versions show only for more than one file, and the one that shows has the mark.
    #[test]
    fn the_panel_has_the_values() {
        let mut v = Viewer::default();
        assert_eq!(v.panel(), Some(vec![]), "a closed viewer");
        let r = v.open(0, 1).unwrap();
        v.details_done(r, None);
        assert_eq!(v.panel(), Some(vec![]), "an item that is gone");

        let full = Details {
            file: file("2024/05/17/IMG_1.jpg"),
            lens: Some("Fixture 23 mm".into()),
            ..details()
        };
        let all = [
            "File: IMG_1.jpg",
            "Folder: 2024 / 05 / 17",
            "",
            "Edit: IMG_1_edit.jpg",
            "RAW: IMG_1.dng",
            "Original: IMG_1.jpg (shown)",
            "",
            "Taken: 05/17/2024 01:01:02",
            "Position: 25.03390, 121.56450",
            "",
            "Camera: Samsung SM-S918B",
            "Lens: Fixture 23 mm",
            "Exposure: 1/250 s · f/1.8 · ISO 100 · 6 mm",
            "",
            "Image Size: 4000 × 3000 (12 MP)",
            "Format: JPEG",
            "File Size: 2.5\u{a0}MB",
        ];
        assert_eq!(panel_of(full.clone(), false), all);

        // A file with no folder, and a folder with a cut.
        let folder = |path: &str, private| {
            let d = Details {
                file: file(path),
                ..Details::default()
            };
            panel_of(d, private).join("|")
        };
        assert_eq!(folder("a.jpg", false), "Folder: Library Folder");
        assert_eq!(folder("a.jpg", true), "", "the locked view");
        // A file of the trash that the library does not know.
        assert_eq!(folder("/x/y/a.jpg", false), "Folder: /x/y");
        assert_eq!(folder("/a.jpg", false), "Folder: /");
        let long = |n| "x".repeat(n);
        let of = |n| folder(&format!("{}/a.jpg", long(n)), false);
        assert_eq!(of(257), format!("Folder: {}…", long(256)));
        assert_eq!(of(256), format!("Folder: {}", long(256)), "control");

        // The path of the locked view is the one of the encrypted file.
        let locked: Vec<_> = all
            .into_iter()
            .filter(|l| !l.starts_with("Folder"))
            .collect();
        assert_eq!(panel_of(full.clone(), true), locked);

        let video = Details {
            video: true,
            seconds: Some(84),
            name: "VID_1.mp4".into(),
            exposure_time: None,
            f_number: None,
            iso: None,
            focal_length: None,
            lens: None,
            position: None,
            versions: full.versions[..1].to_vec(),
            ..full.clone()
        };
        let want = [
            "File: VID_1.mp4",
            "Folder: 2024 / 05 / 17",
            "",
            "Taken: 05/17/2024 01:01:02",
            "Length: 1:24",
            "",
            "Camera: Samsung SM-S918B",
            "",
            "Video Size: 4000 × 3000",
            "Format: MP4",
            "File Size: 2.5\u{a0}MB",
        ];
        assert_eq!(panel_of(video, false), want);

        // Little data: the other cards do not show.
        let bare = Details {
            name: "scan.png".into(),
            capture_ts: Some(0),
            width: Some(1240),
            height: Some(1754),
            ..Details::default()
        };
        let want = [
            "File: scan.png",
            "",
            "File Time (no capture date): 01/01/1970 00:00:00",
            "",
            "Image Size: 1240 × 1754 (2.2 MP)",
            "Format: PNG",
        ];
        assert_eq!(panel_of(bare, false), want);
        // A capture time outside the range of the probe check (`item::details` gives `None`).
        assert!(panel_of(Details::default(), false).is_empty());
    }

    /// VIEW-022: two versions with the name of the file that shows get no mark. A RAW file has its ending as the format, and
    /// an ending that vernicia does not know gives no line.
    #[test]
    fn the_versions_and_the_format_by_name() {
        let version = |seq, name: &str, raw| Version {
            seq,
            name: name.into(),
            raw,
        };
        let of = |name: &str, versions: Vec<Version>| {
            let name = name.into();
            let d = Details {
                name,
                versions,
                ..Details::default()
            };
            panel_of(d, false).join("|")
        };
        let two = |a, b| vec![version(0, a, false), version(1, b, false)];
        assert_eq!(
            of("a.jpg", two("a.jpg", "a.jpg")),
            "File: a.jpg||Edit: a.jpg|Original: a.jpg||Format: JPEG"
        );
        assert_eq!(
            of("b.jpg", two("a.jpg", "b.jpg")),
            "File: b.jpg||Edit: b.jpg (shown)|Original: a.jpg||Format: JPEG",
            "control"
        );
        // Many versions: the first lines, and the one that shows.
        for (shown, last) in [(0, "Original: 0.jpg (shown)"), (99, "Edit: 80.jpg")] {
            let name = |i| format!("{i}.jpg");
            let all = (0..100).map(|i| version(i, &name(i), false));
            let lines = of(&name(shown), all.collect());
            let lines: Vec<_> = lines.split('|').skip(2).take(21).collect();
            assert_eq!((lines[1], lines[19], lines[20]), ("Edit: 98.jpg", last, ""));
        }
        let raw = |name| of(name, vec![version(0, name, true)]);
        assert_eq!(raw("c.NEF"), "File: c.NEF||Format: NEF");
        assert_eq!(of("c.backup", vec![]), "File: c.backup");
        assert_eq!(of("jpg", vec![]), "File: jpg");
    }

    /// B7: a text of the database shows at most 256 characters. Each control, format, bidirectional, blank and
    /// private use character becomes U+FFFD. A run of more than 8 combining marks gives no text: the panel has no line
    /// for it. Control: a plain name and a run of 8 marks pass.
    #[test]
    fn database_texts_are_cleaned() {
        assert_eq!(text("a\u{202E}b\nc").unwrap(), "a\u{FFFD}b\u{FFFD}c");
        assert_eq!(text("a\u{E000}b\u{3164}").unwrap(), "a\u{FFFD}b\u{FFFD}");
        assert_eq!(text(&"x".repeat(1000)).unwrap().chars().count(), 256);
        let marks = |n| format!("a{}", "\u{301}".repeat(n));
        assert_eq!(text(&marks(9)), None);
        assert_eq!(text(&marks(8)), Some(marks(8)), "control");
        assert_eq!(text("IMG_1.jpg").unwrap(), "IMG_1.jpg", "control");
        let version = |seq, name: &str| Version {
            seq,
            name: name.into(),
            raw: true,
        };
        let d = Details {
            name: "a.x\u{202E}y".into(),
            camera: Some("Cam\u{E000}".into()),
            lens: Some(marks(20)),
            file: file("20\u{202E}24/a.jpg"),
            versions: vec![version(0, "a.x\u{202E}y"), version(1, "b\n.dng")],
            ..Details::default()
        };
        let want = [
            "File: a.x\u{FFFD}y",
            "Folder: 20\u{FFFD}24",
            "",
            "RAW: b\u{FFFD}.dng",
            "Original: a.x\u{FFFD}y (shown)",
            "",
            "Camera: Cam\u{FFFD}",
        ];
        assert_eq!(panel_of(d, false), want);
        let d = Details {
            name: marks(20),
            file: file(&format!("{}/a.jpg", marks(20))),
            ..Details::default()
        };
        assert!(panel_of(d, false).is_empty());
    }

    /// VIEW-026: a ready picture stays for a new view when it has the size for it: as high as both views, or an original that
    /// is smaller than both. Control: each other picture loads again.
    #[test]
    fn a_picture_that_fits_the_new_view_does_not_load_again() {
        let fits = |t: (u32, u32), from, to| {
            let image = Some(([0; 32], thumb2(t.0, t.1)));
            Ready { view: from, image }.fits(to)
        };
        let (small, wide) = ((800, 600), (1100, 600));
        for image in [
            (3000, 4000),
            (4000, 3000),
            (6000, 4000),
            (700, 500),
            (900, 500),
        ] {
            for (from, to) in [(small, wide), (wide, small), (small, (800, 500))] {
                let (old, new) = (neighbour_size(image, from), neighbour_size(image, to));
                assert_eq!(fits(old, from, to), old == new, "{image:?} {from:?} {to:?}");
            }
        }
        // The long side of a neighbour picture has a limit, so this one is no small original.
        let large = ((5000, 3000), (4500, 2900));
        let t = neighbour_size((8000, 2000), large.0);
        assert!(t.0 == PRELOAD_EDGE && fits(t, large.0, large.1));
        assert!(!fits((PRELOAD_EDGE, 10), large.0, (3000, 2900)));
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
        assert_eq!(v.zoom().size(view, (2000.0, 1000.0)), None);
        assert!(v.zoom_act(Action::ZoomIn, view));
        assert_eq!(v.zoom().percent(), 125);
        assert_eq!(v.zoom().size(view, (2000.0, 1000.0)), Some((1250.0, 625.0)));
        assert!(
            v.label().ends_with("full image, zoom 125 % of the fit"),
            "{}",
            v.label()
        );
        assert!(v.zoom().pans());
        for _ in 0..40 {
            v.zoom_act(Action::ZoomIn, view);
        }
        assert_eq!(v.zoom().percent(), 1600, "8 screen pixels for each pixel");
        assert!(!v.zoom_act(Action::ZoomIn, view));
        assert!(v.zoom_act(Action::ZoomOut, view));
        assert_eq!(v.zoom().percent(), 1280);
        assert!(v.zoom_act(Action::ZoomFit, view));
        assert!(v.zoom().is_fit() && !v.zoom().pans());
        assert!(v.label().ends_with("full image"));
        // Below the fit: down to 10 percent of the pixels, which is a fifth of this fit. Nothing pans.
        let real = (2000.0, 1000.0);
        assert!(v.zoom_act(Action::ZoomOut, view));
        assert_eq!(v.zoom().part(view, real), 0.8);
        assert_eq!(v.zoom().size(view, real), None);
        assert!(!v.zoom().pans() && !v.zoom().is_fit());
        assert!(v.label().ends_with("full image, zoom 80 % of the fit"));
        assert!(v.zoom_act(Action::ZoomIn, view));
        assert!(v.zoom().is_fit(), "the exact fit");
        for _ in 0..40 {
            v.zoom_act(Action::ZoomOut, view);
        }
        assert_eq!(v.zoom().part(view, real), 0.2);
        assert!(!v.zoom_act(Action::ZoomOut, view));
        assert_eq!(v.zoom().part((100.0, 50.0), real), 1.0, "a smaller view");
        v.zoom_act(Action::ZoomFit, view);
        assert!(v.zoom().is_fit());
        v.zoom_act(Action::ZoomIn, view);
        v.step(1, 2);
        assert!(v.zoom().is_fit(), "a new item starts at the fit");
        // A small image: the fit already shows more than 8 screen pixels for each pixel.
        let r = v.step(-1, 2).unwrap();
        v.image_done(r, true, Ok(thumb2(10, 5)));
        assert!(!v.zoom_act(Action::ZoomIn, view));
        // A photo with 5 percent at the fit gets no smaller.
        let r = v.step(1, 2).unwrap();
        v.image_done(r, true, Ok(thumb2(20_000, 10)));
        assert!(!v.zoom_act(Action::ZoomOut, view));
    }

    /// VIEW-030: 100 percent is one pixel of the full image on one pixel of the display, also while a smaller image shows and
    /// on a display with a scale. A number of the database that is too large gives no huge picture.
    #[test]
    fn the_scale_counts_the_pixels_of_the_photo() {
        let mut v = Viewer::default();
        let r = v.open(0, 1).unwrap();
        let view = (1000.0, 1000.0);
        assert_eq!((v.real(), v.percent(view)), (None, Percent::Unknown));
        v.image_done(r, false, Ok(thumb2(200, 100)));
        assert_eq!(v.percent(view), Percent::Unknown, "only a small image");
        let mut d = details();
        // The stored size of an upright photo.
        (d.width, d.height) = (Some(1000), Some(2000));
        v.details_done(r, Some(d.clone()));
        assert_eq!(v.real(), Some((2000.0, 1000.0)));
        assert_eq!(v.percent((1000.0, 1000.0)), Percent::Of(50.0, 50.0));
        v.scale = 2.0;
        assert_eq!(v.real(), Some((1000.0, 500.0)));
        v.image_done(r, true, Ok(thumb2(2000, 1000)));
        assert_eq!(v.real(), Some((1000.0, 500.0)));
        assert!(v.zoom_act(Action::ZoomOut, view));
        assert_eq!(v.percent(view), Percent::Of(80.0, 100.0));
        let video = v.open(0, 1).unwrap();
        d.video = true;
        v.details_done(video, Some(d.clone()));
        assert_eq!(v.percent(view), Percent::Without, "a video");
        d.video = false;
        v.close();
        assert_eq!(v.percent(view), Percent::Without);
        let r = v.open(0, 1).unwrap();
        v.image_done(r, false, Ok(thumb2(200, 100)));
        d.width = Some(u32::MAX.into());
        v.details_done(r, Some(d));
        assert_eq!(v.real(), Some((LONGEST / 2.0, LONGEST / 4.0)));
        // No picture shows: the number of the picture before goes.
        let r = v.open(0, 1).unwrap();
        v.details_done(r, Some(details()));
        v.image_done(r, false, Err("damaged".into()));
        assert_ne!(v.percent(view), Percent::Without, "the full image can come");
        v.image_done(r, true, Err("damaged".into()));
        assert_eq!(v.percent(view), Percent::Without, "no image");
        let r = v.open(0, 1).unwrap();
        v.details_done(r, None);
        assert_eq!(v.percent(view), Percent::Without, "no item");
    }

    /// VIEW-030: the point under the pointer stays at its place in a wheel and between the fingers of a pinch, also near a corner.
    /// It leaves its place only when the picture gets an edge in the view. Control: a key keeps the center.
    #[test]
    fn the_zoom_keeps_the_point_under_the_pointer() {
        let (view, image) = ((1000.0, 500.0), (2000.0, 1000.0));
        // The point of the image at `at`, as a part of its sides.
        let point = |z: &Zoom, at: (f64, f64)| {
            let (w, h) = z.size(view, image).unwrap_or(view);
            (
                (z.value(0, w, view.0) + at.0) / w,
                (z.value(1, h, view.1) + at.1) / h,
            )
        };
        let near = |a: (f64, f64), b: (f64, f64)| {
            assert!(
                (a.0 - b.0).abs() < 1e-9 && (a.1 - b.1).abs() < 1e-9,
                "{a:?} {b:?}"
            );
        };
        for at in [(200.0, 100.0), (0.0, 0.0), (999.0, 499.0), (500.0, 499.0)] {
            let mut z = Zoom::default();
            let want = point(&z, at);
            // Part steps, back, and past the largest zoom.
            for by in [1.25, 1.25_f64.powf(0.1), 2.0, 0.7, 100.0, 1.0 / 3.0] {
                z.at(by, at, at, view, Some(image));
                assert!(z.pans());
                near(point(&z, at), want);
            }
            z.at(0.001, at, at, view, Some(image));
            assert_eq!((z.part(view, image), z.center), (0.2, (0.5, 0.5)));
            assert!(!z.at(0.8, at, at, view, Some(image)), "nothing below it");
            // From a small picture, a point outside it gives the point at its edge.
            z.at(10.0, at, at, view, Some(image));
            let to = point(&z, at);
            assert!(z.pans() && (0.0..=1.0).contains(&to.0), "{to:?}");
            z.at(0.5, at, at, view, Some(image));
            assert_eq!(z, Zoom::default(), "the fit");
            for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
                assert!(!z.at(bad, at, at, view, Some(image)));
            }
        }
        // Even steps: ten parts of a notch are one notch.
        let (mut one, mut ten) = (Zoom::default(), Zoom::default());
        one.at(ZOOM_STEP, (9.0, 9.0), (9.0, 9.0), view, Some(image));
        for _ in 0..10 {
            ten.at(
                ZOOM_STEP.powf(0.1),
                (9.0, 9.0),
                (9.0, 9.0),
                view,
                Some(image),
            );
        }
        assert!((one.factor - ten.factor).abs() < 1e-9);
        // The fingers move while they pinch, also with no change of their distance.
        let mut z = Zoom::default();
        z.at(4.0, (500.0, 250.0), (500.0, 250.0), view, Some(image));
        let want = point(&z, (500.0, 250.0));
        assert!(z.at(1.0, (500.0, 250.0), (400.0, 300.0), view, Some(image)));
        near(point(&z, (400.0, 300.0)), want);
        // An upright picture is in the middle until it is as wide as the view.
        let mut z = Zoom::default();
        z.at(
            1.25,
            (900.0, 0.0),
            (900.0, 0.0),
            view,
            Some((500.0, 1000.0)),
        );
        assert_eq!(z.center.0, 0.5);
        assert_eq!(z.value(1, 625.0, 500.0), 0.0);
        // Control.
        let mut z = Zoom::default();
        z.act(Action::ZoomIn, view, Some(image));
        assert_eq!(z.center, (0.5, 0.5));
    }

    /// The largest zoom of a small view stays at 8 screen pixels for each image pixel when the view grows: the size
    /// takes the scale of the current view. A view that grows past 8 screen pixels gives the fit size. Control: the
    /// small view keeps its size.
    #[test]
    fn a_larger_view_keeps_the_zoom_limit() {
        let image = (1000.0, 1000.0);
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
