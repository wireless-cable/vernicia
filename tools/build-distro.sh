#!/bin/sh
# The distro builds of REQ-PKG-004: builds the workspace and runs the UT and IT tiers on other Linux systems.
# Usage: tools/build-distro.sh [--fresh] [--keep] debian13|ubuntu2604|fedora|arch|flatpak|all
#
# The script builds the commit HEAD: `git archive HEAD` copies the source into the build folder. A change that is not
# committed is not in the build. On the host, `cargo vendor` with a private cargo home downloads the crates into the
# build folder. The flatpak target and each container use only these copies.
#
# A container target runs in rootless Podman with the image of its Containerfile in packaging/. The image has rustup and
# the rust-version of the workspace. The base image has a fixed digest. The only host mounts are four folders of the
# target in the build folder and the vendored crates (read only). Only the image build uses the network. The build and
# the tests run with --network=none.
#
# The flatpak target builds packaging/flatpak.yml with flatpak-builder and the GNOME SDK. Flatpak, its SDK and its
# caches stay in the build folder: the script never uses the Flatpak installation of the user. flatpak,
# flatpak-builder and cargo vendor run with `env -i` and an allow-list: no session bus, no display, no SSH agent.
#
# --fresh builds without the layer cache of Podman (podman build --no-cache), without the cargo build output of the
# last container run (it removes target/ of the target folder) and without the build cache of flatpak-builder
# (--disable-cache). The milestone gate uses it.
#
# Each run removes what it made and downloaded: the images of its targets with their layers, also the ones of an older
# run, the sources, the crates, the cargo output, the SDK and the caches. The base images and the logs stay. --keep
# leaves everything for a next run without --fresh. It needs up to 30 GB.
#
# The build folder is $VERNICIA_DISTRO_DIR, else target/distro in the worktree. Each target writes log.txt and
# versions.txt there. The script prints one line for each target: pass, or fail and the step that failed. The exit
# code is 1 when a target fails.
set -u
self=$(realpath "$0")
repo=$(dirname "$(dirname "$self")")
cd "$repo" || exit 2
build=${VERNICIA_DISTRO_DIR:-$repo/target/distro}
home=$build/home
rust=$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml)
# The app ID has one place: the constant APP_ID in the app.
app_id=$(sed -n 's/^const APP_ID: &str = "\(.*\)";$/\1/p' crates/vernicia/src/main.rs)
[ -n "$rust" ] && [ -n "$app_id" ] || { echo "$0: cannot read rust-version or APP_ID" >&2; exit 2; }
# The GNOME runtime of the Flatpak and the branch of the freedesktop SDK under it, for the rust-stable extension.
gnome=51
freedesktop=26.08

# rustup finds its toolchain through HOME. Keep it before clean() changes HOME.
[ -d "${RUSTUP_HOME:-$HOME/.rustup}" ] && RUSTUP_HOME=${RUSTUP_HOME:-$HOME/.rustup}
# Runs a command with `env -i`: no variable of the desktop, the session bus or the SSH agent. HOME, TMPDIR,
# GNUPGHOME and the XDG folders are in the build folder. The variables of the command come first.
clean() {
    env -i PATH="$PATH" LANG=C.UTF-8 HOME="$home" XDG_CONFIG_HOME="$home/.config" \
        XDG_CACHE_HOME="$home/.cache" XDG_DATA_HOME="$home/.local/share" \
        TMPDIR="$home/tmp" GNUPGHOME="$home/gnupg" \
        DBUS_SESSION_BUS_ADDRESS="unix:path=$build/no-session-bus" \
        DBUS_SYSTEM_BUS_ADDRESS="unix:path=$build/no-system-bus" \
        GIT_TERMINAL_PROMPT=0 SSH_ASKPASS_REQUIRE=never ${RUSTUP_HOME:+RUSTUP_HOME="$RUSTUP_HOME"} "$@"
}

