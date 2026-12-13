# WASM→LLVM spike 2: memory model (plan §4, second timebox)

Status: **memory rung passes with a design correction (mmap reservation, not a
pre-sized LLVM global, for unbounded memories). The §4 lane is approved to
proceed to production implementation behind the `wasm-aot` registry backend —
not approved to skip the production design items listed under "Gaps".**
Spike 1 (`docs/wasm-llvm-spike.md`) proved structured control flow for an i32
subset. This spike answers spike 1's open questions 2 and 3: the memory model
and the next ops-ladder rungs. Prototype (not committed, same as spike 1):
`/tmp/wasm-spike2`, `wasmparser` 0.264 + `inkwell` 0.11 / LLVM 21, fixtures
hand-written in WAT (`wat2wasm`), native side via `llc -O2` + a C harness.

## Memory model as lowered

- One guest memory per module. Backing store: a single LLVM global byte array
  pre-sized to the **declared maximum** pages (fixture: 4 × 64 KiB), plus a
  mutable `mem_pages` counter global initialised to the declared minimum.
- Every load/store computes the effective address in i64 (`zext addr + memarg
  offset`, memarg offsets for validated i32 memories are ≤ u32::MAX so the sum
  cannot overflow i64) and branches on `eff + width ≤ mem_pages × 65536`
  (unsigned) to the access block or a per-function trap block. The check runs
  **before** any store, so a trapping store writes nothing (verified against
  Node below).
- `memory.size` is the counter; `memory.grow` compares `old + delta` against
  the declared maximum and either bumps the counter (returning the old size)
  or returns −1. Bounds checks read the counter, so grown pages are usable
  immediately (`oob_load_after_grow` below).
- Trap block yields the sentinel −999 (this spike). Production maps the same
  branch to a `TAG_ERROR` value with the faulting offset in the message
  (plan §4.2); the `--bounds-check` off path is "skip the compare", which the
  lowering supports by construction.
- **Design correction for production:** pre-sizing to the maximum only works
  when the module declares one. An initial-only memory may grow to 4 GiB.
  Production must back guest memory with an `mmap(PROT_NONE)` reservation +
  `mprotect` commits on grow (guard pages make the bounds branch removable
  later), not an LLVM global array. The lowering shape (counter + check) is
  unchanged either way.

## Ops coverage added beyond spike 1

| Rung | Covered in spike 2 | Fixture evidence |
|---|---|---|
| load/store | i32/i64/f32/f64 full-width; i32.load8_u / i32.store8 (width-parameterised); memarg offsets | `store_load`, `store8_load8`, `store64_load64`, `storef_loadf` |
| memory | `memory.size`, `memory.grow` (success and −1 paths), boundary-valid last word (65532..65536) | `mem_size*`, `grow*`, `oob_load_last_valid` |
| globals | mutable i32 and immutable f64 `global.get/set` | `bump`, `get_g`, `get_f` |
| conversions | `i32.wrap_i64`, `i64.extend_i32_s`, `f64.convert_i64_s`, `i32.trunc_f64_s` | `wrap*`, `extend_s*`, `to_f64*`, `trunc_i32*` |
| calls | `call_indirect` with index-bounds trap (no signature-id check — see Gaps) | `calli`, `calli_oob`, `calli_neg` |
| control (re-proved here) | block-with-result + `br_if` carrying a value, loop + `br`, if/else with result, i32 conditions truncated to i1 for `condbr` | `countdown` (incl. 100 000 iterations), `classify*` |

Also implemented in the lowerer but not fixture-exercised here: `select`,
i64/float arithmetic and comparisons beyond the fixtures, `i64.load8_u`,
`f32`↔`f64` promote/demote, `return`, `unreachable`, `local.tee`, drop.

## Differential results

Native (lowered → `llc -O2` → C harness) vs Node 22 `WebAssembly`, identical
call sequences (memory/global state is sequence-dependent, so both harnesses
run the same 40 calls in the same order). Node traps are reported as `Trap`;
native traps return the −999 sentinel. **40/40 match**, including:

- boundary traps: `oob_load(70000)`, `oob_load(65533)` (65533+4 > 65536) trap;
  `oob_load(65532)` (last full word) succeeds;
- `oob_store(70000)` traps before writing;
- grow 1→3 pages makes offset 70000 readable; grow past the declared maximum
  (4) returns −1 with the size unchanged;
- `calli(2)` / `calli(-1)` trap; in-range indices dispatch correctly.

## Gaps before / during production (not spike failures, spike findings)

1. **Unbounded memories** need the mmap-reservation design above; an LLVM
   global sized to a 4 GiB maximum is not acceptable.
2. **Saturating truncation** (`i32.trunc_sat_f64_s` family) and **trapping
   truncation** semantics: plain `fptosi` is poison on NaN/overflow in LLVM,
   which is neither. Production needs explicit checks or the saturating
   intrinsics.
3. **`call_indirect` signature check:** the spike checks only the table index.
   Production must compare against a per-type id table (plan §4.4) or a trap
   becomes a type-confused call.
4. **Not covered:** SIMD (scalarise per plan), `memory.init/copy/fill`, data
   segments, multi-memory, memory64 (i64 effective-address arithmetic changes
   the overflow argument), atomics, ref types beyond funcref tables,
   multi-value results in this codebase (spike 1 covered the design),
   `br_table` in this codebase (spike 1 covered the design).
5. **Oracle:** differential is still against Node, not the wasmtime shim
   (wasmtime is not installed on this host — spike 1's gap, unchanged). The
   production gate remains the `shim_test.rs` differential vs the wasmtime
   backend, plus a `BENCH.md` wasm-AOT crossing row against the 0.69 µs
   baseline, neither of which a spike can produce.

## Recommendation

§4's two spike questions are now answered: control flow (spike 1) and the
memory model (this spike) both lower correctly under inkwell/LLVM 21 with no
code blow-up. **Approve the lane for production implementation** behind the
existing shim ABI (`wasm-aot` registry entry, wasmtime shim stays the default
`wasm` backend and the correctness oracle), with gaps 1–3 as explicit
first-order design items and gap 5 as the adoption gate (adopt only if the
differential is green and the crossing row is ≤ wasmtime, else keep wasmtime
and stop, per plan §4).
