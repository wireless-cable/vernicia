//! The firm stops of the sliders for the size of the pictures (VIEW-018) and for the zoom (VIEW-030). Each place here is the
//! logarithm of a percentage, as on the slider.

/// The stops in percent. The slider of the zoom also has the fit.
pub const STOPS: [f64; 3] = [75.0, 100.0, 200.0];

/// Two places that are nearer are the same one: a percentage goes to its logarithm and back.
const SAME: f64 = 1e-6;

/// The places that hold, for a hold of the length `reach`. A stop inside the hold of the fit does not hold: the fit wins.
pub fn places(fit: Option<f64>, reach: f64) -> Vec<f64> {
    let fit = fit.map(f64::ln);
    let free = |s: &f64| fit.is_none_or(|f| (s - f).abs() >= reach);
    STOPS
        .map(f64::ln)
        .into_iter()
        .filter(free)
        .chain(fit)
        .collect()
}

/// The first stop on the way from `from` to `to`. The start of the way is not on it, and its end is.
pub fn on_way(from: f64, to: f64, stops: &[f64]) -> Option<f64> {
    let far = |s: f64| (s - from) * (to - from).signum();
    let on = |s: &f64| far(*s) > SAME && far(*s) <= (to - from).abs() + SAME;
    let near = |a: &f64, b: &f64| far(*a).total_cmp(&far(*b));
    stops.iter().copied().filter(on).min_by(near)
}

/// The stop that holds after a move from `from` to `to`, `None` when the value is `to`. `held` is the stop that held before. It
/// holds until `to` is `reach` away from it, to each side. Each stop on the way holds one time, also when one long move passes
/// it.
pub fn hold(from: f64, to: f64, held: Option<f64>, stops: &[f64], reach: f64) -> Option<f64> {
    match held {
        Some(s) if (to - s).abs() < reach - SAME => held,
        _ => on_way(held.unwrap_or(from), to, stops),
    }
}

/// The place of the pointer or the fingers, and the stop that holds the value.
#[derive(Debug, Clone, Copy, Default)]
pub struct Drag {
    pub raw: f64,
    held: Option<f64>,
}

impl Drag {
    /// A drag that starts at `value`. A stop there holds.
    pub fn new(value: f64, stops: &[f64]) -> Self {
        let here = |s: &f64| (s - value).abs() < SAME;
        Self {
            raw: value,
            held: stops.iter().copied().find(here),
        }
    }

    pub fn value(&self) -> f64 {
        self.held.unwrap_or(self.raw)
    }

    /// Something else changed the value to `value`.
    pub fn is_old(&self, value: f64) -> bool {
        (self.value() - value).abs() >= SAME
    }

    /// Moves to `raw`. Gives the new value.
    pub fn go(&mut self, raw: f64, stops: &[f64], reach: f64) -> f64 {
        self.held = hold(self.raw, raw, self.held, stops, reach);
        self.raw = raw;
        self.value()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REACH: f64 = 0.1;

    /// The values of a drag from `from` over the places `to`, all in percent.
    fn drag(from: f64, to: &[f64], fit: Option<f64>) -> Vec<f64> {
        let stops = places(fit, REACH);
        let mut d = Drag::new(from.ln(), &stops);
        let go = |p: &f64| (d.go(p.ln(), &stops, REACH).exp() * 1e6).round() / 1e6;
        to.iter().map(go).collect()
    }

    /// VIEW-018: a slow drag stops at the stop, stays there for the hold, and then goes to the pointer. Both directions.
    #[test]
    fn a_slow_drag_holds_at_a_stop() {
        let up = [98.0, 99.0, 100.0, 101.0, 105.0, 110.0, 111.0, 112.0];
        let at = [98.0, 99.0, 100.0, 100.0, 100.0, 100.0, 111.0, 112.0];
        assert_eq!(drag(97.0, &up, None), at);
        let down = [101.0, 99.0, 95.0, 91.0, 90.0, 89.0];
        let at = [101.0, 100.0, 100.0, 100.0, 90.0, 89.0];
        assert_eq!(drag(102.0, &down, None), at);
    }

    /// One long move passes no stop, and each one on the way holds. The next move past the hold leaves it.
    #[test]
    fn a_fast_drag_holds_at_each_stop() {
        assert_eq!(drag(60.0, &[390.0; 4], None), [75.0, 100.0, 200.0, 390.0]);
        assert_eq!(drag(390.0, &[55.0; 4], None), [200.0, 100.0, 75.0, 55.0]);
        // It ends in the hold of the next stop, and before it.
        assert_eq!(
            drag(150.0, &[205.0, 205.0, 230.0], None),
            [200.0, 200.0, 230.0]
        );
        assert_eq!(drag(110.0, &[199.0], None), [199.0]);
    }

    /// VIEW-018: the parts of one step, from a touchpad or a wheel with fine steps, go as far as the full step. One full step
    /// leaves a stop.
    #[test]
    fn the_parts_of_a_step_leave_a_stop() {
        let (all, step) = (places(None, 0.0), crate::viewer::ZOOM_STEP.ln());
        for parts in [3, 4, 5, 8, 10, 15, 24] {
            for (from, way) in STOPS.into_iter().flat_map(|s| [(s, 1.0), (s, -1.0)]) {
                let mut d = Drag::new(from.ln(), &all);
                for _ in 0..parts {
                    assert_eq!(d.value(), from.ln(), "{parts} {from}");
                    d.go(d.raw + way * step / f64::from(parts), &all, step);
                }
                let end = from.ln() + way * step;
                assert!((d.value() - end).abs() < SAME, "{parts} {from} {way}");
            }
        }
    }

    /// The hold has the same length to each side, and a drag that starts at a stop has it too. The way back holds again.
    #[test]
    fn a_drag_back_and_forth_holds_again() {
        let way = [105.0, 96.0, 104.0, 120.0, 103.0, 96.0, 85.0];
        let at = [100.0, 100.0, 100.0, 120.0, 103.0, 100.0, 85.0];
        assert_eq!(drag(100.0, &way, None), at);
    }

    /// VIEW-030: near another stop, only the fit holds. A fit with more room changes nothing, also below the first stop.
    #[test]
    fn the_fit_wins_over_a_stop_near_it() {
        assert_eq!(
            drag(90.0, &[101.0, 104.0, 130.0], Some(103.0)),
            [101.0, 103.0, 130.0]
        );
        assert_eq!(drag(90.0, &[101.0, 101.0], Some(100.0)), [100.0, 100.0]);
        assert_eq!(drag(30.0, &[80.0; 3], Some(40.0)), [40.0, 75.0, 75.0]);
        let holds = |fit| places(Some(fit), REACH).len();
        assert_eq!((holds(103.0), holds(120.0), holds(40.0)), (3, 4, 4));
    }
}
