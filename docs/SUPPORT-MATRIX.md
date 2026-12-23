# WASM Lane Support Matrix (M0)

Status of every frontend in the single build-time WASM → LLVM path. "Real
runtime" means the library's own language source is compiled or interpreted by
an engine that is lowered into the native binary; the produced binary never
starts a host language process. "Source subset" means the frontend parses
top-level scalar functions and compiles them through clang to wasm32; it does
not run arbitrary code for that language yet.

| Language key(s) | Frontend driver | Runtime / toolchain | WASM target | Guest imports | Status |
| --- | --- | --- | --- | --- | --- |
| `c`, `cpp` | samples from sandbox source files | clang (`--target=wasm32`), host wasi sysroot when available | wasm32 | WASI p1 subset | **Real** (compiled source) |
| `rust` | sandbox crate build + generated `extern "C"` wrapper | cargo, `wasm32-wasip1` | wasm32-wasip1 | WASI p1 subset | **Real** (compiled crate) |
| `javascript` | QuickJS glue in `press_wasm_frontend` | QuickJS 2024-01-13 + wasi-libc, vendored `src/backends/quickjs/libpress_qjs_rt.a` | wasm32-wasi | WASI p1 subset, `env.press_rt_put_raw`, `env.press_rt_concat_raw` | **Real runtime** (QuickJS) |
| `typescript` | same QuickJS driver after TS type stripping (annotations, `interface`, `type`, `as`) | QuickJS 2024-01-13 + wasi-libc | wasm32-wasi | same as JavaScript | **Real runtime** (QuickJS; type stripping only) |
| `python`, `python-binary`, `python-wheel` | CPython glue in `press_wasm_frontend` | CPython 3.13.11 + wasi-libc, vendored `src/backends/python/libpress_python_rt.a` | wasm32-wasi | WASI p1 subset, `env.press_rt_put_raw`, `env.press_rt_concat_raw` | **Real runtime** (CPython 3.13; frozen stdlib, native C extensions compiled for wasm32-wasi and statically linked/registered as `PyImport_AppendInittab` modules) |
| `lua` | Lua glue in `press_wasm_frontend` | Lua 5.4.7 + wasi-libc, vendored `src/backends/lua/libpress_lua_rt.a` | wasm32-wasi | WASI p1 subset, `env.press_rt_put_raw`, `env.press_rt_concat_raw` | **Real runtime** (Lua 5.4) |
| `ruby` | mruby glue in `press_wasm_frontend` | mruby 3.3.0 + wasi-libc, vendored `src/backends/ruby/libpress_ruby_rt.a` | wasm32-wasi | WASI p1 subset, `env.press_rt_put_raw`, `env.press_rt_concat_raw` | **Real runtime** (mruby 3.3; core + stdlib gems) |
| `php` | PHP glue in `press_wasm_frontend` (`src/bin/press_frontends/php_driver.rs`) | PHP 8.2.6 embed (SAPI embed) + wasi-libc, vendored `src/backends/php/libpress_php_rt.a` | wasm32-wasi | WASI p1 subset, `env.press_rt_put_raw`, `env.press_rt_concat_raw` | **Real runtime** (PHP 8.2 embed; core + json/pcre/date/spl/standard; native C/C++ extensions compiled for wasm32-wasi and registered statically via `zend_startup_module`; no optional built-in extensions, no sockets, no phar/opcache) |
| `go` | Go driver in `press_wasm_frontend` (`src/bin/press_frontends/go_driver.rs`) | host Go >= 1.24, `wasm32-wasip1` reactor (`-buildmode=c-shared`) | wasm32-wasip1 | WASI p1 subset, `env.press_rt_put_raw`, `env.press_rt_concat_raw`, reactor `_initialize` | **Real runtime** (compiled Go reactor; needs host Go >= 1.24 at build time; external modules resolve from the sandbox Go module cache) |
| `java`, `kotlin` | JVM bytecode driver in `press_wasm_frontend` (`src/bin/press_frontends/jvm_driver.rs`) | TeaVM 0.10.0 (`webassembly-wasi` target), vendored jars in `src/backends/java/teavm/jars/`; host `javac` (Java) or `kotlinc -jvm-target 1.8` (Kotlin) + a Java 17/21 runtime to run TeaVM at build time | wasm32-wasi | WASI p1 subset, `env.press_rt_put_raw`, `env.press_rt_concat_raw` | **Real runtime** (JVM bytecode compiled by TeaVM; no JVM at run time; scalar `@Export` wrapper calls static Java methods / Kotlin top-level functions over the guest ABI) |
| `csharp` | .NET WASI driver in `press_wasm_frontend` (`src/bin/press_frontends/csharp_driver.rs`) | host .NET 10.0.116 SDK + `wasi-experimental` workload (Mono WASI runtime) + wasi-sdk 25; generated C wrapper calls `mono_wasm_assembly_load` / `mono_runtime_invoke` | wasm32-wasi (core WASI module; `--skip-wit-component` or component section 1 extraction) | WASI p1 subset, WASI p2 no-op stubs, `env.press_rt_put_raw`, `env.press_rt_concat_raw` | **Real runtime** (.NET WASI/Mono; no .NET process at run time; scalar static methods exported through generated C/Mono wrappers) |
| `swift` | Swift driver in `press_wasm_frontend` (`src/bin/press_frontends/swift_driver.rs`) | host Swift >= 6.1 + `wasm32-unknown-wasi` Swift SDK (`swift build --swift-sdk`) | wasm32-wasi | WASI p1 subset, `env.press_rt_put_raw`, `env.press_rt_concat_raw` | **Real runtime** (compiled SwiftWasm module; needs host Swift >= 6.1 and the wasm Swift SDK at build time) |
| `wasm-aot` | direct `.wasm` input | none | any supported by `wasm_lower` | WASI p1 subset + bound helpers | **Real** lowering of supplied module |

