#!/usr/bin/env python3
"""Generate license/ for press-rs-lib (press-plugin SDK) — licence texts.

Repo shape today: Cargo.lock contains ONLY the root package
`press-plugin 0.1.0` with no dependencies. The generated tree therefore
has no crates/ entries — INDEX.md states that plainly instead of implying
coverage that does not exist. If dependencies are added later, registry
crates are collected exactly as in press/license/tools/ (local cargo
cache → crates.io tarball → SPDX canonical template fallback for crates
publishing no licence file, clearly labelled).

The package declares `license = "MIT"` in Cargo.toml but the repo ships
no root LICENSE file; that gap is flagged in INDEX.md/README.md, not
papered over with an invented holder line. Regenerate after any
Cargo.lock change; CI: --check.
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
REPO_ROOT = LICENSE_DIR.parent
LOCK = REPO_ROOT / "Cargo.lock"

LIC_NAME = re.compile(
    r"^(LICENSE|LICENCE|COPYING|COPYRIGHT|NOTICE)([-_.].*)?$|"
    r"^(MIT|Apache-?2\.0|BSD.*|Unlicense|Zlib|Unicode-DFS.*|CC0.*)\.txt$",
    re.IGNORECASE,
)
SKIP_DIRS = {"target", ".git", "node_modules"}


def spdx_of_toml_text(text: str) -> tuple[str, str] | None:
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


def fetch_url(url: str) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "press-license-gen/1"})
    with urllib.request.urlopen(req, timeout=60) as resp:  # noqa: S310 (fixed hosts)
        return resp.read()


def fetch_crate_files(name: str, version: str) -> dict[str, bytes]:
    blob = fetch_url(f"https://static.crates.io/crates/{name}/{name}-{version}.crate")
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
    toml_bytes = files.get("Cargo.toml")
    if toml_bytes is None and "Cargo.toml.orig" in files:
        toml_bytes = files["Cargo.toml.orig"]
    lic = spdx_of_toml_text(toml_bytes.decode("utf-8", "replace")) if toml_bytes else None
    lic_files = {
        rel: data for rel, data in sorted(files.items())
        if "/" not in rel and LIC_NAME.match(Path(rel).name)
    }
    if not lic_files:
        lic_files = {
            rel: data for rel, data in sorted(files.items())
            if LIC_NAME.match(Path(rel).name)
        }
    if lic is None:
        raise ValueError("no license/license-file field in Cargo.toml")
    kind, expr = lic
    if kind == "license-file" and expr not in lic_files and expr in files:
        lic_files[expr] = files[expr]
    if not lic_files:
        raise ValueError(f"no licence text files found (declared {kind}={expr})")
    return expr, kind, lic_files


def spdx_template(spdx_id: str) -> bytes:
    data = json.loads(fetch_url(f"https://spdx.org/licenses/{spdx_id}.json").decode("utf-8", "replace"))
    text = data.get("licenseText")
    if not text:
        raise ValueError(f"no licenseText for SPDX id {spdx_id}")
    return text.encode()


def spdx_ids_of(expr: str) -> list[str]:
    # Crude split sufficient for template fallback ids (no WITH/AND nesting in practice here).
    expr = expr.replace("(", " ").replace(")", " ")
    ids = []
    for tok in re.split(r"\s+(?:OR|AND)\s+", expr):
        tok = tok.strip()
        if tok and tok != "+" and "WITH" not in tok and tok not in ids:
            ids.append(tok)
    return ids


def load_lock() -> list[dict]:
    return tomllib.loads(LOCK.read_text(encoding="utf-8"))["package"]


def main(argv: list[str]) -> int:
    check = "--check" in argv
    cache_dir = LICENSE_DIR / ".gen-cache"
    problems: list[str] = []

    pkgs = load_lock()
    root_local = [p for p in pkgs if p.get("source") is None]
    external = [p for p in pkgs if p.get("source", "").startswith("registry+")]
    other = [p for p in pkgs if p.get("source") is not None and not p.get("source", "").startswith("registry+")]
    if other:
        problems.append(f"unexpected package sources: {[p['name'] for p in other]}")
    print(f"lock: {len(pkgs)} packages ({len(external)} registry, {len(root_local)} root-local)")
    for p in root_local:
        print(f"  root-local (own code, not collected): {p['name']}-{p['version']} deps={p.get('dependencies', [])}")

    desired: dict[str, bytes] = {}
    rows: list[dict] = []

    def add_crate(name: str, version: str, files: dict[str, bytes], origin: str) -> None:
        expr, kind, lic_files = collect_from_files(files)
        base = f"crates/{name}-{version}"
        for rel, data in lic_files.items():
            dest = f"{base}/{Path(rel).name}" if "/" not in rel else f"{base}/{rel}"
            desired[dest] = data
        rows.append({
            "name": name, "version": version, "spdx": expr, "kind": kind,
            "origin": origin, "dir": base,
            "files": sorted(Path(r).name for r in lic_files),
        })
        print(f"  {name}-{version}: {expr} ({len(lic_files)} file(s), {origin})")

    def add_via_templates(name: str, version: str, expr: str) -> None:
        base = f"crates/{name}-{version}"
        names = []
        for sid in spdx_ids_of(expr):
            fname = f"SPDX-{sid}.template-fallback.txt"
            header = (
                f"NOTE: canonical {sid} text from spdx.org — this crate publishes\n"
                f"no licence file of its own. Copyright holder per crate metadata.\n\n"
            ).encode()
            desired[f"{base}/{fname}"] = header + spdx_template(sid)
            names.append(fname)
        rows.append({
            "name": name, "version": version, "spdx": expr, "kind": "license",
            "origin": "SPDX canonical template fallback (crate publishes no licence file)",
            "dir": base, "files": sorted(names),
        })
        print(f"  {name}-{version}: {expr} ({len(names)} file(s), SPDX template fallback)")

    for p in sorted(external, key=lambda x: (x["name"], x["version"])):
        name, version = p["name"], p["version"]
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
            # Template fallback from the crate's declared SPDX expression.
            expr = None
            if files and "Cargo.toml" in files:
                lic = spdx_of_toml_text(files["Cargo.toml"].decode("utf-8", "replace"))
                expr = lic[1] if lic else None
            if expr is None:
                try:
                    lic = spdx_of_toml_text(fetch_crate_files(name, version)["Cargo.toml"].decode("utf-8", "replace"))
                    expr = lic[1] if lic else None
                except Exception:
                    pass
            if expr:
                try:
                    add_via_templates(name, version, expr)
                except Exception as e2:  # noqa: BLE001
                    problems.append(f"{name}-{version}: {e}; template fallback: {e2}")
            else:
                problems.append(f"{name}-{version}: {e} (no SPDX expression available)")

    desired[".gitignore"] = (
        b"# Licence texts are tracked even where root patterns ignore build artefacts.\n"
        b"!*\n.gen-cache/\n__pycache__/\n"
    )

    repo_name = REPO_ROOT.name
    own_note = "no root LICENSE file in this repo"
    pkg = {}
    manifest = REPO_ROOT / "Cargo.toml"
    if manifest.is_file():
        try:
            pkg = tomllib.loads(manifest.read_text(encoding="utf-8")).get("package", {})
            if "license" in pkg:
                own_note = f"declared in Cargo.toml as `{pkg['license']}` (no root LICENSE file in this repo — add one so redistributors can copy the holder line)"
            elif "license-file" in pkg:
                own_note = f"license-file = {pkg['license-file']} in Cargo.toml"
        except Exception:
            pass

    idx = [
        f"# Dependency licences — {repo_name} (Cargo.lock)",
        "",
        "Generated by `tools/generate_licenses.py`. Do not hand-edit; re-run the",
        "script after any `Cargo.lock` change (CI: `--check`).",
        "",
        f"This repo itself: {own_note}.",
        "",
    ]
    if rows:
        idx += [
            f"Registry crates: {len(rows)} listed below.",
            "",
            "| crate | version | SPDX / licence-file | texts | origin |",
            "|---|---|---|---|---|",
        ]
        for r in sorted(rows, key=lambda x: (x["name"].lower(), x["version"])):
            files_list = ", ".join(f"[{fn}]({r['dir']}/{fn})" for fn in sorted(r["files"]))
            idx.append(f"| {r['name']} | {r['version']} | {r['spdx']} | {files_list} | {r['origin']} |")
        idx.append("")
    else:
        idx += [
            "## External dependencies: none",
            "",
            "`Cargo.lock` contains only the root package (`press-plugin`) with",
            "zero dependencies — there are no registry crates to collect.",
            "This index will list crates here automatically once any are added;",
            "re-run the generator after such a change.",
            "",
        ]
    idx += [
        "## Template fallbacks",
        "",
        "Files named `SPDX-*.template-fallback.txt` (if any appear) are canonical",
        "SPDX texts from spdx.org for crates publishing no licence file anywhere;",
        "they are not the author's own file (holder is in crate metadata).",
        "",
        "## Not included (sibling repos / separate locks)",
        "",
        "- Consumers that depend on `press-plugin` (e.g. plugin projects) carry their",
        "  own license/ collections including this SDK as a path dependency.",
        "- The `press` compiler repo and `press-test` suite likewise carry their",
        "  own collections; see their license/README.md files.",
        "",
    ]
    desired["INDEX.md"] = ("\n".join(idx) + "\n").encode()

    readme = (
        f"# {repo_name} dependency licences\n\n"
        "This directory collects licence texts for every dependency of this\n"
        "package (per `Cargo.lock`).\n\n"
        f"Status today: **zero external dependencies** — the lock contains only\n"
        f"`press-plugin` itself, so there are no `crates/` entries; `INDEX.md`\n"
        f"states this plainly. The generator handles future registry crates\n"
        f"(local cargo cache → crates.io tarball → labelled SPDX template\n"
        f"fallback for file-less crates).\n\n"
        f"This repo itself: {own_note}.\n\n"
        "## Regenerating\n\n"
        "```sh\n"
        "python3 license/tools/generate_licenses.py          # rewrite this tree\n"
        "python3 license/tools/generate_licenses.py --check # fail if Cargo.lock drifted (CI)\n"
        "```\n"
    )
    desired["README.md"] = readme.encode()

    if problems:
        print("\nPROBLEMS:", file=sys.stderr)
        for p in problems:
            print(f"  - {p}", file=sys.stderr)

    if check:
        drift = []
        for rel, data in desired.items():
            pth = LICENSE_DIR / rel
            if not pth.is_file() or pth.read_bytes() != data:
                drift.append(rel)
        for base in ("crates", "system"):
            root_dir = LICENSE_DIR / base
            if root_dir.is_dir():
                for pth in sorted(root_dir.rglob("*")):
                    if pth.is_file():
                        rel = str(pth.relative_to(LICENSE_DIR))
                        if rel not in desired:
                            drift.append(f"extra:{rel}")
        for rel in ("INDEX.md", "README.md"):
            pth = LICENSE_DIR / rel
            if not pth.is_file() or pth.read_bytes() != desired[rel]:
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
    print(f"\nWrote {len(desired)} files under {LICENSE_DIR} for {len(rows)} crates.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
