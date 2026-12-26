# SPDX-License-Identifier: GPL-3.0-or-later
"""Generate crisp multi-resolution Industrial Dark Rust icons for Rust Link."""

import math
import os
import struct
import zlib

OUT_DIR = os.path.dirname(os.path.abspath(__file__))


def clamp01(v: float) -> float:
    return 0.0 if v < 0.0 else (1.0 if v > 1.0 else v)


def smoothstep(e0: float, e1: float, x: float) -> float:
    t = clamp01((x - e0) / (e1 - e0))
    return t * t * (3.0 - 2.0 * t)


def sd_round_box(px: float, py: float, bx: float, by: float, r: float) -> float:
    qx = abs(px) - bx + r
    qy = abs(py) - by + r
    return math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - r


def sd_ring_rect(px: float, py: float, cx: float, cy: float, hw: float, hh: float, r: float, thick: float, angle: float) -> float:
    ca, sa = math.cos(angle), math.sin(angle)
    dx, dy = px - cx, py - cy
    rx = dx * ca + dy * sa
    ry = -dx * sa + dy * ca
    return abs(sd_round_box(rx, ry, hw, hh, r)) - thick


def mix(a, b, t):
    return (
        a[0] + (b[0] - a[0]) * t,
        a[1] + (b[1] - a[1]) * t,
        a[2] + (b[2] - a[2]) * t,
    )


def sample(x: float, y: float) -> tuple[int, int, int, int]:
    """Sample normalized coords in [-1, 1] x [-1, 1]."""
    # Squircle tile
    d_tile = sd_round_box(x, y, 0.90, 0.90, 0.34)
    if d_tile > 0.03:
        return (0, 0, 0, 0)

    # Background vertical dark charcoal sheen
    t_bg = clamp01((y + 0.9) / 1.8)
    bg_top = (28.0, 28.0, 34.0)
    bg_bot = (13.0, 13.0, 16.0)
    col = mix(bg_top, bg_bot, t_bg)

    # Subtle diagonal copper aura behind bottom-right link
    glow = math.exp(-((x - 0.22) ** 2 + (y - 0.16) ** 2) * 3.8)
    col = mix(col, (140.0, 42.0, 28.0), glow * 0.28)

    # Interlocking angled link rings (Industrial Rust Link emblem)
    ang = math.radians(-38.0)
    ca, sa = math.cos(ang), math.sin(ang)
    rx = x * ca + y * sa
    ry = -x * sa + y * ca
    # Place both links directly in rotated frame so crossings sit at (0, ±0.20)
    # and ry=0 falls squarely in the hollow interior of both links (flawless weave!).
    d_steel = abs(sd_round_box(rx + 0.20, ry, 0.36, 0.20, 0.14)) - 0.084
    d_copper = abs(sd_round_box(rx - 0.20, ry, 0.36, 0.20, 0.14)) - 0.084
    over_copper = (ry < 0.0)

    steel_t = clamp01((y + 0.52) * 1.05)
    steel_col = mix((248.0, 248.0, 250.0), (196.0, 198.0, 206.0), steel_t)

    cop_t = clamp01((x * 0.6 + y * 0.8 + 0.32) * 1.0)
    copper_col = mix((242.0, 102.0, 66.0), (186.0, 44.0, 26.0), cop_t)

    # Crisp edge anti-aliasing
    aa_w = 0.014
    s_alpha = 1.0 - smoothstep(-aa_w, aa_w, d_steel)
    c_alpha = 1.0 - smoothstep(-aa_w, aa_w, d_copper)

    # Subtle contact shadows on dark backing
    s_sh = (1.0 - smoothstep(-0.01, 0.09, d_steel)) * 0.38
    c_sh = (1.0 - smoothstep(-0.01, 0.09, d_copper)) * 0.38
    col = mix(col, (0.0, 0.0, 0.0), max(s_sh, c_sh))

    if over_copper:
        # Steel under, copper over with clean cutout gap where copper crosses steel
        gap = 1.0 - smoothstep(0.018, 0.060, d_copper)
        s_alpha *= 1.0 - gap
        col = mix(col, steel_col, s_alpha)
        col = mix(col, copper_col, c_alpha)
    else:
        # Copper under, steel over with clean cutout gap where steel crosses copper
        gap = 1.0 - smoothstep(0.018, 0.060, d_steel)
        c_alpha *= 1.0 - gap
        col = mix(col, copper_col, c_alpha)
        col = mix(col, steel_col, s_alpha)

    # Sharp beveled inner rim (replaces blurry rim)
    rim_mask = 1.0 - smoothstep(0.008, 0.022, abs(d_tile + 0.025))
    rim_col = mix((92.0, 92.0, 104.0), (206.0, 66.0, 43.0), clamp01((x + y + 1.0) * 0.5))
    col = mix(col, rim_col, rim_mask * 0.80)

    # Tile outer alpha
    a = 1.0 - smoothstep(-0.012, 0.012, d_tile)
    return (
        int(max(0, min(255, round(col[0])))),
        int(max(0, min(255, round(col[1])))),
        int(max(0, min(255, round(col[2])))),
        int(max(0, min(255, round(a * 255.0)))),
    )


def render_png(size: int) -> bytes:
    ss = 2 if size >= 64 else 3
    rows = bytearray()
    for py in range(size):
        rows.append(0)  # filter byte None
        for px in range(size):
            r = g = b = a = 0.0
            for sy in range(ss):
                for sx in range(ss):
                    nx = ((px + (sx + 0.5) / ss) / size) * 2.0 - 1.0
                    ny = ((py + (sy + 0.5) / ss) / size) * 2.0 - 1.0
                    sr, sg, sb, sa = sample(nx, ny)
                    w = sa / 255.0
                    r += sr * w
                    g += sg * w
                    b += sb * w
                    a += sa
            n = float(ss * ss)
            aa = a / n
            if aa > 0.5:
                inv = 255.0 / a
                rows.extend((
                    int(min(255, round(r * inv))),
                    int(min(255, round(g * inv))),
                    int(min(255, round(b * inv))),
                    int(min(255, round(aa))),
                ))
            else:
                rows.extend((0, 0, 0, 0))

    def chunk(kind: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(kind + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    idat = zlib.compress(bytes(rows), 9)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def write_ico(path: str, images: list[tuple[int, bytes]]) -> None:
    count = len(images)
    header = struct.pack("<HHH", 0, 1, count)
    offset = 6 + 16 * count
    entries = bytearray()
    blobs = bytearray()
    for size, png in images:
        dim = 0 if size >= 256 else size
        entries.extend(struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(png), offset))
        blobs.extend(png)
        offset += len(png)
    with open(path, "wb") as f:
        f.write(header + bytes(entries) + bytes(blobs))


def main() -> None:
    sizes = [16, 24, 32, 48, 64, 128, 256]
    rendered = [(s, render_png(s)) for s in sizes]
    write_ico(os.path.join(OUT_DIR, "rustlink.ico"), rendered)
    for s, data in rendered:
        if s in (16, 32, 256):
            with open(os.path.join(OUT_DIR, f"rustlink-{s}.png"), "wb") as f:
                f.write(data)
    print(f"Generated rustlink.ico ({len(sizes)} sizes) and PNGs in {OUT_DIR}")


if __name__ == "__main__":
    main()
