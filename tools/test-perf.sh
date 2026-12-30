#!/bin/sh
# tools/test-perf.sh <reference library> [seconds]: measures the release build of vernicia on the library of mkreflib
# (DEVELOPING.md, section *Reference library*). It is not a part of the gate. It prints one table and exits 1 when a
# limit fails.
#
# - Scroll, with the GL and the Vulkan renderer: 15 s of rest, then 5,000 px/s for [seconds] (default 60), then
#   20,000 px/s to the end of the library. VERNICIA_PERF_FAST=SECONDS stops the fast part after that time: then the
#   run does not cover the full library, and the table says so.
# - Hand, with each renderer: what a person does. Ten times 2 s at 5,000 px/s, a stop of 0.5 s, 2 s back and a stop.
#   Then the same with an empty thumbnail cache in the folder of the run: the helpers make each thumbnail. The shader
#   caches stay.
#   VERNICIA_PERF_HAND=0 leaves it out.
# - Row, only with VERNICIA_PERF_ROW=1: forty times 0.3 s down and 0.3 s up at 2,000 px/s, so the row of the library slides
#   (VIEW-017). The limit and the raw file are as for the hand.
# - Start: five starts with a warm cache. Then five starts after the script asked the kernel to drop the cached pages of
#   the databases, the programs and their libraries. A page that another program maps stays, so this is not a full cold
#   start: a time above the limit fails, and a time below it proves nothing.
#
# tools/test-perf.sh --viewer <library> measures only the viewer, on a library of `mkreflib --large`: ten steps in the
# window and on the full screen, five times to the full screen and back, a slideshow, and the controls. A point changes in
# each frame, so that each refresh of the monitor needs a frame.
#
# tools/test-perf.sh --table <raw file> judges a raw file again (scroll-*.txt, hand-*.txt or viewer-*.txt of
# VERNICIA_PERF_OUT) and measures nothing.
#
# VERNICIA_PERF_MODE=WIDTHxHEIGHT@RATE sets the size and the rate of the monitor (default 2560x1440@60).
# VERNICIA_PERF_SIZE=PERCENT sets the size of the pictures of the grid, from 50 to 400 (default 100).
# VERNICIA_PERF_RENDERERS sets the renderers (default "gl vulkan"). VERNICIA_PERF_START=0 leaves out the starts.
#
# A refresh of the monitor with no new frame during a scroll is a missed refresh. The table counts the late frames by
# their missed refreshes. PERF-001 limits them for GL at 60 and at 144 Hz, on a computer with low load. The other limits
# do not depend on the rate.
#
# vernicia runs on a private headless mutter with the real GPU, with a private session bus, in its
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
    mutter --headless --wayland --no-x11 --wayland-display=perf --virtual-monitor "$PERF_MODE" \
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

