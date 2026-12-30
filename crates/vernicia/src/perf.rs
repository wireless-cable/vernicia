//! The measuring hook of `tools/test-perf.sh` (feature `perf`, off by default). It scrolls the library grid by a
//! script and writes one line for each frame and each second. Without the variable `VERNICIA_PERF`, it does nothing.
//!
//! `VERNICIA_PERF` is the output file. `VERNICIA_PERF_SCROLL` has the phases `SPEED:SECONDS`, separated by spaces:
//! the speed in pixels each second, and 0 seconds for a scroll to the end of the library. The first phase starts when
//! each cell in view has its thumbnail. After the last phase, the program quits.
//!
//! The lines of the output:
//!
//! - `renderer NAME` and `grid COLUMNS WIDTH HEIGHT`
//! - `start NAME MS KIB`: the time from the process start, and the data that the process read from the disk until then.
//!   `window`: the window is ready and the library starts to open. `rows`: the end of the first paint with cells.
//!   `thumbs`: the end of the first paint with a thumbnail in each cell in view. The process start has a resolution of
//!   10 ms.
//! - `frame PHASE PRESENTED WORK CELLS ROWS PLACEHOLDERS UPDATE LAYOUT PAINT WALK`: the time at which the compositor
//!   showed the frame (0 when it gave no time) and the time of the UI thread for the frame, both in microseconds. CELLS
//!   and ROWS count the live widgets. PLACEHOLDERS counts the cells in view with no thumbnail. UPDATE, LAYOUT and PAINT
//!   are the parts of WORK in microseconds. UPDATE has the scroll step with the bind of new cells. PAINT has the
//!   snapshot and the renderer. WALK is the time of this hook for the count of the cells, after WORK.
//! - `refresh MICROSECONDS`: the time between two frames of the monitor, as the frame clock of GTK knows it.
//! - `second PHASE RSS ANON FILE SHMEM BUSY DECODES UI_DECODES`: the memory in KiB, the most pool helpers that were
//!   busy at the same time in this second, and the decodes since the start, on all threads and on the UI thread.
//! - `end POSITION UPPER`: the last scroll position and the end of the library.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use adw::prelude::*;
use gtk::{gdk, glib, graphene};
use gtk4 as gtk;
use libadwaita as adw;

static BUSY: AtomicUsize = AtomicUsize::new(0);
static BUSY_MAX: AtomicUsize = AtomicUsize::new(0);
static DECODES: AtomicUsize = AtomicUsize::new(0);
static UI_DECODES: AtomicUsize = AtomicUsize::new(0);

/// Counts a pool helper as busy until the drop.
pub struct Busy;

