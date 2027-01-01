#!/usr/bin/env bash
# DEVELOPER BUILD SCRIPT ONLY. This is not the official install path.
# Normal users install from GitHub releases (deb, rpm, pacman package, or the
# Linux .tar.gz archive). CI uses the release packages and `rho CI`.
# The official install path is documented in README.md.
#
# Install presslang and rho (the TUI app) from source.
#
# Supported systems: Linux (x86_64, aarch64, i686), macOS (x86_64, arm64) and
# Windows x86_64 (Git Bash / MSYS2). The build uses the current OS and machine
# and the version from Cargo.toml (plus the short git commit when available).
#
# Steps:
#   1. Print the status of every dependency before installation.
#   2. Install the missing dependencies (rustup, LLVM 21, lld, a C linker, git
#      and curl/wget). A missing rustup is installed into a temporary home.
#   3. Build presslang, rho, the companion WASM compiler tools and the
#      press-window host for this platform.
#   4. Install rho (the TUI app), presslang, press_wasm_compiler,
#      wasm_frontend_default and press-window into $PREFIX/bin
#      (default: $HOME/.local/bin). On Linux, also install the Press icons
#      and the .pressl, .Rhoplugin and rho.list MIME types so file managers
#      show those files with the Press icons.
#   5. Remove every dependency this script installed that did not exist
#      before. Dependencies that existed before are left unchanged.
#
# Usage: ./install.sh [--keep-deps]
#
# Environment:
#   PREFIX              install prefix (default: $HOME/.local)
#   KEEP_DEPS=1         keep the dependencies installed by this script
#   LLVM_SYS_211_PREFIX directory that holds LLVM 21 (auto-detected)
#   PRESS_VERSION       version string (default: Cargo.toml version + git commit)
set -eu

cd "$(dirname "$0")"

usage() {
    cat <<'EOF'
Usage: ./install.sh [--keep-deps]

  --keep-deps   keep dependencies and temporary tools installed by this script
  -h, --help    show this help

Environment:
  PREFIX              install prefix (default: $HOME/.local)
  KEEP_DEPS=1         same as --keep-deps
  LLVM_SYS_211_PREFIX directory that holds LLVM 21 (auto-detected)
  PRESS_VERSION       override the version string
EOF
}

keep_deps="${KEEP_DEPS:-0}"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --keep-deps) keep_deps=1 ;;
        -h|--help) usage; exit 0 ;;
        *)
            echo "error: unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

say() { printf '%s\n' "$*"; }
warn() { printf 'warning: %s\n' "$*" >&2; }
have_cmd() { command -v "$1" >/dev/null 2>&1; }

# ---------------------------------------------------------------------------
# Platform: OS, machine and Rust target triple
# ---------------------------------------------------------------------------
kernel=$(uname -s)
raw_arch=$(uname -m)

case "$kernel" in
    Linux*) os=linux ;;
    Darwin*) os=macos ;;
    MINGW*|MSYS*|CYGWIN*) os=windows ;;
    *)
        echo "error: unsupported operating system: $kernel" >&2
        exit 1
        ;;
esac

case "$raw_arch" in
    x86_64|amd64) arch=x86_64 ;;
    aarch64|arm64) arch=aarch64 ;;
    i386|i486|i586|i686|x86) arch=i686 ;;
    *)
        echo "error: unsupported machine: $raw_arch" >&2
        exit 1
        ;;
esac

case "$os" in
    linux)
        triple="$arch-unknown-linux-gnu"
        ;;
    macos)
        if [ "$arch" = i686 ]; then
            echo "error: 32-bit macOS is not supported" >&2
            exit 1
        fi
        triple="$arch-apple-darwin"
        ;;
    windows)
        triple="$arch-pc-windows-msvc"
        ;;
esac

if [ "$os" = windows ]; then
    msvc_component=Microsoft.VisualStudio.Component.VC.Tools.x86.x64
    [ "$arch" = aarch64 ] && msvc_component=Microsoft.VisualStudio.Component.VC.Tools.ARM64
fi

# ---------------------------------------------------------------------------
# Helpers
# ---------------------------------------------------------------------------
WORK_DIR=$(mktemp -d)
REMOVE_FILE="$WORK_DIR/remove.list"
: > "$REMOVE_FILE"
cleanup_done=0
BEFORE_REPORT=""
DEP_ADDED=""
DEP_PRESENT=""

to_win_path() {
    if [ "$os" = windows ] && have_cmd cygpath; then
        cygpath -m "$1"
    else
        printf '%s\n' "$1"
    fi
}

