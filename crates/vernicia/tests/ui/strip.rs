//! The series and the versions in the viewer (VIEW-032): the keys, the row of small pictures and the menus.

use vernicia_testkit::library::{Shot, make};

use super::fullscreen::{EXIT, F11, wait_button};
use super::vault::{
    LOCK_AGAIN, PASSWORD, back, lock_first, open_with, select_first, start_logged, wait_cells,
    wait_label,
};
use super::*;

const UP: i32 = 111;
const SERIES: &str = "Show Series";
const MAIN: &str = "Set as Main Picture";
const VERSIONS: &str = "Show Versions";
const OTHERS: &str = "Move All but Main Picture to Trash";

/// The newest photo is a series of four, the next one has three versions, and the last one has neither.
fn photos(home: &Home) -> PathBuf {
    let day = 19_860 * 86_400;
    let shot = |name, capture, seed, burst| Shot {
        name,
        capture,
        seed,
        burst,
    };
    let burst = Some("FIX-1");
    let shots = [
        shot("b1.jpg", day, 0, burst),
        shot("b2.jpg", day + 1, 1, burst),
        shot("b3.jpg", day + 2, 0, burst),
        shot("b4.jpg", day + 3, 1, burst),
        shot("v.jpg", day - 86_400, 0, None),
        shot("v_modified.jpg", day - 86_400, 1, None),
        shot("v_modified_modified.jpg", day - 86_400, 0, None),
        shot("one.jpg", day - 2 * 86_400, 1, None),
    ];
    make(
        &home.path("lib"),
        &home.path("src"),
        &home.path("state"),
        &shots,
    );
    let lib = home.path("lib").canonicalize().unwrap();
    save_library(home, &lib);
    lib
}

