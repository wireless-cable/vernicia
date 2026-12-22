# Debian 13 and Ubuntu 26.04: tools/build-distro.sh gives the base image in BASE.
ARG BASE
FROM $BASE
ARG RUST_VERSION
ENV CARGO_HOME=/opt/cargo RUSTUP_HOME=/opt/rustup PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        build-essential pkg-config ca-certificates curl tar iproute2 util-linux \
        libgtk-4-dev libadwaita-1-dev libshumate-dev libheif-dev libsoup-3.0-dev \
        libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
        blueprint-compiler gir1.2-gtk-4.0 gir1.2-adw-1 \
    && rm -rf /var/lib/apt/lists/*
COPY rust.sh /usr/local/bin/rust.sh
RUN sh /usr/local/bin/rust.sh "$RUST_VERSION" --image
