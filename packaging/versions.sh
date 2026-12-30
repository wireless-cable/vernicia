#!/bin/sh
# Prints one line "version NAME VALUE" for each library and tool of the build. tools/build-distro.sh collects the
# lines for DEVELOPING.md and the floors of ARCHITECTURE.md, section 10. A missing value is an error.
set -eu
for m in gtk4 libadwaita-1 glib-2.0; do
    v=$(pkg-config --modversion "$m")
    [ -n "$v" ]
    echo "version $m $v"
done
v=$(rustc --version)
[ -n "$v" ]
echo "version rustc ${v#rustc } at $(command -v rustc)"
v=$(blueprint-compiler --version)
[ -n "$v" ]
echo "version blueprint-compiler $v"
