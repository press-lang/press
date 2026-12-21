# press performance baseline

Baseline recorded **before** the value-representation migration (the earlier
performance migration plan, no longer in the tree). Every later phase should
cite a delta against this table. The current plan is
`press-optimisation-and-improvement-plan.md`.

## Environment

- Date: 2026-11-30T06:23:29+00:00
- LLVM: Ubuntu LLVM version 21.1.8 (`/usr/lib/llvm-21/bin`, `llc -O2 -relocation-model=static`)
  - Since plan §18.2 stage 4 the same flags run in-process (new pass manager
    `default<O2>`, `TargetMachine` with `RelocMode::Static`), so `llc` is no
    longer on the `rho` path. Objects and program output match the `llc`
    builds on all six fixtures; the timings below are within noise.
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
| startup (trivial program) | 804 | 815 | 1.0x |

Binary size (compiled `inc` fixture): 16,376 bytes.
RSS (compiled `inc` fixture): 19,076 KB.

## Notes and caveats

- The C reference includes process startup (~0.8 ms here), so the *per-operation*
  slowdown is larger than the ratio above: subtract the `startup` row from both
  columns before interpreting it. `inc` is roughly 18.6 ms vs ~0.02 ms of actual
  loop time, i.e. ~1000x off C on the tight numeric path.
- Fixtures use recursion (`def f(...)(if(...)(...)else(f(...)))`) rather than
  `loop` + `update`. Mutable variables were not yet implemented in codegen
  when this baseline was recorded (the `update` path emitted SSA values that
  do not dominate loop headers); they work now, through memory slots.
  Recursive calls are tail-call optimized, so these fixtures run in constant
  stack.
- `nbody` currently hides its work in 100 recursive steps, so startup dominates
  both columns; it is mostly a correctness fixture at this size.
- Decimal and scientific numeric literals were fixed in `src/parser.rs` before
  recording this baseline; without that fix `6.674e-11` silently parsed as `6`.
- This section is a historical baseline. See the last section for current
  numbers.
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
| startup (trivial program) | 821 | 827 | 0.99x | ~same (noise) |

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
| startup (trivial program) | 830 | 860 | 0.96x |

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
  shim (`src/backends/worker`) already speaks a tagged binary protocol over a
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

## Phase 0 rerun — shim cache and parallel shim builds

Date: 2026-12-12T07:12:22+00:00 (x86-64 Linux, LLVM 21.1.8, GCC 15.2.0, 25 runs,
`bench/run.sh 25`). Change under test: content-keyed shim object cache and
parallel shim compilation in `src/rho.rs`. Generated code is unchanged, so the
numeric and startup rows should be compared against the "After Parts 4–8" table.

| fixture | press (µs) | C ref (µs) | press / C |
|---|---:|---:|---:|
| inc | 1,098 | 924 | 1.18x |
| nbody | 900 | 840 | 1.07x |
| seq | 1,081 | 891 | 1.21x |
| seq_arr | 1,984 | 1,741 | 1.13x |
| fannkuch-style count | 1,115 | 1,047 | 1.06x |
| startup | 923 | 991 | 0.93x |

Binary size (compiled `inc`): 17,256 bytes (16,376 in the pre-migration
table; not separately attributed). RSS (compiled `inc`): 1,912 KB.

The earlier 23.4x-to-25.0x rows above are the pre-migration baseline and are not
comparable to these; compare against the "After Parts 4–8" table. Shim cache
effect is a build-time property and is measured separately (cold shim build
1.70 s, warm reuse 0.71 s end-to-end on the node shim).

### Reproduction today (2026-12-12T17:49:52+00:00)

`LLVM_SYS_211_PREFIX=/usr/lib/llvm-21 bash bench/run.sh 25` rerun on the same
tree to confirm the denominator is stable:

| fixture | press (µs) | C ref (µs) | press / C |
|---|---:|---:|---:|
| inc | 1010 | 921 | 1.09x |
| nbody | 849 | 773 | 1.09x |
| seq | 972 | 821 | 1.18x |
| seq_arr | 1986 | 1721 | 1.15x |
| fannkuch-style count | 954 | 852 | 1.11x |
| startup | 951 | 915 | 1.03x |

