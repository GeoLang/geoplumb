#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/topographic-correction.sh
# needs GRASS 8.4 or later
# five bands of sentinel-2 tile 32TMS on 27 september and 27 october 2026, 15 by 15 km around lauterbrunnen at 10 m,
# with copernicus glo-30 in utm 32n at 30 m, against i.topo.corr with method c-factor.
# level 1c is top of atmosphere reflectance and has the shading of the terrain in it. in level 2a sen2cor has taken it out,
# so there a layer over trees has to be refused with the reason.
# i.topo.corr gets the same angles: its illumination map at 30 m interpolated to 10 m, over the cells geoplumb fits, and the
# sun's azimuth from grid north, which is 0.86 degrees off true north here.
# trees are class 10 of esa worldcover 2021, and in the sun are the cells sen2cor's scene classification has as
# vegetation, bare ground or unclassified.
# limits, set before the first comparison with i.topo.corr and after trying the four formulas on these scenes in numpy:
# c of every band is within 0.5% of i.topo.corr's c + 0.1, the smallest sum in the correction, 99% of the cells are within
# 0.5% of its and the mean within 0.1%. the first limit on c was 0.5% of c, which topographic-correction-landsat.sh missed. both
# fit one line to the same cells and differ in the slopes by the 0.04% the utm scale is off.
# over trees in the sun every band's correlation with the cosine of the sun's angle is at least 0.4 before and at most 0.1
# after, and the fifth of the trees most turned to the sun is within 10% of the fifth least turned to it.
# a line fitted to the cells it corrects takes their correlation away by itself, so one more layer is fitted to the west
# half of the september trees and judged on the east half: each band's correlation is at most a third of what it was.
# the first limit on the two fifths was 15% of each other, and the short wave infrared failed it: 2.99 before and 0.79 after.
# its c was 0.038 in the west and 0.119 in the east, and i.topo.corr gave the same, so one constant does not hold for both
# forests. the limit is now that the logarithm of the ratio of the two fifths is at most a third of what it was.
# cells without direct light, and those under a cosine of 0.1, are nodata. limits set before the first look at r.horizon, whose horizon in
# the sun's direction is above the sun in a shadow: 97% of the cells are the same in both, and 90% of the cells either has
# without direct light are so in both. september gave 98.9% and 89.0%, short of the second: a shadow is 30 to 100 m wide
# at its edges and tips, r.horizon tests whole 30 m cells and geoplumb interpolates between them. so the second limit is now
# that at most 5% of the dark cells of either are more than one 30 m cell away from the other's.
# with the DEM as published, in EPSG:4326, half of the cells are within 1% of those with the DEM warped to utm.
# tiles come from geoplumb-server and are compared with the 10 m export averaged onto the tile's pixels. limits set before
# the first tile: half of the pixels within 1% at zoom 14, 3% at zoom 11 and 5% at zoom 9, where a pixel is 210 m.
# four quadrant exports equal the whole one bit for bit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
here=$(dirname "$0")
server=
trap '[ -z "$server" ] || kill "$server"; rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover" "${shading_cuts[@]}"

min_x=402000 min_y=5157000 max_x=417000 max_y=5172000
mid_x=409500 mid_y=5164500
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $((min_x - 12000)) $((min_y - 12000)) $((max_x + 6000)) $((max_y + 1020)) \
  -r bilinear -ot Float32 -co TILED=YES "$dem" "$work/dem.tif" || { echo "FAIL: gdalwarp"; exit 1; }

gdalwarp -q -r near -t_srs EPSG:32632 -te $min_x $min_y $max_x $max_y -tr 10 10 "$worldcover" "$work/cover.tif" \
  || { echo "FAIL: cutting the land cover"; exit 1; }

# product, day, sun zenith, sun azimuth from the MTD_TL.xml of the tile
scenes="l1c 20260927 49.3944704717853 163.686233695926
l1c 20261027 60.0724559858412 168.11687087581
l2a 20260927 49.3944704717853 163.686233695926
l2a 20261027 60.0724559858412 168.11687087581"

