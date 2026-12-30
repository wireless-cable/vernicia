//! The locked pictures in the window (section 21 of the requirements): the dialog, the locked view and its close.

use std::os::fd::BorrowedFd;
use std::os::unix::fs::PermissionsExt;
use std::process::Stdio;
use std::sync::Arc;

use vernicia_core::db::Db;
use vernicia_core::pool::Pool;
use vernicia_core::thumbs::{DEFAULT_CAP, GenError, Generator, Place, Thumb, Thumbs};
use vernicia_core::vault::moves::{Stop, lock};
use vernicia_core::vault::slots::{FreePassword, new_lock, prepare_library};
use vernicia_core::vault::{Key, Kind, SecretString, folder};
use vernicia_platform::helper::HelperProc;
use vernicia_viewmodel::vault as text;

use super::*;

#[path = "desktop.rs"]
pub mod desktop;

pub const PASSWORD: &str = "four words make one";
const OTHER: &str = "five other words make two";
pub const LOCK: &str = "Lock the Selected Pictures…";
pub const OPEN: &str = "Open Locked Pictures…";
pub const LOCK_AGAIN: &str = "Lock Again";

struct Slot(HelperProc);

impl Generator for Slot {
    fn thumb(&mut self, file: BorrowedFd<'_>, edge: u32) -> Result<Thumb, GenError> {
        let (jpeg, phash) = self.0.thumb(file, edge).unwrap().unwrap();
        Ok(Thumb { jpeg, phash })
    }
}

/// A folder that nobody can read until the drop, also when the test fails: the next run removes the folder.
struct Blocked<'a>(&'a Path);

impl<'a> Blocked<'a> {
    fn new(dir: &'a Path) -> Self {
        let b = Self(dir);
        b.mode(0o000);
        b
    }

    fn mode(&self, m: u32) {
        std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(m)).unwrap();
    }
}

impl Drop for Blocked<'_> {
    fn drop(&mut self) {
        self.mode(0o700);
    }
}

/// Runs `f` on the library of `home` while no app has it.
pub fn with_db<T>(home: &Home, f: impl FnOnce(&Db) -> T) -> T {
    f(&Db::open_at(&home.path("lib"), &home.path("state")).unwrap())
}

fn sql(home: &Home, text: &str) {
    let text = text.to_owned();
    with_db(home, |db| {
        let r = db.writer().call(move |c| c.execute_batch(&text)).recv();
        r.unwrap().unwrap();
    });
}

fn count(home: &Home, table: &str) -> i64 {
    let q = format!("SELECT count(*) FROM {table}");
    with_db(home, |db| {
        let c = db.reader().unwrap();
        c.query_row(&q, [], |r| r.get(0)).unwrap()
    })
}

/// Makes a lock with [`PASSWORD`] and moves the first `n` photos of the grid into it. Gives the recovery key.
pub fn lock_first(home: &Home, n: usize) -> String {
    lock_with(home, n, PASSWORD)
}

/// [`lock_first`] with the password `password`, which no lock has.
fn lock_with(home: &Home, n: usize, password: &str) -> String {
    let program = Path::new(env!("CARGO_BIN_EXE_vernicia")).with_file_name("vernicia-helper");
    let log = Box::new(|| Box::new(|_: &[u8]| {}) as Box<dyn FnMut(&[u8]) + Send>);
    let helper = HelperProc::new(&program, &[], vernicia_proto::Role::Image, log).unwrap();
    let pool = Arc::new(Pool::with_helpers(vec![Slot(helper)]).unwrap());
    let thumbs = Thumbs::open(&home.path("cache/vernicia"), DEFAULT_CAP, pool).unwrap();
    with_db(home, |db| {
        // As the app: the first lock needs the stored id.
        thumbs.set_place(Place::new(db.library(), &db.library_id().unwrap()));
        let never = Arc::new(AtomicBool::new(false));
        let free = FreePassword::check(None, SecretString::from(password), &never).unwrap();
        let key = Key::generate();
        let prepare = || prepare_library(db, &thumbs, &never);
        let dir = folder(db).unwrap();
        use std::os::fd::AsFd;
        let added = new_lock(dir.as_fd(), &key, free, &prepare, &never).unwrap();
        let all = vernicia_core::grid::entries(&db.reader().unwrap()).unwrap();
        let ids: Vec<_> = all.iter().take(n).map(|e| e.id).collect();
        let r = lock(
            db,
            &thumbs,
            &vernicia_testkit::library::NoMedia,
            &added.opened,
            &ids,
            &Stop::default(),
        );
        // A photo of a series takes its series with it.
        assert!(r.failed.is_empty() && r.done.len() >= n, "{r:?}");
        use vernicia_core::vault::ExposeSecret;
        key.recovery().expose_secret().to_owned()
    })
}

/// How often the clean of the backups ran.
fn cleans(log: &Path) -> usize {
    let text = std::fs::read_to_string(log).unwrap();
    text.matches("clean of the backups: ").count()
}

