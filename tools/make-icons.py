#!/usr/bin/env python3
"""Regenerates every DejaVu brand asset from the geometry in this file.

The mark is "Rec D": a D whose counter holds a record dot, so the name's
initial is always recording. Pure stdlib: the SVG masters are written from the
same numbers the rasteriser fills, so the ICOs and the SVGs cannot drift apart.

Writes  <out>/app.ico, tray-light.ico, tray-dark.ico, logo.png,
        installer/logo-*.png,
        tray-recording-light.ico, tray-recording-dark.ico
        <out>/brand/*.svg

Usage: python tools/make-icons.py [--out DIR]   (DIR defaults to the repo's assets/)
"""

import argparse
import math
import os
import struct
import zlib

INK = (0x12, 0x10, 0x0E)
CREAM = (0xF2, 0xEC, 0xE2)
DIM = (0x8B, 0x83, 0x7A)
AMBER = (0xE0, 0x91, 0x3F)
RED = (0xE0, 0x56, 0x3F)
WHITE = (0xFF, 0xFF, 0xFF)


def hexc(c):
    return "#%02x%02x%02x" % c


def f(v):
    s = ("%.2f" % v).rstrip("0").rstrip(".")
    return "0" if s == "-0" else s


class Mark:
    """The Rec D. x0,y0 = top-left of the D, h = its height. The bowl is a half
    disc on the stem; the counter is D-shaped too (flat left side, so the D, not
    a ring, owns the silhouette) and the dot sits on the bowl's centre.
    stem / bowl / bar = stroke widths of the stem, the bowl's widest point and
    the horizontals; r = dot radius. Integer values put every straight edge and
    the dot centre on the pixel grid."""

    def __init__(self, x0, y0, h, stem, bowl, bar, r):
        self.x0, self.y0, self.h, self.r = x0, y0, h, r
        self.stem, self.bowl, self.bar = stem, bowl, bar
        self.R = h / 2
        self.cy = y0 + self.R
        self.y1 = y0 + h
        self.rx = self.R - bowl
        self.ry = self.R - bar
        self.xi = x0 + stem
        self.cx = self.xi + self.rx

    def with_dot(self, r):
        return Mark(self.x0, self.y0, self.h, self.stem, self.bowl, self.bar, r)

    def scaled(self, k, about=128):
        a = about
        return Mark(a + (self.x0 - a) * k, a + (self.y0 - a) * k, self.h * k,
                    self.stem * k, self.bowl * k, self.bar * k, self.r * k)

    def paint(self, x, y):
        """2 = dot, 1 = D, 0 = empty."""
        dx, dy = x - self.cx, y - self.cy
        if dx * dx + dy * dy <= self.r * self.r:
            return 2
        if x >= self.cx:
            outer = dx * dx + dy * dy <= self.R * self.R
            inner = (dx / self.rx) ** 2 + (dy / self.ry) ** 2 <= 1
        else:
            outer = x >= self.x0 and self.y0 <= y <= self.y1
            inner = x >= self.xi and abs(dy) <= self.ry
        return 1 if outer and not inner else 0

    def d_path(self, p):
        p.M(self.x0, self.y0); p.L(self.cx, self.y0)
        p.A(self.R, self.R, 0, 1, self.cx, self.y1); p.L(self.x0, self.y1); p.Z()
        p.M(self.xi, self.cy - self.ry); p.L(self.cx, self.cy - self.ry)
        p.A(self.rx, self.ry, 0, 1, self.cx, self.cy + self.ry); p.L(self.xi, self.cy + self.ry); p.Z()

    def dot_path(self, p):
        circle(p, self.cx, self.cy, self.r)

    def svg(self, p_factory, d_col, dot_col):
        d, o = p_factory(), p_factory()
        if d_col == dot_col:  # one colour: dot is an island inside the counter
            self.d_path(d); self.dot_path(d)
            return f'<path fill="{hexc(d_col)}" fill-rule="evenodd" d="{d}"/>'
        self.d_path(d); self.dot_path(o)
        return (f'<path fill="{hexc(d_col)}" fill-rule="evenodd" d="{d}"/>'
                f'<path fill="{hexc(dot_col)}" d="{o}"/>')


# Masters on a 256 canvas. The dot centre is the canvas centre.
MASTER = Mark(33, 32, 192, 31, 32, 30, 31)
REVERSED = Mark(33, 32, 192, 30, 31, 29, 30)  # light-on-dark reads heavier: thinned
TILE_K = 0.8

