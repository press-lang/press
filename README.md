# press

press is a small LLVM-compiled language with a package tool (`rho`) for recording and installing dependencies from other language ecosystems into global language sandboxes. `rho` has four commands — `rho init`, `rho build`, `rho code` (write Press code with a coding agent), and `rho help` — plus a chooser menu when run with no arguments. The menu also opens the `manage` view for plugins and language environments; there is no `rho manage` command. A REPL (`presslang`) is also available for ad-hoc evaluation of the expression subset.

## Binaries

| Binary | Purpose |
|--------|---------|
| `presslang` | REPL for ad-hoc evaluation of the press expression subset (interpreter) |
| `rho` | Package tool with `rho init`, `rho build`, `rho code`, `rho help`; run with no arguments for a chooser menu (which also opens `manage`) |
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

`rho help` prints this command guide (also available as `rho --help` / `rho -h`). Anything that is not `init`, `build`, `code`, or `help` is an error: the old `rho index`, `rho sandbox`, `rho env`, `rho plugin`, and `rho manage` commands are gone — indexing now happens as part of `rho build`, and plugins and language environments live in the interactive `manage` view of the no-argument menu.

Set `PRESS_RHO_HOME` to use a different global store (useful for isolated installations and tests). The store used at build time is baked into the compiled shims, so a produced binary still finds its libraries when it is run without `PRESS_RHO_HOME` exported; setting it at run time overrides the baked path.

### The press ecosystem

press is four sibling repositories that move together — a change in one
that breaks the ABI, the registry, the pin file, or a Pong marker is not
done:

