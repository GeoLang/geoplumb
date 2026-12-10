#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/raster-formats.sh
# converts copernicus glo-30 n46 e007 (float32) and an esa worldcover window (byte) with gdal_translate:
# aaigrid: a 600 by 600 window of each, and the dem window beside arc/info keyword .prj files, geographic and utm;
# xyz: the same two windows, and the worldcover one with a 100 by 100 block of points removed;
# envi: the dem band-interleaved, three distinct worldcover bands line- and pixel-interleaved;
# hfa: the dem uncompressed and run-length compressed, three distinct worldcover bands both ways;
# srtmhgt: the dem warped to int16 on the 3 and 1 arc-second tile grids, the first also zipped, and a
# 3601 by 3601 worldcover window as a byte tile;
# ehdr: the dem and three distinct worldcover bands as gdal writes them, the dem rewritten big-endian and
# band-sequential with corner keys and no sample type, the worldcover bands rewritten pixel-interleaved.
# thresholds:
# gdal opens each file with the driver its kind gives, run-length compressed hfa reports COMPRESSION=RLE, envi
# reports the interleave its name gives, and the gapped xyz holds fewer points than cells;
# geoplumb info gives gdal's size, band count, sample format, nodata, geotransform within 1e-9, and an EPSG code
# osr's IsSame finds equivalent to gdal's crs up to geographic axis order, or none where gdal reads none;
# geoplumb run on the file's own grid gives gdal's size, band count and sample formats, its geotransform within
# 1e-9, a crs equivalent to gdal's in the same sense where the file has one, and every cell of every band, a nan
# standing for gdal's nodata
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

entries=()
# convert <name> <layer kind> <extension> <gdal_translate arguments>...
# gdal's ENVI driver opens any file whose stem has a .hdr beside it, so each file gets its own stem
convert() {
  local name=$1 kind=$2 file=$1.$3
  shift 3
  gdal_translate -q "$@" "$work/$file" || { echo "FAIL: gdal_translate $* $file"; exit 2; }
  entries+=("$name|$kind|$work/$file")
}

text_window="-srcwin 1500 1500 600 600"
worldcover_window="-srcwin 18000 18000 2400 2401"
# shellcheck disable=SC2086
gdal_translate -q $worldcover_window "$worldcover" "$work/worldcover.tif" || { echo "FAIL: gdal_translate worldcover window"; exit 2; }
worldcover_bands="-b 1 -b 1 -b 1 -scale_2 0 100 100 0 -scale_3 0 100 50 0"

# shellcheck disable=SC2086
convert aaigrid_dem aaigrid asc -of AAIGrid $text_window "$dem"
# shellcheck disable=SC2086
convert aaigrid_worldcover aaigrid asc -of AAIGrid $text_window "$work/worldcover.tif"
# shellcheck disable=SC2086
convert xyz_dem xyz xyz -of XYZ $text_window "$dem"
# shellcheck disable=SC2086
convert xyz_worldcover xyz xyz -of XYZ $text_window "$work/worldcover.tif"
convert envi_dem envi bsq -of ENVI "$dem"
# shellcheck disable=SC2086
convert envi_worldcover_bil envi bil -of ENVI -co INTERLEAVE=BIL $worldcover_bands "$work/worldcover.tif"
# shellcheck disable=SC2086
convert envi_worldcover_bip envi bip -of ENVI -co INTERLEAVE=BIP $worldcover_bands "$work/worldcover.tif"
convert hfa_dem hfa img -of HFA "$dem"
convert hfa_dem_rle hfa img -of HFA -co COMPRESSED=YES "$dem"
# shellcheck disable=SC2086
convert hfa_worldcover hfa img -of HFA $worldcover_bands "$work/worldcover.tif"
# shellcheck disable=SC2086
convert hfa_worldcover_rle hfa img -of HFA -co COMPRESSED=YES $worldcover_bands "$work/worldcover.tif"

# shellcheck disable=SC2086
convert ehdr_dem ehdr bil -of EHdr "$dem"
# shellcheck disable=SC2086
convert ehdr_worldcover ehdr bil -of EHdr $worldcover_bands "$work/worldcover.tif"

