//! The AT-SPI tests of the UI tier. `tools/test-ui.sh` runs them on a private session bus and a virtual X server.
//! A test finds a widget by its accessible name and role, never by its place in the widget tree, so a layout change
//! does not break the tests. A test operates the app only through AT-SPI: the Action interface of a widget, or key
//! events from the device event controller of the AT-SPI registry.
#![cfg(feature = "uitest")]

#[path = "ui/events.rs"]
mod events;
#[path = "ui/fullscreen.rs"]
mod fullscreen;
#[path = "ui/give.rs"]
mod give;
#[path = "ui/library_row.rs"]
mod library_row;
#[path = "ui/strip.rs"]
mod strip;
#[path = "ui/trash.rs"]
mod trash;
#[path = "ui/vault.rs"]
mod vault;
#[path = "ui/work.rs"]
mod work;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use atspi::connection::AccessibilityConnection;
use atspi::proxy::accessible::{AccessibleProxy, ObjectRefExt};
use atspi::proxy::device_event_controller::{DeviceEventControllerProxy, KeySynthType};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::zbus::block_on;
use atspi::{Role, State};
use sha2::{Digest, Sha256};
use vernicia_core::thumbs;

/// The app is one GApplication on the session bus. A second start only activates the first. The tests run one at a
/// time, and each test starts its own app.
static ONE_APP: Mutex<()> = Mutex::new(());

/// How long a test waits for the app or for a change in the tree.
const DEADLINE: Duration = Duration::from_secs(20);

/// The accessible name of the application: the program name.
const APP: &str = "vernicia";

/// The titles of the pages: the second field of each row of `PAGE_LOOK` in `src/main.rs`. Each title is the
/// accessible name of a page switch.
fn page_titles() -> Vec<&'static str> {
    let main = include_str!("../src/main.rs");
    let table = &main[main.find("const PAGE_LOOK").expect("main.rs has PAGE_LOOK")..];
    let table = &table[..table.find("];").expect("PAGE_LOOK ends with ];")];
    let titles: Vec<_> = table
        .lines()
        .filter_map(|l| l.trim().strip_prefix("(\""))
        .map(|row| {
            row.split('"')
                .nth(2)
                .expect("a row has the form (\"id\", \"title\", \"icon\")")
        })
        .collect();
    assert!(
        titles.len() >= 2,
        "the scan of PAGE_LOOK found only {titles:?}"
    );
    titles
}

/// The roles that a user operates. Each widget with one of these roles needs an accessible name (REQ-UI-004).
const INTERACTIVE: &[Role] = &[
    Role::Button,
    Role::ToggleButton,
    Role::CheckBox,
    Role::RadioButton,
    Role::ComboBox,
    Role::Entry,
    Role::PasswordText,
    Role::SpinButton,
    Role::Slider,
    Role::Link,
    Role::MenuItem,
    Role::CheckMenuItem,
    Role::RadioMenuItem,
    Role::PageTab,
];

/// The app under test. Drop stops it.
struct App(Child);

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The search path of the app: no test finds the real `sjurygg` of the computer, which casts to real devices.
const NO_PROGRAMS: &str = "/nonexistent";

/// tools/test-ui.sh sets this marker. Without it the app would open a window on the desktop of the user.
const RUN_MARKER: &str = "VERNICIA_TEST_RUN";

fn start() -> App {
    start_with(&[], &[])
}

/// Starts the app with extra environment variables, for example its own XDG folders, and the arguments `args`.
fn start_with(env: &[(&str, &Path)], args: &[&Path]) -> App {
    assert!(
        std::env::var_os(RUN_MARKER).is_some(),
        "{RUN_MARKER} is not set: run the UI tests through tools/test-ui.sh"
    );
    App(Command::new(env!("CARGO_BIN_EXE_vernicia"))
        .args(args)
        .env("PATH", NO_PROGRAMS)
        // The dates have the format of the locale.
        .env("LC_ALL", "C.UTF-8")
        .envs(env.iter().copied())
        .spawn()
        .expect("cannot start the app"))
}

/// One node of the accessible tree: its name, its role and its proxy.
struct Node<'c> {
    name: String,
    role: Role,
    proxy: AccessibleProxy<'c>,
}

async fn connect() -> AccessibilityConnection {
    AccessibilityConnection::new()
        .await
        .expect("no AT-SPI bus: run the test through tools/test-ui.sh")
}

/// All nodes below `root`, the root included, each one time: AdwViewStack gives the page that shows as a child of each
/// page before it too.
async fn tree<'c>(conn: &'c atspi::zbus::Connection, root: AccessibleProxy<'c>) -> Vec<Node<'c>> {
    let mut out = Vec::new();
    let mut todo = vec![root];
    let mut seen = BTreeSet::new();
    while let Some(proxy) = todo.pop() {
        let place = proxy.inner();
        if !seen.insert((place.destination().to_string(), place.path().to_string())) {
            continue;
        }
        // A widget can go away during the walk. Skip it.
        let (Ok(name), Ok(role), Ok(children)) = (
            proxy.name().await,
            proxy.get_role().await,
            proxy.get_children().await,
        ) else {
            continue;
        };
        for child in children {
            if let Ok(p) = child.into_accessible_proxy(conn).await {
                todo.push(p);
            }
        }
        out.push(Node { name, role, proxy });
    }
    out
}

/// The nodes of the app when its window shows now.
async fn shown_tree(a11y: &AccessibilityConnection) -> Option<Vec<Node<'_>>> {
    let conn = a11y.connection();
    // A registry error before the deadline of the caller is a reason to poll again, not a failure.
    let apps = match a11y.root_accessible_on_registry().await {
        Ok(root) => root.get_children().await.unwrap_or_default(),
        Err(_) => Vec::new(),
    };
    for app in apps {
        let Ok(app) = app.into_accessible_proxy(conn).await else {
            continue;
        };
        if app.name().await.is_ok_and(|n| n == APP) {
            let nodes = tree(conn, app).await;
            for n in nodes.iter().filter(|n| n.role == Role::Frame) {
                if n.proxy
                    .get_state()
                    .await
                    .is_ok_and(|s| s.contains(State::Showing))
                {
                    return Some(nodes);
                }
            }
        }
    }
    None
}

/// The nodes of the app. It waits until the window of the app shows.
async fn app_tree(a11y: &AccessibilityConnection) -> Vec<Node<'_>> {
    let end = Instant::now() + DEADLINE;
    loop {
        if let Some(nodes) = shown_tree(a11y).await {
            return nodes;
        }
        assert!(
            Instant::now() < end,
            "the app {APP:?} showed no window on the AT-SPI bus"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The node with this name and role. It panics with a clear message when the window has none.
fn find<'a, 'c>(nodes: &'a [Node<'c>], name: &str, role: Role) -> &'a Node<'c> {
    nodes
        .iter()
        .find(|n| n.name == name && n.role == role)
        .unwrap_or_else(|| {
            let names: Vec<_> = nodes
                .iter()
                .map(|n| format!("{} ({:?})", n.name, n.role))
                .collect();
            panic!(
                "no widget with the name {name:?} and the role {role:?}. The window has: {names:?}"
            )
        })
}

/// The text of the pages. Only the page that shows has its widgets in the tree. With no library folder, the
/// Library page shows the choice of LIB-001.
const LIBRARY_TEXT: &str = "Choose a Library Folder";
const MAP_TEXT: &str = "No places yet.";
const PAGE_TEXT: [(&str, &str); 6] = [
    ("Library", LIBRARY_TEXT),
    ("Events", "No events yet."),
    ("Map", MAP_TEXT),
    ("People", "No people yet."),
    ("Search", "No search results yet."),
    ("Trash", trash::EMPTY),
];

fn has(nodes: &[Node<'_>], name: &str, role: Role) -> bool {
    nodes.iter().any(|n| n.name == name && n.role == role)
}

/// Waits until the page with the label `text` shows, each other page is gone and the switch `title` is selected. It
/// fails at the deadline with the last state.
async fn wait_for_page(a11y: &AccessibilityConnection, title: &str, text: &str) {
    let end = Instant::now() + DEADLINE;
    loop {
        let nodes = app_tree(a11y).await;
        let shows = has(&nodes, text, Role::Label);
        let others_gone = !PAGE_TEXT
            .iter()
            .any(|(_, t)| *t != text && has(&nodes, t, Role::Label));
        let mut selected = false;
        if let Some(tab) = nodes
            .iter()
            .find(|n| n.name == title && n.role == Role::PageTab)
        {
            selected = tab
                .proxy
                .get_state()
                .await
                .is_ok_and(|s| s.contains(State::Selected));
        }
        if shows && others_gone && selected {
            return;
        }
        assert!(
            Instant::now() < end,
            "the page {title} did not show: label {text:?} shows: {shows}, other pages gone: {others_gone}, \
             switch selected: {selected}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// IT-UI-001: each page switch, activated through AT-SPI, shows its page. The Library page comes last, because it shows
/// at the start.
#[test]
fn each_switch_shows_its_page() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let _app = start();
    block_on(async {
        let a11y = connect().await;
        let nodes = app_tree(&a11y).await;
        assert_eq!(page_titles(), PAGE_TEXT.map(|(title, _)| title));
        find(&nodes, LIBRARY_TEXT, Role::Label);
        for (title, text) in PAGE_TEXT.into_iter().cycle().skip(1).take(PAGE_TEXT.len()) {
            assert!(
                !has(&app_tree(&a11y).await, text, Role::Label),
                "the page {title} shows before its switch"
            );
            press(&a11y, title, Role::PageTab).await;
            wait_for_page(&a11y, title, text).await;
        }
    });
}

/// IT-UI-003 (one shortcut): Alt+3, sent as key events through the AT-SPI device event controller, shows the Map
/// page. The key codes are the X key codes of the Xvfb default keymap.
#[test]
fn alt_3_shows_the_map_page() {
    const ALT_L: i32 = 64;
    const KEY_3: i32 = 12;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let _app = start();
    block_on(async {
        let a11y = connect().await;
        let nodes = app_tree(&a11y).await;
        assert!(
            !has(&nodes, MAP_TEXT, Role::Label),
            "the Map page shows at start"
        );
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        keys.generate_keyboard_event(ALT_L, "", KeySynthType::Press)
            .await
            .unwrap();
        keys.generate_keyboard_event(KEY_3, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        keys.generate_keyboard_event(ALT_L, "", KeySynthType::Release)
            .await
            .unwrap();
        wait_for_page(&a11y, "Map", MAP_TEXT).await;
    });
}

/// The roles of the controls in `nodes` (name, role) that have no accessible name.
fn unnamed<'a>(nodes: impl Iterator<Item = (&'a str, Role)>) -> Vec<Role> {
    nodes
        .filter(|(name, role)| INTERACTIVE.contains(role) && name.trim().is_empty())
        .map(|(_, role)| role)
        .collect()
}

/// The control of `unnamed`, on fake nodes: a control with no name or a blank name is found, a named control and a
/// panel are not.
#[test]
fn unnamed_finds_a_control_without_a_name() {
    let nodes = [
        ("Close", Role::Button),
        ("", Role::Button),
        (" ", Role::PageTab),
        ("", Role::Panel),
    ];
    assert_eq!(unnamed(nodes.into_iter()), [Role::Button, Role::PageTab]);
}

/// IT-UI-004: each widget that a user operates has an accessible name.
#[test]
fn each_control_has_a_name() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let _app = start();
    block_on(async {
        let a11y = connect().await;
        let nodes = app_tree(&a11y).await;
        let controls: Vec<_> = nodes
            .iter()
            .filter(|n| INTERACTIVE.contains(&n.role))
            .collect();
        assert!(
            controls.len() >= page_titles().len(),
            "the walk found only {} controls",
            controls.len()
        );
        let unnamed = unnamed(controls.iter().map(|n| (n.name.as_str(), n.role)));
        assert!(
            unnamed.is_empty(),
            "controls with no accessible name: {unnamed:?}"
        );
    });
}

/// The control of `find`: a name that the window does not have fails with a clear message.
#[test]
#[should_panic(expected = "no widget with the name \"No such page\" and the role PageTab")]
fn a_missing_name_fails() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let _app = start();
    block_on(async {
        let a11y = connect().await;
        let nodes = app_tree(&a11y).await;
        find(&nodes, "No such page", Role::PageTab);
    });
}

/// IT-PERF-001 (renderer): with no `GSK_RENDERER`, GTK tries the GL renderer first. A value of the user stays. When GL
/// does not work, the window shows with another renderer. GTK writes the lines of `GSK_DEBUG=renderer` to stderr.
#[test]
fn gl_is_the_default_renderer_and_a_set_renderer_stays() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let home = Home::new("ui-renderer");
    let log = home.path("stderr");
    let run = |env: &[(&str, &str)]| {
        assert!(std::env::var_os(RUN_MARKER).is_some());
        let app = App(Command::new(env!("CARGO_BIN_EXE_vernicia"))
            .env_remove("GSK_RENDERER")
            .env("GSK_DEBUG", "renderer")
            .envs(env.iter().copied())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .expect("cannot start the app"));
        block_on(async {
            let a11y = connect().await;
            app_tree(&a11y).await;
        });
        drop(app);
        std::fs::read_to_string(&log).unwrap()
    };
    let gl = "GSK_RENDERER=opengl set, trying GskGLRenderer";
    let used = "Using renderer 'Gsk";
    let out = run(&[]);
    assert!(out.contains(gl) && out.contains(used), "{out}");
    assert!(!out.contains("Unrecognized renderer"), "{out}");
    let out = run(&[("GDK_DISABLE", "gl")]);
    assert!(out.contains(gl) && out.contains(used), "{out}");
    assert!(!out.contains("Using renderer 'GskGLRenderer'"), "{out}");
    let out = run(&[("GSK_RENDERER", "cairo")]);
    assert!(out.contains("GSK_RENDERER=cairo set"), "{out}");
    assert!(out.contains("Using renderer 'GskCairoRenderer'"), "{out}");
}

/// The private folders of one app run below the build output: HOME, the settings, the cache, the state and the
/// data folder with the trash of the desktop.
struct Home {
    root: PathBuf,
}

impl Home {
    fn new(name: &str) -> Self {
        let root = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
        let _ = std::fs::remove_dir_all(&root);
        for d in ["home", "config", "cache", "state", "data"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        Self { root }
    }

    fn path(&self, d: &str) -> PathBuf {
        self.root.join(d)
    }

    fn start(&self) -> App {
        self.start_with(&[])
    }

    fn start_with(&self, args: &[&Path]) -> App {
        self.start_env(args, &[])
    }

    fn start_env(&self, args: &[&Path], env: &[(&str, &Path)]) -> App {
        let (h, c, k, s, d) = (
            self.path("home"),
            self.path("config"),
            self.path("cache"),
            self.path("state"),
            self.path("data"),
        );
        let dirs: [(&str, &Path); 5] = [
            ("HOME", &h),
            ("XDG_CONFIG_HOME", &c),
            ("XDG_CACHE_HOME", &k),
            ("XDG_STATE_HOME", &s),
            ("XDG_DATA_HOME", &d),
        ];
        start_with(&[&dirs, env].concat(), args)
    }

    fn settings(&self) -> PathBuf {
        self.path("config").join("vernicia/settings.toml")
    }
}

/// Waits until `check` gives `Some` on the tree of the app. At the deadline it fails with the last tree.
async fn wait_for<T>(
    a11y: &AccessibilityConnection,
    what: &str,
    check: impl FnMut(&[Node<'_>]) -> Option<T>,
) -> T {
    wait_within(a11y, what, DEADLINE, check).await
}

/// [`wait_for`] with the deadline `limit`.
async fn wait_within<T>(
    a11y: &AccessibilityConnection,
    what: &str,
    limit: Duration,
    mut check: impl FnMut(&[Node<'_>]) -> Option<T>,
) -> T {
    let end = Instant::now() + limit;
    loop {
        let nodes = app_tree(a11y).await;
        if let Some(t) = check(&nodes) {
            return t;
        }
        if Instant::now() > end {
            let names: Vec<_> = nodes
                .iter()
                .filter(|n| !n.name.is_empty())
                .map(|n| format!("{} ({:?})", n.name, n.role))
                .collect();
            panic!("{what}: not seen before the deadline. The window has: {names:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// IT-LIB-001: at the first start, the Library page proposes `vernicia` in the pictures folder of the desktop. Its button makes
/// the folder, opens the empty library and saves the folder in the settings. The other tests have no such folder in the
/// settings of the desktop, and they get `~/Pictures/vernicia`.
#[test]
fn the_first_start_proposes_the_default_folder() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let home = Home::new("ui-first-start");
    std::fs::write(
        home.path("config").join("user-dirs.dirs"),
        "XDG_PICTURES_DIR=\"$HOME/圖片\"\n",
    )
    .unwrap();
    let folder = home.path("home").join("圖片/vernicia");
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        let nodes = app_tree(&a11y).await;
        find(&nodes, LIBRARY_TEXT, Role::Label);
        find(&nodes, "Choose Another Folder…", Role::Button);
        let name = format!("Use {}", folder.display());
        let button = find(&nodes, &name, Role::Button);
        let action = button
            .proxy
            .proxies()
            .await
            .unwrap()
            .action()
            .await
            .unwrap();
        assert!(action.do_action(0).await.unwrap());
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        let nodes = app_tree(&a11y).await;
        assert!(label_with(&nodes, "Imported: ").is_none(), "a report");
        assert!(
            label_with(&nodes, "Making a new database").is_none(),
            "progress"
        );
        // The save runs on a worker thread after the open: wait for the file.
        let want = format!(
            "library_folder = \"{}\"",
            folder.canonicalize().unwrap().display()
        );
        wait_for(&a11y, "the folder in the settings", |_| {
            let saved = std::fs::read_to_string(home.settings()).unwrap_or_default();
            saved.contains(&want).then_some(())
        })
        .await;
    });
    assert!(folder.join(".vernicia/vernicia.db").is_file());
}

/// LIB-004: while a migration runs, the page "Opening the Library…" tells that vernicia updates the library. The test
/// holds the lock of `.vernicia`, so the migration of the version 3 library waits. After the release, the library
/// opens with the new version. Control: the second start of the migrated library opens with the lock held, and it never
/// waits for a migration.
#[test]
fn the_opening_page_tells_about_a_migration() {
    use vernicia_core::db::{DIR, Db, user_version};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-migration");
    let lib = empty_library(&home);
    let dir = lib.join(DIR);
    let db = Db::open_at(&lib, &home.path("state")).unwrap();
    // The reverse of migrations 11 to 4. The open compares the schema with the schema of version 3.
    db.writer()
        .call(|c| {
            c.execute_batch(
                "DROP TRIGGER import_group_gone; DROP TABLE import_group_item; DROP TABLE import_group; \
                 ALTER TABLE import_job DROP COLUMN group_ts; ALTER TABLE import_job DROP COLUMN group_id; \
                 ALTER TABLE item DROP COLUMN burst_fixed; ALTER TABLE item DROP COLUMN unseen; ALTER TABLE item DROP COLUMN changed; \
                 DROP TABLE trash_file; DROP TABLE vault_stay; DROP TABLE vault_op_file; DROP TABLE vault_op; DROP TABLE vault_clean; \
                 ALTER TABLE file DROP COLUMN motion_still_us; ALTER TABLE file DROP COLUMN motion_len; \
                 ALTER TABLE file DROP COLUMN motion_offset; PRAGMA user_version = 3;",
            )
        })
        .recv()
        .unwrap()
        .unwrap();
    drop(db);
    let lock = std::fs::File::open(&dir).unwrap();
    lock.lock().unwrap();
    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the text of the migration", |n| {
            (has(n, "Opening the Library…", Role::Label)
                && has(n, vernicia_viewmodel::library::MIGRATION_TEXT, Role::Label))
            .then_some(())
        })
        .await;
        lock.unlock().unwrap();
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
    });
    drop(app);
    let db = Db::open_at(&lib, &home.path("state")).unwrap();
    assert_eq!(
        user_version(&db.reader().unwrap()).unwrap(),
        vernicia_core::db::latest()
    );
    drop(db);
    assert!(dir.join("backup/vernicia-v3.db").is_file(), "it migrated");
    lock.lock().unwrap();
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library again", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
    });
}

/// The bytes of each file below `dir`, `.vernicia` too, and the paths of its folders.
fn all_files(dir: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        if e.file_type().unwrap().is_dir() {
            out.extend(all_files(&e.path()));
            out.insert(e.path(), None);
        } else {
            out.insert(e.path(), Some(std::fs::read(e.path()).unwrap()));
        }
    }
    out
}

/// IT-LIB-048: a library has photos, a rating, a tag, a title and a photo in the trash. The test deletes the database
/// file and starts vernicia. The page shows the message with the folder of the trash, and each button has the text as
/// its description. The control run declines with the keyboard: the focus is on "Not Now", and Enter presses it. No
/// file and no folder changes, and the choice of a folder shows. The next start shows the offer again. The session bus
/// has no action of the offer. The test accepts the offer. The report shows, and the new database has one record for
/// each photo of the folder, with no rating, tag and title. A photo in `undated` shows no capture date. The photo in
/// the trash has its path and its bytes, and no original changes. The next start opens the library.
#[test]
fn a_lost_database_is_offered_again() {
    use vernicia_core::db::{Db, Edit, Origin, apply_edit};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-lost");
    // `&` and `<` are markup in the description of the page.
    let lib = home.path("lib <a> & b");
    let day = 19_860 * 86_400;
    use vernicia_testkit::library::{Shot, make};
    let shots =
        [("bin.jpg", 300, 0), ("a.jpg", 200, 1), ("b.jpg", 100, 0)].map(|(name, capture, seed)| {
            Shot {
                name,
                capture: day + capture,
                seed,
                burst: None,
            }
        });
    let report = make(&lib, &home.path("src"), &home.path("state"), &shots);
    assert_eq!(report.counts().imported, 3, "{report:?}");
    std::fs::create_dir(lib.join("undated")).unwrap();
    std::fs::write(
        lib.join("undated/u.jpg"),
        fixture_photo(3, 70, "2024:05:01 12:00:00", None),
    )
    .unwrap();
    let state = home.path("state");
    let db = Db::open_at(&lib, &state).unwrap();
    db.library_id().unwrap();
    let ids: Vec<i64> = db
        .writer()
        .call(|c| {
            let ids = ["bin.jpg", "a.jpg"].map(|n| {
                c.query_row(
                    "SELECT v.item_id FROM version v JOIN file f ON f.id = v.file_id WHERE f.name = ?1",
                    [n],
                    |r| r.get(0),
                )
                .unwrap()
            });
            for e in [
                Edit::Rating(4),
                Edit::Tags(vec!["OldTag".into()]),
                Edit::Title(Some("OldTitle".into())),
            ] {
                apply_edit(c, ids[1], &e, Origin::Owner, None).unwrap();
            }
            ids.to_vec()
        })
        .recv()
        .unwrap();
    assert_eq!(
        vernicia_core::trash::trash(&db, &vernicia_core::trash::Desk::none(), &ids[..1])
            .unwrap()
            .done,
        ids[..1]
    );
    drop(db);
    let s = vernicia_core::settings::Settings {
        library_folder: Some(lib.canonicalize().unwrap()),
        ..Default::default()
    };
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    vernicia_core::settings::save(&home.settings(), &s).unwrap();
    let file = lib.join(".vernicia/vernicia.db");
    std::fs::remove_file(&file).unwrap();
    let before = all_files(&lib);
    let trash = lib.join(".vernicia/trash");
    let binned = trash.join("files/bin.jpg");
    assert!(before.contains_key(&binned), "{:?}", before.keys());

    const TITLE: &str = "The Library Database Is Lost";
    const ACCEPT: &str = "Make a New Database";
    let offer = |n: &[Node<'_>]| {
        (has(n, TITLE, Role::Label) && has(n, ACCEPT, Role::Button))
            .then(|| label_with(n, "The library folder "))
            .flatten()
    };
    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        let text = wait_for(&a11y, "the offer", offer).await;
        for part in [
            lib.display().to_string(),
            trash.display().to_string(),
            "Ratings, tags, titles and events".into(),
            "vernicia changes none of your photos.".into(),
        ] {
            assert!(text.contains(&part), "{part}: {text}");
        }
        let nodes = app_tree(&a11y).await;
        for name in [ACCEPT, "Not Now"] {
            let b = find(&nodes, name, Role::Button);
            assert_eq!(b.proxy.description().await.unwrap(), text, "{name}");
        }
        // The session bus exports no action of the offer.
        let bus = quoted(&gdbus(BUS_WINDOW, "org.gtk.Actions.List", &[]));
        assert!(
            bus.contains(&"choose-library".to_owned()),
            "control: {bus:?}"
        );
        let offer = |a: &String| a.contains("rebuild") || a.contains("finish");
        assert!(!bus.iter().any(offer), "{bus:?}");
        let focus = find(&nodes, "Not Now", Role::Button)
            .proxy
            .get_state()
            .await
            .unwrap();
        assert!(focus.contains(State::Focused), "{focus:?}");
        const RETURN: i32 = 36;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        keys.generate_keyboard_event(RETURN, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        wait_for(&a11y, "the choice of a folder", |n| {
            has(n, LIBRARY_TEXT, Role::Label).then_some(())
        })
        .await;
    });
    drop(app);
    assert!(
        all_files(&lib) == before,
        "a declined offer changed the folder"
    );

    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the offer again", offer).await;
        press(&a11y, ACCEPT, Role::Button).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        // The fixture pictures look alike, so the line can name possible duplicates after the counts.
        let counts = "Imported: 3. Duplicates: 0. Deleted before: 0. Skipped: 0. Failed: 0.";
        assert!(summary.starts_with(counts), "{summary}");
        assert!(!summary.contains("next start"), "{summary}");
        press(&a11y, "Close Report", Role::Button).await;
        wait_for(&a11y, "three cells", |n| {
            (cells(n).len() == 3).then_some(())
        })
        .await;
    });
    drop(app);
    let after = all_files(&lib);
    for (p, b) in &before {
        // The new database has side files with the old names, and the old ones are in `old-1`.
        if p.strip_prefix(lib.join(".vernicia"))
            .is_ok_and(|r| r.to_string_lossy().starts_with("vernicia.db") || r.starts_with("tmp"))
        {
            continue;
        }
        assert!(after.get(p) == Some(b), "{}", p.display());
    }
    let db = Db::open_at(&lib, &state).expect("the rebuild ended");
    let r = db.reader().unwrap();
    let count = |sql: &str| -> i64 { r.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(count("SELECT count(*) FROM item"), 3);
    assert_eq!(count("SELECT count(*) FROM file"), 3);
    assert_eq!(
        count("SELECT count(*) FROM item WHERE rating > 0 OR title IS NOT NULL"),
        0
    );
    assert_eq!(count("SELECT count(*) FROM tag"), 0);
    let undated = "SELECT i.date_known FROM item i JOIN version v ON v.item_id = i.id \
                   JOIN file f ON f.id = v.file_id WHERE f.name = 'u.jpg'";
    assert_eq!(count(undated), 0);
    drop(r);
    drop(db);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the library at the next start", |n| {
            (cells(n).len() == 3).then_some(())
        })
        .await;
    });
}

