#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb built with --features jp2> GEOPLUMB_PROOF_DATA=<directory> proofs/grib.sh
# the grib source against gdal_translate --config GRIB_NORMALIZE_UNITS NO -b <message> on hrrr (lambert conformal), hrrr alaska (polar stereographic),
# gfs 0.25 degree (regular lat/lon), ecmwf ifs (ccsds packing) and mrms (png packing), then on gdal_translate -of GRIB
# rewrites of gfs 2 m temperature as simple, complex, ieee and jpeg 2000 packing, and of gfs soil moisture as jpeg
# 2000, which hayro refuses and grok decodes. a pair passes when size, geotransform and every cell are equal, a nan
# standing for gdal's nodata, with the projected origins within a millimetre and the crs equivalent. gdal reads a
# lat/lon grid on the sphere the file names and geoplumb on wgs 84, so lat/lon pairs only check both are geographic.
# the gfs gaussian grid passes when geoplumb refuses its cells, which gdal spaces 0.1171875 by 0.117147 degrees
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features jp2}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "${grib_files[@]}"
hrrr=${grib_files[0]} hrrr_alaska=${grib_files[1]} gfs=${grib_files[2]} gfs_gaussian=${grib_files[3]}
ecmwf=${grib_files[4]} mrms=${grib_files[5]}

for packing in SIMPLE_PACKING COMPLEX_PACKING IEEE_FLOATING_POINT JPEG2000; do
  gdal_translate -q -of GRIB -b 2 -co DATA_ENCODING=$packing "$gfs" "$work/gfs-tmp-$packing.grib2" 2>/dev/null \
    || { echo "FAIL: gdal_translate -of GRIB -co DATA_ENCODING=$packing"; exit 2; }
done
gdal_translate -q -of GRIB -b 1 -co DATA_ENCODING=JPEG2000 "$gfs" "$work/gfs-soilw-JPEG2000.grib2" 2>/dev/null \
  || { echo "FAIL: gdal_translate -of GRIB soil moisture"; exit 2; }

# name|file|message
pairs=(
  "hrrr-refc|$hrrr|1"
  "hrrr-tmp|$hrrr|2"
  "hrrr-alaska-tmp|$hrrr_alaska|1"
  "gfs-soilw|$gfs|1"
  "gfs-tmp|$gfs|2"
  "ecmwf-2t|$ecmwf|1"
  "ecmwf-sd|$ecmwf|2"
  "mrms|$mrms|1"
  "gdal-simple|$work/gfs-tmp-SIMPLE_PACKING.grib2|1"
  "gdal-complex|$work/gfs-tmp-COMPLEX_PACKING.grib2|1"
  "gdal-ieee|$work/gfs-tmp-IEEE_FLOATING_POINT.grib2|1"
  "gdal-jpeg2000|$work/gfs-tmp-JPEG2000.grib2|1"
  "gdal-jpeg2000-soilw|$work/gfs-soilw-JPEG2000.grib2|1"
)
refused=(
  "gfs-gaussian-soilw|$gfs_gaussian|1|the engine takes square cells"
  "gfs-gaussian-tmp|$gfs_gaussian|2|the engine takes square cells"
)

layers=$work/layers.toml
: >"$layers"
for entry in "${pairs[@]}" "${refused[@]}"; do
  IFS='|' read -r name file message _ <<<"$entry"
  printf '[[layer]]\nname = "%s"\nsource = { kind = "grib", path = "%s", message = %s }\n\n' \
    "$name" "$file" "$message" >>"$layers"
done

