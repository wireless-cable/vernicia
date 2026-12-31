//! The page of the trash (LIB-051) and Ctrl+Z (LIB-012). Each test has its own library below the build output.

use vernicia_core::trash::{self as store, Desk};

use super::fullscreen::{EXIT, F, F11, wait_button};
use super::vault::{
    Hold, LOCK_AGAIN, PASSWORD, back, ctrl_l, enabled, lock_first, open_with, select_first,
    wait_cells, wait_label, wait_works, with_db, works,
};
use super::*;

pub const EMPTY: &str = "The Trash Is Empty";
const ASK: &str = "Delete for Good";
const ALL: &str = "Empty Trash…";
/// The key A.
const A: i32 = 38;

/// Moves the photos at `places` of the grid to the trash while no app runs.
fn bin(home: &Home, places: &[usize]) {
    with_db(home, |db| {
        let all = vernicia_core::grid::entries(&db.reader().unwrap()).unwrap();
        let ids: Vec<i64> = places.iter().map(|&p| all[p].id).collect();
        let desk = Desk::new(home.path("data"), None);
        assert_eq!(store::trash(db, &desk, &ids).unwrap().done, ids);
    });
}

/// The file manager deletes `/x/<name>`.
fn toss(lib: &Path, name: &str, bytes: &[u8]) {
    let files = trash_files(lib);
    let info = files.with_file_name("info");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::create_dir_all(&info).unwrap();
    let text = format!("[Trash Info]\nPath=/x/{name}\nDeletionDate=2020-01-02T03:04:05\n");
    std::fs::write(info.join(format!("{name}.trashinfo")), text).unwrap();
    std::fs::write(files.join(name), bytes).unwrap();
}

/// A photo that the library does not have.
fn foreign(seed: u32) -> Vec<u8> {
    fixture_photo(seed, 80, "2024:05:01 10:00:00", None)
}

/// The open files of the program below the trash.
fn open_in_trash(app: &App, home: &Home) -> usize {
    let data = home.path("data").canonicalize().unwrap();
    let all = std::fs::read_dir(format!("/proc/{}/fd", app.0.id())).unwrap();
    all.filter_map(|e| std::fs::read_link(e.ok()?.path()).ok())
        .filter(|p| p.starts_with(&data))
        .count()
}

/// How many of the photos `files` have a row in the thumbnail cache: a row has the 32 bytes of the key.
fn cached(home: &Home, files: &[Vec<u8>]) -> usize {
    let lib = home.path("lib").canonicalize().unwrap();
    let id = std::fs::read_to_string(lib.join(".vernicia/library-id")).unwrap();
    let id = u128::from_str_radix(id.trim(), 16).unwrap().to_be_bytes();
    let space = thumbs::namespace(&lib, &id);
    let cache = home.path("cache/vernicia");
    let mut db = std::fs::read(cache.join("thumbs.db")).unwrap();
    db.extend(std::fs::read(cache.join("thumbs.db-wal")).unwrap_or_default());
    let has_row = |b: &&Vec<u8>| {
        let key = thumbs::library_key(&space, &Sha256::digest(b).into());
        db.windows(32).any(|w| w == key)
    };
    files.iter().filter(has_row).count()
}

pub async fn with_key(keys: &Keys<'_>, held: i32, code: i32) {
    keys.send(held, "", KeySynthType::Press).await;
    keys.press(code).await;
    keys.send(held, "", KeySynthType::Release).await;
}

/// Alt+1 is the library, and Alt+6 is the trash.
async fn page(keys: &Keys<'_>, n: i32) {
    with_key(keys, key::ALT_L, 9 + n).await;
}

async fn undo(keys: &Keys<'_>) {
    with_key(keys, key::CONTROL_L, 52).await;
}

/// Waits for the button `name`, and until it works.
async fn wait_works_when_there(a11y: &AccessibilityConnection, name: &str) {
    wait_for(a11y, name, |n| has(n, name, Role::Button).then_some(())).await;
    wait_works(a11y, name, true).await;
}

async fn agree(a11y: &AccessibilityConnection) {
    wait_works_when_there(a11y, ASK).await;
    press(a11y, ASK, Role::Button).await;
}

async fn gone(a11y: &AccessibilityConnection, name: &str) {
    wait_for(a11y, &format!("no {name}"), |n| {
        (!has(n, name, Role::Button)).then_some(())
    })
    .await;
}

