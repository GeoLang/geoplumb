#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/tile-sources.sh
# the xyz, wmts and wms sources against gdal's WMS and WMTS drivers reading the same local server. copernicus glo-30
# n46e007 in a colour ramp is cut into web mercator tiles by gdal raster tile as png (with an xyz and a tms row order),
# jpeg and webp, and into WorldCRS84Quad png tiles. a python server on 127.0.0.1 serves those files, a wmts
# GetCapabilities with a RESTful layer, a KVP layer and a WorldCRS84Quad layer, KVP GetTile requests, and wms GetMap
# requests it renders by sampling the colour ramp at each pixel centre, in EPSG:3857 and EPSG:4326. each case runs
# geoplumb run and gdal_translate (gdalwarp for one) on the same window and passes when size, geotransform, sample type
# and every cell are equal and both fetched the same set of tile or GetMap urls. outsizes between two zoom levels, where
# gdal_translate picks the coarser level and geoplumb the finer, are printed and not gated.
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features webp}
work=$(mktemp -d)
server_pid=
trap '[ -n "$server_pid" ] && kill "$server_pid"; rm -rf "$work"' EXIT
require_inputs "$dem"

cat >"$work/ramp.txt" <<'EOF'
200 20 80 30
800 90 150 60
1500 200 180 110
2500 150 110 90
3500 250 250 250
4500 120 200 255
EOF
gdaldem color-relief -q "$dem" "$work/ramp.txt" "$work/colour.tif" || exit 2
tiles=$work/tiles
mkdir -p "$tiles"
# tile <output directory> <min zoom> <max zoom> <gdal raster tile options>
tile() {
  gdal raster tile -q --webviewer none --min-zoom "$2" --max-zoom "$3" "${@:4}" "$work/colour.tif" "$tiles/$1" || exit 2
}
tile png 7 12 -f PNG --add-alpha
tile tms 7 12 -f PNG --add-alpha --convention tms
tile jpeg 8 11 -f JPEG
tile webp 8 11 -f WEBP --no-alpha
tile png4326 6 11 -f PNG --add-alpha --tiling-scheme WorldCRS84Quad

# the wms server samples these, offset a third of a pixel from the GetMap bboxes so no pixel centre lands on an edge
wms_3857_bbox="770000,5800000,900000,5930000"
wms_4326_bbox="46,7,47,8"
gdalwarp -q -overwrite -t_srs EPSG:3857 -r near -tr 31.73828125 31.73828125 \
  -te 770010.5794270833 5799989.420572917 900010.5794270833 5929989.420572917 \
  "$work/colour.tif" "$work/wms-3857.tif" || exit 2
gdalwarp -q -overwrite -t_srs EPSG:4326 -r near -tr 0.000244140625 0.000244140625 \
  -te 7.0000813802083 45.9999186197917 8.0000813802083 46.9999186197917 \
  "$work/colour.tif" "$work/wms-4326.tif" || exit 2

port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
host=http://127.0.0.1:$port

python3 -I - "$tiles/wmts.xml" "$host" <<'EOF' || exit 2
import sys
from osgeo import osr

path, host = sys.argv[1:]
web_mercator_scale = 559082264.0287178
web_mercator_corner = 20037508.3427892
crs84_scale = 279541132.0143589
pixel_12 = web_mercator_scale / 2**12 * 0.00028


def matrices(scale, zooms, corner, width):
    return "".join(
        f"<TileMatrix><ows:Identifier>{zoom}</ows:Identifier><ScaleDenominator>{scale / 2**zoom!r}</ScaleDenominator>"
        f"<TopLeftCorner>{corner}</TopLeftCorner><TileWidth>256</TileWidth><TileHeight>256</TileHeight>"
        f"<MatrixWidth>{width * 2**zoom}</MatrixWidth><MatrixHeight>{2**zoom}</MatrixHeight></TileMatrix>"
        for zoom in zooms
    )


