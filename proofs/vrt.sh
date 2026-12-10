#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/vrt.sh
# the vrt source and geoplumb build-vrt against gdal, on tiles gdal_translate -srcwin cuts from copernicus glo-30
# (float32) and from a worldcover window (byte): overlapping tiles, tiles with nodata holes, -srcnodata and -vrtnodata,
# a -separate stack, a tile at twice the pixel size under -resolution highest, lowest and average, -te with -tr, and a
# hand-written vrt with ScaleRatio, ScaleOffset, NODATA, a sub-window SrcRect, an upsampling DstRect and an absolute
# path. per case, geoplumb run over the gdalbuildvrt vrt against gdal's read of it: size, geotransform, sample type,
# nodata and every cell, a nan in a float output standing for gdal's declared nodata. geoplumb build-vrt's vrt against
# gdalbuildvrt's, both read through gdal: size, geotransform, crs, sample type, nodata and every cell. geoplumb info
# on the vrt against gdalinfo: size, geotransform, crs, sample type and nodata of each band
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"
mkdir "$work/tiles"
tiles=$work/tiles

gdal_translate -q -srcwin 0 0 1200 900 "$dem" "$tiles/dem-1.tif" || exit 2
gdal_translate -q -srcwin 1000 700 1200 900 "$dem" "$tiles/dem-2.tif" || exit 2
gdal_translate -q -srcwin 2000 0 1000 1600 "$dem" "$tiles/dem-3.tif" || exit 2
# twice the pixel size, by gdal_translate's nearest neighbour
gdal_translate -q -srcwin 1800 1400 1000 1000 -outsize 50% 50% "$dem" "$tiles/dem-coarse.tif" || exit 2
# the east end of lake geneva, with class 80 (permanent water) as nodata in two tiles and none in the third
gdal_translate -q -srcwin 3000 18000 1500 1200 -a_nodata 80 "$worldcover" "$tiles/water-1.tif" || exit 2
gdal_translate -q -srcwin 4000 18600 1500 1200 -a_nodata 80 "$worldcover" "$tiles/water-2.tif" || exit 2
gdal_translate -q -srcwin 3500 19000 1200 1000 -a_nodata none "$worldcover" "$tiles/water-3.tif" || exit 2
# dem-2 with every cell below 1200 m set to a -9999 nodata
python3 -I - "$tiles/dem-2.tif" "$tiles/dem-2-holes.tif" <<'EOF' || exit 2
import sys
from osgeo import gdal
gdal.UseExceptions()
source = gdal.Open(sys.argv[1])
values = source.GetRasterBand(1).ReadAsArray()
values[values < 1200] = -9999
holes = gdal.GetDriverByName("GTiff").Create(sys.argv[2], source.RasterXSize, source.RasterYSize, 1, gdal.GDT_Float32)
holes.SetGeoTransform(source.GetGeoTransform())
holes.SetProjection(source.GetProjection())
holes.GetRasterBand(1).SetNoDataValue(-9999)
holes.GetRasterBand(1).WriteArray(values)
EOF
# a window starting 150.5 pixels in, reaching 40 pixels north of the tiles, at 1.7 times the pixel size
read -r te tr < <(python3 -I - "$tiles/dem-1.tif" <<'EOF'
import sys
from osgeo import gdal
gdal.UseExceptions()
x, pixel, _, y, _, _ = gdal.Open(sys.argv[1]).GetGeoTransform()
corners = [x + 150.5 * pixel, y - 1500.25 * pixel, x + 2600.75 * pixel, y + 40 * pixel]
print(",".join(f"{value:.17g}" for value in corners), f"{1.7 * pixel:.17g}")
EOF
)

