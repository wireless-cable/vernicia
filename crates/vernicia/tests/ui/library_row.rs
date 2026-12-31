//! The row of the library with the filter and the order (VIEW-017).

use std::fs;

use vernicia_testkit::library::{Shot, make};

use super::fullscreen::{EXIT, F, wait_button};
use super::give::{Fake, drag, dropped, middle, target};
use super::vault::{
    Hold, LOCK, PASSWORD, back, enabled, lock_first, open_with, press_when_there, type_password,
    wait_label, with_db,
};
use super::*;

const FILTER: &[&str] = &["All", "New"];
const ORDER: &[&str] = &["Oldest", "Newest"];
const CLEAR: &str = "Clear Filter";
const EMPTY: &str = "No New Pictures";

/// `n` photos that nobody looked at, `00.jpg` first in the grid. Each one has its own day.
fn new_photos(home: &Home, n: usize) -> PathBuf {
    let lib = home.path("lib");
    let shot = |i: usize| Shot {
        name: format!("{i:02}.jpg").leak(),
        capture: (19_860 - i as i64) * 86_400,
        seed: i as u32,
        burst: None,
    };
    let shots: Vec<_> = (0..n).map(shot).collect();
    make(&lib, &home.path("src"), &home.path("state"), &shots);
    save_library(home, &lib.canonicalize().unwrap());
    lib
}

/// The view by date, with one photo of [`new_photos`] in each row. A few photos then fill more than the window.
fn by_date(home: &Home) {
    use vernicia_core::settings::{GridView, load, save};
    let mut s = load(&home.settings()).settings;
    s.grid_view = GridView::ByDate;
    save(&home.settings(), &s).unwrap();
}

/// The label of the photo `i` of [`new_photos`].
fn photo(i: usize) -> String {
    format!("Photo, 2024-05-{:02}", 17 - i)
}