/// IT-LIB-051 (the list): the page shows the photos of the library and the files that it does not know, each with its picture. A broken
/// file has its name and the reason, and it does not stop the others. A file of another kind does not show. With no selection, only
/// *Empty Trash…* works. The cache on the disk gets no picture of a file that the library does not know.
#[test]
fn the_page_shows_each_entry_and_what_is_wrong() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-list");
    let lib = three_photos(&home);
    bin(&home, &[0, 1]);
    toss(&lib, "good.jpg", &foreign(7));
    toss(&lib, "broken.jpg", &foreign(7)[..400]);
    toss(&lib, "note.txt", b"text");
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 1).await;
        page(keys, 6).await;
        let all = wait_cells(a11y, 4).await;
        let of = |name: &str| all.iter().find(|c| c.contains(name)).unwrap();
        assert!(of("broken.jpg").contains("no thumbnail"), "{all:?}");
        for name in ["00.jpg", "01.jpg", "good.jpg"] {
            assert!(!of(name).contains("no thumbnail"), "{all:?}");
        }
        assert!(of("good.jpg").contains("deleted 2020-01-02, not in the library"));
        assert!(!of("00.jpg").contains("not in the library"));
        let shown = app_tree(a11y).await;
        assert!(works(a11y, ALL).await);
        for off in ["Restore", "Import", "Delete…"] {
            assert!(!works(a11y, off).await, "{off}");
        }
        // The newest delete is first: a photo of the library.
        select_first(a11y, keys).await;
        wait_works(a11y, "Restore", true).await;
        assert!(works(a11y, "Delete…").await && !works(a11y, "Import").await);
        assert_eq!(unnamed(shown.iter().map(|n| (n.name.as_str(), n.role))), []);
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    // The start of a JPEG has these bytes, and the data in it never has them.
    let cache = home.path("cache/vernicia");
    let mut db = std::fs::read(cache.join("thumbs.db")).unwrap();
    db.extend(std::fs::read(cache.join("thumbs.db-wal")).unwrap_or_default());
    let pictures = db.windows(3).filter(|w| *w == [0xff, 0xd8, 0xff]).count();
    assert_eq!(pictures, 3, "the photos of the library");
}

/// IT-LIB-051 (the folders): a file that comes or goes shows at once. When the user leaves the page, the program has no file of the
/// trash open, so a drive can unmount. Control: it has some while the page shows.
#[test]
fn the_page_follows_the_trash_and_lets_it_go() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-follow");
    let lib = three_photos(&home);
    toss(&lib, "a.jpg", &foreign(7));
    let app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        assert_eq!(open_in_trash(&app, &home), 0);
        for _ in 0..2 {
            page(keys, 6).await;
            wait_cells(a11y, 1).await;
            assert!(open_in_trash(&app, &home) > 0, "control");
            toss(&lib, "b.jpg", &foreign(8));
            wait_cells(a11y, 2).await;
            std::fs::remove_file(trash_files(&lib).join("b.jpg")).unwrap();
            wait_cells(a11y, 1).await;
            page(keys, 1).await;
            wait_cells(a11y, 3).await;
            let end = Instant::now() + DEADLINE;
            while open_in_trash(&app, &home) > 0 {
                assert!(Instant::now() < end, "a file of the trash is open");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
}

/// IT-LIB-051 (an absent trash): another program deletes the whole trash folder while the page shows. The photo of the library stays on the
/// page with a mark, and a delete tells the reason. When a trash is there again, the delete works.
#[test]
fn a_trash_that_goes_away_leaves_its_photo_on_the_page() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-away");
    let lib = three_photos(&home);
    bin(&home, &[0]);
    toss(&lib, "a.jpg", &foreign(7));
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 2).await;
        page(keys, 6).await;
        wait_cells(a11y, 2).await;
        std::fs::remove_dir_all(home.path("data/Trash")).unwrap();
        let left = wait_cells(a11y, 1).await;
        assert!(left[0].contains("00.jpg") && left[0].contains("1 file is missing"));
        // The page does not see the new trash before it reads again. The second refusal makes it read, so the third delete works.
        for made in [false, true] {
            if made {
                toss(&lib, "note.txt", b"text");
            }
            press(a11y, ALL, Role::Button).await;
            agree(a11y).await;
            wait_label(a11y, "1 Item Stays in the Trash").await;
            let line = wait_label(a11y, "00.jpg: ").await;
            assert!(!line.contains("os error"), "{line}");
            press(a11y, "Close", Role::Button).await;
            wait_works(a11y, ALL, true).await;
        }
        press(a11y, ALL, Role::Button).await;
        agree(a11y).await;
        wait_label(a11y, EMPTY).await;
    });
}

