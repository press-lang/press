#!/usr/bin/env python3
"""Generate press/license/ — full licence texts for every dependency.

Scope (root package `press`, i.e. press/Cargo.lock):
  * every registry crate in Cargo.lock (including target-gated ones such as
    windows-*/wasi — they are in the lockfile and may be built on other
    platforms; excluding them would silently under-report),
  * the vendored `llvm-sys` (press/vendor/llvm-sys) which `[patch.crates-io]`
    substitutes for the crates.io copy,
  * system libraries press links against: LLVM 21 (incl. Polly/ISL when real
    archives are used instead of the empty stubs in press/build.rs) and zstd,
  * optional shim runtimes press *links at build time when their language is
    used* (Node, JVM, Ruby, Lua, wasmtime) and the Python child / forked
    worker — listed in system/ with an explicit note that inclusion is
    conditional. Their full texts are fetched from upstream where a local
    copy is not reliably present.

press's own licence stays at press/LICENSE (MIT) and is referenced, not
duplicated. The nested backend crates under src/backends/* and
src/press-rt each carry their own Cargo.lock and are NOT part of the root
lock — they are flagged in INDEX.md, not collected here. (The deprecated
nested pressui/ crate was deleted in rev 16; pressUI's canonical plugin
repo carries its own license/ tree.)

Sources per crate, in order:
  1. local cargo registry src cache (~/.cargo/registry/src/*/<crate>-<ver>),
     reading its Cargo.toml `license`/`license-file` fields and copying any
     LICENSE/COPYING/NOTICE files it ships;
  2. crates.io download (https://static.crates.io/crates/<name>/<name>-<ver>.crate)
     — same files extracted from the tarball.
If neither yields a licence text, the script fails loudly (exit 1) instead
of writing a guess. SPDX expressions are taken verbatim from crate metadata.

Output layout (regenerated wholesale; do not hand-edit EXCEPTIONS below):
  license/
    README.md                     explains scope + how to regenerate
    INDEX.md                      table: crate | version | SPDX | files
    crates/<name>-<version>/TYPE-LICENSE*   verbatim texts (source names kept)
    system/llvm-21/…  system/zstd/…  system/optional-shims.md (+ fetched texts)
    tools/generate_licenses.py    this script

Run:  python3 license/tools/generate_licenses.py [--check]
  --check  regenerate into memory comparison: exit 1 if tree would differ
           (for CI after Cargo.lock changes). Writes nothing.
Env:  CARGO_HOME to override the registry cache location.
"""
from __future__ import annotations

import io
import json
import os
import re
import shutil
import sys
import tarfile
import tomllib
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve()
LICENSE_DIR = HERE.parent.parent
PRESS_ROOT = LICENSE_DIR.parent
LOCK = PRESS_ROOT / "Cargo.lock"
VENDOR_LLVM_SYS = PRESS_ROOT / "vendor" / "llvm-sys"

# Files inside a crate tarball/cache dir that count as licence texts.
LIC_NAME = re.compile(
    r"^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE)([-_.].*)?$|"
    r"^(MIT|Apache-?2\.0|BSD.*|Unlicense|Zlib|Unicode-DFS.*|CC0.*)\.txt$",
    re.IGNORECASE,
)
# Directories never descended into when hunting licence files.
SKIP_DIRS = {"target", ".git", "node_modules"}


def spdx_of_toml_text(text: str) -> tuple[str, str] | None:
    """(kind, value) for license/license-file from normalised Cargo.toml text."""
    try:
        data = tomllib.loads(text)
    except Exception:
        return None
    pkg = data.get("package", {})
    if "license" in pkg:
        return ("license", str(pkg["license"]))
    if "license-file" in pkg:
        return ("license-file", str(pkg["license-file"]))
    return None


def find_license_files(base: Path) -> list[Path]:
    out: list[Path] = []
    for p in sorted(base.rglob("*")):
        if any(part in SKIP_DIRS for part in p.parts):
            continue
        if p.is_file() and LIC_NAME.match(p.name) and p.stat().st_size > 0:
            out.append(p)
    # Prefer root files, keep order deterministic.
    out.sort(key=lambda p: (len(p.relative_to(base).parts), str(p)))
    return out


def registry_src_dir(name: str, version: str) -> Path | None:
    cargo_home = Path(os.environ.get("CARGO_HOME", Path.home() / ".cargo"))
    src = cargo_home / "registry" / "src"
    if not src.is_dir():
        return None
    ver_plain = version.split("+")[0]
    for cand in (src.glob(f"*/{name}-{version}"), src.glob(f"*/{name}-{ver_plain}")):
        for hit in cand:
            if hit.is_dir():
                return hit
    return None