load() { cut -d ' ' -f 1 /proc/loadavg; }
# row <requirement> <what> <limit> <measured> <1 when it passes, 0 when it fails, - when no limit applies> <load>
row() {
    case $5 in 1) r=pass ;; 0) r=FAIL; touch "$run/failed" ;; *) r=- ;; esac
    printf '| %s | %s | %s | %s | %s | %s |\n' "$1" "$2" "$3" "$4" "$r" "$6" >>"$run/table"
}
workers=$(($(nproc) / 4))
[ "$workers" -ge 1 ] || workers=1
# scroll_rows <gl|vulkan> <raw file> <load>: judges the raw file of a scroll and adds its rows to the table.
scroll_rows() {
    awk -v r="$1" -v rate="$rate" -v workers="$workers" '
        $1 == "frame" {
            p = $2 + 0
            if ($3 == 0) untimed[p]++
            else {
                # The rest draws no frame, so the time from the rest to the first step is no frame time.
                if (p == 1 && !(p in first)) last = 0
                # A frame time is the time between two frames on the screen, also over the change from phase 1 to 2.
                if (last && $3 - last > longest[p]) longest[p] = $3 - last
                slots = last ? int(($3 - last) * rate / 1e6 + 0.5) : 0
                if (slots > 1) { missed[p] += slots - 1; late[p, slots > 3 ? 3 : slots - 1]++ }
                if (!(p in first)) first[p] = $3
                last = end[p] = $3; n[p]++
            }
            if ($4 > work[p]) work[p] = $4
            # In steps of 0.01 ms, for the percentiles.
            hist[p, int($4 / 10)]++
            update[p] += $8; layout[p] += $9; paint[p] += $10; walk[p] += $11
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
        function percentile(p, share,    i, sum) {
            for (i = 0; i <= work[p] / 10; i++) if ((sum += hist[p, i]) >= share * all[p]) break
            return i / 100
        }
        function row(req, what, limit, value, ok) { printf "%s\t%s, %s\t%s\t%s\t%s\n", req, what, r, limit, value, ok }
        END {
            for (p = 1; p <= 2; p++) {
                v = p == 1 ? "5,000 px/s" : "20,000 px/s"
                # The clock gives 59.99 frames for a perfect run at 60 Hz, so one decimal counts.
                fps = end[p] > first[p] ? sprintf("%.1f", (n[p] - 1) * 1e6 / (end[p] - first[p])) : 0
                row("PERF-001", "average frames each second, " v, "60 or more", fps " (" all[p] " frames)", fps + 0 >= 60)
                # The last frame of a run gets no time. More frames with no time mean that the other values miss frames.
                row("PERF-001, VIEW-011", "longest frame, " v, "50 ms or less, and 3 frames or less with no time", \
                    sprintf("%.1f ms (UI thread %.1f ms, %d frames with no time)", longest[p] / 1000, work[p] / 1000, untimed[p]), \
                    n[p] > 1 && longest[p] <= 50000 && untimed[p] <= 3)
                slots = n[p] + missed[p]
                # PERF-001 has a limit for GL at 60 and at 144 Hz.
                limit = "no limit"; ok = "-"
                if (r == "gl" && rate == 60) { limit = "0"; ok = n[p] > 1 && !missed[p] }
                if (r == "gl" && rate == 144) {
                    limit = "1 % or less, and no frame 2 or more refreshes late"
                    ok = n[p] > 1 && 100 * missed[p] <= slots && !late[p, 2] && !late[p, 3]
                }
                row("PERF-001", "missed refreshes, " v, limit, \
                    sprintf("%d of %d (%.2f %%): %d, %d and %d frames came 1, 2 and 3 or more refreshes late", \
                        missed[p], slots, slots ? 100 * missed[p] / slots : 0, late[p, 1], late[p, 2], late[p, 3]), ok)
                row("PERF-001", "time of the UI thread for a frame, " v, "no limit (a refresh takes " sprintf("%.2f ms)", 1000 / rate), \
                    sprintf("median %.2f, 95 %% %.2f, 99 %% %.2f ms (mean update %.2f, layout %.2f, paint %.2f, and %.2f for this test)", \
                        percentile(p, 0.5), percentile(p, 0.95), percentile(p, 0.99), update[p] / all[p] / 1000, \
                        layout[p] / all[p] / 1000, paint[p] / all[p] / 1000, walk[p] / all[p] / 1000), "-")
                row("PERF-001, VIEW-011", "placeholders, " v, p == 1 ? "0" : "1 % of the frames or less", \
                    sprintf("%d in %d of %d frames", missing[p], with[p], all[p]), all[p] > 0 && with[p] <= (p == 1 ? 0 : all[p] / 100))
            }
            row("VIEW-011", "decodes on the UI thread", "0", ui " of " decodes, decodes > 0 && ui == 0)
            row("VIEW-001", "live rows of cells", "below 200", rows " (" cells " cells, " reached ")", rows > 0 && rows < 200)
            row("PERF-006", "largest resident memory", "below 768 MiB (the preload does not exist yet)", \
                sprintf("%.0f MiB (%.0f MiB after the rest, %.0f MiB shared)", rss / 1024, rest / 1024, shmem / 1024), \
                rss > 0 && rss < 768 * 1024)
            row("PERF-006, ARC-030", "busy background workers", workers " or less", busy ? busy : "0 (no job ran)", busy ? busy <= workers : "-")
        }' "$2" >"$run/rows"
    while IFS='	' read -r req what limit value ok; do
        row "$req" "$what" "$limit" "$value" "$ok" "$3"
    done <"$run/rows"
}
# hand_row <gl|vulkan> <raw file> <full|empty|recorded> <load>: judges the raw file of the starts, stops and turns.
hand_row() {
    # A phase at rest draws no frame, so only the frames inside one phase count. A frame with no time gives no interval:
    # the next interval then starts at the frame before it.
    awk -v rate="$rate" '
        $1 == "frame" {
            if ($4 > work) work = $4
            if ($2 != p) last = 0
            p = $2
            if (p % 2 && $3 && last) {
                n++
                if ($3 - last > longest) longest = $3 - last
                slots = int(($3 - last) * rate / 1e6 + 0.5)
                if (slots > 1) late[slots > 3 ? 3 : slots - 1]++
            }
            if ($3) last = $3
        }
        END {
            printf "%.1f ms in %d intervals (UI thread %.1f ms; %d, %d and %d frames came 1, 2 and 3 or more refreshes late)\t%d\n", \
                longest / 1000, n, work / 1000, late[1], late[2], late[3], (n > 0 && longest <= 50000)
        }' "$2" >"$run/rows"
    IFS='	' read -r value ok <"$run/rows"
    row "PERF-001, VIEW-011" "longest frame, starts, stops and turns with the $3 cache, $1" "50 ms or less" "$value" "$ok" "$4"
}
# viewer_rows <gl|vulkan> <raw file> <load>: judges the raw file of the viewer. The phases are in `fullscreen::measure`.
viewer_rows() {
    # Only the frames inside one phase count.
    awk -v r="$1" -v rate="$rate" '
        BEGIN {
            split("next in the window|enter the full screen|leave the full screen|next on the full screen|slideshow|" \
                "controls show|controls hide|zoom with the wheel|zoom with a pinch", name, "|")
        }
        $1 == "note" && / loaded / { steps++; ready += / loaded true/ }
        $1 != "frame" { next }
        $2 != p { last = 0 }
        { p = $2; if ($4 > work[p]) work[p] = $4 }
        !$3 { untimed[p]++; next }
        last {
            n[p]++
            if ($3 - last > longest[p]) longest[p] = $3 - last
            slots = int(($3 - last) * rate / 1e6 + 0.5)
            if (slots > 1) { missed[p] += slots - 1; late[p, slots > 3 ? 3 : slots - 1]++ }
        }
        { last = $3 }
        END {
            limited = r == "gl" && (rate == 60 || rate == 144)
            for (p = 1; p <= 9; p++)
                printf "PERF-001\tviewer, %s, %s\t%s\t%d missed refreshes in %d frames: %d, %d and %d frames came 1, 2 and 3 or more refreshes late, longest %.1f ms (UI thread %.1f ms)\t%s\n", \
                    name[p], r, limited ? "no frame 2 or more refreshes late" : "no limit", missed[p], n[p], \
                    late[p, 1], late[p, 2], late[p, 3], longest[p] / 1000, work[p] / 1000, \
                    (limited ? (n[p] > 0 && !late[p, 2] && !late[p, 3]) : "-")
            printf "VIEW-026\tviewer, steps with a loaded picture, %s\tall\t%d of %d\t%d\n", r, ready, steps, (steps > 0 && ready == steps)
        }' "$2" >"$run/rows"
    while IFS='	' read -r req what limit value ok; do
        row "$req" "$what" "$limit" "$value" "$ok" "$3"
    done <"$run/rows"
}
print_table() {
    echo
    echo '| Requirement | What | Limit | Measured | Result | Load average |'
    echo '|---|---|---|---|---|---|'
    cat "$run/table"
    [ ! -e "$run/failed" ]
}

self=$(realpath "$0")
if [ "${1-}" = --table ]; then
    raw=${2:?usage: tools/test-perf.sh --table <raw file of a scroll>}
    [ -f "$raw" ] && [ -r "$raw" ] || { echo "test-perf: cannot read the file $raw" >&2; exit 2; }
    renderer=$(sed -n 's/^renderer Gsk\(.*\)Renderer$/\1/p' "$raw" | tr '[:upper:]' '[:lower:]')
    rate=$(awk '$1 == "refresh" && $2 > 0 { r = 1e6 / $2 } END { if (r) printf "%.0f", r }' "$raw")
    # scroll-*.txt has the phases 0 to 2, hand-*.txt has more, and only viewer-*.txt has notes.
    phases=$(awk '$1 == "frame" && $2 > p { p = $2 } END { print p + 0 }' "$raw")
    case $renderer in gl | vulkan) ;; *) phases=0 ;; esac
    [ -n "$rate" ] && [ "$phases" -ge 2 ] || {
        echo "test-perf: $raw is not a raw file scroll-*.txt, hand-*.txt or viewer-*.txt of VERNICIA_PERF_OUT" >&2
        exit 2
    }
    run=$(mktemp -d)
    trap 'rm -rf "$run"' EXIT
    echo "$raw, $renderer at $rate Hz"
    if grep -q '^note ' "$raw"; then
        viewer_rows "$renderer" "$raw" recorded
    elif [ "$phases" = 2 ]; then
        scroll_rows "$renderer" "$raw" recorded
    else
        hand_row "$renderer" "$raw" recorded recorded
    fi
    print_table
    exit
