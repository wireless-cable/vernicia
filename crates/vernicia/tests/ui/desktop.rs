//! The signals of the desktop (VLT-022) and the protection of the process (VLT-023), with a fake login service on a
//! private system bus. No test reaches the login service or the session of the computer.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::MetadataExt;
use std::pin::Pin;
use std::sync::atomic::AtomicU8;

use atspi::zbus::export::futures_core::Stream;
use atspi::zbus::zvariant::{Fd, ObjectPath, Value};
use atspi::zbus::{Connection, MessageStream, connection, message::Type};

use super::*;

const MANAGER: &str = "org.freedesktop.login1.Manager";
const LOGIN_PATH: &str = "/org/freedesktop/login1";
const SESSION: &str = "org.freedesktop.login1.Session";
const SESSION_PATH: &str = "/org/freedesktop/login1/session/_31";
/// The start of `NO_SIGNALS`.
const WARNING: &str = "vernicia cannot find out when the computer suspends";

/// The clients that hold an inhibitor: the name, and true after the client closed it.
type Inhibitors = Arc<Mutex<Vec<(String, Arc<AtomicBool>)>>>;

/// A private bus with a login service that only the tests know.
struct Login {
    bus: Child,
    address: String,
    conn: Connection,
    inhibitors: Inhibitors,
    log: PathBuf,
    /// The service refuses `Inhibit` (1), or answers `GetSession` only after 2 s (2).
    fault: Arc<AtomicU8>,
}

impl Drop for Login {
    fn drop(&mut self) {
        let _ = self.bus.kill();
        let _ = self.bus.wait();
    }
}

impl Login {
    fn start(home: &Home) -> Self {
        let config = home.path("system-bus.conf");
        let text = "<busconfig><listen>unix:tmpdir=/tmp</listen><policy context='default'><allow send_destination='*'/>\
            <allow eavesdrop='true'/><allow own='*'/><allow user='*'/></policy></busconfig>";
        std::fs::write(&config, text).unwrap();
        let mut bus = Command::new("dbus-daemon")
            .arg("--nofork")
            .arg("--print-address")
            .arg(format!("--config-file={}", config.display()))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut address = String::new();
        let out = bus.stdout.take().unwrap();
        BufReader::new(out).read_line(&mut address).unwrap();
        let address = address.trim().to_owned();
        let inhibitors = Inhibitors::default();
        let fault = Arc::new(AtomicU8::new(0));
        let conn = block_on(async {
            let conn = client(&address).await;
            let calls = MessageStream::from(&conn);
            conn.request_name("org.freedesktop.login1").await.unwrap();
            let (c, i, f) = (conn.clone(), inhibitors.clone(), fault.clone());
            std::thread::spawn(move || block_on(serve(c, calls, i, f)));
            conn
        });
        Self {
            bus,
            address,
            conn,
            inhibitors,
            log: home.path("log"),
            fault,
        }
    }

    async fn emit(&self, path: &str, interface: &str, name: &str, body: Body) {
        emit(&self.conn, path, interface, name, body).await;
    }

    async fn suspend(&self, starts: bool) {
        self.emit(LOGIN_PATH, MANAGER, "PrepareForSleep", Body::Bool(starts))
            .await;
    }

    async fn hint(&self, locked: bool) {
        let properties = "org.freedesktop.DBus.Properties";
        self.emit(
            SESSION_PATH,
            properties,
            "PropertiesChanged",
            Body::Hint(locked),
        )
        .await;
    }

    /// True while a client with this name delays a suspend.
    fn waits_for(&self, who: &str) -> bool {
        let all = self.inhibitors.lock().unwrap();
        all.iter()
            .any(|(w, closed)| w == who && !closed.load(Ordering::SeqCst))
    }

