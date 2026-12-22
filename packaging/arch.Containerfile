# The tag and the digest of its image index. The digest fixes the base image.
FROM docker.io/library/archlinux:latest@sha256:41533ff3bb032b592d715e3b9cb77853bb2135778af096eb618cec6e80eac08c
ARG RUST_VERSION
ENV CARGO_HOME=/opt/cargo RUSTUP_HOME=/opt/rustup PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
RUN pacman -Syu --noconfirm --needed \
        base-devel curl tar iproute2 util-linux \
        gtk4 libadwaita libshumate libheif libsoup3 gstreamer gst-plugins-base-libs \
        blueprint-compiler \
    && rm -rf /var/cache/pacman/pkg/*
COPY rust.sh /usr/local/bin/rust.sh
RUN sh /usr/local/bin/rust.sh "$RUST_VERSION" --image