# Hand-tuned pixel cuts (canvas px). Stroke, gap and dot are whole pixels; the
# small sizes give the dot more share than a downscale would so it stays a dot.
TRAY = {
    16: Mark(1, 1, 14, 2, 2, 2, 3),    # 2 stroke, 2 gap, 6 dot
    20: Mark(1, 1, 18, 3, 3, 3, 3),    # 3, 3, 6
    24: Mark(1, 1, 22, 3, 3, 3, 4),    # 3, 4, 8
    28: Mark(1, 1, 26, 4, 4, 4, 5),    # 4, 4, 10  (175% scaling)
    32: Mark(2, 2, 28, 4, 4, 4, 5),    # 4, 5, 10
    40: Mark(3, 3, 34, 5, 5, 5, 6),    # 5, 6, 12
    48: Mark(3, 3, 42, 7, 7, 7, 7),    # 7, 7, 14
}
TILE = {
    16: Mark(2, 2, 12, 2, 2, 2, 2),    # 2, 2, 4
    20: Mark(3, 3, 14, 2, 2, 2, 3),    # 2, 2, 6
    24: Mark(3, 3, 18, 3, 3, 3, 3),    # 3, 3, 6
    32: Mark(6, 6, 20, 3, 3, 3, 4),    # 3, 3, 8
    40: Mark(8, 8, 24, 4, 4, 4, 5),    # 4, 3, 10
    48: Mark(10, 10, 28, 5, 5, 5, 5),  # 5, 4, 10
    64: Mark(13, 13, 38, 7, 7, 7, 6),  # 7, 6, 12
    256: REVERSED.scaled(TILE_K),
}
APP_SIZES = (16, 20, 24, 32, 40, 48, 64, 256)
TRAY_SIZES = (16, 20, 24, 28, 32, 40, 48)
# The installer's welcome logo: 88 px at 100 % and its DPI steps (125-250 %); the setup
# picks the smallest that covers its scaled size. Scaled from the 256 tile, not hand-cut.
INSTALLER_LOGO_SIZES = (88, 110, 132, 154, 176, 220)


def recording(m, size):
    """Recording state: hue alone is too weak (red is darker than amber), so the
    lit dot is also bigger: +1 px at the pixel cuts, r24 -> r30 on the 256 tile."""
    return m.with_dot(m.r * 1.25 if size >= 256 else m.r + 1)


def tile_radius(size):
    return round(size * 56 / 256 * 2) / 2


# ---------------------------------------------------------------- SVG pen

class Pen:
    """Absolute path commands through a translate + uniform scale."""

    def __init__(self, ox=0.0, oy=0.0, k=1.0):
        self.ox, self.oy, self.k, self.d = ox, oy, k, []

    def _p(self, x, y):
        return f"{f(self.ox + x * self.k)} {f(self.oy + y * self.k)}"

    def M(self, x, y): self.d.append("M" + self._p(x, y))
    def L(self, x, y): self.d.append("L" + self._p(x, y))
    def Z(self): self.d.append("Z")

    def A(self, rx, ry, large, sweep, x, y):
        self.d.append(f"A{f(rx * self.k)} {f(ry * self.k)} 0 {large} {sweep} {self._p(x, y)}")

    def __str__(self):
        return "".join(self.d)


def circle(p, cx, cy, r):
    p.M(cx, cy - r); p.A(r, r, 1, 1, cx, cy + r); p.A(r, r, 1, 1, cx, cy - r); p.Z()


def on_ellipse(cx, cy, rx, ry, deg):
    t = math.radians(deg)
    return cx + rx * math.cos(t), cy + ry * math.sin(t)


# ---------------------------------------------------------------- wordmark
# Units: cap height 100, baseline y=100, x-height y=26 (rounds overshoot 1.5).
# Cap stems 14, lowercase stems 13, horizontals 11-11.5 (semibold).

def g_D(p, x):
    # Flat 30 on a bowl radius 50 (width 0.8), to echo the symbol's broad D.
    p.M(x, 0); p.L(x + 30, 0); p.A(50, 50, 0, 1, x + 30, 100); p.L(x, 100); p.Z()
    p.M(x + 14, 11.5); p.L(x + 30, 11.5); p.A(36, 38.5, 0, 1, x + 30, 88.5); p.L(x + 14, 88.5); p.Z()


