#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/jp2-write.sh
# writes lossless jpeg 2000 files with geoplumb run -o .jp2, and the same sources
# with gdal_translate -of JP2OpenJPEG -co QUALITY=100 -co REVERSIBLE=YES: copernicus glo-30 n46 e007 whole as int16 metres
# and uint16 decimetres, a 2400 x 2401 worldcover window with its palette and nodata, three distinct byte bands, windows in
# utm 32n, swiss lv95, lambert-93 and laea europe with cells that are not square, and a window smaller than a tile.
# thresholds, fixed before the first run:
# gdal's JP2OpenJPEG read of every geoplumb file equals gdal's read of its source in every cell of every band, with the same
# size, sample types, nodata and palette, and with crs and geotransform equal from the GeoJP2 box alone, from the GMLJP2 box
# alone within 1e-9 of a cell, and by gdal's default order;
# gdal reports the tile size and the overview sizes of JP2OpenJPEG's file, and "LOSSLESS (possibly)", which it says of a 5-3
# codestream without the comment of an encoder it knows;
# geoplumb's jp2 source reads every file with square cells back with every cell equal;
# geoplumb refuses float32, int32, uint32, int8, bands of two types and rotated cells, and leaves no file
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

source "$(dirname "$0")/write_sources.sh"
write_sources "$work"
translate -ot Int16 -a_nodata 1500 "$dem" "$work/whole_int16.tif"
translate -ot UInt16 -scale 0 6000 0 60000 "$dem" "$work/whole_uint16.tif"
translate -srcwin 18000 18000 2400 2401 "$worldcover" "$work/palette.tif"
translate -srcwin 0 0 90 61 "$work/whole_int16.tif" "$work/small.tif"
warp -t_srs EPSG:3035 -tr 40 25 -r near -ot Int16 -dstnodata -9999 "$work/float32.tif" "$work/not_square.tif"
warp -t_srs EPSG:2154 -tr 30 30 -r near -ot Int16 -dstnodata -9999 "$work/float32.tif" "$work/lambert93_int16.tif"

written=(whole_int16 whole_uint16 palette bands small utm lambert93_int16 not_square swiss)
refused=(float32 int32 uint32 int8 two_types rotated)
for name in "${written[@]}" "${refused[@]}"; do
  file=$(source_file "$work" "$name")
  kind=cog
  [ "${file##*.}" = vrt ] && kind=vrt
  printf '[[layer]]\nname = "%s"\nsource = { kind = "%s", path = "%s" }\n' "$name" "$kind" "$file"
  printf '[[layer]]\nname = "back_%s"\nsource = { kind = "jp2", path = "%s/%s.jp2" }\n' "$name" "$work" "$name"
done >"$work/layers.toml"

failed=0
for name in "${written[@]}"; do
  "$geoplumb" run "$work/layers.toml" "$name" -o "$work/$name.jp2" >"$work/$name.log" 2>&1 \
    || { cat "$work/$name.log"; echo "FAIL: geoplumb run $name"; exit 1; }
  gdal_translate -q -of JP2OpenJPEG -co QUALITY=100 -co REVERSIBLE=YES "$work/$name.tif" "$work/gdal_$name.jp2" \
    || { echo "FAIL: gdal_translate -of JP2OpenJPEG $name"; exit 1; }
  # the jp2 source reads square cells only, gap plan 13.7
  [ "$name" = not_square ] && continue
  "$geoplumb" run "$work/layers.toml" "back_$name" --format gtiff -o "$work/back_$name.tif" >"$work/back.log" 2>&1 \
    || { cat "$work/back.log"; echo "FAIL: geoplumb run back_$name"; failed=1; }
done
for name in "${refused[@]}"; do
  if "$geoplumb" run "$work/layers.toml" "$name" -o "$work/$name.jp2" >"$work/$name.log" 2>&1 || [ -e "$work/$name.jp2" ]; then
    echo "FAIL: geoplumb wrote $name.jp2"; failed=1
  else
    echo "RESULT $name: refused, $(tail -n 1 "$work/$name.log") PASS"
  fi
done

python3 -I - "$work" "${written[@]}" <<'EOF' || failed=1
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []


def palette(dataset):
    table = dataset.GetRasterBand(1).GetColorTable()
    return table and [table.GetColorEntry(index)[:3] for index in range(table.GetCount())]


def nodata(dataset):
    return [dataset.GetRasterBand(index).GetNoDataValue() for index in range(1, dataset.RasterCount + 1)]


def structure(dataset):
    band = dataset.GetRasterBand(1)
    return band.GetBlockSize(), [(band.GetOverview(i).XSize, band.GetOverview(i).YSize) for i in range(band.GetOverviewCount())]


def reversibility(dataset):
    return dataset.GetMetadataItem("COMPRESSION_REVERSIBILITY", "IMAGE_STRUCTURE")


for name in sys.argv[2:]:
    before = len(failures)
    source, ours, theirs = (gdal.Open(str(work / file)) for file in [f"{name}.tif", f"{name}.jp2", f"gdal_{name}.jp2"])
    wanted, read = source.ReadAsArray(), ours.ReadAsArray()
    differing = int((read != wanted).sum()) if read.shape == wanted.shape and read.dtype == wanted.dtype else -1
    if differing:
        failures.append(f"{name}: {differing} cells differ, {read.dtype} {read.shape}, the source {wanted.dtype} {wanted.shape}")
    if nodata(ours) != nodata(source):
        failures.append(f"{name}: nodata {nodata(ours)}, the source's {nodata(source)}")
    if source.RasterCount == 1 and palette(ours) != palette(source):
        failures.append(f"{name}: a palette that is not the source's")
    if structure(ours) != structure(theirs):
        failures.append(f"{name}: {structure(ours)}, JP2OpenJPEG's {structure(theirs)}")
    if reversibility(ours) != "LOSSLESS (possibly)":
        failures.append(f"{name}: gdal reports {reversibility(ours)}")
    pixel = min(abs(source.GetGeoTransform()[1]), abs(source.GetGeoTransform()[5]))
    for sources, limit in [(None, 0), ("GEOJP2", 0), ("GMLJP2", 1e-9 * pixel)]:
        dataset = gdal.OpenEx(str(work / f"{name}.jp2"), open_options=[f"GEOREF_SOURCES={sources}"] if sources else [])
        shift = max(abs(a - b) for a, b in zip(dataset.GetGeoTransform(), source.GetGeoTransform()))
        crs, source_crs = dataset.GetSpatialRef(), source.GetSpatialRef()
        if shift > limit or crs is None or not crs.IsSame(source_crs) or crs.GetAuthorityCode(None) != source_crs.GetAuthorityCode(None):
            failures.append(f"{name}: {sources or 'default'} gives {dataset.GetGeoTransform()} in {crs and crs.GetName()}")
    if name != "not_square":
        back = gdal.Open(str(work / f"back_{name}.tif"))
        if not numpy.array_equal(back.ReadAsArray(), wanted) or nodata(back) != nodata(source):
            failures.append(f"{name}: geoplumb's read differs from the source")
    ratio = (work / f"{name}.jp2").stat().st_size / (work / f"gdal_{name}.jp2").stat().st_size
    print(f"RESULT {name}: {wanted.size} cells equal, {wanted.dtype}, tiles {structure(ours)[0]}, {len(structure(ours)[1])} overviews, "
          f"{ratio:.3f} times JP2OpenJPEG's size {'PASS' if len(failures) == before else 'FAIL'}")
for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF

if [ "$failed" = 0 ]; then echo "PROOF PASS"; else echo "PROOF FAIL: see the FAIL lines above"; exit 1; fi
