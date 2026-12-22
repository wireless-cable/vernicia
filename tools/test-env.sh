# The common setup of tools/test-it.sh and tools/test-ui.sh. Source it from the root of the repository after
# `set -eu`. It makes the private folder "$tmp" and gives:
#
# - need TOOL...: stops the script with a clear message when a tool is missing.
# - run_clean COMMAND...: runs COMMAND with `env -i` and only the variables of the allow-list below, in a new
#   anonymous session keyring (keyctl session -). COMMAND can start with more NAME=VALUE words.
# - HIDE: a shell command for the start of the run, as root of a new user namespace that owns new mount, PID and
#   IPC namespaces (unshare -r -m -p -f -i). It hides the desktop and the data of users, and makes the host read-only.
#   Only the target folder of the run stays writable: sandbox/ in CARGO_TARGET_DIR of the caller, else target/sandbox.
#   "$tmp" is in it. The run sets CARGO_TARGET_DIR to it. ARCHITECTURE.md, section 6, *Test environment*, lists what the
#   run can see.
# - SEAL: a shell command for the time between the build and the tests, as root of the same namespace. After it, a test
#   cannot change the build output that a later run executes. Only "$tmp" and tmp/ of the target folder of the run
#   (CARGO_TARGET_TMPDIR) are writable on the disk. An overlay with a tmpfs is on its debug/: cargo opens its lock files
#   there for a write, and some unit tests write next to their program. The run discards these writes at its end.
# - "$tmp/guard.sh" rw|scratch COMMAND...: a sh script. It runs COMMAND only when HIDE (rw, for the build) or HIDE and
#   SEAL (scratch, for the tests) work. Start the build and the tests with it, in a nested user namespace as the user
#   (unshare -U --map-user --map-group). The tests are then not root of the namespace that owns the mounts, and they
#   cannot remove a mount.
# - check_left NAME: stops each process of the run that is still alive, and then fails.
#
# A kept folder must not have a newline in its name.

need() {
    for tool in "$@"; do
        if ! command -v "$tool" >/dev/null 2>&1; then
            echo "$0: the tool $tool is missing. Install it and run the script again." >&2
            exit 2
        fi
    done
}

