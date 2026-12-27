# CI image for the Arch Linux test and build jobs.
FROM archlinux:latest

ARG RUST_VERSION=1.100.1

RUN pacman -Syu --noconfirm base-devel git curl ca-certificates tar xz zstd \
        libarchive libffi python ruby lua nodejs npm jdk-openjdk lld llvm21 \
    && pacman -Scc --noconfirm

ENV LLVM_SYS_211_PREFIX=/usr/lib/llvm21
ENV PATH=/usr/lib/llvm21/bin:$PATH

ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal \
        --default-toolchain "$RUST_VERSION" --component rustfmt --component clippy \
    && rustup default "$RUST_VERSION" \
    && rustup target add --toolchain "$RUST_VERSION" wasm32-unknown-unknown \
    && cargo --version
