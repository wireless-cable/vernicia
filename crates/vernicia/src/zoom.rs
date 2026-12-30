//! The motion of a zoom step (VIEW-030). The wheel and the keys move the target, and the picture follows with the motion
//! of [`crate::glide`]. A pinch and two fingers on a touchpad move the picture directly.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use gtk::{glib, prelude::*};
use gtk4 as gtk;
use vernicia_viewmodel::PAGES;
use vernicia_viewmodel::grid::GridModel;
use vernicia_viewmodel::viewer::{Percent, ZOOM_STEP};

use crate::glide::{Glide, refresh};
use crate::sharp::Sharp;
use crate::slider::Slider;
use crate::{App, events, object, pinched, rest, trash, view_size, viewing};

/// The glide runs over the logarithm of the factor: each step then looks the same at each zoom, and the fit is at 0. This
/// many units are one factor of e. The glide ends at half a unit, which is less than a pixel of a view.
const UNITS: f64 = 4000.0;

struct Run {
    glide: Glide,
    last: Option<i64>,
    /// The place that does not move, `None` for the center of the view.
    at: Option<(f64, f64)>,
    /// The item and the factor that the last frame left. Another one comes from the user: the motion ends.
    left: (Option<u32>, f64),
    tick: gtk::TickCallbackId,
}

/// The ends of the slider in percent. The wheel and a pinch go on to the limits of the view model.
const ENDS: (f64, f64) = (10.0, 400.0);

pub struct Zooming {
    /// The slider of the window. The full screen and the import dialog have their own ones.
    pub slider: Slider,
    run: RefCell<Option<Run>>,
    /// Two fingers are on the picture.
    pub pinch: Cell<bool>,
}

impl Zooming {
    /// `b` is the builder of `window.blp`.
    pub fn new(b: &gtk::Builder) -> Self {
        let slider = slider();
        object::<gtk::Box>(b, "status_end").append(&slider.root);
        Self {
            slider,
            run: RefCell::default(),
            pinch: Cell::default(),
        }
    }

    #[cfg(all(test, feature = "uitest"))]
    pub fn runs(&self) -> bool {
        self.run.borrow().is_some()
    }
}

/// Moves the target by `steps`, or to the fit with `None`. A step that goes past the fit ends there. With no animations in
/// the settings of the desktop, the zoom changes at once.
pub fn turn(app: &Rc<App>, steps: Option<f64>, at: Option<(f64, f64)>) {
    let Some((left, now, ends)) = state(app) else {
        return;
    };
    let mut running = app.zoom.run.borrow_mut();
    if running.as_ref().is_some_and(|r| r.left != left)
        && let Some(r) = running.take()
    {
        r.tick.remove();
    }
    let mut glide = running.as_ref().map_or(Glide::new(now), |r| r.glide);
    glide.go(steps.map_or(0.0, |s| {
        let by = s * ZOOM_STEP.ln() * UNITS;
        let (from, to) = (glide.from(by), glide.from(by) + by);
        match from.abs() > 0.5 && from * to < 0.0 {
            true => 0.0,
            false => to.clamp(ends.0, ends.1),
        }
    }));
    if !app.ui.window.settings().is_gtk_enable_animations() {
        drop(running);
        set(app, glide.target(), now, at);
        return;
    }
    if let Some(r) = running.as_mut() {
        (r.glide, r.at) = (glide, at);
        return;
    }
    if glide.done() {
        return;
    }
    let a = Rc::downgrade(app);
    *running = Some(Run {
        glide,
        last: None,
        at,
        left,
        tick: app.ui.window.add_tick_callback(move |_, clock| {
            a.upgrade()
                .map_or(glib::ControlFlow::Break, |a| frame(&a, clock))
        }),
    });
    drop(running);
    rest(app);
}

/// The item with its factor, and the place of the factor and of the smallest and the largest one in the units of the glide.
#[allow(clippy::type_complexity)]
fn state(app: &App) -> Option<((Option<u32>, f64), f64, (f64, f64))> {
    let m = viewing(app)?;
    let (factor, min, max) = m.viewer_zoom_range(view_size(&app.ui))?;
    let units = |f: f64| f.ln() * UNITS;
    let ends = (units(min), units(max));
    Some(((m.viewer_pos(), factor), units(factor), ends))
}