: >"$work/cases.txt"
: >"$work/layers.toml"
# build_case <name> "<gdalbuildvrt options>" "<geoplumb build-vrt options>" <file>...
build_case() {
  local name=$1 theirs=$2 ours=$3
  shift 3
  # shellcheck disable=SC2086
  gdalbuildvrt -q $theirs "$work/$name-gdal.vrt" "$@" || { echo "FAIL: gdalbuildvrt $theirs"; exit 2; }
  # shellcheck disable=SC2086
  "$geoplumb" build-vrt $ours -o "$work/$name-geoplumb.vrt" "$@" || { echo "FAIL: geoplumb build-vrt $ours"; exit 1; }
  printf '[[layer]]\nname = "%s"\nsource = { kind = "vrt", path = "%s" }\n\n' "$name" "$work/$name-gdal.vrt" >>"$work/layers.toml"
  echo "$name|gdalbuildvrt${theirs:+ $theirs}|geoplumb build-vrt${ours:+ $ours}" >>"$work/cases.txt"
}

build_case mosaic "" "" "$tiles/dem-1.tif" "$tiles/dem-2.tif" "$tiles/dem-3.tif"
build_case mosaic-holes "" "" "$tiles/dem-1.tif" "$tiles/dem-2-holes.tif" "$tiles/dem-3.tif"
build_case water "" "" "$tiles/water-1.tif" "$tiles/water-2.tif" "$tiles/water-3.tif"
build_case water-srcnodata "-srcnodata 40 -vrtnodata 255" "--srcnodata 40 --vrtnodata 255" \
  "$tiles/water-1.tif" "$tiles/water-2.tif" "$tiles/water-3.tif"
build_case water-srcnodata-none "-srcnodata none" "--srcnodata none" \
  "$tiles/water-1.tif" "$tiles/water-2.tif" "$tiles/water-3.tif"
build_case separate "-separate" "--separate" "$tiles/dem-1.tif" "$tiles/dem-2-holes.tif" "$tiles/dem-3.tif"
build_case highest "-resolution highest" "--resolution highest" "$tiles/dem-1.tif" "$tiles/dem-coarse.tif"
build_case lowest "-resolution lowest" "--resolution lowest" "$tiles/dem-1.tif" "$tiles/dem-coarse.tif"
build_case average "" "" "$tiles/dem-1.tif" "$tiles/dem-coarse.tif"
build_case te-tr "-te ${te//,/ } -tr $tr $tr" "--te $te --tr $tr" \
  "$tiles/dem-1.tif" "$tiles/dem-2-holes.tif" "$tiles/dem-3.tif"

# dem-1's 400 x 300 window at (100, 100) upsampled onto 600 x 450 pixels and scaled into int16, with dem-3 over it
python3 -I - "$tiles/dem-1.tif" "$work/hand.vrt" "$tiles/dem-3.tif" <<'EOF' || exit 2
import sys
from osgeo import gdal
gdal.UseExceptions()
import numpy
source = gdal.Open(sys.argv[1])
geotransform = ", ".join(repr(value) for value in source.GetGeoTransform())
# the window's most frequent value, so the NODATA masks cells
values, counts = numpy.unique(source.GetRasterBand(1).ReadAsArray(100, 100, 400, 300), return_counts=True)
nodata = repr(float(values[counts.argmax()]))
open(sys.argv[2], "w").write(f"""<VRTDataset rasterXSize="900" rasterYSize="700">
  <SRS>{gdal.Open(sys.argv[1]).GetProjection()}</SRS>
  <GeoTransform>{geotransform}</GeoTransform>
  <VRTRasterBand dataType="Int16" band="1">
    <NoDataValue>-32768</NoDataValue>
    <ComplexSource resampling="nearest">
      <SourceFilename relativeToVRT="1">tiles/dem-1.tif</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="100" yOff="100" xSize="400" ySize="300" />
      <DstRect xOff="0" yOff="0" xSize="600" ySize="450" />
      <NODATA>{nodata}</NODATA>
      <ScaleOffset>10</ScaleOffset>
      <ScaleRatio>0.5</ScaleRatio>
    </ComplexSource>
    <SimpleSource>
      <SourceFilename relativeToVRT="0">{sys.argv[3]}</SourceFilename>
      <SourceBand>1</SourceBand>
      <SrcRect xOff="0" yOff="0" xSize="300" ySize="300" />
      <DstRect xOff="500" yOff="300" xSize="300" ySize="300" />
    </SimpleSource>
  </VRTRasterBand>
</VRTDataset>
""")
EOF
printf '[[layer]]\nname = "hand"\nsource = { kind = "vrt", path = "%s" }\n' "$work/hand.vrt" >>"$work/layers.toml"
echo "hand|hand-written|" >>"$work/cases.txt"

