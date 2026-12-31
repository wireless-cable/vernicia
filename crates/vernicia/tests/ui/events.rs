//! The groups of the last imports on the Events page (EVT-030, EVT-031).

use vernicia_testkit::library::{Shot, make};
use vernicia_viewmodel::events::{import_title, pictures};

use super::fullscreen::{EXIT, F, F11, wait_button};
use super::vault::{back, press_when_there, wait_label, with_db};
use super::*;

/// 1 December 2025, 12:00. Each fixture import starts one day after the one before.
const START: i64 = 1_764_590_400_000;
const DAY: i64 = 86_400_000;

/// Imports with `new` new photos each, and with the photos of the imports before.
fn imports(home: &Home, new: &[usize]) -> PathBuf {
    let lib = home.path("lib");
    let mut shots: Vec<Shot> = Vec::new();
    for (n, count) in new.iter().enumerate() {
        for _ in 0..*count {
            let i = shots.len();
            shots.push(Shot {
                name: format!("{i:03}.jpg").leak(),
                capture: (19_000 + i as i64) * 86_400,
                seed: i as u32 / 120 % 2,
                burst: None,
            });
        }
        let r = make(
            &lib,
            &home.path(&format!("src{n}")),
            &home.path("state"),
            &shots,
        );
        assert_eq!(r.counts().imported, *count);
    }
    save_library(home, &lib.canonicalize().unwrap());
    with_db(home, |db| {
        let q = "UPDATE import_group SET started_ts = ?1 + ?2 * id";
        let done = db
            .writer()
            .call(move |c| c.execute(q, [START, DAY]).unwrap());
        done.recv().unwrap();
    });
    lib
}

/// The accessible name of the group of the import `n` with `count` pictures.
fn group(n: i64, count: u64) -> String {
    format!("{}, {}", import_title(START + DAY * n), pictures(count))
}

