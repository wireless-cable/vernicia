//! Pictures that go to another program (B11): a drag from the grid to a window of another process (VIEW-041), and *Cast to
//! Device* with a fake `sjurygg` (VIEW-040). No test starts the real program.

use super::vault::{
    Hold, PASSWORD, back, choose, ctrl_l, desktop::until, lock_first, menu, open_with,
    press_when_there, select_first, start_logged, wait_cells, wait_label,
};
use super::*;

/// The file that the drop target writes: its first line tells that its window shows, then the actions, then the data.
const TARGET: &str = "VERNICIA_TEST_DROP_TARGET";

/// The window of the drop target, a process of its own, because a drag inside one process does not leave GTK. It is as wide as
/// the ruler, so it covers no picture.
#[test]
fn a_window_that_takes_files() {
    use gtk4 as gtk;
    use gtk4::prelude::*;
    use gtk4::{gdk, glib};
    let Some(out) = std::env::var_os(TARGET).map(PathBuf::from) else {
        return;
    };
    gtk::init().unwrap();
    let window = gtk::Window::builder().decorated(false).build();
    window.set_default_size(60, 500);
    let all = gdk::DragAction::COPY | gdk::DragAction::MOVE | gdk::DragAction::LINK;
    let formats = gdk::ContentFormats::new(&["text/uri-list"]);
    let target = gtk::DropTargetAsync::new(Some(formats), all);
    let o = out.clone();
    target.connect_drop(move |_, drop, _, _| {
        let (drop, out) = (drop.clone(), o.clone());
        glib::spawn_future_local(async move {
            let actions = drop.actions();
            let mimes = ["text/uri-list"];
            let read = drop.read_future(&mimes, glib::Priority::DEFAULT).await;
            let mut text = String::new();
            if let Ok((stream, _)) = read {
                while let Ok(b) = stream
                    .read_bytes_future(1 << 16, glib::Priority::DEFAULT)
                    .await
                    && !b.is_empty()
                {
                    text += std::str::from_utf8(&b).unwrap();
                }
            }
            drop.finish(gdk::DragAction::COPY);
            std::fs::write(&out, format!("shown\n{actions:?}\n{text}.\n")).unwrap();
        });
        true
    });
    window.add_controller(target);
    window.connect_map(move |_| {
        let out = out.clone();
        glib::idle_add_local_once(move || std::fs::write(&out, "shown\n").unwrap());
    });
    window.present();
    let main = glib::MainLoop::new(None, false);
    main.run();
}

/// Starts [`a_window_that_takes_files`]. `App` stops it.
pub(super) fn target(out: &Path) -> App {
    let _ = std::fs::remove_file(out);
    let target = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "give::a_window_that_takes_files"])
        .env(TARGET, out)
        .spawn();
    let target = App(target.unwrap());
    until("the drop target", || {
        std::fs::read_to_string(out).is_ok_and(|t| t == "shown\n")
    });
    target
}

/// What the target got: the actions of the drag and the paths.
pub(super) fn dropped(out: &Path) -> (String, Vec<PathBuf>) {
    let mut text = String::new();
    until("the drop", || {
        text = std::fs::read_to_string(out).unwrap_or_default();
        text.ends_with(".\n")
    });
    let mut lines = text.lines().skip(1);
    let actions = lines.next().unwrap().to_owned();
    let uris = lines.take_while(|l| *l != ".");
    let path = |uri: &str| gtk4::gio::File::for_uri(uri).path().unwrap();
    use gtk4::prelude::FileExt;
    (actions, uris.map(path).collect())
}

/// The middle of the cell `name`.
pub(super) async fn middle(a11y: &AccessibilityConnection, name: &str) -> (i32, i32) {
    let nodes = app_tree(a11y).await;
    let cell = |n: &&Node<'_>| n.role == Role::Image && n.name.contains(name);
    let cell = nodes.iter().find(cell).unwrap();
    let place = cell.proxy.proxies().await.unwrap();
    let place = place.component().await.unwrap();
    let place = place.get_extents(atspi::CoordType::Window).await.unwrap();
    (place.0 + place.2 / 2, place.1 + place.3 / 2)
}

