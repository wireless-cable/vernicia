//! The size of the pictures of each grid (VIEW-018): the wheel with Ctrl, a pinch, the keys and the slider. All grids have one
//! size. `area.rs` keeps the picture at its place, and `thumb.rs` gives the size to each cell.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::Duration;

use gtk::subclass::prelude::ObjectSubclassIsExt;
use gtk::{gdk, glib, graphene, prelude::*};
use gtk4 as gtk;
use libadwaita::prelude::AdwApplicationWindowExt;
use vernicia_core::settings::PICTURE_SIZE;
use vernicia_viewmodel::PAGES;
use vernicia_viewmodel::stops::{self, Drag};
use vernicia_viewmodel::viewer::{PIXELS_EACH_STEP, ZOOM_STEP};

use crate::area::GridArea;
use crate::fullscreen::Timer;
use crate::slider::Slider;
use crate::{
    App, Pane, events, object, panes, pointer_on, preferences, shown_pane, thumb, trash, viewing,
};

/// The settings go into the file when no new size comes for this time.
const SAVE: Duration = Duration::from_millis(500);

/// The keys and their steps. `None` goes back to 100 percent.
const KEYS: [(&str, Option<f64>); 7] = [
    ("<Control>plus", Some(1.0)),
    ("<Control>equal", Some(1.0)),
    ("<Control>KP_Add", Some(1.0)),
    ("<Control>minus", Some(-1.0)),
    ("<Control>KP_Subtract", Some(-1.0)),
    ("<Control>0", None),
    ("<Control>KP_0", None),
];

pub struct Sizing {
    pub slider: Slider,
    /// In percent, with the parts of a step that a touchpad gives. The settings have the full number.
    percent: Cell<f64>,
    /// The point that stays in its place on the way to `percent`.
    at: Cell<Option<(f64, f64)>>,
    /// The grid that shows goes to `percent`, one step in each frame.
    pub runs: Cell<bool>,
    timer: Timer,
    /// The place of the fingers, for a pinch and a touchpad.
    fingers: Cell<Drag>,
}

fn ends() -> (f64, f64) {
    let (least, most) = (PICTURE_SIZE.start(), PICTURE_SIZE.end());
    (f64::from(*least), f64::from(*most))
}

/// `percent` after `steps` of the wheel or the keys. A step past a stop ends there.
fn step(percent: f64, steps: f64) -> f64 {
    let (from, to) = (percent.ln(), percent.ln() + steps * ZOOM_STEP.ln());
    percent_of(stops::on_way(from, to, &stops::places(None, 0.0)).unwrap_or(to))
}

/// The percentage of a place of the slider. A stop is a full number again.
fn percent_of(place: f64) -> f64 {
    (place.exp() * 1e9).round() / 1e9
}

impl Sizing {
    /// `b` is the builder of `window.blp`.
    pub fn new(b: &gtk::Builder) -> Self {
        let slider = Slider::new("Picture Size", ends().0, ends().1);
        slider.root.set_visible(false);
        object::<gtk::Box>(b, "status_end").append(&slider.root);
        Self {
            slider,
            percent: Cell::new(100.0),
            at: Cell::default(),
            runs: Cell::default(),
            timer: Timer::default(),
            fingers: Cell::default(),
        }
    }
}

/// A grid shows, and not the viewer.
fn has_grid(app: &App) -> bool {
    let page = app.ui.stack.visible_child_name();
    let library = page.is_some_and(|p| p == PAGES[0]);
    let grid = app.ui.library.visible_child_name();
    let grid = library && grid.is_some_and(|c| c == "grid")
        || trash::is_shown(app) && app.trash.shows_entries()
        || events::has_grid(app);
    grid && viewing(app).is_some_and(|m| !m.viewer_open())
}

/// Shows the slider with a grid.
pub fn show(app: &App) {
    app.size.slider.root.set_visible(has_grid(app));
}

