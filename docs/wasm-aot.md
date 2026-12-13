# wasm-aot lane (plan §4, §18, §21.1, §21.5)

Production WASM→LLVM lowering (`press::wasm_lower`, revision 15). The
spike reports (`wasm-llvm-spike.md`, `wasm-llvm-spike-2.md`) approved
proceeding; this lane is the production implementation behind the
`wasm-aot` registry backend. The wasmtime shim stays the default `wasm`
backend and the correctness oracle.

## Shape

`validate (wasmparser, lane features) → lower (inkwell) → emit
(in-process TargetMachine) → link (ld.lld)`, all inside `rho build`'s
`wasm-aot` shim branch. The lowered module exports exactly one symbol,
`press_shim_wasm_aot()`, returning the usual `press_shim` descriptor;
every guest function is a thin `press_fn` wrapper (arity check,
press_val ↔ wasm conversion, trap → `TAG_ERROR` + `PRESS_STATUS_THROW`).
Guest traps travel through a hidden trap-code out-parameter: OOB
access (1), div-by-zero (2), div overflow (3), bad float truncation
(4), unreachable (5), bad `call_indirect` (6), table OOB (7).

Memory is an `mmap(PROT_NONE)` reservation of the declared maximum
(or the full 4 GiB space when unbounded) with `mprotect` commits at
instantiation and on `memory.grow`, plus explicit bounds checks by
default (`LowerOptions::bounds_check`, §4.2). Multi-value functions
use a hidden results struct; funcref values are i32 func indices
(-1 = null) and tables store {index, sig-id, fn ptr} entries checked
structurally at `call_indirect`.

## Lane scope (named rejections, never silent miscompilation)

- Types: i32/i64/f32/f64, funcref tables. One i32 memory.
- Proposals on: multi-value, sign-extension, saturating truncation,
  bulk memory, reference-types (funcref), extended const, GC_TYPES
  *encoding* (rec groups of func types, as modern toolchains emit).
- Proposals off (validate stage): SIMD/relaxed-SIMD, threads/shared
  memory, tail calls, multi-memory, exceptions, memory64, GC ops,
  function-references, component model, wide arithmetic. Struct/array
  types and non-function imports are lower-stage rejections.
- Imports: WASI p1 subset implemented in-module (`fd_write`,
  `fd_read`, `proc_exit`, `clock_time_get`, `random_get`,
  `sched_yield`, `args_*`, `environ_*`), each gated by the §21.1
  capability `wasi:<name>` (granted via the registry `capabilities`
  key, checked with `LanguageDef::grants` semantics). Denied imports
  fail at `stage: "capability"`. Any other function import is declared
  external (`press_wasm_import$<n>$<module>$<name>`, sanitized) for the
  embedder to link. `fd_write`/`fd_read` only serve stdio fds — file
  access is not in the subset at any capability level in v1.
- Multi-result and v128/externref exports get ERR stubs at the press
  ABI boundary (single-out `press_fn` cannot carry them), not crashes.

## ABI notes

- NaN arguments cross as 0.0: canonical NaN is not a press number
  (same behaviour as the wasmtime shim's `press_to_wasm`).
- i32 results become press numbers; funcref results become null or
  the numeric func index. i64 results keep raw press_val bits
  (matching the wasmtime shim).
- One guest instance per process (like every shim): `threadsafe =
  "free"` in the registry keeps `spawn` rejection until per-instance
  guests exist.

## Gates

- `tests/wasm_lower_test.rs`: differential vs Node over arith/control/
  floats/memory/tables/globals fixtures incl. trap cases; WASI
  capability gate (denied without grant, `wasi-ok` on stdout with it);
  multi-result stub; unsupported-import-kind rejection; and the §21.5
  `wasm-smith` fuzz gate (400 seeds: lane-valid modules must lower to
  verified modules/objects or fail with a named stage).
- Crossing row: `BENCH.md` revision-15 table (~5 ns vs ~0.29 µs for
  the wasmtime shim, same host/method) — adoption gate met, so
  `wasm-aot` stays available as a selectable backend while `wasm`
  (wasmtime) remains the default.
- `press-test/pong/wasm-aot` covers the lane end-to-end through
  `rho build` (strict) like every other registry language.
