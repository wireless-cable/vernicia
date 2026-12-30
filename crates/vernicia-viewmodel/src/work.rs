//! The current work at the right end of the bar (UI-006, UI-008): each work that runs, the text of the bar and the lines of the
//! list. A work comes in one of two ways:
//!
//! - [`Works::start`]: the UI thread starts the work, gives its steps and ends it.
//! - [`Works::watch`]: a thread of core has a [`Count`]. The window reads it at each [`Works::tick`].
//!
//! The locks of pictures, the locked view and the clean of the backups never come here (VLT-020, VLT-030).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use vernicia_core::work::{Count, Steps};

/// A work shows after this time (UI-006).
pub const DELAY: Duration = Duration::from_secs(1);
/// The time between two ticks.
pub const TICK: Duration = Duration::from_millis(250);

pub const THUMBNAILS: &str = "Creating thumbnails";
pub const PREVIEWS: &str = "Preparing large pictures";
pub const SCAN: &str = "Checking for changed files";
pub const TRASH: &str = "Moving to the trash";
pub const RESTORE: &str = "Restoring";
pub const OPEN: &str = "Opening the library";
pub const READ_TRASH: &str = "Reading the trash";
pub const CAST: &str = "Preparing the pictures for the device";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The user started it, and it can stop between two files without damage.
    Cancellable,
    Background,
}

#[derive(Debug)]
struct Work {
    id: u32,
    name: String,
    /// More about the work, for example the folder of an import.
    detail: String,
    steps: Steps,
    since: Instant,
    kind: Kind,
    cancel: Arc<AtomicBool>,
    /// The number of its [`Watch`].
    watch: Option<u32>,
}

/// What an import tells about itself.
#[derive(Debug, PartialEq, Eq)]
pub struct Step {
    pub name: String,
    pub detail: String,
    pub steps: Steps,
}

struct Watch {
    id: u32,
    name: &'static str,
    kind: Kind,
    /// Its owner, for example the open library, can go.
    count: Weak<Count>,
}

/// A line of the list.
#[derive(Debug, Clone, PartialEq)]
pub struct Line {
    pub id: u32,
    pub name: String,
    pub detail: String,
    /// The count done and the total, empty when the total is not known.
    pub count: String,
    /// The part done, from 0.0 to 1.0. `None`: the total is not known.
    pub fraction: Option<f64>,
    /// `None`: the work has no *Cancel*. `Some(false)`: the user pressed it.
    pub cancel: Option<bool>,
}

#[derive(Default)]
pub struct Works {
    last: u32,
    /// The oldest one first.
    works: Vec<Work>,
    watches: Vec<Watch>,
}

impl Works {
    fn id(&mut self) -> u32 {
        self.last += 1;
        self.last
    }

    /// Adds a work until [`Works::finish`]. The worker reads the flag: true means that the user cancelled.
    pub fn start(
        &mut self,
        name: impl Into<String>,
        kind: Kind,
        now: Instant,
    ) -> (u32, Arc<AtomicBool>) {
        let id = self.id();
        let work = Work {
            id,
            name: name.into(),
            detail: String::new(),
            steps: (0, None),
            since: now,
            kind,
            cancel: Arc::default(),
            watch: None,
        };
        let cancel = Arc::clone(&work.cancel);
        self.works.push(work);
        (id, cancel)
    }

    pub fn set(&mut self, id: u32, steps: Steps) {
        if let Some(w) = self.works.iter_mut().find(|w| w.id == id) {
            w.steps = steps;
        }
    }

    /// [`Works::set`] with a new name and more words.
    pub fn update(&mut self, id: u32, step: Step) {
        if let Some(w) = self.works.iter_mut().find(|w| w.id == id) {
            (w.name, w.detail, w.steps) = (step.name, step.detail, step.steps);
        }
    }

    pub fn finish(&mut self, id: u32) {
        self.works.retain(|w| w.id != id);
    }