/// Zooms from the place `now` of the glide to `to`.
fn set(app: &App, to: f64, now: f64, at: Option<(f64, f64)>) {
    let view = view_size(&app.ui);
    let at = at.unwrap_or((view.0 / 2.0, view.1 / 2.0));
    // The sum of some steps is not exactly 0, and the fit has no motion left.
    let to = if to.abs() < 0.5 { 0.0 } else { to };
    pinched(app, ((to - now) / UNITS).exp(), at, at);
}

/// Gives the picture its size below the fit. In a transition, the old picture still shows.
pub fn show(app: &App, model: &GridModel) {
    let shown = app.ui.viewer_picture.paintable().and_downcast::<Sharp>();
    if let Some(p) = shown.filter(|p| p.photo() == model.viewer_photo()) {
        p.set_part(model.viewer_zoom_part(view_size(&app.ui)));
    }
}

/// A slider for the zoom. It does not show before the first [`show_sliders`].
pub fn slider() -> Slider {
    let s = Slider::new("Zoom", ENDS.0, ENDS.1);
    s.root.set_visible(false);
    s
}

fn sliders(app: &App) -> [&Slider; 3] {
    [&app.zoom.slider, &app.full.slider, &app.import_ui.slider]
}

/// The slider with the keyboard focus takes its keys.
pub fn key(app: &App, key: gtk::gdk::Key) -> bool {
    sliders(app).into_iter().any(|s| s.key(key))
}

/// A slider has the keyboard focus.
pub fn has_focus(app: &App) -> bool {
    sliders(app).into_iter().any(Slider::has_focus)
}

/// Connects the sliders. A move of a handle zooms at the center of the view with no motion, and a double click goes back to
/// the fit.
pub fn bind(app: &Rc<App>) {
    for s in sliders(app) {
        let (a, b) = (Rc::downgrade(app), Rc::downgrade(app));
        let set = move |to: f64| {
            let Some((app, m)) = a.upgrade().and_then(|a| viewing(&a).map(|m| (a, m))) else {
                return;
            };
            let view = view_size(&app.ui);
            if let Percent::Of(now, _) = m.viewer_percent(view) {
                let center = (view.0 / 2.0, view.1 / 2.0);
                pinched(&app, to / now, center, center);
            }
            // A limit can refuse the place of the handle.
            show_sliders(&app);
        };
        s.bind(set, move || {
            if let Some(app) = b.upgrade() {
                turn(&app, None, None);
            }
        });
    }
}

/// Shows the scale in the slider of the place that has the viewer now.
pub fn show_sliders(app: &App) {
    let view = view_size(&app.ui);
    let percent = viewing(app).map_or(Percent::Without, |m| m.viewer_percent(view));
    let (report, full) = (app.import_ui.viewed().is_some(), app.full.is_on());
    // The viewer stays open while the window shows another page.
    let page = app.ui.stack.visible_child_name();
    let library = page.is_some_and(|p| p == PAGES[0]);
    let page = library || trash::is_shown(app) || events::has_grid(app);
    let on = [!report && !full && page, !report && full, report];
    for (s, on) in sliders(app).into_iter().zip(on) {
        match percent {
            Percent::Of(now, fit) if on => {
                s.show(now, Some(fit));
                s.root.set_visible(true);
            }
            Percent::Unknown if on => {}
            _ => s.root.set_visible(false),
        }
    }
}

fn frame(app: &App, clock: &gtk::gdk::FrameClock) -> glib::ControlFlow {
    let time = clock.frame_time();
    let state = state(app);
    let (to, now, at) = {
        let mut running = app.zoom.run.borrow_mut();
        let Some(r) = running.as_mut() else {
            return glib::ControlFlow::Break;
        };
        let Some((_, now, ends)) = state.filter(|s| s.0 == r.left) else {
            *running = None;
            return glib::ControlFlow::Break;
        };
        // The first frame shows the motion of one refresh.
        let us = r.last.map_or_else(|| refresh(clock, time), |l| time - l);
        r.last = Some(time);
        // A full image or a new size of the window can bring an end nearer.
        let target = r.glide.target();
        let to = target.clamp(ends.0, ends.1);
        if to != target {
            r.glide.go(to);
        }
        r.glide.step(us as f64 / 1e6);
        (r.glide.value(), now, r.at)
    };
    // The borrow ended: the zoom shows the viewer again.
    set(app, to, now, at);
    let left = self::state(app).map(|s| s.0);
    let mut running = app.zoom.run.borrow_mut();
    match (running.as_mut(), left) {
        (Some(r), Some(left)) if !r.glide.done() => {
            r.left = left;
            glib::ControlFlow::Continue
        }
        _ => {
            *running = None;
            glib::ControlFlow::Break
        }
    }
}
