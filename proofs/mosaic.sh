#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/mosaic.sh
# joins overlapping rasters with a mosaic layer and with gdal_merge -n <nodata> -a_nodata <nodata> -init <nodata>, the
# inputs in reverse order since a mosaic takes its first input with a value and gdal_merge puts its last file on top:
# two 2400 px wide windows of copernicus glo-30 n46 e007 overlapping by 1200 px, the eastern one raised by 1000 m, with
# cells under 900 m in the western and under 1500 m in the eastern as nodata, and three 2400 px esa worldcover windows
# offset by 1200 px with class 10 in each as nodata, read as categorical.
# thresholds, fixed before the first run:
# in every case the top input covers at least 10% and the lower inputs at least 10% of gdal's output, and at least 1%
# is nodata, so both the order and the holes show;
# geoplumb run gives gdal_merge's grid, sample type and nodata cells, and every other cell equal. run writes float
# nodata cells as NaN with no nodata declared, so on the float input a NaN in geoplumb's output is a nodata cell
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

python3 -I - "$dem" "$worldcover" "$work" <<'EOF' || { echo "FAIL: writing the inputs"; exit 1; }
import sys
from pathlib import Path

from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[3])


def write(path, source, column, row, values, nodata):
    origin_x, pixel_x, _, origin_y, _, pixel_y = source.GetGeoTransform()
    memory = gdal.GetDriverByName("MEM").Create("", values.shape[1], values.shape[0], 1,
                                                source.GetRasterBand(1).DataType)
    memory.SetGeoTransform((origin_x + column * pixel_x, pixel_x, 0, origin_y + row * pixel_y, 0, pixel_y))
    memory.SetProjection(source.GetProjection())
    band = memory.GetRasterBand(1)
    band.SetNoDataValue(nodata)
    band.WriteArray(values)
    gdal.GetDriverByName("COG").CreateCopy(str(work / path), memory, options=["COMPRESS=DEFLATE"])


dem = gdal.Open(sys.argv[1])
west = dem.ReadAsArray(0, 0, 2400, 3600)
west[west < 900] = -32768
write("dem_west.tif", dem, 0, 0, west, -32768)
east = dem.ReadAsArray(1200, 0, 2400, 3600)
east[east < 1500] = -32768
east[east != -32768] += 1000
write("dem_east.tif", dem, 1200, 0, east, -32768)

worldcover = gdal.Open(sys.argv[2])
for index in range(3):
    offset = 18000 + 1200 * index
    window = worldcover.ReadAsArray(offset, offset, 2400, 2400)
    window[window == 10] = 0
    write(f"worldcover_{index}.tif", worldcover, offset, offset, window, 0)
EOF

# name, nodata, value kind, inputs in mosaic order, top first
cases="dem:-32768:continuous:dem_east dem_west
worldcover:0:categorical:worldcover_2 worldcover_1 worldcover_0"
while IFS=: read -r name nodata value_kind inputs; do
  echo "[[layer]]
name = \"$name\"
fanin = { kind = \"mosaic\" }
gray = { min = 0.0, max = 1.0 }" >"$work/$name.toml"
  merge_order=()
  for input in $inputs; do
    printf '\n[[layer.input]]\nsource = { kind = "cog", path = "%s", value_kind = "%s" }\n' "$work/$input.tif" "$value_kind" \
      >>"$work/$name.toml"
    merge_order=("$work/$input.tif" "${merge_order[@]}")
  done
  python3 -I -m osgeo_utils.gdal_merge -q -n "$nodata" -a_nodata "$nodata" -init "$nodata" -of GTiff \
    -o "$work/$name.gdal.tif" "${merge_order[@]}" >"$work/$name.gdal.log" 2>&1 \
    || { cat "$work/$name.gdal.log"; echo "FAIL: gdal_merge on $name"; exit 1; }
  read -r west south east north pixel epsg < <(file_grid "$work/$name.gdal.tif")
  [ -n "${epsg:-}" ] || { echo "INCONCLUSIVE: no square-pixel grid with an epsg code for $name"; exit 1; }
  run_args=("$work/$name.toml" "$name" --bbox "$west,$south,$east,$north" --crs "EPSG:$epsg" --resolution "$pixel")
  "$geoplumb" run "${run_args[@]}" -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  echo "$name $inputs" >>"$work/inputs.txt"
done <<<"$cases"

python3 -I - "$work" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []


def cells_with_value(path, grid):
    dataset = gdal.Open(str(path))
    origin_x, pixel_x, _, origin_y, _, pixel_y = grid.GetGeoTransform()
    column = round((dataset.GetGeoTransform()[0] - origin_x) / pixel_x)
    row = round((dataset.GetGeoTransform()[3] - origin_y) / pixel_y)
    band = dataset.GetRasterBand(1)
    mask = numpy.zeros((grid.RasterYSize, grid.RasterXSize), dtype=bool)
    mask[row:row + dataset.RasterYSize, column:column + dataset.RasterXSize] = band.ReadAsArray() != band.GetNoDataValue()
    return mask


for line in (work / "inputs.txt").read_text().splitlines():
    name, *inputs = line.split()
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.gdal.tif"))
    theirs_band = theirs_dataset.GetRasterBand(1)
    theirs = theirs_band.ReadAsArray()
    nodata = theirs_band.GetNoDataValue()
    top = cells_with_value(work / f"{inputs[0]}.tif", theirs_dataset)
    below = numpy.zeros_like(top)
    for input in inputs[1:]:
        below |= cells_with_value(work / f"{input}.tif", theirs_dataset)
    below &= ~top
    holes = theirs == nodata
    for label, fraction, least in [("the top input", top.mean(), 0.1), ("the lower inputs", below.mean(), 0.1),
                                   ("nodata", holes.mean(), 0.01)]:
        if fraction < least:
            inconclusive.append(f"{name}: {label} covers {fraction:.2%} of gdal's output")
    ours_band = ours_dataset.GetRasterBand(1)
    float_without_nodata = theirs.dtype.kind == "f" and ours_band.GetNoDataValue() is None
    if ours_dataset.RasterCount != 1 or ours_band.DataType != theirs_band.DataType or not (
            float_without_nodata or ours_band.GetNoDataValue() == nodata):
        failures.append(f"{name}: {ours_dataset.RasterCount} bands of {gdal.GetDataTypeName(ours_band.DataType)} with nodata "
                        f"{ours_band.GetNoDataValue()}, gdal {gdal.GetDataTypeName(theirs_band.DataType)} with nodata {nodata}")
        continue
    ours = ours_band.ReadAsArray()
    if float_without_nodata:
        ours[numpy.isnan(ours)] = nodata
    if ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb {ours.shape}, gdal {theirs.shape}")
        continue
    if any(abs(a - b) > 1e-9 for a, b in zip(ours_dataset.GetGeoTransform(), theirs_dataset.GetGeoTransform())):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, gdal {theirs_dataset.GetGeoTransform()}")
    differing = ours != theirs
    if differing.any():
        row, col = numpy.argwhere(differing)[0]
        failures.append(f"{name}: {int(differing.sum())} cells differ, first at row {row} col {col}: geoplumb {ours[row, col]}, "
                        f"gdal {theirs[row, col]}")
    print(f"RESULT {name}: {len(inputs)} inputs, the top one {top.mean():.2%}, the lower ones {below.mean():.2%} and nodata "
          f"{holes.mean():.2%} of gdal's output, {int(differing.sum())} of {differing.size} cells differ "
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