    fn wait(&self, who: &str, on: bool) {
        let end = Instant::now() + DEADLINE;
        while self.waits_for(who) != on {
            let log = || std::fs::read_to_string(&self.log).unwrap();
            assert!(Instant::now() < end, "{who} holds: {}. {}", !on, log());
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

enum Body {
    None,
    Bool(bool),
    Hint(bool),
}

async fn emit(conn: &Connection, path: &str, interface: &str, name: &str, body: Body) {
    let to = None::<&str>;
    match body {
        Body::None => conn.emit_signal(to, path, interface, name, &()).await,
        Body::Bool(b) => conn.emit_signal(to, path, interface, name, &(b,)).await,
        Body::Hint(b) => {
            let values = HashMap::from([("LockedHint", Value::from(b))]);
            let body = (SESSION, values, Vec::<String>::new());
            conn.emit_signal(to, path, interface, name, &body).await
        }
    }
    .unwrap();
}

async fn client(address: &str) -> Connection {
    let b = connection::Builder::address(address).unwrap();
    b.build().await.unwrap()
}

/// Answers the calls of the clients until the bus ends.
async fn serve(
    conn: Connection,
    mut calls: MessageStream,
    inhibitors: Inhibitors,
    fault: Arc<AtomicU8>,
) {
    while let Some(Ok(m)) = std::future::poll_fn(|cx| Pin::new(&mut calls).poll_next(cx)).await {
        let h = m.header();
        if h.message_type() != Type::MethodCall {
            continue;
        }
        let r = match h.member().map(|m| m.as_str()) {
            Some("GetSession") => {
                let id: String = m.body().deserialize().unwrap();
                assert_eq!(id, "auto");
                if fault.load(Ordering::SeqCst) == 2 {
                    std::thread::sleep(Duration::from_secs(3));
                }
                let path = ObjectPath::try_from(SESSION_PATH).unwrap();
                conn.reply(&h, &path).await
            }
            Some("Inhibit") if fault.load(Ordering::SeqCst) == 1 => {
                let e = "org.freedesktop.DBus.Error.AccessDenied";
                conn.reply_error(&h, e, &"").await
            }
            Some("Inhibit") => {
                let body = m.body();
                let (what, who, _, mode): (&str, &str, &str, &str) = body.deserialize().unwrap();
                assert_eq!((what, mode), ("sleep", "delay"));
                let (mut end, fd) = std::io::pipe().unwrap();
                let closed = Arc::new(AtomicBool::new(false));
                inhibitors
                    .lock()
                    .unwrap()
                    .push((who.to_owned(), closed.clone()));
                // The end of the pipe tells that each copy of the other side closed.
                std::thread::spawn(move || {
                    let _ = end.read(&mut [0]);
                    closed.store(true, Ordering::SeqCst);
                });
                conn.reply(&h, &Fd::from(std::os::fd::OwnedFd::from(fd)))
                    .await
            }
            _ => {
                let e = "org.freedesktop.DBus.Error.UnknownMethod";
                conn.reply_error(&h, e, &"").await
            }
        };
        r.unwrap();
    }
}

fn until(what: &str, f: impl Fn() -> bool) {
    let end = Instant::now() + DEADLINE;
    while !f() {
        assert!(Instant::now() < end, "not in time: {what}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// True when another process of the user can read the memory of the app: the kernel gives the files of a process that is
/// not dumpable to root.
fn dumpable(app: &App) -> bool {
    let owner = |pid: u32| {
        let m = std::fs::metadata(format!("/proc/{pid}/environ"));
        m.unwrap().uid()
    };
    owner(app.0.id()) == owner(std::process::id())
}

/// The helper processes of the app.
fn helpers(app: &App) -> BTreeSet<u32> {
    let parent = format!("PPid:\t{}\n", app.0.id());
    let all = std::fs::read_dir("/proc").unwrap().flatten();
    let pid = |e: std::fs::DirEntry| e.file_name().to_str()?.parse::<u32>().ok();
    all.filter_map(pid)
        .filter(|p| {
            let s = std::fs::read_to_string(format!("/proc/{p}/status")).unwrap_or_default();
            s.contains(&parent) && !s.contains("State:\tZ")
        })
        .collect()
}

/// IT-VLT-022, IT-VLT-023: each signal closes the view: the library shows, no helper of the view runs, and the process is in
/// its normal state again. The login service waits with the suspend until then, and it waits longer for a client that
/// ignores the signal.
#[test]
fn each_signal_of_the_desktop_closes_the_view() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-signals");
    three_photos(&home);
    lock_first(&home, 1);
    let mut login = Login::start(&home);
    let address = login.address.clone();
    let (app, _) = start_logged(&home, &[("DBUS_SYSTEM_BUS_ADDRESS", &address)]);
    block_on(async {
        let other = client(&address).await;
        let args = ("sleep", "control", "a test", "delay");
        let call = other.call_method(
            Some("org.freedesktop.login1"),
            LOGIN_PATH,
            Some(MANAGER),
            "Inhibit",
            &args,
        );
        let _held = call.await.unwrap();
        let session = Connection::session().await.unwrap();
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let limits = std::fs::read_to_string(format!("/proc/{}/limits", app.0.id())).unwrap();
        let core = limits.lines().find(|l| l.starts_with("Max core file size"));
        let core: Vec<_> = core.unwrap().split_whitespace().collect();
        assert_eq!(core[4..6], ["0", "0"], "{core:?}");
        assert!(dumpable(&app), "control: the normal state");
        assert!(!login.waits_for("vernicia"), "control");
        let keys = Keys::new(&a11y).await;
        let saver = ("/org/gnome/ScreenSaver", "org.gnome.ScreenSaver");
        for signal in ["Lock", "LockedHint", "ActiveChanged", "PrepareForSleep"] {
            let before = helpers(&app);
            open_with(&a11y, &keys, PASSWORD, 1).await;
            back(&home, &a11y).await;
            login.wait("vernicia", true);
            assert!(!dumpable(&app), "{signal}");
            let own: Vec<_> = helpers(&app).difference(&before).copied().collect();
            assert!(!own.is_empty(), "control: the view has helpers");
            assert!(label_with(&app_tree(&a11y).await, WARNING).is_none());
            // The end of a screen lock closes nothing.
            login.hint(false).await;
            emit(
                &session,
                saver.0,
                saver.1,
                "ActiveChanged",
                Body::Bool(false),
            )
            .await;
            std::thread::sleep(Duration::from_millis(300));
            assert!(login.waits_for("vernicia") && !dumpable(&app), "{signal}");
            match signal {
                "Lock" => login.emit(SESSION_PATH, SESSION, signal, Body::None).await,
                "LockedHint" => login.hint(true).await,
                "ActiveChanged" => {
                    emit(&session, saver.0, saver.1, signal, Body::Bool(true)).await;
                }
                _ => login.suspend(true).await,
            }
            login.wait("vernicia", false);
            let after = helpers(&app);
            assert!(own.iter().all(|h| !after.contains(h)), "{signal}");
            until("the normal state", || dumpable(&app));
            assert!(login.waits_for("control"), "{signal}");
            wait_cells(&a11y, 2).await;
            if signal == "PrepareForSleep" {
                login.suspend(false).await;
            }
        }
        // The bus ends. The program goes on, and the view tells that it stays open.
        open_with(&a11y, &keys, PASSWORD, 1).await;
        login.bus.kill().unwrap();
        wait_label(&a11y, WARNING).await;
        back(&home, &a11y).await;
        ctrl_l(&keys).await;
        wait_cells(&a11y, 2).await;
        assert!(label_with(&app_tree(&a11y).await, WARNING).is_none());
    });
}

/// IT-VLT-022: with no login service, the locked view tells that it does not close by itself.
#[test]
fn without_a_login_service_the_view_has_a_warning() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-no-login");
    three_photos(&home);
    lock_first(&home, 1);
    let _app = start_logged(&home, &[]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        assert!(label_with(&app_tree(&a11y).await, WARNING).is_none());
        open_with(&a11y, &keys, PASSWORD, 1).await;
        assert_eq!(wait_label(&a11y, WARNING).await, text::NO_SIGNALS);
    });
}

/// VLT-022: the login service refuses only the delay of a suspend: the warning says this, and a signal still closes the
/// view. With a slow login service, the view shows only when a signal can close it.
#[test]
fn a_view_waits_for_the_login_service() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-slow-login");
    three_photos(&home);
    lock_first(&home, 1);
    let login = Login::start(&home);
    for fault in [1, 2] {
        login.fault.store(fault, Ordering::SeqCst);
        let env = [("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str())];
        let (mut app, _) = start_logged(&home, &env);
        block_on(async {
            let a11y = connect().await;
            wait_cells(&a11y, 2).await;
            let keys = Keys::new(&a11y).await;
            open_with(&a11y, &keys, PASSWORD, 1).await;
            if fault == 1 {
                wait_label(&a11y, text::NO_DELAY).await;
            } else {
                assert!(login.waits_for("vernicia"), "the view shows too early");
                assert!(label_with(&app_tree(&a11y).await, WARNING).is_none());
            }
            login.hint(true).await;
            wait_cells(&a11y, 2).await;
            back(&home, &a11y).await;
            ctrl_q(&Keys::new(&a11y).await).await;
        });
        wait_end(&mut app, DEADLINE);
    }
}

/// VLT-022: a disk hangs in an unlock for good, and the screen locks. The program ends, because the unlock has the key.
/// The next start has the picture in the lock.
#[test]
fn an_unlock_that_hangs_ends_the_program() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-unlock-hangs");
    three_photos(&home);
    lock_first(&home, 1);
    let login = Login::start(&home);
    let env = [
        ("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str()),
        ("VERNICIA_TEST_VAULT_MS", "600000"),
        ("VERNICIA_TEST_VIEW_HANGS_MS", "600000"),
        ("VERNICIA_TEST_UNLOCK_HANGS", "1"),
    ];
    let (mut app, _) = start_logged(&home, &env);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 1).await;
        back(&home, &a11y).await;
        select_first(&a11y, &keys).await;
        choose(&a11y, &keys, "Unlock for Good…").await;
        press_when_there(&a11y, "Unlock for Good").await;
        wait_label(&a11y, "vernicia moves the pictures into the library").await;
        login.wait("vernicia", true);
        login.hint(true).await;
        login.wait("vernicia", false);
    });
    wait_end(&mut app, 3 * DEADLINE);
    assert_eq!((count(&home, "item"), count(&home, "vault_op")), (2, 0));
}

/// VLT-014, VLT-023: the portal does not know the program and refuses it, as while the memory is protected. A message says
/// to write the key down, and the dialog goes on.
#[test]
fn a_portal_that_refuses_gives_a_message() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-portal");
    three_photos(&home);
    let login = Login::start(&home);
    let portal = "org.freedesktop.portal.Desktop";
    let bus = block_on(async {
        let conn = Connection::session().await.unwrap();
        let mut calls = MessageStream::from(&conn);
        conn.request_name(portal).await.unwrap();
        let c = conn.clone();
        std::thread::spawn(move || {
            block_on(async {
                while let Some(Ok(m)) =
                    std::future::poll_fn(|cx| Pin::new(&mut calls).poll_next(cx)).await
                {
                    if m.header().message_type() == Type::MethodCall {
                        let e = "org.freedesktop.DBus.Error.AccessDenied";
                        let _ = c.reply_error(&m.header(), e, &"no").await;
                    }
                }
            })
        });
        conn
    });
    let env = [
        ("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str()),
        ("ADW_DISABLE_PORTAL", ""),
    ];
    let (app, _) = start_logged(&home, &env);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 3).await;
        let keys = Keys::new(&a11y).await;
        to_recovery(&a11y, &keys, true).await;
        press(&a11y, "Save to a File…", Role::Button).await;
        wait_label(&a11y, text::NO_FILE_DIALOG).await;
        assert!(!dumpable(&app), "no second try without the protection");
        assert!(!works(&a11y, "Lock the Pictures").await);
        keys.tab_to(&a11y, WROTE, Role::CheckBox).await;
        keys.press(SPACE).await;
        wait_works(&a11y, "Lock the Pictures", true).await;
        // The next test has no portal on this bus.
        bus.release_name(portal).await.unwrap();
    });
}

