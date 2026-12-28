# Press Guest ABI v1

Status: frozen for M0 of `FULL-WASM-LLVM-INTEGRATION-PLAN.md` (2026-12-22).

This document defines the contract between a WASM guest module produced by a
language frontend and the native Press binary that links it. All library code
runs as native machine code after `wasm_lower` lowers the guest module.

## Values (`press_val`)

`press_val` is a 64-bit `u64` using Press NaN-boxing (same as `src/value.rs`):

- number: inline IEEE-754 `f64` bits (any non-NaN value)
- null: `TAG_NULL`
- booleans: `TAG_BOOL_FALSE`, `TAG_BOOL_TRUE`
- strings: `TAG_STR` plus a pointer to NUL-terminated bytes
- arrays/objects: `TAG_ARRAY`, `TAG_OBJECT`
- handles: `TAG_FOREIGN` plus `u64` payload index in the guest handle table
- errors: `TAG_ERROR` plus pointer to NUL-terminated message

Values that cross the ABI are copied or held by the guest handle table. The
guest owns handle records and releases them with `press_release`.

## Import module `press`

Every guest that needs more than WASI imports only the fixed, versioned module
`press`. Unknown imports are a build error that names the module and field.

| Import | Wasm signature | Purpose |
|---|---|---|
| `press_call` | `(i64 handle, i32 name, i32 name_len, i32 args, i32 argc) -> i64` | Dynamic dispatch into the guest runtime: method, namespace entry or static member. `name` and `args` are guest memory offsets; `args` points to `argc` `i64` `press_val`s. |
| `press_callback` | `(i64 id, i32 args, i32 argc) -> i64` | Guest calls a Press function through a runtime-registered callback id. Re-entrant calls are allowed: Press may call back into the same guest instance. |
| `press_make_handle` | `(i64 value) -> i64` | Put a long-lived guest object in the handle table; returns a `TAG_FOREIGN` handle value whose payload is a 1-based table index. |
| `press_release` | `(i64 handle) -> i64` | Remove a handle table entry; returns `1` when released, `0` for an unknown or already-released handle. |
| `press_string` | `(i32 ptr, i32 len) -> i64` | Build a string value from `len` guest memory bytes (copied into an ARC string block, NUL-terminated). |
| `press_string_len` | `(i64 value) -> i32` | Byte length of a string `press_val` (0 for non-strings). |
| `press_string_read` | `(i64 value, i32 ptr, i32 cap) -> i32` | Copy up to `cap` bytes of a string `press_val` into guest memory; returns bytes copied, or -1 for a non-string. |
| `press_array` | `(i32 len) -> i64` | Allocate an array value with `len` null elements. |
| `press_object` | `() -> i64` | Allocate an empty object value. |

The lowerer (`src/wasm_lower.rs`) enforces this fixed table: an unknown
`press.*` import, a signature mismatch, a pointer import from a module with no
linear memory, or a `press:*` capability module that the build does not
provide is a `stage: "lower"` error that names the module and field. For each
accepted import the lowerer emits a thunk that passes the guest linear-memory
base and translates guest offsets to host pointers before calling the
`press_guest_<name>` runtime symbol implemented in `src/press-rt`
(`src/press-rt/src/guest_abi.rs`). Strings, arrays and objects returned by the
builders are ARC blocks owned by Press.

### Host registration API

The native side registers dispatch and callback handlers with two host
symbols in `press_rt`:

| Symbol | Purpose |
|---|---|
| `press_guest_register_dispatch(handle: u64, fp: usize) -> u64` | Attach a `(handle_value, name, name_len, args, argc) -> value` handler to a live handle. |
| `press_guest_register_callback(id: u64, fp: usize) -> u64` | Attach an `(args, argc) -> value` handler under callback id `id`. |

Both return `1` on success and `0` for a null function pointer or unknown
handle. Lookup locks are released before the handler runs, so re-entrant calls
into the same guest do not deadlock.