from_win_path() {
    case "$1" in
        [A-Za-z]:*)
            if have_cmd cygpath; then
                cygpath -u "$1" 2>/dev/null || printf '%s\n' "$1"
            else
                printf '%s\n' "$1"
            fi
            ;;
        *)
            printf '%s\n' "$1"
            ;;
    esac
}

run_root() {
    if [ "$os" = windows ] || [ "$(id -u)" -eq 0 ]; then
        "$@"
    elif have_cmd sudo; then
        sudo "$@"
    else
        echo "error: need root or sudo to run: $*" >&2
        return 1
    fi
}

fetch() { # url out-file
    if have_cmd curl; then
        curl -fsSL -o "$2" "$1"
    elif have_cmd wget; then
        wget -q -O "$2" "$1"
    else
        echo "error: curl or wget is needed to download $1" >&2
        return 1
    fi
}

record_remove() { printf '%s\n' "$*" >> "$REMOVE_FILE"; }
dep_added() { DEP_ADDED="${DEP_ADDED}${DEP_ADDED:+, }$1"; }

dep() { # name state detail
    local name=$1 state=$2 detail=${3:-}
    if [ "$state" = ok ]; then
        printf '  [present] %-12s %s\n' "$name" "$detail"
        DEP_PRESENT="${DEP_PRESENT}${DEP_PRESENT:+, }$name"
    else
        printf '  [missing] %-12s %s\n' "$name" "$detail"
    fi
    if [ -n "$detail" ]; then
        BEFORE_REPORT="${BEFORE_REPORT}  $name: $state ($detail)
"
    else
        BEFORE_REPORT="${BEFORE_REPORT}  $name: $state
"
    fi
}

# ---------------------------------------------------------------------------
# Package managers
# ---------------------------------------------------------------------------
pm=""
pm_ready=0
pm_before_file="$WORK_DIR/pm.before"
apt_updated=0

detect_pm() {
    pm=""
    if [ "$os" = linux ]; then
        if have_cmd apt-get; then pm=apt
        elif have_cmd dnf; then pm=dnf
        elif have_cmd pacman; then pm=pacman
        elif have_cmd zypper; then pm=zypper
        fi
    elif [ "$os" = macos ]; then
        if have_cmd brew; then pm=brew; fi
    fi
}
detect_pm

pm_installed_list() {
    case "$pm" in
        apt)
            dpkg-query -W -f='${Package}\t${Status}\n' 2>/dev/null |
                awk -F'\t' '$2 == "install ok installed" {print $1}'
            ;;
        dnf|zypper) rpm -qa --qf '%{NAME}\n' 2>/dev/null ;;
        pacman) pacman -Qq 2>/dev/null ;;
        brew) brew list --formula 2>/dev/null ;;
    esac
}

pkg_present() {
    local pkg=$1
    case "$pm" in
        apt)
            [ "$(dpkg-query -W -f='${Status}' "$pkg" 2>/dev/null || true)" = \
              "install ok installed" ]
            ;;
        dnf|zypper) rpm -q "$pkg" >/dev/null 2>&1 ;;
        pacman) pacman -Q "$pkg" >/dev/null 2>&1 ;;
        brew) brew list --versions "$pkg" >/dev/null 2>&1 ;;
        *) return 1 ;;
    esac
}

install_brew() {
    say "installing Homebrew ..."
    NONINTERACTIVE=1 /bin/bash -c \
        "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/install.sh)"
    if [ -x /opt/homebrew/bin/brew ]; then
        eval "$(/opt/homebrew/bin/brew shellenv)"
    elif [ -x /usr/local/bin/brew ]; then
        eval "$(/usr/local/bin/brew shellenv)"
    fi
    if ! have_cmd brew; then
        echo "error: Homebrew installation failed" >&2
        return 1
    fi
    record_remove brew-self
}

prepare_pm() {
    if [ "$pm_ready" = 1 ]; then
        return 0
    fi
    if [ "$os" = macos ] && ! have_cmd brew; then
        install_brew || return 1
    fi
    detect_pm
    if [ -z "$pm" ]; then
        echo "error: no supported package manager found" >&2
        return 1
    fi
    # Snapshot before the first install so cleanup removes only new packages.
    pm_installed_list | LC_ALL=C sort > "$pm_before_file"
    pm_ready=1
}

