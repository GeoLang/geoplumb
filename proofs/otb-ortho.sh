#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb built with --features jp2> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<directory> proofs/otb-ortho.sh
# dimap layers against orfeo toolbox 10.0.0's OrthoRectification on esa's pleiades neo, spot 6 and pleiades 1b sensor
# products, multispectral and panchromatic. each runs on the layer's own grid with interpolator nn against a layer
# declared categorical, linear against one declared continuous and bco against one with resampling = "cubic", at
# height 0 in EPSG:4326, and the multispectral ones also in utm 31n over copernicus glo-30 n43 e004 and e005, its
# heights taken as ellipsoidal by both. OrthoRectification computes the rpc model on a grid of opt.gridspacing and
# interpolates between its nodes, 4 m apart by default, so the spacing is set to the output pixel. it has no nodata
# value, so the layers are given none, and both write 0 outside the image. OrthoRectification writes float32, and
# geoplumb rounds to the product's uint16. thresholds, fixed before the first run of this script: the same size, every
# nn value equal, and every linear value within 0.51 of OrthoRectification's, half for the rounding and 0.01 for
# float32. fixed before the first bco run: every bco value within 0.51 of OrthoRectification's clamped to uint16,
# where the 7 by 7 output pixels around it are all inside the image, which leaves out at most 1 in 100. bco repeats
# the image's edge pixels, and geoplumb is bilinear there as gdalwarp is
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features jp2}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "${esa_dimaps[@]#*|}" "${crau_dems[@]}"

mkdir "$work/dem"
gdalbuildvrt -q "$work/dem.vrt" "${crau_dems[@]}" \
  && gdal_translate -q -projwin 4.7 43.8 5.4 43.3 "$work/dem.vrt" "$work/dem/crau.tif" \
  || { echo "FAIL: cutting the DEM"; exit 1; }

names=""
for entry in "${esa_dimaps[@]}"; do
  IFS='|' read -r product image <<<"$entry"
  heights="constant"
  [[ $product == *_ms ]] && heights="constant terrain"
  for height in $heights; do
    case $height in
      constant)
        rpc='height = 0, crs = "EPSG:4326"'
        epsg=4326
        elevation=(-elev.default 0)
        ;;
      terrain)
        rpc='dem = "dem", dem_crs = "EPSG:4979", crs = "EPSG:32631"'
        epsg=32631
        elevation=(-elev.dem "$work/dem")
        ;;
    esac
    for interpolator in nn linear bco; do
      case $interpolator in
        nn) kind=categorical resampling="" ;;
        linear) kind=continuous resampling="" ;;
        bco) kind=continuous resampling=', resampling = "cubic"' ;;
      esac
      name=$product.$height.$interpolator
      cat >"$work/$name.toml" <<TOML
[[layer]]
name = "dem"
source = { kind = "cog", path = "$work/dem/crau.tif" }

[[layer]]
name = "scene"
source = { kind = "dimap", path = "$image", value_kind = "$kind", rpc = { $rpc$resampling } }
TOML
      "$geoplumb" run "$work/$name.toml" scene -o "$work/$name.run.tif" >"$work/$name.log" 2>&1 \
        || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
      pixel=$(python3 -I -c 'import sys; from osgeo import gdal; gdal.UseExceptions(); print(repr(gdal.Open(sys.argv[1]).GetGeoTransform()[1]))' "$work/$name.run.tif")
      run_otb OrthoRectification -io.in "$image" -io.out "$work/$name.otb.tif" float -map epsg -map.epsg.code "$epsg" \
        -outputs.mode orthofit -outputs.ortho "$work/$name.run.tif" -interpolator "$interpolator" "${elevation[@]}" \
        -opt.gridspacing "$pixel" >"$work/$name.log" 2>&1 \
        || { cat "$work/$name.log"; echo "FAIL: OrthoRectification on $name"; exit 1; }
      names="$names $name"
    done
  done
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


def near_the_image_edge(values):
    absent = numpy.pad(values == 0, 3, constant_values=True)
    for axis in (0, 1):
        absent = numpy.lib.stride_tricks.sliding_window_view(absent, 7, axis=axis).any(axis=-1)
    return absent


for name in sys.argv[2:]:
    ours_dataset, theirs_dataset = (gdal.Open(str(work / f"{name}.{tool}.tif")) for tool in ("run", "otb"))
    size = (ours_dataset.RasterXSize, ours_dataset.RasterYSize, ours_dataset.RasterCount)
    theirs_size = (theirs_dataset.RasterXSize, theirs_dataset.RasterYSize, theirs_dataset.RasterCount)
    if size != theirs_size:
        failures.append(f"{name}: geoplumb {size}, otb {theirs_size}")
        print(f"RESULT {name}: size differs FAIL")
        continue
    tolerance = 0.0 if name.endswith(".nn") else 0.51
    outside, largest, imaged, edge = 0, 0.0, 0, 0
    for band in range(1, size[2] + 1):
        ours = ours_dataset.GetRasterBand(band).ReadAsArray().astype(float)
        theirs = theirs_dataset.GetRasterBand(band).ReadAsArray().astype(float)
        difference = numpy.abs(ours - theirs)
        if name.endswith(".bco"):
            difference = numpy.abs(ours - theirs.clip(0, 65535))
            left_out = near_the_image_edge(theirs)
            difference[left_out] = 0
            edge += int((left_out & (theirs != 0)).sum())
        outside += int((difference > tolerance).sum())
        largest = max(largest, float(difference.max()))
        imaged += int((theirs != 0).sum())
    passed = outside == 0 and imaged > 0 and edge <= imaged / 100
    if not passed:
        failures.append(f"{name}: {outside} values differ by more than {tolerance}, {imaged} are not 0, {edge} of them at the edge")
    print(f"RESULT {name}: {size[0]}x{size[1]}x{size[2]}, {imaged} values not 0, {edge} left out at the edge, {outside} past {tolerance}, "
          f"largest difference {largest:.4g} {'PASS' if passed else 'FAIL'}")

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
