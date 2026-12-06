# pressUI Example

A declarative UI demo using the pressUI plugin.

## Prerequisites

Install the pressUI plugin (one-time setup):

```bash
# Build the pressUI plugin
cd ../../pressUI
cargo build --release

# Install it via rho
cd ../press/example/pressui
../../target/release/rho plugin install ../../pressUI --yes

# Pin it for this project
../../target/release/rho plugin pin pressUI 0.1.0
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

- `rho plugin install <dir> --yes` - installs a plugin from a local directory (runs `--print-manifest` to verify)
- `rho plugin list` - lists all installed plugins
- `rho plugin pin <tag> <version>` - records a plugin version in `press-plugins.json` for reproducible builds
- `rho build` - uses pinned plugins only; never installs or fetches plugins automatically

## Headless runs

CI has no display, so it sets:

```bash
PRESS_UI_HEADLESS=1 ./press
```

This executes the view function once and exits, proving the whole pipeline works without a display server.
