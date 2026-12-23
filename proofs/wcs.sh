#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> [FENESTRA_BIN=<fenestra>] proofs/wcs.sh
# the wcs source against gdal's WCS driver reading the same local WCS 2.0.1 server. a python server on 127.0.0.1 cuts
# each GetCoverage out of its file with gdal, nearest neighbour under SCALESIZE, and describes its coverages the way
# GeoServer and MapServer do: copernicus glo-30 n46 e007 as float32 in latitude first EPSG:4326 as MapServer
# describes it, the same warped to UTM 32N as int16 with nodata, and three bytes of a colour ramp in UTM 32N, both as
# GeoServer describes them. with FENESTRA_BIN set, fenestra serves the UTM file too, which gdal's driver does not open,
# since fenestra's description has no grid origin, so geoplumb's read is compared with gdal's read of the file.
# thresholds:
# geoplumb run on the coverage, on a window of it and at a half and a quarter of its size equals gdal_translate in size,
# geotransform, sample type, nodata and every cell, with -a_nodata on gdal's side for the int16 coverage, whose nodata
# gdal's driver leaves out;
# geoplumb sends the server no request for more cells than a 512 pixel chunk
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
server_pid=
fenestra_pid=
trap '[ -n "$server_pid" ] && kill "$server_pid"; [ -n "$fenestra_pid" ] && kill "$fenestra_pid"; rm -rf "$work"' EXIT
require_inputs "$dem"

mkdir "$work/coverages"
cat >"$work/ramp.txt" <<'RAMP'
200 20 80 30
800 90 150 60
1500 200 180 110
2500 150 110 90
3500 250 250 250
4500 120 200 255
RAMP
gdal_translate -q -srcwin 400 600 2400 2000 "$dem" "$work/coverages/dem.tif" || exit 2
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -r bilinear -ot Int16 -dstnodata -32768 "$dem" "$work/warped.tif" || exit 2
gdal_translate -q -srcwin 0 0 2400 3200 "$work/warped.tif" "$work/coverages/utm.tif" || exit 2
gdaldem color-relief -q "$work/coverages/utm.tif" "$work/ramp.txt" "$work/coverages/colour.tif" || exit 2

cat >"$work/server.py" <<'PYTHON'
import sys
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from osgeo import gdal

gdal.UseExceptions()
work, port = Path(sys.argv[1]), int(sys.argv[2])
log_lock = threading.Lock()
EXTENSION = "http://www.opengis.net/spec/WCS_service-extension_"
CAPABILITIES = f"""<?xml version="1.0" encoding="UTF-8"?>
<wcs:Capabilities xmlns:wcs="http://www.opengis.net/wcs/2.0" xmlns:ows="http://www.opengis.net/ows/2.0" version="2.0.1">
<ows:ServiceIdentification><ows:Title>proof</ows:Title><ows:ServiceType>urn:ogc:service:wcs</ows:ServiceType>
<ows:ServiceTypeVersion>2.0.1</ows:ServiceTypeVersion>
<ows:Profile>http://www.opengis.net/spec/WCS/2.0/conf/core</ows:Profile>
<ows:Profile>{EXTENSION}scaling/1.0/conf/scaling</ows:Profile></ows:ServiceIdentification>
<wcs:ServiceMetadata><wcs:formatSupported>image/tiff</wcs:formatSupported></wcs:ServiceMetadata>
<wcs:Contents>{"".join(f"<wcs:CoverageSummary><wcs:CoverageId>{name}</wcs:CoverageId><wcs:CoverageSubtype>RectifiedGridCoverage</wcs:CoverageSubtype></wcs:CoverageSummary>" for name in ("dem", "utm", "colour"))}</wcs:Contents>
</wcs:Capabilities>"""


