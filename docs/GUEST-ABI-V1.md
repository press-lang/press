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

## Capabilities and WASI

WASI preview 1 remains the base for files, paths, environment, args, clocks and
randomness. Sockets use the WASI socket calls already implemented by
`wasm_lower`. Native OS modules such as `press:window` and `press:gpu` are
explicit host import tables implemented in the native binary.

There is no host bridge. A produced binary does not start Python, Node, Ruby,
Lua, PHP, Go, Java, .NET or any other language process. Native files with no
WASM source path fail the build with a named error.
