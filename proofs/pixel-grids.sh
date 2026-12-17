#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/pixel-grids.sh
# rasters whose cells are not square or are rotated, against gdal_translate and gdalwarp -tr square:
# copernicus glo-30 N60E007, 1800 by 3600 cells of 2 by 1 arcseconds, whole; a 516 by 388 window of glo-30 N46E007 at
# 516 by 194, at 516 by 60, with a nodata border, rotated, and as masked bytes; an esa worldcover window at 516 by 194
# and rotated; and the first of these written by gdal as a vrt, a south-up vrt, a vrt of a south-up GeoTIFF, AAIGrid, XYZ,
# ENVI, HFA, EHdr, NetCDF and Zarr.
# copy: geoplumb run on the layer's own grid against gdal's read of the file, size, geotransform within 1e-9 and every
# cell equal. rotated and south-up cells are written as png, since geoplumb writes no geotiff of them and run refuses one.
# square: geoplumb run on the grid of gdalwarp -tr square, -r bilinear for a continuous layer and -r near for a
# categorical one, every cell gdalwarp gives a value equal, bilinear float32 within one float32 step, and the same cells
# nodata. geoplumb run resamples when the layer's grid is another one, so equal cells prove the grid too.
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features webp}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$northern_dem" "$worldcover"

prepare() {
  "$@" >>"$work/prepare.log" 2>&1 || { cat "$work/prepare.log"; echo "UNEXPECTED: $*"; exit 2; }
}
gdal_edit=(python3 -I -m osgeo_utils.gdal_edit)
prepare gdal_translate -q -srcwin 1200 1200 516 388 "$dem" "$work/window.tif"
prepare gdal_translate -q -outsize 516 194 "$work/window.tif" "$work/dem.tif"
prepare gdal_translate -q -outsize 516 60 "$work/window.tif" "$work/flat.tif"
prepare gdal_translate -q -srcwin -150 -50 516 194 -a_nodata -9999 "$work/dem.tif" "$work/holes.tif"
prepare gdal_translate -q -srcwin 18000 18000 516 388 -outsize 516 194 "$worldcover" "$work/landcover.tif"
for name in dem landcover; do
  prepare cp "$work/$name.tif" "$work/$name-rotated.tif"
  prepare "${gdal_edit[@]}" -a_srs EPSG:4326 -a_ulurll 7.33 46.67 7.47 46.70 7.30 46.56 "$work/$name-rotated.tif"
done
prepare gdal_translate -q -ot Byte -b 1 -b 1 -scale_1 300 4600 0 255 -scale_2 300 4600 255 0 "$work/dem.tif" "$work/bytes.tif"
prepare python3 -I -m osgeo_utils.gdal_calc -A "$work/bytes.tif" --outfile "$work/valid.tif" --calc "255*(A<70)" --type Byte --NoDataValue none --quiet
prepare python3 -I -m osgeo_utils.gdal_merge -q -separate -o "$work/bytes-valid.tif" "$work/bytes.tif" "$work/valid.tif"
prepare gdal_translate -q -b 1 -b 2 -mask 3 "$work/bytes-valid.tif" "$work/masked.tif"

prepare gdal_translate -q -of VRT "$work/dem.tif" "$work/dem.vrt"
prepare gdal_translate -q -of VRT "$work/dem.tif" "$work/south-up.vrt"
prepare python3 -I -c '
import sys
from osgeo import gdal
gdal.UseExceptions()
dataset = gdal.Open(sys.argv[1], gdal.GA_Update)
x, width, _, y, _, height = dataset.GetGeoTransform()
dataset.SetGeoTransform((x, width, 0, y + dataset.RasterYSize * height, 0, -height))
' "$work/south-up.vrt"
prepare gdal_translate -q "$work/south-up.vrt" "$work/south-up.tif"
prepare gdal_translate -q -of VRT "$work/south-up.tif" "$work/south-up-file.vrt"
prepare gdal_translate -q -of AAIGrid -co FORCE_CELLSIZE=FALSE "$work/dem.tif" "$work/dem.asc"
prepare gdal_translate -q -of XYZ "$work/dem.tif" "$work/dem.xyz"
prepare gdal_translate -q -of ENVI "$work/dem.tif" "$work/envi.dat"
prepare gdal_translate -q -of HFA "$work/dem.tif" "$work/dem.img"
prepare gdal_translate -q -of EHdr "$work/dem.tif" "$work/dem.bil"
prepare gdal_translate -q -of netCDF "$work/dem.tif" "$work/dem.nc"
prepare gdal_translate -q -of ZARR "$work/dem.tif" "$work/dem.zarr"