/// Moves the mouse with its button down from `from` to `to`. The steps let GTK see the start and the target of a drag.
pub(super) async fn drag(a11y: &AccessibilityConnection, from: (i32, i32), to: (i32, i32)) {
    hold(a11y, from, to).await;
    release(a11y, to).await;
}

async fn release(a11y: &AccessibilityConnection, (x, y): (i32, i32)) {
    let mouse = DeviceEventControllerProxy::new(a11y.connection());
    let mouse = mouse.await.unwrap();
    mouse.generate_mouse_event(x, y, "b1r").await.unwrap();
    // The place of the pointer at the start of the X server. With no window manager, it decides about the focus of a new window.
    mouse.generate_mouse_event(640, 512, "abs").await.unwrap();
}

/// [`drag`] with no release of the button.
async fn hold(a11y: &AccessibilityConnection, from: (i32, i32), to: (i32, i32)) {
    let mouse = DeviceEventControllerProxy::new(a11y.connection());
    let mouse = mouse.await.unwrap();
    let on = |i: i32| {
        let part = |a: i32, b: i32| a + (b - a) * i / 10;
        (part(from.0, to.0), part(from.1, to.1))
    };
    let (ax, ay) = from;
    mouse.generate_mouse_event(ax, ay, "abs").await.unwrap();
    mouse.generate_mouse_event(ax, ay, "b1p").await.unwrap();
    for (x, y) in (1..=10).map(on) {
        mouse.generate_mouse_event(x, y, "abs").await.unwrap();
        // GDK asks the window below the pointer in each step.
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// The file of [`a_window_that_never_ends_a_drop`].
const BAD_TARGET: &str = "VERNICIA_TEST_BAD_TARGET";

/// A drop target that asks two times for the data while the pointer is only over it, and that never ends a drop. It adds a
/// line `types`, `data` or `drop` to its file for each step.
#[test]
fn a_window_that_never_ends_a_drop() {
    use gtk4 as gtk;
    use gtk4::prelude::*;
    use gtk4::{gdk, glib};
    let Some(out) = std::env::var_os(BAD_TARGET).map(PathBuf::from) else {
        return;
    };
    gtk::init().unwrap();
    let window = gtk::Window::builder().decorated(false).build();
    window.set_default_size(60, 500);
    let formats = gdk::ContentFormats::new(&["text/uri-list"]);
    let target = gtk::DropTargetAsync::new(Some(formats), gdk::DragAction::COPY);
    let add = move |line: String| {
        use std::io::Write;
        let file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(&out);
        file.unwrap().write_all((line + "\n").as_bytes()).unwrap();
    };
    let (a, first) = (add.clone(), std::cell::Cell::new(true));
    target.connect_drag_enter(move |_, drop, _, _| {
        if first.replace(false) {
            a(format!("types {:?}", drop.formats().mime_types()));
            for _ in 0..2 {
                let (drop, a) = (drop.clone(), a.clone());
                glib::spawn_future_local(async move {
                    let low = glib::Priority::DEFAULT;
                    let (s, _) = drop.read_future(&["text/uri-list"], low).await.unwrap();
                    let b = s.read_bytes_future(1 << 16, low).await.unwrap();
                    a(format!("data {}", std::str::from_utf8(&b).unwrap().trim()));
                });
            }
        }
        gdk::DragAction::COPY
    });
    let (a, drops) = (add.clone(), std::cell::RefCell::new(Vec::new()));
    target.connect_drop(move |_, drop, _, _| {
        drops.borrow_mut().push(drop.clone());
        a("drop".into());
        true
    });
    window.add_controller(target);
    window.connect_map(move |_| {
        let add = add.clone();
        glib::idle_add_local_once(move || add("shown".into()));
    });
    window.present();
    let main = glib::MainLoop::new(None, false);
    main.run();
}

/// Three photos of three days. The first one has an edited version, which is the current one.
fn edited(home: &Home) -> PathBuf {
    use vernicia_testkit::library::{Shot, make};
    let shot = |name, day: i64, seed| Shot {
        name,
        capture: day * 86_400,
        seed,
        burst: None,
    };
    let shots = [
        shot("00.jpg", 19_860, 0),
        shot("00_modified.jpg", 19_860, 1),
        shot("01.jpg", 19_859, 1),
        shot("02.jpg", 19_858, 0),
    ];
    let lib = home.path("lib");
    make(&lib, &home.path("src"), &home.path("state"), &shots);
    set_current(&lib, home);
    save_library(home, &lib.canonicalize().unwrap());
    lib.canonicalize().unwrap()
}

/// Makes the edited version of each item the current one.
fn set_current(lib: &Path, home: &Home) {
    let db = vernicia_core::db::Db::open_at(lib, &home.path("state")).unwrap();
    let q = "UPDATE item SET current_version_id = (SELECT id FROM version WHERE item_id = item.id AND seq = 1) \
             WHERE id IN (SELECT item_id FROM version WHERE seq = 1)";
    let n = db
        .writer()
        .call(|c| c.execute(q, []).unwrap())
        .recv()
        .unwrap();
    assert_eq!(n, 1);
}

/// IT-VIEW-041: a drag of the selection gives a copy of the current version of each photo to another program. A drop on the
/// window of vernicia imports nothing. From a photo that is not selected, the mouse draws the box. A missing file gives a
/// message and no file.
#[test]
fn a_drag_gives_a_copy_of_the_selected_files() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-drag");
    let lib = edited(&home);
    let files = library_bytes(&lib);
    let path = |name: &str| files.keys().find(|p| p.ends_with(name)).unwrap().clone();
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        three_cells(a11y).await;
        let first = middle(a11y, "2024-05-17").await;
        let third = middle(a11y, "2024-05-15").await;
        let two = async || {
            keys.press(key::HOME).await;
            keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
            keys.press(key::RIGHT).await;
            keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
            wait_label(a11y, "2 items selected").await;
        };
        // The box takes the photo below it in place of the two.
        two().await;
        drag(a11y, third, (third.0 + 30, third.1 + 20)).await;
        wait_label(a11y, "1 item selected").await;
        two().await;

        // The window of vernicia itself.
        drag(a11y, first, (700, 500)).await;
        let out = home.path("dropped");
        let _target = target(&out);
        let ruler = (30, 300);
        drag(a11y, first, ruler).await;
        let (actions, got) = dropped(&out);
        assert_eq!(actions, "DragAction(COPY)");
        assert_eq!(got, [path("00_modified.jpg"), path("01.jpg")]);
        let nodes = app_tree(a11y).await;
        assert!(!has(&nodes, "Import", Role::Button), "an own drop imports");
        assert_eq!(library_bytes(&lib), files);

        std::fs::rename(path("01.jpg"), home.path("away.jpg")).unwrap();
        std::fs::write(&out, "").unwrap();
        drag(a11y, first, ruler).await;
        assert_eq!(dropped(&out).1, Vec::<PathBuf>::new());
        wait_label(a11y, "vernicia gave no file to the other program").await;
    });
}