fn wait_cleans(log: &Path, n: usize) {
    let end = Instant::now() + DEADLINE;
    while cleans(log) < n {
        assert!(Instant::now() < end, "{} cleans", cleans(log));
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Starts the app with its log in a file.
pub fn start_logged(home: &Home, env: &[(&str, &str)]) -> (App, PathBuf) {
    assert!(std::env::var_os(RUN_MARKER).is_some());
    let log = home.path("log");
    let mut c = Command::new(env!("CARGO_BIN_EXE_vernicia"));
    for (n, d) in [
        ("HOME", "home"),
        ("XDG_CONFIG_HOME", "config"),
        ("XDG_CACHE_HOME", "cache"),
        ("XDG_STATE_HOME", "state"),
    ] {
        c.env(n, home.path(d));
    }
    c.env("PATH", NO_PROGRAMS).envs(env.iter().copied());
    c.stderr(Stdio::from(std::fs::File::create(&log).unwrap()));
    (App(c.spawn().unwrap()), log)
}

pub async fn wait_cells(a11y: &AccessibilityConnection, n: usize) -> Vec<String> {
    wait_for(a11y, &format!("{n} cells"), |t| {
        Some(cells(t)).filter(|c| c.len() == n && c.iter().all(|c| !c.contains("loading")))
    })
    .await
}

pub async fn wait_label(a11y: &AccessibilityConnection, part: &str) -> String {
    wait_for(a11y, part, |t| {
        let mut l = t.iter().filter(|n| n.name.contains(part));
        l.next().map(|n| n.name.clone())
    })
    .await
}

/// The items of the main menu, in their order.
pub async fn menu(a11y: &AccessibilityConnection, keys: &Keys<'_>) -> Vec<String> {
    keys.press(key::F10).await;
    let mut names = wait_for(a11y, "the menu", |n| {
        let items = n.iter().filter(|n| n.role == Role::MenuItem);
        let v: Vec<_> = items.map(|n| n.name.clone()).collect();
        (!v.is_empty() && v.iter().all(|n| !n.is_empty())).then_some(v)
    })
    .await;
    names.sort();
    names
}

pub async fn choose(a11y: &AccessibilityConnection, keys: &Keys<'_>, item: &str) {
    menu(a11y, keys).await;
    press(a11y, item, Role::MenuItem).await;
}

pub async fn type_password(a11y: &AccessibilityConnection, keys: &Keys<'_>, text: &str) {
    wait_for_focus(a11y, "Password").await;
    keys.text(text).await;
    keys.press(key::RETURN).await;
}

async fn type_new(a11y: &AccessibilityConnection, keys: &Keys<'_>, one: &str, two: &str) {
    wait_for_focus(a11y, "New password").await;
    keys.text(one).await;
    keys.press(key::TAB).await;
    wait_for_focus(a11y, "The same password again").await;
    keys.text(two).await;
    keys.press(key::RETURN).await;
}

const WROTE: &str = "I wrote the key down";
const SPACE: i32 = 65;

/// The button `name` reacts to the user.
pub async fn works(a11y: &AccessibilityConnection, name: &str) -> bool {
    let t = app_tree(a11y).await;
    let state = find(&t, name, Role::Button).proxy.get_state().await;
    state.unwrap().contains(State::Sensitive)
}

pub async fn wait_works(a11y: &AccessibilityConnection, name: &str, on: bool) {
    let end = Instant::now() + DEADLINE;
    while works(a11y, name).await != on {
        assert!(Instant::now() < end, "{name}: not {on}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The recovery key on its page. Its name for a screen reader is "Recovery key".
async fn key_text(a11y: &AccessibilityConnection) -> String {
    wait_for(a11y, "the key", |t| {
        has(t, "Recovery key", Role::Label).then_some(())
    })
    .await;
    let t = app_tree(a11y).await;
    let n = find(&t, "Recovery key", Role::Label);
    let text = n.proxy.proxies().await.unwrap().text().await.unwrap();
    let key = text.get_text(0, -1).await.unwrap();
    assert!(key.starts_with("AGE-SECRET-KEY-PQ-1"), "{}", key.len());
    key
}

/// From the menu to the page of the recovery key of a new lock for the newest photo. It is not the first lock when
/// `first` is false.
async fn to_recovery(a11y: &AccessibilityConnection, keys: &Keys<'_>, first: bool) -> String {
    select_first(a11y, keys).await;
    choose(a11y, keys, LOCK).await;
    wait_for_focus(a11y, "Password").await;
    press(a11y, "New Lock…", Role::Button).await;
    type_new(a11y, keys, OTHER, OTHER).await;
    if first {
        press_when_there(a11y, "I Understand").await;
    }
    key_text(a11y).await
}

/// All that an accessibility program can read in the window: names, descriptions and texts.
async fn all_text(a11y: &AccessibilityConnection) -> String {
    let mut out = String::new();
    for n in app_tree(a11y).await {
        out += &format!("{}\n", n.name);
        out += &n.proxy.description().await.unwrap_or_default();
        if let Ok(p) = n.proxy.proxies().await
            && let Ok(t) = p.text().await
        {
            out += &t.get_text(0, -1).await.unwrap_or_default();
        }
        out.push('\n');
    }
    out
}

/// Opens the locked view with `text`, and gives its cells.
pub async fn open_with(
    a11y: &AccessibilityConnection,
    keys: &Keys<'_>,
    text: &str,
    n: usize,
) -> Vec<String> {
    choose(a11y, keys, OPEN).await;
    type_password(a11y, keys, text).await;
    wait_for(a11y, "the lock button", |t| {
        has(t, LOCK_AGAIN, Role::Button).then_some(())
    })
    .await;
    wait_cells(a11y, n).await
}

/// Selects the newest photo from any widget of the window.
pub async fn select_first(a11y: &AccessibilityConnection, keys: &Keys<'_>) {
    while !focused(a11y)
        .await
        .iter()
        .any(|(_, r)| *r == Role::TableCell)
    {
        let before = focused(a11y).await;
        keys.press(key::TAB).await;
        let end = Instant::now() + DEADLINE;
        while focused(a11y).await == before {
            assert!(Instant::now() < end, "Tab does not leave {before:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    keys.press(key::HOME).await;
    wait_label(a11y, "1 item selected").await;
}

/// The window actions that work now.
pub fn enabled() -> Vec<String> {
    let mut all = quoted(&gdbus(BUS_WINDOW, "org.gtk.Actions.List", &[]));
    all.retain(|a| gdbus(BUS_WINDOW, "org.gtk.Actions.Describe", &[a]).starts_with("((true"));
    all.sort();
    all
}

/// Waits until the main window is the only one, and gives it the key events. Xvfb has no window manager that does it.
pub async fn back(home: &Home, a11y: &AccessibilityConnection) {
    wait_for(a11y, "no dialog", |n| {
        let tops = |n: &&Node| matches!(n.role, Role::Frame | Role::Dialog | Role::Window);
        (n.iter().filter(tops).count() == 1).then_some(())
    })
    .await;
    present(home, a11y).await;
}

pub async fn ctrl_l(keys: &Keys<'_>) {
    keys.send(key::CONTROL_L, "", KeySynthType::Press).await;
    keys.press(46).await;
    keys.send(key::CONTROL_L, "", KeySynthType::Release).await;
}

async fn ctrl_q(keys: &Keys<'_>) {
    keys.send(key::CONTROL_L, "", KeySynthType::Press).await;
    keys.press(24).await;
    keys.send(key::CONTROL_L, "", KeySynthType::Release).await;
}

/// The names and roles of the window with no cell and no count of the selection.
fn window(n: &[Node<'_>]) -> BTreeSet<String> {
    n.iter()
        .filter(|n| !n.name.starts_with("Photo, ") && !n.name.contains("selected"))
        .map(|n| format!("{} ({:?})", n.name, n.role))
        .collect()
}

/// IT-VLT-001, IT-VLT-010, IT-VLT-011, IT-VLT-014, IT-VLT-020, IT-VLT-021, IT-VLT-041: the first lock from the menu to the
/// report. The picture then shows only in the locked view, which opens with the password and with the recovery key. The
/// normal window is the same before and after.
#[test]
fn a_picture_goes_into_a_new_lock_and_shows_only_there() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-lock");
    let lib = three_photos(&home);
    let before_files = library_bytes(&lib);
    let shown = home.path("shown");
    let (mut app, log) = start_logged(&home, &[(FILE_MANAGER, shown.to_str().unwrap())]);
    block_on(async {
        let a11y = connect().await;
        let all = wait_cells(&a11y, 3).await;
        let keys = Keys::new(&a11y).await;
        let normal = window(&app_tree(&a11y).await);
        let commands = menu(&a11y, &keys).await;
        assert!(commands.contains(&LOCK.into()) && commands.contains(&OPEN.into()));
        keys.press(key::ESCAPE).await;

        // Without a store, each password is wrong.
        choose(&a11y, &keys, OPEN).await;
        wait_for_focus(&a11y, "Password").await;
        let first_dialog = window(&app_tree(&a11y).await);
        type_password(&a11y, &keys, PASSWORD).await;
        wait_label(&a11y, text::WRONG).await;
        keys.press(key::ESCAPE).await;
        back(&home, &a11y).await;

        // A lock with no selection.
        choose(&a11y, &keys, LOCK).await;
        wait_label(&a11y, text::NOTHING_SELECTED).await;
        press(&a11y, "Close", Role::Button).await;
        back(&home, &a11y).await;

        select_first(&a11y, &keys).await;
        choose(&a11y, &keys, LOCK).await;
        wait_for_focus(&a11y, "Password").await;
        let first_lock_dialog = window(&app_tree(&a11y).await);
        assert_ne!(first_lock_dialog, first_dialog, "control");
        type_password(&a11y, &keys, PASSWORD).await;
        wait_label(&a11y, text::WRONG).await;
        press(&a11y, "New Lock…", Role::Button).await;
        for (one, two, error) in [
            (PASSWORD, "another one here", text::DIFFERENT),
            ("elevenchars", "elevenchars", "12 characters or more."),
        ] {
            type_new(&a11y, &keys, one, two).await;
            wait_for(&a11y, error, |t| {
                let alert = |n: &&Node| n.name.contains(error) && !n.name.starts_with("Choose");
                t.iter().find(alert).map(|_| ())
            })
            .await;
        }
        assert!(!lib.join(".vernicia/vault").exists());
        type_new(&a11y, &keys, PASSWORD, PASSWORD).await;
        // VLT-041: the keyboard and a screen reader reach each fact. The key Enter does not skip the text.
        for (heading, facts) in text::LIMITS {
            for row in [heading].iter().chain(facts) {
                wait_for_focus(&a11y, row).await;
                keys.press(key::RETURN).await;
                keys.press(key::DOWN).await;
            }
        }
        // The way back keeps the password.
        keys.press(key::ESCAPE).await;
        wait_for_focus(&a11y, "New password").await;
        keys.press(key::RETURN).await;
        press_when_there(&a11y, "I Understand").await;
        let shown = key_text(&a11y).await;
        keys.press(key::ESCAPE).await;
        press_when_there(&a11y, "Back").await;
        wait_for_focus(&a11y, "New password").await;
        keys.press(key::RETURN).await;
        press_when_there(&a11y, "I Understand").await;
        assert_eq!(
            key_text(&a11y).await,
            shown,
            "the owner can have the first key"
        );
        // VLT-014: no lock starts before the owner has the key or declines it.
        let main = "Lock the Pictures";
        assert!(!works(&a11y, main).await);
        keys.press(key::RETURN).await;
        for on in [true, false] {
            keys.tab_to(&a11y, WROTE, Role::CheckBox).await;
            keys.press(SPACE).await;
            wait_works(&a11y, main, on).await;
        }
        let warning = "a forgotten password loses the pictures of this lock for good";
        let warns = |t: &[Node<'_>]| t.iter().any(|n| n.name.contains(warning));
        assert!(!warns(&app_tree(&a11y).await));
        keys.tab_to(
            &a11y,
            "Save a recovery key (recommended)",
            Role::RadioButton,
        )
        .await;
        keys.press(key::DOWN).await;
        wait_for_focus(&a11y, "Go on without a recovery key").await;
        keys.press(SPACE).await;
        wait_for(&a11y, "the warning and no key", |t| {
            (warns(t) && !has(t, "Recovery key", Role::Label)).then_some(())
        })
        .await;
        assert!(
            !lib.join(".vernicia/vault").exists(),
            "a page writes nothing"
        );
        press(&a11y, main, Role::Button).await;
        wait_label(&a11y, "Pictures that vernicia locked: 1.").await;
        press(&a11y, "Close", Role::Button).await;
        let left = wait_cells(&a11y, 2).await;
        back(&home, &a11y).await;
        let files = library_bytes(&lib);
        let gone: Vec<_> = before_files
            .keys()
            .filter(|p| !files.contains_key(*p))
            .collect();
        assert_eq!(gone.len(), 1, "{gone:?}");
        assert!(lib.join(".vernicia/vault").is_dir());

        // VLT-020: the window and the first dialogs do not tell that the store exists.
        let missing: Vec<_> = all.iter().filter(|c| !left.contains(c)).cloned().collect();
        assert_eq!(window(&app_tree(&a11y).await), normal);
        assert_eq!(menu(&a11y, &keys).await, commands);
        keys.press(key::ESCAPE).await;
        select_first(&a11y, &keys).await;
        for (command, dialog) in [(OPEN, first_dialog), (LOCK, first_lock_dialog)] {
            choose(&a11y, &keys, command).await;
            wait_for_focus(&a11y, "Password").await;
            assert_eq!(window(&app_tree(&a11y).await), dialog, "{command}");
            keys.press(key::ESCAPE).await;
            back(&home, &a11y).await;
        }

        for secret in [PASSWORD, &shown] {
            assert_eq!(open_with(&a11y, &keys, secret, 1).await, missing);
            if secret != PASSWORD {
                // The offer of a new password. The owner can do it later.
                wait_label(&a11y, "You opened this lock with its recovery key.").await;
                press(&a11y, "Cancel", Role::Button).await;
                back(&home, &a11y).await;
            }
            back(&home, &a11y).await;
            let view = app_tree(&a11y).await;
            assert!(
                view.iter().all(|n| n.role != Role::PageTab),
                "a page switch"
            );
            // VLT-021: all commands that work, also the ones with no widget. `import-paths` only gives the refusal.
            let works = [
                "change-lock-password",
                "close-locked-pictures",
                "dismiss-error",
                "import-paths",
                "unlock-for-good",
            ];
            assert_eq!(enabled(), works);
            let items = ["Change Password…", LOCK_AGAIN, "Unlock for Good…"];
            assert_eq!(menu(&a11y, &keys).await, items);
            keys.press(key::ESCAPE).await;
            wait_for(&a11y, "no menu", |n| {
                n.iter().all(|n| n.role != Role::MenuItem).then_some(())
            })
            .await;
            // The key of the trash does nothing. The viewer shows the full picture.
            select_first(&a11y, &keys).await;
            // VIEW-015: the menu of the picture is the one of the locked view.
            keys.press(key::MENU).await;
            let items = [LOCK_AGAIN, "Open", "Unlock for Good…"];
            assert_eq!(photo_menu(&a11y).await, items);
            keys.press(key::ESCAPE).await;
            wait_for(&a11y, "no menu of the picture", |n| {
                n.iter().all(|n| n.role != Role::MenuItem).then_some(())
            })
            .await;
            wait_for_focused(&a11y, Role::TableCell).await;
            assert!(!enabled().contains(&"trash".into()));
            keys.press(key::DELETE).await;
            keys.press(key::RETURN).await;
            wait_label(&a11y, "00.jpg, full image").await;
            wait_for_panel(&a11y).await;
            // VIEW-022: the panel has no path of the encrypted file and no button for it.
            let view = app_tree(&a11y).await;
            find(&view, "Taken", Role::Label);
            assert!(!has(&view, "Folder", Role::Label));
            assert!(!has(&view, "Open File Location", Role::Button));
            assert!(!can_select(&a11y, "00.jpg").await);
            // VIEW-015: the viewer has no menu here, and no path goes to the file manager.
            click_with(&a11y, "00.jpg, full image", Role::Image, "b3c").await;
            keys.press(key::MENU).await;
            let args = ["open-location", "[]", "@a{sv} {}"];
            gdbus(BUS_WINDOW, "org.gtk.Actions.Activate", &args);
            // The focus moves after GTK handled the click and the key before it.
            wait_for_focused(&a11y, Role::Image).await;
            keys.press(key::TAB).await;
            let end = Instant::now() + DEADLINE;
            while focused(&a11y).await.iter().any(|f| f.1 == Role::Image) {
                assert!(Instant::now() < end, "Tab does not leave the picture");
                std::thread::sleep(Duration::from_millis(20));
            }
            let view = app_tree(&a11y).await;
            assert!(view.iter().all(|n| n.role != Role::MenuItem), "a menu");
            ctrl_l(&keys).await;
            assert_eq!(wait_cells(&a11y, 2).await, left);
            let lib_view = app_tree(&a11y).await;
            assert!(!has(&lib_view, LOCK_AGAIN, Role::Button));
            assert!(lib_view.iter().all(|n| !n.name.contains("00.jpg")));
        }
        ctrl_q(&keys).await;
    });
    wait_end(&mut app, DEADLINE);
    closed_cleanly(&home, &lib, "after a locked view");
    assert!(!shown.exists(), "a path went to the file manager");
    let log = std::fs::read_to_string(log).unwrap();
    assert!(!log.is_empty(), "control");
    for bad in ["00.jpg", "AGE-SECRET", PASSWORD, "2024/05/17"] {
        assert!(!log.contains(bad), "{bad}: {log}");
    }
}

/// IT-SET-001 (folder): during the open of a library, a new folder gives a message. The settings dialog shows the folder as
/// soon as the library is open.
#[test]
fn the_settings_dialog_works_during_the_open_of_a_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-slow-open");
    let lib = three_photos(&home);
    let other = home.path("other");
    std::fs::create_dir_all(&other).unwrap();
    let hold = Hold::new(&home);
    hold.set("open");
    let (_app, _) = start_logged(&home, &[hold.env()]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        hold.reached("open");
        for change in [true, false] {
            open_preferences(a11y, keys).await;
            wait_label(a11y, "No library is open.").await;
            if change {
                change_library(a11y, keys, &other).await;
                wait_label(a11y, "vernicia did not open the folder").await;
                present(&home, a11y).await;
            }
        }
        hold.go("open");
        wait_label(a11y, lib.canonicalize().unwrap().to_str().unwrap()).await;
    });
}

/// VLT-022: the settings dialog opens behind the password dialog, through the session bus. The locked view closes it, so
/// *Lock Again* is in reach.
#[test]
fn the_locked_view_closes_the_settings_dialog() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-settings");
    three_photos(&home);
    lock_first(&home, 1);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        choose(&a11y, &keys, OPEN).await;
        wait_for_focus(&a11y, "Password").await;
        let args = ["preferences", "[]", "@a{sv} {}"];
        gdbus(BUS_WINDOW, "org.gtk.Actions.Activate", &args);
        let settings = |n: &[Node<'_>]| has(n, "Preferences", Role::Dialog);
        wait_for(&a11y, "the settings dialog", |n| settings(n).then_some(())).await;
        type_password(&a11y, &keys, PASSWORD).await;
        wait_for(&a11y, "the locked view", |n| {
            has(n, LOCK_AGAIN, Role::Button).then_some(())
        })
        .await;
        wait_for(&a11y, "no settings dialog", |n| {
            (!settings(n)).then_some(())
        })
        .await;
    });
}

/// IT-VLT-004: the owner moves a picture out of the lock for good. After a cancel, it stays.
#[test]
fn an_unlock_for_good_brings_the_picture_into_the_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-unlock");
    let lib = three_photos(&home);
    let before = library_bytes(&lib);
    lock_first(&home, 2);
    assert_eq!(library_bytes(&lib).len(), 1, "control");
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 1).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 2).await;
        back(&home, &a11y).await;
        select_first(&a11y, &keys).await;
        for (button, cells) in [("Cancel", 2), ("Unlock for Good", 1)] {
            choose(&a11y, &keys, "Unlock for Good…").await;
            wait_label(&a11y, "Selected: 1. vernicia moves these pictures back").await;
            press(&a11y, button, Role::Button).await;
            if cells == 1 {
                wait_label(&a11y, "moved into the library: 1.").await;
                press(&a11y, "Close", Role::Button).await;
            }
            wait_cells(&a11y, cells).await;
            back(&home, &a11y).await;
        }
        // The last picture goes: the lock stays, and the page tells how to use it.
        select_first(&a11y, &keys).await;
        choose(&a11y, &keys, "Unlock for Good…").await;
        press_when_there(&a11y, "Unlock for Good").await;
        press_when_there(&a11y, "Close").await;
        wait_label(&a11y, "No Pictures in This Lock").await;
        back(&home, &a11y).await;
        press(&a11y, LOCK_AGAIN, Role::Button).await;
        wait_cells(&a11y, 3).await;
    });
    let now = library_bytes(&lib);
    assert_eq!(now.len(), 3);
    assert!(now.iter().all(|(p, b)| before[p] == *b));
}

