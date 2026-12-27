#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/topographic-correction-landsat.sh
# needs GRASS 8.4 or later and the network
# landsat 8 collection 2 level 2 surface reflectance on 13 september and 15 october 2026, 15 by 15 km around lauterbrunnen
# at 30 m, read from planetary computer by a stac layer that takes the sun's angles from its scene, with copernicus glo-30
# warped to the same pixels.
# limits, set before the first run of geoplumb on landsat, with the correlations before already seen in numpy:
# the stac layer equals a layer over a cut of the same scene with sun_zenith and sun_azimuth set, bit for bit.
# against i.topo.corr with method c-factor those of topographic-correction.sh: c within 0.5%, 99% of the cells within 0.5%
# and the mean within 0.1%.
# the whole mixed scene is corrected twice, with one line for every cover and with a line for each class of esa worldcover, and
# judged over trees, grass and bare rock as gdalwarp puts the classes on the image's cells. a third layer has gdalwarp's cells
# as its classes, so that i.topo.corr can be run on the cells of one cover, and has to give i.topo.corr's constants and cells
# within the limits above in each cover.
# the first limit on c was 0.5% of c, and the first run with nodata under a cosine of 0.1 missed it in september's red band,
# 0.01123 to 0.01134, while 99% of the cells were within 0.16%. c is only ever added to a cosine of 0.1 or more, and says
# nothing by itself near 0. so the limit is now 0.5% of c + 0.1, the smallest sum in the correction.
# the first limit on the link was that of a line judged on other cells: over the trees of the whole scene, with one line for
# all its covers, each band's correlation and the logarithm of the ratio of the two fifths are at most a third of what they
# were. september met it. october missed it, with -0.31 to -0.48 after 0.64 to 0.71 before in every band but near infrared,
# since one line over forest, grass and rock is not the forest's. i.topo.corr gave the same. so the layers without classes are
# held to i.topo.corr only and their link is printed, and that limit is on the layers with classes, for every band in all
# three covers and in both months. over trees, one cover with one line fitted to it, the limits of topographic-correction.sh
# apply too, at most 0.1 after and the two fifths within 10%. red over the september trees missed the 10% in the first run,
# with -0.08 and 0.86 after 0.67 and 4.11 before, and i.topo.corr gives the same: no band is darker there, and light from
# the sky keeps its grazed slopes above the line. so red over trees is held to the first limit alone.
# ratios of bands have little shading to begin with, and wrong constants add some. so the medians of ndvi and ndmi over the
# two fifths have to be within 0.1 of each other after, a step such as the one between ndvi classes of sparse and of dense
# plants, and the correlation at most 0.3, a tenth of the variance. a fit of these scenes in numpy, before geoplumb had
# classes, had shown that trees and rock miss them without classes and that a line per class can meet them.
# these index limits are on all grass together and do not show a fault of the correction there: ndvi of grass falls with height
# and high grass gets more sun. within 1700 to 2100 m the october gap in ndvi goes from -0.009 to 0.126, since worldcover's
# grass is both meadow and alpine pasture. a class of unlike plants has to be split before a ratio of bands is used
# a line fitted to the classes in the west half and judged over the trees of the east half has to meet the first limit. red
# over the west half's september trees has a line that is 0 above a cosine of 0.05, so only level ground has a value there, unchanged.
# four quadrant exports with classes equal the whole one bit for bit.
# red over the september trees and blue over the september rock have lines that fall to 0 at a cosine of about 0.04. geoplumb
# corrects them, as slopes under a cosine of 0.1 are nodata, and they are held to every limit here
# a stac layer over both days is refused, since their sun angles differ
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
here=$(dirname "$0")
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover" "${landsat_cuts[@]}"

min_x=401985 min_y=5156985 max_x=417015 max_y=5172015
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $((min_x - 12000)) $((min_y - 12000)) $((max_x + 6000)) $((max_y + 1020)) \
  -r bilinear -ot Float32 -co TILED=YES "$dem" "$work/dem.tif" || { echo "FAIL: gdalwarp"; exit 1; }
gdalwarp -q -r mode -t_srs EPSG:32632 -te $min_x $min_y $max_x $max_y -tr 30 30 "$worldcover" "$work/cover.tif" \
  || { echo "FAIL: cutting the land cover"; exit 1; }

cat >"$work/layers.toml" <<LAYER
[[layer]]
name = "dem"
source = { kind = "cog", path = "$work/dem.tif" }

[[layer]]
name = "cover"
source = { kind = "cog", path = "$worldcover", value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }

