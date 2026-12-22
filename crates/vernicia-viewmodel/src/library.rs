//! The library folder (LIB-001): the choice at the first start, the open, the change through the menu, and the
//! error messages of a failed open (UI-007). Plain Rust: the glue runs [`open`] on a worker thread and reports the
//! result to [`Library`].

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use vernicia_core::db::{self, Db};
use vernicia_core::grid::Entry;
use vernicia_core::import::{folder_id, old_temps_note, shown};
use vernicia_core::item::TRASH;
use vernicia_core::settings::{self, Settings};

use crate::ErrorMessage;

/// The window action that opens the proposed folder at the first start.
pub const USE_DEFAULT_LIBRARY: &str = "use-default-library";
/// The window action that opens the folder dialog: the second choice at the first start, and the menu item that
/// changes the library folder.
pub const CHOOSE_LIBRARY: &str = "choose-library";

/// The action group of the page of a lost database (LIB-048), with the two actions below. The glue inserts it on that
/// page only, never on the window: the session bus exports the actions of the window, and another program must not
/// accept the offer.
pub const LOST_GROUP: &str = "lost";
/// The action that accepts the offer.
pub const LOST_REBUILD: &str = "rebuild";
/// The action that ends a rebuild without the files that vernicia could not read.
pub const LOST_FINISH: &str = "finish";
/// The action that declines the offer.
pub const LOST_DECLINE: &str = "decline";

/// The proposed library folder: `~/Pictures/vernicia` (LIB-001). `None` when `HOME` is not an absolute path.
pub fn default_folder(home: Option<OsString>) -> Option<PathBuf> {
    let home = PathBuf::from(home?);
    home.is_absolute()
        .then(|| home.join("Pictures").join("vernicia"))
}

/// `$XDG_CACHE_HOME/vernicia`, else `$HOME/.cache/vernicia` (VIEW-010). Empty and relative values are ignored, as
/// the XDG base directory specification says.
pub fn cache_folder(xdg_cache_home: Option<OsString>, home: Option<OsString>) -> Option<PathBuf> {
    let absolute = |v: Option<OsString>| v.map(PathBuf::from).filter(|p| p.is_absolute());
    let cache = absolute(xdg_cache_home).or_else(|| absolute(home).map(|h| h.join(".cache")))?;
    Some(cache.join("vernicia"))
}

/// The label of the button that opens the proposed folder.
pub fn use_default_label(folder: &Path) -> String {
    format!("Use {}", folder.display())
}

/// The byte cap of the thumbnail cache: `cache_limit_mib` of the settings.
pub fn cache_cap(cache_limit_mib: u32) -> u64 {
    u64::from(cache_limit_mib) << 20
}

/// How [`open`] treats the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum How {
    /// The proposed folder of the first start: the open makes the folder first.
    Create,
    /// A folder from the folder dialog: the open makes `.vernicia` in it when it has none.
    Chosen,
    /// The folder of the settings at the start. It opens only when it has a library (`db::How::Existing`): a changed
    /// settings file must not make a library in another folder.
    Saved,
    /// The owner accepted the offer to make a lost database again (LIB-048).
    Rebuild,
    /// The owner opens the library without the files that a rebuild could not read (LIB-048).
    Finish,
}

/// The label of the button of [`LOST_FINISH`].
pub const FINISH_LABEL: &str = "Open Without Them";

/// A path for a text, with control characters escaped.
fn shown_path(p: &Path) -> String {
    shown(p.as_os_str().as_bytes())
}

/// How to put a copy of the database into the folder `dir` (`.vernicia`). SQLite applies an old side file next to the
/// copy: that changes the copy or damages it. So the side files that exist must go out of the folder first. It reads
/// the disk: call it on a worker thread.
fn restore_text(dir: &Path) -> String {
    let sides: Vec<String> = ["-wal", "-shm", "-journal"]
        .iter()
        .map(|s| format!("{}{s}", db::FILE))
        .filter(|n| dir.join(n).symlink_metadata().is_ok())
        .collect();
    let d = shown_path(dir);
    match sides.is_empty() {
        true => format!("Put the copy into the folder {d}."),
        false => format!(
            "First move {} out of the folder {d}. Then put the copy into this folder.",
            sides.join(" and ")
        ),
    }
}

