# CI image for the Fedora test and build jobs.
FROM fedora:latest

ARG RUST_VERSION=1.100.1

# Build tools, shim toolchains, LLVM 21 development files, rpm-build.
RUN dnf install -y --setopt=max_parallel_downloads=10 \
        git curl ca-certificates tar xz gcc gcc-c++ make rpm-build \
        python3 ruby-devel lua-devel lua nodejs npm java-25-openjdk-devel \
        lld llvm21-devel zlib-devel libxml2-devel libffi-devel \
        ncurses-devel libzstd-devel \
    && dnf clean all

ENV LLVM_SYS_211_PREFIX=/usr/lib64/llvm21
ENV PATH=/usr/lib64/llvm21/bin:$PATH

ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal \
        --default-toolchain "$RUST_VERSION" --component rustfmt --component clippy \
    && rustup default "$RUST_VERSION" \
    && rustup target add --toolchain "$RUST_VERSION" wasm32-unknown-unknown \
    && cargo --version
