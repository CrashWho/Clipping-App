"""Genera le icone di Clipping (richiede Pillow).

  python gen_icons.py <cartella-output>

- app.ico          icona dell'exe: segno su riquadro grafite, 16-256 px
- tray-scuro.ico   tray per barra scura (segno avorio), 16-64 px
- tray-chiaro.ico  tray per barra chiara (segno grafite), 16-64 px

Segno: anello a "C" (il buffer) con l'ultimo tratto staccato e arancio
(gli ultimi momenti salvati con F8). Voci BMP 32 bpp, la 256 in PNG.
"""
import io, math, struct, sys, os
from PIL import Image, ImageDraw, ImageFilter

INK = (242, 236, 228)    # avorio  #F2ECE4
ORA = (255, 106, 26)     # fiamma  #FF6A1A
GRAF = (23, 24, 29)      # grafite
BG0, BG1 = (23, 24, 29), (14, 15, 18)


def sector(cx, cy, r_in, r_out, a, b, s=1.0):
    n = max(8, int(abs(b - a) * 4))
    ang = [math.radians(a + (b - a) * i / n) for i in range(n + 1)]
    out = [(cx + s * r_out * math.cos(t), cy + s * r_out * math.sin(t)) for t in ang]
    inn = [(cx + s * r_in * math.cos(t), cy + s * r_in * math.sin(t)) for t in reversed(ang)]
    return out + inn


def app_icon(z, ss=8):
    """Icona app: geometria su griglia 1024."""
    N, s = 1024 * ss, ss
    R, W, A0, A1, GAP, OSEG, CX = 292, 108, 40, 320, 11, 62, 22
    if z <= 32:  # tratto più pieno alle misure piccole
        W, GAP = 150, 22
    m = Image.new("L", (N, N), 0)
    ImageDraw.Draw(m).rounded_rectangle([0, 0, N - 1, N - 1], radius=232 * s, fill=255)
    g = Image.new("RGB", (N, N))
    gd = ImageDraw.Draw(g)
    for y in range(N):
        t = y / N
        gd.line([(0, y), (N, y)], fill=tuple(int(BG0[i] * (1 - t) + BG1[i] * t) for i in range(3)))
    im = Image.new("RGBA", (N, N), (0, 0, 0, 0))
    im.paste(g, (0, 0), m)
    split = A1 - OSEG
    cx, cy = (512 + CX) * s, 512 * s
    if z >= 64:
        gl = Image.new("RGBA", (N, N), (0, 0, 0, 0))
        ImageDraw.Draw(gl).polygon(sector(cx, cy, R - W / 2, R + W / 2, split + GAP / 2, A1, s), fill=ORA + (110,))
        gl = gl.filter(ImageFilter.GaussianBlur(46 * s))
        gl.putalpha(Image.composite(gl.getchannel("A"), Image.new("L", (N, N), 0), m))
        im = Image.alpha_composite(im, gl)
    d = ImageDraw.Draw(im)
    d.polygon(sector(cx, cy, R - W / 2, R + W / 2, A0, split - GAP / 2, s), fill=INK)
    d.polygon(sector(cx, cy, R - W / 2, R + W / 2, split + GAP / 2, A1, s), fill=ORA)
    return im.resize((z, z), Image.LANCZOS)


def tray_icon(z, ink, ss=16):
    N = z * ss
    im = Image.new("RGBA", (N, N), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    ro = 0.49 * N
    w = (0.48 if z <= 24 else 0.42) * ro
    ri = ro - w
    cx, cy = N / 2 + 0.04 * N, N / 2
    A0, A1 = 44, 316
    gap = (0.15 * N) / ((ri + ro) / 2) * 180 / math.pi
    split = A1 - 74
    d.polygon(sector(cx, cy, ri, ro, A0, split - gap / 2), fill=ink)
    d.polygon(sector(cx, cy, ri, ro, split + gap / 2, A1), fill=ORA)
    return im.resize((z, z), Image.LANCZOS)


def bmp_entry(im):
    z = im.width
    hdr = struct.pack('<IiiHHIIiiII', 40, z, z * 2, 1, 32, 0, 0, 0, 0, 0, 0)
    px = bytearray()
    for y in range(z - 1, -1, -1):  # bottom-up
        for x in range(z):
            r, g, b, a = im.getpixel((x, y))
            px += bytes((b, g, r, a))
    return hdr + bytes(px) + b'\x00' * (((z + 31) // 32) * 4 * z)


def write_ico(path, images):
    blobs = []
    for im in images:
        if im.width >= 256:
            buf = io.BytesIO()
            im.save(buf, "PNG")
            blobs.append(buf.getvalue())
        else:
            blobs.append(bmp_entry(im))
    ico = struct.pack('<HHH', 0, 1, len(images))
    off = 6 + 16 * len(images)
    for im, b in zip(images, blobs):
        z = im.width % 256
        ico += struct.pack('<BBBBHHII', z, z, 0, 0, 1, 32, len(b), off)
        off += len(b)
    open(path, 'wb').write(ico + b''.join(blobs))


if __name__ == "__main__":
    out = sys.argv[1]
    write_ico(os.path.join(out, 'app.ico'), [app_icon(z) for z in (16, 20, 24, 32, 40, 48, 64, 128, 256)])
    tray = (16, 20, 24, 32, 40, 48, 64)
    write_ico(os.path.join(out, 'tray-scuro.ico'), [tray_icon(z, INK) for z in tray])
    write_ico(os.path.join(out, 'tray-chiaro.ico'), [tray_icon(z, GRAF) for z in tray])