/// VLT-022: a screen lock closes the dialog with the recovery key and its file dialog. The process stays
/// protected while the file dialog is open.
#[test]
fn a_screen_lock_closes_the_dialog_with_the_key() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-signal-dialog");
    three_photos(&home);
    let login = Login::start(&home);
    let (app, _) = start_logged(&home, &[("DBUS_SYSTEM_BUS_ADDRESS", &login.address)]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 3).await;
        let keys = Keys::new(&a11y).await;
        for chooser in [false, true] {
            assert!(dumpable(&app), "control");
            to_recovery(&a11y, &keys, true).await;
            login.wait("vernicia", true);
            assert!(!dumpable(&app));
            if chooser {
                press(&a11y, "Save to a File…", Role::Button).await;
                wait_for_window(&a11y, "Save the Recovery Key").await;
                assert!(!dumpable(&app), "the key is in the memory");
            }
            login.hint(true).await;
            back(&home, &a11y).await;
            until("the normal state", || dumpable(&app));
            login.wait("vernicia", false);
            // The next lock starts with an empty dialog.
            select_first(&a11y, &keys).await;
            choose(&a11y, &keys, LOCK).await;
            wait_for_focus(&a11y, "Password").await;
            assert!(!all_text(&a11y).await.contains("AGE-SECRET-KEY"));
            press(&a11y, "Cancel", Role::Button).await;
            back(&home, &a11y).await;
        }
    });
}

