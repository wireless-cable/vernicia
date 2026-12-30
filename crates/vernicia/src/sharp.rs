//! The picture of the viewer (VIEW-021, VIEW-023): one paintable from the first image of a photo to its full image.
//!
//! The first draw of a texture copies its pixels on the UI thread. For 24 megapixels, this takes longer than ten frames.
//! Thus the smaller image of the photo, `base`, stays on the screen as long as it has the pixels for it. When a zoom or
//! a larger view needs more, the full image comes in tiles: only the visible ones, and few new ones in each frame.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;

use adw::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_viewmodel::grid::Thumb;

use crate::thumb::texture;

/// The width and the height of a tile in pixels of the image. A tile has less than 1 MiB: GTK then copies it in memory that
/// the heap has. A larger block comes from the kernel (`free_large_blocks`), and it waits when another thread frees one.
const TILE: (u32, u32) = (448, 432);
/// A tile goes this far into the ones around it, in pixels of the image. A scaled-down picture mixes the pixels around a
/// place, also at the edge of a tile.
const OVER: u32 = 32;
/// About the longer side of the image that shows before the first tiles when there is no smaller image.
const FIRST: u32 = 512;
/// The new tiles of a frame. Their copy takes about 3 ms.
const EACH_FRAME: usize = 4;
/// Tiles in this distance around the view load too, in pixels of the image. A pan then finds them ready.
const AROUND: f32 = 256.0;

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Sharp {
        /// The widget that shows it. Its place in the view tells which tiles are visible.
        pub picture: glib::WeakRef<gtk::Picture>,
        /// The number of the photo (`GridModel::viewer_photo`).
        pub photo: Cell<u64>,
        pub base: RefCell<Option<gdk::Texture>>,
        /// The pixels of the last image that the model gave.
        pub pixels: RefCell<Option<glib::Bytes>>,
        pub full: RefCell<Option<Thumb>>,
        /// How much smaller than its place it draws itself, in the middle: 0 is not smaller, 0.9 leaves a tenth.
        pub less: Cell<f64>,
        /// The tiles that the GPU has, by column and row.
        pub tiles: RefCell<HashMap<(u32, u32), gdk::Texture>>,
        /// The image of the next step, with its pixels. The GPU gets it while nothing moves.
        pub ahead: RefCell<Option<(glib::Bytes, gdk::Texture)>>,
        /// The tiles show. Until all tiles of the view are there, only `base` shows: the picture changes one time.
        pub sharp: Cell<bool>,
        pub waits: Cell<bool>,
        /// The answer of [`Sharp::display`] in a test.
        #[cfg(all(test, feature = "uitest"))]
        pub fixed: Cell<Option<(f32, [f32; 2])>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Sharp {
        const NAME: &'static str = "VerniciaSharp";
        type Type = super::Sharp;
        type Interfaces = (gdk::Paintable,);
    }

    impl ObjectImpl for Sharp {}

    impl PaintableImpl for Sharp {
        fn intrinsic_width(&self) -> i32 {
            self.size().0 as i32
        }

        fn intrinsic_height(&self) -> i32 {
            self.size().1 as i32
        }

        fn snapshot(&self, snapshot: &gdk::Snapshot, w: f64, h: f64) {
            let place = graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
            let snapshot = snapshot.downcast_ref::<gtk::Snapshot>();
            let snapshot = snapshot.expect("GTK draws with its own snapshot");
            let small = self.obj().place(&place);
            let all = graphene::Rect::new(0.0, 0.0, small.width(), small.height());
            snapshot.save();
            snapshot.translate(&small.top_left());
            self.draw(snapshot, &all, &small);
            snapshot.restore();
        }
    }

    impl Sharp {
        /// Draws the picture with the size of `all`. `small` is its place in the paintable.
        fn draw(&self, snapshot: &gtk::Snapshot, all: &graphene::Rect, small: &graphene::Rect) {
            let view = self.view(all);
            // The draw of some pixels copies the texture to the GPU, also when its place is out of view. GSK draws nothing when
            // no whole pixel is in the clip or the opacity is 0. This opacity is too small for a display. A size below half of
            // the texture makes mipmaps too, which take as long as the copy.
            let copy = |t: &gdk::Texture, view: &graphene::Rect, w: f32, h: f32| {
                let c = view.center();
                let at = |w, h| graphene::Rect::new(c.x(), c.y(), w, h);
                snapshot.push_opacity(0.0001);
                snapshot.push_clip(&at(4.0, 4.0));
                snapshot.append_texture(t, &at(w, h));
                snapshot.pop();
                snapshot.pop();
            };
            let base = self.base.borrow();
            if let (Some(view), Some((_, t)), Some(_)) = (&view, &*self.ahead.borrow(), &*base) {
                copy(t, view, all.width(), all.height());
            }
            let full = self.full.borrow();
            let full = full.as_ref().filter(|f| self.needs(f, all));
            let Some(full) = full else {
                self.tiles.take();
                self.sharp.set(false);
                if let Some(b) = &*base {
                    snapshot.append_texture(b, all);
                }
                return;
            };
            let mut tiles = self.tiles.borrow_mut();
            let mut left = 0;
            // With no view, another picture took the place of this one, which now only leaves the screen.
            if let Some(view) = &view {
                let wanted = wanted(full, all, view);
                tiles.retain(|t, _| wanted.contains(t));
                let mut missing: Vec<_> = wanted
                    .into_iter()
                    .filter(|t| !tiles.contains_key(t))
                    .collect();
                let later = missing.split_off(missing.len().min(EACH_FRAME));
                left = later.len();
                for at in missing {
                    let tile = cut(full, at);
                    // With mipmaps: else a zoom out makes them for all tiles in one frame.
                    copy(&tile, view, 4.0, 4.0);
                    tiles.insert(at, tile);
                }
                if left == 0 && !tiles.is_empty() {
                    self.sharp.set(true);
                }
            }
            // A transparent image must not show two times, so `base` goes when it is not necessary.
            let complete = self.sharp.get() && view.is_some() && left == 0 && !tiles.is_empty();
            if let Some(b) = base.as_ref().filter(|_| !complete) {
                snapshot.append_texture(b, all);
            }
            if self.sharp.get() {
                let display = self.display(small);
                for (&at, tile) in tiles.iter() {
                    snapshot.push_clip(&part(full, at, all, display));
                    snapshot.append_texture(tile, &place(full, at, all));
                    snapshot.pop();
                }
            }
            if left > 0 && !self.waits.replace(true) {
                let weak = self.obj().downgrade();
                // After this frame: a draw during a draw does not count.
                glib::idle_add_local_once(move || {
                    if let Some(p) = weak.upgrade() {
                        p.imp().waits.set(false);
                        p.invalidate_contents();
                    }
                });
            }
        }

        fn size(&self) -> (u32, u32) {
            if let Some(f) = &*self.full.borrow() {
                return (f.width, f.height);
            }
            let base = self.base.borrow();
            base.as_ref()
                .map_or((0, 0), |b| (b.width() as u32, b.height() as u32))
        }

        /// `base` has fewer pixels than the place `all` on the display, and `full` has more. The place of a picture and the size
        /// of a neighbour picture round in different ways: 2 pixels do not count.
        fn needs(&self, full: &Thumb, all: &graphene::Rect) -> bool {
            let picture = self.picture.upgrade();
            let surface = picture.and_then(|p| p.native()?.surface());
            let side = f64::from(all.width().max(all.height()));
            let side = side * surface.map_or(1.0, |s| s.scale());
            self.base.borrow().as_ref().is_some_and(|b| {
                let has = b.width().max(b.height());
                has < full.width.max(full.height) as i32 && f64::from(has + 2) < side
            })
        }

        /// The pixels of the display for each unit of the window, and the place of the picture on the display. `small` is its
        /// place in the paintable.
        fn display(&self, small: &graphene::Rect) -> (f32, [f32; 2]) {
            #[cfg(all(test, feature = "uitest"))]
            if let Some((scale, [x, y])) = self.fixed.get() {
                return (scale, [x + small.x() * scale, y + small.y() * scale]);
            }
            let place = || {
                let picture = self.picture.upgrade()?;
                let native = picture.native()?;
                let at = picture.compute_point(&native, &graphene::Point::zero())?;
                let (x, y) = native.surface_transform();
                let scale = native.surface()?.scale() as f32;
                // As GtkPicture: in the middle, at a whole unit.
                let side = |widget: i32, size: f32, off: f32| {
                    ((widget as f32 - (size + 2.0 * off).ceil()) / 2.0).trunc() + off
                };
                Some((
                    scale,
                    [
                        (at.x() + x as f32 + side(picture.width(), small.width(), small.x()))
                            * scale,
                        (at.y() + y as f32 + side(picture.height(), small.height(), small.y()))
                            * scale,
                    ],
                ))
            };
            place().unwrap_or((1.0, [0.0; 2]))
        }

        /// The visible part of the place `all`. `None` when the widget shows another picture.
        fn view(&self, all: &graphene::Rect) -> Option<graphene::Rect> {
            let picture = self.picture.upgrade()?;
            let shown = picture.paintable()?;
            if &shown != self.obj().upcast_ref::<gdk::Paintable>() {
                return None;
            }
            let scroll = picture.ancestor(gtk::ScrolledWindow::static_type());
            let scroll = scroll.and_downcast::<gtk::ScrolledWindow>()?;
            // In a resize, the place of the picture gets the new pan one frame later than the scroll values.
            let (h, v) = (scroll.hadjustment(), scroll.vadjustment());
            let view = graphene::Rect::new(
                h.value() as f32,
                v.value() as f32,
                h.page_size() as f32,
                v.page_size() as f32,
            );
            // The widget has the picture in its middle.
            let side = |widget: i32, all: f32| (widget as f32 - all) / 2.0;
            let x = side(picture.width(), all.width());
            let y = side(picture.height(), all.height());
            Some(
                view.offset_r(-x, -y)
                    .intersection(all)
                    .unwrap_or_else(graphene::Rect::zero),
            )
        }
    }
}