/// Gives the pictures the size `percent`. The point `at` of the grid that shows stays in its place, see
/// [`crate::area::GridArea::resized`].
pub fn set(app: &Rc<App>, percent: f64, at: Option<(f64, f64)>) {
    let percent = percent.clamp(ends().0, ends().1);
    if app.size.percent.replace(percent) != percent {
        app.size.at.set(at);
        run(app);
        app.settings.borrow_mut().picture_size = percent.round() as u32;
        let a = Rc::downgrade(app);
        let timer = glib::timeout_add_local_once(SAVE, move || {
            if let Some(app) = a.upgrade() {
                // This timer ends now.
                app.size.timer.take();
                preferences::save(&app);
            }
        });
        if let Some(old) = app.size.timer.replace(Some(timer)) {
            old.remove();
        }
    }
    // A limit can refuse the place of the handle.
    app.size.slider.show(percent, None);
}

/// Goes to the size in the next frames: many new cells in one frame would stop the window ([`GridArea::next_size`]). A grid
/// that does not show takes the size when it shows.
fn run(app: &Rc<App>) {
    if app.size.runs.replace(true) {
        return;
    }
    let a = Rc::downgrade(app);
    app.ui.window.add_tick_callback(move |_, _| {
        let Some(app) = a.upgrade() else {
            return glib::ControlFlow::Break;
        };
        let area = &shown_pane(&app).area;
        let to = area.next_size(app.size.percent.get() / 100.0);
        if thumb::size() != to {
            thumb::set_size(to);
            area.resized(app.size.at.get());
            return glib::ControlFlow::Continue;
        }
        app.size.runs.set(false);
        glib::ControlFlow::Break
    });
}

/// Saves a size that waits for its timer: the window closes.
pub fn save(app: &Rc<App>) {
    if let Some(timer) = app.size.timer.take() {
        timer.remove();
        preferences::save(app);
    }
}

/// A step at the point `at`, or back to 100 percent.
fn turn(app: &Rc<App>, steps: Option<f64>, at: Option<(f64, f64)>) {
    let to = steps.map_or(100.0, |s| step(app.size.percent.get(), s));
    set(app, to, at);
}

/// Shows the size of the settings, and connects the slider, the keys and each grid.
pub fn bind(app: &Rc<App>) {
    let percent = f64::from(app.settings.borrow().picture_size);
    app.size.percent.set(percent);
    thumb::set_size(percent / 100.0);
    app.size.slider.show(percent, None);
    let (a, b) = (Rc::downgrade(app), Rc::downgrade(app));
    let to = move |percent| {
        if let Some(app) = a.upgrade() {
            set(&app, percent, None);
        }
    };
    app.size.slider.bind(to, move || {
        if let Some(app) = b.upgrade() {
            turn(&app, None, None);
        }
    });

    let keys = gtk::ShortcutController::new();
    // A slider with the focus has its own plus and minus keys, also with Ctrl: both would make a step.
    keys.set_propagation_phase(gtk::PropagationPhase::Capture);
    for (key, steps) in KEYS {
        let a = Rc::downgrade(app);
        let act = gtk::CallbackAction::new(move |_, _| {
            let app = a.upgrade().filter(|a| has_grid(a));
            let Some(app) = app.filter(|a| a.ui.window.visible_dialog().is_none()) else {
                return glib::Propagation::Proceed;
            };
            turn(&app, steps, None);
            glib::Propagation::Stop
        });
        let key = gtk::ShortcutTrigger::parse_string(key);
        keys.add_shortcut(gtk::Shortcut::new(key, Some(act)));
    }
    app.ui.window.add_controller(keys);
    for pane in panes(app) {
        bind_pane(app, pane);
    }
}

