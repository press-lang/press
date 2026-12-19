#!/bin/sh
# Install the official LLVM 21.1.0 Linux X64 release into $HOME/llvm21 (or
# $LLVM21_DIR) and export LLVM_SYS_211_PREFIX. Used by the Fedora and Arch
# container jobs so they do not depend on which LLVM version the distro ships.
set -eu

dest=${LLVM21_DIR:-${HOME:-/root}/llvm21}
if [ ! -x "$dest/bin/llvm-config" ]; then
    url=https://github.com/llvm/llvm-project/releases/download/llvmorg-21.1.0/LLVM-21.1.0-Linux-X64.tar.xz
    tmp=$(mktemp -d)
    trap 'rm -rf "$tmp"' EXIT
    echo "Downloading LLVM 21.1.0..."
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -o "$tmp/llvm.tar.xz" "$url"
    else
        wget -q -O "$tmp/llvm.tar.xz" "$url"
    fi
    mkdir -p "$dest"
    tar -xJf "$tmp/llvm.tar.xz" -C "$dest" --strip-components=1
fi

if [ ! -x "$dest/bin/llvm-config" ]; then
    echo "error: LLVM 21 extraction failed in $dest" >&2
    exit 1
fi

if [ -n "${GITHUB_ENV:-}" ]; then
    echo "LLVM_SYS_211_PREFIX=$dest" >> "$GITHUB_ENV"
fi
if [ -n "${GITHUB_PATH:-}" ]; then
    echo "$dest/bin" >> "$GITHUB_PATH"
fi
LLVM_SYS_211_PREFIX=$dest
export LLVM_SYS_211_PREFIX
echo "LLVM_SYS_211_PREFIX=$LLVM_SYS_211_PREFIX"
