# WASM→LLVM spike report (plan §4, §15.7)

Status: **control flow passes; memory and wider op coverage untested. The lane is not approved.**

Throwaway prototype: `/tmp/wasm-spike` (not committed). It reads a `.wasm`
with `wasmparser` 0.264.0, lowers it with `inkwell` 0.11 / LLVM 21, and emits a
native C harness for differential runs.

## Scope actually built

- Core i32 only. Covered: `block`, `loop`, `if`/`else` (with and without
  `else`), `br`, `br_if`, `br_table`, `return`, `call`, `select`, locals,
  i32 arithmetic, shifts, compares, `eqz`, dead-code skipping, and multi-value
  block results.
- Control flow is lowered with phi merges at block ends and a per-edge
  trampoline for each `br_table` target.
- Anything else (memory, i64/f32/f64, globals, `call_indirect`, block params,
  conversions, SIMD) returns `unsupported operator` and the spike stops. It
  never emits wrong code silently.

## Results

Differential: native binary vs Node v22.22.1 `WebAssembly`, same cases.

| Fixture | Cases | Result |
|---|---|---|
| `loops` (nested loops, shifts, compares) | 13 | match |
| `dispatch` (`br_table`, nested blocks) | 8 | match |
| `multivalue` (multi-value `block`/`if`/`br_if`) | 7 | match |
| `calls` (fib recursion, `select`, dead code, `if` without `else`, early `return`) | 15 | match |
| `deep25/50/100/200` (control-flow depth stress) | 3 each | match |

The LLVM verifier accepts every generated module.

IR growth (`opt -passes='mem2reg,simplifycfg,instcombine'`):

| Wasm ops | IR instrs (raw) | IR instrs (opt) |
|---|---|---|
| 502 (deep25) | 509 | 176 |
| 1002 (deep50) | 1009 | 351 |
| 2002 (deep100) | 2009 | 701 |
| 4002 (deep200) | 4009 | 1401 |

Growth is linear: about 1 IR instruction per wasm op raw and 0.35 after
`opt`. There is no blow-up at this depth. Whole-process time (debug build, excluding `llc`) was 7–12 ms for 4000 ops. The deep fixtures test nesting depth,
not loop iteration counts.

## Answers to the spike questions

1. **Structured control flow in inkwell/LLVM 21:** yes for the i32 subset. The
   phi-merge plus `br_table` trampoline design has no code blow-up at the tested
   sizes. Not yet tested: `call_indirect`, block parameters, and very large
   functions.
2. **Memory model (§4.2):** **not tested.** The spike has no linear memory, so
   the bounds-check and layout questions remain open.
3. **Ops coverage ladder (§4.3):** reached rung "control → calls" for i32 only.
   Load/store, globals, i64/float, conversions, and SIMD are not covered.
4. **Correctness oracle (§4.4):** Node v22 `WebAssembly` was used instead of
   wasmtime, because wasmtime is not installed. The production gate still needs
   the `shim_test.rs` wasmtime differential.

## Gaps for the gate

- The repo has no `.wasm` or `.wat` shims, so the corpus is hand-written. A
  real corpus needs the `shims/wasm` guests or `wasmparser` test inputs.
- Plan acceptance (§4) also needs a `BENCH.md` wasm-AOT crossing row against
  the 0.69 µs wasmtime baseline. Not measured.

## Recommendation

Control-flow lowering is viable. Do not start the lane yet. Next, run a second
timeboxed spike on the memory model (§4.2) with a load/store fixture and a
bounds-check. Keep wasmtime as the default `wasm` backend until the wasmtime
differential and benchmark gates pass.
