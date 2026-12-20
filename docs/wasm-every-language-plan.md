# Plan: one WASM → LLVM IR → native pipeline for every language

Status: the WASM→LLVM lane is implemented for `wasm-aot`, and its lowering
coverage is complete for the standard proposals: all 236 SIMD operators lower,
bulk memory/data segments, funcref tables, extended const, saturating
conversions/truncations and the WASI p1 file/socket surface are in-module,
and anything else fails with a named stage.
The backend languages Lua, Python (and binary/wheel variants), Ruby,
JavaScript, TypeScript, Java, Kotlin, C, C++, Rust, Go, C#, PHP and Swift
build through the WASM lane with `shim_lang = "wasm-frontend"`.
`press_wasm_frontend` emits a deterministic guest module that exposes the
shim surface (`inc`, `add`, `concat`, `print`, `raise`, `release`, without the
removed `eval`), marks native packages for the automatic host bridge, and
passes scanned member lists to `pressINDEX`.
Runtime pins live in `rho.list` (`runtimes` with `version`/`url`/`sha256`),
cached under `$HOME/.rho/runtime/<language>/<version>/`; non-terminal builds
fail with the exact install command when a pinned runtime is missing, and
terminal builds ask before installing. With no pin, `rho` looks up the newest
upstream release (or `PRESS_RUNTIME_MANIFEST`), offers it in a terminal and
writes the pin after install. Native packages run through the host bridge
(`bridge` in `rho.list` can force it): the shared runtime starts one
persistent host process per language on the main thread, a spawned thread
uses a short-lived host process, and loader scripts live in
`src/bridge_scripts.rs`. Every stolen library lowers to its own object, and
each language links one shared runtime object.
`worker`, `custom`, the `any`/`fallback` aliases and `wasm.toml` are removed,
old Rust shim crates under `src/backends/` are deleted, and all guest modules
get full host access (the WASI capability gate is removed everywhere).
The `wasm-frontend` lane and `wasm_frontend_default` remain available for
registry experiments. The default fallback frontend emits a minimal,
deterministic WASM module for empty-library builds and refuses non-empty
libraries with a named error. Proposals outside the lane (relaxed SIMD,
threads, tail calls, multi-memory, exceptions, memory64, GC/function-refs)
stay named rejections.

## Goal

Every function imported with `steal( lib @ language )` must reach the executable
through one path:

```
Press source
  -> language frontend compiles the stolen library to WASM
  -> validate WASM
  -> lower WASM to LLVM IR
  -> compiler pass edits the IR for the Press ABI and names
  -> link with ld.lld
  -> native executable
```

No per-language runtime shim crate is linked into the binary. The binary
carries only lowered native code and the shared runtime modules that the
lowered modules need.

## Scope for beta

- Every registry language must pass the gates before beta. There is no fixed
  migration order.
- Remove `worker` and `custom` fully: TOML files, aliases (`any`, `fallback`),
  backend code, tests and docs.
- Drop `wasm.toml` as a duplicate of `wasm-aot`.
- Delete the old Rust shim crates under `src/backends/` after the last language
  migrates.
- Drop `eval` from the shim surface because nothing uses it.
- Update docs, tests and `README.md` with each migration step.

## Frontends and runtimes

`rho` auto-installs the runtime of each language that compiles to WASM. It
uses that runtime to compile stolen libraries into WASM. The WASM then goes
through the same validate → lower → link lane.

### Script languages

Python, Ruby, Lua and JS/TS use the official small WASM interpreters:

- Python: CPython wasm32-wasi.
- Ruby: `ruby.wasm`.
- Lua: reference Lua built to wasm32-wasi.
- JavaScript and TypeScript: QuickJS. TypeScript is transpiled to JavaScript
  at build time before QuickJS; the transpiler tool is still open.

Each stolen library becomes its own WASM module. The interpreter is one shared
runtime module per language. The shared module is linked once into the binary,
not once per library.

