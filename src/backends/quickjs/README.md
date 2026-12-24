QuickJS 2024-01-13 (https://bellard.org/quickjs/), compiled for wasm32-wasi with clang-21 and wasi-libc 0.0~git20250726.3f7eb4c-4 from Ubuntu resolute.

Build notes:
- QuickJS built with -D_GNU_SOURCE -DCONFIG_VERSION="2024-01-13" -DCONFIG_BIGNUM -O2 -fwrapv.
- quickjs.c patched only to disable CONFIG_STACK_CHECK and CONFIG_ATOMICS under __wasi__ (the wasm32 stack address underflows QuickJS 256KiB stack-limit arithmetic, and OS-thread atomics are unavailable in the single-threaded WASI guest).
- Compat shim provides FE_TONEAREST/FE_DOWNWARD/FE_UPWARD, no-op malloc_usable_size/fesetround/fegetround because wasi-libc lacks those symbol variants.
- libpress_qjs_rt.a bundles the five QuickJS objects (quickjs, libregexp, libunicode, cutils, libbf) and wasi-libc libc.a objects.