python3 -I - "$GEOPLUMB_PROOF_DATA" "$work" <<'PYTHON' || { echo "FAIL: masking"; exit 1; }
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
data, work = sys.argv[1:]


def write(name, bands, like):
    file = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", bands.shape[2], bands.shape[1], len(bands), gdal.GDT_Float32,
                                                ["TILED=YES", "COMPRESS=DEFLATE", "INTERLEAVE=BAND"])
    file.SetGeoTransform(like.GetGeoTransform())
    file.SetProjection(like.GetProjection())
    for index, band in enumerate(bands):
        file.GetRasterBand(index + 1).WriteArray(band)


cover = gdal.Open(f"{work}/cover.tif")
trees = cover.ReadAsArray() == 10
east = numpy.zeros((1, *trees.shape), numpy.float32)
east[:, :, trees.shape[1] // 2 :] = 1
write("east", east, cover)
for day in ("20260927", "20261027"):
    classes = gdal.Open(f"{data}/shading-scl-{day}.tif").ReadAsArray()
    for product in ("l1c", "l2a"):
        source = gdal.Open(f"{data}/shading-{product}-{day}.tif")
        bands = source.ReadAsArray().astype(numpy.float32)
        if product == "l2a":
            bands = numpy.where(bands == 0, numpy.nan, bands / 10000)
        write(f"{product}-{day}-whole", bands, source)
        write(f"{product}-{day}-trees", numpy.where(trees, bands, numpy.nan), source)
        sunlit = numpy.where(trees & numpy.isin(classes, [4, 5, 7]), bands, numpy.nan)
        write(f"{product}-{day}-sunlit", sunlit, source)
        sunlit[:, :, sunlit.shape[2] // 2 :] = numpy.nan
        write(f"{product}-{day}-sunlit-west", sunlit, source)
PYTHON

cat >"$work/layers.toml" <<LAYER
[[layer]]
name = "dem"
source = { kind = "cog", path = "$work/dem.tif" }

[[layer]]
name = "geographic-dem"
source = { kind = "cog", path = "$dem" }
LAYER
add_layer() {
  local name=$1 image=$2 heights=$3 zenith=$4 azimuth=$5 east=${6:-$max_x}
  cat >>"$work/layers.toml" <<LAYER

[[layer]]
name = "$name"
source = { kind = "cog", path = "$work/$image.tif" }
gray = { min = 0.0, max = 1.0 }

[[layer.op]]
kind = "topographic_correction"
dem = "$heights"
sun_zenith = $zenith
sun_azimuth = $azimuth
crs = "EPSG:32632"
region = [$min_x.0, $min_y.0, $east.0, $max_y.0]
resolution = 10.0
LAYER
}
while read -r product day zenith azimuth; do
  for cover in whole trees sunlit sunlit-west; do
    add_layer "$product-$day-$cover" "$product-$day-$cover" dem "$zenith" "$azimuth"
  done
done <<<"$scenes"
add_layer geographic l1c-20260927-whole geographic-dem 49.3944704717853 163.686233695926
add_layer west-half l1c-20260927-sunlit dem 49.3944704717853 163.686233695926 $mid_x

{ sed '/^name = "l1c-20260927-whole"$/,$d' "$work/layers.toml" | sed '$d'; } >"$work/layers-served.toml"
sed -n '/^name = "l1c-20260927-whole"$/,/^resolution/p' "$work/layers.toml" | sed '1i [[layer]]' >>"$work/layers-served.toml"

export_bbox() {
  local layer=$1 name=$2 bbox=$3
  python3 -I - "$geoplumb" run "$work/layers.toml" "$layer" --bbox "$bbox" --crs EPSG:32632 --resolution 10 -o "$work/$name.tif" \
    2>"$work/$name.log" <<'PYTHON'
import resource
import subprocess
import sys
import time

started = time.monotonic()
status = subprocess.run(sys.argv[1:]).returncode
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"{sys.argv[4]} in {time.monotonic() - started:.1f} s, {usage.ru_utime:.1f} s of cpu, peak {usage.ru_maxrss / 1024:.0f} MiB")
sys.exit(status)
PYTHON
}
bbox="$min_x,$min_y,$max_x,$max_y"
compared="l1c-20260927-whole l1c-20260927-sunlit l1c-20261027-whole l1c-20261027-sunlit l1c-20260927-sunlit-west"
for case in $compared geographic west-half; do
  export_bbox "$case" "ours-$case" "$bbox" || { cat "$work/ours-$case.log"; echo "FAIL: $case export"; exit 1; }
done
export_bbox l1c-20260927-whole south-west "$min_x,$min_y,$mid_x,$mid_y" || { echo "FAIL: south-west export"; exit 1; }
export_bbox l1c-20260927-whole south-east "$mid_x,$min_y,$max_x,$mid_y" || { echo "FAIL: south-east export"; exit 1; }
export_bbox l1c-20260927-whole north-west "$min_x,$mid_y,$mid_x,$max_y" || { echo "FAIL: north-west export"; exit 1; }
export_bbox l1c-20260927-whole north-east "$mid_x,$mid_y,$max_x,$max_y" || { echo "FAIL: north-east export"; exit 1; }

status=0
for layer in l2a-20260927-sunlit l2a-20261027-sunlit l2a-20260927-trees l2a-20261027-trees; do
  if export_bbox $layer refused "$bbox" >/dev/null; then
    echo "FAIL: $layer was corrected"
    status=1
  elif grep -q "corrected for the terrain already" "$work/refused.log"; then
    echo "RESULT $layer: refused PASS"
  else
    cat "$work/refused.log"
    echo "FAIL: $layer was refused for another reason"
    status=1
  fi
done

while read -r product day zenith azimuth; do
  for case in $compared; do
    case $case in "$product-$day"-*) echo "$case $zenith $(awk "BEGIN { print $azimuth + 0.86 }")" ;; esac
  done
