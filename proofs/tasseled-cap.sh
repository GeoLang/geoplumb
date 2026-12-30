#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/tasseled-cap.sh
# needs GRASS 8.4 beside GDAL, and the cuts of fetch_shading.sh with their swir2 files
# tasseled_cap around lauterbrunnen on landsat 8 of 13 september and sentinel-2 of 27 september 2026. thresholds, fixed
# before the first run:
# with the weights of Baig et al. 2014 each band is that of i.tasscap within 1e-6, and i.tasscap has no weights for landsat
# surface reflectance and for sentinel-2 those of another author over 13 bands, so these are held against the landsat result:
# Zhai et al. 2022 for five bands without blue, on the same pixels: a correlation of at least 0.99, 0.99 and 0.9 in brightness, greenness and wetness
# Shi and Xu 2019 turned their sentinel-2 axes to those of landsat 8: on cells of 30 m, two weeks apart and with the air
# between, at least 0.9, 0.9 and 0.8. a swapped band or a wrong sign falls far below
# in the classes of WorldCover trees are greener than bare ground, and water is wetter than both
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$worldcover" "${shading_cuts[@]}" "${landsat_cuts[@]}" "${swir2_cuts[@]}"
data=$GEOPLUMB_PROOF_DATA

# reflectance of landsat collection 2 level 2 is 2.75e-5 times the count less 0.2
python3 -I - "$data" "$work" <<'PYTHON' || exit 1
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
data, work = sys.argv[1:]
for name, stem, count in (("landsat", "shading-landsat-20260913", 5), ("sentinel", "shading-l1c-20260927", 5)):
    five, last = gdal.Open(f"{data}/{stem}.tif"), gdal.Open(f"{data}/{stem}-swir2.tif")
    bands = [*five.ReadAsArray()[:count], last.ReadAsArray()]
    counts = numpy.array(bands, numpy.float64)
    if name == "landsat":
        reflectance = numpy.where((counts == 0).any(axis=0), numpy.nan, counts * 2.75e-5 - 0.2)
    else:
        reflectance = counts
    written = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", five.RasterXSize, five.RasterYSize, 6, gdal.GDT_Float32, ["TILED=YES"])
    written.SetGeoTransform(five.GetGeoTransform())
    written.SetProjection(five.GetProjection())
    for index, band in enumerate(reflectance):
        written.GetRasterBand(index + 1).WriteArray(band)
        written.GetRasterBand(index + 1).SetNoDataValue(float("nan"))
PYTHON

run() { # <name> <image> <reflectance> <resolution> <bbox>
  cat >"$work/$1.toml" <<TOML
[[layer]]
name = "$1"
source = { kind = "cog", path = "$work/$2.tif" }
gray = { min = 0.0, max = 1.0 }

[[layer.op]]
kind = "tasseled_cap"
reflectance = "$3"
TOML
  "$geoplumb" run "$work/$1.toml" "$1" --bbox "$5" --crs EPSG:32632 --resolution "$4" -o "$work/$1.tif" >"$work/run.log" 2>&1 \
    || { echo "FAIL: $1"; cat "$work/run.log"; exit 1; }
}
landsat_cut=401985,5156985,417015,5172015 sentinel_cut=402000,5157000,417000,5172000
run surface landsat landsat_surface 30 $landsat_cut
run at-satellite landsat landsat_at_satellite 30 $landsat_cut
run msi sentinel sentinel2_at_satellite 10 $sentinel_cut

cat >"$work/grass.sh" <<GRASS
set -e
for band in 1 2 3 4 5 6; do r.in.gdal input=$work/landsat.tif band=\$band output=b\$band; done
g.region raster=b1
i.tasscap sensor=landsat8_oli input=b1,b2,b3,b4,b5,b6 output=cap
for band in 1 2 3; do r.out.gdal -f input=cap.\$band output=$work/grass-\$band.tif type=Float64 nodata=-9999; done
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 || { cat "$work/grass.log"; exit 1; }
gdalwarp -q -r average -te 402015 5157015 416985 5171985 -tr 30 30 "$work/msi.tif" "$work/msi-30m.tif"
gdal_translate -q -projwin 402015 5171985 416985 5157015 "$work/surface.tif" "$work/surface-inside.tif"
gdal_translate -q -projwin 402015 5171985 416985 5157015 "$work/at-satellite.tif" "$work/at-satellite-inside.tif"
gdalwarp -q -r mode -t_srs EPSG:32632 -te 402015 5157015 416985 5171985 -tr 30 30 "$worldcover" "$work/cover.tif"

python3 -I - "$work" <<'PYTHON'
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
passed = True


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)


def result(name, text, ok):
    global passed
    passed &= bool(ok)
    print(f"RESULT {name}: {text} {'PASS' if ok else 'FAIL'}")


names = ("brightness", "greenness", "wetness")
ours = read("at-satellite")
for index, name in enumerate(names):
    theirs = read(f"grass-{index + 1}")
    difference = numpy.nanmax(abs(ours[index] - numpy.where(theirs == -9999, numpy.nan, theirs)))
    result(f"i.tasscap {name}", f"largest difference {difference:.1e} over {numpy.nanmin(ours[index]):.3f} to {numpy.nanmax(ours[index]):.3f}", difference < 1e-6)
landsat, surface, msi = read("at-satellite-inside"), read("surface-inside"), read("msi-30m")
cover = read("cover")
for title, other, lowest in (("Zhai et al. on landsat", surface, (0.99, 0.99, 0.9)), ("Shi and Xu on sentinel-2", msi, (0.9, 0.9, 0.8))):
    for index, name in enumerate(names):
        valid = numpy.isfinite(other[index]) & numpy.isfinite(landsat[index])
        correlation = numpy.corrcoef(other[index][valid], landsat[index][valid])[0, 1]
        result(f"{title}, {name}", f"correlation {correlation:.4f} with Baig et al. on landsat, at least {lowest[index]}", correlation >= lowest[index])
    middle = {code: [float(numpy.nanmedian(band[cover == code])) for band in other] for code in (10, 60, 80)}
    text = ", ".join(f"{cover_name} {' '.join(f'{value:.3f}' for value in middle[code])}" for code, cover_name in ((10, "trees"), (60, "bare"), (80, "water")))
    result(f"{title}, covers", f"medians of {text}", middle[10][1] > middle[60][1] and middle[80][2] > max(middle[10][2], middle[60][2]))
print("PROOF PASS" if passed else "PROOF FAIL")
sys.exit(not passed)
PYTHON
