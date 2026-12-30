//! The time of a slideshow (VIEW-028). Plain Rust: the glue gives the time and runs the only timer, and
//! [`crate::viewer::Round`] has the pictures.

use std::time::Duration;

/// The window action that starts a slideshow and stops it.
pub const SLIDESHOW: &str = "slideshow";
/// The window action that stops the time of a slideshow, and lets it go on.
pub const PAUSE: &str = "slideshow-pause";
/// The reason that the desktop can show while the computer stays awake. It names no picture (VLT-023).
pub const AWAKE: &str = "A slideshow runs";

/// A picture that is not there in full quality after this time gets its time with what shows. Thus a slow or a damaged file
/// never stops a slideshow.
pub const WAIT_MAX: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// The picture is not on the screen in full quality yet.
    Waits {
        since: Duration,
    },
    Runs {
        since: Duration,
    },
    Paused,
}

/// The time of the picture that shows. Each `now` is a time of one clock that never goes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Slideshow {
    /// The time of a picture.
    time: Duration,
    /// The time that the picture had before the last pause.
    had: Duration,
    phase: Phase,
}

impl Slideshow {
    pub fn new(time: Duration, now: Duration) -> Self {
        Self {
            time,
            had: Duration::ZERO,
            phase: Phase::Waits { since: now },
        }
    }

    /// Another picture shows, or the user did something with this one: it gets its full time. A pause stays.
    pub fn restart(&mut self, time: Duration, now: Duration) {
        let paused = self.is_paused();
        *self = Self::new(time, now);
        if paused {
            self.phase = Phase::Paused;
        }
    }

    /// The picture is on the screen in full quality.
    pub fn on_screen(&mut self, now: Duration) {
        if let Phase::Waits { .. } = self.phase {
            self.phase = Phase::Runs { since: now };
        }
    }

    pub fn is_paused(&self) -> bool {
        self.phase == Phase::Paused
    }

    pub fn pause(&mut self, now: Duration) {
        if let Phase::Runs { since } = self.phase {
            self.had = (self.had + now.saturating_sub(since)).min(self.time);
        }
        self.phase = Phase::Paused;
    }

    /// The picture gets the rest of its time.
    pub fn resume(&mut self, now: Duration) {
        if self.is_paused() {
            self.phase = Phase::Waits { since: now };
        }
    }

    /// How long nothing happens from `now` on. `None` in a pause.
    pub fn rest(&self, now: Duration) -> Option<Duration> {
        let end = match self.phase {
            Phase::Waits { since } => since + WAIT_MAX,
            Phase::Runs { since } => since + self.time.saturating_sub(self.had),
            Phase::Paused => return None,
        };
        Some(end.saturating_sub(now))
    }

    /// The time of [`Slideshow::rest`] is over. True when the next picture must come.
    pub fn tick(&mut self, now: Duration) -> bool {
        if self.rest(now) != Some(Duration::ZERO) {
            return false;
        }
        let next = matches!(self.phase, Phase::Runs { .. });
        self.on_screen(now);
        next
    }

    /// The part of its time that the picture had, from 0 to 1.
    pub fn part(&self, now: Duration) -> f64 {
        let had = match self.phase {
            Phase::Runs { since } => self.had + now.saturating_sub(since),
            _ => self.had,
        };
        (had.as_secs_f64() / self.time.as_secs_f64()).clamp(0.0, 1.0)
    }

    /// True while [`Slideshow::part`] grows.
    pub fn runs(&self) -> bool {
        matches!(self.phase, Phase::Runs { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIME: Duration = Duration::from_secs(7);

    fn s(s: f64) -> Duration {
        Duration::from_secs_f64(s)
    }

    /// The time starts when the picture is there in full quality, and the next one comes after its full time.
    #[test]
    fn the_time_starts_with_the_full_picture() {
        let mut show = Slideshow::new(TIME, s(10.0));
        assert!(!show.runs());
        assert!(!show.tick(s(12.0)));
        assert_eq!(show.part(s(12.0)), 0.0);
        show.on_screen(s(12.0));
        // A second report of the same picture does not start it again.
        show.on_screen(s(14.0));
        assert!(show.runs());
        assert_eq!(show.rest(s(14.0)), Some(s(5.0)));
        assert_eq!(show.part(s(15.5)), 0.5);
        assert!(!show.tick(s(18.9)));
        assert!(show.tick(s(19.0)));
    }

    /// A picture that never comes gets its time after the limit.
    #[test]
    fn a_picture_that_does_not_come_stops_nothing() {
        let mut show = Slideshow::new(TIME, s(0.0));
        assert_eq!(show.rest(s(0.0)), Some(WAIT_MAX));
        assert!(!show.tick(WAIT_MAX), "the time starts, no step");
        assert_eq!(show.rest(WAIT_MAX), Some(TIME));
        assert!(show.tick(WAIT_MAX + TIME));
    }

    /// A pause has no next event. After it, the picture gets the rest of its time.
    #[test]
    fn a_pause_keeps_the_rest_of_the_time() {
        let mut show = Slideshow::new(TIME, s(0.0));
        show.on_screen(s(0.0));
        show.pause(s(3.0));
        assert!(show.is_paused() && !show.runs());
        assert_eq!(show.rest(s(100.0)), None);
        assert!(!show.tick(s(100.0)));
        assert_eq!(show.part(s(100.0)), 3.0 / 7.0);
        show.on_screen(s(100.0));
        assert!(show.is_paused(), "a full image does not end the pause");
        show.resume(s(100.0));
        show.on_screen(s(100.0));
        assert_eq!(show.rest(s(100.0)), Some(s(4.0)));
        assert!(show.tick(s(104.0)));
    }

    /// A key gives the full time again, with the value of the setting of now. It does not end a pause.
    #[test]
    fn a_restart_gives_the_full_time() {
        let mut show = Slideshow::new(TIME, s(0.0));
        show.on_screen(s(0.0));
        show.restart(s(9.0), s(6.0));
        assert_eq!(show.part(s(6.0)), 0.0);
        show.on_screen(s(6.0));
        assert_eq!(show.rest(s(6.0)), Some(s(9.0)));
        show.pause(s(8.0));
        show.restart(TIME, s(8.0));
        assert!(show.is_paused());
        assert_eq!(show.part(s(8.0)), 0.0);
        show.resume(s(9.0));
        show.on_screen(s(9.0));
        assert_eq!(show.rest(s(9.0)), Some(TIME));
    }
}
