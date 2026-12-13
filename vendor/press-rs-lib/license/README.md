# press-rs-lib dependency licences

This directory collects licence texts for every dependency of this
package (per `Cargo.lock`).

Status today: **zero external dependencies** — the lock contains only
`press-plugin` itself, so there are no `crates/` entries; `INDEX.md`
states this plainly. The generator handles future registry crates
(local cargo cache → crates.io tarball → labelled SPDX template
fallback for file-less crates).

This repo itself: declared in Cargo.toml as `MIT` (no root LICENSE file in this repo — add one so redistributors can copy the holder line).

## Regenerating

```sh
python3 license/tools/generate_licenses.py          # rewrite this tree
python3 license/tools/generate_licenses.py --check # fail if Cargo.lock drifted (CI)
```