/// LIB-048: the offer to make a lost database again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lost {
    folder: PathBuf,
    /// The folder of the trash, when it has an entry.
    trash: Option<PathBuf>,
    /// An earlier rebuild of the database did not end.
    unfinished: bool,
    /// The count of the files and folders that the earlier rebuild could not read, and the first of them.
    unread: Option<(usize, String)>,
    /// [`restore_text`].
    restore: String,
}

impl Lost {
    /// It reads the disk: call it on a worker thread.
    fn new(folder: &Path) -> Self {
        let dir = folder.join(db::DIR);
        let trash = dir.join(TRASH);
        let used = std::fs::read_dir(&trash).is_ok_and(|mut d| d.next().is_some());
        Self {
            folder: folder.to_owned(),
            trash: used.then_some(trash),
            unfinished: dir.join(db::REBUILD).is_dir(),
            unread: db::unread(folder).map(|(n, first)| (n, shown(&first))),
            restore: restore_text(&dir),
        }
    }

    pub fn title(&self) -> &'static str {
        match self.unfinished {
            true => "The New Library Database Is Not Complete",
            false => "The Library Database Is Lost",
        }
    }

    /// What is lost, what stays, what the owner can do and where the files of the trash are.
    pub fn text(&self) -> String {
        let f = shown_path(&self.folder);
        let not_now = self.decline_label();
        let lost = "Ratings, tags, titles and events that were only in the old database are lost.";
        let mut s = match self.unfinished {
            true => format!(
                "vernicia did not finish the new database of the library folder {f}. Thus the library does not show \
                 all photos yet. {lost}"
            ),
            false => format!(
                "The library folder {f} has no database. vernicia can make a new database from the photos in this \
                 folder. {lost}\n\nIf a copy or a restore of this folder still runs, choose “{not_now}” and wait \
                 until it ends. If you have a copy of the file vernicia.db, choose “{not_now}” too. {}",
                self.restore
            ),
        };
        if let Some((n, first)) = &self.unread {
            let what = match n {
                1 => "1 file or folder".into(),
                n => format!("{n} files or folders"),
            };
            s += &format!(
                "\n\nvernicia could not read {what}. The first one is {f}/{first}. “{}” reads the library folder again. \
                 “{FINISH_LABEL}” opens the library as it is, and this page does not show again.",
                self.rebuild_label()
            );
        }
        s += "\n\nvernicia changes none of your photos.";
        if let Some(t) = &self.trash {
            s += &format!(
                " Files in the trash stay in the trash folder {}. The new library does not show them.",
                shown_path(t)
            );
        }
        s
    }

    /// True when the page has the button [`FINISH_LABEL`], which ends the rebuild without the files that vernicia could
    /// not read.
    pub fn can_finish(&self) -> bool {
        self.unread.is_some()
    }

    pub fn rebuild_label(&self) -> &'static str {
        match self.unfinished {
            true => "Continue",
            false => "Make a New Database",
        }
    }

    pub fn decline_label(&self) -> &'static str {
        "Not Now"
    }
}

/// Why [`open`] gave no library.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpenError {
    Message(ErrorMessage),
    /// The database is lost: the page shows the offer.
    Lost(Lost),
}

impl From<ErrorMessage> for OpenError {
    fn from(e: ErrorMessage) -> Self {
        Self::Message(e)
    }
}

/// The folders of the open, from the environment of the process.
#[derive(Debug, Clone)]
pub struct Env {
    /// The folder of the integrity check marks (`db::state_home_from`).
    pub state_home: Option<PathBuf>,
    /// The thumbnail cache ([`cache_folder`]).
    pub cache: Option<PathBuf>,
    /// The byte cap of the cache ([`cache_cap`]).
    pub cache_cap: u64,
}

impl Env {
    /// `var` gives the value of an environment variable.
    pub fn new(var: impl Fn(&str) -> Option<OsString>, cache_limit_mib: u32) -> Self {
        Self {
            state_home: db::state_home_from(var("XDG_STATE_HOME"), var("HOME")),
            cache: cache_folder(var("XDG_CACHE_HOME"), var("HOME")),
            cache_cap: cache_cap(cache_limit_mib),
        }
    }
}