/// IT-LIB-051 (*Import*): it copies a photo that the library does not know into the library, and the photo leaves the trash. A mixed
/// selection has both commands, and each one takes only its own entries. A file that is no picture stays with a reason.
#[test]
fn import_takes_only_the_photos_that_the_library_does_not_know() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-take");
    let lib = three_photos(&home);
    bin(&home, &[0]);
    toss(&lib, "a.jpg", &foreign(7));
    toss(&lib, "b.jpg", b"text");
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 2).await;
        page(keys, 6).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        with_key(keys, key::CONTROL_L, A).await;
        wait_label(a11y, "3 items selected").await;
        wait_works(a11y, "Import", true).await;
        assert!(works(a11y, "Restore").await);
        press(a11y, "Import", Role::Button).await;
        wait_label(a11y, "1 Item Stays in the Trash").await;
        wait_label(a11y, "1 item imported.").await;
        wait_label(a11y, "b.jpg: ").await;
        press(a11y, "Close", Role::Button).await;
        wait_works(a11y, ALL, true).await;
        let left = wait_cells(a11y, 2).await;
        assert!(
            ["00.jpg", "b.jpg"]
                .iter()
                .all(|n| left.iter().any(|c| c.contains(n))),
            "{left:?}"
        );
        page(keys, 1).await;
        wait_cells(a11y, 3).await;
    });
    assert_eq!(trashed(&lib), ["00.jpg", "b.jpg"]);
}

/// IT-VIEW-015, IT-LIB-051: *Open File Location* gives the file in the trash to the file manager, for each kind of entry.
#[test]
fn open_file_location_shows_the_file_in_the_trash() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-location");
    let lib = three_photos(&home);
    bin(&home, &[0]);
    toss(&lib, "a.jpg", &foreign(7));
    let to = home.path("paths");
    let _app = home.start_env(&[], &[(FILE_MANAGER, &to)]);
    let files = trash_files(&lib).canonicalize().unwrap();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 2).await;
        page(keys, 6).await;
        wait_cells(a11y, 2).await;
        let mut want = String::new();
        for name in ["00.jpg", "a.jpg"] {
            select_first(a11y, keys).await;
            if name == "a.jpg" {
                keys.press(key::RIGHT).await;
            }
            keys.press(key::MENU).await;
            photo_menu(a11y).await;
            press(a11y, LOCATION, Role::MenuItem).await;
            want += &format!("{}\n", files.join(name).display());
            let end = Instant::now() + DEADLINE;
            while std::fs::read_to_string(&to).unwrap_or_default() != want {
                assert!(Instant::now() < end, "no {want}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    });
}

/// IT-LIB-051 (the agreement): *Empty Trash…* asks with the number, and Enter and Escape keep each file. After the
/// agreement, exactly the entries of the question go. A file that came during the question stays, and the page shows it.
/// The thumbnail cache has nothing of a deleted photo.
#[test]
fn empty_trash_deletes_only_what_the_user_agreed_to() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-empty");
    let lib = three_photos(&home);
    let photos: Vec<Vec<u8>> = library_bytes(&lib).into_values().collect();
    assert_eq!(photos.len(), 3);
    bin(&home, &[0, 1]);
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 1).await;
        page(keys, 6).await;
        wait_cells(a11y, 2).await;
        assert_eq!(cached(&home, &photos), 3, "control");
        for no in [key::RETURN, key::ESCAPE] {
            press(a11y, ALL, Role::Button).await;
            let text = wait_label(a11y, "Nobody can undo this").await;
            assert!(text.contains("2 items ("), "{text}");
            wait_for_focus(a11y, "Cancel").await;
            keys.press(no).await;
            gone(a11y, ASK).await;
            wait_works(a11y, ALL, true).await;
            assert_eq!(trashed(&lib), ["00.jpg", "01.jpg"]);
        }
        press(a11y, ALL, Role::Button).await;
        wait_works_when_there(a11y, ASK).await;
        toss(&lib, "late.jpg", &foreign(7));
        agree(a11y).await;
        wait_label(a11y, "2 items deleted for good (").await;
        let left = wait_cells(a11y, 1).await;
        assert!(left[0].contains("late.jpg"), "{left:?}");
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    assert_eq!(trashed(&lib), ["late.jpg"]);
    assert_eq!(cached(&home, &photos), 1, "the photo of the library");
    assert!(lib.join("2024/05/15/02.jpg").is_file(), "the library");
}

