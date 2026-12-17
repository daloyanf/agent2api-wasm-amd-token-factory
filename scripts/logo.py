"""生成 assets/logo.png：纯标准库，无第三方依赖。"""

import struct
import zlib

W = H = 512
BG = (16, 20, 24, 255)
FG = (255, 255, 255, 255)
ACCENT = (237, 139, 0, 255)

FONT = {
    "A": [".###.", "#...#", "#...#", "#####", "#...#", "#...#", "#...#"],
    "M": ["#...#", "##.##", "#.#.#", "#.#.#", "#...#", "#...#", "#...#"],
    "D": ["####.", "#...#", "#...#", "#...#", "#...#", "#...#", "####."],
}
CELL = 24
TEXT = "AMD"
COLS = len(TEXT) * 5 + (len(TEXT) - 1)
TW, TH = COLS * CELL, 7 * CELL
X0, Y0 = (W - TW) // 2, (H - TH) // 2 - 20

pixels = [[BG] * W for _ in range(H)]


def rect(x, y, w, h, color):
    for yy in range(max(0, y), min(H, y + h)):
        row = pixels[yy]
        for xx in range(max(0, x), min(W, x + w)):
            row[xx] = color


for i, ch in enumerate(TEXT):
    glyph = FONT[ch]
    gx = X0 + i * 6 * CELL
    for r, line in enumerate(glyph):
        for c, bit in enumerate(line):
            if bit == "#":
                rect(gx + c * CELL, Y0 + r * CELL, CELL, CELL, FG)

rect(X0, Y0 + TH + 28, TW, 20, ACCENT)

raw = bytearray()
for row in pixels:
    raw.append(0)
    for (r, g, b, a) in row:
        raw += bytes((r, g, b, a))


def chunk(tag, data):
    return (
        struct.pack(">I", len(data))
        + tag
        + data
        + struct.pack(">I", zlib.crc32(tag + data) & 0xFFFFFFFF)
    )


png = b"\x89PNG\r\n\x1a\n"
png += chunk(b"IHDR", struct.pack(">IIBBBBB", W, H, 8, 6, 0, 0, 0))
png += chunk(b"IDAT", zlib.compress(bytes(raw), 9))
png += chunk(b"IEND", b"")

with open("assets/logo.png", "wb") as f:
    f.write(png)
print("logo written", len(png), "bytes")
