# press performance baseline

Baseline recorded **before** the value-representation migration (Part 0 of
`press-performance-migration-amp-multi-language-plan.md`). Every later phase
should cite a delta against this table.

## Environment

- Date: 2026-11-30T06:23:29+00:00
- LLVM: Ubuntu LLVM version 21.1.8 (`/usr/lib/llvm-21/bin`, `llc -O2 -relocation-model=static`)
- GCC: gcc (Ubuntu 15.2.0-16ubuntu1) 15.2.0 (`gcc -O2 -no-pie`)
- Host: x86-64 Linux
- Runs per fixture: 25; reported value is the **median wall time** of the whole
  process, measured with bash's `EPOCHREALTIME` (no `date` subprocess in the
  timed region). Output is discarded.

## Results

| fixture | press (µs) | C ref (µs) | press / C |
|---|---:|---:|---:|
| inc (10^5 recursive increments) | 19,389 | 829 | 23.4x |
| nbody (100 float steps) | 1,023 | 910 | 1.1x |
| seq (10^5 recursive sums) | 20,619 | 898 | 23.0x |
| fannkuch-style count (10^5 steps) | 19,919 | 798 | 25.0x |
| startup (trivial print) | 804 | 815 | 1.0x |

Binary size (compiled `inc` fixture): 16,376 bytes.
RSS (compiled `inc` fixture): 19,076 KB.

## Notes and caveats

- The C reference includes process startup (~0.8 ms here), so the *per-operation*
  slowdown is larger than the ratio above: subtract the `startup` row from both
  columns before interpreting it. `inc` is roughly 18.6 ms vs ~0.02 ms of actual
  loop time, i.e. ~1000x off C on the tight numeric path.
- Fixtures use recursion (`def f(...)(if(...)(...)else(f(...)))`) rather than
  `loop` + `update`. Mutable variables are not yet implemented in codegen (the
  `update` path emits SSA values that do not dominate loop headers), and 10^6
  recursive calls overflow the 8 MB stack. 10^5 is the largest safe count.
- `nbody` currently hides its work in 100 recursive steps, so startup dominates
  both columns; it is mostly a correctness fixture at this size.
- Decimal and scientific numeric literals were fixed in `src/parser.rs` before
  recording this baseline; without that fix `6.674e-11` silently parsed as `6`.
- Build artifacts live in `bench/binaries/` (gitignored). `bench/run.sh` rebuilds
  a fixture whenever its source or `target/debug/press_bench` is newer.

## Reproduce

```sh
LLVM_SYS_211_PREFIX=/usr/lib/llvm-21 bash bench/run.sh 25
```

To compare after a migration, save the old binaries (or this table) first, then
rerun the same command. `bench/run.sh` rebuilds from the current sources.

## After Parts 2–3 — NaN-boxing plus unboxed numeric ABI

Measured with the same runner and fixture sources, after NaN-boxing landed and
numeric functions were lowered to an unboxed `f64` calling convention with tail
calls. Date: 2026-11-30T06:38:46+00:00.

| fixture | press (µs) | C ref (µs) | press / C | vs. baseline |
|---|---:|---:|---:|---:|
| inc (10^5 recursive increments) | 943 | 824 | 1.14x | **20.56x faster** |
| nbody (100 float steps) | 810 | 788 | 1.03x | 1.26x faster |
| seq (10^5 recursive sums) | 956 | 834 | 1.15x | 21.56x faster |
| fannkuch-style count (10^5 steps) | 948 | 817 | 1.16x | 21.01x faster |
| startup (trivial print) | 821 | 827 | 0.99x | ~same (noise) |

## After Parts 4–8 — native arrays, resolver, registry as data

Measured with the same runner (15 runs, median). Date: 2026-11-30T07:04:44+00:00.
Parts 4–8 add features without regressing the numeric path. `seq_arr` is new:
10⁵-element native-array fill + sum (`arr`/`get`/`set`/`len`, zero foreign
calls) vs `bench/c/seq_arr.c`.

| fixture | press (µs) | C ref (µs) | press / C |
|---|---:|---:|---:|
| inc (10^5 recursive increments) | 884 | 860 | 1.02x |
| nbody (100 float steps) | 823 | 773 | 1.06x |
| seq (10^5 recursive sums) | 896 | 830 | 1.07x |
| seq_arr (10^5 fill + sum, native arrays) | 1957 | 1611 | **1.21x** |
| fannkuch-style count (10^5 steps) | 935 | 852 | 1.09x |
| startup (trivial print) | 830 | 860 | 0.96x |

- Part 4 acceptance: `seq_arr` 1.21x C (≤1.3x required), zero foreign calls
  on the array path (no `ForeignCall` nodes; `press_foreign_calls` counter
  stays 0 for array-only programs).