/// IT-VLT-021, IT-VLT-022: no import runs in the locked view, and the end of the window closes the view.
#[test]
fn the_locked_view_takes_no_import_and_closes_with_the_window() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-quit");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    let new = home.path("new.jpg");
    let photo = fixture_photo(9, 90, "2024:05:01 10:00:00", None);
    std::fs::write(&new, photo).unwrap();
    let mut app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 1).await;
        open_in_app(&home, &[&new]);
        wait_label(&a11y, "vernicia did not import the files").await;
        press(&a11y, "Dismiss the error message", Role::Button).await;
        back(&home, &a11y).await;
        // Control: the library takes the same file.
        ctrl_l(&keys).await;
        wait_cells(&a11y, 2).await;
        open_in_app(&home, &[&new]);
        wait_label(&a11y, "Copy the files into the library").await;
        press(&a11y, "Cancel", Role::Button).await;
        back(&home, &a11y).await;
        open_with(&a11y, &keys, PASSWORD, 1).await;
        back(&home, &a11y).await;
        ctrl_q(&keys).await;
    });
    wait_end(&mut app, DEADLINE);
    closed_cleanly(&home, &lib, "with an open locked view");
}

/// Section 3.12, *Close of the locked view*: a read of the view hangs. The pictures go at once, the library comes when the
/// read ends, and the program ends when it never ends.
#[test]
fn a_view_that_does_not_close_shows_no_picture_and_ends_the_program() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-hang");
    three_photos(&home);
    lock_first(&home, 1);
    for (ms, ends) in [("6000", false), ("600000", true)] {
        let (mut app, _) = start_logged(&home, &[("VERNICIA_TEST_VIEW_HANGS_MS", ms)]);
        block_on(async {
            let a11y = connect().await;
            wait_cells(&a11y, 2).await;
            let keys = Keys::new(&a11y).await;
            open_with(&a11y, &keys, PASSWORD, 1).await;
            back(&home, &a11y).await;
            ctrl_l(&keys).await;
            wait_label(&a11y, "Closing the Locked Pictures…").await;
            assert_eq!(cells(&app_tree(&a11y).await), Vec::<String>::new());
            if !ends {
                wait_cells(&a11y, 2).await;
            }
        });
        if ends {
            wait_end(&mut app, 3 * DEADLINE);
        }
    }
}