/// VLT-022, VLT-025: two requests of a target get one set of copies, also with no drop. The close of the view ends the drag that
/// runs. A target that never ends its drop does not stop the next drags. No text for a terminal is offered.
#[test]
fn a_drag_ends_with_the_locked_view() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-drag-locked");
    three_photos(&home);
    lock_first(&home, 1);
    let run = Memory::new();
    let env = [("XDG_RUNTIME_DIR", run.0.to_str().unwrap())];
    let (_app, _) = start_logged(&home, &env);
    let out = home.path("steps");
    let lines = |start: &str| {
        let text = std::fs::read_to_string(&out).unwrap_or_default();
        let all = text.lines().filter(|l| l.starts_with(start));
        all.map(str::to_owned).collect::<Vec<_>>()
    };
    let ruler = (30, 300);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        let session = atspi::zbus::Connection::session().await.unwrap();
        wait_cells(a11y, 2).await;
        open_with(a11y, keys, PASSWORD, 1).await;
        back(&home, a11y).await;
        select_first(a11y, keys).await;
        let from = middle(a11y, "Photo").await;
        let target = |n| {
            let bad = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "give::a_window_that_never_ends_a_drop"])
                .env(BAD_TARGET, &out)
                .spawn();
            let bad = App(bad.unwrap());
            until("the drop target", || lines("shown").len() == n);
            bad
        };
        let first = target(1);
        hold(a11y, from, ruler).await;
        until("the data with no drop", || lines("data file:").len() == 2);
        let folder = run.copies().unwrap();
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 1, "one set");
        let types = lines("types").remove(0);
        assert!(types.contains("text/uri-list") && !types.contains("text/plain"));

        // The window of the target can have the keys, so the view closes with a signal of the desktop.
        let (path, name) = ("/org/gnome/ScreenSaver", "org.gnome.ScreenSaver");
        let signal = session.emit_signal(None::<&str>, path, name, "ActiveChanged", &(true,));
        signal.await.unwrap();
        wait_cells(a11y, 2).await;
        until("the end of the copies", || run.copies().is_none());
        release(a11y, ruler).await;
        back(&home, a11y).await;
        select_first(a11y, keys).await;
        assert_eq!(lines("drop").len(), 0, "the drag went on");

        // The main window is above the first target now, and a target that hangs takes no second drop.
        let mut targets = vec![first];
        let from = middle(a11y, "2024-05-16").await;
        for n in 1..=2 {
            targets.push(target(n + 1));
            drag(a11y, from, ruler).await;
            until("the drop", || lines("drop").len() == n);
        }
    });
}

