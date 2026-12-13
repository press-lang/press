# press dependency licences

This directory collects the licence text of every dependency of the
`press` package (the `rho` / `presslang` / library binaries built from
the repository root), so redistributors can satisfy attribution duties
without hunting through the cargo registry.

- `INDEX.md` — crate → version → SPDX expression → verbatim texts.
- `crates/<name>-<version>/` — files exactly as shipped in each crate
  (LICENSE/COPYING/NOTICE …). Dual-licensed crates keep *all* their texts.
- `system/` — non-crate linkage: LLVM 21, zstd, and runtimes linked
  only when a project steals that language (see optional-shims.md).
- `tools/generate_licenses.py` — stdlib-only regenerator.

press itself is MIT; see `../LICENSE`. The vendored
`llvm-sys` is included from `../vendor/llvm-sys` (the `[patch.crates-io]`
copy), not from crates.io.

## Regenerating

```sh
python3 license/tools/generate_licenses.py          # rewrite this tree
python3 license/tools/generate_licenses.py --check # fail if Cargo.lock drifted (CI)
```

Sources: local cargo registry cache first
(`$CARGO_HOME/registry/src`), falling back to crates.io downloads.
System texts are copied from the host (`/usr/share/doc`,
`/usr/share/common-licenses`) plus upstream fetches for Lua/wasmtime/zstd
where no reliable local header copy exists. If a crate yields no licence
text the script exits non-zero rather than guessing.

Note: files under this directory are tracked despite the repo-wide
`.gitignore` patterns for build artefacts (see `license/.gitignore`).