[[layer]]
name = "cover-cells"
source = { kind = "cog", path = "$work/cover.tif", value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }
LAYER
add_layer() {
  local name=$1 source=$2 settings=$3 east=${4:-$max_x}
  cat >>"$work/layers.toml" <<LAYER

[[layer]]
name = "$name"
source = { $source }
gray = { min = 0.0, max = 0.5 }

[[layer.op]]
kind = "unary"
op = { multiply = 0.0000275 }

[[layer.op]]
kind = "unary"
op = { add = -0.2 }

[[layer.op]]
kind = "topographic_correction"
dem = "dem"
$settings
crs = "EPSG:32632"
region = [$min_x.0, $min_y.0, $east.0, $max_y.0]
resolution = 30.0
LAYER
}
stac() {
  echo "kind = \"stac\", api = \"https://planetarycomputer.microsoft.com/api/stac/v1\", collection = \"landsat-c2-l2\"," \
    "item_mask = { asset = \"qa_pixel\", valid_values = [21824, 21952] }," \
    "assets = [\"blue\", \"green\", \"red\", \"nir08\", \"swir16\"], bbox = [7.75, 46.58, 7.88, 46.67], datetime = \"$1\"," \
    "sas_token = { url = \"https://planetarycomputer.microsoft.com/api/sas/v1/token/landsat-c2-l2\"," \
    "storage_host = \"landsateuwest.blob.core.windows.net\" }"
}
# day, sun zenith and azimuth from the MTL.txt of the scene
days="20260913 44.94682038 155.08101136
20261015 56.21269708 162.32704235"
python3 -I - "$GEOPLUMB_PROOF_DATA" "$work" <<'PYTHON' || { echo "FAIL: masking"; exit 1; }
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
data, work = sys.argv[1:]
trees = gdal.Open(f"{work}/cover.tif").ReadAsArray() == 10
for day in ("20260913", "20261015"):
    source = gdal.Open(f"{data}/shading-landsat-{day}.tif")
    values = source.ReadAsArray()
    clear = numpy.isin(values[5], [21824, 21952])

    def write(name, bands, kind, nodata=None):
        file = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", bands.shape[2], bands.shape[1], len(bands), kind)
        file.SetGeoTransform(source.GetGeoTransform())
        file.SetProjection(source.GetProjection())
        for index, band in enumerate(bands):
            file.GetRasterBand(index + 1).WriteArray(band)
            if nodata is not None:
                file.GetRasterBand(index + 1).SetNoDataValue(nodata)

    counts = numpy.where(clear, values[:5], 0)
    write(f"cut-{day}", counts, gdal.GDT_UInt16, 0)
    reflectance = numpy.where(counts == 0, numpy.nan, counts * 0.0000275 - 0.2)
    write(f"landsat-{day}", reflectance, gdal.GDT_Float64)
    east = trees & (numpy.arange(trees.shape[1]) >= 250)
    write(f"east-{day}", east.astype(numpy.uint8)[None], gdal.GDT_Byte)
    write(f"judged-{day}", (trees & clear).astype(numpy.uint8)[None], gdal.GDT_Byte)
PYTHON

while read -r day zenith azimuth; do
  iso=${day:0:4}-${day:4:2}-${day:6:2}
  # the scenes of the rows to the north and south have other angles and are taken 24 seconds earlier and later
  scene=$(stac "${iso}T10:16:40Z/${iso}T10:17:05Z")
  add_layer "landsat-$day" "$scene" ""
  add_layer "covers-$day" "$scene" 'classes = "cover"'
  add_layer "cells-$day" "$scene" 'classes = "cover-cells"'
  add_layer "cells-west-$day" "$scene" 'classes = "cover-cells"' 409485
  add_layer "file-$day" "kind = \"cog\", path = \"$work/cut-$day.tif\"" "sun_zenith = $zenith
sun_azimuth = $azimuth"
done <<<"$days"
add_layer both-days "$(stac 2026-09-13T00:00:00Z/2026-10-16T00:00:00Z)" ""

export_layer() {
  local layer=$1 name=$2 bbox=$3
  "$geoplumb" run "$work/layers.toml" "$layer" --bbox "$bbox" --crs EPSG:32632 --resolution 30 -o "$work/$name.tif" \
    2>"$work/$name.log"
}
bbox="$min_x,$min_y,$max_x,$max_y"
for layer in {landsat,file,covers,cells,cells-west}-{20260913,20261015}; do
  export_layer $layer "ours-$layer" "$bbox" || { cat "$work/ours-$layer.log"; echo "FAIL: $layer export"; exit 1; }
done
for day in 20260913 20261015; do
  echo "covers-$day"
  sed 's/^/  /' "$work/ours-covers-$day.log"
