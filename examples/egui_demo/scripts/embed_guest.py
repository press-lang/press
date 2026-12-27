#!/usr/bin/env python3
"""Write pressSRC/main.pressl with the guest crate embedded in its steal().

The steal() install command runs inside the Rust sandbox, so it cannot read a
project-relative file. The guest crate source (guest/Cargo.toml and
guest/src/lib.rs) is base64-encoded into the command instead, like the pressUI
plugin embeds its C state helper.

Usage:
  python3 scripts/embed_guest.py          # rewrite pressSRC/main.pressl
  python3 scripts/embed_guest.py --check  # fail if main.pressl is stale
"""
import base64
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
GUEST = ROOT / "guest"
MAIN = ROOT / "pressSRC" / "main.pressl"


def b64(path: pathlib.Path) -> str:
    return base64.b64encode(path.read_bytes()).decode("ascii")


def render() -> str:
    toml = b64(GUEST / "Cargo.toml")
    lib = b64(GUEST / "src" / "lib.rs")
    install = (
        f"mkdir -p src && printf %s '{toml}' | base64 -d > Cargo.toml "
        f"&& printf %s '{lib}' | base64 -d > src/lib.rs"
    )
    return (
        "# egui demo: tests the new Press graphics window (press:window) with egui.\n"
        "#\n"
        "# `steal( egui @ rust ... )` installs the guest crate below into the Rust\n"
        "# sandbox. The Rust frontend calls `egui_probe(width, height)` once per\n"
        "# frame: egui lays out the UI, the guest rasterizes it, and the frame is\n"
        "# presented on the Press window. With no window host it runs headless and\n"
        "# prints the count of non-transparent pixels in the rendered frame.\n"
        "#\n"
        "# The crate source lives in guest/. After editing it, run\n"
        "# `python3 scripts/embed_guest.py` to refresh the embedded copy.\n"
        f'steal( egui @ rust "{install}" )\n'
        "print(egui_probe(420, 300)@rust)\n"
    )


def main() -> int:
    text = render()
    if "--check" in sys.argv[1:]:
        current = MAIN.read_text() if MAIN.is_file() else ""
        if current != text:
            print("pressSRC/main.pressl is stale; run scripts/embed_guest.py")
            return 1
        return 0
    MAIN.parent.mkdir(parents=True, exist_ok=True)
    MAIN.write_text(text)
    print(f"wrote {MAIN}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
