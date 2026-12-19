# Plan: one WASM → LLVM IR → native pipeline for every language

Status: the WASM→LLVM lane is implemented for `wasm` and `wasm-aot`. The
backend languages Lua, Python, Ruby, JavaScript, TypeScript, Java, Kotlin and
worker use their real Rust runtime shims under `src/backends/` again
(`shim_lang = "rust"`); these are working runtimes, not the fallback helper.
The `wasm-frontend` lane and `wasm_frontend_default` remain available for
registry experiments only. The default frontend emits a minimal, deterministic
WASM module with the common numeric surface (`add/inc/concat/raise/release`)
for empty-library builds, and refuses non-empty libraries with a named error;
it is a fallback, not a real language runtime. Proposals outside the lane
(relaxed SIMD, threads, tail calls, multi-memory, exceptions, memory64,
GC/function-refs) stay named rejections. Languages with no frontend stay
install-only.

## Goal

Every function imported with `steal( lib @ language )` must reach the executable
through one path:

```
Press source
  -> language frontend compiles the stolen library to WASM
  -> validate WASM
  -> lower WASM to LLVM IR
  -> compiler pass edits the IR for the Press ABI, capabilities and names
  -> link with ld.lld
  -> native executable
```

No per-language runtime shim is linked into the binary. Python, Node, JVM, Ruby,
Lua and the worker backend stop using embedded Rust runtimes. The binary carries
only lowered native code and the small fixed runtime that the lowered modules
need.

## Where the code is today

- `press::wasm_lower` already implements `validate -> lower -> emit` for one
  registry backend, `wasm-aot` (`docs/wasm-aot.md`).
- `rho build` selects that branch in `src/rho/build/shim.rs` from the registry
  key `shim_lang = "wasm-aot"`.
- Every other backend is a Rust `staticlib` built by cargo (`shim_lang = "rust"`)
  or, for `wasm`, a wasmtime engine embedded in a Rust shim.
- The remaining 14 languages have no backend and only install their libraries.
- Codegen already has the right boundary: a private shim table, `extern_weak`
  getters, `press_shim` descriptors, and `press_foreign` dispatch. That contract
  does not need to change.

So the target is not a new ABI. It is to make the WASM lane the only backend
implementation, and to feed it a WASM module for every stolen language.

## Stages

### 1. Language frontend (new)

A frontend turns `(language, library, packages)` into one or more `.wasm`
modules plus metadata:

- Exported function names and signatures.
- Required host imports (WASI and others).
- Required capabilities.
- Start/init function and data segments.

A frontend runs at build time, never in the executable. It is either:

- a system toolchain that targets `wasm32-wasi` (C, C++, Rust, Go, Swift, ...),
- a project-specific wasm build of the language runtime (for example a
  CPython wasm build, `ruby.wasm`, a Lua C build, a QuickJS build), or
- a documented unsupported result when the library needs native code.

Frontends are registry data, not Rust code per language. A registry entry names
the frontend and its tool check, like `tool`/`pkg_*` today. The frontend version
and its output hash join the shim cache key.

### 2. WASM validation and lowering (extend existing lane)

`press::wasm_lower` stays the only WASM → LLVM IR implementation. Before real
language runtimes can pass it, the lane must cover:

- SIMD (scalarise or lower), bulk memory, data segments, `memory.copy/fill/init`.
- Multiple memories or a documented single-memory rule.
- Exceptions, or a lowering rule for runtimes that raise them.
- Tail calls, threads/shared memory, or named rejections with no fallback.
- Struct/array (GC) types if a chosen runtime emits them.
- Saturating/trapping float-to-int conversions with exact trap semantics.
- Full WASI p1 file and socket surface behind `wasi:<name>` capabilities; today
  only stdio and clock/random calls exist.
- Arbitrary host imports declared by a frontend and bound to static runtime
  functions at link time.

Anything outside the lane stays a named rejection at a named stage. It must
never fall back silently to a native shim.

### 3. Compiler auto-edit pass (extend existing lowering output)

The lowerer already produces one exported getter `press_shim_<lang>()` whose
descriptor lists `press_fn` wrappers. The auto-edit pass sits on that IR before
object emission and must:

1. Wrap each guest export as a `press_fn` (arity check, `press_val` ↔ WASM
   value conversion, trap → `TAG_ERROR` + `PRESS_STATUS_THROW`). This exists for
   the current lane and must cover all signatures, including multi-value.
2. Insert capability checks at module start and at every gated import.
3. Resolve imports: bind statically known runtime symbols, or reject the module
   with a missing-import error.
4. Rewrite guest symbol names with a per-language prefix so two ecosystems
   cannot collide; hide everything except the single getter (already done for
   `wasm-aot`).
5. Emit `init`/`fini` hooks for instantiation, memory and data segments.
6. Replace guest memory with the reserved-mmap model already specified in
   `docs/wasm-llvm-spike-2.md`.