/// Waits until the row has exactly these selected choices.
async fn wait_row(a11y: &AccessibilityConnection, want: &[&str]) {
    let end = Instant::now() + DEADLINE;
    loop {
        let have = checked(a11y).await;
        if have.len() == want.len() && want.iter().all(|w| have.iter().any(|h| h == w)) {
            return;
        }
        assert!(Instant::now() < end, "{have:?} and not {want:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until the grid has the photos `want`, in any order.
async fn wait_photos(a11y: &AccessibilityConnection, want: &[usize]) {
    let mut want: Vec<_> = want.iter().map(|&i| photo(i)).collect();
    want.sort();
    wait_for(a11y, &format!("{want:?}"), |n| {
        (cells(n) == want).then_some(())
    })
    .await;
}

/// Waits until the viewer shows the photo `i`.
async fn wait_open(a11y: &AccessibilityConnection, i: usize) {
    let name = format!("{i:02}.jpg");
    wait_for(a11y, &name, |n| {
        let mut all = n.iter();
        all.any(|n| n.role == Role::Image && n.name.contains(&name))
            .then_some(())
    })
    .await;
}

/// Waits until a photo has the focus.
async fn wait_grid_focus(a11y: &AccessibilityConnection) {
    let end = Instant::now() + DEADLINE;
    loop {
        let now = focused(a11y).await;
        let photo = |(n, r): &(String, Role)| *r == Role::TableCell && n.starts_with("Photo, ");
        if now.iter().any(photo) {
            return;
        }
        assert!(Instant::now() < end, "the focus is at {now:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The object with the focus: the two buttons have the same name.
async fn focused_path(a11y: &AccessibilityConnection) -> Option<String> {
    for n in app_tree(a11y).await {
        let state = n.proxy.get_state().await;
        if state.is_ok_and(|s| s.contains(State::Focused)) {
            return Some(n.proxy.inner().path().to_string());
        }
    }
    None
}

async fn ctrl_a(keys: &Keys<'_>) {
    keys.send(key::CONTROL_L, "", KeySynthType::Press).await;
    keys.press(38).await;
    keys.send(key::CONTROL_L, "", KeySynthType::Release).await;
}

fn has_clear(n: &[Node<'_>]) -> bool {
    has(n, CLEAR, Role::Button)
}

/// IT-VIEW-017: the keyboard sets the order and the filter. *Oldest* turns the grid and the viewer around. A look takes no
/// photo out of the filter before the next list. A delete of the full selection takes only the photos that show. The filter
/// and the order stay after the delete, its undo and an import. The empty grid tells it and has the button. After a restart, the
/// order is the same and the filter is off.
#[test]
fn the_filter_and_the_order_of_the_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-library-row");
    let lib = new_photos(&home, 5);
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, &[0, 1, 2, 3, 4]).await;
        wait_row(a11y, &["All", "Newest"]).await;
        let nodes = app_tree(a11y).await;
        for name in ["Filter", "Order"] {
            assert!(nodes.iter().any(|n| n.name == name), "no group {name}");
        }
        assert!(!has_clear(&nodes));
        // The settings of the view take the place of the row, and only the page Library has one.
        press(a11y, "View", Role::ToggleButton).await;
        wait_row(
            a11y,
            &["Continuous", "Month Bands", "Slide", "Normal", "On"],
        )
        .await;
        press(a11y, "View", Role::ToggleButton).await;
        wait_row(a11y, &["All", "Newest"]).await;
        press(a11y, "Map", Role::PageTab).await;
        wait_row(a11y, &[]).await;
        press(a11y, "Library", Role::PageTab).await;
        wait_row(a11y, &["All", "Newest"]).await;

        choose(a11y, keys, ORDER, "Oldest").await;
        let name = "Photos and videos by date, oldest first";
        wait_for(a11y, name, |n| {
            n.iter().any(|n| n.name == name).then_some(())
        })
        .await;
        // The first photo of the grid, and the next one.
        click(a11y, &format!("{}{UNSEEN}", photo(4)), Role::Image).await;
        keys.press(key::HOME).await;
        keys.press(key::RETURN).await;
        wait_open(a11y, 4).await;
        keys.press(key::RIGHT).await;
        wait_open(a11y, 3).await;
        keys.press(key::ESCAPE).await;
        wait_photos(a11y, &[0, 1, 2, 3, 4]).await;

        choose(a11y, keys, FILTER, "New").await;
        wait_photos(a11y, &[0, 1, 2]).await;
        wait_for(a11y, CLEAR, |n| has_clear(n).then_some(())).await;
        click(a11y, &format!("{}{UNSEEN}", photo(2)), Role::Image).await;
        keys.press(key::RETURN).await;
        wait_open(a11y, 2).await;
        keys.press(key::ESCAPE).await;
        wait_grid_focus(a11y).await;
        wait_photos(a11y, &[0, 1, 2]).await;
        let looks = full_cells(&app_tree(a11y).await);
        assert_eq!(looks.iter().filter(|c| !c.ends_with(UNSEEN)).count(), 1);

        ctrl_a(keys).await;
        wait_label(a11y, "3 items selected").await;
        keys.press(key::DELETE).await;
        wait_label(a11y, EMPTY).await;
        wait_row(a11y, &["New", "Oldest"]).await;
        assert_eq!(library_count(&lib), 2, "the photos that did not show");
        // The button of the page and the one of the row.
        let clear = |n: &[Node<'_>]| {
            let own = |n: &&Node| n.name == CLEAR && n.role == Role::Button;
            n.iter().filter(own).count() == 2
        };
        wait_for(a11y, "the buttons", |n| clear(n).then_some(())).await;
        press(a11y, "Undo", Role::Button).await;
        wait_photos(a11y, &[0, 1]).await;
        wait_row(a11y, &["New", "Oldest"]).await;

        let src = home.path("more");
        fs::create_dir_all(&src).unwrap();
        fs::write(
            src.join("x.jpg"),
            fixture_photo(9, 90, "2024:05:12 12:00:00", None),
        )
        .unwrap();
        open_in_app(&home, &[&src]);
        press_when_there(a11y, "Import").await;
        wait_label(a11y, "Imported: 1. ").await;
        press_when_there(a11y, "Close Report").await;
        wait_photos(a11y, &[0, 1, 5]).await;
        wait_row(a11y, &["New", "Oldest"]).await;

        back(&home, a11y).await;
        press(a11y, CLEAR, Role::Button).await;
        wait_photos(a11y, &[0, 1, 2, 3, 4, 5]).await;
        wait_row(a11y, &["All", "Oldest"]).await;
        assert!(!has_clear(&app_tree(a11y).await));
        choose(a11y, keys, FILTER, "New").await;
        wait_photos(a11y, &[0, 1, 5]).await;
        // The key Space on the button leaves the focus in the row.
        keys.tab_to(a11y, CLEAR, Role::Button).await;
        keys.press(key::SPACE).await;
        wait_for_focus(a11y, "All").await;
        wait_photos(a11y, &[0, 1, 2, 3, 4, 5]).await;
        choose(a11y, keys, FILTER, "New").await;
        wait_photos(a11y, &[0, 1, 5]).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        wait_photos(a11y, &[0, 1, 2, 3, 4, 5]).await;
        wait_row(a11y, &["All", "Oldest"]).await;
    });
}

/// VIEW-017: until the first list of the new photos is there, the grid shows each photo. No command works on them, also not
/// a drag and *Mark as Seen*. Control: they work before and after. With no new photo, the offer for a library with a
/// damaged database shows all the same (LIB-048).
#[test]
fn a_filter_with_no_list_yet_stops_the_commands() {
    const MARK: &str = "Mark as Seen";
    const COMMANDS: [&str; 4] = ["cast", "lock-pictures", "open-location", "trash"];
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-library-row-wait");
    let lib = new_photos(&home, 4);
    let fake = Fake::new(&home);
    fake.install("");
    let hold = Hold::new(&home);
    let (var, dir) = hold.env();
    let _app = home.start_env(&[], &[("PATH", &*fake.0), (var, Path::new(dir))]);
    let on = || {
        let mut all = enabled();
        all.retain(|a| COMMANDS.contains(&a.as_str()));
        all
    };
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, &[0, 1, 2, 3]).await;
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        // The only selected photo gets a look.
        let seen = |n: &[Node<'_>]| full_cells(n).contains(&photo(0)).then_some(());
        wait_for(a11y, "the look", seen).await;
        assert_eq!(on(), COMMANDS);
        let menu = async || {
            keys.press(key::MENU).await;
            let items = photo_menu(a11y).await;
            keys.press(key::ESCAPE).await;
            wait_grid_focus(a11y).await;
            items.iter().any(|i| i == MARK)
        };

        hold.set("unseen");
        press(a11y, "New", Role::RadioButton).await;
        hold.reached("unseen");
        assert_eq!(on(), [""; 0]);
        ctrl_a(keys).await;
        wait_label(a11y, "4 items selected").await;
        keys.press(key::DELETE).await;
        assert!(!menu().await, "a command of the menu");
        let from = middle(a11y, &photo(1)).await;
        let out = home.path("dropped");
        let ruler = (30, 300);
        let _target = target(&out);
        drag(a11y, from, ruler).await;
        assert_eq!(on(), [""; 0]);
        wait_photos(a11y, &[0, 1, 2, 3]).await;
        assert_eq!(library_count(&lib), 4);
        assert_eq!(fs::read_to_string(&out).unwrap(), "shown\n");

        // The list closes the full screen that the grid opened. After it, the full screen goes back to the filtered grid.
        back(&home, a11y).await;
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        keys.press(F).await;
        wait_open(a11y, 0).await;
        wait_button(a11y, EXIT, true).await;
        hold.go("unseen");
        wait_photos(a11y, &[1, 2, 3]).await;
        wait_row(a11y, &["New", "Newest"]).await;
        wait_button(a11y, EXIT, false).await;
        wait_grid_focus(a11y).await;
        keys.press(key::HOME).await;
        keys.press(F).await;
        wait_open(a11y, 1).await;
        wait_row(a11y, &[]).await;
        keys.press(F).await;
        wait_photos(a11y, &[1, 2, 3]).await;
        wait_row(a11y, &["New", "Newest"]).await;
        wait_grid_focus(a11y).await;
        click(a11y, &format!("{}{UNSEEN}", photo(2)), Role::Image).await;
        ctrl_a(keys).await;
        wait_label(a11y, "3 items selected").await;
        assert!(menu().await);
        let from = middle(a11y, &photo(1)).await;
        // The main window is above the first target now.
        let _target = target(&out);
        drag(a11y, from, ruler).await;
        assert_eq!(dropped(&out).1.len(), 3);
        back(&home, a11y).await;
        keys.press(key::DELETE).await;
        wait_label(a11y, EMPTY).await;
        assert_eq!(library_count(&lib), 1);

        let other = home.path("other/.vernicia");
        fs::create_dir_all(&other).unwrap();
        // With one child only, the dialog completes the path to this child.
        fs::create_dir(home.path("other/photos")).unwrap();
        fs::write(other.join("vernicia.db"), [7; 9000]).unwrap();
        open_preferences(a11y, keys).await;
        change_library(a11y, keys, other.parent().unwrap()).await;
        wait_for(a11y, "the offer", |n| {
            has(n, "Make a New Database", Role::Button).then_some(())
        })
        .await;
    });
}

/// IT-VIEW-017, VLT-002: a lock takes only the photos that show, and a late list of the new photos shows no locked one. The locked
/// view has no row and its own order. After its close, the filter and the order are the same. When the list of the new photos
/// does not load, each photo shows and the filter is off.
#[test]
fn a_lock_keeps_the_filter_and_takes_no_hidden_photo() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-library-row-lock");
    new_photos(&home, 6);
    lock_first(&home, 1);
    // The photos 1 and 3 have a look.
    with_db(&home, |db| {
        let r = db.reader().unwrap();
        let all = vernicia_core::grid::entries(&r).unwrap();
        let looks = [0, 2].map(|i| (all[i].id, None));
        let seen = db
            .writer()
            .call(move |c| vernicia_core::grid::look(c, &looks));
        seen.recv().unwrap().unwrap();
    });
    let hold = Hold::new(&home);
    let (var, dir) = hold.env();
    let _app = home.start_env(&[], &[(var, Path::new(dir))]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, &[1, 2, 3, 4, 5]).await;
        choose(a11y, keys, ORDER, "Oldest").await;
        choose(a11y, keys, FILTER, "New").await;
        wait_photos(a11y, &[2, 4, 5]).await;
        click(a11y, &format!("{}{UNSEEN}", photo(4)), Role::Image).await;
        wait_label(a11y, "1 item selected").await;
        // This list has the two photos that the lock takes, and it waits with them.
        hold.set("unseen");
        keys.press(key::DELETE).await;
        hold.reached("unseen");
        wait_photos(a11y, &[2, 5]).await;
        ctrl_a(keys).await;
        wait_label(a11y, "2 items selected").await;
        super::vault::choose(a11y, keys, LOCK).await;
        type_password(a11y, keys, PASSWORD).await;
        wait_label(a11y, "Pictures that vernicia locked: 2.").await;
        press_when_there(a11y, "Close").await;
        back(&home, a11y).await;
        wait_label(a11y, EMPTY).await;
        hold.reached("unseen");
        hold.go("unseen");
        // Each look until the end of the reads.
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            assert_eq!(cells(&app_tree(a11y).await), [""; 0]);
            std::thread::sleep(Duration::from_millis(20));
        }
        wait_row(a11y, &["New", "Oldest"]).await;

        open_with(a11y, keys, PASSWORD, 3).await;
        wait_row(a11y, &[]).await;
        let name = "Photos and videos by date, newest first";
        assert!(app_tree(a11y).await.iter().any(|n| n.name == name));
        super::vault::ctrl_l(keys).await;
        wait_label(a11y, EMPTY).await;
        back(&home, a11y).await;
        wait_row(a11y, &["New", "Oldest"]).await;
        // The button of the row, and then the one of the page.
        keys.tab_to(a11y, "New", Role::RadioButton).await;
        keys.tab_to(a11y, CLEAR, Role::Button).await;
        let first = focused_path(a11y).await;
        keys.press(key::TAB).await;
        let end = Instant::now() + DEADLINE;
        while focused_path(a11y).await.is_none_or(|p| Some(p) == first) {
            assert!(Instant::now() < end, "Tab does not leave the row");
            std::thread::sleep(Duration::from_millis(50));
        }
        wait_for_focus(a11y, CLEAR).await;
        keys.press(key::SPACE).await;
        wait_grid_focus(a11y).await;
        wait_photos(a11y, &[1, 3]).await;
        wait_row(a11y, &["All", "Oldest"]).await;

        // The control of the failed read is the first choice of the filter.
        fs::write(home.path("hold/unseen.fails"), "").unwrap();
        press(a11y, "New", Role::RadioButton).await;
        wait_row(a11y, &["All", "Oldest"]).await;
        wait_photos(a11y, &[1, 3]).await;
    });
}

