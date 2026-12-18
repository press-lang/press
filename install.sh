#!/bin/sh
# Build the release binaries, package them as a .deb in the repo root, and
# install the package.
#
# Usage: ./install.sh
#
# Needs cargo, LLVM 21 development files, dpkg-deb and sudo (or root). Set
# LLVM_SYS_211_PREFIX if LLVM 21 is not in /usr/lib/llvm-21.
# Override the package architecture with DEB_ARCH.
set -eu

cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo not found" >&2
    exit 1
fi
if ! command -v dpkg-deb >/dev/null 2>&1; then
    echo "error: dpkg-deb not found (install dpkg)" >&2
    exit 1
fi

# llvm-sys reads LLVM_SYS_211_PREFIX during `cargo build`.
if [ -z "${LLVM_SYS_211_PREFIX:-}" ]; then
    if [ -d /usr/lib/llvm-21 ]; then
        LLVM_SYS_211_PREFIX=/usr/lib/llvm-21
    elif command -v llvm-config-21 >/dev/null 2>&1; then
        LLVM_SYS_211_PREFIX=$(llvm-config-21 --prefix)
    elif command -v llvm-config >/dev/null 2>&1 &&
        llvm-config --version | grep -q '^21\.'; then
        LLVM_SYS_211_PREFIX=$(llvm-config --prefix)
    else
        echo "error: LLVM 21 not found; set LLVM_SYS_211_PREFIX" >&2
        exit 1
    fi
fi
export LLVM_SYS_211_PREFIX

# Only the two packaged binaries are built.
cargo build --release --bin presslang --bin rho

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
if [ -z "$version" ]; then
    echo "error: could not read version from Cargo.toml" >&2
    exit 1
fi
if command -v git >/dev/null 2>&1 &&
    short=$(git rev-parse --short HEAD 2>/dev/null); then
    version="${version}+git${short}"
fi

.github/scripts/build-deb.sh target/release "$version" presslang.deb

echo "package: $(pwd)/presslang.deb"

if [ "$(id -u)" -eq 0 ]; then
    dpkg -i presslang.deb
else
    sudo dpkg -i presslang.deb
fi
echo "installed presslang and rho"