/// The names of the small pictures.
fn row(nodes: &[Node<'_>]) -> Vec<String> {
    let cells = nodes.iter().filter(|n| n.role == Role::ToggleButton);
    let names = cells.map(|n| n.name.clone());
    let mut names: Vec<_> = names.filter(|n| n.contains(" of ")).collect();
    names.sort();
    names
}

async fn wait_row(a11y: &AccessibilityConnection, title: &str, n: usize) {
    wait_for(a11y, title, |t| {
        let has_title = t.iter().any(|n| n.name == title);
        ((n == 0 || has_title) && row(t).len() == n).then_some(())
    })
    .await;
}

async fn no_menu(a11y: &AccessibilityConnection) {
    wait_for(a11y, "no menu", |n| {
        n.iter().all(|n| n.role != Role::MenuItem).then_some(())
    })
    .await;
}

/// IT-VIEW-032, IT-VIEW-015: Up and Down, a click and the wheel go through the series and the versions, in the window and on
/// the full screen. Right goes to the next photo. The menus open each of the two, and give the file of a small picture to
/// the file manager. Delete does nothing while another picture than the one of the grid shows. Control: a photo with neither
/// has no row and no command.
#[test]
fn the_viewer_flips_through_a_series_and_the_versions() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-strip");
    let lib = photos(&home);
    let files = library_bytes(&lib);
    let shown = home.path("shown");
    let _app = home.start_env(&[], &[(FILE_MANAGER, shown.as_path())]);
    let wait_shown = |names: &[&str]| {
        let end = Instant::now() + DEADLINE;
        loop {
            let text = std::fs::read_to_string(&shown).unwrap_or_default();
            let now = text.lines().map(|l| l.rsplit('/').next().unwrap());
            if now.eq(names.iter().copied()) {
                return;
            }
            assert!(Instant::now() < end, "{text} is not {names:?}");
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "b1.jpg, full image").await;
        wait_row(a11y, "Series, 1 of 4", 4).await;
        let names = [
            "1 of 4, main picture, b1.jpg",
            "2 of 4, b2.jpg",
            "3 of 4, b3.jpg",
            "4 of 4, b4.jpg",
        ];
        assert_eq!(row(&app_tree(a11y).await), names);
        keys.press(UP).await;
        keys.press(key::DOWN).await;
        wait_label(a11y, "b2.jpg, full image").await;
        wait_row(a11y, "Series, 2 of 4", 4).await;
        keys.press(UP).await;
        wait_label(a11y, "b1.jpg, full image").await;
        click(a11y, names[3], Role::ToggleButton).await;
        wait_label(a11y, "b4.jpg, full image").await;
        // The wheel: up.
        click_with(a11y, names[3], Role::ToggleButton, "b4c").await;
        wait_label(a11y, "b3.jpg, full image").await;
        wait_row(a11y, "Series, 3 of 4", 4).await;

        // The menu of a small picture that does not show.
        click_with(a11y, names[1], Role::ToggleButton, "b3c").await;
        assert_eq!(photo_menu(a11y).await, ["Open", LOCATION, MAIN]);
        press(a11y, LOCATION, Role::MenuItem).await;
        no_menu(a11y).await;
        wait_shown(&["b2.jpg"]);
        wait_label(a11y, "b3.jpg, full image").await;
        // The menu of the picture: the file that shows.
        keys.press(key::MENU).await;
        assert_eq!(photo_menu(a11y).await, [LOCATION, MAIN, SERIES]);
        press(a11y, LOCATION, Role::MenuItem).await;
        no_menu(a11y).await;
        wait_shown(&["b2.jpg", "b3.jpg"]);
        click_with(a11y, names[1], Role::ToggleButton, "b3c").await;
        photo_menu(a11y).await;
        press(a11y, "Open", Role::MenuItem).await;
        wait_label(a11y, "b2.jpg, full image").await;
        no_menu(a11y).await;
        let trash = || gdbus(BUS_WINDOW, "org.gtk.Actions.Describe", &["trash"]);
        assert!(trash().starts_with("((false"), "{}", trash());
        keys.press(key::DELETE).await;

        keys.press(F11).await;
        wait_button(a11y, EXIT, true).await;
        wait_row(a11y, "Series, 2 of 4", 4).await;
        keys.press(key::DOWN).await;
        wait_label(a11y, "b3.jpg, full image").await;
        // A slideshow shows only the photo of the grid.
        press(a11y, "Slideshow", Role::Button).await;
        press_when(a11y, "Pause").await;
        wait_label(a11y, "b1.jpg, full image").await;
        wait_row(a11y, "no row", 0).await;
        press(a11y, "Stop Slideshow", Role::Button).await;
        wait_row(a11y, "Series, 1 of 4", 4).await;
        keys.press(key::ESCAPE).await;
        wait_button(a11y, EXIT, false).await;
        assert!(trash().starts_with("((true"), "control: {}", trash());

        keys.press(key::DOWN).await;
        wait_label(a11y, "b2.jpg, full image").await;
        keys.press(key::RIGHT).await;
        wait_label(a11y, "Photo, v.jpg, full image").await;
        wait_row(a11y, "Versions, 1 of 3", 3).await;
        keys.press(key::DOWN).await;
        wait_label(a11y, "Photo, v_modified.jpg, full image").await;
        let versions = ["v.jpg", "v_modified.jpg", "v_modified_modified.jpg"];
        keys.press(key::MENU).await;
        let menu = [&[LOCATION, VERSIONS], &versions[..]].concat();
        assert_eq!(photo_menu(a11y).await, menu);
        press(a11y, versions[2], Role::MenuItem).await;
        wait_label(a11y, "v_modified_modified.jpg, full image").await;
        wait_row(a11y, "Versions, 3 of 3", 3).await;
        no_menu(a11y).await;
        keys.press(key::MENU).await;
        photo_menu(a11y).await;
        press(a11y, LOCATION, Role::MenuItem).await;
        no_menu(a11y).await;
        wait_shown(&["b2.jpg", "b3.jpg", versions[2]]);

        keys.press(key::RIGHT).await;
        wait_label(a11y, "one.jpg, full image").await;
        wait_row(a11y, "no row", 0).await;
        for code in [key::DOWN, UP] {
            keys.press(code).await;
        }
        keys.press(key::MENU).await;
        assert_eq!(photo_menu(a11y).await, [LOCATION]);
        keys.press(key::ESCAPE).await;
        no_menu(a11y).await;
        wait_label(a11y, "one.jpg, full image").await;
        keys.press(key::ESCAPE).await;

        // The menus of the grid.
        wait_cells(a11y, 3).await;
        let commands = async |want: &[&str]| {
            keys.press(key::MENU).await;
            wait_for(a11y, "the menu", |n| {
                let items = n.iter().filter(|n| n.role == Role::MenuItem);
                let all: BTreeSet<&str> = items.map(|n| n.name.as_str()).collect();
                let new = |n: &&str| n.starts_with("Show") || n.starts_with('v');
                let ready = !all.is_empty();
                (ready && all.into_iter().filter(new).eq(want.iter().copied())).then_some(())
            })
            .await;
        };
        commands(&[]).await;
        keys.press(key::ESCAPE).await;
        no_menu(a11y).await;
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        commands(&[SERIES]).await;
        press(a11y, SERIES, Role::MenuItem).await;
        wait_label(a11y, "b1.jpg, full image").await;
        wait_row(a11y, "Series, 1 of 4", 4).await;
        keys.press(key::RIGHT).await;
        wait_row(a11y, "Versions, 1 of 3", 3).await;
        keys.press(key::ESCAPE).await;
        wait_cells(a11y, 3).await;
        commands(&[&[VERSIONS], &versions[..]].concat()).await;
        press(a11y, "v_modified.jpg", Role::MenuItem).await;
        wait_label(a11y, "Photo, v_modified.jpg, full image").await;
        wait_row(a11y, "Versions, 2 of 3", 3).await;
    });
    assert!(library_bytes(&lib) == files, "a file changed");
}