## QuickJS runtime decisions

- Archive: `press/src/backends/quickjs/libpress_qjs_rt.a` (QuickJS
  `quickjs`, `libregexp`, `libunicode`, `cutils`, `libbf` plus wasi-libc
  `libc.a` objects). License files and build notes live beside it.
- `quickjs.c` is patched only for wasm32-wasi: `CONFIG_STACK_CHECK` and
  `CONFIG_ATOMICS` are disabled under `__wasi__`. QuickJS's 256 KiB
  stack-limit arithmetic underflows the low wasm32 stack address, and OS-thread
  atomics are unavailable in the single-threaded guest.
- The glue uses QuickJS NaN-boxing on wasm32: exception tag `6`, inline
  refcount decrement for `JS_FreeValue`, and `QJS_TAG_ADDEND = 0x7ff8000c` for
  `JS_NewFloat64`.
- Exported members are scalar numeric (arity 0–2); scripts run once at first
  call, and top-level functions/arrow bindings are copied to `globalThis`.
  ESM export/import lines and CommonJS `module.exports`/`exports` are adapted
  into one classic script. Arbitrary JS APIs that need WASI filesystem/network
  beyond the implemented subset are not available.
- Native link: lowered QuickJS code calls libm symbols such as `nearbyint`;
  the Linux linker appends the host `libm.so`/`libm.so.6` when present.

## Python runtime decisions

- Archive: `press/src/backends/python/libpress_python_rt.a` (CPython 3.13.11
  compiled for wasm32-wasi with wasi-libc 0.0~git20250726.3f7eb4c-4, frozen
  pure-Python stdlib, `_decimal`/`expat`/`HACL` helpers, wasi-libc objects and
  compiler-rt builtins). License, version and build notes live beside it.
- Optional extension modules (ssl, zlib, bz2, lzma, ctypes, sqlite3, uuid,
  readline) are not built. The core interpreter and built-in extension modules
  are built in. Pure Python package files in the sandbox are copied into the
  guest virtual filesystem before the library module runs.
- `exit.o` is replaced by a trap stub and the WASI build-config test-only
  init symbols are stubbed so wasm-ld does not emit stateful destructor
  wrappers around CPython calls; extra frozen stdlib modules are registered
  with `PyImport_FrozenModules` before `Py_Initialize()`.
- Exported members are scalar (arity 0–2); the module runs once at first call
  and functions are looked up as module globals. Numbers, booleans and strings
  cross the member ABI.
- `tests/python_lane_test.rs` runs loops, containers, classes, recursion,
  exceptions, closures and `math`/`json` imports through the lowered native
  binary with `PATH=/nonexistent`.

## Swift runtime decisions

- The frontend copies the sandbox Swift package sources into a temporary
  SwiftPM executable package, adds `@_cdecl` `Double` scalar exports calling
  the scanned Swift functions (arity 0-2) and the guest ABI builtins, and
  builds with host Swift >= 6.1 and an installed `wasm32-unknown-wasi` Swift
  SDK: `swift build --swift-sdk <id> -c release --disable-sandbox` with
  `-Xlinker --no-entry --allow-undefined --export=<member>`.
