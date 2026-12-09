#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb built with --features webp> GEOPLUMB_PROOF_DATA=<directory> proofs/image-write.sh
# writes png, jpeg and webp with geoplumb run, chosen by the output extension, and the same with
# gdal_translate -of PNG, JPEG and WEBP at their defaults, from sources on their own grid: a 2400 x 2401 worldcover
# window (byte, palette, nodata 0), and a 900 px copernicus glo-30 window as uint16, as one grey byte band, and as three
# and four distinct byte bands.
# thresholds:
# gdal opens every geoplumb file with the driver its extension names, and takes the source's geotransform, crs and
# nodata from the .aux.xml beside it, as it does for gdal_translate's;
# every png equals the source in every cell of every band with its sample type, and the worldcover png has the
# source's palette;
# every jpeg and webp has the source's band count and type, and its psnr against the source is at most 1 db under
# gdal_translate's, and the largest difference of any cell from gdal_translate's decode is printed;
# no source equals itself shifted one pixel east
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

window="-srcwin 2520 1080 900 900"
three="-ot Byte -b 1 -b 1 -b 1 -scale_1 300 4600 0 255 -scale_2 300 4600 255 0 -scale_3 300 2500 0 255"
gdal_translate -q -srcwin 18000 18000 2400 2401 "$worldcover" "$work/worldcover.tif" || { echo "FAIL: gdal_translate worldcover"; exit 1; }
# shellcheck disable=SC2086
gdal_translate -q $window -ot UInt16 "$dem" "$work/uint16.tif" || { echo "FAIL: gdal_translate uint16"; exit 1; }
# shellcheck disable=SC2086
gdal_translate -q $window -ot Byte -scale 300 4600 0 255 "$dem" "$work/grey.tif" || { echo "FAIL: gdal_translate grey"; exit 1; }
# shellcheck disable=SC2086
gdal_translate -q $window $three -colorinterp red,green,blue "$dem" "$work/rgb.tif" || { echo "FAIL: gdal_translate rgb"; exit 1; }
# shellcheck disable=SC2086
gdal_translate -q $window $three -b 1 -scale_4 300 3500 255 0 -colorinterp red,green,blue,alpha "$dem" "$work/rgba.tif" \
  || { echo "FAIL: gdal_translate rgba"; exit 1; }

