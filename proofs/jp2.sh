#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb built with --features jp2> GEOPLUMB_PROOF_DATA=<directory> proofs/jp2.sh
# the jp2 source against gdal's JP2OpenJPEG driver, on files gdal_translate -of JP2OpenJPEG writes from copernicus
# glo-30 n46 e007 (float32, written as int16 metres and as uint16 decimetres) and from a 2400 x 2401 worldcover window
# (byte, palette, nodata 0): lossless (-co QUALITY=100 -co REVERSIBLE=YES) and lossy (the default QUALITY=25, 9/7),
# one and three bands, u8, u16 and i16, 1024 px tiles with the default resolution levels, 512 px tiles with
# RESOLUTIONS=5, georeferencing from the GeoJP2 box, from a GMLJP2 box alone, and from the .aux.xml of a .j2k
# codestream.
# thresholds:
# geoplumb info gives gdal's size, band count, sample format, bits, EPSG code, geotransform within 1e-9, nodata per
# band, lossless or lossy as gdal's COMPRESSION_REVERSIBILITY, overview sizes and palette entries;
# geoplumb run on the file's own grid gives gdal's size, band count, sample type, geotransform within 1e-9, crs and
# nodata, and so does run --outsize at each overview's size against gdal's read of that overview;
# lossless files: every cell equal, at full resolution and at every overview.
# lossy files: every cell within 3 counts for 8 bit samples and within 1 count for 16 bit samples. both decoders
# dequantize the same coefficients and differ only in how they round inside the inverse 9/7 wavelet. openjpeg, which
# gdal reads through, lifts in float32. grok 21.3 lifts samples of 10 bits or less in int16 with 13 - 8 = 5 fraction
# bits, so each of the 4 lifting steps of a level rounds by up to 1/64, and with 5 levels and a synthesis gain under
# 2^2.79 the sum stays under 2.2 counts, so a rounded cell is within 3. 16 bit samples lift in float32 on both sides,
# where a step's error is about 2^16 * 2^-24 = 0.004 and the same sum stays under 0.5, so a rounded cell is within 1.
# the count of differing cells is reported, not gated.
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features jp2}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

entries=()
# convert <name> <extension> <source> <gdal_translate arguments>...
convert() {
  local name=$1 file=$1.$2 source=$3
  shift 3
  gdal_translate -q -of JP2OpenJPEG "$@" "$source" "$work/$file" || { echo "FAIL: gdal_translate $* $file"; exit 2; }
  entries+=("$name|$work/$file")
}

lossless="-co QUALITY=100 -co REVERSIBLE=YES"
decimetres="-ot UInt16 -scale 0 6553.5 0 65535"
gdal_translate -q -srcwin 18000 18000 2400 2401 "$worldcover" "$work/worldcover.tif" || { echo "FAIL: gdal_translate worldcover window"; exit 2; }
# three distinct bands of the window, class, 100 - class and 50 - class / 2, with its nodata and no palette, which
# gdal's JP2 writer takes on one band only
python3 -I - "$work/worldcover.tif" "$work/worldcover-bands.tif" <<'PY' || exit 2
import sys
import numpy
from osgeo import gdal
gdal.UseExceptions()
source = gdal.Open(sys.argv[1])
classes = source.GetRasterBand(1).ReadAsArray().astype(numpy.float64)
bands = gdal.GetDriverByName("GTiff").Create(sys.argv[2], source.RasterXSize, source.RasterYSize, 3, gdal.GDT_Byte)
bands.SetGeoTransform(source.GetGeoTransform())
bands.SetProjection(source.GetProjection())
for index, values in enumerate([classes, 100 - classes, 50 - classes / 2], start=1):
    bands.GetRasterBand(index).SetNoDataValue(0)
    bands.GetRasterBand(index).WriteArray(numpy.clip(numpy.round(values), 0, 255).astype(numpy.uint8))
PY