fi
viewer=0
if [ "${1-}" = --viewer ]; then
    viewer=1
    shift
fi
lib=$(realpath -e "${1:?usage: tools/test-perf.sh [--viewer] <reference library> [seconds]}")
seconds=${2:-60}
fast=${VERNICIA_PERF_FAST:-0}
mode=${VERNICIA_PERF_MODE:-2560x1440@60}
renderers=${VERNICIA_PERF_RENDERERS:-gl vulkan}
rate=${mode#*@}
echo "$mode" | grep -Eqx '[1-9][0-9]*x[1-9][0-9]*@[1-9][0-9]*' || { echo "test-perf: not WIDTHxHEIGHT@RATE: $mode" >&2; exit 2; }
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
printf 'library_folder = "%s"\npicture_size = %s\n' "$lib/library" "${VERNICIA_PERF_SIZE:-100}" \
    >"$run/config/vernicia/settings.toml"

# Runs vernicia one time: app <gl|vulkan> <output file> <scroll script> [cache folder]. gl sets no GSK_RENDERER: the
# renderer that vernicia then uses must be GL.
# shellcheck disable=SC2016,SC2086
app() {
    case $1 in gl) set_renderer= ;; *) set_renderer=GSK_RENDERER=$1 ;; esac
    env -i PATH=/usr/bin:/bin LANG=C.UTF-8 PERF_RUN="$run" PERF_LIB="$lib" PERF_SELF="$self" PERF_MODE="$mode" \
        HOME="$home" TMPDIR=/tmp XDG_RUNTIME_DIR=/run/rt XDG_CONFIG_HOME="$run/config" \
        XDG_DATA_HOME="$home/data" XDG_CACHE_HOME="${4:-$lib/cache}" XDG_STATE_HOME="$lib/state" \
        XDG_DATA_DIRS=/usr/share GSETTINGS_BACKEND=memory GNUPGHOME="$home/gnupg" \
        DBUS_SYSTEM_BUS_ADDRESS="unix:path=$run/no-system-bus" DBUS_SESSION_BUS_ADDRESS="unix:path=$run/no-bus" \
        PULSE_SERVER="unix:$run/no-pulse" PIPEWIRE_REMOTE="$run/no-pipewire" \
        SSH_ASKPASS_REQUIRE=never GIT_TERMINAL_PROMPT=0 \
        GDK_DEBUG=no-portals ADW_DISABLE_PORTAL=1 GIO_USE_VFS=local $set_renderer \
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
    # The clock of GTK must have the rate of the monitor: else the numbers are for another rate.
    [ -z "$3" ] || awk -v rate="$rate" '$1 == "refresh" { ok = $2 * rate > 990000 && $2 * rate < 1010000 } END { exit !ok }' "$2" || {
        echo "test-perf: the frame clock does not run at $rate Hz: $(grep '^refresh' "$2")" >&2
        exit 2
    }
    [ -z "${VERNICIA_PERF_OUT-}" ] || { mkdir -p "$VERNICIA_PERF_OUT" && cp "$run"/*.txt "$run"/*.log "$VERNICIA_PERF_OUT"; }
}

if [ "$viewer" = 1 ]; then
    for each in $renderers; do
        # The first run fills the shader cache, and it makes stored previews.
        app "$each" "$run/warm-$each.txt" '5000:3'
        before=$(load)
        app "$each" "$run/viewer-$each.txt" viewer
        viewer_rows "$each" "$run/viewer-$each.txt" "$before to $(load)"
    done
    echo "Window $mode, $(nproc) logical CPUs, $(sed -n 's/^note window: //p' "$run/viewer-${renderers%% *}.txt")"
    print_table
    exit
fi

for r in $renderers; do
    # The limits apply with a warm shader cache: one scroll that does not count.
    app "$r" "$run/warm-$r.txt" '5000:3 20000:3'
    before=$(load)
    app "$r" "$run/scroll-$r.txt" "0:15 5000:$seconds 20000:$fast"
    at="$before to $(load)"
    scroll_rows "$r" "$run/scroll-$r.txt" "$at"
done

if [ "${VERNICIA_PERF_HAND:-1}" = 1 ]; then
    turns='0:2'
    for i in 1 2 3 4 5 6 7 8 9 10; do turns="$turns 5000:2 0:0.5 -5000:2 0:0.5"; done
    # Not r: row() sets r.
    for each in $renderers; do
        for cache in full empty; do
            before=$(load)
            # The empty cache has no thumbnails (the folder vernicia), but the shader caches of GTK and the driver stay: a
            # first frame with no shader cache is long, and PERF-001 accepts it.
            case $cache in
                full) dir=$lib/cache ;;
                *)
                    dir=$run/cache-$each
                    mkdir -p "$dir"
                    for c in "$lib"/cache/*; do
                        [ "${c##*/}" = vernicia ] || ln -s "$c" "$dir/"
                    done
                    ;;
            esac
            app "$each" "$run/hand-$cache-$each.txt" "$turns" "$dir"
            hand_row "$each" "$run/hand-$cache-$each.txt" "$cache" "$before to $(load)"
        done
    done
