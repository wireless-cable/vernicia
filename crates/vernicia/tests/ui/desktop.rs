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
use crate::give::{Fake, Memory, cast_all};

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
    /// The service refuses `Inhibit` (1), or answers `GetSession` late, but in the limit of a call (2).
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
                    std::thread::sleep(Duration::from_millis(4500));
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

pub fn until(what: &str, mut f: impl FnMut() -> bool) {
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
    let (run, fake) = (Memory::new(), Fake::new(&home));
    fake.install("");
    let env = [
        ("DBUS_SYSTEM_BUS_ADDRESS", &address[..]),
        ("PATH", fake.0.to_str().unwrap()),
        ("XDG_RUNTIME_DIR", run.0.to_str().unwrap()),
    ];
    let (app, _) = start_logged(&home, &env);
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
        let savers = ["freedesktop", "gnome", "cinnamon", "mate", "xfce"];
        let savers = savers.map(|n| format!("org.{n}.ScreenSaver"));
        let path = |saver: &str| format!("/{}", saver.replace('.', "/"));
        let login_signals = ["Lock", "LockedHint", "PrepareForSleep"];
        for signal in login_signals
            .into_iter()
            .chain(savers.iter().map(|s| &s[..]))
        {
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
            for s in &savers {
                emit(&session, &path(s), s, "ActiveChanged", Body::Bool(false)).await;
            }
            std::thread::sleep(Duration::from_millis(300));
            assert!(login.waits_for("vernicia") && !dumpable(&app), "{signal}");
            cast_all(&a11y, &keys, 1).await;
            assert!(fake.files()[0].starts_with(run.copies().unwrap()));
            match signal {
                "Lock" => login.emit(SESSION_PATH, SESSION, signal, Body::None).await,
                "LockedHint" => login.hint(true).await,
                "PrepareForSleep" => login.suspend(true).await,
                saver => {
                    emit(
                        &session,
                        &path(saver),
                        saver,
                        "ActiveChanged",
                        Body::Bool(true),
                    )
                    .await;
                }
            }
            login.wait("vernicia", false);
            assert_eq!(run.copies(), None, "{signal}");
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
            choose(&a11y, &keys, OPEN).await;
            wait_for_focus(&a11y, "Password").await;
            keys.text(PASSWORD).await;
            assert!(!login.waits_for("vernicia"), "control: no answer yet");
            keys.press(key::RETURN).await;
            wait_for(&a11y, "the lock button", |t| {
                has(t, LOCK_AGAIN, Role::Button).then_some(())
            })
            .await;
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
/// The unlock is in the middle of its steps: the picture is in the library folder with no row. The next start puts it back
/// into the lock.
#[test]
fn an_unlock_that_hangs_ends_the_program() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-unlock-hangs");
    let lib = three_photos(&home);
    let plains = || library_bytes(&lib).len();
    lock_first(&home, 1);
    let login = Login::start(&home);
    // The signal, and the environment that makes the limit for an unlock short. A suspend needs none.
    for (suspend, short) in [(false, "VERNICIA_TEST_UNLOCK_HANGS"), (true, "CONTROL")] {
        let env = [
            ("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str()),
            ("VERNICIA_FAILPOINTS", "hang:vault-unlock-placed"),
            (short, "1"),
        ];
        let (mut app, log) = start_logged(&home, &env);
        block_on(async {
            let a11y = connect().await;
            wait_cells(&a11y, 2).await;
            assert_eq!(
                plains(),
                2,
                "the recovery took the picture out of the library"
            );
            let keys = Keys::new(&a11y).await;
            open_with(&a11y, &keys, PASSWORD, 1).await;
            back(&home, &a11y).await;
            select_first(&a11y, &keys).await;
            choose(&a11y, &keys, "Unlock for Good…").await;
            press_when_there(&a11y, "Unlock for Good").await;
            until("the middle of the unlock", || {
                let log = std::fs::read_to_string(&log).unwrap();
                log.contains("failpoint vault-unlock-placed: hang")
            });
            login.wait("vernicia", true);
            if suspend {
                login.suspend(true).await;
            } else {
                login.hint(true).await;
            }
            login.wait("vernicia", false);
        });
        if suspend {
            // The end of the process released the inhibitor.
            wait_kill(&mut app);
        } else {
            wait_end(&mut app, 3 * DEADLINE);
        }
        assert_eq!((plains(), count(&home, "vault_op")), (3, 1), "control");
    }
    let (_app, _) = start_logged(&home, &[]);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        open_with(&a11y, &keys, PASSWORD, 1).await;
    });
    assert_eq!(plains(), 2);
}