def g_e(p, x):
    cx, cy, orx, ory, irx, iry = x + 35, 63, 35, 38.5, 22, 27
    bar_top, bar_bot, term = 57, 67, 30  # 30 deg radial cut, as the a's
    th = math.asin((bar_bot - cy) / ory)
    o1 = (cx + orx * math.cos(th), bar_bot)
    ot = on_ellipse(cx, cy, orx, ory, term)
    it = on_ellipse(cx, cy, irx, iry, term)
    il = (cx - irx * math.cos(math.asin((bar_bot - cy) / iry)), bar_bot)
    p.M(*o1); p.A(orx, ory, 1, 0, *ot); p.L(*it); p.A(irx, iry, 0, 1, *il); p.Z()
    hx = irx * math.cos(math.asin((cy - bar_top) / iry))
    p.M(cx - hx, bar_top); p.A(irx, iry, 0, 1, cx + hx, bar_top); p.Z()


def g_j(p, x):
    p.M(x, 26); p.L(x + 13, 26); p.L(x + 13, 106); p.A(21, 21, 0, 1, x - 8, 127)
    p.L(x - 15, 127); p.L(x - 15, 115.5); p.L(x - 8, 115.5); p.A(8, 9.5, 0, 0, x, 106); p.Z()
    circle(p, x + 6.5, 8.5, 8)


def g_a(p, x):
    sl, sr = x + 45, x + 58
    acx, acy, aorx, aory, airx, airy = x + 31, 52, 27, 27.5, 14, 16
    to = on_ellipse(acx, acy, aorx, aory, 210)  # 30 deg radial cut, as the e's
    ti = on_ellipse(acx, acy, airx, airy, 210)
    bcx, bcy, brx, bry = x + 25, 79, 25, 22.5
    dy = bry * math.sqrt(1 - ((sl - bcx) / brx) ** 2)
    p.M(*to); p.A(aorx, aory, 0, 1, sr, acy); p.L(sr, 100); p.L(sl, 100); p.L(sl, bcy + dy)
    p.A(brx, bry, 1, 1, sl, bcy - dy); p.L(sl, acy); p.A(airx, airy, 0, 0, *ti); p.Z()
    hcx, hcy, hrx, hry = x + 30.5, 79.5, 17.5, 12
    hdy = hry * math.sqrt(1 - ((sl - hcx) / hrx) ** 2)
    p.M(sl, hcy - hdy); p.A(hrx, hry, 1, 0, sl, hcy + hdy); p.Z()


def g_V(p, x):
    # Arms 14 at the top taper to ~12 at an 11-unit apex; crotch lowered to 80
    # so the bottom doesn't clot into a black wedge.
    w, tw, flat, crotch = 70, 14 / math.cos(math.radians(15)), 11, 80
    p.M(x, 0); p.L(x + tw, 0); p.L(x + w / 2, crotch); p.L(x + w - tw, 0); p.L(x + w, 0)
    p.L(x + (w + flat) / 2, 100); p.L(x + (w - flat) / 2, 100); p.Z()


def g_u(p, x):
    yj = 72 + 29.5 * math.sqrt(1 - (15 / 28) ** 2)
    p.M(x, 26); p.L(x + 13, 26); p.L(x + 13, 72); p.A(15, 18, 0, 0, x + 43, 72)
    p.L(x + 43, 26); p.L(x + 56, 26); p.L(x + 56, 100); p.L(x + 43, 100); p.L(x + 43, yj)
    p.A(28, 29.5, 0, 1, x, 72); p.Z()


# Left edge of each glyph, spaced by eye (rounds tighter, aV and Vu kerned in).
WORD = ((g_D, 0), (g_e, 88), (g_j, 163), (g_a, 184), (g_V, 241), (g_u, 315))
WORD_W, WORD_TOP, WORD_BOT = 371, 0, 127


def wordmark(p):
    for g, x in WORD:
        g(p, x)


# ---------------------------------------------------------------- SVG files

def svg_doc(title, w, h, body, vb=None):
    vb = vb or f"0 0 {f(w)} {f(h)}"
    return (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="{vb}" width="{f(w)}" height="{f(h)}" '
            f'role="img" aria-labelledby="t"><title id="t">{title}</title>{body}</svg>\n')