/// The names of the objects, in their order: the tree has the last child first.
fn objects(n: &[Node<'_>]) -> Vec<String> {
    let all = n.iter().rev().filter(|n| n.role == Role::TableCell);
    let names = all.map(|n| n.name.clone());
    names.filter(|n| !n.starts_with("Photo, ")).collect()
}

async fn wait_objects(a11y: &AccessibilityConnection, want: &[String]) {
    let end = Instant::now() + DEADLINE;
    loop {
        let now = objects(&app_tree(a11y).await);
        if now == want {
            return;
        }
        assert!(Instant::now() < end, "{now:?} is not {want:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

async fn wait_photos(a11y: &AccessibilityConnection, n: usize) {
    wait_for(a11y, &format!("{n} photos"), |t| {
        (cells(t).len() == n && objects(t).is_empty()).then_some(())
    })
    .await;
}

/// Waits until the object or the photo with `part` in its name has the focus.
async fn wait_on(a11y: &AccessibilityConnection, part: &str) {
    let end = Instant::now() + DEADLINE;
    loop {
        let now = focused(a11y).await;
        if now
            .iter()
            .any(|(n, r)| *r == Role::TableCell && n.contains(part))
        {
            return;
        }
        assert!(Instant::now() < end, "{part} has no focus: {now:?}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Alt+2 is the page.
async fn events(keys: &Keys<'_>) {
    keys.send(key::ALT_L, "", KeySynthType::Press).await;
    keys.press(11).await;
    keys.send(key::ALT_L, "", KeySynthType::Release).await;
}

/// Alt+2, then Tab to the object *Imports* and Enter.
async fn open_imports(a11y: &AccessibilityConnection, keys: &Keys<'_>, n: usize) {
    let s = if n == 1 { "" } else { "s" };
    let name = format!("Imports, {n} import{s}");
    events(keys).await;
    wait_objects(a11y, std::slice::from_ref(&name)).await;
    keys.tab_to(a11y, &name, Role::TableCell).await;
    keys.press(key::RETURN).await;
}

pub(super) async fn ctrl_z(keys: &Keys<'_>) {
    keys.send(key::CONTROL_L, "", KeySynthType::Press).await;
    keys.press(52).await;
    keys.send(key::CONTROL_L, "", KeySynthType::Release).await;
}

/// IT-EVT-030: 21 imports with one new photo each, then one with duplicates only. The page has the last 20, newest first, the
/// first one is gone, and the library has all 21 photos. It is the same after a restart. Control: a library with no group has no
/// object.
#[test]
fn the_events_page_has_the_last_20_imports() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-events-20");
    let mut new = [1; 22];
    new[21] = 0;
    let lib = imports(&home, &new);
    let want: Vec<String> = (2..=21).rev().map(|n| group(n, 1)).collect();
    for _ in 0..2 {
        let _app = home.start();
        block_on(async {
            let a11y = &connect().await;
            let keys = &Keys::new(a11y).await;
            wait_for(a11y, "the photos", |n| (!cells(n).is_empty()).then_some(())).await;
            open_imports(a11y, keys, 20).await;
            wait_objects(a11y, &want).await;
            wait_label(a11y, "The last 20 imports").await;
        });
    }
    assert_eq!(library_count(&lib), 21);
    with_db(&home, |db| {
        let q = "DELETE FROM import_group_item; DELETE FROM import_group";
        db.writer()
            .call(move |c| c.execute_batch(q).unwrap())
            .recv()
            .unwrap();
    });
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_for(a11y, "the photos", |n| (!cells(n).is_empty()).then_some(())).await;
        events(keys).await;
        wait_label(a11y, "No events yet.").await;
        assert_eq!(objects(&app_tree(a11y).await), [""; 0]);
    });
}

/// IT-EVT-030, IT-EVT-031 (the keyboard): a group opens to its photos with the viewer and the trash. A photo in the trash leaves
/// it, and *Undo* brings it back. A group with no photo left goes, and the page then shows the imports. Escape goes up one step,
/// and the focus is where it was. A new import comes first with the page open.
#[test]
fn a_group_opens_and_follows_its_pictures() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-events-open");
    imports(&home, &[1, 3, 2]);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, 6).await;
        open_imports(a11y, keys, 3).await;
        let all = [group(3, 2), group(2, 3), group(1, 1)];
        wait_objects(a11y, &all).await;
        wait_on(a11y, &all[0]).await;
        keys.press(key::RIGHT).await;
        wait_on(a11y, &all[1]).await;
        keys.press(key::RETURN).await;
        wait_photos(a11y, 3).await;
        wait_label(a11y, "Import of ").await;
        wait_label(a11y, "3 pictures").await;
        // The keys work on the photos with no Tab or click.
        wait_on(a11y, "Photo").await;
        keys.press(key::RIGHT).await;
        wait_label(a11y, "1 item selected").await;

        // Escape first clears the selection and stays at the photos.
        keys.press(key::ESCAPE).await;
        wait_label(a11y, "No items selected").await;
        wait_photos(a11y, 3).await;
        wait_on(a11y, "Photo").await;
        // Also with the focus on the button before the photos.
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        keys.tab_to(a11y, "Imports", Role::Button).await;
        keys.press(key::ESCAPE).await;
        wait_label(a11y, "No items selected").await;
        wait_photos(a11y, 3).await;
        keys.press(key::TAB).await;
        wait_on(a11y, "Photo").await;

        // The viewer, and Escape one step at a time.
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "003.jpg, full image").await;
        keys.press(key::RIGHT).await;
        wait_label(a11y, "002.jpg, full image").await;
        // SET-007: the settings of the look open and close over the photo, and they go with it.
        let settings = ["Continuous", "Month Bands", "Slide", "Normal", "On"];
        for shown in [&settings[..], &[], &settings] {
            press(a11y, "View", Role::ToggleButton).await;
            wait_chosen(a11y, shown).await;
            wait_label(a11y, "002.jpg, full image").await;
        }
        keys.press(key::ESCAPE).await;
        wait_chosen(a11y, &[]).await;
        wait_photos(a11y, 3).await;
        wait_on(a11y, "Photo").await;

        // The trash and back.
        keys.press(key::HOME).await;
        keys.press(key::DELETE).await;
        wait_photos(a11y, 2).await;
        wait_label(a11y, "2 pictures").await;
        ctrl_z(keys).await;
        wait_photos(a11y, 3).await;
        wait_label(a11y, "3 pictures").await;
        press(a11y, "Imports", Role::Button).await;
        wait_objects(a11y, &all).await;
        wait_on(a11y, &all[1]).await;

        // The only photo of a group.
        keys.press(key::RIGHT).await;
        wait_on(a11y, &all[2]).await;
        keys.press(key::RETURN).await;
        wait_photos(a11y, 1).await;
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        keys.press(key::DELETE).await;
        wait_objects(a11y, &all[..2]).await;
        wait_on(a11y, &all[1]).await;
        ctrl_z(keys).await;
        wait_objects(a11y, &all).await;

        let src = home.path("more");
        std::fs::create_dir_all(&src).unwrap();
        let photo = fixture_photo(5, 80, "2024:05:01 10:00:00", None);
        std::fs::write(src.join("new.jpg"), photo).unwrap();
        open_in_app(&home, &[&src]);
        press_when_there(a11y, "Import").await;
        press_when_there(a11y, "Close Report").await;
        back(&home, a11y).await;
        let new = wait_for(a11y, "the new group", |n| {
            Some(objects(n)).filter(|o| o.len() == 4)
        })
        .await;
        assert!(
            new[0].ends_with(", 1 picture") && new[1..] == all,
            "{new:?}"
        );
        keys.press(key::ESCAPE).await;
        wait_objects(a11y, &["Imports, 4 imports".to_owned()]).await;
        wait_on(a11y, "Imports, 4 imports").await;
    });
}