/// Waits for the end of a program that ended itself with no normal close.
fn wait_kill(app: &mut App) {
    let start = Instant::now();
    loop {
        if let Some(s) = app.0.try_wait().unwrap() {
            use std::os::unix::process::ExitStatusExt;
            assert_eq!(s.signal(), Some(9), "{s}");
            return;
        }
        assert!(start.elapsed() < DEADLINE, "the program still runs");
        std::thread::sleep(Duration::from_millis(20));
    }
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
    let hold = Hold::new(&home);
    let env = [
        ("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str()),
        hold.env(),
    ];
    let (app, _) = start_logged(&home, &env);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        let mut late = false;
        for (suspend, left) in [(true, 2), (true, 2), (false, 1)] {
            let early = suspend && !std::mem::replace(&mut late, true);
            // Before the check of the password, or between it and the first picture.
            let point = if early { "check" } else { "work" };
            hold.set(point);
            select_first(&a11y, &keys).await;
            choose(&a11y, &keys, LOCK).await;
            type_password(&a11y, &keys, PASSWORD).await;
            wait_label(&a11y, "locks the pictures…").await;
            hold.reached(point);
            login.wait("vernicia", true);
            if suspend {
                login.suspend(true).await;
                // The desktop locks its screen before a suspend.
                login.hint(true).await;
                wait_works(&a11y, "Cancel", false).await;
            } else {
                login.hint(true).await;
                // Nothing shows that the signal arrived. A shorter time makes only this check weaker.
                std::thread::sleep(Duration::from_millis(300));
                assert!(works(&a11y, "Cancel").await, "the lock stopped");
            }
            assert!(login.waits_for("vernicia"), "control: the lock runs");
            hold.go(point);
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

/// VLT-022: the suspend comes between two pictures of a lock. The first one is in the lock, the second one stays in the
/// library, and the suspend waits for the end of the first one.
#[test]
fn a_suspend_stops_a_lock_between_two_pictures() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-signal-between");
    let lib = three_photos(&home);
    lock_first(&home, 1);
    let login = Login::start(&home);
    let env = [("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str()), BETWEEN];
    let (mut app, log) = start_logged(&home, &env);
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 2).await;
        let keys = Keys::new(&a11y).await;
        lock_two(&home, &log, &a11y, &keys).await;
        login.suspend(true).await;
        std::thread::sleep(Duration::from_millis(300));
        assert!(login.waits_for("vernicia"), "control: the lock runs");
        login.wait("vernicia", false);
        let t = wait_label(&a11y, "Pictures that vernicia locked: 1.").await;
        assert!(t.contains("The other pictures did not move."), "{t}");
        login.suspend(false).await;
        press(&a11y, "Close", Role::Button).await;
        wait_cells(&a11y, 1).await;
        back(&home, &a11y).await;
        ctrl_q(&Keys::new(&a11y).await).await;
    });
    wait_end(&mut app, DEADLINE);
    assert_eq!((count(&home, "item"), count(&home, "vault_op")), (1, 0));
    assert_eq!(library_bytes(&lib).len(), 1);
    let _app = home.start();
    block_on(async {
        let a11y = connect().await;
        wait_cells(&a11y, 1).await;
        open_with(&a11y, &Keys::new(&a11y).await, PASSWORD, 2).await;
    });
}

/// IT-VLT-022: the suspend waits until the last read of the view ended, because this read has the key. When it does not
/// end in the time of the close, the program ends at once, also when the view closed before for a screen lock.
#[test]
fn a_suspend_waits_for_the_last_read_of_the_view() {
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-signal-read");
    three_photos(&home);
    lock_first(&home, 1);
    let login = Login::start(&home);
    for (ms, locks) in [("1500", false), ("600000", false), ("600000", true)] {
        let env = [
            ("DBUS_SYSTEM_BUS_ADDRESS", login.address.as_str()),
            ("VERNICIA_TEST_VIEW_HANGS_MS", ms),
        ];
        let (mut app, _) = start_logged(&home, &env);
        block_on(async {
            let a11y = connect().await;
            wait_cells(&a11y, 2).await;
            open_with(&a11y, &Keys::new(&a11y).await, PASSWORD, 1).await;
            if locks {
                back(&home, &a11y).await;
                let keys = Keys::new(&a11y).await;
                select_first(&a11y, &keys).await;
                keys.press(key::RETURN).await;
                wait_label(&a11y, "00.jpg, full image").await;
                login.hint(true).await;
                wait_label(&a11y, "Closing the Locked Pictures…").await;
                let t = all_text(&a11y).await;
                assert!(!t.contains("full image") && !t.contains("00.jpg"), "{t}");
                // Longer than the wait of the close, and shorter than the 20 s after which the program ends.
                std::thread::sleep(Duration::from_secs(6));
                assert!(app.0.try_wait().unwrap().is_none(), "control");
            }
            login.suspend(true).await;
            if !locks {
                wait_label(&a11y, "Closing the Locked Pictures…").await;
                assert!(login.waits_for("vernicia") && !dumpable(&app));
            }
            login.wait("vernicia", false);
            if ms == "1500" {
                until("the normal state", || dumpable(&app));
                wait_cells(&a11y, 2).await;
                login.suspend(false).await;
            }
        });
        if ms != "1500" {
            // The end of the process released the inhibitor, long before the 20 s.
            wait_kill(&mut app);
        }
    }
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
        // The file goes before the inhibitor does: its size counts until then.
        let mut most = 0;
        until("the close", || {
            most = plain().max(most);
            !login.waits_for("vernicia")
        });
        assert!(
            (10_000_000..size).contains(&most),
            "the close waited: {most}"
        );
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

/// Close of the locked view: the pixels of its pictures do not stay in the memory of the process, which other programs of the
/// user can read then. Four closes leave less than one half of one picture. Control: the same picture in the library is found.
#[test]
fn a_close_leaves_no_large_picture_in_memory() {
    close_leaves_no_pixels("ui-vault-memory", &[]);
}

/// The same when something holds each picture of the view for ever, as an old frame of GTK can do: the close erases the
/// pixels, not only its own references.
#[test]
fn a_close_erases_the_pixels_that_gtk_still_holds() {
    let hold = ("VERNICIA_TEST_HOLDS_PIXELS", "1");
    close_leaves_no_pixels("ui-vault-erase", &[hold]);
}

fn close_leaves_no_pixels(folder: &str, env: &[(&str, &str)]) {
    use vernicia_testkit::fixtures::{Exif, jpeg_of, scene};
    const COLOUR: [u8; 3] = [37, 181, 73];
    const PICTURE: usize = 1600 * 1200 * 4;
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new(folder);
    empty_library(&home);
    let mut img = scene(1600, 1200, 0);
    img.pixels_mut().for_each(|p| p.0 = COLOUR);
    let exif = Exif {
        date: Some("2024:05:09 12:00:00".to_owned()),
        ..Default::default()
    };
    let photo = home.path("0.jpg");
    std::fs::write(&photo, jpeg_of(&img, 95, &exif)).unwrap();
    let open = async |a11y: &AccessibilityConnection, keys: &Keys<'_>| {
        select_first(a11y, keys).await;
        keys.press(key::RETURN).await;
        wait_label(a11y, "full image").await;
    };
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        wait_label(a11y, "No photos yet.").await;
        open_in_app(&home, &[&photo]);
        press_when_there(a11y, "Import").await;
        wait_label(a11y, "Imported: ").await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        wait_cells(a11y, 1).await;
        open(a11y, &Keys::new(a11y).await).await;
        assert!(pixels_in(app.0.id(), COLOUR) > PICTURE / 2, "control");
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    lock_first(&home, 1);
    let (app, _) = start_logged(&home, env);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        for _ in 0..4 {
            wait_label(a11y, "No photos yet.").await;
            open_with(a11y, keys, PASSWORD, 1).await;
            back(&home, a11y).await;
            open(a11y, keys).await;
            ctrl_l(keys).await;
            until("the normal state", || dumpable(&app));
        }
        wait_label(a11y, "No photos yet.").await;
        until("the pixels go", || {
            let left = pixels_in(app.0.id(), COLOUR);
            println!("left: {left}");
            left < PICTURE / 2
        });
    });
}

