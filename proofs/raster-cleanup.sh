#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/raster-cleanup.sh
# writes fill_nodata, sieve and proximity layers with geoplumb run on the raster's own grid, and the same rasters
# with gdal_fillnodata, gdal_sieve and gdal_proximity from GDAL's python utilities:
# fill_nodata over copernicus glo-30 n46 e007 with three holes cut in it as nodata -9999, one on its top edge and one
# whose middle lies past the maximum distance, at -md 100 and at -md 50 -si 2;
# sieve over a 1024 x 1024 esa worldcover window with a 100 x 200 block set to its nodata 0, at -st 10 -4 and -st 25 -8;
# proximity over the same window from water, from built-up and snow in georeferenced units within 0.002 degrees, and
# as a fixed buffer of 20 pixels around trees with -use_input_nodata.
# thresholds, fixed before the first run:
# every gdal output differs from its input, or for proximity holds more than two distinct values, so the op shows;
# geoplumb run gives gdal's grid and equals gdal's output in every cell, nodata included
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

# lon 7.500 to 7.585 and lat 46.415 to 46.500, the polygonize.sh window
gdal_translate -q -srcwin 18000 18000 1024 1024 "$worldcover" "$work/window.tif" || { echo "FAIL: gdal_translate"; exit 1; }
python3 -I - "$work" "$dem" <<'EOF' || { echo "FAIL: cutting the inputs"; exit 1; }
import sys

from osgeo import gdal

gdal.UseExceptions()
work, dem = sys.argv[1], sys.argv[2]


def write_tiled(source, path, edit):
    memory = gdal.GetDriverByName("MEM").CreateCopy("", source)
    band = memory.GetRasterBand(1)
    values = band.ReadAsArray()
    nodata = edit(values)
    band.SetNoDataValue(nodata)
    band.WriteArray(values)
    gdal.GetDriverByName("GTiff").CreateCopy(path, memory, options=["TILED=YES", "COMPRESS=DEFLATE"])


def block_of_nodata(classes):
    classes[600:700, 100:300] = 0
    return 0


def holes(heights):
    heights[0:60, 200:400] = -9999
    heights[1000:1120, 1500:1800] = -9999
    heights[2500:2900, 2500:2760] = -9999
    return -9999


write_tiled(gdal.Open(f"{work}/window.tif"), f"{work}/landcover.tif", block_of_nodata)
write_tiled(gdal.Open(dem), f"{work}/dem.tif", holes)
EOF

cat >"$work/layers.toml" <<EOF
[[layer]]
name = "fill_md100"
source = { kind = "cog", path = "$work/dem.tif" }

[[layer.op]]
kind = "fill_nodata"
maximum_distance = 100.0

[[layer]]
name = "fill_md50_si2"
source = { kind = "cog", path = "$work/dem.tif" }

[[layer.op]]
kind = "fill_nodata"
maximum_distance = 50.0
smoothing_iterations = 2

[[layer]]
name = "sieve_st10_4"
source = { kind = "cog", path = "$work/landcover.tif", value_kind = "categorical" }

[[layer.op]]
kind = "sieve"
threshold = 10
connectedness = 4

[[layer]]
name = "sieve_st25_8"
source = { kind = "cog", path = "$work/landcover.tif", value_kind = "categorical" }

[[layer.op]]
kind = "sieve"
threshold = 25
connectedness = 8

[[layer]]
name = "proximity_water"
source = { kind = "cog", path = "$work/landcover.tif", value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }

[[layer.op]]
kind = "proximity"
values = [80]

[[layer]]
name = "proximity_georeferenced"
source = { kind = "cog", path = "$work/landcover.tif", value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }

[[layer.op]]
kind = "proximity"
values = [50, 70]
distance_units = "georeferenced"
maximum_distance = 0.002
nodata = -1.0

[[layer]]
name = "proximity_buffer"
source = { kind = "cog", path = "$work/landcover.tif", value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }

[[layer.op]]
kind = "proximity"
values = [10]
maximum_distance = 20.0
fixed_buffer_value = 1.0
use_input_nodata = true
nodata = 255.0
EOF

# name, input, gdal program and its options
cases="fill_md100:dem:gdal_fillnodata:-md 100 -si 0
fill_md50_si2:dem:gdal_fillnodata:-md 50 -si 2
sieve_st10_4:landcover:gdal_sieve:-st 10 -4
sieve_st25_8:landcover:gdal_sieve:-st 25 -8
proximity_water:landcover:gdal_proximity:-values 80
proximity_georeferenced:landcover:gdal_proximity:-values 50,70 -distunits GEO -maxdist 0.002 -nodata -1
proximity_buffer:landcover:gdal_proximity:-values 10 -maxdist 20 -fixed-buf-val 1 -use_input_nodata YES -nodata 255"
checks=()
while IFS=: read -r name input program options; do
  checks+=("$name:$input")
  "$geoplumb" run "$work/layers.toml" "$name" -o "$work/$name.geoplumb.tif" >"$work/$name.log" 2>&1 \
    || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  # shellcheck disable=SC2086
  python3 -I -m "osgeo_utils.$program" -q $options "$work/$input.tif" "$work/$name.gdal.tif" \
    || { echo "FAIL: $program on $name"; exit 1; }
done <<<"$cases"

python3 -I - "$work" "${checks[@]}" <<'EOF'
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []
inconclusive = []


def cells(path):
    # gdal's python bindings free a dataset nothing names, and its bands with it
    dataset = gdal.Open(path)
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(numpy.float64)
    nodata = band.GetNoDataValue()
    if nodata is not None and not numpy.isnan(nodata):
        values[values == nodata] = numpy.nan
    return values, dataset.GetGeoTransform()


def equal(left, right):
    return (left == right) | (numpy.isnan(left) & numpy.isnan(right))


for check in sys.argv[2:]:
    name, input_name = check.split(":")
    failures_before = len(failures)
    ours, ours_transform = cells(f"{work}/{name}.geoplumb.tif")
    theirs, theirs_transform = cells(f"{work}/{name}.gdal.tif")
    before, _ = cells(f"{work}/{input_name}.tif")
    if name.startswith("proximity"):
        distinct = len(numpy.unique(theirs[numpy.isfinite(theirs)]))
        if distinct <= 2:
            inconclusive.append(f"{name}: gdal's output holds {distinct} distinct values")
    elif equal(theirs, before).all():
        inconclusive.append(f"{name}: gdal's output equals its input")
    if ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb {ours.shape}, gdal {theirs.shape}")
        continue
    if any(abs(a - b) > 1e-12 for a, b in zip(ours_transform, theirs_transform)):
        failures.append(f"{name}: geotransform {ours_transform}, gdal {theirs_transform}")
    differing = ~equal(ours, theirs)
    changed = int((~equal(theirs, before)).sum())
    if differing.any():
        row, column = numpy.argwhere(differing)[0]
        failures.append(f"{name}: {int(differing.sum())} cells differ, first at row {row} column {column}: "
                        f"geoplumb {ours[row, column]}, gdal {theirs[row, column]}")
    print(f"RESULT {name}: gdal changes {changed} of {theirs.size} input cells and leaves {int(numpy.isnan(theirs).sum())} nodata, "
          f"{int(differing.sum())} cells differ {'PASS' if len(failures) == failures_before else 'FAIL'}")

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
