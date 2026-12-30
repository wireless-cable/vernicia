//! The transitions of the viewer (VIEW-024, VIEW-025): one widget over the pages, which draws them.
//!
//! The page behind it changes at once, so the keys and the pointer never wait. During a transition, the widget draws
//! the pictures over the new page, and the picture of the viewer itself is not visible. It uses only textures that
//! exist at the start.

use std::cell::{Cell, OnceCell, RefCell};

use adw::prelude::*;
use gtk::subclass::prelude::*;
use gtk::{gdk, glib, graphene};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::settings::Transition;

use crate::area::GridArea;
use crate::sharp::Sharp;
use crate::thumb;

/// The part of the width that a picture moves when it slides.
const SLIDE: f32 = 0.08;
/// The part of the time of an open that the change of the picture takes.
const CHANGE: f64 = 0.8;

/// A picture and its place in the widget.
type Placed = (gdk::Paintable, graphene::Rect);

pub enum Way {
    /// From a cell at this place to the viewer.
    Open(Option<graphene::Rect>),
    /// From the viewer to the cell of the item. The cell can still get its place in the next layout.
    Close(GridArea, u32),
    /// To the next picture (1) or the previous one (-1).
    Change(Transition, f32),
}

/// The look of the page before a change.
pub struct Before {
    page: gdk::Paintable,
    picture: Option<Placed>,
    /// The place of the picture view, where `page` shows the picture.
    view: Option<graphene::Rect>,
}

struct Run {
    way: Way,
    before: Before,
    animation: adw::TimedAnimation,
}

/// The rectangle of an image with the shape of `image` in the middle of `room`, as `content-fit: contain` has it.
fn contain(room: &graphene::Rect, image: &gdk::Paintable) -> graphene::Rect {
    let shape = image.intrinsic_aspect_ratio() as f32;
    let (w, h) = (room.width(), room.height());
    if shape <= 0.0 {
        return *room;
    }
    let (iw, ih) = if w > h * shape {
        (h * shape, h)
    } else {
        (w, w / shape)
    };
    graphene::Rect::new(room.x() + (w - iw) / 2.0, room.y() + (h - ih) / 2.0, iw, ih)
}

mod imp {
    use super::*;

    #[derive(Default)]
    pub struct Motion {
        /// The page in its last frame. It exists all the time: GTK drops the frame at the next change of a widget, and a
        /// new paintable would be empty.
        pub page: OnceCell<gtk::WidgetPaintable>,
        pub picture: OnceCell<gtk::Picture>,
        /// The buttons over the picture. They stay over the moving picture too.
        pub buttons: OnceCell<Vec<gtk::WidgetPaintable>>,
        pub(super) run: RefCell<Option<Run>>,
        pub ended: OnceCell<Box<dyn Fn()>>,
        /// The place of the moving picture in the last frame.
        pub drawn: Cell<Option<graphene::Rect>>,
    }

    #[glib::object_subclass]
    impl ObjectSubclass for Motion {
        const NAME: &'static str = "VerniciaMotion";
        type Type = super::Motion;
        type ParentType = gtk::Widget;

        fn class_init(class: &mut Self::Class) {
            class.set_accessible_role(gtk::AccessibleRole::Presentation);
        }
    }

    impl ObjectImpl for Motion {}

