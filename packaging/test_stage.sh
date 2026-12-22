#!/bin/sh
# Checks packaging/stage.sh: the list of the installed files (the helper is in the folder of the program), the app ID,
# and `vernicia --help` with no display. Usage: test_stage.sh [BINDIR] (default target/debug). It writes only to a new
# temporary folder and removes it.
set -eu
cd "$(dirname "$0")/.."
bins="${1:-${CARGO_TARGET_DIR:-target}/debug}"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
fail() { echo "test_stage: $1" >&2; exit 1; }

sh packaging/stage.sh "$tmp/dest" "$bins"
id=$(sed -n 's/^const APP_ID: &str = "\(.*\)";$/\1/p' crates/vernicia/src/main.rs)
cat >"$tmp/want" <<END
755 usr/bin/vernicia
755 usr/bin/vernicia-helper
644 usr/share/applications/$id.desktop
644 usr/share/icons/hicolor/scalable/apps/$id.svg
644 usr/share/metainfo/$id.metainfo.xml
END
(cd "$tmp/dest" && find . ! -type d -printf '%m %P\n' | LC_ALL=C sort -k2) >"$tmp/have"
diff -u "$tmp/want" "$tmp/have" || fail "the list of the files is wrong"
grep -qx "Icon=$id" "$tmp/dest/usr/share/applications/$id.desktop" || fail "the .desktop file has another icon"
grep -q "<id>$id</id>" "$tmp/dest/usr/share/metainfo/$id.metainfo.xml" || fail "the metainfo has another app ID"
env -i HOME="$tmp" "$tmp/dest/usr/bin/vernicia" --help >"$tmp/help" || fail "vernicia --help fails with no display"
[ -s "$tmp/help" ] || fail "vernicia --help prints nothing"
if command -v desktop-file-validate >/dev/null; then
    desktop-file-validate "$tmp/dest/usr/share/applications/$id.desktop"
else
    echo "test_stage: desktop-file-validate is missing. The .desktop file is not checked." >&2
fi
if command -v appstreamcli >/dev/null; then
    appstreamcli validate --no-net "$tmp/dest/usr/share/metainfo/$id.metainfo.xml" >"$tmp/appstream" ||
        { cat "$tmp/appstream" >&2; fail "the metainfo is not valid"; }
else
    echo "test_stage: appstreamcli is missing. The metainfo is not checked." >&2
fi
echo "test_stage: OK"