/// IT-LIB-051, VIEW-014: the program makes a stored preview of each photo of the library here (control). The file in the trash that the
/// library does not know gets none, also when the viewer shows it. The panel of the viewer has the texts of its own picture only. After
/// *Empty Trash…*, the preview of the deleted photo is gone, and the one of the other photo stays.
#[test]
fn a_deleted_photo_leaves_no_stored_preview() {
    use vernicia_testkit::library::{Shot, make};
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-previews");
    let lib = home.path("lib");
    // A TIFF name is enough for a stored preview.
    let shot = |i: u32, name| Shot {
        name,
        capture: (19_860 - i64::from(i)) * 86_400,
        seed: i,
        burst: None,
    };
    let shots = [shot(0, "00.tif"), shot(1, "01.tif")];
    make(&lib, &home.path("src"), &home.path("state"), &shots);
    save_library(&home, &lib.canonicalize().unwrap());
    toss(&lib, "a.tif", &foreign(7));
    let previews = || {
        let sub = |d: PathBuf| std::fs::read_dir(d).into_iter().flatten().flatten();
        sub(home.path("cache/vernicia/previews"))
            .flat_map(|d| sub(d.path()))
            .flat_map(|d| sub(d.path()))
            .count()
    };
    let wait_previews = |n: usize| {
        let end = Instant::now() + DEADLINE;
        while previews() != n {
            assert!(Instant::now() < end, "{} previews, not {n}", previews());
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 2).await;
        wait_previews(2);
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "00.tif").await;
        keys.press(key::ESCAPE).await;
        wait_cells(a11y, 2).await;
        select_first(a11y, keys).await;
        keys.press(key::DELETE).await;
        wait_cells(a11y, 1).await;
        page(keys, 6).await;
        wait_cells(a11y, 2).await;
        select_first(a11y, keys).await;
        // The key F opens an entry on the full screen, and goes back to the grid.
        keys.press(41).await;
        wait_label(a11y, "1 of 2").await;
        keys.press(41).await;
        wait_cells(a11y, 2).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "Deleted From").await;
        wait_label(a11y, "00.tif").await;
        keys.press(key::PAGE_DOWN).await;
        wait_label(a11y, "a.tif").await;
        keys.press(key::PAGE_UP).await;
        wait_label(a11y, "00.tif").await;
        keys.press(key::RIGHT).await;
        wait_label(a11y, "a.tif").await;
        wait_for(a11y, "the full image", |n| {
            has(n, "Photo, a.tif, full image", Role::Image).then_some(())
        })
        .await;
        wait_for(a11y, "only the texts of the file", |n| {
            let old = ["00.tif", "Taken", "Camera"];
            (!old.iter().any(|t| has(n, t, Role::Label))).then_some(())
        })
        .await;
        assert_eq!(previews(), 2);
        keys.press(key::ESCAPE).await;
        wait_cells(a11y, 2).await;
        wait_works(a11y, ALL, true).await;
        press(a11y, ALL, Role::Button).await;
        agree(a11y).await;
        wait_label(a11y, EMPTY).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    assert_eq!(previews(), 1, "the photo of the library");
}

/// IT-LIB-051 (the result): the key Delete asks, and a file that changed after the question stays. The result names it with a reason. The
/// page then has the new file, so the next *Delete…* works. Control: the other one goes at once.
#[test]
fn an_entry_that_stays_has_a_reason_and_goes_the_next_time() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-stays");
    let lib = three_photos(&home);
    toss(&lib, "a.jpg", &foreign(8));
    bin(&home, &[0]);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 2).await;
        page(keys, 6).await;
        wait_cells(a11y, 2).await;
        select_first(a11y, keys).await;
        with_key(keys, key::SHIFT_L, key::RIGHT).await;
        wait_label(a11y, "2 items selected").await;
        keys.press(key::DELETE).await;
        wait_label(a11y, "Delete 2 Items for Good?").await;
        std::fs::write(trash_files(&lib).join("a.jpg"), foreign(7)).unwrap();
        agree(a11y).await;
        wait_label(a11y, "1 Item Stays in the Trash").await;
        let line = wait_label(a11y, "a.jpg: ").await;
        assert!(!line.contains("os error"), "{line}");
        press(a11y, "Close", Role::Button).await;
        wait_works(a11y, ALL, true).await;
        let left = wait_cells(a11y, 1).await;
        assert!(left[0].contains("a.jpg"), "{left:?}");
        assert_eq!(trashed(&lib), ["a.jpg"]);
        select_first(a11y, keys).await;
        keys.press(key::DELETE).await;
        agree(a11y).await;
        wait_label(a11y, EMPTY).await;
    });
    assert_eq!(trashed(&lib), [""; 0]);
}

