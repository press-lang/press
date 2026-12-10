# press

press is a small LLVM-compiled language with a package tool (`rho`) for recording and installing dependencies from other language ecosystems into global language sandboxes. `rho` has just three commands — `rho build`, `rho help`, and `rho manage` (plugins and language environments) — and a chooser menu when run with no arguments. A REPL (`presslang`) is also available for ad-hoc evaluation of the expression subset.

## Binaries

| Binary | Purpose |
|--------|---------|
| `presslang` | REPL for ad-hoc evaluation of the press expression subset (interpreter) |
| `rho` | Package tool with three commands: `rho build`, `rho help`, `rho manage`; run with no arguments for a chooser menu |
| `press_bench` | Benchmark harness used by `bench/run.sh` |

All three binaries are built from this workspace.

## Quick start

Build the release binaries:

```bash
cargo build --release
```

press links LLVM 21. If `llvm-config` for LLVM 21 is not on `PATH`, point the build
at it first (see [Building](#building)):

```bash
LLVM_SYS_211_PREFIX=/usr/lib/llvm-21 cargo build --release
```

Run the REPL:

```bash
./target/release/presslang
```

Compile a project with dependencies:

```bash
mkdir -p pressSRC
cat > pressSRC/main.pressl <<'EOF'
steal( requests @ python )
steal( std @ js )
steal( lib @ c "git clone https://example.com/lib.git" )
EOF
./target/release/rho build
```

`rho build` scans every `.pressl` file in the project, generates `rho.list` and `pressINDEX/` from the `steal()`/`use()` forms it finds, and installs missing language libraries into the global sandbox under `$HOME/.rho`. Libraries already installed there are reused, so projects can share multiple language environments without leaving package directories in the project tree. The project is then built through LLVM. `rho build` takes an optional path: the project's `main.pressl` file, or the project directory. With no path it builds the current directory. On success it prints the executable path. On failure it prints one JSON object to stderr, with `error` and the failed `stage`, and exits non-zero, so a script never blocks on an error. Add `--json` (or set `RHO_JSON=1`) to get the success result as JSON too. A path inside `pressSRC/` builds the project above it.

`rho help` prints this command guide (also available as `rho --help` / `rho -h`). Anything that is not `build`, `help`, or `manage` is an error: the old `rho index`, `rho sandbox`, `rho env`, and `rho plugin` commands are gone — indexing now happens as part of `rho build`, and the rest lives under `rho manage`.

Set `PRESS_RHO_HOME` to use a different global store (useful for isolated installations and tests). The store used at build time is baked into the compiled shims, so a produced binary still finds its libraries when it is run without `PRESS_RHO_HOME` exported; setting it at run time overrides the baked path.

Running `rho` with no arguments in a terminal opens a chooser with just three options — `build`, `manage`, and `help`. Press `/` in the chooser to search your home directory for projects (directories containing `.pressl` files or a `rho.list`), filter the list as you type, and press Enter to run the chosen command inside that project. Choosing `build` searches the whole file system for projects with a `main.pressl`; filter the list and press Enter to build the selected project. Choosing `manage` opens a second chooser for plugins and language environments; the plugin manager searches for plugin directories (ones containing `plugin.json`), Enter shows the install plan and `y` installs it. Outside a terminal, `rho` prints its usage and exits.

In a terminal, `rho build` shows a progress view: each stage has a spinner, then a ✔ or ✘ with its duration, and the output of the running install or compile command streams into a log pane. Non-terminal runs (such as CI) print the same stages as plain text.

## Commands

`rho` has exactly three top-level commands:

| Command | What it does |
|---------|--------------|
| `rho build [<path>] [--json]` | Build a project. `<path>` is its `main.pressl` or its directory; with no path, the current directory (`pressSRC/main.pressl`, or `main.pressl`). Failures print one JSON object to stderr. Scans `.pressl` files for `steal()`/`use()`, writes `rho.list` and `pressINDEX/`, installs or reuses the language libraries in the global store (`$HOME/.rho`, or `$PRESS_RHO_HOME`), compiles the needed shims/plugins, and links `./press` via LLVM. |
| `rho help` | Show the usage guide (`rho --help` / `rho -h` work too). |
| `rho manage` | Manage plugins and language environments (details below). |

With no arguments in a terminal, `rho` opens the chooser shown above; outside a terminal it prints the usage guide.

### `rho manage`

Plugins and language environments are both managed through `rho manage`:

```bash
rho manage                          # terminal: chooser for plugins / environments; piped: lists both
rho manage plugins list             # installed plugins, with versions and exports
rho manage plugins inspect <tag> [version]
rho manage plugins install <dir>    # print the install plan only; nothing is installed from the CLI
rho manage plugins remove <tag> [version]
rho manage plugins pin <tag> [version]    # record a plugin version in press-plugins.json
rho manage plugins unpin <tag>

rho manage env                      # terminal: open the environment manager; piped: list environments
rho manage env list
rho manage env clear <language>|--all
rho manage env path <language>      # print a language's environment directory (e.g. ~/.rho/python)
```

Installing a plugin is deliberately interactive-only: `rho manage plugins install <dir>` shows exactly what would run (including the build commands and the `sha256` digest of the plugin source tree) and writes nothing; any `--yes`/`--force` flag is rejected. The actual install happens in `rho manage plugins` in a terminal, where you search for a plugin directory (one containing `plugin.json`), press Enter to see the plan, and `y` to install it.

In the environment manager, move with `↑`/`↓`, press `d` to clear the selected language, `a` to clear all, `r` to refresh, and `q` to quit; clearing always asks for confirmation.

## pressUI

pressUI is a declarative desktop UI plugin. It uses `egui` for input and
layout and `egui-wgpu` for the crystal surface shader. It is built from the
[`pressui/`](pressui/) crate in this repo and installed with
`rho manage plugins` (the install happens in the interactive manager; the CLI
`rho manage plugins install <dir>` only prints the install plan), then pinned
with `rho manage plugins pin pressui 0.1.0`; see
[`example/pressui/`](example/pressui/) for the build flow.

A UI is a zero-argument view function. The function is declarative: it
describes the current frame, while the runtime preserves control state between
frames.

```press
def view()(
  (
    background(9, 14, 28, 0.96)@pressUI,
    panel("main", 32, 28, 780, 520, 34, 58, 96, 0.58)@pressUI,
    heading("pressUI", 68, 58, 420, 48, 210, 230, 255, 0.95)@pressUI,
    label("Declarative crystal glass", 70, 108, 420, 32, 150, 185, 220, 0.72)@pressUI,
    button("ok", "Continue", 70, 180, 190, 52, 42, 126, 190, 0.72)@pressUI
  )
)

window("pressUI", 860, 600)@pressUI
run("view")@pressUI
```

Coordinates are `(x, y, width, height)` in egui points. Colors are
`(red, green, blue, alpha)`, with RGB channels from `0..=255` and alpha from
`0..=1`. The last four color arguments may be omitted from elements that
inherit the current theme color.

| Function | Purpose |
|----------|---------|
| `window(title, width, height)` | Configure the native application window |
| `background(r, g, b, a)` | Set the transparent application backdrop |
| `theme(r, g, b, a)` | Set the default element color |
| `panel(id, x, y, w, h, rgba)` | Add a crystal glass panel |
| `heading(text, x, y, w, h, rgba)` | Add a large title |
| `label(text, x, y, w, h, rgba)` | Add body text |
| `number(value, x, y, w, h, rgba)` | Add formatted numeric text |
| `button(id, text, x, y, w, h, rgba)` | Add a button; returns its click state |
| `text_input(id, initial, x, y, w, h, rgba)` | Add an editable text field |
| `slider(id, initial, min, max, x, y, w, h, rgba)` | Add a numeric slider |
| `checkbox(id, text, initial, x, y, w, h, rgba)` | Add a checkbox |
| `progress(value, x, y, w, h, rgba)` | Add a progress indicator (`0..=1`) |
| `separator(x, y, w, h, rgba)` | Add a separator rule |
| `store(key, value)` / `load(key, default)` | Persist numeric state |
| `run("view")` | Start the UI event loop |
| `quit()` | Close the application |

Interactive surfaces have four outward-sloping crystal facets. The WGSL shader
refracts a directional light field through each facet, with slight per-channel
dispersion, so opposite edges bend light in opposing directions. The complete
example lives in [`example/pressui/`](example/pressui/).

## Language syntax

The expression subset is small:

### Values

- Numbers: `42`, `3.14`, `-7`
- Strings: `"hello"`, `"line\nbreak"`
- Booleans: `true`, `false`
- Null: `null`

### Bindings

```
let( x = 3; x )
let( a, b = 5; a )
```

The form is `let( bindings; body )` where bindings are separated by `;` and the last expression is the body. A binding can be `name = default` or just `name`.

`update name = value` introduces a mutable variable, and a later `update` of the
same name replaces its value:

```
update x = 1
update x = x + 1
x                 // 2
```

### Conditionals

```
if (1) ( 42 )
if (0) ( 1 ) else ( 2 )
```

The condition is in parentheses. The then-block and else-block are in parentheses.

### Loops

```
loop (0) ( 42 )   // zero iterations, returns null
loop (1) ( 42 )   // infinite loop (condition 1 is always truthy)
```

The loop evaluates the condition each iteration. If the condition is falsy, the loop stops and returns null.

### Functions

```
def f(x) ( x )
f(2)
def add(a, b) ( a )
add(1, 2)
```

`def name(params) ( body )` defines a function. Calls use `name(arg1, arg2, ...)`. Each call evaluates the body in a fresh scope where params are bound to the argument values.

### Arrays

```
update a = arr(10)   // 10-element array, zero-filled
get(a, 3)            // read element 3
set(a, 3, 42)        // write element 3
len(a)               // 10
```

`arr` allocates a native block of `press_val`; `get`, `set` and `len` lower to
direct indexing, so stateful programs do not cross into another language to
read or write state.

### Imports (steal)

```
steal( requests @ python )
steal( lib @ c "git clone https://example.com/lib.git" )
```

The only accepted form is `steal( library @ language ["custom command"] )` — with the `@ language` (and optional custom command) inside the parens. The `steal( library ) @ language` form (with `@ language` outside the parens) is no longer supported and is rejected.

A custom command is an optional quoted string after the language:

```
steal( lib @ c "git clone https://example.com/lib.git" )
steal( lib2 @ c "sudo apt install -y libfoo-dev" )
```

When a custom command is present it is used instead of the language's built-in install template for that entry.

**Working directory change:** a custom command runs with the language environment directory (`$HOME/.rho/<language>/`, or `PRESS_RHO_HOME`) as its working directory, not the project root. Earlier versions ran it from the project root, so a custom command that uses a relative path (for example `./vendor/lib`) must be updated to use an absolute path or the `{sandbox}` placeholder.

Custom commands run through `sh -c` with these placeholders substituted first:

- `{lib}` — the library name from `steal()`
- `{sandbox}` — the absolute path of the language environment directory

For example: `steal( lib @ c "git clone https://example.com/lib.git {sandbox}/{lib}" )`.

A steal can be aliased, and `use()` pulls a library's members into scope
without binding the library itself:

```
steal( numpy @ python as np )   // bind this steal under the shorter name `np`
use( requests @ python )        // bring a library's members into scope
```

### Foreign calls

A bare call is resolved once per module against the steals and uses in scope;
the ecosystem is no longer repeated on every call. An explicit suffix still
wins when inference would be ambiguous:

```
inc(41)          // resolved from the module's steal/use scope
inc(41)@python   // explicit override
```

## What it does

- Press code names libraries from other ecosystems with `steal()` and possibly `use()`.
- Foreign names are resolved once per module by `src/resolve.rs`, shared by codegen and the interpreter, so a call is bound at compile time instead of carrying an `@language` annotation to every site.
- `rho build` also writes `pressINDEX/<language>/<library>.json` member lists (there is no separate index command); the resolver uses them for `use()` members and "did you mean" errors.
- `rho build` generates `rho.list` from `.pressl` files, installs missing libraries into the global sandbox under `$HOME/.rho/<language>/`, reuses libraries already installed there, compiles the required shims, and builds the project through LLVM. It returns the executable path on success, or an error on failure.
- `rho manage env path <language>` prints a language's global environment directory.
- `rho manage` (in a terminal) opens a chooser for plug-ins and language environments. The environment manager can inspect installed languages, clear one language, or clear every language environment. Move with `↑`/`↓`, press `d` to clear the selected language, `a` to clear all, `r` to refresh, and `q` to quit; clearing asks for confirmation. Non-interactive equivalents are `rho manage env list`, `rho manage env clear <language>|--all`, and `rho manage env path <language>`. Plug-ins are managed the same way: `rho manage plugins list|inspect|remove|pin|unpin`, and `rho manage plugins install <dir>` shows the install plan (installation itself happens only in the interactive manager).

## Project layout

- `main.pressl` — entry point when `pressSRC/main.pressl` does not exist.
- `pressSRC/` — directory that holds `.pressl` source files.
- `rho.list` — project dependency record, committed to version control like `go.mod` or `Cargo.toml`. `rho build` regenerates it from the `steal()` forms. Each entry is `{"language": "...", "library": "...", "command": null or "..."}`, grouped by language.
- `pressINDEX/<language>/<library>.json` — member lists written by `rho build` for the resolver (hand-curated files are never overwritten). Generated, and git-ignored.
- `press`, `press.ll`, `press.o`, and (for plugin projects) `press_plugins_gen.c` — generated by `rho build` in the project root. Git-ignored; `rho.list` and `press-plugins.json` are the committed records.

Language packages are not project files. They live in the global `$HOME/.rho/<language>/` sandbox (or `PRESS_RHO_HOME`), with a per-language manifest recording successful installations.

## Supported ecosystems

Languages are registry data, not Rust code: one TOML file per entry in
[`ecosystems/`](ecosystems). Adding a language is a new file (plus, if it needs
a shim, a pointer to the shim source, and an entry in the embedded registry in
`src/ecosystem.rs`). A directory passed to `load_registry_from_dir` overrides
the embedded set without recompiling `rho`. `tests/import_all_languages_test.rs`
keeps the two in sync and imports every language through the real compile path.

| Language keys | Manager | Install |
|---------------|---------|---------|
| `python`, `py`, `py3` | pip | Auto (`pip3 install --target ...`) |
| `python-binary` / `python-wheel` | pip | Wheel-only variants |
| `javascript`, `js`, `node`, `nodejs` | npm | Auto (`npm install --prefix ...`) |
| `typescript` | npm | Auto (`npm install --save-dev ...`) |
| `rust` | cargo | Auto (sandboxed `cargo add`) |
| `go` | go | Auto (sandboxed `go get`) |
| `ruby`, `rb`, `ruby3`, `mri` | gem | Auto (`gem install --install-dir ...`) |
| `lua`, `lua5`, `lua54` | luarocks | Auto (`luarocks --tree ... install`) |
| `java`, `jvm`, `kotlin` | JVM | Shared JVM shim; custom install |
| `wasm`, `wat`, `wasm32` | - | Registry entry for the Wasm shim |
| `worker`, `any`, `fallback` | - | Persistent-worker shim for runtimes that cannot be embedded |
| `c`, `cpp`, `csharp`, `php`, `swift` | host tool | Custom commands / host toolchain |
| `custom` | - | Declares a library with no automatic install |

Every language is treated equally: each has a sandbox directory under the
global `$HOME/.rho/` store, and `rho build` installs missing dependencies there
through the language's package manager or a custom command. Languages without
a built-in install template rely on custom commands in `steal()`.

### Foreign backends

The foreign ABI is one NaN-boxed `press_val` contract
(`runtime/press_shim.h`, mirrored by `src/abi.rs`). `rho build` compiles the
shims a project needs, localizes their symbols, and links them; generated IR
declares weak getters, so a binary without a shim returns an error value rather
than failing to link.

| Shim | Runtime model |
|------|---------------|
| `shims/python` | One persistent `python3` child; no CPython headers required |
| `shims/node` | One embedded Node/V8 environment |
| `shims/jvm` | One shared `JNI_CreateJavaVM` for Java/Kotlin |
| `shims/ruby` | Embedded `libruby`, `rb_protect` around every call |
| `shims/lua` | Embedded Lua, `lua_pcall` around every call |
| `shims/wasm` | Wasmtime engine and guest module |
| `shims/worker` | Forked persistent worker over shared-memory mailboxes |

Each shim maps guest exceptions onto `PRESS_STATUS_THROW`; a guest traceback
never reaches the host as a crash.

## Source layout

- `src/main.rs` — presslang REPL (expression subset)
- `src/rho.rs` — `rho` binary (`build`, `help`, `manage`, and the no-argument chooser)
- `src/rho_plugin.rs` — `rho manage plugins` subcommands (`install`, `list`, `inspect`, `remove`, `pin`, `unpin`)
- `src/rho_ui.rs` — ratatui views for `rho`: the build progress log, the build/manage/help chooser, the manage chooser, and the plugin/environment managers
- `src/plugins.rs` — plugin discovery, install plans, pinning, and the installed-plugin store
- `src/codegen.rs` — LLVM codegen: NaN-boxed values, unboxed locals, native arrays, foreign calls
- `src/value.rs` — `press_val` NaN-boxing constants and encode/decode helpers
- `src/abi.rs` — Rust mirror of the C shim ABI plus the compile-time getter table
- `src/resolve.rs` — shared `steal()`/`use()` name resolver for codegen and the interpreter
- `src/rho_scan.rs` — AST-based `steal()` scanner used by `rho`
- `src/ecosystem.rs` — TOML registry loader and `rho.list` types
- `src/environment.rs` — global language sandbox, installation manifests, and environment management
- `src/parser.rs` — expression parser including `steal()`, `use()` and `as` aliases
- `src/eval.rs` — interpreter for the REPL
- `src/expr.rs` — expression/value types
- `src/lib.rs` — library root
- `ecosystems/` — one TOML file per language
- `runtime/press_shim.h` — the stable foreign ABI header
- `shims/` — one implementation per foreign backend
- `bench/` — fixtures, C references and `run.sh`; results live in `BENCH.md`
- `pressui/` — the pressUI plugin crate (egui + egui-wgpu); see [`example/pressui/`](example/pressui/)
- `example/` — the Pong example (`example/README.md`) and the pressUI example (`example/pressui/README.md`)

## Building

### From source

```bash
cargo build --release
```

This produces `target/release/presslang`, `target/release/rho` and
`target/release/press_bench`.

### Requirements for `rho build`

Building press itself needs LLVM 21 development files. With the distro layout:

```bash
LLVM_SYS_211_PREFIX=/usr/lib/llvm-21 cargo build --release
```

`rho build` needs `llc` and a C/C++ toolchain (`gcc`/`g++` or `clang`), plus the
host toolchains for the languages used in the project (pip, npm, cargo, go,
...). A shim that needs development files is built only when its language is
present; missing files make that shim a build error, not a runtime surprise.
When a host toolchain is missing, `rho build` asks before installing it through
the first supported package manager it finds (`apt`, `dnf`, `zypper` or
`pacman`); if you decline, or no package mapping exists for that manager, it
reports which command to install and verify. Package names come from the
`pkg_<manager>` keys in each language's file under `ecosystems/`. Installs need
sudo; `rho build` checks the password before starting so the build does not
stall. Non-interactive runs never prompt and never install.

### Release .deb package (Ubuntu)

Every run of the `Build compiler + rho` workflow (`build-compiler-rho.yml`,
on pushes, pull requests and manual runs) produces a `presslang` `.deb`
package. Its version is the Cargo version plus the short commit, for example
`0.1.0+gitc82acee`. The package artifact is `presslang-deb-ubuntu-latest`.

Tagged releases through `build.yml` produce the same package with the tag as
the version (`v0.1.0` becomes `0.1.0`):

```bash
# Trigger a release build
git tag v0.1.0
git push origin v0.1.0
```

The `build.yml` workflow runs on tag pushes and produces:

- `presslang` and `rho` release binaries (artifact: `press-binaries`)
- A `.deb` package (artifact: `presslang-deb`)

To install the `.deb` on Ubuntu:

```bash
sudo dpkg -i presslang.deb
```

Or with `apt`:

```bash
sudo apt install ./presslang.deb
```

The package installs `presslang` and `rho` into `/usr/bin`.

### CI test workflow

The `test.yml` workflow runs on every push and pull request to `main` or
`master`. It installs LLVM 21, then:

- Checks the build with `cargo check --all-targets`
- Runs `cargo fmt --check`
- Runs `cargo clippy --all-targets`
- Runs `cargo test --no-fail-fast`

It runs on `ubuntu-latest`, which also installs `g++`, `python3`, `ruby-dev`,
`liblua5.4-dev` and `default-jdk` so the backend tests execute instead of
skipping. macOS and Windows are not supported. A shim whose development files
are absent still skips its tests rather than failing.

## Running tests

```bash
cargo test
```

Test files:

- `tests/repl_test.rs` — REPL end-to-end: `def`, `let`, `if`, `loop`, `steal`, literals
- `tests/codegen_test.rs` — LLVM IR shape: no allocation on the arithmetic path, NaN-boxing, native arrays
- `tests/parser_eval_test.rs` — parser and interpreter behavior
- `tests/resolve_test.rs` — steal/use resolution order, aliases, shadowing and ambiguity errors
- `tests/rho_test.rs` — `rho` scanner and `rho.list` output
- `tests/shim_test.rs` — one backend per shim: numeric call, string call, exception-to-error, and a 10⁶-crossing loop; tests skip when a runtime's development files are absent. Point `LUA_CFLAGS`, `RUBY_CFLAGS` or `WASMTIME_CFLAGS` at a non-system prefix (the value must contain an `-I`) and the matching tests   run against those files instead.
- `tests/import_all_languages_test.rs` — imports every language in `ecosystems/`: checks the compiled registry matches the on-disk TOML files exactly, then parses, resolves, `rho`-scans and LLVM-compiles `steal( lib @ <language> )` for each primary key, alias and `use()` spelling. Adding a language file without embedding it in `environment_languages()` fails this test.
- `tests/plugin_test.rs` — plugin install plans, pinning (`press-plugins.json`), and the `rho manage plugins` / `rho manage env` CLI surface.
- `tests/environment_cli_test.rs` — `rho manage env list|clear|path` against a temporary `PRESS_RHO_HOME`.

## Status

Press compiles ahead of time through LLVM. Values are NaN-boxed, numeric locals
stay unboxed, arrays are native, and foreign calls go through one stable ABI
with compile-time resolution. Seven backends are implemented (Python, Node/JS,
JVM, Ruby, Lua, Wasm, persistent worker). Current performance deltas and the
migration plan are recorded in [`BENCH.md`](BENCH.md) and
[`press-performance-migration-amp-multi-language-plan.md`](press-performance-migration-amp-multi-language-plan.md).

## Known limitations

These are deliberate decisions from the migration plan, documented rather than
half-implemented:

- **Linux only.** macOS and Windows are not supported.
- **64-bit targets only.** A `press_val` is a NaN-boxed `u64`: an `f64` inline,
  otherwise a tag plus a 48-bit payload. This assumes 64-bit pointers that fit
  in 48 bits (x86-64 and aarch64 Linux); 32-bit targets are not supported.
- **No cycle collector.** `press_retain` and `press_release` are no-ops; numbers,
  booleans and null are immediates and string literals are immortal globals.
  Native arrays are `calloc`'d blocks that live until `free(a)` or process exit,
  so a program that allocates arrays in a loop without freeing them grows RSS.
- **Shims are process-global and not thread-safe.** Each backend owns one
  runtime per process (one Node environment, one JVM, one Lua state, one Python
  child). `spawn()` therefore rejects a target that reaches a foreign call at
  compile time, and `join()` is the only synchronization point; the interpreter
  runs `spawn` inline.

## License

MIT