# The source of HEAD in $build/src, with the cargo configuration for the vendored crates, and the crates in
# $build/vendor. Once for each run of the script.
prepared=
prepare() {
    [ -z "$prepared" ] || return "$prepared"
    prepared=1
    plog=$build/prepare.txt
    mkdir -p -m 0700 "$home" "$home/tmp" "$home/gnupg"
    # The archive goes to a file first: a pipe hides an error of git archive.
    rm -rf "$build/src" "$build/vendor" "$build/src.tar" && mkdir "$build/src" &&
        git archive -o "$build/src.tar" HEAD && tar -xf "$build/src.tar" -C "$build/src" && rm "$build/src.tar" &&
        install -D -m 0644 packaging/flatpak-cargo.toml "$build/src/.cargo/config.toml" &&
        clean CARGO_HOME="$build/cargo-home" cargo vendor --locked --manifest-path "$build/src/Cargo.toml" \
            "$build/vendor" >"$plog" 2>&1 &&
        prepared=0
    [ "$prepared" = 0 ] || echo "prepare: fail: git archive or cargo vendor ($plog)" >&2
    return "$prepared"
}

usage() { echo "usage: $0 [--fresh] [--keep] debian13|ubuntu2604|fedora|arch|flatpak|all" >&2; exit 2; }
fresh= keep=
while :; do
    case ${1:-} in
        --fresh) fresh=1 ;;
        --keep) keep=1 ;;
        *) break ;;
    esac
    shift
done
[ $# -eq 1 ] || usage

# cgroupfs: Podman makes no systemd scope, so it needs no session bus and no system bus.
pod() { podman --cgroup-manager=cgroupfs "$@"; }
# The label of each image and each layer that this script builds. Its value is the target.
label=io.github.wireless_cable.vernicia.build

# Removes the images of the target $1 with their layers. The label finds them, so no image of another project goes. No
# force: an image that a container uses stays.
drop_images() {
    for i in $(pod images -a -q --no-trunc --filter "label=$label=$1" | sort -u); do
        # The removal of an image can also remove its layers, and then the next one is not there.
        if pod image exists "$i"; then pod rmi "$i" >/dev/null 2>&1; fi
    done
    [ -z "$(pod images -a -q --filter "label=$label=$1")" ] || echo "$1: images are left (podman images -a)" >&2
}

# Removes what the target $1 made and downloaded. log.txt, versions.txt and the manifest stay.
drop_target() {
    if [ -n "$keep" ]; then
        # The new image took the name of the old one. The old one has no use.
        for i in $(pod images -q --filter dangling=true --filter "label=$label=$1"); do pod rmi "$i" >/dev/null; done
        return 0
    fi
    for x in src home cargo-home target user cache data state build repo; do rm -rf "${build:?}/$1/$x"; done
    [ "$1" = flatpak ] || drop_images "$1"
}

# At the end of the script, also after a signal: the target that runs, and the folders that the targets share.
running=
drop_all() {
    [ -z "$keep" ] || return 0
    [ -z "$running" ] || drop_target "$running"
    rm -rf "${build:?}/src" "$build/vendor" "$build/src.tar" "$build/cargo-home" "$home"
}
trap drop_all EXIT
trap 'exit 130' INT
trap 'exit 143' TERM HUP

# Builds one target and removes its output.
run() {
    running=$1
    case $1 in flatpak) flatpak_target ;; *) container "$1" ;; esac
    drop_target "$1"
    running=
}

status=0
result() {
    echo "$1: $2"
    case $2 in pass*) ;; *) status=1 ;; esac
}

# Writes versions.txt from the "version" lines of the log. The rustc line must be there.
versions() {
    grep '^version ' "$log" | cut -d' ' -f2- >"$dir/versions.txt"
    grep '^rustc ' "$dir/versions.txt"
}