- Numeric fixtures stayed ~1.0–1.1x C: the resolver rewrite, cache slots,
  and array builtins add no overhead to pure arithmetic (boxed arithmetic
  now bitcasts instead of folding to canonical NaN, which also fixed
  `get()`-in-arithmetic).
- Binary size (compiled `inc`): 16,368 bytes; RSS: 1,848 KB — flat vs
  the Parts 2–3 row (16,080 bytes / 1,908 KB) within noise.

Binary size (compiled `inc` fixture): 16,080 bytes.
RSS (compiled `inc` fixture): 1,908 KB (down from 19,076 KB).

### Why this is the win

- NaN-boxing removed all allocation and refcount traffic from arithmetic.
- A codegen-local `Repr` keeps numbers as raw `f64` values until they escape.
- Functions whose parameters and return are statically numeric now use a
  direct `f64` ABI; the generated `add_n` loop is `ucomisd` / `subsd` /
  `addsd` / `jmp`, with no bitcasts in the body.
- Recursive calls are marked tailable, so LLVM turns them into a loop and
  stack usage stays constant (hence the RSS drop).

The `startup` row is unchanged within noise, so the ~0.8 ms process floor still
dominates small programs. Subtracting it, the numeric fixtures are now in the
same class as the C references instead of three orders of magnitude behind.

## After Part 9 — first real backend (Node/JS shim)

Measured 2026-11-30 with a throwaway project built by `rho build` (the shim is
compiled to a localized object and linked into the generated binary):

| program | wall time (median of 5) | note |
|---|---:|---|
| `inc(0)` (Node VM started, one crossing) | 0.07 s | one embedded `node::Environment`, no spawn |
| 10⁶ × `inc(acc)` in a recursive press loop | 0.84 s | ~770 ns per foreign crossing after startup |

- `tests/shim_test.rs` covers numeric, string, exception-to-`TAG_ERROR`, the
  10⁶-call loop, and the missing-shim path (an error value, not a crash).
- The per-callsite cache slot now stores the resolved shim function pointer:
  resolution (language table lookup + function-name search + shim init) runs
  once per callsite, not once per call.
- Registry entries with a `shim` but no `shim_src` (currently `python`) are
  reported as warnings during `rho build`; their foreign calls return an
  error value until a backend lands. No regression to the numeric fixtures.

### JVM shim (second real backend)

Measured 2026-11-30 with the same runner shape (median of 5). The shim creates
one JNI VM on first resolve and caches the JNI class/method IDs;   `java`, `jvm`, and `kotlin` all resolve to the same `press_shim_java` getter.

| program | wall time (median of 5) | note |
|---|---:|---|
| `inc(0)` (JNI VM started, one crossing) | 0.0194 s | one `JNI_CreateJavaVM`, no spawn |
| 10⁶ × `inc(acc)` in a recursive press loop | 0.1252 s | ~106 ns per foreign crossing after startup |

- `tests/shim_test.rs` covers numeric, string, exception-to-`TAG_ERROR`, the
  10⁶-call loop, and the `jvm` alias. The Java exception text reaches stderr
  and the press error value; the VM stays alive afterwards.
- The JDK location is resolved from `JAVA_HOME` or by scanning standard JDK
  locations; `${JAVA_HOME}` in the registry shim flags is expanded at build
  time, so no absolute path is baked into the registry.

### Lua shim (fourth backend)

One embedded `lua_State` per process, `lua_pcall` around every guest call so a
Lua `error()` becomes a `TAG_ERROR` press value, process-lifetime handles as
`luaL_ref` registry references, idempotent `init`, no-op `fini`.
`tests/shim_test.rs` runs the same four acceptance programs as Node/JVM.

| program | wall time (median of 5) | note |
|---|---:|---|
| `inc(0)` (state created, one crossing) | 0.0014 s | one `luaL_newstate`, no spawn |
| 10⁶ × `inc(acc)` in a recursive press loop | 0.056 s | ~55 ns per foreign crossing after startup |

