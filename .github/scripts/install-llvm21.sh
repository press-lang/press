#!/bin/sh
# Install LLVM 21 development files from the distro and export
# LLVM_SYS_211_PREFIX. Used by the Fedora and Arch container jobs.
set -eu

if command -v dnf >/dev/null 2>&1; then
    dnf install -y llvm21-devel
    prefix=/usr/lib64/llvm21
elif command -v pacman >/dev/null 2>&1; then
    pacman -S --noconfirm llvm21
    prefix=/usr/lib/llvm21
else
    echo "error: unsupported package manager; install LLVM 21 development files" >&2
    exit 1
fi

if [ ! -x "$prefix/bin/llvm-config" ]; then
    echo "error: LLVM 21 development files not found in $prefix" >&2
    exit 1
fi

if [ -n "${GITHUB_ENV:-}" ]; then
    echo "LLVM_SYS_211_PREFIX=$prefix" >> "$GITHUB_ENV"
fi
if [ -n "${GITHUB_PATH:-}" ]; then
    echo "$prefix/bin" >> "$GITHUB_PATH"
fi
LLVM_SYS_211_PREFIX=$prefix
export LLVM_SYS_211_PREFIX
echo "LLVM_SYS_211_PREFIX=$LLVM_SYS_211_PREFIX"
