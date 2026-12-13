# §9 gate profile: native linking & LTO (2026-12-13)

Plan §9 gate: *"a link-time profile of the largest fixture (pressUI example +
all-shims Pong) showing link/codegen ≥25% of `rho build` wall time"*, after
which candidates are tried in order: parallel `llc` invocations → `-flto=thin`
→ symbol localisation audit. This note is that profile and the resulting
decision. Numbers are `rho build --timings=json` stage sums on this host
(x86-64, 16 jobs), `rho` debug binary. Link stage below ran through the gcc
driver fallback (`ld.lld` not located from this shell's PATH; spike A proved
byte-identical output either way).

## Profiles

| fixture | staged total | Generate LLVM IR | Emit | Link | codegen+link share |
|---|---:|---:|---:|---:|---:|
| Synthetic 200-function pure-code project, cold store, `--codegen-units 1` | ~272 ms | 248–253 ms | (inside Generate) | 16–18 ms | ~98% |
| Same, `--codegen-units 8` | ~85–94 ms | 61–67 ms | (inside Generate) | 18–21 ms | ~95% |
| `press-test/pong/worker`, cold store (shim must compile) | 600 ms | 39 ms | — | 50 ms | 15% (shim build 510 ms dominates) |
| `press/example/pressui`, warm store | 144 ms | 38 ms | — | 103 ms | 98% (plugin-host stage is a 2 ms cache hit warm, 453 ms cold) |

("Emit object" is a separate stage only on paths that emit outside the
Generate step; in these runs emit is inside the Generate LLVM IR timing.)

## Reading against the gate

- On the named largest fixture (pressui example, warm store) codegen+link is
  98% of staged wall time — the ≥25% threshold is met literally. On the
  all-shims-class fixture with a real shim compile (worker Pong, cold) it is
  15%, because shim compilation dominates cold builds.
- **Candidate 1 (parallel emit) is already landed and is the effective
  lever:** per-unit codegen (§19) took the synthetic fixture's Generate stage
  from ~250 ms to ~64 ms (4×). Object-cache hits (§3.3) collapse repeat
  builds further (plugin-host stage 453 ms → 2 ms).
- **Candidate 2 (`-flto=thin`) does not reduce build wall time** — it moves
  optimisation work into the link. Its only possible payoff is runtime
  performance, and Part 10 already measured that space as "single-digit
  percent against an already sub-µs crossing". The numeric core sits at
  1.0–1.21× C (`BENCH.md`); there is no measured runtime deficit for LTO to
  repay. §9 explicitly says not to re-litigate Part 10 without new data, and
  the profile above is build-time data, not runtime data.
- **Candidate 3 (symbol localisation audit) is already the shipped design:**
  weak shim getters stay visible, everything else is localised in IR
  (§18.4 removed `objcopy`), and `shim_test`'s missing-shim case guards the
  weak-getter invariant.

## Decision

**No-go for LTO in this plan cycle.** The gate's first candidate was taken
(parallel per-unit emit, plus the object cache), and neither remaining
candidate reduces `rho build` wall time. Revisit triggers, either one
reopens §9:

1. a `BENCH.md` rerun shows a fixture regressing beyond noise where
   cross-unit inlining is the identified cause (that argues for ThinLTO
   specifically, not for link-time changes in general); or
2. a cold all-shims build profile shows link (not codegen, not shim
   compiles) above 25% of wall time — e.g. if the §4 wasm-AOT lane adds many
   objects per program.

Until then, link/codegen wall time is owned by §19 (parallel units) and
§3.3 (cache), and no link-stage change is made.