# name: source_driver
names=(worldcover_png uint16_png grey_png rgb_png rgba_png grey_jpeg rgb_jpeg rgb_webp rgba_webp)
for name in "${names[@]}"; do
  source_name=${name%_*}
  driver=${name#*_}
  extension=$driver
  [ "$driver" = jpeg ] && extension=jpg
  file=$work/$source_name.tif
  read -r west south east north pixel epsg < <(file_grid "$file")
  [ -n "${epsg:-}" ] || { echo "INCONCLUSIVE: no square-pixel grid or epsg for $file"; exit 1; }
  printf '[[layer]]\nname = "%s"\nsource = { kind = "cog", path = "%s" }\n' "$source_name" "$file" >"$work/$name.toml"
  "$geoplumb" run "$work/$name.toml" "$source_name" --bbox "$west,$south,$east,$north" --crs "EPSG:$epsg" --resolution "$pixel" \
    -o "$work/$name.$extension" >"$work/$name.log" 2>&1 || { cat "$work/$name.log"; echo "FAIL: geoplumb run $name"; exit 1; }
  gdal_translate -q -of "$driver" "$file" "$work/gdal_$name.$extension" || { echo "FAIL: gdal_translate -of $driver $name"; exit 1; }
done

python3 -I - "$work" "${names[@]}" <<'EOF'
import math
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
work = Path(sys.argv[1])
names = sys.argv[2:]
drivers = {"png": "PNG", "jpeg": "JPEG", "webp": "WEBP"}
extensions = {"png": "png", "jpeg": "jpg", "webp": "webp"}
failures = []
inconclusive = []


def values(dataset):
    return numpy.stack([dataset.GetRasterBand(index).ReadAsArray() for index in range(1, dataset.RasterCount + 1)])


def band_types(dataset):
    return [gdal.GetDataTypeName(dataset.GetRasterBand(index).DataType) for index in range(1, dataset.RasterCount + 1)]


def nodata(dataset):
    return [dataset.GetRasterBand(index).GetNoDataValue() for index in range(1, dataset.RasterCount + 1)]


def epsg(dataset):
    reference = dataset.GetSpatialRef()
    if reference is None:
        return None
    reference.AutoIdentifyEPSG()
    return reference.GetAuthorityCode(None)


def palette(dataset):
    table = dataset.GetRasterBand(1).GetColorTable()
    if table is None:
        return None
    return [table.GetColorEntry(index)[:3] for index in range(table.GetCount())]


def psnr(image, reference):
    error = numpy.mean((image.astype(numpy.float64) - reference.astype(numpy.float64)) ** 2)
    return math.inf if error == 0 else 10 * math.log10(255.0 ** 2 / error)


for name in names:
    failures_before = len(failures)
    source_name, driver = name.rsplit("_", 1)
    source = gdal.Open(str(work / f"{source_name}.tif"))
    reference = values(source)
    if numpy.array_equal(reference[:, :, :-1], reference[:, :, 1:]):
        inconclusive.append(f"{source_name} equals itself shifted one pixel east")
    ours = gdal.Open(str(work / f"{name}.{extensions[driver]}"))
    theirs = gdal.Open(str(work / f"gdal_{name}.{extensions[driver]}"))
    ours_values, their_values = values(ours), values(theirs)
    for dataset, who in [(ours, "geoplumb"), (theirs, "gdal_translate")]:
        if dataset.GetDriver().ShortName != drivers[driver]:
            failures.append(f"{name}: gdal opens {who}'s file as {dataset.GetDriver().ShortName}")
        if dataset.GetGeoTransform() != source.GetGeoTransform():
            failures.append(f"{name}: {who}'s geotransform {dataset.GetGeoTransform()} is not the source's {source.GetGeoTransform()}")
        if epsg(dataset) != epsg(source):
            failures.append(f"{name}: {who}'s crs is EPSG:{epsg(dataset)}, the source's EPSG:{epsg(source)}")
    if band_types(ours) != band_types(source):
        failures.append(f"{name}: bands {band_types(ours)}, the source's {band_types(source)}")
    if nodata(ours) != nodata(theirs):
        failures.append(f"{name}: nodata {nodata(ours)}, gdal_translate's {nodata(theirs)}")
    if ours_values.shape != reference.shape:
        failures.append(f"{name}: shape {ours_values.shape}, the source's {reference.shape}")
        continue

    if driver == "png":
        differing = int((ours_values != reference).sum())
        same_palette = palette(ours) == palette(source)
        if differing:
            failures.append(f"{name}: {differing} cells differ from the source")
        if not same_palette:
            failures.append(f"{name}: the palette is not the source's")
        print(f"RESULT {name}: {band_types(ours)}, {differing} cells differ from the source, palette "
              f"{'the source' if palette(source) else 'none'} {'PASS' if len(failures) == failures_before else 'FAIL'}")
        continue

    ours_psnr, their_psnr = psnr(ours_values, reference), psnr(their_values, reference)
    largest_from_gdal = int(numpy.abs(ours_values.astype(int) - their_values.astype(int)).max())
    mean_from_gdal = float(numpy.abs(ours_values.astype(int) - their_values.astype(int)).mean())
    largest_from_source = int(numpy.abs(ours_values.astype(int) - reference.astype(int)).max())
    if ours_psnr < their_psnr - 1.0:
        failures.append(f"{name}: psnr {ours_psnr:.2f} db is more than 1 db under gdal_translate's {their_psnr:.2f} db")
    print(f"RESULT {name}: psnr against the source {ours_psnr:.2f} db, gdal_translate's {their_psnr:.2f} db, "
          f"largest cell difference from the source {largest_from_source}, from gdal_translate's decode "
          f"{largest_from_gdal} (mean {mean_from_gdal:.3f}) {'PASS' if len(failures) == failures_before else 'FAIL'}")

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
