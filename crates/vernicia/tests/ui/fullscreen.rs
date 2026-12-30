//! The full screen and the slideshow (VIEW-027, VIEW-028) with keys, and with a fake portal that keeps the computer awake.

use std::pin::Pin;
use std::sync::Arc;

use atspi::zbus::export::futures_core::Stream;
use atspi::zbus::zvariant::{ObjectPath, OwnedValue};
use atspi::zbus::{Connection, MessageStream, message::Type};
use vernicia_viewmodel::vault::NO_SIGNALS;

use super::vault::{
    LOCK_AGAIN, PASSWORD, back, ctrl_l, desktop::until, enabled, lock_first, open_with,
    press_when_there, select_first, start_logged, wait_cells, wait_label,
};
use super::*;

const PORTAL: &str = "org.freedesktop.portal.Desktop";
const REQUEST: &str = "/org/freedesktop/portal/desktop/request/1";
pub const F: i32 = 41;
pub const F11: i32 = 95;
pub const EXIT: &str = "Exit Fullscreen";

/// What the portal got: each inhibit with its flags and its reason, and each end as `None`.
type Calls = Arc<Mutex<Vec<Option<(u32, String)>>>>;

/// Answers the calls until the bus ends or the test closes the connection.
async fn serve(conn: Connection, mut calls: MessageStream, all: Calls) {
    while let Some(Ok(m)) = std::future::poll_fn(|cx| Pin::new(&mut calls).poll_next(cx)).await {
        let h = m.header();
        if h.message_type() != Type::MethodCall {
            continue;
        }
        let r = match h.member().map(|m| m.as_str()) {
            Some("Inhibit") => {
                let body = m.body();
                type Call = (String, u32, std::collections::HashMap<String, OwnedValue>);
                let (_, flags, options): Call = body.deserialize().unwrap();
                let reason = String::try_from(options["reason"].clone()).unwrap();
                all.lock().unwrap().push(Some((flags, reason)));
                conn.reply(&h, &ObjectPath::try_from(REQUEST).unwrap())
                    .await
            }
            Some("Close") => {
                assert_eq!(h.path().unwrap().as_str(), REQUEST);
                all.lock().unwrap().push(None);
                conn.reply(&h, &()).await
            }
            _ => {
                let e = "org.freedesktop.DBus.Error.UnknownMethod";
                conn.reply_error(&h, e, &"").await
            }
        };
        if r.is_err() {
            return;
        }
    }
}

/// The session bus of the run is private.
async fn portal() -> (Connection, Calls) {
    let conn = Connection::session().await.unwrap();
    let (calls, all) = (MessageStream::from(&conn), Calls::default());
    conn.request_name(PORTAL).await.unwrap();
    let (c, a) = (conn.clone(), all.clone());
    std::thread::spawn(move || block_on(serve(c, calls, a)));
    (conn, all)
}

/// Waits until the portal got `n` calls. The last one is an inhibit when `n` is odd.
fn wait_calls(calls: &Calls, n: usize) {
    until(&format!("{n} calls"), || calls.lock().unwrap().len() >= n);
    let all = calls.lock().unwrap();
    assert_eq!(all.len(), n, "{all:?}");
    for (i, call) in all.iter().enumerate() {
        // 8: the desktop does not become idle.
        let awake = (i % 2 == 0).then(|| (8, "A slideshow runs".to_owned()));
        assert_eq!(*call, awake, "{all:?}");
    }
}

pub async fn wait_button(a11y: &AccessibilityConnection, name: &str, on: bool) {
    wait_for(a11y, name, |n| {
        (has(n, name, Role::Button) == on).then_some(())
    })
    .await;
}

/// IT-VIEW-027, IT-VIEW-028: F11, the names of the controls, two times Escape, and the slideshow of the selected pictures.
/// The desktop stays awake only while the slideshow runs. A lock of the screen gives a pause.
#[test]
fn a_slideshow_of_the_selection_keeps_the_screen_on() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-slideshow");
    three_photos(&home);
    let (bus, calls) = block_on(portal());
    let (mut app, _) = start_logged(&home, &[("GDK_DEBUG", "portals")]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        three_cells(a11y).await;
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "00.jpg, full image").await;
        keys.press(F11).await;
        for name in ["Previous", "Next", "Slideshow", EXIT] {
            wait_button(a11y, name, true).await;
        }
        wait_label(a11y, "1 of 3").await;
        press(a11y, "Next", Role::Button).await;
        wait_label(a11y, "2 of 3").await;
        keys.press(key::PAGE_DOWN).await;
        wait_label(a11y, "3 of 3").await;
        keys.press(key::PAGE_UP).await;
        wait_label(a11y, "2 of 3").await;
        keys.press(key::RIGHT).await;
        wait_label(a11y, "3 of 3").await;
        keys.press(F11).await;
        wait_button(a11y, EXIT, false).await;
        keys.press(F11).await;
        wait_button(a11y, EXIT, true).await;
        keys.press(key::ESCAPE).await;
        wait_button(a11y, EXIT, false).await;
        wait_label(a11y, "02.jpg, full image").await;
        keys.press(key::ESCAPE).await;
        three_cells(a11y).await;
        assert!(calls.lock().unwrap().is_empty());

        select_first(a11y, keys).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        keys.press(key::RIGHT).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        wait_label(a11y, "2 items selected").await;
        keys.press(key::MENU).await;
        let items = photo_menu(a11y).await;
        assert!(items.contains(&"Slideshow".to_owned()), "{items:?}");
        press(a11y, "Slideshow", Role::MenuItem).await;
        wait_label(a11y, "1 of 2").await;
        wait_calls(&calls, 1);
        press(a11y, "Pause", Role::Button).await;
        wait_button(a11y, "Continue", true).await;
        // The page keys of the number block.
        keys.press(89).await;
        wait_label(a11y, "2 of 2").await;
        keys.press(81).await;
        wait_label(a11y, "1 of 2").await;
        wait_calls(&calls, 2);
        press(a11y, "Continue", Role::Button).await;
        wait_calls(&calls, 3);
        let saver = ("/org/gnome/ScreenSaver", "org.gnome.ScreenSaver");
        let to = None::<&str>;
        let signal = bus.emit_signal(to, saver.0, saver.1, "ActiveChanged", &(true,));
        signal.await.unwrap();
        wait_button(a11y, "Continue", true).await;
        wait_calls(&calls, 4);
        press(a11y, "Continue", Role::Button).await;
        wait_calls(&calls, 5);
        press(a11y, "Stop Slideshow", Role::Button).await;
        wait_button(a11y, "Slideshow", true).await;
        wait_calls(&calls, 6);
        press(a11y, "Slideshow", Role::Button).await;
        wait_calls(&calls, 7);
        keys.press(key::ESCAPE).await;
        wait_button(a11y, EXIT, false).await;
        wait_calls(&calls, 8);
        // The end of the program ends the request too.
        keys.press(F11).await;
        press_when_there(a11y, "Slideshow").await;
        wait_calls(&calls, 9);
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    wait_calls(&calls, 10);
    block_on(async {
        bus.close().await.unwrap();
    });
}

