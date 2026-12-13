# No-C spike A: linker gate (plan §18.5, rev 8) — RESULT: PASS

## Summary

`ld.lld` from LLVM 21.1.8 successfully replaces the `gcc` link step on
x86-64 Linux. All six bench fixtures produce byte-identical output when
linked with `ld.lld` vs `gcc`. The gate passes; §18 can proceed past stage 4.

## Method

For each fixture, the LLVM IR was compiled to an object (`llc -filetype=obj`
or `gcc -c` on the `.s`), then linked twice — once with `gcc -no-pie` and once
with `ld.lld -flavor gnu` using the full CRT set (`crt1.o`, `crti.o`,
`crtbegin.o`, `crtend.o`, `crtn.o`) and libraries (`libgcc.a`,
`libgcc_s.so.1`, `libc.so`) with `-dynamic-linker /lib64/ld-linux-x86-64.so.2`.
Outputs were compared by running both binaries.

## Results (x86-64 Linux, LLVM 21.1.8, GCC 15.2.0)

| fixture | gcc output | ld.lld output | match |
|---|---|---|---|
| inc | Number(100000) | Number(100000) | ✅ |
| nbody | Number(3.98571e+12) | Number(3.98571e+12) | ✅ |
| seq | Number(5.00005e+09) | Number(5.00005e+09) | ✅ |
| seq_arr | Number(1.00001e+10) | Number(1.00001e+10) | ✅ |
| fannkuch | Number(100000) | Number(100000) | ✅ |
| startup | String("hello") | String("hello") | ✅ |

## Tool locations (this host, not on PATH)

| Tool | Path |
|---|---|
| `ld.lld` | `/usr/lib/llvm-21/bin/ld.lld` (Ubuntu LLD 21.1.8) |
| `rust-lld` | via `rustc --print target-libdir`, not on PATH |
| `llc` | `/usr/lib/llvm-21/bin/llc` |
| `crt1.o`/`crti.o`/`crtn.o` | `/usr/lib/x86_64-linux-gnu/` |
| `crtbegin.o`/`crtend.o` | `/usr/lib/gcc/x86_64-linux-gnu/15/` |
| `libgcc.a`/`libgcc_s.so.1` | `/usr/lib/gcc/x86_64-linux-gnu/15/` + `/usr/lib/x86_64-linux-gnu/` |
| `libc.so` | `/usr/lib/x86_64-linux-gnu/libc.so` |

## Next step

Implement the ld.lld link in `src/rho.rs` (stage 5 of §18.2), replacing the
`gcc` link at L1782–1798, with `gcc` retained as a fallback. aarch64
verification is pending access to an aarch64 host.
