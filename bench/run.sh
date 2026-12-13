#!/usr/bin/env bash
# bench/run.sh — run each committed fixture N times, print medians, plus C reference.
# Usage: bench/run.sh [runs]   (default: 25)
set -euo pipefail

LLVM_BIN="${LLVM_BIN:-/usr/lib/llvm-21/bin}"
export PATH="$LLVM_BIN:$PATH"
export LLVM_SYS_211_PREFIX="${LLVM_SYS_211_PREFIX:-/usr/lib/llvm-21}"

BENCH_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$BENCH_DIR/.." && pwd)"
RUNS="${1:-25}"
BIN_CACHE="$BENCH_DIR/binaries"
mkdir -p "$BIN_CACHE"

cd "$REPO_ROOT"
cargo build --quiet --bin press_bench 2>/dev/null
BENCH_BIN="$REPO_ROOT/target/debug/press_bench"

printf '=== press benchmark ===\n'
printf 'Date: %s\n' "$(date -Iseconds)"
printf 'Runs per fixture: %s\n' "$RUNS"
printf 'LLVM: %s\n' "$(llc --version 2>&1 | head -1)"
printf 'GCC:  %s\n' "$(gcc --version 2>&1 | head -1)"
printf '\n'

# Wall time of one command, in microseconds. EPOCHREALTIME is a bash builtin;
# spawning `date` for each sample would add several ms of measurement overhead.
wall_us() {
  local start end
  start=${EPOCHREALTIME/./}
  "$@" >/dev/null 2>&1
  end=${EPOCHREALTIME/./}
  # EPOCHREALTIME has six fractional digits, so the delta is already in us.
  echo $(( end - start ))
}

# Median wall time (us) of "$@" over RUNS executions.
median_us() {
  local -a samples=()
  local t
  for _ in $(seq 1 "$RUNS"); do
    t=$(wall_us "$@") || t=0
    samples+=("$t")
  done
  local sorted
  sorted=$(printf '%s\n' "${samples[@]}" | sort -n)
  local idx=$(( RUNS / 2 ))
  echo "$sorted" | sed -n "$(( idx + 1 ))p"
}

# Compile a fixture, rebuilding when the source or the compiler changed.
compile_fixture() {
  local name="$1"
  local src="$BENCH_DIR/fixtures/$name.pressl"
  local bin="$BIN_CACHE/$name"
  if [[ -d "$bin" ]]; then
    # Left over from an earlier runner that used a per-fixture directory.
    rm -rf "$bin"
  fi
  if [[ -x "$bin" && ! "$src" -nt "$bin" && ! "$BENCH_BIN" -nt "$bin" ]]; then
    return 0
  fi
  local tmpdir
  tmpdir=$(mktemp -d)
  "$BENCH_BIN" "$src" "$tmpdir" >/dev/null
  cp "$tmpdir/press_bin" "$bin"
  chmod +x "$bin"
  rm -rf "$tmpdir"
  printf 'compiled %s\n' "$name" >&2
}

# Compile a C reference once, then treat it like any other binary.
compile_c() {
  local name="$1"
  local bin="$BIN_CACHE/c_$name"
  local src="$BENCH_DIR/c/$name.c"
  if [[ -x "$bin" && ! "$src" -nt "$bin" ]]; then
    return 0
  fi
  gcc -O2 -no-pie -o "$bin" "$src" -lm
}

printf '%-14s %12s %12s %10s\n' fixture press_us c_us ratio
printf '%-14s %12s %12s %10s\n' -------- -------- ------- -----

for name in inc nbody seq seq_arr alloc_loop fannkuch startup; do
  compile_fixture "$name"

  press_us=$(median_us "$BIN_CACHE/$name")
  if [[ -f "$BENCH_DIR/c/$name.c" ]]; then
    compile_c "$name"
    c_us=$(median_us "$BIN_CACHE/c_$name")
    if [[ "$c_us" -gt 0 ]]; then
      ratio=$(echo "scale=2; $press_us / $c_us" | bc)
    else
      ratio=n/a
    fi
  else
    c_us=0
    ratio=n/a
  fi
  printf '%-14s %12s %12s %10s\n' "$name" "$press_us" "$c_us" "$ratio"
done

printf '\n'
printf 'Binary size (compiled inc fixture): %s bytes\n' "$(stat -c%s "$BIN_CACHE/inc")"
if command -v /usr/bin/time >/dev/null; then
  rss_kb=$(/usr/bin/time -f '%M' "$BIN_CACHE/inc" 2>&1 >/dev/null | tail -1)
  printf 'RSS (compiled inc fixture): %s KB\n' "$rss_kb"
fi
printf '\n'
printf 'Fixture sizes: '
for f in "$BENCH_DIR"/fixtures/*.pressl; do
  printf '%s=%s ' "$(basename "$f" .pressl)" "$(stat -c%s "$f")"
done
printf '\n'