/// IT-VLT-031: one message names the backup that vernicia cannot clean. The hashes go when it was on the screen, so the
/// next start has no message.
#[test]
fn a_backup_that_cannot_be_cleaned_has_one_message() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-backup");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    std::fs::create_dir_all(lib.join(".vernicia/backup")).unwrap();
    std::fs::write(lib.join(".vernicia/backup/damaged.db"), b"no database").unwrap();
    assert!(count(&home, "vault_clean") > 0, "control");
    // The message waits behind a window that nobody sees: the hashes stay for the next start.
    let (mut app, log) = start_logged(&home, &[("VERNICIA_TEST_HIDDEN", "1")]);
    block_on(async {
        let a11y = connect().await;
        wait_label(&a11y, "cannot delete the data of the locked pictures").await;
        std::thread::sleep(Duration::from_secs(2));
        assert_eq!(cleans(&log), 1);
        // The message does not hold up the clean of a new lock.
        back(&home, &a11y).await;
        let keys = Keys::new(&a11y).await;
        select_first(&a11y, &keys).await;
        choose(&a11y, &keys, LOCK).await;
        type_password(&a11y, &keys, PASSWORD).await;
        wait_label(&a11y, "Pictures that vernicia locked: 1.").await;
        press(&a11y, "Close", Role::Button).await;
        wait_cells(&a11y, 1).await;
        wait_cleans(&log, 2);
        back(&home, &a11y).await;
        ctrl_q(&Keys::new(&a11y).await).await;
    });
    wait_end(&mut app, DEADLINE);
    assert!(count(&home, "vault_clean") > 0, "nobody saw the message");
    for message in [true, false] {
        let mut app = home.start();
        block_on(async {
            let a11y = connect().await;
            wait_cells(&a11y, 1).await;
            let keys = Keys::new(&a11y).await;
            if message {
                let t = wait_label(&a11y, "cannot delete the data of the locked pictures").await;
                assert!(t.contains("damaged.db"), "{t}");
                // The message shows until the click, and the hashes go before it.
                std::thread::sleep(Duration::from_secs(2));
            } else {
                let t = app_tree(&a11y).await;
                assert!(!has(&t, "Dismiss the error message", Role::Button));
            }
            back(&home, &a11y).await;
            ctrl_q(&keys).await;
        });
        wait_end(&mut app, DEADLINE);
        assert_eq!(count(&home, "vault_clean"), 0);
    }
}

/// A changed file whose message no user saw yet, and the start of this message.
const CHANGED: &str = "INSERT INTO vault_stay (rel_path) VALUES (CAST('2024/changed.jpg' AS BLOB))";
const CHANGED_TEXT: &str = "2024/changed.jpg: another program changed or moved this file";

/// VLT-003: another program changed a file during a lock, and the program ended before the message. Each start shows it,
/// until the user closes the report. The end of the program with the report on the screen does not count.
#[test]
fn a_message_about_a_changed_file_shows_until_the_user_saw_it() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-stay");
    three_photos(&home);
    lock_first(&home, 1);
    sql(&home, CHANGED);
    let message = CHANGED_TEXT;
    for closes in [false, true] {
        let (mut app, _) = start_logged(&home, &[]);
        block_on(async {
            let a11y = connect().await;
            wait_label(&a11y, message).await;
            if closes {
                press_when_there(&a11y, "Close").await;
                desktop::until("the end of the message", || count(&home, "vault_stay") == 0);
            } else {
                std::thread::sleep(Duration::from_secs(2));
            }
            gdbus(BUS_APP, "org.gtk.Actions.Activate", &["quit", "[]", "{}"]);
        });
        wait_end(&mut app, DEADLINE);
        assert_eq!(count(&home, "vault_stay"), i64::from(!closes));
    }
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let t = all_text(&a11y).await;
        assert!(!t.contains("changed.jpg"), "{t}");
    });
}

/// A row of an unlock that the recovery cannot end, because its file is in the folder `blocked`.
fn blocked_work(home: &Home) {
    let path: String = b"blocked/x.jpg"
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    sql(
        home,
        &format!(
            "INSERT INTO vault_op (id, direction, store_id, step) VALUES (1, 'unlock', randomblob(16), 'planned');
             INSERT INTO vault_op_file (op_id, part, rel_path, size, sha256) VALUES (1, '0', x'{path}', 1, zeroblob(32));"
        ),
    );
}

/// VLT-002: when the read of the library after *Keep Both* fails, the recovery can have ended a lock, and nothing tells its
/// pictures. The grid gets empty, and a message tells what to do.
#[test]
fn a_failed_read_after_the_recovery_shows_no_picture() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-both-fails");
    three_photos(&home);
    lock_first(&home, 1);
    let dir = home.path("lib/blocked");
    std::fs::create_dir(&dir).unwrap();
    let _blocked = Blocked::new(&dir);
    blocked_work(&home);
    let hold = Hold::new(&home);
    let (_app, _) = start_logged(&home, &[hold.env()]);
    block_on(async {
        let a11y = connect().await;
        wait_label(&a11y, "choose Keep Both.").await;
        wait_cells(&a11y, 2).await;
        std::fs::write(home.path("hold/order.fails"), "").unwrap();
        press(&a11y, "Keep Both", Role::Button).await;
        wait_label(&a11y, text::NO_ORDER).await;
        wait_cells(&a11y, 0).await;
    });
}

/// VLT-003: a lock that did not end and cannot end. The dialog names the picture, and *Keep Both* forgets the work.
#[test]
fn an_unfinished_lock_has_a_way_out() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-both");
    three_photos(&home);
    lock_first(&home, 1);
    // The recovery cannot look at the file of the row, so it cannot tell what to do.
    let blocked = home.path("lib/blocked");
    std::fs::create_dir(&blocked).unwrap();
    let lib = home.path("lib");
    // The folder that nobody can read has no file.
    let tree = |d: &Path| -> BTreeMap<PathBuf, Vec<u8>> {
        let mut out = BTreeMap::new();
        for e in std::fs::read_dir(d).unwrap().flatten() {
            if e.path() == blocked {
            } else if e.file_type().unwrap().is_dir() {
                out.extend(library_bytes(&e.path()));
            } else {
                out.insert(e.path(), std::fs::read(e.path()).unwrap());
            }
        }
        out
    };
    let vault = lib.join(".vernicia/vault");
    let files = || {
        let photos: Vec<_> = std::fs::read_dir(&lib).unwrap().flatten().collect();
        let photos = photos.iter().map(|e| e.path());
        let photos = photos.filter(|p| *p != blocked && !p.ends_with(".vernicia"));
        let mut all: Vec<_> = photos.map(|p| tree(&p)).collect();
        all.push(tree(&vault));
        all
    };
    let before = files();
    assert_eq!(
        before.iter().take(before.len() - 1).flatten().count(),
        2,
        "control"
    );
    assert!(before.last().unwrap().len() > 2, "control");
    let _blocked = Blocked::new(&blocked);
    blocked_work(&home);
    sql(&home, CHANGED);
    for (button, left) in [("Try Again at the Next Start", 1), ("Keep Both", 0)] {
        let (mut app, log) = start_logged(&home, &[]);
        block_on(async {
            let a11y = connect().await;
            let t = wait_label(&a11y, "choose Keep Both.").await;
            assert!(t.contains(CHANGED_TEXT), "{t}");
            press(&a11y, button, Role::Button).await;
            if left == 0 {
                wait_label(&a11y, CHANGED_TEXT).await;
                press_when_there(&a11y, "Close").await;
                desktop::until("the end of the message", || count(&home, "vault_stay") == 0);
                // The recovery before it can end a lock.
                wait_cleans(&log, 2);
            }
            wait_cells(&a11y, 2).await;
            back(&home, &a11y).await;
            ctrl_q(&Keys::new(&a11y).await).await;
        });
        wait_end(&mut app, DEADLINE);
        assert_eq!(count(&home, "vault_op"), left);
        assert_eq!(count(&home, "vault_stay"), left);
        assert!(files() == before, "{button} changed a file");
    }
}

