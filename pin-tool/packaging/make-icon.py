# 生成应用图标资产：assets/app-icon.png（512 母版，运行时内嵌）与
# assets/app-icon.ico（16~256 多尺寸，供 build.rs 嵌入 exe）。
#
# 为什么用脚本生成而不是直接放一张画好的 PNG：多尺寸 ICO 需要针对 16/24/32
# 这些小尺寸单独降采样，直接一张大图让系统缩放会糊；脚本同时保证母版和 ICO
# 出自同一份几何定义，改颜色/圆角只需要改这里一个地方。
#
# 依赖：Pillow（`python -m pip install pillow`）。用法：
#   python packaging/make-icon.py            # 覆盖 assets/app-icon.png|.ico
#   python packaging/make-icon.py --preview  # 另外输出 .scratch 预览图
import io
import struct
import sys
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

# 超采样倍数：先按 size*SS 画再缩到 size，边缘才干净。
SS = 4

# 品牌色。前排卡片与旧托盘图标的 #4DA3FF 同一家族，整体压深一点更像成品图标。
MID = (60, 138, 245)
BOTTOM = (24, 78, 190)
GLOW = (110, 190, 255)
ACCENT = (43, 118, 240)
WHITE = (255, 255, 255)
PAPER_BLUE = (206, 224, 250)

ICO_SIZES = [16, 20, 24, 32, 40, 48, 64, 128, 256]


def lerp(a, b, t):
    return tuple(round(a[i] + (b[i] - a[i]) * t) for i in range(3))


def tile(size):
    """圆角方形底板：竖向渐变 + 左上角柔光 + 一圈淡内描边。"""
    mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        (0, 0, size - 1, size - 1), radius=int(size * 0.225), fill=255
    )

    strip = Image.new("RGB", (1, size))
    px = strip.load()
    for y in range(size):
        px[0, y] = lerp(MID, BOTTOM, (y / (size - 1)) ** 1.1)
    grad = strip.resize((size, size), Image.BILINEAR)

    glow = Image.new("L", (size, size), 0)
    ImageDraw.Draw(glow).ellipse(
        (-size * 0.45, -size * 0.60, size * 0.85, size * 0.50), fill=115
    )
    glow = glow.filter(ImageFilter.GaussianBlur(size * 0.18))
    grad = Image.composite(Image.new("RGB", (size, size), GLOW), grad, glow)

    base = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    base.paste(grad, (0, 0), mask)

    ring = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(ring).rounded_rectangle(
        (0, 0, size - 1, size - 1),
        radius=int(size * 0.225),
        outline=(255, 255, 255, 54),
        width=max(1, int(size * 0.005)),
    )
    ring.putalpha(Image.composite(ring.getchannel("A"), Image.new("L", (size, size), 0), mask))
    return Image.alpha_composite(base, ring)


def card_with_shadow(size, box, radius, content=False):
    layer = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    shadow = Image.new("L", (size, size), 0)
    ImageDraw.Draw(shadow).rounded_rectangle(
        (box[0], box[1] + size * 0.016, box[2], box[3] + size * 0.016), radius=radius, fill=105
    )
    sh = Image.new("RGBA", (size, size), (0, 0, 0, 255))
    sh.putalpha(shadow.filter(ImageFilter.GaussianBlur(size * 0.017)))
    layer.alpha_composite(sh)
    d = ImageDraw.Draw(layer)
    d.rounded_rectangle(box, radius=radius, fill=WHITE + (255,))
    if content:
        # 卡面内容放在上半部：读作「一张截图（画面）」，而不是空白窗口。
        pad = size * 0.058
        d.rounded_rectangle(
            (box[0] + pad, box[1] + pad, box[2] - pad, box[1] + (box[3] - box[1]) * 0.52),
            radius=size * 0.030,
            fill=PAPER_BLUE + (255,),
        )
    return layer


def icon(size, content=True):
    """叠影双卡：后排半透明白卡（另一个窗口），前排白卡（贴到最上面的截图）。"""
    img = tile(size)
    back = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(back).rounded_rectangle(
        (size * 0.15, size * 0.15, size * 0.71, size * 0.58), radius=size * 0.085, fill=WHITE + (255,)
    )
    # 半透明要放在独立图层再 alpha_composite：ImageDraw 在 RGBA 上是覆盖像素
    # （连 alpha 一起覆盖），直接画半透明色会把底板抠成透明。
    back.putalpha(back.getchannel("A").point(lambda v: int(v * 0.55)))
    img.alpha_composite(back)
    img.alpha_composite(
        card_with_shadow(size, (size * 0.30, size * 0.36, size * 0.85, size * 0.84), size * 0.085, content)
    )
    return img


def render(size, content=True):
    """按物理像素渲染：大尺寸超采样，小尺寸用较小倍数即可（省时间且更锐）。"""
    ss = SS if size >= 64 else 8
    return icon(size * ss, content).resize((size, size), Image.LANCZOS)


def write_ico(path, sizes):
    """手写 ICO 容器：每个尺寸单独降采样并存成 PNG 条目（Vista+ 支持 PNG 载荷）。

    不用 Pillow 的 `save(format="ICO", sizes=...)`：它把所有尺寸都从同一张
    大图线性缩放，16px 会因为细节塌陷发糊；这里每个尺寸都按自己的分辨率重画。
    """
    entries = []
    for s in sizes:
        buf = io.BytesIO()
        render(s).save(buf, format="PNG")
        entries.append((s, buf.getvalue()))
    header = struct.pack("<HHH", 0, 1, len(entries))
    offset = 6 + 16 * len(entries)
    dir_entries = b""
    for s, data in entries:
        dim = 0 if s >= 256 else s
        dir_entries += struct.pack("<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset)
        offset += len(data)
    path.write_bytes(header + dir_entries + b"".join(d for _, d in entries))


def main(argv):
    root = Path(__file__).resolve().parent.parent
    assets = root / "assets"
    assets.mkdir(exist_ok=True)
    render(512).save(assets / "app-icon.png")
    write_ico(assets / "app-icon.ico", ICO_SIZES)
    print(assets / "app-icon.png")
    print(assets / "app-icon.ico")
    if "--preview" in argv:
        out = root.parent / ".scratch" / "app-icon"
        out.mkdir(parents=True, exist_ok=True)
        sizes = (128, 64, 48, 32, 16)
        cell, pad = 150, 20
        sheet = Image.new("RGBA", (pad + len(sizes) * cell, 2 * (cell + pad) + 40), (246, 247, 249, 255))
        sheet.paste(
            Image.new("RGBA", (sheet.width, cell + pad + 20), (30, 32, 36, 255)), (0, cell + pad + 20)
        )
        for row in range(2):
            base_y = (0 if row == 0 else cell + pad + 20) + cell + pad
            for i, s in enumerate(sizes):
                piece = render(s)
                x = pad + i * cell + (cell - s) // 2
                sheet.alpha_composite(piece, (x, base_y - s))
        sheet.convert("RGB").save(out / "asset-preview.png")
        print(out / "asset-preview.png")


if __name__ == "__main__":
    main(sys.argv[1:])
