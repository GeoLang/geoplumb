#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<otb 10.0.0> proofs/texture.sh
# computes a texture layer and OTB 10.0.0's HaralickTextureExtraction with -texture simple on the same raster.
# the rasters are the near infrared band of esa's spot 6 scene over la crau, orthorectified by gdalwarp -rpc to utm 31n
# at 6 m and cut to 1500 by 1500 pixels with data in every one, as uint16 and scaled to byte, and the copernicus
# glo-30 n46 e007 heights less 500 m as float32. byte runs at otb's defaults, uint16 and float32 with a min and max
# inside their range, offsets that reach outside the window to the left, below and above, and up to 64 bins.
# HaralickTextureExtraction checks -parameters.min against its default max of 255, so every min here is below that.
# thresholds, fixed before the first comparison:
# at least 100 float32 cells at the edge have no pixel pair inside the raster, where otb writes 0 in every band and
# geoplumb nodata; geoplumb run gives otb's grid to 1e-6 of a pixel and eight float32 bands, each within 1e-6 of the
# range of otb's band in every cell with a pair, and nodata in exactly the cells without one
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
spot6=$(printf '%s\n' "${esa_dimaps[@]}" | sed -n 's/^spot6_ms|//p')
require_inputs "$dem" "$spot6"

gdalwarp -q -rpc -to RPC_HEIGHT=0 -b 4 -t_srs EPSG:32631 -tr 6 6 -tap -r bilinear "$spot6" "$work/scene.tif" \
  && read -r column row < <(gdalinfo -json "$work/scene.tif" \
    | python3 -I -c 'import json, sys; print(*(size // 2 - 750 for size in json.load(sys.stdin)["size"]))') \
  && gdal_translate -q -srcwin "$column" "$row" 1500 1500 -of COG "$work/scene.tif" "$work/uint16.tif" \
  && gdal_translate -q -ot Byte -scale 0 4000 0 255 -of COG "$work/uint16.tif" "$work/byte.tif" \
  && gdal_translate -q -scale 500 1500 0 1000 -of COG "$dem" "$work/float32.tif" || { echo "FAIL: writing the rasters"; exit 1; }

# name, raster, min, max, bins, radius, column offset, row offset
cases="byte_defaults:byte:0:255:8:2:1:1
uint16_below_left:uint16:250:4000:32:5:-2:3
uint16_wide:uint16:0:8000:64:12:0:-1
float32_above:float32:100:2500:16:3:4:-7"
names=""
while IFS=: read -r name raster minimum maximum bins radius column_offset row_offset; do
  names="$names $name"
  file=$work/$raster.tif
  read -r west south east north pixel epsg < <(file_grid "$file")
  [ -n "${epsg:-}" ] || { echo "INCONCLUSIVE: no square-pixel grid with an epsg code for $name"; exit 1; }
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "cog", path = "$file" }
gray = { min = 0, max = 1 }

[[layer.op]]
kind = "texture"
min = $minimum
max = $maximum
bins = $bins
radius = $radius
offset = [$column_offset, $row_offset]
TOML
  "$geoplumb" run "$work/$name.toml" "$name" --bbox "$west,$south,$east,$north" --crs "EPSG:$epsg" \
    --resolution "$pixel" -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  run_otb HaralickTextureExtraction -in "$file" -channel 1 -texture simple -parameters.max "$maximum" \
    -parameters.min "$minimum" -parameters.nbbin "$bins" -parameters.xrad "$radius" -parameters.yrad "$radius" \
    -parameters.xoff "$column_offset" -parameters.yoff "$row_offset" -out "$work/$name.otb.tif" float \
    >"$work/$name.otb.log" 2>&1 || { cat "$work/$name.otb.log"; echo "FAIL: otb on $name"; exit 1; }
done <<<"$cases"

# shellcheck disable=SC2086
python3 -I - "$work" $names <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
features = ["energy", "entropy", "correlation", "inverse_difference_moment", "inertia", "cluster_shade",
            "cluster_prominence", "haralick_correlation"]
failures = []
inconclusive = []
if (gdal.Open(str(work / "uint16.tif")).ReadAsArray() == 0).any():
    inconclusive.append("the spot 6 cut has empty pixels")
for name in sys.argv[2:]:
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.otb.tif"))
    ours, theirs = ours_dataset.ReadAsArray(), theirs_dataset.ReadAsArray()
    if ours.shape != theirs.shape or ours.dtype != numpy.float32:
        failures.append(f"{name}: geoplumb {ours.shape} {ours.dtype}, otb {theirs.shape}")
        continue
    pixel = ours_dataset.GetGeoTransform()[1]
    if any(abs(a - b) > 1e-6 * pixel for a, b in zip(ours_dataset.GetGeoTransform(), theirs_dataset.GetGeoTransform())):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, otb {theirs_dataset.GetGeoTransform()}")
    # energy is the sum of squared frequencies, so it is 0 only for an empty matrix
    without_pairs = theirs[0] == 0
    if name.startswith("float32") and without_pairs.sum() < 100:
        inconclusive.append(f"{name}: {without_pairs.sum()} cells without a pair")
    if (theirs[:, without_pairs] != 0).any():
        failures.append(f"{name}: otb writes a feature other than 0 where its energy is 0")
    for feature, our_band, their_band in zip(features, ours, theirs):
        nodata_differs = int((numpy.isnan(our_band) != without_pairs).sum())
        their_values = their_band[~without_pairs].astype(float)
        value_range = float(their_values.max() - their_values.min())
        difference = numpy.abs(our_band[~without_pairs].astype(float) - their_values)
        outside = int((~(difference <= 1e-6 * value_range)).sum())
        if nodata_differs:
            failures.append(f"{name} {feature}: {nodata_differs} cells are nodata in one output only")
        if outside:
            failures.append(f"{name} {feature}: {outside} cells differ by more than {1e-6 * value_range:.3g}")
        print(f"RESULT {name} {feature}: {their_values.size} cells, {int(without_pairs.sum())} without a pair, range "
              f"{value_range:.6g}, largest difference {difference.max() / value_range:.2g} of the range "
              f"{'FAIL' if nodata_differs or outside else 'PASS'}")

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