while IFS='|' read -r name _ _; do
  vrt=$work/$name-gdal.vrt
  [ "$name" = hand ] && vrt=$work/hand.vrt
  "$geoplumb" run "$work/layers.toml" "$name" -o "$work/$name-read.tif" </dev/null || { echo "FAIL: geoplumb run $name"; exit 1; }
  "$geoplumb" info "$vrt" >"$work/$name-info.txt" </dev/null || { echo "FAIL: geoplumb info $vrt"; exit 1; }
done <"$work/cases.txt"

python3 -I - "$work" <<'EOF'
import json
import subprocess
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
failures = []
sample_types = {"Byte": "u8", "Int8": "i8", "UInt16": "u16", "Int16": "i16", "UInt32": "u32", "Int32": "i32",
                "Float32": "f32", "Float64": "f64"}


def same_nodata(a, b):
    return a == b or (a is not None and b is not None and numpy.isnan(a) and numpy.isnan(b))


def compare_read(ours, theirs):
    # geoplumb's read written as a geotiff, against gdal's read of the vrt
    problems, notes, differing, cells = [], [], 0, 0
    if (ours.RasterXSize, ours.RasterYSize, ours.RasterCount) != (theirs.RasterXSize, theirs.RasterYSize, theirs.RasterCount):
        return [f"size {ours.RasterXSize}x{ours.RasterYSize}x{ours.RasterCount} against "
                f"{theirs.RasterXSize}x{theirs.RasterYSize}x{theirs.RasterCount}"], notes, 0
    if any(abs(a - b) > 1e-12 for a, b in zip(ours.GetGeoTransform(), theirs.GetGeoTransform())):
        problems.append(f"geotransform {ours.GetGeoTransform()} against {theirs.GetGeoTransform()}")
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
        if not same_nodata(ours_nodata, theirs_nodata) and not float_without_label:
            problems.append(f"band {index} nodata {ours_nodata} against {theirs_nodata}")
        if float_without_label:
            notes.append(f"band {index}: {int(ours_absent.sum())} absent cells are nan, gdal holds them at its nodata {theirs_nodata}")
        same = (x == y) | (ours_absent & theirs_absent)
        differing += int((~same).sum())
        cells += x.size
        if (~same).any():
            difference = numpy.abs(x.astype(float) - y.astype(float))[~same]
            problems.append(f"band {index}: {int((~same).sum())} of {x.size} cells differ, max {difference.max():.3f}")
    return problems, notes, cells


def compare_built(ours, theirs):
    # both vrts read through gdal
    problems, cells = [], 0
    if (ours.RasterXSize, ours.RasterYSize, ours.RasterCount) != (theirs.RasterXSize, theirs.RasterYSize, theirs.RasterCount):
        return [f"size {ours.RasterXSize}x{ours.RasterYSize}x{ours.RasterCount} against "
                f"{theirs.RasterXSize}x{theirs.RasterYSize}x{theirs.RasterCount}"], 0
    if ours.GetGeoTransform() != theirs.GetGeoTransform():
        problems.append(f"geotransform {ours.GetGeoTransform()} against {theirs.GetGeoTransform()}")
    if not ours.GetSpatialRef().IsSame(theirs.GetSpatialRef()):
        problems.append("crs differs")
    for index in range(1, ours.RasterCount + 1):
        a, b = ours.GetRasterBand(index), theirs.GetRasterBand(index)
        if a.DataType != b.DataType:
            problems.append(f"band {index} is {gdal.GetDataTypeName(a.DataType)}, gdal's {gdal.GetDataTypeName(b.DataType)}")
            continue
        if not same_nodata(a.GetNoDataValue(), b.GetNoDataValue()):
            problems.append(f"band {index} nodata {a.GetNoDataValue()} against {b.GetNoDataValue()}")
        x, y = a.ReadAsArray(), b.ReadAsArray()
        cells += x.size
        if not numpy.array_equal(x, y, equal_nan=x.dtype.kind == "f"):
            problems.append(f"band {index}: {int((x != y).sum())} of {x.size} cells differ")
    return problems, cells


