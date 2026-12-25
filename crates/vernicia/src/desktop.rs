//! The signals of the desktop that close the locked view (VLT-022), the delay of a suspend until this close ended, and the
//! protection of the memory of the process (VLT-023). ARCHITECTURE.md, section 3.12, has the list of the signals.
//!
//! Before the first [`Guard`], only [`start`] runs: without locked pictures, vernicia never calls the login service.

use std::cell::RefCell;
use std::os::fd::OwnedFd;
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{gio, glib};
use gtk4 as gtk;
use vernicia_core::log::{Level, log};
use vernicia_platform::sandbox::set_dumpable;

use vernicia_viewmodel::vault::{NO_DELAY, NO_SIGNALS};

use crate::vault;

const LOGIN: &str = "org.freedesktop.login1";
const LOGIN_PATH: &str = "/org/freedesktop/login1";
const MANAGER: &str = "org.freedesktop.login1.Manager";
const SESSION: &str = "org.freedesktop.login1.Session";
/// The interfaces of the screen savers. Each one has the signal `ActiveChanged(b)`.
const SAVERS: [&str; 5] = [
    "org.freedesktop.ScreenSaver",
    "org.gnome.ScreenSaver",
    "org.cinnamon.ScreenSaver",
    "org.mate.ScreenSaver",
    "org.xfce.ScreenSaver",
];
/// The limit of a call to the login service, in milliseconds.
const CALL_LIMIT: i32 = 5_000;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Signal {
    /// The screen locks.
    Lock,
    /// The computer suspends. It waits until the inhibitor goes.
    Suspend,
}

#[derive(Default)]
struct State {
    /// The count of all guards, and of the guards of a work.
    guards: usize,
    works: usize,
    /// Between the two signals of a suspend.
    suspends: bool,
    /// [`ask`] runs.
    asks: bool,
    /// The text for the user when the last [`ask`] did not get everything.
    fails: Option<&'static str>,
    /// logind delays a suspend until this closes.
    inhibitor: Option<OwnedFd>,
    login: Vec<gio::SignalSubscription>,
    savers: Vec<gio::SignalSubscription>,
}

impl State {
    /// A dialog that stays open does not delay a suspend. A work and an open view do.
    fn delays(&self) -> bool {
        self.works > 0 || (self.guards > 0 && !self.suspends)
    }
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

/// While one lives, no other process of the user can read the memory of vernicia, and vernicia gets the signals of the
/// desktop.
pub struct Guard {
    work: bool,
}

impl Guard {
    /// `work`: a suspend waits for the end of this one.
    pub fn new(work: bool) -> Self {
        STATE.with_borrow_mut(|s| {
            s.guards += 1;
            s.works += usize::from(work);
        });
        settle();
        Self { work }
    }

    /// The view did not end: the process stays protected until its end, but a suspend does not wait for it.
    pub fn keep(self) {
        STATE.with_borrow_mut(|s| s.inhibitor = None);
        std::mem::forget(self);
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        STATE.with_borrow_mut(|s| {
            s.guards -= 1;
            s.works -= usize::from(self.work);
        });
        settle();
    }
}

/// Makes the desktop portal know the program. At the first call of a program, the portal reads `/proc/<pid>/root`, and this
/// fails while a [`Guard`] lives. The portal remembers the program for its next calls, so the file dialog for the recovery
/// key opens. Nothing waits for the end of this call.
pub fn start() {
    glib::spawn_future_local(portal_takes_calls());
}

/// Reads the color scheme from the portal. False when the portal refuses each call of this process. GTK then opens no file
/// dialog and gives no answer. Without a portal, it is true: GTK shows its own file dialog.
pub async fn portal_takes_calls() -> bool {
    // The same switch as in libadwaita. With it, the tests start no portal on their bus.
    if std::env::var_os("ADW_DISABLE_PORTAL").is_some_and(|v| !v.is_empty()) {
        return true;
    }
    let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await else {
        return true;
    };
    let args = ("org.freedesktop.appearance", "color-scheme").to_variant();
    let r = bus
        .call_future(
            Some("org.freedesktop.portal.Desktop"),
            "/org/freedesktop/portal/desktop",
            "org.freedesktop.portal.Settings",
            "Read",
            Some(&args),
            None,
            gio::DBusCallFlags::NONE,
            CALL_LIMIT,
        )
        .await;
    !r.is_err_and(|e| e.matches(gio::DBusError::AccessDenied))
}

/// What the user must know when the locked view does not close at each signal in time.
pub fn fails() -> Option<&'static str> {
    STATE.with_borrow(|s| s.fails)
}

/// Waits until vernicia has the signals and the inhibitor, or until this failed, or until the limit of one call.
pub async fn ready() {
    let end = Instant::now() + Duration::from_millis(CALL_LIMIT as u64);
    // ponytail: a poll. It ends at once when the answer is there.
    while STATE.with_borrow(|s| s.asks) {
        if Instant::now() > end {
            // The warning shows until the answer comes.
            STATE.with_borrow_mut(|s| s.fails = Some(NO_SIGNALS));
            return;
        }
        glib::timeout_future(Duration::from_millis(20)).await;
    }
}

/// Makes the process and the inhibitor fit the state.
fn settle() {
    let (free, asks) = STATE.with_borrow_mut(|s| {
        if !s.delays() {
            s.inhibitor = None;
        }
        let asks = s.guards > 0 && !s.suspends && s.inhibitor.is_none() && !s.asks;
        s.asks |= asks;
        (s.guards == 0, asks)
    });
    if let Err(e) = set_dumpable(free) {
        log(Level::Error, "desktop", &format!("PR_SET_DUMPABLE: {e}"));
    }
    if asks {
        glib::spawn_future_local(ask());
    }
}