pub async fn press_when_there(a11y: &AccessibilityConnection, name: &str) {
    // The title bar also has a button with the name Close, and it stops a work that runs. Only the button of a page has a
    // label.
    let label = |t: &[Node<'_>]| name != "Close" || has(t, name, Role::Label);
    wait_for(a11y, name, |t| {
        (has(t, name, Role::Button) && label(t)).then_some(())
    })
    .await;
    press(a11y, name, Role::Button).await;
}

/// Holds a work of the program at a point: `check` (the password of a lock), `work` (after it, and each other work),
/// `save` (the file of a key), `open` (the open of a library) or `neighbour` (the open of a neighbour picture). The work waits until the test lets it go.
pub(super) struct Hold(PathBuf);

impl Hold {
    pub(super) fn new(home: &Home) -> Self {
        let dir = home.path("hold");
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// The variable for the program.
    pub(super) fn env(&self) -> (&str, &str) {
        ("VERNICIA_TEST_HOLD", self.0.to_str().unwrap())
    }

    pub(super) fn set(&self, point: &str) {
        std::fs::write(self.0.join(point), "").unwrap();
    }

    /// Waits until the work is at the point.
    pub(super) fn reached(&self, point: &str) {
        let file = self.0.join(point).with_extension("reached");
        desktop::until(point, || file.exists());
        std::fs::remove_file(file).unwrap();
    }

    /// No work comes to the point in `time`.
    pub(super) fn stays_away(&self, point: &str, time: Duration) {
        std::thread::sleep(time);
        let file = self.0.join(point).with_extension("reached");
        assert!(!file.exists(), "a work came to {point}");
    }

    pub(super) fn go(&self, point: &str) {
        std::fs::remove_file(self.0.join(point)).unwrap();
    }
}

/// Saves the key of the recovery page to `file` with the file dialog of GTK.
async fn save_to(a11y: &AccessibilityConnection, keys: &Keys<'_>, file: &Path) {
    press(a11y, "Save to a File…", Role::Button).await;
    wait_works(a11y, "Lock the Pictures", false).await;
    // The dialog has a name with the extension, and the typed text replaces the part before it.
    type_in_dialog(
        a11y,
        keys,
        "Save the Recovery Key",
        &file.with_extension(""),
        file,
    )
    .await;
}

/// VLT-010, VLT-014: the main button is off until the file is written. A cancel then makes no lock, says that the saved
/// key opens nothing, and leaves each file. The next try makes the lock, and its saved key opens it.
#[test]
fn a_cancel_of_a_new_lock_tells_that_the_saved_key_opens_nothing() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-cancel");
    let lib = three_photos(&home);
    let before = library_bytes(&lib);
    let hold = Hold::new(&home);
    let (_app, _) = start_logged(&home, &[hold.env()]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 3).await;
        let keys = Keys::new(&a11y).await;
        for (name, end) in [("zero.txt", "check"), ("one.txt", "lock"), ("two.txt", "")] {
            let cancel = !end.is_empty();
            let shown = to_recovery(&a11y, &keys, true).await;
            // The key on paper turns the button on, and the open file dialog turns it off again.
            keys.tab_to(&a11y, WROTE, Role::CheckBox).await;
            keys.press(SPACE).await;
            wait_works(&a11y, "Lock the Pictures", true).await;
            let file = home.path(name);
            save_to(&a11y, &keys, &file).await;
            wait_label(&a11y, text::KEY_SAVED).await;
            wait_works(&a11y, "Lock the Pictures", true).await;
            assert!(std::fs::read_to_string(&file).unwrap().contains(&shown));
            if cancel {
                hold.set("work");
            }
            if end == "check" {
                // The way back, and then a cancel while vernicia checks the password again.
                press(&a11y, "Back", Role::Button).await;
                wait_for_focus(&a11y, text::LIMITS[0].0).await;
                press(&a11y, "Back", Role::Button).await;
                wait_for_focus(&a11y, "New password").await;
                keys.press(key::RETURN).await;
                wait_label(&a11y, "vernicia checks the new password").await;
            } else {
                press(&a11y, "Lock the Pictures", Role::Button).await;
                wait_label(&a11y, "vernicia makes the lock").await;
            }
            if cancel {
                hold.reached("work");
                press(&a11y, "Cancel", Role::Button).await;
                wait_works(&a11y, "Cancel", false).await;
                hold.go("work");
                wait_label(&a11y, text::KEY_UNUSED).await;
                assert!(library_bytes(&lib) == before);
            } else {
                wait_label(&a11y, "Pictures that vernicia locked: 1.").await;
            }
            press(&a11y, "Close", Role::Button).await;
            back(&home, &a11y).await;
            if !cancel {
                wait_cells(&a11y, 2).await;
                open_with(&a11y, &keys, &shown, 1).await;
            }
        }
    });
}

/// VLT-014: the recovery key opens the lock and gives it a new password. The old password still opens it, and the report
/// tells it. A key that opens no picture gives a message.
#[test]
fn a_recovery_key_gives_a_new_password() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-new-password");
    let lib = three_photos(&home);
    let key = lock_first(&home, 1);
    let store = || library_bytes(&lib.join(".vernicia/vault"));
    let before = store();
    let (_app, log) = start_logged(&home, &[]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        choose(&a11y, &keys, OPEN).await;
        use vernicia_core::vault::ExposeSecret;
        let wrong = Key::generate().recovery();
        type_password(&a11y, &keys, wrong.expose_secret()).await;
        wait_label(&a11y, text::NO_PICTURE).await;
        type_password(&a11y, &keys, &key).await;
        wait_label(&a11y, "You opened this lock with its recovery key.").await;
        type_new(&a11y, &keys, OTHER, PASSWORD).await;
        wait_label(&a11y, text::DIFFERENT).await;
        type_new(&a11y, &keys, PASSWORD, PASSWORD).await;
        wait_label(&a11y, "Choose another password.").await;
        assert!(store() == before);
        // The offer comes again from the menu.
        press(&a11y, "Cancel", Role::Button).await;
        back(&home, &a11y).await;
        choose(&a11y, &keys, "Change Password…").await;
        type_new(&a11y, &keys, OTHER, OTHER).await;
        let t = wait_label(&a11y, "vernicia set the new password.").await;
        assert!(t.contains("old password still opens this lock"), "{t}");
        assert!(t.contains("unlock the pictures for good"), "{t}");
        press_when_there(&a11y, "Close").await;
        for p in [OTHER, PASSWORD] {
            back(&home, &a11y).await;
            ctrl_l(&keys).await;
            wait_cells(&a11y, 2).await;
            open_with(&a11y, &keys, p, 1).await;
        }
    });
    let after = store();
    assert_eq!(after.len(), before.len() + 1);
    assert!(before.iter().all(|(p, b)| after[p] == *b));
    let log = std::fs::read_to_string(log).unwrap();
    assert!(
        !log.contains("password") && !log.contains("AGE-SECRET"),
        "{log}"
    );
}

