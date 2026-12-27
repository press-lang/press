# Press window demo

A Rust guest crate compiled to `wasm32-unknown-unknown`. It uses the
`press-guest` crate (`../../src/press-guest`) and imports the `press:window`
guest ABI.

Build it directly:

```sh
cargo build --release --target wasm32-unknown-unknown \
  --manifest-path examples/window_demo/Cargo.toml
```

`rho build` on this directory (a standalone Rust guest crate project) compiles
the crate for `wasm32-unknown-unknown`, lowers it through `press::wasm_lower`,
links it with `press-rt`, and writes `press`. `press-window-demo`
(`src/bin/press-window-demo.rs`) builds the same crate and runs its
`window_demo` export in headless mode when there is no display. The guest
itself falls back to headless mode when no `press-window` host is running.
