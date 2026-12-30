# vernicia

vernicia is a photo organizer for Linux, written in Rust with GTK 4 and libadwaita. It keeps your photos in a library
folder and finds them fast in a database. It never changes the content of an original photo.

vernicia is in development. Try it with copies of your photos and a new library folder.

![The photo grid in the dark style. The photos are in groups by month, with a date ruler at the left side. An orange dot marks a photo that nobody looked at. A blue circle with a number marks a burst series.](docs/screenshots/grid.webp)

![The viewer shows a photo of a dog. A row of small pictures at the bottom has the five pictures of the series. A panel at the right side has the file details and the button Set as Main Picture.](docs/screenshots/series.webp)

![A photo of boats at sunset in fullscreen, with buttons for the slideshow and for the next and the previous photo, and the zoom slider.](docs/screenshots/fullscreen.webp)

[docs/screenshots/SOURCES.txt](docs/screenshots/SOURCES.txt) lists the photos in these pictures. The camera data in
them is made up.

## What works now

- Import of a folder, of files that you drop on the window, and of files that are in the library folder already. An
  import copies by default. It finds exact duplicates and keeps burst photos together.
- A photo grid that shows large libraries fast (measured with 500,000 photos), with a date ruler and three
  views. The pictures have a size from 50 % to 400 %. You can show only the new photos, with the newest or the oldest first.
- A viewer with zoom and a panel with the file details, fullscreen, and a slideshow of photos.
- The viewer goes through a burst series or the versions of a photo, with the keys Up and Down or a row of small
  pictures. There you choose the main picture of a series. You can also split a series, or make one of selected photos.
- You can move photos to the trash of the desktop, and *Undo* brings them back.
- A report at the end of an import, and the last 20 imports on the page *Events*.
- JPEG, PNG, WebP, GIF, TIFF, BMP, HEIC and AVIF photos. A distribution can build vernicia without HEIC.
- A page for the trash of the desktop. There you restore photos, import others or empty the trash.
- Drag of the selected photos to another program, for example a file manager. It gets a copy.
- *Cast to Device* for photos and videos, with the optional program `sjurygg`.
- Crash recovery, and a new database from your photos when the database is lost.

Not built yet:

- Search, the map, people, and events and stories. The page *Events* shows only the last imports.
- Albums, tags and ratings.
- The RAW formats CR3, RAF, RW2 and ORF. DNG and most RAW formats in a TIFF container work. An IIQ or KDC file shows only its embedded preview.
- The video part of a live photo in a HEIC file. The photo shows, and the file stays as it is.
- Thumbnails and playback of videos. The import takes MP4, MOV and 3GP videos, and the grid shows their date and length. MKV, WebM and AVI videos stay at the source.
- Import from Shotwell or from a phone.
- Editing in an external program.