/// IT-VIEW-041, PERF-007: a drag of 10,000 pictures of the library. From the press until the target has all paths, another thread
/// calls a method of the window again and again. Only the UI thread answers it, so the longest answer time is at least its
/// longest block. Run it by hand: `sh tools/test-ui.sh --test ui -- --ignored drag_of_ten_thousand --nocapture`.
#[test]
#[ignore = "a measurement, run it on a machine with no other load"]
fn a_drag_of_ten_thousand_files_does_not_block_the_window() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-drag-many");
    empty_library(&home);
    let src = home.path("src");
    ten_thousand(&src);
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        wait_label(a11y, "No photos yet.").await;
        open_in_app(&home, &[&src]);
        press_when_there(a11y, "Import").await;
        wait_within(a11y, "the report", Duration::from_secs(1200), |n| {
            label_with(n, "Imported: 10000. ")
        })
        .await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_for(a11y, "cells", |n| (cells(n).len() > 3).then_some(())).await;
        select_first(a11y, keys).await;
        keys.send(key::CONTROL_L, "", KeySynthType::Press).await;
        keys.press(38).await;
        keys.send(key::CONTROL_L, "", KeySynthType::Release).await;
        wait_label(a11y, "10000 items selected").await;
        // In the first cell. The tree also has cells that are out of view.
        let from = (170, 262);
        let out = home.path("dropped");
        let _target = target(&out);
        let stop = AtomicBool::new(false);
        let answers = || {
            block_on(async {
                let bus = atspi::zbus::Connection::session().await.unwrap();
                let (mut times, to) = (Vec::new(), "io.github.wireless_cable.Vernicia");
                while !stop.load(Ordering::SeqCst) {
                    let call = Instant::now();
                    let actions = Some("org.gtk.Actions");
                    let r = bus.call_method(Some(to), BUS_WINDOW, actions, "List", &());
                    r.await.unwrap();
                    times.push(call.elapsed());
                }
                times
            })
        };
        let (mut times, paths, took) = std::thread::scope(|s| {
            let answers = s.spawn(answers);
            let start = Instant::now();
            // The other thread must end also when this one fails.
            let got = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                block_on(drag(a11y, from, (30, 300)));
                dropped(&out).1
            }));
            let took = start.elapsed();
            stop.store(true, Ordering::SeqCst);
            (answers.join().unwrap(), got.unwrap(), took)
        });
        times.sort();
        let worst = times[times.len() - 1];
        println!(
            "PERF-007: a drag of {} files in {took:.1?}, {} answers, median {:?}, the longest {:.1?}",
            paths.len(),
            times.len(),
            times[times.len() / 2],
            &times[times.len() - 5..]
        );
        assert_eq!(paths.len(), FILES as usize);
        assert!(times.len() > 100, "{} answers", times.len());
        assert!(worst <= Duration::from_millis(100), "{worst:?}");
    });
}