# shellcheck disable=SC2086
convert dem-i16-lossless jp2 "$dem" -ot Int16 $lossless
convert dem-i16-lossy jp2 "$dem" -ot Int16
# shellcheck disable=SC2086
convert dem-u16-lossless jp2 "$dem" $decimetres $lossless
# shellcheck disable=SC2086
convert dem-u16-lossy jp2 "$dem" $decimetres
# shellcheck disable=SC2086
convert dem-i16-tiled jp2 "$dem" -ot Int16 $lossless -co BLOCKXSIZE=512 -co BLOCKYSIZE=512 -co RESOLUTIONS=5
# shellcheck disable=SC2086
convert dem-i16-gml jp2 "$dem" -ot Int16 $lossless -co GeoJP2=NO -co GMLJP2=YES
# shellcheck disable=SC2086
convert dem-i16-codestream j2k "$dem" -ot Int16 $lossless -co CODEC=J2K
# shellcheck disable=SC2086
convert worldcover-u8-lossless jp2 "$work/worldcover.tif" $lossless
# shellcheck disable=SC2086
convert worldcover-u8x3-lossless jp2 "$work/worldcover-bands.tif" $lossless
convert worldcover-u8x3-lossy jp2 "$work/worldcover-bands.tif"

: >"$work/layers.toml"
for entry in "${entries[@]}"; do
  IFS='|' read -r name file <<<"$entry"
  options=""
  case $name in worldcover*) options=', value_kind = "categorical"' ;; esac
  printf '[[layer]]\nname = "%s"\nsource = { kind = "jp2", path = "%s"%s }\n\n' "$name" "$file" "$options" >>"$work/layers.toml"
done

for entry in "${entries[@]}"; do
  IFS='|' read -r name file <<<"$entry"
  "$geoplumb" info "$file" >"$work/$name.info" 2>&1 || { cat "$work/$name.info"; echo "FAIL: geoplumb info on $name"; exit 1; }
  "$geoplumb" run "$work/layers.toml" "$name" --format gtiff -o "$work/$name-geoplumb.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  # gdal's overviews of the copernicus files halve 3600 pixels exactly, so each is one --outsize
  case $name in dem-*)
    sed -n 's/^- \([0-9]*\) x \([0-9]*\)$/\1 \2/p' "$work/$name.info" | while read -r columns rows; do
      "$geoplumb" run "$work/layers.toml" "$name" --format gtiff --outsize "$columns,$rows" \
        -o "$work/$name-geoplumb-$columns.tif" >"$work/$name-$columns.run.log" 2>&1 \
        || { cat "$work/$name-$columns.run.log"; echo "FAIL: geoplumb run --outsize $columns,$rows on $name"; exit 1; }
    done || exit 1
  esac
done

python3 -I - "$work" "${entries[@]}" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
entries = [entry.split("|") for entry in sys.argv[2:]]
# geoplumb info names formats as terrano's SampleFormat::name
gdal_formats = {"Byte": "u8", "Int16": "i16", "UInt16": "u16"}
failures = []
inconclusive = []


def epsg_of(dataset):
    if not dataset.GetProjection():
        return None
    reference = osr.SpatialReference(wkt=dataset.GetProjection())
    reference.AutoIdentifyEPSG()
    return reference.GetAuthorityCode(None)


def close(a, b):
    return all(abs(x - y) <= 1e-9 for x, y in zip(a, b))


def nodata_text(value):
    return "none" if value is None else str(float(value))


def info_of(name):
    lines = (work / f"{name}.info").read_text().splitlines()
    info = dict(line.split(": ", 1) for line in lines if ": " in line)
    info["overviews"] = [line[2:] for line in lines if line.startswith("- ")]
    return info


def compare_cells(ours, theirs, tolerance, label, problems):
    cells = differing = 0
    worst = 0
    for index in range(1, theirs.RasterCount + 1):
        our_band, their_band = ours.GetRasterBand(index), theirs.GetRasterBand(index)
        x = our_band.ReadAsArray().astype(numpy.float64)
        y = their_band.ReadAsArray().astype(numpy.float64)
        if x.shape != y.shape:
            problems.append(f"{label} band {index} is {x.shape} against {y.shape}")
            continue
        difference = numpy.abs(x - y)
        cells += x.size
        differing += int((difference > 0).sum())
        worst = max(worst, float(difference.max()))
    if worst > tolerance:
        problems.append(f"{label}: {differing} of {cells} cells differ, max {worst:g} past {tolerance}")
    return cells, differing, worst


