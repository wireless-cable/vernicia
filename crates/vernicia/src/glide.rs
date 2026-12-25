//! The glide of a wheel (VIEW-005). GTK moves a scrolled window by one step for each notch of a wheel, with no motion
//! between. [`bind`] moves it over some frames in place of that. A touchpad and a touch screen have their own
//! motion, and a wheel with a high resolution can give very small steps: they stay with GTK.

use std::cell::RefCell;
use std::rc::Rc;

use gtk::{gdk, glib, prelude::*};
use gtk4 as gtk;

/// The rate of the motion, for each second. A notch reaches 90 % of its way after 3.9 / `RATE` = 130 ms and 99 % after
/// 220 ms: fast enough to feel direct, and longer than the time between two notches of a normal turn (50 to 100 ms),
/// so the notches join into one motion.
const RATE: f64 = 30.0;

/// A position that is this many pixels away from the last frame comes from another scroll, for example from new items
/// above the view. GtkGridView also sets its position again in each layout, up to 2 pixels away.
const OTHER: f64 = 10.0;

/// A step of fewer pixels stays with GTK. The parts of a notch from a wheel with a high resolution can be larger.
const SMALL: f64 = 16.0;

/// The motion of one scroll position to its target: a spring with the damping that just does not swing. The position
/// and the speed have no step when the target moves, so a new notch keeps the motion. `adw::SpringAnimation` counts the
/// time in full milliseconds: a frame at 144 Hz takes 6.9 ms and would count as 6 or 7, so the motion would be uneven.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Glide {
    value: f64,
    /// Pixels each second.
    speed: f64,
    target: f64,
}

impl Glide {
    fn new(value: f64) -> Self {
        Self {
            value,
            speed: 0.0,
            target: value,
        }
    }

    /// Moves the target by `delta`, between 0 and `end`. A turn of the direction starts from the current position.
    fn add(&mut self, delta: f64, end: f64) {
        if delta * (self.target - self.value) < 0.0 {
            *self = Self::new(self.value);
        }
        self.target = (self.target + delta).clamp(0.0, end.max(0.0));
    }

    /// The motion after `dt` seconds. The formula is exact for each `dt`, so the frame rate and a late frame do not
    /// change the path.
    fn step(&mut self, dt: f64) {
        let away = self.value - self.target;
        let push = self.speed + RATE * away;
        let fade = (-RATE * dt).exp();
        let left = (away + push * dt) * fade;
        self.speed = (self.speed - RATE * push * dt) * fade;
        self.value = self.target + left;
        // Near the target, or past it: the target moved nearer (an end of the list) while the motion was fast.
        if left.abs() < 0.5 || left * away < 0.0 {
            *self = Self::new(self.target);
        }
    }

    fn done(&self) -> bool {
        self.value == self.target
    }
}

/// A glide that runs.
struct Run {
    glide: Glide,
    /// The time of the last frame, `None` before the first.
    last: Option<i64>,
    /// The position that the last frame set.
    set: f64,
    tick: gtk::TickCallbackId,
}

type Running = Rc<RefCell<Option<Run>>>;

fn stop(run: &Running) {
    if let Some(r) = run.take() {
        r.tick.remove();
    }
}

/// The last scroll position of `adj`.
fn end(adj: &gtk::Adjustment) -> f64 {
    adj.upper() - adj.page_size()
}

/// The step of GtkScrolledWindow for one notch.
fn notch(adj: &gtk::Adjustment) -> f64 {
    adj.page_size().powf(2.0 / 3.0)
}

/// Makes the vertical wheel of `scrolled` glide. A key, a button or a touch in `window` stops the glide, and so does
/// each other change of the position. With no animations in the settings of the desktop, GTK moves at once.
pub fn bind(window: &impl IsA<gtk::Widget>, scrolled: &gtk::ScrolledWindow) {
    let run = Running::default();
    let wheel = gtk::EventControllerScroll::new(gtk::EventControllerScrollFlags::VERTICAL);
    let (r, s) = (run.clone(), scrolled.downgrade());
    wheel.connect_scroll(move |c, _, dy| {
        let Some(s) = s.upgrade() else {
            return glib::Propagation::Proceed;
        };
        let state = c.current_event_state();
        if c.unit() != gdk::ScrollUnit::Wheel
            || state.contains(gdk::ModifierType::SHIFT_MASK)
            || dy == 0.0
            || !s.settings().is_gtk_enable_animations()
        {
            stop(&r);
            return glib::Propagation::Proceed;
        }
        let adj = s.vadjustment();
        let mut running = r.borrow_mut();
        if let Some(run) = running.as_mut() {
            run.glide.add(dy * notch(&adj), end(&adj));
            return glib::Propagation::Stop;
        }
        let mut glide = Glide::new(adj.value());
        glide.add(dy * notch(&adj), end(&adj));
        // In a running glide a small step joins the motion. At an end, GTK shows its mark for the end of the list.
        if (dy * notch(&adj)).abs() < SMALL || glide.done() {
            return glib::Propagation::Proceed;
        }
        let ticks = r.clone();
        *running = Some(Run {
            glide,
            last: None,
            set: adj.value(),
            tick: s.add_tick_callback(move |s, clock| frame(&ticks, &s.vadjustment(), clock)),
        });
        glib::Propagation::Stop
    });
    // On the child: its handlers run before the ones of the scrolled window.
    if let Some(child) = scrolled.child() {
        child.add_controller(wheel);
    }
    let input = gtk::EventControllerLegacy::new();
    input.set_propagation_phase(gtk::PropagationPhase::Capture);
    input.connect_event(move |_, e| {
        use gdk::EventType as E;
        if let E::KeyPress | E::ButtonPress | E::TouchBegin | E::TouchpadHold = e.event_type() {
            stop(&run);
        }
        glib::Propagation::Proceed
    });
    window.add_controller(input);
}