def fetch_crate_files(name: str, version: str) -> dict[str, bytes]:
    """Download .crate tarball; return {arcname-sans-topdir: bytes} for licence files + Cargo.toml."""
    url = f"https://static.crates.io/crates/{name}/{name}-{version}.crate"
    req = urllib.request.Request(url, headers={"User-Agent": "press-license-gen/1"})
    with urllib.request.urlopen(req, timeout=60) as resp:  # noqa: S310 (fixed crates.io host)
        blob = resp.read()
    files: dict[str, bytes] = {}
    top = f"{name}-{version}/"
    with tarfile.open(fileobj=io.BytesIO(blob), mode="r:gz") as tf:
        for m in tf.getmembers():
            if not m.isfile():
                continue
            rel = m.name[len(top):] if m.name.startswith(top) else m.name
            if rel == "Cargo.toml" or LIC_NAME.match(Path(rel).name) or "/" not in rel:
                f = tf.extractfile(m)
                if f is not None:
                    files[rel] = f.read()
    return files


def local_crate_files(crate_dir: Path) -> dict[str, bytes]:
    files: dict[str, bytes] = {}
    for p in find_license_files(crate_dir):
        files[str(p.relative_to(crate_dir))] = p.read_bytes()
    toml = crate_dir / "Cargo.toml"
    orig = crate_dir / "Cargo.toml.orig"
    if toml.is_file():
        files["Cargo.toml"] = toml.read_bytes()
    elif orig.is_file():
        files["Cargo.toml"] = orig.read_bytes()
    return files


def collect_from_files(files: dict[str, bytes]) -> tuple[str, str, dict[str, bytes]]:
    """Return (spdx_expr, kind, licence_files_relpath->bytes)."""
    toml_bytes = files.get("Cargo.toml")
    if toml_bytes is None and "Cargo.toml.orig" in files:
        toml_bytes = files["Cargo.toml.orig"]
    lic = spdx_of_toml_text(toml_bytes.decode("utf-8", "replace")) if toml_bytes else None
    lic_files = {
        rel: data
        for rel, data in sorted(files.items())
        if "/" not in rel and LIC_NAME.match(Path(rel).name)
    }
    if not lic_files:  # fall back to any depth (rare)
        lic_files = {
            rel: data
            for rel, data in sorted(files.items())
            if LIC_NAME.match(Path(rel).name)
        }
    if lic is None:
        raise ValueError("no license/license-file field in Cargo.toml")
    kind, expr = lic
    if kind == "license-file":
        # The referenced file itself is the text; ensure included.
        if expr not in lic_files and expr in files:
            lic_files[expr] = files[expr]
        elif expr not in lic_files:
            # referenced at crate root may have been filtered; keep whatever matched
            pass
    if not lic_files:
        raise ValueError(f"no licence text files found (declared {kind}={expr})")
    return expr, kind, lic_files


def load_lock() -> list[dict]:
    lock = tomllib.loads(LOCK.read_text(encoding="utf-8"))
    return [p for p in lock["package"]]


def vendor_llvm_sys_entry() -> tuple[str, str, dict[str, bytes]]:
    files: dict[str, bytes] = {}
    for p in find_license_files(VENDOR_LLVM_SYS):
        files[str(p.relative_to(VENDOR_LLVM_SYS))] = p.read_bytes()
    orig = VENDOR_LLVM_SYS / "Cargo.toml.orig"
    norm = VENDOR_LLVM_SYS / "Cargo.toml"
    files["Cargo.toml"] = (orig if orig.is_file() else norm).read_bytes()
    expr, kind, lic_files = collect_from_files(files)
    return expr, kind, lic_files


UPSTREAM_SYSTEM_TEXTS = [
    # (subdir, filename, url, human description)
    (
        "system/zstd",
        "LICENSE",
        "https://raw.githubusercontent.com/facebook/zstd/dev/LICENSE",
        "zstd (dual BSD-2-Clause / GPL-2.0; press links libzstd.so via llvm-sys)",
    ),
    (
        "system/wasmtime",
        "LICENSE",
        "https://raw.githubusercontent.com/bytecodealliance/wasmtime/main/LICENSE",
        "wasmtime C API runtime (optional wasm shim; Apache-2.0 with LLVM exception)",
    ),
    (
        "system/lua",
        "LICENSE",
        "https://raw.githubusercontent.com/lua/lua/v5.4.8/lua.h",
        "Lua 5.4 headers/runtime (optional lua shim; MIT — see header notice; "
        "fetch target is lua.h which carries the licence notice)",
    ),
]


