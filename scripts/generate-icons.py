#!/usr/bin/env python3
"""Generate deterministic multi-resolution Windows icons directly from icon.svg.

Renders each required size [16, 20, 24, 32, 40, 48, 64, 96, 128, 256] straight from the
SVG vector geometry (never scaling an intermediate raster), storing 16..=128 as 32bpp BGRA
DIBs and 256 as PNG inside crates/synk-windows/icons/icon.ico, plus icon.png (256x256).
"""

from __future__ import annotations

import math
import re
import struct
import zlib
import xml.etree.ElementTree as ET
from pathlib import Path

SIZES = (16, 20, 24, 32, 40, 48, 64, 96, 128, 256)
PNG_SIZE = 256
BMP_HEADER_LEN = 40


def parse_color(value: str) -> tuple[float, float, float]:
    value = value.strip()
    if not (value.startswith("#") and len(value) == 7):
        raise ValueError(f"unsupported SVG color {value!r}; expected #RRGGBB")
    return (
        int(value[1:3], 16) / 255.0,
        int(value[3:5], 16) / 255.0,
        int(value[5:7], 16) / 255.0,
    )


def parse_path_segments(d: str) -> list[tuple[float, float, float, float]]:
    tokens = re.findall(r"[A-Za-z]|[-+]?(?:\d*\.\d+|\d+)", d)
    segments: list[tuple[float, float, float, float]] = []
    cur: tuple[float, float] | None = None
    i = 0
    while i < len(tokens):
        cmd = tokens[i]
        i += 1
        if cmd not in ("M", "L"):
            raise ValueError(f"unsupported SVG path command {cmd!r}")
        if i + 1 >= len(tokens):
            raise ValueError(f"truncated SVG path coordinates after {cmd!r}")
        x, y = float(tokens[i]), float(tokens[i + 1])
        i += 2
        if cmd == "M":
            cur = (x, y)
        else:
            if cur is None:
                raise ValueError("SVG path 'L' before 'M'")
            segments.append((cur[0], cur[1], x, y))
            cur = (x, y)
    return segments


def dist_segment(px: float, py: float, x1: float, y1: float, x2: float, y2: float) -> float:
    vx, vy = x2 - x1, y2 - y1
    c2 = vx * vx + vy * vy
    if c2 <= 0.0:
        return math.hypot(px - x1, py - y1)
    t = max(0.0, min(1.0, ((px - x1) * vx + (py - y1) * vy) / c2))
    return math.hypot(px - (x1 + t * vx), py - (y1 + t * vy))


def dist_rounded_rect(
    px: float, py: float, x0: float, y0: float, w: float, h: float, r: float
) -> float:
    cx, cy = x0 + w * 0.5, y0 + h * 0.5
    hx, hy = w * 0.5 - r, h * 0.5 - r
    qx = abs(px - cx) - hx
    qy = abs(py - cy) - hy
    return math.hypot(max(qx, 0.0), max(qy, 0.0)) + min(max(qx, qy), 0.0) - r


