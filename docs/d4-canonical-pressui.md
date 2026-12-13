# D4: Canonical pressUI

Status: **CONFIRMED (plan revision 15, 2026-12-13): option 1, plugin-only.**
`pressUI/` is canonical. The built-in `press/pressui/` crate was
**deleted in rev 16** (no leftover duplicate; it was never built by any
workspace), and `press-test/scripts/fetch-press-binaries.sh` no longer
expects a `libpressui.a` artifact. The committed example pin was
re-pinned to the current pressUI build through the staged install path
at the same time.

## Facts

| | `press/pressui/` (built-in) | `pressUI/` (plugin) |
|---|---|---|
| Crate | `pressui` 0.1.0, `rlib` + `staticlib` | `pressui` 0.1.0, `rlib` + `pressui-plugin` bin |
| Value ABI | raw `u64` press values (`is_number`, tagged NaN-boxing) | `press_plugin::Value` enum over protocol v1 |
| Entry | C ABI exports in `lib.rs` | `plugin.json` tag `pressUI`, protocol 1, `run` timeout `none` |
| Consumers | none inside `press/src` or `press/build.rs`; `press-test/scripts/fetch-press-binaries.sh` expects a `libpressui.a` artifact | `press-test/pressui-demo/`, `press/tests/pressui_test.rs` (language contract), `pressUI/README.md` |
| Source | `press/pressui/src/{lib.rs,glass.rs,crystal.wgsl}` | `pressUI/src/{lib.rs,glass.rs,main.rs}` plus `crystal.wgsl` |

`glass.rs` and the WGSL shader are the same in both. `lib.rs` differs only in
the value ABI and in the plugin entry point. The built-in copy has drifted and
is not built by the `press` crate.

## Options

1. **Plugin-only** (recommended). `pressUI/` is canonical. The built-in crate is
   removed, or left as a thin delegate that points at the plugin.
2. Built-in-only. This would drop the plugin trust story in `PROTOCOL.md`
   and the per-function idle timeouts for `run`.
3. Both, with one source of truth. Keep the glass and shader sources in one
   crate and generate both ABIs from it. Doubles the ABI surface for no
   current consumer.

## Recommendation

Option 1. The plugin path is the one consumed by `press-test` and the
language contract test. The plugin is also the only one with a documented
protocol, and §17.4 already moves it to an ACP consumer.

## Actions taken on confirmation

- `fetch-press-binaries.sh`: `libpressui.a` expectation removed (the
  canonical artifact is the `pressui-plugin` executable in `pressUI/`).
- Rev 16 cleanup: the deprecated `press/pressui/` crate (and its
  `DEPRECATED.md`) was deleted outright so no duplicate pressUI remains
  in the tree.
- `press/example/pressui/press-plugins.json`: re-pinned to the current
  pressUI build installed through `plugins::install` (staged +
  handshaked), verified by a `rho build` of the example.
- `press/tests/pressui_test.rs` and `press-test/pressui-demo/` remain
  the contract tests.