### Java and Kotlin

`rho` asks to install TeaVM plus a JDK and `kotlinc`. The build compiles the
stolen classes to WASM at build time. No JVM is in the final binary.

### Compiled languages

C, C++, Rust, Go, C#, PHP and Swift: the install must produce a wasm32-wasi
library or source. System-native packages go through the host bridge.

### Exports and member lists

- Each library module emits one WASM export per member, plus one generic
  dispatcher for dynamic calls.
- The member list comes from the existing source scan of the library. The
  scan result goes to the frontend and is written to `pressINDEX`.

## Runtime install and pins

`rho.list` gains a `runtimes` map. Each entry is a full record:

```json
"runtimes": {
  "python": {
    "version": "3.12.4",
    "url": "https://...",
    "sha256": "..."
  }
}
```

- `rho build` reads the map on every build, so each project can use different
  runtime versions.
- `rho` writes a record when it installs a runtime. It must not overwrite a
  record that the user changed.
- When no runtime is installed, `rho` looks up the newest upstream release of
  the official runtime, offers it in a terminal, and writes the pin after the
  install.
- When a terminal is present, `rho build` asks before installing a missing
  runtime. A non-terminal build fails and prints the exact command.
- Runtimes come from pinned upstream release downloads with a checksum.
- Runtime files are cached in the global store at
  `$HOME/.rho/runtime/<language>/<version>/` and shared by all projects.
  Different pinned versions coexist.

## Native-package bridge

The bridge is automatic when a package contains native files. The build tells
the user when it uses the bridge. A user can force the bridge for a package
with a string list in `rho.list`:

```json
"bridge": ["python:requests", "ruby:nokogiri"]
```

- Any language may use the bridge, including a package that can compile to
  WASM when the user forces it.
- Each language gets one persistent host process, started by the shared
  runtime.
- The generic loader scripts live inside the `rho` binary and are passed to
  the host interpreter.
- On a spawned thread, a bridge call uses a separate short-lived host process.

## Threads

`spawn()` creates a fresh guest instance per thread for threadsafe runtimes.
Module state stays with each instance. `spawn()` stays rejected for lanes the
registry marks as not threadsafe.

## Permissions

Guest modules get full host access. Remove the WASI capability gate
everywhere, including raw `wasm-aot` modules. This replaces the earlier rule
that WASI v1 grants only declared capabilities.

## Stages

### 1. Language frontend

A frontend turns `(language, library, packages)` into one `.wasm` module per
stolen library. It is registry data, not Rust code per language. A registry
entry names the frontend and its tool check. The frontend version, runtime
version and library bytes join the shim cache key.

### 2. WASM validation and lowering

`press::wasm_lower` stays the only WASM → LLVM IR implementation. Anything
outside the lane stays a named rejection at a named stage. It must never fall
back silently to a native shim.

### 3. Compiler auto-edit pass

The lowerer produces the exported getter `press_shim_<lang>()` whose
descriptor lists `press_fn` wrappers. The auto-edit pass must:

1. Wrap each guest export as a `press_fn` (arity check, `press_val` ↔ WASM
   value conversion, trap → `TAG_ERROR` + `PRESS_STATUS_THROW`).
2. Resolve imports: bind statically known runtime symbols, or reject the
   module with a missing-import error.
3. Rewrite guest symbol names with a per-language prefix so two ecosystems
   cannot collide; hide everything except the single getter.
4. Emit `init`/`fini` hooks for instantiation, memory and data segments.
5. Replace guest memory with the reserved-mmap model in
   `docs/wasm-llvm-spike-2.md`.
6. Drop or stub exports that cannot cross the ABI (for example `v128`), and
   record a diagnostic instead of a crash.
7. Keep a stable IR dump (`press.ll`-style) for inspection, gated by a flag.

The pass edits IR, not source. It must be deterministic: the same inputs and
frontend version produce identical bitcode/objects.