    impl WidgetImpl for Motion {
        fn snapshot(&self, snapshot: &gtk::Snapshot) {
            let run = self.run.borrow();
            let Some(run) = run.as_ref() else { return };
            let t = run.animation.value() as f32;
            let w = self.obj();
            let all = graphene::Rect::new(0.0, 0.0, w.width() as f32, w.height() as f32);
            snapshot.push_clip(&all);
            let part = match run.way {
                Way::Open(_) => t,
                Way::Close(..) => 0.0,
                Way::Change(..) => 1.0,
            };
            let buttons = self.buttons.get().into_iter().flatten();
            // On the full screen, they do not show.
            let placed = buttons.filter_map(|b| {
                let button = b.widget().filter(|b| b.is_mapped())?;
                Some((b, w.place_of(&button)?))
            });
            let buttons: Vec<_> = placed.filter(|_| part > 0.0).collect();
            // The buttons let the page shine through. Without this, the ones of the page make them darker.
            for (_, place) in &buttons {
                snapshot.append_color(&w.color(), place);
            }
            match &run.way {
                Way::Change(kind, to) => {
                    let view = run.before.view.unwrap_or(all);
                    let by = match kind {
                        Transition::Slide => view.width() * SLIDE * to,
                        Transition::Fade => 0.0,
                    };
                    snapshot.push_clip(&view);
                    let old = run.before.picture.clone();
                    for (p, part, x) in [(old, 1.0 - t, -by * t), (w.shown(), t, by * (1.0 - t))] {
                        if let Some((image, place)) = p {
                            let place = place.offset_r(x, 0.0);
                            snapshot.push_opacity(part.into());
                            self.draw(snapshot, &image, &place);
                            snapshot.pop();
                            self.drawn.set(Some(place));
                        }
                    }
                    snapshot.pop();
                }
                way => {
                    snapshot.push_opacity((1.0 - t).into());
                    let page = &run.before.page;
                    snapshot.append_color(&w.color(), &all);
                    snapshot.save();
                    page.snapshot(snapshot, all.width().into(), all.height().into());
                    snapshot.restore();
                    if let Some(view) = &run.before.view {
                        snapshot.append_color(&w.color(), view);
                    }
                    snapshot.pop();
                    let (from, to) = match way {
                        Way::Close(area, pos) => (run.before.picture.clone(), w.cell(area, *pos)),
                        Way::Open(cell) => {
                            let shown = w.shown();
                            let to = shown.as_ref().map(|s| s.1);
                            (shown.zip(*cell).map(|((image, _), cell)| (image, cell)), to)
                        }
                        Way::Change(..) => (None, None),
                    };
                    if let Some(((image, from), to)) = from.zip(to) {
                        let place = from.interpolate(&to, t.into());
                        self.draw(snapshot, &image, &place);
                        self.drawn.set(Some(place));
                    }
                }
            }
            snapshot.push_opacity(part.into());
            for (button, place) in buttons {
                snapshot.save();
                snapshot.translate(&graphene::Point::new(place.x(), place.y()));
                button.snapshot(snapshot, place.width().into(), place.height().into());
                snapshot.restore();
            }
            snapshot.pop();
            snapshot.pop();
        }
    }

    impl Motion {
        /// Draws `image` over `place`. An image with another shape gets a cut, as in a cell.
        fn draw(&self, snapshot: &gtk::Snapshot, image: &gdk::Paintable, place: &graphene::Rect) {
            let (tw, th) = (image.intrinsic_width(), image.intrinsic_height());
            let (x, y, w, h) = thumb::cover(
                place.width(),
                place.height(),
                tw.max(1) as f32,
                th.max(1) as f32,
            );
            snapshot.push_clip(place);
            snapshot.save();
            snapshot.translate(&graphene::Point::new(place.x() + x, place.y() + y));
            image.snapshot(snapshot, w.into(), h.into());
            snapshot.restore();
            snapshot.pop();
        }
    }
}

glib::wrapper! {
    pub struct Motion(ObjectSubclass<imp::Motion>)
        @extends gtk::Widget,
        @implements gtk::Accessible, gtk::Buildable, gtk::ConstraintTarget;
}

impl Motion {
    pub fn new() -> Self {
        glib::Object::builder()
            .property("css-classes", ["viewer-motion"].as_slice())
            // The pointer goes to the page.
            .property("can-target", false)
            .build()
    }

    /// `page` is the page behind this widget, with the same place, and `picture` is the picture of the viewer in it, under
    /// `buttons`. `ended` runs after each transition.
    pub fn bind(
        &self,
        page: &gtk::Widget,
        picture: &gtk::Picture,
        buttons: &[gtk::Widget],
        ended: impl Fn() + 'static,
    ) {
        let imp = self.imp();
        let _ = imp.page.set(gtk::WidgetPaintable::new(Some(page)));
        let _ = imp.picture.set(picture.clone());
        let buttons = buttons.iter().map(|b| gtk::WidgetPaintable::new(Some(b)));
        let _ = imp.buttons.set(buttons.collect());
        let _ = imp.ended.set(Box::new(ended));
    }

    fn place_of(&self, w: &impl IsA<gtk::Widget>) -> Option<graphene::Rect> {
        w.compute_bounds(self).filter(|b| b.width() > 0.0)
    }