/// VLT-014: each recovery key opens the pictures of its own lock. A key with a wrong character and a key of an empty lock
/// open nothing and give a message. No file of vernicia has a key.
#[test]
fn each_recovery_key_opens_only_its_own_lock() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-keys");
    let lib = three_photos(&home);
    let two = [lock_with(&home, 1, PASSWORD), lock_with(&home, 1, OTHER)];
    let empty = lock_with(&home, 0, "a lock with no picture");
    let mut wrong = two[0].clone();
    let last = if wrong.ends_with('Q') { "P" } else { "Q" };
    wrong.replace_range(wrong.len() - 1.., last);
    let (mut app, _) = start_logged(&home, &[]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 1).await;
        let keys = Keys::new(&a11y).await;
        choose(&a11y, &keys, OPEN).await;
        type_password(&a11y, &keys, &wrong).await;
        wait_label(&a11y, text::WRONG).await;
        type_password(&a11y, &keys, &empty).await;
        wait_label(&a11y, text::NO_PICTURE).await;
        press(&a11y, "Cancel", Role::Button).await;
        back(&home, &a11y).await;
        let mut seen = BTreeSet::new();
        for k in &two {
            seen.extend(open_with(&a11y, &keys, k, 1).await);
            press_when_there(&a11y, "Cancel").await;
            back(&home, &a11y).await;
            ctrl_l(&keys).await;
            wait_cells(&a11y, 1).await;
        }
        assert_eq!(seen.len(), 2, "each key has its own picture");
        // The only picture of each lock is damaged after its header: the view tells it.
        for (p, mut b) in library_bytes(&lib.join(".vernicia/vault")) {
            if p.extension().is_some_and(|e| e == "m") {
                *b.last_mut().unwrap() ^= 1;
                std::fs::write(p, b).unwrap();
            }
        }
        choose(&a11y, &keys, OPEN).await;
        type_password(&a11y, &keys, &two[0]).await;
        wait_label(&a11y, "their data is damaged: 1.").await;
        press_when_there(&a11y, "Close").await;
        back(&home, &a11y).await;
        ctrl_q(&Keys::new(&a11y).await).await;
    });
    wait_end(&mut app, DEADLINE);
    // The characters after the common start, in each case.
    let parts = [&two[0], &two[1], &empty].map(|k| k[19..50].to_lowercase());
    let found = || {
        let mut all = library_bytes(&home.path("."));
        all.extend(library_bytes(&lib.join(".vernicia")));
        assert!(all.keys().any(|p| p.ends_with("vernicia.db")), "control");
        assert!(all.keys().any(|p| p.ends_with("thumbs.db")), "control");
        assert!(all.keys().any(|p| p.ends_with("log")), "control");
        let has = |b: &[u8]| {
            let b = b.to_ascii_lowercase();
            parts
                .iter()
                .any(|k| b.windows(k.len()).any(|w| w == k.as_bytes()))
        };
        all.values().filter(|b| has(b)).count()
    };
    assert_eq!(found(), 0);
    std::fs::write(home.path("state/control"), &two[1]).unwrap();
    assert_eq!(found(), 1, "control");
}

/// VLT-011: a store has the slot files of another store, and a second lock has the same password. A message tells it. After
/// a change of the password, the new one opens one lock and the old one opens the other one.
#[test]
fn a_second_lock_with_the_same_password_gives_a_message() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let (home, other) = (
        Home::new("ui-vault-second"),
        Home::new("ui-vault-second-other"),
    );
    let store = three_photos(&home).join(".vernicia/vault");
    let from = three_photos(&other).join(".vernicia/vault");
    lock_first(&home, 2);
    lock_first(&other, 1);
    for (p, b) in library_bytes(&from) {
        let to = store.join(p.strip_prefix(&from).unwrap());
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        std::fs::write(to, b).unwrap();
    }
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 1).await;
        let keys = Keys::new(&a11y).await;
        choose(&a11y, &keys, OPEN).await;
        type_password(&a11y, &keys, PASSWORD).await;
        wait_label(&a11y, text::SECOND).await;
        press_when_there(&a11y, "Close").await;
        back(&home, &a11y).await;
        // The lock of the first slot file in the order of the names is open.
        let first = wait_for(&a11y, "the pictures", |t| {
            let c = cells(t);
            (!c.is_empty() && c.iter().all(|c| !c.contains("loading"))).then_some(c.len())
        })
        .await;
        choose(&a11y, &keys, "Change Password…").await;
        type_new(&a11y, &keys, OTHER, OTHER).await;
        wait_label(&a11y, "vernicia changed the password.").await;
        press_when_there(&a11y, "Close").await;
        for (p, n) in [(OTHER, first), (PASSWORD, 3 - first)] {
            back(&home, &a11y).await;
            ctrl_l(&keys).await;
            wait_cells(&a11y, 1).await;
            open_with(&a11y, &keys, p, n).await;
            back(&home, &a11y).await;
            assert!(label_with(&app_tree(&a11y).await, text::SECOND).is_none());
        }
    });
}

/// VLT-013: the owner changes the password in the locked view. Then only the new one opens the lock, and the picture files
/// have the same bytes.
#[test]
fn the_locked_view_changes_the_password() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-change");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    let store = || library_bytes(&lib.join(".vernicia/vault"));
    let before = store();
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 1).await;
        back(&home, &a11y).await;
        choose(&a11y, &keys, "Change Password…").await;
        wait_label(&a11y, "Choose a new password for this lock.").await;
        type_new(&a11y, &keys, PASSWORD, PASSWORD).await;
        wait_label(&a11y, "Choose another password.").await;
        assert!(store() == before);
        type_new(&a11y, &keys, OTHER, OTHER).await;
        let t = wait_label(&a11y, "vernicia changed the password.").await;
        assert!(t.contains("still opens with the old password"), "{t}");
        press_when_there(&a11y, "Close").await;
        back(&home, &a11y).await;
        ctrl_l(&keys).await;
        wait_cells(&a11y, 2).await;
        choose(&a11y, &keys, OPEN).await;
        type_password(&a11y, &keys, PASSWORD).await;
        wait_label(&a11y, text::WRONG).await;
        press(&a11y, "Cancel", Role::Button).await;
        back(&home, &a11y).await;
        open_with(&a11y, &keys, OTHER, 1).await;
    });
    let after = store();
    let other = |p: &&PathBuf| after.get(*p) != before.get(*p);
    let changed: Vec<_> = before.keys().filter(other).collect();
    assert_eq!((after.len(), changed.len()), (before.len(), 1));
    assert!(changed[0].parent().unwrap().ends_with("slots"));
}

/// VLT-012: the views of three locks have the same controls and texts.
#[test]
fn the_views_of_three_locks_are_the_same() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-three");
    three_photos(&home);
    let third = "six words for the third lock";
    let passwords = [PASSWORD, OTHER, third];
    for p in passwords {
        lock_with(&home, 1, p);
    }
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 0).await;
        let keys = Keys::new(&a11y).await;
        let mut all = Vec::new();
        let mut cells = BTreeSet::new();
        for p in passwords {
            cells.extend(open_with(&a11y, &keys, p, 1).await);
            back(&home, &a11y).await;
            let mut texts = window(&app_tree(&a11y).await);
            texts.extend(menu(&a11y, &keys).await);
            keys.press(key::ESCAPE).await;
            texts.extend(enabled());
            all.push(texts);
            back(&home, &a11y).await;
            ctrl_l(&keys).await;
            wait_cells(&a11y, 0).await;
        }
        assert_eq!(cells.len(), 3, "control: each view has its own picture");
        assert!(all[0].len() > 5, "control");
        assert!(all[0] == all[1] && all[1] == all[2], "{all:?}");
    });
}

/// Selects the two newest photos, and starts their lock with [`PASSWORD`]. Returns between the two pictures: the app needs
/// [`BETWEEN`] as its failpoint.
async fn lock_two(home: &Home, log: &Path, a11y: &AccessibilityConnection, keys: &Keys<'_>) {
    select_first(a11y, keys).await;
    keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
    keys.press(key::RIGHT).await;
    keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
    wait_label(a11y, "2 items selected").await;
    choose(a11y, keys, LOCK).await;
    type_password(a11y, keys, PASSWORD).await;
    desktop::until("the end of the first picture", || {
        let log = std::fs::read_to_string(log).unwrap();
        log.contains("failpoint vault-lock-end: slow")
    });
    assert_eq!(library_bytes(&home.path("lib")).len(), 1, "control");
}

const BETWEEN: (&str, &str) = ("VERNICIA_FAILPOINTS", "slow:vault-lock-end");

/// VLT-003: the window closes during a lock, between two pictures. The first one is in the lock and the second one in the
/// library, and the next start has no unfinished work.
#[test]
fn a_close_during_a_lock_leaves_each_picture_in_one_place() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-close");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    let (mut app, log) = start_logged(&home, &[BETWEEN]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        lock_two(&home, &log, &a11y, &keys).await;
        gdbus(BUS_APP, "org.gtk.Actions.Activate", &["quit", "[]", "{}"]);
    });
    wait_end(&mut app, DEADLINE);
    closed_cleanly(&home, &lib, "a close during a lock");
    assert_eq!(count(&home, "vault_op"), 0);
    assert_eq!((count(&home, "item"), library_bytes(&lib).len()), (1, 1));
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 1).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 2).await;
    });
}