### 4. Build integration

- `rho build` keeps the current sequence: scan `.pressl` → generate `rho.list`
  and `pressINDEX/` → install libraries into `$HOME/.rho/<lang>/`.
- `collect_shims` selects languages with a WASM frontend. Languages without one
  remain install-only until their frontend exists.
- `build_shim` runs frontend → cache → validate → lower → auto-edit → object.
  One object is produced per library, plus one shared runtime object per
  language linked once.
- The cache key covers frontend version, runtime version, library bytes,
  lowering options and lane version.
- Link stays `ld.lld` with one object per library module and one shared runtime
  object per language.
- One shared runtime object provides the host imports and `press_shim`
  dispatch support. It contains the shared language runtime module and the
  loader scripts, not one runtime per library.

## Gates

- `tests/wasm_lower_test.rs` stays the lane gate. Extend its fixture coverage
  for every newly supported proposal and import kind.
- `tests/import_all_languages_test.rs` stays the registry/compile gate.
- For each migrated language, differential tests compare the WASM pipeline
  against its native runtime on numeric calls, string calls, thrown
  exceptions and a long call loop.
- One Pong build per registry language must build and run with no native shim
  object in the link line.
- `BENCH.md` records crossing cost and binary size for each migrated language.
- Failure tests: unsupported proposal, missing runtime, failed checksum, missing
  import and native-only package each fail at a named stage with a useful
  message.

## Risks and constraints

- **Native extensions.** Most real libraries in script ecosystems contain
  native code. Those go through the host bridge, and the build tells the user.
- **Runtime size and startup.** Bundling a language runtime into WASM increases
  binary size and startup time. Each language has one shared runtime module,
  instantiated lazily on first call.
- **Toolchains.** Frontends need external compilers at build time. `rho build`
  asks before installing them. Non-interactive builds never install.
- **Threading.** One guest instance per thread for threadsafe lanes. Module
  state stays per instance.
- **Exceptions and traps.** Guest failures must map to `PRESS_STATUS_THROW`,
  never a host crash.
- **Linux, 64-bit only.** Same as the rest of the project.

## Decisions

1. The backend languages use `shim_lang = "wasm-frontend"` with registry
   frontends. `press_wasm_frontend` emits one guest module per stolen library;
   the shared interpreter runtime module per language is linked once.
2. Script languages use the official minimal WASM interpreters: CPython
   wasm32-wasi, `ruby.wasm`, reference Lua built to wasm32-wasi, and QuickJS.
   Java and Kotlin compile with auto-installed TeaVM, a JDK and `kotlinc` at
   build time. Compiled languages need a wasm32-wasi library or source.
3. `rho.list` holds a `runtimes` map with full `version`/`url`/`sha256`
   records. `rho` writes pins and preserves user edits. On first use it offers
   the newest upstream release. Runtimes are cached in
   `$HOME/.rho/runtime/<language>/<version>/`.
4. `rho build` asks before installing a missing runtime in a terminal.
   Non-terminal builds fail with the exact command.
5. Native packages use the host bridge automatically. `rho.list` can force it
   with `"bridge": ["language:library"]`. The bridge uses one persistent host
   process per language, loader scripts inside `rho`, and a short-lived host
   process for calls on spawned threads.
6. Each library emits one export per member plus one generic dispatcher.
   Member lists come from the existing source scan and feed both the frontend
   and `pressINDEX`.
7. `spawn()` creates a fresh guest instance per thread for threadsafe runtimes.
8. Guest modules get full host access. The WASI capability gate is removed
   everywhere.
9. `worker` and `custom` are removed fully. `wasm.toml` is dropped as a
   duplicate of `wasm-aot`. Old Rust shim crates are deleted after the last
   language migrates. `eval` is dropped from the shim surface.
10. Beta requires differential tests, one Pong per registry language with no
    native shim in the link line, and `BENCH.md` numbers for each language.