const CAST: &str = "Cast to Device";

/// A folder for the search path of the app. It never has the real program.
pub struct Fake(pub PathBuf);

impl Fake {
    pub fn new(home: &Home) -> Self {
        let dir = home.path("bin");
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// Puts a program there that records its arguments and then runs the shell text `then`.
    pub fn install(&self, then: &str) {
        use std::os::unix::fs::PermissionsExt;
        let record = "for a in \"$@\"; do printf '%s\\n' \"$a\"; done > \"$d/new\"; /bin/mv \"$d/new\" \"$d/args\"";
        let text = format!("#!/bin/sh\nd=${{0%/*}}\n{record}\n{then}\n");
        let new = self.0.join("program");
        std::fs::write(&new, text).unwrap();
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::rename(&new, self.0.join("sjurygg")).unwrap();
    }

    /// The files of the next cast.
    pub fn files(&self) -> Vec<PathBuf> {
        let args = self.0.join("args");
        until("the cast", || args.exists());
        let text = std::fs::read_to_string(&args).unwrap();
        std::fs::remove_file(&args).unwrap();
        let mut all = text.lines();
        assert_eq!([all.next(), all.next()], [Some("cast"), Some("--")]);
        all.map(PathBuf::from).collect()
    }
}

/// Imports a JPEG with an edited version, a RAW photo and a BMP photo, and makes the edited version the current one.
fn mixed(home: &Home) -> PathBuf {
    use vernicia_testkit::fixtures::{Exif, jpeg_of, scene};
    use vernicia_testkit::raw::{Data, Dng};
    empty_library(home);
    let src = home.path("src");
    std::fs::create_dir_all(&src).unwrap();
    let exif = |date: &str| Exif {
        date: Some(date.into()),
        ..Default::default()
    };
    for (name, seed) in [("a.jpg", 0), ("a_modified.jpg", 1)] {
        let jpeg = jpeg_of(&scene(320, 240, seed), 90, &exif("2024:05:03 12:00:00"));
        std::fs::write(src.join(name), jpeg).unwrap();
    }
    let img = scene(320, 240, 2);
    let dng = Dng {
        img: &img,
        data: Data::Linear,
        preview: None,
        orientation: 1,
        date: Some("2024:05:02 12:00:00"),
        tags: vec![],
    };
    std::fs::write(src.join("b.dng"), dng.build().0).unwrap();
    // It has no date, so it is the newest photo.
    scene(320, 240, 3).save(src.join("c.bmp")).unwrap();
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        wait_label(a11y, "No photos yet.").await;
        open_in_app(home, &[&src]);
        press_when_there(a11y, "Import").await;
        wait_label(a11y, "Imported: ").await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    let lib = home.path("lib").canonicalize().unwrap();
    set_current(&lib, home);
    lib
}

/// IT-VIEW-040: no control has the command without the program. Then the full screen casts the shown photo, and the grid casts
/// the selected ones in its order: the edited version of a JPEG, and JPG files for a RAW and a BMP photo. An error of the
/// program gives a message.
#[test]
fn the_shown_and_the_selected_pictures_go_to_sjurygg() {
    use vernicia_testkit::fixtures::scene;
    const F11: i32 = 95;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-cast");
    let lib = mixed(&home);
    let files = library_bytes(&lib);
    let fake = Fake::new(&home);
    let hold = Hold::new(&home);
    let (point, folder) = hold.env();
    let env = [("PATH", &*fake.0), (point, Path::new(folder))];
    let _app = home.start_env(&[], &env);
    let item = |items: &[String]| items.iter().any(|i| i == CAST);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        three_cells(a11y).await;
        assert!(!item(&menu(a11y, keys).await));
        keys.press(key::ESCAPE).await;
        select_first(a11y, keys).await;
        keys.press(key::MENU).await;
        assert!(!item(&photo_menu(a11y).await));
        keys.press(key::ESCAPE).await;
        keys.press(key::RIGHT).await;
        wait_label(a11y, "1 item selected").await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "a_modified.jpg, full image").await;
        keys.press(F11).await;
        press_when_there(a11y, "Next").await;
        wait_label(a11y, "3 of 3").await;
        assert!(!has(&app_tree(a11y).await, CAST, Role::Button));
        press(a11y, "Previous", Role::Button).await;
        wait_label(a11y, "2 of 3").await;
        keys.press(F11).await;