# srtmhgt tiles carry their corner in the name, so each tile gets its own directory
python3 -I - "$work" "$dem" "$worldcover" <<'EOF' || exit 2
import sys
import zipfile
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, dem, worldcover = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
for name, side in [("srtmhgt_dem_3", 1201), ("srtmhgt_dem_1", 3601)]:
    half = 0.5 / (side - 1)
    (work / name).mkdir()
    warped = gdal.Warp(str(work / f"{name}.tif"), dem, outputBounds=(7 - half, 46 - half, 8 + half, 47 + half),
                       width=side, height=side, outputType=gdal.GDT_Int16, resampleAlg="bilinear",
                       dstNodata=-32768)
    gdal.Translate(str(work / name / "N46E007.hgt"), warped, format="SRTMHGT")
    warped = None
(work / "srtmhgt_dem_3_zip").mkdir()
with zipfile.ZipFile(work / "srtmhgt_dem_3_zip" / "N46E007.SRTMGL3.hgt.zip", "w", zipfile.ZIP_DEFLATED) as archive:
    archive.write(work / "srtmhgt_dem_3" / "N46E007.hgt", "N46E007.hgt")
(work / "srtmhgt_worldcover").mkdir()
worldcover_ds = gdal.Open(worldcover)
window = worldcover_ds.GetRasterBand(1).ReadAsArray(18000, 18000, 3601, 3601)
window.astype(numpy.uint8).tofile(work / "srtmhgt_worldcover" / "N45E006.raw")

# gdal's EHdr writer lays bands out line-interleaved and little-endian with NBITS and PIXELTYPE
dem_ds = gdal.Open(str(work / "ehdr_dem.bil"))
x, cell, _, y, _, _ = dem_ds.GetGeoTransform()
rows, columns = dem_ds.RasterYSize, dem_ds.RasterXSize
values = dem_ds.GetRasterBand(1).ReadAsArray().astype(">f4")
nodata = dem_ds.GetRasterBand(1).GetNoDataValue()
values.tofile(work / "ehdr_dem_bsq.bil")
header = [f"ncols {columns}", f"nrows {rows}", "layout BSQ", "byteorder M", f"xllcorner {x!r}",
          f"yllcorner {y - rows * cell!r}", f"cellsize {cell!r}"]
if nodata is not None:
    header.append(f"NODATA_value {nodata!r}")
(work / "ehdr_dem_bsq.hdr").write_text("\n".join(header) + "\n")
(work / "ehdr_dem_bsq.prj").write_bytes((work / "ehdr_dem.prj").read_bytes())

bands_ds = gdal.Open(str(work / "ehdr_worldcover.bil"))
x, cell, _, y, _, _ = bands_ds.GetGeoTransform()
stacked = numpy.stack([bands_ds.GetRasterBand(index).ReadAsArray() for index in (1, 2, 3)], axis=-1)
stacked.astype(numpy.uint8).tofile(work / "ehdr_worldcover_bip.bil")
header = [f"NCOLS {bands_ds.RasterXSize}", f"NROWS {bands_ds.RasterYSize}", "NBANDS 3", "NBITS 8", "LAYOUT BIP",
          f"ULXMAP {x + cell / 2!r}", f"ULYMAP {y - cell / 2!r}", f"XDIM {cell!r}", f"YDIM {cell!r}"]
(work / "ehdr_worldcover_bip.hdr").write_text("\n".join(header) + "\n")
(work / "ehdr_worldcover_bip.prj").write_bytes((work / "ehdr_worldcover.prj").read_bytes())
EOF
entries+=("srtmhgt_dem_3|srtmhgt|$work/srtmhgt_dem_3/N46E007.hgt")
entries+=("srtmhgt_dem_1|srtmhgt|$work/srtmhgt_dem_1/N46E007.hgt")
entries+=("srtmhgt_dem_3_zip|srtmhgt|$work/srtmhgt_dem_3_zip/N46E007.SRTMGL3.hgt.zip")
entries+=("srtmhgt_worldcover|srtmhgt|$work/srtmhgt_worldcover/N45E006.raw")
entries+=("ehdr_dem_bsq|ehdr|$work/ehdr_dem_bsq.bil")
entries+=("ehdr_worldcover_bip|ehdr|$work/ehdr_worldcover_bip.bil")

