# pressUI Example

A declarative UI demo using the pressUI plugin.

## Prerequisites

Build the pressUI plugin and install it with `rho`. Installing is
interactive-only: `rho manage plugins install <dir>` on the command line only
prints the install plan (there is no `--yes` flag), so run the plugin manager
in a terminal and confirm the install there.

```bash
# Build the pressUI plugin (the crate lives at <repo>/pressui)
cd ../../pressui
cargo build --release

# Show the install plan from the command line
../../target/release/rho manage plugins install ../pressui

# Install it: run the manager in a terminal, find the plugin directory,
# press Enter for the plan and `y` to install
../../target/release/rho manage plugins

# Pin it for this project (the tag is `pressui`, lower-case, matching
# press-plugins.json)
../../target/release/rho manage plugins pin pressui 0.1.0
```

## Build and Run

```bash
cd press/example/pressui
../../../press/target/release/rho build
./press
```

## What `rho build` does

1. Reads `press-plugins.json` to determine which plugin versions to use
2. Validates the pinned plugins are installed in `~/.rho/plugins/`
3. Compiles the press sources to LLVM IR, runs `llc`, and links the plugin host runtime
4. Generates a plugin table (`press_plugins_gen.c`) that maps `@pressUI` calls to the installed plugin executable

## Plugin workflow

- `rho manage plugins` - the interactive manager: search for plugin directories, review the install plan, install with `y`, or remove installed plugins
- `rho manage plugins install <dir>` - prints the install plan for a local plugin directory; nothing is installed from the command line
- `rho manage plugins list` - lists all installed plugins
- `rho manage plugins pin <tag> <version>` - records a plugin version in `press-plugins.json` for reproducible builds
- `rho manage plugins inspect <tag> [version]` / `rho manage plugins remove <tag> [version]` / `rho manage plugins unpin <tag>`
- `rho build` - uses pinned plugins only; never installs or fetches plugins automatically

## Headless runs

CI has no display, so it sets:

```bash
PRESS_UI_HEADLESS=1 ./press
```

This executes the view function once and exits, proving the whole pipeline works without a display server.