async fn press_when(a11y: &AccessibilityConnection, name: &str) {
    wait_button(a11y, name, true).await;
    press(a11y, name, Role::Button).await;
}

/// IT-VIEW-032, VLT-023, VLT-025: the locked view flips in the same way. Its menus give no file location, its log has no name
/// of a file, and its close takes the row away.
#[test]
fn the_locked_view_flips_and_gives_no_location() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-strip-locked");
    photos(&home);
    lock_first(&home, 2);
    let (_app, log) = start_logged(&home, &[]);
    block_on(async {
        let a11y = &connect().await;
        wait_cells(a11y, 1).await;
        let keys = &Keys::new(a11y).await;
        open_with(a11y, keys, PASSWORD, 2).await;
        back(&home, a11y).await;
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "b1.jpg, full image").await;
        wait_row(a11y, "Series, 1 of 4", 4).await;
        for name in ["b2.jpg", "b3.jpg"] {
            keys.press(key::DOWN).await;
            wait_label(a11y, &format!("{name}, full image")).await;
        }
        wait_button(a11y, MAIN, false).await;
        wait_button(a11y, OTHERS, false).await;
        keys.press(key::MENU).await;
        assert_eq!(photo_menu(a11y).await, [SERIES]);
        keys.press(key::ESCAPE).await;
        no_menu(a11y).await;
        click_with(a11y, "2 of 4, b2.jpg", Role::ToggleButton, "b3c").await;
        assert_eq!(photo_menu(a11y).await, ["Open"]);
        press(a11y, "Open", Role::MenuItem).await;
        wait_label(a11y, "b2.jpg, full image").await;
        no_menu(a11y).await;
        keys.press(key::RIGHT).await;
        wait_row(a11y, "Versions, 1 of 3", 3).await;
        keys.press(key::MENU).await;
        let menu = photo_menu(a11y).await;
        assert!(
            menu.contains(&VERSIONS.into()) && !menu.contains(&LOCATION.into()),
            "{menu:?}"
        );
        press(a11y, "v_modified.jpg", Role::MenuItem).await;
        wait_label(a11y, "Photo, v_modified.jpg, full image").await;
        press(a11y, LOCK_AGAIN, Role::Button).await;
        wait_cells(a11y, 1).await;
        wait_row(a11y, "no row", 0).await;
        let nodes = app_tree(a11y).await;
        assert!(
            nodes.iter().all(|n| !n.name.contains(".jpg")),
            "a name stays"
        );
    });
    let log = std::fs::read_to_string(log).unwrap();
    assert!(!log.contains(".jpg"), "{log}");
}