/// The bytes in the memory of `pid` that are in a run of 64 or more equal pixels with the colour `c`, as RGBA or BGRA.
fn pixels_in(pid: u32, c: [u8; 3]) -> usize {
    use std::os::unix::fs::FileExt;
    let mem = std::fs::File::open(format!("/proc/{pid}/mem")).unwrap();
    let maps = std::fs::read_to_string(format!("/proc/{pid}/maps")).unwrap();
    // A JPEG changes a colour a little.
    let near = |a: u8, b: u8| a.abs_diff(b) <= 6;
    let is = |p: &[u8]| {
        let rgb = near(p[0], c[0]) && near(p[2], c[2]);
        let bgr = near(p[0], c[2]) && near(p[2], c[0]);
        near(p[1], c[1]) && (rgb || bgr)
    };
    let (mut sum, mut buf) = (0, vec![0; 1 << 20]);
    for line in maps.lines().filter(|l| l.contains(" rw")) {
        let (from, to) = line.split_once(' ').unwrap().0.split_once('-').unwrap();
        let at = |s| u64::from_str_radix(s, 16).unwrap();
        for a in (at(from)..at(to)).step_by(buf.len()) {
            let n = buf.len().min((at(to) - a) as usize);
            // A page can go during the read.
            if mem.read_exact_at(&mut buf[..n], a).is_ok() {
                let (pixels, _) = buf[..n].as_chunks::<4>();
                let runs = pixels.chunk_by(|a, b| a == b);
                let runs = runs.filter(|r| r.len() >= 64 && is(&r[0]));
                sum += runs.map(|r| r.len() * 4).sum::<usize>();
            }
        }
    }
    sum
}