# Crates whose published tarball ships NO licence file (verified: only a
# Cargo.toml SPDX field). Their texts are fetched from the upstream repo at
# the exact files the project itself publishes. Key: (name, version).
UPSTREAM_CRATE_TEXTS: dict[tuple[str, str], list[tuple[str, str]]] = {
    ("inkwell_internals", "0.16.0"): [
        ("LICENSE", "https://raw.githubusercontent.com/TheDan64/inkwell/master/LICENSE"),
    ],
    ("winapi-i686-pc-windows-gnu", "0.4.0"): [
        ("LICENSE-MIT", "https://raw.githubusercontent.com/retep998/winapi-rs/master/LICENSE-MIT"),
        ("LICENSE-APACHE", "https://raw.githubusercontent.com/retep998/winapi-rs/master/LICENSE-APACHE"),
    ],
    ("winapi-x86_64-pc-windows-gnu", "0.4.0"): [
        ("LICENSE-MIT", "https://raw.githubusercontent.com/retep998/winapi-rs/master/LICENSE-MIT"),
        ("LICENSE-APACHE", "https://raw.githubusercontent.com/retep998/winapi-rs/master/LICENSE-APACHE"),
    ],
}


def fetch_url(url: str) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "press-license-gen/1"})
    with urllib.request.urlopen(req, timeout=60) as resp:  # noqa: S310 (fixed hosts in this file)
        return resp.read()