/// The tiles of `full` in and around the part `view` of its place `all`.
fn wanted(full: &Thumb, all: &graphene::Rect, view: &graphene::Rect) -> Vec<(u32, u32)> {
    if view.width() <= 0.0 || view.height() <= 0.0 {
        return Vec::new();
    }
    let range = |from: f32, len: f32, all: f32, pixels: u32, side: u32| {
        let scale = pixels as f32 / all;
        let last = (pixels - 1) / side;
        let tile = |at: f32| (at.max(0.0) as u32 / side).min(last);
        tile(from * scale - AROUND)..=tile((from + len) * scale + AROUND)
    };
    let columns = range(view.x(), view.width(), all.width(), full.width, TILE.0);
    let rows = range(view.y(), view.height(), all.height(), full.height, TILE.1);
    rows.flat_map(|y| columns.clone().map(move |x| (x, y)))
        .collect()
}

/// The first pixel and the size of the tile `at` of `full`, with its pixels in the tiles around it.
fn span(full: &Thumb, at: (u32, u32)) -> [u32; 4] {
    let side = |at: u32, tile: u32, all: u32| {
        let from = (at * tile).saturating_sub(OVER);
        (from, (at * tile + tile + OVER).min(all) - from)
    };
    let (x, w) = side(at.0, TILE.0, full.width);
    let (y, h) = side(at.1, TILE.1, full.height);
    [x, y, w, h]
}

