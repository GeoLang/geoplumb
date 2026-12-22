# usage: sentinel1_scene.py <stac item> <directory> <first line> <last line> <first pixel> <last pixel>
# writes a sentinel-1 grd product of planetary computer as a .SAFE directory. each measurement cog is a sparse file of
# its full size with the tiles under that window at every level, and an unread tile stays zero bytes, which fail to
# decode
import json
import struct
import sys
import urllib.request
from pathlib import Path

API = "https://planetarycomputer.microsoft.com/api"
FIELD_FORMATS = {3: "H", 4: "I", 16: "Q"}
WIDTH, LENGTH, TILE_WIDTH, TILE_LENGTH, TILE_OFFSETS, TILE_BYTE_COUNTS = 256, 257, 322, 323, 324, 325


def fetch(url, first=None, last=None):
    request = urllib.request.Request(url)
    if first is not None:
        request.add_header("Range", f"bytes={first}-{last}")
    with urllib.request.urlopen(request, timeout=120) as response:
        body = response.read()
        return body, response.headers.get("Content-Range")


def directories(header):
    assert header[:4] in (b"II*\0", b"II+\0"), header[:4]
    big = header[2] == 43
    count_format, entry_size, offset_format = ("Q", 20, "Q") if big else ("H", 12, "I")
    offset = struct.unpack_from("<" + offset_format, header, 8 if big else 4)[0]
    while offset:
        count = struct.unpack_from("<" + count_format, header, offset)[0]
        entry = offset + struct.calcsize(count_format)
        fields = {}
        for _ in range(count):
            tag, kind = struct.unpack_from("<HH", header, entry)
            length = struct.unpack_from("<" + offset_format, header, entry + 4)[0]
            if kind in FIELD_FORMATS:
                values = f"<{length}{FIELD_FORMATS[kind]}"
                inline = entry + 4 + struct.calcsize(offset_format)
                fits = struct.calcsize(values) <= struct.calcsize(offset_format)
                start = inline if fits else struct.unpack_from("<" + offset_format, header, inline)[0]
                fields[tag] = struct.unpack_from(values, header, start)
            entry += entry_size
        yield fields
        offset = struct.unpack_from("<" + offset_format, header, entry)[0]


def write_window(url, path, lines, pixels):
    header, content_range = fetch(url, 0, 999_999)
    size = int(content_range.rsplit("/", 1)[1])
    levels = list(directories(header))
    part = path.with_suffix(".part")
    with open(part, "wb") as file:
        file.truncate(size)
        file.write(header)
        for fields in levels:
            row_scale = levels[0][LENGTH][0] / fields[LENGTH][0]
            column_scale = levels[0][WIDTH][0] / fields[WIDTH][0]
            tile_width, tile_length = fields[TILE_WIDTH][0], fields[TILE_LENGTH][0]
            across = -(-fields[WIDTH][0] // tile_width)
            down = -(-fields[LENGTH][0] // tile_length)
            rows = [int(line / row_scale) // tile_length for line in lines]
            columns = [int(pixel / column_scale) // tile_width for pixel in pixels]
            for row in range(rows[0], min(rows[1] + 1, down)):
                for column in range(columns[0], min(columns[1] + 1, across)):
                    index = row * across + column
                    offset, length = fields[TILE_OFFSETS][index], fields[TILE_BYTE_COUNTS][index]
                    # gdal's cogs have each tile's length before it and its last four bytes after it
                    file.seek(offset - 4)
                    file.write(fetch(url, offset - 4, offset + length + 3)[0])
    part.rename(path)


item, out = sys.argv[1], Path(sys.argv[2])
first_line, last_line, first_pixel, last_pixel = map(int, sys.argv[3:7])
token = json.loads(fetch(f"{API}/sas/v1/token/sentinel-1-grd")[0])["token"]
assets = json.loads(fetch(f"{API}/stac/v1/collections/sentinel-1-grd/items/{item}")[0])["assets"]
base = assets["safe-manifest"]["href"].rsplit("/", 1)[0]
polarisations = [name for name in ("vv", "vh", "hh", "hv") if name in assets]
mode = item.split("_")[1].lower()
names = ["manifest.safe"]
for polarisation in polarisations:
    names += [
        f"annotation/{mode}-{polarisation}.xml",
        f"annotation/calibration/calibration-{mode}-{polarisation}.xml",
        f"annotation/calibration/noise-{mode}-{polarisation}.xml",
    ]
for name in names:
    path = out / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(fetch(f"{base}/{name}?{token}")[0])
(out / "measurement").mkdir(exist_ok=True)
for polarisation in polarisations:
    name = f"measurement/{mode}-{polarisation}.tiff"
    if not (out / name).exists():
        write_window(f"{base}/{name}?{token}", out / name, (first_line, last_line), (first_pixel, last_pixel))
