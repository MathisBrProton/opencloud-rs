"""Builds the app icons in assets/ from OpenCloud's logo (opencloud-eu/desktop,
src/resources/theme/universal/opencloud-icon.svg), drawn in Rust orange.

    python -I scripts/make-icons.py
"""
import struct
import sys
from io import BytesIO
from pathlib import Path

from PIL import Image, ImageDraw

BACKGROUND = (0x20, 0x43, 0x4F)  # OpenCloud petrol, as in the original
ORANGE = (0xF4, 0x6B, 0x1E)  # Rust orange, in place of the original lilac
# The three shapes of the logo, in its 512 x 512 coordinates.
SHAPES = [
    [(255.98, 342.75), (271.89, 333.57), (271.89, 267.12), (329.08, 234.1), (329.08, 215.78),
     (313.18, 206.6), (255.6, 239.84), (198.83, 207.06), (182.93, 216.24), (182.93, 234.56),
     (240.12, 267.58), (240.12, 333.59)],
    [(401.95, 150.82), (256, 66.56), (110.05, 150.82), (110.05, 187.5), (256, 103.24), (401.95, 187.5)],
    [(401.95, 324.5), (256, 408.76), (110.06, 324.5), (110.06, 361.17), (256, 445.43), (401.95, 361.17)],
]
# Tray badges (bottom right): state -> colour.
BADGES = {"idle": None, "sync": (0x3B, 0x82, 0xF6), "paused": (0xF5, 0x9E, 0x0B), "error": (0xEF, 0x44, 0x44)}


def logo(size: int, badge=None) -> Image.Image:
    ss = 8  # drawn large, then scaled down: smooth edges at every size
    big = size * ss
    img = Image.new("RGBA", (big, big), BACKGROUND + (255,))
    d = ImageDraw.Draw(img)
    k = big / 512
    for shape in SHAPES:
        d.polygon([(x * k, y * k) for x, y in shape], fill=ORANGE + (255,))
    if badge:
        r = big * 0.25
        cx = cy = big - r - big * 0.02
        d.ellipse((cx - r - big * 0.05, cy - r - big * 0.05, cx + r + big * 0.05, cy + r + big * 0.05), fill=(255, 255, 255, 255))
        d.ellipse((cx - r, cy - r, cx + r, cy + r), fill=badge + (255,))
    return img.resize((size, size), Image.LANCZOS)


def ico(images) -> bytes:
    """ICO with PNG-compressed entries (Windows Vista and later), largest last."""
    blobs = []
    for im in images:
        b = BytesIO()
        im.save(b, "PNG")
        blobs.append((im.width, b.getvalue()))
    out = struct.pack("<HHH", 0, 1, len(blobs))
    offset = 6 + 16 * len(blobs)
    for w, data in blobs:
        out += struct.pack("<BBBBHHII", w % 256, w % 256, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    return out + b"".join(d for _, d in blobs)


def main():
    out = Path(sys.argv[1] if len(sys.argv) > 1 else "assets")
    out.mkdir(exist_ok=True)
    sizes = [16, 20, 24, 32, 40, 48, 64, 96, 128, 256]
    (out / "opencloud-rs.ico").write_bytes(ico([logo(s) for s in sizes]))
    logo(256).save(out / "opencloud-rs-256.png")
    logo(1024).save(out / "opencloud-rs-1024.png")
    # Raw RGBA for the window and the tray (no image decoder in the binaries).
    (out / "window-64.rgba").write_bytes(logo(64).tobytes())
    for name, colour in BADGES.items():
        (out / f"tray-{name}-32.rgba").write_bytes(logo(32, colour).tobytes())
        logo(64, colour).save(out / f"preview-tray-{name}.png")


main()
