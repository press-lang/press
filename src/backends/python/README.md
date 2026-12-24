CPython 3.13.11 (https://www.python.org/), compiled for wasm32-wasi with clang-21 and wasi-libc 0.0~git20250726.3f7eb4c-4 from Ubuntu resolute.

Build notes:
- Cross-compiled with the CPython WASI configuration (`Tools/wasm/config.site-wasm32-wasi`) using a host build Python 3.13.11 for freezing modules. Optional C extensions (ssl, zlib, bz2, lzma, ctypes, sqlite3, uuid, readline) are not built; the core interpreter and built-in extension modules are built in.
- The archive bundles CPython objects, frozen stdlib `.py` bytecode (all pure-Python modules under `Lib/`, excluding tests, ensurepip, venv, idlelib, tkinter, turtledemo, pydoc_data, lib2to3 and site-packages), the `_decimal`/`expat`/`HACL` static helper archives, wasi-libc libc.a objects, wasi-emulated libraries, libm/libpthread/libsetjmp/libdl/pthread stubs and compiler-rt builtins.
- `exit.o` from wasi-libc is omitted and replaced by a trap stub so wasm-ld does not emit per-export destructor call wrappers around stateful CPython calls. The test-only C-API init symbols referenced by the WASI build config are stubbed in `press_py_shims.o`.
- `press_py_frozen.o` registers the extra frozen stdlib modules through `PyImport_FrozenModules` before interpreter initialization; the guest glue calls `press_py_register_frozen()` before `Py_Initialize()`.
- AR member names are made unique (`llvm-ar`) because CPython's libpython archive contains members with duplicate base names.
