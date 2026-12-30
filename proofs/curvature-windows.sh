#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/curvature-windows.sh
# runs profile_curvature and tangential_curvature layers with a distance against GRASS r.param.scale on copernicus
# glo-30 warped to utm 32n at 30 m, 1000 x 1000 cells, whole and with holes of nodata, with windows of 3, 11 and 31
# cells a side.
# thresholds, fixed before the first run:
# r.param.scale's profc is the profile curvature. its crosc is taken in the plane across the slope, so the tangential
# curvature is crosc times the cosine of its slope;
# every cell steeper than a gradient of 0.001 agrees within 1e-9 per metre. GRASS solves six equations with sums of
# fourth powers of up to 450 m by lu decomposition, which leaves fewer digits than r.slope.aspect has;
# the nodata cells are GRASS's, a window with a missing cell, and the cells without a direction;
# a window of 11 cells has a smaller spread of curvatures than one of 3, so the distance is used;
# a window off the chunk grid equals the same cells of the whole layer in every bit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te 360000 5140000 390000 5170000 -r bilinear "$dem" "$work/utm.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
python3 -I - "$work" <<'EOF' || { echo "FAIL: cutting the holes"; exit 1; }
import sys

from osgeo import gdal

gdal.UseExceptions()
copy = gdal.GetDriverByName("GTiff").CreateCopy(f"{sys.argv[1]}/holes.tif", gdal.Open(f"{sys.argv[1]}/utm.tif"))
band = copy.GetRasterBand(1)
heights = band.ReadAsArray()
heights[500, 500] = -9999
heights[600:650, 100:180] = -9999
band.SetNoDataValue(-9999)
band.WriteArray(heights)
copy.FlushCache()
EOF

cat >"$work/grass.sh" <<'EOF'
set -e
work=$1 raster=$2 size=$3
r.in.gdal --quiet input="$work/$raster.tif" output=dem
g.region raster=dem
for method in profc crosc slope; do
  (
    r.param.scale --quiet input=dem output=$method size=$size method=$method
    r.out.gdal --quiet -c -f input=$method output="$work/$raster.$size.$method.tif" type=Float64 nodata=nan
  ) &
done
wait
EOF

run_layer() {
  # name of the output, raster, kind, distance in metres, further arguments of geoplumb run
  local name=$1 raster=$2 kind=$3 distance=$4
  shift 4
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "bends"
source = { kind = "cog", path = "$work/$raster.tif" }
gray = { min = -0.01, max = 0.01 }

[[layer.op]]
kind = "${kind}_curvature"
distance_metres = $distance.0
TOML
  "$geoplumb" run "$work/$name.toml" bends "$@" -o "$work/$name.tif" >"$work/$name.log" 2>&1 \
    || { cat "$work/$name.log"; echo "FAIL: geoplumb run for $name"; exit 1; }
}

cases="utm:3 utm:11 utm:31 holes:11"
for case in $cases; do
  raster=${case%:*} size=${case#*:}
  start=$SECONDS
  grass --tmp-project "$work/utm.tif" --exec bash "$work/grass.sh" "$work" "$raster" "$size" >"$work/grass.log" 2>&1 \
    || { cat "$work/grass.log"; echo "FAIL: r.param.scale"; exit 1; }
  echo "r.param.scale $raster over $size cells: $((SECONDS - start)) s for three methods side by side"
  for kind in profile tangential; do
    run_layer "$raster.$size.$kind" "$raster" $kind $((30 * (size / 2)))
  done
done
time run_layer far utm profile 3000
run_layer window utm profile 150 --bbox 364110,5145100,376050,5160070 --crs EPSG:32632 --resolution 30

python3 -I - "$work" "$cases" <<'EOF'
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray()


def result(name, passed, text):
    print(f"RESULT {name}: {text} {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(name)


for case in sys.argv[2].split():
    raster, size = case.split(":")
    slope = numpy.radians(read(f"{raster}.{size}.slope"))
    theirs = {
        "profile": read(f"{raster}.{size}.profc"),
        "tangential": read(f"{raster}.{size}.crosc") * numpy.cos(slope),
    }
    for kind, expected in theirs.items():
        ours = read(f"{raster}.{size}.{kind}")
        steep = numpy.tan(slope) > 0.001
        difference = numpy.abs(ours - expected)[steep]
        unlike_nodata = numpy.isnan(ours) != numpy.isnan(expected)
        # GRASS writes 0 where the gradient is 0
        unexplained = int((unlike_nodata & ~(numpy.isnan(ours) & (slope == 0))).sum())
        result(
            f"{raster} {kind} over {size} cells",
            difference.max() <= 1e-9 and unexplained == 0 and steep.sum() > 0.9 * numpy.isfinite(expected).sum(),
            f"{int(steep.sum())} cells, largest difference {difference.max():.1e} on curvatures from "
            f"{numpy.nanmin(ours):.4f} to {numpy.nanmax(ours):.4f}, {int(numpy.isnan(ours).sum())} nodata cells, "
            f"{unexplained} of them unlike GRASS",
        )

spreads = [numpy.nanstd(read(f"utm.{size}.profile")) for size in (3, 11, 31)]
result("spread", spreads[0] > spreads[1] > spreads[2], "standard deviations over 3, 11 and 31 cells " + ", ".join(f"{s:.5f}" for s in spreads))

window, whole = read("window"), read("utm.11.profile")
column, row = (364110 - 360000) // 30, (5170000 - 5160070) // 30
same = whole[row : row + window.shape[0], column : column + window.shape[1]]
result("window", window.shape == same.shape and (window == same).all(), f"{int((window != same).sum())} of {window.size} cells differ")

for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