# gdal's XYZ writer lists the 600 by 600 window row by row, so line 600 r + c holds row r, column c
python3 -I - "$work/xyz_worldcover.xyz" "$work/xyz_worldcover_gaps.xyz" <<'EOF' || exit 2
import sys
source, gapped = sys.argv[1:]
with open(source) as lines, open(gapped, "w") as out:
    for index, line in enumerate(lines):
        row, column = divmod(index, 600)
        if not (200 <= row < 300 and 200 <= column < 300):
            out.write(line)
EOF
entries+=("xyz_worldcover_gaps|xyz|$work/xyz_worldcover_gaps.xyz")

# keyword_prj <name> <.prj lines>... copies the aaigrid dem beside an arc/info keyword .prj
keyword_prj() {
  local name=$1
  shift
  cp "$work/aaigrid_dem.asc" "$work/$name.asc" || exit 2
  printf '%s\n' "$@" >"$work/$name.prj"
  entries+=("$name|aaigrid|$work/$name.asc")
}
keyword_prj aaigrid_keyword_geographic "Projection    GEOGRAPHIC" "Datum         WGS84" "Spheroid      WGS84" \
  "Units         DD" "Zunits        NO" "Parameters"
keyword_prj aaigrid_keyword_utm "Projection    UTM" "Zone          32" "Datum         WGS84" "Spheroid      WGS84" \
  "Units         METERS" "Zunits        NO" "Xshift        0.0" "Yshift        0.0" "Parameters"

: >"$work/layers.toml"
for entry in "${entries[@]}"; do
  IFS='|' read -r name kind file <<<"$entry"
  options=""
  # xyz carries no crs, and both inputs are EPSG:4326
  [ "$kind" = xyz ] && options="$options, crs = 4326"
  case $name in *worldcover*) options="$options, value_kind = \"categorical\"" ;; esac
  printf '[[layer]]\nname = "%s"\nsource = { kind = "%s", path = "%s"%s }\n\n' "$name" "$kind" "$file" "$options" >>"$work/layers.toml"
done

for entry in "${entries[@]}"; do
  IFS='|' read -r name kind file <<<"$entry"
  "$geoplumb" info "$file" >"$work/$name.info" 2>&1 || { cat "$work/$name.info"; echo "FAIL: geoplumb info on $name"; exit 1; }
  "$geoplumb" run "$work/layers.toml" "$name" --format gtiff -o "$work/$name-geoplumb.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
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
drivers = {"aaigrid": "AAIGrid", "xyz": "XYZ", "envi": "ENVI", "hfa": "HFA", "srtmhgt": "SRTMHGT", "ehdr": "EHdr"}
interleaves = {"bil": "LINE", "bip": "PIXEL"}
# geoplumb info names formats as terrano's SampleFormat::name
gdal_formats = {"Byte": "u8", "Int8": "i8", "Int16": "i16", "UInt16": "u16", "Int32": "i32", "UInt32": "u32",
                "Float32": "f32", "Float64": "f64"}
failures = []
inconclusive = []


equivalent = ["CRITERION=EQUIVALENT_EXCEPT_AXIS_ORDER_GEOGCRS"]


def crs_of(dataset):
    if not dataset.GetProjection():
        return None
    return osr.SpatialReference(wkt=dataset.GetProjection())


def names_crs(info_crs, reference):
    if not info_crs.startswith("EPSG:"):
        return False
    named = osr.SpatialReference()
    named.ImportFromEPSG(int(info_crs.removeprefix("EPSG:")))
    return named.IsSame(reference, equivalent) == 1


def close(a, b):
    return all(abs(x - y) <= 1e-9 for x, y in zip(a, b))


def band_with_nan(band):
    values = band.ReadAsArray().astype(numpy.float64)
    if band.GetNoDataValue() is not None:
        values[values == band.GetNoDataValue()] = numpy.nan
    return values