| Repo | Role |
|---|---|
| `press` (this repo) | Compiler + `rho` + `presslang` REPL (LLVM 21, `ratatui`, `rayon`) |
| [`pressUI`](https://github.com/press-lang/pressUI) | The `pressUI` plugin executable (crystal-glass UI), built on the SDK below |
| [`press-rs-lib`](https://github.com/press-lang/press-rs-lib) | `press-plugin` Rust SDK, plugin protocol v1 (`PROTOCOL.md`) |
| [`press-test`](https://github.com/press-lang/press-test) | End-to-end suite: one Pong per registry language + `pressui-demo` |

Dependency licence texts for every repo live in its `license/` tree
(regenerate with `license/tools/generate_licenses.py`; CI: `--check`) —
this repo's is [`license/INDEX.md`](license/INDEX.md). The ecosystem
roadmap and open decisions (D1–D12) are in
`press-optimisation-and-improvement-plan.md`.

Running `rho` with no arguments in a terminal opens a chooser with just four options — `build`, `code`, `manage`, and `help`. Press `/` in the chooser to search your home directory for projects (directories containing `.pressl` files or a `rho.list`), filter the list as you type, and press Enter to run the chosen command inside that project. Choosing `build` searches the whole file system for projects with a `main.pressl`; filter the list and press Enter to build the selected project. Choosing `manage` opens a second chooser for plugins and language environments; the plugin manager searches for plugin directories (ones containing `plugin.json`), Enter shows the install plan and `y` installs it. Outside a terminal, `rho` prints its usage and exits.

In a terminal, `rho build` shows a progress view: each stage has a spinner, then a ✔ or ✘ with its duration, and the output of the running install or compile command streams into a log pane. Non-terminal runs (such as CI) print the same stages as plain text.

## Commands

`rho` has exactly four top-level commands:

| Command | What it does |
|---------|--------------|
| `rho init` | Create the starter project layout in the current directory: `pressSRC/main.pressl` and an empty `rho.list`. Refuses to run if `pressSRC`, `main.pressl`, or `rho.list` already exists. |
| `rho build [<path>] [--json]` | Build a project. `<path>` is its `main.pressl` or its directory; with no path, the current directory (`pressSRC/main.pressl`, or `main.pressl`). Failures print one JSON object to stderr. Scans `.pressl` files for `steal()`/`use()`, writes `rho.list` and `pressINDEX/`, installs or reuses the language libraries in the global store (`$HOME/.rho`, or `$PRESS_RHO_HOME`), compiles the needed shims/plugins, and links the executable (named by `binary` in `rho.list`, default `./press`) via LLVM. |
| `rho code [<prompt>]` | Write Press code with a coding agent. In a terminal with no prompt argument, a prompt screen takes the request and lets you pick a detected agent (Tab). Rho writes `press-dictionary.md` (Press syntax, native builtins and the installed plugins) in the project root and starts the agent with a prompt that names that file. With a prompt argument, `RHO_AGENT` picks the agent and the first supported agent is used otherwise. |
| `rho help` | Show the usage guide (`rho --help` / `rho -h` work too). |

With no arguments in a terminal, `rho` opens the chooser shown above; outside a terminal it prints the usage guide.

### `rho code`

`rho code` writes Press code with a coding agent. In a terminal, run `rho code`
with no arguments to open the prompt screen: type the request on the left, read
the Press dictionary on the right (`↑`/`↓`, `PgUp`/`PgDn` scroll), pick an agent
with `Tab`, press `Enter` to send, or `Esc` to cancel.

The dictionary lists the Press syntax, the native builtins, and the functions of
every installed plugin. It is written to `press-dictionary.md` in the project
root each time, so it changes after a plugin install or removal. Rho then
starts the agent in the project directory with your request and a rule to read
that file and check its work with `rho build`. Only agents that support both
MCP and ACP are listed. Supported agents include `claude`, `codex`, `opencode`,
`gemini`, `cursor`, `cline`, `qwen`, `kilo`, `kiro`, `copilot`, `droid`, `vibe`,
`auggie`, `devin`, `agy`, `junie`, and `goose`. `rho --agent agents scan`
detects all known MCP+ACP agents (`kimi`, `crush`, `amp`, `grok`, `pi`,
`openclaw`, `nanocoder`, and others); agents without a documented interactive
prompt are detected but not offered by `rho code`. `rho code <prompt>` skips
the prompt screen and uses `RHO_AGENT` when set.

### `manage` (from the chooser menu only)

Plugins and language environments are managed through the `manage` entry in
the no-argument chooser menu (run `rho` in a terminal). There is no `rho manage`
command: typing `rho manage` is an unknown-command error.

The `manage` view requires a terminal and verifies the system (sudo) password
before opening. There are no non-interactive subcommands; plugins and language
environments are managed inside the TUI, where you search for a plugin
directory (one containing `plugin.json`), press Enter to see the install plan,
and `y` to install it, and use ↑/↓, d, a, r and q in the environment manager.

In the environment manager, move with `↑`/`↓`, press `d` to clear the selected language, `a` to clear all, `r` to refresh, and `q` to quit; clearing always asks for confirmation.

## pressUI

pressUI is a declarative desktop UI plugin. It uses `egui` for input and
layout and `egui-wgpu` for the crystal surface shader. Canonical source is the
[`pressUI/`](https://github.com/press-lang/pressUI) plugin executable
(D4 plugin-only decision, confirmed rev 15; the deprecated built-in
`press/pressui/` crate was deleted in rev 16 — no duplicate remains).
Install from
the `manage` entry of the `rho` chooser menu in a terminal (the plugin manager asks before installing), then
pin pressui in `press-plugins.json`; see
[`example/pressui/`](example/pressui/) for the build flow.

A UI is a zero-argument view function. The function is declarative: it
describes the current frame, while the runtime preserves control state between
frames.

```press
def (view())(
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

### Operators

Binary operators work on numbers: `+`, `-`, `*`, `/`, and the comparisons
`==`, `!=`, `<`, `<=`, `>`, `>=`. `*` and `/` bind tightest, then `+` and
`-`, then comparisons. Operators are left-associative.

```
1 + 2 * 3          // 7
(x + 1) / 2
x < 10
-x                 // unary minus
```

### Bindings

```
let( x = 3; x )
let( a, b = 5; a )
```

The form is `let( bindings; body )` where bindings are separated by `;` and the last expression is the body. A binding can be `name = default` or just `name`. At top level, `let( bindings )` without a body binds the names for the statements that follow it.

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
if (0) ( 1 )else( 2 )
```

The condition is in parentheses. The then-block and else-block are in parentheses. A space before `else` is allowed: both `)else(` and `) else (` work.

### Loops

```
loop (0) ( 42 )   // zero iterations, returns null
loop (1) ( 42 )   // infinite loop (condition 1 is always truthy)
```

The loop evaluates the condition each iteration. If the condition is falsy, the loop stops and returns null.

### Functions

```
def (f(x))( x )
f(2)
def (add(a, b))( a )
add(1, 2)
```

`def (name(params))( body )` defines a function. Calls use `name(arg1, arg2, ...)`. Each call evaluates the body in a fresh scope where params are bound to the argument values.

### Tags

```
def(@mytag)
def (f(x)@mytag)( x + 1 )
f(2)@mytag            // 3
```

`def(@tag)` creates a tag. A function defined with `def (name(params)@tag)( body )` belongs to that tag, and the tag must be created first. Call tagged functions with `name(args)@tag`. Untagged functions are called without a tag.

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

### Objects (maps and structs)

Objects are one value type used for both maps and structs. They are written as
object literals with string keys:

```
update m = { "a": 42, "b": 7 }
get(m, "a")            // 42; missing keys return null
set(m, "a", 9)         // update an existing key, or add a new one
set(m, "child", { "x": 5 })
len(m)                 // number of entries
free(m)                // release early
```

Objects are NaN-boxed with `TAG_OBJECT` and use the same ARC block layout as
arrays (`[count: i64][key, value] * count`), so the parser, type checker, LLVM
codegen, reference counting, interpreter, plugin wire protocol and WASM host
bridge all carry objects. Keys must be strings.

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
wins when inference would be ambiguous, but the language must be stolen first:

```
inc(41)          // resolved from the module's steal/use scope
inc(41)@python   // explicit override; requires steal(... @ python) above
```

## What it does

- Press code names libraries from other ecosystems with `steal()` and possibly `use()`.
- Foreign names are resolved once per module by `src/resolve.rs`, shared by codegen and the interpreter, so a call is bound at compile time instead of carrying an `@language` annotation to every site.
- `rho build` also writes `pressINDEX/<language>/<library>.json` member lists (there is no separate index command); the resolver uses them for `use()` members and "did you mean" errors.
- `rho build` generates `rho.list` from `.pressl` files, installs missing libraries into the global sandbox under `$HOME/.rho/<language>/`, reuses libraries already installed there, compiles the required shims, and builds the project through LLVM. It returns the executable path on success, or an error on failure.
- The chooser menu's `manage` entry (run `rho` with no arguments in a terminal) opens a chooser for plug-ins and language environments. The environment manager can inspect installed languages, clear one language, or clear every language environment. Move with `↑`/`↓`, press `d` to clear the selected language, `a` to clear all, `r` to refresh, and `q` to quit; clearing asks for confirmation. There is no `rho manage` command and no non-interactive subcommand.

## Project layout

- `main.pressl` — entry point when `pressSRC/main.pressl` does not exist.
- `pressSRC/` — directory that holds `.pressl` source files.
- `rho.list` — project dependency record, committed to version control like `go.mod` or `Cargo.toml`. `rho build` regenerates the dependency entries from the `steal()` forms and keeps the user fields: `"binary": "<name>"` (output executable, default `press`), `"runtimes"` pins (`{"<language>": {"version": "...", "url": "...", "sha256": "..."}}`, cached under `$HOME/.rho/runtime/<language>/<version>/`) and `"bridge"` (`["python:requests"]` forces the host bridge). Each dependency entry is `{"language": "...", "library": "...", "command": null or "..."}`, grouped by language.
- `pressINDEX/<language>/<library>.json` — member lists written by `rho build` for the resolver (hand-curated files are never overwritten). Generated, and git-ignored.
- `press`, `press.ll`, `press.o`, and (for plugin projects) `press_plugins_gen.c` — generated by `rho build` in the project root. Git-ignored; `rho.list` and `press-plugins.json` are the committed records.
- `press-dictionary.md` — the Press language and installed-plugin dictionary written by `rho code`. Generated, and git-ignored.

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
| `java`, `jvm`, `kotlin` | JVM | WASM frontend; JVM toolchain |
| `wasm-aot`, `wasmaot` | - | Static WASM guest lowered through the WASM lane |
| `c`, `cpp`, `csharp`, `php`, `swift` | host tool | WASM frontend; WASM source/library or host bridge |

Every language is treated equally: each has a sandbox directory under the
global `$HOME/.rho/` store, and `rho build` installs missing dependencies there
through the language's package manager or a custom command. Languages without
a built-in install template rely on custom commands in `steal()`.

### Foreign backends

The foreign ABI is one NaN-boxed `press_val` contract
(`src/press_shim.h`, mirrored by `src/abi.rs`). `rho build` compiles the
shims a project needs, localizes their symbols, and links them; generated IR
declares weak getters, so a binary without a shim returns an error value rather
than failing to link.

| Lane | Runtime model |
|------|---------------|
| `wasm-frontend` | `press_wasm_frontend` emits one guest module per stolen library; each library is one object and each language links one shared runtime object |
| `wasm-aot` | Static `.wasm` guest lowered by `press::wasm_lower` |

No per-language Rust shim crate is compiled or linked. Guest exceptions map
to `PRESS_STATUS_THROW`; a guest traceback never reaches the host as a crash.
A package with native files (or one forced with `rho.list` `"bridge"`)
runs through the host bridge instead. The build says so; one persistent host
process per language serves the main thread, and a spawned thread gets a
short-lived host process. Loader scripts live in `src/bridge.rs` and
`src/bridge_scripts.rs`.

## Source layout

- `src/main.rs` — presslang REPL (expression subset)
- `src/rho.rs` — `rho` binary (`init`, `build`, `code`, `help`, and the no-argument chooser)
- `src/rho_plugin.rs` — pin hint shown by the interactive plugin manager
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
- `src/press_shim.h` — the stable foreign ABI header
- `src/backends/wasm-aot/` — the static guest module lowered by the WASM lane
- `src/bridge.rs` — host-bridge detection and embedded loader scripts
- `src/press-rt/` — plugin host + ARC runtime crate
- `bench/` — fixtures, C references and `run.sh`; results live in `BENCH.md`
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

To cross-build a 32-bit Linux program from a 64-bit host, install the i686
Rust target and the i386 CRT/libc, then set `PRESS_TARGET`:

```bash
rustup target add i686-unknown-linux-gnu
sudo apt-get install -y gcc-multilib libc6-dev-i386
PRESS_TARGET=i686-unknown-linux-gnu rho build
```

`PRESS_TARGET` selects the LLVM triple for object emission, linking and the
`press_rt` build. On Windows `rho help` and the compiler build, but `rho build`
is not supported yet (its plugin host, host bridge and `spawn()` use Unix
interfaces).

`rho build` needs no C toolchain at all (plan §18, completed in revision
15): press optimises (`default<O2>`) and emits objects in-process, shims
are Rust `staticlib` crates or WASM modules lowered in-process
(`press::wasm_lower`, plan §4), the plugin host is the Rust `press_rt`
crate, and the final link is `ld.lld` directly (found on `PATH`, under
`LLVM_SYS_211_PREFIX`, or in `/usr/lib/llvm-*/bin`). It does **not** need
`llc`, `gcc` or `g++`. It also needs the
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

### Release packages and binaries (Ubuntu, Fedora, Arch Linux, macOS, Windows)

Every run of the `Build compiler + rho` workflow (`build-compiler-rho.yml`,
on pushes, pull requests and manual runs) produces a package for each
distro. Their versions are the Cargo version plus the short commit, for
example `0.1.0+gitc82acee`:

- Ubuntu/Debian `.deb` (artifact: `presslang-deb-ubuntu-latest`)
- Fedora `.rpm` (artifact: `presslang-rpm-fedora-latest`)
- Arch Linux `.pkg.tar.zst` (artifact: `presslang-pacman-arch-latest`)

Tagged releases through `build.yml` produce the same packages with the tag as
the version (`v0.1.0` becomes `0.1.0`):

```bash
# Trigger a release build
git tag v0.1.0
git push origin v0.1.0
```

The `build.yml` workflow runs on tag pushes, builds `presslang` and `rho` on
Linux, macOS and Windows, and produces:

- Linux binaries `presslang` and `rho` (artifact: `press-binaries-ubuntu-latest`)
- A macOS archive `presslang-macos-<arch>.tar.gz` containing both binaries
  (artifact: `press-binaries-macos-latest`)
- A Windows archive `presslang-windows-<arch>.zip` containing both binaries
  (artifact: `press-binaries-windows-latest`)
- A `.deb` package (artifact: `presslang-deb`)
- A `.rpm` package (artifact: `presslang-rpm`)
- An Arch Linux package (artifact: `presslang-pacman`)
- A GitHub Release named after the tag, with these files attached:
  `presslang`, `rho`, `presslang-macos-<arch>.tar.gz`,
  `presslang-windows-<arch>.zip`, `presslang.deb`, `presslang.rpm` and
  `presslang.pkg.tar.zst`

Install the package for your distro:

```bash
# Ubuntu/Debian
sudo apt install ./presslang.deb
# Fedora
sudo dnf install ./presslang.rpm
# Arch Linux
sudo pacman -U ./presslang.pkg.tar.zst
```

Each package installs `presslang` and `rho` into `/usr/bin`.

`install.sh` installs `rho` (the TUI app) and `presslang` from a source
checkout on Linux (x86_64, aarch64, i686), macOS (x86_64, arm64) and Windows
x86_64 (Git Bash / MSYS2). It first prints the status of every dependency
(`rustup`, LLVM 21, `lld`, a C linker, `git` and `curl`/`wget`), installs the
missing ones, builds the two release binaries for the current OS and machine
with the version from `Cargo.toml` plus the short commit, and copies them into
`$PREFIX/bin` (default `$HOME/.local/bin`). On Linux it uses
`apt`/`dnf`/`pacman`/`zypper` (with the repository's `llvm.sh` on
Debian/Ubuntu), on macOS Homebrew (installed if missing), and on Windows the
prebuilt LLVM 21 package for x86_64 and `winget` for missing build tools.

When the script installed a dependency itself and that dependency did not
exist before, it removes it again at the end: package-manager packages are
compared against a snapshot taken before the first install, a temporary
`rustup` toolchain and temporary Windows LLVM are deleted with their work
directory, and added apt.llvm.org repository files are removed. Dependencies
that existed before are left unchanged. Pass `--keep-deps` (or set
`KEEP_DEPS=1`) to keep the installed dependencies and the temporary tools.
The dependency status recorded before installation is printed again at the
end.

```bash
./install.sh              # Linux / macOS
./install.sh --keep-deps  # keep installed dependencies
# Windows: run the same command from Git Bash
```

The Fedora and Arch jobs run in `fedora:latest` and `archlinux:latest`
containers and install each distro's LLVM 21 development package through
`.github/scripts/install-llvm21.sh`. They link to the distro shared
`libLLVM`, and their packages require the matching runtime library.

### CI test workflow

The `test.yml` workflow runs on every push and pull request to `main` or
`master`. It installs LLVM 21, then:

- Checks the build with `cargo check --all-targets`
- Runs `cargo fmt --check`
- Runs `cargo clippy --all-targets`
- Runs `cargo test --no-fail-fast`

It runs on `ubuntu-latest`, `macos-latest` and `windows-latest` (with LLVM 21
from Homebrew on macOS and Chocolatey on Windows), and on Fedora and Arch
Linux containers (`test-fedora`, `test-arch`). The Ubuntu job installs
`python3`, `ruby-dev`, `liblua5.4-dev` and `default-jdk`; the Fedora and Arch
jobs install the equivalent distro packages plus LLVM 21 so the backend tests
execute instead of skipping. A separate `test-32bit` job installs the i686
Rust target plus `gcc-multilib` and `libc6-dev-i386`, then runs
`tests/target32_test.rs`. On Windows, the Unix-only `rho build` and linking
integration tests are compiled out; parser, interpreter, resolver, scanner,
REPL and unit tests run there. A shim whose development files are absent still
skips its tests rather than failing.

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
- `tests/import_all_languages_test.rs` — imports every language in `ecosystems/`: checks the compiled registry matches the on-disk TOML files exactly, then parses, resolves, `rho`-scans and LLVM-compiles `steal( lib @ <language> )` for each primary key, alias and `use()` spelling. Adding a language file without embedding it in `environment_languages()` fails this test.
- `tests/wasm_lower_test.rs` — the WASM→LLVM lane (§4): differential vs Node on hand-written fixtures, full-host-access WASI imports, multi-result ABI stub, and the §21.5 `wasm-smith` fuzz gate; skips when `wat2wasm`/`node`/`rustc` are absent.
- `tests/registry_wasm_frontend_all_test.rs`, `tests/registry_wasm_frontend_build_test.rs` — all-backend WASM frontend registry/build/run checks, Python spawn, and fallback-frontend refusal.
- `tests/arc_test.rs` — mandatory ARC (no ARC flags; `--arc`/`--no-arc` are unknown), retain/release behaviour, immortal literals, ATOMIC selection under `spawn`, bounded RSS, and compiled `tidy()`.
- `tests/reproducibility_test.rs` — deterministic IR through the real `rho build`.
- `tests/pressui_test.rs` — pressUI language-shape and validation gates.
- `tests/target32_test.rs` — 32-bit gate: builds and runs an `i686-unknown-linux-gnu` program through `PRESS_TARGET`; skips when the i686 target or i386 CRT/libc is absent.

## Status

The function syntax is stabilized on `def (name(params))(body)`, tagged functions
`def (name(params)@tag)(body)`, and tags `def(@tag)`. The older `def name(params)(body)`
form is rejected.

Press compiles ahead of time through LLVM. Values are NaN-boxed, numeric locals
stay unboxed, arrays are native, and foreign calls go through one stable ABI
with compile-time resolution. Binary operators, mutable `update` variables
(including across loop iterations), `try`, `return`, `spawn`/`join`, bitwise
builtins and tail-call optimization are in the compiler. Ambiguous bare
foreign calls are a compile error; add `as` aliases or call `name(args)@lang`. Lua, Python, Ruby, JavaScript, TypeScript, Java,
and Kotlin build through the WASM frontend lane (`press_wasm_frontend`)
behind that ABI, alongside the `wasm-aot` lane. Current
performance deltas are in
[`BENCH.md`](BENCH.md); the ecosystem-wide optimisation/improvement plan
(`press-optimisation-and-improvement-plan.md` at the ecosystem root) records
the roadmap, its decisions, and its measured baselines.

## Known limitations

These are deliberate decisions from the migration plan, documented rather than
half-implemented:

- **Platforms.** Linux x86-64/aarch64, macOS and Windows are built on CI
  (`test.yml`, `build-compiler-rho.yml`). On Windows the compiler, `rho help`
  and the portable tests run, but `rho build` is not ported yet: the plugin
  host, native host bridge and `spawn()` still use Unix interfaces and return
  error values or a compile error on Windows. macOS runs the full test suite
  with `ld64.lld` and the SDK.
- **32-bit targets.** `PRESS_TARGET=i686-unknown-linux-gnu` makes the 64-bit
  compiler emit and link a 32-bit Linux executable; it needs the i686 Rust
  target plus `gcc-multilib`/`libc6-dev-i386` (or a sysroot with `PRESS_SYSROOT`).
  A `press_val` is a NaN-boxed `u64`, so 32-bit pointers fit in the 48-bit
  payload. Other 32-bit targets are not tested. Building the compiler itself
  for 32-bit hosts needs a 32-bit LLVM 21.
- **Automatic reference counting with a manual collection point (no tracing GC).** `rho build` uses ARC unconditionally (16-byte headers, immortal literals); there are no ARC flags and `--no-arc`/`--arc` are rejected as unknown options. Values are freed when their reference count reaches zero, and unreachable reference cycles are reclaimed automatically by the ARC runtime (and by the interpreter) without any user call. For an explicit, deterministic pass, call `tidy()`: it performs one non-recursive mark-and-sweep at that point from the current frame plus the live values of its callers, and returns Null. There is no user-facing `gc()`.
- **Spawn targets and guest instances.** Guest modules get full host access.
  Thread classes are registry data (`threadsafe` in `ecosystems/*.toml`):
  `spawn()` targets reaching a `serialized` or `free` lane are allowed (a
  fresh guest instance per thread for thread-safe lanes), while `none` lanes
  are rejected at compile time naming the class. `join()` is the
  synchronization point and the interpreter runs `spawn` inline.

## Backend languages through one WASM lane

Every backend language now builds through one path: a WASM frontend produces
a `.wasm`, the build validates it, lowers it to LLVM IR, and links the
lowered objects plus one shared runtime object into one native binary. The
frontend is registry data, not per-language Rust code.

For `lua`, `python` (`python-binary`, `python-wheel`), `ruby`, `javascript`,
`typescript`, `java`, `kotlin`, `c`, `cpp`, `rust`, `go`, `csharp`, `php` and
`swift`, the active path is `press_wasm_frontend` (`shim_lang =
"wasm-frontend"`): it scans the library sandbox and emits one WASM guest per
stolen library, lowered by `press::wasm_lower` into its own object. Each
language links one shared runtime object. A library with native files runs
through the automatic host bridge, and `rho.list` can force that with
`"bridge": ["python:requests"]`. No Rust shim crate is compiled or linked.
`wasm-aot` also uses the WASM lane.

Runtime pins live in the `rho.list` `runtimes` map (`version`/`url`/`sha256`)
and are cached under `$HOME/.rho/runtime/<language>/<version>/`. `rho build`
reads the pins on every build, asks before installing a missing runtime in a
terminal, and prints the exact install command when non-interactive. With no
pin it looks up the newest upstream release (or `PRESS_RUNTIME_MANIFEST`),
offers it in a terminal, and writes the pin after install.

The fallback frontend (`wasm_frontend_default`) is not selected by any
backend language. It emits a minimal valid WASM module for empty libraries and
refuses non-empty libraries with a named `frontend` error instead of
pretending to run them.

See `docs/wasm-every-language-plan.md` for the full staging and migration plan,
and `tests/registry_wasm_frontend_all_test.rs` for the all-backend build gate.

## License

MIT (see [`LICENSE`](LICENSE)). Dependency licences are collected in
[`license/`](license/) — regenerate from `Cargo.lock` with
`python3 license/tools/generate_licenses.py` (CI: `--check`); the nested
`src/press-rt/` carries its own lockfile and is reviewed in
`docs/dependency-licence-review.md`, and `system/optional-shims.md` covers
runtime licences for languages a project steals.
