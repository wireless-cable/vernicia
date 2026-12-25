//! The picture of one cell of the library grid: a widget with no children that draws the thumbnail itself.
//!
//! GtkGridView keeps about 33 rows of live cells. In each frame of a scroll GTK measures each of them, and each new row
//! gives a new style to many of them. Thus the count of widgets and of layout requests sets the time of a frame. A
//! `GtkPicture` asks for a new layout of the window when its image gets another size. The size of this widget depends only
//! on the font size, so a new image only draws.

use std::cell::{Cell, RefCell};

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, pango, prelude::*};
use gtk4 as gtk;
use vernicia_viewmodel::grid::Thumb as Pixels;

/// The gap between two pictures. A cell has one half of it at each side of its picture.
pub const GAP: i32 = 4;

/// The font size of `w` in pixels.
pub fn em(w: &impl IsA<gtk::Widget>) -> f32 {
    let font = w.pango_context().font_description();
    font.map_or(16.0, |f| f.size() as f32 / pango::SCALE as f32)
}

/// The width and the height of a cell: a picture of 10 em and the gap. It is a multiple of 4, so at a scale of 125 %,
/// 150 % and 175 % each cell starts at a full pixel of the monitor, and all gaps are equal. The edge of a picture itself
/// can be at the half of such a pixel.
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

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Thumb {
        pub texture: RefCell<Option<gdk::Texture>>,
        /// The address of the pixels of `texture`. The texture holds them, so no other pixels have this address.
        pub pixels: Cell<usize>,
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
            let size = cell_size(em(&*self.obj()));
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
            let Some(t) = texture.as_ref() else {
                snapshot.append_color(&w.color(), &bounds);
                return;
            };
            let (x, y, iw, ih) = cover(width, height, t.width() as f32, t.height() as f32);
            let image = graphene::Rect::new(edge + x, edge + y, iw, ih);
            snapshot.push_clip(&bounds);
            snapshot.append_texture(t, &image);
            snapshot.pop();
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

    pub fn set_item(&self, item: &gtk::ListItem) {
        self.imp().item.set(Some(item));
    }

    /// The picture of `cell`, a child of the grid view.
    pub fn of_cell(cell: &gtk::Widget) -> Option<Self> {
        let child = cell.first_child()?;
        // A cell with a mark has an overlay.
        let picture = match child.downcast_ref::<gtk::Overlay>() {
            Some(o) => o.child()?,
            None => child,
        };
        picture.downcast().ok()
    }

    /// The position of its item in the grid.
    pub fn position(&self) -> Option<u32> {
        let position = self.imp().item.upgrade()?.position();
        (position != gtk::INVALID_LIST_POSITION).then_some(position)
    }

    /// Shows `pixels`, or the placeholder for `None`. The texture wraps the pixels with no copy. The same pixels keep
    /// their texture: a new texture goes to the GPU again.
    pub fn show(&self, pixels: Option<&Pixels>) {
        let imp = self.imp();
        let address = pixels.map_or(0, |p| p.pixels.as_ptr() as usize);
        if imp.pixels.replace(address) == address {
            return;
        }
        let texture: Option<gdk::Texture> = pixels.map(|p| {
            gdk::MemoryTexture::new(
                p.width as i32,
                p.height as i32,
                gdk::MemoryFormat::R8g8b8a8,
                &p.pixels,
                p.width as usize * 4,
            )
            .upcast()
        });
        imp.texture.replace(texture);
        self.queue_draw();
    }

    /// True while the widget draws the placeholder.
    #[cfg(feature = "perf")]
    pub fn is_empty(&self) -> bool {
        self.imp().texture.borrow().is_none()
    }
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