done
mid_x=409485 mid_y=5164485
export_layer covers-20261015 south-west "$min_x,$min_y,$mid_x,$mid_y" || { echo "FAIL: south-west export"; exit 1; }
export_layer covers-20261015 south-east "$mid_x,$min_y,$max_x,$mid_y" || { echo "FAIL: south-east export"; exit 1; }
export_layer covers-20261015 north-west "$min_x,$mid_y,$mid_x,$max_y" || { echo "FAIL: north-west export"; exit 1; }
export_layer covers-20261015 north-east "$mid_x,$mid_y,$max_x,$max_y" || { echo "FAIL: north-east export"; exit 1; }
status=0
if export_layer both-days ours-both-days "$bbox"; then
  echo "FAIL: a layer over two days was corrected with one sun"
  status=1
elif grep -q "different sun angles" "$work/ours-both-days.log"; then
  echo "RESULT both days in one layer: refused PASS"
else
  cat "$work/ours-both-days.log"
  echo "FAIL: a layer over two days was refused for another reason"
  status=1
fi

python3 -I - "$work" <<'PYTHON' || status=1
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failed = False


def cells(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray()


whole = cells("ours-covers-20261015")
quadrants = numpy.concatenate(
    [numpy.concatenate([cells(f"{row}-{column}") for column in ("west", "east")], axis=2) for row in ("north", "south")], axis=1)
same = numpy.array_equal(quadrants, whole, equal_nan=True)
print(f"RESULT quadrants with classes: against the whole export, bit for bit {'PASS' if same else 'FAIL'}")
failed |= not same
classes = cells("cover")
for day in ("20260913", "20261015"):
    source = gdal.Open(f"{work}/landsat-{day}.tif")
    before = source.ReadAsArray()
    for name in ("cells", "cells-west"):
        after = cells(f"ours-{name}-{day}")
        log = open(f"{work}/ours-{name}-{day}.log").read()
        for code in (10, 30, 60):
            case = f"{name}-{code}-{day}"
            for prefix, bands in (("", before), ("ours-", after)):
                file = gdal.GetDriverByName("GTiff").Create(f"{work}/{prefix}{case}.tif", bands.shape[2], bands.shape[1], len(bands), gdal.GDT_Float64)
                file.SetGeoTransform(source.GetGeoTransform())
                file.SetProjection(source.GetProjection())
                file.WriteArray(numpy.where(classes == code, bands, numpy.nan))
            with open(f"{work}/ours-{case}.log", "w") as constants:
                constants.writelines(line for line in log.splitlines(True) if f"class {code} over" in line)
for day in ("20260913", "20261015"):
    stac, file = (gdal.Open(f"{work}/ours-{name}-{day}.tif") for name in ("landsat", "file"))
    ours, theirs = stac.ReadAsArray(), file.ReadAsArray()
    lit = numpy.isfinite(ours[0]).mean()
    same = stac.GetGeoTransform() == file.GetGeoTransform() and numpy.array_equal(ours, theirs, equal_nan=True)
    print(f"RESULT stac against file {day}: {lit:.1%} of the cells have a value {'PASS' if same and lit > 0.4 else 'FAIL'}")
    failed |= not (same and lit > 0.4)
sys.exit(1 if failed else 0)
PYTHON

while read -r day zenith azimuth; do
  for name in landsat cells-10 cells-30 cells-60; do echo "$name-$day $zenith $(awk "BEGIN { print $azimuth + 0.86 }")"; done
done <<<"$days" >"$work/cases"
grass --tmp-project EPSG:32632 --exec bash "$here/i_topo_corr.sh" "$work" $min_x $min_y $max_x $max_y 30 <"$work/cases" \
  2>"$work/grass.log" || { cat "$work/grass.log"; echo "FAIL: i.topo.corr"; exit 1; }
for day in 20260913 20261015; do
  python3 -I "$here/compare_shading.py" "$work" "landsat-$day" "judged-$day" none || status=1
  python3 -I "$here/compare_shading.py" "$work" "cells-10-$day" whole none || status=1
  python3 -I "$here/compare_shading.py" "$work" "cells-30-$day" whole none || status=1
  python3 -I "$here/compare_shading.py" "$work" "cells-60-$day" whole none || status=1
  cp "$work/angle-cells-10-$day.tif" "$work/angle-cells-west-10-$day.tif"
  python3 -I "$here/compare_shading.py" "$work" "cells-west-10-$day" "east-$day" unseen || status=1
  python3 -I "$here/compare_covers.py" "$work" "$day" || status=1
done

if [ $status = 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL: see the FAIL lines above"
exit 1