# the RESTful layer's bbox is in the matrix set's crs, a quarter pixel past whole level 12 pixels,
# 2560 by 3584 of them inside the tiles so levels 11 and 10 halve it exactly
left, top, width, height = 544960, 369280, 2560, 3584
west = -web_mercator_corner + (left + 0.25) * pixel_12
east = -web_mercator_corner + (left + width + 0.25) * pixel_12
north = web_mercator_corner - (top + 0.25) * pixel_12
south = web_mercator_corner - (top + height + 0.25) * pixel_12
limits = "".join(
    f"<TileMatrixLimits><TileMatrix>{zoom}</TileMatrix><MinTileRow>{(top >> (20 - zoom)) - 1}</MinTileRow>"
    f"<MaxTileRow>{((top + height) >> (20 - zoom)) + 1}</MaxTileRow><MinTileCol>{(left >> (20 - zoom)) - 1}</MinTileCol>"
    f"<MaxTileCol>{((left + width) >> (20 - zoom)) + 1}</MaxTileCol></TileMatrixLimits>"
    for zoom in range(7, 13)
)
style = '<Style isDefault="true"><ows:Identifier>default</ows:Identifier></Style>'
lonlat = "<ows:WGS84BoundingBox><ows:LowerCorner>7.1 46.1</ows:LowerCorner><ows:UpperCorner>7.9 46.9</ows:UpperCorner></ows:WGS84BoundingBox>"
document = f"""<?xml version="1.0" encoding="UTF-8"?>
<Capabilities xmlns="http://www.opengis.net/wmts/1.0" xmlns:ows="http://www.opengis.net/ows/1.1" xmlns:xlink="http://www.w3.org/1999/xlink" version="1.0.0">
<ows:OperationsMetadata><ows:Operation name="GetTile"><ows:DCP><ows:HTTP><ows:Get xlink:href="{host}/kvp?">
<ows:Constraint name="GetEncoding"><ows:AllowedValues><ows:Value>KVP</ows:Value></ows:AllowedValues></ows:Constraint>
</ows:Get></ows:HTTP></ows:DCP></ows:Operation></ows:OperationsMetadata>
<Contents>
<Layer><ows:Identifier>dem</ows:Identifier>{lonlat}
<ows:BoundingBox crs="urn:ogc:def:crs:EPSG::3857"><ows:LowerCorner>{west!r} {south!r}</ows:LowerCorner><ows:UpperCorner>{east!r} {north!r}</ows:UpperCorner></ows:BoundingBox>
{style}<Format>image/png</Format>
<TileMatrixSetLink><TileMatrixSet>WebMercatorQuad</TileMatrixSet><TileMatrixSetLimits>{limits}</TileMatrixSetLimits></TileMatrixSetLink>
<ResourceURL format="image/png" resourceType="tile" template="{host}/png/{{TileMatrix}}/{{TileCol}}/{{TileRow}}.png"/></Layer>
<Layer><ows:Identifier>dem_kvp</ows:Identifier>{lonlat}{style}<Format>image/jpeg</Format><Format>image/png</Format>
<TileMatrixSetLink><TileMatrixSet>WebMercatorQuad</TileMatrixSet></TileMatrixSetLink></Layer>
<Layer><ows:Identifier>dem_crs84</ows:Identifier>{lonlat}{style}<Format>image/png</Format>
<TileMatrixSetLink><TileMatrixSet>WorldCRS84Quad</TileMatrixSet></TileMatrixSetLink>
<ResourceURL format="image/png" resourceType="tile" template="{host}/png4326/{{TileMatrix}}/{{TileCol}}/{{TileRow}}.png"/></Layer>
<TileMatrixSet><ows:Identifier>WebMercatorQuad</ows:Identifier><ows:SupportedCRS>urn:ogc:def:crs:EPSG::3857</ows:SupportedCRS>
{matrices(web_mercator_scale, range(13), f"-{web_mercator_corner} {web_mercator_corner}", 1)}</TileMatrixSet>
<TileMatrixSet><ows:Identifier>WorldCRS84Quad</ows:Identifier><ows:SupportedCRS>urn:ogc:def:crs:EPSG::4326</ows:SupportedCRS>
{matrices(crs84_scale, range(12), "90 -180", 2)}</TileMatrixSet>
</Contents></Capabilities>
"""
open(path, "w").write(document)
EOF