/// LIB-048: a folder that vernicia cannot read keeps the rebuild open. The report tells that the database is not
/// complete. The page of the next start names the count and the folder, and "Open Without Them" opens the library. The
/// start after that shows no offer. Control: the first page, with no list, has no such button.
#[test]
fn a_rebuild_opens_without_an_unreadable_folder() {
    use std::os::unix::fs::PermissionsExt;
    use vernicia_testkit::library::{Shot, make};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    // A run that failed leaves the folder with no access, and `Home::new` could not delete it.
    let old = Path::new(env!("CARGO_TARGET_TMPDIR")).join("ui-unread/lib/2023");
    let _ = std::fs::set_permissions(old, std::fs::Permissions::from_mode(0o755));
    let home = Home::new("ui-unread");
    let lib = home.path("lib");
    let shots = [Shot {
        name: "a.jpg",
        capture: 19_860 * 86_400,
        seed: 0,
        burst: None,
    }];
    make(&lib, &home.path("src"), &home.path("state"), &shots);
    let s = vernicia_core::settings::Settings {
        library_folder: Some(lib.canonicalize().unwrap()),
        ..Default::default()
    };
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    vernicia_core::settings::save(&home.settings(), &s).unwrap();
    std::fs::remove_file(lib.join(".vernicia/vernicia.db")).unwrap();
    let closed = lib.join("2023");
    std::fs::create_dir(&closed).unwrap();
    let mode = |m| std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(m)).unwrap();
    mode(0o000);
    assert!(std::fs::read_dir(&closed).is_err(), "control: no access");
    const FINISH: &str = "Open Without Them";

    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the offer", |n| {
            has(n, "The Library Database Is Lost", Role::Label).then_some(())
        })
        .await;
        assert!(!has(&app_tree(&a11y).await, FINISH, Role::Button));
        press(&a11y, "Make a New Database", Role::Button).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        assert!(
            summary.contains("The new database is not complete."),
            "{summary}"
        );
    });
    drop(app);
    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        let text = wait_for(&a11y, "the second offer", |n| {
            has(n, "The New Library Database Is Not Complete", Role::Label)
                .then(|| label_with(n, "vernicia did not finish"))
                .flatten()
        })
        .await;
        let part = format!(
            "could not read 1 file or folder. The first one is {}.",
            closed.display()
        );
        assert!(text.contains(&part), "{text}");
        assert!(has(&app_tree(&a11y).await, "Continue", Role::Button));
        press(&a11y, FINISH, Role::Button).await;
        wait_for(&a11y, "one cell", |n| (cells(n).len() == 1).then_some(())).await;
    });
    drop(app);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "no offer", |n| (cells(n).len() == 1).then_some(())).await;
    });
    mode(0o755);
}

/// LIB-048: a library with a damaged database. The page tells the loss first, then that a copy is better. "Not Now"
/// changes no file. "Make a New Database" sets the damaged file aside with its bytes, and the report and the photos show.
/// The next start opens the library. No photo changes.
#[test]
fn a_damaged_database_is_offered_again() {
    use vernicia_testkit::library::{Shot, make};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-damaged");
    let lib = home.path("lib");
    let shots = [("a.jpg", 0), ("b.jpg", 1)].map(|(name, seed)| Shot {
        name,
        capture: 19_860 * 86_400 + i64::from(seed) * 100,
        seed,
        burst: None,
    });
    make(&lib, &home.path("src"), &home.path("state"), &shots);
    let lib = lib.canonicalize().unwrap();
    save_library(&home, &lib);
    let file = lib.join(".vernicia/vernicia.db");
    let mut bad = std::fs::read(&file).unwrap();
    bad[4096..].fill(0xff);
    std::fs::write(&file, &bad).unwrap();
    let photos = library_states(&lib);
    assert_eq!(photos.len(), 2);
    let offer = |n: &[Node<'_>]| {
        (has(n, "The Library Database Is Damaged", Role::Label)
            && has(n, "Make a New Database", Role::Button))
        .then(|| label_with(n, "The database of the library folder "))
        .flatten()
    };
    for accept in [false, true] {
        let app = home.start();
        block_on(async {
            let a11y = connect().await;
            let text = wait_for(&a11y, "the offer", offer).await;
            let lost = text.find("Ratings, tags, titles and events").expect(&text);
            let copy = text
                .find("A copy of the file vernicia.db is better")
                .expect(&text);
            assert!(lost < copy, "{text}");
            assert!(text.contains("vernicia keeps the damaged one"), "{text}");
            if !accept {
                press(&a11y, "Not Now", Role::Button).await;
                wait_for(&a11y, "the choice of a folder", |n| {
                    has(n, LIBRARY_TEXT, Role::Label).then_some(())
                })
                .await;
                return;
            }
            press(&a11y, "Make a New Database", Role::Button).await;
            let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
            assert!(summary.starts_with("Imported: 2. "), "{summary}");
            assert!(!summary.contains("next start"), "{summary}");
            press(&a11y, "Close Report", Role::Button).await;
            wait_for(&a11y, "two cells", |n| (cells(n).len() == 2).then_some(())).await;
        });
        drop(app);
        assert!(library_states(&lib) == photos, "a photo changed");
        let aside = lib.join(".vernicia/old-1/vernicia.db");
        let now = if accept { &aside } else { &file };
        assert!(std::fs::read(now).unwrap() == bad, "{}", now.display());
        assert_eq!(aside.exists(), accept);
    }
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "no offer", |n| (cells(n).len() == 2).then_some(())).await;
    });
}

/// IMP-050 and LIB-001: at the first start, the proposed folder already has photos in dated folders. vernicia adds them
/// at once: no dialog asks, the current work shows, and the report comes. No file changes. A quit in the adopt leaves a
/// library that is not complete: the next start tells it, and "Continue" adds the other photos. The start after that
/// opens the library with no report. Control: `the_first_start_proposes_the_default_folder` has an empty folder and gets
/// no progress and no report.
#[test]
fn the_first_start_adds_the_photos_in_dated_folders() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-first-dated");
    let folder = home.path("home").join("Pictures/vernicia");
    let day = folder.join("2024/05/01");
    std::fs::create_dir_all(&day).unwrap();
    // The quit must come before the adopt ends. The app has no hold for it: the 2000 files give the time.
    many_photos(&day);
    let folder = folder.canonicalize().unwrap();
    let photos = library_states(&folder);
    assert_eq!(photos.len(), 2000);
    let progress = |n: &[Node<'_>]| {
        assert!(!has(n, "Import", Role::Button), "a dialog asks");
        label_with(n, "Making a new database")
    };
    let mut app = home.start();
    block_on(async {
        let a11y = connect().await;
        press(&a11y, &format!("Use {}", folder.display()), Role::Button).await;
        wait_for(&a11y, "the current work", progress).await;
        wait_counted(&a11y, "Making a new database").await;
        work::open_list(&a11y).await;
        let nodes = app_tree(&a11y).await;
        find(&nodes, "Cancel: Making a new database", Role::Button);
        let detail = label_with(&nodes, &format!("{}: ", folder.display()));
        assert!(detail.is_some_and(|d| d.ends_with(" left")), "no folder");
        // The next start needs the folder in the settings.
        wait_for(&a11y, "the settings", |_| {
            home.settings().is_file().then_some(())
        })
        .await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    drop(app);
    assert!(library_states(&folder) == photos, "a file changed");

    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        let text = wait_for(&a11y, "the offer to go on", |n| {
            has(n, "The New Library Database Is Not Complete", Role::Label)
                .then(|| label_with(n, "vernicia did not finish"))
                .flatten()
        })
        .await;
        assert!(
            text.contains("If the folder had an older database"),
            "{text}"
        );
        press(&a11y, "Continue", Role::Button).await;
        let limit = Duration::from_secs(120);
        let summary =
            wait_within(&a11y, "the report", limit, |n| label_with(n, "Imported: ")).await;
        assert!(summary.contains("Failed: 0."), "{summary}");
        assert!(!summary.contains("next start"), "{summary}");
    });
    drop(app);
    assert!(library_states(&folder) == photos, "a file changed");
    let db = vernicia_core::db::Db::open_at(&folder, &home.path("state")).expect("complete");
    let files: i64 = db
        .reader()
        .unwrap()
        .query_row("SELECT count(*) FROM file", [], |r| r.get(0))
        .unwrap();
    assert_eq!(files, 2000);
    drop(db);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the library", |n| {
            (!cells(n).is_empty()).then_some(())
        })
        .await;
        assert!(label_with(&app_tree(&a11y).await, "Imported: ").is_none());
    });
}

/// The app finds the helper next to its program (`helper_path` of `vm::source`). `cargo test -p vernicia` does not
/// build the helper of the other package: `tools/test-ui.sh` builds it into the same target folder first.
fn helper_is_built() {
    let exe = Path::new(env!("CARGO_BIN_EXE_vernicia")).with_file_name("vernicia-helper");
    assert!(
        exe.is_file(),
        "{} is missing: run the UI tests through tools/test-ui.sh",
        exe.display()
    );
}

/// The end of the label of a picture that nobody looked at (VIEW-016).
const UNSEEN: &str = ", not looked at yet";

/// The labels of the thumbnails of the grid with no orange dot: a cell that a test selects loses it after a time.
fn cells(nodes: &[Node<'_>]) -> Vec<String> {
    let mut v = full_cells(nodes);
    v.iter_mut().for_each(|s| *s = s.replace(UNSEEN, ""));
    v.sort();
    v
}

/// The labels of the thumbnails of the grid: the accessible name of each image of a cell.
fn full_cells(nodes: &[Node<'_>]) -> Vec<String> {
    let mut v: Vec<String> = nodes
        .iter()
        .filter(|n| n.role == Role::Image)
        .filter(|n| n.name.starts_with("Photo, ") || n.name.starts_with("Video, "))
        .map(|n| n.name.clone())
        .collect();
    v.sort();
    v
}

/// IT-VIEW-001, IT-VIEW-003, IT-VIEW-010, IT-VIEW-011 (no speed), LIB-046 and IT-VIEW-002 (keyboard): a fixture
/// library from the import opens from the settings. The grid shows one cell for each item: the cover only for the
/// burst, a stack mark for the item with two versions. Each cell gets a real thumbnail through the pool helpers, the
/// cache and the grid helpers. Shift and the arrow keys select three cells.
#[test]
fn the_grid_shows_the_library_with_thumbnails() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-grid");
    let lib = home.path("lib");
    let day = 19_860 * 86_400;
    use vernicia_testkit::library::{Shot, make};
    let shots = [
        Shot {
            name: "a.jpg",
            capture: day - 86_400,
            seed: 0,
            burst: None,
        },
        Shot {
            name: "c.jpg",
            capture: day + 100,
            seed: 1,
            burst: None,
        },
        Shot {
            name: "d.jpg",
            capture: day + 200,
            seed: 0,
            burst: None,
        },
        Shot {
            name: "d_modified.jpg",
            capture: day + 200,
            seed: 1,
            burst: None,
        },
        Shot {
            name: "b1.jpg",
            capture: day + 300,
            seed: 0,
            burst: Some("FIX-1"),
        },
        Shot {
            name: "b2.jpg",
            capture: day + 301,
            seed: 1,
            burst: Some("FIX-1"),
        },
        Shot {
            name: "b3.jpg",
            capture: day + 302,
            seed: 0,
            burst: Some("FIX-1"),
        },
    ];
    let report = make(&lib, &home.path("src"), &home.path("state"), &shots);
    assert_eq!(report.counts().imported, 7, "{report:?}");
    let s = vernicia_core::settings::Settings {
        library_folder: Some(lib.canonicalize().unwrap()),
        ..Default::default()
    };
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    vernicia_core::settings::save(&home.settings(), &s).unwrap();
    let files = library_bytes(&lib);
    assert_eq!(files.len(), 7);

    let app = home.start();
    let want = [
        "Photo, 2024-05-16",
        "Photo, 2024-05-17",
        "Photo, 2024-05-17, burst of 3 frames",
        "Photo, 2024-05-17, stack of 2 versions",
    ];
    block_on(async {
        let a11y = connect().await;
        let got = wait_for(&a11y, "four cells with a thumbnail", |n| {
            let c = cells(n);
            (c == want).then_some(c)
        })
        .await;
        assert_eq!(got, want);
        let nodes = app_tree(&a11y).await;
        find(&nodes, "No items selected", Role::Label);

        // VIEW-002: Home selects the first cell, Shift+Right twice adds two cells.
        const SHIFT_L: i32 = 50;
        const HOME: i32 = 110;
        const RIGHT: i32 = 114;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        keys.generate_keyboard_event(HOME, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        wait_for(&a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        keys.generate_keyboard_event(SHIFT_L, "", KeySynthType::Press)
            .await
            .unwrap();
        for _ in 0..2 {
            keys.generate_keyboard_event(RIGHT, "", KeySynthType::Pressrelease)
                .await
                .unwrap();
        }
        keys.generate_keyboard_event(SHIFT_L, "", KeySynthType::Release)
            .await
            .unwrap();
        wait_for(&a11y, "three selected cells", |n| {
            has(n, "3 items selected", Role::Label).then_some(())
        })
        .await;
        // UI-004: a screen reader gets the name, the selection and the focus of each cell.
        let mut table = Vec::new();
        for n in app_tree(&a11y).await {
            if n.role == Role::TableCell {
                let s = n.proxy.get_state().await.unwrap();
                table.push((
                    n.name.replace(UNSEEN, ""),
                    s.contains(State::Selected),
                    s.contains(State::Focused),
                ));
            }
        }
        table.sort();
        let cell = |name: &str, selected, focused| (name.to_owned(), selected, focused);
        let burst = "Photo, 2024-05-17, burst of 3 frames";
        let stack = "Photo, 2024-05-17, stack of 2 versions";
        let want = [
            cell("Photo, 2024-05-16", false, false),
            cell("Photo, 2024-05-17", true, true),
            cell(burst, true, false),
            cell(stack, true, false),
        ];
        assert_eq!(table, want);
    });
    // VIEW-010: the thumbnails are in the cache folder of the settings, outside the library. After a delete of the
    // cache, the next start makes each thumbnail again, and no file of the library changed.
    let cache = home.path("cache").join("vernicia");
    // The library files with a row in `thumbs.db`: a row has the 32 bytes of the key. A failed image has such a row
    // too, but its cell has another name than in `want`.
    let id = std::fs::read_to_string(lib.join(".vernicia/library-id")).unwrap();
    let id = u128::from_str_radix(id.trim(), 16).unwrap().to_be_bytes();
    let space = thumbs::namespace(&lib.canonicalize().unwrap(), &id);
    let cached = || -> Vec<&PathBuf> {
        let mut db = std::fs::read(cache.join("thumbs.db")).unwrap();
        db.extend(std::fs::read(cache.join("thumbs.db-wal")).unwrap_or_default());
        let has_row = |b: &[u8]| {
            let key = thumbs::library_key(&space, &Sha256::digest(b).into());
            db.windows(32).any(|w| w == key)
        };
        files
            .iter()
            .filter(|(_, b)| has_row(b))
            .map(|(p, _)| p)
            .collect()
    };
    let first = cached();
    assert_eq!(first.len(), want.len(), "{first:?}");
    drop(app);
    std::fs::remove_dir_all(&cache).unwrap();
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "four cells with a thumbnail again", |n| {
            (cells(n) == want).then_some(())
        })
        .await;
    });
    assert_eq!(cached(), first, "a thumbnail is not in the new cache");
    assert!(
        library_bytes(&lib) == files,
        "a file of the library changed"
    );
}

/// IT-VIEW-020, IT-VIEW-021 (no time) and IT-VIEW-022: Enter on a grid cell opens the viewer. The picture swaps to
/// the full image from the viewer helper, and the panel shows the values of the database. The plus key of the keypad
/// zooms in, and 0 goes back to the fit. The right arrow shows the next item at the fit, and Escape goes back to the
/// grid.
#[test]
fn the_viewer_opens_a_photo_and_swaps_in_the_full_image() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-viewer");
    let lib = home.path("lib");
    let day = 19_860 * 86_400;
    use vernicia_testkit::library::{Shot, make};
    let shots = [
        Shot {
            name: "first.jpg",
            capture: day + 200,
            seed: 0,
            burst: None,
        },
        Shot {
            name: "second.jpg",
            capture: day + 100,
            seed: 1,
            burst: None,
        },
    ];
    let report = make(&lib, &home.path("src"), &home.path("state"), &shots);
    assert_eq!(report.counts().imported, 2, "{report:?}");
    let s = vernicia_core::settings::Settings {
        library_folder: Some(lib.canonicalize().unwrap()),
        ..Default::default()
    };
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    vernicia_core::settings::save(&home.settings(), &s).unwrap();

    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "two cells with a thumbnail", |n| {
            (cells(n).len() == 2).then_some(())
        })
        .await;
        const HOME: i32 = 110;
        const RETURN: i32 = 36;
        const RIGHT: i32 = 114;
        const ESCAPE: i32 = 9;
        const KP_ADD: i32 = 86;
        const ZERO: i32 = 19;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        let key = |code| {
            let keys = &keys;
            async move {
                keys.generate_keyboard_event(code, "", KeySynthType::Pressrelease)
                    .await
                    .unwrap()
            }
        };
        key(HOME).await;
        wait_for(&a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        key(RETURN).await;
        wait_for(&a11y, "the full image of the first photo", |n| {
            has(n, "Photo, first.jpg, full image", Role::Image).then_some(())
        })
        .await;
        wait_for_panel(&a11y).await;
        // MED-015: the viewer helper has its threads, and each other helper has one.
        let mut threads: Vec<_> = helpers_of(app.0.id())
            .into_iter()
            .map(|h| {
                std::fs::read_dir(format!("/proc/{h}/task"))
                    .unwrap()
                    .count()
            })
            .collect();
        threads.sort();
        let viewer = vernicia_platform::helper::viewer_threads();
        assert_eq!(threads.pop(), Some(viewer.into()));
        assert!(
            !threads.is_empty() && threads.iter().all(|&n| n == 1),
            "{threads:?}"
        );
        let nodes = app_tree(&a11y).await;
        let texts = [
            "File",
            "first.jpg",
            "Folder",
            "2024 / 05 / 17",
            "Taken",
            "05/17/2024 00:03:20",
            "Image Size",
            "Format",
            "JPEG",
            "File Size",
        ];
        for text in texts {
            find(&nodes, text, Role::Label);
        }
        // The photo has no such value, and it has one file.
        for text in ["Lens", "Position", "Length", "Original", "Unknown"] {
            assert!(!has(&nodes, text, Role::Label), "{text}");
        }
        key(KP_ADD).await;
        wait_for(&a11y, "the zoom", |n| {
            has(
                n,
                "Photo, first.jpg, full image, zoom 125 % of the fit",
                Role::Image,
            )
            .then_some(())
        })
        .await;
        key(ZERO).await;
        wait_for(&a11y, "the fit again", |n| {
            has(n, "Photo, first.jpg, full image", Role::Image).then_some(())
        })
        .await;
        key(KP_ADD).await;
        wait_for(&a11y, "the zoom again", |n| {
            has(
                n,
                "Photo, first.jpg, full image, zoom 125 % of the fit",
                Role::Image,
            )
            .then_some(())
        })
        .await;
        key(RIGHT).await;
        wait_for(&a11y, "the full image of the second photo", |n| {
            has(n, "Photo, second.jpg, full image", Role::Image).then_some(())
        })
        .await;
        // The scrolled view of a zoomed picture does not take the page keys.
        for (code, from, to) in [
            (key::PAGE_UP, "second", "first"),
            (key::PAGE_DOWN, "first", "second"),
        ] {
            key(KP_ADD).await;
            let zoomed = format!("Photo, {from}.jpg, full image, zoom 125 % of the fit");
            wait_for(&a11y, "the zoom", |n| {
                has(n, &zoomed, Role::Image).then_some(())
            })
            .await;
            key(code).await;
            let next = format!("Photo, {to}.jpg, full image");
            wait_for(&a11y, "the other photo", |n| {
                has(n, &next, Role::Image).then_some(())
            })
            .await;
        }
        // VIEW-030: the slider with the focus gets the keys of the viewer.
        let keys = Keys::new(&a11y).await;
        keys.tab_to(&a11y, "Zoom", Role::Slider).await;
        for code in [key::RIGHT, key::PAGE_DOWN, key::LEFT] {
            let before = image_with(&app_tree(&a11y).await, "Photo, second.jpg").unwrap();
            keys.press(code).await;
            wait_for(&a11y, "the zoom of the slider", |n| {
                let now = image_with(n, "Photo, second.jpg, full image, zoom ")?;
                (now != before).then_some(())
            })
            .await;
        }
        key(ESCAPE).await;
        wait_for(&a11y, "the grid again", |n| {
            (!n.iter().any(|n| n.name.starts_with("Photo, second.jpg")) && cells(n).len() == 2)
                .then_some(())
        })
        .await;
    });
}

/// IT-MED-013, IT-MED-010: the import takes two DNG files, and the grid shows both. The viewer shows the preview of the
/// one with a damaged raw strip, with a mark in the accessible label and in a visible line. Control: the next photo has
/// good raw data and no mark.
#[test]
fn a_raw_photo_with_damaged_raw_data_shows_its_preview() {
    use vernicia_testkit::fixtures::{Exif, jpeg_of, scene};
    use vernicia_testkit::raw::{Data, Dng};
    use vernicia_viewmodel::viewer::PREVIEW_ONLY;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-raw");
    empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    for (seed, name, date) in [
        (0, "good.dng", "2024:05:01 12:00:00"),
        (1, "damaged.dng", "2024:05:02 12:00:00"),
    ] {
        let img = scene(320, 240, seed);
        let (mut bytes, strip) = Dng {
            img: &img,
            data: Data::Linear,
            preview: Some(&jpeg_of(&scene(160, 120, seed), 90, &Exif::default())),
            orientation: 1,
            date: Some(date),
            tags: vec![],
        }
        .build();
        if name == "damaged.dng" {
            bytes[strip].fill(0);
        }
        std::fs::write(src.join(name), bytes).unwrap();
    }
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(&a11y, "Import", Role::Button).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        assert!(summary.starts_with("Imported: 2. "), "{summary}");
        press(&a11y, "Close Report", Role::Button).await;
        wait_for(&a11y, "two cells", |n| {
            (cells(n).len() == 2 && !has(n, "Close Report", Role::Button)).then_some(())
        })
        .await;
        const HOME: i32 = 110;
        const RETURN: i32 = 36;
        const RIGHT: i32 = 114;
        const LEFT: i32 = 113;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        let key = |code| {
            let keys = &keys;
            async move {
                keys.generate_keyboard_event(code, "", KeySynthType::Pressrelease)
                    .await
                    .unwrap()
            }
        };
        key(HOME).await;
        wait_for(&a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        key(RETURN).await;
        let marked = |n: &[Node]| n.iter().any(|n| n.name == PREVIEW_ONLY);
        let preview = |n: &[Node]| {
            (has(n, "Photo, damaged.dng, preview only", Role::Image) && marked(n)).then_some(())
        };
        wait_for(&a11y, "the preview with its mark", preview).await;
        key(RIGHT).await;
        wait_for(&a11y, "the photo from the raw data", |n| {
            (has(n, "Photo, good.dng, full image", Role::Image) && !marked(n)).then_some(())
        })
        .await;
        key(LEFT).await;
        wait_for(&a11y, "the preview with its mark again", preview).await;
    });
    // VIEW-014: the program made the preview of the good photo after the import, and an empty mark for the other one.
    let previews = home.path("cache/vernicia/previews");
    let sizes = || {
        let sub = |d: PathBuf| std::fs::read_dir(d).into_iter().flatten().flatten();
        let mut sizes: Vec<u64> = sub(previews.clone())
            .flat_map(|d| sub(d.path()))
            .filter(|d| d.file_name() == "v1-2560")
            .flat_map(|d| sub(d.path()))
            .filter(|f| f.path().extension().is_some_and(|e| e == "jpg"))
            .map(|f| f.metadata().map_or(0, |m| m.len()))
            .collect();
        sizes.sort();
        sizes
    };
    let end = Instant::now() + DEADLINE;
    while sizes().len() < 2 {
        assert!(Instant::now() < end, "no stored previews: {:?}", sizes());
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(sizes()[0] == 0 && sizes()[1] > 1000, "{:?}", sizes());
}

