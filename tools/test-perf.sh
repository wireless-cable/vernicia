#!/bin/sh
# tools/test-perf.sh <reference library> [seconds]: measures the release build of vernicia on the library of mkreflib
# (DEVELOPING.md, section *Reference library*). It is not a part of the gate. It prints one table and exits 1 when a
# limit fails.
#
# - Scroll, with the GL and the Vulkan renderer: 15 s of rest, then 5,000 px/s for [seconds] (default 60), then
#   20,000 px/s to the end of the library. VERNICIA_PERF_FAST=SECONDS stops the fast part after that time: then the
#   run does not cover the full library, and the table says so.
# - Start: five starts with a warm cache. Then five starts after the script asked the kernel to drop the cached pages of
#   the databases, the programs and their libraries. A page that another program maps stays, so this is not a full cold
#   start: a time above the limit fails, and a time below it proves nothing.
#
# vernicia runs on a private headless mutter (2560x1440, 60 Hz) with the real GPU, with a private session bus, in its
# own user, mount, PID, IPC and network namespaces. /tmp, /run and /dev/shm are empty: no socket of the desktop is
# reachable. The host is read-only. Only the folder of the run and the cache, the state and the database of the
# reference library are writable.
#
# The raw files stay in $VERNICIA_PERF_OUT, when it is set.
set -eu
if [ "${1-}" = --inner ]; then
    # In the namespaces: start mutter, wait for its socket, run one command, stop mutter.
    shift
    { env | sort; ls -lA /run /tmp "$XDG_RUNTIME_DIR"; cat /proc/net/unix; } >"$PERF_RUN/env.txt"
    mutter --headless --wayland --no-x11 --wayland-display=perf --virtual-monitor 2560x1440@60 \
        >"$PERF_RUN/mutter.log" 2>&1 &
    mutter=$!
    i=0
    while [ ! -S "$XDG_RUNTIME_DIR/perf" ]; do
        i=$((i + 1))
        if [ "$i" -gt 200 ] || ! kill -0 "$mutter"; then
            echo "test-perf: mutter gave no socket" >&2
            exit 3
        fi
        sleep 0.05
    done
    status=0
    WAYLAND_DISPLAY=perf GDK_BACKEND=wayland "$@" || status=$?
    kill "$mutter"
    exit "$status"
fi

self=$(realpath "$0")
lib=$(realpath -e "${1:?usage: tools/test-perf.sh <reference library> [seconds]}")
seconds=${2:-60}
fast=${VERNICIA_PERF_FAST:-0}
cd "$(dirname "$self")/.."
for tool in timeout unshare mount mutter dbus-run-session cargo fincore ldd awk; do
    command -v "$tool" >/dev/null || { echo "test-perf: the tool $tool is missing" >&2; exit 2; }
done
for d in library/.vernicia cache/vernicia state; do
    [ -d "$lib/$d" ] || { echo "test-perf: $lib is not a library of mkreflib: no $d" >&2; exit 2; }
done
cargo build --release --offline -p vernicia-helper -p vernicia --features vernicia/perf
target=$(realpath "${CARGO_TARGET_DIR:-target}")
bin=$target/release/vernicia

run=$(mktemp -d "$target/test-perf.XXXXXX")
trap 'rm -rf "$run"' EXIT
trap 'exit 130' INT TERM
home=$run/home
mkdir -p "$home" "$run/config/vernicia"
printf 'library_folder = "%s"\n' "$lib/library" >"$run/config/vernicia/settings.toml"

