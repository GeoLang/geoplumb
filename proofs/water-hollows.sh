#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> WHITEBOX_BIN=<whitebox_tools 2.4.0> GEOPLUMB_PROOF_DATA=<directory> proofs/water-hollows.sh
# needs GRASS 8.4 beside GDAL and numpy
# water_hollows and hollow_depth on two terrains of 1000 x 1000 cells: copernicus glo-30 over the Alps in cells of 30 m
# with every hollow counted, and swissALTI3D over 1 km2 of level ground in cells of 1 m with the default of 10 m3
# against GRASS: r.terraflow fills the dem, r.mapcalc subtracts the dem, r.clump -d numbers the wet cells and r.univar
# has the cells, the mean and the largest depth of each clump
# thresholds, fixed before the first run:
# hollow_depth and r.terraflow have the same wet cells once the clumps under the smallest volume are left out, and depths
# within 2^-11 m, two float32 steps at 2048 to 4096 m, since r.terraflow writes float32 heights
# each outline covers one clump, cell by cell, with its area, its volume within 1e-6 of it and its largest depth within
# 2^-11 m
# each spill point is on a dry cell at the water level beside its hollow, and spills_at_edge is true for the spill
# points on the border of the raster alone, as neither terrain has a gap
# DepthInSink of WhiteboxTools has the wet cells and depths of hollow_depth within 2^-11 m, and those of r.terraflow in
# the hollows left out. it does not let water leave over the border of a raster, which failed the first run in 606 cells
# of the Alps and 46826 of the plain, so it gets the dem with two rows and columns of low ground around it. what it has
# on the dem as it is, is printed
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
whitebox=${WHITEBOX_BIN:?set WHITEBOX_BIN to whitebox_tools 2.4.0, built from its source}
# r.terraflow fails on a directory with a capital X in its name, which mktemp -d can give
work=/tmp/water-hollows-$$
mkdir "$work" || exit 1
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "${lidar_terrains[1]}"

declare -A crs=([alps]=EPSG:32632 [plain]=EPSG:2056) cell=([alps]=30 [plain]=1) smallest=([alps]=0 [plain]=10)
declare -A box=([alps]="360000 5140020 390000 5170020" [plain]="2574000 1204000 2575000 1205000")
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te ${box[alps]} -r bilinear "$dem" "$work/alps.tif" || { echo "FAIL: gdalwarp"; exit 1; }
gdalwarp -q -tr 1 1 -te ${box[plain]} -r average "${lidar_terrains[1]}" "$work/plain.tif" || { echo "FAIL: gdalwarp"; exit 1; }

for terrain in alps plain; do
  for kind in water_hollows hollow_depth; do
    cat <<TOML
[[layer]]
name = "$terrain-$kind"
source = { kind = "cog", path = "$work/$terrain-cog.tif" }
gray = { min = 0.0, max = 10.0 }
work_area = { crs = "${crs[$terrain]}", region = [$(sed 's/ /.0, /g' <<<"${box[$terrain]}").0], resolution = ${cell[$terrain]}.0 }

[[layer.op]]
kind = "$kind"
smallest_cubic_metres = ${smallest[$terrain]}.0

TOML
  done
  gdal_translate -q -of COG -co COMPRESS=DEFLATE "$work/$terrain.tif" "$work/$terrain-cog.tif" >&2 || exit 1
done >"$work/layers.toml"

compare_terrain() {
  local terrain=$1 bbox
  bbox=$(tr ' ' , <<<"${box[$terrain]}")
  for output in water_hollows:geojson hollow_depth:tif; do
    python3 -I - "$geoplumb" run "$work/layers.toml" "$terrain-${output%:*}" --bbox "$bbox" --crs "${crs[$terrain]}" \
      --resolution "${cell[$terrain]}" -o "$work/$terrain-${output%:*}.${output#*:}" <<'PYTHON' || { echo "FAIL: $terrain ${output%:*}"; return 1; }
import resource
import subprocess
import sys
import time

start = time.monotonic()
status = subprocess.run(sys.argv[1:]).returncode
seconds = time.monotonic() - start
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"{sys.argv[4]}: {seconds:.2f} s, {peak:.0f} MiB peak")
sys.exit(status)
PYTHON
  done

  ogr2ogr -t_srs "${crs[$terrain]}" "$work/$terrain-projected.geojson" "$work/$terrain-water_hollows.geojson" \
    && gdal_rasterize -q -a hollow -where "hollow IS NOT NULL" -ot Int32 -te ${box[$terrain]} -tr "${cell[$terrain]}" "${cell[$terrain]}" \
      "$work/$terrain-projected.geojson" "$work/$terrain-numbers.tif" || { echo "FAIL: gdal_rasterize"; return 1; }

  cat >"$work/$terrain.sh" <<GRASS
set -euo pipefail
r.in.gdal --quiet input=$work/$terrain.tif output=dem
g.region raster=dem
mkdir $work/$terrain-stream
r.terraflow --quiet elevation=dem filled=filled directory=$work/$terrain-stream stats=$work/$terrain-stats.txt
r.mapcalc --quiet "depth = filled - dem"
r.mapcalc --quiet "wet = if(filled > dem, 1, null())"
r.clump --quiet -d input=wet output=clumps
r.univar --quiet -t map=depth zones=clumps separator=comma output=$work/$terrain-univar.csv
r.out.gdal --quiet -c input=depth output=$work/$terrain-terraflow.tif format=GTiff type=Float32 nodata=-9999
r.out.gdal --quiet -c input=clumps output=$work/$terrain-clumps.tif format=GTiff type=Int32 nodata=0
GRASS
  grass --tmp-project "${crs[$terrain]}" --exec bash "$work/$terrain.sh" >"$work/$terrain-grass.log" 2>&1 \
    || { echo "FAIL: grass"; tail -20 "$work/$terrain-grass.log"; return 1; }
  python3 -I - "$work/$terrain" <<'PYTHON' || { echo "FAIL: low border"; return 1; }
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
source = gdal.Open(f"{sys.argv[1]}.tif")
heights = source.ReadAsArray()
bordered = numpy.pad(heights, 2, constant_values=heights.min() - 100)
west, cell, _, north, _, _ = source.GetGeoTransform()
written = gdal.GetDriverByName("GTiff").Create(f"{sys.argv[1]}-bordered.tif", *bordered.shape[::-1], 1, gdal.GDT_Float32)
written.SetGeoTransform((west - 2 * cell, cell, 0, north + 2 * cell, 0, -cell))
written.SetProjection(source.GetProjection())
written.GetRasterBand(1).WriteArray(bordered)
PYTHON
  for input in "$terrain" "$terrain-bordered"; do
    "$whitebox" -r=DepthInSink --wd="$work" -i="$input.tif" -o="$input-whitebox.tif" --zero_background >"$work/$input-whitebox.log" 2>&1 \
      || { echo "FAIL: whitebox_tools"; tail -5 "$work/$input-whitebox.log"; return 1; }
  done
  python3 -I "$proofs/water_hollows.py" "$work" "$terrain" "${cell[$terrain]}" "${smallest[$terrain]}"
}
proofs=$(cd "$(dirname "$0")" && pwd)
compare_terrain alps >"$work/alps.txt" 2>&1 & alps=$!
compare_terrain plain >"$work/plain.txt" 2>&1 & plain=$!
failed=0
wait $alps || failed=1
wait $plain || failed=1
cat "$work/alps.txt" "$work/plain.txt"
[ $failed = 0 ] && echo "PASS" || { echo "FAIL"; exit 1; }