/// IT-MED-020: the import takes HEIC and AVIF photos. The grid shows a thumbnail of each one, and the viewer shows the full
/// image. The first photo is a grid, which decodes in the threads of the viewer helper.
#[test]
fn heic_photos_import_and_show() {
    use vernicia_testkit::fixtures::heif;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-heic");
    empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    let time = std::time::UNIX_EPOCH;
    // The order in the grid: the newest first. `photo.avif` has a date in its EXIF block.
    for (name, date) in [("grid.heic", 1_800_000_000), ("photo.avif", 0)] {
        std::fs::write(src.join(name), heif(name)).unwrap();
        let file = std::fs::File::options().write(true).open(src.join(name));
        (file.unwrap())
            .set_modified(time + Duration::from_secs(date))
            .unwrap();
    }
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        let keys = Keys::new(&a11y).await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(&a11y, "Import", Role::Button).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        assert!(summary.starts_with("Imported: 2. "), "{summary}");
        press(&a11y, "Close Report", Role::Button).await;
        wait_for(&a11y, "two cells with a thumbnail", |n| {
            (cells(n).len() == 2 && !has(n, "Close Report", Role::Button)).then_some(())
        })
        .await;
        keys.press(key::HOME).await;
        wait_for(&a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        keys.press(key::RETURN).await;
        for name in ["grid.heic", "photo.avif"] {
            let label = format!("Photo, {name}, full image");
            wait_for(&a11y, &label, |n| has(n, &label, Role::Image).then_some(())).await;
            keys.press(key::RIGHT).await;
        }
    });
}

/// A library folder with an empty library, saved in the settings of `home`.
fn empty_library(home: &Home) -> PathBuf {
    let lib = home.path("lib");
    std::fs::create_dir_all(&lib).unwrap();
    drop(vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap());
    let s = vernicia_core::settings::Settings {
        library_folder: Some(lib.canonicalize().unwrap()),
        ..Default::default()
    };
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    vernicia_core::settings::save(&home.settings(), &s).unwrap();
    lib
}

/// Gives `paths` to the running app, as a file manager does with "Open With": a second start of the program sends
/// them to the first one over the private session bus. The app imports them like a drop on the window (IMP-001).
fn open_in_app(home: &Home, paths: &[&Path]) {
    let (h, c, k, s) = (
        home.path("home"),
        home.path("config"),
        home.path("cache"),
        home.path("state"),
    );
    let status = Command::new(env!("CARGO_BIN_EXE_vernicia"))
        .args(paths)
        .env("HOME", h)
        .env("XDG_CONFIG_HOME", c)
        .env("XDG_CACHE_HOME", k)
        .env("XDG_STATE_HOME", s)
        .env("XDG_DATA_HOME", home.path("data"))
        .status()
        .expect("cannot start the second app");
    assert!(status.success(), "{status}");
}

/// Runs the first action of the node `name` with `role`.
async fn press(a11y: &AccessibilityConnection, name: &str, role: Role) {
    let nodes = app_tree(a11y).await;
    let node = find(&nodes, name, role);
    let action = node.proxy.proxies().await.unwrap().action().await.unwrap();
    assert!(
        action.do_action(0).await.unwrap(),
        "{name} refused its action"
    );
}

/// Clicks the middle of a widget with the mouse. The window is at the place 0, 0 of the screen: Xvfb has no window manager.
async fn click(a11y: &AccessibilityConnection, name: &str, role: Role) {
    click_with(a11y, name, role, "b1c").await;
}

/// [`click`] with the button of `event`. The name of the widget contains `name`.
async fn click_with(a11y: &AccessibilityConnection, name: &str, role: Role, event: &str) {
    let nodes = app_tree(a11y).await;
    let full = nodes
        .iter()
        .find(|n| n.role == role && n.name.contains(name));
    let full = full.map_or(name, |n| &n.name);
    let place = find(&nodes, full, role).proxy.proxies().await.unwrap();
    let place = place.component().await.unwrap();
    let place = place.get_extents(atspi::CoordType::Window).await.unwrap();
    let (x, y) = (place.0 + place.2 / 2, place.1 + place.3 / 2);
    let mouse = DeviceEventControllerProxy::new(a11y.connection());
    let mouse = mouse.await.unwrap();
    // The pointer goes back to the middle of the screen, where Xvfb starts it. With no window manager, only a window under
    // the pointer gets the keys, and the dialogs of the next tests are in the middle.
    for (x, y, event) in [(x, y, "abs"), (x, y, event), (640, 512, "abs")] {
        mouse.generate_mouse_event(x, y, event).await.unwrap();
    }
}

/// The name of the first label that starts with `prefix`.
fn label_with(nodes: &[Node<'_>], prefix: &str) -> Option<String> {
    nodes
        .iter()
        .find(|n| n.role == Role::Label && n.name.starts_with(prefix))
        .map(|n| n.name.clone())
}

/// Waits until the bar shows the work `name` with a known total. Only the circle that fills has a percentage.
async fn wait_counted(a11y: &AccessibilityConnection, name: &str) {
    wait_for(a11y, "the current work", |n| label_with(n, name)).await;
    let end = Instant::now() + DEADLINE;
    loop {
        for n in &app_tree(a11y).await {
            // A widget can go while the test reads it.
            if n.name == "Progress of the current work"
                && n.proxy.description().await.is_ok_and(|d| d.ends_with('%'))
            {
                return;
            }
        }
        assert!(Instant::now() < end, "no percentage of {name}");
    }
}

/// The accessible label of the picture of the viewer.
fn image_with(nodes: &[Node<'_>], prefix: &str) -> Option<String> {
    nodes
        .iter()
        .find(|n| n.role == Role::Image && n.name.starts_with(prefix))
        .map(|n| n.name.clone())
}

/// IT-IMP-041 with the real helpers: the report has each group with its count, and each entry has a preview or an icon. Enter and a
/// click open a picture at the source and one of the library. The viewer has no command for the library. Its close gives the report
/// and the focus back. A source that is gone gives a message. Nothing of a source file is in the thumbnail cache, and no source file
/// changes.
#[test]
fn the_report_shows_and_opens_its_pictures() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-report");
    let lib = empty_library(&home);
    let date = "2024:05:01 12:00:00";
    let first = home.path("first");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::write(first.join("known.jpg"), fixture_photo(0, 90, date, None)).unwrap();
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    // The library takes a damaged photo. Its second file is a duplicate whose preview fails.
    let damaged = [&b"\xff\xd8\xff\xe0"[..], &[0x55; 400]].concat();
    let old = fixture_photo(5, 90, "2024:05:03 12:00:00", None);
    let old2 = fixture_photo(6, 90, "2024:05:04 12:00:00", None);
    let rows = [&old, &old2].map(|b| {
        let sha = Sha256::digest(b);
        let sha: String = sha.iter().map(|b| format!("{b:02x}")).collect();
        format!("INSERT INTO imported_hash (sha256, first_import_ts) VALUES (x'{sha}', 0);")
    });
    let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    db.writer()
        .call(move |c| c.execute_batch(&rows.concat()))
        .recv()
        .unwrap()
        .unwrap();
    drop(db);
    for (name, bytes) in [
        ("same.jpg", fixture_photo(0, 90, date, None)),
        ("small.jpg", fixture_photo(0, 50, date, None)),
        (".hidden.jpg", fixture_photo(3, 90, date, None)),
        ("damaged.jpg", damaged.clone()),
        ("damaged2.jpg", damaged),
        ("old.jpg", old),
        ("old2.jpg", old2),
        ("later.mkv", b"\x1a\x45\xdf\xa3 no reader".to_vec()),
    ] {
        std::fs::write(src.join(name), bytes).unwrap();
    }
    let state = || {
        let time = |rel: &PathBuf| src.join(rel).metadata().unwrap().modified().unwrap();
        let files = library_bytes(&src).into_iter();
        files.map(|(p, b)| (time(&p), p, b)).collect::<Vec<_>>()
    };
    let before = state();
    let hold = vault::Hold::new(&home);
    let (name, dir) = hold.env();
    let fake = give::Fake::new(&home);
    fake.install("");
    let _app = home.start_env(&[], &[(name, Path::new(dir)), ("PATH", &fake.0)]);
    // The commands that no picture of the report has.
    let library = ["viewer-fullscreen", "slideshow", "cast"];
    let on = || {
        let on = vault::enabled();
        library.map(|a| on.iter().any(|o| o == a))
    };
    block_on(async {
        let a11y = connect().await;
        let keys = Keys::new(&a11y).await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        for (dir, counts) in [
            (&first, "Imported: 1. "),
            (&src, "Imported: 1. Duplicates: 3. "),
        ] {
            open_in_app(&home, &[dir]);
            wait_for(&a11y, "the import dialog", |n| {
                has(n, "Import", Role::Button).then_some(())
            })
            .await;
            press(&a11y, "Import", Role::Button).await;
            wait_for(&a11y, "the report", |n| label_with(n, counts)).await;
            if dir == &first {
                press(&a11y, "Close Report", Role::Button).await;
                wait_for(&a11y, "the closed dialog", |n| {
                    (cells(n).len() == 1 && !has(n, "Close Report", Role::Button)).then_some(())
                })
                .await;
                // Control: the viewer of the library has them. The menu looks for the program of the cast.
                vault::back(&home, &a11y).await;
                vault::menu(&a11y, &keys).await;
                keys.press(key::ESCAPE).await;
                vault::select_first(&a11y, &keys).await;
                keys.press(key::RETURN).await;
                vault::wait_label(&a11y, "known.jpg, full image").await;
                vault::desktop::until("the commands of the viewer", || on() == [true; 3]);
                keys.press(key::ESCAPE).await;
                vault::wait_cells(&a11y, 1).await;
            }
        }
        let nodes = app_tree(&a11y).await;
        for (title, count) in [
            ("Duplicates", "3"),
            ("Deleted Before", "2"),
            ("Not Imported", "2"),
        ] {
            let at = nodes.iter().position(|n| n.name == title).expect(title);
            // The tree gives the last child first.
            let next = nodes[..at].iter().rfind(|n| n.role == Role::Label);
            assert_eq!(next.map(|n| n.name.as_str()), Some(count), "{title}");
        }
        for title in ["Possible Duplicates", "Notes"] {
            assert!(!nodes.iter().any(|n| n.name == title), "{title}");
        }
        let (this, library) = (
            "Open small.jpg, this file",
            "Open known.jpg, in the library",
        );
        for name in [
            "Open same.jpg",
            this,
            library,
            "Open damaged2.jpg",
            "Open old.jpg",
        ] {
            find(&nodes, name, Role::Button);
        }
        for name in ["No picture of .hidden.jpg", "No picture of later.mkv"] {
            let state = find(&nodes, name, Role::Button).proxy.get_state().await;
            assert!(!state.unwrap().contains(State::Sensitive), "{name}");
        }
        for (button, shown) in [
            (this, "Photo, small.jpg, full image"),
            (library, "Photo, known.jpg, full image"),
        ] {
            keys.tab_to(&a11y, button, Role::Button).await;
            keys.press(key::RETURN).await;
            wait_for(&a11y, "the picture", |n| {
                has(n, shown, Role::Image).then_some(())
            })
            .await;
            let nodes = app_tree(&a11y).await;
            find(&nodes, "Back to the Report", Role::Button);
            assert!(!has(&nodes, "Open File Location", Role::Button), "{button}");
            assert_eq!(on(), [false; 3], "{library:?}");
            keys.tab_to(&a11y, "Zoom", Role::Slider).await;
            keys.press(key::RIGHT).await;
            let zoomed = format!("{shown}, zoom ");
            wait_for(&a11y, "the zoom of the slider", |n| image_with(n, &zoomed)).await;
            const F11: i32 = 95;
            keys.press(F11).await;
            // No command of the library has a key here.
            keys.press(key::DELETE).await;
            keys.press(key::ESCAPE).await;
            wait_for(&a11y, "the report again", |n| {
                (has(n, "Close Report", Role::Button) && image_with(n, shown).is_none())
                    .then_some(())
            })
            .await;
            wait_for_focused(&a11y, Role::Button).await;
            let focus = focused(&a11y).await;
            assert!(focus.iter().any(|(n, _)| n == button), "{focus:?}");
        }
        press(&a11y, this, Role::Button).await;
        wait_for(&a11y, "the picture", |n| {
            has(n, "Photo, small.jpg, full image", Role::Image).then_some(())
        })
        .await;
        press(&a11y, "Back to the Report", Role::Button).await;
        wait_for(&a11y, "the report again", |n| {
            has(n, "Close Report", Role::Button).then_some(())
        })
        .await;
        assert_eq!(state(), before, "a source file changed");
        std::fs::rename(&src, home.path("gone")).unwrap();
        press(&a11y, "Open same.jpg", Role::Button).await;
        wait_for(&a11y, "the message", |n| {
            label_with(n, "The file is not at its source now.")
                .filter(|t| t.ends_with(": same.jpg"))
        })
        .await;
        std::fs::rename(home.path("gone"), &src).unwrap();
        // The report has the cancel of an import that runs behind it, because the window does not take a click then.
        let cancel = "Cancel Import";
        assert!(!has(&app_tree(&a11y).await, cancel, Role::Button));
        hold.set("import");
        press(&a11y, "Import Anyway", Role::Button).await;
        hold.reached("import");
        wait_for(&a11y, "the line that imports", |n| {
            label_with(n, "old2.jpg\nvernicia imports this file now.")
        })
        .await;
        press(&a11y, cancel, Role::Button).await;
        // A timer of 100 ms passes the cancel to the import.
        std::thread::sleep(Duration::from_secs(1));
        hold.go("import");
        wait_for(&a11y, "the line with its action", |n| {
            (!has(n, cancel, Role::Button)).then_some(())?;
            label_with(n, "old2.jpg\nSkipped, imported before and then deleted")
        })
        .await;
        let nodes = app_tree(&a11y).await;
        let left = nodes
            .iter()
            .filter(|n| n.name == "Import Anyway" && n.role == Role::Button);
        assert_eq!(left.count(), 3);
        // *Import Anyway* of the near duplicate and then of the deleted photo. The report stays: each line shows its result at the
        // same place, and the focus goes to the picture of the line.
        for (name, open, text, groups, counts) in [
            (
                "small.jpg",
                this,
                "Imported. It is in the library now. It looks like known.jpg.",
                ["2", "2"],
                "Imported: 2. Duplicates: 2. Deleted before: 2. ",
            ),
            (
                "old2.jpg",
                "Open old2.jpg",
                "Imported. It is in the library now.",
                ["2", "1"],
                "Imported: 3. Duplicates: 2. Deleted before: 1. ",
            ),
        ] {
            // Tab goes from the picture to its button, past the second picture and the text.
            keys.tab_to(&a11y, open, Role::Button).await;
            keys.tab_to(&a11y, "Import Anyway", Role::Button).await;
            let place = async || {
                let nodes = app_tree(&a11y).await;
                let button = find(&nodes, open, Role::Button)
                    .proxy
                    .proxies()
                    .await
                    .unwrap();
                let place = button.component().await.unwrap();
                place.get_extents(atspi::CoordType::Window).await.unwrap()
            };
            let before = place().await;
            keys.press(key::RETURN).await;
            wait_for(&a11y, "the result in the line", |n| {
                label_with(n, &format!("{name}\n{text}\n"))
                    .and(label_with(n, counts))
                    .map(drop)
            })
            .await;
            assert_eq!(place().await, before, "{name}: the report scrolled");
            let focus = focused(&a11y).await;
            assert!(focus.iter().any(|(n, _)| n == open), "{focus:?}");
            let nodes = app_tree(&a11y).await;
            for (title, count) in ["Duplicates", "Deleted Before"].into_iter().zip(groups) {
                let at = nodes.iter().position(|n| n.name == title).expect(title);
                let next = nodes[..at].iter().rfind(|n| n.role == Role::Label);
                assert_eq!(next.map(|n| n.name.as_str()), Some(count), "{title}");
            }
            assert!(!has(&nodes, "Possible Duplicates", Role::Heading));
        }
        let nodes = app_tree(&a11y).await;
        let left = nodes
            .iter()
            .filter(|n| n.name == "Import Anyway" && n.role == Role::Button);
        assert_eq!(left.count(), 1, "only old.jpg has the action");
        std::fs::rename(&src, home.path("gone")).unwrap();
        press(&a11y, this, Role::Button).await;
        wait_for(&a11y, "the new item", |n| {
            has(n, "Photo, small.jpg, full image", Role::Image).then_some(())
        })
        .await;
        press(&a11y, "Back to the Report", Role::Button).await;
        wait_for(&a11y, "the report again", |n| {
            has(n, "Close Report", Role::Button).then_some(())
        })
        .await;
        // The items of the report belong to this library.
        gdbus(
            BUS_WINDOW,
            "org.gtk.Actions.Activate",
            &["use-default-library", "[]", "{}"],
        );
        wait_for(&a11y, "the refusal", |n| {
            label_with(n, "vernicia did not open the folder")
        })
        .await;
        press(&a11y, "Close Report", Role::Button).await;
        wait_for(&a11y, "the grid", |n| {
            (cells(n).len() == 4 && !has(n, "Close Report", Role::Button)).then_some(())
        })
        .await;
    });
    assert_eq!(library_bytes(&lib).len(), 4, "the library has another file");
    let id = std::fs::read_to_string(lib.join(".vernicia/library-id")).unwrap();
    let id = u128::from_str_radix(id.trim(), 16).unwrap().to_be_bytes();
    let space = thumbs::namespace(&lib.canonicalize().unwrap(), &id);
    let cache = home.path("cache").join("vernicia");
    let mut db = std::fs::read(cache.join("thumbs.db")).unwrap();
    db.extend(std::fs::read(cache.join("thumbs.db-wal")).unwrap_or_default());
    let has_row = |file: PathBuf| {
        let sha = Sha256::digest(std::fs::read(file).unwrap()).into();
        let key = thumbs::library_key(&space, &sha);
        db.windows(32).any(|w| w == key)
    };
    assert!(
        has_row(first.join("known.jpg")),
        "control: no row for a photo of the library"
    );
    assert!(
        !has_row(home.path("gone/old.jpg")),
        "a row for a source file"
    );
}

/// IMP-041: the source of the report hangs in each open. The thumbnails of the library still come, and a click gives a message. A row
/// that comes back does not read a damaged file again. A closed report opens no source file.
#[test]
fn a_hung_source_stops_no_thumbnail() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-report-hung");
    empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    let damaged = [&b"\xff\xd8\xff\xe0"[..], &[0x55; 400]].concat();
    // GTK keeps about 200 rows. With more files, the first rows go when the last ones show.
    for i in 0..500 {
        std::fs::write(src.join(format!("d{i:03}.jpg")), &damaged).unwrap();
    }
    for i in 1..4 {
        let date = format!("2024:06:0{i} 12:00:00");
        let photo = fixture_photo(i + 3, 90, &date, None);
        std::fs::write(src.join(format!("new{i}.jpg")), photo).unwrap();
    }
    let hold = vault::Hold::new(&home);
    let (name, dir) = hold.env();
    let point = "report-open";
    hold.set(point);
    let _app = home.start_env(&[], &[(name, Path::new(dir))]);
    block_on(async {
        let a11y = connect().await;
        let keys = Keys::new(&a11y).await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(&a11y, "Import", Role::Button).await;
        wait_for(&a11y, "the report", |n| {
            label_with(n, "Imported: 4. Duplicates: 499. ")
        })
        .await;
        hold.reached(point);
        for i in 1..4 {
            let cell = format!("Photo, 2024-06-0{i}, not looked at yet");
            wait_for(&a11y, "the thumbnails of the grid", |n| {
                has(n, &cell, Role::Image).then_some(())
            })
            .await;
        }
        let first = "Open d001.jpg";
        press(&a11y, first, Role::Button).await;
        wait_for(&a11y, "the message", |n| {
            label_with(n, "The source does not answer.")
        })
        .await;
        hold.go(point);
        // The rows that show now read their files. The list goes to its end and back with no more read of the first files.
        std::thread::sleep(Duration::from_secs(2));
        keys.tab_to(&a11y, first, Role::Button).await;
        keys.press(key::END).await;
        wait_for(&a11y, "the last line", |n| {
            has(n, "Open d499.jpg", Role::Button).then_some(())
        })
        .await;
        std::thread::sleep(Duration::from_secs(2));
        let _ = std::fs::remove_file(Path::new(dir).join("report-open.reached"));
        hold.set(point);
        keys.press(key::HOME).await;
        wait_for(&a11y, "the first line", |n| {
            has(n, first, Role::Button).then_some(())
        })
        .await;
        hold.stays_away(point, Duration::from_secs(1));
        press(&a11y, "Close Report", Role::Button).await;
        wait_for(&a11y, "the closed dialog", |n| {
            (!has(n, "Close Report", Role::Button)).then_some(())
        })
        .await;
        hold.stays_away(point, Duration::from_secs(2));
        // The dialog of the next import has no old report behind its page.
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        hold.stays_away(point, Duration::from_secs(2));
        hold.go(point);
    });
}

/// A fixture photo: `scene(seed)` as a JPEG of `quality` with the capture time `date` and an optional Apple
/// BurstUUID.
fn fixture_photo(seed: u32, quality: u8, date: &str, burst: Option<&[u8]>) -> Vec<u8> {
    use vernicia_testkit::fixtures::{Exif, apple_maker_note, jpeg_of, scene};
    let exif = Exif {
        date: Some(date.into()),
        make: Some(if burst.is_some() { "Apple" } else { "Fixture" }.into()),
        model: Some("Cam".into()),
        maker_note: burst.map(apple_maker_note),
        ..Exif::default()
    };
    jpeg_of(&scene(320, 240, seed), quality, &exif)
}

/// IT-IMP-001 (a folder from outside the window), IT-IMP-003 (copy is the default), IT-IMP-040 and IT-LIB-017 with
/// the real helpers: the dialog shows the two modes with copy on. The report has the counts and a line for each file
/// that the import did not add. *Import anyway* on the near duplicate imports that one file. The grid then shows the
/// new items, with one cell for the burst.
#[test]
fn an_import_shows_the_report_and_the_new_cells() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-import");
    let lib = empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(src.join("copy")).unwrap();
    let a = fixture_photo(0, 90, "2024:05:01 12:00:00", None);
    std::fs::write(src.join("a.jpg"), &a).unwrap();
    std::fs::write(src.join("copy/a.jpg"), &a).unwrap();
    std::fs::write(
        src.join("a_small.jpg"),
        fixture_photo(0, 50, "2024:05:01 12:00:00", None),
    )
    .unwrap();
    for (name, seed) in [("b1.jpg", 0), ("b2.jpg", 1)] {
        let burst = fixture_photo(seed, 90, "2024:05:02 08:00:00", Some(b"BURST-1"));
        std::fs::write(src.join(name), burst).unwrap();
    }
    std::fs::write(src.join("notes.txt"), b"not a photo").unwrap();

    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        let copy = "Copy the files into the library. The originals stay where they are.";
        wait_for(&a11y, "the import dialog", |n| {
            has(n, copy, Role::RadioButton).then_some(())
        })
        .await;
        let nodes = app_tree(&a11y).await;
        let state = find(&nodes, copy, Role::RadioButton)
            .proxy
            .get_state()
            .await
            .unwrap();
        assert!(state.contains(State::Checked), "copy is not the default");
        let move_ = "Move the files into the library. vernicia deletes each original after it checked the copy.";
        let state = find(&nodes, move_, Role::RadioButton)
            .proxy
            .get_state()
            .await
            .unwrap();
        assert!(!state.contains(State::Checked), "move is on");
        press(&a11y, "Import", Role::Button).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        assert_eq!(
            summary,
            "Imported: 3. Duplicates: 2. Deleted before: 0. Skipped: 1. Failed: 0."
        );
        let nodes = app_tree(&a11y).await;
        let line = label_with(
            &nodes,
            "a_small.jpg\nSkipped, the same picture as a.jpg, with other bytes.",
        );
        assert!(line.is_some(), "no line for the near duplicate");
        assert!(
            label_with(
                &nodes,
                "notes.txt\nSkipped, vernicia cannot read this file type."
            )
            .is_some()
        );
        // The near duplicate has the only line with the action.
        let n = nodes
            .iter()
            .filter(|n| n.name == "Import Anyway" && n.role == Role::Button)
            .count();
        assert_eq!(n, 1);
        press(&a11y, "Import Anyway", Role::Button).await;
        // The file imports, and it looks like a.jpg (LIB-015). The report stays.
        wait_for(&a11y, "the result of Import anyway", |n| {
            label_with(
                n,
                "Imported: 4. Duplicates: 1. Deleted before: 0. Skipped: 1. Failed: 0. Possible duplicates: 1 (also in \
                 the imported count).",
            )
        })
        .await;
        let nodes = app_tree(&a11y).await;
        let line = format!(
            "a_small.jpg\nImported. It is in the library now. It looks like a.jpg.\n{}",
            src.display()
        );
        find(&nodes, &line, Role::Label);
        press(&a11y, "Close Report", Role::Button).await;
        let want = [
            "Photo, 2024-05-01",
            "Photo, 2024-05-01",
            "Photo, 2024-05-02, burst of 2 frames",
        ];
        wait_for(&a11y, "three cells with a thumbnail", |n| {
            (cells(n) == want).then_some(())
        })
        .await;
    });
    // IMP-003: copy mode keeps each source.
    for name in [
        "a.jpg",
        "copy/a.jpg",
        "a_small.jpg",
        "b1.jpg",
        "b2.jpg",
        "notes.txt",
    ] {
        assert!(src.join(name).is_file(), "{name}");
    }
    assert_eq!(
        std::fs::read_dir(lib.join(".vernicia/tmp"))
            .unwrap()
            .count(),
        0
    );
}