fn bind_pane(app: &Rc<App>, pane: &Pane) {
    // A picture is not wider than the grid: the window or the font can change it.
    let a = Rc::downgrade(app);
    let again = move |_: &GridArea| {
        if let Some(app) = a.upgrade().filter(|a| !a.size.runs.get()) {
            app.size.at.set(None);
            run(&app);
        }
    };
    pane.area.connect_room_notify(again.clone());
    pane.area.connect_side_notify(again);

    let pointer = pointer_on(&pane.area);
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    wheel.set_propagation_phase(gtk::PropagationPhase::Capture);
    let a = Rc::downgrade(app);
    wheel.connect_scroll(move |c, _, dy| {
        let ctrl = gdk::ModifierType::CONTROL_MASK;
        let ctrl = c.current_event_state().contains(ctrl);
        let Some(app) = a.upgrade().filter(|_| ctrl) else {
            return glib::Propagation::Proceed;
        };
        let steps = match c.unit() {
            gdk::ScrollUnit::Surface => dy / PIXELS_EACH_STEP,
            _ => dy,
        };
        match steps.abs() < 1.0 || c.unit() == gdk::ScrollUnit::Surface {
            true => pinched(&app, ZOOM_STEP.powf(-steps), pointer.get()),
            false => turn(&app, Some(-steps), pointer.get()),
        }
        glib::Propagation::Stop
    });
    let a = Rc::downgrade(app);
    wheel.connect_scroll_begin(move |_| {
        if let Some(app) = a.upgrade() {
            touched(&app);
        }
    });
    pane.area.add_controller(wheel);

    let pinch = gtk::GestureZoom::new();
    pinch.set_propagation_phase(gtk::PropagationPhase::Capture);
    // The scale since the begin, and the place between the fingers at the begin.
    let last = Rc::new(Cell::new((1.0, None)));
    let (a, l, area) = (Rc::downgrade(app), last.clone(), pane.area.downgrade());
    pinch.connect_begin(move |g, _| {
        if let Some(app) = a.upgrade() {
            touched(&app);
        }
        g.set_state(gtk::EventSequenceState::Claimed);
        let at = area.upgrade().zip(g.widget()).zip(g.bounding_box_center());
        let at = at.and_then(|((area, w), at)| place(&w, at, &area));
        l.set((1.0, at));
    });
    let a = Rc::downgrade(app);
    pinch.connect_scale_changed(move |_, scale| {
        if let Some(app) = a.upgrade() {
            let (old, at) = last.replace((scale, last.get().1));
            pinched(&app, scale / old, at);
        }
    });
    pane.scroll.add_controller(pinch);
    bind_second_finger(app, pane);
}

/// The place `at` of `from` in `to`.
fn place(from: &impl IsA<gtk::Widget>, at: (f64, f64), to: &GridArea) -> Option<(f64, f64)> {
    let at = graphene::Point::new(at.0 as f32, at.1 as f32);
    let at = from.compute_point(to, &at)?;
    Some((f64::from(at.x()), f64::from(at.y())))
}

/// The fingers start at the size of now. A stop there holds.
fn touched(app: &App) {
    let now = app.size.percent.get().ln();
    app.size
        .fingers
        .set(Drag::new(now, &stops::places(None, 0.0)));
}

/// The fingers moved by the factor `by`. They hold at a stop for the way of one step. The place of the fingers does not go past
/// a limit, so the way back starts at once.
fn pinched(app: &Rc<App>, by: f64, at: Option<(f64, f64)>) {
    if app.size.fingers.get().is_old(app.size.percent.get().ln()) {
        touched(app);
    }
    let (all, mut fingers) = (stops::places(None, 0.0), app.size.fingers.get());
    let to = (fingers.raw + by.ln()).clamp(ends().0.ln(), ends().1.ln());
    let value = fingers.go(to, &all, ZOOM_STEP.ln());
    app.size.fingers.set(fingers);
    set(app, percent_of(value), at);
}

