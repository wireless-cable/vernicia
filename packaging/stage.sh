#!/bin/sh
# Installs vernicia into the system folders below the folder $1, for a distribution package: $1/usr/bin and
# $1/usr/share. The programs come from the folder $2 (default target/release). It is the only list
# of the installed files of a system package. The Flatpak manifest has its own list. It needs no network and no .git
# folder.
#
# Build the programs with the default features, or with --no-default-features (DEVELOPING.md, section Packaging). Never
# use --all-features or --features it: the features it, uitest and perf add test hooks.
#
# vernicia starts vernicia-helper from the folder of its own program, so both go into one folder.
# vernicia-helper-video is not in the list: it has no function yet, and vernicia does not start it.
set -eu
dest="${1:?usage: stage.sh DESTDIR [BINDIR]}"
bins="${2:-target/release}"
data=$(dirname "$0")
id=io.github.wireless_cable.Vernicia
for b in vernicia vernicia-helper; do
    install -Dm755 -- "$bins/$b" "$dest/usr/bin/$b"
done
install -Dm644 -- "$data/$id.desktop" "$dest/usr/share/applications/$id.desktop"
install -Dm644 -- "$data/$id.svg" "$dest/usr/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 -- "$data/$id.metainfo.xml" "$dest/usr/share/metainfo/$id.metainfo.xml"
