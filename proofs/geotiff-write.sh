#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/geotiff-write.sh
# writes plain geotiffs with geoplumb run --format gtiff, and the same files with gdal_translate -co, from three
# sources on their own grid: a 2400 x 2401 worldcover window (byte, palette, nodata 0), a 900 px copernicus glo-30
# window (float32) and three distinct byte bands of the worldcover window. each is written raw, lzw, deflate and zstd,
# striped and tiled, with predictor 2 on bytes and floats and predictor 3 on floats, and copernicus also as a zstd cog
# with predictor 3.
# thresholds, fixed before the first run:
# gdal reports every geoplumb file with the compression and predictor its name gives, 256 px tiles when tiled, blocks
# one image wide and fewer rows than the image when striped, no overviews, and at least one striped file has a short
# last strip; the cog has overviews and passes gdal's cog validator;
# gdal's read of every geoplumb file equals gdal's read of its source in every cell of every band, with the source's
# sample type and nodata, and a one-band source's palette;
# geoplumb run over every gdal_translate file gives the source the same way;
# no source equals itself shifted one pixel east, so equality shows the grid
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

window="-srcwin 18000 18000 2400 2401"
# shellcheck disable=SC2086
gdal_translate -q $window "$worldcover" "$work/worldcover.tif" || { echo "FAIL: gdal_translate worldcover"; exit 1; }
gdal_translate -q -srcwin 2520 1080 900 900 "$dem" "$work/copernicus.tif" || { echo "FAIL: gdal_translate copernicus"; exit 1; }
# shellcheck disable=SC2086
gdal_translate -q $window -b 1 -b 1 -b 1 -scale_2 0 100 100 0 -scale_3 0 100 50 0 -colorinterp red,green,blue \
  "$worldcover" "$work/bands.tif" || { echo "FAIL: gdal_translate bands"; exit 1; }

run_layer() {
  local name=$1 file=$2 output=$3
  shift 3
  read -r west south east north pixel epsg < <(file_grid "$file")
  [ -n "${epsg:-}" ] || { echo "INCONCLUSIVE: no square-pixel grid or epsg for $file"; exit 1; }
  printf '[[layer]]\nname = "%s"\nsource = { kind = "cog", path = "%s" }\n' "$name" "$file" >"$work/$name.toml"
  "$geoplumb" run "$work/$name.toml" "$name" --bbox "$west,$south,$east,$north" --crs "EPSG:$epsg" --resolution "$pixel" \
    "$@" -o "$output" >"$work/$name.log" 2>&1 || { cat "$work/$name.log"; echo "FAIL: geoplumb run $name $*"; exit 1; }
}

# name: source_compression_predictor_layout, then geoplumb's options and gdal_translate's
cases=(
  "worldcover_raw_1_strips|--format gtiff|"
  "worldcover_lzw_1_strips|--format gtiff --compress lzw|-co COMPRESS=LZW"
  "worldcover_zstd_2_strips|--format gtiff --compress zstd --predictor 2|-co COMPRESS=ZSTD -co PREDICTOR=2"
  "worldcover_deflate_2_tiles|--format gtiff --compress deflate --predictor 2 --tiled|-co COMPRESS=DEFLATE -co PREDICTOR=2 -co TILED=YES"
  "worldcover_lzw_1_tiles|--format gtiff --compress lzw --tiled|-co COMPRESS=LZW -co TILED=YES"
  "copernicus_raw_1_tiles|--format gtiff --tiled|-co TILED=YES"
  "copernicus_lzw_3_strips|--format gtiff --compress lzw --predictor 3|-co COMPRESS=LZW -co PREDICTOR=3"
  "copernicus_deflate_2_strips|--format gtiff --compress deflate --predictor 2|-co COMPRESS=DEFLATE -co PREDICTOR=2"
  "copernicus_zstd_3_tiles|--format gtiff --compress zstd --predictor 3 --tiled|-co COMPRESS=ZSTD -co PREDICTOR=3 -co TILED=YES"
  "copernicus_zstd_3_cog|--compress zstd --predictor 3|-of COG -co COMPRESS=ZSTD -co PREDICTOR=FLOATING_POINT"
  "bands_lzw_2_strips|--format gtiff --compress lzw --predictor 2|-co COMPRESS=LZW -co PREDICTOR=2"
  "bands_zstd_1_tiles|--format gtiff --compress zstd --tiled|-co COMPRESS=ZSTD -co TILED=YES"
  "bands_deflate_2_tiles|--format gtiff --compress deflate --predictor 2 --tiled|-co COMPRESS=DEFLATE -co PREDICTOR=2 -co TILED=YES"
)
names=()
for case in "${cases[@]}"; do
  IFS='|' read -r name geoplumb_options gdal_options <<<"$case"
  source_name=${name%%_*}
  # shellcheck disable=SC2086
  run_layer "$name" "$work/$source_name.tif" "$work/$name.tif" $geoplumb_options
  # shellcheck disable=SC2086
  gdal_translate -q $gdal_options "$work/$source_name.tif" "$work/gdal_$name.tif" \
    || { echo "FAIL: gdal_translate $gdal_options"; exit 1; }
  run_layer "gdal_$name" "$work/gdal_$name.tif" "$work/gdal_$name.run.tif" --format gtiff
  names+=("$name")
done
python3 -I -m osgeo_utils.samples.validate_cloud_optimized_geotiff --full-check=yes "$work/copernicus_zstd_3_cog.tif" \
  || { echo "FAIL: copernicus_zstd_3_cog is not a valid cloud optimized geotiff"; exit 1; }