/// VLT-022: a lock of pictures goes on while the screen is locked. It stops before a suspend, and the suspend waits for
/// this.
#[test]
fn a_lock_stops_before_a_suspend_and_not_at_a_screen_lock() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-signal-lock");
    three_photos(&home);
    lock_first(&home, 1);
    let login = Login::start(&home);
    let env = [
        ("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str()),
        ("VERNICIA_TEST_VAULT_MS", "4000"),
    ];
    let (app, _) = start_logged(&home, &env);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        let mut late = false;
        for (suspend, left) in [(true, 2), (true, 2), (false, 1)] {
            let early = suspend && !std::mem::replace(&mut late, true);
            select_first(&a11y, &keys).await;
            choose(&a11y, &keys, LOCK).await;
            type_password(&a11y, &keys, PASSWORD).await;
            wait_label(&a11y, "locks the pictures…").await;
            if !early {
                // The time of the test between the check of the password and the first picture.
                std::thread::sleep(Duration::from_millis(1500));
            }
            login.wait("vernicia", true);
            if suspend {
                login.suspend(true).await;
                // The desktop locks its screen before a suspend.
                login.hint(true).await;
            } else {
                login.hint(true).await;
            }
            std::thread::sleep(Duration::from_millis(300));
            assert!(login.waits_for("vernicia"), "control: the lock runs");
            if suspend {
                // The report stays for the user, and the computer does not wait for it.
                login.wait("vernicia", false);
                login.suspend(false).await;
            }
            wait_label(
                &a11y,
                if early {
                    text::STOPPED
                } else if suspend {
                    "The other pictures did not move."
                } else {
                    "locked: 1."
                },
            )
            .await;
            press(&a11y, "Close", Role::Button).await;
            wait_cells(&a11y, left).await;
            back(&home, &a11y).await;
            until("the normal state", || dumpable(&app));
        }
    });
    drop(app);
    assert_eq!((count(&home, "item"), count(&home, "vault_op")), (1, 0));
}

