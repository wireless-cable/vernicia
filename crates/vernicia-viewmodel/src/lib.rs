//! View models of the main window. The widget glue in the crate `vernicia` shows this state and calls these
//! methods. This crate has no gtk4, gdk4, libadwaita or libshumate dependency. The grid uses gio for its list
//! model. `source` holds the logic of the helper slots behind the grid and the viewer. This crate has no helper
//! client: the crate `vernicia` runs the helpers.

pub mod grid;
pub mod import;
pub mod layout;
pub mod library;
pub mod ruler;
pub mod source;
pub mod vault;
pub mod viewer;

use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use vernicia_core::settings;

/// The page ids in navigation order. The order sets the shortcuts Alt+1 to Alt+9. The crate `vernicia` gives
/// each id a title, an icon and the template `src/ui/pages/<id>.blp`.
pub const PAGES: &[&str] = &["library", "events", "map", "people", "search"];

/// The window action that shows a page. Its string parameter is the page id.
pub const SHOW_PAGE: &str = "show-page";
/// The window action that sets the cancel flag of the current operation.
pub const CANCEL: &str = "cancel";
/// The window action that removes the error message on screen.
pub const DISMISS_ERROR: &str = "dismiss-error";
/// The window action that shows the settings dialog.
pub const PREFERENCES: &str = "preferences";
/// The application action that closes the application.
pub const QUIT: &str = "quit";

/// The keyboard shortcuts: (detailed action name, accelerator). Page n of `PAGES` gets Alt+n.
pub fn shortcuts() -> Vec<(String, String)> {
    let mut all: Vec<_> = PAGES
        .iter()
        .enumerate()
        .map(|(i, p)| (format!("win.{SHOW_PAGE}::{p}"), format!("<Alt>{}", i + 1)))
        .collect();
    all.push((format!("app.{QUIT}"), "<Control>q".into()));
    all.push((format!("win.{}", grid::TRASH), "Delete".into()));
    all.push((format!("win.{PREFERENCES}"), "<Control>comma".into()));
    all.push(vault::shortcut());
    all
}

/// A long operation for the status line (UI-006): a label, the progress and a cancel flag.
#[derive(Debug)]
pub struct Operation {
    label: String,
    done: u64,
    total: Option<u64>,
    cancel: Arc<AtomicBool>,
}

impl Operation {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            done: 0,
            total: None,
            cancel: Arc::default(),
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn set_label(&mut self, label: impl Into<String>) {
        self.label = label.into();
    }

    /// `total` is `None` when the count of items is not known yet.
    pub fn set_progress(&mut self, done: u64, total: Option<u64>) {
        self.done = done;
        self.total = total;
    }

    /// The part done, from 0.0 to 1.0. `None` means an unknown total: the UI pulses.
    pub fn fraction(&self) -> Option<f64> {
        self.total.map(|t| {
            if t == 0 {
                1.0
            } else {
                self.done.min(t) as f64 / t as f64
            }
        })
    }

    /// The flag that the worker reads. It stays set after a cancel.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// An error for the owner (UI-007): what happened and what the owner can do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorMessage {
    pub what: String,
    pub action: String,
}

impl ErrorMessage {
    /// True when this message is what [`MainWindow::push_error`] made of `e`.
    pub fn is(&self, e: &Self) -> bool {
        self.what == clean(&e.what) && self.action == clean(&e.action)
    }
}

/// The lowest Landlock ABI of the helpers, as `vernicia_proto::MIN_LANDLOCK_ABI`. A test of the `vernicia` crate
/// compares the two.
pub const MIN_LANDLOCK_ABI: u8 = 6;
/// The first Linux release with `MIN_LANDLOCK_ABI`.
pub const MIN_LINUX: &str = "6.12";

/// The error when the kernel has no Landlock or a Landlock ABI below `MIN_LANDLOCK_ABI`, else `None`. `abi` is 0
/// when Landlock is not available. The helpers then take no work, so no photo decodes.
pub fn old_kernel(abi: u8) -> Option<ErrorMessage> {
    if abi >= MIN_LANDLOCK_ABI {
        return None;
    }
    let what = if abi == 0 {
        "The Linux kernel of this system has no Landlock sandbox. vernicia shows no thumbnails and decodes no photos."
            .to_string()
    } else {
        format!(
            "The Linux kernel of this system has Landlock version {abi}, and the photo decoder needs version \
             {MIN_LANDLOCK_ABI}. vernicia shows no thumbnails and decodes no photos."
        )
    };
    Some(ErrorMessage {
        what,
        action: format!(
            "Use Linux {MIN_LINUX} or later with Landlock turned on, then start vernicia again."
        ),
    })
}

