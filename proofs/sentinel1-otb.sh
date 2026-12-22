#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<directory> proofs/sentinel1-otb.sh
# a sentinel1 layer against orfeo toolbox 10.0.0's SARCalibration, with -lut sigma, beta and gamma and -removenoise 1
# and 0, and against its OrthoRectification with interpolator nn, on the product, the 10 km by 10 km of utm 32n and the
# DEM of sentinel1.sh. layers are declared categorical, so each output pixel is one image pixel.
# both tools orthorectify the product with each amplitude replaced by its line in vv and by its pixel in vh, which gives
# the image pixel behind every output pixel. betaNought is one number in this product, so geoplumb's beta0 of those
# without noise removal is the square of the line or pixel over a constant. interpolator linear on them gives OTB's
# position between pixels. OrthoRectification runs on this product and not on SARCalibration's output, whose metadata
# has the line interval with 6 digits. it takes the product type from the third part of ESA's file name, so the files
# have the names in the manifest, and it computes the sensor model at every output pixel, with opt.gridspacing at the
# pixel size.
# thresholds, those of docs/sar-plan.md, fixed before the first run. calibration: every output pixel of geoplumb's
# within 1e-6 of SARCalibration's value at the image pixel geoplumb took it from, after clipping at 0 as SARCalibration
# does, relative to the larger of the pixel's and the noise's power, as OTB's tables and output are float32.
# orthorectification: at least 99% of the output pixels from the same image pixel as OTB's, and the others within 0.01
# pixel of a rounding boundary. the first run was at 96.3%, up to 0.044 line apart: OTB's azimuth time is where a
# straight line between two state vectors 10 s apart has zero doppler, plus one offset for the scene. so the script
# prints that comparison without a verdict, computes OTB's time and the zero doppler time from the annotation, and
# applies the thresholds to OTB's positions less the difference of the two
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
bbox=408000,5152000,418000,5162000
# the image window sentinel1_scene.py downloads, first pixel, first line, width and height
window=16000:7800:4300:3600
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$sentinel1_grd/manifest.safe"

mkdir "$work/dem"
PROJ_NETWORK=ON gdalwarp -q -s_srs EPSG:4326+3855 -t_srs EPSG:4979 -r near -ot Float64 \
  -te 6.999861111111111 46.00013888888889 7.999861111111111 47.00013888888889 -ts 3600 3600 "$dem" "$work/dem/dem.tif" \
  || { echo "FAIL: shifting the DEM to the ellipsoid"; exit 1; }

# calibrate <output> <polarisation> <lut> <removenoise>
calibrate() {
  run_otb SARCalibration -in "$sentinel1_grd/measurement/iw-$2.tiff" -lut "$3" -removenoise "$4" \
    -out "$1?&box=$window" float >"$1.log" 2>&1 || { cat "$1.log"; echo "FAIL: SARCalibration to $1"; exit 1; }
}
python3 -I - "$sentinel1_grd" "$work/positions.SAFE" "$window" <<'PYTHON' || { echo "FAIL: writing the product of lines and pixels"; exit 1; }
import re
import shutil
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
source, target = Path(sys.argv[1]), Path(sys.argv[2])
first_pixel, first_line, width, height = map(int, sys.argv[3].split(":"))
lines, pixels = numpy.mgrid[1 : height + 1, 1 : width + 1]
manifest = (source / "manifest.safe").read_text()
(target / "annotation/calibration").mkdir(parents=True)
(target / "measurement").mkdir()
(target / "manifest.safe").write_text(manifest)
for polarisation, values in [("vv", lines), ("vh", pixels)]:
    name = re.search(rf"measurement/(s1.-iw-grd-{polarisation}-[^\"]*)\.tiff", manifest)[1]
    shutil.copyfile(source / f"annotation/iw-{polarisation}.xml", target / f"annotation/{name}.xml")
    for table in ("calibration", "noise"):
        shutil.copyfile(
            source / f"annotation/calibration/{table}-iw-{polarisation}.xml",
            target / f"annotation/calibration/{table}-{name}.xml",
        )
    product = gdal.Open(str(source / f"measurement/iw-{polarisation}.tiff"))
    image = gdal.GetDriverByName("GTiff").Create(
        str(target / f"measurement/{name}.tiff"), product.RasterXSize, product.RasterYSize, 1, gdal.GDT_UInt16,
        ["TILED=YES", "SPARSE_OK=TRUE", "COMPRESS=DEFLATE"],
    )
    image.SetMetadata(product.GetMetadata())
    image.SetGCPs(product.GetGCPs(), product.GetGCPProjection())
    image.GetRasterBand(1).SetNoDataValue(0)
    image.GetRasterBand(1).WriteArray(values.astype(numpy.uint16), first_pixel, first_line)
