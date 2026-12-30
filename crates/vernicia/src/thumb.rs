//! The picture of one cell of the library grid: a widget with no children that draws the thumbnail itself.
//!
//! GtkGridView keeps about 33 rows of live cells. In each frame of a scroll GTK measures each of them, and each new row
//! gives a new style to many of them. Thus the count of widgets and of layout requests sets the time of a frame. A
//! `GtkPicture` asks for a new layout of the window when its image gets another size. The size of this widget depends only
//! on the font size, so a new image only draws.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::mem::ManuallyDrop;

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk, pango, prelude::*};
use gtk4 as gtk;
use vernicia_viewmodel::grid::{Marks, Thumb as Pixels};

/// The gap between two pictures. A cell has one half of it at each side of its picture.
pub const GAP: i32 = 4;

thread_local! {
    /// The size of the pictures of each grid, as a part of the normal one (VIEW-018).
    static SIZE: Cell<f64> = const { Cell::new(1.0) };
}

/// Sets the size of the pictures of each grid. The live cells need [`Thumb::resize`] then.
pub fn set_size(part: f64) {
    SIZE.set(part);
}

pub fn size() -> f64 {
    SIZE.get()
}

/// The size of the pictures that gives cells of `cell` pixels: the reverse of [`grid_cell`].
pub fn size_of(cell: i32, em: f32) -> f64 {
    f64::from(cell - GAP) / f64::from(em * 10.0)
}

/// The width and the height of a cell of a grid with the font size `em`: [`cell_size`] at the size of now.
pub fn grid_cell(em: f32) -> i32 {
    cell_size(em * SIZE.get() as f32)
}

/// The size of the marks on a picture of the size `part`, as a part of the normal one. They change less than the picture:
/// readable on a small one, and not much larger on a large one. It has steps of 1/16, so a small change of the size draws no
/// indicator again.
fn mark_size(part: f64) -> f32 {
    ((part.powf(0.4).min(1.5) * 16.0).round() / 16.0) as f32
}

/// The font size of `w` in pixels.
pub fn em(w: &impl IsA<gtk::Widget>) -> f32 {
    let font = w.pango_context().font_description();
    font.map_or(16.0, |f| f.size() as f32 / pango::SCALE as f32)
}

/// The width and the height of a cell of the normal size: a picture of 10 em and the gap. It is a multiple of 4, so at a
/// scale of 125 %, 150 % and 175 % each cell starts at a full pixel of the monitor, and all gaps are equal. The edge of a
/// picture itself can be at the half of such a pixel.
pub fn cell_size(em: f32) -> i32 {
    ((em * 10.0 + GAP as f32) / 4.0).round() as i32 * 4
}

/// The position and the size of an image of `tw` x `th` pixels that covers a widget of `width` x `height`: the image keeps
/// its shape, and its middle is in the middle of the widget. The rounding is the one of `GtkPicture`. The multiplication
/// comes first, so an image with the shape of the widget gets exactly the size of the widget.
pub fn cover(width: f32, height: f32, tw: f32, th: f32) -> (f32, f32, f32, f32) {
    let (w, h) = if tw * height > width * th {
        ((height * tw / th).ceil(), height)
    } else {
        (width, (width * th / tw).ceil())
    };
    (
        ((width - w) / 2.0).trunc(),
        ((height - h) / 2.0).trunc(),
        w,
        h,
    )
}

/// The colors of the indicators. They are on a picture, so they are the same in each theme.
const ORANGE: gdk::RGBA = gdk::RGBA::new(1.0, 0.471, 0.0, 1.0);
const RED: gdk::RGBA = gdk::RGBA::new(0.878, 0.106, 0.141, 1.0);
const BLUE: gdk::RGBA = gdk::RGBA::new(0.11, 0.443, 0.847, 1.0);
const GREEN: gdk::RGBA = gdk::RGBA::new(0.106, 0.498, 0.31, 1.0);
const GRAY: gdk::RGBA = gdk::RGBA::new(0.227, 0.227, 0.243, 1.0);
const WHITE: gdk::RGBA = gdk::RGBA::WHITE;

/// The most drawn rows of indicators. Each has about 13 KiB, and 4 times as much at a scale of 2. A row is not wider than
/// [`ROW`], so a large picture makes it at most 3 times larger.
const DRAWN_MAX: usize = 512;
/// The most width of a drawn row in em of the marks: two dots and two bubbles with *99+*.
const ROW: f32 = 10.0;
/// What a drawn row depends on: the indicators, the font, the size of the marks, its width, the scale, a line from right to
/// left, and high contrast.
type Drawn = HashMap<(Marks, pango::FontDescription, [u32; 3], bool, bool), gdk::Texture>;