cat >"$work/server.py" <<'EOF'
import sys
import threading
import urllib.parse
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, port = Path(sys.argv[1]), int(sys.argv[2])
log_lock = threading.Lock()


def loaded(path):
    dataset = gdal.Open(str(path))
    origin_x, pixel_x, _, origin_y, _, pixel_y = dataset.GetGeoTransform()
    return dataset.ReadAsArray(), origin_x, pixel_x, origin_y, -pixel_y


maps = {"EPSG:3857": loaded(work / "wms-3857.tif"), "EPSG:4326": loaded(work / "wms-4326.tif")}


def get_map(query):
    crs = query.get("crs", query.get("srs"))
    pixels, origin_x, pixel_x, origin_y, pixel_y = maps[crs]
    corners = [float(number) for number in query["bbox"].split(",")]
    if query["version"] == "1.3.0" and crs == "EPSG:4326":
        corners = [corners[1], corners[0], corners[3], corners[2]]
    min_x, min_y, max_x, max_y = corners
    width, height = int(query["width"]), int(query["height"])
    columns = numpy.floor((min_x + (numpy.arange(width) + 0.5) * (max_x - min_x) / width - origin_x) / pixel_x).astype(int)
    rows = numpy.floor((origin_y - (max_y - (numpy.arange(height) + 0.5) * (max_y - min_y) / height)) / pixel_y).astype(int)
    inside = numpy.outer((rows >= 0) & (rows < pixels.shape[1]), (columns >= 0) & (columns < pixels.shape[2]))
    sampled = pixels[:, rows.clip(0, pixels.shape[1] - 1)][:, :, columns.clip(0, pixels.shape[2] - 1)]
    transparent = query.get("transparent") == "TRUE"
    image = numpy.zeros((4 if transparent else 3, height, width), numpy.uint8)
    image[:3] = numpy.where(inside, sampled, 0)
    if transparent:
        image[3] = numpy.where(inside, 255, 0)
    driver = {"image/png": "PNG", "image/jpeg": "JPEG"}[query["format"]]
    memory = gdal.GetDriverByName("MEM").Create("", width, height, len(image), gdal.GDT_Byte)
    memory.WriteArray(image)
    path = f"/vsimem/getmap-{threading.get_ident()}"
    gdal.GetDriverByName(driver).CreateCopy(path, memory)
    body = bytes(gdal.VSIGetMemFileBuffer_unsafe(path))
    gdal.Unlink(path)
    return body, query["format"]


class Handler(SimpleHTTPRequestHandler):
    def __init__(self, *arguments, **keywords):
        super().__init__(*arguments, directory=str(work / "tiles"), **keywords)

    def log_message(self, *arguments):
        pass

    def send_body(self, body, content_type):
        self.send_response(200)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        with log_lock, open(work / "requests.log", "a") as log:
            log.write(self.path + "\n")
        url = urllib.parse.urlsplit(self.path)
        query = {key.lower(): value for key, value in urllib.parse.parse_qsl(url.query, keep_blank_values=True)}
        if url.path == "/wms":
            return self.send_body(*get_map(query))
        if url.path == "/kvp":
            tile = work / "tiles" / "png" / query["tilematrix"] / query["tilecol"] / f"{query['tilerow']}.png"
            if not tile.is_file():
                return self.send_error(404)
            return self.send_body(tile.read_bytes(), "image/png")
        return super().do_GET()


ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()
EOF
python3 -I "$work/server.py" "$work" "$port" &
server_pid=$!
for _ in $(seq 100); do
  curl -sf "$host/wmts.xml" >/dev/null && break
  sleep 0.1
done
curl -sf "$host/wmts.xml" >/dev/null || { echo "INCONCLUSIVE: the local tile server did not start"; exit 1; }

