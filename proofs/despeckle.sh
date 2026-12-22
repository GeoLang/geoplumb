#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> OTB_DIR=<otb 10.0.0> proofs/despeckle.sh
# the despeckle op against OTB 10.0.0's Despeckle with lee, kuan, frost and gammamap at radius 1 and 3, on a 1024 x 1024
# cut of the vv band of a sentinel-1 rtc scene of planetary computer over the swiss plateau, linear power as float32.
# looks is 4.5 and deramp 0.125, which OTB's float32 parameters have exactly. OTB repeats the raster's edge pixels where
# geoplumb leaves them out, so cells within the radius of an edge are left out. OTB also writes the plain mean where the
# window's variance is under 1e-10, whatever the power, so those cells are left out too.
# thresholds, fixed before the first run: the cut has no nodata; both outputs have the cut's grid; at most 1 in 1000
# cells away from the edge is left out for its variance; every other cell is within 1e-5 of OTB's, relative to OTB's,
# as OTB writes float32; and every filter changes at least 70% of the cells, gammamap keeping strong reflectors
set -uo pipefail

source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
token_url=https://planetarycomputer.microsoft.com/api/sas/v1/token/sentinel-1-rtc
scene=https://sentinel1euwestrtc.blob.core.windows.net/sentinel1-grd-rtc/GRD/2025/8/19/IW/DV/S1C_IW_GRDH_1SDV_20250819T053417_20250819T053442_003737_007770_57A3/measurement/iw-vv.rtc.tiff
west=400010
north=5230020
size=1024
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# gdal requests a directory listing for every /vsicurl/ file it opens unless this is EMPTY_DIR
export GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR
east=$((west + size * 10))
south=$((north - size * 10))

token=$(curl -sSf --retry 5 "$token_url" | python3 -I -c 'import json, sys; print(json.load(sys.stdin)["token"])') \
  || { echo "FAIL: no token from $token_url"; exit 1; }
gdal_translate -q -projwin $west $north $east $south "/vsicurl/$scene?$token" "$work/power.tif" \
  || { echo "FAIL: cutting the scene"; exit 1; }

names=""
for filter in lee kuan frost gammamap; do
  case $filter in
    frost) ours="deramp = 0.125" theirs=(-filter.frost.deramp 0.125) ;;
    *) ours="looks = 4.5" theirs=("-filter.$filter.nblooks" 4.5) ;;
  esac
  for radius in 1 3; do
    name=$filter.$radius
    names="$names $name"
    cat >"$work/$name.toml" <<TOML
[[layer]]
name = "despeckled"
source = { kind = "cog", path = "$work/power.tif" }
gray = { min = 0, max = 1 }

[[layer.op]]
kind = "despeckle"
filter = "$filter"
radius = $radius
$ours
TOML
    "$geoplumb" run "$work/$name.toml" despeckled --bbox "$west,$south,$east,$north" --crs EPSG:32632 --resolution 10 \
      -o "$work/$name.run.tif" >"$work/$name.log" 2>&1 \
      || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
    run_otb Despeckle -in "$work/power.tif" -filter "$filter" "-filter.$filter.rad" "$radius" "${theirs[@]}" \
      -out "$work/$name.otb.tif" float >"$work/$name.log" 2>&1 \
      || { cat "$work/$name.log"; echo "FAIL: Despeckle on $name"; exit 1; }
  done
done

# shellcheck disable=SC2086
python3 -I - "$work" $names <<'PYTHON'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []
power_dataset = gdal.Open(str(work / "power.tif"))
power = power_dataset.ReadAsArray().astype(float)
if (~numpy.isfinite(power) | (power == power_dataset.GetRasterBand(1).GetNoDataValue())).any():
    inconclusive.append("the cut has nodata")

for name in sys.argv[2:]:
    failures_before = len(failures)
    radius = int(name.split(".")[1])
    ours_dataset, theirs_dataset = (gdal.Open(str(work / f"{name}.{tool}.tif")) for tool in ("run", "otb"))
    ours, theirs = ours_dataset.ReadAsArray().astype(float), theirs_dataset.ReadAsArray().astype(float)
    grid = power_dataset.GetGeoTransform()
    if ours.shape != power.shape or theirs.shape != power.shape or any(
            abs(a - b) > 1e-6 for dataset in (ours_dataset, theirs_dataset) for a, b in zip(dataset.GetGeoTransform(), grid)):
        failures.append(f"{name}: geoplumb {ours.shape} {ours_dataset.GetGeoTransform()}, "
                        f"otb {theirs.shape} {theirs_dataset.GetGeoTransform()}")
        print(f"RESULT {name}: grids differ FAIL")
        continue
    inside = (slice(radius, -radius),) * 2
    ours, theirs, center = ours[inside], theirs[inside], power[inside]
    windows = numpy.lib.stride_tricks.sliding_window_view(power, (2 * radius + 1,) * 2)
    varied = numpy.stack([rows.var(axis=(-2, -1), ddof=1) for rows in windows]) >= 1e-10
    left_out = int((~varied).sum())
    if left_out > varied.size / 1000:
        inconclusive.append(f"{name}: {left_out} of {varied.size} cells have a variance under 1e-10")
    difference = numpy.abs(ours - theirs)[varied] / numpy.abs(theirs[varied])
    outside = int((~(difference <= 1e-5)).sum())
    changed = float((numpy.abs(theirs - center) > 1e-5 * numpy.abs(center)).mean())
    if outside:
        failures.append(f"{name}: {outside} cells differ by more than 1e-5 of OTB's value")
    if changed < 0.7:
        failures.append(f"{name}: OTB changes {changed:.1%} of the cells")
    print(f"RESULT {name}: {difference.size} cells, {left_out} left out for their variance, {outside} past 1e-5, largest "
          f"relative difference {difference.max():.3g}, {changed:.1%} changed by the filter "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
for reason in inconclusive:
    print("INCONCLUSIVE:", reason)
sys.exit(3 if failures else 4 if inconclusive else 0)
PYTHON
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  4) echo "INCONCLUSIVE: see the INCONCLUSIVE lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
