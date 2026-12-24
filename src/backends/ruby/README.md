mruby 3.3.0 (https://github.com/mruby/mruby), compiled for wasm32-wasi with
clang-21 and wasi-libc 0.0~git20250726.3f7eb4c-4 from Ubuntu resolute.

Build notes:
- mruby core, compiler (`codegen.c`, `y.tab.c`) and the selected stdlib gems
  (compar-ext, enum-ext, string-ext, numeric-ext, array-ext, hash-ext,
  range-ext, proc-ext, symbol-ext, object-ext, toplevel-ext, kernel-ext,
  class-ext, sprintf, print, math, struct, data, random, metaprog, method,
  eval, error, catch) are compiled with `-DMRB_NO_PRESYM` (presym table
  generation skipped; symbols interned by name), `-D_WASI_EMULATED_SIGNAL`,
  `-D_WASI_EMULATED_PROCESS_CLOCKS` and `-mllvm -wasm-enable-sjlj`.
- The core mrblib and gem mrblib Ruby files are precompiled to RITE bytecode
  with the mruby compiler built for the host, and loaded by `mrb_init_mrblib`
  and the generated gem init functions.
- mruby raises exceptions with setjmp/longjmp, which clang lowers to legacy
  WebAssembly exception handling (tag 0, i32 jmp_buf pointer). The Press
  wasm_lower lowers those tag/try/catch/throw ops.
- `libpress_ruby_rt.a` bundles the mruby objects, wasi-libc `libc.a` objects,
  the `libsetjmp`, `libwasi-emulated-signal`,
  `libwasi-emulated-process-clocks` and `libwasi-emulated-mman` objects, and
  compiler-rt `libclang_rt.builtins-wasm32.a` objects.