/// IT-VIEW-027, IT-VIEW-030: the photos of an import have the keys of the full screen and the slider of the zoom too.
#[test]
fn a_photo_of_a_group_has_the_full_screen_and_the_slider() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-events-full");
    imports(&home, &[1, 3]);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, 4).await;
        open_imports(a11y, keys, 2).await;
        wait_on(a11y, &group(2, 3)).await;
        keys.press(key::RETURN).await;
        wait_photos(a11y, 3).await;
        wait_on(a11y, "Photo").await;
        // The first key only selects the photo with the focus.
        keys.press(key::RIGHT).await;
        keys.press(key::RIGHT).await;
        for code in [F, F11] {
            keys.press(code).await;
            wait_button(a11y, EXIT, true).await;
            wait_label(a11y, "2 of 3").await;
            keys.press(code).await;
            wait_button(a11y, EXIT, false).await;
            wait_photos(a11y, 3).await;
            wait_on(a11y, "Photo").await;
        }
        shown_size(a11y, "100 %").await;
        assert!(!has(&app_tree(a11y).await, "Zoom", Role::Slider), "a grid");
        keys.press(key::RETURN).await;
        wait_label(a11y, "002.jpg, full image").await;
        wait_for(a11y, "the slider", |n| {
            (has(n, "Zoom", Role::Slider) && !has(n, SIZE, Role::Slider)).then_some(())
        })
        .await;
    });
}

/// IT-EVT-030, VLT-002: a photo that goes into a lock from its open group leaves it. The
/// group does not tell that a photo is missing, and the database has no row of it.
#[test]
fn a_locked_photo_leaves_its_open_group() {
    use super::vault::{LOCK, PASSWORD, choose, lock_first, type_password};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-events-lock");
    imports(&home, &[1, 3]);
    lock_first(&home, 1);
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, 3).await;
        open_imports(a11y, keys, 2).await;
        // The photo that was in the lock before the start is not in the count.
        wait_objects(a11y, &[group(2, 2), group(1, 1)]).await;
        wait_on(a11y, &group(2, 2)).await;
        keys.press(key::RETURN).await;
        wait_photos(a11y, 2).await;
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        choose(a11y, keys, LOCK).await;
        type_password(a11y, keys, PASSWORD).await;
        wait_label(a11y, "Pictures that vernicia locked: 1.").await;
        press_when_there(a11y, "Close").await;
        back(&home, a11y).await;
        wait_photos(a11y, 1).await;
        wait_label(a11y, "1 picture").await;
        // The focus was on the locked photo.
        wait_on(a11y, "Photo").await;
        keys.press(key::ESCAPE).await;
        wait_objects(a11y, &[group(2, 1), group(1, 1)]).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    with_db(&home, |db| {
        let r = db.reader().unwrap();
        let q = "SELECT count(*) FROM import_group_item";
        let n: i64 = r.query_row(q, [], |r| r.get(0)).unwrap();
        assert_eq!(n, 2);
    });
}

/// Locks the first photo of the grid that has the focus.
async fn lock_one(home: &Home, a11y: &AccessibilityConnection, keys: &Keys<'_>) {
    use super::vault::{LOCK, PASSWORD, choose, type_password};
    keys.press(key::HOME).await;
    wait_label(a11y, "1 item selected").await;
    choose(a11y, keys, LOCK).await;
    type_password(a11y, keys, PASSWORD).await;
    wait_label(a11y, "Pictures that vernicia locked: 1.").await;
    press_when_there(a11y, "Close").await;
    back(home, a11y).await;
}

