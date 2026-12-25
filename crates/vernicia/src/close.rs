//! The close of the library at the end of the program. The window goes at once, and the program stays until the library
//! closed: then no `-wal` stays, the integrity check mark fits the database, and the next start needs no full check.
//!
//! The main loop runs during the close. Thus an import gets its cancel, and a second start of the program still talks to
//! this process: it gets a new window, whose library opens after the close.

use std::cell::{Cell, RefCell};
use std::sync::Arc;
use std::time::Duration;

use adw::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use libadwaita as adw;
use vernicia_core::log::{Level, log};

use crate::import::Target;

/// How long the program stays without a window. It is longer than one slow call of the thumbnail cache (10 s,
/// `thumbs::CALL_LIMIT`) and one wait for a lock of the database (5 s) together. A session manager waits longer before
/// it kills a program (90 s in systemd). After the limit, the program ends as after a crash: the database is correct,
/// and the next start runs the full check.
const LIMIT: Duration = Duration::from_secs(20);

thread_local! {
    /// The count of [`Work`].
    static WORK: Cell<usize> = const { Cell::new(0) };
    /// How much of `WORK` is a close.
    static CLOSES: Cell<usize> = const { Cell::new(0) };
    /// True from [`at_shutdown`].
    static ENDS: Cell<bool> = const { Cell::new(false) };
    /// The number of the last [`limit`], `None` after its end.
    static WAIT: Cell<Option<u64>> = const { Cell::new(None) };
    static NEXT: Cell<u64> = const { Cell::new(0) };
    /// The handlers of [`on_signals`].
    static SIGNALS: RefCell<Vec<(i32, glib::SourceId)>> = const { RefCell::new(Vec::new()) };
}

/// Work on a library that the program waits for before it ends: an open or a close.
pub(crate) struct Work(#[expect(dead_code)] Option<gio::ApplicationHoldGuard>);

impl Work {
    pub(crate) fn new() -> Self {
        WORK.set(WORK.get() + 1);
        Self(gio::Application::default().map(|a| a.hold()))
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        WORK.set(WORK.get() - 1);
    }
}

/// The count of the work that the program waits for.
#[cfg(all(test, feature = "uitest"))]
pub(crate) fn work() -> usize {
    WORK.get()
}

/// True from the end of a window until its library closed, at most for [`LIMIT`].
pub(crate) fn running() -> bool {
    WORK.get() > 0 && WAIT.get().is_some()
}

/// Waits for the close of the library of `t` on a worker thread. The caller drops the other references of the library.
/// The program does not end before the close, except after [`limit`].
pub(crate) fn library(t: Target) {
    let work = Work::new();
    CLOSES.set(CLOSES.get() + 1);
    glib::spawn_future_local(async move {
        let _ = gio::spawn_blocking(move || last_owner(t)).await;
        CLOSES.set(CLOSES.get() - 1);
        drop(work);
    });
}

/// Drops the database as its last owner. The other owners are an import, the reads and the moves that run, and
/// `grid::Library`. The last one drops its thumbnail cache and its pool before its database, so they are closed too.
fn last_owner(t: Target) {
    drop(t.pool);
    // The UI tests make the close slow with this variable.
    #[cfg(feature = "uitest")]
    if let Some(ms) = std::env::var("VERNICIA_TEST_CLOSE_MS")
        .ok()
        .and_then(|v| v.parse().ok())
    {
        std::thread::sleep(Duration::from_millis(ms));
    }
    let mut db = t.db;
    // ponytail: a poll. An owner that tells its end needs a wrapper around `Db` in each interface of core.
    while let Err(shared) = Arc::try_unwrap(db) {
        db = shared;
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The window closed: ends the program after [`LIMIT`] when the library is not closed by then and no new window is open.
pub(crate) fn limit() {
    let n = NEXT.get();
    NEXT.set(n + 1);
    WAIT.set(Some(n));
    glib::timeout_add_local_once(LIMIT, move || {
        if WAIT.get() != Some(n) {
            return;
        }
        WAIT.set(None);
        let app = gio::Application::default().and_downcast::<adw::Application>();
        let window = app.as_ref().is_some_and(|a| !a.windows().is_empty());
        if !hangs(WORK.get(), CLOSES.get(), window) {
            return;
        }
        let text = format!("the library did not close in {} s", LIMIT.as_secs());
        log(Level::Warn, "close", &text);
        if let Some(app) = app
            && !window
        {
            app.quit();
        }
    });
}

/// True when a library of a closed window is still open after [`LIMIT`]. `work` counts each open and close, and `closes`
/// only each close. With a new `window`, an open is the open of its library.
fn hangs(work: usize, closes: usize, window: bool) -> bool {
    closes > 0 || (work > 0 && !window)
}

/// True after the main loop of the program ended: no new window opens.
pub(crate) fn ends() -> bool {
    ENDS.get()
}

/// Ends the program: each window closes, no new one opens, and the libraries close as after a normal end.
pub(crate) fn end(app: &adw::Application) {
    ENDS.set(true);
    quit(app);
}

/// The handler of `shutdown`. The end of the desktop session calls `g_application_quit`, which stops the main loop with
/// the window open. After each other end, this does nothing: the library is closed, or the limit is over. A second start
/// can still reach this process, but gets no window ([`ends`]): no main loop would run for it.
pub(crate) fn at_shutdown(app: &adw::Application) {
    ENDS.set(true);
    quit(app);
    while running() {
        glib::MainContext::default().iteration(true);
    }
}

/// SIGHUP, SIGINT and SIGTERM: the end of the session, Ctrl+C in a terminal and `kill`.
const END_SIGNALS: [i32; 3] = [1, 2, 15];

/// Makes each signal of [`END_SIGNALS`] the same as a quit. The first signal removes all the handlers, and GLib then
/// sets the default action again. Thus a second signal ends the process at once when the main loop took the first one.
/// While the main loop hangs, none of these signals ends the process. Each new window calls this. A signal that the
/// process got as ignored stays ignored, for example SIGHUP with `nohup`.
pub(crate) fn on_signals(app: &adw::Application) {
    if !SIGNALS.with_borrow(Vec::is_empty) {
        return;
    }
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let ignored = status
        .lines()
        .find_map(|l| u64::from_str_radix(l.strip_prefix("SigIgn:")?.trim(), 16).ok())
        .unwrap_or(0);
    for n in END_SIGNALS {
        if ignored & (1 << (n - 1)) != 0 {
            continue;
        }
        let app = app.clone();
        let id = glib_unix::unix_signal_add_local(n, move || {
            for (other, id) in SIGNALS.take() {
                // The return value removes the handler that runs.
                if other != n {
                    id.remove();
                }
            }
            quit(&app);
            glib::ControlFlow::Break
        });
        SIGNALS.with_borrow_mut(|s| s.push((n, id)));
    }
}

/// Closes each window. The program ends after the close of the library.
pub(crate) fn quit(app: &adw::Application) {
    for w in app.windows() {
        w.destroy();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The open of a new window is no close that hangs. Controls: a close hangs with and without a new window, and an
    /// open that the window left behind hangs.
    #[test]
    fn the_open_of_a_new_window_does_not_hang() {
        assert!(!hangs(1, 0, true));
        assert!(!hangs(0, 0, false));
        assert!(hangs(1, 1, true));
        assert!(hangs(2, 1, false));
        assert!(hangs(1, 0, false));
    }
}
