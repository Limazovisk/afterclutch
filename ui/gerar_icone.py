"""Desenha o ícone do AfterClutch: o antes e o depois, com o momento no meio. Usa o Pillow."""
from pathlib import Path

from PIL import Image, ImageDraw

AQUI = Path(__file__).parent
G = 1024


def degrade(l, a, de, ate):
    """De canto a canto, como `linearGradient x2=1 y2=1` na tela."""
    im = Image.new("RGB", (l, a))
    im.putdata([tuple(round(d + (t - d) * (x / l + y / a) / 2) for d, t in zip(de, ate)) for y in range(a) for x in range(l)])
    return im


def peca(im, caixa, raio, de, ate):
    l, a = caixa[2] - caixa[0], caixa[3] - caixa[1]
    m = Image.new("L", (l, a), 0)
    ImageDraw.Draw(m).rounded_rectangle((0, 0, l - 1, a - 1), raio, fill=255)
    im.paste(degrade(l, a, de, ate), caixa[:2], m)


im = Image.new("RGBA", (G, G), (0, 0, 0, 0))
peca(im, (40, 40, G - 40, G - 40), 210, (59, 56, 71), (42, 39, 53))
peca(im, (48, 48, G - 48, G - 48), 202, (42, 39, 53), (21, 18, 29))
for x in (150, 594):
    peca(im, (x, 330, x + 280, 694), 56, (165, 102, 255), (97, 31, 216))
ImageDraw.Draw(im).rounded_rectangle((494, 220, 530, 804), 18, fill=(245, 243, 238, 255))
im = im.resize((256, 256), Image.LANCZOS)
im.save(AQUI / "icone.ico", sizes=[(16, 16), (32, 32), (48, 48), (64, 64), (256, 256)])
(AQUI / "icone-64.rgba").write_bytes(im.resize((64, 64), Image.LANCZOS).tobytes())