        // The menu finds a new program with no new start of the app.
        fake.install("");
        choose(a11y, keys, CAST).await;
        let edited = files.keys().find(|p| p.ends_with("a_modified.jpg"));
        let edited = std::slice::from_ref(edited.unwrap());
        assert_eq!(fake.files(), edited);
        keys.press(F11).await;
        press_when_there(a11y, CAST).await;
        assert_eq!(fake.files(), edited);
        keys.press(key::ESCAPE).await;
        // The photo is also selected in the grid. Only its current version goes to the device.
        for (code, label, on) in [
            (111, "Photo, a.jpg, full image", "((false"),
            (key::DOWN, "a_modified.jpg, full image", "((true"),
        ] {
            keys.press(code).await;
            wait_label(a11y, label).await;
            let cast = gdbus(BUS_WINDOW, "org.gtk.Actions.Describe", &["cast"]);
            assert!(cast.starts_with(on), "{label}: {cast}");
        }
        keys.press(key::ESCAPE).await;
        three_cells(a11y).await;

        keys.press(key::HOME).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        keys.press(key::END).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        wait_label(a11y, "3 items selected").await;
        fake.install("echo 'sjurygg: no device found.' >&2; exit 1");
        keys.press(key::MENU).await;
        assert!(item(&photo_menu(a11y).await));
        press(a11y, CAST, Role::MenuItem).await;
        let got = fake.files();
        assert_eq!(got.len(), 3);
        assert_eq!(got[1], edited[0]);
        for jpg in [&got[0], &got[2]] {
            assert!(jpg.starts_with(home.path("cache")), "{jpg:?}");
            assert_eq!(jpg.extension().unwrap(), "jpg");
            assert!(std::fs::read(jpg).unwrap().starts_with(&[0xff, 0xd8]));
        }
        assert_ne!(got[0], got[2]);
        wait_label(
            a11y,
            "the program sjurygg reports \u{201c}no device found\u{201d}",
        )
        .await;
        assert_eq!(library_bytes(&lib), files);

        press(a11y, "Dismiss the error message", Role::Button).await;
        // Another program changed the BMP photo: no old JPG goes out.
        let bmp = files.keys().find(|p| p.ends_with("c.bmp")).unwrap();
        scene(400, 300, 4).save(bmp).unwrap();
        fake.install("");
        cast_all(a11y, keys, 3).await;
        let new = fake.files();
        assert!(new[0] != got[0] && new[1..] == got[1..], "{new:?}");

        // Another selection before the files are ready.
        hold.set("give");
        cast_all(a11y, keys, 3).await;
        hold.reached("give");
        keys.press(key::HOME).await;
        wait_label(a11y, "1 item selected").await;
        hold.go("give");
        wait_label(a11y, "the selection or the window changed").await;
        assert!(!fake.0.join("args").exists());

