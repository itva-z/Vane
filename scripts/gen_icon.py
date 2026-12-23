"""生成 Vane 应用图标（icons/icon.ico + icons/icon.png），供 Tauri 窗口/托盘/打包使用。

设计：圆角深蓝底 + 白色转发箭头（代理意象）。
每个尺寸都用 4× 超采样单独渲染再缩放，保证 16px 托盘图标边缘干净；
ICO 用 PNG 条目嵌入全部尺寸（此前 PIL append_images 只嵌进 1 张 32px，托盘缩放后发糊）。
"""

import struct
from PIL import Image, ImageDraw

SIZES = [16, 24, 32, 48, 64, 128, 256]
SUP = 4  # 超采样倍数


def make(size: int) -> Image.Image:
    """按目标尺寸渲染图标（先画 SUP 倍画布再 LANCZOS 缩小，边缘抗锯齿更干净）。"""
    s = size * SUP
    img = Image.new("RGBA", (s, s), (0, 0, 0, 0))
    d = ImageDraw.Draw(img)
    m = max(2, s // 16)
    # 圆角深蓝底
    d.rounded_rectangle([m, m, s - m - 1, s - m - 1], radius=s // 5, fill=(30, 64, 175, 255))
    # 白色箭头（代理转发意象）；按尺寸分级处理，16/24px 只保留大块几何，避免糊成一团
    cx, cy = s / 2, s / 2
    if size <= 20:
        # 16px：实心大三角，托盘下最可辨
        w = s / 3.2
        d.polygon(
            [(cx - w * 0.8, cy - w * 0.95), (cx + w * 0.8, cy), (cx - w * 0.8, cy + w * 0.95)],
            fill=(255, 255, 255, 255),
        )
    elif size <= 32:
        # 24/32px：三角 + 短杆
        w = s / 3.6
        d.polygon(
            [(cx - w * 0.75, cy - w * 0.9), (cx + w * 0.85, cy), (cx - w * 0.75, cy + w * 0.9)],
            fill=(255, 255, 255, 255),
        )
        d.rectangle(
            [m + s * 0.16, cy - s * 0.055, cx - w * 0.6, cy + s * 0.055],
            fill=(255, 255, 255, 255),
        )
    else:
        w = s / 5
        d.polygon(
            [(cx - w * 0.9, cy - w * 0.85), (cx + w * 0.65, cy), (cx - w * 0.9, cy + w * 0.85)],
            fill=(255, 255, 255, 255),
        )
        d.rectangle(
            [m + s * 0.12, cy - s * 0.05, cx - w * 0.55, cy + s * 0.05],
            fill=(255, 255, 255, 255),
        )
    return img.resize((size, size), Image.Resampling.LANCZOS)


def png_bytes(img: Image.Image) -> bytes:
    """PNG 编码（RGBA）。"""
    import io

    buf = io.BytesIO()
    img.save(buf, format="PNG", optimize=True)
    return buf.getvalue()


def write_ico(path: str, images: list[tuple[int, bytes]]) -> None:
    """手写 ICO：每个尺寸一条 PNG 条目（Vista+ 全尺寸支持，优于单张缩放）。"""
    count = len(images)
    header = struct.pack("<HHH", 0, 1, count)
    directory = b""
    offset = 6 + 16 * count
    for size, data in images:
        dim = 0 if size >= 256 else size
        directory += struct.pack(
            "<BBBBHHII", dim, dim, 0, 0, 1, 32, len(data), offset
        )
        offset += len(data)
    with open(path, "wb") as f:
        f.write(header + directory + b"".join(data for _, data in images))


def main() -> None:
    rendered = {size: make(size) for size in SIZES}
    entries = [(size, png_bytes(rendered[size])) for size in SIZES]
    write_ico("crates/app/icons/icon.ico", entries)
    rendered[256].save("crates/app/icons/icon.png")
    print(f"icon.ico: {len(entries)} sizes {SIZES}; icon.png: 256x256")


if __name__ == "__main__":
    main()
