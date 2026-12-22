#!/bin/sh
# The UI tier: the AT-SPI tests of the crate vernicia on a private session bus and a virtual X server. It needs no
# root. Extra arguments go to `cargo test`. The run first builds vernicia-helper: the app starts it from the folder of
# its own program.
#
# - tools/test-env.sh hides the desktop and the data of users, and cleans the environment. The run builds in
#   target/sandbox first. Then it starts the tests, which cannot change the build output.
# - When the run ends, the kernel stops each process of its PID namespace, also the services that the bus started. No
#   network interface is up, so the run reaches no host and no abstract socket of the desktop.
# - The tests, Xvfb and the bus run as the user in a nested user namespace. They are not root of the namespace that
#   owns the mounts, so they cannot remove a mount.
# - Xvfb writes its lock file in the private /tmp and no socket (-nolisten unix). Its abstract socket is in the
#   private network namespace.
set -eu
self=$(realpath "$0")
cd "$(dirname "$self")/.." || exit 2
. tools/test-env.sh
need unshare mount xvfb-run Xvfb xauth dbus-run-session cargo

# GDK_DEBUG, ADW_DISABLE_PORTAL and GIO_USE_VFS keep xdg-desktop-portal, the document and permission portals,
# gnome-keyring-daemon and gvfsd off the private bus. GTK reads GDK_DEBUG, libadwaita ADW_DISABLE_PORTAL and GIO
# GIO_USE_VFS.
# xvfb-run waits for a signal from Xvfb, and PID 1 of a namespace gets no signal from its children. So a shell is
# PID 1, and xvfb-run is its child.
# xvfb-run comes before dbus-run-session, so that the bus and each service that it starts have DISPLAY. The AT-SPI
# registry needs DISPLAY to send key events.
status=0
user="unshare -U --map-user=$(id -u) --map-group=$(id -g) sh $(quote "$tmp/guard.sh")"
test='cargo test -p vernicia --features uitest --offline'
run_clean GDK_BACKEND=x11 GSK_RENDERER=cairo GDK_DEBUG=no-portals ADW_DISABLE_PORTAL=1 GIO_USE_VFS=local \
    unshare -r -m -n -p -f -i --kill-child sh -c "$HIDE &&
    $user rw cargo build -p vernicia-helper --bin vernicia-helper --offline &&
    $user rw $test --no-run "'"$@"'" && $SEAL &&
    $user scratch xvfb-run -a -s '-screen 0 1280x1024x24 -nolisten unix' dbus-run-session -- $test "'"$@"; exit $?' \
    sh "$@" || status=$?
check_left test-ui
exit "$status"