/// IT-LIB-051 (the reads): a command reads the trash one time, although it changes the folders that the page watches. Control: a file that
/// comes later starts a read.
#[test]
fn a_command_reads_the_trash_one_time() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-reads");
    let lib = three_photos(&home);
    bin(&home, &[0]);
    toss(&lib, "a.jpg", &foreign(7));
    let hold = Hold::new(&home);
    let (name, dir) = hold.env();
    let _app = home.start_env(&[], &[(name, Path::new(dir))]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 2).await;
        page(keys, 6).await;
        wait_cells(a11y, 2).await;
        select_first(a11y, keys).await;
        keys.press(key::DELETE).await;
        wait_works_when_there(a11y, ASK).await;
        hold.set("trash-start");
        press(a11y, ASK, Role::Button).await;
        hold.reached("trash-start");
        hold.set("trash-read");
        hold.go("trash-start");
        hold.reached("trash-read");
        // The read of the command goes on, and another one stops at the point.
        hold.go("trash-read");
        wait_label(a11y, "1 item deleted for good").await;
        hold.set("trash-read");
        std::thread::sleep(Duration::from_millis(1500));
        let again = home.path("hold/trash-read.reached");
        assert!(!again.exists(), "a second read");
        toss(&lib, "b.jpg", &foreign(8));
        hold.reached("trash-read");
        hold.go("trash-read");
        wait_cells(a11y, 2).await;
    });
}

/// IT-LIB-051 (the keyboard): after a delete and after the end of the result, the focus is on an entry that is left. On the empty page,
/// it is on the button of the page in the main bar.
#[test]
fn the_focus_stays_in_the_page() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-focus");
    let lib = three_photos(&home);
    bin(&home, &[0, 1]);
    toss(&lib, "a.jpg", &foreign(7));
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 1).await;
        page(keys, 6).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        keys.press(key::DELETE).await;
        agree(a11y).await;
        wait_label(a11y, "1 item deleted for good").await;
        wait_cells(a11y, 2).await;
        wait_for_focused(a11y, Role::TableCell).await;
        press(a11y, ALL, Role::Button).await;
        wait_works_when_there(a11y, ASK).await;
        std::fs::write(trash_files(&lib).join("a.jpg"), foreign(8)).unwrap();
        agree(a11y).await;
        wait_label(a11y, "1 Item Stays in the Trash").await;
        press(a11y, "Close", Role::Button).await;
        wait_works(a11y, ALL, true).await;
        wait_cells(a11y, 1).await;
        wait_for_focused(a11y, Role::TableCell).await;
        select_first(a11y, keys).await;
        keys.press(key::DELETE).await;
        agree(a11y).await;
        wait_label(a11y, EMPTY).await;
        // Not a button of the message.
        wait_for_focus(a11y, "Trash").await;
    });
}

/// IT-LIB-051 (another file): a picture gets the name of the selected one in the trash. No command takes it: not after a read, not when the
/// question was open, and not when the viewer was open. The question shows the name of a single entry.
#[test]
fn another_picture_with_the_name_of_the_selected_one_stays() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-swap");
    let lib = three_photos(&home);
    toss(&lib, "a.jpg", &foreign(3));
    let swap = |seed| {
        let new = home.path("new.jpg");
        std::fs::write(&new, foreign(seed)).unwrap();
        std::fs::rename(&new, trash_files(&lib).join("a.jpg")).unwrap();
    };
    let stays = |seed| {
        let now = std::fs::read(trash_files(&lib).join("a.jpg"));
        assert_eq!(now.ok(), Some(foreign(seed)));
    };
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        page(keys, 6).await;
        wait_cells(a11y, 1).await;
        select_first(a11y, keys).await;
        wait_works(a11y, "Delete…", true).await;
        swap(4);
        wait_works(a11y, "Delete…", false).await;

        for (seed, viewer) in [(5, false), (6, true)] {
            select_first(a11y, keys).await;
            wait_works(a11y, "Delete…", true).await;
            if viewer {
                keys.press(key::RETURN).await;
                wait_label(a11y, "a.jpg, full image").await;
                swap(seed);
            }
            keys.press(key::DELETE).await;
            wait_label(a11y, "“a.jpg”").await;
            if !viewer {
                swap(seed);
            }
            agree(a11y).await;
            wait_label(a11y, "1 Item Stays in the Trash").await;
            press(a11y, "Close", Role::Button).await;
            wait_works(a11y, ALL, true).await;
            wait_cells(a11y, 1).await;
            wait_works(a11y, "Delete…", false).await;
            stays(seed);
        }
    });
}