/// Subscribes to the signals that vernicia does not get yet, and takes the inhibitor.
async fn ask() {
    if STATE.with_borrow(|s| s.savers.is_empty())
        && let Ok(bus) = gio::bus_get_future(gio::BusType::Session).await
    {
        let subscribe = |name| {
            on(&bus, None, name, "ActiveChanged", None, None, |v| {
                first_true(v).then_some(Signal::Lock)
            })
        };
        let all = SAVERS.map(subscribe).into();
        STATE.with_borrow_mut(|s| s.savers = all);
    }
    let r = login().await;
    if let Err(e) = &r {
        log(Level::Warn, "desktop", &format!("the login service: {e}"));
    }
    STATE.with_borrow_mut(|s| {
        s.asks = false;
        s.fails = match &r {
            Ok(_) => None,
            Err(_) if s.login.is_empty() => Some(NO_SIGNALS),
            Err(_) => Some(NO_DELAY),
        };
        s.inhibitor = r.ok().filter(|_| s.delays());
    });
    vault::signals_changed();
}

fn first_true(v: &glib::Variant) -> bool {
    v.n_children() > 0 && v.child_value(0).get() == Some(true)
}

/// Calls `signal` when `which` finds one in the values of the D-Bus signal.
fn on(
    bus: &gio::DBusConnection,
    sender: Option<&str>,
    interface: &str,
    member: &str,
    path: Option<&str>,
    arg0: Option<&str>,
    which: impl Fn(&glib::Variant) -> Option<Signal> + 'static,
) -> gio::SignalSubscription {
    let flags = gio::DBusSignalFlags::NONE;
    bus.subscribe_to_signal(
        sender,
        Some(interface),
        Some(member),
        path,
        arg0,
        flags,
        move |r| {
            if let Some(s) = which(r.parameters) {
                vault::signal(s);
                settle();
            }
        },
    )
}

/// The subscriptions at the login service, and a new inhibitor.
async fn login() -> Result<OwnedFd, glib::Error> {
    let bus = gio::bus_get_future(gio::BusType::System).await?;
    if STATE.with_borrow(|s| s.login.is_empty()) {
        // GLib ends the program at the end of a shared bus. The end of the system bus must not do that.
        bus.set_exit_on_close(false);
        let id = "auto".to_variant();
        let args = glib::Variant::tuple_from_iter([id]);
        let (reply, _) = call(&bus, "GetSession", &args).await?;
        let path = reply.child_value(0);
        let path = path.str().unwrap_or_default();
        let from = Some(LOGIN);
        let sleep = |v: &glib::Variant| {
            let starts = first_true(v);
            STATE.with_borrow_mut(|s| s.suspends = starts);
            if !starts {
                settle();
            }
            starts.then_some(Signal::Suspend)
        };
        let hint = |v: &glib::Variant| {
            let values = glib::VariantDict::new(Some(&v.child_value(1)));
            let locked = values.lookup::<bool>("LockedHint").ok().flatten();
            (locked == Some(true)).then_some(Signal::Lock)
        };
        let properties = "org.freedesktop.DBus.Properties";
        let all = vec![
            on(
                &bus,
                from,
                MANAGER,
                "PrepareForSleep",
                Some(LOGIN_PATH),
                None,
                sleep,
            ),
            on(&bus, from, SESSION, "Lock", Some(path), None, |_| {
                Some(Signal::Lock)
            }),
            on(
                &bus,
                from,
                properties,
                "PropertiesChanged",
                Some(path),
                Some(SESSION),
                hint,
            ),
        ];
        STATE.with_borrow_mut(|s| s.login = all);
        bus.connect_closed(|_, _, _| {
            STATE.with_borrow_mut(|s| {
                s.login.clear();
                s.inhibitor = None;
                s.fails = Some(NO_SIGNALS);
            });
            vault::signals_changed();
        });
    }
    let why = "Closing the locked pictures";
    let args = ("sleep", "vernicia", why, "delay").to_variant();
    let (_, fds) = call(&bus, "Inhibit", &args).await?;
    let fd = fds.and_then(|l| l.get(0).ok());
    fd.ok_or_else(|| glib::Error::new(gio::IOErrorEnum::InvalidData, "no inhibitor"))
}

/// Calls `method` of the login service. Gives the values and the descriptors of the reply.
async fn call(
    bus: &gio::DBusConnection,
    method: &str,
    args: &glib::Variant,
) -> Result<(glib::Variant, Option<gio::UnixFDList>), glib::Error> {
    let m = gio::DBusMessage::new_method_call(Some(LOGIN), LOGIN_PATH, Some(MANAGER), method);
    m.set_body(args);
    let flags = gio::DBusSendMessageFlags::NONE;
    let r = bus
        .send_message_with_reply_future(&m, flags, CALL_LIMIT)
        .await?;
    // `DBusMessage::to_gerror` of gio 0.22 panics at each error reply.
    if r.message_type() == gio::DBusMessageType::Error {
        let name = r.error_name().unwrap_or_default();
        return Err(glib::Error::new(gio::IOErrorEnum::DbusError, &name));
    }
    let none = || glib::Variant::tuple_from_iter(std::iter::empty::<glib::Variant>());
    Ok((r.body().unwrap_or_else(none), r.unix_fd_list()))
}