/// IT-VIEW-032: *Set as Main Picture* in the menu of the picture, in the menu of a small picture, in the file details and on the
/// full screen. The viewer stays open at its picture. The grid opens the series with the new main picture, also after a
/// restart. No file changes. Control: the main picture has no such command.
#[test]
fn a_picture_becomes_the_main_one_of_its_series() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-strip-main");
    let lib = photos(&home);
    let files = library_bytes(&lib);
    let app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "b1.jpg, full image").await;
        wait_row(a11y, "Series, 1 of 4", 4).await;
        wait_button(a11y, MAIN, false).await;
        for name in ["b2.jpg", "b3.jpg"] {
            keys.press(key::DOWN).await;
            wait_label(a11y, &format!("{name}, full image")).await;
        }
        let main = async |cell: &str| {
            wait_for(a11y, cell, |n| {
                let main = |c: &&String| c.contains("main picture");
                row(n).iter().filter(main).eq([cell]).then_some(())
            })
            .await;
        };
        main("1 of 4, main picture, b1.jpg").await;
        wait_button(a11y, MAIN, true).await;
        keys.press(key::MENU).await;
        photo_menu(a11y).await;
        press(a11y, MAIN, Role::MenuItem).await;
        main("3 of 4, main picture, b3.jpg").await;
        wait_button(a11y, MAIN, false).await;
        no_menu(a11y).await;
        wait_label(a11y, "b3.jpg, full image").await;
        keys.press(key::MENU).await;
        assert_eq!(photo_menu(a11y).await, [LOCATION, SERIES]);
        keys.press(key::ESCAPE).await;
        no_menu(a11y).await;

        click_with(a11y, "2 of 4, b2.jpg", Role::ToggleButton, "b3c").await;
        photo_menu(a11y).await;
        press(a11y, MAIN, Role::MenuItem).await;
        main("2 of 4, main picture, b2.jpg").await;
        wait_label(a11y, "b3.jpg, full image").await;
        no_menu(a11y).await;
        press_when(a11y, MAIN).await;
        main("3 of 4, main picture, b3.jpg").await;

        keys.press(F11).await;
        wait_button(a11y, EXIT, true).await;
        keys.press(UP).await;
        wait_label(a11y, "b2.jpg, full image").await;
        keys.press(key::MENU).await;
        photo_menu(a11y).await;
        press(a11y, MAIN, Role::MenuItem).await;
        main("2 of 4, main picture, b2.jpg").await;
        no_menu(a11y).await;
        wait_button(a11y, EXIT, true).await;
        keys.press(key::ESCAPE).await;
        wait_button(a11y, EXIT, false).await;
        keys.press(key::RIGHT).await;
        wait_row(a11y, "Versions, 1 of 3", 3).await;
        keys.press(key::ESCAPE).await;
        wait_cells(a11y, 3).await;
        keys.press(key::HOME).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "b2.jpg, full image").await;
        wait_row(a11y, "Series, 2 of 4", 4).await;
    });
    drop(app);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "b2.jpg, full image").await;
        wait_row(a11y, "Series, 2 of 4", 4).await;
    });
    assert!(library_bytes(&lib) == files, "a file changed");
}

/// IT-VIEW-032: the button for the other pictures, while a frame shows that is not the main picture. Frames 1, 2 and 4 go to the
/// trash with one message and no question. The viewer then shows frame 3, which is the main picture, with no row. The Undo of the
/// message and Ctrl+Z bring the series back with this main picture. Controls: a photo with no series has no button, and the
/// library is as before after the Undo.
#[test]
fn the_other_pictures_of_a_series_go_to_the_trash() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-strip-others");
    let lib = photos(&home);
    let files = library_bytes(&lib);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_row(a11y, "Series, 1 of 4", 4).await;
        wait_button(a11y, OTHERS, true).await;
        for name in ["b2.jpg", "b3.jpg"] {
            keys.press(key::DOWN).await;
            wait_label(a11y, &format!("{name}, full image")).await;
        }
        press_when(a11y, MAIN).await;
        wait_button(a11y, MAIN, false).await;
        for undo in ["the button", "the keys"] {
            keys.press(key::DOWN).await;
            wait_label(a11y, "b4.jpg, full image").await;
            press_when(a11y, OTHERS).await;
            wait_label(a11y, "3 items moved to the trash").await;
            wait_label(a11y, "Photo, b3.jpg, full image").await;
            wait_row(a11y, "no row", 0).await;
            wait_button(a11y, OTHERS, false).await;
            assert_eq!(trashed(&lib), ["b1.jpg", "b2.jpg", "b4.jpg"]);
            let left = library_bytes(&lib);
            let names = left.keys().filter_map(|p| p.file_name()?.to_str());
            let series: Vec<&str> = names.filter(|n| n.starts_with('b')).collect();
            assert_eq!(series, ["b3.jpg"]);
            match undo {
                "the button" => press_when(a11y, "Undo").await,
                _ => super::events::ctrl_z(keys).await,
            }
            wait_label(a11y, "3 items restored").await;
            wait_label(a11y, "Photo, b3.jpg, full image").await;
            wait_row(a11y, "Series, 3 of 4", 4).await;
            let cells = row(&app_tree(a11y).await);
            assert_eq!(cells[2], "3 of 4, main picture, b3.jpg");
            assert_eq!(trashed(&lib), [""; 0]);
        }
        keys.press(key::RIGHT).await;
        wait_row(a11y, "Versions, 1 of 3", 3).await;
        wait_button(a11y, OTHERS, false).await;
        keys.press(key::ESCAPE).await;
        wait_cells(a11y, 3).await;
    });
    assert!(library_bytes(&lib) == files, "a file changed");
}