/// The user leaves the page while its read waits at `point`. Then the read goes on.
async fn leave_during_the_read(
    a11y: &AccessibilityConnection,
    keys: &Keys<'_>,
    hold: &Hold,
    point: &str,
) {
    hold.set(point);
    page(keys, 6).await;
    hold.reached(point);
    page(keys, 1).await;
    wait_for(a11y, "the library", |n| {
        (!cells(n).is_empty()).then_some(())
    })
    .await;
    hold.go(point);
}

/// IT-LIB-051 (the user leaves early): the file manager emptied the trash, and the user leaves the page during the read that finds it.
/// The record of the photo goes, and the cache has nothing of it.
#[test]
fn a_read_that_the_user_leaves_purges_the_cache() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-leave");
    let lib = three_photos(&home);
    let photos: Vec<Vec<u8>> = library_bytes(&lib).into_values().collect();
    let hold = Hold::new(&home);
    let (name, dir) = hold.env();
    let mut app = home.start_env(&[], &[(name, Path::new(dir))]);
    let records = |home: &Home| -> i64 {
        let count = "SELECT count(*) FROM item";
        with_db(home, |db| {
            let reader = db.reader().unwrap();
            reader.query_row(count, [], |r| r.get(0)).unwrap()
        })
    };
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        keys.press(key::DELETE).await;
        wait_cells(a11y, 2).await;
        assert_eq!(cached(&home, &photos), 3, "control");
        let files = trash_files(&lib);
        std::fs::remove_file(files.join("00.jpg")).unwrap();
        std::fs::remove_file(files.with_file_name("info").join("00.jpg.trashinfo")).unwrap();
        leave_during_the_read(a11y, keys, &hold, "trash-read").await;
        // The end of the read shows nowhere.
        std::thread::sleep(Duration::from_secs(1));
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    assert_eq!(records(&home), 2);
    assert_eq!(cached(&home, &photos), 2);
}

/// IT-LIB-051 (the user leaves early): the file manager deleted a photo of the library, and the user leaves the page after the read found
/// it. The photo goes from the grid of the library.
#[test]
fn a_read_that_the_user_leaves_changes_the_library() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-leave-late");
    let lib = three_photos(&home);
    let hold = Hold::new(&home);
    let (name, dir) = hold.env();
    let _app = home.start_env(&[], &[(name, Path::new(dir))]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        let from = lib.canonicalize().unwrap().join("2024/05/17/00.jpg");
        toss(&lib, "00.jpg", b"");
        let files = trash_files(&lib);
        std::fs::rename(&from, files.join("00.jpg")).unwrap();
        let info = files.with_file_name("info").join("00.jpg.trashinfo");
        let text = format!(
            "[Trash Info]\nPath={}\nDeletionDate=2026-01-02T03:04:05\n",
            from.display()
        );
        std::fs::write(info, text).unwrap();
        leave_during_the_read(a11y, keys, &hold, "trash-read-end").await;
        wait_cells(a11y, 2).await;
    });
}

/// IT-LIB-051 (the commands): the menu key opens the menu of an entry. *Open* shows it in the viewer, where the commands
/// of the library are off. *Restore* brings it back into the library, and the empty page has its text.
#[test]
fn the_menu_opens_and_restores_an_entry() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-menu");
    let lib = three_photos(&home);
    bin(&home, &[0]);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 2).await;
        assert!(enabled().contains(&"trash".into()), "control");
        page(keys, 6).await;
        wait_cells(a11y, 1).await;
        select_first(a11y, keys).await;
        keys.press(key::MENU).await;
        let items = ["Delete…", "Import", "Open", LOCATION, "Restore"];
        assert_eq!(photo_menu(a11y).await, items);
        press(a11y, "Open", Role::MenuItem).await;
        wait_label(a11y, "00.jpg, full image").await;
        let on = enabled();
        assert!(on.contains(&"viewer-close".into()), "control: {on:?}");
        // The row names the first folder, and the button would show another one.
        assert!(!has(&app_tree(a11y).await, LOCATION, Role::Button));
        assert!(
            !on.iter().any(|a| a == "trash" || a == "lock-pictures"),
            "{on:?}"
        );
        assert!(!on.iter().any(|a| a.contains("empty")), "{on:?}");
        keys.press(key::MENU).await;
        let items = ["Delete…", "Import", LOCATION, "Restore"];
        assert_eq!(photo_menu(a11y).await, items);
        keys.press(key::ESCAPE).await;
        // The viewer closes when the user leaves the page. The library has its own viewer and its own menu.
        page(keys, 1).await;
        wait_cells(a11y, 2).await;
        page(keys, 6).await;
        wait_cells(a11y, 1).await;
        select_first(a11y, keys).await;
        keys.press(key::MENU).await;
        photo_menu(a11y).await;
        press(a11y, "Restore", Role::MenuItem).await;
        wait_label(a11y, "1 item restored").await;
        wait_label(a11y, EMPTY).await;
        page(keys, 1).await;
        wait_cells(a11y, 3).await;
    });
    assert_eq!(trashed(&lib), [""; 0]);
    assert!(lib.join("2024/05/17/00.jpg").is_file());
}

