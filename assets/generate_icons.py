#!/usr/bin/env python3
"""Music Player アイコン生成（SVG icon.svg と同じ意匠を PIL で描画）。

使い方: python3 generate_icons.py
出力: icon-{32,128,256,512,1024}.png / icon.ico /
      android-adaptive-foreground-{432,1024}.png /
      android-adaptive-background-{432,1024}.png
"""
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

HERE = Path(__file__).resolve().parent
SS = 4  # supersampling factor (base canvas is 1024)
STOPS = [(0.0, (250, 45, 72)), (0.45, (252, 92, 125)), (1.0, (162, 89, 255))]


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))


def gradient(size):
    """Diagonal (top-left -> bottom-right) 3-stop gradient."""
    small = 256
    img = Image.new("RGB", (small, small))
    px = img.load()
    for y in range(small):
        for x in range(small):
            t = (x + y) / (2 * (small - 1))
            for (t0, c0), (t1, c1) in zip(STOPS, STOPS[1:]):
                if t0 <= t <= t1:
                    px[x, y] = lerp(c0, c1, (t - t0) / (t1 - t0))
                    break
    return img.resize((size, size), Image.BICUBIC)


def vertical_alpha(size, top_alpha, bottom_alpha, start=0.0):
    """Alpha ramp image (for gloss / shade overlays)."""
    img = Image.new("L", (1, size))
    for y in range(size):
        t = max(0.0, (y / size - start) / (1 - start))
        img.putpixel((0, y), round(top_alpha + (bottom_alpha - top_alpha) * t))
    return img.resize((size, size))


def draw_motif(size, color, scale=1.0, dy=0):
    """Beamed eighth notes + play triangle on a transparent layer.

    Coordinates are in the 1024 design space, scaled about the centre.
    """
    layer = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    d = ImageDraw.Draw(layer)
    k = size / 1024 * scale
    ox = size / 2 - 512 * k + 28 * k
    oy = size / 2 - 512 * k + dy * size / 1024

    def pt(x, y):
        return (ox + x * k, oy + y * k)

    def poly(points):
        d.polygon([pt(x, y) for x, y in points], fill=color)

    def rect(x0, y0, x1, y1):
        d.rectangle([pt(x0, y0), pt(x1, y1)], fill=color)

    # beam + stems
    poly([(408, 302), (696, 250), (696, 342), (408, 394)])
    rect(408, 302, 454, 690)
    rect(650, 250, 696, 640)
    # play triangle between the stems
    poly([(512, 462), (512, 602), (632, 532)])
    # note heads (rotated ellipses)
    for cx, cy in ((362, 698), (604, 648)):
        head = Image.new("RGBA", (size, size), (0, 0, 0, 0))
        hd = ImageDraw.Draw(head)
        hd.ellipse([pt(cx - 98, cy - 70), pt(cx + 98, cy + 70)], fill=color)
        head = head.rotate(18, resample=Image.BICUBIC, center=pt(cx, cy))
        layer.alpha_composite(head)
    return layer


def render_icon(size=1024):
    big = size * SS
    img = gradient(big).convert("RGBA")

    # soft light top-left
    glow = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    gd = ImageDraw.Draw(glow)
    gd.ellipse([-320 * SS * size // 1024, -300 * SS * size // 1024,
                920 * SS * size // 1024, 540 * SS * size // 1024],
               fill=(255, 255, 255, 20))
    img.alpha_composite(glow.filter(ImageFilter.GaussianBlur(90 * SS * size // 1024)))

    # gloss + bottom shade
    gloss = Image.new("RGBA", (big, big), (255, 255, 255, 255))
    gloss.putalpha(vertical_alpha(big, 32, 0, start=0.0))
    # fade gloss out by 45% height
    fade = vertical_alpha(big, 255, 0)
    gloss.putalpha(Image.composite(gloss.getchannel("A"),
                                   Image.new("L", (big, big), 0),
                                   fade.point(lambda v: 255 if v > 140 else 0)
                                   .filter(ImageFilter.GaussianBlur(60 * SS))))
    img.alpha_composite(gloss)
    shade = Image.new("RGBA", (big, big), (42, 10, 58, 255))
    shade.putalpha(vertical_alpha(big, 0, 56, start=0.55))
    img.alpha_composite(shade)

    # motif shadow + motif
    shadow = draw_motif(big, (74, 14, 46, 71), dy=16)
    img.alpha_composite(shadow.filter(ImageFilter.GaussianBlur(6 * SS * size // 1024)))
    img.alpha_composite(draw_motif(big, (255, 255, 255, 255)))

    # squircle mask + hairline edge
    mask = Image.new("L", (big, big), 0)
    md = ImageDraw.Draw(mask)
    inset = 32 * big // 1024
    md.rounded_rectangle([inset, inset, big - inset, big - inset],
                         radius=216 * big // 1024, fill=255)
    img.putalpha(mask)
    edge = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    ed = ImageDraw.Draw(edge)
    ed.rounded_rectangle([inset, inset, big - inset, big - inset],
                         radius=216 * big // 1024,
                         outline=(0, 0, 0, 26), width=max(2, 2 * SS * size // 1024))
    img.alpha_composite(edge)

    return img.resize((size, size), Image.LANCZOS)


def render_adaptive_foreground(size):
    """Transparent foreground; motif kept inside the adaptive-icon safe zone."""
    big = size * SS
    img = Image.new("RGBA", (big, big), (0, 0, 0, 0))
    shadow = draw_motif(big, (74, 14, 46, 60), scale=0.60, dy=10)
    img.alpha_composite(shadow.filter(ImageFilter.GaussianBlur(4 * SS)))
    img.alpha_composite(draw_motif(big, (255, 255, 255, 255), scale=0.60))
    return img.resize((size, size), Image.LANCZOS)


def render_adaptive_background(size):
    return gradient(size).convert("RGBA")


def main():
    master = render_icon(1024)
    master.save(HERE / "icon-1024.png")
    for size in (32, 128, 256, 512):
        master.resize((size, size), Image.LANCZOS).save(HERE / f"icon-{size}.png")
    master.save(HERE / "icon.ico",
                sizes=[(16, 16), (24, 24), (32, 32), (48, 48), (64, 64),
                       (128, 128), (256, 256)])
    for size in (432, 1024):
        render_adaptive_foreground(size).save(
            HERE / f"android-adaptive-foreground-{size}.png")
        render_adaptive_background(size).save(
            HERE / f"android-adaptive-background-{size}.png")
    print("done:", ", ".join(sorted(p.name for p in HERE.glob("*.png"))), "+ icon.ico")


if __name__ == "__main__":
    main()
