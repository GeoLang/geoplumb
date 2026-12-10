#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/rasterize.sh
# burns geojson features with a rasterize layer and with gdal_rasterize -ot Float64 -init nan -a_nodata nan over
# 5 to 12 E and 44 to 49 N in EPSG:4326: natural earth 1:10m states and provinces burning their ne_id with -a ne_id,
# natural earth 1:110m countries cut into segments of at most 0.01 degrees burning 1 with -burn 1, the provinces'
# outlines as lines burning mapcolor9 with -a mapcolor9 -at, since rasterize burns every cell a line crosses, and
# 20000 seeded random points burning their index with -a index.
# a rasterize layer computes on its source's grid, anchored at the features' envelope with the median segment length
# as pixel size, or a 1024th of the envelope for points, so geoplumb run writes each case on the layer's own grid and
# gdal_rasterize gets that grid through -te and -tr.
# thresholds, fixed before the first run:
# gdal burns at least 1% of the cells and at least 5 distinct values, or 1 for the constant burn, so the burn shows;
# geoplumb run gives one float64 band on a grid of at least 400 x 300 cells, and every cell is equal to gdal's, NaN
# where nothing burned
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces"

cp "$provinces" "$work/provinces.geojson"
ogr2ogr -segmentize 0.01 -nln countries "$work/countries.geojson" "$countries" \
  || { echo "FAIL: ogr2ogr -segmentize"; exit 1; }
ogr2ogr -nlt MULTILINESTRING -nln outlines "$work/outlines.geojson" "$provinces" \
  || { echo "FAIL: ogr2ogr to lines"; exit 1; }
python3 -I - "$work/points.geojson" <<'EOF' || { echo "FAIL: writing the points"; exit 1; }
import json
import sys

import numpy

random = numpy.random.default_rng(20261209)
points = [{"type": "Feature", "properties": {"index": index},
           "geometry": {"type": "Point", "coordinates": [float(x), float(y)]}}
          for index, (x, y) in enumerate(zip(random.uniform(5, 12, 20000), random.uniform(44, 49, 20000)))]
json.dump({"type": "FeatureCollection", "features": points}, open(sys.argv[1], "w"))
EOF

# name, vector, layer, rasterize burn, gdal_rasterize burn options
cases="provinces:provinces:ne_10m_admin_1_states_provinces:{ property = \"ne_id\" }:-a ne_id
countries:countries:countries:{ constant = 1.0 }:-burn 1
outlines:outlines:outlines:{ property = \"mapcolor9\" }:-a mapcolor9 -at
points:points:points:{ property = \"index\" }:-a index"
names=""
while IFS=: read -r name vector layer burn options; do
  names="$names $name"
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "geojson", path = "$work/$vector.geojson" }
gray = { min = 0.0, max = 1.0 }

[[layer.op]]
kind = "rasterize"
burn = $burn
TOML
  "$geoplumb" run "$work/$name.toml" "$name" --bbox 5,44,12,49 -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  read -r west south east north pixel _ < <(file_grid "$work/$name.run.tif")
  [ -n "${pixel:-}" ] || { echo "FAIL: no square-pixel grid in geoplumb's output for $name"; exit 1; }
  # shellcheck disable=SC2086
  gdal_rasterize -q -l "$layer" $options -te "$west" "$south" "$east" "$north" -tr "$pixel" "$pixel" -ot Float64 \
    -init nan -a_nodata nan "$work/$vector.geojson" "$work/$name.gdal.tif" \
    || { echo "FAIL: gdal_rasterize on $name"; exit 1; }
done <<<"$cases"

# shellcheck disable=SC2086
python3 -I - "$work" $names <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []
for name in sys.argv[2:]:
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.gdal.tif"))
    theirs = theirs_dataset.ReadAsArray()
    burned = ~numpy.isnan(theirs)
    values = len(numpy.unique(theirs[burned]))
    if burned.mean() < 0.01 or values < (1 if name == "countries" else 5):
        inconclusive.append(f"{name}: gdal burns {burned.mean():.2%} of the cells with {values} distinct values")
    if theirs.shape[1] < 400 or theirs.shape[0] < 300:
        inconclusive.append(f"{name}: the layer's grid is {theirs.shape[1]} x {theirs.shape[0]} cells")
    band = ours_dataset.GetRasterBand(1)
    if ours_dataset.RasterCount != 1 or band.DataType != gdal.GDT_Float64:
        failures.append(f"{name}: {ours_dataset.RasterCount} bands of {gdal.GetDataTypeName(band.DataType)}")
        continue
    ours = ours_dataset.ReadAsArray()
    if ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb {ours.shape}, gdal {theirs.shape}")
        continue
    if any(abs(a - b) > 1e-9 for a, b in zip(ours_dataset.GetGeoTransform(), theirs_dataset.GetGeoTransform())):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, gdal {theirs_dataset.GetGeoTransform()}")
    burned_one_only = burned ^ ~numpy.isnan(ours)
    unequal = burned & ~burned_one_only & (ours != theirs)
    differing = burned_one_only | unequal
    if differing.any():
        row, col = numpy.argwhere(differing)[0]
        failures.append(f"{name}: {int(burned_one_only.sum())} cells burned by one tool only and {int(unequal.sum())} burned "
                        f"with different values, first at row {row} col {col}: geoplumb {ours[row, col]}, gdal {theirs[row, col]}")
    print(f"RESULT {name}: {theirs.shape[1]} x {theirs.shape[0]} cells of {theirs_dataset.GetGeoTransform()[1]:.6g} degrees, "
          f"gdal burns {int(burned.sum())} of {burned.size} cells with {values} distinct values, "
          f"{int(burned_one_only.sum())} cells burned by one tool only, {int(unequal.sum())} burned with different values "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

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
