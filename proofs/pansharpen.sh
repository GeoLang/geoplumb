#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<otb 10.0.0> proofs/pansharpen.sh
# sharpens multispectral images with a pansharpen fan-in and with otb's BundleToPerfectSensor and Pansharpening, both
# with method rcs and otb's defaults. the images are cut from esa's pleiades neo and spot 6 sensor products,
# orthorectified to utm 31n by gdalwarp -rpc at height 0 with -r cubic, uint16, panchromatic windows of 2001 x 1800
# pixels with the multispectral pixel four times as wide:
# pneo: six bands at 1.2 m whose pixel edges fall on the 0.3 m panchromatic ones, starting 10 multispectral pixels
# before the panchromatic image and ending 40 before its east and south edges;
# spot6: four bands at 6 m covering the 1.5 m panchromatic image, whose grid is shifted by 0.37 and 0.61 of its pixels;
# spot6_nodata: the same products around the middle of the scene's first column, both with nodata 0 past the scene;
# pneo_rcs: Pansharpening alone, on the pneo panchromatic image and otb's Superimpose of the pneo bands onto it.
# otb writes 0 where geoplumb's float32 output is nan, and it averages and interpolates nodata 0 as a value, so cells
# whose smoothing window or 5 x 5 multispectral cells include nodata are not compared.
# thresholds, fixed before the first run:
# on every case at least half of the compared values differ by more than 1 from otb's Superimpose, so the sharpening
# shows, and the nodata case has at least 10% absent cells and at most 10% of the others uncompared;
# geoplumb run gives the panchromatic grid and one float32 band per multispectral band, nan in exactly the cells whose
# panchromatic pixel is nodata or whose centre is outside the multispectral image or in a nodata pixel of it, otb's
# value is 0 in the cells outside the multispectral image and in panchromatic nodata, and every compared value is
# within a millionth of otb's value plus 0.0001
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "${esa_dimaps[@]#*|}"

dimap_path() {
  local entry
  for entry in "${esa_dimaps[@]}"; do
    [ "${entry%%|*}" = "$1" ] && echo "${entry#*|}"
  done
}