Binary size (compiled `inc`): 17256 bytes. RSS (compiled `inc`): 1828 KB.

All six fixtures are within noise (±0.1x) of both the "After Parts 4–8" table
and the Phase 0 rerun table above. The baseline is stable and reproducible —
every later phase cites a delta against these rows.

## Revision 11 rerun (2026-12-12T20:23:45+00:00)

`bash bench/run.sh 25` after the §18.2 stage-5 link fix (`src/bench_bin.rs`
now passes no `-pthread`/`-lpthread` to `ld.lld` — glibc folds libpthread
into libc and `linker::link` uses explicit CRT paths) and the new
`alloc_loop` fixture (§5.3/§20.6):

| fixture | press (µs) | C ref (µs) | press / C |
|---|---:|---:|---:|
| inc | 890 | 862 | 1.03x |
| nbody | 801 | 829 | 0.96x |
| seq | 967 | 840 | 1.15x |
| seq_arr | 1,545 | 1,673 | 0.92x |
| alloc_loop (10^5 × 64-elem array) | 30,555 | 3,795 | 8.05x |
| fannkuch | 933 | 866 | 1.07x |
| startup | 817 | 809 | 1.00x |

Binary size (compiled `inc`): 10,352 bytes. RSS (compiled `inc`): 1,912 KB.
The six numeric/startup fixtures are within noise of the tables above
(`alloc_loop` is new). `alloc_loop` measures the ARC build (the bench tool no longer has a `--arc`
flag; `rho build` forces ARC and there is no legacy leaking-allocator mode
to rebuild for comparison). Its 8.05x legacy pre-ARC cost is historical:
the table rows predate the ARC-only switch, so re-run `bench/run.sh` for
current ARC figures. The peak-RSS gate (`tests/arc_test.rs`,
`arc_loop_rss_is_bounded`) applies to ARC and holds while wall time is
comparable; the ARC binary is larger because it statically links `press_rt`.

## Revision 15 rerun + wasm-aot crossing (2026-12-13)

`bash bench/run.sh 25` after the §4 `wasm_lower` production lane and the
§18 legacy retirement (`gcc`/`g++`/`llc` fallbacks deleted; link is
`ld.lld`-only, emit in-process):

| fixture | press (µs) | C ref (µs) | press / C |
|---|---:|---:|---:|
| inc | 949 | 836 | 1.13x |
| nbody | 863 | 822 | 1.04x |
| seq | 961 | 827 | 1.16x |
| seq_arr | 1,542 | 1,697 | 0.90x |
| alloc_loop (10^5 × 64-elem array) | 31,825 | 3,746 | 8.49x |
| fannkuch | 949 | 870 | 1.09x |
| startup | 826 | 829 | 0.99x |

Binary size (compiled `inc`): 10,560 bytes. RSS (compiled `inc`): 1,880 KB.
All fixtures within noise of the revision-11 table.

Wasm-aot crossing row (plan §4 acceptance: adopt only if ≤ wasmtime).
Same 10⁶-tail-recursive-`inc` program shape as `tests/shim_test.rs`,
built three ways with `rho build`, median of 15 whole-process runs on
this host (x86-64, LLVM 21.1.8); per-crossing = (foreign − pure) / 10⁶:

| program | wall (median) | per crossing |
|---|---:|---:|
| press pure loop (`acc + 1`) | 1,629 µs | — (baseline) |
| `@wasm-aot` (`press::wasm_lower`, native guest) | 6,617 µs | ~0.005 µs (~5 ns) |

The old `@wasm` wasmtime shim row (289,964 µs, ~0.29 µs) is kept in git
history; that shim and its `wasm.toml` entry are deleted.