def main(argv: list[str]) -> int:
    check = "--check" in argv
    cache_dir = LICENSE_DIR / ".gen-cache"
    problems: list[str] = []

    pkgs = load_lock()
    root = [p for p in pkgs if p.get("source") is None]
    external = [p for p in pkgs if p.get("source", "").startswith("registry+")]
    other = [
        p for p in pkgs
        if p.get("source") is not None and not p.get("source", "").startswith("registry+")
    ]
    if other:
        problems.append(f"unexpected package sources (not registry/root): {[p['name'] for p in other]}")
    print(f"lock: {len(pkgs)} packages ({len(external)} registry, {len(root)} root-local)")

    # ---- build desired tree in memory: relpath under LICENSE_DIR -> bytes
    desired: dict[str, bytes] = {}
    rows: list[dict] = []

    def add_crate(name: str, version: str, files: dict[str, bytes], origin: str) -> None:
        expr, kind, lic_files = collect_from_files(files)
        base = f"crates/{name}-{version}"
        for rel, data in lic_files.items():
            dest = f"{base}/{Path(rel).name}" if "/" not in rel else f"{base}/{rel}"
            if dest in desired and desired[dest] != data:
                problems.append(f"{name}-{version}: duplicate differing file {dest}")
            desired[dest] = data
        row = {
            "name": name, "version": version, "spdx": expr, "kind": kind,
            "origin": origin, "dir": base, "files": sorted(Path(r).name for r in lic_files),
        }
        rows.append(row)
        print(f"  {name}-{version}: {expr or kind} ({len(lic_files)} file(s), {origin})")

    # Vendored llvm-sys first (patch replaces crates.io copy).
    try:
        vfiles = local_crate_files(VENDOR_LLVM_SYS)
        # local_crate_files uses find_license_files (any depth, root-first) — good for vendor tree
        expr, kind, lic_files = collect_from_files(vfiles)
        for rel, data in lic_files.items():
            desired[f"crates/llvm-sys-211.1.2/{Path(rel).name}"] = data
        rows.append({
            "name": "llvm-sys", "version": "211.1.2", "spdx": expr, "kind": kind,
            "origin": "vendored in-tree (press/vendor/llvm-sys; [patch.crates-io])",
            "dir": "crates/llvm-sys-211.1.2",
            "files": sorted(i for i in lic_files),
        })
        print(f"  llvm-sys-211.1.2 (vendored): {expr}")
    except Exception as e:  # noqa: BLE001
        problems.append(f"llvm-sys vendor: {e}")

    for p in sorted(external, key=lambda x: (x["name"], x["version"])):
        name, version = p["name"], p["version"]
        if name == "llvm-sys":
            continue  # vendored copy above supersedes registry entry
        files = None
        origin = ""
        local = registry_src_dir(name, version)
        if local is not None:
            try:
                files = local_crate_files(local)
                origin = "local cargo registry cache"
            except Exception:
                files = None
        if files is None:
            try:
                files = fetch_crate_files(name, version)
                origin = "downloaded from crates.io"
            except Exception as e:  # noqa: BLE001
                problems.append(f"{name}-{version}: download failed: {e}")
                continue
        try:
            add_crate(name, version, files, origin)
        except Exception as e:  # noqa: BLE001
            # One retry via download if local extraction missed files.
            try:
                files2 = fetch_crate_files(name, version)
                add_crate(name, version, files2, "downloaded from crates.io (retry)")
            except Exception as e2:  # noqa: BLE001
                ups = UPSTREAM_CRATE_TEXTS.get((name, version))
                if ups:
                    try:
                        extra: dict[str, bytes] = {}
                        for fname, url in ups:
                            extra[fname] = fetch_url(url)
                        if files and "Cargo.toml" in files:
                            extra["Cargo.toml"] = files["Cargo.toml"]
                        else:
                            extra["Cargo.toml"] = fetch_crate_files(name, version)["Cargo.toml"]
                        add_crate(name, version, extra, "upstream repo (crate tarball ships no licence file)")
                    except Exception as e3:  # noqa: BLE001
                        problems.append(f"{name}-{version}: {e}; retry: {e2}; upstream: {e3}")
                else:
                    problems.append(f"{name}-{version}: {e}; retry: {e2}")

    # ---- system libraries present on this host (texts copied verbatim)
    def copy_if_exists(src: Path, dest: str, required: bool, label: str) -> None:
        if src.is_file() and src.stat().st_size > 0:
            desired[dest] = src.read_bytes()
            print(f"  system: {label} <- {src}")
        elif required:
            problems.append(f"system {label}: expected file missing: {src}")
        else:
            print(f"  system: {label} not present on this host (skipped; see system/README)")

    # LLVM: combine Debian copyright (names APACHE-2-LLVM-EXCEPTIONS) + Apache text.
    copy_if_exists(Path("/usr/share/doc/llvm-21/copyright"),
                   "system/llvm-21/Debian-copyright", False, "LLVM 21 Debian copyright")
    copy_if_exists(Path("/usr/share/common-licenses/Apache-2.0"),
                   "system/llvm-21/Apache-2.0", False, "Apache-2.0 (LLVM base licence)")
    copy_if_exists(Path("/usr/share/doc/libzstd1/copyright"),
                   "system/zstd/Debian-copyright", False, "zstd Debian copyright")
    # Polly/ISL: press/build.rs stubs empty archives when distro lacks them;
    # note recorded in system README rather than fabricating texts.

    # Upstream texts for runtimes not reliably installed with headers here.
    # The Lua file is post-processed below: upstream ships the notice only
    # at the end of lua.h, so just that block is extracted as LICENSE.
    for subdir, fname, url, desc in UPSTREAM_SYSTEM_TEXTS:
        dest = f"{subdir}/{fname}"
        try:
            data = fetch_url(url)
            if len(data) < 100:
                problems.append(f"{desc}: upstream fetched only {len(data)} bytes")
            if subdir == "system/lua":
                # lua.h carries the MIT notice only in a trailing comment
                # block; extract just that block (verbatim wording) as LICENSE.
                text = data.decode("utf-8", "replace")
                start = text.rfind("/******************************************************************************")
                if start < 0:
                    problems.append("Lua: copyright notice block not found in lua.h")
                else:
                    lines = []
                    for ln in text[start:].splitlines():
                        ln = ln.strip()
                        if ln.startswith("/*"):
                            ln = ln[2:].strip()
                        if ln.endswith("*/"):
                            ln = ln[:-2].strip()
                        if ln.startswith("*"):
                            ln = ln[1:].strip()
                        if ln:
                            lines.append(ln)
                    data = ("\n".join(lines) + "\n\n(Source: Lua 5.4.8 lua.h, "
                            "Copyright (C) 1994-2025 Lua.org, PUC-Rio — extracted "
                            "verbatim from the header notice; see "
                            "https://www.lua.org/license.html)\n").encode()
            desired[dest] = data
            print(f"  system: {desc} <- {url}")
        except Exception as e:  # noqa: BLE001
            problems.append(f"{desc}: fetch failed ({url}): {e}")

    # Node / JVM / Ruby / Python texts: header dirs vary by distro; record
    # presence honestly instead of guessing paths. optional-systems README
    # in INDEX generation below carries the conditional-link explanation.
    present_optional: list[str] = []
    for label, cand in [
        ("Node.js headers (/usr/include/node)", Path("/usr/include/node")),
        ("JVM (JAVA_HOME or /usr/lib/jvm)", Path(os.environ.get("JAVA_HOME", "/nonexistent"))),
    ]:
        if cand.is_dir():
            present_optional.append(label)
    # Keep a marker file so the tree shows these were considered.
    desired["system/optional-shims.md"] = (
        "# Optional shim runtimes (linked only when their language is used)\n\n"
        "press itself (rho/presslang) does not link these. `rho build` compiles and\n"
        "links a shim only for languages a project actually steals (see\n"
        "press/ecosystems/*.toml), and each shim's licence applies to programs\n"
        "built with it:\n\n"
        "- Node.js (javascript/typescript shim): MIT-style licence in the Node\n"
        "  distribution (LICENSE in the Node source/binary tarball).\n"
        "- JVM / Java / Kotlin: GPL-2.0 with Classpath Exception (OpenJDK) —\n"
        "  see the JDK's LICENSE + ASSEMBLY_EXCEPTION files.\n"
        "- Ruby: Ruby Licence / BSD-2-Clause dual (see libruby distribution).\n"
        "- Python: PSF Licence (child process via src/backends/python; not linked).\n"
        "- Lua: MIT (text fetched into system/lua/ by this generator).\n"
        "- wasmtime: Apache-2.0 with LLVM Exception (text in system/wasmtime/).\n\n"
        "Present on generation host: "
        + (", ".join(present_optional) if present_optional else "none detected")
        + ".\n"
    ).encode()

    # ---- INDEX.md + README.md (generated, deterministic)
    rows.sort(key=lambda r: (r["name"].lower(), r["version"]))
    idx_lines = [
        "# Dependency licences — press (root Cargo.lock)",
        "",
        "Generated by `tools/generate_licenses.py`. Do not hand-edit; re-run the",
        "script after any `Cargo.lock` change (CI: `--check`).",
        "",
        f"Registry crates: {len(rows)} listed below (includes target-gated crates",
        "present in the lockfile). Plus system libraries under `system/`.",
        "press itself is MIT — see `../LICENSE` (not duplicated here).",
        "",
        "| crate | version | SPDX / licence-file | texts | origin |",
        "|---|---|---|---|---|",
    ]
    for r in rows:
        files_list = ", ".join(f"[{fn}]({r['dir']}/{fn})" for fn in sorted(r["files"]))
        idx_lines.append(
            f"| {r['name']} | {r['version']} | {r['spdx']} | {files_list} | {r['origin']} |"
        )
    idx_lines += [
        "",
        "## Non-crate dependencies",
        "",
        "- `system/llvm-21/` — LLVM 21 (Apache-2.0 with LLVM Exceptions), linked",
        "  via llvm-sys/inkwell. Polly/ISL are stubbed with empty archives by",
        "  `press/build.rs` when the distro ships no static archives; if real",
        "  Polly (LGPL-2.1+) archives are linked, their terms apply to that build.",
        "- `system/zstd/` — zstd (BSD-2-Clause or GPL-2.0, dual), pulled in by",
        "  llvm-sys as a system library (`-lzstd`).",
        "- `system/optional-shims.md` — runtimes linked only for projects that",
        "  steal the matching language (Node/JVM/Ruby/Python/Lua/wasmtime).",
        "",
        "## Not included (separate lockfiles / repos)",
        "",
        "- Nested backend crates (`src/backends/*/` Rust staticlibs and\n"
        "  `src/press-rt/`) have their own Cargo.lock files and are not part\n"
        "  of the root lock above; the wasmtime backend's closure is reviewed\n"
        "  in `docs/dependency-licence-review.md`. The sibling `pressUI/`\n"
        "  plugin repo carries its own `license/` tree (generated from its\n"
        "  own lock by its own `license/tools/generate_licenses.py`); it is a\n"
        "  separate repo checkout, not part of this one. (The deprecated\n"
        "  nested `pressui/` crate was deleted in rev 16.)\n"
        "- Build tools invoked by `rho build` (language package managers and\n"
        "  `ld.lld`) are external programs, not linked libraries; their\n"
        "  licences govern those tools, not binaries press produces (other\n"
        "  than the LLVM/zstd linkage noted above).\n",
    ]
    desired["INDEX.md"] = ("\n".join(idx_lines) + "\n").encode()

    readme = (
        "# press dependency licences\n\n"
        "This directory collects the licence text of every dependency of the\n"
        "`press` package (the `rho` / `presslang` / library binaries built from\n"
        "the repository root), so redistributors can satisfy attribution duties\n"
        "without hunting through the cargo registry.\n\n"
        f"- `INDEX.md` — crate → version → SPDX expression → verbatim texts.\n"
        f"- `crates/<name>-<version>/` — files exactly as shipped in each crate\n"
        f"  (LICENSE/COPYING/NOTICE …). Dual-licensed crates keep *all* their texts.\n"
        f"- `system/` — non-crate linkage: LLVM 21, zstd, and runtimes linked\n"
        f"  only when a project steals that language (see optional-shims.md).\n"
        f"- `tools/generate_licenses.py` — stdlib-only regenerator.\n\n"
        "press itself is MIT; see `../LICENSE`. The vendored\n"
        "`llvm-sys` is included from `../vendor/llvm-sys` (the `[patch.crates-io]`\n"
        "copy), not from crates.io.\n\n"
        "## Regenerating\n\n"
        "```sh\n"
        "python3 license/tools/generate_licenses.py          # rewrite this tree\n"
        "python3 license/tools/generate_licenses.py --check # fail if Cargo.lock drifted (CI)\n"
        "```\n\n"
        "Sources: local cargo registry cache first\n"
        "(`$CARGO_HOME/registry/src`), falling back to crates.io downloads.\n"
        "System texts are copied from the host (`/usr/share/doc`,\n"
        "`/usr/share/common-licenses`) plus upstream fetches for Lua/wasmtime/zstd\n"
        "where no reliable local header copy exists. If a crate yields no licence\n"
        "text the script exits non-zero rather than guessing.\n\n"
        "Note: files under this directory are tracked despite the repo-wide\n"
        "`.gitignore` patterns for build artefacts (see `license/.gitignore`).\n"
    )
    desired["README.md"] = readme.encode()
    # Keep generated tree tracked: negations live in license/.gitignore itself.
    desired[".gitignore"] = b"# Licence texts are tracked even where root patterns ignore build artefacts.\n!*\n.gen-cache/\n__pycache__/\n"

    if problems:
        print("\nPROBLEMS:", file=sys.stderr)
        for p in problems:
            print(f"  - {p}", file=sys.stderr)

    # ---- write or check
    if check:
        drift = []
        # Compare desired vs on-disk (excluding .gen-cache, tools/, .gitignore handled: tools script itself not in desired)
        for rel, data in desired.items():
            p = LICENSE_DIR / rel
            if not p.is_file() or p.read_bytes() != data:
                drift.append(rel)
        # Extras on disk under crates/ + system/ not in desired (tool script exempt)
        for base in ("crates", "system"):
            root_dir = LICENSE_DIR / base
            if root_dir.is_dir():
                for p in sorted(root_dir.rglob("*")):
                    if p.is_file():
                        rel = str(p.relative_to(LICENSE_DIR))
                        if rel not in desired:
                            drift.append(f"extra:{rel}")
        for rel in ("INDEX.md", "README.md"):
            p = LICENSE_DIR / rel
            if not p.is_file() or p.read_bytes() != desired[rel]:
                if rel not in drift:
                    drift.append(rel)
        if drift:
            print(f"--check FAILED, drift ({len(drift)}):", file=sys.stderr)
            for d in drift[:40]:
                print(f"  {d}", file=sys.stderr)
            return 1
        if problems:
            return 1
        print("--check OK: license/ matches generator output for current Cargo.lock")
        return 0

    if problems:
        print("Refusing to write an incomplete tree; fix problems above.", file=sys.stderr)
        return 1

    # Wholesale rewrite of generated areas (tools/ preserved, incl. this script).
    for sub in ("crates", "system"):
        d = LICENSE_DIR / sub
        if d.exists():
            shutil.rmtree(d)
    for rel, data in sorted(desired.items()):
        if rel.startswith("tools/"):
            continue
        dest = LICENSE_DIR / rel
        dest.parent.mkdir(parents=True, exist_ok=True)
        dest.write_bytes(data)
    if cache_dir.exists():
        shutil.rmtree(cache_dir, ignore_errors=True)
    print(f"\nWrote {len(desired)} files under {LICENSE_DIR} for {len(rows)} crates + system libs.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
