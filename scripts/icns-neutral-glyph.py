#!/usr/bin/env python3
"""Redraw the Mac app icon's "e" in the neutral #EDEDED instead of the warm bone #EFEDE7.

The icon (crates/desktop/macos/AppIcon.icns, T-88) has no vector source in this repository, so this recolours
its pixels: the tile, its shadow and the grey dot are neutral or cool (red <= blue), and only the glyph and the
edges blended with it lean warm (red > blue). Setting red and blue to green on those pixels gives exactly what
drawing the glyph in a neutral grey of the same green would (the bone's green is #ED, so #EFEDE7 becomes #EDEDED),
anti-aliased edges and the glyph's sheen included. Deterministic: running it again changes no pixel.

    python3 scripts/icns-neutral-glyph.py crates/desktop/macos/AppIcon.icns   # needs Pillow and macOS iconutil
"""
import pathlib
import subprocess
import sys
import tempfile

from PIL import Image


def neutral(path: pathlib.Path) -> int:
    im = Image.open(path).convert("RGBA")
    px = [(g, g, g, a) if r > b else (r, g, b, a) for r, g, b, a in im.getdata()]
    changed = sum(1 for old, new in zip(im.getdata(), px) if old != new)
    im.putdata(px)
    im.save(path, optimize=True)
    return changed


def main(icns: str) -> None:
    icns_path = pathlib.Path(icns).resolve()
    with tempfile.TemporaryDirectory() as tmp:
        iconset = pathlib.Path(tmp) / "AppIcon.iconset"
        subprocess.run(["iconutil", "-c", "iconset", "-o", str(iconset), str(icns_path)], check=True)
        for png in sorted(iconset.glob("*.png")):
            print(f"{png.name}: {neutral(png)} pixels")
        subprocess.run(["iconutil", "-c", "icns", "-o", str(icns_path), str(iconset)], check=True)


if __name__ == "__main__":
    main(sys.argv[1] if len(sys.argv) > 1 else "crates/desktop/macos/AppIcon.icns")