/// The tile `at` of `full`. It uses the memory of `full`.
fn cut(full: &Thumb, at: (u32, u32)) -> gdk::Texture {
    let [x, y, w, h] = span(full, at);
    let stride = full.width as usize * 4;
    let start = y as usize * stride + x as usize * 4;
    let end = start + (h as usize - 1) * stride + w as usize * 4;
    let pixels = glib::Bytes::from_bytes(&full.pixels, start..end);
    texture(&Thumb::from_bytes(w, h, pixels), stride)
}

/// The place of the tile `at` when `full` has the place `all`.
fn place(full: &Thumb, at: (u32, u32), all: &graphene::Rect) -> graphene::Rect {
    let [x, y, w, h] = span(full, at);
    let (sx, sy) = (
        all.width() / full.width as f32,
        all.height() / full.height as f32,
    );
    graphene::Rect::new(x as f32 * sx, y as f32 * sy, w as f32 * sx, h as f32 * sy)
}

/// The part of `all` that the tile `at` draws. Its edges are between two pixels of the `display` ([`imp::Sharp::display`]),
/// and the next tile starts there. Thus each pixel has the colour of one tile: a soft edge shows the background, and two
/// tiles on one pixel make a transparent picture too dark. The outer edges of the picture stay as they are.
fn part(
    full: &Thumb,
    at: (u32, u32),
    all: &graphene::Rect,
    (scale, origin): (f32, [f32; 2]),
) -> graphene::Rect {
    let side = |at: u32, tile: u32, pixels: u32, all: f32, origin: f32| {
        let edge = |pixel: u32| {
            let at = origin + pixel as f32 * all / pixels as f32 * scale;
            // A rounding error moves no edge by a pixel.
            ((at - 0.01).ceil() - origin) / scale
        };
        let from = if at == 0 { -1.0 } else { edge(at * tile) };
        let to = (at + 1) * tile;
        let to = if to >= pixels { all + 1.0 } else { edge(to) };
        (from, to - from)
    };
    let (x, w) = side(at.0, TILE.0, full.width, all.width(), origin[0]);
    let (y, h) = side(at.1, TILE.1, full.height, all.height(), origin[1]);
    graphene::Rect::new(x, y, w, h)
}

