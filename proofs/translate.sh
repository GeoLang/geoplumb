#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/translate.sh
# geoplumb run's gdal_translate options against gdal_translate: --srcwin, --bbox on the layer's own grid (-projwin),
# --bands (-b), --dtype (-ot), --scale with and without ranges, --outsize in pixels, percent and kept aspect, and
# --nodata (-a_nodata), on copernicus glo-30, a three band float32 stack made from it and a worldcover window whose
# water class is nodata. each pair passes when size, geotransform, sample type, nodata and every cell are equal, a
# nan in a float output standing for gdal's declared nodata. --outsize 1000,1000, between overview sizes, and --scale
# against gdal reading a file without statistics are printed and not gated.
# then geoplumb pixel-info against gdallocationinfo -valonly at pixel/line, -geoloc and -l_srs points, and geoplumb
# tile-index against gdaltindex on four copernicus quarters, both to a geopackage and to geojson
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

# gdal writes the exact range to dem.tif.aux.xml, and gdal_translate -scale without a range reads it there
cp "$dem" "$work/dem.tif" || exit 2
gdalinfo -stats "$work/dem.tif" >/dev/null || exit 2
# lon 6.25 to 6.75, lat 46.25 to 46.5, the east end of lake geneva, with class 80 (permanent water) as nodata
gdal_translate -q -of COG -srcwin 3000 18000 6000 3000 -a_nodata 80 "$worldcover" "$work/water.tif" || exit 2
python3 -I - "$work/dem.tif" "$work/stack.tif" <<'EOF' || exit 2
import sys
from osgeo import gdal
gdal.UseExceptions()
source = gdal.Open(sys.argv[1])
dem = source.GetRasterBand(1).ReadAsArray()
stack = gdal.GetDriverByName("MEM").Create("", source.RasterXSize, source.RasterYSize, 3, gdal.GDT_Float32)
stack.SetGeoTransform(source.GetGeoTransform())
stack.SetProjection(source.GetProjection())
for index, values in enumerate([dem, dem * 0.5 + 3, -dem], start=1):
    stack.GetRasterBand(index).WriteArray(values)
gdal.Translate(sys.argv[2], stack, format="COG")
EOF

cat >"$work/layers.toml" <<EOF
[[layer]]
name = "dem"
source = { kind = "cog", path = "$work/dem.tif" }

[[layer]]
name = "stack"
source = { kind = "cog", path = "$work/stack.tif" }

[[layer]]
name = "water"
source = { kind = "cog", path = "$work/water.tif", value_kind = "categorical" }
EOF

: >"$work/pairs.txt"
# run_pair <name> <layer> <input file> "<geoplumb run options>" "<gdal_translate options>"
run_pair() {
  local name=$1 layer=$2 input=$3 ours=$4 theirs=$5
  # shellcheck disable=SC2086
  "$geoplumb" run "$work/layers.toml" "$layer" $ours -o "$work/$name-geoplumb.tif" \
    || { echo "FAIL: geoplumb run $layer $ours"; exit 1; }
  # shellcheck disable=SC2086
  gdal_translate -q $theirs "$input" "$work/$name-gdal.tif" || { echo "FAIL: gdal_translate $theirs"; exit 2; }
  echo "$name|geoplumb run $ours|gdal_translate $theirs" >>"$work/pairs.txt"
}

run_pair srcwin dem "$work/dem.tif" "--srcwin 1000,1200,700,500" "-srcwin 1000 1200 700 500"
run_pair srcwin-outside water "$work/water.tif" "--srcwin -100,-50,400,300" "-srcwin -100 -50 400 300"
run_pair projwin dem "$work/dem.tif" "--bbox 7.30013,46.20031,7.55021,46.40042" "-projwin 7.30013 46.40042 7.55021 46.20031"
run_pair bands stack "$work/stack.tif" "--bands 3,1" "-b 3 -b 1"
run_pair dtype-i16 dem "$work/dem.tif" "--dtype i16" "-ot Int16"
run_pair dtype-u8 dem "$work/dem.tif" "--dtype u8" "-ot Byte"
run_pair dtype-f64 water "$work/water.tif" "--dtype f64" "-ot Float64"
run_pair scale-auto dem "$work/dem.tif" "--scale --dtype u8" "-scale -ot Byte"
# the source file has no dem.tif.aux.xml, so gdal takes the range from its 450 px overview
run_pair scale-auto-sampled dem "$dem" "--scale --dtype u8" "-scale -ot Byte"
run_pair scale-source dem "$work/dem.tif" "--scale=1000,3000" "-scale 1000 3000"
run_pair scale-both dem "$work/dem.tif" "--scale=1000,3000,-100,400 --dtype i16" "-scale 1000 3000 -100 400 -ot Int16"
run_pair scale-nodata water "$work/water.tif" "--scale=10,100,0,200" "-scale 10 100 0 200"
run_pair outsize-percent dem "$work/dem.tif" "--outsize 50%,50%" "-outsize 50% 50%"
run_pair outsize-aspect dem "$work/dem.tif" "--outsize 900,0" "-outsize 900 0"
run_pair outsize-pixels dem "$work/dem.tif" "--outsize 1000,1000" "-outsize 1000 1000"
run_pair nodata water "$work/water.tif" "--nodata 255" "-a_nodata 255"
run_pair nodata-none water "$work/water.tif" "--nodata none" "-a_nodata none"