7. Drop or stub exports that cannot cross the ABI (for example `v128`), and
   record a diagnostic instead of a crash.
8. Keep a stable IR dump (`press.ll`-style) for inspection, gated by a flag.

The pass edits IR, not source. It must be deterministic: the same inputs and
frontend version produce identical bitcode/objects.

### 4. Build integration

- `rho build` keeps the current sequence: scan `.pressl` → generate `rho.list`
  and `pressINDEX/` → install libraries into `$HOME/.rho/<lang>/`.
- `collect_shims` selects languages with a WASM frontend. Languages without one
  remain install-only until their frontend exists.
- `build_shim` runs frontend → cache → validate → lower → auto-edit → object.
  The cache key covers frontend version, library bytes, lowering options and
  lane version.
- Link stays `ld.lld` with one object per language module. No `-u` forcing of
  Rust archives, no `shim_ldflags` for JVM/Ruby/Lua system libraries.
- One shared runtime object provides WASI imports and the `press_shim` dispatch
  support. It contains no language runtime.
- The baked sandbox path remains available to WASI file calls, so a binary finds
  installed data without environment variables.

## Language migration order

Each language moves only when its module passes the same gates as the current
native shim. Until then it keeps its existing backend. Suggested order, easiest
to hardest:

1. **Lua** — small C runtime, clean WASM build, small surface.
2. **Python** — pure-Python and wasm-wheel packages; CPython wasm runtime. C
   extension packages that cannot build to WASM are rejected with a clear error.
3. **Ruby** — `ruby.wasm`; same rejection rule for native gems.
4. **JavaScript/TypeScript** — QuickJS-class engine compiled to WASM for pure
   packages; npm packages with native addons or Node-only APIs are rejected.
   TypeScript gets a build-time transpile step first.
5. **Java/Kotlin** — a JVM bytecode → WASM frontend. JNI/native libraries are
   rejected.
6. **worker / fallback** — only if an arbitrary external process can be replaced
   by a WASM runtime. Otherwise it stays a documented non-WASM exception.
7. **Install-only languages** (Rust, Go, C, C++, C#, PHP, Swift) — add
   `wasm32-wasi` frontends where the toolchain supports them; otherwise keep them
   install-only and say so.

## Gates

- `tests/wasm_lower_test.rs` stays the lane gate. Extend its fixture coverage for
  every newly supported proposal and import kind.
- `tests/import_all_languages_test.rs` stays the registry/compile gate.
- For each migrated language, a differential test compares the WASM pipeline
  against the old shim (or wasmtime oracle) on numeric calls, string calls,
  thrown exceptions, and a long call loop.
- `rho build` projects from the existing test set (including Pong) build and run
  with no native shim objects in the link line.
- `BENCH.md` records the crossing cost and binary size for each migrated
  language. A migration must not regress the crossing cost beyond the existing
  `wasm-aot` gate.
- Failure tests: unsupported proposal, denied capability, missing import and
  native-only library each fail at a named stage with a useful message.

## Risks and constraints

- **Native extensions.** Most real libraries in these ecosystems contain native
  code. Those cannot be lowered from WASM without a WASM build of the native
  part. The plan treats this as an explicit rejection, not a hidden fallback.
- **Runtime size and startup.** Bundling a language runtime into WASM increases
  binary size and startup time. Each module should be instantiated lazily on
  first call, and the runtime should be shared once per language.
- **Toolchains.** Frontends need external compilers at build time. `rho build`
  already detects and asks to install host toolchains; the same mechanism must
  cover WASM frontends. Non-interactive builds never install.
  The default WASM frontend for backend languages without a runtime here
  (`wasm_frontend_default`) shells out to `wat2wasm` (available in this
  environment) and emits a minimal deterministic module; it does not require
  the backend runtime toolchain.
- **Threading.** One guest instance per process stays the rule until per-instance
  guests exist. `spawn()` stays rejected for `free` lanes.
- **Exceptions and traps.** Guest failures must map to `PRESS_STATUS_THROW`,
  never a host crash. This is the current contract and must hold after lowering.
- **Linux, 64-bit only.** Same as the rest of the project.

## Decisions

1. The native Rust shims under `src/backends/` are the active runtime path
   for the eight backend languages. They stay until a real WASM runtime
   frontend for that language exists and passes the same tests.
2. The shared runtime is one object per executable, built once per build and
   linked once with the lowered language objects.
3. WASI v1 grants only the capabilities declared in each registry entry
   (`capabilities`). A missing capability is a named `capability` rejection;
   no default file or socket surface is implied.
4. `worker` is not exempt from the WASM rule: it uses the same WASM lane as
   every other backend.
5. The default fallback frontend refuses non-empty libraries instead of
   embedding them and pretending to run them. Builds fail until a real
   frontend is configured.
