"""Turn the sculptural Kanzler-style elephant source (elephant-source.jpg) into crisp multi-layer SVGs.

    python docs/brand/vectorize.py docs/brand/elephant-source.jpg docs/brand/elephant.svg docs/brand/elephant-mark.svg

elephant.svg       sculptural white + charcoal elephant holding an emerald (#10936B) page on ink (#0B0B0C)
elephant-mark.svg  bare dark-ink silhouette + emerald page, for light backgrounds without tile
"""
import sys

import cv2
import numpy as np

INK = "#0B0B0C"
WHITE = "#FFFFFF"
SHADOW_DARK = "#24262A"
SHADOW_LIGHT = "#525760"
EMERALD = "#10936B"


def layer_masks(path):
    img = cv2.imread(path, cv2.IMREAD_COLOR)
    if img is None:
        raise FileNotFoundError(path)
    img = cv2.resize(img, None, fx=2, fy=2, interpolation=cv2.INTER_CUBIC)
    b, g, r = [c.astype(np.int16) for c in cv2.split(img)]

    # 1. White body planes (high luminance, low chroma)
    white = ((r > 175) & (g > 175) & (b > 175)).astype(np.uint8) * 255
    # 2. Emerald section page (strong green dominance over red)
    emerald = ((g - r > 30) & (g > 85)).astype(np.uint8) * 255
    # 3. Sculptural charcoal shadow facets (mid-dark neutral gray, clearly above #0B0B0C ink)
    luma = (r + g + b) // 3
    chroma = np.maximum(np.maximum(r, g), b) - np.minimum(np.minimum(r, g), b)
    shadow = ((luma >= 28) & (luma <= 145) & (chroma <= 24) & (white == 0) & (emerald == 0)).astype(np.uint8) * 255

    # Clean tiny anti-alias specks along edges without blunting sharp architectural corners
    k3 = cv2.getStructuringElement(cv2.MORPH_ELLIPSE, (3, 3))
    white = cv2.morphologyEx(white, cv2.MORPH_OPEN, k3)
    emerald = cv2.morphologyEx(emerald, cv2.MORPH_OPEN, k3)
    shadow = cv2.morphologyEx(shadow, cv2.MORPH_OPEN, k3)
    shadow = cv2.morphologyEx(shadow, cv2.MORPH_CLOSE, k3)
    return white, shadow, emerald


def extract_contours(mask, min_area=120):
    cs, _ = cv2.findContours(mask, cv2.RETR_CCOMP, cv2.CHAIN_APPROX_NONE)
    return [c for c in cs if cv2.contourArea(c) >= min_area]


def poly_path(c, scale, off, eps=2.2):
    """Crisp polygonal approximation preserving sharp Kanzler-style architectural facets."""
    p = cv2.approxPolyDP(c, eps, True).reshape(-1, 2).astype(float)
    if len(p) < 3:
        return ""
    p = (p - off) * scale
    parts = [f"M{p[0][0]:.1f} {p[0][1]:.1f}"]
    parts.extend(f"L{pt[0]:.1f} {pt[1]:.1f}" for pt in p[1:])
    return "".join(parts) + "Z"


def build(src):
    white_m, shadow_m, emerald_m = layer_masks(src)
    cs_w = extract_contours(white_m, 140)
    cs_s = extract_contours(shadow_m, 180)
    cs_e = extract_contours(emerald_m, 140)
    all_pts = np.vstack(cs_w + cs_s + cs_e).reshape(-1, 2)
    return cs_w, cs_s, cs_e, all_pts.min(axis=0), all_pts.max(axis=0)


def svg_badge(cs_w, cs_s, cs_e, lo, hi):
    """Square obsidian tile (#0B0B0C, rounded corners) with ~14% breathing room for squircle/circle crops."""
    w, h = hi - lo
    target = 396.0
    scale = target / max(w, h)
    centre = (lo + hi) / 2.0
    off = centre - 256.0 / scale

    d_s = "".join(poly_path(c, scale, off, eps=2.4) for c in cs_s)
    d_w = "".join(poly_path(c, scale, off, eps=2.0) for c in cs_w)
    d_e = "".join(poly_path(c, scale, off, eps=2.0) for c in cs_e)

    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 512 512" role="img" aria-labelledby="t">
  <title id="t">wb icon: sculptural white elephant holding up one emerald section</title>
  <!-- NansiFinds brand (2026-12-14 Kanzler style): ink #0B0B0C, sculptural white + charcoal facets, emerald #10936B accent in motif, no outer ring.
       Built by docs/brand/vectorize.py from docs/brand/elephant-source.jpg. -->
  <rect width="512" height="512" rx="108" fill="{INK}"/>
  <path fill="{SHADOW_DARK}" fill-rule="evenodd" d="{d_s}"/>
  <path fill="{WHITE}" fill-rule="evenodd" d="{d_w}"/>
  <path fill="{EMERALD}" fill-rule="evenodd" d="{d_e}"/>
</svg>
"""


def svg_mark(cs_w, cs_s, cs_e, lo, hi):
    """Bare sculptural mark (ink body + charcoal depth + emerald page) for light surfaces."""
    w, h = hi - lo
    pad = 16.0
    scale = 480.0 / max(w, h)
    vw, vh = w * scale + 2 * pad, h * scale + 2 * pad
    off = lo - pad / scale

    d_s = "".join(poly_path(c, scale, off, eps=2.4) for c in cs_s)
    d_w = "".join(poly_path(c, scale, off, eps=2.0) for c in cs_w)
    d_e = "".join(poly_path(c, scale, off, eps=2.0) for c in cs_e)

    return f"""<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {vw:.0f} {vh:.0f}" role="img" aria-labelledby="t">
  <title id="t">wb elephant</title>
  <path fill="{SHADOW_LIGHT}" fill-rule="evenodd" d="{d_s}"/>
  <path fill="{INK}" fill-rule="evenodd" d="{d_w}"/>
  <path fill="{EMERALD}" fill-rule="evenodd" d="{d_e}"/>
</svg>
"""


if __name__ == "__main__":
    src, badge, mark = sys.argv[1:4]
    parts = build(src)
    open(badge, "w", encoding="utf-8", newline="\n").write(svg_badge(*parts))
    open(mark, "w", encoding="utf-8", newline="\n").write(svg_mark(*parts))
    print(f"white={len(parts[0])} shadow={len(parts[1])} emerald={len(parts[2])} contours")
