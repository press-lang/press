# press

press is a small ahead-of-time compiled language that links through LLVM 21 and connects to libraries from other language ecosystems with the `rho` package tool.

**Full documentation lives in the [press wiki](https://github.com/press-lang/press/wiki).** This README only covers the basics.

## Binaries

| Binary | Purpose |
|--------|---------|
| `presslang` | REPL interpreter for the expression subset |
| `rho` | Package tool: `rho init`, `rho build`, `rho code`, `rho help`, plus the no-argument menu |
| `press_bench` | Benchmark harness used by `bench/run.sh` |

## Quick start

```bash
LLVM_SYS_211_PREFIX=/usr/lib/llvm-21 cargo build --release
./target/release/rho init
./target/release/rho build
./press
```

`rho build` scans `.pressl` files for `steal()`/`use()`, writes `rho.list` and `pressINDEX/`, prepares language environments under `$HOME/.rho` (or `PRESS_RHO_HOME`), compiles through LLVM, and links the executable.

## Wiki

- [Getting Started](https://github.com/press-lang/press/wiki/Getting-Started)
- [Language](https://github.com/press-lang/press/wiki/Syntax)
- [Builtins](https://github.com/press-lang/press/wiki/Builtins) — one page per builtin
- [rho and tools](https://github.com/press-lang/press/wiki/rho)
- [Ecosystems](https://github.com/press-lang/press/wiki/Ecosystems)
- [Building and testing](https://github.com/press-lang/press/wiki/Building)

## Ecosystem

press is four sibling repositories: `press` (compiler, `rho`, `presslang`), `pressUI` (UI plugin), `press-rs-lib` (plugin SDK), and `press-test` (end-to-end suite). Dependency licence texts live in `license/`.

## License

MIT. See [`LICENSE`](LICENSE).