/// An open library: its canonical folder, what the thumbnail start gave, the grid order and a warning for the owner.
pub struct Opened<T> {
    pub folder: PathBuf,
    pub library: T,
    pub entries: Vec<Entry>,
    pub warning: Option<ErrorMessage>,
    /// LIB-048: the new database needs an adopt in place of `folder`. The value is its `folder_id`.
    pub adopt: Option<(u64, u64)>,
}

/// The text of the page "Opening the Library…" while a migration runs (LIB-004).
pub const MIGRATION_TEXT: &str = "vernicia updates the library for this version. This occurs one time and can take some \
     minutes. Your photos do not change.";

/// Opens the library in `folder` on a worker thread: the integrity check can take seconds. Then `start` starts the
/// thumbnails with the database, the cache folder and the cap of `env`, and runs the recovery of the import. Its
/// error text goes into the message. The grid order is read after `start`. `migrates` runs on the worker thread before
/// the migration of an old database: the page then shows [`MIGRATION_TEXT`].
pub fn open<T>(
    folder: &Path,
    how: How,
    env: &Env,
    migrates: &dyn Fn(),
    start: impl FnOnce(Arc<Db>, &Path, u64) -> Result<T, String>,
) -> Result<Opened<T>, OpenError> {
    match how {
        How::Create => std::fs::create_dir_all(folder).map_err(|e| make_error(folder, &e))?,
        How::Chosen | How::Saved | How::Rebuild | How::Finish => {}
    }
    let want = match how {
        How::Saved => db::How::Existing,
        How::Create | How::Chosen => db::How::New,
        How::Rebuild => db::How::Rebuild,
        How::Finish => db::How::Finish,
    };
    let state = env.state_home.as_deref().ok_or_else(|| {
        open_error(
            folder,
            &db::Error::new(db::Kind::Io, "XDG_STATE_HOME and HOME are not set"),
        )
    })?;
    let db = Arc::new(
        Db::open_with(folder, state, want, migrates).map_err(|e| match e.kind {
            db::Kind::Lost => OpenError::Lost(Lost::new(folder)),
            db::Kind::NoLibrary if folder.is_dir() => no_library_error(folder).into(),
            _ => open_error(folder, &e).into(),
        })?,
    );
    let canonical = db.library().to_owned();
    // The old temp files come first: this message comes one time, and the other one at each open.
    let warning = db.old_temps().first().map(|p| ErrorMessage {
        what: "The library is open without the files that vernicia could not read.".into(),
        action: old_temps_note(p),
    });
    let warning = warning.or_else(|| {
        let m = std::fs::metadata(&canonical).ok()?;
        shared_warning(&canonical, m.mode())
    });
    let cache = env.cache.as_deref().ok_or_else(no_cache_error)?;
    let library = start(Arc::clone(&db), cache, env.cache_cap).map_err(|e| thumbs_error(&e))?;
    // After `start`: the recovery of an old import in `start` can add items (IMP-011).
    let entries = db
        .reader()
        .and_then(|r| vernicia_core::grid::entries(&r))
        .map_err(|e| open_error(folder, &e))?;
    Ok(Opened {
        adopt: db.rebuilding().then(|| folder_id(&canonical)),
        folder: canonical,
        library,
        entries,
        warning,
    })
}

/// Saves `settings` on a worker thread. `path` is `settings::path()`.
pub fn save_settings(path: Option<PathBuf>, settings: &Settings) -> Result<(), ErrorMessage> {
    let path = path.ok_or_else(|| {
        save_error(&settings::Error::new(
            settings::Kind::Io,
            "XDG_CONFIG_HOME and HOME are not set",
        ))
    })?;
    settings::save(&path, settings).map_err(|e| save_error(&e))
}

/// The message of a save on a worker thread: the error of [`save_settings`], or [`internal_error`] when the
/// worker thread stopped with a panic. `None` when the save succeeded.
pub fn save_message<P>(joined: Result<Result<(), ErrorMessage>, P>) -> Option<ErrorMessage> {
    match joined {
        Ok(r) => r.err(),
        Err(_) => Some(ErrorMessage {
            what: "The save of the settings stopped with an internal error.".into(),
            action:
                "Choose the library folder again. When the error comes again, start vernicia again."
                    .into(),
        }),
    }
}