python3 -I - "$work" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
# gdal_translate takes a 1000 px output from the 1800 px overview by nearest neighbour, and without
# precomputed statistics a -scale range from the smallest overview, see docs/gdal-parity.md
measured_only = {"outsize-pixels", "scale-auto-sampled"}
failures = []

for line in (work / "pairs.txt").read_text().splitlines():
    name, ours_command, theirs_command = line.split("|")
    ours, theirs = gdal.Open(str(work / f"{name}-geoplumb.tif")), gdal.Open(str(work / f"{name}-gdal.tif"))
    problems = []
    if (ours.RasterXSize, ours.RasterYSize, ours.RasterCount) != (theirs.RasterXSize, theirs.RasterYSize, theirs.RasterCount):
        problems.append(f"size {ours.RasterXSize}x{ours.RasterYSize}x{ours.RasterCount} against "
                        f"{theirs.RasterXSize}x{theirs.RasterYSize}x{theirs.RasterCount}")
    if any(abs(a - b) > 1e-12 for a, b in zip(ours.GetGeoTransform(), theirs.GetGeoTransform())):
        problems.append(f"geotransform {ours.GetGeoTransform()} against {theirs.GetGeoTransform()}")
    differing = cells = 0
    differences = []
    notes = []
    if not problems:
        for index in range(1, ours.RasterCount + 1):
            a, b = ours.GetRasterBand(index), theirs.GetRasterBand(index)
            if a.DataType != b.DataType:
                problems.append(f"band {index} is {gdal.GetDataTypeName(a.DataType)}, gdal's {gdal.GetDataTypeName(b.DataType)}")
                continue
            x, y = a.ReadAsArray(), b.ReadAsArray()
            ours_nodata, theirs_nodata = a.GetNoDataValue(), b.GetNoDataValue()
            ours_absent = numpy.isnan(x) if x.dtype.kind == "f" else numpy.zeros(x.shape, bool)
            theirs_absent = numpy.isnan(y) if y.dtype.kind == "f" else numpy.zeros(y.shape, bool)
            if ours_nodata is not None:
                ours_absent |= x == ours_nodata
            if theirs_nodata is not None:
                theirs_absent |= y == theirs_nodata
            # geoplumb marks absent float cells with nan and declares no nodata on a float band
            float_without_label = x.dtype.kind == "f" and ours_nodata is None and theirs_nodata is not None
            if ours_nodata != theirs_nodata and not float_without_label:
                problems.append(f"band {index} nodata {ours_nodata} against {theirs_nodata}")
            if float_without_label:
                notes.append(f"band {index}: {int(ours_absent.sum())} absent cells are nan, gdal holds them at its nodata {theirs_nodata}")
            same = (x == y) | (ours_absent & theirs_absent)
            differing += int((~same).sum())
            cells += x.size
            if (~same).any():
                differences.append(numpy.abs(x.astype(float) - y.astype(float))[~same])
        if differing:
            difference = numpy.concatenate(differences)
            problems.append(f"{differing} of {cells} cells differ, median {numpy.median(difference):.3f}, "
                            f"max {difference.max():.3f}")
    gated = name not in measured_only
    verdict = "PASS" if not problems else ("FAIL" if gated else "MEASURED")
    summary = "; ".join(problems) if problems else f"{cells} cells in {ours.RasterCount} bands equal"
    summary = "; ".join([summary, *notes])
    print(f"RESULT {name}: {ours_command} against {theirs_command}: {summary} {verdict}")
    if problems and gated:
        failures.append(name)
sys.exit(1 if failures else 0)
EOF
translate_status=$?