/// VLT-023 and VIEW-026: a lock of the shown picture starts while the requests for the pictures around it run, and one for
/// this picture. They stop, and they open no file that the lock deleted. The log has no name of a picture. Control: the
/// requests wait right before their open.
#[test]
fn a_lock_stops_the_neighbour_pictures() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-neighbours");
    three_photos(&home);
    lock_first(&home, 1);
    let hold = Hold::new(&home);
    hold.set("neighbour");
    let slow = ("VERNICIA_FAILPOINTS", "slow:vault-lock-deleted");
    let (_app, log) = start_logged(&home, &[hold.env(), slow]);
    let log = || std::fs::read_to_string(&log).unwrap();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        select_first(&a11y, &keys).await;
        keys.press(key::RETURN).await;
        wait_label(&a11y, ", full image").await;
        hold.reached("neighbour");
        choose(&a11y, &keys, LOCK).await;
        type_password(&a11y, &keys, PASSWORD).await;
        desktop::until("the delete of the file", || {
            log().contains("failpoint vault-lock-deleted: slow")
        });
        hold.go("neighbour");
        wait_label(&a11y, "Pictures that vernicia locked: 1.").await;
    });
    let log = log();
    assert!(!log.contains("a neighbour picture"), "{log}");
    assert!(!log.contains(".jpg"), "{log}");
}

/// VLT-003: vernicia cannot open the folder of the locked pictures, so the recovery cannot run at the start. The library
/// shows, no dialog asks, and the password page tells the reason. A message about a changed file still shows. The next start
/// ends the work.
#[test]
fn a_recovery_that_cannot_run_shows_the_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-no-store");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    // An unlock that did not start: with no such row, the recovery has no work.
    sql(
        &home,
        "INSERT INTO vault_op (id, direction, store_id, step) VALUES (1, 'unlock', randomblob(16), 'planned');",
    );
    let vault = lib.join(".vernicia/vault");
    for (bad, message) in [(true, false), (true, true), (false, false)] {
        if message {
            sql(&home, CHANGED);
        }
        let blocked = bad.then(|| Blocked::new(&vault));
        let (mut app, log) = start_logged(&home, &[]);
        block_on(async {
            let a11y = connect().await;
            if message {
                wait_label(&a11y, CHANGED_TEXT).await;
                press_when_there(&a11y, "Close").await;
                desktop::until("the end of the message", || count(&home, "vault_stay") == 0);
            }
            wait_cells(&a11y, 2).await;
            back(&home, &a11y).await;
            let keys = Keys::new(&a11y).await;
            if bad {
                choose(&a11y, &keys, OPEN).await;
                type_password(&a11y, &keys, PASSWORD).await;
                wait_label(&a11y, "Permission denied").await;
                assert!(label_with(&app_tree(&a11y).await, text::WRONG).is_none());
                keys.press(key::ESCAPE).await;
            } else {
                open_with(&a11y, &keys, PASSWORD, 1).await;
            }
            back(&home, &a11y).await;
            ctrl_q(&keys).await;
        });
        wait_end(&mut app, DEADLINE);
        drop(blocked);
        let log = std::fs::read_to_string(log).unwrap();
        assert_eq!(log.contains("the recovery did not run"), bad, "{log}");
        assert_eq!(count(&home, "vault_op"), i64::from(bad));
    }
}

/// VLT-001: a dialog has the items of the library that was open. Another library cannot open while it waits for the
/// password, or while its work starts: the same ids are other pictures there.
#[test]
fn a_dialog_never_acts_on_another_library() {
    use vernicia_testkit::library::{Shot, make};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    // The open of the other library gets its time before the work or in it.
    for (name, wait) in [("ui-vault-two-a", 3), ("ui-vault-two-b", 0)] {
        let home = Home::new(name);
        let lib = three_photos(&home);
        lock_first(&home, 1);
        let other = home.path("home").join("Pictures/vernicia");
        std::fs::create_dir_all(other.parent().unwrap()).unwrap();
        let shot = |seed, name| Shot {
            name,
            capture: 19_000 * 86_400 + i64::from(seed),
            seed,
            burst: None,
        };
        let shots =
            [7, 8, 9, 10].map(|n| shot(n, ["7.jpg", "8.jpg", "9.jpg", "10.jpg"][n as usize - 7]));
        make(&other, &home.path("src2"), &home.path("state"), &shots);
        let (before, theirs) = (library_bytes(&lib), library_bytes(&other));
        assert_eq!((before.len(), theirs.len()), (2, 4), "control");
        let hold = Hold::new(&home);
        let (_app, _) = start_logged(&home, &[hold.env()]);
        hold.set("work");
        let open = || {
            let args = ["use-default-library", "[]", "{}"];
            gdbus(BUS_WINDOW, "org.gtk.Actions.Activate", &args);
        };
        block_on(async {
            let a11y = connect().await;
            let all = wait_cells(&a11y, 2).await;
            let keys = Keys::new(&a11y).await;
            select_first(&a11y, &keys).await;
            choose(&a11y, &keys, LOCK).await;
            wait_for_focus(&a11y, "Password").await;
            keys.text(PASSWORD).await;
            open();
            std::thread::sleep(Duration::from_secs(wait));
            keys.press(key::RETURN).await;
            hold.reached("work");
            std::thread::sleep(Duration::from_secs(3 - wait));
            hold.go("work");
            wait_label(&a11y, "Pictures that vernicia locked: 1.").await;
            press_when_there(&a11y, "Close").await;
            back(&home, &a11y).await;
            let left = wait_cells(&a11y, 1).await;
            assert!(all.contains(&left[0]));
            assert_eq!(library_bytes(&lib).len(), 1);
            assert!(
                library_bytes(&other) == theirs,
                "a picture of the other library went"
            );
            // Control: with no dialog, the other library opens.
            open();
            wait_cells(&a11y, 4).await;
        });
    }
}

/// Section 3.12, *Close of the locked view*: an unlock for good that ends late is no read that hangs. The program goes on.
#[test]
fn a_close_during_an_unlock_waits_for_its_end() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-late");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    // The view has a user for longer than the 20 s after which a read that hangs ends the program. Here it is a read: the
    // real unlock has the same key.
    let hold = Hold::new(&home);
    let env = [hold.env(), ("VERNICIA_TEST_VIEW_HANGS_MS", "30000")];
    let (_app, _) = start_logged(&home, &env);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 1).await;
        back(&home, &a11y).await;
        select_first(&a11y, &keys).await;
        choose(&a11y, &keys, "Unlock for Good…").await;
        hold.set("work");
        press_when_there(&a11y, "Unlock for Good").await;
        wait_label(&a11y, "vernicia moves the pictures into the library").await;
        hold.reached("work");
        gdbus(
            BUS_WINDOW,
            "org.gtk.Actions.Activate",
            &["close-locked-pictures", "[]", "{}"],
        );
        wait_label(&a11y, "Closing the Locked Pictures…").await;
        std::thread::sleep(Duration::from_secs(25));
        hold.go("work");
        wait_cells(&a11y, 2).await;
    });
    assert_eq!(library_bytes(&lib).len(), 2, "the close stopped the unlock");
}

/// VLT-021: after the close of the view, nothing in the window has a text of a locked picture, and no command of the
/// viewer keeps it.
#[test]
fn a_close_of_the_view_leaves_no_text_of_a_picture() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-clear");
    three_photos(&home);
    lock_first(&home, 1);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        let normal = enabled();
        let cell = open_with(&a11y, &keys, PASSWORD, 1).await;
        back(&home, &a11y).await;
        select_first(&a11y, &keys).await;
        let mut open = all_text(&a11y).await;
        keys.press(key::RETURN).await;
        wait_label(&a11y, "00.jpg, full image").await;
        wait_for_panel(&a11y).await;
        open += &all_text(&a11y).await;
        ctrl_l(&keys).await;
        wait_cells(&a11y, 2).await;
        let closed = all_text(&a11y).await;
        for secret in ["00.jpg", "File Size", cell[0].as_str()] {
            assert!(open.contains(secret), "control: {secret}");
            assert!(!closed.contains(secret), "{secret}: {closed}");
        }
        assert_eq!(enabled(), normal);
    });
}

/// VLT-014: a save of a key that ends late says nothing about the key of the next try. That one still has to go to a file.
#[test]
fn a_late_save_does_not_count_for_the_next_key() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-late-save");
    three_photos(&home);
    let hold = Hold::new(&home);
    let (_app, _) = start_logged(&home, &[hold.env()]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 3).await;
        let keys = Keys::new(&a11y).await;
        let first = to_recovery(&a11y, &keys, true).await;
        let file = home.path("first.txt");
        hold.set("save");
        save_to(&a11y, &keys, &file).await;
        hold.reached("save");
        // While a save runs, there is no second one.
        wait_works(&a11y, "Save to a File…", false).await;
        press(&a11y, "Back", Role::Button).await;
        wait_for_focus(&a11y, text::LIMITS[0].0).await;
        press(&a11y, "Back", Role::Button).await;
        wait_for_focus(&a11y, "New password").await;
        press(&a11y, "Cancel", Role::Button).await;
        back(&home, &a11y).await;
        assert!(!file.exists(), "control: the save runs");
        let second = to_recovery(&a11y, &keys, true).await;
        assert_ne!(first, second);
        press(&a11y, "Save to a File…", Role::Button).await;
        wait_for_window(&a11y, "Save the Recovery Key").await;
        assert!(!file.exists(), "control: the save runs");
        hold.go("save");
        wait_label(&a11y, text::KEY_UNUSED).await;
        assert!(std::fs::read_to_string(&file).unwrap().contains(&first));
        std::thread::sleep(Duration::from_secs(1));
        assert!(!works(&a11y, "Lock the Pictures").await);
        assert!(label_with(&app_tree(&a11y).await, text::KEY_SAVED).is_none());
    });
}

