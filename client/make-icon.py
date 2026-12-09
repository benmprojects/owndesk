"""Draws the OwnDesk app icon: a blue tile, a white monitor, and an app window
coming out of its lower-right corner (one app, streamed on its own).

    python make-icon.py icon-source.png      # the 1024 px icon
    npx tauri icon icon-source.png           # every Windows/Android size
    python make-icon.py --android            # then: adaptive-icon foreground + colour

Android's adaptive icon draws its own mask over a background colour, so it
gets the white picture alone (no tile), kept inside the 66 dp safe circle.
"""
import os
import sys
from PIL import Image, ImageDraw, ImageChops

S = 4  # supersampling
TOP, BOTTOM = (52, 132, 240), (22, 86, 196)
BACKGROUND = '#2566D6'  # Android's background: the tile's middle colour
LIGHT = (205, 225, 252, 255)
WHITE = (255, 255, 255, 255)


def box(*v):
    return [x * S for x in v]


def glyph():
    """The monitor and the window on a transparent 1024 px canvas."""
    n = 1024 * S
    mon = Image.new('RGBA', (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(mon)
    d.rounded_rectangle(box(120, 222, 700, 622), radius=64 * S, outline=WHITE, width=58 * S)
    d.rounded_rectangle(box(380, 594, 440, 704), radius=10 * S, fill=WHITE)
    d.rounded_rectangle(box(316, 680, 504, 738), radius=29 * S, fill=WHITE)

    x0, y0, x1, y1, gap = 560, 442, 914, 772, 34
    cut = Image.new('L', (n, n), 255)
    ImageDraw.Draw(cut).rounded_rectangle(box(x0 - gap, y0 - gap, x1 + gap, y1 + gap), radius=(52 + gap) * S, fill=0)
    mon.putalpha(ImageChops.multiply(mon.getchannel('A'), cut))

    d = ImageDraw.Draw(mon)
    d.rounded_rectangle(box(x0, y0, x1, y1), radius=52 * S, fill=WHITE)
    d.rounded_rectangle(box(x0, y0, x1, y0 + 96), radius=52 * S, fill=LIGHT)
    d.rectangle(box(x0, y0 + 48, x1, y0 + 96), fill=LIGHT)
    for cx in (52, 94, 136):
        d.ellipse(box(x0 + cx - 13, y0 + 35, x0 + cx + 13, y0 + 61), fill=TOP + (255,))
    d.rounded_rectangle(box(x0 + 44, y0 + 148, x0 + 310, y0 + 182), radius=17 * S, fill=LIGHT)
    d.rounded_rectangle(box(x0 + 44, y0 + 220, x0 + 238, y0 + 254), radius=17 * S, fill=LIGHT)
    return mon


def icon():
    n = 1024 * S
    grad = Image.new('RGBA', (1, n))
    for y in range(n):
        t = y / (n - 1)
        grad.putpixel((0, y), tuple(round(a + (b - a) * t) for a, b in zip(TOP, BOTTOM)) + (255,))
    grad = grad.resize((n, n))
    tile = Image.new('L', (n, n), 0)
    ImageDraw.Draw(tile).rounded_rectangle(box(0, 0, 1024, 1024), radius=230 * S, fill=255)
    img = Image.new('RGBA', (n, n), (0, 0, 0, 0))
    img.paste(grad, (0, 0), tile)
    img.alpha_composite(glyph())
    return img.resize((1024, 1024), Image.LANCZOS)


def android(res):
    g = glyph()
    g = g.crop(g.getbbox())
    for folder, size in [('mdpi', 108), ('hdpi', 162), ('xhdpi', 216), ('xxhdpi', 324), ('xxxhdpi', 432)]:
        w = round(size * 0.50)  # keeps the whole picture inside the safe circle
        h = round(w * g.height / g.width)
        out = Image.new('RGBA', (size, size), (0, 0, 0, 0))
        out.alpha_composite(g.resize((w, h), Image.LANCZOS), ((size - w) // 2, (size - h) // 2))
        out.save(os.path.join(res, f'mipmap-{folder}', 'ic_launcher_foreground.png'))
    with open(os.path.join(res, 'values', 'ic_launcher_background.xml'), 'w', newline='\n') as f:
        f.write('<?xml version="1.0" encoding="utf-8"?>\n<resources>\n'
                f'  <color name="ic_launcher_background">{BACKGROUND}</color>\n</resources>\n')


if __name__ == '__main__':
    here = os.path.dirname(os.path.abspath(__file__))
    if sys.argv[1:] == ['--android']:
        for res in (os.path.join(here, 'src-tauri', 'icons', 'android'),
                    os.path.join(here, 'src-tauri', 'gen', 'android', 'app', 'src', 'main', 'res')):
            if os.path.isdir(res):
                android(res)
    else:
        icon().save(sys.argv[1] if len(sys.argv) > 1 else os.path.join(here, 'icon-source.png'))
    print('ok')
