#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/valley-flatness.sh
# runs a valley_flatness layer against the GRASS addon r.valley.bottom on copernicus glo-30 warped to utm 32n at 30 m,
# 972 x 972 cells, a size that three coarser grids divide.
# a copy of the addon is corrected in four lines:
# it gives r.neighbors 3 as the standard deviation of the smoothing. equation 11 of gallant and dowling 2003 has weights of
# exp(-(r / 3)^2), a standard deviation of 2.1213;
# it counts cells as high as the middle one as lower. the paper and geoplumb count only lower cells;
# it leaves the middle cell out of the total. geoplumb counts it as part of the circle;
# it asks for the mean height of nine cells on the coarser grid, but its r.grow runs on that grid first and leaves the
# middle one of the nine. geoplumb takes the mean, which is our choice, since the paper does not name a method.
# it also reads its t_rf for t_vf, so t_rf is 0.3 here, and counts cells past the raster's edge as lower, so only cells
# whose windows end inside the raster are compared.
# thresholds:
# with geoplumb's steepest flat ground for cells of 30 m, 14.26 percent, and its five levels, 99.9% of the cells 260 or
# more from the edge agree within 0.001 with the corrected addon;
# the addon with only its smoothing corrected ranks the cells the same, with a correlation of 0.99 or more. with its wider
# smoothing too it was 0.9899;
# every cell over 1.5 has a slope under 9.5 percent by r.slope.aspect. an index over 1.5 needs a level with a valley
# flatness of 0.3 or more, which needs a flatness of 0.243 at half of 14.26 percent;
# a window off the chunk grid equals the same cells of the whole layer in every bit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$valley_bottom_script"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te 360000 5140000 389160 5169160 -r bilinear "$dem" "$work/utm.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
sed -e 's/<={input})/<{input})/' -e 's/n_pixels = float(len(offsets))/n_pixels = float(len(offsets) + 1)/' \
  -e 's/r.resamp_stats(input=input_padded,/r.resamp_stats(input=input,/' \
  -e 's/weighting_factor=3,/weighting_factor=2.1213203,/' "$valley_bottom_script" >"$work/corrected.py"
[ "$(diff "$valley_bottom_script" "$work/corrected.py" | grep -c '^>')" = 4 ] || { echo "FAIL: correcting the addon"; exit 1; }
sed -e 's/weighting_factor=3,/weighting_factor=2.1213203,/' "$valley_bottom_script" >"$work/smoothing.py"
[ "$(diff "$valley_bottom_script" "$work/smoothing.py" | grep -c '^>')" = 1 ] || { echo "FAIL: correcting the smoothing"; exit 1; }

cat >"$work/grass.sh" <<'EOF'
set -e
r.in.gdal --quiet input="$1/utm.tif" output=dem
g.region raster=dem
python3 "$1/$2.py" elevation=dem mrvbf=floors t_slope=14.2617 t_rf=0.3 min_cells=2000
g.region raster=dem
r.out.gdal --quiet -c -f input=floors output="$1/$2.tif" type=Float64 nodata=nan
[ "$2" = corrected ] || exit 0
r.slope.aspect --quiet elevation=dem slope=slope format=percent
r.out.gdal --quiet -c input=slope output="$1/slope.tif" type=Float32 nodata=nan
EOF
pids=()
for script in corrected smoothing; do
  grass --tmp-project "$work/utm.tif" --exec bash "$work/grass.sh" "$work" $script >"$work/$script.log" 2>&1 &
  pids+=($!)
done

cat >"$work/layers.toml" <<TOML
[[layer]]
name = "floors"
source = { kind = "cog", path = "$work/utm.tif" }
gray = { min = 0.0, max = 5.0 }
work_area = { crs = "EPSG:32632", region = [360000.0, 5140000.0, 389160.0, 5169160.0], resolution = 30.0 }

[[layer.op]]
kind = "valley_flatness"
TOML
python3 -I - "$geoplumb" "$work" <<'EOF' || { echo "FAIL: geoplumb run"; exit 1; }
import resource
import subprocess
import sys
import time

start = time.monotonic()
command = [sys.argv[1], "run", f"{sys.argv[2]}/layers.toml", "floors", "-o", f"{sys.argv[2]}/ours.tif"]
status = subprocess.run(command).returncode
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"geoplumb valley_flatness: {time.monotonic() - start:.2f} s, {usage.ru_maxrss // 1024} MB")
sys.exit(status)
EOF
"$geoplumb" run "$work/layers.toml" floors --bbox 364110,5145100,376050,5160070 --crs EPSG:32632 --resolution 30 \
  -o "$work/window.tif" || { echo "FAIL: geoplumb run of a window"; exit 1; }
for pid in "${pids[@]}"; do
  wait "$pid" || { cat "$work"/{corrected,smoothing}.log; echo "FAIL: r.valley.bottom"; exit 1; }
done

python3 -I - "$work" <<'EOF'
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)


def result(name, passed, text):
    print(f"RESULT {name}: {text} {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(name)


ours, corrected, smoothing, heights = read("ours"), read("corrected"), read("smoothing"), read("utm")
inside = (slice(260, -260), slice(260, -260))
difference = numpy.abs(ours - corrected)[inside]
close = (difference <= 1e-3).mean()
result(
    "corrected addon",
    close >= 0.999,
    f"{100 * close:.3f}% of {difference.size} cells within 0.001, half within {numpy.median(difference):.1e}, largest "
    f"{difference.max():.2f}, on an index from {ours[inside].min():.2f} to {ours[inside].max():.2f}",
)
everywhere = numpy.abs(ours - corrected)
print(f"INFO whole raster: {100 * (everywhere <= 1e-3).mean():.1f}% within 0.001, {100 * (everywhere <= 0.1).mean():.1f}% within 0.1")
correlation = numpy.corrcoef(ours[inside].ravel(), smoothing[inside].ravel())[0, 1]
off = numpy.abs(ours - smoothing)[inside]
result(
    "addon with its smoothing corrected",
    correlation >= 0.99,
    f"correlation {correlation:.4f}, half of the cells within {numpy.median(off):.1e}, 99% within {numpy.quantile(off, 0.99):.2f}",
)
floor = ours > 1.5
slope = read("slope")
result(
    "floors",
    floor.sum() > 1000 and numpy.nanmax(slope[floor]) < 9.5,
    f"{100 * floor.mean():.1f}% of the cells are over 1.5, the steepest has {numpy.nanmax(slope[floor]):.2f} percent. their mean "
    f"height is {heights[floor].mean():.0f} m, that of all cells {heights.mean():.0f} m",
)

window = read("window")
column, row = (364110 - 360000) // 30, (5169160 - 5160070) // 30
same = ours[row : row + window.shape[0], column : column + window.shape[1]]
result("window", window.shape == same.shape and (window == same).all(), f"{int((window != same).sum())} of {window.size} cells differ from the whole layer")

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
