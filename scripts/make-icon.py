#!/usr/bin/env python3
"""Generate assets/streamextract.ico (multi-size PNG ICO, stdlib only).

Design: blue rounded square, white down-arrow into a tray (download glyph).
Re-run: python3 scripts/make-icon.py
"""
import struct, zlib, os

def png(size):
    def px(x, y):
        # rounded-rect mask
        r = size * 0.18
        inner_x0, inner_x1 = r, size - r
        inner_y0, inner_y1 = r, size - r
        cx = min(max(x, inner_x0), inner_x1)
        cy = min(max(y, inner_y0), inner_y1)
        if (x - cx) ** 2 + (y - cy) ** 2 > r * r:
            return (0, 0, 0, 0)
        # vertical gradient #2f6fed -> #1d4ed8
        t = y / max(size - 1, 1)
        col = (int(47 + (29 - 47) * t), int(111 + (216 - 111) * t), int(237 + (216 - 237) * t), 255)
        # white arrow: shaft + triangular head + tray
        c = size / 2
        shaft_w = size * 0.16
        if abs(x - c) <= shaft_w / 2 and size * 0.26 <= y <= size * 0.52:
            return (255, 255, 255, 255)
        head_top, head_bot = size * 0.52, size * 0.72
        if head_top <= y <= head_bot:
            half = shaft_w / 2 + (size * 0.20) * ((y - head_top) / (head_bot - head_top))
            if abs(x - c) <= half:
                return (255, 255, 255, 255)
        if size * 0.78 <= y <= size * 0.86 and abs(x - c) <= size * 0.28:
            return (255, 255, 255, 255)
        return col

    raw = b"".join(
        b"\x00" + b"".join(bytes(px(x, y)) for x in range(size))
        for y in range(size)
    )
    def chunk(tag, data):
        c = struct.pack(">I", len(data)) + tag + data
        return c + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(raw, 9)) + chunk(b"IEND", b"")

def main():
    sizes = [16, 20, 24, 32, 48, 64, 128, 256]
    images = [png(s) for s in sizes]
    out = struct.pack("<HHH", 0, 1, len(sizes))
    offset = 6 + 16 * len(sizes)
    for s, img in zip(sizes, images):
        out += struct.pack(
            "<BBBBHHII",
            0 if s == 256 else s, 0 if s == 256 else s,
            0, 0, 1, 32, len(img), offset,
        )
        offset += len(img)
    out += b"".join(images)
    path = os.path.join(os.path.dirname(__file__), "..", "assets", "streamextract.ico")
    with open(path, "wb") as f:
        f.write(out)
    print(f"wrote {path} ({len(out)} bytes)")

if __name__ == "__main__":
    main()