/// IT-MED-031 with the real helpers: the import takes a video, and a Matroska file stays at the source with its reason.
/// The grid shows the video next to the photo of the same minute, with its length. The viewer shows the name and that
/// this version does not play it, and next goes to the photo. The thumbnail cache has no row for the video, also no
/// failed mark, so a later version makes the thumbnail. The database has the date, the length, the size and the place.
#[test]
fn a_video_shows_its_length_and_does_not_play() {
    use vernicia_testkit::fixtures::{VideoSpec, video_bytes};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-video");
    let lib = empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    let photo = fixture_photo(0, 90, "2025:04:12 15:20:00", None);
    std::fs::write(src.join("a.jpg"), photo).unwrap();
    let video = video_bytes(&VideoSpec {
        apple: &[("com.apple.quicktime.location.ISO6709", "+48.8577-002.2950/")],
        ..VideoSpec::default()
    });
    std::fs::write(src.join("VID_20250412_152030.mp4"), &video).unwrap();
    std::fs::write(src.join("b.mkv"), b"\x1a\x45\xdf\xa3 no reader").unwrap();
    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(&a11y, "Import", Role::Button).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        assert!(summary.starts_with("Imported: 2. "), "{summary}");
        let nodes = app_tree(&a11y).await;
        let later = "b.mkv\nSkipped, vernicia cannot read this video format yet.";
        assert!(label_with(&nodes, later).is_some(), "no line for b.mkv");
        press(&a11y, "Close Report", Role::Button).await;
        let want = ["Photo, 2025-04-12", "Video, 2025-04-12, length 1:23"];
        wait_for(&a11y, "the photo and the video", |n| {
            (cells(n) == want && !has(n, "Close Report", Role::Button)).then_some(())
        })
        .await;
        const HOME: i32 = 110;
        const RETURN: i32 = 36;
        const RIGHT: i32 = 114;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        // The newest item is the first cell: the video is 30 seconds younger than the photo.
        keys.generate_keyboard_event(HOME, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        wait_for(&a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        keys.generate_keyboard_event(RETURN, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        let line = "VID_20250412_152030.mp4: This version of vernicia does not play videos.";
        wait_for(&a11y, "the line of the video", |n| {
            has(n, line, Role::StatusBar).then_some(())
        })
        .await;
        wait_for_panel(&a11y).await;
        let nodes = app_tree(&a11y).await;
        let picture = "Video, VID_20250412_152030.mp4, no playback in this version";
        find(&nodes, picture, Role::Image);
        for text in ["04/12/2025 15:20:30", "Length", "1:23", "Video Size", "MP4"] {
            find(&nodes, text, Role::Label);
        }
        keys.generate_keyboard_event(RIGHT, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        wait_for(&a11y, "the full image of the photo", |n| {
            has(n, "Photo, a.jpg, full image", Role::Image).then_some(())
        })
        .await;
    });
    drop(app);
    let id = std::fs::read_to_string(lib.join(".vernicia/library-id")).unwrap();
    let id = u128::from_str_radix(id.trim(), 16).unwrap().to_be_bytes();
    let space = thumbs::namespace(&lib.canonicalize().unwrap(), &id);
    let cache = home.path("cache").join("vernicia");
    let mut db = std::fs::read(cache.join("thumbs.db")).unwrap();
    db.extend(std::fs::read(cache.join("thumbs.db-wal")).unwrap_or_default());
    let has_row = |b: &[u8]| {
        let key = thumbs::library_key(&space, &Sha256::digest(b).into());
        db.windows(32).any(|w| w == key)
    };
    assert!(!has_row(&video), "a row for the video");
    let photo = std::fs::read(src.join("a.jpg")).unwrap();
    assert!(has_row(&photo), "control: no row for the photo");
    let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    let row: String = db
        .reader()
        .unwrap()
        .query_row(
            "SELECT concat_ws('|', datetime(i.capture_ts, 'unixepoch'), i.duration, i.width, i.height, i.lat, i.lon) \
             FROM item i WHERE i.kind = 'video'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(row, "2025-04-12 15:20:30|83.4|1920|1080|48.8577|-2.295");
}

/// Waits until the node `name` has the keyboard focus.
async fn wait_for_focus(a11y: &AccessibilityConnection, name: &str) {
    let end = Instant::now() + DEADLINE;
    loop {
        for n in app_tree(a11y).await.iter().filter(|n| n.name == name) {
            let state = n.proxy.get_state().await;
            if state.is_ok_and(|s| s.contains(State::Focused)) {
                return;
            }
        }
        if Instant::now() >= end {
            let mut active = Vec::new();
            for n in app_tree(a11y).await {
                let state = n.proxy.get_state().await;
                if state.is_ok_and(|s| s.contains(State::Active)) {
                    active.push(n.name);
                }
            }
            let now = focused(a11y).await;
            panic!("{name} does not get the focus. Focus: {now:?}. Active: {active:?}");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The sha256, then the modification time and the status change time, then the size, the inode and the mode.
type FileState = (Vec<u8>, [i64; 4], [u64; 3]);

/// The state of each file in the library folder, without `.vernicia`.
fn library_states(d: &Path) -> BTreeMap<PathBuf, FileState> {
    use std::os::unix::fs::MetadataExt;
    library_bytes(d)
        .into_iter()
        .map(|(p, b)| {
            let m = std::fs::symlink_metadata(&p).unwrap();
            let times = [m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec()];
            let other = [m.size(), m.ino(), u64::from(m.mode())];
            (p, (Sha256::digest(&b).to_vec(), times, other))
        })
        .collect()
}

/// IT-IMP-050 with the real helpers. The library folder has photos with no record. For a folder in the library, the
/// dialog has adopt in place on, and copy and move off. The keyboard starts the import. The report counts the photos,
/// and the cells appear. The adopt of the whole library folder then adds only the other photo: the report names it,
/// counts the first one and lists the file outside the layout. No file changes. Control: for a folder outside the
/// library, the dialog does not show adopt in place, and copy is on.
#[test]
fn the_dialog_adopts_the_files_of_the_library_folder() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-adopt");
    let lib = empty_library(&home).canonicalize().unwrap();
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    for (rel, seed, date) in [
        ("2023/12/31/a.jpg", 0, "2023:12:31 12:00:00"),
        ("2024/05/01/b.jpg", 1, "2024:05:01 12:00:00"),
        ("misc/c.jpg", 2, "2024:05:02 12:00:00"),
    ] {
        let p = lib.join(rel);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, fixture_photo(seed, 90, date, None)).unwrap();
    }
    let before = library_states(&lib);
    assert_eq!(before.len(), 3);
    const ADOPT: &str =
        "Keep the files where they are and add them to the library. vernicia changes no file.";
    const COPY: &str = "Copy the files into the library. The originals stay where they are.";
    const MOVE: &str = "Move the files into the library. vernicia deletes each original after it checked the copy.";

    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, COPY, Role::RadioButton).then_some(())
        })
        .await;
        let nodes = app_tree(&a11y).await;
        assert!(!has(&nodes, ADOPT, Role::RadioButton), "control");
        let state = find(&nodes, COPY, Role::RadioButton)
            .proxy
            .get_state()
            .await
            .unwrap();
        assert!(state.contains(State::Checked) && state.contains(State::Sensitive));
        let text = find(&nodes, COPY, Role::RadioButton)
            .proxy
            .description()
            .await
            .unwrap();
        assert_eq!(text, "", "control");
        press(&a11y, "Cancel", Role::Button).await;
        wait_for(&a11y, "no dialog", |n| {
            (!has(n, COPY, Role::RadioButton)).then_some(())
        })
        .await;

        open_in_app(&home, &[&lib.join("2023")]);
        wait_for(&a11y, "adopt in place", |n| {
            has(n, ADOPT, Role::RadioButton).then_some(())
        })
        .await;
        let nodes = app_tree(&a11y).await;
        for (name, on) in [(ADOPT, true), (COPY, false), (MOVE, false)] {
            let state = find(&nodes, name, Role::RadioButton)
                .proxy
                .get_state()
                .await
                .unwrap();
            assert_eq!(state.contains(State::Checked), on, "{name}: {state:?}");
            assert_eq!(state.contains(State::Sensitive), on, "{name}: {state:?}");
        }
        let text = format!(
            "vernicia imports the photos and videos of:\n{} and each folder in it",
            lib.join("2023").display()
        );
        find(&nodes, &text, Role::Label);
        const REASON: &str =
            "These files are in the library folder already, so vernicia cannot copy or move them.";
        find(&nodes, REASON, Role::Label);
        for (name, want) in [(ADOPT, ""), (COPY, REASON), (MOVE, REASON)] {
            let b = find(&nodes, name, Role::RadioButton);
            assert_eq!(b.proxy.description().await.unwrap(), want, "{name}");
        }
        // Tab goes over the two choices that are off. Enter on Import starts the import.
        const TAB: i32 = 23;
        const RETURN: i32 = 36;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        for name in [ADOPT, "Cancel", "Import"] {
            keys.generate_keyboard_event(TAB, "", KeySynthType::Pressrelease)
                .await
                .unwrap();
            wait_for_focus(&a11y, name).await;
        }
        keys.generate_keyboard_event(RETURN, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        let summary = wait_for(&a11y, "the first report", |n| label_with(n, "Imported: ")).await;
        assert_eq!(
            summary,
            "Imported: 1. Duplicates: 0. Deleted before: 0. Skipped: 0. Failed: 0."
        );
        press(&a11y, "Close Report", Role::Button).await;
        // The press of a button acts after a delay: the next dialog must not come before it.
        wait_for(&a11y, "one cell", |n| {
            (cells(n) == ["Photo, 2023-12-31"] && !has(n, "Close Report", Role::Button))
                .then_some(())
        })
        .await;

        open_in_app(&home, &[&lib]);
        wait_for(&a11y, "adopt in place again", |n| {
            has(n, ADOPT, Role::RadioButton).then_some(())
        })
        .await;
        press(&a11y, "Import", Role::Button).await;
        // The fixture pictures look alike, so the line can name possible duplicates after the counts.
        let summary = wait_for(&a11y, "the second report", |n| {
            label_with(n, "Imported: ").filter(|s| s.contains("In the library before"))
        })
        .await;
        let counts = "Imported: 1. Duplicates: 0. Deleted before: 0. Skipped: 1. Failed: 0. In the library before: 1.";
        assert!(summary.starts_with(counts), "{summary}");
        let nodes = app_tree(&a11y).await;
        let new = lib.join("2024/05/01");
        let new = format!("b.jpg\nNew in the library.\n{}", new.display());
        find(&nodes, &new, Role::Label);
        assert!(label_with(&nodes, "c.jpg\nSkipped, ").is_some());
        assert!(label_with(&nodes, "a.jpg\n").is_none());
        press(&a11y, "Close Report", Role::Button).await;
        wait_for(&a11y, "two cells", |n| {
            (cells(n) == ["Photo, 2023-12-31", "Photo, 2024-05-01"]).then_some(())
        })
        .await;
    });
    assert_eq!(library_states(&lib), before, "the adopt changed a file");
}

/// Writes 2000 photos to `src`. Each file has its own bytes and capture second, so the import probes and copies each
/// one.
fn many_photos(src: &Path) {
    for i in 0..2000u32 {
        let date = format!(
            "2024:05:{:02} {:02}:{:02}:{:02}",
            1 + i / 1440,
            i / 60 % 24,
            i % 60,
            0
        );
        let mut img = vernicia_testkit::fixtures::scene(64, 48, i % 2);
        img.get_pixel_mut(i % 64, i / 64 % 48).0 = [(i % 251) as u8, (i / 251) as u8, 7];
        let exif = vernicia_testkit::fixtures::Exif {
            date: Some(date),
            ..Default::default()
        };
        std::fs::write(
            src.join(format!("{i:04}.jpg")),
            vernicia_testkit::fixtures::jpeg_of(&img, 90, &exif),
        )
        .unwrap();
    }
}

/// IT-IMP-013 and IT-IMP-040 (progress): the current work shows the count done and the count left of a large import,
/// and its Cancel button stops the import. The report says so and counts the files that are not done. No temp file
/// stays.
#[test]
fn a_cancel_stops_the_import() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-import-cancel");
    let lib = empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    many_photos(&src);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(&a11y, "Import", Role::Button).await;
        wait_counted(&a11y, "Importing").await;
        // The Cancel button of the current work. The import can end before the press: then no Cancel button shows, or
        // the cancel comes after the last file. The test `a_tick_with_cancel_stops_the_import` of `vm::import` stops
        // an import that cannot end first.
        let opened = try_press(&a11y, "Current Work", Role::ToggleButton).await;
        wait_for(&a11y, "the list or the report", |n| {
            let list = opened && has(n, "Cancel: Importing", Role::Button);
            (list || label_with(n, "Imported: ").is_some()).then_some(())
        })
        .await;
        let pressed = try_press(&a11y, "Cancel: Importing", Role::Button).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        let count = |what: &str| {
            summary
                .split(&format!("{what}: "))
                .nth(1)
                .map_or(0, |r| r[..r.find('.').unwrap()].parse::<usize>().unwrap())
        };
        let (imported, not_done) = (count("Imported"), count(" Not done"));
        let rest = format!(
            "Imported: {imported}. Duplicates: 0. Deleted before: 0. Skipped: 0. Failed: 0."
        );
        if summary.contains(" You cancelled ") {
            assert!(pressed, "{summary}");
            assert_eq!(imported + not_done, 2000, "{summary}");
            let not_done_text = match not_done {
                0 => String::new(),
                n => format!(" Not done: {n}."),
            };
            assert_eq!(
                summary,
                format!("{rest}{not_done_text} You cancelled the import.")
            );
        } else {
            eprintln!("the import ended before the cancel: {summary}");
            assert_eq!((summary.as_str(), imported), (rest.as_str(), 2000));
        }
        assert_eq!(library_count(&lib), imported);
    });
    assert_eq!(
        std::fs::read_dir(lib.join(".vernicia/tmp"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(std::fs::read_dir(&src).unwrap().count(), 2000);
}

/// The path and the bytes of each file in the library folder, without `.vernicia`.
fn library_bytes(d: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    for e in std::fs::read_dir(d).unwrap().flatten() {
        if e.file_name() == ".vernicia" {
            continue;
        }
        if e.file_type().unwrap().is_dir() {
            out.extend(library_bytes(&e.path()));
        } else {
            out.insert(e.path(), std::fs::read(e.path()).unwrap());
        }
    }
    out
}

/// The count of the files in the library folder, without `.vernicia`.
fn library_count(d: &Path) -> usize {
    std::fs::read_dir(d)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name() != ".vernicia")
        .map(|e| match e.file_type().unwrap().is_dir() {
            true => library_count(&e.path()),
            false => 1,
        })
        .sum()
}

/// Runs the first action of the node `name` with `role`. False when no such node shows or it refused the action.
async fn try_press(a11y: &AccessibilityConnection, name: &str, role: Role) -> bool {
    let nodes = app_tree(a11y).await;
    let Some(node) = nodes.iter().find(|n| n.name == name && n.role == role) else {
        return false;
    };
    match node.proxy.proxies().await {
        Ok(p) => match p.action().await {
            Ok(a) => a.do_action(0).await.unwrap_or(false),
            Err(_) => false,
        },
        Err(_) => false,
    }
}

/// The object paths of the app and of its first window on the session bus (`org.gtk.Actions`).
const BUS_APP: &str = "/io/github/wireless_cable/Vernicia";
const BUS_WINDOW: &str = "/io/github/wireless_cable/Vernicia/window/1";

/// Calls `method` of the object `path` of the app on the private session bus. It fails when the call fails.
fn gdbus(path: &str, method: &str, args: &[&str]) -> String {
    let out = Command::new("gdbus")
        .args([
            "call",
            "--session",
            "--dest",
            "io.github.wireless_cable.Vernicia",
        ])
        .args(["--object-path", path, "--method", method])
        .args(args)
        .output()
        .expect("cannot start gdbus");
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(
        out.status.success(),
        "{method} {args:?}: {text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    text
}

/// The quoted words of a gdbus reply: `(['a', 'b'],)` gives `a` and `b`.
fn quoted(reply: &str) -> Vec<String> {
    reply
        .split('\'')
        .skip(1)
        .step_by(2)
        .map(str::to_owned)
        .collect()
}

/// B4: another program on the session bus cannot choose move, start an import or run *Import anyway*. The import
/// dialog of a folder from the bus (`org.freedesktop.Application.Open`) shows. Then the test activates each action
/// that the app and the window export (`org.gtk.Actions`), with a parameter of its type: `'move'` for a string. The
/// dialog stays open with copy on. A click on Import then copies the file, and its source stays. `quit` is not
/// activated: it stops the app. The control: the window exports `import-paths`, so the calls reach its actions.
/// The window exports `import-paths`, and the test checks that it does not export the actions of the dialog.
#[test]
fn no_bus_action_starts_an_import_or_chooses_move() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-import-bus");
    let lib = empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    std::fs::write(
        src.join("a.jpg"),
        fixture_photo(0, 90, "2024:05:01 12:00:00", None),
    )
    .unwrap();
    let copy = "Copy the files into the library. The originals stay where they are.";
    let move_ = "Move the files into the library. vernicia deletes each original after it checked the copy.";
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        let uri = format!("['file://{}']", src.display());
        gdbus(BUS_APP, "org.freedesktop.Application.Open", &[&uri, "{}"]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, copy, Role::RadioButton).then_some(())
        })
        .await;
        let mut activated = Vec::new();
        for path in [BUS_WINDOW, BUS_APP] {
            let names = quoted(&gdbus(path, "org.gtk.Actions.List", &[]));
            if path == BUS_WINDOW {
                assert!(names.iter().any(|n| n == "import-paths"), "{names:?}");
            }
            for gone in [
                "import-mode",
                "import-start",
                "import-anyway",
                "import-close",
            ] {
                assert!(!names.iter().any(|n| n == gone), "{path} exports {gone}");
            }
            for name in names.iter().filter(|n| *n != "quit") {
                let reply = gdbus(path, "org.gtk.Actions.Describe", &[name]);
                let ty = reply
                    .split("signature '")
                    .nth(1)
                    .and_then(|r| r.split('\'').next())
                    .unwrap_or_else(|| panic!("no signature in {reply}"));
                let param = match ty {
                    "" => "[]".to_owned(),
                    "s" => "[<'move'>]".to_owned(),
                    "u" => "[<uint32 0>]".to_owned(),
                    "b" => "[<true>]".to_owned(),
                    "aay" => format!("[<[b'{}']>]", src.display()),
                    other => panic!("{name}: no parameter of the type {other} in the test"),
                };
                gdbus(path, "org.gtk.Actions.Activate", &[name, &param, "{}"]);
                activated.push(format!("{path} {name}"));
            }
        }
        eprintln!("activated: {activated:?}");
        wait_for(&a11y, "the import dialog after the actions", |n| {
            has(n, copy, Role::RadioButton).then_some(())
        })
        .await;
        let nodes = app_tree(&a11y).await;
        for (text, on) in [(copy, true), (move_, false)] {
            let state = find(&nodes, text, Role::RadioButton)
                .proxy
                .get_state()
                .await
                .unwrap();
            assert_eq!(state.contains(State::Checked), on, "{text}");
        }
        assert!(
            label_with(&nodes, "Imported: ").is_none(),
            "an import ran without a click"
        );
        press(&a11y, "Import", Role::Button).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        assert_eq!(
            summary,
            "Imported: 1. Duplicates: 0. Deleted before: 0. Skipped: 0. Failed: 0."
        );
    });
    assert!(src.join("a.jpg").is_file(), "the import moved the file");
    // `use-default-library` can open the default library before the click: the copy is in one of the two.
    let default = home.path("home").join("Pictures/vernicia");
    let in_default = if default.is_dir() {
        library_count(&default)
    } else {
        0
    };
    assert_eq!(library_count(&lib) + in_default, 1);
}

/// IT-IMP-001: a file of the command line of the first start waits until the library opens. Then the import dialog
/// shows it, and no "No library is open" message shows.
#[test]
fn a_file_of_the_first_start_waits_for_the_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-import-first-start");
    empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    let file = src.join("a.jpg");
    std::fs::write(&file, fixture_photo(0, 90, "2024:05:01 12:00:00", None)).unwrap();
    let _app = home.start_with(&[&file]);
    block_on(async {
        let a11y = connect().await;
        let copy = "Copy the files into the library. The originals stay where they are.";
        wait_for(&a11y, "the import dialog", |n| {
            has(n, copy, Role::RadioButton).then_some(())
        })
        .await;
        let nodes = app_tree(&a11y).await;
        let text = format!(
            "vernicia imports the photos and videos of:\n{}",
            file.display()
        );
        find(&nodes, &text, Role::Label);
        assert!(label_with(&nodes, "No library is open").is_none());
    });
}

/// IT-LIB-012 (UI): Home selects the first cell, and Delete moves its photo to the trash. The cell leaves the grid,
/// and the file is in the trash of the desktop. The toast has the button Undo, which brings the photo and its file back.
/// Control: before Delete, the grid has both cells and the file is at its path.
#[test]
fn delete_moves_a_photo_to_the_trash_and_undo_brings_it_back() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash");
    let lib = home.path("lib");
    let day = 19_860 * 86_400;
    use vernicia_testkit::library::{Shot, make};
    let shots = [
        Shot {
            name: "first.jpg",
            capture: day + 200,
            seed: 0,
            burst: None,
        },
        Shot {
            name: "second.jpg",
            capture: day + 100,
            seed: 1,
            burst: None,
        },
    ];
    let report = make(&lib, &home.path("src"), &home.path("state"), &shots);
    assert_eq!(report.counts().imported, 2, "{report:?}");
    // The import puts each photo in the folder of its date.
    let rel = Path::new("2024/05/17/first.jpg");
    assert!(lib.join(rel).is_file(), "control");
    let s = vernicia_core::settings::Settings {
        library_folder: Some(lib.canonicalize().unwrap()),
        ..Default::default()
    };
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    vernicia_core::settings::save(&home.settings(), &s).unwrap();

    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "two cells with a thumbnail", |n| {
            (cells(n).len() == 2).then_some(())
        })
        .await;
        const HOME: i32 = 110;
        const DELETE: i32 = 119;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        keys.generate_keyboard_event(HOME, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        wait_for(&a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        keys.generate_keyboard_event(DELETE, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        wait_for(&a11y, "one cell and the Undo button", |n| {
            (cells(n).len() == 1 && has(n, "Undo", Role::Button)).then_some(())
        })
        .await;
        assert!(!lib.join(rel).exists());
        assert_eq!(in_trash(&lib, rel), 1);
        let nodes = app_tree(&a11y).await;
        let undo = find(&nodes, "Undo", Role::Button)
            .proxy
            .proxies()
            .await
            .unwrap()
            .action()
            .await
            .unwrap();
        assert!(undo.do_action(0).await.unwrap());
        wait_for(&a11y, "two cells again", |n| {
            (cells(n).len() == 2).then_some(())
        })
        .await;
    });
    assert!(lib.join(rel).is_file());
    assert_eq!(in_trash(&lib, rel), 0);
}

/// The folder with the files of the trash of the desktop. `lib` is the library folder of a [`Home`].
fn trash_files(lib: &Path) -> PathBuf {
    lib.with_file_name("data").join("Trash/files")
}

/// 1 when the trash of the desktop has the file `rel` of `lib` and its info file with its first path.
fn in_trash(lib: &Path, rel: &Path) -> usize {
    let name = rel.file_name().unwrap().to_str().unwrap();
    let dir = trash_files(lib);
    let info = dir.with_file_name("info").join(format!("{name}.trashinfo"));
    let text = std::fs::read_to_string(info).unwrap_or_default();
    let first = format!("{}\n", rel.display());
    usize::from(dir.join(name).is_file() && text.contains(&first))
}

