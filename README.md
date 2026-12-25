# vernicia

vernicia is a photo organizer for Linux, written in Rust with GTK 4 and libadwaita. It keeps your photos in a library
folder and finds them fast in a database. It never changes the content of an original photo.

vernicia is in development, and there is no release yet. Try it with copies of your photos and a new library folder.

## What works now

- Import of a folder, of files that you drop on the window, and of files that are in the library folder already. An
  import copies by default. It finds exact duplicates and keeps burst photos together.
- A photo grid that shows large libraries fast (measured with 500,000 photos), and a viewer with zoom.
- A trash from which you can restore photos.
- Crash recovery, and a new database from your photos when the database is lost.

Not built yet:

- Search, the map, events and people.
- Albums, tags and ratings.
- RAW and HEIC photos, and video.
- Import from Shotwell or from a phone.
- Editing in an external program.

## Install

Gentoo has a package in the overlay [wireless-overlay](https://github.com/wireless-cable/wireless-overlay). The README of
the overlay has the steps. On each other system, you build vernicia from its source code.

1. Check your system. vernicia needs Linux 6.12 or later with Landlock turned on, because it opens photos only in a
   sandbox. The first command shows the version. The second command must show the word `landlock`.

   ```sh
   uname -r
   cat /sys/kernel/security/lsm
   ```

2. Install the build tools and the libraries. [DEVELOPING.md](DEVELOPING.md#packages-for-each-system) has the command
   for Gentoo, Debian 13, Ubuntu 26.04, Fedora and Arch Linux.

3. Get the source code:

   ```sh
   git clone https://github.com/wireless-cable/vernicia.git
   cd vernicia
   ```

4. Install Rust. On Gentoo, step 2 installed it. On each other system, run this command in the folder of the source
   code. It installs rustup and the correct Rust version for your user:

   ```sh
   sh packaging/rust.sh "$(sed -n 's/^rust-version = "\(.*\)"$/\1/p' Cargo.toml)"
   export PATH="$HOME/.cargo/bin:$PATH"
   ```

5. Build and install vernicia and its helper programs. You do not need root rights. The programs go to
   `~/.cargo/bin`. They must stay together in one folder, because vernicia starts its helpers from its own folder.
   This install does not add vernicia to the app menu.

   ```sh
   cargo install --locked --path crates/vernicia
   cargo install --locked --path crates/vernicia-helper
   ```

## Start

```sh
~/.cargo/bin/vernicia
```

At the first start, vernicia proposes the library folder `~/Pictures/vernicia`. You can select a different folder. When
the folder already has photos in dated folders (`2024/05/01`), vernicia adds them at once and changes no file. Then
import a folder, or drop photos on the window.

vernicia draws with the GL renderer of GTK. To use a different renderer, set `GSK_RENDERER`, for example
`GSK_RENDERER=vulkan ~/.cargo/bin/vernicia`.

## Update

Close vernicia first. Then run these commands in the folder of the source code:

```sh
git pull --ff-only
cargo install --locked --path crates/vernicia
cargo install --locked --path crates/vernicia-helper
```

When the build says that your Rust version is too old, do step 4 of [Install](#install) again. On Gentoo, update
`dev-lang/rust`.

Always install both. A program and a helper of different versions do not work together.

## Remove

```sh
cargo uninstall vernicia vernicia-helper
```

This removes the programs only. Your library folder and your photos stay. These folders also stay:

| Folder | Content |
|---|---|
| `~/.config/vernicia` | The settings |
| `~/.cache/vernicia` | The thumbnails |
| `~/.local/state/vernicia` | The marks of the database check |

## Development

[DEVELOPING.md](DEVELOPING.md) tells how to build and test vernicia. [REQUIREMENTS.md](REQUIREMENTS.md) tells what
vernicia must do, and [ARCHITECTURE.md](ARCHITECTURE.md) describes its design.

## License

GPL-3.0-or-later. [LICENSE](LICENSE) has the text.