pm_install_tracked() {
    prepare_pm || return 1
    local pkg
    for pkg in "$@"; do
        if pkg_present "$pkg"; then
            continue
        fi
        say "installing $pkg ($pm) ..."
        case "$pm" in
            apt)
                if [ "$apt_updated" = 0 ]; then
                    run_root apt-get update -qq || return 1
                    apt_updated=1
                fi
                run_root apt-get install -y "$pkg" >/dev/null || return 1
                ;;
            dnf) run_root dnf install -y "$pkg" >/dev/null || return 1 ;;
            pacman) run_root pacman -S --noconfirm "$pkg" >/dev/null || return 1 ;;
            zypper) run_root zypper --non-interactive install "$pkg" >/dev/null || return 1 ;;
            brew) brew install "$pkg" >/dev/null || return 1 ;;
        esac
    done
}

# ---------------------------------------------------------------------------
# Dependency checks
# ---------------------------------------------------------------------------
had_downloader=0
had_git=0
had_rustup=0
had_llvm=0
had_lld=0
had_cc=0
llvm_prefix=""
git_detail=""
rustup_detail=""
cc_detail=""

llvm_prefix_check() {
    local p=$1 cfg
    p=$(from_win_path "$p")
    if [ "$os" = windows ]; then
        cfg="$p/bin/llvm-config.exe"
    else
        cfg="$p/bin/llvm-config"
    fi
    [ -x "$cfg" ] && "$cfg" --version 2>/dev/null | grep -q '^21\.'
}