/// What the library page shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Page {
    /// No library folder yet: the two choices of the first start.
    Choose,
    /// The open of this folder runs.
    Opening(PathBuf),
    /// LIB-048: the offer to make the lost database of a folder again.
    Lost(Lost),
    /// The library is open. The grid page of the library shows it.
    Open(PathBuf),
}

impl Page {
    /// The name of the child of the library page in `library.blp`. `items` is the count of items in the grid.
    /// `viewing`: the viewer of the open library shows an item.
    pub fn child(&self, items: usize, viewing: bool) -> &'static str {
        match self {
            Page::Choose => "choose",
            Page::Opening(_) => "opening",
            Page::Lost(_) => "lost",
            Page::Open(_) if items == 0 => "empty",
            Page::Open(_) if viewing => "viewer",
            Page::Open(_) => "grid",
        }
    }
}

/// The state of the library folder.
#[derive(Debug)]
pub struct Library {
    page: Page,
    /// The open library. It stays open while the open of another folder runs, and after that open fails.
    open: Option<PathBuf>,
    /// The folder of the settings file.
    saved: Option<PathBuf>,
}

impl Library {
    /// The state at the start. `saved` is the library folder of the settings. Returns the folder to open.
    pub fn start(saved: Option<PathBuf>) -> (Self, Option<PathBuf>) {
        let page = saved.clone().map_or(Page::Choose, Page::Opening);
        let open = match &page {
            Page::Opening(p) => Some(p.clone()),
            _ => None,
        };
        (
            Self {
                page,
                open: None,
                saved,
            },
            open,
        )
    }

    pub fn page(&self) -> &Page {
        &self.page
    }

    /// The owner chose `folder`. Returns `false`, and changes nothing, when an open runs. Else the open of `folder`
    /// starts. The old library stays open until the new open succeeds.
    pub fn choose(&mut self, folder: PathBuf) -> bool {
        if matches!(self.page, Page::Opening(_)) {
            return false;
        }
        self.page = Page::Opening(folder);
        true
    }

    /// The open of `folder` succeeded. `folder` is the canonical path. Returns the settings to save when the folder
    /// is not the folder of `settings`.
    pub fn opened(&mut self, folder: PathBuf, settings: &Settings) -> Option<Settings> {
        let save = self.saved.as_deref() != Some(folder.as_path());
        self.saved = Some(folder.clone());
        self.open = Some(folder.clone());
        self.page = Page::Open(folder.clone());
        save.then(|| Settings {
            library_folder: Some(folder),
            ..settings.clone()
        })
    }

    /// The open found a lost database (LIB-048): the page shows the offer.
    pub fn lost(&mut self, lost: Lost) {
        self.page = Page::Lost(lost);
    }

    /// The owner accepted the offer. Gives the folder to open with [`How::Rebuild`] or [`How::Finish`]. `None`, and no change, when the
    /// page shows no offer.
    pub fn accept(&mut self) -> Option<PathBuf> {
        let Page::Lost(l) = &self.page else {
            return None;
        };
        let folder = l.folder.clone();
        self.page = Page::Opening(folder.clone());
        Some(folder)
    }

    /// The owner declined the offer: as a failed open. Nothing changes on the disk, and the settings stay, so the next
    /// start shows the offer again.
    pub fn decline(&mut self) {
        if matches!(self.page, Page::Lost(_)) {
            self.failed();
        }
    }

    /// The open failed. The page goes back to the open library, else to the choice. The message comes from
    /// [`open_error`], [`make_error`] or the start of the thumbnails.
    pub fn failed(&mut self) {
        self.page = self.open.clone().map_or(Page::Choose, Page::Open);
    }
}