    /// The button *Cancel* of a line. The work stays until its worker ends.
    pub fn cancel(&self, id: u32) {
        let work = self.works.iter().find(|w| w.id == id);
        if let Some(w) = work.filter(|w| w.kind == Kind::Cancellable) {
            w.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// The window closes. A move to or from the trash goes on to its end: the user asked for all its items.
    pub fn cancel_all(&self) {
        let own = self.works.iter().filter(|w| w.watch.is_none());
        own.for_each(|w| w.cancel.store(true, Ordering::Relaxed));
    }

    /// Shows the work of `count` each time that it runs, until its owner drops it.
    pub fn watch(&mut self, name: &'static str, kind: Kind, count: &Arc<Count>) {
        let id = self.id();
        self.watches.push(Watch {
            id,
            name,
            kind,
            count: Arc::downgrade(count),
        });
    }

    /// Reads the counts. False when no work runs: the next tick is then necessary only after a new start.
    pub fn tick(&mut self, now: Instant) -> bool {
        self.watches.retain(|w| w.count.strong_count() > 0);
        let mut new = Vec::new();
        self.works.retain(|w| {
            w.watch
                .is_none_or(|id| self.watches.iter().any(|w| w.id == id))
        });
        for w in &self.watches {
            let steps = w.count.upgrade().and_then(|c| c.get());
            let at = self.works.iter().position(|k| k.watch == Some(w.id));
            match (at, steps) {
                (Some(i), Some(steps)) => self.works[i].steps = steps,
                (Some(i), None) => drop(self.works.remove(i)),
                (None, Some(steps)) => new.push((w.id, w.name, w.kind, steps)),
                (None, None) => {}
            }
        }
        for (watch, name, kind, steps) in new {
            let (id, _) = self.start(name, kind, now);
            self.set(id, steps);
            let count = self.watches.iter().find(|w| w.id == watch);
            let count = count.and_then(|w| w.count.upgrade());
            if let (Some(w), Some(count)) = (self.works.last_mut(), count) {
                w.watch = Some(watch);
                w.cancel = Arc::clone(count.cancel_flag());
            }
        }
        !self.works.is_empty()
    }

    /// The lines of the list: first the works that the user started, then the others, each group with the oldest one first.
    pub fn lines(&self, now: Instant) -> Vec<Line> {
        let old = |w: &&Work| now.saturating_duration_since(w.since) >= DELAY;
        let mut works: Vec<_> = self.works.iter().filter(old).collect();
        works.sort_by_key(|w| w.kind == Kind::Background);
        works.into_iter().map(Work::line).collect()
    }
}

impl Work {
    fn line(&self) -> Line {
        let (done, total) = self.steps;
        Line {
            id: self.id,
            name: self.name.clone(),
            detail: self.detail.clone(),
            count: total.map_or_else(String::new, |t| {
                format!("{} of {}", number(done.min(t)), number(t))
            }),
            fraction: total.map(|t| done.min(t) as f64 / t.max(1) as f64),
            cancel: (self.kind == Kind::Cancellable).then(|| !self.cancel.load(Ordering::Relaxed)),
        }
    }
}

/// The text of the bar: the name of the first line, and the number of the others. The circle shows how far the work is, and
/// the list has the count.
pub fn text(lines: &[Line]) -> String {
    let Some(first) = lines.first() else {
        return String::new();
    };
    match lines.len() {
        1 => first.name.clone(),
        n => format!("{}, and {} more", first.name, n - 1),
    }
}

/// `n` with a comma between each three digits.
pub fn number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, d) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(d);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(w: &Works, now: Instant) -> Vec<String> {
        w.lines(now).into_iter().map(|l| l.name).collect()
    }

