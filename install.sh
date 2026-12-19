#!/bin/sh
# Build the release binaries, package them for this distro, and install the
# package.
#
# Usage: ./install.sh
#
# Supports Debian/Ubuntu (.deb), Fedora/RHEL (.rpm) and Arch Linux
# (.pkg.tar.zst). Needs cargo, LLVM 21 development files, sudo (or root), and
# the distro packaging tools: dpkg-deb, rpmbuild, or bsdtar + zstd + pacman.
# Set LLVM_SYS_211_PREFIX if LLVM 21 is not found automatically.
# Override the package architecture with DEB_ARCH.
set -eu

cd "$(dirname "$0")"

if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo not found" >&2
    exit 1
fi

pkg_kind=""
if command -v dpkg-deb >/dev/null 2>&1 && command -v dpkg >/dev/null 2>&1; then
    pkg_kind=deb
elif command -v rpmbuild >/dev/null 2>&1 && command -v rpm >/dev/null 2>&1; then
    pkg_kind=rpm
elif command -v pacman >/dev/null 2>&1 && command -v bsdtar >/dev/null 2>&1 &&
    command -v zstd >/dev/null 2>&1; then
    pkg_kind=pacman
else
    echo "error: no supported package tool; install dpkg-deb (Debian), rpmbuild (Fedora), or pacman + bsdtar + zstd (Arch)" >&2
    exit 1
fi

# llvm-sys reads LLVM_SYS_211_PREFIX during `cargo build`.
if [ -z "${LLVM_SYS_211_PREFIX:-}" ]; then
    for dir in /usr/lib/llvm-21 /usr/lib/llvm21 /usr/lib64/llvm21; do
        if [ -d "$dir" ]; then
            LLVM_SYS_211_PREFIX=$dir
            break
        fi
    done
fi
if [ -z "${LLVM_SYS_211_PREFIX:-}" ]; then
    for conf in llvm-config-21 llvm-config21 llvm-config; do
        if command -v "$conf" >/dev/null 2>&1 &&
            "$conf" --version | grep -q '^21\.'; then
            LLVM_SYS_211_PREFIX=$("$conf" --prefix)
            break
        fi
    done
fi
if [ -z "${LLVM_SYS_211_PREFIX:-}" ]; then
    echo "error: LLVM 21 not found; set LLVM_SYS_211_PREFIX" >&2
    exit 1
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

as_root=""
if [ "$(id -u)" -ne 0 ]; then
    as_root=sudo
fi

case "$pkg_kind" in
    deb)
        .github/scripts/build-deb.sh target/release "$version" presslang.deb
        package=presslang.deb
        echo "package: $(pwd)/$package"
        $as_root dpkg -i "$package"
        ;;
    rpm)
        .github/scripts/build-rpm.sh target/release "$version" presslang.rpm
        package=presslang.rpm
        echo "package: $(pwd)/$package"
        if command -v dnf >/dev/null 2>&1; then
            $as_root dnf install -y "./$package"
        else
            $as_root rpm -Uvh "$package"
        fi
        ;;
    pacman)
        .github/scripts/build-pacman.sh target/release "$version" \
            presslang.pkg.tar.zst
        package=presslang.pkg.tar.zst
        echo "package: $(pwd)/$package"
        $as_root pacman -U --noconfirm "$package"
        ;;
esac
echo "installed presslang and rho"