- The SwiftWasm 6.1 SDK is installed once per machine with
  `swift sdk install` (URL and SHA-256 pinned in `docs/RUNTIME-DIGESTS.md`).
  The resulting `.wasm` is lowered through `wasm_lower` and linked into the
  native binary; no Swift process, Foundation host object or Swift runtime
  runs at run time.
- `tests/swift_lane_test.rs` runs loops, recursion, strings, floating point
  and `Bool` through the lowered native binary with `PATH=/nonexistent` (it
  skips cleanly when Swift >= 6.1 or the wasm SDK is not installed). Without
  them the source-subset clang fallback is used.

## Go runtime decisions

- The frontend copies the sandbox Go package into a temporary module, rewrites
  the package clause, and generates `//go:wasmexport` wrappers with `float64`
  scalar signatures for scanned package functions (arity 0-2), plus the guest
  ABI builtins (`print`, `concat`, `inc`, `release`) when the package does not
  define them.
- The guest is built with host Go >= 1.24 using
  `GOOS=wasip1 GOARCH=wasm -buildmode=c-shared`. `wasm_lower` calls the reactor
  `_initialize` export once from guest init before any member entry runs.
- The generated `main` blocks forever (`select {}`). In a wasip1 reactor,
  `_initialize` runs the Go scheduler until all goroutines block; an empty
  `main` would return at once and the runtime would call `proc_exit(0)`.
- External module dependencies use the sandbox module cache: `build_go_guest`
  reuses the sandbox `go.mod` requirements (module line rewritten to
  `pressguest`, relative `replace` paths made absolute), copies `go.sum`, and
  points `GOMODCACHE` at `sandbox/pkg/mod` (the cache `rho` fills with `go get`).
  The sandbox root package is preferred over `pkg/mod` entries unless the
  library name matches the module path.
- Go runtime memory and goroutines live inside the guest; host threads are not
  created. `tests/go_lane_test.rs` runs slices/`sort`, maps, closures, recursion,
  goroutines/channels and `strings` through the lowered native binary with
  `PATH=/nonexistent` (it skips cleanly when no Go >= 1.24 is available). A
  second test imports `github.com/google/uuid` from an external module and
  checks the lowered output (`6 15`) with `PATH=/nonexistent` (skips if the
  module cannot be downloaded).

## Lua runtime decisions

- Archive: `press/src/backends/lua/libpress_lua_rt.a` (Lua 5.4.7 core and
  libraries plus wasi-libc `libc.a`, `libsetjmp`, emulated signal/process
  clocks/mman and compiler-rt builtins objects). License, version and build
  notes live beside it.
- Lua is compiled with `-mllvm -wasm-enable-sjlj`; errors and `pcall` lower
  setjmp/longjmp to legacy WebAssembly exception handling (tag 0, one i32
  jmp_buf pointer), which `wasm_lower` unwinds in user space.
- `loslib.c` uses stubbed `lua_tmpnam`/`l_system` (`io.tmpfile` reports an
  error, `os.execute` returns -1) and `liolib.c` reports `io.tmpfile` as an
  error because wasi-libc has no temp-directory or process API.
- Exported members are scalar (arity 0–2); scripts run once at first call and
  functions are looked up as Lua globals. Numbers and booleans cross the member
  ABI.

## Ruby runtime decisions

- Archive: `press/src/backends/ruby/libpress_ruby_rt.a` (mruby 3.3.0 core,
  compiler and stdlib gems plus wasi-libc `libc.a`, `libsetjmp`, emulated
  signal/process clocks/mman and compiler-rt builtins objects). License,
  version and build notes live beside it.
- mruby is built with `-DMRB_NO_PRESYM` (symbols interned by name), the core
  mrblib and gem mrblib precompiled to RITE bytecode for the host, and
  `-mllvm -wasm-enable-sjlj`; exceptions and `rescue` lower setjmp/longjmp to
  legacy WebAssembly exception handling, including `delegate` forwarding.
- Exported members are scalar (arity 0–2); scripts run once at first call and
  top-level `def` methods are called on the main object. Results convert to
  numbers with `to_f` semantics. `Binding`/`eval` and the selected stdlib gems
  are included; IO/socket/fiber/process gems are not embedded.

## PHP runtime decisions

- Archive: `press/src/backends/php/libpress_php_rt.a` (PHP 8.2.6 embed build
  for wasm32-wasi, `--enable-embed=static`, built with wasi-libc and
  `-mllvm -wasm-enable-sjlj`; core, json, pcre, date, spl and standard
  extensions; no optional extensions, no phar, no opcache). License, version
  and build notes live beside it.
