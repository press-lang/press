# CI image for the 32-bit target gate (i686 Linux).
FROM ubuntu:24.04

ARG RUST_VERSION=1.100.1
ENV DEBIAN_FRONTEND=noninteractive

RUN apt-get update && apt-get install -y --no-install-recommends \
        ca-certificates curl wget git tar xz-utils \
        build-essential gcc-multilib libc6-dev-i386 \
        lsb-release software-properties-common gnupg \
        zlib1g-dev libffi-dev libxml2-dev \
    && rm -rf /var/lib/apt/lists/*

RUN wget -q https://apt.llvm.org/llvm.sh \
    && chmod +x llvm.sh \
    && ./llvm.sh 21 \
    && apt-get install -y --no-install-recommends llvm-21-dev libpolly-21-dev \
    && rm -f llvm.sh \
    && rm -rf /var/lib/apt/lists/*

ENV LLVM_SYS_211_PREFIX=/usr/lib/llvm-21
ENV PATH=/usr/lib/llvm-21/bin:$PATH

ENV RUSTUP_HOME=/usr/local/rustup
ENV CARGO_HOME=/usr/local/cargo
ENV PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --no-modify-path --profile minimal \
        --default-toolchain "$RUST_VERSION" \
    && rustup default "$RUST_VERSION" \
    && rustup target add --toolchain "$RUST_VERSION" i686-unknown-linux-gnu \
    && rustc --version