python3 -I - "$work" "${names[@]}" <<'EOF'
import os
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
names = sys.argv[2:]
failures = []
inconclusive = []
short_last_strip = False


def bands_with_nan(dataset):
    bands = []
    for index in range(1, dataset.RasterCount + 1):
        band = dataset.GetRasterBand(index)
        values = band.ReadAsArray().astype(numpy.float64)
        if band.GetNoDataValue() is not None:
            values[values == band.GetNoDataValue()] = numpy.nan
        bands.append(values)
    return numpy.stack(bands)


def band_types(dataset):
    return [gdal.GetDataTypeName(dataset.GetRasterBand(index).DataType) for index in range(1, dataset.RasterCount + 1)]


def nodata(dataset):
    return [dataset.GetRasterBand(index).GetNoDataValue() for index in range(1, dataset.RasterCount + 1)]


def palette(dataset):
    table = dataset.GetRasterBand(1).GetColorTable()
    if table is None:
        return None
    return [table.GetColorEntry(index) for index in range(table.GetCount())]


def differing_cells(path, source, reference):
    dataset = gdal.Open(str(path))
    problems = []
    if band_types(dataset) != band_types(source):
        problems.append(f"bands {band_types(dataset)}, the source's {band_types(source)}")
    if nodata(dataset) != nodata(source):
        problems.append(f"nodata {nodata(dataset)}, the source's {nodata(source)}")
    # tiff palette images have one band, and gdal_translate -b leaves the source's colour table on band 1
    if source.RasterCount == 1 and palette(dataset) != palette(source):
        problems.append("a palette that is not the source's")
    if dataset.GetGeoTransform() != source.GetGeoTransform():
        problems.append(f"geotransform {dataset.GetGeoTransform()}, the source's {source.GetGeoTransform()}")
    values = bands_with_nan(dataset)
    if values.shape != reference.shape:
        problems.append(f"shape {values.shape}, the source's {reference.shape}")
        return problems, -1
    return problems, int((~numpy.isclose(values, reference, rtol=0, atol=0, equal_nan=True)).sum())


sources = {}
for source_name in sorted({name.split("_")[0] for name in names}):
    source = gdal.Open(str(work / f"{source_name}.tif"))
    reference = bands_with_nan(source)
    if numpy.array_equal(reference[:, :, :-1], reference[:, :, 1:], equal_nan=True):
        inconclusive.append(f"{source_name} equals itself shifted one pixel east")
    sources[source_name] = (source, reference)
    print(f"{source_name}: {source.RasterXSize} x {source.RasterYSize}, bands {band_types(source)}, nodata {nodata(source)}, "
          f"palette {'yes' if palette(source) else 'no'}")

for name in names:
    failures_before = len(failures)
    source_name, compression, predictor, layout = name.split("_")
    source, reference = sources[source_name]
    ours = gdal.Open(str(work / f"{name}.tif"))
    band = ours.GetRasterBand(1)
    block_width, block_rows = band.GetBlockSize()
    structure = ours.GetMetadata("IMAGE_STRUCTURE")
    reported = (structure.get("COMPRESSION", "raw").lower(), structure.get("PREDICTOR", "1"))
    overviews = band.GetOverviewCount()
    our_bytes = os.path.getsize(work / f"{name}.tif")
    gdal_bytes = os.path.getsize(work / f"gdal_{name}.tif")
    print(f"{name}: gdalinfo compression {reported[0]}, predictor {reported[1]}, blocks {block_width} x {block_rows}, "
          f"overviews {overviews}, {our_bytes} bytes, gdal_translate's {gdal_bytes} bytes ({our_bytes / gdal_bytes:.2f})")
    if reported != (compression, predictor):
        failures.append(f"{name}: gdal reports {reported}, not {(compression, predictor)}")
    if layout == "tiles" and (block_width, block_rows) != (256, 256):
        failures.append(f"{name}: blocks {block_width} x {block_rows}, not 256 px tiles")
    if layout == "strips":
        if block_width != ours.RasterXSize or block_rows >= ours.RasterYSize:
            failures.append(f"{name}: blocks {block_width} x {block_rows} are not strips of a {ours.RasterXSize} px wide image")
        short_last_strip = short_last_strip or ours.RasterYSize % block_rows != 0
    if (layout == "cog") != (overviews > 0):
        failures.append(f"{name}: {overviews} overviews")

    for path, what in [(work / f"{name}.tif", "geoplumb's file read by gdal"), (work / f"gdal_{name}.run.tif", "geoplumb's read of gdal's file")]:
        problems, differing = differing_cells(path, source, reference)
        print(f"  {what}: {differing} cells differ from the source")
        failures.extend(f"{name}, {what}: {problem}" for problem in problems)
        if differing:
            failures.append(f"{name}, {what}: {differing} cells differ from the source")
    print(f"RESULT {name}: {reported[0]} predictor {reported[1]} {layout}, every cell equal both ways "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

if not short_last_strip:
    inconclusive.append("no striped file has a short last strip")
for failure in failures:
    print("FAIL:", failure)
for reason in inconclusive:
    print("INCONCLUSIVE:", reason)
if failures:
    sys.exit(3)
if inconclusive:
    sys.exit(4)
sys.exit(0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  4) echo "INCONCLUSIVE: see the INCONCLUSIVE lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