/// The same memory, not only the same pixels.
fn same(a: &glib::Bytes, b: &glib::Bytes) -> bool {
    a.as_ptr() == b.as_ptr() && a.len() == b.len()
}

fn all_of(image: &Thumb) -> gdk::Texture {
    texture(image, image.width as usize * 4)
}

/// A small image with some of the pixels of `full`. It takes the time of its own pixels, not of the ones of `full`.
fn first(full: &Thumb, bytes: &dyn Fn(Vec<u8>) -> glib::Bytes) -> Thumb {
    let step = (full.width.max(full.height) / FIRST).max(1) as usize;
    let (px, _) = full.pixels.as_chunks::<4>();
    let rows = px.chunks_exact(full.width as usize).step_by(step);
    let out: Vec<u8> = rows
        .flat_map(|row| row.iter().step_by(step).copied())
        .flatten()
        .collect();
    let side = |all: u32| all.div_ceil(step as u32);
    Thumb::from_bytes(side(full.width), side(full.height), bytes(out))
}

glib::wrapper! {
    pub struct Sharp(ObjectSubclass<imp::Sharp>) @implements gdk::Paintable;
}

impl Sharp {
    /// The first image of the photo with the number `photo`, for the widget `picture`. `full` tells that it is the full one.
    /// `bytes` makes the memory of a smaller copy: the locked view must be able to erase it.
    pub fn new(
        picture: &gtk::Picture,
        photo: u64,
        image: &Thumb,
        full: bool,
        bytes: &dyn Fn(Vec<u8>) -> glib::Bytes,
    ) -> Self {
        let new: Self = glib::Object::new();
        let imp = new.imp();
        imp.picture.set(Some(picture));
        imp.photo.set(photo);
        imp.pixels.replace(Some(image.pixels.clone()));
        if full {
            imp.full.replace(Some(image.clone()));
            imp.base.replace(Some(all_of(&first(image, bytes))));
        } else {
            let old = picture.paintable().and_downcast::<Self>();
            let ahead = old.and_then(|p| p.imp().ahead.take());
            let ahead = ahead.filter(|(pixels, _)| same(pixels, &image.pixels));
            imp.base
                .replace(Some(ahead.map_or_else(|| all_of(image), |a| a.1)));
        }
        new
    }

    pub fn photo(&self) -> u64 {
        self.imp().photo.get()
    }

    /// This picture shows `image`.
    pub fn shows(&self, image: &Thumb) -> bool {
        let pixels = self.imp().pixels.borrow();
        pixels.as_ref().is_some_and(|p| same(p, &image.pixels))
    }

    /// Draws the picture as this part of its place, in the middle. 1 fills the place.
    pub fn set_part(&self, part: f64) {
        if self.imp().less.replace(1.0 - part) != 1.0 - part {
            self.invalidate_contents();
        }
    }

    /// The place of the picture when the paintable has the place `all`.
    pub fn place(&self, all: &graphene::Rect) -> graphene::Rect {
        let less = self.imp().less.get() as f32 / 2.0;
        all.inset_r(all.width() * less, all.height() * less)
    }

    /// The full image of the same photo.
    pub fn set_full(&self, image: &Thumb) {
        self.imp().pixels.replace(Some(image.pixels.clone()));
        self.imp().full.replace(Some(image.clone()));
        self.imp().tiles.take();
        self.invalidate_size();
        self.invalidate_contents();
    }

    /// The image that the next step probably shows.
    pub fn set_ahead(&self, image: Option<Thumb>) {
        let ahead = &self.imp().ahead;
        let old = ahead.borrow().as_ref().map(|a| a.0.clone());
        match (old, image) {
            (None, None) => {}
            (Some(old), Some(new)) if same(&old, &new.pixels) => {}
            (_, new) => {
                let new = new.map(|t| (t.pixels.clone(), all_of(&t)));
                ahead.replace(new);
                self.invalidate_contents();
            }
        }
    }