# The target folder of the run. It is the only folder that the run can write.
mkdir -p "${CARGO_TARGET_DIR:-$PWD/target}/sandbox"
target=$(realpath "${CARGO_TARGET_DIR:-$PWD/target}")
CARGO_TARGET_DIR=$target/sandbox
need flock
# One run at a time in this folder. The lock is on the folder, and the run does not get the descriptor (run_clean).
exec 9<"$CARGO_TARGET_DIR"
flock -n 9 || {
    echo "$0: the lock on $CARGO_TARGET_DIR is not free, or flock fails. Trying again, and waiting for another run." >&2
    flock 9 || { echo "$0: cannot lock $CARGO_TARGET_DIR." >&2; exit 2; }
}
# The private folder is in the target folder of the run, not in /tmp, because the run puts an empty tmpfs on /tmp.
tmp=$(mktemp -d "$CARGO_TARGET_DIR/vernicia-test.XXXXXX")
# The cgroup of the run: a child of the cgroup of this script, when that cgroup is writable (systemd delegates
# the cgroups of the user session to the user).
cgroup=
own=/sys/fs/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)
if [ -w "$own" ] && [ -w "$own/cgroup.procs" ]; then
    cgroup=$own/${tmp##*/}
    mkdir "$cgroup"
else
    echo "$0: the cgroup $own is not writable. The run stays in it." >&2
fi
# Stops each process that is still in the cgroup of the run, and removes the cgroup.
cgroup_end() {
    [ -n "$cgroup" ] && [ -d "$cgroup" ] || return 0
    echo 1 >"$cgroup/cgroup.kill"
    i=0
    while grep -q '^populated 1' "$cgroup/cgroup.events" && [ "$i" -lt 100 ]; do
        sleep 0.05
        i=$((i + 1))
    done
    # A test can make child cgroups. rmdir removes the deepest first.
    find "$cgroup" -depth -type d -exec rmdir {} +
}
# The private folder goes also when the cgroup stays. A cgroup that stays fails the script.
trap 'e=$?; cgroup_end || { echo "$0: the cgroup $cgroup of the run stays." >&2; e=1; }; rm -rf "$tmp"; exit "$e"' EXIT
trap 'exit 130' INT TERM
home=$tmp/home
mkdir -p -m 0700 "$home" "$tmp/run" "$tmp/gnupg" "$tmp/tmp" "$tmp/hide"

# cargo finds its home and the toolchain through HOME. Keep them before HOME changes.
# The real paths: a link in a hidden folder does not exist in the run.
CARGO_HOME=$(realpath -m "${CARGO_HOME:-$HOME/.cargo}")
RUSTUP_HOME=$(realpath -m "${RUSTUP_HOME:-$HOME/.rustup}")

run_clean() {
    set -- \
        VERNICIA_TEST_RUN="$tmp" \
        HOME="$home" TMPDIR="$tmp/tmp" GNUPGHOME="$tmp/gnupg" \
        XDG_CONFIG_HOME="$home/.config" XDG_DATA_HOME="$home/.local/share" \
        XDG_CACHE_HOME="$home/.cache" XDG_STATE_HOME="$home/.local/state" XDG_RUNTIME_DIR="$tmp/run" \
        DBUS_SYSTEM_BUS_ADDRESS="unix:path=$tmp/no-system-bus" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=$tmp/no-session-bus" \
        PULSE_SERVER="unix:$tmp/no-pulse" PIPEWIRE_REMOTE="$tmp/no-pipewire" \
        SSH_ASKPASS_REQUIRE=never GIT_TERMINAL_PROMPT=0 \
        "$@"
    # The allow-list: these variables pass when they are set.
    for name in PATH LANG LC_ALL TERM CARGO_HOME RUSTUP_HOME CARGO_TARGET_DIR RUSTFLAGS; do
        if eval "[ -n \"\${$name+set}\" ]"; then
            eval "set -- \"$name=\${$name}\" \"\$@\""
        fi
    done
    # A descriptor of a folder would lead past the hiding. sh can close only the descriptors with one digit. The guard
    # refuses the others.
    $keys env -i "$@" 3<&- 4<&- 5<&- 6<&- 7<&- 8<&- 9<&-
}
# A new anonymous session keyring: the run cannot read the keys of the session of the caller.
if command -v keyctl >/dev/null 2>&1; then
    keys='keyctl session -'
else
    keys=
    echo "$0: keyctl is missing. The run keeps the session keyring of the caller." >&2
fi

# Quotes $1 for sh.
quote() { printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"; }

# The data of hide.sh and guard.sh, one path for each line, in "$tmp/hide":
# hidden.all: the candidates for hidden. hidden: the folders to hide. keep: the kept folders in them. shown: each path
# that the run can see in a hidden folder: the kept folders and the folders above them. rw: the writable folders. ro:
# the folders that must be read-only. scratch: the writable folders after SEAL. cgroup: the line that /proc/self/cgroup
# must have.
d=$tmp/hide
: >"$d/hidden"
: >"$d/hidden.all"
: >"$d/keep"
: >"$d/shown"
: >"$d/rw"
: >"$d/ro"
# Adds the real path of $2 to the list $1, without doubles. A path that does not exist is skipped with a message.
add() {
    p=$(realpath -q -e "$2") || { echo "$0: $2 does not exist. The run does not keep it." >&2; return 0; }
    grep -qxF -- "$p" "$d/$1" || printf '%s\n' "$p" >>"$d/$1"
}
add rw "$CARGO_TARGET_DIR"
printf '%s\n' "$CARGO_TARGET_DIR/tmp" "$tmp" "$CARGO_TARGET_DIR/debug" >"$d/scratch"
add ro "$PWD"
# The build output of the commands outside the run.
add ro "$target"
[ ! -e "$target/debug" ] || add ro "$target/debug"
add ro "$CARGO_HOME"
add ro "$RUSTUP_HOME"
passwd_home=$(getent passwd "$(id -u)" | cut -d: -f6)
if [ -z "$passwd_home" ]; then
    echo "$0: the passwd database gives no home folder for the user $(id -u). The run cannot hide it." >&2
    exit 2
fi
# Prints the kept folder that $1 is in.
kept_in() {
    while IFS= read -r k; do
        case $1 in "$k" | "$k"/*) printf '%s\n' "$k"; return ;; esac
    done <"$d/ro"
}
for h in "$HOME" "$passwd_home"; do
    [ -n "$h" ] || continue
    p=$(realpath -q -e "$h") || { echo "$0: the home folder $h does not exist. Nothing to hide." >&2; continue; }
    # A container can give / or the worktree as the home folder.
    [ "$p" != / ] || { echo "$0: the home folder is /. Nothing to hide." >&2; continue; }
    kept=$(kept_in "$p")
    if [ -n "$kept" ]; then
        echo "$0: the home folder $p is in the kept folder $kept. The run does not hide it." >&2
        continue
    fi
    printf '%s\n' "$p" >>"$d/hidden.all"
done
# The lists have one path for each line, so a path with a newline (\012 in the mount table) cannot be in them.
awk '$5 ~ /\\012/ { exit 1 }' /proc/self/mountinfo || {
    echo "$0: a mount point has a newline in its name. The run cannot hide it. Unmount it and run the script again." >&2
    exit 2
}
# The folders for data of users, and each mount of the host that is not a part of the system. The mount table writes a
# space as \040. A mount that the user cannot reach is also out of reach for the run.
{
    printf '%s\n' /home /media /mnt /srv /var/tmp
    awk '{ print $5 }' /proc/self/mountinfo | sed 's/\\\([0-7][0-7][0-7]\)/\\0\1/g'
} | while IFS= read -r m; do
    p=$(realpath -q -e "$(printf '%b' "$m")") && [ -d "$p" ] && [ -z "$(kept_in "$p")" ] || continue
    case $p in
        / | /var | /usr | /usr/* | /etc | /etc/* | /opt | /opt/* | /nix | /nix/* | /gnu | /gnu/*) ;;
        /bin | /sbin | /lib | /lib/* | /lib64 | /lib64/*) ;;
        # These get their own mounts in hide.sh.
        /dev | /dev/* | /proc | /proc/* | /sys | /sys/* | /run | /run/* | /tmp | /tmp/*) ;;
        *) printf '%s\n' "$p" >>"$d/hidden.all" ;;
    esac
done
# A folder in another hidden folder is hidden with it.
while IFS= read -r h; do
    inside=
    while IFS= read -r o; do
        case $h in "$o"/*) inside=1 ;; esac
    done <"$d/hidden.all"
    [ -n "$inside" ] || grep -qxF -- "$h" "$d/hidden" || printf '%s\n' "$h" >>"$d/hidden"
done <"$d/hidden.all"
for list in ro rw; do
    while IFS= read -r p; do
        while IFS= read -r h; do
            case $p in "$h"/*)
                grep -qxF -- "$p" "$d/keep" || printf '%s\n' "$p" >>"$d/keep"
                while [ "$p" != "$h" ]; do
                    printf '%s\n' "$p" >>"$d/shown"
                    p=$(dirname "$p")
                done
                break
                ;;
            esac
        done <"$d/hidden"
    done <"$d/$list"
done
if [ -n "$cgroup" ]; then
    printf '0::%s\n' "${cgroup#/sys/fs/cgroup}" >"$d/cgroup"
else
    : >"$d/cgroup"
fi
readlink /proc/self/ns/pid >"$d/pidns"

cat >"$tmp/hide.sh" <<'EOF'
set -eu
d=$(dirname "$0")/hide
# The lists go into variables: the tmpfs on a hidden folder can hide "$d".
keep=$(cat "$d/keep")
hidden=$(cat "$d/hidden")
rw=$(cat "$d/rw")
# The cgroup first: /sys/fs/cgroup is not visible after the tmpfs. The parent is PID 1 of the run, and each
# process of the run starts from it. The kernel reads the PIDs in the PID namespace of the run.
if [ -s "$d/cgroup" ]; then
    procs=/sys/fs/cgroup$(sed 's/^0:://' "$d/cgroup")/cgroup.procs
    echo "$PPID" >"$procs"
    echo $$ >"$procs"
fi
mount -o remount,bind,ro=recursive /
# An older libmount (without the new mount API) makes only / read-only. Each mount that is still writable gets its
# own remount. The guard finds each mount that stays writable.
awk '{ split($6, o, ","); if (o[1] == "rw") print $5 }' /proc/self/mountinfo | while IFS= read -r m; do
    m=$(printf '%b' "$(printf '%s' "$m" | sed 's/\\\([0-7][0-7][0-7]\)/\\0\1/g')")
    mount -o remount,bind,ro "$m" || echo "hide.sh: $m stays writable" >&2
done
mount -t tmpfs -o mode=1777 tmpfs /tmp
mount -t tmpfs -o mode=0755 tmpfs /run
mount -t proc proc /proc
# The limit is for this user namespace and each namespace under it. A test in a nested user namespace cannot raise it.
echo 0 >/proc/sys/user/max_cgroup_namespaces
mount -t tmpfs -o ro,mode=0755 tmpfs /sys/fs/cgroup
mkdir /tmp/dev
mount -t tmpfs -o mode=0755 tmpfs /tmp/dev
for dev in null zero full random urandom tty; do
    touch "/tmp/dev/$dev"
    mount --bind "/dev/$dev" "/tmp/dev/$dev"
done
ln -s /proc/self/fd /tmp/dev/fd
ln -s /proc/self/fd/0 /tmp/dev/stdin
ln -s /proc/self/fd/1 /tmp/dev/stdout
ln -s /proc/self/fd/2 /tmp/dev/stderr
mount --move /tmp/dev /dev
mount -o remount,bind,ro /dev
rmdir /tmp/dev
# Each kept folder goes to /tmp/keep/N, the tmpfs goes on each hidden folder, and then the kept folder moves back.
mkdir /tmp/keep
n=0
while IFS= read -r p; do
    [ -n "$p" ] || continue
    n=$((n + 1))
    mkdir "/tmp/keep/$n"
    mount --rbind "$p" "/tmp/keep/$n"
done <<END
$keep
END
while IFS= read -r h; do
    [ -n "$h" ] || continue
    mount -t tmpfs -o mode=0755 tmpfs "$h"
done <<END
$hidden
END
n=0
while IFS= read -r p; do
    [ -n "$p" ] || continue
    n=$((n + 1))
    mkdir -p "$p"
    mount --move "/tmp/keep/$n" "$p"
    rmdir "/tmp/keep/$n"
done <<END
$keep
END
rmdir /tmp/keep
while IFS= read -r h; do
    [ -n "$h" ] || continue
    # With the source, mount does not look for "$h" in /etc/fstab.
    mount -o remount,bind,ro tmpfs "$h"
done <<END
$hidden
END
while IFS= read -r p; do
    [ -n "$p" ] || continue
    mount --bind "$p" "$p"
    mount -o remount,bind,rw "$p"
done <<END
$rw
END
EOF
# shellcheck disable=SC2034
HIDE="sh $(quote "$tmp/hide.sh")"
# The bind mounts come first: they keep the scratch folders writable. The lower folder is `.`, because a path can have a
# character that is special in the mount options.
t=$(quote "$CARGO_TARGET_DIR")
mkdir -p "$CARGO_TARGET_DIR/tmp"
# shellcheck disable=SC2034
SEAL="mount --bind $t/tmp $t/tmp && mount --bind $(quote "$tmp") $(quote "$tmp") &&
    mount -o remount,bind,ro none $t && mkdir /run/upper /run/work &&
    (cd $t/debug && mount -t overlay -o userxattr,lowerdir=.,upperdir=/run/upper,workdir=/run/work overlay $t/debug)"

# The check of HIDE. It reads only metadata: the mount table, names in the private tmpfs mounts and file modes.
cat >"$tmp/guard.sh" <<'EOF'
d=$(dirname "$0")/hide
rw=$d/$1
bad=
# The current folder of the caller is still in the mount that is now hidden: `..` would lead into it.
cd "$PWD" || exit 1
fail() { echo "test-env: the run is not hidden: $1" >&2; bad=1; }
# ls runs in a subshell: a command substitution or a redirection here would be one more descriptor of this shell. The
# shell keeps this script open.
(ls /proc/$$/fd >"$d/fds") || fail "the descriptors of the run are not readable"
for n in $(cat "$d/fds"); do
    case $n in
        0 | 1 | 2) [ ! -d "/proc/$$/fd/$n" ] || fail "the descriptor $n is a folder" ;;
        *) [ "/proc/$$/fd/$n" -ef "$0" ] ||
            fail "the caller passes the descriptor $n. Close it and run the script again" ;;
    esac
done
for n in ro hidden cgroup pidns; do
    [ -r "$d/$n" ] || fail "the list $n is missing"
done
# Escapes a path as /proc/self/mountinfo does.
esc() { sed 's/\\/\\134/g; s/ /\\040/g; s/	/\\011/g'; }
{ printf '/tmp\n/run\n/proc\n'; esc <"$rw"; } >"$rw.esc"
n=$(awk '{ split($6, o, ","); if (o[1] == "rw") print $5 }' /proc/self/mountinfo | grep -c -v -x -F -f "$rw.esc")
[ "$n" -eq 0 ] || fail "$n mounts are writable"
[ "$1" = rw ] || [ "$(stat -f -c %T "$CARGO_TARGET_DIR/debug")" = overlayfs ] ||
    fail "a test can change the build output in $CARGO_TARGET_DIR/debug"
shift
while IFS= read -r p; do
    test -w "$p" && fail "$p is writable"
done <"$d/ro"
while IFS= read -r h; do
    test -w "$h" && fail "the hidden folder $h is writable"
    # -xdev: find prints a kept folder and does not go into it, because the kept folder is another mount. The first line
    # is "$h" itself. When it is missing, find or grep failed.
    n=$(find "$h" -xdev 2>/dev/null | grep -v -x -F -f "$d/shown" | head -n 2)
    [ "$n" = "$h" ] || fail "the hidden folder $h shows more than the kept folders, or the check failed: $n"
done <"$d/hidden"
[ "$(ls -A ..)" = "$(ls -A "$PWD/..")" ] || fail "the current folder leads into a hidden folder"
n=$(ls -A /dev | grep -c -v -x -E 'null|zero|full|random|urandom|tty|fd|stdin|stdout|stderr')
[ "$n" -eq 0 ] || fail "/dev shows $n more entries"
n=$(find /sys/fs/cgroup -name cgroup.kill -writable 2>/dev/null | wc -l)
[ "$n" -eq 0 ] || fail "$n cgroup.kill files are writable"
[ ! -s "$d/cgroup" ] || [ "$(cat /proc/self/cgroup)" = "$(cat "$d/cgroup")" ] ||
    fail "the run is not in its own cgroup"
unshare -U -r -C true 2>/dev/null &&
    fail "a test can make a cgroup namespace, mount the cgroup tree and stop the cgroup of the caller"
[ "$(wc -l </proc/sysvipc/shm)" -le 1 ] || fail "the run sees SysV shared memory"
# A process can signal only the processes of its own PID namespace and of the namespaces under it. A PID number
# test (kill -0) is not usable: the number of the runner can also be a process in the run, for example PID 1.
[ "$(readlink /proc/self/ns/pid)" = "$(cat "$d/pidns")" ] &&
    fail "the run has the PID namespace of the test runner, so it can signal processes outside the run"
# TIOCSTI puts characters into the input of a terminal. A kernel without the setting always allows it.
if sh -c ': </dev/tty' 2>/dev/null; then
    tiocsti=$(cat /proc/sys/dev/tty/legacy_tiocsti 2>/dev/null) || tiocsti=1
    [ "$tiocsti" != 1 ] || fail "the run has the controlling terminal of the caller and the kernel allows TIOCSTI\
 (dev.tty.legacy_tiocsti is 1): a test can type a command into the shell of the caller. Run the script without a\
 terminal, or set dev.tty.legacy_tiocsti to 0"
fi
[ -z "$bad" ] || exit 1
exec "$@"
EOF

# Each process of the run has VERNICIA_TEST_RUN in its environment, also a service that a bus starts.
check_left() {
    left=$(grep -l -a -z -x -F "VERNICIA_TEST_RUN=$tmp" /proc/[0-9]*/environ 2>/dev/null | cut -d/ -f3) || true
    if [ -n "$left" ]; then
        echo "$1: these processes of the run are still alive. The script stops them:" >&2
        # shellcheck disable=SC2086
        ps -o pid=,args= -p "$(echo $left | tr ' ' ,)" >&2 || true
        # shellcheck disable=SC2086
        kill -9 $left 2>/dev/null || true
        exit 1
    fi
    if [ -n "$cgroup" ] && grep -q '^populated 1' "$cgroup/cgroup.events"; then
        echo "$1: processes of the run are still alive in $cgroup. The script stops them." >&2
        exit 1
    fi
}