- WASI preview1 has no sockets: `php_network_connect_socket_to_host` returns
  -1 under `WASM_WASI` and `main/streams/cast.c` uses 64-bit seeker cookies.
  Networked PHP APIs are not available in the guest.
- The glue (`src/bin/press_frontends/php_driver.rs`) uses plain C declarations
  only, calls `php_embed_init` once inside the WASM reactor, evaluates all
  library sources once with `zend_eval_stringl`, and calls exported members by
  name with real PHP values. `try`/`catch`/`throw` and `zend_bailout` lower
  through Press's legacy WASM exception handling. Exported members are scalar
  (arity 0–2); results convert to numbers with PHP semantics.
- Native PHP extensions: `.c`/`.cc`/`.cpp`/`.cxx` files in the library are
  compiled for wasm32-wasi against vendored PHP 8.2 headers
  (`src/backends/php/include/`) and the vendored WASI libc headers, linked into
  the guest, and each scanned `zend_module_entry <name>_module_entry` is
  registered with `zend_startup_module()` before the library source runs.
  `tests/php_lane_test.rs::php_native_extension_runs_without_php_on_path`
  compiles a C extension (`PHP_FUNCTION(cext_mul)`) and runs it with
  `PATH=/nonexistent`.

## Java / Kotlin runtime decisions

- Kotlin sources are compiled with the host `kotlinc` to Java 8 bytecode;
  Java sources are compiled with host `javac --release 8`. A generated Java
  `PressWrap` class adds TeaVM `@Export` scalar wrappers for public static Java
  methods / Kotlin top-level functions and the guest ABI helpers (`print`,
  `concat`, `inc`, `add`, `release`, `raise`). `print`/`concat` import
  `env.press_rt_put_raw`/`env.press_rt_concat_raw` via TeaVM `@Import`.