PYTHON

ortho='ortho = { dem = "dem", dem_crs = "EPSG:4979", dem_missing_value = 0, crs = "EPSG:32632" }'
cat >"$work/layers.toml" <<TOML
[[layer]]
name = "dem"
source = { kind = "cog", path = "$work/dem/dem.tif" }

[[layer]]
name = "positions"
source = { kind = "sentinel1", path = "$work/positions.SAFE", polarisations = ["VV", "VH"], calibration = "beta0", remove_noise = false, value_kind = "categorical", $ortho }
TOML
# geoplumb's calibration, polarisation, OTB's -lut and -removenoise
cases="sigma0 vv sigma 1
beta0 vv beta 1
gamma0 vv gamma 1
sigma0 vh sigma 1
sigma0 vh sigma 0"
while read -r calibration polarisation lut noise; do
  cat >>"$work/layers.toml" <<TOML

[[layer]]
name = "$calibration.$polarisation.$noise"
source = { kind = "sentinel1", path = "$sentinel1_grd", polarisations = ["${polarisation^^}"], calibration = "$calibration", remove_noise = $([ "$noise" = 1 ] && echo true || echo false), value_kind = "categorical", $ortho }
TOML
done <<<"$cases"
run_layer() {
  "$geoplumb" run "$work/layers.toml" "$1" --bbox "$bbox" -o "$work/$1.run.tif" >"$work/$1.log" 2>&1 \
    || { cat "$work/$1.log"; echo "FAIL: geoplumb run on $1"; exit 1; }
}

run_layer positions
pixel_size=$(python3 -I -c 'import sys; from osgeo import gdal; gdal.UseExceptions(); print(repr(gdal.Open(sys.argv[1]).GetGeoTransform()[1]))' "$work/positions.run.tif")
for entry in line:vv pixel:vh; do
  for interpolator in nn linear; do
    output=$work/${entry%:*}.$interpolator.tif
    run_otb OrthoRectification -io.in "$work"/positions.SAFE/measurement/s1?-iw-grd-"${entry#*:}"-*.tiff -io.out "$output" float \
      -map epsg -map.epsg.code 32632 -outputs.mode orthofit -outputs.ortho "$work/positions.run.tif" \
      -interpolator "$interpolator" -elev.dem "$work/dem" -opt.gridspacing "$pixel_size" >"$output.log" 2>&1 \
      || { cat "$output.log"; echo "FAIL: OrthoRectification to $output"; exit 1; }
  done
done
names=""
while read -r calibration polarisation lut noise; do
  name=$calibration.$polarisation.$noise
  run_layer "$name"
  calibrate "$work/$name.image.tif" "$polarisation" "$lut" "$noise"
  calibrate "$work/$name.with-noise.tif" "$polarisation" "$lut" 0
  names="$names $name"
done <<<"$cases"

window_start=${window#*:}
# shellcheck disable=SC2086
python3 -I "$(dirname "$0")/sentinel1_otb.py" "$work" "$sentinel1_grd" "${window_start%%:*}" $names
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