- Measured 2026-11-30 against `liblua5.4.so.0` with the press built by `rho
  build`. Caveat: this host has the Lua **runtime** library but no Lua headers,
  so the build was pointed at a minimal local `lua.h`/`lauxlib.h` that mirrors
  the   public 5.4 declarations (same ABI). Confirmed 2026-12-01 against the real Lua
  5.4.8 headers and `liblua5.4.so.0` (see "Backend verification on real
  runtimes" below, ~60 ns/crossing after the `extern "C"` fix).
- Error path verified: `raise()` prints `Error("[string ...]: press lua shim:
  intentional")` and the process still exits 0.

### Ruby shim

Same contract, with `rb_protect` around every call and
`rb_gc_register_address` for handles. The original run on 2026-11-30 skipped
the Ruby group because this host had no Ruby at all. It was measured
2026-12-01 against Ruby 3.3.8 headers and `libruby-3.3.so`; see "Backend
verification on real runtimes" below.

Both registries resolve `${RUBY_CFLAGS}` / `${RUBY_LDFLAGS}` /
`${LUA_CFLAGS}` / `${LUA_LDFLAGS}` from the host at build time and fail with a
clear message when the development files are missing, so no absolute path is
baked into the registry.

## Backend verification on real runtimes (2026-12-01)

All seven shims were re-run against real runtime libraries and headers — no
hand-written header mirror, and no skipping. Two fixes were needed in the
process: the Lua shim now wraps its Lua includes in `extern "C"` (Lua's
headers do not do it, so every symbol was mangled when compiled as C++ and the
object could not link), and the Wasm shim was rewritten against the actual
wasmtime C API (the previous source used a made-up API and never compiled).

Each row is a 10⁶-iteration tail-recursive press loop calling `inc` through the
shim, median of 5 wall-clock runs including the ~1.4 ms process startup.

| shim | runtime | 10⁶ crossings | per crossing |
|---|---|---:|---:|
| Lua | Lua 5.4.8 (real headers, `liblua5.4.so.0`) | 62 ms | ~60 ns |
| Ruby | Ruby 3.3.8 (`libruby-3.3.so`, real headers) | 181 ms | ~180 ns |
| Wasm | wasmtime 51.0.0 C API | 687 ms | ~0.69 µs |

- Ruby and Lua match their previous estimates (Ruby was unmeasured; Lua was
  ~55 ns through the header mirror). The Wasm number is new.
- `cargo test --test shim_test` passes all 15 tests with no skips when the
  development files are supplied through `LUA_CFLAGS` / `RUBY_CFLAGS` /
  `WASMTIME_CFLAGS`; the availability check treats an explicit `-I` there as
  "dev files present".
- These numbers come from extracted packages (`ruby3.3` + `ruby3.3-dev`) and the
  released wasmtime C API tarball, not from system installs; the CI workflow
  installs the distro Ruby/Lua packages and the same pinned wasmtime tarball.

## After Part 10 — Tuning

Measured 2026-11-30 on this host (20 runs per binary, median wall time,
`bash` `EPOCHREALTIME`, same runner as the Part 0 baseline). Each binary was
built with `rho build` from a single `pressSRC/main.pressl` and run 10⁶
tail-recursive iterations; the press-side loop cost is subtracted so the
reported figure is the per-foreign-crossing cost only.

| program | wall time (median) | per-crossing cost |
|---|---:|---:|
| press pure loop (`acc + 1`, 10⁶ iterations) | 1,799 µs | ~1.8 µs/iter incl. ~0.8 ms startup |
| worker fallback loop (`inc` via shared-memory ring, 10⁶ iterations) | 412,771 µs | **~0.41 µs** |
| Node/JS loop (`inc` in-process, 10⁶ iterations) | ~864 µs incl. ~70 ms VM startup | ~0.79 µs delta |

- **Fallback crossing ≤1 µs: met (~0.41 µs measured).** The persistent-worker
  shim (`shims/worker`) already speaks a tagged binary protocol over a
  `mmap(MAP_SHARED|MAP_ANONYMOUS)` region created *before* `fork` — one
  request slot, one response slot, sequence counters, and a futex
  wake/wait per direction (a depth-1 SPSC ring per direction). The pipe-based
  text protocol from the plan was never implemented: the legacy Python bridge
  (`pybridge.rs`) was replaced by the shim ABI in Part 6, and embedded
  backends (Node/JVM/Ruby/Lua/Wasm) pass `press_val` directly in-process with
  no wire protocol at all.

- **Not pursued (measurements did not justify them):**
  - Region batching (compiling a whole press function into one guest entry
    point): crossing is already sub-microsecond; batching would require the
    guest to implement press control flow — disproportionate complexity.
  - `socketpair`/`posix_spawn` for the worker: fork + shared mmap already
    meets acceptance; a socketpair transport only matters where `fork`/shared
    memory is unavailable.
  - Legacy-bridge leak fixes (`_objects`/`_next_id`, `_invoke` TypeError
    retry): N/A — `pybridge.rs` no longer exists.
  - `ld -r` per-shim localization, `lld` + `-flto`, PGO: single-digit percent
    improvements against an already-sub-µs crossing; deferred.

- **Done:** build graph — `llc -filetype=obj` emits object files directly
  (`rho.rs:build_with_llvm`), skipping the intermediate assembly step.