        // A cancel stops between two files. With each file ready, it deletes the JPG files that this cast made.
        press(a11y, "Dismiss the error message", Role::Button).await;
        let jpgs = || -> BTreeSet<PathBuf> {
            let all = holds(&home.path("cache"), &[0xff, 0xd8]);
            let jpg = |p: &PathBuf| p.extension().is_some_and(|e| e == "jpg");
            all.into_iter().filter(jpg).collect()
        };
        for (height, late) in [(310, false), (320, true)] {
            scene(400, height, 4).save(bmp).unwrap();
            let before = jpgs();
            hold.set("give");
            if !late {
                hold.set("give-step");
            }
            // The list of the current work had the keys.
            select_first(a11y, keys).await;
            cast_all(a11y, keys, 3).await;
            hold.reached(if late { "give" } else { "give-step" });
            super::work::cancel(a11y, "Preparing the pictures for the device").await;
            if !late {
                hold.go("give-step");
                hold.reached("give");
            }
            let made = jpgs().difference(&before).count();
            assert_eq!(made, usize::from(late));
            hold.go("give");
            let end = Instant::now() + DEADLINE;
            while !super::vault::enabled().iter().any(|a| a == "cast") {
                assert!(Instant::now() < end, "the cast did not end");
                std::thread::sleep(Duration::from_millis(50));
            }
            assert_eq!(jpgs().difference(&before).count(), 0, "late: {late}");
            assert!(got[2].is_file(), "the JPG file of an earlier cast went");
            std::thread::sleep(Duration::from_millis(500));
            assert!(!fake.0.join("args").exists());
        }

        std::fs::remove_file(fake.0.join("sjurygg")).unwrap();
        menu(a11y, keys).await;
        wait_for(a11y, "a menu with no cast", |n| {
            (!has(n, CAST, Role::MenuItem)).then_some(())
        })
        .await;
    });
}

/// A runtime folder in the private `/tmp` of the test run, which is in memory. The normal one of the test run is on the disk.
pub struct Memory(pub PathBuf);

impl Memory {
    pub fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let dir = PathBuf::from(format!("/tmp/vernicia-ui-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
        Self(dir)
    }

    pub fn copies(&self) -> Option<PathBuf> {
        copies_in(&self.0)
    }
}

/// The folder with the copies in the runtime folder `dir`. GTK puts its own files there too.
fn copies_in(dir: &Path) -> Option<PathBuf> {
    let mut all = std::fs::read_dir(dir).unwrap().flatten();
    let own = |n: &std::ffi::OsStr| n.to_string_lossy().starts_with("vernicia-copy-");
    all.find(|e| own(&e.file_name())).map(|e| e.path())
}

impl Drop for Memory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Selects all of the `n` pictures and chooses the cast in the menu on them.
pub async fn cast_all(a11y: &AccessibilityConnection, keys: &Keys<'_>, n: usize) {
    keys.press(key::HOME).await;
    keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
    keys.press(key::END).await;
    keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
    let label = match n {
        1 => "1 item selected".to_owned(),
        n => format!("{n} items selected"),
    };
    wait_label(a11y, &label).await;
    keys.press(key::MENU).await;
    press_item(a11y, CAST).await;
}

async fn press_item(a11y: &AccessibilityConnection, name: &str) {
    wait_for(a11y, name, |n| has(n, name, Role::MenuItem).then_some(())).await;
    press(a11y, name, Role::MenuItem).await;
}

/// The files of `dir` and below it that have the bytes `part`.
fn holds(dir: &Path, part: &[u8]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let (path, kind) = (e.path(), e.file_type().unwrap());
        if kind.is_dir() {
            out.extend(holds(&path, part));
        } else if kind.is_file() {
            let all = std::fs::read(&path).unwrap();
            if all.windows(part.len()).any(|w| w == part) {
                out.push(path);
            }
        }
    }
    out
}