impl From<&settings::Message> for ErrorMessage {
    fn from(m: &settings::Message) -> Self {
        use settings::Message as M;
        let action = match m {
            M::BadValue { .. }
            | M::UnknownKey { .. }
            | M::NotToml
            | M::TooLarge
            | M::More { .. } => {
                "Correct the settings file, or save the settings again to write a new file."
            }
            M::NotAFile => {
                "Move the object at the settings path away. vernicia then writes a new file."
            }
            M::Unreadable { .. } => "Give your user read permission for the settings file.",
        };
        Self {
            what: m.to_string(),
            action: action.into(),
        }
    }
}

/// `text` with each control, format and bidirectional character as an escape: an error text of another module can have a
/// path. A backslash stays, so a text that has escapes already stays the same.
pub(crate) fn clean(text: &str) -> String {
    let parts = text
        .split('\\')
        .map(|t| vernicia_core::log::escape(t.as_bytes(), usize::MAX));
    parts.collect::<Vec<_>>().join("\\")
}

/// The state of the main window.
#[derive(Debug, Default)]
pub struct MainWindow {
    current: usize,
    operation: Option<Operation>,
    errors: VecDeque<ErrorMessage>,
}

impl MainWindow {
    pub fn current(&self) -> &'static str {
        PAGES[self.current]
    }

    /// Returns `false` for an unknown id. The current page then stays.
    pub fn show_page(&mut self, id: &str) -> bool {
        match PAGES.iter().position(|p| *p == id) {
            Some(i) => {
                self.current = i;
                true
            }
            None => false,
        }
    }

    pub fn operation(&self) -> Option<&Operation> {
        self.operation.as_ref()
    }

    pub fn operation_mut(&mut self) -> Option<&mut Operation> {
        self.operation.as_mut()
    }

    /// Replaces the current operation and returns the cancel flag of the new one. It does not set the cancel
    /// flag of the replaced operation.
    pub fn start(&mut self, label: impl Into<String>) -> Arc<AtomicBool> {
        let op = Operation::new(label);
        let flag = op.cancel_flag();
        self.operation = Some(op);
        flag
    }

    pub fn finish(&mut self) {
        self.operation = None;
    }

    /// Sets the cancel flag of the current operation. The operation stays on screen until `finish`.
    pub fn cancel(&self) {
        if let Some(op) = &self.operation {
            op.cancel();
        }
    }

    /// Messages wait in a queue. The UI shows the oldest.
    pub fn push_error(&mut self, e: ErrorMessage) {
        self.errors.push_back(ErrorMessage {
            what: clean(&e.what),
            action: clean(&e.action),
        });
    }

    /// Shows `e` before the older messages, and only one time.
    pub fn push_first(&mut self, e: &ErrorMessage) {
        self.errors.retain(|s| !s.is(e));
        self.push_error(e.clone());
        self.errors.rotate_right(1);
    }

    /// `e` shows or waits: the user did not dismiss it.
    pub fn has_error(&self, e: &ErrorMessage) -> bool {
        self.errors.iter().any(|s| s.is(e))
    }

    pub fn error(&self) -> Option<&ErrorMessage> {
        self.errors.front()
    }

    pub fn dismiss_error(&mut self) {
        self.errors.pop_front();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::io;

    /// A message with a path from another module shows no control or bidirectional character. A clean text stays as it
    /// is, also an escape, a quote and a combining mark.
    #[test]
    fn a_message_shows_no_control_character() {
        let mut w = MainWindow::default();
        let same = "“Ann's” e\u{301} \\u{202e} \"x\" \\";
        w.push_error(ErrorMessage {
            what: "/a\nb\u{202e}c".into(),
            action: same.into(),
        });
        let e = w.error().unwrap();
        assert_eq!(e.what, "/a\\u{a}b\\u{202e}c");
        assert_eq!(e.action, same);
    }

    #[test]
    fn page_ids_are_unique_and_the_five_of_ui_001() {
        assert_eq!(PAGES, ["library", "events", "map", "people", "search"]);
        for p in PAGES {
            assert!(
                p.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'),
                "{p}"
            );
        }
    }

    #[test]
    fn shortcuts_reach_each_page_and_are_unique() {
        let all = shortcuts();
        let accels: HashSet<_> = all.iter().map(|(_, a)| a).collect();
        assert_eq!(accels.len(), all.len(), "an accelerator is used twice");
        // Alt+1 to Alt+9 only.
        assert!(PAGES.len() <= 9);
        for p in PAGES {
            let action = format!("win.{SHOW_PAGE}::{p}");
            assert!(all.iter().any(|(a, _)| *a == action), "no shortcut for {p}");
        }
        assert!(all.contains(&("win.show-page::library".into(), "<Alt>1".into())));
    }

    #[test]
    fn show_page_changes_only_for_a_known_id() {
        let mut w = MainWindow::default();
        assert_eq!(w.current(), "library");
        assert!(w.show_page("map"));
        assert_eq!(w.current(), "map");
        assert!(!w.show_page("nope"));
        assert_eq!(w.current(), "map");
    }

    #[test]
    fn operation_progress_and_cancel() {
        let mut w = MainWindow::default();
        assert!(w.operation().is_none());
        w.cancel();
        let flag = w.start("Import");
        let op = w.operation_mut().unwrap();
        assert_eq!(op.label(), "Import");
        assert_eq!(op.fraction(), None);
        op.set_progress(1, Some(4));
        assert_eq!(op.fraction(), Some(0.25));
        op.set_progress(9, Some(4));
        assert_eq!(op.fraction(), Some(1.0));
        op.set_progress(0, Some(0));
        assert_eq!(op.fraction(), Some(1.0));
        op.set_label("Import: 1 left");
        assert_eq!(op.label(), "Import: 1 left");
        assert!(!flag.load(Ordering::Relaxed));
        w.cancel();
        assert!(flag.load(Ordering::Relaxed));
        assert!(w.operation().unwrap().is_cancelled());
        w.finish();
        assert!(w.operation().is_none());
        // The worker keeps its flag after finish.
        assert!(flag.load(Ordering::Relaxed));
    }

    /// VLT-031: an older message does not hide the one about the backups, and the older one comes back.
    #[test]
    fn a_first_message_shows_before_the_older_ones() {
        let e = |what: &str| ErrorMessage {
            what: what.into(),
            action: String::new(),
        };
        let mut w = MainWindow::default();
        w.push_error(e("old"));
        w.push_error(e("older"));
        for _ in 0..2 {
            w.push_first(&e("backup"));
        }
        assert!(w.error().unwrap().is(&e("backup")) && w.has_error(&e("old")));
        w.dismiss_error();
        assert!(w.error().unwrap().is(&e("old")) && !w.has_error(&e("backup")));
    }

    #[test]
    fn errors_queue_and_dismiss() {
        let mut w = MainWindow::default();
        assert!(w.error().is_none());
        w.dismiss_error();
        w.push_error((&settings::Message::NotToml).into());
        w.push_error((&settings::Message::NotAFile).into());
        assert!(w.error().unwrap().what.contains("not valid TOML"));
        w.dismiss_error();
        assert!(w.error().unwrap().what.contains("not a regular file"));
        w.dismiss_error();
        assert!(w.error().is_none());
    }

    /// The start check: no error from the minimum ABI on, an error below it.
    #[test]
    fn old_kernel_only_below_the_minimum() {
        for ok in [MIN_LANDLOCK_ABI, 11, u8::MAX] {
            assert_eq!(old_kernel(ok), None, "{ok}");
        }
        for low in [0, 1, MIN_LANDLOCK_ABI - 1] {
            assert!(old_kernel(low).is_some(), "{low}");
        }
    }

    #[test]
    fn each_message_has_a_cause_and_an_action() {
        use settings::Message as M;
        let all = [
            M::BadValue {
                key: "gpu".into(),
                reason: settings::Reason::WrongType,
            },
            M::UnknownKey { key: "x".into() },
            M::NotToml,
            M::TooLarge,
            M::NotAFile,
            M::Unreadable {
                error: io::ErrorKind::PermissionDenied,
            },
            M::More { count: 3 },
        ];
        let kernel = [old_kernel(0).unwrap(), old_kernel(5).unwrap()];
        assert!(kernel[1].what.contains("version 5"), "{:?}", kernel[1]);
        assert!(kernel[1].action.contains("Linux 6.12 "), "{:?}", kernel[1]);
        for e in all.iter().map(ErrorMessage::from).chain(kernel) {
            assert!(e.what.len() > 20 && e.what.contains(' '), "{e:?}");
            assert!(e.action.len() > 20 && e.action.ends_with('.'), "{e:?}");
        }
    }
}
