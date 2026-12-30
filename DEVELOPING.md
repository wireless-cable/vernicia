# Developing vernicia

This file lists the build tools and the libraries that vernicia needs, the packages for each system, and the distro
builds (`REQ-PKG-001`, `REQ-PKG-004`).

**Contents**

<!-- TOC -->
- [Build tools and libraries](#build-tools-and-libraries)
- [Packages for each system](#packages-for-each-system)
  - [Gentoo](#gentoo)
  - [Debian 13 and Ubuntu 26.04](#debian-13-and-ubuntu-2604)
  - [Fedora](#fedora)
  - [Arch Linux](#arch-linux)
  - [Flatpak](#flatpak)
- [Rust](#rust)
- [Checks](#checks)
- [Offline tests](#offline-tests)
- [Reference library](#reference-library)
- [Performance tests](#performance-tests)
- [Packaging](#packaging)
- [cargo-deny](#cargo-deny)
- [blueprint-compiler](#blueprint-compiler)
- [Distro builds](#distro-builds)
  - [Versions of each target](#versions-of-each-target)
  - [Floors](#floors)
<!-- /TOC -->

## Build tools and libraries

The build needs these tools and libraries. The floor is the lowest version that the build accepts.
`ARCHITECTURE.md`, section *Notes for the build*, sets the floors.

| Item | Floor | Why |
|---|---|---|
| Rust | `rust-version` of `Cargo.toml` | The workspace |
| GTK 4 | 4.18 | The app (`gtk4` feature `v4_18`) |
| libadwaita | 1.7 | The app (`libadwaita` feature `v1_7`) |
| GLib | 2.70 | All GTK crates |
| `blueprint-compiler` | 0.16 | `build.rs` compiles the `.blp` files |
| `glib-compile-resources` | GLib | `build.rs` packs the GResource |
| C compiler and `pkg-config` | - | The `-sys` crates |

To run, vernicia needs Linux 6.12 or later with Landlock turned on (Landlock ABI 6). The helper tests need it too.

The gate also needs `cargo-deny` (section *cargo-deny*) and the tools of the section *Checks*. SQLite is not a
system library: `rusqlite` has the feature `bundled`.

## Packages for each system

Each list below except Gentoo is the package list of a Containerfile in `packaging/`, without changes.
`tools/build-distro.sh` builds with it, so a list that does not work fails the distro build. Some packages are not for
the build itself: `curl`, `ca-certificates` and `tar` are for rustup (section *Rust*), `iproute2` or `iproute` and
`util-linux` are for `tools/test-it.sh`. The lists have no Rust compiler: section *Rust* installs it.

### Gentoo

```sh
sudo emerge -av gui-libs/gtk gui-libs/libadwaita dev-util/blueprint-compiler dev-lang/rust
```

No distro build tests this list. Its rustc comes from `dev-lang/rust`.

### Debian 13 and Ubuntu 26.04

```sh
sudo apt-get install --no-install-recommends \
    build-essential pkg-config ca-certificates curl tar iproute2 util-linux \
    libgtk-4-dev libadwaita-1-dev \
    blueprint-compiler gir1.2-gtk-4.0 gir1.2-adw-1
```

`blueprint-compiler` reads the GTK and libadwaita typelibs, so `gir1.2-gtk-4.0` and `gir1.2-adw-1` are necessary.

### Fedora

```sh
sudo dnf install --setopt=install_weak_deps=False \
    gcc pkgconf-pkg-config curl tar iproute util-linux \
    gtk4-devel libadwaita-devel \
    blueprint-compiler
```

### Arch Linux

```sh
sudo pacman -Syu --needed \
    base-devel curl tar iproute2 util-linux \
    gtk4 libadwaita \
    blueprint-compiler
```

### Flatpak

`packaging/flatpak.yml` uses the GNOME runtime 51 and the extension `org.freedesktop.Sdk.Extension.rust-stable`
(branch 26.08). The variables `gnome` and `freedesktop` of `tools/build-distro.sh` set these versions. The GNOME
SDK has GTK, libadwaita and `blueprint-compiler`.

The Rust compiler of the Flatpak is the rust-stable extension, not rustup at the `rust-version`: a Flatpak build
cannot use rustup.

`tools/build-distro.sh flatpak` installs the SDK itself, in a private Flatpak installation in its build folder. It
sets `FLATPAK_USER_DIR`, `XDG_DATA_HOME` and `XDG_CACHE_HOME` to that folder, so it never changes your own Flatpak
installation. Do not install the SDK in your own installation for this build. The download is approximately
1.9 GB, and the installed size is approximately 4.2 GB. The script removes the SDK after the build. To keep the SDK
between runs, use `--keep`.

## Rust

The `rust-version` of `Cargo.toml` is the Rust version of the build. Outside Gentoo, rustup gives it
(`REQ-PKG-004`). `packaging/rust.sh` downloads `rustup-init` of a fixed rustup version, checks its sha256 and
installs rustup with that toolchain. Run it as your user, in the root of the repository:

```sh
sh packaging/rust.sh "$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml)"
```

The script does not change your `PATH`. Add `~/.cargo/bin` to it.

The gate also needs `rustfmt` and `clippy`: `rustup component add rustfmt clippy`.

## Checks

Each of these commands must pass before a commit goes to the branch `main`. Together they are the gate:

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-targets --features it,vernicia/uitest,vernicia/perf -- -D warnings
cargo clippy -p vernicia -p vernicia-viewmodel -p vernicia-core --all-targets --no-default-features -- -D warnings
cargo clippy -p vernicia-helper --all-targets --no-default-features -- -D warnings
cargo test --workspace
cargo test -p vernicia-core --no-default-features --test db --test import --test trash --test desk
cargo test -p vernicia-helper --no-default-features --test formats
cargo deny check licenses
cargo build --workspace
sh packaging/test_stage.sh
sh tools/test-it.sh
sh tools/test-ui.sh
```

`tools/test-it.sh` needs `unshare`, `mount`, `flock` and `ip`, user namespaces for a normal user, and overlayfs.
`tools/test-ui.sh` also needs Xvfb, `xvfb-run`, `xauth`, `dbus-run-session` and at-spi2-core. Each script names a
tool that is missing. `packaging/test_stage.sh` uses `desktop-file-validate` and `appstreamcli` when the system
has them.

The milestone gate also needs these commands. The first and the last one use the network:

```sh
cargo deny check --warn unmaintained advisories
cargo test --release -p vernicia-core --lib keys_and_passwords_are_overwritten_in_memory
sh tools/build-distro.sh --fresh all
```

## Offline tests

`tools/test-it.sh` and `tools/test-ui.sh` run with `--offline`, and the cargo home is read-only in the run. When a
test needs a crate that cargo did not extract yet, the run fails. Run `cargo fetch` before the run.

The two scripts build in `target/sandbox`, or in `sandbox/` of `CARGO_TARGET_DIR` when you set it. Only that folder is
writable during the build. Thus the run cannot change a binary in `target/debug`, and the scripts build the workspace a
second time. The first run takes as long as a clean build, and the folder needs as much disk space as `target/debug`.
After the build, only the temp folders in it stay writable for the tests. The two scripts use the same folder, so a
second script waits until the first one ends.

The run does not show `/home`, `/media`, `/mnt`, `/srv`, `/var/tmp` and the other data mounts of the system. Only the
worktree, the cargo home and the rustup home stay visible, read only.

## Reference library

The performance tests use a library of 500,000 photos with a full thumbnail cache (`REQ-TST-012`). The tool `mkreflib`
makes it from synthetic data. Give it a new or empty folder outside each git work tree. The parent folder must exist.

```sh
mkdir -p ../vernicia-reflib
cargo run --release -p vernicia-testkit --bin mkreflib -- ../vernicia-reflib/full
```

A second argument gives another count of photos. The full library needs 12.5 GB and about 10 minutes. At its end, the
tool opens the library, checks it and prints the counts. When the tool stops with an error, remove the folder before
the next run.

The folder has three folders:

| Folder | Use |
|---|---|
| `library` | `library_folder` in `$XDG_CONFIG_HOME/vernicia/settings.toml`, as an absolute path |
| `cache` | `XDG_CACHE_HOME` |
| `state` | `XDG_STATE_HOME`: without it, the first start runs the integrity check |

Set `XDG_CONFIG_HOME` to a private folder too, so that vernicia does not read or change your settings. Do not move the
library: the key of each thumbnail has the library path.

`mkreflib --check <folder>` checks a library that exists and prints the counts.

## Performance tests

`tools/test-perf.sh` measures the release build on the reference library (`REQ-PERF-001`, `REQ-PERF-005`,
`REQ-PERF-006`, `REQ-VIEW-001`, `REQ-VIEW-011`). It is not part of the gate.

```sh
sh tools/test-perf.sh ../vernicia-reflib/full
```

The run takes about 13 minutes. It needs `mutter` (tested with 50.6), `dbus-run-session`, `fincore`, `unshare` and a
GPU with a render node that your user can open. No window shows on your screen. The script prints one table with the
limit, the measured value and the load average, and exits 1 when a limit fails. Other work on the machine makes the
values worse, so read the load average first.

| Option | Use |
|---|---|
| Second argument | The seconds of the scroll at 5,000 px/s. The default is 60. |
| `VERNICIA_PERF_FAST` | The seconds of the scroll at 20,000 px/s. By default it goes to the end of the library. |
| `VERNICIA_PERF_MODE` | The size and the rate of the monitor, for example `2560x1440@144`. `PERF-001` limits the missed refreshes at 60 and 144 Hz. The default is `2560x1440@60`. |
| `VERNICIA_PERF_RENDERERS` | The renderers: `gl`, `vulkan` or both. The default is `gl vulkan`. For `gl`, the script does not set `GSK_RENDERER`, so it also tests that vernicia selects GL. |
| `VERNICIA_PERF_SIZE` | The size of the pictures of the grid in percent, from 50 to 400 (`REQ-VIEW-018`). The default is 100. |
| `VERNICIA_PERF_HAND`, `VERNICIA_PERF_START` | `0` leaves out the part with starts, stops and turns, or the program starts. |
| `VERNICIA_PERF_ROW` | `1` adds a part with short scrolls down and up, so that the row of the library slides in most frames. |
| `VERNICIA_PERF_OUT` | A folder that keeps the raw files: one line for each frame and each second. `crates/vernicia/src/perf.rs` tells the format. |

The viewer needs large photos, and the photos of the reference library are small. Make a library of 40 photos with 28
megapixels, and measure only the viewer on it. This takes about 2 minutes for each renderer:

```sh
cargo run --release -p vernicia-testkit --bin mkreflib -- --large ../vernicia-reflib/large
VERNICIA_PERF_MODE=2560x1440@144 sh tools/test-perf.sh --viewer ../vernicia-reflib/large
```

`sh tools/test-perf.sh --table <raw file>` applies the limits again to one `scroll-*.txt`, `hand-*.txt` or `viewer-*.txt`
file of `VERNICIA_PERF_OUT` and measures nothing.

The script builds vernicia with the cargo feature `perf`, which adds the scroll script and the counters. A build without
the feature has none of this code. The script leaves the binary with the feature in `target/release`. It does nothing more
than the usual binary when `VERNICIA_PERF` is not set. Before you use or install `target/release/vernicia`, run
`cargo build --release` again.

The script drops the cached pages of the databases, the programs and their libraries with `posix_fadvise`, with no root
rights. The kernel keeps the pages that another program maps, for example GTK in your desktop. The disk keeps its own
cache. Thus the real cold start is slower than the measured value.

## Packaging

`packaging/stage.sh` installs vernicia into a package folder. It is the only list of the installed files of a
system package. The Flatpak manifest has its own list. The script needs no network and no `.git` folder:

```sh
cargo build --release --locked -p vernicia -p vernicia-helper
sh packaging/stage.sh "$PWD/target/stage"
```

- To build without the locked pictures, add `--no-default-features` to the build command of `vernicia`. The program then has no
  store of locked pictures and no crate `age`. A test compares the crates of the two builds
  (`a_build_without_the_store_has_no_encryption_crate`).
- HEIC photos need a decoder for HEVC, and HEVC has patents. To build without this decoder, add `--no-default-features` to
  the build command of `vernicia-helper`. AVIF photos still work. An import leaves each HEIC photo at its source and names
  the reason. A test compares the crates of the two builds (`a_build_without_heic_has_no_hevc_decoder`).
- For a build without both, use one command: `cargo build --release --locked -p vernicia -p vernicia-helper
  --no-default-features`. For a build without one of them, build the two programs with two commands.
- Build each other package with the default features only. Never use `--all-features` or `--features it`. The features `it`,
  `uitest` and `perf` add test hooks, for example failpoints and a helper mode with no sandbox.
- vernicia starts `vernicia-helper` from the folder of its own program. A package must keep both in one folder, from
  the same build.
- The script does not install `vernicia-helper-video`. It has no function yet.
- A build with no network needs the crates of `Cargo.lock` in the cargo home or in a vendor folder. All crates come
  from crates.io.
- `vernicia --help` works without an X or Wayland server. Use it to test a package.

## cargo-deny

The gate runs `cargo deny check licenses`. The milestone gate also runs `cargo deny check --warn unmaintained
advisories`, which downloads the RustSec advisory database. `deny.toml` has the format of cargo-deny 0.22. cargo-deny
0.22.3 needs rustc 1.95 or later, which the `rust-version` of the workspace includes. Install it with cargo:

```sh
cargo install --locked cargo-deny@^0.22
```

## blueprint-compiler

`crates/vernicia/build.rs` runs `blueprint-compiler batch-compile` for each `.blp` file in `crates/vernicia/src/ui`.
When the tool is missing, the build stops with a message that names the package. Install the package of your
system (section *Packages for each system*). The distro builds show that 0.16.0 (Debian 13) compiles the current
`.blp` files.

## Distro builds

`tools/build-distro.sh <target>` builds the workspace and runs the UT and IT tiers on another system. The targets
are `debian13`, `ubuntu2604`, `fedora`, `arch`, `flatpak` and `all`. The command is a milestone gate
(section *Checks*).

- A container target builds its image in rootless Podman: `packaging/debian.Containerfile` for Debian 13 and
  Ubuntu 26.04, `packaging/fedora.Containerfile` and `packaging/arch.Containerfile`. Each image has rustup and the
  `rust-version` (`packaging/rust.sh`).
- The script builds the commit HEAD, not the changes that are not committed. On the host, `git archive HEAD` copies
  the source into the build folder, and `cargo vendor` with a private cargo home downloads the crates. `cargo vendor`,
  `flatpak` and `flatpak-builder` run with `env -i` and an allow-list.
- The container gets the folders `src`, `home`, `cargo-home` and `target` of its target folder in the build folder,
  and the vendored crates, read only. `log.txt` and `versions.txt` are not in a mounted folder. The base
  image has a fixed digest in the Containerfile or in the script. Only the image build uses the network.
  `cargo build`, `cargo test` and `tools/test-it.sh` run with `--network=none`.
- The flatpak target installs the SDK in its private Flatpak installation (section *Flatpak*) and puts the vendored
  crates into its copy of the source. Then it builds `packaging/flatpak.yml` with `flatpak-builder`. The private
  installation, the state folder and the repository are in the build folder. The script does not install the app.
- The build sandbox of the Flatpak does not allow `unshare`, so the Flatpak IT tier is
  `cargo test --workspace --features it` in the sandbox. The sandbox has only loopback and no socket of the host in
  /run.
- `--fresh` builds without the layer cache of Podman, the build output of the last container run and the build
  cache of `flatpak-builder`. The milestone gate uses it.
- The build folder is `$VERNICIA_DISTRO_DIR`, else `target/distro`. Each target writes `log.txt` and the versions
  of its libraries there.
- Each run removes what it made and downloaded, also after an error. These are its images with their layers, the
  sources, the crates, the cargo output, the SDK and the caches. A label tells the script which images are its own. The base images
  and the logs stay. `--keep` leaves everything for a next run without `--fresh`. It needs up to 30 GB.

### Versions of each target

The distro builds of 2026-12-20 gave these versions. Each target passed the build, the UT tier and the IT tier.

| Item | Debian 13 | Ubuntu 26.04.1 | Fedora 45 | Arch Linux | Flatpak (GNOME 51) | Floor |
|---|---|---|---|---|---|---|
| GTK | 4.18.6 | 4.22.4 | 4.24.2 | 4.24.2 | 4.24.2 | 4.18 |
| libadwaita | 1.7.6 | 1.9.1 | 1.10.0 | 1.10.0 | 1.10.0 | 1.7 |
| GLib | 2.84.4 | 2.88.0 | 2.90.2 | 2.90.2 | 2.90.2 | 2.70 |
| rustc | 1.100.1 (rustup) | 1.100.1 (rustup) | 1.100.1 (rustup) | 1.100.1 (rustup) | 1.100.1 (rust-stable) | 1.100 |
| `blueprint-compiler` | 0.16.0 | 0.19.0 | 0.22.2 | 0.22.2 | 0.22.2 | 0.16 |

For information, the distro rustc packages are 1.85.1 (Debian 13), 1.93.1 (Ubuntu 26.04), 1.100.0 (Fedora 45) and
1.100.1 (Arch). The packages of Debian 13 and Ubuntu 26.04 are older than the `rust-version`. The images do not use these packages.

### Floors

Each target meets each floor of `ARCHITECTURE.md`, section *Notes for the build*. The floors come from the version
features that the crates turn on:

- GLib 2.70: `glib-sys` and `gio-sys` feature `v2_70`.
- GTK 4.18: `gtk4-sys` and `gdk4-sys` feature `v4_18`.
- libadwaita 1.7: `libadwaita-sys` feature `v1_7`.
- `blueprint-compiler` 0.16: the oldest version that the distro builds tested. An older version can work, but no
  test shows it.

To read the features again: `cargo tree -e features -i glib-sys`.