/// Waits for the end of the program. Gives the time that it took. Fails after `limit`.
fn wait_end(app: &mut App, limit: Duration) -> Duration {
    let start = Instant::now();
    loop {
        if let Some(status) = app.0.try_wait().unwrap() {
            assert!(status.success(), "{status}");
            return start.elapsed();
        }
        assert!(
            start.elapsed() < limit,
            "the program still runs after {limit:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Fails when the library `lib` of `home` or its thumbnail cache did not close cleanly: a `-wal` is there, or the next
/// open runs the integrity check. An open writes the mark only after a check, so the mark keeps its time with no check.
/// Control: with a removed mark, the same open writes it.
fn closed_cleanly(home: &Home, lib: &Path, how: &str) {
    use vernicia_core::db::{Db, check_mark};
    for wal in [
        lib.join(".vernicia/vernicia.db-wal"),
        home.path("cache/vernicia/thumbs.db-wal"),
    ] {
        assert!(wal.with_extension("db").is_file(), "control");
        assert!(!wal.exists(), "{how}: {} stays", wal.display());
    }
    let mark = check_mark(&home.path("state"), &lib.canonicalize().unwrap());
    let time = || std::fs::metadata(&mark).unwrap().modified().unwrap();
    let before = time();
    let db = Db::open_at(lib, &home.path("state")).unwrap();
    assert_eq!(time(), before, "{how}: the next open ran the full check");
    drop(db);
    std::fs::remove_file(&mark).unwrap();
    let db = Db::open_at(lib, &home.path("state")).unwrap();
    assert!(mark.is_file(), "control: a check writes the mark");
    drop(db);
}

/// Imports the photo `seed` into the running app, so that the session writes to the database and to the cache.
async fn import_one(a11y: &AccessibilityConnection, home: &Home, seed: u32) {
    let src = home.path(&format!("src{seed}"));
    std::fs::create_dir_all(&src).unwrap();
    let date = format!("2024:05:01 12:00:{seed:02}");
    std::fs::write(src.join("a.jpg"), fixture_photo(seed, 90, &date, None)).unwrap();
    open_in_app(home, &[&src]);
    wait_for(a11y, "the import dialog", |n| {
        has(n, "Import", Role::Button).then_some(())
    })
    .await;
    press(a11y, "Import", Role::Button).await;
    let summary = wait_for(a11y, "the report", |n| label_with(n, "Imported: ")).await;
    assert!(summary.starts_with("Imported: 1."), "{summary}");
    press(a11y, "Close Report", Role::Button).await;
    wait_for(a11y, "a cell", |n| (!cells(n).is_empty()).then_some(())).await;
}

/// Presses the close button of the main window. The closed import dialog has a button of this name too.
async fn close_button(a11y: &AccessibilityConnection) {
    let mut pressed = 0;
    for n in app_tree(a11y).await {
        if n.name != APP || n.role != Role::Frame {
            continue;
        }
        let nodes = tree(a11y.connection(), n.proxy).await;
        let button = find(&nodes, "Close", Role::Button);
        let action = button.proxy.proxies().await.unwrap().action().await;
        assert!(action.unwrap().do_action(0).await.unwrap());
        pressed += 1;
    }
    assert_eq!(pressed, 1, "the main window");
}

/// The action `quit` of the app, as the menu and the desktop call it.
fn quit_action() {
    gdbus(
        BUS_APP,
        "org.gtk.Actions.Activate",
        &["quit", "[]", "@a{sv} {}"],
    );
}

/// A session that writes to the database and to the thumbnail cache: it moves a photo to the trash. Then `quit` ends
/// the program, and the library and the cache are closed cleanly.
fn session_ends_cleanly(how: &str, quit: impl AsyncFnOnce(&AccessibilityConnection, u32)) {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-quit");
    let lib = empty_library(&home);
    let shot = vernicia_testkit::library::Shot {
        name: "a.jpg",
        capture: 19_860 * 86_400,
        seed: 0,
        burst: None,
    };
    vernicia_testkit::library::make(&lib, &home.path("src"), &home.path("state"), &[shot]);
    let mut app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "a cell", |n| (cells(n).len() == 1).then_some(())).await;
        const HOME: i32 = 110;
        const DELETE: i32 = 119;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        keys.generate_keyboard_event(HOME, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        wait_for(&a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        keys.generate_keyboard_event(DELETE, "", KeySynthType::Pressrelease)
            .await
            .unwrap();
        wait_for(&a11y, "the Undo button", |n| {
            has(n, "Undo", Role::Button).then_some(())
        })
        .await;
        quit(&a11y, app.0.id()).await;
    });
    let time = wait_end(&mut app, DEADLINE);
    eprintln!("{how}: the program ended after {time:?}");
    closed_cleanly(&home, &lib, how);
}

/// IT-LIB-005 and IT-PERF-005: the close button of the window closes the library, so the next open runs no full check.
#[test]
fn the_close_button_closes_the_library() {
    session_ends_cleanly("the close button", async |a11y, _| close_button(a11y).await);
}

/// As `the_close_button_closes_the_library`, with Ctrl+Q.
#[test]
fn ctrl_q_closes_the_library() {
    session_ends_cleanly("Ctrl+Q", async |a11y, _| {
        const CTRL_L: i32 = 37;
        const Q: i32 = 24;
        let keys = DeviceEventControllerProxy::new(a11y.connection())
            .await
            .unwrap();
        for (key, kind) in [
            (CTRL_L, KeySynthType::Press),
            (Q, KeySynthType::Pressrelease),
            (CTRL_L, KeySynthType::Release),
        ] {
            keys.generate_keyboard_event(key, "", kind).await.unwrap();
        }
    });
}

/// As `the_close_button_closes_the_library`, with the quit action of the app on the session bus.
#[test]
fn the_quit_action_closes_the_library() {
    session_ends_cleanly("the quit action", async |_, _| quit_action());
}

/// IT-LIB-005: a close that hangs keeps the program only until the limit of 20 s. The window goes at once. The next
/// open then works: it is the open after a crash.
#[test]
fn a_close_that_hangs_ends_at_the_limit() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-quit-hang");
    let lib = empty_library(&home);
    let mut app = home.start_env(&[], &[("VERNICIA_TEST_CLOSE_MS", Path::new("3600000"))]);
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        quit_action();
        let start = Instant::now();
        while shown_tree(&a11y).await.is_some() {
            assert!(
                start.elapsed() < DEADLINE,
                "the window stays during the close"
            );
        }
    });
    let time = wait_end(&mut app, Duration::from_secs(40));
    assert!(
        time > Duration::from_secs(10),
        "control: the close did not hang, {time:?}"
    );
    let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    let ok: String = db
        .reader()
        .unwrap()
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(ok, "ok");
}

/// Sends the signal `name` to the process `pid`.
fn send(name: &str, pid: u32) {
    let status = Command::new("kill")
        .args(["-s", name, &pid.to_string()])
        .status()
        .unwrap();
    assert!(status.success(), "kill -s {name}");
}

/// Sends SIGINT to the helpers of the app `pid`, then to the helpers that start after them, and so on for `rounds` sets.
fn interrupt_helpers(pid: u32, rounds: usize) {
    let mut old = Vec::new();
    for _ in 0..rounds {
        let start = Instant::now();
        let new = loop {
            let mut new = helpers_of(pid);
            new.retain(|h| !old.contains(h));
            if !new.is_empty() {
                break new;
            }
            assert!(start.elapsed() < DEADLINE, "no new helper");
        };
        let pids = new.iter().map(u32::to_string);
        // The app can end a helper at each time, so a helper that is gone is no error.
        Command::new("kill")
            .args(["-s", "INT"])
            .args(pids)
            .output()
            .unwrap();
        old.extend(new);
    }
}

/// The bits of the signals HUP, INT and TERM in the line `key` of `/proc/<pid>/status`.
fn signal_bits(pid: u32, key: &str) -> u64 {
    let text = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = text.lines().find_map(|l| l.strip_prefix(key)).unwrap();
    u64::from_str_radix(line.trim(), 16).unwrap() & (1 | 1 << 1 | 1 << 14)
}

/// The helper processes of the app `pid`.
fn helpers_of(pid: u32) -> Vec<u32> {
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
        .filter(|p| {
            let text = std::fs::read_to_string(format!("/proc/{p}/status")).unwrap_or_default();
            text.contains(&format!("\nPPid:\t{pid}\n"))
                && text.starts_with("Name:\tvernicia-helper")
        })
        .collect()
}

/// SIGTERM, SIGINT and SIGHUP each close the library as a quit does. The app handles the signals, and its helper
/// processes have no handler for them and do not block or ignore them.
#[test]
fn a_signal_closes_the_library() {
    for name in ["TERM", "INT", "HUP"] {
        session_ends_cleanly(name, async |_, pid| {
            assert_ne!(
                signal_bits(pid, "SigCgt:"),
                0,
                "control: the app handles them"
            );
            let helpers = helpers_of(pid);
            assert!(!helpers.is_empty(), "control: a helper runs");
            for h in helpers {
                for key in ["SigCgt:", "SigBlk:", "SigIgn:"] {
                    assert_eq!(signal_bits(h, key), 0, "{key} of a helper");
                }
            }
            send(name, pid);
        });
    }
}

/// A second signal during the close ends the process at once, also another signal than the first.
#[test]
fn a_second_signal_ends_the_close() {
    use std::os::unix::process::ExitStatusExt;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-quit-twice");
    empty_library(&home);
    let mut app = home.start_env(&[], &[("VERNICIA_TEST_CLOSE_MS", Path::new("3600000"))]);
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        send("TERM", app.0.id());
        let start = Instant::now();
        while shown_tree(&a11y).await.is_some() {
            assert!(start.elapsed() < DEADLINE, "the window stays");
        }
    });
    assert!(
        app.0.try_wait().unwrap().is_none(),
        "control: the close runs"
    );
    let start = Instant::now();
    send("INT", app.0.id());
    assert_eq!(app.0.wait().unwrap().signal(), Some(2));
    assert!(start.elapsed() < Duration::from_secs(5), "not at once");
}

/// After a SIGTERM the library is closed, and the next open runs no full check. After a SIGKILL, the next open is
/// correct: a `-wal` with pages is there, which makes the open run the full check (`crafted_wal_is_checked` in
/// crates/vernicia-core/tests/db.rs), and the database has both imported photos.
#[test]
fn after_a_sigterm_the_next_open_is_correct() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-quit-term");
    let lib = empty_library(&home);
    for (seed, name) in (0..).zip(["TERM", "KILL"]) {
        let mut app = home.start();
        block_on(async {
            let a11y = connect().await;
            wait_for(&a11y, "the library", |n| {
                (has(n, "No photos yet.", Role::Label) || !cells(n).is_empty()).then_some(())
            })
            .await;
            import_one(&a11y, &home, seed).await;
        });
        send(name, app.0.id());
        if name == "TERM" {
            wait_end(&mut app, DEADLINE);
            closed_cleanly(&home, &lib, "SIGTERM");
        } else {
            assert!(!app.0.wait().unwrap().success(), "control: SIGKILL");
        }
    }
    let wal = lib.join(".vernicia/vernicia.db-wal");
    assert!(
        std::fs::metadata(wal).unwrap().len() > 0,
        "control: no clean close"
    );
    let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    let r = db.reader().unwrap();
    let ok: String = r
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    let items: i64 = r
        .query_row("SELECT count(*) FROM item", [], |r| r.get(0))
        .unwrap();
    assert_eq!((ok.as_str(), items), ("ok", 2));
}

/// A second start while the library closes: it succeeds, and the window comes again with no error. The library opens
/// after the close, and the files of the second start go to it. The quit after that is clean.
#[test]
fn a_start_during_the_close_opens_the_library_again() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-quit-start");
    let lib = empty_library(&home);
    let mut app = home.start_env(&[], &[("VERNICIA_TEST_CLOSE_MS", Path::new("3000"))]);
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        // Before the quit, so the close ends at least 3 s after it.
        let closes = Instant::now();
        quit_action();
        // Without the first process, this one would be the app and would not end.
        wait_end(&mut home.start(), DEADLINE);
        assert!(app.0.try_wait().unwrap().is_none(), "another process");
        let nodes = wait_for(&a11y, "the library again", |n| {
            has(n, "No photos yet.", Role::Label)
                .then(|| n.iter().map(|n| n.name.clone()).collect::<Vec<_>>())
        })
        .await;
        assert!(
            closes.elapsed() >= Duration::from_secs(3),
            "the library opened before the close ended"
        );
        let error = "Dismiss the error message";
        assert!(!nodes.iter().any(|n| n == error), "{nodes:?}");
        import_one(&a11y, &home, 0).await;
        // Control: a path that the import ignores shows an error with this name.
        open_in_app(&home, &[Path::new("/dev/null")]);
        wait_for(&a11y, "the control error", |n| {
            has(n, error, Role::Button).then_some(())
        })
        .await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    closed_cleanly(&home, &lib, "the second quit");
}

/// IT-IMP-013: a quit during an import cancels it, and the library closes after that. Each file is imported in full or
/// not at all, with no temp file and no open job, and the sources stay.
#[test]
fn a_quit_stops_the_import_and_closes_the_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-quit-import");
    let lib = empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    many_photos(&src);
    let mut app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(&a11y, "Import", Role::Button).await;
        wait_counted(&a11y, "Importing").await;
        quit_action();
    });
    let time = wait_end(&mut app, DEADLINE);
    let files = library_count(&lib);
    eprintln!("the program ended after {time:?} with {files} files imported");
    assert_eq!(
        std::fs::read_dir(lib.join(".vernicia/tmp"))
            .unwrap()
            .count(),
        0
    );
    assert_eq!(std::fs::read_dir(&src).unwrap().count(), 2000);
    closed_cleanly(&home, &lib, "a quit in an import");
    let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    let count = |sql: &str| -> i64 {
        db.reader()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count("SELECT count(*) FROM item"), files as i64);
    // The end of an import deletes its job.
    assert_eq!(count("SELECT count(*) FROM import_job"), 0);
    assert_eq!(count("SELECT count(*) FROM import_group"), 1);
}

/// The names of the files in `dir` and below it, without `.vernicia`.
fn photo_names(dir: &Path) -> BTreeSet<String> {
    library_bytes(dir)
        .into_keys()
        .map(|p| p.file_name().unwrap().to_str().unwrap().to_owned())
        .collect()
}

/// A signal to the process group during an import, for example Ctrl+C in a terminal. The helpers get it before the app.
/// A photo whose helper ended gets no failed mark and no row, and it stays at its source.
fn signal_to_the_group(dir: &str, moves: bool) {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new(dir);
    let lib = empty_library(&home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    many_photos(&src);
    let all = photo_names(&src);
    let mut app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        if moves {
            let move_ = "Move the files into the library. vernicia deletes each original after it checked the copy.";
            let copy = "Copy the files into the library. The originals stay where they are.";
            const TAB: i32 = 23;
            const DOWN: i32 = 116;
            const SPACE: i32 = 65;
            let keys = DeviceEventControllerProxy::new(a11y.connection())
                .await
                .unwrap();
            for (key, name) in [(TAB, copy), (DOWN, move_)] {
                keys.generate_keyboard_event(key, "", KeySynthType::Pressrelease)
                    .await
                    .unwrap();
                wait_for_focus(&a11y, name).await;
            }
            keys.generate_keyboard_event(SPACE, "", KeySynthType::Pressrelease)
                .await
                .unwrap();
            let start = Instant::now();
            loop {
                let nodes = app_tree(&a11y).await;
                let state = find(&nodes, move_, Role::RadioButton).proxy.get_state();
                if state.await.unwrap().contains(State::Checked) {
                    break;
                }
                assert!(start.elapsed() < DEADLINE, "move is off");
            }
        }
        press(&a11y, "Import", Role::Button).await;
        wait_counted(&a11y, "Importing").await;
        let pid = app.0.id();
        interrupt_helpers(pid, 5);
        send("INT", pid);
    });
    wait_end(&mut app, DEADLINE);
    closed_cleanly(&home, &lib, "a signal to the group");
    let (kept, imported) = (photo_names(&src), photo_names(&lib));
    assert!(imported.len() < 2000, "control: the import did not stop");
    let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    let count = |sql: &str| -> i64 {
        db.reader()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(
        count("SELECT count(*) FROM file WHERE state = 'failed'"),
        0,
        "a good photo has the failed mark"
    );
    assert!(!lib.join("undated").exists());
    assert_eq!(count("SELECT count(*) FROM file"), imported.len() as i64);
    if moves {
        assert!(kept.len() < 2000, "control: the import moved no file");
        assert!(all.iter().all(|n| kept.contains(n) || imported.contains(n)));
    } else {
        assert_eq!(kept, all);
    }
}

#[test]
fn a_signal_to_the_group_in_a_copy_import() {
    signal_to_the_group("ui-group-copy", false);
}

#[test]
fn a_signal_to_the_group_in_a_move_import() {
    signal_to_the_group("ui-group-move", true);
}

/// IT-IMP-011: a signal to the process group during the recovery at the open, some times for the helpers and then for
/// the app. No photo gets the failed mark, and the next open finishes each one. The rows are the rows of a crash before
/// the records.
#[test]
fn a_signal_to_the_group_in_a_recovery() {
    const PHOTOS: usize = 1000;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-group-recovery");
    let lib = empty_library(&home);
    let day = lib.join("2024/05/01");
    std::fs::create_dir_all(&day).unwrap();
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    many_photos(&src);
    let mut sql = String::from(
        "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'copy', 0);",
    );
    for i in 0..PHOTOS {
        let name = format!("{i:04}.jpg");
        let bytes = std::fs::read(src.join(&name)).unwrap();
        std::fs::write(day.join(&name), &bytes).unwrap();
        let sha: String = Sha256::digest(&bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        sql += &format!(
            "INSERT INTO import_op (job_id, source_path, final_path, sha256, step, size) VALUES \
             (7, x'2f78', CAST('2024/05/01/{name}' AS BLOB), x'{sha}', 'renamed', {});",
            bytes.len()
        );
    }
    let open = || vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    open()
        .writer()
        .call(move |c| c.execute_batch(&sql))
        .recv()
        .unwrap()
        .unwrap();
    let counts = || -> [usize; 3] {
        let db = open();
        let r = db.reader().unwrap();
        [
            "SELECT count(*) FROM file WHERE state = 'ok'",
            "SELECT count(*) FROM file WHERE state = 'failed'",
            "SELECT count(*) FROM import_op",
        ]
        .map(|q| r.query_row(q, [], |r| r.get::<_, i64>(0)).unwrap() as usize)
    };
    assert_eq!(counts(), [0, 0, PHOTOS], "control");
    let mut app = home.start();
    let pid = app.0.id();
    interrupt_helpers(pid, 10);
    send("INT", pid);
    wait_end(&mut app, 2 * DEADLINE);
    let [good, failed, _] = counts();
    eprintln!("after the signals: {good} photos");
    assert_eq!(failed, 0, "a good photo has the failed mark");
    let mut app = home.start();
    block_on(async {
        let a11y = connect().await;
        // The quit stops the recovery, so this open can have each photo to probe.
        wait_within(&a11y, "the library", 4 * DEADLINE, |n| {
            (!cells(n).is_empty()).then_some(())
        })
        .await;
    });
    send("TERM", app.0.id());
    wait_end(&mut app, DEADLINE);
    assert_eq!(counts(), [PHOTOS, 0, 0]);
}

/// Stops the process of each helper of the app `pid` until `done`, so each request hangs. `first` gets a message after
/// the first one.
fn freeze_helpers(pid: u32, first: &std::sync::mpsc::Sender<()>, done: &AtomicBool) {
    let mut old = Vec::new();
    while !done.load(Ordering::Relaxed) {
        for h in helpers_of(pid) {
            if !old.contains(&h) {
                // The app can end a helper at each time, so a helper that is gone is no error.
                Command::new("kill")
                    .args(["-s", "STOP", &h.to_string()])
                    .output()
                    .unwrap();
                old.push(h);
                let _ = first.send(());
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// IT-LIB-005 and IT-ARC-011: helpers that hang do not hold a quit, in the recovery at the open and with the thumbnails
/// of the grid. The library closes cleanly, long before the limit of the close. No photo gets the failed mark.
#[test]
fn a_quit_ends_the_helpers_that_hang() {
    const PHOTOS: i64 = 8;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    for recovery in [true, false] {
        let home = Home::new("ui-quit-frozen");
        let lib = empty_library(&home);
        let shots = (0..PHOTOS).map(|i| vernicia_testkit::library::Shot {
            name: format!("{i:02}.jpg").leak(),
            capture: (19_860 + i) * 86_400,
            seed: i as u32 % 2,
            burst: None,
        });
        let shots = Vec::from_iter(shots);
        vernicia_testkit::library::make(&lib, &home.path("src"), &home.path("state"), &shots);
        let open = || vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
        // The first open makes the thumbnail cache.
        let mut app = home.start();
        block_on(async {
            let a11y = connect().await;
            wait_for(&a11y, "a cell", |n| (!cells(n).is_empty()).then_some(())).await;
        });
        send("TERM", app.0.id());
        wait_end(&mut app, DEADLINE);
        std::fs::remove_dir_all(home.path("cache/vernicia")).unwrap();
        if recovery {
            // The rows of a crash before the records.
            let sql = "INSERT INTO import_job (id, source, mode, started_ts) VALUES (7, x'2f', 'copy', 0);
                 INSERT INTO import_op (job_id, source_path, final_path, sha256, step, size)
                 SELECT 7, x'2f78', rel_path, sha256, 'renamed', size FROM file;
                 DELETE FROM item; DELETE FROM file;";
            let done = open().writer().call(|c| c.execute_batch(sql));
            done.recv().unwrap().unwrap();
        }
        let mut app = home.start();
        let (pid, done) = (app.0.id(), AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        struct End<'a>(&'a AtomicBool);
        impl Drop for End<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let time = std::thread::scope(|s| {
            // Also a panic ends the thread.
            let _end = End(&done);
            s.spawn(|| freeze_helpers(pid, &tx, &done));
            rx.recv_timeout(DEADLINE).expect("a helper");
            if !recovery {
                block_on(async {
                    let a11y = connect().await;
                    wait_for(&a11y, "a cell", |n| (!cells(n).is_empty()).then_some(())).await;
                });
            }
            send("TERM", pid);
            wait_end(&mut app, DEADLINE)
        });
        eprintln!("recovery {recovery}: the program ended after {time:?}");
        closed_cleanly(&home, &lib, "a quit with helpers that hang");
        let db = open();
        let count = |q: &str| -> i64 {
            let r = db.reader().unwrap();
            r.query_row(q, [], |r| r.get(0)).unwrap()
        };
        assert_eq!(count("SELECT count(*) FROM file WHERE state = 'failed'"), 0);
        let left = count("SELECT count(*) FROM import_op");
        assert!(!recovery || left > 0, "control: the recovery ended");
        assert_eq!(left + count("SELECT count(*) FROM file"), PHOTOS);
    }
}

/// IT-IMP-013 and IT-IMP-050: a quit during an adopt in place cancels it, and the library closes after that. No file
/// changes. The database has only a part of the photos, with no open job.
#[test]
fn a_quit_stops_an_adopt_and_closes_the_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-quit-adopt");
    let lib = empty_library(&home).canonicalize().unwrap();
    let day = lib.join("2024/05/01");
    std::fs::create_dir_all(&day).unwrap();
    many_photos(&day);
    let before = library_states(&lib);
    assert_eq!(before.len(), 2000);
    let mut app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&day]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(&a11y, "Import", Role::Button).await;
        wait_counted(&a11y, "Adding to the library").await;
        quit_action();
    });
    let time = wait_end(&mut app, DEADLINE);
    closed_cleanly(&home, &lib, "a quit in an adopt");
    assert!(library_states(&lib) == before, "a file changed");
    let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    let count = |sql: &str| -> i64 {
        db.reader()
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    };
    let items = count("SELECT count(*) FROM item");
    eprintln!("the program ended after {time:?} with {items} files adopted");
    assert!(items < 2000, "the adopt did not stop");
    assert_eq!(items, count("SELECT count(*) FROM file"));
    assert_eq!(
        count("SELECT count(*) FROM import_job WHERE ended_ts IS NULL"),
        0
    );
}

/// Saves `library_folder = lib` in the settings of `home`.
fn save_library(home: &Home, lib: &Path) {
    let s = vernicia_core::settings::Settings {
        library_folder: Some(lib.to_owned()),
        ..Default::default()
    };
    std::fs::create_dir_all(home.settings().parent().unwrap()).unwrap();
    vernicia_core::settings::save(&home.settings(), &s).unwrap();
}

/// IT-SET-003 and IT-LIB-007: the settings have a bad value and a library folder that does not exist. The window shows
/// the message of the bad value with its action. The button with the name "Dismiss the error message" (UI-004) shows
/// the next message: the library folder is not available. The page offers the choice of a folder, and no file appears
/// at the path. Control: the button dismisses the last message too.
#[test]
fn a_bad_setting_and_a_missing_library_show_messages() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let home = Home::new("ui-messages");
    let disk = home.path("disk");
    let lib = disk.join("photos");
    save_library(&home, &lib);
    let mut text = std::fs::read_to_string(home.settings()).unwrap();
    let good = "cache_limit_mib = ";
    let at = text.find(good).expect("the setting is in the file") + good.len();
    let end = at + text[at..].find('\n').unwrap();
    text.replace_range(at..end, "\"many\"");
    std::fs::write(home.settings(), text).unwrap();
    const DISMISS: &str = "Dismiss the error message";
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the message of the bad value", |n| {
            (label_with(n, "the setting cache_limit_mib has a bad value").is_some()
                && label_with(n, "Correct the settings file").is_some())
            .then_some(())
        })
        .await;
        press(&a11y, DISMISS, Role::Button).await;
        let want = format!("The library folder {} is not available.", lib.display());
        wait_for(&a11y, "the message of the missing folder", |n| {
            (has(n, &want, Role::Label)
                && label_with(n, "Connect the drive that holds it").is_some()
                && has(n, LIBRARY_TEXT, Role::Label))
            .then_some(())
        })
        .await;
        press(&a11y, DISMISS, Role::Button).await;
        wait_for(&a11y, "no message", |n| {
            (!has(n, DISMISS, Role::Button)).then_some(())
        })
        .await;
    });
    assert!(!disk.exists(), "a folder at the path of the library");
}

