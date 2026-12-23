Lua 5.4.7 (https://www.lua.org/), compiled for wasm32-wasi with clang-21 and
wasi-libc 0.0~git20250726.3f7eb4c-4 from Ubuntu resolute.

Build notes:
- Lua core and libraries compiled with -O2 -D_WASI_EMULATED_SIGNAL
  -D_WASI_EMULATED_PROCESS_CLOCKS -mllvm -wasm-enable-sjlj.
- `loslib.c` is patched only for parts of the WASI build: the tmpnam/mkstemp
  block is replaced with an always-failing stub (`lua_tmpnam`), and
  `l_system` returns -1 (no process spawn), because wasi-libc has no
  temp-directory or process API. `liolib.c` reports `io.tmpfile` as a Lua
  error for the same reason.
- Errors and `pcall` use Lua's setjmp/longjmp, which clang lowers to legacy
  WebAssembly exception handling (tag 0, one i32 jmp_buf pointer). The
  Press wasm_lower lowers those tag/try/catch/throw ops.
- `libpress_lua_rt.a` bundles the Lua objects, wasi-libc `libc.a` objects,
  the `libsetjmp`, `libwasi-emulated-signal`,
  `libwasi-emulated-process-clocks` and `libwasi-emulated-mman` objects, and
  compiler-rt `libclang_rt.builtins-wasm32.a` objects (for `__multi3`).