/// The message of a failed open (UI-007): what happened and what the owner can do.
pub fn open_error(folder: &Path, e: &db::Error) -> ErrorMessage {
    use db::Kind as K;
    let f = folder.display();
    let restore = format!(
        "If you have a copy of the file vernicia.db, close vernicia. {} Or choose another library folder. vernicia did \
         not change the database.",
        restore_text(&folder.join(db::DIR))
    );
    let (what, action): (String, &str) = match e.kind {
        K::NoLibrary => (
            format!("The library folder {f} is not available."),
            "Connect the drive that holds it, or choose another library folder in the menu.",
        ),
        K::Unsafe => (
            format!(
                "vernicia does not trust the files below {f}/.vernicia: {}.",
                e.text
            ),
            "Make sure that your user owns these files and that they are not links, or choose another library folder.",
        ),
        K::Newer => (
            format!("The library in {f} comes from a newer version of vernicia."),
            "Install the newer version of vernicia, or choose another library folder. vernicia did not change the library.",
        ),
        K::Foreign => (
            format!(
                "The folder {f} holds a .vernicia folder or database of another program: {}.",
                e.text
            ),
            "Choose another library folder. vernicia did not change these files.",
        ),
        K::Corrupt => (format!("The library database in {f} is damaged."), &restore),
        K::TrashId => (
            format!("vernicia cannot make a new database in {f}: {}.", e.text),
            "vernicia gives no folder of the trash such a number. Move this folder out of the trash, then start vernicia again. vernicia changed no file.",
        ),
        K::Migration => (
            format!(
                "vernicia could not update the library database in {f}: {}.",
                e.text
            ),
            "Make free space on the drive and open the library again. The old database is unchanged.",
        ),
        K::Busy => (
            format!("Another vernicia window or process uses the library in {f} now."),
            "Close each vernicia window, then start vernicia again. vernicia did not change the library.",
        ),
        _ => (
            format!("vernicia could not open the library in {f}: {}.", e.text),
            "Check that your user can read and write this folder, or choose another library folder.",
        ),
    };
    ErrorMessage {
        what,
        action: action.into(),
    }
}

/// The message when the default folder cannot be made.
pub fn make_error(folder: &Path, e: &std::io::Error) -> ErrorMessage {
    ErrorMessage {
        what: format!(
            "vernicia could not make the folder {}: {e}.",
            folder.display()
        ),
        action: "Make the folder yourself, or choose another library folder.".into(),
    }
}

/// The message when the folder of the settings has no library.
pub fn no_library_error(folder: &Path) -> ErrorMessage {
    ErrorMessage {
        what: format!(
            "The library folder {} of the settings has no vernicia library.",
            folder.display()
        ),
        action: "Choose the library folder again. vernicia did not change the folder.".into(),
    }
}

/// The warning when other users can write to the library folder: they can change and remove the photos. A folder
/// with the sticky bit (for example /tmp) gives no warning here.
pub fn shared_warning(folder: &Path, mode: u32) -> Option<ErrorMessage> {
    (mode & 0o022 != 0 && mode & 0o1000 == 0).then(|| ErrorMessage {
        what: format!(
            "Other users can write to the library folder {}. They can change and remove your photos.",
            folder.display()
        ),
        action: "Remove the write permission of the group and other users from the folder, or choose another library folder."
            .into(),
    })
}

/// The message when no cache folder is known.
pub fn no_cache_error() -> ErrorMessage {
    ErrorMessage {
        what: "vernicia found no cache folder: XDG_CACHE_HOME and HOME are not set.".into(),
        action: "Start vernicia from a session that sets HOME.".into(),
    }
}

/// The message when the thumbnails do not start: no helper program, no cache, no thread.
pub fn thumbs_error(e: &str) -> ErrorMessage {
    ErrorMessage {
        what: format!("vernicia could not start the thumbnails: {e}."),
        action:
            "Check the installation of vernicia and the cache folder, then open the library again."
                .into(),
    }
}

/// The message when the worker thread of the open stopped with a panic.
pub fn internal_error() -> ErrorMessage {
    ErrorMessage {
        what: "The open of the library stopped with an internal error.".into(),
        action: "Start vernicia again. When the error comes again, choose another library folder."
            .into(),
    }
}

