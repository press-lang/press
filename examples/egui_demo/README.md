# Press egui demo

A Press project that tests the new Press graphics window (`press:window`) with
a Rust guest that uses `egui` 0.38.

`pressSRC/main.pressl` has one dependency:

```text
steal( egui @ rust "..." )
print(egui_probe(420, 300)@rust)
```

The `steal( egui @ rust ... )` command installs the guest crate
([`guest/`](guest)) into the Rust sandbox. The Rust frontend calls
`egui_probe(width, height)` once per frame on the guest:

1. `egui::Context::run_ui` draws a standard egui window (default dark
   visuals, frame, title bar) with the text `test passed` in a colour
   that changes every frame (a full hue cycle every 4 seconds). It also has
   a button, slider and checkbox to test input.
2. The guest tessellates the shapes and rasterizes the triangle meshes in
   software to premultiplied sRGBA8 pixels, using the egui font atlas.
3. The guest creates a frameless transparent window with `press:window.create`
   (the Press window emulator) and sends each frame with
   `press:window.present`.
4. It pumps window events (`poll`) into egui, drags the window from the top
   32 px strip (`begin_drag`), and closes on the close event or Esc.

The guest is named `egui` because the Rust frontend picks the crate that
matches the name in `steal(...)`. It depends on the real `egui` crate
(renamed `egui_real` in `guest/Cargo.toml`).

## Build and run

```sh
# from the press checkout, with rho and press_wasm_compiler on PATH
cargo build --release
cargo build --release -p press-window --manifest-path ../Cargo.toml

cd examples/egui_demo
PATH="$PWD/../../target/release:$PATH" ../../target/release/rho build
./press
```

`rho build` embeds the `press-window` emulator in the `./press` binary, so
one run starts the window with no separate binary and no environment
variable:

```sh
./press
```

`PRESS_WINDOW` can still override the host path. With a display, `./press`
extracts the embedded emulator to the temp directory, opens the window, shows
the egui frame, and follows mouse input until you close the window or press
Esc. Without a display (or when no `press-window` host starts), the guest
takes the headless fallback:
it lays out and rasterizes one frame and prints the number of
non-transparent pixels drawn by egui (a larger number than 0 shows that egui
shapes and text were rasterized). `press:window` returns `-2` in headless
mode.

## Editing the guest

The guest source lives in `guest/Cargo.toml` and `guest/src/lib.rs`. The
`steal()` install command runs inside the Rust sandbox, so it cannot read a
project-relative file; `pressSRC/main.pressl` carries a base64 copy of the
crate. After editing `guest/`, refresh the embedded copy:

```sh
python3 scripts/embed_guest.py          # rewrite pressSRC/main.pressl
python3 scripts/embed_guest.py --check  # fail if it is stale
```

## Notes

- The guest only needs the `create`, `present`, `poll`, `begin_drag`,
  `close`, `destroy` and `set_title` imports. The signatures match
  `docs/GUEST-ABI-V1.md`; `wasm_lower` translates the guest pointer arguments.
- The rasterizer is minimal: nearest/bilinear texture sampling, no backface
  culling, blending in sRGB space. It is enough to show the graphics path
  end to end, not a production renderer.
- Checked here: the headless path prints `111911` and exits 0; with a display
  `press-window` starts and stays running with no errors. The visible frame,
  drag and input were not viewed here.