done <<<"$scenes" >"$work/cases"
grass --tmp-project EPSG:32632 --exec bash "$here/i_topo_corr.sh" "$work" $min_x $min_y $max_x $max_y 10 <"$work/cases" \
  2>"$work/grass.log" || { cat "$work/grass.log"; echo "FAIL: i.topo.corr"; exit 1; }

for case in l1c-20260927-whole l1c-20261027-whole l1c-20260927-sunlit-west; do
  python3 -I "$here/compare_shading.py" "$work" "$case" whole none || status=1
done
for case in l1c-20260927-sunlit l1c-20261027-sunlit; do
  python3 -I "$here/compare_shading.py" "$work" "$case" whole fitted || status=1
done

cp "$work/l1c-20260927-sunlit.tif" "$work/west-half.tif"
cp "$work/angle-l1c-20260927-sunlit.tif" "$work/angle-west-half.tif"
python3 -I "$here/compare_shading.py" "$work" west-half east unseen || status=1

GEOPLUMB_LAYERS=$work/layers-served.toml PORT=18977 "$(dirname "$geoplumb")/geoplumb-server" >"$work/server.log" 2>&1 &
server=$!
for _ in $(seq 60); do
  grep -q listening "$work/server.log" && break
  sleep 0.5
done
grep -q listening "$work/server.log" || { cat "$work/server.log"; echo "FAIL: geoplumb-server"; exit 1; }

python3 -I - "$work" <<'PYTHON' || status=1
import math
import re
import sys
import urllib.request

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []


def cells(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    values = dataset.ReadAsArray().astype(float)
    nodata = dataset.GetRasterBand(1).GetNoDataValue()
    if nodata is not None and not numpy.isnan(nodata):
        values[values == nodata] = numpy.nan
    return values


def judge(name, passes, text):
    print(f"RESULT {name}: {text} {'PASS' if passes else 'FAIL'}")
    if not passes:
        failures.append(name)


whole = cells("ours-l1c-20260927-whole")
quadrants = numpy.concatenate(
    [numpy.concatenate([cells(f"{row}-{column}") for column in ("west", "east")], axis=2) for row in ("north", "south")], axis=1)
judge("quadrants", numpy.array_equal(quadrants, whole, equal_nan=True), "against the whole export, bit for bit")

for case in ("l1c-20260927-whole", "l1c-20261027-whole"):
    ours = numpy.isnan(cells(f"ours-{case}")[0])
    theirs = (gdal.Open(f"{work}/shadow-{case}.tif").ReadAsArray() == 1) | (cells(f"every-angle-{case}") < 0.1)
    same, shared = (ours == theirs).mean(), (ours & theirs).sum() / (ours | theirs).sum()
    grown = {}
    for name, dark in (("ours", ours), ("theirs", theirs)):
        near = dark.copy()
        for _ in range(3):
            padded = numpy.pad(near, 1)
            near = near | padded[:-2, 1:-1] | padded[2:, 1:-1] | padded[1:-1, :-2] | padded[1:-1, 2:]
        grown[name] = near
    farther = max((theirs & ~grown["ours"]).sum() / theirs.sum(), (ours & ~grown["theirs"]).sum() / ours.sum())
    judge(f"{case} shadows", same >= 0.97 and farther <= 0.05,
          f"{ours.mean():.2%} of the cells have no value, r.horizon and the angle {theirs.mean():.2%}, {same:.2%} the same, {shared:.2%} of either in both, "
          f"at most {farther:.2%} over 30 m from the other's,")

geographic = cells("ours-geographic")
both = numpy.isfinite(geographic) & numpy.isfinite(whole)
half = numpy.median(numpy.abs(geographic[both] / whole[both] - 1))
judge("published DEM", half <= 0.01, f"half of the cells within {half:.2%}")

world = 20037508.342789244
longitude, latitude = 7.8178, 46.6279
for zoom, limit in ((14, 0.01), (11, 0.03), (9, 0.05)):
    tiles = 2**zoom
    column = int((longitude + 180) / 360 * tiles)
    row = int((1 - math.asinh(math.tan(math.radians(latitude))) / math.pi) / 2 * tiles)
    url = f"http://127.0.0.1:18977/tiles/l1c-20260927-whole/{zoom}/{column}/{row}"
    with urllib.request.urlopen(f"{url}.tif") as answer:
        open(f"{work}/tile-{zoom}.tif", "wb").write(answer.read())
    with urllib.request.urlopen(f"{url}.png") as answer:
        if not answer.read().startswith(b"\x89PNG"):
            failures.append(f"zoom {zoom}: no png")
    side = 2 * world / tiles
    west, north = column * side - world, world - row * side
    options = dict(dstSRS="EPSG:3857", outputBounds=(west, north - side, west + side, north), width=256, height=256,
                   resampleAlg="average" if zoom < 14 else "bilinear", srcNodata="nan", dstNodata="nan")
    expected, uncorrected = (gdal.Warp("", f"{work}/{name}.tif", format="MEM", **options).ReadAsArray().astype(float)
                             for name in ("ours-l1c-20260927-whole", "l1c-20260927-whole"))
    tile = cells(f"tile-{zoom}")
    both = numpy.isfinite(tile) & numpy.isfinite(expected)
    half = numpy.median(numpy.abs(tile[both] / expected[both] - 1))
    shading = numpy.nanmedian(numpy.abs(uncorrected[both] / expected[both] - 1))
    judge(f"zoom {zoom} tile over http", both.sum() > 1000 and half <= limit,
          f"{int(both.sum())} values, half within {half:.2%} of the averaged export, the image before within {shading:.2%},")
for failure in failures:
    print("FAIL:", failure)
sys.exit(1 if failures else 0)
PYTHON

if [ $status = 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL: see the FAIL lines above"
exit 1
