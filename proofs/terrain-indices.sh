#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/terrain-indices.sh
# computes copernicus glo-30 n46 e007 in EPSG:4326 with the tri, tpi and roughness layer ops and with gdaldem TRI,
# TPI and roughness: tri with no algorithm and with riley against gdaldem TRI with no -alg, and with wilson against
# -alg Wilson. each runs on the tile and on a copy with interior holes of nodata -9999: one cell, a 3 x 3 block, a
# 50 x 80 block and one cell next to the top edge.
# thresholds, fixed before the first run:
# gdal's output holds at least 1000 distinct values, so the index varies over the tile;
# geoplumb run gives gdal's grid and one float32 band, nan where gdal writes its -9999 nodata and bit-equal to gdal
# in every other cell
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

read -r west south east north pixel epsg < <(file_grid "$dem")
[ -n "${epsg:-}" ] || { echo "INCONCLUSIVE: no square-pixel grid with an epsg code for $dem"; exit 1; }

python3 -I - "$dem" "$work/holes.tif" <<'EOF' || { echo "FAIL: cutting the holes"; exit 1; }
import sys

from osgeo import gdal

gdal.UseExceptions()
memory = gdal.GetDriverByName("MEM").CreateCopy("", gdal.Open(sys.argv[1]))
band = memory.GetRasterBand(1)
heights = band.ReadAsArray()
heights[1800, 1800] = -9999
heights[900:903, 2700:2703] = -9999
heights[2400:2450, 600:680] = -9999
heights[1, 500] = -9999
band.SetNoDataValue(-9999)
band.WriteArray(heights)
gdal.GetDriverByName("GTiff").CreateCopy(sys.argv[2], memory, options=["TILED=YES", "COMPRESS=DEFLATE"])
EOF

# name, layer op lines, gdaldem arguments
cases="tri_default|kind = \"tri\"|TRI
tri_riley|kind = \"tri\"\nalgorithm = \"riley\"|TRI
tri_wilson|kind = \"tri\"\nalgorithm = \"wilson\"|TRI -alg Wilson
tpi|kind = \"tpi\"|TPI
roughness|kind = \"roughness\"|roughness"
names=""
for input in "dem|$dem" "holes|$work/holes.tif"; do
  input_name=${input%%|*}
  input_path=${input#*|}
  while IFS='|' read -r op_name op gdaldem_arguments; do
    name="${input_name}_$op_name"
    names="$names $name"
    cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
gray = { min = -100.0, max = 100.0 }
source = { kind = "cog", path = "$input_path" }

[[layer.op]]
$(printf '%b' "$op")
TOML
    run_args=("$work/$name.toml" "$name" --bbox "$west,$south,$east,$north" --crs "EPSG:$epsg" --resolution "$pixel")
    "$geoplumb" run "${run_args[@]}" -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
      || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
    # shellcheck disable=SC2086
    gdaldem $gdaldem_arguments -q "$input_path" "$work/$name.gdal.tif" \
      || { echo "FAIL: gdaldem on $name"; exit 1; }
  done <<<"$cases"
done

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


def values_with_nan(dataset):
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray()
    nodata = band.GetNoDataValue()
    if nodata is not None:
        values[values == nodata] = numpy.nan
    return values


for name in sys.argv[2:]:
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.gdal.tif"))
    theirs = values_with_nan(theirs_dataset)
    distinct = len(numpy.unique(theirs[~numpy.isnan(theirs)]))
    if distinct < 1000:
        inconclusive.append(f"{name}: gdal's output holds {distinct} distinct values")
    band = ours_dataset.GetRasterBand(1)
    if ours_dataset.RasterCount != 1 or band.DataType != gdal.GDT_Float32:
        failures.append(f"{name}: {ours_dataset.RasterCount} bands of {gdal.GetDataTypeName(band.DataType)}")
        continue
    ours = values_with_nan(ours_dataset)
    if ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb {ours.shape}, gdal {theirs.shape}")
        continue
    if any(abs(a - b) > 1e-9 for a, b in zip(ours_dataset.GetGeoTransform(), theirs_dataset.GetGeoTransform())):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, gdal {theirs_dataset.GetGeoTransform()}")
    ours_missing = numpy.isnan(ours)
    theirs_missing = numpy.isnan(theirs)
    present = ~ours_missing & ~theirs_missing
    differing = (ours_missing != theirs_missing) | (present & (ours.view(numpy.uint32) != theirs.view(numpy.uint32)))
    largest = float(numpy.abs(ours[present] - theirs[present]).max()) if present.any() else 0.0
    if differing.any():
        row, col = numpy.argwhere(differing)[0]
        failures.append(f"{name}: {int(differing.sum())} cells differ, first at row {row} col {col}: geoplumb {ours[row, col]}, gdal {theirs[row, col]}")
    print(f"RESULT {name}: {distinct} distinct values in gdal's output, {int(theirs_missing.sum())} gdal nodata cells, "
          f"{int(differing.sum())} of {differing.size} cells differ, largest difference {largest} "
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
