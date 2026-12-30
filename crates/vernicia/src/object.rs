//! An object that stands for many pictures (EVT-031): one widget with no children that draws up to five thumbnails, a title
//! and a count in the size of a cell of the library grid. `vernicia_viewmodel::events::places` has the six designs.

use std::cell::{Cell, RefCell};

use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene, gsk, pango, prelude::*};
use gtk4 as gtk;
use vernicia_core::settings::ObjectDesign;
use vernicia_viewmodel::events::{self, Place, places};

use crate::thumb::{GAP, cell_size, cover, em};

/// A picture of an object.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Picture {
    /// `None`: the thumbnail did not come yet, or there is none.
    pub texture: Option<gdk::Texture>,
    pub video: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Content {
    pub title: String,
    pub count: String,
    /// The icon of an import before the title.
    pub icon: bool,
    pub pictures: Vec<Picture>,
}

/// The colors of the cards, of the folder and of the text. They are around and over pictures, so they are the same in each
/// theme.
const WHITE: gdk::RGBA = gdk::RGBA::WHITE;
const CARDS: [gdk::RGBA; 2] = [
    gdk::RGBA::new(0.427, 0.424, 0.451, 1.0),
    gdk::RGBA::new(0.561, 0.557, 0.584, 1.0),
];
const FOLDER: gdk::RGBA = gdk::RGBA::new(0.337, 0.333, 0.388, 1.0);
const FOLDER_FRONT: [gdk::RGBA; 2] = [
    gdk::RGBA::new(0.373, 0.369, 0.42, 1.0),
    gdk::RGBA::new(0.298, 0.294, 0.341, 1.0),
];

mod imp {
    use super::*;

    pub struct Object {
        pub content: RefCell<Content>,
        pub design: Cell<ObjectDesign>,
    }

    impl Default for Object {
        fn default() -> Self {
            Self {
                content: RefCell::default(),
                design: Cell::new(ObjectDesign::OneLarge),
            }
        }
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Object {
        const NAME: &'static str = "VerniciaObject";
        type Type = super::Object;
        type ParentType = gtk::Widget;

        fn class_init(class: &mut Self::Class) {
            // The child of the flow box around it has the name.
            class.set_accessible_role(gtk::AccessibleRole::Presentation);
        }
    }

    impl ObjectImpl for Object {}