world=20037508.342789244
xyz_xml() {
  # xyz_xml <name> <directory> <extension> <max zoom> <bands> <y origin>
  local row='${y}'
  cat >"$work/$1.xml" <<EOF
<GDAL_WMS>
  <Service name="TMS"><ServerUrl>$host/$2/\${z}/\${x}/$row.$3</ServerUrl></Service>
  <DataWindow>
    <UpperLeftX>-$world</UpperLeftX><UpperLeftY>$world</UpperLeftY>
    <LowerRightX>$world</LowerRightX><LowerRightY>-$world</LowerRightY>
    <TileLevel>$4</TileLevel><TileCountX>1</TileCountX><TileCountY>1</TileCountY><YOrigin>$6</YOrigin>
  </DataWindow>
  <Projection>EPSG:3857</Projection>
  <BlockSizeX>256</BlockSizeX><BlockSizeY>256</BlockSizeY>
  <BandsCount>$5</BandsCount>
  <ZeroBlockHttpCodes>204,404</ZeroBlockHttpCodes>
</GDAL_WMS>
EOF
}
xyz_xml xyz-png png png 12 4 top
xyz_xml xyz-tms tms png 12 4 bottom
xyz_xml xyz-jpeg jpeg jpg 11 3 top
xyz_xml xyz-webp webp webp 11 3 top

wms_3857="$host/wms?SERVICE=WMS&VERSION=1.1.1&REQUEST=GetMap&LAYERS=dem&SRS=EPSG:3857&BBOX=$wms_3857_bbox&FORMAT=image/png&TRANSPARENT=TRUE"
wms_4326="$host/wms?SERVICE=WMS&VERSION=1.3.0&REQUEST=GetMap&LAYERS=dem&CRS=EPSG:4326&BBOX=$wms_4326_bbox&FORMAT=image/jpeg"
cat >"$work/layers.toml" <<EOF
[[layer]]
name = "xyz_png"
source = { kind = "xyz_tiles", url = "$host/png/{z}/{x}/{y}.png", max_zoom = 12, bands = 4 }

[[layer]]
name = "xyz_tms"
source = { kind = "xyz_tiles", url = "$host/tms/{z}/{x}/{-y}.png", max_zoom = 12, bands = 4 }

[[layer]]
name = "xyz_jpeg"
source = { kind = "xyz_tiles", url = "$host/jpeg/{z}/{x}/{y}.jpg", max_zoom = 11 }

[[layer]]
name = "xyz_webp"
source = { kind = "xyz_tiles", url = "$host/webp/{z}/{x}/{y}.webp", max_zoom = 11 }

[[layer]]
name = "wmts_rest"
source = { kind = "wmts", url = "$host/wmts.xml", layer = "dem" }

[[layer]]
name = "wmts_kvp"
source = { kind = "wmts", url = "$host/wmts.xml", layer = "dem_kvp", tile_matrix_set = "WebMercatorQuad", style = "default" }

[[layer]]
name = "wmts_crs84"
source = { kind = "wmts", url = "$host/wmts.xml", layer = "dem_crs84" }

[[layer]]
name = "wms_3857"
source = { kind = "wms", url = "$wms_3857" }

[[layer]]
name = "wms_4326"
source = { kind = "wms", url = "$wms_4326" }
EOF