find_llvm_prefix() {
    local cand cand_list conf prefix d
    if [ -n "${LLVM_SYS_211_PREFIX:-}" ]; then
        cand=$(from_win_path "$LLVM_SYS_211_PREFIX")
        if llvm_prefix_check "$cand"; then
            printf '%s\n' "$cand"
            return 0
        fi
    fi

    cand_list=""
    case "$os" in
        linux)
            cand_list="/usr/lib/llvm-21 /usr/lib/llvm21 /usr/lib64/llvm21 /usr/local/lib/llvm-21"
            ;;
        macos)
            cand_list="/opt/homebrew/opt/llvm@21 /usr/local/opt/llvm@21"
            if have_cmd brew; then
                cand=$(brew --prefix llvm@21 2>/dev/null || true)
                [ -n "$cand" ] && cand_list="$cand_list $cand"
            fi
            ;;
        windows)
            cand_list="/c/LLVM21/llvm-21.1.8-windows-amd64-msvc17-msvcrt"
            if [ -d "$WORK_DIR/llvm" ]; then
                for d in "$WORK_DIR"/llvm/* "$WORK_DIR"/llvm; do
                    if llvm_prefix_check "$d"; then
                        printf '%s\n' "$d"
                        return 0
                    fi
                done
            fi
            ;;
    esac
    for cand in $cand_list; do
        if [ -n "$cand" ] && llvm_prefix_check "$cand"; then
            printf '%s\n' "$cand"
            return 0
        fi
    done

    for conf in llvm-config-21 llvm-config21 llvm-config; do
        if have_cmd "$conf" && "$conf" --version 2>/dev/null | grep -q '^21\.'; then
            prefix=$("$conf" --prefix 2>/dev/null || true)
            if [ -n "$prefix" ] && llvm_prefix_check "$prefix"; then
                printf '%s\n' "$prefix"
                return 0
            fi
        fi
    done
    return 0
}

lld_path() {
    local d
    if [ "$os" = windows ]; then
        if [ -n "$llvm_prefix" ] && [ -x "$llvm_prefix/bin/lld-link.exe" ]; then
            printf '%s\n' "$llvm_prefix/bin/lld-link.exe"
            return 0
        fi
        if [ -n "$llvm_prefix" ] && [ -x "$llvm_prefix/bin/ld.lld.exe" ]; then
            printf '%s\n' "$llvm_prefix/bin/ld.lld.exe"
            return 0
        fi
        return 0
    fi
    if have_cmd ld.lld; then
        command -v ld.lld
        return 0
    fi
    if [ "$os" = macos ] && have_cmd ld64.lld; then
        command -v ld64.lld
        return 0
    fi
    if [ -n "$llvm_prefix" ]; then
        if [ -x "$llvm_prefix/bin/ld.lld" ]; then
            printf '%s\n' "$llvm_prefix/bin/ld.lld"
            return 0
        fi
        if [ -x "$llvm_prefix/bin/ld64.lld" ]; then
            printf '%s\n' "$llvm_prefix/bin/ld64.lld"
            return 0
        fi
    fi
    for d in /usr/lib/llvm-21/bin /usr/lib/llvm21/bin /usr/lib64/llvm21/bin \
        /usr/local/opt/llvm/bin /opt/homebrew/bin; do
        if [ -x "$d/ld.lld" ]; then
            printf '%s\n' "$d/ld.lld"
            return 0
        fi
        if [ -x "$d/ld64.lld" ]; then
            printf '%s\n' "$d/ld64.lld"
            return 0
        fi
    done
    return 0
}

has_cc() {
    if [ "$os" = windows ]; then
        if have_cmd cl.exe || have_cmd link.exe; then
            return 0
        fi
        local vswhere="/c/Program Files (x86)/Microsoft Visual Studio/Installer/vswhere.exe"
        [ -x "$vswhere" ] || return 1
        "$vswhere" -latest -products '*' -requires "$msvc_component" \
            -property installationPath 2>/dev/null | grep -q .
        return $?
    fi
    have_cmd cc || have_cmd gcc || have_cmd clang
}

check_dependencies() {
    say "Platform: $os, machine: $arch, target: $triple"
    say
    say "== Dependency status before installation =="

    if have_cmd curl; then
        had_downloader=1
        dep downloader ok "curl"
    elif have_cmd wget; then
        had_downloader=1
        dep downloader ok "wget"
    else
        dep downloader missing "curl or wget"
    fi

    if have_cmd git; then
        had_git=1
        git_detail=$(git --version 2>/dev/null || true)
        dep git ok "$git_detail"
    else
        dep git missing "git"
    fi

    if have_cmd rustup && have_cmd cargo; then
        had_rustup=1
        rustup_detail=$(rustup --version 2>/dev/null | head -n 1 || true)
        [ -n "$rustup_detail" ] || rustup_detail="rustup"
        dep rustup ok "$rustup_detail"
    elif have_cmd cargo; then
        dep rustup missing "cargo found, rustup missing"
    else
        dep rustup missing "rustup not found"
    fi

    llvm_prefix=$(find_llvm_prefix || true)
    if [ -n "$llvm_prefix" ]; then
        had_llvm=1
        dep "LLVM 21" ok "$llvm_prefix"
    else
        dep "LLVM 21" missing "LLVM 21 development files not found"
    fi

    lld_found=$(lld_path || true)
    if [ -n "$lld_found" ]; then
        had_lld=1
        dep lld ok "$lld_found"
    else
        dep lld missing "ld.lld not found"
    fi

    if has_cc; then
        had_cc=1
        if [ "$os" = windows ]; then
            cc_detail="MSVC linker"
        elif have_cmd cc; then
            cc_detail=$(command -v cc)
        elif have_cmd gcc; then
            cc_detail=$(command -v gcc)
        else
            cc_detail=$(command -v clang)
        fi
        dep "C linker" ok "$cc_detail"
    else
        dep "C linker" missing "C compiler/linker not found"
    fi
}

# ---------------------------------------------------------------------------
# Dependency installation
# ---------------------------------------------------------------------------
ensure_downloader_dep() {
    if [ "$had_downloader" = 1 ]; then
        return 0
    fi
    dep_added "curl/wget"
    if [ "$os" = windows ]; then
        echo "error: curl or wget is required to download the other dependencies" >&2
        return 1
    fi
    prepare_pm || return 1
    pm_install_tracked curl curl || return 1
    if ! have_cmd curl && ! have_cmd wget; then
        echo "error: could not install curl" >&2
        return 1
    fi
}

ensure_git_dep() {
    if [ "$had_git" = 1 ]; then
        return 0
    fi
    dep_added git
    if [ "$os" = windows ]; then
        if have_cmd winget; then
            say "installing Git (winget) ..."
            winget install --id Git.Git --silent --accept-package-agreements \
                --accept-source-agreements >/dev/null || return 1
            record_remove winget Git.Git
            return 0
        fi
        echo "error: git not found; run install.sh from Git Bash" >&2
        return 1
    fi
    prepare_pm || return 1
    pm_install_tracked git || return 1
}

ensure_cc_dep() {
    if [ "$had_cc" = 1 ]; then
        return 0
    fi
    dep_added "C linker"
    case "$os" in
        linux)
            prepare_pm || return 1
            case "$pm" in
                apt) pm_install_tracked build-essential || return 1 ;;
                dnf) pm_install_tracked gcc gcc-c++ || return 1 ;;
                pacman) pm_install_tracked gcc || return 1 ;;
                zypper) pm_install_tracked gcc gcc-c++ || return 1 ;;
            esac
            ;;
        macos)
            echo "error: clang is missing; install the Xcode Command Line Tools with: xcode-select --install" >&2
            return 1
            ;;
        windows)
            if have_cmd winget; then
                say "installing Visual Studio Build Tools (winget) ..."
                winget install --id Microsoft.VisualStudio.2022.BuildTools --silent \
                    --accept-package-agreements --accept-source-agreements \
                    --override "--quiet --wait --norestart --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended" \
                    >/dev/null || return 1
                record_remove winget Microsoft.VisualStudio.2022.BuildTools
            else
                echo "error: MSVC linker not found; install Visual Studio Build Tools with the C++ workload" >&2
                return 1
            fi
            ;;
    esac
    if ! has_cc; then
        echo "error: C compiler/linker installation failed" >&2
        return 1
    fi
}

ensure_llvm_dep() {
    if [ "$had_llvm" = 1 ]; then
        return 0
    fi
    dep_added "LLVM 21"
    case "$os" in
        linux)
            prepare_pm || return 1
            case "$pm" in
                apt)
                    say "installing LLVM 21 (apt) ..."
                    llvm_sh="./llvm.sh"
                    if [ ! -f "$llvm_sh" ]; then
                        llvm_sh="$WORK_DIR/llvm.sh"
                        fetch https://apt.llvm.org/llvm.sh "$llvm_sh" || return 1
                    fi
                    gpg=/etc/apt/trusted.gpg.d/apt.llvm.org.asc
                    if [ ! -f "$gpg" ]; then
                        record_remove rmfile "$gpg"
                    fi
                    ls /etc/apt/sources.list.d 2>/dev/null | LC_ALL=C sort \
                        > "$WORK_DIR/apt-sources.before" || true
                    run_root sh "$llvm_sh" 21 >/dev/null || return 1
                    ls /etc/apt/sources.list.d 2>/dev/null | LC_ALL=C sort \
                        > "$WORK_DIR/apt-sources.after" || true
                    comm -13 "$WORK_DIR/apt-sources.before" "$WORK_DIR/apt-sources.after" \
                        > "$WORK_DIR/apt-sources.new" 2>/dev/null || true
                    while IFS= read -r f; do
                        [ -n "$f" ] || continue
                        case "$f" in
                            *llvm*) record_remove rmfile "/etc/apt/sources.list.d/$f" ;;
                        esac
                    done < "$WORK_DIR/apt-sources.new"
                    apt_updated=1
                    pm_install_tracked llvm-21-dev libpolly-21-dev \
                        zlib1g-dev libffi-dev libxml2-dev || return 1
                    ;;
                dnf)
                    pm_install_tracked llvm21-devel lld zlib-devel \
                        libxml2-devel libffi-devel || return 1
                    ;;
                pacman)
                    pm_install_tracked llvm21 lld || return 1
                    ;;
                zypper)
                    pm_install_tracked llvm21-devel lld zlib-devel \
                        libxml2-devel libffi-devel || return 1
                    ;;
            esac
            ;;
        macos)
            prepare_pm || return 1
            pm_install_tracked llvm@21 lld || return 1
            ;;
        windows)
            if [ "$arch" != x86_64 ]; then
                echo "error: the prebuilt LLVM 21 for Windows is only for x86_64; set LLVM_SYS_211_PREFIX to an LLVM 21 for $arch" >&2
                return 1
            fi
            asset=llvm-21.1.8-windows-amd64-msvc17-msvcrt.7z
            url="https://github.com/c3lang/win-llvm/releases/download/llvm_21_1_8/$asset"
            say "downloading LLVM 21 for Windows ..."
            fetch "$url" "$WORK_DIR/$asset" || return 1
            mkdir -p "$WORK_DIR/llvm"
            extractor=""
            for exe in 7z 7za "/c/Program Files/7-Zip/7z.exe"; do
                if have_cmd "$exe" || [ -x "$exe" ]; then
                    extractor="$exe"
                    break
                fi
            done
            if [ -n "$extractor" ]; then
                "$extractor" x -y "-o$(to_win_path "$WORK_DIR/llvm")" \
                    "$(to_win_path "$WORK_DIR/$asset")" >/dev/null || return 1
            elif [ -x /c/Windows/System32/tar.exe ]; then
                /c/Windows/System32/tar.exe -xf "$WORK_DIR/$asset" \
                    -C "$WORK_DIR/llvm" || return 1
            else
                echo "error: 7z or bsdtar is needed to extract LLVM 21" >&2
                return 1
            fi
            ;;
    esac
    llvm_prefix=$(find_llvm_prefix || true)
    if [ -z "$llvm_prefix" ]; then
        echo "error: LLVM 21 was not found after installation; set LLVM_SYS_211_PREFIX" >&2
        return 1
    fi
}

ensure_lld_dep() {
    if [ "$had_lld" = 1 ]; then
        return 0
    fi
    dep_added lld
    case "$os" in
        linux)
            prepare_pm || return 1
            case "$pm" in
                apt)
                    pm_install_tracked lld-21 || pm_install_tracked lld || true
                    ;;
                dnf|pacman|zypper)
                    pm_install_tracked lld || true
                    ;;
            esac
            ;;
        macos)
            prepare_pm || return 1
            pm_install_tracked lld || true
            ;;
        windows)
            warn "lld not found in the LLVM 21 package; rho build needs lld-link.exe"
            ;;
    esac
    if [ -z "$(lld_path || true)" ]; then
        warn "ld.lld is still missing; the TUI installs, but rho build needs lld"
    fi
}

ensure_rustup_dep() {
    local channel rustup_arch
    channel=$(sed -n 's/^channel = "\(.*\)"/\1/p' rust-toolchain.toml | head -n 1)
    [ -n "$channel" ] || channel=stable

    if [ "$had_rustup" = 1 ]; then
        if (cd / && rustup toolchain list 2>/dev/null | grep -q "^${channel}"); then
            return 0
        fi
        say "installing Rust toolchain $channel with rustup ..."
        dep_added "Rust toolchain $channel"
        if ! (cd / && rustup toolchain install "$channel" --profile minimal >/dev/null); then
            echo "error: could not install Rust toolchain $channel" >&2
            return 1
        fi
        record_remove rustup-toolchain "$channel"
        return 0
    fi

    # rustup is missing: install rustup and the toolchain in a temporary home.
    dep_added rustup
    local rustup_home_posix="$WORK_DIR/rustup-home"
    local cargo_home_posix="$WORK_DIR/cargo-home"
    mkdir -p "$rustup_home_posix" "$cargo_home_posix"
    say "installing rustup and Rust $channel in a temporary home ..."

    if [ "$os" = windows ]; then
        case "$arch" in
            x86_64) rustup_arch=x86_64 ;;
            aarch64) rustup_arch=aarch64 ;;
            i686) rustup_arch=i686 ;;
        esac
        fetch "https://win.rustup.rs/$rustup_arch" "$WORK_DIR/rustup-init.exe" || return 1
        RUSTUP_HOME=$(to_win_path "$rustup_home_posix")
        CARGO_HOME=$(to_win_path "$cargo_home_posix")
        export RUSTUP_HOME CARGO_HOME
        "$WORK_DIR/rustup-init.exe" -y --no-modify-path --profile minimal \
            --default-toolchain "$channel" >/dev/null || return 1
    else
        export RUSTUP_HOME="$rustup_home_posix"
        export CARGO_HOME="$cargo_home_posix"
        fetch https://sh.rustup.rs "$WORK_DIR/rustup-init.sh" || return 1
        sh "$WORK_DIR/rustup-init.sh" -y --no-modify-path --profile minimal \
            --default-toolchain "$channel" >/dev/null || return 1
    fi
    export PATH="$cargo_home_posix/bin:$PATH"
    if ! have_cmd cargo; then
        echo "error: rustup installation failed" >&2
        return 1
    fi
}

# ---------------------------------------------------------------------------
# Build and install the TUI app
# ---------------------------------------------------------------------------
install_file() {
    local src=$1 dst=$2 dir
    dir=$(dirname "$dst")
    if mkdir -p "$dir" 2>/dev/null && [ -w "$dir" ] &&
        { [ ! -e "$dst" ] || [ -w "$dst" ]; }; then
        cp "$src" "$dst" && chmod 755 "$dst"
    elif [ "$os" != windows ] && have_cmd sudo; then
        sudo mkdir -p "$dir" && sudo cp "$src" "$dst" && sudo chmod 755 "$dst"
    else
        cp "$src" "$dst" && chmod 755 "$dst"
    fi
}

install_data() {
    local src=$1 dst=$2 dir
    dir=$(dirname "$dst")
    if mkdir -p "$dir" 2>/dev/null && [ -w "$dir" ] &&
        { [ ! -e "$dst" ] || [ -w "$dst" ]; }; then
        cp "$src" "$dst" && chmod 644 "$dst"
    elif [ "$os" != windows ] && have_cmd sudo; then
        sudo mkdir -p "$dir" && sudo cp "$src" "$dst" && sudo chmod 644 "$dst"
    else
        cp "$src" "$dst" && chmod 644 "$dst"
    fi
}

build_and_install() {
    local version short ext bin src dst prefix bin_dir bins
    version="${PRESS_VERSION:-}"
    if [ -z "$version" ]; then
        version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -n 1)
    fi
    if [ -z "$version" ]; then
        echo "error: could not read version from Cargo.toml" >&2
        return 1
    fi
    if have_cmd git; then
        short=$(git rev-parse --short HEAD 2>/dev/null || true)
        [ -n "$short" ] && version="${version}+git${short}"
    fi

    if [ "$os" = windows ]; then
        LLVM_SYS_211_PREFIX=$(to_win_path "$llvm_prefix")
    else
        LLVM_SYS_211_PREFIX="$llvm_prefix"
    fi
    export LLVM_SYS_211_PREFIX
    export PATH="$llvm_prefix/bin:$PATH"

    say
    say "== Building presslang, rho and tools $version for $triple =="
    cargo build --release --bin presslang --bin rho \
        --bin press_wasm_compiler --bin wasm_frontend_default
    cargo build --release -p press-window

    ext=""
    [ "$os" = windows ] && ext=".exe"
    bins="presslang rho press_wasm_compiler wasm_frontend_default press-window"
    for bin in $bins; do
        if [ ! -f "target/release/$bin$ext" ]; then
            echo "error: target/release/$bin$ext was not built" >&2
            return 1
        fi
    done

    prefix="${PREFIX:-$HOME/.local}"
    bin_dir="$prefix/bin"
    say
    say "== Installing into $bin_dir =="
    for bin in $bins; do
        src="target/release/$bin$ext"
        dst="$bin_dir/$bin$ext"
        install_file "$src" "$dst" || return 1
        say "  installed $dst"
    done
    if [ "$os" = linux ] && [ -f assets/press.xml ] &&
        [ -f assets/press.svg ] && [ -f assets/rhoplugin.svg ] &&
        [ -f assets/rho-list.svg ]; then
        mime_dir="$prefix/share/mime"
        icon_dir="$prefix/share/icons/hicolor"
        install_data assets/press.xml "$mime_dir/packages/press.xml" || return 1
        say "  installed $mime_dir/packages/press.xml"
        install_data assets/press.svg \
            "$icon_dir/scalable/mimetypes/text-x-pressl.svg" || return 1
        say "  installed $icon_dir/scalable/mimetypes/text-x-pressl.svg"
        install_data assets/rhoplugin.svg \
            "$icon_dir/scalable/mimetypes/application-x-rhoplugin.svg" || return 1
        say "  installed $icon_dir/scalable/mimetypes/application-x-rhoplugin.svg"
        install_data assets/rho-list.svg \
            "$icon_dir/scalable/mimetypes/text-x-rho-list.svg" || return 1
        say "  installed $icon_dir/scalable/mimetypes/text-x-rho-list.svg"
        if have_cmd update-mime-database; then
            update-mime-database "$mime_dir" >/dev/null 2>&1 ||
                warn "could not refresh the MIME database in $mime_dir"
        fi
        # Keep the new text types openable in the same text editor as .txt.
        if have_cmd xdg-mime; then
            editor=$(xdg-mime query default text/plain 2>/dev/null || true)
            if [ -n "$editor" ]; then
                xdg-mime default "$editor" text/x-pressl >/dev/null 2>&1 || true
                xdg-mime default "$editor" text/x-rho-list >/dev/null 2>&1 || true
            fi
        fi
        if have_cmd gtk-update-icon-cache && [ -f "$icon_dir/index.theme" ]; then
            gtk-update-icon-cache -q -f -t "$icon_dir" >/dev/null 2>&1 ||
                warn "could not refresh the icon cache in $icon_dir"
        fi
    fi
    case ":$PATH:" in
        *":$bin_dir:"*) ;;
        *)
            say "note: add $bin_dir to your PATH to run rho:"
            say "  export PATH=\"$bin_dir:\$PATH\""
            ;;
    esac
    say "version: $version ($triple)"
    say "rho is the TUI app: run 'rho' to start it."
}

# ---------------------------------------------------------------------------
# Cleanup: remove only dependencies that did not exist before
# ---------------------------------------------------------------------------
cleanup_dependencies() {
    if [ "$cleanup_done" = 1 ]; then
        return 0
    fi
    cleanup_done=1
    if [ "$keep_deps" = 1 ]; then
        say
        say "== Dependencies kept (--keep-deps) =="
        [ -d "$WORK_DIR" ] && say "  temporary tools: $WORK_DIR"
        return 0
    fi

    if [ "$pm_ready" = 1 ] && [ -f "$pm_before_file" ]; then
        pm_installed_list | LC_ALL=C sort > "$WORK_DIR/pm.after" || true
        comm -13 "$pm_before_file" "$WORK_DIR/pm.after" > "$WORK_DIR/pm.new" 2>/dev/null || true
        new_pkgs=$(tr '\n' ' ' < "$WORK_DIR/pm.new" | sed 's/ *$//')
        if [ -n "$new_pkgs" ]; then
            say
            say "== Removing packages installed by this script ($pm) =="
            say "  $new_pkgs"
            case "$pm" in
                apt)
                    run_root apt-get purge -y $new_pkgs >/dev/null 2>&1 ||
                        for p in $new_pkgs; do
                            run_root apt-get purge -y "$p" >/dev/null 2>&1 ||
                                warn "could not remove $p"
                        done
                    ;;
                dnf)
                    run_root dnf remove -y $new_pkgs >/dev/null 2>&1 ||
                        warn "could not remove some packages: $new_pkgs"
                    ;;
                pacman)
                    run_root pacman -R --noconfirm $new_pkgs >/dev/null 2>&1 ||
                        warn "could not remove some packages: $new_pkgs"
                    ;;
                zypper)
                    run_root zypper --non-interactive remove $new_pkgs >/dev/null 2>&1 ||
                        warn "could not remove some packages: $new_pkgs"
                    ;;
                brew)
                    brew uninstall $new_pkgs >/dev/null 2>&1 ||
                        for f in $new_pkgs; do
                            brew uninstall "$f" >/dev/null 2>&1 ||
                                warn "could not remove $f"
                        done
                    ;;
            esac
        fi
    fi

    if [ -f "$REMOVE_FILE" ]; then
        while IFS=' ' read -r kind arg; do
            [ -n "${kind:-}" ] || continue
            case "$kind" in
                rustup-toolchain)
                    say "  removing Rust toolchain ${arg:-} ..."
                    (cd / && rustup toolchain uninstall "$arg" >/dev/null 2>&1) ||
                        warn "could not remove Rust toolchain $arg"
                    ;;
                winget)
                    say "  removing ${arg:-} (winget) ..."
                    winget uninstall --id "$arg" --silent --accept-source-agreements \
                        >/dev/null 2>&1 || warn "could not remove $arg"
                    ;;
                rmfile)
                    say "  removing ${arg:-} ..."
                    run_root rm -f "$arg" >/dev/null 2>&1 ||
                        warn "could not remove $arg"
                    ;;
                brew-self)
                    say "  removing Homebrew installed by this script ..."
                    if [ "$os" = macos ] && have_cmd curl; then
                        NONINTERACTIVE=1 /bin/bash -c \
                            "$(curl -fsSL https://raw.githubusercontent.com/Homebrew/install/HEAD/uninstall.sh)" \
                            >/dev/null 2>&1 || warn "could not uninstall Homebrew"
                    fi
                    ;;
            esac
        done < "$REMOVE_FILE"
    fi

    # Temporary rustup home and temporary Windows LLVM live in WORK_DIR.
    rm -rf "$WORK_DIR"

    say
    say "== Dependency cleanup =="
    if [ -n "$DEP_ADDED" ]; then
        say "  auto-installed and removed: $DEP_ADDED"
    else
        say "  no dependencies needed installation"
    fi
    if [ -n "$DEP_PRESENT" ]; then
        say "  present before and left unchanged: $DEP_PRESENT"
    fi
}

on_exit() {
    local rc=$?
    trap - EXIT
    cleanup_dependencies || true
    say
    say "== Dependency status before installation (returned) =="
    printf '%s' "$BEFORE_REPORT"
    if [ "$rc" -ne 0 ]; then
        echo "install.sh failed with status $rc" >&2
    fi
    exit "$rc"
}
trap on_exit EXIT

# ---------------------------------------------------------------------------
# Main
# ---------------------------------------------------------------------------
check_dependencies

if [ "$had_downloader$had_git$had_rustup$had_llvm$had_lld$had_cc" = "111111" ]; then
    say
    say "All dependencies are present. Nothing to install."
else
    say
    say "== Installing missing dependencies =="
fi

ensure_downloader_dep
ensure_git_dep
ensure_cc_dep
ensure_llvm_dep
ensure_lld_dep
ensure_rustup_dep

build_and_install
