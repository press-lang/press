# wasm-aot lane (plan §4, §18, §21.1, §21.5)

Production WASM→LLVM lowering (`press::wasm_lower`, revision 15). The
spike reports (`wasm-llvm-spike.md`, `wasm-llvm-spike-2.md`) approved
proceeding; this lane is the production implementation behind the
`wasm-aot` registry backend. Node's `WebAssembly` stays the differential
oracle, and the old wasmtime shim has been deleted.

## Shape

`validate (wasmparser, lane features) → lower (inkwell) → emit
(in-process TargetMachine) → link (ld.lld)`, all inside `rho build`'s
WASM shim branch. The lowered module exports exactly one symbol,
`press_shim_<lang>()`, returning the usual `press_shim` descriptor;
every guest function is a thin `press_fn` wrapper (arity check,
press_val ↔ wasm conversion, trap → `TAG_ERROR` + `PRESS_STATUS_THROW`).
Guest traps travel through a hidden trap-code out-parameter: OOB
access (1), div-by-zero (2), div overflow (3), bad float truncation
(4), unreachable (5), bad `call_indirect` (6), table OOB (7).

Two registry modes feed the same lowerer (`docs/wasm-every-language-plan.md`):
- `shim_lang = "wasm-aot"` + `shim_src = "<file>.wasm"`: lower a static guest module (the original lane).
- `shim_lang = "wasm-frontend"` + `frontend = "..."`: run a build-time frontend command
  (placeholders `{lib}`, `{sandbox}`, `{output}`, `{language}`, `{root}`) to produce
  a `.wasm`, then validate/lower/emit it. `frontend_tool` is checked before build;
  `frontend_version` joins the shim cache key.

Memory is an `mmap(PROT_NONE)` reservation of the declared maximum
(or the full 4 GiB space when unbounded) with `mprotect` commits at
instantiation and on `memory.grow`, plus explicit bounds checks by
default (`LowerOptions::bounds_check`, §4.2). Multi-value functions
use a hidden results struct; funcref values are i32 func indices
(-1 = null) and tables store {index, sig-id, fn ptr} entries checked
structurally at `call_indirect`.

## Lane scope (named rejections, never silent miscompilation)

- Types: i32/i64/f32/f64/v128, funcref tables. One i32 memory (documented
  single-memory rule; multi-memory rejected).
- Proposals on: multi-value, sign-extension, saturating truncation,
  bulk memory/data segments (`memory.copy/fill/init`), reference-types
  (funcref), extended const, and full SIMD: all 236 standard SIMD
  operators lower (loads with splat/widen/zero/lane, stores with lane,
  splat/extract/replace/shuffle/swizzle, bitmask/popcnt/all_true/
  any_true, comparisons, integer lane arithmetic incl. saturating/
  avgr/narrow/extend/extmul/pairwise/q15mulr/dot, float rounding/
  min/max/pmin/pmax, all trunc-sat/convert/demote/promote forms), plus
  GC_TYPES *encoding* (rec groups of func types).
- Proposals off (validate stage): relaxed-SIMD, threads/shared memory,
  tail calls, multi-memory, exceptions, memory64, GC ops,
  function-references, component model, wide arithmetic. Struct/array
  types and non-function imports are lower-stage rejections. Every
  standard SIMD operator is now lowered; relaxed-SIMD stays a named
  validate-stage rejection.
- Imports: WASI p1 surface implemented in-module (`fd_*` file/fd calls,
  `path_*` filesystem calls, `sock_accept/recv/send/shutdown`, stdio,
  clock/random, args/environ), with full host access (the old
  capability gate is removed everywhere). File calls resolve relative
  to a preopened fd 3:
  `rho build` bakes the language sandbox (`LowerOptions::preopen_dir`);
  standalone lowering defaults to `.` only when filesystem imports exist.
  Any other function import must be bound to a static runtime symbol via
  `LowerOptions::bind_host_import` (registry `frontend_imports =
  ["module.name=symbol"]`); otherwise lowering fails with a named
  missing-import error (`stage: "lower"`). The shared runtime object
  (`press::wasm_runtime`) is linked once per executable and provides the
  fixed `press_rt_*` / `press_runtime_*` symbols.
- Multi-result and v128/externref exports get ERR stubs at the press
  ABI boundary (single-out `press_fn` cannot carry them), not crashes.
- `shim_fini` releases the preopen fd, guest mmap reservation and table
  storage. `--dump-ir` / `PRESS_WASM_DUMP_IR=1` writes `<obj>.ll`.

## ABI notes

- NaN arguments cross as 0.0: canonical NaN is not a press number
  (same behaviour as the wasmtime shim's `press_to_wasm`).
- i32 results become press numbers; funcref results become null or
  the numeric func index. i64 results keep raw press_val bits
  (matching the wasmtime shim).
- `spawn()` creates a fresh guest instance per thread for thread-safe
  lanes (the registry `threadsafe = "free"` class). `none` lanes stay
  rejected at compile time.

## Gates

- `tests/wasm_lower_test.rs`: differential vs Node over arith/control/
  floats/memory/tables/globals fixtures incl. trap cases, and the
  `simd-ext` fixture covering the extended SIMD surface; full-host-access
  WASI (`wasi-ok` on stdout without any grant);
  multi-result stub; unsupported-import-kind rejection; and the §21.5
  `wasm-smith` fuzz gate (400 seeds: lane-valid modules must lower to
  verified modules/objects or fail with a named stage).
- Crossing row: `BENCH.md` revision-15 table (~5 ns vs ~0.29 µs for
  the wasmtime shim, same host/method) — adoption gate met, so
  `wasm-aot` stays available as a selectable backend.
- The per-language Pong builds cover the lane end-to-end through
  `rho build` (strict), with no native shim object in the link line.
