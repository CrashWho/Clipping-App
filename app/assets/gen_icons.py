"""Genera le icone di Clipping (richiede Pillow).

  python gen_icons.py <cartella-output>

- app.ico            icona dell'exe: segno su riquadro chiaro, 16-256 px
- tray-scuro.ico     tray per barra scura, 16-64 px
- tray-chiaro.ico    tray per barra chiara, 16-64 px
- logo-64.png        icona app usata dentro l'interfaccia
- linux/clipping.png icona app per il desktop Linux, 256 px
- linux/tray-32.png  tray Linux (pannelli scuri)

Segno: le due squadre a L con cui si sceglie il ritaglio di una stampa.
Voci BMP 32 bpp, la 256 in PNG.
"""
import io, os, struct, sys
from PIL import Image, ImageDraw

INK, BLUE = (21, 24, 29), (47, 91, 234)             # su fondo chiaro
INK_DARK, BLUE_DARK = (243, 245, 247), (138, 166, 255)  # su fondo scuro
TILE, EDGE = (243, 245, 247), (214, 219, 226)


def squares(x0, side, ss):
    """Le due squadre in un quadrato di lato `side`, coordinate per `ss`.

    Spessore e lunghezza sono pixel interi: bordi netti anche a 16 px.
    """
    w, n = round(side * 0.25), round(side * 0.763)
    a = [(0, 0), (n, 0), (n - w, w), (w, w), (w, n - w), (0, n)]
    b = [(side - x, side - y) for x, y in a]
    return [[((x0 + x) * ss, (x0 + y) * ss) for x, y in p] for p in (a, b)]


def draw_mark(d, x0, side, ss, ink, blue):
    a, b = squares(x0, side, ss)
    for pts, c in ((a, ink), (b, blue)):
        d.polygon(pts, fill=c)


def app_icon(z, ss=32):
    n = z * ss
    im = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    r = 0.225 * n
    d.rounded_rectangle([0, 0, n - 1, n - 1], radius=r, fill=EDGE)
    e = max(ss // 2, n // 256)
    d.rounded_rectangle([e, e, n - 1 - e, n - 1 - e], radius=r - e, fill=TILE)
    m = round(z * (0.19 if z <= 32 else 0.215))
    draw_mark(d, m, z - 2 * m, ss, INK, BLUE)
    return im.resize((z, z), Image.BOX)


def tray_icon(z, ink, blue, ss=32):
    im = Image.new("RGBA", (z * ss, z * ss), (0, 0, 0, 0))
    m = max(1, round(z * 0.06))
    draw_mark(ImageDraw.Draw(im), m, z - 2 * m, ss, ink, blue)
    return im.resize((z, z), Image.BOX)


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
    write_ico(os.path.join(out, 'tray-scuro.ico'), [tray_icon(z, INK_DARK, BLUE_DARK) for z in tray])
    write_ico(os.path.join(out, 'tray-chiaro.ico'), [tray_icon(z, INK, BLUE) for z in tray])
    app_icon(64).save(os.path.join(out, 'logo-64.png'))
    os.makedirs(os.path.join(out, 'linux'), exist_ok=True)
    app_icon(256).save(os.path.join(out, 'linux', 'clipping.png'))
    tray_icon(32, INK_DARK, BLUE_DARK).save(os.path.join(out, 'linux', 'tray-32.png'))