fi

if [ "${VERNICIA_PERF_ROW:-0}" = 1 ]; then
    # The odd phases count. The start is far from the top, where the row always shows.
    turns='0:2 5000:1 0:0.5'
    i=0
    while [ "$i" -lt 40 ]; do turns="$turns 2000:0.3 0:0.05 -2000:0.3 0:0.05"; i=$((i + 1)); done
    for each in $renderers; do
        before=$(load)
        app "$each" "$run/hand-row-$each.txt" "$turns"
        hand_row "$each" "$run/hand-row-$each.txt" "row and the full" "$before to $(load)"
    done
fi

if [ "${VERNICIA_PERF_START:-1}" = 1 ]; then
    # The files that a start reads: the databases, the programs and their libraries.
    own() { ls "$lib"/library/.vernicia/vernicia.db* "$lib"/cache/vernicia/thumbs.db* "$bin" "$target/release/vernicia-helper"; }
    libraries() { ldd "$bin" "$target/release/vernicia-helper" | sed -n 's/.*=> \(\/[^ ]*\).*/\1/p' | sort -u; }
    # The scroll can push the pages of the start out of memory: one start that does not count.
    app gl "$run/warm-start.txt" ''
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
            app gl "$out" ''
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
fi

echo "Window $mode, $(nproc) logical CPUs, $(sed -n 's/^grid //p' "$run/scroll-${renderers%% *}.txt") (columns, width, height of the grid)"
print_table
