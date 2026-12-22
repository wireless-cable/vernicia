//! B1 for the test runs: `tools/test-it.sh` and `tools/test-ui.sh` hide the pathname sockets of the desktop. A
//! connect to the system bus fails, at its default path and at the address in DBUS_SYSTEM_BUS_ADDRESS. The test only
//! connects and sends nothing. Outside the scripts the connect to the default path gets through, and the test fails.
#![cfg(any(feature = "it", feature = "uitest"))]

use std::os::unix::net::UnixStream;

const SYSTEM_BUS: &str = "/run/dbus/system_bus_socket";

#[test]
fn no_system_bus() {
    let address = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
        .expect("DBUS_SYSTEM_BUS_ADDRESS is not set: run the test through tools/test-it.sh or tools/test-ui.sh");
    let path = address
        .strip_prefix("unix:path=")
        .unwrap_or_else(|| panic!("DBUS_SYSTEM_BUS_ADDRESS is not a unix path: {address}"));
    for path in [SYSTEM_BUS, path] {
        assert!(
            UnixStream::connect(path).is_err(),
            "the connect to {path} got through: the system bus is reachable"
        );
    }
}

/// IT-TST-014: the UI tier reaches no screen and no session bus of the desktop. The default sockets of the X server,
/// the Wayland server and the session bus are not there, and the addresses of the run are its own. Outside
/// `tools/test-ui.sh`, on a desktop, the test fails.
#[cfg(feature = "uitest")]
#[test]
fn no_desktop_screen_or_session_bus() {
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    assert_eq!(var("WAYLAND_DISPLAY"), "", "WAYLAND_DISPLAY is set");
    assert_ne!(var("DISPLAY"), "", "no private X server");
    // Xvfb makes no socket file, so each entry here is another X server.
    let x11 = std::fs::read_dir("/tmp/.X11-unix").map_or(0, Iterator::count);
    assert_eq!(x11, 0, "an X server has a socket in /tmp/.X11-unix");
    let runtime = format!("/run/user/{}", own_uid());
    for name in ["bus", "wayland-0", "wayland-1"] {
        let path = format!("{runtime}/{name}");
        assert!(UnixStream::connect(&path).is_err(), "{path} is reachable");
    }
    let bus = var("DBUS_SESSION_BUS_ADDRESS");
    assert!(bus.starts_with("unix:"), "no private session bus: {bus}");
    assert!(
        !bus.contains(&runtime),
        "the session bus of the user: {bus}"
    );
}

/// The user id of this process: the owner of its folder in procfs.
#[cfg(feature = "uitest")]
fn own_uid() -> u32 {
    std::os::unix::fs::MetadataExt::uid(&std::fs::metadata("/proc/self").unwrap())
}