    /// UI-008: the text of the bar and the order of the list. A work shows only after one second.
    #[test]
    fn the_bar_names_the_work_of_the_user_and_counts_the_others() {
        let t = Instant::now();
        let late = t + DELAY;
        let mut w = Works::default();
        assert!(!w.tick(t) && w.lines(late).is_empty() && text(&[]).is_empty());
        let (scan, _) = w.start(SCAN, Kind::Background, t);
        assert!(w.lines(late - Duration::from_millis(1)).is_empty());
        assert_eq!(text(&w.lines(late)), "Checking for changed files");
        assert_eq!(w.lines(late)[0].fraction, None);
        w.set(scan, (1240, Some(4793)));
        assert_eq!(text(&w.lines(late)), "Checking for changed files");
        assert_eq!(w.lines(late)[0].count, "1,240 of 4,793");
        let _ = w.start(PREVIEWS, Kind::Background, t);
        let (import, flag) = w.start("Importing", Kind::Cancellable, t);
        w.set(import, (212, Some(248)));
        let lines = w.lines(late);
        assert_eq!(text(&lines), "Importing, and 2 more");
        assert_eq!(names(&w, late), ["Importing", SCAN, PREVIEWS]);
        assert_eq!(
            lines.iter().map(|l| l.cancel).collect::<Vec<_>>(),
            [Some(true), None, None]
        );
        // The cancel reaches only this work.
        w.cancel(scan);
        w.cancel(import);
        assert!(flag.load(Ordering::Relaxed));
        assert_eq!(w.lines(late)[0].cancel, Some(false));
        assert!(!w.works[0].cancel.load(Ordering::Relaxed));
        w.finish(import);
        assert_eq!(names(&w, late), [SCAN, PREVIEWS]);
    }

    /// A count shows while its work runs, and goes with its owner. A work that starts wakes the window one time.
    #[test]
    fn a_count_of_core_comes_and_goes() {
        let t = Instant::now();
        let mut w = Works::default();
        let count = Arc::new(Count::default());
        let wakes = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let n = Arc::clone(&wakes);
        count.on_start(move || {
            n.fetch_add(1, Ordering::Relaxed);
        });
        w.watch(THUMBNAILS, Kind::Background, &count);
        assert!(!w.tick(t));
        for i in 0..5 {
            count.set(Some((i, Some(5))));
        }
        assert_eq!(wakes.load(Ordering::Relaxed), 1);
        assert!(w.tick(t));
        assert!(w.tick(t + DELAY));
        assert_eq!(w.lines(t + DELAY)[0].count, "4 of 5");
        count.set(None);
        assert!(!w.tick(t + DELAY) && w.lines(t + DELAY).is_empty());
        // A new run gets its own second, and the cancel of the last one is not for it.
        count.cancel_flag().store(true, Ordering::Relaxed);
        count.set(Some((0, None)));
        assert!(!count.cancelled());
        assert_eq!(wakes.load(Ordering::Relaxed), 2);
        assert!(w.tick(t + DELAY));
        assert!(w.lines(t + DELAY).is_empty());
        assert_eq!(names(&w, t + 2 * DELAY), [THUMBNAILS]);
        drop(count);
        assert!(!w.tick(t + DELAY));
    }

    /// The *Cancel* of a work with a count reaches its thread. The close of the window does not cancel it.
    #[test]
    fn a_cancel_reaches_the_count() {
        let t = Instant::now();
        let mut w = Works::default();
        let count = Arc::new(Count::default());
        w.watch(TRASH, Kind::Cancellable, &count);
        count.set(Some((0, Some(2))));
        w.tick(t);
        let line = |w: &Works| w.lines(t + DELAY).remove(0);
        w.cancel_all();
        assert_eq!((count.cancelled(), line(&w).cancel), (false, Some(true)));
        w.cancel(line(&w).id);
        assert_eq!((count.cancelled(), line(&w).cancel), (true, Some(false)));
    }

    #[test]
    fn numbers_and_fractions() {
        for (n, s) in [
            (0, "0"),
            (999, "999"),
            (1000, "1,000"),
            (1_234_567, "1,234,567"),
        ] {
            assert_eq!(number(n), s);
        }
        let t = Instant::now();
        let mut w = Works::default();
        let (id, _) = w.start("x", Kind::Background, t);
        for (steps, part, count) in [
            ((1, Some(4)), 0.25, "1 of 4"),
            ((9, Some(4)), 1.0, "4 of 4"),
            ((0, Some(0)), 0.0, "0 of 0"),
        ] {
            w.set(id, steps);
            let l = &w.lines(t + DELAY)[0];
            assert_eq!(
                (l.fraction, l.count.as_str(), l.cancel),
                (Some(part), count, None)
            );
        }
    }
}
