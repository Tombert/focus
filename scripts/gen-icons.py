#!/usr/bin/env python3
"""Render the app icon (rounded wombat-dark square, green check ring) to PNGs. Stdlib only."""
import math, os, struct, sys, zlib

BG, RING, CHECK = (0x24, 0x24, 0x24), (0x95, 0xE4, 0x54), (0xF6, 0xF3, 0xE8)

def seg_dist(px, py, ax, ay, bx, by):
    dx, dy = bx - ax, by - ay
    t = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / (dx * dx + dy * dy)))
    return math.hypot(px - (ax + t * dx), py - (ay + t * dy))

def shade(u, v, maskable):
    # u, v in [0,1]; returns RGBA. maskable: True (full bleed), False (rounded square),
    # "circle", or "fg" (ring and check only, on transparent, for Android adaptive icons).
    if maskable == "fg":
        u, v = 0.5 + (u - 0.5) * 1.25, 0.5 + (v - 0.5) * 1.25
    elif maskable == "circle":
        if math.hypot(u - 0.5, v - 0.5) > 0.5:
            return None
    else:
        r = 0.0 if maskable else 0.22
        qx, qy = abs(u - 0.5) - (0.5 - r), abs(v - 0.5) - (0.5 - r)
        outside = math.hypot(max(qx, 0), max(qy, 0)) - r
        if outside > 0:
            return None
    col = None if maskable == "fg" else BG
    d = math.hypot(u - 0.5, v - 0.5)
    if abs(d - 0.30) < 0.045:
        col = RING
    cd = min(seg_dist(u, v, 0.37, 0.51, 0.46, 0.60), seg_dist(u, v, 0.46, 0.60, 0.64, 0.41))
    if cd < 0.035:
        col = CHECK
    return col

def render(size, maskable=False, ss=4, alpha=True):
    rows = []
    for y in range(size):
        row = bytearray([0])
        for x in range(size):
            acc = [0, 0, 0, 0]
            for sy in range(ss):
                for sx in range(ss):
                    c = shade((x + (sx + 0.5) / ss) / size, (y + (sy + 0.5) / ss) / size, maskable)
                    if c:
                        acc[0] += c[0]; acc[1] += c[1]; acc[2] += c[2]; acc[3] += 255
            n = ss * ss
            a = acc[3] // n
            if a:
                px = [acc[0] * 255 // acc[3], acc[1] * 255 // acc[3], acc[2] * 255 // acc[3]]
                row += bytes(px + [a] if alpha else px)
            else:
                row += b"\0\0\0\0" if alpha else bytes(BG)
        rows.append(bytes(row))
    def chunk(t, d):
        return struct.pack(">I", len(d)) + t + d + struct.pack(">I", zlib.crc32(t + d) & 0xFFFFFFFF)
    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6 if alpha else 2, 0, 0, 0)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", zlib.compress(b"".join(rows), 9)) + chunk(b"IEND", b"")

if sys.argv[1] == "--ios":
    # App Store icon: 1024 px, full-bleed, no alpha channel (iOS applies the rounding).
    with open(sys.argv[2], "wb") as f:
        f.write(render(1024, True, 2, alpha=False))
    sys.exit(0)
if sys.argv[1] == "--android":
    # Launcher icons for res/: legacy (rounded square, circle) and adaptive foregrounds; the
    # adaptive background is the colour in values/ic_launcher_background.xml.
    res = sys.argv[2]
    for dpi, k in [("mdpi", 1), ("hdpi", 1.5), ("xhdpi", 2), ("xxhdpi", 3), ("xxxhdpi", 4)]:
        d = os.path.join(res, "mipmap-" + dpi)
        os.makedirs(d, exist_ok=True)
        for name, size, mask in [("ic_launcher.png", int(48 * k), False), ("ic_launcher_round.png", int(48 * k), "circle"),
                                 ("ic_launcher_foreground.png", int(108 * k), "fg")]:
            with open(os.path.join(d, name), "wb") as f:
                f.write(render(size, mask, 3))
    sys.exit(0)
out = sys.argv[1]
os.makedirs(out, exist_ok=True)
# iOS ignores transparency on touch icons, so the apple icon is full-bleed.
for name, size, mask in [("icon-192.png", 192, False), ("icon-512.png", 512, True), ("apple-touch-icon.png", 180, True)]:
    with open(os.path.join(out, name), "wb") as f:
        f.write(render(size, mask, 3 if size > 256 else 4))
print("icons written")
