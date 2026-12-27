# Dependency licence review — press

This document records the licence review for third-party crates linked into
press or its shipped helper binaries. The generated crate-to-text mapping is
`license/INDEX.md` (run `python3 license/tools/generate_licenses.py` after a
lockfile change).

## press-window (win, GPU host binary)

`press-window` (`src/press-window`) is a separate binary crate and a root
workspace member. Its dependencies are:

| Crate | Version | Licence | Use |
|---|---|---|---|
| `winit` | 0.30.x | Apache-2.0 | Window creation and input events on the main thread. |
| `wgpu` | 24.x | MIT OR Apache-2.0 | GPU surface, RGBA8 texture upload and present. |
| `pollster` | 0.4.x | Apache-2.0/MIT | Tiny blocking executor for wgpu async adapter/device setup. |

All three are permissively licensed and compatible with Press's MIT licence.
Their transitive `*-sys` crates in `Cargo.lock` are target-gated platform
bindings only (`core-foundation-sys`, `jni-sys`, `js-sys`, `ndk-sys`,
`objc-sys`, `renderdoc-sys`, `wayland-sys`, `web-sys`). They use permissive
licences (MIT and/or Apache-2.0) and are on the no-C gate reviewed list in
`.github/scripts/check-no-c.sh`. Their verbatim licence texts are collected
under `license/crates/` by the generator. `egui` and font libraries are deliberately not dependencies: the
host is a raw winit + wgpu pixel canvas with no text shaping or layout.

## Main press crate

The root lockfile crates are listed in `license/INDEX.md`. `wasmparser`
(Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT), `wasm-smith`/`wat`
(dev/test only) and the vendored `llvm-sys` (MIT) have been reviewed as
compatible with MIT.

## Nested crates

`src/press-rt` is a standalone crate with its own lockfile. It links only the
Rust standard library; the `press-window` client in `src/press-rt/src/window.rs`
uses `std::process` and pipes, with no extra dependencies. `src/press-guest`
and `examples/window_demo` have no dependencies (press-guest only declares the
`press:window` wasm imports).