Strings, arrays and objects are first-class in the guest ABI; they do not
flatten to scalars. Export functions keep the press shim signature
`(press_val*, u32, press_val*) -> press_status`, which `wasm_lower` wraps into
each per-member entry point.

## Exports

A guest module exports its library members by name (for example `add`, `mul`)
plus the ABI helpers `print`, `concat`, `raise`, `release` when the library
itself does not define them. `wasm_lower` creates one shim entry per function
export. Dotted call spellings (`lib.member`, `module.member`) alias the final
symbol in the aggregate shim descriptor.

## Host callbacks

A plugin export can ask the host Press program to run a zero-argument
function while the call is in flight with the `host_callback(name)` builtin
(the pressUI `run("view")` frame loop uses this). The function must be a
top-level Press `def` with no arguments; the host runs it and returns its
value to the plugin. A callback call may start nested plugin calls, and the
plugin must service them.

## Capabilities and WASI

WASI preview 1 remains the base for files, paths, environment, args, clocks and
randomness. Sockets use the WASI socket calls already implemented by
`wasm_lower`. Native OS modules such as `press:window` and `press:gpu` are
explicit host import tables implemented in the native binary.

There is no host bridge. A produced binary does not start Python, Node, Ruby,
Lua, PHP, Go, Java, .NET or any other language process. Native files with no
WASM source path fail the build with a named error.

## Window capabilities (`press:window`)

All `press:window` imports return `i32`: `0` = ok, `<0` = error. `win` is the
window id returned by `press:window.create`. `ptr`/`len` are guest buffer
offset and length; `wasm_lower` translates pointer parameters with the
module's linear-memory base (and rejects pointer imports from a module with
no linear memory).

| Import | Wasm signature | Notes |
|---|---|---|
| `create` | `(i32 width, i32 height) -> i64` | Create the transparent frameless window. Returns the window id, or `0` on failure. |
| `destroy` | `(i64 win) -> i32` | Destroy the window handle. Returns `1` when live, `0` otherwise. |
| `present` | `(i64 win, i32 ptr, i32 w, i32 h) -> i32` | Show one RGBA8 frame (`w*h*4` bytes). Blocks until presented. |
| `poll` | `(i64 win, i32 out) -> i32` | Write 5×`i32`: `kind,a,b,c,d`. Returns `1` (event) or `0` (none). |
| `begin_drag` | `(i64 win) -> i32` | Host moves the window until the mouse is released. |
| `close` | `(i64 win) -> i32` | Close the window and end the host process. |
| `set_title` | `(i64 win, i32 ptr, i32 len) -> i32` | UTF-8 title string. |
| `set_cursor` | `(i64 win, i32 id) -> i32` | Id from the fixed cursor table below. |
| `begin_resize` | `(i64 win, i32 edge) -> i32` | Bitmask: `1` top, `2` bottom, `4` left, `8` right. Combos = corners. |
| `set_click_through` | `(i64 win, i32 on) -> i32` | Whole window: pass clicks to the OS when `on != 0`. |
| `set_hit_rects` | `(i64 win, i32 ptr, i32 count) -> i32` | `count` rects of 4×`i32` (`x,y,w,h`). Host toggles click-through as the cursor enters and leaves these rects. |
| `set_ime_allowed` | `(i64 win, i32 on) -> i32` | Enable text input (IME). |
| `set_ime_area` | `(i64 win, i32 x, i32 y, i32 w, i32 h) -> i32` | Where the OS shows the input panel (physical pixels). |
| `get_text` | `(i64 win, i32 ptr, i32 cap) -> i32` | Copy committed text bytes (UTF-8) into the guest buffer. Returns the byte count copied. |

`press:gpu.create_context(win) -> i64` and `press:gpu.destroy_context(ctx) -> i32`
remain available for GPU handle allocation.

### Headless fallback codes

`rho build` embeds the `press-window` host binary in the produced executable
when it can find it (`PRESS_WINDOW_BIN`, a sibling of `rho`, or
`target/release` in the press checkout). At run time `press-rt` extracts the
host to a temp file and starts it. `PRESS_WINDOW` and `PRESS_WINDOW_EXE`
still override the host path.