# a zoom 12 window inside the tiles, 2048 pixels square from pixel 545024, 369920, which zooms 11 and 10 halve exactly
pixel_12=$(python3 -I -c "print(repr(2 * $world / 2**20))")
window=$(python3 -I -c "
x, y, p = 545024, 369920, $pixel_12
print(repr(-$world + x * p), repr($world - (y + 2048) * p), repr(-$world + (x + 2048) * p), repr($world - y * p))")
read -r west south east north <<<"$window"
bbox="$west,$south,$east,$north"
projwin="$west $north $east $south"
xyz_srcwin="545024,369920,2048,2048"

: >"$work/cases.txt"
# run_case <name> <gate|measure> <same|covers> <layer> <gdal input> "<geoplumb run options>" <gdal program> "<gdal options>"
# same: both fetch the same urls. covers: geoplumb's urls include gdal's, since geoplumb's chunks start at the
# dataset origin and a wmts layer's origin, or a warp's source window, need not fall on a tile edge
run_case() {
  local name=$1 gate=$2 urls=$3 layer=$4 input=$5 ours=$6 program=$7 theirs=$8
  : >"$work/requests.log"
  # shellcheck disable=SC2086
  "$geoplumb" run "$work/layers.toml" "$layer" $ours --format gtiff -o "$work/$name-geoplumb.tif" \
    || { echo "FAIL: geoplumb run $layer $ours"; exit 1; }
  mv "$work/requests.log" "$work/$name-geoplumb.log"
  : >"$work/requests.log"
  # shellcheck disable=SC2086
  $program -q $theirs "$input" "$work/$name-gdal.tif" || { echo "FAIL: $program $theirs $input"; exit 2; }
  mv "$work/requests.log" "$work/$name-gdal.log"
  echo "$name|$gate|$urls|geoplumb run $layer $ours|$program $theirs" >>"$work/cases.txt"
}

run_case xyz-png-zoom12 gate same xyz_png "$work/xyz-png.xml" "--bbox $bbox" gdal_translate "-projwin $projwin"
run_case xyz-png-zoom11 gate same xyz_png "$work/xyz-png.xml" "--srcwin $xyz_srcwin --outsize 50%,50%" gdal_translate "-srcwin ${xyz_srcwin//,/ } -outsize 50% 50%"
run_case xyz-png-zoom10 gate same xyz_png "$work/xyz-png.xml" "--srcwin $xyz_srcwin --outsize 25%,25%" gdal_translate "-srcwin ${xyz_srcwin//,/ } -outsize 25% 25%"
run_case xyz-png-between-zooms measure same xyz_png "$work/xyz-png.xml" "--srcwin $xyz_srcwin --outsize 60%,60%" gdal_translate "-srcwin ${xyz_srcwin//,/ } -outsize 60% 60%"
run_case xyz-tms-rows gate same xyz_tms "$work/xyz-tms.xml" "--bbox $bbox" gdal_translate "-projwin $projwin"
run_case xyz-jpeg gate same xyz_jpeg "$work/xyz-jpeg.xml" "--srcwin 272512,184960,1024,1024" gdal_translate "-srcwin 272512 184960 1024 1024"
run_case xyz-webp gate same xyz_webp "$work/xyz-webp.xml" "--srcwin 272512,184960,1024,1024" gdal_translate "-srcwin 272512 184960 1024 1024"
run_case xyz-warp-4326 gate covers xyz_png "$work/xyz-png.xml" "--crs EPSG:4326 --resolution 0.0005 --bbox 7.2,46.2,7.7,46.7 --resampling near" gdalwarp "-t_srs EPSG:4326 -te 7.2 46.2 7.7 46.7 -tr 0.0005 0.0005 -r near"
run_case wmts-rest-full gate covers wmts_rest "WMTS:$host/wmts.xml,layer=dem" "--srcwin 448,384,2048,2048" gdal_translate "-srcwin 448 384 2048 2048"
run_case wmts-rest-zoom11 gate same wmts_rest "WMTS:$host/wmts.xml,layer=dem" "--outsize 50%,50%" gdal_translate "-outsize 50% 50%"
run_case wmts-rest-zoom10 gate same wmts_rest "WMTS:$host/wmts.xml,layer=dem" "--outsize 25%,25%" gdal_translate "-outsize 25% 25%"
run_case wmts-kvp-full gate covers wmts_kvp "WMTS:$host/wmts.xml,layer=dem_kvp" "--srcwin 300,500,1500,1200" gdal_translate "-srcwin 300 500 1500 1200"
run_case wmts-kvp-zoom11 gate covers wmts_kvp "WMTS:$host/wmts.xml,layer=dem_kvp" "--srcwin 300,500,1500,1200 --outsize 50%,50%" gdal_translate "-srcwin 300 500 1500 1200 -outsize 50% 50%"
run_case wmts-crs84-full gate covers wmts_crs84 "WMTS:$host/wmts.xml,layer=dem_crs84" "--srcwin 200,300,1600,1600" gdal_translate "-srcwin 200 300 1600 1600"
run_case wmts-crs84-zoom10 gate covers wmts_crs84 "WMTS:$host/wmts.xml,layer=dem_crs84" "--srcwin 200,300,1600,1600 --outsize 50%,50%" gdal_translate "-srcwin 200 300 1600 1600 -outsize 50% 50%"
run_case wms-3857-whole gate same wms_3857 "WMS:$wms_3857" "--outsize 2048,2048" gdal_translate "-outsize 2048 2048"
run_case wms-3857-quarter gate same wms_3857 "WMS:$wms_3857" "--bbox 770000,5865000,835000,5930000 --outsize 2048,2048" gdal_translate "-projwin 770000 5930000 835000 5865000 -outsize 2048 2048"
run_case wms-4326-whole gate same wms_4326 "WMS:$wms_4326" "--outsize 1024,1024" gdal_translate "-outsize 1024 1024"
run_case wms-4326-window gate same wms_4326 "WMS:$wms_4326" "--bbox 7.25,46.5,7.5,46.75 --outsize 512,512" gdal_translate "-projwin 7.25 46.75 7.5 46.5 -outsize 512 512"

python3 -I - "$work" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []


def fetched(name, side):
    # the capabilities document is not a tile, and gdal's WMTS driver reads it once per open
    lines = (work / f"{name}-{side}.log").read_text().splitlines()
    return {line for line in lines if not line.endswith("wmts.xml")}


for line in (work / "cases.txt").read_text().splitlines():
    name, gate, urls, ours_command, theirs_command = line.split("|")
    ours, theirs = gdal.Open(str(work / f"{name}-geoplumb.tif")), gdal.Open(str(work / f"{name}-gdal.tif"))
    problems = []
    if (ours.RasterXSize, ours.RasterYSize, ours.RasterCount) != (theirs.RasterXSize, theirs.RasterYSize, theirs.RasterCount):
        problems.append(f"size {ours.RasterXSize}x{ours.RasterYSize}x{ours.RasterCount} against "
                        f"{theirs.RasterXSize}x{theirs.RasterYSize}x{theirs.RasterCount}")
    ours_transform, theirs_transform = ours.GetGeoTransform(), theirs.GetGeoTransform()
    if any(abs(a - b) > 1e-9 * max(abs(a), abs(b), 1) for a, b in zip(ours_transform, theirs_transform)):
        problems.append(f"geotransform {ours_transform} against {theirs_transform}")
    cells = 0
    if not problems:
        for index in range(1, ours.RasterCount + 1):
            a, b = ours.GetRasterBand(index), theirs.GetRasterBand(index)
            if a.DataType != b.DataType:
                problems.append(f"band {index} is {gdal.GetDataTypeName(a.DataType)}, gdal's {gdal.GetDataTypeName(b.DataType)}")
                continue
            x, y = a.ReadAsArray().astype(int), b.ReadAsArray().astype(int)
            cells += x.size
            if (x != y).any():
                difference = numpy.abs(x - y)[x != y]
                problems.append(f"band {index}: {int((x != y).sum())} of {x.size} cells differ, max {difference.max()}")
    ours_urls, theirs_urls = fetched(name, "geoplumb"), fetched(name, "gdal")
    fetches = f"the same {len(ours_urls)} urls fetched"
    if urls == "covers" and ours_urls > theirs_urls:
        fetches = f"geoplumb fetched gdal's {len(theirs_urls)} urls and {len(ours_urls - theirs_urls)} more"
    elif ours_urls != theirs_urls:
        problems.append(f"{len(ours_urls - theirs_urls)} urls only geoplumb fetched, "
                        f"{len(theirs_urls - ours_urls)} only gdal, e.g. {sorted(ours_urls ^ theirs_urls)[:2]}")
    verdict = "PASS" if not problems else ("FAIL" if gate == "gate" else "MEASURED")
    summary = "; ".join(problems) if problems else f"{cells} cells in {ours.RasterCount} bands equal, {fetches}"
    print(f"RESULT {name}: {ours_command} against {theirs_command}: {summary} {verdict}")
    if problems and gate == "gate":
        failures.append(name)
sys.exit(1 if failures else 0)
EOF
status=$?

if [ $status -ne 0 ]; then
  echo "PROOF FAIL"
  exit 1
fi
echo PROOF PASS
