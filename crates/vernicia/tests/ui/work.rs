//! The current work at the right end of the bar (UI-008).

use super::vault::{
    Hold, OPEN, PASSWORD, back, choose, lock_first, open_with, select_first, start_logged,
    wait_cells, wait_label, wait_works,
};
use super::*;

const BUTTON: &str = "Current Work";

fn shows(n: &[Node<'_>]) -> bool {
    has(n, BUTTON, Role::ToggleButton)
}

/// The text of the bar.
fn text(n: &[Node<'_>]) -> Option<String> {
    let names = ["Importing", "Creating thumbnails"];
    names.iter().find_map(|name| {
        label_with(n, name).filter(|l| l == name || l.starts_with(&format!("{name}, and ")))
    })
}

/// Opens the list of the current work, when the bar shows a work.
pub async fn open_list(a11y: &AccessibilityConnection) {
    wait_for(a11y, BUTTON, |n| shows(n).then_some(())).await;
    press(a11y, BUTTON, Role::ToggleButton).await;
    wait_for(a11y, "the list", |n| {
        n.iter()
            .any(|n| n.role == Role::ProgressBar && !n.name.starts_with("Progress of"))
            .then_some(())
    })
    .await;
}

/// Cancels the work `name` in the list. The work has its cancel flag at the return.
pub async fn cancel(a11y: &AccessibilityConnection, name: &str) {
    open_list(a11y).await;
    let button = format!("Cancel: {name}");
    press(a11y, &button, Role::Button).await;
    wait_works(a11y, &button, false).await;
}

/// IT-UI-008: an import runs while vernicia makes thumbnails. The bar names the import and one more work, and nothing in the bar
/// moves. The list has both works, and *Cancel* stops only the import. After the last work, the bar has no text.
#[test]
fn the_bar_shows_the_current_work() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-work");
    let lib = three_photos(&home);
    let src = home.path("more");
    std::fs::create_dir_all(&src).unwrap();
    for i in 5..8 {
        let photo = fixture_photo(i, 80, "2024:05:01 10:00:00", None);
        std::fs::write(src.join(format!("{i}.jpg")), photo).unwrap();
    }
    let hold = Hold::new(&home);
    let (name, dir) = hold.env();
    hold.set("thumb");
    hold.set("import");
    let _app = home.start_env(&[], &[(name, Path::new(dir))]);
    block_on(async {
        let a11y = &connect().await;
        hold.reached("thumb");
        wait_for(a11y, "the thumbnails", |n| {
            text(n).filter(|t| t == "Creating thumbnails")
        })
        .await;
        let place = async || {
            let nodes = app_tree(a11y).await;
            let label = find(&nodes, "No items selected", Role::Label);
            let label = label.proxy.proxies().await.unwrap().component().await;
            let place = label.unwrap().get_extents(atspi::CoordType::Window).await;
            place.unwrap()
        };
        let before = place().await;
        open_in_app(&home, &[&src]);
        wait_for(a11y, "the import dialog", |n| {
            has(n, "Import", Role::Button).then_some(())
        })
        .await;
        press(a11y, "Import", Role::Button).await;
        hold.reached("import");
        wait_for(a11y, "the import and the thumbnails", |n| {
            text(n).filter(|t| t == "Importing, and 1 more")
        })
        .await;
        assert_eq!(place().await, before, "a text of the bar moved");
        let nodes = app_tree(a11y).await;
        let ring = find(&nodes, "Progress of the current work", Role::ProgressBar);
        assert_eq!(ring.proxy.description().await.unwrap(), "0 %");

        open_list(a11y).await;
        let nodes = app_tree(a11y).await;
        for name in ["Importing", "Creating thumbnails"] {
            find(&nodes, name, Role::ProgressBar);
        }
        let bars =
            |n: &&Node| n.role == Role::ProgressBar && n.name != "Progress of the current work";
        assert_eq!(nodes.iter().filter(bars).count(), 2);
        let left = format!("{}: 3 left", src.display());
        find(&nodes, &left, Role::Label);
        let cancels = |n: &&Node| n.role == Role::Button && n.name.starts_with("Cancel: ");
        let cancels: Vec<_> = nodes.iter().filter(cancels).map(|n| &n.name).collect();
        assert_eq!(cancels, ["Cancel: Importing"]);
        press(a11y, "Cancel: Importing", Role::Button).await;
        wait_works(a11y, "Cancel: Importing", false).await;
        // A timer of 100 ms passes the cancel to the import.
        std::thread::sleep(Duration::from_secs(1));
        hold.go("import");
        let report = wait_for(a11y, "the report", |n| label_with(n, "Imported: ")).await;
        assert!(
            report.starts_with("Imported: 0.") && report.contains("Not done: 3."),
            "{report}"
        );
        wait_for(a11y, "only the thumbnails", |n| {
            text(n).filter(|t| t == "Creating thumbnails")
        })
        .await;
        press(a11y, "Close Report", Role::Button).await;
        hold.go("thumb");
        wait_for(a11y, "no work", |n| {
            (!shows(n) && text(n).is_none()).then_some(())
        })
        .await;
        wait_cells(a11y, 3).await;
    });
    assert_eq!(library_count(&lib), 3);
}

/// IT-UI-008, VLT-030: the bar shows no clean of the backups and no thumbnail of the locked view, also not after a second. Control:
/// the first thumbnails of the library show.
#[test]
fn the_bar_shows_no_work_of_the_locks() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-work-locks");
    three_photos(&home);
    lock_first(&home, 1);
    let hold = Hold::new(&home);
    hold.set("clean");
    hold.set("thumb");
    let (_app, _) = start_logged(&home, &[hold.env()]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_for(a11y, "control: the thumbnails", |n| {
            text(n).filter(|t| t == "Creating thumbnails")
        })
        .await;
        hold.go("thumb");
        wait_cells(a11y, 2).await;
        hold.reached("clean");
        let quiet = async |what: &str| {
            let end = Instant::now() + Duration::from_secs(3);
            while Instant::now() < end {
                assert!(!shows(&app_tree(a11y).await), "{what}");
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        wait_for(a11y, "no work", |n| (!shows(n)).then_some(())).await;
        quiet("the clean of the backups").await;
        hold.go("clean");

        select_first(a11y, keys).await;
        let _ = std::fs::remove_file(home.path("hold/thumb.reached"));
        open_with(a11y, keys, PASSWORD, 1).await;
        quiet("the locked view").await;
        press(a11y, super::vault::LOCK_AGAIN, Role::Button).await;
        back(&home, a11y).await;
        quiet("after the locked view").await;
    });
}

/// IT-UI-008, VLT-020: while the dialog of the locked pictures or the locked view shows, the bar shows also no work of the
/// library, because a number that stops tells about a lock. Control: before and after, the bar has the thumbnails.
#[test]
fn a_dialog_of_the_locks_hides_each_work() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-work-hidden");
    three_photos(&home);
    lock_first(&home, 1);
    let hold = Hold::new(&home);
    hold.set("thumb");
    let (_app, _) = start_logged(&home, &[hold.env()]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        let thumbnails = async |what: &str| {
            wait_for(a11y, what, |n| {
                text(n).filter(|t| t == "Creating thumbnails")
            })
            .await;
        };
        let quiet = async |what: &str| {
            wait_for(a11y, what, |n| (!shows(n)).then_some(())).await;
            let end = Instant::now() + Duration::from_secs(2);
            while Instant::now() < end {
                assert!(!shows(&app_tree(a11y).await), "{what}");
                std::thread::sleep(Duration::from_millis(100));
            }
        };
        thumbnails("control: the thumbnails").await;
        choose(a11y, keys, OPEN).await;
        wait_for_focus(a11y, "Password").await;
        quiet("no work beside the dialog").await;
        keys.press(key::ESCAPE).await;
        back(&home, a11y).await;
        thumbnails("the thumbnails after the dialog").await;
        open_with(a11y, keys, PASSWORD, 1).await;
        quiet("no work beside the locked view").await;
        press(a11y, super::vault::LOCK_AGAIN, Role::Button).await;
        back(&home, a11y).await;
        wait_for(a11y, "the thumbnails after the view", |n| {
            text(n).filter(|t| t == "Creating thumbnails")
        })
        .await;
        hold.go("thumb");
        wait_cells(a11y, 2).await;
    });
}

