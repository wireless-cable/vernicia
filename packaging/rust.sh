#!/bin/sh
# Installs rustup and the toolchain $1, the rust-version of the workspace (REQ-PKG-004). It downloads
# rustup-init of a fixed rustup version and checks its sha256 before it runs it. The Containerfiles run this script
# after the package install with the second argument --image. On a host, run it as the user without --image:
# sh packaging/rust.sh VERSION.
set -eu
want=$1
image=${2:-}
case $image in
    '' | --image) ;;
    *) echo "rust.sh: usage: rust.sh VERSION [--image]" >&2; exit 2 ;;
esac
rustup=1.29.3
case $(uname -m) in
    x86_64)
        triple=x86_64-unknown-linux-gnu
        sum=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55 ;;
    aarch64)
        triple=aarch64-unknown-linux-gnu
        sum=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282 ;;
    *)
        echo "rust.sh: no rustup-init checksum for the machine $(uname -m)" >&2
        exit 1 ;;
esac
cd "$(mktemp -d)"
curl --proto '=https' --tlsv1.2 -sSfO "https://static.rust-lang.org/rustup/archive/$rustup/$triple/rustup-init"
echo "$sum  rustup-init" | sha256sum -c -
chmod +x rustup-init
./rustup-init -y --no-modify-path --profile minimal --default-toolchain "$want"
# Only in an image: other users read the toolchain, because the containers run the build as the user of the host.
# On a host, the cargo home holds credentials.toml, which must stay private.
if [ "$image" = --image ]; then
    chmod -R a+rX "$RUSTUP_HOME" "$CARGO_HOME"
fi
