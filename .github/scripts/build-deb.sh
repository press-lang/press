#!/bin/sh
# Build a Debian package from the press toolchain binaries.
#
# Usage: .github/scripts/build-deb.sh <bin-dir> <version> [output.deb]
#
#   <bin-dir>  holds the release binaries `presslang`, `rho`,
#              `press_wasm_compiler`, `wasm_frontend_default` and
#              `press-window`
#   <version>  Debian upstream version; it must start with a digit, e.g.
#              0.1.0+gitc82acee (the CI passes the Cargo version plus the
#              short commit, so every build is distinguishable)
#
# The package architecture is $DEB_ARCH when set, else it comes from
# `uname -m`. The package installs all five binaries into /usr/bin, the
# MIME definitions into /usr/share/mime/packages/press.xml and the Press
# icons for .pressl, .Rhoplugin and rho.list files into
# /usr/share/icons/hicolor/scalable/mimetypes/. The ecosystems registry is
# compiled into `rho`, so no other data files are needed.
#
# Needs `dpkg-deb`, which Ubuntu and Debian runners have.
set -eu

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
    echo "usage: $0 <bin-dir> <version> [output.deb]" >&2
    exit 2
fi

bin_dir=$1
version=$2

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
asset_dir=${PRESS_ASSET_DIR:-$repo_root/assets}

case "$(uname -m)" in
    x86_64 | amd64) default_arch=amd64 ;;
    aarch64 | arm64) default_arch=arm64 ;;
    *)
        echo "error: no Debian architecture for $(uname -m); set DEB_ARCH" >&2
        exit 1
        ;;
esac
arch=${DEB_ARCH:-$default_arch}

out_deb=${3:-"presslang_${version}_${arch}.deb"}

# dpkg rejects anything that is not a valid version, and its error message is
# hard to read, so check the common mistake (a tag name such as "v0.1.0" kept
# with its leading letter) here.
case "$version" in
    [0-9]*) ;;
    *)
        echo "error: version '$version' must start with a digit" >&2
        exit 1
        ;;
esac
case "$version" in
    *[!A-Za-z0-9.+~-]*)
        echo "error: version '$version' has characters dpkg does not accept" >&2
        exit 1
        ;;
esac

for bin in presslang rho press_wasm_compiler wasm_frontend_default press-window; do
    if [ ! -f "$bin_dir/$bin" ]; then
        echo "error: $bin_dir/$bin not found" >&2
        exit 1
    fi
done
for asset in press.xml press.svg rhoplugin.svg rho-list.svg; do
    if [ ! -f "$asset_dir/$asset" ]; then
        echo "error: $asset_dir/$asset not found" >&2
        exit 1
    fi
done

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/DEBIAN" "$stage/usr/bin" \
    "$stage/usr/share/mime/packages" \
    "$stage/usr/share/icons/hicolor/scalable/mimetypes"
for bin in presslang rho press_wasm_compiler wasm_frontend_default press-window; do
    install -m 755 "$bin_dir/$bin" "$stage/usr/bin/$bin"
done
install -m 644 "$asset_dir/press.xml" "$stage/usr/share/mime/packages/press.xml"
install -m 644 "$asset_dir/press.svg" \
    "$stage/usr/share/icons/hicolor/scalable/mimetypes/text-x-pressl.svg"
install -m 644 "$asset_dir/rhoplugin.svg" \
    "$stage/usr/share/icons/hicolor/scalable/mimetypes/application-x-rhoplugin.svg"
install -m 644 "$asset_dir/rho-list.svg" \
    "$stage/usr/share/icons/hicolor/scalable/mimetypes/text-x-rho-list.svg"

# dpkg wants the installed size in KiB.
installed_kb=$(du -sk "$stage/usr" | cut -f1)

cat > "$stage/DEBIAN/control" << EOF
Package: presslang
Version: $version
Section: devel
Priority: optional
Architecture: $arch
Installed-Size: $installed_kb
Maintainer: Jason <jason@press.local>
Homepage: https://github.com/press-lang/press
Recommends: llvm-21, gcc
Description: presslang interpreter and rho package tool
 presslang is a small interpreted language REPL.
 .
 rho records dependencies from other language ecosystems and builds press
 projects. press_wasm_compiler and wasm_frontend_default compile stolen
 libraries to WASM at build time, and press-window is the window host that
 rho embeds in produced binaries. A rho build needs LLVM 21 and lld, hence
 the recommends above. The package also registers the .pressl, .Rhoplugin and
 rho.list file types and installs the Press icons for them.
EOF

cat > "$stage/DEBIAN/postinst" << 'EOF'
#!/bin/sh
set -e
if command -v update-mime-database >/dev/null 2>&1; then
    update-mime-database /usr/share/mime >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1 &&
    [ -f /usr/share/icons/hicolor/index.theme ]; then
    gtk-update-icon-cache -q -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
echo "presslang and rho installed successfully."
EOF
chmod 755 "$stage/DEBIAN/postinst"

cat > "$stage/DEBIAN/prerm" << 'EOF'
#!/bin/sh
set -e
echo "Removing presslang and rho."
EOF
chmod 755 "$stage/DEBIAN/prerm"

cat > "$stage/DEBIAN/postrm" << 'EOF'
#!/bin/sh
set -e
if command -v update-mime-database >/dev/null 2>&1; then
    update-mime-database /usr/share/mime >/dev/null 2>&1 || true
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1 &&
    [ -f /usr/share/icons/hicolor/index.theme ]; then
    gtk-update-icon-cache -q -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || true
fi
EOF
chmod 755 "$stage/DEBIAN/postrm"

dpkg-deb --root-owner-group --build "$stage" "$out_deb"

echo "built $out_deb"
