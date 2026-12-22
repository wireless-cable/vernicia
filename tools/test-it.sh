#!/bin/sh
# The IT tier: `cargo test --workspace --features it --offline` in a new user, network and mount namespace. It needs
# no root. Extra arguments go to `cargo test`.
#
# - The network namespace has only the loopback interface, so a test has no route to a real host (REQ-TST-002,
#   REQ-TST-003).
# - tools/test-env.sh hides the desktop and the data of users, and cleans the environment. The run builds in
#   target/sandbox first. Then it starts the tests, which cannot change the build output.
set -eu
self=$(realpath "$0")
cd "$(dirname "$self")/.." || exit 2
. tools/test-env.sh
need unshare ip mount cargo

status=0
# The mounts and `ip` need root of the user namespace. The tests run as the user again, in a nested user namespace:
# a root test process gets CAP_SYS_PTRACE there and reads the memory of a helper that is not dumpable.
# A shell stays PID 1 of the PID namespace, because PID 1 gets no signal that it has no handler for. `; exit $?`
# keeps it: a shell that is bash executes the last command of `sh -c` in its own process.
user="unshare -U --map-user=$(id -u) --map-group=$(id -g) sh $(quote "$tmp/guard.sh")"
test='cargo test --workspace --features it --offline'
run_clean unshare -r -n -m -p -f -i --kill-child sh -c "$HIDE && ip link set lo up &&
    $user rw $test --no-run "'"$@"'" && $SEAL && $user scratch $test "'"$@"; exit $?' sh "$@" || status=$?
check_left test-it
exit "$status"
