#!/usr/bin/env python3
"""Draw BetterSync's app icons into apps/desktop/icons/.

    scripts/make_icons.py

Needs Pillow (`pip install pillow`), and on macOS `iconutil` for the .icns.

- macOS (icon.icns): Apple's macOS 11+ grid. A 1024 canvas, the body a
  rounded square (superellipse) of 824 with a soft shadow in the margin,
  as macOS icons have.
- Windows and Linux (icon.ico, the PNGs): the same body, filling more of
  the square and without the shadow; their icons have no margin.
- assets/icon.png: the macOS icon at 1024, for docs.

The cloud is the one the tray draws (apps/desktop/src/tray_image.rs): keep
the shapes below in step with it.
"""

import math
import os
import shutil
import subprocess
import sys
import tempfile

from PIL import Image, ImageChops, ImageDraw, ImageFilter

ROOT = os.path.normpath(os.path.join(os.path.dirname(os.path.abspath(__file__)), ".."))
OUT = os.path.join(ROOT, "apps", "desktop", "icons")

# The cloud in a 1000-unit space, as in tray_image.rs: three bumps on a
# capsule with a flat bottom, symmetric.
CIRCLES = [(320, 545, 150), (500, 450, 210), (680, 545, 150)]
CAPSULE = ((260, 620), (740, 620), 150)
CLOUD_MIN = (110, 240)
CLOUD_MAX = (890, 770)

# Colours: the brand blue, lighter at the top.
TOP = (56, 152, 255)
BOTTOM = (29, 78, 216)
ARROWS = (37, 99, 235)

SS = 4  # supersampling


def superellipse(size, box, n=5.0, steps=720):
    """Points of a superellipse (Apple's rounded square, near enough)."""
    x0, y0, x1, y1 = box
    cx, cy = (x0 + x1) / 2, (y0 + y1) / 2
    a, b = (x1 - x0) / 2, (y1 - y0) / 2
    pts = []
    for i in range(steps):
        t = 2 * math.pi * i / steps
        c, s = math.cos(t), math.sin(t)
        x = cx + a * math.copysign(abs(c) ** (2 / n), c)
        y = cy + b * math.copysign(abs(s) ** (2 / n), s)
        pts.append((x, y))
    return pts


def vertical_gradient(size, top, bottom):
    w, h = size
    col = Image.new("RGB", (1, h))
    for y in range(h):
        t = y / max(h - 1, 1)
        col.putpixel((0, y), tuple(round(top[i] + (bottom[i] - top[i]) * t) for i in range(3)))
    return col.resize((w, h))


def cloud_mask(size, centre, width):
    """The cloud, `width` pixels wide, its bounding box centred on `centre`."""
    s = width / (CLOUD_MAX[0] - CLOUD_MIN[0])
    cx, cy = centre
    ox = cx - (CLOUD_MIN[0] + CLOUD_MAX[0]) / 2 * s
    oy = cy - (CLOUD_MIN[1] + CLOUD_MAX[1]) / 2 * s
    m = Image.new("L", size, 0)
    d = ImageDraw.Draw(m)
    for x, y, r in CIRCLES:
        d.ellipse([ox + (x - r) * s, oy + (y - r) * s, ox + (x + r) * s, oy + (y + r) * s], fill=255)
    (ax, ay), (bx, _), r = CAPSULE
    d.rounded_rectangle(
        [ox + (ax - r) * s, oy + (ay - r) * s, ox + (bx + r) * s, oy + (ay + r) * s],
        radius=r * s,
        fill=255,
    )
    return m, (ox, oy, s)


