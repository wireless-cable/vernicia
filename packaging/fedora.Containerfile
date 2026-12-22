# The tag and the digest of its image index. The digest fixes the base image.
FROM registry.fedoraproject.org/fedora:latest@sha256:16145613663a5e031a1c63d18496399a5a3479833d306c039d8f8c337cae66e3
ARG RUST_VERSION
ENV CARGO_HOME=/opt/cargo RUSTUP_HOME=/opt/rustup PATH=/opt/cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
RUN dnf install -y --setopt=install_weak_deps=False \
        gcc pkgconf-pkg-config curl tar iproute util-linux \
        gtk4-devel libadwaita-devel libshumate-devel libheif-devel libsoup3-devel \
        gstreamer1-devel gstreamer1-plugins-base-devel \
        blueprint-compiler \
    && dnf clean all
COPY rust.sh /usr/local/bin/rust.sh
RUN sh /usr/local/bin/rust.sh "$RUST_VERSION" --image