# pixel-info against gdallocationinfo -valonly
: >"$work/points.txt"
point() {
  local name=$1 file=$2
  shift 2
  local ours theirs
  ours=$("$geoplumb" pixel-info "$file" "$@" 2>/dev/null | tr '\n' ' ')
  local gdal_options=()
  local coordinates=()
  while [ $# -gt 0 ]; do
    case $1 in
      --geoloc) gdal_options+=(-geoloc) ;;
      --crs) gdal_options+=(-l_srs "$2"); shift ;;
      *) coordinates+=("$1") ;;
    esac
    shift
  done
  theirs=$(gdallocationinfo -valonly "${gdal_options[@]}" "$file" "${coordinates[@]}" 2>/dev/null | tr '\n' ' ')
  echo "$name|$ours|$theirs" >>"$work/points.txt"
}
point dem-pixel "$work/dem.tif" 1234 2345
point dem-pixel-fraction "$work/dem.tif" 1234.7 2345.2
point dem-right-edge "$work/dem.tif" 3600 3599.5
point dem-geoloc "$work/dem.tif" --geoloc 7.65 46.645
point dem-utm "$work/dem.tif" --crs EPSG:32632 400000 5170000
point stack-pixel "$work/stack.tif" 100 3000
point water-nodata "$work/water.tif" --geoloc 6.6 46.4
point water-land "$work/water.tif" 10 10
point dem-off "$work/dem.tif" 3601 10
read -r west north east south < <(python3 -I -c '
import sys
from osgeo import gdal
gdal.UseExceptions()
x, width, _, y, _, height = gdal.Open(sys.argv[1]).GetGeoTransform()
print(x, y, x + 3600 * width, y + 3600 * height)
' "$work/dem.tif")
gdal_translate -q -a_ullr "$west" "$south" "$east" "$north" "$work/dem.tif" "$work/dem-south-up.tif" || exit 2
point south-up-pixel "$work/dem-south-up.tif" 1234 2345
point south-up-geoloc "$work/dem-south-up.tif" --geoloc 7.65 46.645

python3 -I - "$work/points.txt" <<'EOF'
import sys
import numpy
failures = []
for line in open(sys.argv[1]).read().splitlines():
    name, ours, theirs = line.split("|")
    ours, theirs = ours.split(), theirs.split()
    equal = len(ours) == len(theirs) and all(
        numpy.float32(a) == numpy.float32(b) for a, b in zip(ours, theirs))
    print(f"RESULT pixel-info {name}: geoplumb {ours} gdallocationinfo {theirs} {'PASS' if equal else 'FAIL'}")
    if not equal:
        failures.append(name)
sys.exit(1 if failures else 0)
EOF
point_status=$?

# tile-index against gdaltindex on four quarters of the copernicus tile
quarters=()
for column in 0 1800; do
  for row in 0 1800; do
    gdal_translate -q -srcwin $column $row 1800 1800 "$work/dem.tif" "$work/quarter-$column-$row.tif" || exit 2
    quarters+=("$work/quarter-$column-$row.tif")
  done
done
"$geoplumb" tile-index -o "$work/index-geoplumb.gpkg" "${quarters[@]}" || { echo "FAIL: geoplumb tile-index"; exit 1; }
"$geoplumb" tile-index -o "$work/index-geoplumb.geojson" "${quarters[@]}" || { echo "FAIL: geoplumb tile-index"; exit 1; }
gdaltindex -f GPKG "$work/index-gdal.gpkg" "${quarters[@]}" >/dev/null || exit 2
gdaltindex -f GeoJSON "$work/index-gdal.geojson" "${quarters[@]}" >/dev/null || exit 2

python3 -I - "$work" <<'EOF'
import sys
from pathlib import Path
from osgeo import ogr
ogr.UseExceptions()
work = Path(sys.argv[1])
failures = []


def read(path):
    # gdal's python bindings free a dataset nothing names, and its layers with it
    dataset = ogr.Open(str(path))
    layer = dataset.GetLayer(0)
    reference = layer.GetSpatialRef()
    code = reference.GetAuthorityCode(None) if reference else None
    features = sorted((feature.GetField("location"), feature.GetGeometryRef().ExportToWkt()) for feature in layer)
    return layer.GetName(), code, features


for extension in ["gpkg", "geojson"]:
    ours, theirs = read(work / f"index-geoplumb.{extension}"), read(work / f"index-gdal.{extension}")
    problems = []
    if extension == "gpkg" and ours[0].replace("geoplumb", "gdal") != theirs[0]:
        problems.append(f"layer {ours[0]} against {theirs[0]}")
    if ours[1] != theirs[1]:
        problems.append(f"crs EPSG:{ours[1]} against EPSG:{theirs[1]}")
    if ours[2] != theirs[2]:
        problems.append(f"features {ours[2]} against {theirs[2]}")
    verdict = "PASS" if not problems else "FAIL"
    print(f"RESULT tile-index .{extension}: {len(ours[2])} footprints, location and polygon text "
          f"{'equal to' if not problems else 'against'} gdaltindex {'; '.join(problems)} {verdict}")
    if problems:
        failures.append(extension)
sys.exit(1 if failures else 0)
EOF
index_status=$?

if [ $translate_status -ne 0 ] || [ $point_status -ne 0 ] || [ $index_status -ne 0 ]; then
  echo "PROOF FAIL"
  exit 1
fi
echo PROOF PASS