/// The message when the settings file does not get the new library folder.
pub fn save_error(e: &vernicia_core::settings::Error) -> ErrorMessage {
    ErrorMessage {
        what: format!("vernicia could not save the library folder in the settings: {e}."),
        action: "Check that your user can write the settings folder. At the next start, choose the folder again."
            .into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(kind: db::Kind) -> db::Error {
        db::Error::new(kind, "detail")
    }

    #[test]
    fn default_and_cache_folders() {
        assert_eq!(
            default_folder(Some("/users/u".into())),
            Some(PathBuf::from("/users/u/Pictures/vernicia"))
        );
        assert_eq!(default_folder(Some("rel".into())), None);
        assert_eq!(default_folder(None), None);
        assert_eq!(
            cache_folder(Some("/c".into()), Some("/users/u".into())),
            Some(PathBuf::from("/c/vernicia"))
        );
        assert_eq!(
            cache_folder(Some("".into()), Some("/users/u".into())),
            Some(PathBuf::from("/users/u/.cache/vernicia"))
        );
        assert_eq!(cache_folder(Some("rel".into()), None), None);
    }

    /// LIB-001: no saved folder gives the choice. A saved folder opens at once.
    #[test]
    fn start_with_and_without_a_saved_folder() {
        let (l, open) = Library::start(None);
        assert_eq!((l.page(), open), (&Page::Choose, None));
        assert_eq!(l.page().child(0, false), "choose");
        assert_eq!(Page::Open("/l".into()).child(0, false), "empty");
        assert_eq!(Page::Open("/l".into()).child(1, false), "grid");
        assert_eq!(Page::Open("/l".into()).child(1, true), "viewer");
        assert_eq!(Page::Opening("/l".into()).child(1, true), "opening");
        let (l, open) = Library::start(Some("/lib".into()));
        assert_eq!(l.page(), &Page::Opening("/lib".into()));
        assert_eq!(open, Some(PathBuf::from("/lib")));
    }

    /// The first choice saves the folder. A failed change keeps the open library. A failed first open goes back to
    /// the choice. A second choice during an open is refused. The settings to save keep the other values.
    #[test]
    fn choose_open_fail_and_change() {
        let s = Settings {
            cache_limit_mib: 7,
            ..Settings::default()
        };
        let (mut l, _) = Library::start(None);
        assert!(l.choose("/a".into()));
        assert!(!l.choose("/b".into()), "a second open during an open");
        l.failed();
        assert_eq!(l.page(), &Page::Choose);
        assert!(l.choose("/a".into()));
        let saved = l.opened("/a".into(), &s).expect("a new folder is saved");
        assert_eq!(saved.library_folder.as_deref(), Some(Path::new("/a")));
        assert_eq!(saved.cache_limit_mib, 7);
        assert_eq!(l.page(), &Page::Open("/a".into()));
        assert!(l.choose("/b".into()));
        l.failed();
        assert_eq!(l.page(), &Page::Open("/a".into()));
        assert!(l.choose("/a".into()));
        assert!(
            l.opened("/a".into(), &s).is_none(),
            "the saved folder is not saved again"
        );
        let (mut l, _) = Library::start(Some("/s".into()));
        assert!(l.opened("/s".into(), &s).is_none());
    }

    /// LIB-048: the page with the offer. Accept gives the folder one time. Decline goes back to the open library, else
    /// to the choice. Control: with no offer, accept and decline change nothing.
    #[test]
    fn the_offer_is_accepted_or_declined() {
        let lost = |unfinished| Lost {
            folder: "/l".into(),
            trash: Some("/l/.vernicia/trash".into()),
            unfinished,
            unread: unfinished.then(|| (2, "2023".into())),
            restore: "RESTORE".into(),
        };
        let (mut l, _) = Library::start(Some("/l".into()));
        assert_eq!(l.accept(), None);
        l.decline();
        assert_eq!(l.page(), &Page::Opening("/l".into()));
        l.lost(lost(false));
        assert_eq!(l.page().child(0, false), "lost");
        l.decline();
        assert_eq!(l.page(), &Page::Choose);
        l.lost(lost(false));
        assert_eq!(l.accept(), Some("/l".into()));
        assert_eq!(l.page(), &Page::Opening("/l".into()));
        assert_eq!(l.accept(), None);
        let s = Settings::default();
        l.opened("/open".into(), &s);
        assert!(l.choose("/l".into()));
        l.lost(lost(true));
        l.decline();
        assert_eq!(l.page(), &Page::Open("/open".into()));
        for unfinished in [false, true] {
            let t = lost(unfinished).text();
            for part in [
                "library folder /l",
                "Ratings, tags, titles and events",
                "are lost",
                "vernicia changes none of your photos.",
                "Files in the trash stay in the trash folder /l/.vernicia/trash.",
            ] {
                assert!(t.contains(part), "{part}: {t}");
            }
            let part = "could not read 2 files or folders. The first one is /l/2023.";
            assert_eq!(t.contains(part), unfinished, "{t}");
            assert_eq!(lost(unfinished).can_finish(), unfinished);
            for part in ["RESTORE", "wait until it ends"] {
                assert_eq!(t.contains(part), !unfinished, "{t}");
            }
        }
        let none = Lost {
            trash: None,
            ..lost(false)
        };
        assert!(!none.text().contains("trash"));
    }

    /// The folders of the environment: XDG values first, then HOME. The cap comes from the setting.
    #[test]
    fn env_from_the_variables() {
        let vars = |xdg: bool| {
            move |k: &str| match k {
                "HOME" => Some(OsString::from("/users/u")),
                "XDG_STATE_HOME" if xdg => Some("/s".into()),
                "XDG_CACHE_HOME" if xdg => Some("/c".into()),
                _ => None,
            }
        };
        let e = Env::new(vars(true), 2);
        assert_eq!(e.state_home.as_deref(), Some(Path::new("/s")));
        assert_eq!(e.cache.as_deref(), Some(Path::new("/c/vernicia")));
        assert_eq!(e.cache_cap, 2 << 20);
        let e = Env::new(vars(false), 1);
        assert_eq!(
            e.state_home.as_deref(),
            Some(Path::new("/users/u/.local/state"))
        );
        assert_eq!(
            e.cache.as_deref(),
            Some(Path::new("/users/u/.cache/vernicia"))
        );
        let e = Env::new(|_| None, 1);
        assert!(e.state_home.is_none() && e.cache.is_none());
    }

    /// No settings path is an error with an action. A panic of the save thread gives a message. Control: a good
    /// save gives none.
    #[test]
    fn save_errors_reach_the_owner() {
        let e = save_settings(None, &Settings::default()).unwrap_err();
        assert!(
            e.what.contains("not set") && e.action.ends_with('.'),
            "{e:?}"
        );
        assert!(save_message::<()>(Err(())).is_some());
        assert_eq!(save_message::<()>(Ok(Err(e.clone()))), Some(e));
        assert_eq!(save_message::<()>(Ok(Ok(()))), None);
    }

    #[test]
    fn label_cap_and_warning() {
        assert_eq!(use_default_label(Path::new("/h/P")), "Use /h/P");
        assert_eq!(cache_cap(1), 1 << 20);
        assert_eq!(cache_cap(u32::MAX), u64::from(u32::MAX) << 20);
        for mode in [0o40755, 0o40700, 0o41777, 0o41775] {
            assert_eq!(shared_warning(Path::new("/l"), mode), None, "{mode:o}");
        }
        for mode in [0o40775, 0o40757, 0o40777] {
            let w = shared_warning(Path::new("/l"), mode).expect("a warning");
            assert!(w.what.contains("/l") && w.action.ends_with('.'), "{w:?}");
        }
    }

    /// UI-007: each message names the folder, says what happened, and gives an action.
    #[test]
    fn each_open_error_has_a_cause_and_an_action() {
        use db::Kind as K;
        for kind in [
            K::NoLibrary,
            K::Io,
            K::Unsafe,
            K::Sqlite,
            K::Newer,
            K::Foreign,
            K::Corrupt,
            K::Migration,
            K::Writer,
            K::Busy,
            K::TrashId,
        ] {
            let m = open_error(Path::new("/my/lib"), &err(kind));
            assert!(m.what.contains("/my/lib"), "{kind:?}: {m:?}");
            assert!(
                m.action.len() > 20 && m.action.ends_with('.'),
                "{kind:?}: {m:?}"
            );
        }
        let m = make_error(Path::new("/x"), &std::io::Error::other("no space"));
        assert!(m.what.contains("no space") && m.action.ends_with('.'));
        let m = thumbs_error("no helper");
        assert!(m.what.contains("no helper") && m.action.ends_with('.'));
        for m in [
            no_library_error(Path::new("/x")),
            no_cache_error(),
            internal_error(),
        ] {
            assert!(m.action.ends_with('.'), "{m:?}");
        }
    }
}