# name|layer source|the dataset gdal opens
cases=(
  "glo30-n60|kind = \"cog\", path = \"$northern_dem\"|$northern_dem"
  "dem|kind = \"cog\", path = \"$work/dem.tif\"|$work/dem.tif"
  "flat|kind = \"cog\", path = \"$work/flat.tif\"|$work/flat.tif"
  "holes|kind = \"cog\", path = \"$work/holes.tif\"|$work/holes.tif"
  "landcover|kind = \"cog\", path = \"$work/landcover.tif\"|$work/landcover.tif"
  "masked|kind = \"cog\", path = \"$work/masked.tif\"|$work/masked.tif"
  "dem-rotated|kind = \"cog\", path = \"$work/dem-rotated.tif\"|$work/dem-rotated.tif"
  "landcover-rotated|kind = \"cog\", path = \"$work/landcover-rotated.tif\"|$work/landcover-rotated.tif"
  "vrt|kind = \"vrt\", path = \"$work/dem.vrt\"|$work/dem.vrt"
  "vrt-south-up|kind = \"vrt\", path = \"$work/south-up.vrt\"|$work/south-up.vrt"
  "vrt-south-up-file|kind = \"vrt\", path = \"$work/south-up-file.vrt\"|$work/south-up-file.vrt"
  "aaigrid|kind = \"aaigrid\", path = \"$work/dem.asc\"|$work/dem.asc"
  "xyz|kind = \"xyz\", path = \"$work/dem.xyz\", crs = \"EPSG:4326\"|$work/dem.xyz"
  "envi|kind = \"envi\", path = \"$work/envi.dat\"|$work/envi.dat"
  "hfa|kind = \"hfa\", path = \"$work/dem.img\"|$work/dem.img"
  "ehdr|kind = \"ehdr\", path = \"$work/dem.bil\"|$work/dem.bil"
  "netcdf|kind = \"netcdf\", path = \"$work/dem.nc\", variable = \"Band1\"|NETCDF:$work/dem.nc:Band1"
  "zarr|kind = \"zarr\", path = \"$work/dem.zarr\", array = \"dem\", crs = \"EPSG:4326\"|$work/dem.zarr"
)

layers=$work/layers.toml
: >"$layers"
: >"$work/cases.txt"
for entry in "${cases[@]}"; do
  IFS='|' read -r name source dataset <<<"$entry"
  for value_kind in continuous categorical; do
    printf '[[layer]]\nname = "%s-%s"\nsource = { %s, value_kind = "%s" }\n\n' "$name" "$value_kind" "$source" "$value_kind" >>"$layers"
  done
done

