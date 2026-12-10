#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/slope-aspect.sh
# runs slope and aspect layers against gdaldem slope and gdaldem aspect at their defaults, degrees from horizontal and
# compass degrees with flat cells as nodata, on copernicus glo-30 n46 e007 in EPSG:4326, where gdaldem scales degrees to
# metres itself, and on the same tile warped to utm 32n at 30 m with gdalwarp -r bilinear.
# thresholds, fixed before the first run:
# gdal's output holds at least 1000 distinct values, so the terrain shows;
# geoplumb run gives gdal's grid and one band with the same nodata cells as gdaldem's, and every other cell equal
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

cp "$dem" "$work/dem.tif"
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -tap -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/utm.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }

# name, raster, op
cases="slope_geographic:dem:slope
slope_projected:utm:slope
aspect_geographic:dem:aspect
aspect_projected:utm:aspect"
names=""
while IFS=: read -r name raster op; do
  names="$names $name"
  file=$work/$raster.tif
  read -r west south east north pixel epsg < <(file_grid "$file")
  [ -n "${epsg:-}" ] || { echo "INCONCLUSIVE: no square-pixel grid with an epsg code for $name"; exit 1; }
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "cog", path = "$file" }

[[layer.op]]
kind = "$op"
TOML
  run_args=("$work/$name.toml" "$name" --bbox "$west,$south,$east,$north" --crs "EPSG:$epsg" --resolution "$pixel")
  "$geoplumb" run "${run_args[@]}" -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  gdaldem "$op" -q "$file" "$work/$name.gdal.tif" || { echo "FAIL: gdaldem on $name"; exit 1; }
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


def with_nan(dataset):
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(numpy.float64)
    if band.GetNoDataValue() is not None:
        values[values == band.GetNoDataValue()] = numpy.nan
    return values


for name in sys.argv[2:]:
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.gdal.tif"))
    theirs = with_nan(theirs_dataset)
    values = len(numpy.unique(theirs[~numpy.isnan(theirs)]))
    if values < 1000:
        inconclusive.append(f"{name}: gdal's output holds {values} distinct values")
    if ours_dataset.RasterCount != 1:
        failures.append(f"{name}: {ours_dataset.RasterCount} bands")
        continue
    ours = with_nan(ours_dataset)
    if ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb {ours.shape}, gdal {theirs.shape}")
        continue
    if any(abs(a - b) > 1e-9 for a, b in zip(ours_dataset.GetGeoTransform(), theirs_dataset.GetGeoTransform())):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, gdal {theirs_dataset.GetGeoTransform()}")
    valid_ours, valid_theirs = ~numpy.isnan(ours), ~numpy.isnan(theirs)
    valid_one_only = valid_ours ^ valid_theirs
    if valid_one_only.any():
        row, col = numpy.argwhere(valid_one_only)[0]
        failures.append(f"{name}: {int(valid_one_only.sum())} cells valid in one output only, first at row {row} col {col}: "
                        f"geoplumb {ours[row, col]}, gdal {theirs[row, col]}")
    differing = valid_ours & valid_theirs & (ours != theirs)
    if differing.any():
        row, col = numpy.argwhere(differing)[0]
        failures.append(f"{name}: {int(differing.sum())} cells differ, first at row {row} col {col}: geoplumb {ours[row, col]}, "
                        f"gdal {theirs[row, col]}")
    print(f"RESULT {name}: {values} distinct values in gdal's output, {int(valid_one_only.sum())} of {differing.size} cells "
          f"valid in one output only, {int(differing.sum())} valid cells differ "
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