def arrows(size, place, colour):
    """Two arrows chasing each other round a circle on the cloud: syncing."""
    ox, oy, s = place
    img = Image.new("RGBA", size, (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    cx, cy, r, w = ox + 500 * s, oy + 600 * s, 108 * s, 34 * s
    for start in (200, 20):
        end = start + 125
        d.arc([cx - r, cy - r, cx + r, cy + r], start, end, fill=colour, width=round(w))
        # Round the tail.
        t = math.radians(start)
        tx, ty = cx + (r - w / 2) * math.cos(t), cy + (r - w / 2) * math.sin(t)
        d.ellipse([tx - w / 2, ty - w / 2, tx + w / 2, ty + w / 2], fill=colour)
        # The head: a triangle at the end, pointing along the circle.
        e = math.radians(end)
        mid = r - w / 2
        ex, ey = cx + mid * math.cos(e), cy + mid * math.sin(e)
        tangent = (-math.sin(e), math.cos(e))
        normal = (math.cos(e), math.sin(e))
        head, half = 1.5 * w, 1.15 * w
        tip = (ex + tangent[0] * head, ey + tangent[1] * head)
        p1 = (ex + normal[0] * half, ey + normal[1] * half)
        p2 = (ex - normal[0] * half, ey - normal[1] * half)
        d.polygon([tip, p1, p2], fill=colour)
    return img


def icon(px, mac):
    """The icon at `px` × `px`: with Apple's margin and shadow for macOS."""
    n = px * SS
    size = (n, n)
    out = Image.new("RGBA", size, (0, 0, 0, 0))
    inset = n * (100 / 1024 if mac else 40 / 1024)
    box = (inset, inset, n - inset, n - inset)
    body = Image.new("L", size, 0)
    ImageDraw.Draw(body).polygon(superellipse(size, box), fill=255)

    if mac:
        shadow = Image.new("RGBA", size, (0, 0, 0, 0))
        shadow.putalpha(body.point(lambda v: v * 0.35))
        shadow = shadow.transform(size, Image.AFFINE, (1, 0, 0, 0, 1, -n * 10 / 1024))
        shadow = shadow.filter(ImageFilter.GaussianBlur(n * 14 / 1024))
        out = Image.alpha_composite(out, shadow)

    bg = vertical_gradient(size, TOP, BOTTOM).convert("RGBA")
    # A soft light from the top.
    light = vertical_gradient(size, (255, 255, 255), (255, 255, 255)).convert("RGBA")
    light.putalpha(vertical_gradient(size, (46,) * 3, (0,) * 3).convert("L"))
    bg = Image.alpha_composite(bg, light)
    bg.putalpha(body)
    out = Image.alpha_composite(out, bg)

    side = box[2] - box[0]
    centre = (n / 2, n / 2 + side * 0.02)
    mask, place = cloud_mask(size, centre, side * 0.70)
    # The cloud's shadow on the body.
    drop = Image.new("RGBA", size, (10, 30, 110, 0))
    drop.putalpha(mask.point(lambda v: v * 0.30))
    drop = drop.transform(size, Image.AFFINE, (1, 0, 0, 0, 1, -side * 0.025))
    drop = drop.filter(ImageFilter.GaussianBlur(side * 0.025))
    drop.putalpha(ImageChops.multiply(drop.getchannel("A"), body))
    out = Image.alpha_composite(out, drop)
    cloud = vertical_gradient(size, (255, 255, 255), (226, 236, 255)).convert("RGBA")
    cloud.putalpha(mask)
    out = Image.alpha_composite(out, cloud)
    # Below 64 px the arrows are a smudge: the plain cloud reads better.
    if px >= 64:
        out = Image.alpha_composite(out, arrows(size, place, ARROWS + (255,)))
    return out.resize((px, px), Image.LANCZOS)


def main():
    os.makedirs(OUT, exist_ok=True)
    big = icon(1024, mac=True)
    big.save(os.path.join(ROOT, "assets", "icon.png"))

    # Windows and Linux.
    for px, name in [(32, "32x32.png"), (64, "64x64.png"), (128, "128x128.png"), (256, "128x128@2x.png"), (512, "icon.png")]:
        icon(px, mac=False).save(os.path.join(OUT, name))
    ico = [icon(px, mac=False) for px in (16, 24, 32, 48, 64, 128, 256)]
    ico[-1].save(os.path.join(OUT, "icon.ico"), sizes=[(i.width, i.height) for i in ico], append_images=ico[:-1])

    # macOS.
    if shutil.which("iconutil") is None:
        sys.exit("iconutil not found (macOS only): icon.icns not written")
    with tempfile.TemporaryDirectory() as tmp:
        iconset = os.path.join(tmp, "icon.iconset")
        os.mkdir(iconset)
        for pt in (16, 32, 128, 256, 512):
            icon(pt, mac=True).save(os.path.join(iconset, f"icon_{pt}x{pt}.png"))
            (big if pt == 512 else icon(pt * 2, mac=True)).save(os.path.join(iconset, f"icon_{pt}x{pt}@2x.png"))
        subprocess.run(["iconutil", "-c", "icns", iconset, "-o", os.path.join(OUT, "icon.icns")], check=True)
    print(f"wrote {OUT} and assets/icon.png")


if __name__ == "__main__":
    main()