/// The place of the choice *All* in the window: `x`, `y`, and the height.
async fn row_place(a11y: &AccessibilityConnection) -> (i32, i32) {
    let nodes = app_tree(a11y).await;
    let all = nodes
        .iter()
        .find(|n| n.name == "All" && n.role == Role::RadioButton);
    let all = all
        .expect("a hidden row stays in the tree")
        .proxy
        .proxies()
        .await
        .unwrap();
    let all = all.component().await.unwrap();
    let e = all.get_extents(atspi::CoordType::Window).await.unwrap();
    (e.1, e.3)
}

/// Waits until the row shows or is out of the page. `full` is the place of the row that shows.
async fn wait_row_shows(a11y: &AccessibilityConnection, full: (i32, i32), on: bool) {
    let end = Instant::now() + DEADLINE;
    loop {
        let y = row_place(a11y).await.0;
        // A hidden row is above the page by its height, and the choice is a little lower than the row.
        if if on {
            y == full.0
        } else {
            y <= full.0 - full.1
        } {
            return;
        }
        assert!(
            Instant::now() < end,
            "the row is at {y}, shown at {full:?}, and not {on}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// `n` steps of the wheel at a place in the grid.
async fn wheel(a11y: &AccessibilityConnection, (x, y): (i32, i32), event: &str, n: usize) {
    let mouse = DeviceEventControllerProxy::new(a11y.connection())
        .await
        .unwrap();
    mouse.generate_mouse_event(x, y, "abs").await.unwrap();
    for _ in 0..n {
        mouse.generate_mouse_event(x, y, event).await.unwrap();
    }
}

/// The places of the photos that the window shows, when they do not move any more.
async fn still_photos(a11y: &AccessibilityConnection) -> Vec<(String, i32)> {
    let mut last = Vec::new();
    let end = Instant::now() + DEADLINE;
    loop {
        let mut now = Vec::new();
        for n in app_tree(a11y).await {
            if n.role == Role::Image && n.name.starts_with("Photo, ") {
                let c = n.proxy.proxies().await.unwrap().component().await.unwrap();
                let e = c.get_extents(atspi::CoordType::Window).await.unwrap();
                now.push((n.name.replace(", loading", ""), e.1));
            }
        }
        if now == last && !now.is_empty() {
            return now;
        }
        assert!(Instant::now() < end, "the photos move");
        last = now;
        std::thread::sleep(Duration::from_millis(300));
    }
}

const GRID: (i32, i32) = (600, 400);
const DOWN: &str = "b5c";
const UP: &str = "b4c";

/// VIEW-017: a scroll down hides the row and a scroll up brings it back, with the wheel, with the keys and with the date
/// ruler. The row also comes back at the top. The first photo is then below the row.
#[test]
fn the_row_goes_with_a_scroll_down() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-library-row-scroll");
    new_photos(&home, 28);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_label(a11y, &photo(0)).await;
        let full = row_place(a11y).await;
        // The tree also has cells that are not in view, in any order.
        let first = async || {
            let photos = still_photos(a11y).await;
            photos
                .iter()
                .find(|p| p.0.starts_with(&photo(0)))
                .unwrap()
                .1
        };
        let top = first().await;
        assert!(
            (full.0 + full.1..300).contains(&top),
            "the first photo is at {top}, and the row is at {full:?}"
        );

        wheel(a11y, GRID, DOWN, 3).await;
        wait_row_shows(a11y, full, false).await;
        wheel(a11y, GRID, UP, 1).await;
        wait_row_shows(a11y, full, true).await;
        // A wheel over the row scrolls the grid too.
        wheel(a11y, (100, full.0 + full.1 / 2), DOWN, 2).await;
        wait_row_shows(a11y, full, false).await;
        wheel(a11y, GRID, UP, 9).await;
        wait_row_shows(a11y, full, true).await;
        assert_eq!(first().await, top);

        // The keys.
        click(a11y, &format!("{}{UNSEEN}", photo(1)), Role::Image).await;
        keys.press(key::END).await;
        wait_row_shows(a11y, full, false).await;
        keys.press(key::HOME).await;
        wait_row_shows(a11y, full, true).await;
        assert_eq!(first().await, top);

        // The ruler.
        drag(a11y, (30, 200), (30, 500)).await;
        wait_row_shows(a11y, full, false).await;
        drag(a11y, (30, 400), (30, 250)).await;
        wait_row_shows(a11y, full, true).await;
        drag(a11y, (30, 200), (30, 500)).await;
        wait_row_shows(a11y, full, false).await;

        // Another page and back.
        press(a11y, "Map", Role::PageTab).await;
        wait_row(a11y, &[]).await;
        press(a11y, "Library", Role::PageTab).await;
        wait_row(a11y, &["All", "Newest"]).await;
        wait_row_shows(a11y, full, true).await;
    });
}

