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
press-window host, and their runtime support.

%install
install -Dm755 %{bin_dir}/presslang %{buildroot}/usr/bin/presslang
install -Dm755 %{bin_dir}/rho %{buildroot}/usr/bin/rho
install -Dm755 %{bin_dir}/press_wasm_compiler %{buildroot}/usr/bin/press_wasm_compiler
install -Dm755 %{bin_dir}/wasm_frontend_default %{buildroot}/usr/bin/wasm_frontend_default
install -Dm755 %{bin_dir}/press-window %{buildroot}/usr/bin/press-window

%files
/usr/bin/presslang
/usr/bin/rho
/usr/bin/press_wasm_compiler
/usr/bin/wasm_frontend_default
/usr/bin/press-window
EOF

rpmbuild -bb \
    --define "_topdir $top" \
    --define "bin_dir $bin_dir" \
    "$top/SPECS/presslang.spec"

built=$(find "$top/RPMS" -name '*.rpm' | head -n 1)
if [ -z "$built" ]; then
    echo "error: rpmbuild produced no package" >&2
    exit 1
fi
cp "$built" "$out_path"
echo "$out_path"
