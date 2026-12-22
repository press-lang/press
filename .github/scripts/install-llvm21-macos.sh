#!/bin/sh
# Install LLVM 21 development files and lld on a macOS runner and export
# LLVM_SYS_211_PREFIX. Used by the macOS jobs of the test and build workflows.
#
# Homebrew no longer ships bottles for Intel (x86_64) macOS. There,
# `brew install llvm@21` builds LLVM from source and does not finish within a
# job time limit. Use conda-forge's prebuilt LLVM 21 for the runner arch.
set -eu

case "$(uname -m)" in
    arm64) arch=osx-arm64 ;;
    x86_64) arch=osx-64 ;;
    *)
        echo "error: unsupported macOS arch $(uname -m)" >&2
        exit 1
        ;;
esac

root="${RUNNER_TEMP:-/tmp}/llvm21"
prefix="$root/env"

have_llvm() {
    [ -x "$prefix/bin/llvm-config" ] && \
        { [ -x "$prefix/bin/ld.lld" ] || [ -x "$prefix/bin/ld64.lld" ]; }
}

if have_llvm; then
    echo "Using cached LLVM 21 at $prefix"
else
    mkdir -p "$root"
    curl -fsSL -o "$root/micromamba" \
        "https://github.com/mamba-org/micromamba-releases/releases/latest/download/micromamba-$arch"
    chmod +x "$root/micromamba"

    # lld is installed too: press links with ld.lld/ld64.lld, no C driver.
    MAMBA_ROOT_PREFIX="$root/mamba" "$root/micromamba" create -y -q -p "$prefix" \
        -c conda-forge --override-channels llvmdev=21.1.8 lld=21.1.8
fi

prefix_real="$prefix"
# llvm-config may be a wrapper script; resolve the real prefix.
if [ -x "$prefix/bin/llvm-config" ]; then
    prefix_real="$("$prefix/bin/llvm-config" --prefix)"
fi

version="$("$prefix/bin/llvm-config" --version)"
echo "LLVM $version at $prefix_real"
case "$version" in
    21.*) ;;
    *)
        echo "LLVM 21 required, got $version" >&2
        exit 1
        ;;
esac

if [ ! -x "$prefix_real/bin/ld.lld" ] && [ ! -x "$prefix_real/bin/ld64.lld" ]; then
    echo "error: lld not found in $prefix_real/bin" >&2
    exit 1
fi

if [ -n "${GITHUB_ENV:-}" ]; then
    echo "LLVM_SYS_211_PREFIX=$prefix_real" >> "$GITHUB_ENV"
    # The conda LLVM archives link against conda's libc++ and helper
    # libraries. Put the conda lib dir in the binary's runtime search path so
    # the built binaries can load them.
    echo "RUSTFLAGS=-C link-arg=-Wl,-rpath,$prefix_real/lib" >> "$GITHUB_ENV"
fi
if [ -n "${GITHUB_PATH:-}" ]; then
    echo "$prefix_real/bin" >> "$GITHUB_PATH"
fi
echo "LLVM_SYS_211_PREFIX=$prefix_real"