/// One frame of a running glide.
fn frame(run: &Running, adj: &gtk::Adjustment, clock: &gdk::FrameClock) -> glib::ControlFlow {
    let now = clock.frame_time();
    let value = {
        let mut running = run.borrow_mut();
        let Some(r) = running.as_mut() else {
            return glib::ControlFlow::Break;
        };
        if (adj.value() - r.set).abs() > OTHER {
            *running = None;
            return glib::ControlFlow::Break;
        }
        // The first frame shows the motion of one refresh, so the wheel reacts in this frame.
        let us = r.last.map_or_else(|| refresh(clock, now), |l| now - l);
        r.last = Some(now);
        r.glide.add(0.0, end(adj));
        r.glide.step(us as f64 / 1e6);
        // GtkGridView shows full pixels only.
        r.set = r.glide.value.round();
        r.set
    };
    // The borrow ended: the handlers of the adjustment run now.
    adj.set_value(value);
    let mut running = run.borrow_mut();
    if running.as_ref().is_none_or(|r| r.glide.done()) {
        *running = None;
        return glib::ControlFlow::Break;
    }
    glib::ControlFlow::Continue
}

/// The time between two frames of the monitor, in microseconds.
fn refresh(clock: &gdk::FrameClock, now: i64) -> i64 {
    match clock.refresh_info(now).0 {
        0 => 16_667,
        us => us,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HZ144: f64 = 1.0 / 144.0;

    /// Runs `g` to its end in frames of `dt`: the positions of the frames.
    fn run(g: &mut Glide, dt: f64) -> Vec<f64> {
        let mut path = Vec::new();
        while !g.done() {
            g.step(dt);
            path.push(g.value);
            assert!(path.len() < 1000, "no end");
        }
        path
    }

    #[test]
    fn a_notch_glides_to_its_target() {
        let mut g = Glide::new(1000.0);
        g.add(100.0, 5000.0);
        let path = run(&mut g, HZ144);
        assert!(path[0] > 1001.0, "the first frame moves: {}", path[0]);
        assert!(path.is_sorted() && path.len() > 20, "{path:?}");
        assert!(path[18] > 1089.0, "90 % after 130 ms: {}", path[18]);
        assert_eq!(g.value, 1100.0);
    }

    /// The notches add up, and the speed has no step at a new notch: no stop and no new start.
    #[test]
    fn notches_add_up_and_keep_the_speed() {
        let mut g = Glide::new(0.0);
        let mut speeds = Vec::new();
        for frame in 0..60 {
            // One notch each 70 ms.
            if frame % 10 == 0 {
                let before = g.speed;
                g.add(100.0, 5000.0);
                assert_eq!(g.speed, before);
            }
            g.step(HZ144);
            speeds.push(g.speed);
        }
        assert_eq!(g.target, 600.0);
        assert!(speeds[10..].iter().all(|&s| s > 500.0), "{speeds:?}");
        run(&mut g, HZ144);
        assert_eq!(g.value, 600.0);
    }

    #[test]
    fn a_turn_reacts_in_the_next_frame() {
        let mut g = Glide::new(1000.0);
        g.add(300.0, 5000.0);
        g.step(0.05);
        let top = g.value;
        g.add(-100.0, 5000.0);
        assert_eq!(g.target, top - 100.0);
        g.step(HZ144);
        assert!(g.value < top);
    }

    #[test]
    fn the_ends_stop_the_glide() {
        let mut g = Glide::new(100.0);
        g.add(-500.0, 5000.0);
        assert!(run(&mut g, HZ144).iter().all(|&v| v >= 0.0));
        assert_eq!(g.value, 0.0);
        // A fast motion, and then the list gets shorter.
        let mut g = Glide::new(0.0);
        g.add(4000.0, 5000.0);
        g.step(0.03);
        let end = g.value + 5.0;
        g.add(0.0, end);
        assert!(run(&mut g, HZ144).iter().all(|&v| v <= end));
        assert_eq!(g.value, end);
        // At the end already: nothing moves.
        g.add(100.0, end);
        assert!(g.done());
        // A list that fits in the view.
        let mut g = Glide::new(0.0);
        g.add(100.0, -20.0);
        assert!(g.done());
    }

    /// The path depends on the time only: not on the frame rate, and a late frame is in the right place.
    #[test]
    fn the_frame_rate_does_not_change_the_path() {
        let mut start = Glide::new(0.0);
        start.add(1000.0, 5000.0);
        let after = |frames: u32| {
            let mut g = start;
            for _ in 0..frames {
                g.step(0.1 / f64::from(frames));
            }
            g.value
        };
        assert!((after(1) - after(24)).abs() < 1e-6);
        assert!((after(6) - after(24)).abs() < 1e-6);
        let mut g = start;
        g.step(10.0);
        assert_eq!((g.value, g.done()), (1000.0, true));
    }
}
