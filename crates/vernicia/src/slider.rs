//! A slider for a scale in percent (VIEW-030): the largest one is at the left end. The place of the handle is the logarithm of
//! the scale, so each part of the way changes it by the same factor.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::{gdk, glib, graphene, prelude::*};
use gtk4 as gtk;
use vernicia_viewmodel::stops::{self, Drag, STOPS};

/// The way of the pointer in pixels that leaves a stop.
const HOLD: f64 = 16.0;

pub struct Slider {
    pub root: gtk::Box,
    scale: gtk::Scale,
    text: gtk::Label,
    /// The marks that show now, in percent.
    marks: RefCell<Vec<f64>>,
    /// The scale of the fit in percent: a stop of its own.
    fit: Rc<Cell<Option<f64>>>,
    /// [`Slider::show`] changes the value, and not the user.
    shows: Rc<Cell<bool>>,
}

/// [`HOLD`] in the units of `scale`.
fn reach(scale: &gtk::Scale) -> f64 {
    let all = scale.adjustment();
    HOLD * (all.upper() - all.lower()) / f64::from(scale.range_rect().width().max(1))
}

impl Slider {
    /// A slider with the accessible name `name` from `least` to `most` percent.
    pub fn new(name: &str, least: f64, most: f64) -> Self {
        let scale =
            gtk::Scale::with_range(gtk::Orientation::Horizontal, least.ln(), most.ln(), 0.1);
        scale.set_inverted(true);
        scale.set_draw_value(false);
        scale.set_has_origin(false);
        scale.set_hexpand(true);
        // The value is a logarithm: a round one is no round percentage.
        scale.set_round_digits(-1);
        // A step of a screen reader. An arrow key changes the scale by 1 percent, see `bind_stops`.
        scale.set_increments(1.01f64.ln(), 2f64.ln());
        scale.update_property(&[gtk::accessible::Property::Label(name)]);
        let text = gtk::Label::new(None);
        // The widest value is "1600 %". The width stays, so nothing moves with the value.
        text.set_width_chars(6);
        text.set_xalign(1.0);
        text.add_css_class("numeric");
        let root = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        root.add_css_class("scale-slider");
        root.append(&scale);
        root.append(&text);
        Self {
            root,
            scale,
            text,
            marks: RefCell::default(),
            fit: Rc::default(),
            shows: Rc::default(),
        }
    }

    /// Shows the scale `percent` with a mark at each stop and at `fit`. A scale past an end keeps the handle at the end, and the
    /// text shows it.
    pub fn show(&self, percent: f64, fit: Option<f64>) {
        self.fit.set(fit);
        let marks: Vec<_> = STOPS
            .into_iter()
            .chain(fit)
            .filter(|m| {
                (self.scale.adjustment().lower()..=self.scale.adjustment().upper())
                    .contains(&m.ln())
            })
            .collect();
        if *self.marks.borrow() != marks {
            self.scale.clear_marks();
            for m in &marks {
                self.scale.add_mark(m.ln(), gtk::PositionType::Bottom, None);
            }
            self.marks.replace(marks);
        }
        self.shows.set(true);
        self.scale.set_value(percent.ln());
        self.shows.set(false);
        let text = format!("{percent:.0} %");
        if self.text.text() != text {
            self.text.set_text(&text);
            self.scale
                .update_property(&[gtk::accessible::Property::ValueText(&text)]);
        }
    }