/// IT-VLT-025: a cast and a drag of locked pictures give plain copies in memory with the right bytes, modes and names. They go
/// with the close of the view, and at the next start after a crash. No plain byte is on the disk, and no name is in the log.
/// With a runtime folder on a disk, a message shows and no file exists.
#[test]
fn a_locked_picture_goes_out_only_as_a_copy_in_memory() {
    use std::os::unix::fs::PermissionsExt;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-give-locked");
    let lib = mixed(&home);
    let plain = library_bytes(&lib);
    let bytes = |name: &str| {
        let (_, b) = plain.iter().find(|(p, _)| p.ends_with(name)).unwrap();
        b.clone()
    };
    lock_first(&home, 3);
    let (run, fake) = (Memory::new(), Fake::new(&home));
    fake.install("");
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    let disk = home.path("run");
    std::fs::create_dir(&disk).unwrap();
    std::fs::set_permissions(&disk, std::fs::Permissions::from_mode(0o700)).unwrap();
    let start = |dir: &Path| {
        let env = [
            ("PATH", fake.0.to_str().unwrap()),
            ("XDG_RUNTIME_DIR", dir.to_str().unwrap()),
        ];
        start_logged(&home, &env)
    };
    let (mut app, log) = start(&run.0);
    let out = home.path("dropped");
    let mut said = String::new();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_label(a11y, "No photos yet.").await;
        open_with(a11y, keys, PASSWORD, 3).await;
        back(&home, a11y).await;
        assert_eq!(run.copies(), None);
        cast_all(a11y, keys, 3).await;
        let got = fake.files();
        let folder = run.copies().unwrap();
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(got.len(), 3);
        for file in &got {
            assert_eq!(file.parent(), Some(&*folder));
            assert_eq!(mode(file), 0o600);
            let stem = file.file_stem().unwrap().to_str().unwrap();
            assert!(stem.bytes().all(|b| b.is_ascii_digit()), "{stem}");
        }
        assert_eq!(std::fs::read(&got[1]).unwrap(), bytes("a_modified.jpg"));
        for jpg in [&got[0], &got[2]] {
            assert_eq!(jpg.extension().unwrap(), "jpg");
            assert!(std::fs::read(jpg).unwrap().starts_with(&[0xff, 0xd8]));
        }

        let target = target(&out);
        let from = middle(a11y, "Photo").await;
        drag(a11y, from, (30, 300)).await;
        let (actions, got) = dropped(&out);
        assert_eq!(actions, "DragAction(COPY)");
        let names = ["c.bmp", "a_modified.jpg", "b.dng"];
        assert_eq!(got.len(), names.len());
        for (file, name) in got.iter().zip(names) {
            assert!(
                file.starts_with(&folder) && file.ends_with(name),
                "{file:?}"
            );
            assert_eq!(std::fs::read(file).unwrap(), bytes(name));
            assert_eq!((mode(file), mode(file.parent().unwrap())), (0o600, 0o700));
        }
        // It has the focus.
        drop(target);
        back(&home, a11y).await;
        ctrl_l(keys).await;
        wait_label(a11y, "No photos yet.").await;
        until("the end of the copies", || run.copies().is_none());

        open_with(a11y, keys, PASSWORD, 3).await;
        back(&home, a11y).await;
        cast_all(a11y, keys, 3).await;
        assert_eq!(fake.files().len(), 3);
        app.0.kill().unwrap();
        app.0.wait().unwrap();
    });
    assert!(run.copies().is_some(), "control: a crash leaves the copies");
    said += &std::fs::read_to_string(&log).unwrap();
    let (app, log) = start(&run.0);
    until("the clean at the start", || run.copies().is_none());
    drop(app);
    said += &std::fs::read_to_string(&log).unwrap();

    let (app, log) = start(&disk);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        wait_label(a11y, "No photos yet.").await;
        open_with(a11y, keys, PASSWORD, 3).await;
        back(&home, a11y).await;
        cast_all(a11y, keys, 3).await;
        wait_label(a11y, "(XDG_RUNTIME_DIR) is not in memory").await;
    });
    drop(app);
    said += &std::fs::read_to_string(&log).unwrap();
    assert!(!fake.0.join("args").exists());
    assert_eq!(copies_in(&disk), None);

    for name in ["c.bmp", "a_modified.jpg", "b.dng"] {
        let all = bytes(name);
        let part = &all[all.len() / 2..][..64];
        assert_eq!(holds(&home.path("src"), part).len(), 1, "control: {name}");
        for dir in ["lib", "cache", "state", "config", "data", "home", "run"] {
            assert_eq!(holds(&home.path(dir), part), Vec::<PathBuf>::new());
        }
        assert!(!said.contains(name), "{said}");
    }
    assert!(!said.contains("vernicia-copy-"), "{said}");
}
