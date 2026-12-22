# CI image for the Ubuntu test and build jobs.
# It carries every dependency, so jobs start with no install step.
FROM ubuntu:24.04

ARG RUST_VERSION=1.100.1
ENV DEBIAN_FRONTEND=noninteractive

# Base tools, LLVM 21 prerequisites, shim toolchains (Python, Ruby, Lua, JVM).
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl wget git tar xz-utils \
        build-essential pkg-config \
        lsb-release software-properties-common gnupg \
        zlib1g-dev libffi-dev libxml2-dev \
        python3 ruby-dev liblua5.4-dev lua5.4 default-jdk \
    && rm -rf /var/lib/apt/lists/*

# LLVM 21 from apt.llvm.org (same packages the workflows installed before).
RUN wget -q https://apt.llvm.org/llvm.sh \
    && chmod +x llvm.sh \
    && ./llvm.sh 21 \
    && apt-get install -y --no-install-recommends llvm-21-dev libpolly-21-dev \
    && rm -f llvm.sh \
    && rm -rf /var/lib/apt/lists/*

# `rho build` checks for `lua`; the package only ships `lua5.4`.
RUN ln -sf /usr/bin/lua5.4 /usr/local/bin/lua

# Wasmtime C API for the Wasm shim tests.
RUN wasmtime=wasmtime-v51.0.0-x86_64-linux-c-api \
    && curl -sSL -o /tmp/wasmtime.tar.xz \
        "https://github.com/bytecodealliance/wasmtime/releases/download/v51.0.0/$wasmtime.tar.xz" \
    && tar -xJf /tmp/wasmtime.tar.xz -C /opt \
    && rm /tmp/wasmtime.tar.xz

ENV LLVM_SYS_211_PREFIX=/usr/lib/llvm-21
ENV PATH=/usr/lib/llvm-21/bin:$PATH
ENV WASMTIME_CFLAGS=-I/opt/wasmtime-v51.0.0-x86_64-linux-c-api/include
ENV WASMTIME_LDFLAGS="-L/opt/wasmtime-v51.0.0-x86_64-linux-c-api/lib -lwasmtime -Wl,-rpath,/opt/wasmtime-v51.0.0-x86_64-linux-c-api/lib"

# Pinned toolchain from rust-toolchain.toml (rustfmt + clippy included).
ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal \
        --default-toolchain "$RUST_VERSION" --component rustfmt --component clippy \
    && rustup default "$RUST_VERSION" \
    && cargo --version