# name, product, image column and row at the window's centre as fractions of the panchromatic image, panchromatic pixel
# size, shift of the panchromatic grid in its pixels, multispectral pixels past the west and north edges and past the
# east and south edges, gdalwarp nodata options
cases="pneo:pneo:0.5:0.5:0.3:0:0:10:-40:
spot6:spot6:0.5:0.5:1.5:0.37:0.61:12:12:
spot6_nodata:spot6:0:0.5:1.5:0:0:12:12:-srcnodata 0 -dstnodata 0"
names=""
while IFS=: read -r name product centre_column centre_row pixel shift_x shift_y before after nodata; do
  names="$names $name"
  panchromatic=$(dimap_path "${product}_pan")
  multispectral=$(dimap_path "${product}_ms")
  windows=$(python3 -I - "$panchromatic" "$centre_column" "$centre_row" "$pixel" "$shift_x" "$shift_y" "$before" "$after" <<'EOF'
import math
import sys

from osgeo import gdal

gdal.UseExceptions()
dataset = gdal.Open(sys.argv[1])
centre_column, centre_row, pixel, shift_x, shift_y, before, after = map(float, sys.argv[2:])
to_utm = gdal.Transformer(dataset, None, ["METHOD=RPC", "RPC_HEIGHT=0", "DST_SRS=EPSG:32631"])
_, (x, y, _) = to_utm.TransformPoint(0, centre_column * dataset.RasterXSize, centre_row * dataset.RasterYSize)
columns, rows = 2001, 1800
coarse = 4 * pixel
west = math.floor((x - columns * pixel / 2) / coarse) * coarse
north = math.ceil((y + rows * pixel / 2) / coarse) * coarse
print(west + shift_x * pixel, north - (shift_y + rows) * pixel, west + (shift_x + columns) * pixel,
      north - shift_y * pixel)
print(west - before * coarse, north - (rows // 4 + after) * coarse, west + (columns // 4 + after) * coarse,
      north + before * coarse)
EOF
  ) || { echo "FAIL: placing the $name window"; exit 1; }
  { read -r panchromatic_window; read -r multispectral_window; } <<<"$windows"
  coarse_pixel=$(python3 -c "print(4 * $pixel)")
  # shellcheck disable=SC2086
  gdalwarp -q -rpc -to RPC_HEIGHT=0 -et 0 -t_srs EPSG:32631 -nomd -r cubic $nodata -te $panchromatic_window \
    -ts 2001 1800 -co TILED=YES "$panchromatic" "$work/$name.panchromatic.tif" \
    || { echo "FAIL: gdalwarp of the $name panchromatic image"; exit 1; }
  # shellcheck disable=SC2086
  gdalwarp -q -rpc -to RPC_HEIGHT=0 -et 0 -t_srs EPSG:32631 -nomd -r cubic $nodata -te $multispectral_window \
    -tr "$coarse_pixel" "$coarse_pixel" -co TILED=YES "$multispectral" "$work/$name.multispectral.tif" \
    || { echo "FAIL: gdalwarp of the $name multispectral image"; exit 1; }
  run_otb Superimpose -inr "$work/$name.panchromatic.tif" -inm "$work/$name.multispectral.tif" -mode default \
    -out "$work/$name.upsampled.tif" float >"$work/$name.superimpose.log" 2>&1 </dev/null \
    || { cat "$work/$name.superimpose.log"; echo "FAIL: Superimpose on $name"; exit 1; }
  run_otb BundleToPerfectSensor -inp "$work/$name.panchromatic.tif" -inxs "$work/$name.multispectral.tif" \
    -mode default -method rcs -out "$work/$name.otb.tif" float >"$work/$name.otb.log" 2>&1 </dev/null \
    || { cat "$work/$name.otb.log"; echo "FAIL: BundleToPerfectSensor on $name"; exit 1; }
done <<<"$cases"

names="$names pneo_rcs"
cp "$work/pneo.panchromatic.tif" "$work/pneo_rcs.panchromatic.tif"
cp "$work/pneo.upsampled.tif" "$work/pneo_rcs.multispectral.tif"
cp "$work/pneo.upsampled.tif" "$work/pneo_rcs.upsampled.tif"
run_otb Pansharpening -inp "$work/pneo_rcs.panchromatic.tif" -inxs "$work/pneo_rcs.multispectral.tif" -method rcs \
  -out "$work/pneo_rcs.otb.tif" float >"$work/pneo_rcs.otb.log" 2>&1 </dev/null \
  || { cat "$work/pneo_rcs.otb.log"; echo "FAIL: Pansharpening on pneo_rcs"; exit 1; }

for name in $names; do
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
fanin = { kind = "pansharpen" }
gray = { min = 0.0, max = 4096.0 }

[[layer.input]]
source = { kind = "cog", path = "$work/$name.panchromatic.tif" }

[[layer.input]]
source = { kind = "cog", path = "$work/$name.multispectral.tif" }
TOML
  "$geoplumb" run "$work/$name.toml" "$name" --format gtiff -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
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


def any_within(cells, radius):
    # sums over a square window from a summed-area table
    padded = numpy.pad(cells.astype(numpy.int64), ((radius + 1, radius), (radius + 1, radius)))
    table = padded.cumsum(0).cumsum(1)
    side = 2 * radius + 1
    return table[side:, side:] - table[:-side, side:] - table[side:, :-side] + table[:-side, :-side] > 0


for name in sys.argv[2:]:
    failures_before = len(failures)
    panchromatic, multispectral, upsampled, theirs_dataset, ours_dataset = (
        gdal.Open(str(work / f"{name}.{kind}.tif"))
        for kind in ["panchromatic", "multispectral", "upsampled", "otb", "run"])
    types = {gdal.GetDataTypeName(ours_dataset.GetRasterBand(band + 1).DataType) for band in range(ours_dataset.RasterCount)}
    if (ours_dataset.RasterCount, types) != (multispectral.RasterCount, {"Float32"}):
        failures.append(f"{name}: {ours_dataset.RasterCount} bands of {types}, not {multispectral.RasterCount} of Float32")
        continue
    size = (panchromatic.RasterXSize, panchromatic.RasterYSize)
    if (ours_dataset.RasterXSize, ours_dataset.RasterYSize) != size:
        failures.append(f"{name}: {ours_dataset.RasterXSize} x {ours_dataset.RasterYSize} pixels, not {size}")
        continue
    grid = panchromatic.GetGeoTransform()
    if any(abs(a - b) > 1e-6 for a, b in zip(ours_dataset.GetGeoTransform(), grid)):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, the panchromatic image's is {grid}")
    nodata = panchromatic.GetRasterBand(1).GetNoDataValue()
    panchromatic_absent = panchromatic.ReadAsArray() == nodata if nodata is not None else numpy.zeros(size[::-1], bool)
    coarse_grid = multispectral.GetGeoTransform()
    columns = numpy.floor((grid[0] + (numpy.arange(size[0]) + 0.5) * grid[1] - coarse_grid[0]) / coarse_grid[1]).astype(int)
    rows = numpy.floor((grid[3] + (numpy.arange(size[1]) + 0.5) * grid[5] - coarse_grid[3]) / coarse_grid[5]).astype(int)
    inside = numpy.logical_and.outer((rows >= 0) & (rows < multispectral.RasterYSize),
                                     (columns >= 0) & (columns < multispectral.RasterXSize))
    at = numpy.ix_(rows.clip(0, multispectral.RasterYSize - 1), columns.clip(0, multispectral.RasterXSize - 1))
    near_panchromatic_absent = any_within(panchromatic_absent, 9)
    compared_total = sharpened_total = absent_total = uncompared_total = 0
    largest = 0.0
    for band in range(1, multispectral.RasterCount + 1):
        coarse_band = multispectral.GetRasterBand(band)
        coarse_nodata = coarse_band.GetNoDataValue()
        coarse = coarse_band.ReadAsArray()
        coarse_absent = coarse == coarse_nodata if coarse_nodata is not None else numpy.zeros(coarse.shape, bool)
        absent = panchromatic_absent | ~inside | coarse_absent[at]
        near_absent = near_panchromatic_absent | (any_within(coarse_absent, 2)[at] & inside)
        ours = ours_dataset.GetRasterBand(band).ReadAsArray()
        theirs = theirs_dataset.GetRasterBand(band).ReadAsArray()
        without_sharpening = upsampled.GetRasterBand(band).ReadAsArray()
        wrong_absent = int((numpy.isnan(ours) != absent).sum())
        if wrong_absent:
            row, column = numpy.argwhere(numpy.isnan(ours) != absent)[0]
            failures.append(f"{name} band {band}: {wrong_absent} cells are nan in one of geoplumb's output and the "
                            f"expected cells, first at row {row} column {column}")
            continue
        filled = int((theirs[panchromatic_absent | ~inside] != 0).sum())
        if filled:
            failures.append(f"{name} band {band}: otb has {filled} values other than 0 in cells with no input")
        compared = ~absent & ~near_absent
        ours, theirs = ours[compared].astype(float), theirs[compared].astype(float)
        difference = numpy.abs(ours - theirs)
        beyond = difference > 1e-6 * numpy.abs(theirs) + 1e-4
        if beyond.any():
            worst = difference.argmax()
            row, column = numpy.argwhere(compared)[worst]
            failures.append(f"{name} band {band}: {int(beyond.sum())} values differ, most at row {row} column {column}: "
                            f"geoplumb {ours[worst]}, otb {theirs[worst]}")
        largest = max(largest, float(difference.max()))
        compared_total += compared.sum()
        sharpened_total += (numpy.abs(theirs - without_sharpening[compared]) > 1).sum()
        absent_total += absent.sum()
        uncompared_total += (~absent & near_absent).sum()
    values = size[0] * size[1] * multispectral.RasterCount
    if sharpened_total < compared_total / 2:
        inconclusive.append(f"{name}: sharpening changes {sharpened_total} of {compared_total} values by more than 1")
    if name.endswith("nodata") and (absent_total < values / 10 or uncompared_total > (values - absent_total) / 10):
        inconclusive.append(f"{name}: {absent_total} of {values} values are absent and {uncompared_total} next to nodata")
    print(f"RESULT {name}: {compared_total} values compared, {absent_total} absent, {uncompared_total} next to nodata, "
          f"sharpening changes {sharpened_total} by more than 1, largest difference {largest:.2g} "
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