def compare_info(text, vrt):
    lines = dict(line.split(": ", 1) for line in text.splitlines() if not line.startswith("- "))
    bands = [line[2:].split(": ", 1)[1].split(", ") for line in text.splitlines() if line.startswith("- ")]
    info = json.loads(subprocess.run(["gdalinfo", "-json", str(vrt)], check=True, capture_output=True, text=True).stdout)
    reference = osr.SpatialReference(wkt=info["coordinateSystem"]["wkt"])
    reference.AutoIdentifyEPSG()
    problems = []
    if lines["size"] != f"{info['size'][0]} x {info['size'][1]}":
        problems.append(f"size {lines['size']} against {info['size']}")
    # gdalinfo -json rounds the geotransform to 13 decimals
    geotransform = gdal.Open(str(vrt)).GetGeoTransform()
    if tuple(float(value) for value in lines["geotransform"].split(", ")) != geotransform:
        problems.append(f"geotransform {lines['geotransform']} against {geotransform}")
    if lines["crs"] != f"EPSG:{reference.GetAuthorityCode(None)}":
        problems.append(f"crs {lines['crs']} against EPSG:{reference.GetAuthorityCode(None)}")
    if len(bands) != len(info["bands"]):
        return problems + [f"{len(bands)} bands against {len(info['bands'])}"]
    for index, (band, theirs) in enumerate(zip(bands, info["bands"]), start=1):
        nodata = band[1].removeprefix("nodata ")
        ours_nodata = None if nodata == "none" else float(nodata)
        theirs_nodata = theirs.get("noDataValue")
        theirs_nodata = float(theirs_nodata) if theirs_nodata is not None else None
        if band[0] != sample_types[theirs["type"]] or not same_nodata(ours_nodata, theirs_nodata):
            problems.append(f"band {index} {band[0]} nodata {ours_nodata} against {theirs['type']} nodata {theirs_nodata}")
    return problems


for line in (work / "cases.txt").read_text().splitlines():
    name, theirs_command, ours_command = line.split("|")
    vrt = work / ("hand.vrt" if name == "hand" else f"{name}-gdal.vrt")
    problems, notes, cells = compare_read(gdal.Open(str(work / f"{name}-read.tif")), gdal.Open(str(vrt)))
    summary = "; ".join(problems) if problems else f"{cells} cells equal"
    verdict = "FAIL" if problems else "PASS"
    print(f"RESULT read {name}: geoplumb's read of the {theirs_command} vrt against gdal's: "
          f"{'; '.join([summary, *notes])} {verdict}")
    if problems:
        failures.append(f"read {name}")

    problems = compare_info((work / f"{name}-info.txt").read_text(), vrt)
    verdict = "FAIL" if problems else "PASS"
    print(f"RESULT info {name}: geoplumb info against gdalinfo: {'; '.join(problems) or 'size, geotransform, crs, band types and nodata equal'} {verdict}")
    if problems:
        failures.append(f"info {name}")

    if name == "hand":
        continue
    problems, cells = compare_built(gdal.Open(str(work / f"{name}-geoplumb.vrt")), gdal.Open(str(vrt)))
    summary = "; ".join(problems) if problems else f"size, geotransform, crs, band types, nodata and {cells} cells equal"
    verdict = "FAIL" if problems else "PASS"
    print(f"RESULT build-vrt {name}: {ours_command} against {theirs_command}, both read by gdal: {summary} {verdict}")
    if problems:
        failures.append(f"build-vrt {name}")
sys.exit(1 if failures else 0)
EOF
status=$?

if [ $status -ne 0 ]; then
  echo "PROOF FAIL"
  exit 1
fi
echo PROOF PASS