/// LIB-046: *Split Series* and *Make Series* in the menu on the pictures, each with its undo: the button of the message, and Ctrl+Z.
/// Controls: a photo in no series has none of the two, and only two selected pictures can become a series. VIEW-017: the row of
/// the library is not there while a photo is open. No file changes.
#[test]
fn a_series_splits_and_comes_back() {
    const SPLIT: &str = "Split Series";
    const MAKE: &str = "Make Series";
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-strip-split");
    let lib = photos(&home);
    let files = library_bytes(&lib);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        let menu = async |want: &[&str]| {
            keys.press(key::MENU).await;
            wait_for(a11y, "the two commands", |n| {
                let on = |c: &&str| has(n, c, Role::MenuItem);
                let open = has(n, "Open", Role::MenuItem);
                (open && [MAKE, SPLIT].iter().filter(|c| on(c)).eq(want)).then_some(())
            })
            .await;
        };
        menu(&[SPLIT]).await;
        press(a11y, SPLIT, Role::MenuItem).await;
        wait_cells(a11y, 6).await;
        wait_label(a11y, "The series is split").await;
        press_when(a11y, "Undo").await;
        wait_cells(a11y, 3).await;
        wait_label(a11y, "The series are as before").await;

        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        keys.press(key::RIGHT).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        wait_label(a11y, "2 items selected").await;
        menu(&[MAKE, SPLIT]).await;
        press(a11y, MAKE, Role::MenuItem).await;
        wait_cells(a11y, 2).await;
        wait_label(a11y, "Series of 5 pictures").await;
        keys.press(key::HOME).await;
        keys.press(key::RETURN).await;
        wait_for(a11y, "five pictures and no row of the library", |n| {
            let library = n.iter().any(|n| n.name == "Oldest");
            (row(n).len() == 5 && !library).then_some(())
        })
        .await;
        keys.press(key::ESCAPE).await;
        wait_cells(a11y, 2).await;
        wait_for(a11y, "the row of the library", |n| {
            n.iter().any(|n| n.name == "Oldest").then_some(())
        })
        .await;
        super::events::ctrl_z(keys).await;
        wait_cells(a11y, 3).await;
        keys.press(key::HOME).await;
        keys.press(key::RIGHT).await;
        keys.press(key::RIGHT).await;
        menu(&[]).await;
    });
    assert!(library_bytes(&lib) == files, "a file changed");
}

/// IT-VIEW-032: a photo with a series and versions. The name of the row follows the kind, also at the same place.
#[test]
fn the_row_has_the_name_of_its_kind() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-strip-kind");
    let shot = |name, capture, seed| Shot {
        name,
        capture,
        seed,
        burst: Some("FIX-1"),
    };
    let day = 19_860 * 86_400;
    let shots = [
        shot("b1.jpg", day, 0),
        shot("b1_modified.jpg", day, 1),
        shot("b2.jpg", day + 1, 0),
    ];
    make(
        &home.path("lib"),
        &home.path("src"),
        &home.path("state"),
        &shots,
    );
    save_library(&home, &home.path("lib").canonicalize().unwrap());
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 1).await;
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_row(a11y, "Series, 1 of 2", 2).await;
        for (command, title) in [(VERSIONS, "Versions, 1 of 2"), (SERIES, "Series, 1 of 2")] {
            keys.press(key::MENU).await;
            photo_menu(a11y).await;
            press(a11y, command, Role::MenuItem).await;
            wait_row(a11y, title, 2).await;
            no_menu(a11y).await;
        }
    });
}