def parse_svg(svg_path: Path) -> tuple[float, list[tuple]]:
    root = ET.parse(svg_path).getroot()
    vb = [float(v) for v in root.attrib["viewBox"].split()]
    if len(vb) != 4 or vb[0] != 0.0 or vb[1] != 0.0 or vb[2] != vb[3] or vb[2] <= 0.0:
        raise ValueError(f"unsupported viewBox {root.attrib.get('viewBox')!r}")
    vb_size = vb[2]

    layers: list[tuple] = []
    for el in root:
        tag = el.tag.split("}")[-1]
        if tag == "rect":
            if el.attrib.get("stroke", "none") != "none":
                raise ValueError("stroked <rect> is not supported")
            x = float(el.attrib.get("x", 0.0))
            y = float(el.attrib.get("y", 0.0))
            w = float(el.attrib["width"])
            h = float(el.attrib["height"])
            rx = float(el.attrib.get("rx", 0.0))
            ry = float(el.attrib.get("ry", rx))
            if rx != ry:
                raise ValueError("elliptical rect corners (rx != ry) are not supported")
            r, g, b = parse_color(el.attrib["fill"])
            op = float(el.attrib.get("fill-opacity", 1.0))
            layers.append(("rect", (x, y, w, h, rx), (r, g, b, op)))
        elif tag == "line":
            if el.attrib.get("stroke-linecap", "butt") != "round":
                raise ValueError("only round linecap is supported")
            x1, y1 = float(el.attrib["x1"]), float(el.attrib["y1"])
            x2, y2 = float(el.attrib["x2"]), float(el.attrib["y2"])
            sw = float(el.attrib["stroke-width"])
            r, g, b = parse_color(el.attrib["stroke"])
            op = float(el.attrib.get("stroke-opacity", 1.0))
            layers.append(("segs", [(x1, y1, x2, y2)], sw * 0.5, (r, g, b, op)))
        elif tag == "path":
            if el.attrib.get("fill", "none") != "none":
                raise ValueError("filled <path> is not supported")
            if el.attrib.get("stroke-linecap", "butt") != "round" or el.attrib.get(
                "stroke-linejoin", "miter"
            ) != "round":
                raise ValueError("only round linecap/linejoin <path> is supported")
            segs = parse_path_segments(el.attrib["d"])
            sw = float(el.attrib["stroke-width"])
            r, g, b = parse_color(el.attrib["stroke"])
            op = float(el.attrib.get("stroke-opacity", 1.0))
            layers.append(("segs", segs, sw * 0.5, (r, g, b, op)))
        else:
            raise ValueError(f"unsupported SVG element <{tag}>")

    return vb_size, layers


def render_rgba(vb_size: float, layers: list[tuple], size: int, sub: int = 16) -> bytes:
    scale = vb_size / size
    half_diag = 0.7071067811865476 * scale
    inv_sub = 1.0 / sub
    inv_samples = 1.0 / (sub * sub)
    offsets = [(i + 0.5) * inv_sub for i in range(sub)]

    out = bytearray(size * size * 4)
    idx = 0
    for py in range(size):
        cy = (py + 0.5) * scale
        for px in range(size):
            cx = (px + 0.5) * scale
            ar = ag = ab = aa = 0.0
            for layer in layers:
                if layer[0] == "rect":
                    _, (rx0, ry0, rw, rh, rad), (lr, lg, lb, lop) = layer
                    cd = dist_rounded_rect(cx, cy, rx0, ry0, rw, rh, rad)
                    if cd <= -half_diag:
                        cov = 1.0
                    elif cd >= half_diag:
                        cov = 0.0
                    else:
                        hits = 0
                        for oy in offsets:
                            sy = (py + oy) * scale
                            for ox in offsets:
                                sx = (px + ox) * scale
                                if dist_rounded_rect(sx, sy, rx0, ry0, rw, rh, rad) <= 0.0:
                                    hits += 1
                        cov = hits * inv_samples
                else:
                    _, segs, radius, (lr, lg, lb, lop) = layer
                    cd = min(dist_segment(cx, cy, *s) for s in segs) - radius
                    if cd <= -half_diag:
                        cov = 1.0
                    elif cd >= half_diag:
                        cov = 0.0
                    else:
                        hits = 0
                        for oy in offsets:
                            sy = (py + oy) * scale
                            for ox in offsets:
                                sx = (px + ox) * scale
                                if min(dist_segment(sx, sy, *s) for s in segs) <= radius:
                                    hits += 1
                        cov = hits * inv_samples

                if cov > 0.0:
                    sa = lop * cov
                    inv_sa = 1.0 - sa
                    ar = lr * sa + ar * inv_sa
                    ag = lg * sa + ag * inv_sa
                    ab = lb * sa + ab * inv_sa
                    aa = sa + aa * inv_sa

            if aa > 0.0:
                sr = min(255, max(0, round((ar / aa) * 255.0)))
                sg = min(255, max(0, round((ag / aa) * 255.0)))
                sb = min(255, max(0, round((ab / aa) * 255.0)))
                sa_u8 = min(255, max(0, round(aa * 255.0)))
            else:
                sr = sg = sb = sa_u8 = 0
            out[idx : idx + 4] = bytes((sr, sg, sb, sa_u8))
            idx += 4
    return bytes(out)