    /// It has the picture of the next step.
    #[cfg(all(test, feature = "uitest"))]
    pub fn has_ahead(&self) -> bool {
        self.imp().ahead.borrow().is_some()
    }

    /// The tiles that the GPU has, and if they show.
    #[cfg(all(test, feature = "uitest"))]
    pub fn tiles(&self) -> (usize, bool) {
        (self.imp().tiles.borrow().len(), self.imp().sharp.get())
    }
}

#[cfg(all(test, feature = "uitest"))]
pub mod tests {
    use super::*;
    use gtk::gsk;

    /// VIEW-030: the tiles show the same pixels as one texture of the full image, at each scale, with no line between them. It
    /// is the same for a transparent picture and for a part of a pixel at the edge. The first frame has no hole, also with no
    /// smaller image.
    pub fn the_tiles_have_no_lines_between_them() {
        let window = gtk::Window::new();
        window.set_default_size(900, 700);
        let (scroll, picture) = (gtk::ScrolledWindow::new(), gtk::Picture::new());
        scroll.set_child(Some(&picture));
        window.set_child(Some(&scroll));
        window.present();
        crate::tests::wait("the layout", &|| scroll.width() > 800);
        let gl = gsk::GLRenderer::new();
        let screen = gdk::Display::default().unwrap();
        gl.realize_for_display(&screen).unwrap();
        let renderers = [window.renderer().unwrap(), gl.clone().upcast()];

        // The size of the image, its place, the scale of the display, the place on the display, the opacity, and
        // the part of the place that it fills.
        let cases = [
            ((6000, 4000), (800.0, 533.3), 1.0, 0.0, 255, 1.0),
            ((6000, 4000), (800.0, 534.0), 1.5, 0.5, 255, 1.0),
            ((4000, 3000), (800.0, 600.0), 1.0, 0.0, 128, 1.0),
            ((4000, 3000), (601.0, 451.0), 2.0, 0.0, 128, 1.0),
            ((2000, 3000), (467.0, 700.0), 1.5, 0.5, 128, 1.0),
            ((3000, 2000), (3000.0, 2000.0), 1.0, 0.0, 128, 1.0),
            ((3000, 2000), (3750.0, 2500.0), 1.25, 0.25, 128, 1.0),
            ((1200, 900), (840.0, 630.0), 1.0, 0.0, 128, 1.0),
            ((6000, 4000), (800.0, 533.3), 1.0, 0.0, 128, 0.83),
            ((4000, 3000), (800.0, 600.0), 1.5, 0.5, 128, 0.9),
        ];
        let mut errors = Vec::new();
        for ((w, h), (wide, high), scale, off, alpha, part) in cases {
            let full = Thumb::new(w, h, [200, 200, 200, alpha].repeat((w * h) as usize));
            picture.set_size_request(wide as i32, high as i32);
            let sharp = Sharp::new(&picture, 1, &full, true, &glib::Bytes::from_owned);
            sharp.imp().fixed.set(Some((scale, [off; 2])));
            picture.set_paintable(Some(&sharp));
            let (x, y) = (scroll.hadjustment(), scroll.vadjustment());
            crate::tests::wait("the place", &|| {
                [(&x, wide), (&y, high)].iter().all(|(side, size)| {
                    (side.upper() - f64::trunc(*size).max(side.page_size())).abs() < 1.0
                })
            });
            let one = all_of(&full);
            for renderer in &renderers {
                // The part of the display that has the visible pixels.
                let area = graphene::Rect::new(0.0, 0.0, 850.0 * scale, 650.0 * scale);
                let render = |p: &gdk::Paintable| {
                    let s = gtk::Snapshot::new();
                    s.append_color(&gdk::RGBA::BLACK, &area);
                    s.translate(&graphene::Point::new(off, off));
                    s.scale(scale, scale);
                    // The one texture has no small place of its own.
                    let part = if p.is::<Sharp>() { 1.0 } else { part };
                    let less = (1.0 - part) / 2.0;
                    let corner = graphene::Point::new((wide * less) as f32, (high * less) as f32);
                    s.translate(&corner);
                    p.snapshot(&s, wide * part, high * part);
                    let t = renderer.render_texture(s.to_node().unwrap(), Some(&area));
                    let mut px = vec![0u8; (t.width() * t.height() * 4) as usize];
                    t.download(&mut px, t.width() as usize * 4);
                    (px, t.width() as usize)
                };
                let (should, width) = render(one.upcast_ref());
                let differs = |p: &Sharp, by: u8| {
                    let (is, _) = render(p.upcast_ref());
                    let (is, _) = is.as_chunks::<4>();
                    let pairs = is.iter().zip(should.as_chunks::<4>().0).enumerate();
                    let bad = pairs.filter(|(_, (a, b))| a[0].abs_diff(b[0]) > by);
                    bad.map(|(i, (a, b))| (i % width, i / width, a[0], b[0]))
                        .collect::<Vec<_>>()
                };
                let new = Sharp::new(&picture, 1, &full, true, &glib::Bytes::from_owned);
                new.imp().fixed.set(Some((scale, [off; 2])));
                new.set_part(part);
                picture.set_paintable(Some(&new));
                // The small image has other soft edges.
                let holes = differs(&new, 60).len();
                while !new.tiles().1 {
                    render(new.upcast_ref());
                }
                let bad = differs(&new, 3);
                if holes > should.len() / 400 || !bad.is_empty() {
                    let first = &bad[..bad.len().min(3)];
                    let bad = bad.len();
                    errors.push(format!(
                        "{w} x {h}, {scale}: {holes} holes, {bad} {first:?}"
                    ));
                }
            }
        }
        // Before a panic: GSK stops the process when a renderer goes that is not unrealized.
        gl.unrealize();
        assert!(errors.is_empty(), "{errors:#?}");
        window.destroy();
    }

