# press-rs-lib

The Rust SDK (`press-plugin`) for Press plugins: a small, dependency-free
library implementing **plugin protocol v1** — the framed socketpair protocol
a press program uses to talk to an out-of-process plugin executable.
Full wire spec: [`PROTOCOL.md`](PROTOCOL.md).

```rust
use press_plugin::{Call, PressPlugin, PressResult, Value};

fn greet(call: &Call<'_>) -> PressResult {
    let name = call.str(0).unwrap_or("world");
    Ok(Value::from(format!("hello, {name}")))
}

fn plugin() -> PressPlugin {
    PressPlugin::new("hello", "0.1.0")
        .executable("bin/hello-plugin")
        .function("greet", greet)
}

fn main() -> std::io::Result<()> {
    press_plugin::cli(plugin) // serve + print the manifest from one builder
}
```

Every plugin declares the metadata `rho` installs from; building the same
builder twice (serve, and manifest via `cli`) means the manifest can never
disagree with the binary. `stdout` carries protocol frames only — log to
`stderr`. Handler panics are converted to error values; crashes kill the
in-flight call with a press error and the next call restarts the process
(no retry: calls are not assumed idempotent).

## Protocol v1 (summary)

Socketpair on stdin/stdout; `u32` BE length-prefixed frames (≤ 64 MiB);
messages `HELLO`/`CALL`/`CALLBACK_RESULT`/`SHUTDOWN` (host→plugin) and
`HELLO_REPLY`/`RESULT`/`CALLBACK` (plugin→host). Values are
null/bool/`f64`/string/error only — arrays, foreign handles and cells are
not representable in v1 and the host errors before calling. Callbacks are
zero-argument named press functions (the `view` pattern pressUI uses).
Idle timeout 10 s default (`PRESS_PLUGIN_TIMEOUT_MS`), reset on any frame;
`Timeout::None` disables it for event loops. Details, manifest validation,
tag rules, pinning (`press-plugins.json`) and the install trust model are
in [`PROTOCOL.md`](PROTOCOL.md) — that file is the contract; this README is
only an overview.

## Layout

- `src/lib.rs` — `PressPlugin` builder, `Call`/`Value`, serving loop, `cli`
- `src/protocol.rs` — frame reader/writer and message constants
- `src/bin/hello_plugin.rs` — minimal example plugin (tag `hello`): every
  value kind, the callback, and the failure modes (error, panic, crash, hang)
- `tests/hello_plugin_test.rs` — end-to-end test driving that example

## Build & test

```bash
cargo build --release   # library + hello_plugin example binary
cargo test
```

## Ecosystem

- [press](https://github.com/press-lang/press) — compiler + `rho` (host side:
  `src/plugins.rs`, pinning, `runtime/press_plugin_host.c`)
- [pressUI](https://github.com/press-lang/pressUI) — the reference plugin
  built on this SDK
- [press-test](https://github.com/press-lang/press-test) — end-to-end suite
  (`plugin_test` on the press side installs this SDK's `hello_plugin`)

## Licence

Declared `MIT` in [`Cargo.toml`](Cargo.toml); there is no root `LICENSE`
file yet (add one so redistributors can copy the holder line). The SDK has
**zero external dependencies** — [`license/`](license/) states this and
regenerates (crate → version → SPDX → texts) if that changes:
`python3 license/tools/generate_licenses.py` (CI: `--check`).