def tile_svg(size, mark, d_col, dot_col, title):
    body = (f'<rect width="{size}" height="{size}" rx="{f(tile_radius(size))}" fill="{hexc(INK)}"/>'
            + mark.svg(Pen, d_col, dot_col))
    return svg_doc(title, size, size, body)


SYM_H = 132  # lockup: symbol height for a cap height of 100
_K = SYM_H / 192
# The lockup's own symbol cut: strokes ~17 (vs the wordmark's 14) so the symbol
# doesn't read Black next to a semibold word. Dot r30 = one 41-unit diameter.
LOCK = Mark(33, 32, 192, 17 / _K, 17.5 / _K, 16.5 / _K, 30)
LOCK_DARK = Mark(33, 32, 192, 16.3 / _K, 16.8 / _K, 15.8 / _K, 30)
PAD = round(2 * LOCK.r * _K)  # clear space: one dot diameter, baked into the files


def lockup_svg(d_col, dot_col, text_col, mark, title):
    k = SYM_H / mark.h
    top = 50 - SYM_H / 2
    sym = mark.svg(lambda: Pen(-mark.x0 * k, top - mark.y0 * k, k), d_col, dot_col)
    sym_w = (LOCK.cx + LOCK.R - LOCK.x0) * k
    gap = 2 * LOCK.r * k  # one dot diameter; same layout for both versions
    wp = Pen(sym_w + gap, 0)
    wordmark(wp)
    y0, y1 = math.floor(top - PAD), math.ceil(WORD_BOT + PAD)
    w = math.ceil(sym_w + gap + WORD_W + 2 * PAD)
    body = sym + f'<path fill="{hexc(text_col)}" fill-rule="evenodd" d="{wp}"/>'
    return svg_doc(title, w, y1 - y0, body, f"{-PAD} {y0} {w} {y1 - y0}")


def brand_svgs():
    s = {}
    s["dejavu-symbol-mono.svg"] = svg_doc("DejaVu symbol, one colour", 256, 256, MASTER.svg(Pen, INK, INK))
    s["dejavu-symbol-color.svg"] = svg_doc("DejaVu symbol, for light backgrounds", 256, 256, MASTER.svg(Pen, INK, AMBER))
    s["dejavu-symbol-reversed.svg"] = svg_doc("DejaVu symbol, for dark backgrounds", 256, 256, REVERSED.svg(Pen, CREAM, AMBER))
    s["dejavu-symbol-white.svg"] = svg_doc("DejaVu symbol, one colour reversed", 256, 256, REVERSED.svg(Pen, WHITE, WHITE))
    s["dejavu-tile.svg"] = tile_svg(256, TILE[256], CREAM, AMBER, "DejaVu app tile")
    s["dejavu-indicator-recording.svg"] = tile_svg(256, recording(TILE[256], 256), CREAM, RED, "DejaVu recording")
    s["dejavu-indicator-paused.svg"] = tile_svg(256, TILE[256], CREAM, DIM, "DejaVu paused")
    for n in APP_SIZES[:-1]:
        s[f"dejavu-tile-{n}.svg"] = tile_svg(n, TILE[n], CREAM, AMBER, f"DejaVu app tile, {n} px cut")
        s[f"dejavu-indicator-recording-{n}.svg"] = tile_svg(
            n, recording(TILE[n], n), CREAM, RED, f"DejaVu recording, {n} px cut")
        s[f"dejavu-indicator-paused-{n}.svg"] = tile_svg(n, TILE[n], CREAM, DIM, f"DejaVu paused, {n} px cut")
    for n in TRAY_SIZES:
        s[f"dejavu-tray-{n}.svg"] = svg_doc(f"DejaVu tray glyph, {n} px cut", n, n, TRAY[n].svg(Pen, INK, INK))
        s[f"dejavu-tray-recording-{n}.svg"] = svg_doc(
            f"DejaVu tray glyph, recording, {n} px cut", n, n, recording(TRAY[n], n).svg(Pen, INK, RED))
    wp = Pen()
    wordmark(wp)
    s["dejavu-wordmark.svg"] = svg_doc(
        "DejaVu wordmark", WORD_W + 2 * PAD, WORD_BOT - WORD_TOP + 2 * PAD,
        f'<path fill="{hexc(INK)}" fill-rule="evenodd" d="{wp}"/>',
        f"{-PAD} {WORD_TOP - PAD} {WORD_W + 2 * PAD} {WORD_BOT - WORD_TOP + 2 * PAD}")
    s["dejavu-lockup-on-light.svg"] = lockup_svg(INK, AMBER, INK, LOCK, "DejaVu lockup, for light backgrounds")
    s["dejavu-lockup-on-dark.svg"] = lockup_svg(CREAM, AMBER, CREAM, LOCK_DARK, "DejaVu lockup, for dark backgrounds")
    return s


