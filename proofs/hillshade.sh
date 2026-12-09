#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/hillshade.sh
# shades rasters with a hillshade layer and with gdaldem hillshade at the same azimuth and altitude:
# copernicus glo-30 n46 e007 in EPSG:4326 at azimuth 315 altitude 45 and at azimuth 135 altitude 30, and the
# same tile warped to utm 32n at 30 m with gdalwarp -r bilinear, so both the geographic and the projected scale run.
# thresholds, fixed before the first run:
# gdal's output holds at least 200 distinct values, so the shading shows;
# geoplumb run gives gdal's grid and one byte band with nodata 0, equal to gdaldem's in every cell
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

cp "$dem" "$work/dem.tif"
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -tap -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/utm.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }

# name, raster, azimuth, altitude
cases="geographic:dem:315:45
geographic_low_sun:dem:135:30
projected:utm:315:45"
names=""
while IFS=: read -r name raster azimuth altitude; do
  names="$names $name"
  file=$work/$raster.tif
  read -r west south east north pixel epsg < <(file_grid "$file")
  [ -n "${epsg:-}" ] || { echo "INCONCLUSIVE: no square-pixel grid with an epsg code for $name"; exit 1; }
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "cog", path = "$file" }

[[layer.op]]
kind = "hillshade"
azimuth = $azimuth
altitude = $altitude
TOML
  run_args=("$work/$name.toml" "$name" --bbox "$west,$south,$east,$north" --crs "EPSG:$epsg" --resolution "$pixel")
  "$geoplumb" run "${run_args[@]}" -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  gdaldem hillshade -q -az "$azimuth" -alt "$altitude" "$file" "$work/$name.gdal.tif" \
    || { echo "FAIL: gdaldem on $name"; exit 1; }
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
    values = len(numpy.unique(theirs))
    if values < 200:
        inconclusive.append(f"{name}: gdal's output holds {values} distinct values")
    band = ours_dataset.GetRasterBand(1)
    if ours_dataset.RasterCount != 1 or band.DataType != gdal.GDT_Byte or band.GetNoDataValue() != 0:
        failures.append(f"{name}: {ours_dataset.RasterCount} bands of {gdal.GetDataTypeName(band.DataType)} with nodata {band.GetNoDataValue()}")
        continue
    ours = ours_dataset.ReadAsArray()
    if ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb {ours.shape}, gdal {theirs.shape}")
        continue
    if any(abs(a - b) > 1e-9 for a, b in zip(ours_dataset.GetGeoTransform(), theirs_dataset.GetGeoTransform())):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, gdal {theirs_dataset.GetGeoTransform()}")
    differing = ours != theirs
    largest = int(numpy.abs(ours.astype(int) - theirs.astype(int)).max())
    if differing.any():
        row, col = numpy.argwhere(differing)[0]
        failures.append(f"{name}: {int(differing.sum())} cells differ, first at row {row} col {col}: geoplumb {ours[row, col]}, gdal {theirs[row, col]}")
    print(f"RESULT {name}: {values} distinct values in gdal's output, {int(differing.sum())} of {differing.size} cells differ, "
          f"largest difference {largest} {'PASS' if len(failures) == failures_before else 'FAIL'}")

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