- TeaVM 0.10.0 (`-t wasm-wasi`) translates the resulting bytecode into a core
  WASI preview-1 module. The jars are vendored under
  `src/backends/java/teavm/jars/` with checksums in `SHA256SUMS`; a Java 17/21
  runtime is needed only at build time to run TeaVM (Java 25's class file
  version is not understood by TeaVM's ASM). `wasm_lower` lowers that module
  and links it into the native binary; no JVM, Kotlin runtime or TeaVM runs at
  run time.
- `tests/managed_lane_test.rs` runs loops, recursion, strings, floating point
  and Bool through the lowered native binary with `PATH=/nonexistent`.
  `tests/m5_coverage_test.rs` runs installed-layout Java and Kotlin package
  fixtures the same way.

## C# runtime decisions

- The driver copies sandbox `.cs` sources into a temporary `net10.0`
  `wasi-wasm` project (`WasmSingleFileBundle`, `PublishTrimmed`,
  `TrimmerRootAssembly` for the assembly) and generates `wrapper.c` exporting
  each public static scalar method through the Mono WASI APIs
  (`initialize_runtime`, `mono_wasm_assembly_load`,
  `mono_wasm_assembly_find_class`, `mono_wasm_assembly_find_method`,
  `mono_runtime_invoke`, `mono_object_unbox`).
- `dotnet publish -c Release -r wasi-wasm` links the app, Mono runtime and
  native wrapper with wasi-sdk 25. The driver passes
  `-Wl,--skip-wit-component` so the output is a core WASI module (and can also
  extract section 1 if a WASI p2 component is produced). The core module is
  lowered by `wasm_lower`; no .NET process runs at run time.
- `tests/managed_lane_test.rs` runs loops, recursion, strings, floating point
  and Bool through the lowered native binary with `PATH=/nonexistent`;
  `tests/m5_coverage_test.rs` runs an installed-layout C# fixture.

## Feature decision (WASM proposals)

- Supported by `wasm_lower`: MVP, sign-extension, saturating truncation,
  multi-value, mutable globals, bulk memory, reference-types funcref tables,
  extended const, SIMD/relaxed SIMD, wide arithmetic, tail calls,
  threads/atomics operators (deterministic single-thread semantics),
  multi-memory, memory64, legacy exception handling (tags, `try`/`catch`/
  `catch_all`/`throw`/`delegate`/`rethrow`, with user-space unwinding across
  calls), the new exception proposal (`try_table` with
  `catch`/`catch_ref`/`catch_all`/`catch_all_ref`, `throw_ref`, `exnref`),
  function references (typed `ref.func`/`ref.null`, `call_ref`,
  `return_call_ref`, `ref.as_non_null`, `br_on_null`, `br_on_non_null`) and
  GC (recursive/sub types, structs, packed fields, arrays, `i31`, `ref.eq`,
  `ref.test`/`ref.cast`, `br_on_cast`/`br_on_cast_fail`,
  `any.convert_extern`/`extern.convert_any`, array data/element segment
  initialisers).
- GC runtime model: references are `i8*` (heap header type id; `i31` is a
  tagged immediate), heap objects are `malloc`-allocated without
  reclamation, and `array.new_elem`/`array.init_elem` support funcref
  element segments only.
- Rejected at validate with a named error: continuation/stack-switching
  types, component model.
- Binaries are native ELF/Mach-O/PE linked from lowered LLVM objects plus one
  shared runtime object per language; there is no host bridge, stub, or
  process-per-call path.

## Runtime digests

Embedded runtime archives are pinned by version and SHA-256 in
`docs/RUNTIME-DIGESTS.md`; `tests/runtime_digest_test.rs` enforces those pins.

## Verification

- `tests/python_lane_test.rs`: real CPython 3.13 features (loops, containers,
  classes, recursion, exceptions, closures, `math`/`json`) run with no Python
  on `PATH`.
- `tests/runtime_digest_test.rs`: embedded runtime archive versions and SHA-256
  digests match `docs/RUNTIME-DIGESTS.md`.
- `tests/m5_coverage_test.rs`: C and Rust native-source fixtures plus one
  installed-layout library per runtime language (JavaScript, TypeScript, Lua,
  Ruby, Python, PHP, Go, Swift, Java, Kotlin, C#) builds, lowers and runs with
  `PATH=/nonexistent` (toolchain-dependent fixtures skip cleanly when absent).
- `tests/php_lane_test.rs`: real PHP 8.2 features (loops, arrays, closures,
  recursion, `try`/`catch`, `json_decode`) and a native C extension compiled
  for wasm32-wasi and registered statically run with no PHP on `PATH`.
- `tests/managed_lane_test.rs`: real Java (TeaVM), Kotlin (kotlinc + TeaVM)
  and C# (.NET 10 WASI/Mono) fixtures (loops, recursion, strings, floating
  point, Bool) build through the frontend, lower and run with
  `PATH=/nonexistent`.
- `tests/wasm_lane_m1_test.rs`: real C, real Rust, and all script/managed
  language keys build and run with `PATH=/nonexistent`.
- `tests/quickjs_lane_test.rs`: real QuickJS JavaScript and TypeScript
  features (loops, closures, arrays, regex, exceptions, recursion, TS
  interfaces/`as`) run with no Node/host runtime.
- `tests/lua_lane_test.rs`: real Lua 5.4 features (loops, tables, closures,
  recursion, `pcall`/`error` through legacy exceptions) run with no Lua/host
  runtime.
- `tests/go_lane_test.rs`: real Go >= 1.24 wasip1 reactor (slices, maps,
  closures, recursion, goroutines/channels, `strings`) and an external Go
  module dependency (`github.com/google/uuid`, resolved from the sandbox module
  cache) run with no Go on `PATH`.
- `tests/swift_lane_test.rs`: real Swift 6.1 + SwiftWasm SDK build (loops,
  recursion, strings, floating point, `Bool`) lowered and run with no Swift on
  `PATH` (skips when the Swift toolchain or wasm SDK is absent).
- `tests/registry_wasm_frontend_all_test.rs` and
  `tests/registry_wasm_frontend_build_test.rs`: registry frontends are the
  WASM lane (no native shims, no bridge imports).
- `tests/wasm_lower_test.rs`: lowering and differential tests.
- `tests/guest_abi_test.rs`: Guest ABI v1 `press` imports, named
  unknown-import/signature errors, and a real C guest calling the host
  runtime with `PATH=/nonexistent`.
- `tests/wasm_eh_test.rs`: legacy `rethrow` and `try_table`/`throw_ref` with
  `exnref`, run natively with `PATH=/nonexistent`.
- `tests/wasm_funcref_test.rs`: typed function references, `call_ref`,
  `return_call_ref`, `br_on_null` and `br_on_non_null`.
- `tests/wasm_gc_test.rs`: structs, packed fields, arrays, `i31`, casts,
  subtyping, `br_on_cast`, `ref.eq` and data/element segment arrays.
