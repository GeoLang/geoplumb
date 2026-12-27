#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/curvature.sh
# runs profile_curvature and plan_curvature layers against GRASS r.slope.aspect in double precision on copernicus
# glo-30 warped to utm 32n at 30 m, 1000 x 1000 cells, whole and with holes of nodata.
# GRASS writes the tangential curvature, which is the plan curvature times the sine of the slope, so the plan curvature
# is compared after that multiplication, with the sine taken from GRASS's dx and dy.
# thresholds, fixed before the first run:
# both of GRASS's curvatures have 1000 distinct values or more, so the terrain bends;
# every cell steeper than a gradient of 0.001 agrees within 1e-12 per metre, the rounding of doubles over heights of
# 4000 m and cells of 30 m. GRASS writes 0 in the flatter cells, where geoplumb writes the curvature, and nodata where
# the gradient is 0 and there is no direction to measure along. those cells are counted;
# the nodata cells are GRASS's and the cells with a gradient of 0;
# a window off the chunk grid equals the same cells of the whole layer in every cell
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
r.in.gdal --quiet input="$1.tif" output=dem
g.region raster=dem
r.slope.aspect --quiet elevation=dem precision=DCELL pcurvature=profile tcurvature=tangential dx=dx dy=dy
for name in profile tangential dx dy; do
  r.out.gdal --quiet -c input=$name output="$1.$name.tif" type=Float64 nodata=nan
done
EOF

for raster in utm holes; do
  grass --tmp-project "$work/$raster.tif" --exec bash "$work/grass.sh" "$work/$raster" >"$work/grass.log" 2>&1 \
    || { cat "$work/grass.log"; echo "FAIL: r.slope.aspect"; exit 1; }
  for curvature in profile plan; do
    cat >"$work/$raster.toml" <<TOML
[[layer]]
name = "curvature"
source = { kind = "cog", path = "$work/$raster.tif" }
gray = { min = -0.01, max = 0.01 }

[[layer.op]]
kind = "${curvature}_curvature"
TOML
    "$geoplumb" run "$work/$raster.toml" curvature -o "$work/$raster.$curvature.run.tif" \
      || { echo "FAIL: geoplumb run for $raster $curvature"; exit 1; }
  done
done
"$geoplumb" run "$work/utm.toml" curvature --bbox 364110,5145100,376050,5160070 --crs EPSG:32632 --resolution 30 \
  -o "$work/window.tif" || { echo "FAIL: geoplumb run for the window"; exit 1; }

python3 -I - "$work" <<'EOF'
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []
inconclusive = []


def read(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(float)
    if band.GetNoDataValue() is not None:
        values[values == band.GetNoDataValue()] = numpy.nan
    return values


for raster in ("utm", "holes"):
    gradient = numpy.hypot(read(f"{raster}.dx"), read(f"{raster}.dy"))
    sine = gradient / numpy.sqrt(1 + gradient**2)
    for name, grass_name, scale in (("profile", "profile", 1.0), ("plan", "tangential", sine)):
        before = len(failures)
        ours, theirs = read(f"{raster}.{name}.run"), read(f"{raster}.{grass_name}")
        if len(numpy.unique(theirs[~numpy.isnan(theirs)])) < 1000:
            inconclusive.append(f"{raster} {name}: GRASS has under 1000 distinct values")
        expected_missing = numpy.isnan(theirs) | (gradient == 0)
        missing_differs = int((numpy.isnan(ours) != expected_missing).sum())
        if missing_differs:
            failures.append(f"{raster} {name}: {missing_differs} cells have a value in one output only")
        steep = gradient > 0.001
        difference = numpy.abs(ours * scale - theirs)
        largest = float(numpy.nanmax(difference[steep]))
        if not largest <= 1e-12:
            failures.append(f"{raster} {name}: the largest difference is {largest}")
        nearly_flat = int(((gradient > 0) & (gradient <= 0.001)).sum())
        print(
            f"RESULT {raster} {name}: largest difference {largest:.2e} per metre over {int(steep.sum())} cells with a curvature up to "
            f"{float(numpy.nanmax(numpy.abs(theirs))):.3f}, {nearly_flat} cells nearly flat, {int((gradient == 0).sum())} level "
            f"{'PASS' if len(failures) == before else 'FAIL'}"
        )

whole, window = read("utm.plan.run")[331:830, 137:535], read("window")
same = whole.shape == window.shape and numpy.array_equal(whole, window, equal_nan=True)
if not same:
    failures.append("window: it differs from the whole layer")
print(f"RESULT window: {window.size} cells {'equal' if same else 'differ from'} the whole layer {'PASS' if same else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
for reason in inconclusive:
    print("INCONCLUSIVE:", reason)
sys.exit(3 if failures else 4 if inconclusive else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  4) echo "INCONCLUSIVE: see the INCONCLUSIVE lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