container() {
    t=$1
    case $t in
        # The tag and the digest of its image index. The digest fixes the base image.
        debian13) file=debian base=docker.io/library/debian:13@sha256:a6a49c76a9f57125e5351d1fabd20e68b6ee5a0d4a2346dc95e793f240f081c9 ;;
        ubuntu2604) file=debian base=docker.io/library/ubuntu:26.04@sha256:a8417def3fc37c2d8cf513fe69ef871d415a45a27847779fae461c5047710edd ;;
        *) file=$t base= ;;
    esac
    img=localhost/vernicia-build-$t
    dir=$build/$t
    log=$dir/log.txt
    mkdir -p "$dir"
    : >"$log"
    prepare || { result "$t" "fail: prepare ($build/prepare.txt)"; return; }
    # A fresh copy of the source: the tests write to target/ in the source tree. --fresh also removes
    # "$dir/target", the cargo build output of the last run of the target.
    rm -rf "$dir/src" "$dir/home" "$dir/cargo-home" ${fresh:+"$dir/target"} &&
        mkdir -p "$dir/home" "$dir/cargo-home" "$dir/target" &&
        cp -a "$build/src" "$dir/src" && mkdir "$dir/src/vendor" ||
        { result "$t" "fail: source copy ($log)"; return; }
    # Run a command in the image of the target, as the user, with no network. The mounts are only the four folders
    # that the build writes and the vendored crates (read only). log.txt and versions.txt are in "$dir", which is
    # not mounted: a link that the container makes cannot send a write of this script to another file.
    # unmask=/proc/*: the IT tier mounts a new /proc in its PID namespace. The kernel refuses that while Podman
    # covers parts of /proc.
    prun() {
        pod run --rm --userns=keep-id --network=none --security-opt 'unmask=/proc/*' \
            -v "$dir/src:/work/src" -v "$dir/home:/work/home" -v "$dir/cargo-home:/work/cargo-home" \
            -v "$dir/target:/work/target" -v "$build/vendor:/work/src/vendor:ro" \
            -e CARGO_HOME=/work/cargo-home -e HOME=/work/home -e CARGO_TARGET_DIR=/work/target -w /work/src \
            "$@" >>"$log" 2>&1
    }
    start=$(date +%s)
    if ! pod build ${fresh:+--no-cache} ${base:+--build-arg BASE="$base"} --build-arg RUST_VERSION="$rust" \
        --label "$label=$t" --layer-label "$label=$t" -t "$img" -f "packaging/$file.Containerfile" packaging >>"$log" 2>&1; then
        result "$t" "fail: image build ($log)"
        return
    fi
    for step in 'sh packaging/versions.sh' 'cargo build --workspace --locked --offline' \
        'cargo test --workspace --locked --offline' 'sh tools/test-it.sh'; do
        echo "== $step" >>"$log"
        if ! prun "$img" sh -c "$step"; then
            result "$t" "fail: $step ($log)"
            return
        fi
    done
    v=$(versions) || { result "$t" "fail: no rustc version in $log"; return; }
    result "$t" "pass ($v, $(($(date +%s) - start)) s)"
}

flatpak_target() {
    dir=$build/flatpak
    log=$dir/log.txt
    mkdir -p "$dir"
    : >"$log"
    start=$(date +%s)
    command -v flatpak-builder >/dev/null || { result flatpak "fail: flatpak-builder is missing"; return; }
    prepare || { result flatpak "fail: prepare ($build/prepare.txt)"; return; }
    # The private Flatpak installation.
    fp() { clean FLATPAK_USER_DIR="$dir/user" XDG_CACHE_HOME="$dir/cache" XDG_DATA_HOME="$dir/data" "$@"; }
    # The SDK download is approximately 1.9 GB: --no-related leaves out the locales and the GL drivers, which the
    # build does not use.
    if ! { fp flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo &&
        fp flatpak install --user --noninteractive --no-related --or-update flathub "org.gnome.Sdk//$gnome" \
            "org.gnome.Platform//$gnome" "org.freedesktop.Sdk.Extension.rust-stable//$freedesktop"; } >>"$log" 2>&1; then
        result flatpak "fail: SDK install in $dir/user ($log)"
        return
    fi
    # The copy of the source with the vendored crates in vendor/. packaging/flatpak-cargo.toml points cargo to them.
    rm -rf "$dir/src" && cp -a "$build/src" "$dir/src" && cp -a "$build/vendor" "$dir/src/vendor" ||
        { result flatpak "fail: source copy ($log)"; return; }
    sed -e "s/@APP_ID@/$app_id/g" -e "s/@GNOME@/$gnome/" packaging/flatpak.yml >"$dir/$app_id.yml"
    # --disable-rofiles-fuse: the build needs no FUSE.
    if ! fp flatpak-builder --user --disable-rofiles-fuse ${fresh:+--disable-cache} --force-clean \
        --state-dir="$dir/state" --repo="$dir/repo" "$dir/build" "$dir/$app_id.yml" >>"$log" 2>&1; then
        result flatpak "fail: flatpak-builder ($log)"
        return
    fi
    v=$(versions) || { result flatpak "fail: no rustc version in $log"; return; }
    result flatpak "pass ($v, $(($(date +%s) - start)) s)"
}

case $1 in
    debian13 | ubuntu2604 | fedora | arch | flatpak) run "$1" ;;
    all) for x in debian13 ubuntu2604 fedora arch flatpak; do run "$x"; done ;;
    *) usage ;;
esac
exit "$status"