/// The X key codes of the Xvfb default keymap that the tests send.
mod key {
    pub const ESCAPE: i32 = 9;
    pub const TAB: i32 = 23;
    pub const RETURN: i32 = 36;
    pub const CONTROL_L: i32 = 37;
    pub const SHIFT_L: i32 = 50;
    pub const COMMA: i32 = 59;
    pub const ALT_L: i32 = 64;
    pub const SPACE: i32 = 65;
    pub const ZERO: i32 = 19;
    pub const MINUS: i32 = 20;
    /// The key of `=` and `+`: with Ctrl, both make the pictures larger.
    pub const PLUS: i32 = 21;
    pub const F9: i32 = 75;
    pub const F10: i32 = 76;
    pub const HOME: i32 = 110;
    pub const PAGE_UP: i32 = 112;
    pub const LEFT: i32 = 113;
    pub const RIGHT: i32 = 114;
    pub const END: i32 = 115;
    pub const DOWN: i32 = 116;
    pub const PAGE_DOWN: i32 = 117;
    pub const DELETE: i32 = 119;
    pub const MENU: i32 = 135;
}

/// Key events through the AT-SPI device event controller.
struct Keys<'c>(DeviceEventControllerProxy<'c>);

impl<'c> Keys<'c> {
    async fn new(a11y: &'c AccessibilityConnection) -> Self {
        let proxy = DeviceEventControllerProxy::new(a11y.connection()).await;
        Self(proxy.unwrap())
    }

    async fn send(&self, code: i32, text: &str, kind: KeySynthType) {
        let sent = self.0.generate_keyboard_event(code, text, kind).await;
        sent.unwrap();
    }

    async fn press(&self, code: i32) {
        self.send(code, "", KeySynthType::Pressrelease).await;
    }

    async fn text(&self, text: &str) {
        self.send(0, text, KeySynthType::String).await;
    }

    /// Presses Tab until the widget `name` has the focus.
    async fn tab_to(&self, a11y: &AccessibilityConnection, name: &str, role: Role) {
        let mut seen = Vec::new();
        while seen.len() < 40 {
            let focused = focused(a11y).await;
            if focused.iter().any(|(n, r)| n == name && *r == role) {
                return;
            }
            self.press(key::TAB).await;
            // The focus changes after the key event: the next look must see its result.
            let end = Instant::now() + DEADLINE;
            while self::focused(a11y).await == focused {
                assert!(Instant::now() < end, "Tab does not leave {focused:?}");
                std::thread::sleep(Duration::from_millis(20));
            }
            seen.push(focused);
        }
        panic!("Tab does not reach {name}: {seen:?}");
    }
}

/// The name and the role of each widget with the keyboard focus.
async fn focused(a11y: &AccessibilityConnection) -> Vec<(String, Role)> {
    let mut out = Vec::new();
    for n in app_tree(a11y).await {
        let state = n.proxy.get_state().await;
        if state.is_ok_and(|s| s.contains(State::Focused)) {
            out.push((n.name, n.role));
        }
    }
    out
}

/// Waits until the window `name` is the active one: it gets the key events.
async fn wait_for_window(a11y: &AccessibilityConnection, name: &str) {
    let end = Instant::now() + DEADLINE;
    loop {
        for n in app_tree(a11y).await.iter().filter(|n| n.name == name) {
            let state = n.proxy.get_state().await;
            if state.is_ok_and(|s| s.contains(State::Active)) {
                return;
            }
        }
        assert!(Instant::now() < end, "the window {name} is not active");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Gives the key events back to the main window after a dialog, as a window manager does. Xvfb has none, so a second
/// start of the program presents the window.
async fn present(home: &Home, a11y: &AccessibilityConnection) {
    open_in_app(home, &[]);
    wait_for_window(a11y, APP).await;
}

/// Waits until a widget with `role` has the keyboard focus.
async fn wait_for_focused(a11y: &AccessibilityConnection, role: Role) {
    let end = Instant::now() + DEADLINE;
    loop {
        let now = focused(a11y).await;
        if now.iter().any(|(_, r)| *r == role) {
            return;
        }
        assert!(Instant::now() < end, "no {role:?} has the focus: {now:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// IT-VIEW-002 and IT-LIB-012 (many): Home, then Shift with the right arrow selects 10 of 12 photos. Delete moves these
/// 10 to the trash, each with its bytes, and the other two stay. Undo brings each file back to its path. Control:
/// before Delete, the trash is empty and the label counts 10 items.
#[test]
fn ten_items_selected_with_shift_go_to_the_trash() {
    use vernicia_testkit::library::{Shot, make};
    const NAMES: [&str; 12] = [
        "00.jpg", "01.jpg", "02.jpg", "03.jpg", "04.jpg", "05.jpg", "06.jpg", "07.jpg", "08.jpg",
        "09.jpg", "10.jpg", "11.jpg",
    ];
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-select-ten");
    let lib = home.path("lib");
    // The grid shows the newest photo first: the order of `NAMES`.
    let shots: Vec<Shot> = (0..)
        .zip(NAMES)
        .map(|(i, name)| Shot {
            name,
            capture: 19_860 * 86_400 + 3600 - i,
            seed: 0,
            burst: None,
        })
        .collect();
    let report = make(&lib, &home.path("src"), &home.path("state"), &shots);
    assert_eq!(report.counts().imported, 12, "{report:?}");
    save_library(&home, &lib.canonicalize().unwrap());
    let day = lib.join("2024/05/17");
    let before = library_bytes(&lib);
    assert_eq!(before.len(), 12);
    let in_the_trash = || -> Vec<Vec<u8>> {
        let mut found: Vec<_> = library_bytes(&trash_files(&lib)).into_iter().collect();
        found.sort_by_key(|(p, _)| p.file_name().map(ToOwned::to_owned));
        found.into_iter().map(|(_, b)| b).collect()
    };
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "12 cells with a thumbnail", |n| {
            (cells(n).len() == 12).then_some(())
        })
        .await;
        let keys = Keys::new(&a11y).await;
        keys.press(key::HOME).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        for _ in 0..9 {
            keys.press(key::RIGHT).await;
        }
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        wait_for(&a11y, "10 selected cells", |n| {
            has(n, "10 items selected", Role::Label).then_some(())
        })
        .await;
        assert!(!trash_files(&lib).exists() || in_the_trash().is_empty());
        keys.press(key::DELETE).await;
        wait_for(&a11y, "two cells and the Undo button", |n| {
            (cells(n).len() == 2 && has(n, "Undo", Role::Button)).then_some(())
        })
        .await;
        let want: Vec<_> = NAMES[..10]
            .iter()
            .map(|n| before[&day.join(n)].clone())
            .collect();
        assert!(in_the_trash() == want, "the trash has other files");
        let left = library_bytes(&lib);
        assert!(
            left.keys().eq([&day.join("10.jpg"), &day.join("11.jpg")]),
            "{:?}",
            left.keys()
        );
        press(&a11y, "Undo", Role::Button).await;
        wait_for(&a11y, "12 cells again", |n| {
            (cells(n).len() == 12).then_some(())
        })
        .await;
    });
    assert!(library_bytes(&lib) == before, "a file changed or is gone");
}

/// LIB-012: a second Delete or a key repeat never moves a photo that the user did not choose. Each case ends with the last
/// photo in the trash too, so the second Delete had its time. A case gives the photos in the trash.
#[test]
fn a_second_delete_takes_only_chosen_photos() {
    let cases: [(&str, &[&str]); 16] = [
        // Shift goes from the photo that the viewer showed last, and after a trash from the photo with the focus.
        ("next, next, close, Shift+Right", &["02.jpg", "03.jpg"]),
        ("trash, Shift+Right", &["00.jpg", "02.jpg"]),
        // The viewer closes on another photo than the one of its open: only this photo is selected then.
        ("next, close", &["01.jpg"]),
        ("next, close at once", &["01.jpg"]),
        ("next, close with the mouse", &["01.jpg"]),
        ("next, close with the button", &["01.jpg"]),
        ("3 selected, next, close", &["03.jpg"]),
        // On the same photo, the selection stays.
        ("3 selected, close", &["00.jpg", "01.jpg", "02.jpg"]),
        ("grid", &["00.jpg"]),
        ("key repeat", &["00.jpg"]),
        ("viewer", &["01.jpg"]),
        ("viewer, 3 selected", &["03.jpg"]),
        ("undo", &[]),
        // The selection stays at an import, and the label shows it.
        ("import", &["00.jpg"]),
        ("viewer, import", &[]),
        ("one photo cannot move, undo", &[]),
    ];
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let got = cases.map(|(case, _)| (case, second_delete(case)));
    let got = got.each_ref().map(|(c, g)| (*c, g.as_slice()));
    let want = cases.map(|(c, w)| (c, w.iter().map(|w| w.to_string()).collect::<Vec<_>>()));
    let want = want.each_ref().map(|(c, w)| (*c, w.as_slice()));
    assert_eq!(got, want);
}

/// Runs one case of [`a_second_delete_takes_only_chosen_photos`].
fn second_delete(case: &str) -> Vec<String> {
    use vernicia_testkit::library::{Shot, make};
    let home = Home::new("ui-second-delete");
    let lib = home.path("lib");
    let names = ["00.jpg", "01.jpg", "02.jpg", "03.jpg", "04.jpg"];
    // One day for each photo, the newest first.
    let shots: Vec<Shot> = (0..)
        .zip(names)
        .map(|(i, name)| Shot {
            name,
            capture: (19_860 - i) * 86_400,
            seed: i as u32,
            burst: None,
        })
        .collect();
    make(&lib, &home.path("src"), &home.path("state"), &shots);
    save_library(&home, &lib.canonicalize().unwrap());
    let locked = lib.join("2024/05/16");
    let mut lock = None;
    assert!(locked.join("01.jpg").is_file());
    let trashed = || trashed(&lib);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = Keys::new(a11y).await;
        let count = async |n: usize| {
            let what = format!("{case}: {n} cells");
            wait_for(a11y, &what, |nodes| (cells(nodes).len() == n).then_some(())).await
        };
        let selected = async |text: &str| {
            wait_for(a11y, &format!("{case}: {text}"), |n| {
                has(n, text, Role::Label).then_some(())
            })
            .await
        };
        // Opens the photo with the focus and goes to the next one, `name`.
        let view_next = async |name: &str| {
            keys.press(36).await;
            wait_for(a11y, "the viewer", |n| {
                let open = |n: &Node<'_>| n.role == Role::Image && n.name.contains(".jpg");
                n.iter().any(open).then_some(())
            })
            .await;
            keys.press(key::RIGHT).await;
            wait_for(a11y, name, |n| {
                let shows = |n: &Node<'_>| n.role == Role::Image && n.name.contains(name);
                n.iter().any(shows).then_some(())
            })
            .await;
        };
        count(5).await;
        keys.press(key::HOME).await;
        selected("1 item selected").await;
        let more = match case {
            "viewer, 3 selected" | "3 selected, next, close" | "3 selected, close" => 2,
            "one photo cannot move, undo" => 1,
            _ => 0,
        };
        if more > 0 {
            keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
            for _ in 0..more {
                keys.press(key::RIGHT).await;
            }
            keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
            selected(&format!("{} items selected", more + 1)).await;
        }
        let mut left = 4;
        let shift_right = async || {
            keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
            keys.press(key::RIGHT).await;
            keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        };
        match case {
            "next, next, close, Shift+Right" => {
                view_next("01.jpg").await;
                keys.press(key::RIGHT).await;
                keys.press(key::ESCAPE).await;
                count(5).await;
                shift_right().await;
                wait_for(a11y, "a wider selection", |n| {
                    (!has(n, "1 item selected", Role::Label)).then_some(())
                })
                .await;
            }
            "trash, Shift+Right" => {
                keys.send(key::CONTROL_L, "", KeySynthType::Press).await;
                keys.press(key::RIGHT).await;
                keys.press(key::RIGHT).await;
                keys.send(key::CONTROL_L, "", KeySynthType::Release).await;
                keys.press(key::DELETE).await;
                count(4).await;
                shift_right().await;
                selected("1 item selected").await;
            }
            "next, close at once" => {
                // The keys come faster than the transitions.
                for code in [key::RETURN, key::RIGHT, key::ESCAPE] {
                    keys.press(code).await;
                }
            }
            "next, close" | "3 selected, next, close" => {
                let shown = ["01.jpg", "03.jpg"][usize::from(more > 0)];
                view_next(shown).await;
                keys.press(key::ESCAPE).await;
                count(5).await;
                selected("1 item selected").await;
            }
            "next, close with the mouse" | "next, close with the button" => {
                view_next("01.jpg").await;
                if case.ends_with("mouse") {
                    click(a11y, "Back to the Grid", Role::Button).await;
                } else {
                    press(a11y, "Back to the Grid", Role::Button).await;
                }
                count(5).await;
            }
            "3 selected, close" => {
                keys.press(key::RETURN).await;
                wait_for(a11y, "the viewer", |n| {
                    let open = |n: &Node<'_>| n.role == Role::Image && n.name.contains("02.jpg");
                    n.iter().any(open).then_some(())
                })
                .await;
                keys.press(key::ESCAPE).await;
                count(5).await;
                selected("3 items selected").await;
            }
            "grid" => {
                keys.press(key::DELETE).await;
                count(4).await;
            }
            "key repeat" => {
                keys.press(key::DELETE).await;
                keys.press(key::DELETE).await;
                // End counts only after the new order.
                count(4).await;
            }
            "viewer" => {
                view_next("01.jpg").await;
                keys.press(key::DELETE).await;
                count(4).await;
            }
            "viewer, 3 selected" => {
                view_next("03.jpg").await;
                keys.press(key::DELETE).await;
                count(4).await;
            }
            "undo" => {
                keys.press(key::DELETE).await;
                count(4).await;
                press(a11y, "Undo", Role::Button).await;
                count(5).await;
                left = 5;
            }
            "import" | "viewer, import" => {
                if case == "viewer, import" {
                    view_next("01.jpg").await;
                }
                import_one(a11y, &home, 9).await;
                count(6).await;
                present(&home, a11y).await;
                left = 6;
            }
            "one photo cannot move, undo" => {
                lock = Some(Locked::new(&locked));
                keys.press(key::DELETE).await;
                count(4).await;
            }
            _ => unreachable!(),
        }
        // The second Delete, and then the last photo as the end of the case.
        keys.press(key::DELETE).await;
        if case == "import" {
            count(5).await;
        }
        if case.contains("close") || case.contains("Shift") {
            let gone = match case {
                "3 selected, close" => 3,
                "next, next, close, Shift+Right" | "trash, Shift+Right" => 2,
                _ => 1,
            };
            count(5 - gone).await;
        }
        keys.press(key::END).await;
        selected("1 item selected").await;
        let last = if left == 6 { "a.jpg" } else { "04.jpg" };
        if case == "one photo cannot move, undo" {
            // The second Delete tried no photo again, so Undo still has the photo that moved.
            press(a11y, "Undo", Role::Button).await;
            count(5).await;
        }
        let end = Instant::now() + DEADLINE;
        while !trashed().iter().any(|n| n == last) {
            assert!(Instant::now() < end, "{case}: {:?}", trashed());
            keys.press(key::DELETE).await;
            std::thread::sleep(Duration::from_millis(200));
        }
        drop(lock);
        let mut names = trashed();
        names.retain(|n| n != last);
        names
    })
}

/// Three photos of three days, `00.jpg` first in the grid, in a library that the next start opens.
fn three_photos(home: &Home) -> PathBuf {
    photos_of(home, [19_860, 19_859, 19_858])
}

fn photos_of(home: &Home, days: [i64; 3]) -> PathBuf {
    use vernicia_testkit::library::{Shot, make};
    let lib = home.path("lib");
    let shot = |i: u32, name| Shot {
        name,
        capture: days[i as usize] * 86_400,
        seed: i,
        burst: None,
    };
    let shots = [shot(0, "00.jpg"), shot(1, "01.jpg"), shot(2, "02.jpg")];
    make(&lib, &home.path("src"), &home.path("state"), &shots);
    save_library(home, &lib.canonicalize().unwrap());
    lib
}

/// IT-VIEW-016: each picture of a fixture library tells its indicators, and a changed file shows its new picture. The viewer and
/// a selection of half a second take the dots, a selection of more pictures does not. *Mark as Seen* does. The state is the
/// same after a restart. With *Indicators* off, no picture tells one.
#[test]
fn the_indicators_show_and_go() {
    use vernicia_core::{db::Db, grid};
    use vernicia_testkit::library::{Shot, make};
    const MARK: &str = "Mark as Seen";
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-indicators");
    let lib = home.path("lib");
    let names: [&[&str]; 13] = [
        &["new1.jpg"],
        &["new2.jpg"],
        &["new3.jpg"],
        &["one.jpg"],
        &["more1.jpg"],
        &["more2.jpg"],
        &["more3.jpg"],
        &["changed.jpg"],
        &["both.jpg"],
        &["b1.jpg", "b2.jpg", "b3.jpg", "b4.jpg"],
        &["v.jpg", "v_modified.jpg", "v_modified_modified.jpg"],
        &["p.jpg", "p.dng"],
        &["control.jpg"],
    ];
    let mut shots = Vec::new();
    for (i, files) in names.iter().enumerate() {
        for (j, name) in files.iter().enumerate() {
            let burst = (i == 9).then_some("FIX-1");
            shots.push(Shot {
                name,
                capture: (19_860 - i as i64) * 86_400 + if i == 9 { j as i64 } else { 0 },
                seed: (shots.len() % 2) as u32,
                burst,
            });
        }
    }
    make(&lib, &home.path("src"), &home.path("state"), &shots);
    let lib = lib.canonicalize().unwrap();
    save_library(&home, &lib);
    let mut s = vernicia_core::settings::load(&home.settings()).settings;
    s.grid_view = vernicia_core::settings::GridView::Continuous;
    vernicia_core::settings::save(&home.settings(), &s).unwrap();
    let db = Db::open_at(&lib, &home.path("state")).unwrap();
    let all = grid::entries(&db.reader().unwrap()).unwrap();
    assert_eq!(all.len(), names.len());
    let looks = [7, 9, 10, 11, 12].map(|i| (all[i].id, None));
    let seen = db.writer().call(move |c| grid::look(c, &looks));
    seen.recv().unwrap().unwrap();
    drop(db);
    let files = library_bytes(&lib);
    let file = |name: &str| files.keys().find(|p| p.ends_with(name)).unwrap();
    let new = fixture_photo(5, 90, "2020:01:01 12:00:00", None);
    std::fs::write(lib.join(file("changed.jpg")), &new).unwrap();
    let new = fixture_photo(6, 90, "2020:01:01 12:00:00", None);
    std::fs::write(lib.join(file("both.jpg")), &new).unwrap();

    // The end of each label in the order of `names`.
    let red = ", the file changed";
    let mut want = [UNSEEN; 13].map(str::to_owned);
    want[7] = red.into();
    want[8] = format!("{red}{UNSEEN}");
    want[9] = ", burst of 4 frames".into();
    want[10] = ", stack of 3 versions".into();
    want[11] = ", with a RAW file".into();
    want[12] = String::new();
    let shows = async |a11y: &AccessibilityConnection, what: &str, want: &[String; 13]| {
        let label = |(i, w): (usize, &String)| format!("Photo, 2024-05-{:02}{w}", 17 - i);
        let mut want: Vec<_> = want.iter().enumerate().map(label).collect();
        want.sort();
        wait_for(a11y, what, |n| (full_cells(n) == want).then_some(())).await;
    };
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        shows(a11y, "the indicators", &want).await;
        keys.press(key::HOME).await;
        keys.press(key::RETURN).await;
        for name in ["new1.jpg", "new2.jpg", "new3.jpg"] {
            wait_for(a11y, name, |n| {
                let mut all = n.iter();
                all.any(|n| n.role == Role::Image && n.name.contains(name))
                    .then_some(())
            })
            .await;
            if name != "new3.jpg" {
                keys.press(key::RIGHT).await;
            }
        }
        keys.press(key::ESCAPE).await;
        want[..3].fill(String::new());
        shows(a11y, "three looks in the viewer", &want).await;
        keys.press(key::RIGHT).await;
        want[3].clear();
        shows(a11y, "the only selected picture", &want).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        for _ in 0..3 {
            keys.press(key::RIGHT).await;
        }
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        wait_for(a11y, "four selected cells", |n| {
            has(n, "4 items selected", Role::Label).then_some(())
        })
        .await;
        std::thread::sleep(Duration::from_millis(1500));
        shows(a11y, "no look at more pictures", &want).await;
        keys.press(key::MENU).await;
        let items = photo_menu(a11y).await;
        assert!(items.iter().any(|i| i == MARK), "{items:?}");
        press(a11y, MARK, Role::MenuItem).await;
        want[4..7].fill(String::new());
        shows(a11y, "the pictures of the command", &want).await;
        keys.press(key::MENU).await;
        let items = photo_menu(a11y).await;
        assert!(items.iter().all(|i| i != MARK), "{items:?}");
        keys.press(key::ESCAPE).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);

    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        shows(a11y, "the same after a restart", &want).await;
        // The changed file shows in the viewer: the new file has 320 x 240 pixels, the old one had 640 x 480.
        click(a11y, "Photo, 2024-05-10", Role::Image).await;
        keys.press(key::RETURN).await;
        wait_for(a11y, "the new picture", |n| {
            let text = |s: &str| n.iter().any(|n| n.name.contains(s));
            (text("changed.jpg, full image") && text("320 × 240")).then_some(())
        })
        .await;
        keys.press(key::ESCAPE).await;
        want[7].clear();
        shows(a11y, "a look at the changed file", &want).await;
        press(a11y, "View", Role::ToggleButton).await;
        let open = ["Continuous", "Month Bands", "Slide", "Normal", "On"];
        wait_chosen(a11y, &open).await;
        choose(a11y, keys, CHOICES[4], "Off").await;
        let none = [const { String::new() }; 13];
        shows(a11y, "no indicator", &none).await;
        choose(a11y, keys, CHOICES[4], "On").await;
        shows(a11y, "the indicators again", &want).await;
    });
}