/// The library page with the focus on a photo. Alt+1 is the page.
async fn library(a11y: &AccessibilityConnection, keys: &Keys<'_>) {
    keys.send(key::ALT_L, "", KeySynthType::Press).await;
    keys.press(10).await;
    keys.send(key::ALT_L, "", KeySynthType::Release).await;
    wait_for(a11y, "the photos", |n| (!cells(n).is_empty()).then_some(())).await;
    for _ in 0..12 {
        let now = focused(a11y).await;
        if now
            .iter()
            .any(|(n, r)| *r == Role::TableCell && n.starts_with("Photo, "))
        {
            return;
        }
        keys.press(key::TAB).await;
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("no photo has the focus");
}

/// Two groups with one and with three photos, and one photo in a lock. The program stops at the points of the [`Hold`].
fn with_lock(name: &str) -> (Home, super::vault::Hold, App) {
    helper_is_built();
    let home = Home::new(name);
    imports(&home, &[1, 3]);
    super::vault::lock_first(&home, 1);
    let hold = super::vault::Hold::new(&home);
    let (var, dir) = hold.env();
    let app = home.start_env(&[], &[(var, Path::new(dir))]);
    (home, hold, app)
}

/// VLT-002: when the read of the library after a lock fails, the locked photo leaves the library page. The focus is on a photo.
#[test]
fn a_failed_read_of_the_library_shows_no_locked_photo() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let (home, _, _app) = with_lock("ui-events-fail-library");
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, 3).await;
        library(a11y, keys).await;
        std::fs::write(home.path("hold/order.fails"), "").unwrap();
        lock_one(&home, a11y, keys).await;
        wait_photos(a11y, 2).await;
        wait_on(a11y, "Photo").await;
        keys.press(key::RIGHT).await;
        wait_label(a11y, "1 item selected").await;
    });
}

/// VLT-002, EVT-030: when the read of the page after a lock fails, the page has no picture and no wrong text. The next visit
/// reads again.
#[test]
fn a_failed_read_of_the_events_shows_no_locked_photo() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let (home, _, _app) = with_lock("ui-events-fail-page");
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, 3).await;
        open_imports(a11y, keys, 2).await;
        wait_on(a11y, &group(2, 2)).await;
        keys.press(key::RETURN).await;
        wait_photos(a11y, 2).await;
        let fails = home.path("hold/events.fails");
        std::fs::write(&fails, "").unwrap();
        lock_one(&home, a11y, keys).await;
        wait_photos(a11y, 0).await;
        let t = app_tree(a11y).await;
        assert!(label_with(&t, "No events yet.").is_none());
        std::fs::remove_file(&fails).unwrap();
        library(a11y, keys).await;
        events(keys).await;
        wait_objects(a11y, &["Imports, 2 imports".to_owned()]).await;
    });
}

/// VLT-002, EVT-030: a read of the page starts before a lock and ends after it. The page shows only what is left.
#[test]
fn a_read_from_before_a_lock_shows_no_locked_photo() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    let (home, hold, _app) = with_lock("ui-events-late");
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_photos(a11y, 3).await;
        open_imports(a11y, keys, 2).await;
        wait_on(a11y, &group(2, 2)).await;
        // This read has the two photos of the group, and it waits with them.
        hold.set("events-read");
        keys.press(key::RETURN).await;
        hold.reached("events-read");
        library(a11y, keys).await;
        lock_one(&home, a11y, keys).await;
        wait_photos(a11y, 2).await;
        events(keys).await;
        wait_photos(a11y, 0).await;
        hold.go("events-read");
        // Each look until the end of the reads: the locked photo never shows.
        let end = Instant::now() + Duration::from_secs(3);
        while Instant::now() < end {
            let n = cells(&app_tree(a11y).await).len();
            assert!(n < 2, "{n} photos");
            std::thread::sleep(Duration::from_millis(20));
        }
        wait_photos(a11y, 1).await;
        wait_label(a11y, "1 picture").await;
        keys.press(key::ESCAPE).await;
        wait_objects(a11y, &[group(2, 1), group(1, 1)]).await;
    });
}