thread_local! {
    /// The end of the program does not drop it: a texture can need the display, which is gone then.
    static DRAWN: RefCell<ManuallyDrop<Drawn>> = RefCell::default();
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Thumb {
        pub texture: RefCell<Option<gdk::Texture>>,
        /// The address of the pixels of `texture`. The texture holds them, so no other pixels have this address.
        pub pixels: Cell<usize>,
        /// The text of the length of a video, empty when it is not known. `None` for a photo.
        pub video: RefCell<Option<String>>,
        pub marks: Cell<Marks>,
        /// A picture of the row in the viewer.
        pub small: Cell<bool>,
        /// The list item of the cell.
        pub item: glib::WeakRef<gtk::ListItem>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Thumb {
        const NAME: &'static str = "VerniciaThumb";
        type Type = super::Thumb;
        type ParentType = gtk::Widget;

        fn class_init(class: &mut Self::Class) {
            class.set_accessible_role(gtk::AccessibleRole::Img);
        }
    }

    impl ObjectImpl for Thumb {}

    impl WidgetImpl for Thumb {
        fn measure(&self, _: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            let em = em(&*self.obj());
            let size = match self.small.get() {
                true => cell_size(em * 0.35),
                false => grid_cell(em),
            };
            (size, size, -1, -1)
        }

        /// Draws the thumbnail over the widget without the gap, cut at the edges. With no thumbnail it draws the CSS
        /// color.
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let w = self.obj();
            let (width, height) = ((w.width() - GAP) as f32, (w.height() - GAP) as f32);
            let edge = (GAP / 2) as f32;
            let bounds = graphene::Rect::new(edge, edge, width, height);
            let texture = self.texture.borrow();
            if let Some(t) = texture.as_ref() {
                let (x, y, iw, ih) = cover(width, height, t.width() as f32, t.height() as f32);
                let image = graphene::Rect::new(edge + x, edge + y, iw, ih);
                snapshot.push_clip(&bounds);
                snapshot.append_texture(t, &image);
                snapshot.pop();
            } else {
                snapshot.append_color(&w.color(), &bounds);
            }
            if let Some(length) = &*self.video.borrow() {
                self.video_marks(snapshot, &bounds, length);
            }
            let marks = self.marks.get();
            if marks != Marks::default() {
                self.indicators(snapshot, &bounds, marks);
            }
        }
    }

    impl Thumb {
        /// VIEW-016: draws the row of indicators in the top corner of `bounds` at the end of a line, and *RAW* in the bottom corner.
        /// Each of the two is one small texture. The renderer goes through the nodes of all cells in view in each frame, and the
        /// shapes of five indicators are more than 20 nodes.
        fn indicators(&self, snapshot: &gtk::Snapshot, bounds: &graphene::Rect, m: Marks) {
            let w = self.obj();
            let native = w.native();
            let renderer = native.as_ref().and_then(|n| n.renderer());
            let scale = native.and_then(|n| n.surface()).map_or(1.0, |s| s.scale()) as f32;
            let em = em(&*w) * mark_size(SIZE.get());
            let rtl = w.direction() == gtk::TextDirection::Rtl;
            let high = libadwaita::StyleManager::default().is_high_contrast();
            let edge = (0.45 * em).round();
            let (width, height) = (
                bounds.width().min((ROW * em).round()),
                (1.4 * em).round() + 2.0 * edge,
            );
            let area = graphene::Rect::new(0.0, 0.0, width, height);
            let x = bounds.x() + if rtl { 0.0 } else { bounds.width() - width };
            let raw = Marks {
                raw: true,
                ..Marks::default()
            };
            let row = Marks {
                versions: m.versions.min(100),
                frames: m.frames.min(100),
                raw: false,
                ..m
            };
            let bottom = bounds.y() + bounds.height() - height;
            for (part, on, y) in [
                (row, row != Marks::default(), bounds.y()),
                (raw, m.raw, bottom),
            ] {
                let Some(renderer) = renderer.as_ref().filter(|_| on) else {
                    continue;
                };
                let font = w.pango_context().font_description().unwrap_or_default();
                let sizes = [em, width, scale].map(f32::to_bits);
                let key = (part, font, sizes, rtl, high);
                let texture = DRAWN.with_borrow_mut(|all| {
                    if all.len() >= DRAWN_MAX {
                        all.clear();
                    }
                    let draw = || {
                        // On a small picture, a long row gets smaller until it fits.
                        let mut size = em;
                        let node = loop {
                            let s = gtk::Snapshot::new();
                            s.scale(scale, scale);
                            let wide = self.shapes(&s, &area, part, high, size);
                            if wide <= width || size < 1.0 {
                                break s.to_node().expect("a part has an indicator");
                            }
                            size *= 0.95 * width / wide;
                        };
                        let (w, h) = ((width * scale).ceil(), (height * scale).ceil());
                        renderer.render_texture(&node, Some(&graphene::Rect::new(0.0, 0.0, w, h)))
                    };
                    all.entry(key).or_insert_with(draw).clone()
                });
                // At a full pixel of the display, so that the text stays sharp.
                let full = |v: f32| (v * scale).round() / scale;
                let (tw, th) = (texture.width() as f32, texture.height() as f32);
                let at = graphene::Rect::new(full(x), full(y), tw / scale, th / scale);
                snapshot.append_texture(&texture, &at);
            }
        }

        /// Draws the indicators `m` in a line from the end side of `bounds`, for the font size `em`. Gives the width that they
        /// need.
        fn shapes(
            &self,
            snapshot: &gtk::Snapshot,
            bounds: &graphene::Rect,
            m: Marks,
            high: bool,
            em: f32,
        ) -> f32 {
            let w = self.obj();
            let ring = WHITE.with_alpha(if high { 1.0 } else { 0.87 });
            let (gap, line) = (0.2 * em, 0.1 * em);
            let (big, small) = ((1.4 * em).round(), em.round());
            let edge = (0.45 * em).round();
            // The distance of the next bubble from the end side.
            let end = Cell::new(edge);
            // A bubble with its color and its text, `middle` pixels below the top of the picture.
            let bubble = |color, ring, text: Option<(String, f32)>, size: f32, middle: f32| {
                let text = text.map(|(text, font)| {
                    let layout = w.create_pango_layout(Some(&text));
                    let mut f = w.pango_context().font_description().unwrap_or_default();
                    f.set_absolute_size(f64::from(font * em) * f64::from(pango::SCALE));
                    f.set_weight(pango::Weight::Bold);
                    layout.set_font_description(Some(&f));
                    layout
                });
                let wide = text.as_ref().map(|t| t.pixel_size().0 as f32 + 0.8 * em);
                let width = wide.unwrap_or(size).max(size).round();
                let left = match w.direction() {
                    gtk::TextDirection::Rtl => bounds.x() + end.get(),
                    _ => bounds.x() + bounds.width() - end.get() - width,
                };
                let top = (bounds.y() + middle - size / 2.0).round();
                end.set(end.get() + width + gap);
                let area = graphene::Rect::new(left, top, width, size);
                let outer = area.inset_r(-line, -line);
                let shape = gsk::RoundedRect::from_rect(outer, size / 2.0 + line);
                snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(area, size / 2.0));
                snapshot.append_color(&color, &area);
                snapshot.pop();
                snapshot.append_border(&shape, &[line; 4], &[ring; 4]);
                if let Some(t) = text {
                    let (tw, th) = t.pixel_size();
                    snapshot.save();
                    snapshot.translate(&graphene::Point::new(
                        left + (width - tw as f32) / 2.0,
                        top + (size - th as f32) / 2.0,
                    ));
                    snapshot.append_layout(&t, &WHITE);
                    snapshot.restore();
                }
            };
            let count = |n: u32| match n {
                0..=99 => n.to_string(),
                _ => "99+".to_owned(),
            };
            let numbers = m.versions > 0 || m.frames > 0;
            let middle = edge + if numbers { big } else { small } / 2.0;
            if m.unseen {
                bubble(ORANGE, ring, None, small, middle);
            }
            if m.changed {
                bubble(RED, ring, None, small, middle);
            }
            if m.frames > 0 {
                bubble(BLUE, ring, Some((count(m.frames), 0.85)), big, middle);
            }
            if m.versions > 0 {
                bubble(GREEN, ring, Some((count(m.versions), 0.85)), big, middle);
            }
            if m.raw {
                let (color, ring) = match high {
                    true => (GRAY, ring),
                    false => (GRAY.with_alpha(0.6), WHITE.with_alpha(0.25)),
                };
                let middle = edge + big / 2.0;
                bubble(color, ring, Some(("RAW".to_owned(), 0.72)), big, middle);
            }
            end.get() - gap + edge
        }

        /// Draws the play sign in the middle of `bounds` and the length at the bottom, at the side where a line starts.
        /// The mark *RAW* is at the other side.
        fn video_marks(&self, snapshot: &gtk::Snapshot, bounds: &graphene::Rect, length: &str) {
            let w = self.obj();
            let em = em(&*w) * mark_size(SIZE.get());
            // The placeholder is the text color with a small alpha. The marks are the same color, almost opaque.
            let color = w.color().with_alpha(0.8);
            let (x, y) = (bounds.center().x(), bounds.center().y());
            let size = (3.5 * em).round();
            let sign = gtk::IconTheme::for_display(&w.display()).lookup_icon(
                "media-playback-start-symbolic",
                &[],
                size as i32,
                w.scale_factor(),
                gtk::TextDirection::None,
                gtk::IconLookupFlags::FORCE_SYMBOLIC,
            );
            let at = |c: f32| (c - size / 2.0).round();
            snapshot.save();
            snapshot.translate(&graphene::Point::new(at(x), at(y)));
            sign.snapshot_symbolic(snapshot, size.into(), size.into(), &[color]);
            snapshot.restore();
            if length.is_empty() {
                return;
            }
            let layout = w.create_pango_layout(Some(length));
            let mut font = w.pango_context().font_description().unwrap_or_default();
            font.set_absolute_size(f64::from(em) * f64::from(pango::SCALE));
            layout.set_font_description(Some(&font));
            let (tw, th) = layout.pixel_size();
            let gap = 0.45 * em;
            let left = match w.direction() {
                gtk::TextDirection::Rtl => bounds.x() + bounds.width() - gap - tw as f32,
                _ => bounds.x() + gap,
            };
            let top = bounds.y() + bounds.height() - gap - th as f32;
            snapshot.save();
            snapshot.translate(&graphene::Point::new(left, top));
            snapshot.append_layout(&layout, &color);
            snapshot.restore();
        }
    }
}