/// IT-VLT-022: a suspend that comes directly after a close waits until the screen has no locked picture.
#[test]
fn a_suspend_waits_until_the_picture_is_off_the_screen() {
    use vernicia_testkit::fixtures::{Exif, jpeg_of, scene};
    const COLOUR: [u8; 3] = [37, 181, 73];
    let _one = ONE_APP.lock().unwrap_or_else(|e| e.into_inner());
    helper_is_built();
    let home = Home::new("ui-vault-screen");
    empty_library(&home);
    let mut img = scene(1600, 1200, 0);
    img.pixels_mut().for_each(|p| p.0 = COLOUR);
    let photo = home.path("0.jpg");
    std::fs::write(&photo, jpeg_of(&img, 95, &Exif::default())).unwrap();
    let mut app = home.start();
    block_on(async {
        let a11y = &connect().await;
        wait_label(a11y, "No photos yet.").await;
        open_in_app(&home, &[&photo]);
        press_when_there(a11y, "Import").await;
        wait_label(a11y, "Imported: ").await;
        quit_action();
    });
    wait_end(&mut app, DEADLINE);
    lock_first(&home, 1);
    let login = Login::start(&home);
    let (app, _) = start_logged(&home, &[("DBUS_SYSTEM_BUS_ADDRESS", &login.address)]);
    block_on(async {
        let a11y = &connect().await;
        let keys = &Keys::new(a11y).await;
        for i in 0..5 {
            wait_label(a11y, "No photos yet.").await;
            open_with(a11y, keys, PASSWORD, 1).await;
            back(&home, a11y).await;
            login.wait("vernicia", true);
            select_first(a11y, keys).await;
            keys.press(key::RETURN).await;
            wait_label(a11y, "full image").await;
            until("control: the picture shows", || on_screen(COLOUR) > 100_000);
            ctrl_l(keys).await;
            login.suspend(true).await;
            login.wait("vernicia", false);
            assert_eq!(on_screen(COLOUR), 0, "close {i}");
            until("the normal state", || dumpable(&app));
            login.suspend(false).await;
        }
    });
}

