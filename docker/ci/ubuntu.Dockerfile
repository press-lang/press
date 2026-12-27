# CI image for the Ubuntu test and build jobs.
# It carries every dependency, so jobs start with no install step.
FROM ubuntu:24.04

ARG RUST_VERSION=1.100.1
ARG GO_VERSION=1.24.0
ENV DEBIAN_FRONTEND=noninteractive

# Base tools, LLVM 21 prerequisites, shim toolchains (Python, Ruby, Lua, JVM).
RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl wget git tar xz-utils \
        build-essential pkg-config \
        lsb-release software-properties-common gnupg \
        zlib1g-dev libffi-dev libxml2-dev \
        python3 ruby-dev liblua5.4-dev lua5.4 default-jdk kotlin \
    && rm -rf /var/lib/apt/lists/*

# LLVM 21 from apt.llvm.org (same packages the workflows installed before).
RUN wget -q https://apt.llvm.org/llvm.sh \
    && chmod +x llvm.sh \
    && ./llvm.sh 21 \
    && apt-get install -y --no-install-recommends llvm-21-dev libpolly-21-dev \
    && rm -f llvm.sh \
    && rm -rf /var/lib/apt/lists/*

# Go >= 1.24 for the Go WASM lane (tests/go_lane_test.rs, m5 Go fixture).
RUN curl -fsSL "https://go.dev/dl/go${GO_VERSION}.linux-amd64.tar.gz" -o /tmp/go.tar.gz \
    && tar -C /usr/local -xzf /tmp/go.tar.gz \
    && rm /tmp/go.tar.gz

# `rho build` checks for `lua`; the package only ships `lua5.4`.
RUN ln -sf /usr/bin/lua5.4 /usr/local/bin/lua

# Swift >= 6.1 + the SwiftWasm wasm32-unknown-wasi Swift SDK for the Swift
# WASM lane (tests/swift_lane_test.rs). The SDK archive is pinned by SHA-256.
ARG SWIFT_VERSION=6.1.3
ARG SWIFT_WASM_SDK_SHA256=7550b4c77a55f4b637c376f5d192f297fe185607003a6212ad608276928db992
RUN curl -fsSL "https://download.swift.org/swift-${SWIFT_VERSION}-release/ubuntu2404/swift-${SWIFT_VERSION}-RELEASE/swift-${SWIFT_VERSION}-RELEASE-ubuntu24.04.tar.gz" -o /tmp/swift.tar.gz \
    && mkdir -p /opt/swift \
    && tar -xzf /tmp/swift.tar.gz -C /opt/swift --strip-components=1 \
    && rm /tmp/swift.tar.gz \
    && ln -sf /opt/swift/usr/bin/swift /usr/local/bin/swift \
    && ln -sf /opt/swift/usr/bin/swiftc /usr/local/bin/swiftc
RUN curl -fsSL "https://github.com/swiftwasm/swift/releases/download/swift-wasm-6.1-RELEASE/swift-wasm-6.1-RELEASE-wasm32-unknown-wasi.artifactbundle.zip" -o /tmp/swift-wasm-sdk.zip \
    && swift sdk install /tmp/swift-wasm-sdk.zip --checksum "${SWIFT_WASM_SDK_SHA256}" \
    && rm /tmp/swift-wasm-sdk.zip
ENV GOROOT=/usr/local/go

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
ENV PATH=/usr/local/go/bin:/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal \
        --default-toolchain "$RUST_VERSION" --component rustfmt --component clippy \
    && rustup default "$RUST_VERSION" \
    && rustup target add --toolchain "$RUST_VERSION" wasm32-unknown-unknown \
    && cargo --version