/// VIEW-017: Tab reaches a hidden row, which then shows with no move of the photos. The row stays while it has the focus.
/// The row does not come when the program scrolls: a delete, or the viewer and back.
#[test]
fn the_keyboard_reaches_a_hidden_row() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-library-row-tab");
    new_photos(&home, 28);
    by_date(&home);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_label(a11y, &photo(0)).await;
        let full = row_place(a11y).await;
        wheel(a11y, GRID, DOWN, 9).await;
        wait_row_shows(a11y, full, false).await;
        let photos = still_photos(a11y).await;
        let shows = |p: &&(String, i32)| (100..400).contains(&p.1);
        let name = photos.iter().find(shows).unwrap().0.replace(UNSEEN, "");
        click(a11y, &name, Role::Image).await;
        wait_label(a11y, "1 item selected").await;
        keys.press(key::RETURN).await;
        wait_for(a11y, "the viewer", |n| {
            has(n, "Back to the Grid", Role::Button).then_some(())
        })
        .await;
        // An open photo has the full page.
        wait_row(a11y, &[]).await;
        keys.press(key::ESCAPE).await;
        wait_grid_focus(a11y).await;
        wait_row_shows(a11y, full, false).await;
        keys.press(key::DELETE).await;
        wait_label(a11y, "Undo").await;
        let before = still_photos(a11y).await;
        wait_row_shows(a11y, full, false).await;

        keys.tab_to(a11y, "All", Role::RadioButton).await;
        wait_row_shows(a11y, full, true).await;
        assert_eq!(still_photos(a11y).await, before);
        wheel(a11y, GRID, DOWN, 2).await;
        assert_ne!(
            still_photos(a11y).await,
            before,
            "control: the grid scrolls"
        );
        assert_eq!(row_place(a11y).await, full);
    });
}

/// VIEW-017: with a hidden row, the status bar tells that the filter is on. Control: not with the filter off.
#[test]
fn the_status_bar_tells_the_filter_of_a_hidden_row() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-library-row-status");
    new_photos(&home, 20);
    by_date(&home);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        wait_label(a11y, "No items selected").await;
        let full = row_place(a11y).await;
        assert!(
            !app_tree(a11y)
                .await
                .iter()
                .any(|n| n.name.contains("New only"))
        );
        press(a11y, "New", Role::RadioButton).await;
        wait_for(a11y, CLEAR, |n| has_clear(n).then_some(())).await;
        wheel(a11y, GRID, DOWN, 3).await;
        wait_row_shows(a11y, full, false).await;
        let text = wait_label(a11y, "New only").await;
        assert_eq!(text, "No items selected · New only");
        press(a11y, CLEAR, Role::Button).await;
        wait_row(a11y, &["All", "Newest"]).await;
        wait_row_shows(a11y, full, true).await;
        assert_eq!(
            wait_label(a11y, "items selected").await,
            "No items selected"
        );
    });
}