/// IT-VIEW-016, IT-VIEW-014: another program changes a RAW photo, a HEIC photo and a large photo, first during a look in the
/// viewer, and then while vernicia does not run. The viewer shows the new files. Each one gets a new thumbnail and a new stored
/// preview, and the old ones leave the cache.
#[test]
fn a_changed_photo_gets_new_pictures_in_the_cache() {
    use sha2::{Digest, Sha256};
    use std::collections::BTreeSet;
    use vernicia_testkit::fixtures::{Exif, heif, jpeg_of, scene};
    use vernicia_testkit::raw::{Data, Dng};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-new-previews");
    let lib = empty_library(&home).canonicalize().unwrap();
    let id = {
        let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
        db.library_id().unwrap()
    };
    let space = vernicia_core::thumbs::namespace(&lib, &id);
    const NAMES: [&str; 3] = ["raw.dng", "phone.heic", "large.jpg"];
    let raw = |seed: u32| {
        let img = scene(320 + 80 * seed, 240 + 60 * seed, seed);
        let dng = Dng {
            img: &img,
            data: Data::Linear,
            preview: None,
            orientation: 1,
            date: Some("2024:05:03 12:00:00"),
            tags: vec![],
        };
        dng.build().0
    };
    let large = |seed: u32| {
        let exif = Exif {
            date: Some("2024:05:01 12:00:00".into()),
            ..Exif::default()
        };
        jpeg_of(&scene(4200, 4010, seed), 50, &exif)
    };
    let one = [raw(0), heif("grid.heic"), large(0)];
    let two = [raw(1), heif("photo.avif"), large(1)];
    let key = |bytes: &Vec<u8>| {
        let sha: [u8; 32] = Sha256::digest(bytes).into();
        vernicia_core::thumbs::library_key(&space, &sha)
    };
    // The cache has the pictures of `now` and none of `old`.
    let cached = |what: &str, now: &[Vec<u8>], old: &[Vec<u8>]| {
        let hex = |k: [u8; 32]| k.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let want: BTreeSet<_> = now.iter().map(|b| hex(key(b)) + ".jpg").collect();
        let cache = home.path("cache/vernicia");
        let sub = |d: PathBuf| std::fs::read_dir(d).into_iter().flatten().flatten();
        // The scan, the thumbnails and the previews of three photos take 17 s in a debug build on a quiet computer.
        let end = Instant::now() + 4 * DEADLINE;
        loop {
            let files = sub(cache.join("previews"))
                .flat_map(|d| sub(d.path()))
                .flat_map(|d| sub(d.path()))
                .filter(|f| f.metadata().is_ok_and(|m| m.len() > 0));
            let files: BTreeSet<_> = files
                .map(|f| f.file_name().into_string().unwrap())
                .collect();
            let mut db = std::fs::read(cache.join("thumbs.db")).unwrap_or_default();
            db.extend(std::fs::read(cache.join("thumbs.db-wal")).unwrap_or_default());
            let has = |b: &Vec<u8>| {
                let key = key(b);
                db.windows(32).any(|w| w == key)
            };
            let thumbs = (now.iter().all(has), old.iter().any(has));
            if files == want && thumbs == (true, false) {
                break;
            }
            assert!(
                Instant::now() < end,
                "{what}: {files:?}, want {want:?}; thumbnails new, old: {thumbs:?}"
            );
            std::thread::sleep(Duration::from_millis(200));
        }
    };
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    for (name, b) in NAMES.iter().zip(&one) {
        std::fs::write(src.join(name), b).unwrap();
    }
    let look = async |a11y: &AccessibilityConnection, keys: &Keys<'_>, size: &str| {
        keys.press(key::HOME).await;
        keys.press(key::RETURN).await;
        let mut left = NAMES.to_vec();
        while !left.is_empty() {
            let name = wait_for(a11y, "a full image", |n| {
                let mut left = left.iter();
                left.find(|f| has(n, &format!("Photo, {f}, full image"), Role::Image))
                    .copied()
            })
            .await;
            if name == NAMES[0] {
                wait_for(a11y, size, |n| {
                    n.iter().any(|n| n.name.contains(size)).then_some(())
                })
                .await;
            }
            left.retain(|n| *n != name);
            keys.press(key::RIGHT).await;
        }
        keys.press(key::ESCAPE).await;
    };
    let write = |all: &[Vec<u8>]| {
        let files = library_bytes(&lib);
        for (name, b) in NAMES.iter().zip(all) {
            let rel = files.keys().find(|p| p.ends_with(name)).unwrap();
            std::fs::write(lib.join(rel), b).unwrap();
        }
    };
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_for(a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(a11y, "Import", Role::Button).await;
        wait_for(a11y, "the report", |n| label_with(n, "Imported: 3. ")).await;
        press(a11y, "Close Report", Role::Button).await;
        wait_for(a11y, "three cells", |n| {
            (cells(n).len() == 3 && !has(n, "Close Report", Role::Button)).then_some(())
        })
        .await;
        cached("after the import", &one, &two);
        look(a11y, keys, "320 × 240").await;
        write(&two);
        look(a11y, keys, "400 × 300").await;
        cached("after a look at the changed files", &two, &one);
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    write(&one);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_for(a11y, "three cells", |n| (cells(n).len() == 3).then_some(())).await;
        cached("after the scan", &one, &two);
        look(a11y, keys, "320 × 240").await;
    });
}

/// A folder that refuses each change until the drop, also when the test fails: the next run removes the folder.
struct Locked(PathBuf);

impl Locked {
    fn new(dir: &Path) -> Self {
        let lock = Self(dir.into());
        lock.set(0o555);
        lock
    }

    fn set(&self, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&self.0, PermissionsExt::from_mode(mode)).unwrap();
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        self.set(0o755);
    }
}

/// The names of the photos in the trash of the desktop.
fn trashed(lib: &Path) -> Vec<String> {
    let dir = trash_files(lib);
    if !dir.exists() {
        return Vec::new();
    }
    let files = library_bytes(&dir);
    let name = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().into_owned();
    let mut names: Vec<String> = files.keys().map(name).collect();
    names.sort();
    names
}

/// LIB-012: Delete works only on the photos that the window shows. In each case, the first photo is selected, and the
/// session ends after the key: the close waits for the trash. The cases that go back are the control.
#[test]
fn delete_works_only_on_what_the_window_shows() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let cases: [(&str, &[&str]); 17] = [
        ("preferences", &[]),
        ("preferences, back", &["00.jpg"]),
        ("viewer, preferences", &[]),
        // The next photo does not come behind the dialog.
        ("viewer, preferences, back", &["00.jpg"]),
        // The button Undo and its action restore no photo behind the dialog.
        ("trash, preferences", &["00.jpg"]),
        // The keys belong to the settings of the view while they have the focus.
        ("view", &[]),
        ("viewer, view", &[]),
        // The settings of the view close with the focus in them: the keys go back to the photos.
        ("view, back", &["00.jpg"]),
        ("viewer, view, back", &["00.jpg"]),
        ("view, map, back", &["00.jpg"]),
        ("map", &[]),
        ("map, back", &["00.jpg"]),
        ("viewer, map", &[]),
        // The key Right on the map page does not go to the next photo of the viewer.
        ("viewer, map, back", &["00.jpg"]),
        ("lost", &[]),
        ("import", &[]),
        ("import, back", &["00.jpg"]),
    ];
    let got = cases.map(|(case, _)| (case, delete_at(case)));
    assert_eq!(
        got,
        cases.map(|(c, w)| (c, w.iter().map(|w| w.to_string()).collect()))
    );
}

/// Runs one case of [`delete_works_only_on_what_the_window_shows`]. Gives the photos in the trash.
fn delete_at(case: &str) -> Vec<String> {
    let home = Home::new("ui-delete-at");
    let lib = three_photos(&home);
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = Keys::new(a11y).await;
        let alt = async |code| {
            keys.send(key::ALT_L, "", KeySynthType::Press).await;
            keys.press(code).await;
            keys.send(key::ALT_L, "", KeySynthType::Release).await;
        };
        wait_for(a11y, "3 cells", |n| (cells(n).len() == 3).then_some(())).await;
        keys.press(key::HOME).await;
        wait_for(a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        let shows = |n: &[Node<'_>], name: &str| {
            n.iter()
                .any(|n| n.role == Role::Image && n.name.contains(name))
        };
        if case.starts_with("viewer") {
            keys.press(key::RETURN).await;
            wait_for(a11y, "the viewer", |n| shows(n, "00.jpg").then_some(())).await;
        }
        if case.contains("trash") {
            keys.press(key::DELETE).await;
            wait_for(a11y, "two cells", |n| {
                (cells(n).len() == 2 && has(n, "Undo", Role::Button)).then_some(())
            })
            .await;
        }
        if case.contains("preferences") {
            open_preferences(a11y, &keys).await;
            keys.press(key::RIGHT).await;
            for action in ["trash", "undo-trash", "viewer-next", "viewer-close"] {
                let args = [action, "[]", "@a{sv} {}"];
                gdbus(BUS_WINDOW, "org.gtk.Actions.Activate", &args);
            }
            // No other page, library or window comes behind the dialog.
            let library = ["use-default-library", "import-folder", "view-settings"];
            let all = library.map(|a| (a, "[]"));
            for (action, value) in all.into_iter().chain([("show-page", "[<'map'>]")]) {
                gdbus(
                    BUS_WINDOW,
                    "org.gtk.Actions.Activate",
                    &[action, value, "@a{sv} {}"],
                );
            }
            alt(12).await;
            let states = gdbus(BUS_WINDOW, "org.gtk.Actions.DescribeAll", &[]);
            for action in ["use-default-library", "import-folder", "show-page"] {
                assert!(
                    states.contains(&format!("'{action}': (false")),
                    "{action}: {states}"
                );
            }
            // The button of the dialog needs it.
            assert!(states.contains("'choose-library': (true"), "{states}");
            keys.press(key::DELETE).await;
            focused(a11y).await;
        }
        if case.split(", ").any(|c| c == "view") {
            press(a11y, "View", Role::ToggleButton).await;
            wait_chosen(
                a11y,
                &["Continuous", "Month Bands", "Slide", "Normal", "On"],
            )
            .await;
            keys.tab_to(a11y, "Slide", Role::RadioButton).await;
            keys.press(key::RIGHT).await;
            // In the viewer, this key would show the next photo.
            wait_for_focus(a11y, "Fade").await;
        }
        if case.contains("map") {
            alt(12).await;
            wait_for_page(a11y, "Map", MAP_TEXT).await;
            keys.press(key::RIGHT).await;
        }
        if case == "lost" {
            let other = home.path("other/.vernicia");
            std::fs::create_dir_all(&other).unwrap();
            // With one child only, the dialog completes the path to this child.
            std::fs::create_dir(home.path("other/photos")).unwrap();
            std::fs::write(other.join("vernicia.db"), [7; 9000]).unwrap();
            open_preferences(a11y, &keys).await;
            change_library(a11y, &keys, other.parent().unwrap()).await;
            wait_for(a11y, "the offer", |n| {
                has(n, "Make a New Database", Role::Button).then_some(())
            })
            .await;
            present(&home, a11y).await;
        }
        if case.starts_with("import") {
            let src = home.path("new");
            std::fs::create_dir_all(&src).unwrap();
            let photo = fixture_photo(9, 90, "2024:05:01 12:00:00", None);
            std::fs::write(src.join("a.jpg"), photo).unwrap();
            open_in_app(&home, &[&src]);
            wait_for_window(a11y, "Import").await;
        }
        match case {
            "view, back" | "viewer, view, back" => {
                press(a11y, "View", Role::ToggleButton).await;
                wait_chosen(a11y, &[]).await;
                let role = match case {
                    "view, back" => Role::TableCell,
                    _ => Role::Image,
                };
                wait_for_focused(a11y, role).await;
            }
            "map, back" | "viewer, map, back" | "view, map, back" => {
                alt(10).await;
                let photo = |n: &[Node<'_>]| shows(n, "00.jpg") || cells(n).len() == 3;
                wait_for(a11y, "the photos again", |n| photo(n).then_some(())).await;
            }
            "preferences, back" | "viewer, preferences, back" => {
                keys.press(key::ESCAPE).await;
                wait_for(a11y, "no dialog", |n| {
                    (!has(n, "Preferences", Role::Dialog)).then_some(())
                })
                .await;
                present(&home, a11y).await;
            }
            "import, back" => {
                press(a11y, "Cancel", Role::Button).await;
                wait_for(a11y, "no dialog", |n| {
                    (!has(n, "Import", Role::Button)).then_some(())
                })
                .await;
                present(&home, a11y).await;
            }
            _ => {}
        }
        if case != "trash, preferences" {
            keys.press(key::DELETE).await;
        }
        if case == "import" {
            // The session bus reaches the actions of the window behind the dialog.
            let args = ["trash", "[]", "@a{sv} {}"];
            gdbus(BUS_WINDOW, "org.gtk.Actions.Activate", &args);
        }
        if case.ends_with("back") {
            wait_for(a11y, "two cells", |n| (cells(n).len() == 2).then_some(())).await;
        }
        // The answer comes after the key event.
        focused(a11y).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    trashed(&lib)
}

/// LIB-012: the button Undo restores the photos of its own message. A new trash takes the message before it away. A
/// trash that moves nothing keeps the Undo of the trash before it, and the message with this Undo comes back.
#[test]
fn undo_restores_the_photos_of_its_message() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-undo-message");
    let lib = three_photos(&home);
    let locked = lib.join("2024/05/15");
    assert!(locked.join("02.jpg").is_file());
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = Keys::new(a11y).await;
        let delete_first = async |more: usize, left: usize| {
            wait_for(a11y, "the cells", |n| {
                (cells(n).len() == left + more + 1).then_some(())
            })
            .await;
            keys.press(key::HOME).await;
            keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
            for _ in 0..more {
                keys.press(key::RIGHT).await;
            }
            keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
            let text = ["1 item selected", "2 items selected"][more];
            wait_for(a11y, text, |n| has(n, text, Role::Label).then_some(())).await;
            keys.press(key::DELETE).await;
        };
        let message = async |text: &str, undo: bool| {
            wait_for(a11y, text, |n| {
                let shows = n
                    .iter()
                    .any(|n| n.role == Role::Label && n.name.starts_with(text));
                (shows && has(n, "Undo", Role::Button) == undo).then_some(())
            })
            .await;
        };
        delete_first(0, 2).await;
        message("1 item moved to the trash", true).await;
        press(a11y, "Undo", Role::Button).await;
        message("1 item restored", false).await;
        assert_eq!(trashed(&lib), [""; 0]);

        delete_first(1, 1).await;
        message("2 items moved to the trash", true).await;
        let lock = Locked::new(&locked);
        delete_first(0, 0).await;
        message("1 item did not move", false).await;
        drop(lock);
        message("2 items moved to the trash", true).await;
        // This message goes away for the next one.
        delete_first(0, 0).await;
        message("1 item moved to the trash", true).await;
        press(a11y, "Undo", Role::Button).await;
        message("1 item restored", false).await;
        assert_eq!(trashed(&lib), ["00.jpg", "01.jpg"]);
    });
}

/// Types the path of the folder `dir` into the folder dialog `title` of GTK and chooses it. The slash opens the text
/// field of the dialog.
async fn choose_in_dialog(
    a11y: &AccessibilityConnection,
    keys: &Keys<'_>,
    title: &str,
    dir: &Path,
) {
    type_in_dialog(a11y, keys, title, dir, dir).await;
}

/// Types `path` into the file dialog `title` of GTK, and chooses it when the dialog has `want`.
async fn type_in_dialog(
    a11y: &AccessibilityConnection,
    keys: &Keys<'_>,
    title: &str,
    path: &Path,
    want: &Path,
) {
    wait_for_window(a11y, title).await;
    keys.text(path.to_str().unwrap()).await;
    let path = want.to_str().unwrap();
    // The events of a long path take time. The dialog completes the path when the folder has one child only.
    let end = Instant::now() + DEADLINE;
    loop {
        let mut texts = Vec::new();
        for n in app_tree(a11y).await {
            if n.role == Role::Text
                && let Ok(p) = n.proxy.proxies().await
                && let Ok(t) = p.text().await
            {
                texts.extend(t.get_text(0, -1).await);
            }
        }
        if texts.iter().any(|t| t.trim_end_matches('/') == path) {
            break;
        }
        assert!(Instant::now() < end, "the dialog has no {path}: {texts:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
    keys.press(key::RETURN).await;
}

/// IT-UI-003 and IT-LIB-001 with key events only: the first start, "Choose Another Folder…", the folder dialog, the
/// main menu with the import of a folder, the import, the selection of a photo, the viewer and back to the grid. Then
/// IT-MED-003: the database has the EXIF values of the first photo, as the real helper read them. The second photo has
/// no capture date: it has the time of its file, and the date is marked as not known. Each original is below the chosen
/// folder, and the proposed folder does not exist.
#[test]
fn the_keyboard_chooses_a_folder_imports_and_views() {
    use vernicia_testkit::fixtures::{Exif, jpeg_of, scene};
    const MTIME: u64 = 1_600_000_000;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-keyboard");
    let (lib, src) = (home.path("chosen"), home.path("src"));
    std::fs::create_dir_all(&lib).unwrap();
    std::fs::create_dir_all(&src).unwrap();
    let exif = Exif {
        date: Some("2024:05:01 12:30:00".into()),
        gps: Some((25.0339, 121.5645)),
        make: Some("samsung".into()),
        model: Some("SM-S918B".into()),
        lens: Some("Rear Camera".into()),
        exposure_time: Some((1, 120)),
        f_number: Some((17, 10)),
        focal_length: Some((63, 10)),
        iso: Some(50),
        ..Exif::default()
    };
    std::fs::write(
        src.join("known.jpg"),
        jpeg_of(&scene(320, 240, 0), 90, &exif),
    )
    .unwrap();
    let bare = jpeg_of(&scene(200, 300, 1), 90, &Exif::default());
    std::fs::write(src.join("bare.jpg"), bare).unwrap();
    let time = std::time::UNIX_EPOCH + Duration::from_secs(MTIME);
    let file = std::fs::File::options()
        .write(true)
        .open(src.join("bare.jpg"));
    file.unwrap().set_modified(time).unwrap();

    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        let keys = Keys::new(&a11y).await;
        let other = "Choose Another Folder…";
        keys.tab_to(&a11y, other, Role::Button).await;
        keys.press(key::RETURN).await;
        choose_in_dialog(&a11y, &keys, "Choose the Library Folder", &lib).await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        present(&home, &a11y).await;
        // The first item has the focus, and the title of the dialog shows that it was the import.
        keys.press(key::F10).await;
        wait_for_focused(&a11y, Role::MenuItem).await;
        keys.press(key::RETURN).await;
        choose_in_dialog(&a11y, &keys, "Choose a Folder to Import", &src).await;
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        keys.tab_to(&a11y, "Import", Role::Button).await;
        keys.press(key::RETURN).await;
        let summary = wait_for(&a11y, "the report", |n| label_with(n, "Imported: ")).await;
        assert!(summary.starts_with("Imported: 2. "), "{summary}");
        keys.tab_to(&a11y, "Close Report", Role::Button).await;
        keys.press(key::RETURN).await;
        wait_for(&a11y, "two cells with a thumbnail", |n| {
            (cells(n).len() == 2 && !has(n, "Close Report", Role::Button)).then_some(())
        })
        .await;
        present(&home, &a11y).await;
        let first = format!("Photo, 2024-05-01{UNSEEN}");
        keys.tab_to(&a11y, &first, Role::TableCell).await;
        keys.press(key::HOME).await;
        wait_for(&a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        keys.press(key::RETURN).await;
        wait_for(&a11y, "the full image", |n| {
            has(n, "Photo, known.jpg, full image", Role::Image).then_some(())
        })
        .await;
        keys.press(key::ESCAPE).await;
        wait_for(&a11y, "the grid again", |n| {
            (cells(n).len() == 2).then_some(())
        })
        .await;
    });
    drop(app);

    let files = library_bytes(&lib);
    assert_eq!(files.len(), 2, "{:?}", files.keys());
    for name in ["known.jpg", "bare.jpg"] {
        let source = std::fs::read(src.join(name)).unwrap();
        assert!(files.values().any(|b| *b == source), "{name}");
    }
    assert!(!home.path("home").join("Pictures/vernicia").exists());
    let db = vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap();
    let row = |name: &str| -> Vec<String> {
        let sql = "SELECT concat_ws('|', i.capture_ts, i.date_known, i.width, i.height, c.make, c.model, l.model, \
                   round(i.exposure_time * 120, 6), round(i.f_number, 6), round(i.focal_length, 6), i.iso, \
                   round(i.lat, 4), round(i.lon, 4)) FROM item i JOIN version v ON v.item_id = i.id \
                   JOIN file f ON f.id = v.file_id LEFT JOIN camera c ON c.id = i.camera_id \
                   LEFT JOIN lens l ON l.id = i.lens_id WHERE f.name = ?1";
        let r = db.reader().unwrap();
        let text: String = r.query_row(sql, [name], |r| r.get(0)).unwrap();
        text.split('|').map(str::to_owned).collect()
    };
    let want = "1714566600|1|320|240|samsung|SM-S918B|Rear Camera|1.0|1.7|6.3|50|25.0339|121.5645";
    assert_eq!(row("known.jpg").join("|"), want);
    assert_eq!(row("bare.jpg").join("|"), format!("{MTIME}|0|200|300"));
}

const FILES: u32 = 10_000;

/// Writes [`FILES`] small photos into the folder `src`.
fn ten_thousand(src: &Path) {
    use vernicia_testkit::fixtures::{Exif, jpeg_of, scene};
    std::fs::create_dir_all(src).unwrap();
    let scenes = [scene(64, 48, 0), scene(64, 48, 1)];
    for i in 0..FILES {
        // One photo each two seconds: no burst and no duplicate.
        let s = i * 2;
        let exif = Exif {
            date: Some(format!(
                "2024:05:01 {:02}:{:02}:{:02}",
                s / 3600,
                s / 60 % 60,
                s % 60
            )),
            ..Exif::default()
        };
        let bytes = jpeg_of(&scenes[(i % 2) as usize], 90, &exif);
        std::fs::write(src.join(format!("{i:05}.jpg")), bytes).unwrap();
    }
}

/// IT-PERF-007: an import of 10,000 files with the real helpers. From the click on Import until the report and the new
/// cells show, the test calls a method of the window on the session bus again and again. Only the UI thread answers it, so the longest
/// answer time is at least the longest block of the UI thread. The control: the app answers more than 100 calls. Other
/// load on the machine also makes an answer late, so the test is not in the gate. Run it by hand:
/// `sh tools/test-ui.sh --test ui -- --ignored ten_thousand --nocapture`.
#[test]
#[ignore = "a measurement, run it on a machine with no other load"]
fn the_ui_answers_during_an_import_of_ten_thousand_files() {
    const LIMIT: Duration = Duration::from_millis(100);
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-ten-thousand");
    empty_library(&home);
    let src = home.path("src");
    ten_thousand(&src);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_for(&a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        open_in_app(&home, &[&src]);
        wait_for(&a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        let bus = atspi::zbus::Connection::session().await.unwrap();
        press(&a11y, "Import", Role::Button).await;
        let start = Instant::now();
        let (mut times, mut looked) = (Vec::new(), start);
        let summary = loop {
            let call = Instant::now();
            bus.call_method(
                Some("io.github.wireless_cable.Vernicia"),
                BUS_WINDOW,
                Some("org.gtk.Actions"),
                "List",
                &(),
            )
            .await
            .unwrap();
            times.push((call.elapsed(), call - start));
            if looked.elapsed() > Duration::from_secs(1) {
                looked = Instant::now();
                let nodes = app_tree(&a11y).await;
                if let (Some(s), false) =
                    (label_with(&nodes, "Imported: "), cells(&nodes).is_empty())
                {
                    break s;
                }
            }
            assert!(start.elapsed() < Duration::from_secs(1200), "no report");
        };
        let took = start.elapsed();
        assert!(times.len() > 100, "{} answers", times.len());
        times.sort();
        let worst = times[times.len() - 1].0;
        println!(
            "PERF-007: {FILES} files in {took:.1?}, {} answers, median {:?}. The longest, with their start: {:.1?}",
            times.len(),
            times[times.len() / 2].0,
            &times[times.len() - 10..]
        );
        assert!(summary.starts_with("Imported: 10000. "), "{summary}");
        assert!(worst <= LIMIT, "the UI thread blocked for {worst:?}");
    });
}

/// IT-UI-004: each item of the main menu has its text as the accessible name, also when the menu shows again.
#[test]
fn the_items_of_the_main_menu_have_names() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let home = Home::new("ui-menu-names");
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        let keys = Keys::new(&a11y).await;
        // `present` before the first window would start a second app.
        app_tree(&a11y).await;
        for _ in 0..2 {
            present(&home, &a11y).await;
            keys.press(key::F10).await;
            let mut names = wait_for(&a11y, "six menu items", |n| {
                let items = n.iter().filter(|n| n.role == Role::MenuItem);
                let names: Vec<String> = items.map(|n| n.name.clone()).collect();
                (names.len() == 6).then_some(names)
            })
            .await;
            names.sort();
            assert_eq!(
                names,
                [
                    "About vernicia",
                    "Import a Folder…",
                    "Lock the Selected Pictures…",
                    "Move to Trash",
                    "Open Locked Pictures…",
                    "Preferences"
                ]
            );
            keys.press(key::ESCAPE).await;
            wait_for(&a11y, "no menu item", |n| {
                n.iter().all(|n| n.role != Role::MenuItem).then_some(())
            })
            .await;
        }
    });
}

/// IT-UI-009: the main menu opens the dialog, and Escape closes it.
#[test]
fn about_shows_the_version() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let home = Home::new("ui-about");
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        let keys = Keys::new(&a11y).await;
        app_tree(&a11y).await;
        present(&home, &a11y).await;
        keys.press(key::F10).await;
        press(&a11y, "About vernicia", Role::MenuItem).await;
        wait_for(&a11y, "the version", |n| {
            n.iter()
                .any(|n| n.name.contains(env!("CARGO_PKG_VERSION")))
                .then_some(())
        })
        .await;
        keys.press(key::ESCAPE).await;
        wait_for(&a11y, "no dialog", |n| {
            n.iter()
                .all(|n| !n.name.contains(env!("CARGO_PKG_VERSION")))
                .then_some(())
        })
        .await;
    });
}

/// The tops of the three cells on the screen, sorted.
async fn tops(a11y: &AccessibilityConnection) -> Vec<i32> {
    let mut tops = Vec::new();
    for n in app_tree(a11y).await {
        if n.role == Role::TableCell {
            let place = n.proxy.proxies().await.unwrap().component().await.unwrap();
            let place = place.get_extents(atspi::CoordType::Window).await.unwrap();
            tops.push(place.1);
        }
    }
    tops.sort_unstable();
    tops
}

/// The choices of the settings of the view, one row for each setting. Each text is only in one row.
const CHOICES: [&[&str]; 5] = [
    &["Continuous", "By Month", "By Date"],
    &["Ruler", "Calendar", "Timeline", "Month Bands"],
    &["Slide", "Fade"],
    &["Fast", "Normal", "Slow", "Off"],
    &["On", "Off"],
];

/// The selected choices of the settings of the view. It is empty while the settings are closed.
async fn chosen(a11y: &AccessibilityConnection) -> Vec<String> {
    let mut all = checked(a11y).await;
    all.retain(|c| CHOICES.concat().contains(&c.as_str()));
    all
}

/// The selected choices of the row below the main bar.
async fn checked(a11y: &AccessibilityConnection) -> Vec<String> {
    let mut out = Vec::new();
    for n in app_tree(a11y).await {
        let state = n.proxy.get_state().await;
        if n.role == Role::RadioButton && state.is_ok_and(|s| s.contains(State::Checked)) {
            out.push(n.name);
        }
    }
    out
}