/// IT-VIEW-027: F and F11 in the grid open the focused photo on the full screen, and each way out goes back to the grid.
/// Control: from the open viewer, they go back to the viewer in the window.
#[test]
fn a_key_opens_the_photo_of_the_grid_on_the_full_screen() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-fullscreen-key");
    three_photos(&home);
    let _app = home.start();
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        three_cells(a11y).await;
        select_first(a11y, keys).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Press).await;
        keys.press(key::RIGHT).await;
        keys.send(key::SHIFT_L, "", KeySynthType::Release).await;
        wait_label(a11y, "2 items selected").await;
        for (open, close) in [(F, Some(F)), (F11, Some(F11)), (F, None)] {
            keys.press(open).await;
            wait_button(a11y, EXIT, true).await;
            wait_label(a11y, "2 of 3").await;
            match close {
                Some(code) => keys.press(code).await,
                None => press(a11y, EXIT, Role::Button).await,
            }
            wait_button(a11y, EXIT, false).await;
            three_cells(a11y).await;
        }

        // Not with a modifier key: the photo then opens in the window.
        for with in [key::SHIFT_L, key::CONTROL_L] {
            keys.send(with, "", KeySynthType::Press).await;
            keys.press(F).await;
            keys.send(with, "", KeySynthType::Release).await;
        }
        keys.press(key::RETURN).await;
        wait_label(a11y, "01.jpg, full image").await;
        wait_button(a11y, EXIT, false).await;
        for code in [F, F11] {
            keys.press(code).await;
            wait_button(a11y, EXIT, true).await;
            keys.press(code).await;
            wait_button(a11y, EXIT, false).await;
            wait_label(a11y, "01.jpg, full image").await;
        }
        // Escape leaves only the full screen, also after a start from the grid.
        keys.press(key::ESCAPE).await;
        three_cells(a11y).await;
        keys.press(F).await;
        wait_button(a11y, EXIT, true).await;
        keys.press(key::ESCAPE).await;
        wait_button(a11y, EXIT, false).await;
        wait_label(a11y, "01.jpg, full image").await;
    });
}

/// IT-VIEW-028, VLT-022: the slideshow of the locked view keeps the screen on too. The close of the view ends it, the full
/// screen and the request. The request names no picture.
#[test]
fn the_close_of_the_locked_view_ends_its_slideshow() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-slideshow");
    three_photos(&home);
    lock_first(&home, 2);
    let (bus, calls) = block_on(portal());
    let (_app, _) = start_logged(&home, &[("GDK_DEBUG", "portals")]);
    block_on(async {
        let a11y = &connect().await;
        wait_cells(a11y, 1).await;
        let keys = &Keys::new(a11y).await;
        let normal = enabled();
        open_with(a11y, keys, PASSWORD, 2).await;
        back(&home, a11y).await;
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "00.jpg, full image").await;
        for (code, name) in [(key::PAGE_DOWN, "01.jpg"), (key::PAGE_UP, "00.jpg")] {
            keys.press(code).await;
            wait_label(a11y, &format!("{name}, full image")).await;
        }
        keys.press(F11).await;
        // The locked view keeps its button, and its warning: the test has no login service.
        wait_button(a11y, "Slideshow", true).await;
        wait_button(a11y, LOCK_AGAIN, true).await;
        assert_eq!(wait_label(a11y, NO_SIGNALS).await, NO_SIGNALS);
        press(a11y, "Slideshow", Role::Button).await;
        wait_calls(&calls, 1);
        press(a11y, LOCK_AGAIN, Role::Button).await;
        wait_cells(a11y, 1).await;
        wait_calls(&calls, 2);
        wait_button(a11y, EXIT, false).await;

        // The same with the keys.
        open_with(a11y, keys, PASSWORD, 2).await;
        back(&home, a11y).await;
        select_first(a11y, keys).await;
        keys.press(F).await;
        press_when_there(a11y, "Slideshow").await;
        wait_calls(&calls, 3);
        ctrl_l(keys).await;
        wait_cells(a11y, 1).await;
        wait_calls(&calls, 4);
        wait_button(a11y, EXIT, false).await;
        assert_eq!(enabled(), normal);
        bus.close().await.unwrap();
    });
}