/// Makes the newest photo larger by `size` bytes of zeros, on the disk and in the database. They need no space.
fn grow_first(home: &Home, size: u64) -> PathBuf {
    let rel = with_db(home, |db| {
        let all = vernicia_core::grid::entries(&db.reader().unwrap()).unwrap();
        let c = db.reader().unwrap();
        let q =
            "SELECT f.rel_path FROM version v JOIN file f ON f.id = v.file_id WHERE v.item_id = ?1";
        let rel: Vec<u8> = c.query_row(q, [all[0].id], |r| r.get(0)).unwrap();
        use std::os::unix::ffi::OsStringExt;
        PathBuf::from(std::ffi::OsString::from_vec(rel))
    });
    let path = home.path("lib").join(&rel);
    let f = std::fs::File::options().write(true).open(&path).unwrap();
    f.set_len(size).unwrap();
    use std::os::unix::fs::MetadataExt;
    let m = f.metadata().unwrap();
    let time = m.mtime() * 1_000_000_000 + m.mtime_nsec();
    let hex: String = rel
        .as_os_str()
        .as_encoded_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    sql(
        home,
        &format!("UPDATE file SET size = {size}, mtime = {time} WHERE rel_path = x'{hex}'"),
    );
    path
}

/// The bytes in the folder for the unfinished files of the store.
fn unfinished(lib: &Path) -> u64 {
    let dir = std::fs::read_dir(lib.join(".vernicia/vault/tmp"));
    let files = dir.into_iter().flatten().flatten();
    files
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

/// VLT-003: the window closes in the middle of the encryption of a large file. The program ends soon, the picture stays in
/// the library with its bytes, and no part of the encrypted file stays.
#[test]
fn a_close_in_the_middle_of_a_file_keeps_the_picture() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-middle");
    let lib = three_photos(&home);
    let small = library_bytes(&lib);
    lock_first(&home, 1);
    let size = 1 << 40;
    let path = grow_first(&home, size);
    let (mut app, _) = start_logged(&home, &[]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        select_first(&a11y, &keys).await;
        choose(&a11y, &keys, LOCK).await;
        type_password(&a11y, &keys, PASSWORD).await;
        let end = Instant::now() + DEADLINE;
        while unfinished(&lib) < 50_000_000 {
            assert!(Instant::now() < end, "the lock does not write");
            std::thread::sleep(Duration::from_millis(5));
        }
        // A second start of the program changes nothing: it shows the window of the first one.
        open_in_app(&home, &[]);
        gdbus(BUS_APP, "org.gtk.Actions.Activate", &["quit", "[]", "{}"]);
    });
    wait_end(&mut app, DEADLINE);
    closed_cleanly(&home, &lib, "a close in the middle of a file");
    assert_eq!((unfinished(&lib), count(&home, "vault_op")), (0, 0));
    assert_eq!(count(&home, "item"), 2);
    let f = std::fs::File::open(&path).unwrap();
    assert_eq!(f.metadata().unwrap().len(), size);
    let mut head = vec![0; small[&path].len()];
    std::io::Read::read_exact(&mut &f, &mut head).unwrap();
    assert!(head == small[&path]);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        open_with(&a11y, &Keys::new(&a11y).await, PASSWORD, 1).await;
    });
}

/// B7: a crafted library with 1,000 unfinished unlocks, each with a file of 2 GB. The recovery would read 2 TB. The window
/// shows the page of the open, answers a key, and closes.
#[test]
fn a_library_with_a_long_recovery_closes() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-long");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    let size = 2_000_000_000_u64;
    let big = std::fs::File::create(lib.join("big")).unwrap();
    big.set_len(size).unwrap();
    sql(
        &home,
        &format!(
            "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 1000) \
             INSERT INTO vault_op (id, direction, store_id, step) SELECT i, 'unlock', randomblob(16), 'planned' FROM n; \
             INSERT INTO vault_op_file (op_id, part, rel_path, size, sha256) \
             SELECT id, '0', CAST('big' AS BLOB), {size}, zeroblob(32) FROM vault_op;"
        ),
    );
    let (mut app, _) = start_logged(&home, &[]);
    let start = Instant::now();
    block_on(async {
        let a11y = connect().await;
        wait_label(&a11y, "Opening the Library…").await;
        eprintln!("the window shows after {:?}", start.elapsed());
        back(&home, &a11y).await;
        let keys = Keys::new(&a11y).await;
        for _ in 0..3 {
            std::thread::sleep(Duration::from_secs(2));
            let asked = Instant::now();
            menu(&a11y, &keys).await;
            eprintln!("the menu shows after {:?}", asked.elapsed());
            keys.press(key::ESCAPE).await;
            wait_for(&a11y, "no menu", |n| {
                n.iter().all(|n| n.role != Role::MenuItem).then_some(())
            })
            .await;
        }
        wait_label(&a11y, "Opening the Library…").await;
        ctrl_q(&keys).await;
    });
    let end = wait_end(&mut app, DEADLINE);
    eprintln!("the program ends after {end:?}");
    assert_eq!(count(&home, "vault_op"), 1000);
}

/// VLT-013: the slot file of the open view goes. A new password then adds one, and the report tells it. The next change
/// stops at a screen lock: a message says that the password is the same.
#[test]
fn a_lost_slot_file_gets_a_new_password() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-slot-gone");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    let hold = Hold::new(&home);
    let (_app, _) = start_logged(&home, &[hold.env()]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 1).await;
        back(&home, &a11y).await;
        for e in std::fs::read_dir(lib.join(".vernicia/vault/slots")).unwrap() {
            std::fs::remove_file(e.unwrap().path()).unwrap();
        }
        choose(&a11y, &keys, "Change Password…").await;
        type_new(&a11y, &keys, "short", "short").await;
        wait_label(&a11y, "Unlock the pictures for good first.").await;
        type_new(&a11y, &keys, OTHER, OTHER).await;
        let t = wait_label(
            &a11y,
            "vernicia set the new password, and it opens this lock.",
        )
        .await;
        assert!(t.contains("another computer"), "{t}");
        press_when_there(&a11y, "Close").await;
        back(&home, &a11y).await;
        ctrl_l(&keys).await;
        wait_cells(&a11y, 2).await;
        open_with(&a11y, &keys, OTHER, 1).await;
        back(&home, &a11y).await;
        choose(&a11y, &keys, "Change Password…").await;
        hold.set("work");
        type_new(&a11y, &keys, PASSWORD, PASSWORD).await;
        wait_label(&a11y, "vernicia sets the new password…").await;
        hold.reached("work");
        let (slots, away) = (lib.join(".vernicia/vault/slots"), home.path("slots"));
        std::fs::create_dir(&away).unwrap();
        let go = |from: &Path, to: &Path| {
            for e in std::fs::read_dir(from).unwrap() {
                let e = e.unwrap();
                std::fs::rename(e.path(), to.join(e.file_name())).unwrap();
            }
        };
        go(&slots, &away);
        gdbus(
            BUS_WINDOW,
            "org.gtk.Actions.Activate",
            &["close-locked-pictures", "[]", "{}"],
        );
        // The view closed, and the grid of the library shows.
        wait_cells(&a11y, 2).await;
        hold.go("work");
        wait_label(&a11y, &text::not_changed(Kind::SlotGone)).await;
        go(&away, &slots);
        wait_cells(&a11y, 2).await;
        back(&home, &a11y).await;
        open_with(&a11y, &keys, OTHER, 1).await;
    });
}

/// VLT-014: vernicia cannot read a file of the store, and a key opens nothing else. No page offers a new password: nothing
/// shows that the key belongs to a lock.
#[test]
fn a_key_with_no_picture_gets_no_new_password() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-key-nothing");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    let store = library_bytes(&lib.join(".vernicia/vault"));
    let meta = store
        .keys()
        .find(|p| p.extension().is_some_and(|e| e == "m"));
    let meta = lib.join(".vernicia/vault").join(meta.unwrap());
    std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o000)).unwrap();
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        choose(&a11y, &keys, OPEN).await;
        use vernicia_core::vault::ExposeSecret;
        type_password(&a11y, &keys, Key::generate().recovery().expose_secret()).await;
        wait_label(&a11y, "Pictures that vernicia cannot show").await;
        let t = all_text(&a11y).await;
        assert!(!t.contains("You opened this lock"), "{t}");
    });
    std::fs::set_permissions(&meta, std::fs::Permissions::from_mode(0o600)).unwrap();
}
