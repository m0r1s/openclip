"""Make the icon files from the logo. Run: python assets/make-icons.py
logo-source.png is the original. logo.png is the same without the faint specks around it."""
import io, struct, sys, zlib
from pathlib import Path
import numpy as np
from PIL import Image, ImageDraw

here = Path(__file__).parent
src = np.array(Image.open(here / "logo-source.png").convert("RGBA"))
# Keep only what belongs to one of the three shapes: near a place that is solid.
solid = Image.fromarray(((src[..., 3] > 200) * 255).astype("uint8"))
from PIL import ImageFilter
near = np.array(solid.filter(ImageFilter.MinFilter(5)).filter(ImageFilter.MaxFilter(11))) > 0
src[~near] = 0
ys, xs = np.nonzero(src[..., 3])
print("logo box", xs.min(), ys.min(), xs.max(), ys.max())
big = Image.fromarray(src)

def square(img, pad):
    x0, y0, x1, y1 = xs.min(), ys.min(), xs.max() + 1, ys.max() + 1
    n = int((x1 - x0) * (1 + 2 * pad))
    out = Image.new("RGBA", (n, n))
    out.paste(img.crop((x0, y0, x1, y1)), ((n - (x1 - x0)) // 2, (n - (y1 - y0)) // 2))
    return out

big = square(big, 0.02)
big.resize((512, 512), Image.LANCZOS).save(here / "logo.png")

def curve(a, b, c, d, n=24):
    return [tuple((1-t)**3*p + 3*(1-t)**2*t*q + 3*(1-t)*t*t*r + t**3*s for p, q, r, s in zip(a, b, c, d)) for t in [i/n for i in range(n+1)]]

# The outline of the logo in the pixels of the original.
def brace():
    top = [(448, 294)] + curve((390, 294), (322, 294), (266, 350), (266, 416)) + curve((266, 545), (266, 564), (251, 579), (232, 579)) + curve((218, 579), (208, 579), (200, 587), (200, 597))
    inner = curve((466, 312), (466, 302), (458, 294), (448, 294))[::-1] + curve((466, 367), (466, 377), (458, 385), (448, 385)) + curve((418, 385), (394, 385), (374, 405), (374, 430)) + curve((374, 545), (374, 580), (350, 610), (313, 626))
    left = top[::1]
    flip = lambda l: [(x, 1252 - y) for x, y in l]
    return left + flip(left)[::-1] + flip(inner) + inner[::-1]

left = brace()
right = [(1253 - x, y) for x, y in left]
play = curve((505, 486), (505, 460), (533, 448), (555, 462)) + curve((770, 602), (789, 614), (789, 639), (770, 651)) + curve((555, 791), (533, 805), (505, 793), (505, 767))
bars = [[(540, 470), (612, 470), (612, 782), (540, 782)], [(660, 470), (732, 470), (732, 782), (660, 782)]]

def flat(n, color, middle="play", tile=None, thick=0):
    """The logo without shading, for small icons."""
    k = 16
    m = Image.new("L", (n * k, n * k))
    d = ImageDraw.Draw(m)
    f = n * k / 880 * (0.80 if tile else 1.0)
    at = lambda l, z=1.0, c=(626.5, 626): [(n*k/2 + ((x-c[0])*z + c[0] - 626.5)*f, n*k/2 + ((y-c[1])*z + c[1] - 626)*f) for x, y in l]
    for s in (left, right):
        d.polygon(at(s), fill=255)
    # A little smaller, so there is a gap to the braces also at 16 pixels.
    if middle == "play":
        d.polygon(at(play, 0.86, (610, 626)), fill=255)
    else:
        for b in bars:
            d.polygon(at(b, 0.9), fill=255)
    m = m.resize((n, n), Image.BOX)
    out = Image.new("RGBA", (n, n), color + (0,))
    if tile:
        t = Image.new("L", (n * k, n * k))
        ImageDraw.Draw(t).rounded_rectangle((0, 0, n*k-1, n*k-1), n*k*0.22, fill=255)
        out = Image.new("RGBA", (n, n), tile + (0,))
        out.putalpha(t.resize((n, n), Image.BOX))
        ink = Image.new("RGBA", (n, n), color + (255,))
        a = out.getchannel("A")
        out.paste(ink, (0, 0), m)
        out.putalpha(a)
    else:
        out.putalpha(m)
    return out

def chunk(kind, data):
    return struct.pack(">I", len(data)) + kind + data + struct.pack(">I", zlib.crc32(kind + data))

def pack(b):
    """The shortest of some ways to compress."""
    out = []
    for how in range(4):
        for memory in (8, 9):
            c = zlib.compressobj(9, zlib.DEFLATED, 15, memory, how)
            out.append(c.compress(b) + c.flush())
    return min(out, key=len)

def png(px, kind, extra=b""):
    """A PNG file with 8 bits for each value. `kind` 3 = palette, 4 = grey with alpha, 6 = colours with alpha."""
    h, w = px.shape[:2]
    row = px.reshape(h, -1).astype(int)
    n = row.shape[1] // w
    left = np.pad(row, ((0, 0), (n, 0)))[:, :-n]
    up = np.pad(row, ((1, 0), (0, 0)))[:-1]
    corner = np.pad(up, ((0, 0), (n, 0)))[:, :-n]
    p = left + up - corner
    a, b, c = abs(p - left), abs(p - up), abs(p - corner)
    paeth = np.where((a <= b) & (a <= c), left, np.where(b <= c, up, corner))
    ways = [row % 256, (row - left) % 256, (row - up) % 256, (row - (left + up) // 2) % 256, (row - paeth) % 256]
    lines = lambda pick: b"".join(bytes([pick(y)]) + ways[pick(y)][y].astype("uint8").tobytes() for y in range(h))
    best = lambda y: min(range(5), key=lambda k: abs((ways[k][y] + 128) % 256 - 128).sum())
    data = min((pack(lines(f)) for f in [best] + [lambda y, k=k: k for k in range(5)]), key=len)
    return b"\x89PNG\r\n\x1a\n" + chunk(b"IHDR", struct.pack(">IIBBBBB", w, h, 8, kind, 0, 0, 0)) + extra + chunk(b"IDAT", data) + chunk(b"IEND", b"")

def palette(px):
    """The best 256 colours, as the eye sees them: a colour counts less when it is almost clear."""
    f = px.reshape(-1, 4).astype(float)
    colours, place, count = np.unique(np.hstack([f[:, :3] * f[:, 3:] / 255, f[:, 3:]]).round(2), axis=0, return_inverse=True, return_counts=True)
    mid = colours[[count.argmax()]]
    far = ((colours - mid[0]) ** 2).sum(1)
    while len(mid) < min(256, len(colours)):
        i = (far * count ** 0.5).argmax()
        mid = np.vstack([mid, colours[i]])
        far = np.minimum(far, ((colours - colours[i]) ** 2).sum(1))
    for _ in range(40):
        near = ((colours[:, None] - mid[None]) ** 2).sum(2).argmin(1)
        for k in np.unique(near):
            mid[k] = np.average(colours[near == k], axis=0, weights=count[near == k])
    rgb = (mid[:, :3] * 255 / np.maximum(mid[:, 3:], 1e-6)).round().clip(0, 255) * (mid[:, 3:] > 0)
    # The clear colours are first: only they need an entry for alpha.
    order = np.lexsort((rgb.sum(1), mid[:, 3]))
    rank = np.argsort(order)
    alpha = mid[order, 3].round().astype("uint8")
    extra = chunk(b"PLTE", rgb[order].astype("uint8").tobytes()) + chunk(b"tRNS", alpha[alpha < 255].tobytes())
    return png(rank[near[place.ravel()]].reshape(px.shape[:2]).astype("uint8"), 3, extra)

def smallest(img):
    """The shortest PNG that looks the same: all colours, grey, or 256 colours."""
    px = np.array(img)
    px[px[..., 3] == 0] = 0
    out = [png(px, 6), palette(px)]
    seen = px[px[..., 3] > 40][:, :3].astype(int)
    if np.ptp(seen, axis=1).max() <= 12:
        out.append(png(np.dstack([(px[..., :3] @ [0.299, 0.587, 0.114]).round(), px[..., 3]]).astype("uint8"), 4))
    return min(out, key=len)

def ico(name, images):
    data = [smallest(i) for i in images]
    head = struct.pack("<HHH", 0, 1, len(images))
    at = 6 + 16 * len(images)
    for i, d in zip(images, data):
        head += struct.pack("<BBBBHHII", i.width % 256, i.height % 256, 0, 0, 1, 32, len(d), at)
        at += len(d)
    (here / name).write_bytes(head + b"".join(data))
    print(name, at, "bytes")

def metal(n, middle="play", light=1.0):
    """The logo itself, with its shading. `light` makes it darker."""
    img = big
    if middle == "bars":
        # Pause bars with the shading of the triangle: light at the top, darker at the bottom.
        px = np.array(big)
        w = big.width
        px[:, int(w * 0.33):int(w * 0.67)] = 0
        img = Image.fromarray(px)
        shape = Image.new("L", (w, w))
        d = ImageDraw.Draw(shape)
        for x in (0.355, 0.545):
            d.rounded_rectangle((x * w, 0.32 * w, (x + 0.09) * w, 0.68 * w), 0.02 * w, fill=255)
        shade = np.linspace(225, 185, w).astype("uint8")[:, None].repeat(w, 1)
        img.paste(Image.fromarray(np.dstack([shade] * 3 + [np.full_like(shade, 255)])), (0, 0), shape)
    img = img.resize((n, n), Image.LANCZOS)
    px = np.array(img).astype(float)
    px[..., :3] *= light
    return Image.fromarray(px.clip(0, 255).astype("uint8"))

small = [16, 20, 24, 32, 40]
grey = (232, 232, 234)
# 28, 35, 42 and 56 are for the tray menu at 100, 125, 150 and 200 %.
ico("app.ico", [metal(n) for n in (16, 20, 24, 28, 32, 35, 40, 42, 48, 56, 64, 128, 256)])
ico("tray-on.ico", [metal(n) for n in small])
ico("tray-off.ico", [metal(n, light=0.55) for n in small])
ico("tray-paused.ico", [metal(n, "bars", 0.7) for n in small])
ico("tray-saved.ico", [flat(n, (10, 10, 10), tile=(255, 255, 255)) for n in small])

if len(sys.argv) > 1:
    # A picture of all icons on a dark and a light ground, six times larger.
    s = Image.new("RGBA", (1500, 900), (32, 32, 32, 255))
    ImageDraw.Draw(s).rectangle((0, 640, 1500, 900), fill=(243, 243, 243, 255))
    row = lambda l, y, z: [s.alpha_composite(i.resize((i.width*z, i.height*z), Image.NEAREST), (x, y)) for i, x in l]
    row([(flat(16, (255,)*3), 20), (flat(16, (130,)*3), 140), (flat(16, (160,)*3, "bars"), 260), (flat(16, (10,)*3, tile=(255,)*3), 380), (flat(20, (255,)*3), 500), (flat(24, grey), 650), (big.resize((24, 24), Image.LANCZOS), 820), (big.resize((32, 32), Image.LANCZOS), 990)], 20, 6)
    row([(big.resize((n, n), Image.LANCZOS), x) for n, x in ((16, 20), (24, 60), (32, 110), (48, 170), (64, 250), (128, 340), (256, 500))] + [(flat(16, (255,)*3), 800), (flat(16, (130,)*3), 840), (flat(16, (160,)*3, "bars"), 880), (flat(16, (10,)*3, tile=(255,)*3), 920)], 300, 1)
    row([(big.resize((n, n), Image.LANCZOS), x) for n, x in ((32, 110), (48, 170), (64, 250), (128, 340))] + [(flat(16, grey), 20)], 700, 1)
    s.save(sys.argv[1])
