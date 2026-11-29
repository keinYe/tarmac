"""Rasterize the Tarmac logo to PNG, ICO, or macOS ICNS.

Geometry mirrors apps/tarmac-app/assets/tarmac.svg (viewBox 64); keep both in sync.
The window icon is 128 px: X servers without BIG-REQUESTS (e.g. xrdp) cap a request at
65535 words, so a 256 px _NET_WM_ICON (65538 words) is silently dropped. Verified
2026-11-16: 128 set, 256/512 empty. GNOME Shell's dock does not use this property at all;
it matches the application icon through the packaged desktop entry.
An output ending in .ico is the Windows exe icon: rendered at SIZE (use 256) and stored at the
sizes Explorer, the taskbar and Task Manager pick from.
An output ending in .icns is the macOS bundle icon: rendered with macOS HIG safe-area padding
(~824x824 tile inside 1024x1024) across standard iconset PNG chunks.
Usage: python3 scripts/render-icon.py [size] [output]
  python3 scripts/render-icon.py 256 apps/tarmac-app/assets/tarmac.ico
  python3 scripts/render-icon.py 1024 apps/tarmac-app/assets/tarmac.icns
"""
import io
import struct
import sys
from pathlib import Path

from PIL import Image, ImageDraw

SIZE = int(sys.argv[1]) if len(sys.argv) > 1 else 128
OUT = Path(sys.argv[2]) if len(sys.argv) > 2 else Path(__file__).resolve().parent.parent / "apps/tarmac-app/assets/tarmac.png"

ICNS_CHUNKS = (
    (b"icp4", 16),
    (b"icp5", 32),
    (b"icp6", 64),
    (b"ic07", 128),
    (b"ic08", 256),
    (b"ic09", 512),
    (b"ic10", 1024),
    (b"ic11", 32),
    (b"ic12", 64),
    (b"ic13", 256),
    (b"ic14", 512),
)


def render_logo(size: int, margin_ratio: float = 0.0) -> Image.Image:
    scale = 4 if size <= 512 else 2  # supersample, then downscale for anti-aliasing
    canvas = size * scale
    margin = canvas * margin_ratio
    tile = canvas - 2 * margin
    k = tile / 64
    image = Image.new("RGBA", (canvas, canvas), (0, 0, 0, 0))
    draw = ImageDraw.Draw(image)
    p = lambda v: margin + v * k  # noqa: E731 - viewBox units to pixels

    # Tile: 62x62 at (1,1), radius 14, 2-unit border centered on the edge (outer 0..64, inner 2..62).
    draw.rounded_rectangle([p(0), p(0), p(64), p(64)], radius=p(15), fill="#292f35")
    draw.rounded_rectangle([p(2), p(2), p(62), p(62)], radius=p(13), fill="#121417")
    # Lanes.
    for x, y, w, color in ((11, 18, 16, "#f0a54a"), (11, 29.5, 11, "#5fd787"), (11, 41, 14, "#ff7474")):
        draw.rounded_rectangle([p(x), p(y), p(x + w), p(y + 5)], radius=p(2.5), fill=color)
    # Chevron with round caps and join.
    points = [(p(34), p(17)), (p(49), p(32)), (p(34), p(47))]
    width = p(7)
    draw.line(points, fill="#4fd1c5", width=round(width), joint="curve")
    r = width / 2
    for x, y in points:
        draw.ellipse([x - r, y - r, x + r, y + r], fill="#4fd1c5")

    return image.resize((size, size), Image.LANCZOS)


def write_icns(out: Path) -> None:
    png_by_size: dict[int, bytes] = {}
    for _, dim in ICNS_CHUNKS:
        if dim not in png_by_size:
            buf = io.BytesIO()
            render_logo(dim, margin_ratio=100 / 1024).save(buf, format="PNG")
            png_by_size[dim] = buf.getvalue()

    chunks = [
        ostype + struct.pack(">I", 8 + len(png_by_size[dim])) + png_by_size[dim]
        for ostype, dim in ICNS_CHUNKS
    ]
    body = b"".join(chunks)
    out.write_bytes(b"icns" + struct.pack(">I", 8 + len(body)) + body)


def main() -> None:
    OUT.parent.mkdir(parents=True, exist_ok=True)
    if OUT.suffix == ".icns":
        write_icns(OUT)
        print(f"wrote {OUT} (macOS icns)")
    elif OUT.suffix == ".ico":
        icon = render_logo(SIZE)
        icon.save(OUT, sizes=[(s, s) for s in (16, 24, 32, 48, 64, 128, 256) if s <= SIZE])
        print(f"wrote {OUT} ({SIZE}x{SIZE})")
    else:
        render_logo(SIZE).save(OUT)
        print(f"wrote {OUT} ({SIZE}x{SIZE})")


if __name__ == "__main__":
    main()
