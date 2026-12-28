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
# `uname -m`. The package installs all five binaries into /usr/bin, and the
# ecosystems registry is compiled into `rho`, so no data files are needed.
#
# Needs `dpkg-deb`, which Ubuntu and Debian runners have.
set -eu

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
    echo "usage: $0 <bin-dir> <version> [output.deb]" >&2
    exit 2
fi

bin_dir=$1
version=$2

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

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

mkdir -p "$stage/DEBIAN" "$stage/usr/bin"
for bin in presslang rho press_wasm_compiler wasm_frontend_default press-window; do
    install -m 755 "$bin_dir/$bin" "$stage/usr/bin/$bin"
done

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
 the recommends above.
EOF

cat > "$stage/DEBIAN/postinst" << 'EOF'
#!/bin/sh
set -e
echo "presslang and rho installed successfully."
EOF
chmod 755 "$stage/DEBIAN/postinst"

cat > "$stage/DEBIAN/prerm" << 'EOF'
#!/bin/sh
set -e
echo "Removing presslang and rho."
EOF
chmod 755 "$stage/DEBIAN/prerm"

dpkg-deb --root-owner-group --build "$stage" "$out_deb"

echo "built $out_deb"