def encode_png(size: int, rgba: bytes) -> bytes:
    def chunk(tag: bytes, data: bytes) -> bytes:
        crc = zlib.crc32(tag + data) & 0xFFFFFFFF
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", crc)

    ihdr = struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0)
    raw = bytearray()
    stride = size * 4
    for y in range(size):
        raw.append(0)
        raw.extend(rgba[y * stride : (y + 1) * stride])
    idat = zlib.compress(bytes(raw), 9)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", ihdr) + chunk(b"IDAT", idat) + chunk(b"IEND", b"")


def encode_dib_32bpp(size: int, rgba: bytes) -> bytes:
    """Encode bottom-up 32bpp BGRA DIB with 1bpp AND mask for a Windows ICO entry."""
    header = struct.pack(
        "<IiiHHIIiiII",
        BMP_HEADER_LEN,
        size,
        size * 2,
        1,  # planes
        32,  # bpp
        0,  # BI_RGB
        0,  # biSizeImage = 0 for uncompressed BI_RGB
        0,
        0,
        0,
        0,
    )
    xor_rows = bytearray(size * size * 4)
    xor_idx = 0
    for y in range(size - 1, -1, -1):
        row_off = y * size * 4
        for x in range(size):
            r, g, b, a = rgba[row_off + x * 4 : row_off + x * 4 + 4]
            xor_rows[xor_idx : xor_idx + 4] = bytes((b, g, r, a))
            xor_idx += 4

    mask_row_data = (size + 7) // 8
    mask_row_stride = ((mask_row_data + 3) // 4) * 4
    and_rows = bytearray(mask_row_stride * size)
    for out_row, y in enumerate(range(size - 1, -1, -1)):
        row_off = y * size * 4
        dst_off = out_row * mask_row_stride
        for x in range(size):
            alpha = rgba[row_off + x * 4 + 3]
            if alpha == 0:
                and_rows[dst_off + (x // 8)] |= 1 << (7 - (x % 8))

    return header + bytes(xor_rows) + bytes(and_rows)


def encode_ico(entries: list[tuple[int, bytes]]) -> bytes:
    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = 6 + 16 * len(entries)
    directory = bytearray()
    payload = bytearray()
    for size, blob in entries:
        dim = 0 if size == 256 else size
        directory.extend(
            struct.pack(
                "<BBBBHHII",
                dim,
                dim,
                0,  # color count
                0,  # reserved
                1,  # planes
                32,  # bpp
                len(blob),
                offset,
            )
        )
        payload.extend(blob)
        offset += len(blob)
    return header + bytes(directory) + bytes(payload)


def main() -> None:
    repo_root = Path(__file__).resolve().parent.parent
    icons_dir = repo_root / "crates" / "synk-windows" / "icons"
    svg_path = icons_dir / "icon.svg"

    vb_size, layers = parse_svg(svg_path)
    ico_entries: list[tuple[int, bytes]] = []
    png_256: bytes | None = None

    for size in SIZES:
        rgba = render_rgba(vb_size, layers, size)
        if size == PNG_SIZE:
            blob = encode_png(size, rgba)
            png_256 = blob
        else:
            blob = encode_dib_32bpp(size, rgba)
        ico_entries.append((size, blob))

    assert png_256 is not None
    (icons_dir / "icon.ico").write_bytes(encode_ico(ico_entries))
    (icons_dir / "icon.png").write_bytes(png_256)
    print(f"Generated icon.ico ({len(SIZES)} sizes: {list(SIZES)}) and icon.png ({PNG_SIZE}x{PNG_SIZE})")


if __name__ == "__main__":
    main()
