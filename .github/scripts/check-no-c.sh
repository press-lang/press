#!/bin/sh
# No-C CI gate (plan §21.3). Fails when press's own source regresses toward
# a C toolchain. It does NOT check a user's language toolchain.
#
# Usage: .github/scripts/check-no-c.sh [repo-root]
# Exit 0 when clean, 1 with a reason on stdout/stderr otherwise.
set -eu

root=${1:-.}
cd "$root"

fail=0
say() { printf '%s\n' "$*"; }

# 1. No C/C++/header files outside the allow-list.
# Allow-list: vendored upstream (vendor/) only. Every shim is a Rust
# staticlib under src/backends/*; the C++ shims are gone.
say "check 1: C/C++/header files"
c_files=$(git ls-files '*.c' '*.cpp' '*.cc' '*.h' 2>/dev/null || find . -name '*.c' -o -name '*.cpp' -o -name '*.cc' -o -name '*.h' | sort)
# `git ls-files` still lists files deleted in the worktree but not yet
# committed; the gate checks source on disk, so drop nonexistent paths.
filtered_c=""
for f in $c_files; do
  # `find` prints paths with a leading `./`; strip it so the allow-list below
  # matches the same way as `git ls-files` output.
  f=${f#./}
  [ -e "$f" ] && filtered_c="$filtered_c $f"
done
c_files=$filtered_c
bad_c=""
for f in $c_files; do
  case "$f" in
    vendor/*|target/*) ;;
    *) bad_c="$bad_c $f" ;;
  esac
done
if [ -n "$bad_c" ]; then
  say "FAIL: C/C++/header files outside the allow-list:$bad_c"
  fail=1
else
  say "ok: no C/C++/header files outside vendor/ (all shims are Rust, §18.4)"
fi

# 2. No build.rs using cc, cmake, or bindgen outside the allow-list.
say "check 2: build.rs helpers"
bad_build=""
for b in $(git ls-files '*/build.rs' 'build.rs' 2>/dev/null || find . -name 'build.rs' -not -path './target/*'); do
  case "$b" in
    vendor/*) continue ;;
  esac
  if grep -Eq 'cc::|cmake::|bindgen' "$b" 2>/dev/null; then
    bad_build="$bad_build $b"
  fi
done
if [ -n "$bad_build" ]; then
  say "FAIL: build.rs uses cc/cmake/bindgen:$bad_build"
  fail=1
else
  say "ok: no cc/cmake/bindgen in first-party build.rs"
fi

# 3. src/ and tests/ must not invoke gcc, g++, cc, clang, llc, objcopy.
say "check 3: toolchain invocations in src/ and tests/"
bad_src=""
# The WASM lane compiles guest language sources with clang at build time
# (M1: wasi-sdk clang/wasi-libc, plan "Language frontend contract"), so
# probing for clang in the frontend and lane tests is allowed. These
# patterns still forbid the compiler, codegen and link path from invoking
# a C compiler driver for Press's own code.
for pat in '"gcc"' '"g\+\+"' '"llc"' '"objcopy"' 'locate\("gcc"\)' 'locate\("llc"\)' 'Command::new\("cc"' 'Command::new\("gcc"' 'Command::new\("g\+\+"' 'Command::new\("clang"' 'Command::new\("llc"' 'Command::new\("objcopy"'; do
  # Nested backend crates live under src/backends/*/ (rev 16): exclude
  # their Cargo.lock files (dependency names like "cc" are data, not
  # invocations) and target/ build output from the scan.
  hits=$(grep -rn -E "$pat" src tests --exclude='Cargo.lock' --exclude-dir='target' 2>/dev/null || true)
  if [ -n "$hits" ]; then
    # §18 exit (rev 15): the legacy fallbacks are gone - no exemptions.
    # Shims are Rust staticlibs or wasm-aot lowerings, emit is in-process,
    # and the link is `ld.lld` directly.
    say "FAIL pattern $pat:"
    say "$hits"
    bad_src="$bad_src $pat"
  fi
done
if [ -n "$bad_src" ]; then
  say "FAIL: gcc/g++/llc/objcopy call sites in src/ or tests/"
  fail=1
else
  say "ok: no gcc/g++/llc/objcopy invocations in src/ or tests/"
fi

# 4. *-sys crates must be on the reviewed list.
say "check 4: *-sys dependencies"
# Target-gated transitive crates of the press-window host dependencies
# (winit/wgpu); all are permissively licensed, see
# press.wiki/Dependency-Licence-Review.md.
reviewed="llvm-sys libc linux-raw-sys windows-sys core-foundation-sys jni-sys js-sys ndk-sys objc-sys renderdoc-sys wayland-sys web-sys"
if command -v cargo >/dev/null 2>&1 && [ -f Cargo.lock ]; then
  sys_pkgs=$(grep -E '^name = ".*-sys"' Cargo.lock | sed -E 's/^name = "(.*)"$/\1/' | sort -u || true)
  unreviewed=""
  for pkg in $sys_pkgs; do
    ok=0
    for allow in $reviewed; do
      if [ "$pkg" = "$allow" ]; then ok=1; break; fi
    done
    if [ "$ok" -eq 0 ]; then unreviewed="$unreviewed $pkg"; fi
  done
  if [ -n "$unreviewed" ]; then
    say "FAIL: unreviewed *-sys crates:$unreviewed (review per §16.2 or drop the feature)"
    fail=1
  else
    say "ok: *-sys crates: $(printf '%s' "$sys_pkgs" | tr '\n' ' ')"
  fi
else
  say "skip: cargo or Cargo.lock unavailable"
fi

# 5. No unsafe Send/Sync in codegen or lowering modules.
say "check 5: unsafe Send/Sync in codegen"
if grep -rn -E 'unsafe impl Send|unsafe impl Sync' src/codegen.rs src/*lower* 2>/dev/null; then
  say "FAIL: unsafe Send/Sync in codegen/lowering (§19.5)"
  fail=1
else
  say "ok: no unsafe Send/Sync in codegen"
fi

if [ "$fail" -ne 0 ]; then
  say "no-C gate: FAIL"
  exit 1
fi
say "no-C gate: PASS"