# Runs vernicia one time: app <gl|vulkan> <output file> <scroll script>.
# shellcheck disable=SC2016
app() {
    case $1 in gl) renderer=ngl ;; *) renderer=$1 ;; esac
    env -i PATH=/usr/bin:/bin LANG=C.UTF-8 PERF_RUN="$run" PERF_LIB="$lib" PERF_SELF="$self" \
        HOME="$home" TMPDIR=/tmp XDG_RUNTIME_DIR=/run/rt XDG_CONFIG_HOME="$run/config" \
        XDG_DATA_HOME="$home/data" XDG_CACHE_HOME="$lib/cache" XDG_STATE_HOME="$lib/state" \
        XDG_DATA_DIRS=/usr/share GSETTINGS_BACKEND=memory GNUPGHOME="$home/gnupg" \
        DBUS_SYSTEM_BUS_ADDRESS="unix:path=$run/no-system-bus" DBUS_SESSION_BUS_ADDRESS="unix:path=$run/no-bus" \
        PULSE_SERVER="unix:$run/no-pulse" PIPEWIRE_REMOTE="$run/no-pipewire" \
        SSH_ASKPASS_REQUIRE=never GIT_TERMINAL_PROMPT=0 \
        GDK_DEBUG=no-portals ADW_DISABLE_PORTAL=1 GIO_USE_VFS=local GSK_RENDERER="$renderer" \
        VERNICIA_PERF="$2" VERNICIA_PERF_SCROLL="$3" \
        timeout 1800 unshare -r -m -n -p -i -f --kill-child sh -euc '
            mount -o remount,bind,ro=recursive /
            for d in "$PERF_RUN" "$PERF_LIB/cache" "$PERF_LIB/state" "$PERF_LIB/library/.vernicia"; do
                mount --bind "$d" "$d"
                mount -o remount,bind,rw "$d"
            done
            for d in /tmp /run /dev/shm; do mount -t tmpfs -o mode=1777 tmpfs "$d"; done
            mkdir -m 0700 /run/rt
            mount -t proc proc /proc
            exec unshare -U --map-user="$0" --map-group="$1" \
                dbus-run-session -- sh "$PERF_SELF" --inner "$2"' \
        "$(id -u)" "$(id -g)" "$bin" >"$run/app.log" 2>&1 || {
        echo "test-perf: the run failed:" >&2
        tail -n 20 "$run/app.log" "$run/mutter.log" >&2
        exit 2
    }
    grep -qx "renderer Gsk$(echo "$1" | sed 's/vulkan/Vulkan/; s/gl/GL/')Renderer" "$2" || {
        echo "test-perf: not the renderer $1: $(head -n 1 "$2")" >&2
        exit 2
    }
    [ -z "${VERNICIA_PERF_OUT-}" ] || { mkdir -p "$VERNICIA_PERF_OUT" && cp "$run"/*.txt "$run"/*.log "$VERNICIA_PERF_OUT"; }
}
load() { cut -d ' ' -f 1 /proc/loadavg; }
# row <requirement> <what> <limit> <measured> <1 when it passes, 0 when it fails, - when no limit applies> <load>
row() {
    case $5 in 1) r=pass ;; 0) r=FAIL; touch "$run/failed" ;; *) r=- ;; esac
    printf '| %s | %s | %s | %s | %s | %s |\n' "$1" "$2" "$3" "$4" "$r" "$6" >>"$run/table"
}

: >"$run/table"
workers=$(($(nproc) / 4))
[ "$workers" -ge 1 ] || workers=1
for r in gl vulkan; do
    # The limits apply with a warm shader cache: one scroll that does not count.
    app "$r" "$run/warm-$r.txt" '5000:3 20000:3'
    before=$(load)
    app "$r" "$run/scroll-$r.txt" "0:15 5000:$seconds 20000:$fast"
    at="$before to $(load)"
    awk -v r="$r" -v workers="$workers" '
        $1 == "frame" {
            p = $2 + 0
            if ($3 == 0) untimed[p]++
            else {
                # A frame time is the time between two frames on the screen, also over the change of the phase.
                if (last && $3 - last > longest[p]) longest[p] = $3 - last
                if (!(p in first)) first[p] = $3
                last = end[p] = $3; n[p]++
            }
            if ($4 > work[p]) work[p] = $4
            if ($6 > rows) rows = $6
            if ($5 > cells) cells = $5
            if ($7) { with[p]++; missing[p] += $7 }
            all[p]++
        }
        $1 == "second" {
            if ($3 > rss) rss = $3
            if ($6 + 0 > shmem) shmem = $6
            if ($7 > busy) busy = $7
            if ($2 == 0) rest = $3
            decodes = $8; ui = $9
        }
        $1 == "end" { reached = $2 >= $3 ? "the full library" : sprintf("%d %% of the library", 100 * $2 / $3) }
        function row(req, what, limit, value, ok) { printf "%s\t%s, %s\t%s\t%s\t%s\n", req, what, r, limit, value, ok }
        END {
            for (p = 1; p <= 2; p++) {
                v = p == 1 ? "5,000 px/s" : "20,000 px/s"
                # The clock gives 59.99 frames for a perfect run at 60 Hz, so one decimal counts.
                fps = end[p] > first[p] ? sprintf("%.1f", (n[p] - 1) * 1e6 / (end[p] - first[p])) : 0
                row("PERF-001", "average frames each second, " v, "60 or more", fps " (" all[p] " frames)", fps + 0 >= 60)
                row("PERF-001, VIEW-011", "longest frame, " v, "50 ms or less", \
                    sprintf("%.1f ms (UI thread %.1f ms, %d frames with no time)", longest[p] / 1000, work[p] / 1000, untimed[p]), \
                    n[p] > 1 && longest[p] <= 50000)
                row("PERF-001, VIEW-011", "placeholders, " v, p == 1 ? "0" : "1 % of the frames or less", \
                    sprintf("%d in %d of %d frames", missing[p], with[p], all[p]), all[p] > 0 && with[p] <= (p == 1 ? 0 : all[p] / 100))
            }
            row("VIEW-011", "decodes on the UI thread", "0", ui " of " decodes, decodes > 0 && ui == 0)
            row("VIEW-001", "live rows of cells", "below 200", rows " (" cells " cells, " reached ")", rows > 0 && rows < 200)
            row("PERF-006", "largest resident memory", "below 768 MiB (the preload does not exist yet)", \
                sprintf("%.0f MiB (%.0f MiB after the rest, %.0f MiB shared)", rss / 1024, rest / 1024, shmem / 1024), \
                rss > 0 && rss < 768 * 1024)
            row("PERF-006, ARC-030", "busy background workers", workers " or less", busy ? busy : "0 (no job ran)", busy ? busy <= workers : "-")
        }' "$run/scroll-$r.txt" >"$run/rows"
    while IFS='	' read -r req what limit value ok; do
        row "$req" "$what" "$limit" "$value" "$ok" "$at"
    done <"$run/rows"
done

# The files that a start reads: the databases, the programs and their libraries.
own() { ls "$lib"/library/.vernicia/vernicia.db* "$lib"/cache/vernicia/thumbs.db* "$bin" "$target/release/vernicia-helper"; }
libraries() { ldd "$bin" "$target/release/vernicia-helper" | sed -n 's/.*=> \(\/[^ ]*\).*/\1/p' | sort -u; }
# The scroll can push the pages of the start out of memory: one start that does not count.
app vulkan "$run/warm-start.txt" ''
for kind in warm dropped; do
    before=$(load)
    worst=0 times='' stayed=0
    for i in 1 2 3 4 5; do
        if [ "$kind" = dropped ]; then
            sync
            { own; libraries; } | while IFS= read -r f; do dd if="$f" iflag=nocache count=0 status=none; done
            # The kernel tells the cached size only for the files of the user, not for the system libraries.
            stayed=$(own | xargs -d '\n' fincore -b -n -r -o RES | awk '{ s += $1 } END { printf "%.0f", s / 1048576 }')
        fi
        out=$run/start-$kind-$i.txt
        app vulkan "$out" ''
        ms=$(sed -n 's/^start thumbs \([0-9]*\) .*/\1/p' "$out")
        [ -n "$ms" ] || { echo "test-perf: start $kind $i gave no time" >&2; exit 2; }
        times="$times $(awk '$1 == "start" { printf "%s%s", s, $3; s = "/"; read = $4 } END { printf " (%d MiB)", read / 1024 }' "$out")"
        [ "$ms" -le "$worst" ] || worst=$ms
    done
    value="$worst ms (window/rows/thumbnails in ms and data read from the disk:$times)"
    at="$before to $(load)"
    if [ "$kind" = warm ]; then
        row PERF-005 "warm start to the first rows with thumbnails" "2,000 ms or less" "$value" "$((worst <= 2000))" "$at"
    else
        # A full cold start is not faster, so a time above the limit fails. A time below it proves nothing.
        [ "$worst" -le 5000 ] && ok=- || ok=0
        row PERF-005 "start with dropped pages ($stayed MiB of the databases and programs stayed)" "5,000 ms or less" \
            "$value" "$ok" "$at"
    fi
done

echo "Window 2560x1440 at 60 Hz, $(nproc) logical CPUs, $(sed -n 's/^grid //p' "$run/scroll-gl.txt") (columns, width, height of the grid)"
echo
echo '| Requirement | What | Limit | Measured | Result | Load average |'
echo '|---|---|---|---|---|---|'
cat "$run/table"
[ ! -e "$run/failed" ]