    /// The user moves the handle, also with a screen reader: `set` gets the percentage, and it calls [`Slider::show`]. A double
    /// click calls `reset`.
    pub fn bind(&self, set: impl Fn(f64) + 'static, reset: impl Fn() + 'static) {
        let shows = Rc::clone(&self.shows);
        self.scale.connect_value_changed(move |scale| {
            if !shows.get() {
                set(scale.value().exp());
            }
        });
        let drag = Rc::new(Cell::new(None));
        self.bind_stops(&drag);
        // The slider claims each press, and with it goes the count of the clicks of this gesture.
        let click = gtk::GestureClick::new();
        click.set_propagation_phase(gtk::PropagationPhase::Capture);
        let last = Cell::new(None::<(u32, f64)>);
        let (scale, fit) = (self.scale.clone(), Rc::clone(&self.fit));
        click.connect_pressed(move |g, _, x, y| {
            let at = graphene::Point::new(x as f32, y as f32);
            let at = g.widget().and_then(|w| w.compute_point(&scale, &at));
            let (left, right) = scale.slider_range();
            // A press next to the handle moves it to the pointer, and no stop is on this way.
            drag.set(Some(
                at.is_some_and(|at| (left..right).contains(&(at.x() as i32)))
                    .then(|| Drag::new(scale.value(), &stops::places(fit.get(), reach(&scale)))),
            ));
            // GtkRange takes the focus at each press. The widget with the focus keeps it.
            if !scale.has_focus() {
                scale.set_focusable(false);
                let scale = scale.clone();
                glib::idle_add_local_once(move || scale.set_focusable(true));
            }
            let settings = g.widget().map(|w| w.settings());
            let (time, way) = settings.map_or((400, 5), |s| {
                (s.gtk_double_click_time(), s.gtk_double_click_distance())
            });
            let now = g.current_event_time();
            let double = last.take().is_some_and(|(t, old)| {
                now.wrapping_sub(t) <= time as u32 && (x - old).abs() <= f64::from(way)
            });
            if double {
                g.set_state(gtk::EventSequenceState::Claimed);
                reset();
            } else {
                last.set(Some((now, x)));
            }
        });
        self.root.add_controller(click);
    }

    /// The handle holds at a stop during a drag. GTK gives the place of the pointer before it moves the handle. An arrow key goes
    /// to the next full percentage and does not hold.
    fn bind_stops(&self, drag: &Rc<Cell<Option<Option<Drag>>>>) {
        let (d, fit) = (Rc::clone(drag), Rc::clone(&self.fit));
        self.scale.connect_change_value(move |scale, how, to| {
            use gtk::ScrollType as T;
            let to = match (how, d.get()) {
                (T::Jump, Some(Some(mut drag))) => {
                    let reach = reach(scale);
                    let value = drag.go(to, &stops::places(fit.get(), reach), reach);
                    d.set(Some(Some(drag)));
                    value
                }
                (T::Jump, Some(None)) => {
                    d.set(Some(Some(Drag::new(to, &[]))));
                    return glib::Propagation::Proceed;
                }
                (T::StepForward | T::StepBackward, _) => {
                    (scale.value().exp().round() + (to - scale.value()).signum()).ln()
                }
                (T::Jump | T::PageForward | T::PageBackward, _) => {
                    // The wheel and a page key end at a stop on their way.
                    let stops = stops::places(fit.get(), 0.0);
                    match stops::on_way(scale.value(), to, &stops) {
                        Some(stop) => stop,
                        None => return glib::Propagation::Proceed,
                    }
                }
                _ => return glib::Propagation::Proceed,
            };
            scale.set_value(to);
            glib::Propagation::Stop
        });
        // The slider claims the press, so no gesture here gets its end.
        let end = gtk::EventControllerLegacy::new();
        end.set_propagation_phase(gtk::PropagationPhase::Capture);
        let d = Rc::clone(drag);
        end.connect_event(move |_, e| {
            use gdk::EventType as T;
            if matches!(
                e.event_type(),
                T::ButtonRelease | T::TouchEnd | T::TouchCancel
            ) {
                d.set(None);
            }
            glib::Propagation::Proceed
        });
        self.root.add_controller(end);
    }

    pub fn has_focus(&self) -> bool {
        self.scale.has_focus()
    }

    /// Gives a key of the slider to it while it has the focus. `false` for each other key. The shortcuts of the window come
    /// before the widget with the focus, so the window asks here first.
    pub fn key(&self, key: gdk::Key) -> bool {
        use gtk::ScrollType as T;
        let way = match key {
            gdk::Key::Left | gdk::Key::KP_Left => T::StepLeft,
            gdk::Key::Right | gdk::Key::KP_Right => T::StepRight,
            gdk::Key::Page_Up | gdk::Key::KP_Page_Up => T::PageLeft,
            gdk::Key::Page_Down | gdk::Key::KP_Page_Down => T::PageRight,
            _ => return false,
        };
        let on = self.has_focus();
        if on {
            self.scale.emit_move_slider(way);
        }
        on
    }

    #[cfg(all(test, feature = "uitest"))]
    pub fn parts(&self) -> (&gtk::Scale, String, Vec<f64>) {
        (
            &self.scale,
            self.text.text().into(),
            self.marks.borrow().clone(),
        )
    }
}