: >"$work/pairs.txt"
for entry in "${pairs[@]}"; do
  IFS='|' read -r name file message <<<"$entry"
  # gdal turns kelvin into celsius unless told to keep the file's units
  gdal_translate -q --config GRIB_NORMALIZE_UNITS NO -b "$message" "$file" "$work/$name-gdal.tif" 2>/dev/null \
    || { echo "FAIL: gdal_translate -b $message $file"; exit 2; }
  # a global lat/lon grid is cut to gdal's extent, since geoplumb's own extent repeats the column at 180 degrees
  grid=$(python3 -I - "$work/$name-gdal.tif" <<'EOF'
import sys
from osgeo import gdal, osr
gdal.UseExceptions()
dataset = gdal.Open(sys.argv[1])
if osr.SpatialReference(wkt=dataset.GetProjection()).IsGeographic():
    x, pixel_x, _, y, _, pixel_y = dataset.GetGeoTransform()
    bbox = [x, y + dataset.RasterYSize * pixel_y, x + dataset.RasterXSize * pixel_x, y]
    print(f"--bbox={','.join(map(repr, bbox))}")
EOF
  ) || exit 2
  # shellcheck disable=SC2086
  "$geoplumb" run "$layers" "$name" $grid --format gtiff -o "$work/$name-geoplumb.tif" 2>"$work/$name.err" \
    || { echo "RESULT $name: geoplumb run failed: $(tail -1 "$work/$name.err") FAIL"; echo "$name|failed" >>"$work/pairs.txt"; continue; }
  echo "$name|geoplumb run $name $grid|gdal_translate --config GRIB_NORMALIZE_UNITS NO -b $message $(basename "$file")" >>"$work/pairs.txt"
done

refusals_failed=0
for entry in "${refused[@]}"; do
  IFS='|' read -r name file message expected <<<"$entry"
  if "$geoplumb" run "$layers" "$name" --format gtiff -o "$work/$name-geoplumb.tif" 2>"$work/$name.err"; then
    echo "RESULT $name: geoplumb read $(basename "$file") message $message, expected a refusal FAIL"
    refusals_failed=1
  elif grep -q "$expected" "$work/$name.err"; then
    echo "RESULT $name: refused, $(grep -o "cells are [^,]*" "$work/$name.err" | head -1) PASS"
  else
    echo "RESULT $name: refused with $(tail -1 "$work/$name.err") FAIL"
    refusals_failed=1
  fi
done

python3 -I - "$work" "$refusals_failed" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
failures = int(sys.argv[2])
for line in (work / "pairs.txt").read_text().splitlines():
    name, *commands = line.split("|")
    if commands == ["failed"]:
        failures += 1
        continue
    ours_command, theirs_command = commands
    ours, theirs = gdal.Open(str(work / f"{name}-geoplumb.tif")), gdal.Open(str(work / f"{name}-gdal.tif"))
    x, y = ours.GetRasterBand(1).ReadAsArray(), theirs.GetRasterBand(1).ReadAsArray()
    ours_crs, theirs_crs = osr.SpatialReference(wkt=ours.GetProjection()), osr.SpatialReference(wkt=theirs.GetProjection())
    problems = []
    if x.shape != y.shape:
        problems.append(f"size {x.shape} against {y.shape}")
    geographic = theirs_crs.IsGeographic()
    tolerance = 1e-9 if geographic else 1e-3
    if any(abs(a - b) > tolerance for a, b in zip(ours.GetGeoTransform(), theirs.GetGeoTransform())):
        problems.append(f"geotransform {ours.GetGeoTransform()} against {theirs.GetGeoTransform()}")
    if geographic and not ours_crs.IsGeographic():
        problems.append(f"crs {ours_crs.GetName()} is not geographic")
    if not geographic and not ours_crs.IsSame(theirs_crs, ["IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES"]):
        problems.append(f"crs {ours_crs.ExportToProj4()} against {theirs_crs.ExportToProj4()}")
    cells = absent = 0
    if not problems:
        theirs_nodata = theirs.GetRasterBand(1).GetNoDataValue()
        ours_absent = numpy.isnan(x)
        theirs_absent = numpy.isnan(y) | (y == theirs_nodata if theirs_nodata is not None else False)
        same = (x == y) | (ours_absent & theirs_absent)
        cells, absent = x.size, int(ours_absent.sum())
        if (~same).any():
            difference = numpy.abs(x - y)[~same]
            problems.append(f"{int((~same).sum())} of {cells} cells differ, max {numpy.nanmax(difference)}")
    summary = "; ".join(problems) if problems else f"{cells} cells equal, {absent} of them nodata"
    verdict = "FAIL" if problems else "PASS"
    print(f"RESULT {name}: {ours_command} against {theirs_command}: {summary} {verdict}")
    failures += bool(problems)
print("PROOF FAIL" if failures else "PROOF PASS")
sys.exit(1 if failures else 0)
EOF