When no `press-window` host process is running (headless mode, missing host,
or no display), `create` returns a non-zero deterministic headless id and
`destroy` keeps its `1`/`0` lifecycle answer. Every new call returns `-2`
("no window") without blocking, except `poll`, which returns `0` (no event).
Invalid or unknown window ids return `-1`.

### Events

`poll` writes 5×`i32`: `kind, a, b, c, d`. Coordinates are physical pixels.

| Kind | Meaning | a | b | c | d |
|---|---|---|---|---|---|
| 1 | key down | key code | repeat (0/1) | mods | 0 |
| 2 | key up | key code | 0 | mods | 0 |
| 3 | mouse move | x | y | mods | 0 |
| 4 | mouse down | button | x | y | mods |
| 5 | mouse up | button | x | y | mods |
| 6 | close | 0 | 0 | 0 | 0 |
| 7 | resize | w | h | scale factor (f32 bits) | 0 |
| 8 | text commit | byte count | 0 | 0 | 0 |

Mouse buttons: `0` left, `1` right, `2` middle, `3` back, `4` forward.

- **Resize:** a window-system size change becomes event 7. For edge drag, the
guest calls `begin_resize` with an edge mask. The host uses winit's
`drag_resize_window` where the OS supports it. A scale factor change (HiDPI)
event 7 carries the new factor as f32 bits.
- **Text commit:** the guest calls `get_text` after event 8 to read the bytes.
- **Mods bits:** `1` shift, `2` ctrl, `4` alt, `8` super.

### Key codes

ASCII for letters and digits: `A`-`Z` = 65-90, digits `0`-`9` = 48-57,
space = 32. Special codes:

| Key | Code | Key | Code |
|---|---|---|---|
| Esc | 256 | Delete | 260 |
| Enter | 257 | Insert | 261 |
| Tab | 258 | Home | 262 |
| Backspace | 259 | End | 263 |
| PageUp | 264 | Left | 266 |
| PageDown | 265 | Right | 267 |
| Up | 268 | Down | 269 |
| F1..F12 | 270..281 | Shift | 282 |
| Ctrl | 283 | Alt | 284 |
| Super | 285 | | |

### Cursor ids

| Id | Cursor | Id | Cursor |
|---|---|---|---|
| 0 | default | 8 | resize south-east |
| 1 | pointer | 9 | resize vertical |
| 2 | text | 10 | resize horizontal |
| 3 | crosshair | 11 | resize west |
| 4 | move | 12 | resize east |
| 5 | resize north-west | 13 | resize north |
| 6 | resize north-east | 14 | resize south |
| 7 | resize south-west | | |

### Limits

- **X11:** transparency works only with a running compositor. Without one the
window is opaque.
- **Wayland:** a window cannot ask the compositor to pass clicks through.
`set_click_through` and `set_hit_rects` are best-effort there. Where the OS
refuses, the guest still ignores those clicks, but the OS still delivers them
to the window.
- **IME preedit (in-progress text):** not in v1. It will be added later with an
additional event and caret position.
- **Title, click-through, cursor, IME, resize on Wayland:** support depends on
what the compositor exposes. The host reports a negative error code when a
call is not supported.
- **Scope:** pixels only, at high physical resolution. No font rendering, text
layout or ANSI/VT emulation, now or in the future.

### Wire protocol

`press-rt` talks to `press-window` over stdin/stdout with length-prefixed
frames: `u32` big-endian length + payload. The first payload byte is the
command (`1` create, `2` present, `3` poll, `4` begin drag, `5` close, `6` set
title, `7` set cursor, `8` begin resize, `9` set click-through, `10` set hit
rects, `11` set IME allowed, `12` set IME area, `13` get text, `14` destroy).
Replies start with `0x80` (ok), `0x81` (window), `0x82` (poll) or `0x83`
(text). The host starts with stdin/stdout connected to pipes only and never
attaches to a terminal.
