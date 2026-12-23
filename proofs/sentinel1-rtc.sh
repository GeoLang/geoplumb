#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> proofs/sentinel1-rtc.sh
# a stac layer with sas_token over one sentinel-1 rtc scene of planetary computer, vv and vh, against gdal_translate
# of the same two files, read through /vsicurl/ with a token of the same url. the scene is 29168 x 21312 pixels of 10 m,
# so its overviews of 20, 40, 80 and 160 m have whole pixels. the two after them do not, and are left out: gdal rounds
# their size, so their pixels are not multiples of 10 m. each window is 1280 x 960 pixels from the same corner, and the
# 160 m one is most of the scene, with the nodata around it.
# thresholds, fixed before the first run: at 10 m and at each overview both outputs have the same grid and every cell of
# both bands is equal, nodata included, and at least 10% of the cells of each band are valid.
# INCONCLUSIVE when the file has another size or overviews than the ones above
set -uo pipefail

geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
token_url=https://planetarycomputer.microsoft.com/api/sas/v1/token/sentinel-1-rtc
scene=https://sentinel1euwestrtc.blob.core.windows.net/sentinel1-grd-rtc/GRD/2025/8/19/IW/DV/S1C_IW_GRDH_1SDV_20250819T053417_20250819T053442_003737_007770_57A3/measurement
datetime=2025-08-19T05:34:30.397961Z
left=321530
top=5292100
column=7680
row=5120
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# gdal requests a directory listing for every /vsicurl/ file it opens unless this is EMPTY_DIR
export GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR

cat >"$work/layers.toml" <<TOML
[[layer]]
name = "scene"
source = { kind = "stac", api = "https://planetarycomputer.microsoft.com/api/stac/v1", collection = "sentinel-1-rtc", assets = ["vv", "vh"], bbox = [7.6, 46.4, 8.1, 46.7], datetime = "$datetime", sas_token = { url = "$token_url", storage_host = "sentinel1euwestrtc.blob.core.windows.net" } }
TOML

token=$(curl -sSf --retry 5 "$token_url" | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["token"])') \
  || { echo "FAIL: no token from $token_url"; exit 1; }

for level in 0 1 2 3 4; do
  resolution=$((10 << level))
  west=$((left + column * 10))
  north=$((top - row * 10))
  east=$((west + 1280 * resolution))
  south=$((north - 960 * resolution))
  "$geoplumb" run "$work/layers.toml" scene --bbox "$west,$south,$east,$north" --crs EPSG:32632 \
    --resolution "$resolution" -o "$work/geoplumb.$level.tif" \
    || { echo "FAIL: geoplumb run at $resolution m"; exit 1; }
  overview=NONE
  [[ $level -gt 0 ]] && overview=$((level - 1))
  for band in vv vh; do
    gdal_translate -q -ovr "$overview" -srcwin $column $row $((1280 << level)) $((960 << level)) \
      "/vsicurl/$scene/iw-$band.rtc.tiff?$token" "$work/gdal.$band.$level.tif" \
      || { echo "FAIL: gdal_translate of $band at $resolution m"; exit 1; }
  done
done

python3 -I - "$work" "/vsicurl/$scene/iw-vv.rtc.tiff?$token" <<'PYTHON'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []

image = gdal.Open(sys.argv[2])
band = image.GetRasterBand(1)
sizes = [(band.GetOverview(index).XSize, band.GetOverview(index).YSize) for index in range(min(4, band.GetOverviewCount()))]
if (image.RasterXSize, image.RasterYSize) != (29168, 21312) or sizes != [(14584, 10656), (7292, 5328), (3646, 2664), (1823, 1332)]:
    print(f"INCONCLUSIVE: the file is {image.RasterXSize} x {image.RasterYSize} with overviews {sizes}")
    sys.exit(4)


def with_nan(raster_band):
    values = raster_band.ReadAsArray().astype(numpy.float64)
    if raster_band.GetNoDataValue() is not None:
        values[values == raster_band.GetNoDataValue()] = numpy.nan
    return values


for level in range(5):
    ours = gdal.Open(str(work / f"geoplumb.{level}.tif"))
    for index, name in enumerate(["vv", "vh"], start=1):
        theirs = gdal.Open(str(work / f"gdal.{name}.{level}.tif"))
        label = f"{name} at {10 << level} m"
        same_grid = (ours.RasterXSize, ours.RasterYSize) == (theirs.RasterXSize, theirs.RasterYSize) == (1280, 960) and all(
            abs(a - b) < 1e-6 for a, b in zip(ours.GetGeoTransform(), theirs.GetGeoTransform()))
        if not same_grid or ours.RasterCount != 2:
            failures.append(f"{label}: geoplumb {ours.RasterXSize} x {ours.RasterYSize} x {ours.RasterCount} {ours.GetGeoTransform()}, "
                            f"gdal {theirs.RasterXSize} x {theirs.RasterYSize} {theirs.GetGeoTransform()}")
            print(f"RESULT {label}: grids differ FAIL")
            continue
        a, b = with_nan(ours.GetRasterBand(index)), with_nan(theirs.GetRasterBand(1))
        unequal = int((~((a == b) | (numpy.isnan(a) & numpy.isnan(b)))).sum())
        valid = float((~numpy.isnan(b)).mean())
        both = ~numpy.isnan(a) & ~numpy.isnan(b)
        largest = float(numpy.abs(a[both] - b[both]).max()) if both.any() else 0.0
        passed = unequal == 0 and valid >= 0.1
        if not passed:
            failures.append(f"{label}: {unequal} of {a.size} cells differ, {valid:.1%} valid")
        print(f"RESULT {label}: {a.size} cells, {valid:.2%} valid, {unequal} differ, largest difference {largest:g} "
              f"{'PASS' if passed else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
PYTHON
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  4) echo "INCONCLUSIVE: see the line above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