Built, but off in a normal build: [locked pictures](#locked-pictures), which are encrypted and need a password.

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

6. Optional: install the program `sjurygg` to show photos on a television or another device in your network. vernicia
   finds it in the search path (`PATH`) and then shows the command *Cast to Device*. It needs no build option. On Gentoo,
   the vernicia package shows a message after the installation that names `media-video/sjurygg`.

## Start

```sh
~/.cargo/bin/vernicia
```

At the first start, vernicia proposes the library folder `vernicia` in your pictures folder, for example `~/Pictures/vernicia`. You can select a different folder. When
the folder already has photos in dated folders (`2024/05/01`), vernicia adds them at once and changes no file. Then
import a folder, or drop photos on the window.

vernicia draws with the GL renderer of GTK. To use a different renderer, set `GSK_RENDERER`, for example
`GSK_RENDERER=vulkan ~/.cargo/bin/vernicia`.

## Locked pictures

vernicia can move pictures into an encrypted store in the library folder. A picture there needs a password, and the grid
does not show it. A library can have more than one lock, and each lock has its own password and its own pictures.

**This function is off in a normal build.** Use it only with copies of your pictures:

- The encryption library, the Rust crate `age`, is a beta version.
- Its code for the post-quantum part (ML-KEM) had no independent audit.
- A fault can lose pictures or show them.

To build vernicia with it, use this command in step 5 of [Install](#install) for the first program:

```sh
cargo install --locked --path crates/vernicia --features locked-pictures
```

The main menu then has two more commands, one to lock the selected pictures and one to open a lock.

A normal build has the code of this function, but not its commands. To leave the code and the encryption library out, use
`--no-default-features` in place of `--features locked-pictures`. Such a build opens a library with locked pictures and does
not change them. When a lock or an unlock did not end, it refuses the library until a normal build ended that work.

### Passwords

- A password has 12 characters or more. A short or usual password makes the encryption weak.
- vernicia uses the password in the Unicode form NFC. NFC is not NFKC: a no-break space, a full-width letter and a
  ligature stay different from the normal letters.
- vernicia does not cut spaces from a password. A space at the start or at the end is a part of it.
- Save the recovery key of each lock in a safe place. Without the password and the recovery key, nobody can open the
  pictures.

### Back up the store

The store has the only copy of a locked picture. It is the folder `.vernicia/vault` in the library folder. The folder
`slots` in it has the slot files, which hold the encrypted keys. A backup needs the complete folder `vault` with all slot
files. Close vernicia first. Then copy the folder:

```sh
cp -a ~/Pictures/vernicia/.vernicia/vault /path/to/your/backup/
```

### Open a file without vernicia

Each file of the store has the format of the tool [age](https://age-encryption.org). You need `age` 1.3.0 or later.
Debian 13 and Ubuntu 26.04 have an older version.

In a test by hand, `age` 1.4.0 opened a store with 331 files of real photos, with the passwords and with the recovery keys.
Each file was equal to its original.

1. Go to the store:

   ```sh
   cd ~/Pictures/vernicia/.vernicia/vault
   ```

2. Find the slot file of your password. No name tells it, so try each file in `slots`. The command asks for the
   password. With the correct slot file and a metadata file (`.m`) of the same lock, it shows the names of the files of one
   picture. You must type the password in the form NFC:

   ```sh
   age -d -i slots/SLOT_FILE AA/ID.m
   ```

   `AA` is a folder with two characters, and `ID` is the long name of the picture. An error can also mean that the
   picture belongs to another lock.

3. Decrypt the file. `.0` is the first file in the metadata, `.1` is the second one:

   ```sh
   age -d -i slots/SLOT_FILE -o ~/picture.jpg AA/ID.0
   ```

With the recovery key in a file, use this file in the place of the slot file.

### Start again with a new store

Close vernicia. Then move the folder of the store away. The next lock makes a new store:

```sh
mv ~/Pictures/vernicia/.vernicia/vault ~/vernicia-old-store
```

The pictures in the old store are then not in the library. To use them again, close vernicia and move the folder back.
Do this before you make a new store, or move the new one away first.

### What a lock does not protect

The first new lock shows a page with the limits. These points come in addition:

- The store is visible, with the number and the size of its files. Files that your password does not open are visible too.
- A new slot file takes the place of the old one when you change a password. The old blocks can stay on the disk.
  A person who reads them can open the lock with the old password. An old copy of the store also opens with it.
- A person with two copies of the store from different days can compare the slot files. A new slot file is a new lock or
  a new password for a lock. A slot file with other content had a change of its password.
- A program that runs as your user can read the password while you type it, and the pictures while they are open. The
  icon in the password field shows the text.
- Each program on the accessibility bus of the desktop can read the text that vernicia shows. This is the password while
  the icon shows it, the recovery key on its page, and the names and titles of the open pictures.
- vernicia closes the open pictures when the screen locks and before a suspend, but only when the desktop sends a signal
  for it. When vernicia cannot get these signals, the view of the open pictures shows a warning. Some screen lockers send
  no signal, for example `swaylock`. vernicia cannot find this out, so there is possibly no warning, and the pictures
  stay open. Choose *Lock Again* before you leave the computer.
- A cast or a drag of open pictures gives a plain copy to another program. vernicia keeps its copy only in memory, below
  `$XDG_RUNTIME_DIR`, until the locked view closes. When this folder is not in memory, vernicia gives no copy. The other
  program, the device and the folder keep what they received. A program in a sandbox (Flatpak) gets no open picture by a
  drag.
- The swap or a hibernate image can hold decrypted pictures, the key of an open lock and its password. Use an encrypted
  swap.

## Update

Close vernicia first. Then run these commands in the folder of the source code:

```sh
git pull --ff-only
cargo install --locked --path crates/vernicia
cargo install --locked --path crates/vernicia-helper
```

When the build says that your Rust version is too old, do step 4 of [Install](#install) again. On Gentoo, update
`dev-lang/rust`.

When you use [locked pictures](#locked-pictures), add `--features locked-pictures` to the first install command. For a build
without their code, add `--no-default-features`.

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
