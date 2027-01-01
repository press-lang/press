<table align="center">
  <tr>
    <td><img src="assets/press.svg" alt="Press icon" width="180"></td>
    <td><h1>PRESS</h1></td>
  </tr>
</table>



<table>
  <tr>
    <td align="center"><img src="assets/press.svg" alt=".pressl icon" width="64"><br><code>.pressl</code></td>
    <td align="center"><img src="assets/rhoplugin.svg" alt=".Rhoplugin icon" width="64"><br><code>.Rhoplugin</code></td>
    <td align="center"><img src="assets/rho-list.svg" alt="rho.list icon" width="64"><br><code>rho.list</code></td>
  </tr>
</table>

press is a small ahead-of-time compiled language. It compiles through LLVM 21 and connects to libraries from other language ecosystems with the `rho` package tool.

**Full documentation lives in the [press wiki](https://github.com/press-lang/press/wiki).** This README covers the basics and links to the full pages.

## Binaries

| Binary | Purpose |
|--------|---------|
| `presslang` | REPL interpreter for the expression subset |
| `rho` | Package tool, builder, chooser menu, and plugin/environment manager |
| `press_bench` | Benchmark harness used by `bench/run.sh` |
| `press_wasm_compiler` | Build-time WASM guest compiler used by `rho build` |
| `wasm_frontend_default` | Minimal fallback frontend for empty libraries |
| `press-window` | Window host for `press:window`: opens a native window and presents RGBA8 frames. `rho build` embeds it in the produced executable |

## Quick start

```bash
LLVM_SYS_211_PREFIX=/usr/lib/llvm-21 cargo build --release
LLVM_SYS_211_PREFIX=/usr/lib/llvm-21 cargo build --release -p press-window
./target/release/rho init
./target/release/rho build
./press
```

The official download path is the [GitHub releases](https://github.com/press-lang/press/releases): download the `.deb`, `.rpm`, `.pkg.tar.zst` or the Linux `.tar.gz` archive, and verify it with `SHA256SUMS`. The packages install `rho`, `presslang`, `press_wasm_compiler`, `wasm_frontend_default` and `press-window` into `$PREFIX/bin`, plus the Press icons and the MIME types for `.pressl` source files (`text/x-pressl`, still a text file), `.Rhoplugin` plugin executables (`application/x-rhoplugin`, still executable) and `rho.list` (`text/x-rho-list`), so file managers show them with the Press icons.

`./install.sh` is a **developer build script only**. It builds the five binaries from source on your machine and needs Rust and LLVM 21. It is not the official download path; do not use it in CI.

### CI

CI uses the release packages and the non-interactive `rho CI` commands. It never opens a TUI and never asks a question. Every `rho CI` command checks its key against the `key` field in `rho.list`. A failed key check prints what is wrong, changes nothing, and exits with code 3. A valid key has at least 20 characters, 10 letters, 5 digits and 5 special symbols. `rho init` writes a valid key for you.

```bash
rho CI install @go "$PRESS_CI_KEY"
rho CI --build pressSRC/main.pressl "$PRESS_CI_KEY" --release
rho CI plug https://github.com/owner/plugin "$PRESS_CI_KEY"
rho CI unplug plugin "$PRESS_CI_KEY"
rho CI remove @go "$PRESS_CI_KEY"
```

`rho build --release` strips debug info and symbols. `rho clean` deletes generated build files and stale environment markers; `rho build --refresh` does the same before it builds. `rho build` also clears stale caches by itself when the sources or `ecosystems/*.toml` change.

`rho build` scans `.pressl` files for `steal()`/`use()`, writes `rho.list` and `pressINDEX/`, prepares language environments under `$HOME/.rho` (or `PRESS_RHO_HOME`), installs missing packages, lowers foreign calls through the WASM → LLVM lane (no host bridge), and links the executable with `ld.lld`. `steal(@language)` includes only the builtins of that language and installs no package; `steal(library @ language)` includes that library too. Missing host toolchains are installed into the language sandbox without root when possible; otherwise `rho` asks before using the system package manager. When an install needs permission in a terminal, `rho` shows a ratatui y/n box. A Rust guest crate in the project's `guest/` directory is copied into the Rust sandbox for a matching `steal( crate @ rust )`. When the `press-window` host is available, `rho build` embeds it in the produced executable, so `./press` opens the window with no separate host file.

## Example

```text
steal(@python)
print(str_concat(str_upper("hello"), "!"))@python
print(sqrt(9))@python
```

Press also builds without foreign dependencies:

```text
def(add, a, b)( a + b )
update(x = add(1, 2))
```

## What press provides

- In-process LLVM 21 optimization and object emission, with direct `ld.lld` linking; no C compiler driver is required.
- Native arrays and objects, mandatory automatic reference counting (ARC) with cycle collection, `tidy()`, `try`, and `spawn`/`join`.
- A standard library with math builtins (`sqrt`, `abs`, `floor`, `ceil`, `min`, `max`) and string builtins (`str_concat`, `str_upper`, `str_lower`, `str_trim`, `str_contains`, `str_starts`, `str_ends`, `str_substr`).
- `steal()` and `use()` for libraries from C, C++, C#, Go, Java, JavaScript, Kotlin, Lua, PHP, Python, Ruby, Rust, Swift, TypeScript and WebAssembly. `steal(@language)` includes only the language's builtins; `steal(library @ language)` includes that library as well.
- Compiling each library from any ecosystem to WASM at build time. C and Rust compile through clang and cargo; JavaScript, TypeScript, Lua, Ruby, Python, PHP, Go and Swift run their real language runtimes in the guest; Java and Kotlin compile through TeaVM 0.10.0; C# publishes through .NET 10 WASI/Mono. Native C/C++ extensions compile for wasm32-wasi for Python, PHP, JavaScript, Lua and Ruby. `contref`/component-model binaries are rejected with named validate errors. See [WASM Lane](https://github.com/press-lang/press/wiki/WASM-Lane).
- Plugins with the `@tag` call form. Set `"plugins": true` in `rho.list` and run `rho build` to build a single installable `*.Rhoplugin` binary with its manifest and `press-window` host embedded.
- Graphics windows through the `press:window` guest import module and the `press-window` host. [`examples/egui_demo`](examples/egui_demo) draws an egui window with a changing-colour "test passed" label; [`examples/window_demo`](examples/window_demo) is a minimal guest.
- A REPL interpreter (`presslang`) and agent tooling (`rho code`, `rho --agent`).

## Wiki

Read a wiki page from the terminal with `rho wiki <page>` (for example `rho wiki Syntax`), or list all pages with `rho wiki --list`.

- [Getting Started](https://github.com/press-lang/press/wiki/Getting-Started)
- [Installation](https://github.com/press-lang/press/wiki/Installation)
- [Syntax](https://github.com/press-lang/press/wiki/Syntax)
- [Builtins](https://github.com/press-lang/press/wiki/Builtins) — one page per builtin
- [Standard Library](https://github.com/press-lang/press/wiki/Stdlib) — math and string builtins
- [Steal and Use](https://github.com/press-lang/press/wiki/Steal-and-Use)
- [Foreign Calls](https://github.com/press-lang/press/wiki/Foreign-Calls)
- [Ecosystems](https://github.com/press-lang/press/wiki/Ecosystems)
- [Host Bridge](https://github.com/press-lang/press/wiki/Host-Bridge)
- [Plugins](https://github.com/press-lang/press/wiki/Plugins)
- [Press Window](https://github.com/press-lang/press/wiki/Press-Window)
- [Guest ABI](https://github.com/press-lang/press/wiki/Guest-ABI)
- [rho and tools](https://github.com/press-lang/press/wiki/rho)
- [Environment Store](https://github.com/press-lang/press/wiki/Environment-Store)
- [Building](https://github.com/press-lang/press/wiki/Building)

## Ecosystem

press is one repository: the compiler, `rho`, `presslang`, and the `press-window` host. Plugins are written in Press itself: set `"plugins": true` in `rho.list` and run `rho build` to write one `.Rhoplugin` file with the manifest and `press-window` host embedded. The interactive Manage view in `rho` installs and removes them. Dependency licence texts live in `license/`.

## License

MIT. See [`LICENSE`](LICENSE).