async fn wait_chosen(a11y: &AccessibilityConnection, want: &[&str]) {
    let end = Instant::now() + DEADLINE;
    loop {
        let have = chosen(a11y).await;
        if have.len() == want.len() && want.iter().all(|w| have.iter().any(|h| h == w)) {
            return;
        }
        assert!(Instant::now() < end, "{have:?} and not {want:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// IT-SET-007: the button *View* opens the settings, each choice shows, and the keyboard changes each setting. The
/// default view is continuous: the three photos are in one row. The view by date shows each of the three dates in its own
/// row, and the continuous view comes back. Then the view by month shows: the photo of the second month has its own row.
/// After a restart, it still shows, and the settings have the last choices.
#[test]
fn the_look_changes_at_once_and_survives_a_restart() {
    use vernicia_core::settings::{GridView, RulerStyle, Transition, load};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-look");
    // 2024-05-02, 2024-05-01 and 2024-04-30.
    photos_of(&home, [19_845, 19_844, 19_843]);
    let app = home.start();
    block_on(async {
        let a11y = connect().await;
        three_cells(&a11y).await;
        one_row(&a11y).await;
        let keys = Keys::new(&a11y).await;
        assert!(chosen(&a11y).await.is_empty(), "the settings are open");
        press(&a11y, "View", Role::ToggleButton).await;
        wait_chosen(
            &a11y,
            &["Continuous", "Month Bands", "Slide", "Normal", "On"],
        )
        .await;
        let nodes = app_tree(&a11y).await;
        for c in CHOICES.concat() {
            find(&nodes, c, Role::RadioButton);
        }
        choose(&a11y, &keys, CHOICES[0], "By Date").await;
        three_rows(&a11y).await;
        for (row, to) in CHOICES.iter().zip(["Continuous", "Ruler", "Fade", "Off"]) {
            choose(&a11y, &keys, row, to).await;
        }
        wait_chosen(&a11y, &["Continuous", "Ruler", "Fade", "Off", "On"]).await;
        one_row(&a11y).await;
        choose(&a11y, &keys, CHOICES[0], "By Month").await;
        two_rows(&a11y).await;
        // The window shows each change before the file has it.
        let end = Instant::now() + DEADLINE;
        loop {
            let s = load(&home.settings()).settings;
            let have = (s.ruler_style, s.grid_view, s.transition, s.transition_ms);
            if have == (RulerStyle::Ruler, GridView::ByMonth, Transition::Fade, 0) {
                break;
            }
            assert!(Instant::now() < end, "the file has {have:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
        press(&a11y, "View", Role::ToggleButton).await;
        wait_chosen(&a11y, &[]).await;
    });
    drop(app);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        three_cells(&a11y).await;
        two_rows(&a11y).await;
        let keys = Keys::new(&a11y).await;
        press(&a11y, "View", Role::ToggleButton).await;
        wait_chosen(&a11y, &["By Month", "Ruler", "Fade", "Off", "On"]).await;
        choose(&a11y, &keys, CHOICES[0], "By Date").await;
        three_rows(&a11y).await;
    });
}

/// IT-VIEW-018: a wrong size in the settings file gives 100 percent. Ctrl+Plus and the keys of the slider make the pictures
/// larger, and the slider tells its name and its value. The size is the same after a restart, and Ctrl+0 goes back.
/// Controls: a picture has its first size again, and a page with no pictures has no slider.
#[test]
fn the_size_of_the_pictures_survives_a_restart() {
    use trash::with_key;
    use vernicia_core::settings::load;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-size");
    three_photos(&home);
    let text = std::fs::read_to_string(home.settings()).unwrap();
    assert!(text.contains("picture_size = 100\n"), "{text}");
    let text = text.replace("picture_size = 100\n", "picture_size = 900\n");
    std::fs::write(home.settings(), text).unwrap();
    let app = home.start();
    let (normal, large) = block_on(async {
        let a11y = connect().await;
        three_cells(&a11y).await;
        wait_for(&a11y, "the message of the bad value", |n| {
            label_with(n, "the setting picture_size has a bad value")
        })
        .await;
        let normal = shown_size(&a11y, "100 %").await;
        wait_for_window(&a11y, APP).await;
        let keys = Keys::new(&a11y).await;
        with_ctrl(&keys, key::PLUS).await;
        shown_size(&a11y, "125 %").await;
        keys.tab_to(&a11y, SIZE, Role::Slider).await;
        // The largest size is at the left. An arrow key goes by 1 percent.
        keys.press(key::LEFT).await;
        shown_size(&a11y, "126 %").await;
        keys.press(key::RIGHT).await;
        shown_size(&a11y, "125 %").await;
        // The slider with the focus keeps the keys of the window.
        with_ctrl(&keys, key::MINUS).await;
        shown_size(&a11y, "100 %").await;
        with_ctrl(&keys, key::PLUS).await;
        shown_size(&a11y, "125 %").await;
        with_ctrl(&keys, key::PLUS).await;
        let large = shown_size(&a11y, "156 %").await;
        assert!(large * 100 > normal * 150, "{normal} {large}");
        (normal, large)
    });
    let end = Instant::now() + DEADLINE;
    while load(&home.settings()).settings.picture_size != 156 {
        assert!(Instant::now() < end, "the size is not in the file");
        std::thread::sleep(Duration::from_millis(50));
    }
    drop(app);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        three_cells(&a11y).await;
        assert_eq!(shown_size(&a11y, "156 %").await, large);
        let keys = Keys::new(&a11y).await;
        // Alt+6 is the empty trash, and Alt+1 is the library.
        with_key(&keys, key::ALT_L, 15).await;
        wait_for(&a11y, "no slider", |n| {
            (!has(n, SIZE, Role::Slider)).then_some(())
        })
        .await;
        with_key(&keys, key::ALT_L, 10).await;
        three_cells(&a11y).await;
        shown_size(&a11y, "156 %").await;
        with_ctrl(&keys, key::ZERO).await;
        assert_eq!(shown_size(&a11y, "100 %").await, normal);
    });
}

/// The accessible name of the slider of the size of the pictures.
const SIZE: &str = "Picture Size";

async fn with_ctrl(keys: &Keys<'_>, code: i32) {
    trash::with_key(keys, key::CONTROL_L, code).await;
}

/// Waits until the slider shows the size `text` and its value agrees. Gives the width of a cell, when it stays.
async fn shown_size(a11y: &AccessibilityConnection, text: &str) -> i32 {
    wait_for(a11y, text, |n| {
        (has(n, text, Role::Label) && has(n, SIZE, Role::Slider)).then_some(())
    })
    .await;
    let nodes = app_tree(a11y).await;
    let slider = find(&nodes, SIZE, Role::Slider);
    let value = slider.proxy.proxies().await.unwrap().value().await.unwrap();
    // The value of the range is a logarithm.
    let percent = value.current_value().await.unwrap().exp();
    assert_eq!(format!("{percent:.0} %"), text);
    let end = Instant::now() + DEADLINE;
    let mut last = 0;
    loop {
        let nodes = app_tree(a11y).await;
        let cell = nodes.iter().find(|n| n.role == Role::TableCell).unwrap();
        let place = cell
            .proxy
            .proxies()
            .await
            .unwrap()
            .component()
            .await
            .unwrap();
        let place = place.get_extents(atspi::CoordType::Window).await.unwrap();
        if place.2 > 0 && place.2 == last {
            return last;
        }
        last = place.2;
        assert!(Instant::now() < end, "the cells do not get their size");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// IT-SET-007: from another page, *View* goes to the library and opens the settings. They close when the user goes to
/// another page.
#[test]
fn view_goes_to_the_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let _app = Home::new("ui-view").start();
    block_on(async {
        let a11y = connect().await;
        let defaults = ["Continuous", "Month Bands", "Slide", "Normal", "On"];
        for _ in 0..2 {
            press(&a11y, "Map", Role::PageTab).await;
            wait_for_page(&a11y, "Map", MAP_TEXT).await;
            wait_chosen(&a11y, &[]).await;
            press(&a11y, "View", Role::ToggleButton).await;
            wait_for_page(&a11y, "Library", LIBRARY_TEXT).await;
            wait_chosen(&a11y, &defaults).await;
        }
        // A screen reader says the name of the setting with its choices.
        let nodes = app_tree(&a11y).await;
        for name in [
            "Rows",
            "Date Ruler",
            "Picture Change",
            "Speed",
            "Indicators",
        ] {
            let group = |n: &Node<'_>| n.name == name && n.role != Role::Label;
            assert!(nodes.iter().any(group), "no group {name}");
        }
        // The state of the action is on the session bus.
        for (state, shown) in [("<false>", &[][..]), ("<true>", &defaults)] {
            let args = ["view-settings", state, "@a{sv} {}"];
            gdbus(BUS_WINDOW, "org.gtk.Actions.SetState", &args);
            wait_chosen(&a11y, shown).await;
        }
    });
}

/// Takes the choice `to` in the setting with the choices `row`: Tab goes to the setting, an arrow key goes from choice to
/// choice, and Space takes one.
async fn choose(a11y: &AccessibilityConnection, keys: &Keys<'_>, row: &[&str], to: &str) {
    let now = checked(a11y).await;
    let at = |name: &str| row.iter().position(|c| *c == name);
    let from = now.iter().find(|c| at(c).is_some()).unwrap();
    keys.tab_to(a11y, from, Role::RadioButton).await;
    let (from, end) = (at(from).unwrap(), at(to).unwrap());
    let key = if end > from { key::RIGHT } else { key::LEFT };
    for i in 1..=from.abs_diff(end) {
        keys.press(key).await;
        let next = if end > from { from + i } else { from - i };
        wait_for_focus(a11y, row[next]).await;
    }
    keys.press(key::SPACE).await;
    let end = Instant::now() + DEADLINE;
    while !checked(a11y).await.iter().any(|c| c == to) {
        assert!(Instant::now() < end, "{to} is not selected");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// IT-SET-001 (folder): the settings dialog shows the full path of the library folder as text, also with characters of
/// markup, and its button changes the folder. The dialog then closes, and it shows the new folder when it opens again.
#[test]
fn the_settings_dialog_shows_and_changes_the_library_folder() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-folder");
    let (lib, other) = (home.path("a <b>&amp; c"), home.path("other"));
    for d in [&lib, &other] {
        std::fs::create_dir_all(d).unwrap();
    }
    drop(vernicia_core::db::Db::open_at(&lib, &home.path("state")).unwrap());
    save_library(&home, &lib.canonicalize().unwrap());
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_for(a11y, "the empty library", |n| {
            has(n, "No photos yet.", Role::Label).then_some(())
        })
        .await;
        let shows = async |dir: &Path| {
            let path = dir.canonicalize().unwrap();
            wait_for(a11y, "the path", |n| {
                has(n, path.to_str().unwrap(), Role::Label).then_some(())
            })
            .await;
        };
        open_preferences(a11y, keys).await;
        shows(&lib).await;
        change_library(a11y, keys, &other).await;
        wait_for(a11y, "no settings dialog", |n| {
            (!has(n, "Preferences", Role::Dialog)).then_some(())
        })
        .await;
        present(&home, a11y).await;
        // The open of the new library runs on another thread.
        let end = Instant::now() + DEADLINE;
        while vernicia_core::settings::load(&home.settings())
            .settings
            .library_folder
            != Some(other.canonicalize().unwrap())
        {
            assert!(Instant::now() < end, "the folder does not change");
            std::thread::sleep(Duration::from_millis(50));
        }
        open_preferences(a11y, keys).await;
        shows(&other).await;
    });
}

/// Chooses the library folder `dir` with the button of the settings dialog, which is open.
async fn change_library(a11y: &AccessibilityConnection, keys: &Keys<'_>, dir: &Path) {
    keys.tab_to(a11y, "Change the Library Folder…", Role::Button)
        .await;
    keys.press(key::RETURN).await;
    choose_in_dialog(a11y, keys, "Choose the Library Folder", dir).await;
}

/// IT-VIEW-015: the menu key opens the menu on the photo with the focus. Its items have names. *Open* shows the viewer,
/// whose keys work after that, and *Move to Trash* moves the photo.
#[test]
fn the_menu_of_a_photo_opens_it_and_moves_it_to_the_trash() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-photo-menu");
    let lib = three_photos(&home);
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        three_cells(a11y).await;
        keys.press(key::HOME).await;
        wait_for(a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        let picture = async |name: &str| {
            wait_for(a11y, name, |n| {
                let mut all = n.iter();
                all.any(|n| n.role == Role::Image && n.name.contains(name))
                    .then_some(())
            })
            .await;
        };
        wait_for(a11y, "the first photo with no dot", |n| {
            let dots = full_cells(n).iter().filter(|c| c.contains(UNSEEN)).count();
            (dots == 2).then_some(())
        })
        .await;
        keys.press(key::MENU).await;
        let items = ["Lock…", "Move to Trash", "Open", LOCATION];
        assert_eq!(photo_menu(a11y).await, items);
        press(a11y, "Open", Role::MenuItem).await;
        picture("00.jpg, full image").await;
        keys.press(key::RIGHT).await;
        picture("01.jpg, full image").await;
        keys.press(key::ESCAPE).await;
        three_cells(a11y).await;
        // The menu works on the photo that the viewer showed.
        keys.press(key::MENU).await;
        photo_menu(a11y).await;
        press(a11y, "Move to Trash", Role::MenuItem).await;
        wait_for(a11y, "two cells", |n| (cells(n).len() == 2).then_some(())).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    assert_eq!(trashed(&lib), ["01.jpg"]);
}

const LOCATION: &str = "Open File Location";

/// Tells the program under test where the paths for the file manager go. No test starts a file manager.
const FILE_MANAGER: &str = "VERNICIA_TEST_FILE_MANAGER";

/// IT-VIEW-015: *Open File Location* gives the file of the menu to the file manager, from the grid and from the viewer. It
/// is off for two selected photos and behind the settings dialog. A missing file and a missing file manager give a message.
/// The controls: after each refusal, the next photo opens and is the next path.
#[test]
fn open_file_location_gives_only_the_file_of_the_menu() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-location");
    let lib = three_photos(&home).canonicalize().unwrap();
    let files = library_bytes(&lib);
    let file = |name: &str| files.keys().find(|p| p.ends_with(name)).unwrap().clone();
    let shown = home.path("shown");
    let hold = vault::Hold::new(&home);
    let (point, folder) = hold.env();
    let env = [(FILE_MANAGER, shown.as_path()), (point, folder.as_ref())];
    let _app = home.start_env(&[], &env);
    let wait_shown = |names: &[&str]| {
        let all: Vec<_> = names.iter().map(|n| file(n)).collect();
        let end = Instant::now() + DEADLINE;
        loop {
            let text = std::fs::read_to_string(&shown).unwrap_or_default();
            let now: Vec<_> = text.lines().map(PathBuf::from).collect();
            if now == all {
                return;
            }
            assert!(Instant::now() < end, "{now:?} is not {all:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let on = || gdbus(BUS_WINDOW, "org.gtk.Actions.Describe", &["open-location"]);
    let from_the_bus = || {
        let args = ["open-location", "[]", "@a{sv} {}"];
        gdbus(BUS_WINDOW, "org.gtk.Actions.Activate", &args);
    };
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        let label = async |text: &str| {
            wait_for(a11y, text, |n| {
                let mut all = n.iter();
                all.any(|n| n.name.contains(text)).then_some(())
            })
            .await;
        };
        let no_menu = async || {
            wait_for(a11y, "no menu", |n| {
                n.iter().all(|n| n.role != Role::MenuItem).then_some(())
            })
            .await;
        };
        let choose = async || {
            keys.press(key::MENU).await;
            photo_menu(a11y).await;
            press(a11y, LOCATION, Role::MenuItem).await;
            no_menu().await;
        };
        three_cells(a11y).await;
        keys.press(key::HOME).await;
        label("1 item selected").await;
        choose().await;
        wait_shown(&["00.jpg"]);

        // Another photo is the selected one before the worker ends: the path of the first one does not go out.
        hold.set("location");
        choose().await;
        hold.reached("location");
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        keys.press(key::RIGHT).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        label("2 items selected").await;
        keys.press(key::END).await;
        label("1 item selected").await;
        hold.go("location");
        choose().await;
        wait_shown(&["00.jpg", "02.jpg"]);
        keys.press(key::HOME).await;

        // Two photos.
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        keys.press(key::RIGHT).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        label("2 items selected").await;
        keys.press(key::MENU).await;
        photo_menu(a11y).await;
        assert!(on().starts_with("((false"), "{}", on());
        from_the_bus();
        keys.press(key::ESCAPE).await;
        no_menu().await;
        keys.press(key::HOME).await;
        label("1 item selected").await;

        // The viewer: the keys and the right click.
        keys.press(key::RETURN).await;
        label("00.jpg, full image").await;
        keys.press(key::RIGHT).await;
        label("01.jpg, full image").await;
        keys.press(key::MENU).await;
        assert_eq!(photo_menu(a11y).await, [LOCATION]);
        press(a11y, LOCATION, Role::MenuItem).await;
        no_menu().await;
        wait_for_focused(a11y, Role::Image).await;
        wait_shown(&["00.jpg", "02.jpg", "01.jpg"]);
        // Escape closes only the menu, and the picture has the focus again.
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        keys.press(key::F10).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        assert_eq!(photo_menu(a11y).await, [LOCATION]);
        keys.press(key::ESCAPE).await;
        no_menu().await;
        wait_for_focused(a11y, Role::Image).await;
        label("01.jpg, full image").await;
        keys.press(key::RIGHT).await;
        label("02.jpg, full image").await;
        click_with(a11y, "02.jpg, full image", Role::Image, "b3c").await;
        assert_eq!(photo_menu(a11y).await, [LOCATION]);
        press(a11y, LOCATION, Role::MenuItem).await;
        no_menu().await;
        wait_shown(&["00.jpg", "02.jpg", "01.jpg", "02.jpg"]);

        // The settings dialog is over the viewer.
        open_preferences(a11y, keys).await;
        assert!(on().starts_with("((false"), "{}", on());
        from_the_bus();
        keys.press(key::ESCAPE).await;
        wait_for(a11y, "no settings dialog", |n| {
            (!has(n, "Preferences", Role::Dialog)).then_some(())
        })
        .await;
        present(&home, a11y).await;
        keys.press(key::ESCAPE).await;
        three_cells(a11y).await;

        std::fs::remove_file(file("02.jpg")).unwrap();
        choose().await;
        label("vernicia cannot open the location of the file").await;
        press(a11y, "Dismiss the error message", Role::Button).await;
        // A file that another program changed has its location too.
        std::fs::write(file("00.jpg"), "changed").unwrap();
        keys.press(key::HOME).await;
        choose().await;
        wait_shown(&["00.jpg", "02.jpg", "01.jpg", "02.jpg", "00.jpg"]);

        // The seam cannot write to a folder: this is a file manager that does not start.
        std::fs::remove_file(&shown).unwrap();
        std::fs::create_dir(&shown).unwrap();
        choose().await;
        label("the file manager did not open.").await;
    });
}

/// IT-VIEW-022: the button of the folder gives the file to the file manager. The button *Details* and the key F9 hide and
/// show the panel. The picture then has the full width of the window. This stays for the next picture and after a restart.
#[test]
fn the_panel_hides_and_stays_hidden() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-details");
    let lib = three_photos(&home).canonicalize().unwrap();
    let files = library_bytes(&lib);
    let file = files.keys().find(|p| p.ends_with("00.jpg")).unwrap();
    let shown = home.path("shown");
    let env = [(FILE_MANAGER, shown.as_path())];
    // The width of the picture and the one of the window.
    let widths = async |a11y: &AccessibilityConnection| {
        let nodes = app_tree(a11y).await;
        let width = async |n: &Node<'_>| {
            let place = n.proxy.proxies().await.unwrap().component().await.unwrap();
            place.get_size().await.unwrap().0
        };
        let picture = |n: &&Node<'_>| n.role == Role::Image && n.name.contains(".jpg, ");
        let picture = nodes.iter().find(picture).unwrap();
        let bar = nodes.iter().find(|n| n.role == Role::Frame).unwrap();
        (width(picture).await, width(bar).await)
    };
    let panel = async |a11y: &AccessibilityConnection, on: bool| {
        wait_for(a11y, "the panel or no panel", |n| {
            (has(n, "Folder", Role::Label) == on).then_some(())
        })
        .await;
        let end = Instant::now() + DEADLINE;
        loop {
            let (picture, window) = widths(a11y).await;
            // A window can have a shadow around it.
            let hidden = 320 - (window - picture) > 200;
            if hidden != on {
                return;
            }
            assert!(Instant::now() < end, "{picture} of {window}, panel {on}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let open = async |a11y: &AccessibilityConnection, keys: &Keys<'_>| {
        three_cells(a11y).await;
        keys.press(key::HOME).await;
        wait_for(a11y, "one selected cell", |n| {
            has(n, "1 item selected", Role::Label).then_some(())
        })
        .await;
        keys.press(key::RETURN).await;
    };
    let full = async |a11y: &AccessibilityConnection, name: &str| {
        let name = format!("Photo, {name}, full image");
        wait_for(a11y, &name, |n| has(n, &name, Role::Image).then_some(())).await;
    };
    let mut app = home.start_env(&[], &env);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        open(a11y, keys).await;
        full(a11y, "00.jpg").await;
        panel(a11y, true).await;
        press(a11y, LOCATION, Role::Button).await;
        let end = Instant::now() + DEADLINE;
        while std::fs::read_to_string(&shown).unwrap_or_default().trim() != file.to_str().unwrap() {
            assert!(Instant::now() < end, "no path");
            std::thread::sleep(Duration::from_millis(50));
        }
        // The user can select the values. The vault test has the other case.
        assert!(can_select(a11y, "00.jpg").await);
        // The focus was in the panel: it goes to the picture, not to a button.
        keys.tab_to(a11y, LOCATION, Role::Button).await;
        keys.press(key::F9).await;
        panel(a11y, false).await;
        wait_for_focused(a11y, Role::Image).await;
        keys.press(key::F9).await;
        panel(a11y, true).await;
        click(a11y, "Details", Role::ToggleButton).await;
        panel(a11y, false).await;
        assert!(!has(&app_tree(a11y).await, LOCATION, Role::Button));
        keys.press(key::F9).await;
        panel(a11y, true).await;
        keys.press(key::F9).await;
        keys.press(key::RIGHT).await;
        full(a11y, "01.jpg").await;
        panel(a11y, false).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    let _app = home.start_env(&[], &env);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        open(a11y, keys).await;
        full(a11y, "00.jpg").await;
        panel(a11y, false).await;
        keys.press(key::F9).await;
        panel(a11y, true).await;
        find(&app_tree(a11y).await, "00.jpg", Role::Label);
    });
}

/// Waits for the lines of the metadata panel. They come after the transition.
async fn wait_for_panel(a11y: &AccessibilityConnection) {
    let shows = |n: &[Node<'_>]| has(n, "File Size", Role::Label).then_some(());
    wait_for(a11y, "the lines of the panel", shows).await;
}

/// True when the user can select the text of the label `name`: GTK gives such a label the focus.
async fn can_select(a11y: &AccessibilityConnection, name: &str) -> bool {
    let nodes = app_tree(a11y).await;
    let state = find(&nodes, name, Role::Label).proxy.get_state().await;
    state.unwrap().contains(State::Focusable)
}

/// The items of the menu that shows, sorted.
async fn photo_menu(a11y: &AccessibilityConnection) -> Vec<String> {
    let mut names = wait_for(a11y, "the menu", |n| {
        let items = n.iter().filter(|n| n.role == Role::MenuItem);
        let v: Vec<_> = items.map(|n| n.name.clone()).collect();
        (!v.is_empty() && v.iter().all(|n| !n.is_empty())).then_some(v)
    })
    .await;
    names.sort();
    names
}

async fn three_cells(a11y: &AccessibilityConnection) {
    wait_for(a11y, "3 cells", |n| (cells(n).len() == 3).then_some(())).await;
}

/// Waits until each of three cells has its own row.
async fn three_rows(a11y: &AccessibilityConnection) {
    wait_for_tops(a11y, "three rows", |t| t[0] < t[1] && t[1] < t[2]).await;
}

/// Waits until the third of three cells is alone in the second row.
async fn two_rows(a11y: &AccessibilityConnection) {
    wait_for_tops(a11y, "two rows", |t| t[0] == t[1] && t[1] < t[2]).await;
}

async fn one_row(a11y: &AccessibilityConnection) {
    wait_for_tops(a11y, "one row", |t| t[0] == t[2]).await;
}

async fn wait_for_tops(a11y: &AccessibilityConnection, what: &str, is: impl Fn(&[i32]) -> bool) {
    let end = Instant::now() + DEADLINE;
    loop {
        let t = tops(a11y).await;
        if t.len() == 3 && is(&t) {
            return;
        }
        assert!(Instant::now() < end, "no {what}: {t:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Opens the settings dialog with its key.
async fn open_preferences(a11y: &AccessibilityConnection, keys: &Keys<'_>) {
    keys.send(key::CONTROL_L, "", KeySynthType::Press).await;
    keys.press(key::COMMA).await;
    keys.send(key::CONTROL_L, "", KeySynthType::Release).await;
    wait_for(a11y, "the settings dialog", |n| {
        has(n, "Preferences", Role::Dialog).then_some(())
    })
    .await;
}