/// IT-UI-008, LIB-012: *Cancel* stops a move to the trash and its *Undo*. The keys go back to the photo when the list closes. The message
/// tells how many photos did not change. After a cancel of the *Undo*, a new *Undo* brings the photo back.
#[test]
fn a_cancel_stops_the_trash_and_the_undo() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-work-trash");
    three_photos(&home);
    let hold = Hold::new(&home);
    let (name, dir) = hold.env();
    let _app = home.start_env(&[], &[(name, Path::new(dir))]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_cells(a11y, 3).await;
        select_first(a11y, keys).await;
        let undo = |n: &[Node<'_>]| has(n, "Undo", Role::Button);
        hold.set("move");
        keys.press(key::DELETE).await;
        hold.reached("move");
        cancel(a11y, "Moving to the trash").await;
        hold.go("move");
        wait_label(a11y, "Cancelled: 1 item did not change").await;
        let nodes = app_tree(a11y).await;
        assert!(cells(&nodes).len() == 3 && !undo(&nodes));

        // The list had the keys. They go back to the photo.
        wait_for_focused(a11y, Role::TableCell).await;
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        keys.press(key::DELETE).await;
        wait_for(a11y, "two cells", |n| {
            (cells(n).len() == 2 && undo(n)).then_some(())
        })
        .await;
        hold.set("move");
        press(a11y, "Undo", Role::Button).await;
        hold.reached("move");
        cancel(a11y, "Restoring").await;
        hold.go("move");
        wait_label(a11y, "Cancelled: 1 item did not change").await;
        assert_eq!(cells(&app_tree(a11y).await).len(), 2);
        press(a11y, "Undo", Role::Button).await;
        wait_cells(a11y, 3).await;
    });
}