    /// VLT-023: the textures of a picture and of its tiles have only zeros after the erase of its pixels. GTK can still draw
    /// them, and they show nothing.
    pub fn an_erased_picture_draws_nothing() {
        let list = vernicia_platform::pixels::Erase::default();
        let bytes = |px: Vec<u8>| list.keep(px, glib::Bytes::from_owned);
        let full = Thumb::from_bytes(1000, 900, bytes([200, 100, 50, 255].repeat(900_000)));
        let textures = [
            all_of(&full),
            cut(&full, (1, 1)),
            all_of(&first(&full, &bytes)),
        ];
        let window = gtk::Window::new();
        window.present();
        let gl = gsk::GLRenderer::new();
        gl.realize_for_display(&gdk::Display::default().unwrap())
            .unwrap();
        let renderers = [window.renderer().unwrap(), gl.clone().upcast()];
        let area = graphene::Rect::new(0.0, 0.0, 50.0, 40.0);
        let colours = |t: &gdk::Texture| {
            let mut px = vec![0u8; (t.width() * t.height() * 4) as usize];
            t.download(&mut px, t.width() as usize * 4);
            px.iter().any(|&b| b != 0)
        };
        assert!(textures.iter().all(colours), "control");
        // SAFETY: only this thread has the pixels, and no reference to them is alive.
        #[expect(unsafe_code)]
        unsafe {
            list.erase()
        };
        assert!(!textures.iter().any(colours));
        let after = textures.each_ref().map(|t| {
            renderers.each_ref().map(|r| {
                let s = gtk::Snapshot::new();
                s.append_texture(t, &area);
                colours(&r.render_texture(s.to_node().unwrap(), Some(&area)))
            })
        });
        gl.unrealize();
        window.destroy();
        assert_eq!(after, [[false; 2]; 3]);
    }

    /// The picture of the next step goes only to the picture that shows an image of the same model.
    #[test]
    fn a_picture_knows_its_image() {
        let image = || Thumb::new(2, 1, vec![7; 8]);
        let (a, b) = (image(), image());
        assert!(same(&a.pixels, &a.clone().pixels) && !same(&a.pixels, &b.pixels));
        // Each fifth pixel of 2560 x 5.
        let px: Vec<u8> = (0..2560 * 5u32).flat_map(u32::to_le_bytes).collect();
        let small = first(&Thumb::new(2560, 5, px), &glib::Bytes::from_owned);
        assert_eq!((small.width, small.height), (512, 1));
        assert_eq!(small.pixels[..8], [0, 0, 0, 0, 5, 0, 0, 0]);
        let odd = first(
            &Thumb::new(1025, 3, vec![0; 1025 * 3 * 4]),
            &glib::Bytes::from_owned,
        );
        let bytes = (odd.width * odd.height * 4) as usize;
        assert_eq!((odd.width, odd.height, odd.pixels.len()), (513, 2, bytes));
    }
}