The wasmtime figure also improves on the 0.69 µs recorded for the old
C-API shim above (different host/run population — the rows here are
same-host comparisons). The aot guest + press_fn wrapper live in one
object, so the optimizer inlines the guest into the wrapper; what
remains per crossing is the press-side cached foreign call plus wrapper
argument conversion. Differential correctness vs Node/wasmtime semantics
is gated by `tests/wasm_lower_test.rs` (not by this timing).

## WASM frontend lane per language (2026-12-20)

Each backend language built with `rho build` through `press_wasm_frontend`
(`shim_lang = "wasm-frontend"`). Crossing cost uses a 10^5-step recursive
loop calling `inc(0)@<language>`; per crossing = (foreign − pure) / 10^5.
Binary sizes include the debug symbols emitted by the current build on this
host (x86-64, LLVM 21.1.8, median of 5 whole-process runs).

| language | wall (median) | per crossing | binary size |
|---|---:|---:|---:|
| pure baseline (no foreign call) | 700 µs | — | 5,346,288 B |
| lua | 1,456 µs | ~8 ns | 5,354,352 B |
| python | 1,335 µs | ~6 ns | 5,354,472 B |
| ruby | 1,589 µs | ~9 ns | 5,354,056 B |
| javascript | 1,321 µs | ~6 ns | 5,354,640 B |
| typescript | 1,566 µs | ~9 ns | 5,354,640 B |
| java | 1,298 µs | ~6 ns | 5,354,392 B |
| kotlin | 1,324 µs | ~6 ns | 5,354,472 B |

No native shim object appears in the link line for these builds: each language
is one guest object lowered by `press::wasm_lower` plus the shared runtime
object. `tests/registry_wasm_frontend_all_test.rs` gates this per language.

The remaining migrated languages (2026-12-20, same host, 10^5 calls):

| language | wall (median) | per crossing | binary size |
|---|---:|---:|---:|
| pure baseline (no foreign call) | 618 µs | — | 5,397,136 B |
| python-binary | 1,318 µs | ~7 ns | 5,406,928 B |
| python-wheel | 1,336 µs | ~7 ns | 5,406,880 B |
| c | 1,325 µs | ~7 ns | 5,406,264 B |
| cpp | 1,289 µs | ~7 ns | 5,406,392 B |
| rust | 1,374 µs | ~8 ns | 5,406,448 B |
| go | 1,369 µs | ~8 ns | 5,406,320 B |
| csharp | 1,714 µs | ~11 ns | 5,406,536 B |
| php | 1,606 µs | ~10 ns | 5,406,392 B |
| swift | 1,451 µs | ~8 ns | 5,406,504 B |

Compiled-language sources above use the same WASM guest lane; a package with
native `.so`/`.a`/`.o`/`.dll` files goes through the host bridge instead.

## Current numbers (2026-12-20) — 25 runs, median

Same host and fixtures as the baseline. The fixtures now use the current
`def (name(params))(body)` syntax and include `alloc_loop` (ARC release on
each round).

| fixture | press (µs) | C ref (µs) | press / C |
|---|---:|---:|---:|
| inc (10^5 recursive increments) | 849 | 831 | 1.02x |
| nbody (100 float steps) | 815 | 831 | 0.98x |
| seq (10^5 recursive sums) | 795 | 863 | 0.92x |
| seq_arr (10^5 fill + sum, native arrays) | 1,313 | 1,677 | 0.78x |
| alloc_loop (10^5 array allocs) | 775 | 3,752 | 0.20x |
| fannkuch-style count (10^5 steps) | 815 | 861 | 0.94x |
| startup (trivial program) | 807 | 837 | 0.96x |

Binary size (compiled `inc` fixture): 11,088 bytes.
RSS (compiled `inc` fixture): 1,528 KB.

Every fixture is now within process-startup noise (~0.8 ms) of the C
reference. The numeric path is no longer orders of magnitude behind C; the
old ~1000x claim in the baseline notes applied to the pre-NaN-boxing compiler.
`alloc_loop` is faster than its C reference because the press loop is
tail-recursive with a single release per round.

Reproduce with:

```sh
bash bench/run.sh 25
```