/// IT-UI-008, IMP-050: a new library with photos opens while an import runs, so its adopt waits. A cancel stops only the import,
/// and the adopt adds each photo. With no cancel, the same line of the open list gets the name of the adopt, also on its button.
#[test]
fn a_cancel_of_an_import_does_not_stop_the_next_work() {
    for cancels in [true, false] {
        let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
        helper_is_built();
        let home = Home::new("ui-work-adopt");
        three_photos(&home);
        let other = home.path("home").join("Pictures/vernicia");
        let day = other.join("2024/05/01");
        std::fs::create_dir_all(&day).unwrap();
        many_photos(&day);
        let src = home.path("more");
        std::fs::create_dir_all(&src).unwrap();
        let photo = fixture_photo(5, 80, "2024:05:01 10:00:00", None);
        std::fs::write(src.join("5.jpg"), photo).unwrap();
        let hold = Hold::new(&home);
        let (name, dir) = hold.env();
        let _app = home.start_env(&[], &[(name, Path::new(dir))]);
        block_on(async {
            let a11y = &connect().await;
            wait_cells(a11y, 3).await;
            hold.set("open");
            let args = ["use-default-library", "[]", "{}"];
            gdbus(BUS_WINDOW, "org.gtk.Actions.Activate", &args);
            hold.reached("open");
            hold.set("import");
            open_in_app(&home, &[&src]);
            super::vault::press_when_there(a11y, "Import").await;
            hold.reached("import");
            hold.go("open");
            wait_for(a11y, "the new library", |n| {
                cells(n).is_empty().then_some(())
            })
            .await;
            // The adopt waits in the queue.
            std::thread::sleep(Duration::from_secs(1));
            if cancels {
                cancel(a11y, "Importing").await;
                std::thread::sleep(Duration::from_secs(1));
                hold.go("import");
            } else {
                open_list(a11y).await;
                hold.go("import");
                wait_for(a11y, "the name of the adopt", |n| {
                    has(n, "Cancel: Making a new database", Role::Button).then_some(())
                })
                .await;
                let nodes = app_tree(a11y).await;
                find(&nodes, "Making a new database", Role::Label);
                assert!(!has(&nodes, "Importing", Role::Label));
            }
            let limit = Duration::from_secs(120);
            let report = |n: &[Node<'_>]| label_with(n, "Imported: ");
            let report = wait_within(a11y, "the report", limit, report).await;
            // The photos of the adopt and the one of the import.
            let all = if cancels { 2000 } else { 2001 };
            assert!(report.starts_with(&format!("Imported: {all}.")), "{report}");
        });
    }
}
