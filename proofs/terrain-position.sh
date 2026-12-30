#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/terrain-position.sh
# runs largest_deviation, slope_position and height_percentile layers on copernicus glo-30 warped to utm 32n at 30 m,
# 1000 x 1000 cells, against GRASS r.neighbors and r.slope.aspect, and on a cut of the tile in EPSG:4326 against numpy.
# thresholds, fixed before the first run:
# the deviation (height - mean) / stddev of r.neighbors differs by 1e-8 at most where its stddev is over 1 mm. float32
# heights over 128 m are whole steps of geoplumb's 2^-16 m, so only the last digits of float64 remain. where the stddev
# is under 1 mm the difference is under 1e-8 m of height over that stddev;
# over the windows of 1 to 15 cells the largest deviation is that of the 15 r.neighbors runs within 1e-8, and the
# distance is that of the first window with it, but for cells where two windows are within 1e-8 of each other;
# slope_position has the class of r.neighbors and r.slope.aspect by the breaks of weiss 2001 in every cell that is not
# within 1e-8 of a break or 1e-4 degrees of the flatness, since r.slope.aspect writes float32;
# height_percentile over 3 cells equals numpy's count in every cell, over 100 cells in 2000 cells, and it is over 50
# only above the median of r.neighbors and under 50 only below it or on it;
# past 10 cells each window is a tenth larger than the one before, so the largest deviation of 1 to 100 cells is under
# that of all 100 windows. 99% of the cells keep 95% of it;
# in EPSG:4326 the windows are wider in columns than in rows, and equal numpy's within 1e-6;
# a window off the chunk grid equals the same cells of the whole layer in every bit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te 360000 5140000 390000 5170000 -r bilinear "$dem" "$work/utm.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
gdal_translate -q -srcwin 1200 900 700 600 "$dem" "$work/degrees.tif" || { echo "FAIL: gdal_translate"; exit 1; }

cat >"$work/measured.py" <<'EOF'
import resource
import subprocess
import sys
import time

start = time.monotonic()
status = subprocess.run(sys.argv[2:]).returncode
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"{sys.argv[1]}: {time.monotonic() - start:.2f} s, {usage.ru_maxrss // 1024} MB")
sys.exit(status)
EOF
cat >"$work/grass.sh" <<'EOF'
set -e
work=$1
r.in.gdal --quiet input="$work/utm.tif" output=dem
g.region raster=dem
export_raster() {
  r.out.gdal --quiet -c -f input="$1" output="$work/$1.tif" type="$2" nodata="$3"
}
neighbors() {
  python3 -I "$work/measured.py" "r.neighbors over $((2 * $1 + 1)) cells" r.neighbors --quiet input=dem \
    output=mean$1,spread$1 method=average,stddev size=$((2 * $1 + 1))
  export_raster mean$1 Float64 nan
  export_raster spread$1 Float64 nan
}
pids=()
for reaches in "1 2 3 4 5 6 7 8 9 10" "11 12 13" "14 15" 21; do
  (for reach in $reaches; do neighbors $reach; done) &
  pids+=($!)
done
r.neighbors --quiet input=dem output=median method=median size=21
export_raster median Float64 nan
r.slope.aspect --quiet elevation=dem slope=slope
export_raster slope Float32 nan
r.geomorphon -m --quiet elevation=dem forms=forms search=630 flat=1
export_raster forms Byte 255
for pid in "${pids[@]}"; do wait "$pid"; done
EOF

run_layer() {
  # name of the output, raster, settings of the op, further arguments of geoplumb run
  local name=$1 raster=$2 op=$3
  shift 3
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "position"
source = { kind = "cog", path = "$work/$raster.tif" }
gray = { min = -3.0, max = 3.0 }

[[layer.op]]
$op
TOML
  python3 -I "$work/measured.py" "geoplumb $name" "$geoplumb" run "$work/$name.toml" position "$@" -o "$work/$name.tif" \
    >"$work/$name.log" 2>&1 || { cat "$work/$name.log"; echo "FAIL: geoplumb run for $name"; exit 1; }
  grep "MB$" "$work/$name.log"
}
deviation() {
  printf 'kind = "largest_deviation"\nsmallest_distance_metres = %s.0\nlargest_distance_metres = %s.0' "$1" "$2"
}
percentile() {
  printf 'kind = "height_percentile"\ndistance_metres = %s.0' "$1"
}

grass --tmp-project "$work/utm.tif" --exec bash "$work/grass.sh" "$work" >"$work/grass.log" 2>&1 &
grass_run=$!
run_layer deviation_30 utm "$(deviation 30 30)"
run_layer deviation_630 utm "$(deviation 630 630)"
run_layer deviation_9990 utm "$(deviation 9990 9990)"
run_layer deviation_30_450 utm "$(deviation 30 450)"
run_layer deviation_30_3000 utm "$(deviation 30 3000)"
run_layer deviation_30_30000 utm "$(deviation 30 30000)"
run_layer percentile_90 utm "$(percentile 90)"
run_layer percentile_300 utm "$(percentile 300)"
run_layer percentile_3000 utm "$(percentile 3000)"
run_layer percentile_9990 utm "$(percentile 9990)"
run_layer places_630 utm "$(printf 'kind = "slope_position"\ndistance_metres = 630.0\nflatness_degrees = 5.0')"
run_layer places_300 utm "$(printf 'kind = "slope_position"\ndistance_metres = 300.0\nflatness_degrees = 15.0')"
run_layer deviation_degrees degrees "$(deviation 600 600)"
run_layer percentile_degrees degrees "$(percentile 600)"
run_layer window utm "$(deviation 30 3000)" --bbox 364110,5145100,376050,5160070 --crs EPSG:32632 --resolution 30
run_layer window_percentile utm "$(percentile 3000)" --bbox 364110,5145100,376050,5160070 --crs EPSG:32632 --resolution 30
wait "$grass_run" || { cat "$work/grass.log"; echo "FAIL: GRASS"; exit 1; }
grep "over 3 cells\|over 31 cells\|over 43 cells" "$work/grass.log"

python3 -I "$(dirname "$0")/compare_terrain_position.py" "$work"
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