for entry in "${cases[@]}"; do
  IFS='|' read -r name _ dataset <<<"$entry"
  output=$work/$name-copy.tif
  case $name in
    *-rotated | vrt-south-up*)
      "$geoplumb" run "$layers" "$name-continuous" --format gtiff -o "$output" 2>"$work/$name-refusal.err" \
        && echo "geoplumb wrote the geotiff" >"$work/$name-refusal.err"
      output=$work/$name-copy.png
      "$geoplumb" run "$layers" "$name-continuous" --dtype u16 -o "$output" 2>"$work/$name-copy.err"
      ;;
    *) "$geoplumb" run "$layers" "$name-continuous" --format gtiff -o "$output" 2>"$work/$name-copy.err" ;;
  esac
  echo "copy|$name|$dataset|$output" >>"$work/cases.txt"
  for method in bilinear:continuous near:categorical; do
    resampling=${method%:*} value_kind=${method#*:}
    case $name in
      masked) absent=(-dstalpha) ;;
      landcover*) absent=(-dstnodata 0) ;;
      *) absent=(-dstnodata nan) ;;
    esac
    # worldcover classes are never interpolated
    [[ $name == landcover* && $resampling == bilinear ]] && continue
    warped=$work/$name-$resampling-gdal.tif
    gdalwarp -q -tr square -r "$resampling" -t_srs EPSG:4326 -s_srs EPSG:4326 "${absent[@]}" "$dataset" "$warped" 2>"$work/gdalwarp.log" \
      || { cat "$work/gdalwarp.log"; echo "UNEXPECTED: gdalwarp on $name"; exit 2; }
    read -r bbox resolution < <(python3 -I -c '
import sys
from osgeo import gdal
gdal.UseExceptions()
dataset = gdal.Open(sys.argv[1])
x, pixel, _, y, _, _ = dataset.GetGeoTransform()
print(f"{x!r},{y - dataset.RasterYSize * pixel!r},{x + dataset.RasterXSize * pixel!r},{y!r} {pixel!r}")
' "$warped")
    output=$work/$name-$resampling-geoplumb.tif
    "$geoplumb" run "$layers" "$name-$value_kind" --crs EPSG:4326 "--bbox=$bbox" --resolution "$resolution" --format gtiff -o "$output" 2>"$work/$name-$resampling.err"
    echo "$resampling|$name|$warped|$output" >>"$work/cases.txt"
  done
done

python3 -I - "$work" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
lines = (work / "cases.txt").read_text().splitlines()
failures = 0


def absent_cells(dataset, index, values):
    band = dataset.GetRasterBand(index)
    absent = numpy.isnan(values) if values.dtype.kind == "f" else numpy.zeros(values.shape, bool)
    nodata = band.GetNoDataValue()
    if nodata is not None and not numpy.isnan(nodata):
        absent |= values == nodata
    if band.GetMaskFlags() & gdal.GMF_PER_DATASET:
        absent |= band.GetMaskBand().ReadAsArray() == 0
    return absent


for line in lines:
    kind, name, theirs_path, ours_path = line.split("|")
    if not Path(ours_path).exists():
        log = work / (f"{name}-copy.err" if kind == "copy" else f"{name}-{kind}.err")
        print(f"RESULT {name} {kind}: geoplumb run failed: {log.read_text().strip()} FAIL")
        failures += 1
        continue
    theirs, ours = gdal.Open(theirs_path), gdal.Open(ours_path)
    problems = []
    png = ours_path.endswith(".png")
    alpha = theirs.GetRasterBand(theirs.RasterCount).GetColorInterpretation() == gdal.GCI_AlphaBand
    bands = theirs.RasterCount - alpha
    if (ours.RasterXSize, ours.RasterYSize, ours.RasterCount) != (theirs.RasterXSize, theirs.RasterYSize, bands):
        problems.append(f"size {ours.RasterXSize}x{ours.RasterYSize}x{ours.RasterCount} against {theirs.RasterXSize}x{theirs.RasterYSize}x{bands}")
    theirs_transform = theirs.GetGeoTransform()
    if any(abs(a - b) > 1e-9 for a, b in zip(ours.GetGeoTransform(), theirs_transform)):
        problems.append(f"geotransform {ours.GetGeoTransform()} against {theirs_transform}")
    cells = absent = unequal = 0
    largest = 0.0
    for index in range(1, bands + 1) if not problems else []:
        x = ours.GetRasterBand(index).ReadAsArray()
        y = theirs.GetRasterBand(index).ReadAsArray()
        ours_absent, theirs_absent = absent_cells(ours, index, x), absent_cells(theirs, index, y)
        if alpha:
            theirs_absent = theirs.GetRasterBand(theirs.RasterCount).ReadAsArray() == 0
        if png:
            # geoplumb's u16 rounds halves up
            y = numpy.floor(y.astype(numpy.float64) + 0.5)
        if (ours_absent != theirs_absent).any():
            problems.append(f"band {index}: {int((ours_absent != theirs_absent).sum())} cells are nodata on one side only")
        both = ~ours_absent & ~theirs_absent
        # netcdf variables are read as float64, and gdalwarp keeps the file's float32
        if y.dtype == numpy.float32:
            x = x.astype(numpy.float32)
        difference = numpy.abs(x.astype(numpy.float64) - y.astype(numpy.float64))[both]
        step = numpy.spacing(numpy.abs(y[both]).astype(numpy.float32)).astype(numpy.float64)
        allowed = step if kind == "bilinear" and y.dtype == numpy.float32 else 0.0
        cells += x.size
        absent += int(ours_absent.sum())
        unequal += int((difference > 0).sum())
        largest = max(largest, float(difference.max()))
        if (difference > allowed).any():
            problems.append(f"band {index}: {int((difference > allowed).sum())} cells differ by up to {difference.max():g}")
    if png:
        refusal = (work / f"{name}-refusal.err").read_text().strip()
        if "holds no rotated, flipped or south-up cells" not in refusal:
            problems.append(f"a geotiff copy is not refused: {refusal}")
    summary = "; ".join(problems) if problems else f"{cells} cells, {absent} nodata, {unequal} differ, by at most {largest:g}"
    print(f"RESULT {name} {kind}: {theirs.RasterXSize}x{theirs.RasterYSize} {summary} {'FAIL' if problems else 'PASS'}")
    failures += bool(problems)

print(f"{len(lines) - failures} of {len(lines)} comparisons pass")
print("PROOF FAIL" if failures else "PROOF PASS")
sys.exit(1 if failures else 0)
EOF