for name, kind, path in entries:
    theirs = gdal.Open(path)
    driver = theirs.GetDriver().ShortName
    structure = theirs.GetMetadata("IMAGE_STRUCTURE")
    if driver != drivers[kind]:
        inconclusive.append(f"{name} opens with gdal's {driver} driver, not {drivers[kind]}")
    # gdal's HFA driver reports compression per band
    compression = theirs.GetRasterBand(1).GetMetadata("IMAGE_STRUCTURE").get("COMPRESSION")
    if name.endswith("_rle") and compression != "RLE":
        inconclusive.append(f"{name} reports compression {compression}, not RLE")
    suffix = name.rsplit("_", 1)[-1]
    # gdal's EHdr driver reports no INTERLEAVE
    if kind == "envi" and suffix in interleaves and structure.get("INTERLEAVE") != interleaves[suffix]:
        inconclusive.append(f"{name} reports interleave {structure.get('INTERLEAVE')}, not {interleaves[suffix]}")
    if name.endswith("_gaps") and sum(1 for _ in open(path)) >= theirs.RasterXSize * theirs.RasterYSize:
        inconclusive.append(f"{name} has a point for every cell")

    problems = []
    info = dict(line.split(": ", 1) for line in (work / f"{name}.info").read_text().splitlines())
    first = theirs.GetRasterBand(1)
    their_crs = crs_of(theirs)
    expected_info = {
        "format": drivers[kind],
        "size": f"{theirs.RasterXSize} x {theirs.RasterYSize}",
        "bands": str(theirs.RasterCount),
        "sample format": gdal_formats[gdal.GetDataTypeName(first.DataType)],
    }
    for key, value in expected_info.items():
        if info.get(key) != value:
            problems.append(f"info {key} {info.get(key)} against {value}")
    info_crs = info.get("crs", "")
    if their_crs is None and info_crs != "none":
        problems.append(f"info crs {info_crs} where gdal reads none")
    if their_crs is not None and not names_crs(info_crs, their_crs):
        problems.append(f"info crs {info_crs} is not gdal's {their_crs.GetName()}")
    their_nodata = first.GetNoDataValue()
    if (info.get("nodata") == "none") != (their_nodata is None) or (
            their_nodata is not None and float(info["nodata"]) != their_nodata):
        problems.append(f"info nodata {info.get('nodata')} against {their_nodata}")
    if not close([float(value) for value in info.get("geotransform", "").split(", ")], theirs.GetGeoTransform()):
        problems.append(f"info geotransform {info.get('geotransform')} against {theirs.GetGeoTransform()}")

    ours = gdal.Open(str(work / f"{name}-geoplumb.tif"))
    if (ours.RasterXSize, ours.RasterYSize, ours.RasterCount) != (theirs.RasterXSize, theirs.RasterYSize, theirs.RasterCount):
        problems.append(f"run size {ours.RasterXSize} x {ours.RasterYSize} x {ours.RasterCount} against "
                        f"{theirs.RasterXSize} x {theirs.RasterYSize} x {theirs.RasterCount}")
    if not close(ours.GetGeoTransform(), theirs.GetGeoTransform()):
        problems.append(f"run geotransform {ours.GetGeoTransform()} against {theirs.GetGeoTransform()}")
    our_crs = crs_of(ours)
    if their_crs is not None and (our_crs is None or our_crs.IsSame(their_crs, equivalent) != 1):
        problems.append(f"run crs {our_crs and our_crs.GetName()} is not gdal's {their_crs.GetName()}")
    cells = absent = 0
    if not problems:
        for index in range(1, theirs.RasterCount + 1):
            our_band, their_band = ours.GetRasterBand(index), theirs.GetRasterBand(index)
            if our_band.DataType != their_band.DataType:
                problems.append(f"band {index} is {gdal.GetDataTypeName(our_band.DataType)} against "
                                f"{gdal.GetDataTypeName(their_band.DataType)}")
                continue
            x, y = band_with_nan(our_band), band_with_nan(their_band)
            same = (x == y) | (numpy.isnan(x) & numpy.isnan(y))
            cells += x.size
            absent += int(numpy.isnan(y).sum())
            if (~same).any():
                problems.append(f"band {index}: {int((~same).sum())} of {x.size} cells differ, "
                                f"max {numpy.nanmax(numpy.abs(x - y)[~same])}")
    summary = "; ".join(problems) if problems else f"{cells} cells equal, {absent} of them nodata"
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