impl Busy {
    pub fn new() -> Self {
        let n = BUSY.fetch_add(1, Ordering::SeqCst) + 1;
        BUSY_MAX.fetch_max(n, Ordering::SeqCst);
        Self
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        BUSY.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Counts a decode on the calling thread.
pub fn decoded() {
    DECODES.fetch_add(1, Ordering::Relaxed);
    if glib::MainContext::default().is_owner() {
        UI_DECODES.fetch_add(1, Ordering::Relaxed);
    }
}

/// The age of this process, from the kernel.
fn age() -> Duration {
    let read = |p| std::fs::read_to_string(p).expect("procfs");
    let stat = read("/proc/self/stat");
    // Field 22, in ticks of 10 ms. The name in field 2 can have spaces and ends at the last `)`.
    let ticks: f64 = stat[stat.rfind(')').expect("a name") + 2..]
        .split(' ')
        .nth(19)
        .and_then(|t| t.parse().ok())
        .expect("a start time");
    let uptime: f64 = read("/proc/uptime")
        .split(' ')
        .next()
        .and_then(|t| t.parse().ok())
        .expect("an uptime");
    Duration::from_secs_f64((uptime - ticks / 100.0).max(0.0))
}

struct Frame {
    phase: usize,
    counter: i64,
    work_us: u128,
    cells: usize,
    rows: usize,
    placeholders: usize,
    /// The ends of the parts of the frame, from its begin: update, layout and paint.
    parts_us: [u128; 3],
    walk_us: u128,
}

struct State {
    out: BufWriter<File>,
    phases: Vec<(f64, f64)>,
    start: Instant,
    /// The begin of the current frame on the UI thread.
    begin: Instant,
    /// The ends of the update, the layout and the paint of the current frame, from `begin`.
    parts_us: [u128; 3],
    /// The current phase and its first frame time. `None` before the first full view.
    phase: Option<(usize, i64)>,
    last_tick: i64,
    second: Instant,
    rows_seen: bool,
    /// The frames whose presentation time is not known yet.
    frames: VecDeque<Frame>,
}

/// The live cells, their columns, and the cells in view with no thumbnail and in all.
fn cells(grid: &gtk::GridView) -> (usize, usize, usize, usize) {
    let view = graphene::Rect::new(0.0, 0.0, grid.width() as f32, grid.height() as f32);
    let (mut n, mut columns, mut missing, mut shown) = (0, Vec::new(), 0, 0);
    let mut child = grid.first_child();
    while let Some(c) = child {
        n += 1;
        // GtkGridView hides the cells out of view. The test of each live cell must stay cheap: its time is a part of the
        // time of a frame.
        if c.is_child_visible()
            && let Some(b) = c.compute_bounds(grid)
            && b.intersection(&view).is_some_and(|i| i.height() > 0.0)
        {
            shown += 1;
            let x = b.x() as i32;
            if !columns.contains(&x) {
                columns.push(x);
            }
            missing += usize::from(has_placeholder(&c));
        }
        child = c.next_sibling();
    }
    (n, columns.len().max(1), missing, shown)
}

fn has_placeholder(w: &gtk::Widget) -> bool {
    if let Some(t) = w.downcast_ref::<crate::thumb::Thumb>() {
        return t.is_empty();
    }
    let mut child = w.first_child();
    while let Some(c) = child {
        if has_placeholder(&c) {
            return true;
        }
        child = c.next_sibling();
    }
    false
}

impl State {
    fn line(&mut self, text: std::fmt::Arguments<'_>) {
        writeln!(self.out, "{text}").expect("the output file of VERNICIA_PERF");
    }

    fn started(&mut self, name: &str) {
        let io = std::fs::read_to_string("/proc/self/io").expect("procfs");
        let read: u64 = io
            .lines()
            .find_map(|l| l.strip_prefix("read_bytes: ")?.parse().ok())
            .expect("read_bytes");
        let ms = self.start.elapsed().as_millis();
        self.line(format_args!("start {name} {ms} {}", read / 1024));
    }

    /// Writes the frames whose presentation time is known. The frame clock forgets a frame after some time: then the
    /// time is 0.
    fn flush(&mut self, clock: &gdk::FrameClock, all: bool) {
        while let Some(f) = self.frames.front() {
            let t = clock.timings(f.counter);
            if !all && t.as_ref().is_some_and(|t| !t.is_complete()) {
                return;
            }
            let shown = t.map_or(0, |t| t.presentation_time());
            let f = self.frames.pop_front().expect("a front");
            self.line(format_args!(
                "frame {} {shown} {} {} {} {} {} {} {} {}",
                f.phase,
                f.work_us,
                f.cells,
                f.rows,
                f.placeholders,
                f.parts_us[0],
                f.parts_us[1].saturating_sub(f.parts_us[0]),
                f.parts_us[2].saturating_sub(f.parts_us[1]),
                f.walk_us
            ));
        }
    }

    fn memory(&mut self, phase: usize) {
        let status = std::fs::read_to_string("/proc/self/status").expect("procfs");
        let kib = |key: &str| {
            status
                .lines()
                .find_map(|l| l.strip_prefix(key)?.split_whitespace().next())
                .unwrap_or("0")
                .to_owned()
        };
        let busy = BUSY_MAX.swap(BUSY.load(Ordering::SeqCst), Ordering::SeqCst);
        self.line(format_args!(
            "second {phase} {} {} {} {} {busy} {} {}",
            kib("VmRSS:"),
            kib("RssAnon:"),
            kib("RssFile:"),
            kib("RssShmem:"),
            DECODES.load(Ordering::Relaxed),
            UI_DECODES.load(Ordering::Relaxed)
        ));
    }
}

/// Connects the script to the frame clock of `window` and makes the window fullscreen. Call it before the window shows.
pub fn start(window: &adw::ApplicationWindow, grid: &gtk::GridView) -> Option<Phase> {
    let path = std::env::var_os("VERNICIA_PERF")?;
    let now = Instant::now();
    let phases = std::env::var("VERNICIA_PERF_SCROLL").unwrap_or_default();
    let viewer = phases == "viewer";
    let mut state = State {
        out: BufWriter::new(File::create(path).expect("the output file of VERNICIA_PERF")),
        phases: if viewer {
            vec![(0.0, 1e9); END]
        } else {
            phases
                .split_whitespace()
                .map(|p| {
                    let (speed, seconds) = p.split_once(':').expect("SPEED:SECONDS");
                    (
                        speed.parse().expect("a speed"),
                        seconds.parse().expect("seconds"),
                    )
                })
                .collect()
        },
        start: now.checked_sub(age()).expect("a start time"),
        begin: now,
        parts_us: [0; 3],
        phase: None,
        last_tick: 0,
        second: now,
        rows_seen: false,
        frames: VecDeque::new(),
    };
    state.started("window");
    let state = Rc::new(RefCell::new(state));
    match viewer {
        true => window.maximize(),
        false => window.fullscreen(),
    }
    let phase = viewer.then(|| Phase(state.clone()));
    let grid = grid.clone();
    window.connect_realize(move |w| {
        let clock = w.frame_clock().expect("a realized window has a clock");
        let renderer = w.renderer().map(|r| r.type_().name());
        state
            .borrow_mut()
            .line(format_args!("renderer {}", renderer.unwrap_or("none")));
        let s = state.clone();
        clock.connect_before_paint(move |_| {
            let mut s = s.borrow_mut();
            s.begin = Instant::now();
            s.parts_us = [0; 3];
        });
        // GTK connected its handlers of the layout and the paint before, so these run after them.
        let end_of = |part: usize| {
            let s = state.clone();
            move |_: &gdk::FrameClock| {
                let mut s = s.borrow_mut();
                let us = s.begin.elapsed().as_micros();
                s.parts_us[part..].fill(us);
            }
        };
        let (s, g, end) = (state.clone(), grid.clone(), end_of(0));
        clock.connect_update(move |clock| {
            scroll(&s, &g, clock);
            end(clock);
        });
        clock.connect_layout(end_of(1));
        clock.connect_paint(end_of(2));
        let (s, g, w) = (state.clone(), grid.clone(), w.downgrade());
        clock.connect_after_paint(move |clock| {
            if painted(&mut s.borrow_mut(), &g, clock)
                && let Some(app) = w.upgrade().and_then(|w| w.application())
            {
                app.quit();
            }
        });
        clock.begin_updating();
    });
    phase
}

/// The last phase: the program quits.
pub const END: usize = 20;

/// The phase of the next frames, for `fullscreen::measure`.
pub struct Phase(Rc<RefCell<State>>);

impl Phase {
    pub fn ready(&self) -> bool {
        self.0.borrow().phase.is_some()
    }

    pub fn set(&self, phase: usize) {
        let mut s = self.0.borrow_mut();
        let at = s.last_tick;
        s.phase = Some((phase, at));
    }

    pub fn note(&self, text: &str) {
        self.0.borrow_mut().line(format_args!("note {text}"));
    }
}

/// The scroll position of the library. The one of the grid view is another one in a view with sections.
fn position(grid: &gtk::GridView) -> Option<gtk::Adjustment> {
    let scrolled = grid.ancestor(gtk::ScrolledWindow::static_type());
    Some(
        scrolled
            .and_downcast::<gtk::ScrolledWindow>()?
            .vadjustment(),
    )
}

/// Moves the grid to the position of this frame.
fn scroll(state: &RefCell<State>, grid: &gtk::GridView, clock: &gdk::FrameClock) {
    let now = clock.frame_time();
    let (adj, to) = {
        let mut s = state.borrow_mut();
        let dt = (now - s.last_tick) as f64 / 1e6;
        s.last_tick = now;
        let Some((i, _)) = s.phase else { return };
        let (Some(&(speed, _)), Some(adj)) = (s.phases.get(i), position(grid)) else {
            return;
        };
        let to = (adj.value() + speed * dt).min(adj.upper() - adj.page_size());
        (adj, to)
    };
    // The borrow ended: the handlers of the adjustment run now.
    adj.set_value(to);
}

/// Records the frame. Returns `true` after the last phase.
fn painted(s: &mut State, grid: &gtk::GridView, clock: &gdk::FrameClock) -> bool {
    let work_us = s.begin.elapsed().as_micros();
    let walk = Instant::now();
    let (n, columns, missing, shown) = match grid.is_mapped() {
        true => cells(grid),
        false => (0, 1, 0, 0),
    };
    if shown > 0 && !s.rows_seen {
        s.rows_seen = true;
        s.started("rows");
    }
    if let Some((i, _)) = s.phase {
        s.frames.push_back(Frame {
            phase: i,
            counter: clock.frame_counter(),
            work_us,
            cells: n,
            rows: n.div_ceil(columns),
            placeholders: missing,
            parts_us: s.parts_us,
            walk_us: walk.elapsed().as_micros(),
        });
    }
    s.flush(clock, false);
    if s.second.elapsed() >= Duration::from_secs(1) {
        s.second = Instant::now();
        s.memory(s.phase.map_or(0, |p| p.0));
    }
    let now = clock.frame_time();
    match s.phase {
        None if shown > 0 && missing == 0 => {
            s.started("thumbs");
            s.line(format_args!(
                "grid {columns} {} {}",
                grid.width(),
                grid.height()
            ));
            s.phase = Some((0, now));
        }
        Some((i, since)) => {
            let at_end = position(grid).is_none_or(|a| a.value() >= a.upper() - a.page_size());
            let done = match s.phases.get(i) {
                Some(&(_, 0.0)) => at_end,
                Some(&(_, seconds)) => (now - since) as f64 / 1e6 >= seconds,
                None => true,
            };
            if done {
                s.phase = Some((i + 1, now));
            }
        }
        None => {}
    }
    if s.phase.is_some_and(|(i, _)| i >= s.phases.len()) {
        s.flush(clock, true);
        s.memory(s.phases.len().saturating_sub(1));
        s.line(format_args!("refresh {}", clock.refresh_info(now).0));
        if let Some(a) = position(grid) {
            s.line(format_args!(
                "end {:.0} {:.0}",
                a.value(),
                a.upper() - a.page_size()
            ));
        }
        s.out.flush().expect("the output file of VERNICIA_PERF");
        return true;
    }
    false
}