# ---------------------------------------------------------------- raster

def raster(size, mark, d_col, dot_col, tile=False):
    """RGBA bytes, supersampled. Pixel cuts are drawn at their own size."""
    ss = 4 if size > 64 else 8
    rad = tile_radius(size)
    n = ss * ss
    out = bytearray()
    for py in range(size):
        out.append(0)  # PNG filter byte
        for px in range(size):
            r = g = b = cov = 0
            for sy in range(ss):
                y = py + (sy + 0.5) / ss
                for sx in range(ss):
                    x = px + (sx + 0.5) / ss
                    hit = mark.paint(x, y)
                    if hit == 2:
                        c = dot_col
                    elif hit == 1:
                        c = d_col
                    elif tile:
                        qx = min(max(x, rad), size - rad)
                        qy = min(max(y, rad), size - rad)
                        c = INK if (x - qx) ** 2 + (y - qy) ** 2 <= rad * rad else None
                    else:
                        c = None
                    if c:
                        r += c[0]; g += c[1]; b += c[2]; cov += 1
            if cov:
                out += bytes((round(r / cov), round(g / cov), round(b / cov), round(255 * cov / n)))
            else:
                out += b"\0\0\0\0"
    return bytes(out)


def png(size, rows):
    def chunk(tag, data):
        return struct.pack(">I", len(data)) + tag + data + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    return (b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", size, size, 8, 6, 0, 0, 0))
            + chunk(b"IDAT", zlib.compress(rows, 9)) + chunk(b"IEND", b""))


def ico(frames):
    """frames: [(size, png_bytes)] -> ICO with PNG-encoded entries."""
    head = struct.pack("<HHH", 0, 1, len(frames))
    offset = 6 + 16 * len(frames)
    dirs, data = b"", b""
    for size, blob in frames:
        dim = 0 if size >= 256 else size
        dirs += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(blob), offset + len(data))
        data += blob
    return head + dirs + data


def main():
    here = os.path.dirname(os.path.abspath(__file__))
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", default=os.path.join(here, "..", "assets"))
    out = os.path.normpath(ap.parse_args().out)
    brand = os.path.join(out, "brand")
    os.makedirs(brand, exist_ok=True)

    for name, text in brand_svgs().items():
        with open(os.path.join(brand, name), "w", encoding="utf-8", newline="\n") as fh:
            fh.write(text)

    app = [(n, png(n, raster(n, TILE[n], CREAM, AMBER, tile=True))) for n in APP_SIZES]
    with open(os.path.join(out, "app.ico"), "wb") as fh:
        fh.write(ico(app))
    with open(os.path.join(out, "logo.png"), "wb") as fh:
        fh.write(app[-1][1])
    installer = os.path.join(out, "installer")
    os.makedirs(installer, exist_ok=True)
    for n in INSTALLER_LOGO_SIZES:
        mark = TILE[256].scaled(n / 256, about=0)
        with open(os.path.join(installer, f"logo-{n}.png"), "wb") as fh:
            fh.write(png(n, raster(n, mark, CREAM, AMBER, tile=True)))
    # tray-light = light-coloured glyph for dark taskbars; tray-dark the reverse.
    # The recording pair keeps the glyph colour and lights a bigger red dot.
    for name, col, rec in (("tray-light.ico", WHITE, False), ("tray-dark.ico", INK, False),
                           ("tray-recording-light.ico", WHITE, True), ("tray-recording-dark.ico", INK, True)):
        frames = [(n, png(n, raster(n, recording(TRAY[n], n) if rec else TRAY[n], col, RED if rec else col)))
                  for n in TRAY_SIZES]
        with open(os.path.join(out, name), "wb") as fh:
            fh.write(ico(frames))
    print("wrote", out)


if __name__ == "__main__":
    # Self-check: every pixel cut lands its edges and dot centre on whole pixels.
    for m in list(TRAY.values()) + [TILE[n] for n in APP_SIZES[:-1]]:
        assert all(float(v).is_integer() for v in (m.x0, m.y0, m.xi, m.cx, m.cy, m.rx, m.ry)), vars(m)
    main()