    /// The picture that the viewer has now.
    fn shown(&self) -> Option<Placed> {
        let picture = self.imp().picture.get()?;
        let image = picture.paintable()?;
        let place = contain(&self.place_of(picture)?, &image);
        let sharp = image.downcast_ref::<Sharp>().map(|s| s.place(&place));
        Some((image, sharp.unwrap_or(place)))
    }

    /// The place of the picture of the item at `pos` in the grid.
    pub fn cell(&self, area: &GridArea, pos: u32) -> Option<graphene::Rect> {
        let place = area.picture_at(pos)?;
        let zero = area.compute_point(self, &graphene::Point::zero())?;
        Some(place.offset_r(zero.x(), zero.y()))
    }

    /// The look of the page now. Call it before the change. It draws nothing new.
    pub fn before(&self) -> Option<Before> {
        let page = self.imp().page.get()?;
        let picture = self.imp().picture.get()?;
        let view = picture.ancestor(gtk::ScrolledWindow::static_type());
        let viewer = picture.is_mapped();
        Some(Before {
            page: page.current_image(),
            picture: self.shown().filter(|_| viewer),
            view: view.filter(|_| viewer).and_then(|v| self.place_of(&v)),
        })
    }

    /// Starts the transition from `before` to the page of now, with `ms` milliseconds for an open. 0 is no transition.
    /// With no animations in the settings of the desktop, it ends at once.
    pub fn start(&self, before: Option<Before>, way: Way, ms: u32) {
        self.end();
        let (Some(before), true) = (before, ms > 0 && self.is_mapped()) else {
            return;
        };
        let ms = match way {
            Way::Change(..) => (f64::from(ms) * CHANGE) as u32,
            _ => ms,
        };
        let weak = self.downgrade();
        let target = adw::CallbackAnimationTarget::new(move |_| {
            if let Some(w) = weak.upgrade() {
                w.queue_draw();
            }
        });
        let animation = adw::TimedAnimation::new(self, 0.0, 1.0, ms, target);
        animation.set_easing(adw::Easing::EaseOutQuart);
        let weak = self.downgrade();
        animation.connect_done(move |_| {
            if let Some(w) = weak.upgrade() {
                w.finish();
            }
        });
        // A picture below the fit has its own small place here, and it fills that one.
        let old = before.picture.as_ref();
        if let Some(old) = old.and_then(|p| p.0.downcast_ref::<Sharp>()) {
            old.set_part(1.0);
        }
        self.hide_picture(true);
        let run = Run {
            way,
            before,
            animation: animation.clone(),
        };
        self.imp().run.replace(Some(run));
        self.queue_draw();
        animation.play();
    }

    pub fn runs(&self) -> bool {
        self.imp().run.borrow().is_some()
    }

    /// Ends the transition now: the page of the viewer or the grid shows alone.
    pub fn end(&self) {
        let animation = self
            .imp()
            .run
            .borrow()
            .as_ref()
            .map(|r| r.animation.clone());
        if let Some(a) = animation {
            a.skip();
        }
    }

    fn finish(&self) {
        if self.imp().run.take().is_none() {
            return;
        }
        self.imp().drawn.set(None);
        self.hide_picture(false);
        self.queue_draw();
        if let Some(ended) = self.imp().ended.get() {
            ended();
        }
    }

    fn hide_picture(&self, hide: bool) {
        if let Some(p) = self.imp().picture.get() {
            p.set_opacity(if hide { 0.0 } else { 1.0 });
        }
    }

    /// The running transition has the last frame of the page before it.
    #[cfg(all(test, feature = "uitest"))]
    pub fn has_page(&self) -> bool {
        let run = self.imp().run.borrow();
        let node = |r: &Run| {
            let s = gtk::Snapshot::new();
            r.before.page.snapshot(&s, 100.0, 100.0);
            s.to_node().is_some()
        };
        run.as_ref().is_some_and(node)
    }

    /// Stops the time of the running transition (`on`), or lets it go on. Thus a slow machine does not end it too early.
    #[cfg(all(test, feature = "uitest"))]
    pub fn hold(&self, on: bool) {
        let run = self.imp().run.borrow();
        let animation = &run.as_ref().expect("a transition").animation;
        if on {
            animation.pause();
        } else {
            animation.resume();
        }
    }

    /// The place of the moving picture in the last frame, `None` with no transition.
    #[cfg(all(test, feature = "uitest"))]
    pub fn drawn(&self) -> Option<graphene::Rect> {
        self.imp().drawn.get()
    }
}