    impl WidgetImpl for Object {
        fn measure(&self, _: gtk::Orientation, _: i32) -> (i32, i32, i32, i32) {
            let size = cell_size(em(&*self.obj()));
            (size, size, -1, -1)
        }

        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let w = self.obj();
            let (side, edge) = (w.width().min(w.height()) - GAP, (GAP / 2) as f32);
            if side <= 0 {
                return;
            }
            let side = side as f32;
            let bounds = graphene::Rect::new(edge, edge, side, side);
            let (content, design) = (self.content.borrow(), self.design.get());
            // The position of a part, each edge at a full pixel.
            let part = |x: f32, y: f32, w: f32, h: f32| {
                let at = |v: f32| (v * side).round();
                let (l, t) = (at(x), at(y));
                graphene::Rect::new(edge + l, edge + t, at(x + w) - l, at(y + h) - t)
            };
            snapshot.push_clip(&bounds);
            match design {
                ObjectDesign::Stack => cards(snapshot, content.pictures.len(), part),
                ObjectDesign::Folder => {
                    let round = 0.055 * side;
                    fill(snapshot, &part(0.0, 0.03, 0.4, 0.3), round, &FOLDER);
                    fill(snapshot, &part(0.0, 0.106, 1.0, 0.894), round, &FOLDER);
                }
                ObjectDesign::Fan => snapshot.append_color(&w.color(), &bounds),
                _ => {}
            }
            let shape = |p: &Picture| match &p.texture {
                Some(t) => (t.width() as f32, t.height() as f32),
                None => (4.0, 3.0),
            };
            let shapes: Vec<_> = content.pictures.iter().map(shape).collect();
            for p in places(design, &shapes) {
                let place = part(p.x, p.y, p.w, p.h);
                let picture = &content.pictures[p.picture];
                match design {
                    ObjectDesign::Fan => self.card(snapshot, picture, &p, &place, side),
                    _ => self.picture(snapshot, picture, &place),
                }
            }
            if design == ObjectDesign::Folder {
                let front = part(0.0, 0.65, 1.0, 0.35);
                let stops = [
                    gsk::ColorStop::new(0.0, FOLDER_FRONT[0]),
                    gsk::ColorStop::new(1.0, FOLDER_FRONT[1]),
                ];
                snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(front, 0.04 * side));
                snapshot.append_linear_gradient(
                    &front,
                    &front.top_left(),
                    &front.bottom_left(),
                    &stops,
                );
                snapshot.pop();
            }
            let bottom = events::text_bottom(design, content.pictures.len());
            let text = part(0.0, 0.0, 1.0, bottom);
            self.text(snapshot, &content, &text, design != ObjectDesign::Folder);
            snapshot.pop();
        }
    }

    impl Object {
        /// Draws `p` over all of `place`, cut at its edges.
        fn picture(&self, snapshot: &gtk::Snapshot, p: &Picture, place: &graphene::Rect) {
            let w = self.obj();
            let Some(t) = &p.texture else {
                snapshot.append_color(&w.color(), place);
                if p.video {
                    icon(
                        &w,
                        snapshot,
                        "media-playback-start-symbolic",
                        place,
                        0.4,
                        &w.color().with_alpha(0.8),
                    );
                }
                return;
            };
            let (x, y, iw, ih) = cover(
                place.width(),
                place.height(),
                t.width() as f32,
                t.height() as f32,
            );
            let image = graphene::Rect::new(place.x() + x, place.y() + y, iw, ih);
            snapshot.push_clip(place);
            // A thumbnail is up to six times as large as its place.
            snapshot.append_scaled_texture(t, gsk::ScalingFilter::Trilinear, &image);
            snapshot.pop();
        }

        /// Draws the full picture `p` turned, with a white line around it.
        fn card(
            &self,
            snapshot: &gtk::Snapshot,
            p: &Picture,
            at: &Place,
            place: &graphene::Rect,
            side: f32,
        ) {
            let line = -(0.015 * side).max(1.0);
            let middle = place.center();
            snapshot.save();
            snapshot.translate(&middle);
            snapshot.rotate(at.turn);
            snapshot.translate(&graphene::Point::new(-middle.x(), -middle.y()));
            snapshot.append_color(&WHITE, &place.inset_r(line, line));
            if p.texture.is_none() {
                snapshot.append_color(&CARDS[0], place);
            }
            self.picture(snapshot, p, place);
            snapshot.restore();
        }

        /// Draws the title and the count at the bottom of `room`. In a small cell, only the title. `shade`: over a picture.
        fn text(&self, snapshot: &gtk::Snapshot, c: &Content, room: &graphene::Rect, shade: bool) {
            let w = self.obj();
            let em = em(&*w);
            let (gap, small) = (0.45 * em, room.width() < 8.3 * em);
            let icon_side = if c.icon { (0.9 * em).round() } else { 0.0 };
            let before = if c.icon { icon_side + 0.3 * em } else { 0.0 };
            let layout = |text: &str, size: f32, weight, less: f32| {
                let l = w.create_pango_layout(Some(text));
                let mut f = w.pango_context().font_description().unwrap_or_default();
                f.set_absolute_size(f64::from(size * em) * f64::from(pango::SCALE));
                f.set_weight(weight);
                l.set_font_description(Some(&f));
                l.set_width(
                    ((room.width() - 2.0 * gap - less).max(1.0) * pango::SCALE as f32) as i32,
                );
                l.set_ellipsize(pango::EllipsizeMode::End);
                l.set_single_paragraph_mode(true);
                l
            };
            let title = layout(&c.title, 0.95, pango::Weight::Bold, before);
            let count = layout(&c.count, 0.87, pango::Weight::Normal, 0.0);
            let (th, ch) = (title.pixel_size().1 as f32, count.pixel_size().1 as f32);
            let height = th + if small { 0.0 } else { ch };
            let top = room.y() + room.height() - height - 0.35 * em;
            if shade {
                let start = (top - 1.1 * em).max(room.y());
                let area = graphene::Rect::new(
                    room.x(),
                    start,
                    room.width(),
                    room.y() + room.height() - start,
                );
                let black = |alpha| gdk::RGBA::new(0.0, 0.0, 0.0, alpha);
                let stops = [
                    gsk::ColorStop::new(0.0, black(0.0)),
                    gsk::ColorStop::new((1.1 * em / area.height()).min(0.9), black(0.66)),
                    gsk::ColorStop::new(1.0, black(0.77)),
                ];
                snapshot.append_linear_gradient(
                    &area,
                    &area.top_left(),
                    &area.bottom_left(),
                    &stops,
                );
            }
            let rtl = w.direction() == gtk::TextDirection::Rtl;
            let left = room.x() + gap;
            let right = room.x() + room.width() - gap;
            let draw = |l: &pango::Layout, before: f32, y: f32| {
                let x = match rtl {
                    true => right - before - l.pixel_size().0 as f32,
                    false => left + before,
                };
                snapshot.save();
                snapshot.translate(&graphene::Point::new(x.round(), y.round()));
                snapshot.append_layout(l, &WHITE);
                snapshot.restore();
            };
            draw(&title, before, top);
            if !small {
                draw(&count, 0.0, top + th);
            }
            if c.icon {
                let x = if rtl { right - icon_side } else { left };
                let y = top + (th - icon_side) / 2.0;
                let place = graphene::Rect::new(x.round(), y.round(), icon_side, icon_side);
                icon(&w, snapshot, "import-symbolic", &place, 1.0, &WHITE);
            }
        }
    }

    /// The edges of up to two cards behind the top picture.
    fn cards(
        snapshot: &gtk::Snapshot,
        pictures: usize,
        part: impl Fn(f32, f32, f32, f32) -> graphene::Rect,
    ) {
        let edge = events::stack_edge(2);
        let count = pictures.saturating_sub(1).min(2);
        for i in 0..count {
            // The lowest one is the smallest.
            let deep = (count - i) as f32;
            let card = part(
                0.053 * deep,
                edge * i as f32,
                1.0 - 0.106 * deep,
                edge + 0.03,
            );
            let color = &CARDS[2 - (count - i)];
            // One pixel of the background is between two cards.
            let line = graphene::Rect::new(card.x(), card.y() + 1.0, card.width(), card.height());
            fill(
                snapshot,
                &line,
                0.023 * part(0.0, 0.0, 1.0, 1.0).width(),
                color,
            );
        }
    }

    fn fill(snapshot: &gtk::Snapshot, area: &graphene::Rect, round: f32, color: &gdk::RGBA) {
        snapshot.push_rounded_clip(&gsk::RoundedRect::from_rect(*area, round));
        snapshot.append_color(color, area);
        snapshot.pop();
    }

    /// Draws the icon `name` in the middle of `place`, with `size` as the part of its smaller side.
    fn icon(
        w: &super::Object,
        snapshot: &gtk::Snapshot,
        name: &str,
        place: &graphene::Rect,
        size: f32,
        color: &gdk::RGBA,
    ) {
        let size = (place.width().min(place.height()) * size).round().max(1.0);
        let sign = gtk::IconTheme::for_display(&w.display()).lookup_icon(
            name,
            &[],
            size as i32,
            w.scale_factor(),
            gtk::TextDirection::None,
            gtk::IconLookupFlags::FORCE_SYMBOLIC,
        );
        let c = place.center();
        let at = |c: f32| (c - size / 2.0).round();
        snapshot.save();
        snapshot.translate(&graphene::Point::new(at(c.x()), at(c.y())));
        sign.snapshot_symbolic(snapshot, size.into(), size.into(), &[*color]);
        snapshot.restore();
    }
}

glib::wrapper! {
    pub struct Object(ObjectSubclass<imp::Object>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Object {
    pub fn new() -> Self {
        glib::Object::builder()
            .property("css-classes", ["grid-thumb"].as_slice())
            .property("halign", gtk::Align::Center)
            .property("valign", gtk::Align::Start)
            .build()
    }

    pub fn show(&self, content: Content, design: ObjectDesign) {
        let imp = self.imp();
        if imp.design.replace(design) != design || *imp.content.borrow() != content {
            imp.content.replace(content);
            self.queue_draw();
        }
    }

    #[cfg(all(test, feature = "uitest"))]
    pub fn content(&self) -> Content {
        self.imp().content.borrow().clone()
    }
}