/// A second finger during a scroll with one finger starts a pinch. The scroll of GTK claimed the first finger, and then no
/// other gesture gets it, not on a parent either. So this reads the events themselves, and only in this case. The cells lost
/// the first finger to the scroll, and they never see the second one. It also refuses a second finger while one selects.
fn bind_second_finger(app: &Rc<App>, pane: &Pane) {
    let events = gtk::EventControllerLegacy::new();
    events.set_propagation_phase(gtk::PropagationPhase::Capture);
    let fingers = RefCell::new(Vec::<(gdk::EventSequence, (f64, f64))>::new());
    let refused = RefCell::new(Vec::<gdk::EventSequence>::new());
    // The distance of the fingers at the last event and the place between them at the begin, during a pinch.
    let last = Cell::new(None::<(f64, Option<(f64, f64)>)>);
    let on = Cell::new(false);
    let (a, scroll, area) = (
        Rc::downgrade(app),
        pane.scroll.downgrade(),
        pane.area.downgrade(),
    );
    events.connect_event(move |_, e| {
        use gdk::EventType as T;
        let kind = e.event_type();
        // Only an event of a finger has a sequence.
        if !matches!(
            kind,
            T::TouchBegin | T::TouchUpdate | T::TouchEnd | T::TouchCancel
        ) {
            return glib::Propagation::Proceed;
        }
        let (Some(app), Some(scroll), Some(area)) = (a.upgrade(), scroll.upgrade(), area.upgrade())
        else {
            return glib::Propagation::Proceed;
        };
        let (id, at) = (e.event_sequence(), e.position());
        // While one finger selects, a new one does nothing until it goes: its tap would replace the selection.
        let mut out = refused.borrow_mut();
        if kind == T::TouchBegin {
            // An old finger with this id whose end came to no widget here.
            out.retain(|f| *f != id);
            if area.sweeps() {
                out.push(id);
                return glib::Propagation::Stop;
            }
        }
        if let Some(i) = out.iter().position(|f| *f == id) {
            if kind != T::TouchUpdate {
                out.remove(i);
            }
            return glib::Propagation::Stop;
        }
        let mut all = fingers.borrow_mut();
        match (kind, at) {
            (T::TouchBegin, Some(at)) => all.push((id, at)),
            (T::TouchUpdate, Some(at)) => {
                all.iter_mut().filter(|f| f.0 == id).for_each(|f| f.1 = at);
            }
            _ => {
                all.retain(|f| f.0 != id);
                last.set(None);
            }
        }
        let stops = on.get();
        if let [(ref first, a), (_, b)] = all[..] {
            let far = (a.0 - b.0).hypot(a.1 - b.1).max(1.0);
            if kind == T::TouchBegin && scrolls(&scroll, first) {
                area.imp().stop_swipe();
                touched(&app);
                on.set(true);
                let window = &app.ui.window;
                let (dx, dy) = window.surface_transform();
                let middle = ((a.0 + b.0) / 2.0 - dx, (a.1 + b.1) / 2.0 - dy);
                last.set(Some((far, place(window, middle, &area))));
            } else if let Some((old, at)) = last.get() {
                last.set(Some((far, at)));
                pinched(&app, far / old, at);
            }
        }
        if all.is_empty() {
            on.set(false);
        }
        match stops || on.get() {
            true => glib::Propagation::Stop,
            false => glib::Propagation::Proceed,
        }
    });
    let parent = pane.scroll.parent().expect("a page holds the grid");
    parent.add_controller(events);
}

/// The scroll of GTK has the finger `finger`.
fn scrolls(scroll: &gtk::ScrolledWindow, finger: &gdk::EventSequence) -> bool {
    let all = scroll.observe_controllers();
    (0..all.n_items())
        .filter_map(|i| all.item(i).and_downcast::<gtk::GestureDrag>())
        .any(|g| g.is_touch_only() && g.sequence_state(finger) == gtk::EventSequenceState::Claimed)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// VIEW-018: the steps go from one end to the other one, and each way over a stop ends there.
    #[test]
    fn each_way_ends_at_a_stop() {
        let (least, most) = ends();
        assert_eq!((least, most), (50.0, 400.0));
        for (from, by, end) in [(least, 1.0, most), (most, -1.0, least)] {
            let mut sizes = vec![from];
            while sizes.len() < 20 && sizes[sizes.len() - 1] != end {
                let next = step(sizes[sizes.len() - 1], by).clamp(least, most);
                sizes.push(next);
            }
            let all = [75.0, 100.0, 200.0].iter().all(|s| sizes.contains(s));
            assert!(all && sizes.len() < 15, "{sizes:?}");
        }
        assert_eq!(step(100.0, 1.0), 125.0);
    }
}
