#!/bin/sh
# Build a Fedora/RHEL .rpm package from the press toolchain binaries.
#
# Usage: .github/scripts/build-rpm.sh <bin-dir> <version> [output.rpm]
# Needs `rpmbuild` (Fedora: dnf install rpm-build).
set -eu

if [ "$#" -lt 2 ] || [ "$#" -gt 3 ]; then
    echo "usage: $0 <bin-dir> <version> [output.rpm]" >&2
    exit 2
fi

bin_dir=$(cd "$1" && pwd)
version=$2

script_dir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
repo_root=$(CDPATH= cd -- "$script_dir/../.." && pwd)
asset_dir=${PRESS_ASSET_DIR:-$repo_root/assets}

case "$(uname -m)" in
    x86_64 | amd64) arch=x86_64 ;;
    aarch64 | arm64) arch=aarch64 ;;
    *)
        echo "error: no RPM architecture for $(uname -m)" >&2
        exit 1
        ;;
esac

# RPM rejects a leading letter in Version and does not allow '-'.
case "$version" in
    [0-9]*) ;;
    *)
        echo "error: version '$version' must start with a digit" >&2
        exit 1
        ;;
esac
rpm_version=$(printf '%s' "$version" | tr '-' '_')

out_rpm=${3:-"presslang-${version}-1.${arch}.rpm"}
case "$out_rpm" in
    /*) out_path=$out_rpm ;;
    *) out_path=$(pwd)/$out_rpm ;;
esac

if ! command -v rpmbuild >/dev/null 2>&1; then
    echo "error: rpmbuild not found (Fedora: dnf install rpm-build)" >&2
    exit 1
fi
for asset in press.xml press.svg rhoplugin.svg rho-list.svg; do
    if [ ! -f "$asset_dir/$asset" ]; then
        echo "error: $asset_dir/$asset not found" >&2
        exit 1
    fi
done

top=$(mktemp -d)
trap 'rm -rf "$top"' EXIT
mkdir -p "$top/BUILD" "$top/RPMS" "$top/SOURCES" "$top/SPECS" "$top/SRPMS"

cat > "$top/SPECS/presslang.spec" <<EOF
Name: presslang
Version: ${rpm_version}
Release: 1
Summary: Press language compiler and rho tool
License: MIT
URL: https://github.com/jason/press
BuildArch: ${arch}
AutoReqProv: no
Requires: llvm21-libs

%description
The Press language compiler (presslang), the rho build and package tool, the
press_wasm_compiler and wasm_frontend_default build-time WASM tools, the
press-window host, and their runtime support. The package also registers the
.pressl, .Rhoplugin and rho.list file types and installs the Press icons for
them.

%install
install -Dm755 %{bin_dir}/presslang %{buildroot}/usr/bin/presslang
install -Dm755 %{bin_dir}/rho %{buildroot}/usr/bin/rho
install -Dm755 %{bin_dir}/press_wasm_compiler %{buildroot}/usr/bin/press_wasm_compiler
install -Dm755 %{bin_dir}/wasm_frontend_default %{buildroot}/usr/bin/wasm_frontend_default
install -Dm755 %{bin_dir}/press-window %{buildroot}/usr/bin/press-window
install -Dm644 %{asset_dir}/press.xml %{buildroot}/usr/share/mime/packages/press.xml
install -Dm644 %{asset_dir}/press.svg %{buildroot}/usr/share/icons/hicolor/scalable/mimetypes/text-x-pressl.svg
install -Dm644 %{asset_dir}/rhoplugin.svg %{buildroot}/usr/share/icons/hicolor/scalable/mimetypes/application-x-rhoplugin.svg
install -Dm644 %{asset_dir}/rho-list.svg %{buildroot}/usr/share/icons/hicolor/scalable/mimetypes/text-x-rho-list.svg

%post
if command -v update-mime-database >/dev/null 2>&1; then
    update-mime-database /usr/share/mime >/dev/null 2>&1 || :
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1 && [ -f /usr/share/icons/hicolor/index.theme ]; then
    gtk-update-icon-cache -q -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || :
fi

%postun
if command -v update-mime-database >/dev/null 2>&1; then
    update-mime-database /usr/share/mime >/dev/null 2>&1 || :
fi
if command -v gtk-update-icon-cache >/dev/null 2>&1 && [ -f /usr/share/icons/hicolor/index.theme ]; then
    gtk-update-icon-cache -q -f -t /usr/share/icons/hicolor >/dev/null 2>&1 || :
fi

%files
/usr/bin/presslang
/usr/bin/rho
/usr/bin/press_wasm_compiler
/usr/bin/wasm_frontend_default
/usr/bin/press-window
/usr/share/mime/packages/press.xml
/usr/share/icons/hicolor/scalable/mimetypes/text-x-pressl.svg
/usr/share/icons/hicolor/scalable/mimetypes/application-x-rhoplugin.svg
/usr/share/icons/hicolor/scalable/mimetypes/text-x-rho-list.svg
EOF

rpmbuild -bb \
    --define "_topdir $top" \
    --define "bin_dir $bin_dir" \
    --define "asset_dir $asset_dir" \
    "$top/SPECS/presslang.spec"

built=$(find "$top/RPMS" -name '*.rpm' | head -n 1)
if [ -z "$built" ]; then
    echo "error: rpmbuild produced no package" >&2
    exit 1
fi
cp "$built" "$out_path"
echo "$out_path"