def description(name):
    dataset = gdal.Open(str(work / "coverages" / f"{name}.tif"))
    left, width, _, top, _, row_step = dataset.GetGeoTransform()
    columns, rows = dataset.RasterXSize, dataset.RasterYSize
    right, bottom = left + columns * width, top + rows * row_step
    if name == "dem":
        # MapServer gives the corner of the first cell as the origin and labels the grid as the crs
        crs, axes, grid_axes = 4326, "lat long", "lat long"
        lower, upper, origin = (bottom, left), (top, right), (top, left)
        offsets = [(0, width), (row_step, 0)]
    else:
        crs, axes, grid_axes = 32632, "E N", "i j"
        lower, upper = (left, bottom), (right, top)
        origin = (left + width / 2, top + row_step / 2)
        offsets = [(width, 0), (0, row_step)]
    srs = f"http://www.opengis.net/def/crs/EPSG/0/{crs}"
    pair = lambda numbers: f"{numbers[0]!r} {numbers[1]!r}"
    vectors = "".join(f'<gml:offsetVector srsName="{srs}">{pair(offset)}</gml:offsetVector>' for offset in offsets)
    # gdal's driver gives three bands without nil values the nodata 0, so the colours, whose fill is 0, list it
    nil = {"dem": None, "utm": -32768, "colour": 0}[name]
    nil_values = "" if nil is None else (
        '<swe:nilValues><swe:NilValues><swe:nilValue reason="http://www.opengis.net/def/nil/OGC/0/unknown">'
        f"{nil}</swe:nilValue></swe:NilValues></swe:nilValues>"
    )
    fields = "".join(
        f'<swe:field name="band{index}"><swe:Quantity>{nil_values}<swe:uom code="1"/></swe:Quantity></swe:field>'
        for index in range(1, dataset.RasterCount + 1)
    )
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<wcs:CoverageDescriptions xmlns:wcs="http://www.opengis.net/wcs/2.0" xmlns:gml="http://www.opengis.net/gml/3.2" xmlns:gmlcov="http://www.opengis.net/gmlcov/1.0" xmlns:swe="http://www.opengis.net/swe/2.0">
<wcs:CoverageDescription gml:id="{name}">
<gml:boundedBy><gml:Envelope srsName="{srs}" axisLabels="{axes}" uomLabels="m m" srsDimension="2"><gml:lowerCorner>{pair(lower)}</gml:lowerCorner><gml:upperCorner>{pair(upper)}</gml:upperCorner></gml:Envelope></gml:boundedBy>
<wcs:CoverageId>{name}</wcs:CoverageId>
<gml:domainSet><gml:RectifiedGrid gml:id="grid" dimension="2"><gml:limits><gml:GridEnvelope><gml:low>0 0</gml:low><gml:high>{columns - 1} {rows - 1}</gml:high></gml:GridEnvelope></gml:limits>
<gml:axisLabels>{grid_axes}</gml:axisLabels><gml:origin><gml:Point gml:id="origin" srsName="{srs}"><gml:pos>{pair(origin)}</gml:pos></gml:Point></gml:origin>{vectors}</gml:RectifiedGrid></gml:domainSet>
<gmlcov:rangeType><swe:DataRecord>{fields}</swe:DataRecord></gmlcov:rangeType>
<wcs:ServiceParameters><wcs:CoverageSubtype>RectifiedGridCoverage</wcs:CoverageSubtype><wcs:nativeFormat>image/tiff</wcs:nativeFormat></wcs:ServiceParameters>
</wcs:CoverageDescription></wcs:CoverageDescriptions>"""


def interval(text):
    label, numbers = text.rstrip(")").split("(")
    return label.lower(), [float(number) for number in numbers.split(",")]


def coverage(query):
    name = query["coverageid"][0]
    dataset = gdal.Open(str(work / "coverages" / f"{name}.tif"))
    left, width, _, top, _, row_step = dataset.GetGeoTransform()
    subsets = dict(interval(subset) for subset in query["subset"])
    west, east = subsets.get("long") or subsets["e"]
    south, north = subsets.get("lat") or subsets["n"]
    first_column, last_column = round((west - left) / width), round((east - left) / width)
    first_row, last_row = round((north - top) / row_step), round((south - top) / row_step)
    columns, rows = last_column - first_column, last_row - first_row
    options = {}
    size = (columns, rows)
    if "scalesize" in query:
        sizes = [int(part.split("(")[1].rstrip(")")) for part in query["scalesize"][0].split(",")]
        size = tuple(sizes)
        options = {"width": sizes[0], "height": sizes[1], "resampleAlg": "near"}
    with log_lock, open(work / "sizes.log", "a") as log:
        log.write(f"{size[0]} {size[1]}\n")
    path = f"/vsimem/coverage-{threading.get_ident()}.tif"
    gdal.Translate(path, dataset, srcWin=[first_column, first_row, columns, rows], **options)
    body = bytes(gdal.VSIGetMemFileBuffer_unsafe(path))
    gdal.Unlink(path)
    return body


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *arguments):
        pass

    def do_GET(self):
        query = {}
        for key, value in urllib.parse.parse_qsl(urllib.parse.urlsplit(self.path).query):
            query.setdefault(key.lower(), []).append(value)
        request = query["request"][0].lower()
        if request == "getcapabilities":
            body, content_type = CAPABILITIES.encode(), "text/xml"
        elif request == "describecoverage":
            body, content_type = description(query["coverageid"][0]).encode(), "text/xml"
        else:
            body, content_type = coverage(query), "image/tiff"
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
PYTHON
free_port() {
  python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])'
}
wait_for() {
  for _ in $(seq 100); do
    curl -sf "$1?SERVICE=WCS&REQUEST=GetCapabilities" >/dev/null && return
    sleep 0.1
  done
  echo "INCONCLUSIVE: no WCS server answers at $1"
  exit 1
}
port=$(free_port)
host=http://127.0.0.1:$port/wcs
python3 -I "$work/server.py" "$work" "$port" &
server_pid=$!
wait_for "$host"

for coverage in dem utm colour; do
  printf '[[layer]]\nname = "%s"\nsource = { kind = "wcs", url = "%s", coverage = "%s" }\n\n' \
    "$coverage" "$host" "$coverage" >>"$work/layers.toml"
done
: >"$work/cases.txt"
# run_case <name> <coverage> "<geoplumb run options>" "<gdal_translate options>" [gdal input]
run_case() {
  local input=${5:-"WCS:$host?SERVICE=WCS&VERSION=2.0.1&COVERAGE=$2"}
  # shellcheck disable=SC2086
  "$geoplumb" run "$work/layers.toml" "$2" $3 --format gtiff -o "$work/$1-geoplumb.tif" \
    || { echo "FAIL: geoplumb run $2 $3"; exit 1; }
  cat "$work/sizes.log" >>"$work/geoplumb-sizes.log" 2>/dev/null
  local options=()
  if [ $# -lt 5 ]; then
    options=(-oo "CACHE=$work/wcs-cache")
    # MapServer's origin is a corner, which gdal's driver takes from an option
    [ "$2" = dem ] && options+=(-oo OriginAtBoundary)
  fi
  # gdal's driver leaves out the nodata of the server's description and tiffs
  [ "$2" = utm ] && options+=(-a_nodata -32768)
  # shellcheck disable=SC2086
  gdal_translate -q "${options[@]}" $4 "$input" "$work/$1-gdal.tif" || { echo "FAIL: gdal_translate $4 $input"; exit 2; }
  : >"$work/sizes.log"
  echo "$1|geoplumb run $2 $3|gdal_translate $4" >>"$work/cases.txt"
}
run_case dem-whole dem "" ""
run_case dem-window dem "--srcwin 301,407,700,900" "-srcwin 301 407 700 900"
run_case dem-half dem "--outsize 1200,1000" "-outsize 1200 1000"
run_case dem-quarter dem "--outsize 600,500" "-outsize 600 500"
run_case utm-whole utm "" ""
run_case utm-window utm "--srcwin 1,2,1500,999" "-srcwin 1 2 1500 999"
run_case utm-half utm "--outsize 1200,1600" "-outsize 1200 1600"
run_case colour-whole colour "" ""
run_case colour-quarter colour "--outsize 600,800" "-outsize 600 800"

if [ -n "${FENESTRA_BIN:-}" ]; then
  fenestra_port=$(free_port)
  mkdir "$work/fenestra"
  gdalwarp -q -nomd -t_srs EPSG:32632 -tr 30 30 -te 330000 5130000 360000 5160000 -r bilinear -ot Float64 "$dem" "$work/fenestra/heights.tif" || exit 2
  COVERAGE_DIR=$work/fenestra "$FENESTRA_BIN" serve --host 127.0.0.1 --port "$fenestra_port" >"$work/fenestra.log" 2>&1 &
  fenestra_pid=$!
  fenestra=http://127.0.0.1:$fenestra_port/wcs
  wait_for "$fenestra"
  printf '[[layer]]\nname = "heights"\nsource = { kind = "wcs", url = "%s", coverage = "heights" }\n' "$fenestra" >>"$work/layers.toml"
  run_case fenestra-whole heights "" "" "$work/fenestra/heights.tif"
  run_case fenestra-window heights "--srcwin 100,200,600,500" "-srcwin 100 200 600 500" "$work/fenestra/heights.tif"
fi

status=0
python3 -I "$(dirname "$0")/compare_cells.py" "$work" || status=1
largest=$(sort -n "$work/geoplumb-sizes.log" | awk '{ if ($1 > w) w = $1; if ($2 > h) h = $2 } END { print w, h, NR }')
read -r widest tallest requests <<<"$largest"
if [ "$widest" -gt 512 ] || [ "$tallest" -gt 512 ]; then
  echo "RESULT requests: geoplumb asked for $widest x $tallest cells at once FAIL"
  status=1
else
  echo "RESULT requests: $requests GetCoverage requests of at most $widest x $tallest cells PASS"
fi
if [ $status -ne 0 ]; then
  echo "PROOF FAIL"
  exit 1
fi
echo PROOF PASS