/// IT-VIEW-015, IT-LIB-051: the commands of the menu take each selected entry. *Delete…* asks with their number, and a cancel keeps the
/// selection. Escape clears the selection.
#[test]
fn the_menu_takes_the_full_selection() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-many");
    let lib = three_photos(&home);
    bin(&home, &[0, 1]);
    toss(&lib, "a.jpg", &foreign(7));
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 1).await;
        page(keys, 6).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        with_key(keys, key::CONTROL_L, A).await;
        wait_label(a11y, "3 items selected").await;
        keys.press(key::MENU).await;
        photo_menu(a11y).await;
        press(a11y, "Delete…", Role::MenuItem).await;
        wait_label(a11y, "Delete 3 Items for Good?").await;
        wait_for_focus(a11y, "Cancel").await;
        keys.press(key::ESCAPE).await;
        gone(a11y, ASK).await;
        wait_label(a11y, "3 items selected").await;
        wait_works(a11y, ALL, true).await;
        keys.press(key::ESCAPE).await;
        wait_label(a11y, "No items selected").await;
        with_key(keys, key::CONTROL_L, A).await;
        wait_label(a11y, "3 items selected").await;
        keys.press(key::MENU).await;
        photo_menu(a11y).await;
        press(a11y, "Restore", Role::MenuItem).await;
        wait_label(a11y, "2 items restored").await;
        wait_cells(a11y, 1).await;
    });
    assert_eq!(trashed(&lib), ["a.jpg"]);
}

/// IT-VIEW-027: while a restore runs, the keys of the full screen do nothing in the trash, because the ways out are off too.
/// Control: they work after it.
#[test]
fn a_restore_keeps_the_grid_of_the_trash() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-full");
    three_photos(&home);
    bin(&home, &[0, 1]);
    let hold = Hold::new(&home);
    let (name, dir) = hold.env();
    let _app = home.start_env(&[], &[(name, Path::new(dir))]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 1).await;
        page(keys, 6).await;
        wait_cells(a11y, 2).await;
        // VIEW-018: the grid of the trash has the size of the library.
        let normal = shown_size(a11y, "100 %").await;
        with_ctrl(keys, key::PLUS).await;
        assert!(shown_size(a11y, "125 %").await > normal);
        with_ctrl(keys, key::ZERO).await;
        assert_eq!(shown_size(a11y, "100 %").await, normal);
        select_first(a11y, keys).await;
        wait_works(a11y, "Restore", true).await;
        hold.set("trash-start");
        press(a11y, "Restore", Role::Button).await;
        hold.reached("trash-start");
        let on_photo = |n: &[(String, Role)]| n.iter().any(|(_, r)| *r == Role::TableCell);
        assert!(on_photo(&focused(a11y).await), "the keys reach the grid");
        for code in [F, F11] {
            keys.press(code).await;
        }
        // The key after them ran: the selection has the other photo.
        keys.press(key::RIGHT).await;
        std::thread::sleep(Duration::from_secs(1));
        assert!(!has(&app_tree(a11y).await, EXIT, Role::Button));
        wait_cells(a11y, 2).await;
        hold.go("trash-start");
        wait_label(a11y, "1 item restored").await;
        wait_cells(a11y, 1).await;
        select_first(a11y, keys).await;
        wait_works(a11y, "Restore", true).await;
        keys.press(F).await;
        wait_button(a11y, EXIT, true).await;
    });
}