glib::wrapper! {
    pub struct Thumb(ObjectSubclass<imp::Thumb>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Thumb {
    pub fn new() -> Self {
        glib::Object::builder()
            .property("css-classes", ["grid-thumb"].as_slice())
            .build()
    }

    /// A picture of the row in the viewer (VIEW-032).
    pub fn small() -> Self {
        let thumb = Self::new();
        thumb.imp().small.set(true);
        thumb
    }

    pub fn set_item(&self, item: &gtk::ListItem) {
        self.imp().item.set(Some(item));
    }

    /// The picture of `cell`, a child of the grid view.
    pub fn of_cell(cell: &gtk::Widget) -> Option<Self> {
        cell.first_child()?.downcast().ok()
    }

    /// The size of the pictures changed: gives each live cell of `grid` its new size in the next layout.
    pub fn resize(grid: &gtk::GridView) {
        for cell in std::iter::successors(grid.first_child(), |c| c.next_sibling()) {
            // An overlay with texts can be around the picture.
            let picture = std::iter::successors(cell.first_child(), |w| w.first_child())
                .find(|w| w.is::<Self>());
            if let Some(p) = picture {
                p.queue_resize();
            }
        }
    }

    /// The position of its item in the grid.
    pub fn position(&self) -> Option<u32> {
        let position = self.imp().item.upgrade()?.position();
        (position != gtk::INVALID_LIST_POSITION).then_some(position)
    }

    /// Shows `pixels`, or the placeholder for `None`, and over it the marks of a video with the length `video` and the
    /// indicators `marks`. The texture wraps the pixels with no copy. The same pixels keep their texture: a new texture goes to
    /// the GPU again.
    pub fn show(&self, pixels: Option<&Pixels>, video: Option<String>, marks: Marks) {
        let imp = self.imp();
        if imp.marks.replace(marks) != marks {
            self.queue_draw();
        }
        if *imp.video.borrow() != video {
            imp.video.replace(video);
            self.queue_draw();
        }
        let address = pixels.map_or(0, |p| p.pixels.as_ptr() as usize);
        if imp.pixels.replace(address) == address {
            return;
        }
        imp.texture
            .replace(pixels.map(|p| texture(p, p.width as usize * 4)));
        self.queue_draw();
    }

    /// True while the widget draws the placeholder.
    #[cfg(feature = "perf")]
    pub fn is_empty(&self) -> bool {
        self.imp().texture.borrow().is_none()
    }
}

/// The texture of a decoded picture. It uses the memory of `p`, where each row has `stride` bytes.
pub fn texture(p: &Pixels, stride: usize) -> gdk::Texture {
    gdk::MemoryTexture::new(
        p.width as i32,
        p.height as i32,
        gdk::MemoryFormat::R8g8b8a8,
        &p.pixels,
        stride,
    )
    .upcast()
}

#[cfg(test)]
mod tests {
    use super::cover;

    #[test]
    fn an_image_covers_the_cell_from_its_middle() {
        // The same shape: exactly the cell.
        assert_eq!(cover(160.0, 160.0, 150.0, 150.0), (0.0, 0.0, 160.0, 160.0));
        // Wide and tall: the cut is the same on the two sides.
        assert_eq!(
            cover(150.0, 150.0, 304.0, 200.0),
            (-39.0, 0.0, 228.0, 150.0)
        );
        assert_eq!(
            cover(150.0, 150.0, 200.0, 304.0),
            (0.0, -39.0, 150.0, 228.0)
        );
        // An odd remainder: the half pixel goes to the middle.
        assert_eq!(
            cover(150.0, 150.0, 300.0, 200.0),
            (-37.0, 0.0, 225.0, 150.0)
        );
        assert_eq!(
            cover(150.0, 150.0, 200.0, 300.0),
            (0.0, -37.0, 150.0, 225.0)
        );
    }
}