/// IT-VLT-022: the suspend waits until the last read of the view ended, because this read has the key.
#[test]
fn a_suspend_waits_for_the_last_read_of_the_view() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-signal-read");
    three_photos(&home);
    lock_first(&home, 1);
    let login = Login::start(&home);
    let env = [
        ("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str()),
        ("VERNICIA_TEST_VIEW_HANGS_MS", "5000"),
    ];
    let (app, _) = start_logged(&home, &env);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        open_with(&a11y, &Keys::new(&a11y).await, PASSWORD, 1).await;
        login.suspend(true).await;
        wait_label(&a11y, "Closing the Locked Pictures…").await;
        assert!(login.waits_for("vernicia") && !dumpable(&app));
        login.wait("vernicia", false);
        until("the normal state", || dumpable(&app));
        wait_cells(&a11y, 2).await;
    });
}

/// IT-VLT-022: the suspend comes while a large file decrypts for an unlock for good. The close does not wait for the end of
/// the file, and the picture stays in the lock.
#[test]
fn a_suspend_does_not_wait_for_a_large_unlock() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-signal-unlock");
    let lib = three_photos(&home);
    let size = 800_000_000;
    let path = grow_first(&home, size);
    let mut f = std::fs::File::open(&path).unwrap();
    let mut hash = Sha256::new();
    let mut part = vec![0; 1 << 20];
    loop {
        match f.read(&mut part).unwrap() {
            0 => break,
            n => hash.update(&part[..n]),
        }
    }
    let hex: String = hash.finalize().iter().map(|b| format!("{b:02x}")).collect();
    sql(
        &home,
        &format!("UPDATE file SET sha256 = x'{hex}' WHERE size = {size}"),
    );
    lock_first(&home, 1);
    assert!(!path.exists(), "control: the picture is in the lock");
    let login = Login::start(&home);
    let (mut app, _) = start_logged(&home, &[("DBUS_SYSTEM_BUS_ADDRESS", &login.address)]);
    let plain = || {
        let dir = std::fs::read_dir(lib.join(".vernicia/tmp"));
        let files = dir.into_iter().flatten().flatten();
        files
            .filter_map(|e| e.metadata().ok())
            .map(|m| m.len())
            .max()
            .unwrap_or(0)
    };
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 1).await;
        back(&home, &a11y).await;
        select_first(&a11y, &keys).await;
        choose(&a11y, &keys, "Unlock for Good…").await;
        login.wait("vernicia", true);
        press_when_there(&a11y, "Unlock for Good").await;
        until("the file decrypts", || plain() > 10_000_000);
        login.suspend(true).await;
        login.wait("vernicia", false);
        assert!(plain() < size, "the close waited for the file");
        wait_label(
            &a11y,
            "closed during the work. Pictures that vernicia moved into the library: 0.",
        )
        .await;
        wait_cells(&a11y, 2).await;
        back(&home, &a11y).await;
        ctrl_q(&Keys::new(&a11y).await).await;
    });
    wait_end(&mut app, DEADLINE);
    assert!(!path.exists());
    assert_eq!((count(&home, "item"), count(&home, "vault_op")), (2, 0));
}