/// The pixels of the X server with the colour `c`. The core protocol of X11 needs no other program and no crate.
fn on_screen(c: [u8; 3]) -> usize {
    use std::io::Write;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixStream};
    let auth = std::fs::read(std::env::var_os("XAUTHORITY").unwrap()).unwrap();
    // The first entry: the family, then the address, the display, the name and the data, each with its length.
    let mut rest = &auth[2..];
    let [_, _, name, data] = [(); 4].map(|()| {
        let n = usize::from(u16::from_be_bytes([rest[0], rest[1]]));
        let (field, after) = rest[2..].split_at(n);
        rest = after;
        field
    });
    let display = std::env::var("DISPLAY").unwrap();
    let n = display.trim_start_matches(':').split('.').next().unwrap();
    let socket = SocketAddr::from_abstract_name(format!("/tmp/.X11-unix/X{n}")).unwrap();
    let mut x = UnixStream::connect_addr(&socket).unwrap();
    let mut hello = vec![b'l', 0, 11, 0, 0, 0];
    hello.extend((name.len() as u16).to_le_bytes());
    hello.extend((data.len() as u16).to_le_bytes());
    hello.extend([0; 2]);
    for field in [name, data] {
        hello.extend(field);
        hello.resize(hello.len().next_multiple_of(4), 0);
    }
    x.write_all(&hello).unwrap();
    let mut read = |n: usize| {
        let mut b = vec![0; n];
        x.read_exact(&mut b).unwrap();
        b
    };
    let head = read(8);
    assert_eq!(head[0], 1, "the X server refuses the test");
    let setup = read(usize::from(u16::from_le_bytes([head[6], head[7]])) * 4);
    let vendor = usize::from(u16::from_le_bytes([setup[16], setup[17]]));
    let root = 32 + vendor.next_multiple_of(4) + 8 * usize::from(setup[21]);
    // The screen starts with the root window. Its size is at byte 20.
    let screen = &setup[root..];
    let mut get = vec![73, 2, 5, 0];
    get.extend(&screen[..4]);
    get.extend([0; 4]);
    get.extend(&screen[20..24]);
    get.extend([0xff; 4]);
    x.write_all(&get).unwrap();
    let mut head = [0; 32];
    x.read_exact(&mut head).unwrap();
    assert_eq!(head[0], 1, "GetImage");
    let len = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
    let mut pixels = vec![0; len as usize * 4];
    x.read_exact(&mut pixels).unwrap();
    // A JPEG changes a colour a little.
    let near = |p: &[u8; 4]| (0..3).all(|i| p[2 - i].abs_diff(c[i]) <= 6);
    pixels.as_chunks::<4>().0.iter().filter(|p| near(p)).count()
}
