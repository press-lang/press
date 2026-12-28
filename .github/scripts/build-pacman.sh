#!/bin/sh
# Build an Arch Linux package (.pkg.tar.zst) from the press toolchain binaries.
#
# Usage: .github/scripts/build-pacman.sh <bin-dir> <version> [output.pkg.tar.zst]
# Needs `bsdtar` (libarchive) and `zstd`.
set -eu

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
    echo "usage: $0 <bin-dir> <version> [output.pkg.tar.zst]" >&2
    exit 2
fi

bin_dir=$1
version=$2

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
asset_dir=${PRESS_ASSET_DIR:-$repo_root/assets}

case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *)
        echo "error: no Arch architecture for $(uname -m)" >&2
        exit 1
        ;;
esac

# Arch pkgver must start with a digit and must not contain '-'.
case "$version" in
    [0-9]*) ;;
    *)
        echo "error: version '$version' must start with a digit" >&2
        exit 1
        ;;
esac
pkgver=$(printf '%s' "$version" | tr '-' '_')

out_pkg=${3:-"presslang-${pkgver}-1-${arch}.pkg.tar.zst"}
case "$out_pkg" in
    /*) out_path=$out_pkg ;;
    *) out_path=$(pwd)/$out_pkg ;;
esac

for tool in bsdtar zstd; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "error: $tool not found (Arch: pacman -S libarchive zstd)" >&2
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
mkdir -p "$stage/usr/bin" \
    "$stage/usr/share/mime/packages" \
    "$stage/usr/share/icons/hicolor/scalable/mimetypes"
for bin in presslang rho press_wasm_compiler wasm_frontend_default press-window; do
    install -m755 "$bin_dir/$bin" "$stage/usr/bin/$bin"
done
install -m644 "$asset_dir/press.xml" "$stage/usr/share/mime/packages/press.xml"
install -m644 "$asset_dir/press.svg" \
    "$stage/usr/share/icons/hicolor/scalable/mimetypes/text-x-pressl.svg"
install -m644 "$asset_dir/rhoplugin.svg" \
    "$stage/usr/share/icons/hicolor/scalable/mimetypes/application-x-rhoplugin.svg"
install -m644 "$asset_dir/rho-list.svg" \
    "$stage/usr/share/icons/hicolor/scalable/mimetypes/text-x-rho-list.svg"
size=$(du -sb "$stage/usr" | cut -f1)

cat > "$stage/.PKGINFO" <<EOF
pkgname = presslang
pkgbase = presslang
pkgver = ${pkgver}-1
pkgdesc = Press language compiler, rho tool, WASM compiler tools and press-window host
url = https://github.com/jason/press
builddate = $(date +%s)
packager = Press Maintainers
size = ${size}
arch = ${arch}
license = MIT
depend = llvm21-libs
EOF

cat > "$stage/.INSTALL" <<'EOF'
update_press_caches() {
    if command -v update-mime-database >/dev/null 2>&1; then
        update-mime-database usr/share/mime >/dev/null 2>&1 || true
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1 &&
        [ -f usr/share/icons/hicolor/index.theme ]; then
        gtk-update-icon-cache -q -f -t usr/share/icons/hicolor >/dev/null 2>&1 || true
    fi
}

post_install() {
    update_press_caches
}

post_upgrade() {
    update_press_caches
}

post_remove() {
    update_press_caches
}
EOF

(
    cd "$stage"
    bsdtar -cf - .PKGINFO .INSTALL usr | zstd -q -f -o "$out_path"
)
echo "$out_path"
