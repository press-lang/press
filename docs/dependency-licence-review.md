# Dependency licence review (§16.2, §20.5/§21.5)

Record of the §16.2 review for the dev-dependencies adopted for plan
§20.5 (ARC safety/verification). Source of truth: `src/press-rt/Cargo.lock`
(a nested crate like the `src/backends/*` backends — its lock is not part of the root press
lock, so these crates do not enter press's generated `license/` tree; this
document is their review record, following the §16.2 "separate lockfiles"
precedent in `license/INDEX.md`).

All crates below are **dev-dependencies of `press-rt` only**: they are
compiled for `cargo test`, never linked into the shipped `libpress_rt.a`,
and `rho build`'s plain `cargo build` of press-rt does not compile them.

## Adopted

| crate | version | SPDX (from registry metadata) | verdict |
|---|---|---|---|
| `proptest` | 1.12.0 | MIT OR Apache-2.0 | adopt — dual MIT/Apache, same family as the press tree |
| `loom` | 0.7.3 | MIT | adopt — MIT, no further conditions |

Method: versions and licences read from the cached registry metadata
(`cargo metadata --offline`) after `cargo fetch` filled the cache; the
transitive closure of both crates in press-rt's lock was enumerated the
same way (75 registry packages in the lock, 76 including `press-rt`
itself).

## Transitive closure

Every package in the combined `proptest` + `loom` closure declares one of:
MIT, Apache-2.0, MIT OR Apache-2.0 (and spelling variants `MIT/Apache-2.0`,
`Apache-2.0 OR MIT`), MIT OR Apache-2.0 with the additional
`Apache-2.0 WITH LLVM-exception` alternative (`linux-raw-sys`, `rustix`),
Unlicense OR MIT (`aho-corasick`, `memchr`), or
`(MIT OR Apache-2.0) AND Unicode-3.0` (`unicode-ident`). All are compatible
with press's MIT licence under the §16.2 discipline.

Notes:

- `r-efi` (via `getrandom`, UEFI targets only — never compiled on the
  supported Linux targets) declares
  `MIT OR Apache-2.0 OR LGPL-2.1-or-later`. Where an SPDX expression offers
  alternatives, press elects the MIT/Apache-2.0 terms; the LGPL alternative
  is not elected and the crate is not linked on supported targets.
- `*-sys` crates in the closure: `libc`, `linux-raw-sys`, `windows-sys`
  (target-gated; `windows-sys` is not compiled on Linux). `libc` is already
  accepted in press's tree (§21.3 item 4); `linux-raw-sys 0.12.1` is the
  same class (raw kernel bindings) as the `linux-raw-sys 0.4.15` already in
  the press tree. No other `*-sys` crate is introduced, and none is compiled
  into any shipped binary.

## Reviewed, not adopted (yet)

| crate | version | SPDX | status |
|---|---|---|---|
| `wasm-smith` | 0.264.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | **adopted (rev 15)** as a dev-dependency of the root `press` crate for the §21.5 fuzz gate (`tests/wasm_lower_test.rs`), now that the production §4 `wasm_lower` exists. Never linked into shipped binaries. In the root lock, so its texts are in `license/` like every root-lock crate. |
| `wasmparser` | 0.264.0 | Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT | **adopted (rev 15)** as a normal dependency of the root `press` crate (§18.2 stage 2: parse + validate in `src/wasm_lower.rs`). MIT/Apache election as above; in the root lock and `license/` tree. Its closure (`bitflags`/`hashbrown`/`indexmap`/`foldhash`/`semver`…) is MIT/Apache per the same scan. |
| `wasmtime` | — | Apache-2.0 WITH LLVM-exception | removed with the old wasmtime shim crate; no wasmtime dependency remains in the root lock or shipped binaries. |

## Old Rust shim crates (deleted)

The Rust shim crates that used to live under `src/backends/` (including the
wasmtime shim) are deleted: every backend language now builds through the
WASM lane and `wasm-aot`. The old `jvm-rs`, `lua-rs`, `node-rs`, `python-rs`,
`ruby-rs` and `worker-rs` crates declared **zero** external dependencies and
needed no review rows. The `src/backends/wasm-aot/` directory keeps only the
static guest module used by the `wasm-aot` registry entry.

## Operating rule

Any change to press-rt's dev-dependencies re-runs this review: re-read the
new closure from `cargo metadata`, confirm no copyleft election and no new
unreviewed `*-sys`, and update this table. Runtime downloads used by the host
bridge are covered by `license/system/optional-shims.md`.