/// LIB-012: Ctrl+Z brings back the last photos in the trash, on another page and after the locked view. It does
/// nothing after a restore or a delete for good on the page of the trash, behind the settings and in the locked view.
#[test]
fn ctrl_z_brings_back_the_last_photos_in_the_trash() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-undo");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        let can = || enabled().contains(&"undo-trash".to_owned());
        let delete = async || {
            page(keys, 1).await;
            wait_cells(a11y, 2).await;
            assert!(!can());
            select_first(a11y, keys).await;
            keys.press(key::DELETE).await;
            wait_cells(a11y, 1).await;
            assert!(can(), "control");
        };
        delete().await;
        page(keys, 6).await;
        wait_cells(a11y, 1).await;
        undo(keys).await;
        wait_label(a11y, EMPTY).await;
        assert_eq!(trashed(&lib), [""; 0]);

        delete().await;
        with_key(keys, key::CONTROL_L, key::COMMA).await;
        wait_label(a11y, "Library Folder").await;
        assert!(!can(), "behind the settings");
        keys.press(key::ESCAPE).await;
        gone(a11y, "Change the Library Folder…").await;
        open_with(a11y, keys, PASSWORD, 1).await;
        assert!(!can(), "in the locked view");
        back(&home, a11y).await;
        ctrl_l(keys).await;
        gone(a11y, LOCK_AGAIN).await;
        wait_cells(a11y, 1).await;
        undo(keys).await;
        wait_cells(a11y, 2).await;

        for command in ["Restore", "Delete…"] {
            delete().await;
            page(keys, 6).await;
            wait_cells(a11y, 1).await;
            select_first(a11y, keys).await;
            press(a11y, command, Role::Button).await;
            if command == "Delete…" {
                agree(a11y).await;
            }
            wait_label(a11y, EMPTY).await;
            assert!(!can(), "{command}");
            undo(keys).await;
        }
        page(keys, 1).await;
        wait_cells(a11y, 1).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    assert_eq!(trashed(&lib), [""; 0]);
}

/// IT-LIB-051 (the work): during a delete, no import starts and the commands on photos are off. A cancel stops before the next entry, and
/// the result tells it.
#[test]
fn a_cancel_stops_the_work_of_the_trash() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-cancel");
    let lib = three_photos(&home);
    bin(&home, &[0, 1]);
    toss(&lib, "a.jpg", &foreign(7));
    toss(&lib, "b.jpg", &foreign(8));
    let hold = Hold::new(&home);
    let (name, dir) = hold.env();
    let mut app = home.start_env(&[], &[(name, Path::new(dir))]);
    let photo = home.path("new.jpg");
    std::fs::write(&photo, foreign(9)).unwrap();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 1).await;
        page(keys, 6).await;
        wait_cells(a11y, 4).await;
        press(a11y, ALL, Role::Button).await;
        hold.set("trash-step");
        agree(a11y).await;
        hold.reached("trash-step");
        assert!(!works(a11y, ALL).await);
        let on = enabled();
        for off in ["trash", "undo-trash"] {
            assert!(!on.contains(&off.to_owned()), "{on:?}");
        }
        open_in_app(&home, &[&photo]);
        wait_label(a11y, "vernicia works in the trash now").await;
        super::work::cancel(a11y, "Deleting for good").await;
        hold.go("trash-step");
        let text = wait_label(a11y, "did not change").await;
        assert!(text.contains("deleted for good"), "{text}");
        wait_works(a11y, ALL, true).await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    let left = trashed(&lib).len();
    assert!((1..4).contains(&left), "{left} files");
}

/// IT-LIB-051 (an import): during an import, a command of the page tells why it does not start, and each file stays.
#[test]
fn an_import_stops_the_commands_of_the_trash() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-trash-import");
    let lib = three_photos(&home);
    bin(&home, &[0]);
    let photo = home.path("new.jpg");
    std::fs::write(&photo, foreign(9)).unwrap();
    let hold = Hold::new(&home);
    let (name, dir) = hold.env();
    let _app = home.start_env(&[], &[(name, Path::new(dir))]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 2).await;
        open_in_app(&home, &[&photo]);
        wait_works_when_there(a11y, "Import").await;
        hold.set("import");
        press(a11y, "Import", Role::Button).await;
        hold.reached("import");
        present(&home, a11y).await;
        page(keys, 6).await;
        wait_cells(a11y, 1).await;
        press(a11y, ALL, Role::Button).await;
        wait_label(a11y, "An import runs.").await;
        assert!(!has(&app_tree(a11y).await, ASK, Role::Button));
        hold.go("import");
    });
    assert_eq!(trashed(&lib), ["00.jpg"]);
}
