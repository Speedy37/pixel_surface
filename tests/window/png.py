"""Writes the RGB pixels of the WIDTH x HEIGHT centre of a PNG file (8 bits RGB or RGBA)."""

import struct
import sys
import zlib


def crop(data, crop_width, crop_height, centered):
    """The RGB pixels of the centre, or of the top left, of a PNG file."""
    assert data[:8] == b"\x89PNG\r\n\x1a\n", "not a PNG file"
    position, compressed = 8, b""
    while position < len(data):
        length, kind = struct.unpack(">I4s", data[position : position + 8])
        chunk = data[position + 8 : position + 8 + length]
        if kind == b"IHDR":
            width, height, depth, color, _, _, interlace = struct.unpack(">IIBBBBB", chunk)
        elif kind == b"IDAT":
            compressed += chunk
        position += length + 12
    assert depth == 8 and color in (2, 6) and interlace == 0, "unsupported PNG"
    assert crop_width <= width and crop_height <= height, f"the screen is {width}x{height}"

    left_column, top = (width - crop_width) // 2, (height - crop_height) // 2
    if not centered:
        left_column = top = 0
    cropped = bytearray()

    size = 3 if color == 2 else 4
    stride = width * size
    raw = zlib.decompress(compressed)
    above = bytearray(stride)
    for y in range(top + crop_height):
        start = y * (stride + 1)
        method, row = raw[start], bytearray(raw[start + 1 : start + 1 + stride])
        for i in range(stride if method else 0):
            left = row[i - size] if i >= size else 0
            up = above[i]
            corner = above[i - size] if i >= size else 0
            if method == 1:
                guess = left
            elif method == 2:
                guess = up
            elif method == 3:
                guess = (left + up) // 2
            else:
                estimate = left + up - corner
                guess = min((left, up, corner), key=lambda value: abs(estimate - value))
            row[i] = (row[i] + guess) & 0xFF
        above = row
        if y < top:
            continue
        pixels = row[left_column * size : (left_column + crop_width) * size]
        if size == 4:
            del pixels[3::4]
        cropped += pixels
    return bytes(cropped)


if __name__ == "__main__":
    with open(sys.argv[1], "rb") as file:
        sys.stdout.buffer.write(crop(file.read(), int(sys.argv[2]), int(sys.argv[3]), True))
