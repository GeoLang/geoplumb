#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/resampling.sh
# geoplumb run --resampling against gdalwarp -r -et 0 for near, bilinear, cubic, cubicspline, lanczos, average, mode,
# min, max and med, on copernicus glo-30 n46 e007 as published (float32, no nodata), rounded to int16, and as float32
# with every cell under 700 m set to nodata -32768. each runs twice: on its own grid in EPSG:4326 at 2.5 arcseconds,
# 0.4 degrees from 7.3001 e 46.3001 n, where both tools read the file's 2 arcsecond overview, and to utm 32n at 30 m
# over cli.sh's 20 km window, where both read the base level. the geographic window is off the file's grid: on it,
# output pixel centres fall on input pixel centres, where gdal 3.13's widened lanczos takes the centre weight from a
# sine recurrence at nearly 0/0, and int16 values fall on exact halves that the last bit of a coordinate rounds either
# way. 2.5 arcseconds keeps the widened kernel radius off a whole number, where gdal's radius depends on that last bit
# thresholds, fixed before the first run: gdal's grid, the same cells valid in at least 99.9% of the grid, and at
# least 99.9% of the cells valid in both within 1 cm, or equal for int16
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

cp "$dem" "$work/float32.tif"
gdal_translate -q -of COG -co COMPRESS=DEFLATE -ot Int16 "$dem" "$work/int16.tif" \
  || { echo "FAIL: gdal_translate to int16"; exit 1; }
python3 -I - "$dem" "$work/holes.tif" <<'EOF' || { echo "FAIL: writing the dem with holes"; exit 1; }
import sys
from osgeo import gdal
gdal.UseExceptions()
source = gdal.Open(sys.argv[1])
values = source.ReadAsArray()
values[values < 700] = -32768
memory = gdal.GetDriverByName("MEM").CreateCopy("", source)
band = memory.GetRasterBand(1)
band.SetNoDataValue(-32768)
band.WriteArray(values)
gdal.GetDriverByName("COG").CreateCopy(sys.argv[2], memory, options=["COMPRESS=DEFLATE"])
EOF

methods="near bilinear cubic cubicspline lanczos average mode min max med"
# name, crs, bbox, pixel
cases="geographic EPSG:4326 7.3001,46.3001,7.7001,46.7001 0.000694444444444444444
utm EPSG:32632 380000,5160000,400000,5180000 30"
names=""
for raster in float32 int16 holes; do
  cat >"$work/$raster.toml" <<TOML
[[layer]]
name = "dem"
source = { kind = "cog", path = "$work/$raster.tif" }
TOML
  while read -r case crs bbox pixel; do
    for method in $methods; do
      name=$raster.$case.$method
      names="$names $name"
      "$geoplumb" run "$work/$raster.toml" dem --bbox "$bbox" --crs "$crs" --resolution "$pixel" --resampling "$method" \
        -o "$work/$name.run.tif" >"$work/$name.log" 2>&1 \
        || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
      gdalwarp -q -t_srs "$crs" -te ${bbox//,/ } -tr "$pixel" "$pixel" -r "$method" -et 0 \
        "$work/$raster.tif" "$work/$name.gdal.tif" || { echo "FAIL: gdalwarp on $name"; exit 1; }
    done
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


def valid_cells(dataset):
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(float)
    nodata = band.GetNoDataValue()
    valid = numpy.isfinite(values)
    if nodata is not None:
        valid &= values != nodata
    return values, valid


for name in sys.argv[2:]:
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.gdal.tif"))
    if (ours_dataset.RasterXSize, ours_dataset.RasterYSize) != (theirs_dataset.RasterXSize, theirs_dataset.RasterYSize):
        failures.append(f"{name}: geoplumb {ours_dataset.RasterXSize}x{ours_dataset.RasterYSize}, "
                        f"gdal {theirs_dataset.RasterXSize}x{theirs_dataset.RasterYSize}")
        continue
    if any(abs(a - b) > 1e-9 for a, b in zip(ours_dataset.GetGeoTransform(), theirs_dataset.GetGeoTransform())):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, gdal {theirs_dataset.GetGeoTransform()}")
    ours, ours_valid = valid_cells(ours_dataset)
    theirs, theirs_valid = valid_cells(theirs_dataset)
    same_validity = float((ours_valid == theirs_valid).mean())
    both = ours_valid & theirs_valid
    difference = numpy.abs(ours - theirs)[both]
    tolerance = 0 if name.startswith("int16") else 0.01
    within = float((difference <= tolerance).mean()) if difference.size else 0.0
    largest = float(difference.max()) if difference.size else float("nan")
    if same_validity < 0.999:
        failures.append(f"{name}: the same cells valid in {same_validity:.5f} of the grid")
    if within < 0.999:
        failures.append(f"{name}: {within:.5f} of {both.sum()} cells within {tolerance}")
    print(f"RESULT {name}: {both.sum()} cells valid in both, validity agrees on {same_validity:.5f}, "
          f"{within:.5f} within {tolerance}, largest difference {largest:.4g} "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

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