for name, path in entries:
    theirs = gdal.Open(path)
    driver = theirs.GetDriver().ShortName
    if driver != "JP2OpenJPEG":
        inconclusive.append(f"{name} opens with gdal's {driver} driver, not JP2OpenJPEG")
    reversibility = theirs.GetMetadata("IMAGE_STRUCTURE").get("COMPRESSION_REVERSIBILITY", "")
    lossy = reversibility.startswith("LOSSY")
    if lossy != name.endswith("-lossy"):
        inconclusive.append(f"{name} reports COMPRESSION_REVERSIBILITY={reversibility}")
    first = theirs.GetRasterBand(1)
    gdal_format = gdal_formats[gdal.GetDataTypeName(first.DataType)]
    tolerance = 0 if not lossy else (3 if gdal_format == "u8" else 1)

    problems = []
    info = info_of(name)
    their_epsg = epsg_of(theirs)
    bits = first.GetMetadataItem("NBITS", "IMAGE_STRUCTURE") or str(gdal.GetDataTypeSize(first.DataType))
    colour_table = first.GetColorTable()
    expected_info = {
        "size": f"{theirs.RasterXSize} x {theirs.RasterYSize}",
        "bands": str(theirs.RasterCount),
        "sample format": gdal_format,
        "bits": bits,
        "crs": f"EPSG:{their_epsg}",
        "compression": "lossy" if lossy else "lossless",
        "nodata": ", ".join(nodata_text(theirs.GetRasterBand(i).GetNoDataValue())
                            for i in range(1, theirs.RasterCount + 1)),
        "palette": f"{colour_table.GetCount()} entries" if colour_table else "none",
        "overviews": [f"{first.GetOverview(i).XSize} x {first.GetOverview(i).YSize}"
                      for i in range(first.GetOverviewCount())],
    }
    our_nodata = info.get("nodata", "")
    info["nodata"] = ", ".join(nodata_text(None if value == "none" else float(value))
                               for value in our_nodata.split(", ")) if our_nodata else ""
    for key, value in expected_info.items():
        if info.get(key) != value:
            problems.append(f"info {key} {info.get(key)} against {value}")
    if not close([float(value) for value in info.get("geotransform", "").split(", ")], theirs.GetGeoTransform()):
        problems.append(f"info geotransform {info.get('geotransform')} against {theirs.GetGeoTransform()}")

    reads = [(f"{name}-geoplumb.tif", theirs, "full resolution")]
    reads += [(f"{name}-geoplumb-{first.GetOverview(i).XSize}.tif", None, f"overview {i + 1}")
              for i in range(first.GetOverviewCount()) if name.startswith("dem-")]
    measured = []
    for level, (output, their_read, label) in enumerate(reads):
        ours = gdal.Open(str(work / output))
        if their_read is None:
            # gdal's overview of each band, written to a tiff to read like the full resolution
            overview = gdal.Translate(str(work / f"{name}-gdal-{level}.tif"), theirs,
                                      options=f"-q -ovr {level - 1}")
            their_read = overview
        if (ours.RasterXSize, ours.RasterYSize, ours.RasterCount) != (
                their_read.RasterXSize, their_read.RasterYSize, their_read.RasterCount):
            problems.append(f"{label} size {ours.RasterXSize} x {ours.RasterYSize} x {ours.RasterCount} against "
                            f"{their_read.RasterXSize} x {their_read.RasterYSize} x {their_read.RasterCount}")
            continue
        if not close(ours.GetGeoTransform(), their_read.GetGeoTransform()):
            problems.append(f"{label} geotransform {ours.GetGeoTransform()} against {their_read.GetGeoTransform()}")
        if epsg_of(ours) != their_epsg:
            problems.append(f"{label} crs EPSG:{epsg_of(ours)} against EPSG:{their_epsg}")
        for index in range(1, theirs.RasterCount + 1):
            our_band = ours.GetRasterBand(index)
            if our_band.DataType != first.DataType:
                problems.append(f"{label} band {index} is {gdal.GetDataTypeName(our_band.DataType)}")
            if our_band.GetNoDataValue() != theirs.GetRasterBand(index).GetNoDataValue():
                problems.append(f"{label} band {index} nodata {our_band.GetNoDataValue()} against "
                                f"{theirs.GetRasterBand(index).GetNoDataValue()}")
        cells, differing, worst = compare_cells(ours, their_read, tolerance, label, problems)
        measured.append(f"{label} {cells} cells, {differing} differ, max {worst:g}")
    summary = "; ".join(problems) if problems else "; ".join(measured)
    verdict = "FAIL" if problems else "PASS"
    print(f"RESULT {name}: geoplumb info and run on {Path(path).name} against gdal's {driver} read: {summary} {verdict}")
    if problems:
        failures.append(name)

for reason in inconclusive:
    print(f"INCONCLUSIVE: {reason}")
if failures:
    print("PROOF FAIL")
    sys.exit(1)
if inconclusive:
    print("INCONCLUSIVE")
    sys.exit(1)
print("PROOF PASS")
EOF
