#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/sentinel2.sh
# the sentinel2 source against gdal's SENTINEL2 driver on three real products of tile T32TMT: an L1C and an L2A product of
# baseline 05.13, both with a swath edge and saturated snow and cloud, and an L1C sliver of baseline 03.01, which has no
# offset. gdal gives raw counts, so its counts are turned into reflectance with the offset, quantification value and
# special values that gdal itself reports, count 0 and the saturated count becoming nodata.
# thresholds, all exact:
# geoplumb info gives gdal's crs and special values, and each band gdal's size, geotransform, offset and quantification
# value.
# every band at its own resolution, and at each of gdal's overviews that halves the pixel size exactly, has gdal's size,
# geotransform and crs, and every cell is the float32 of the reflectance, NaN where there is none. the files are lossless.
# SCL is byte with nodata 0. zoomed out 2, 4 and 8 times each cell is the most frequent class of its block, the lowest of
# two as frequent, computed from gdal's full resolution read.
# bands of 10, 20 and 60 m in one layer, on the 10 m grid: the 10 m band as above, SCL as gdalwarp -r near, and the 20 and
# 60 m bands within 1e-6 of gdalwarp -r bilinear wherever the four pixels around the cell have a value. at the swath edge
# geoplumb takes the nearest pixel with a value, and those cells are counted, not gated.
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$sentinel2_l1c/MTD_MSIL1C.xml" "$sentinel2_l1c_before_offsets/MTD_MSIL1C.xml" "$sentinel2_l2a/MTD_MSIL2A.xml"

run() {
  local name=$1 output=$2
  shift 2
  "$geoplumb" run "$work/layers.toml" "$name" --format gtiff -o "$work/$output.tif" "$@" >"$work/run.log" 2>&1 \
    || { cat "$work/run.log"; echo "FAIL: geoplumb run $name $*"; exit 1; }
}

# layer <name> <product> <bands>
layer() {
  printf '[[layer]]\nname = "%s"\nsource = { kind = "sentinel2", path = "%s", bands = [%s] }\n\n' "$1" "$2" "$3" >>"$work/layers.toml"
}

entries=("l1c|$sentinel2_l1c|MTD_MSIL1C.xml" "l1c-03.01|$sentinel2_l1c_before_offsets|MTD_MSIL1C.xml" "l2a|$sentinel2_l2a|MTD_MSIL2A.xml")
: >"$work/layers.toml"
for entry in "${entries[@]}"; do
  IFS='|' read -r name product _ <<<"$entry"
  layer "$name-10m" "$product" '"B04", "B03", "B02", "B08"'
  layer "$name-20m" "$product" '"B05", "B06", "B07", "B8A", "B11", "B12"'
  case $name in
    l2a) layer "$name-60m" "$product" '"B01", "B09"' ;;
    *) layer "$name-60m" "$product" '"B01", "B09", "B10"' ;;
  esac
done
layer l2a-atmosphere "$sentinel2_l2a" '"AOT", "WVP"'
layer l2a-scl "$sentinel2_l2a" '"SCL"'
layer l2a-mixed "$sentinel2_l2a" '"B04", "SCL", "B05", "B01"'

for entry in "${entries[@]}"; do
  IFS='|' read -r name product _ <<<"$entry"
  "$geoplumb" info "$product" >"$work/$name.info" 2>&1 || { cat "$work/$name.info"; echo "FAIL: geoplumb info on $name"; exit 1; }
  for metres in 10 20 60; do
    run "$name-${metres}m" "$name-${metres}m-1"
  done
  run "$name-10m" "$name-10m-2" --outsize 5490,5490
  run "$name-10m" "$name-10m-4" --outsize 2745,2745
  run "$name-20m" "$name-20m-2" --outsize 2745,2745
  run "$name-60m" "$name-60m-2" --outsize 915,915
done
run l2a-atmosphere l2a-atmosphere-1
run l2a-atmosphere l2a-atmosphere-2 --outsize 5490,5490
run l2a-scl l2a-scl-1
# the top left 5480 pixels, a whole number of blocks of 8
for factor in 2 4 8; do
  run l2a-scl "l2a-scl-$factor" --srcwin 0,0,5480,5480 --outsize "$((5480 / factor)),$((5480 / factor))"
done
run l2a-mixed l2a-mixed-1

python3 -I - "$work" "${entries[@]}" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
products = {}
for entry in sys.argv[2:]:
    name, directory, metadata = entry.split("|")
    level = "L2A" if "L2A" in metadata else "L1C"
    products[name] = (level, f"{directory}/{metadata}")
failures = 0
saturated_seen = 0


def result(label, problems, measured):
    global failures
    failures += bool(problems)
    print(f"RESULT {label}: {'; '.join(problems) if problems else measured} {'FAIL' if problems else 'PASS'}")


def epsg_of(dataset):
    reference = osr.SpatialReference(wkt=dataset.GetProjection())
    reference.AutoIdentifyEPSG()
    return reference.GetAuthorityCode(None)


def subdataset(name, metres):
    level, path = products[name]
    return gdal.OpenEx(f"SENTINEL2_{level}:{path}:{metres}m:EPSG_32632", gdal.OF_RASTER)


def band_name(band):
    # gdal names bands B1 to B12 and B8A, and describes the others as AOT or SCL, then text
    spectral = band.GetMetadataItem("BANDNAME")
    if spectral is None:
        return band.GetDescription()[:3]
    return f"B0{spectral[1:]}" if len(spectral) == 2 else spectral


def scaling(dataset, band):
    name = band_name(band)
    if name in ("AOT", "WVP"):
        return 0.0, float(dataset.GetMetadataItem(f"{name}_QUANTIFICATION_VALUE"))
    offset = band.GetMetadataItem("RADIO_ADD_OFFSET") or band.GetMetadataItem("BOA_ADD_OFFSET") or 0
    quantification = dataset.GetMetadataItem("QUANTIFICATION_VALUE") or dataset.GetMetadataItem("BOA_QUANTIFICATION_VALUE")
    return float(offset), float(quantification)


def reflectance(dataset, band, counts):
    global saturated_seen
    offset, quantification = scaling(dataset, band)
    saturated = counts == int(dataset.GetMetadataItem("SPECIAL_VALUE_SATURATED"))
    saturated_seen += int(saturated.sum())
    values = (counts.astype(numpy.float64) + offset) / quantification
    values[saturated | (counts == int(dataset.GetMetadataItem("SPECIAL_VALUE_NODATA")))] = numpy.nan
    return values


def bands_by_name(dataset):
    return {band_name(dataset.GetRasterBand(i)): dataset.GetRasterBand(i) for i in range(1, dataset.RasterCount + 1)}


def georeferencing_problems(ours, theirs, factor):
    problems = []
    x, dx, _, y, _, dy = theirs.GetGeoTransform()
    expected = (x, dx * factor, 0, y, 0, dy * factor)
    if ours.GetGeoTransform() != expected:
        problems.append(f"geotransform {ours.GetGeoTransform()} against {expected}")
    if epsg_of(ours) != epsg_of(theirs):
        problems.append(f"EPSG:{epsg_of(ours)} against EPSG:{epsg_of(theirs)}")
    return problems


def differing(ours, expected):
    return int(((ours != expected) & ~(numpy.isnan(ours) & numpy.isnan(expected))).sum())


def compare(label, layer, name, metres, names, factor):
    ours, theirs = gdal.Open(str(work / f"{layer}-{factor}.tif")), subdataset(name, metres)
    problems = georeferencing_problems(ours, theirs, factor)
    if ours.RasterCount != len(names):
        problems.append(f"{ours.RasterCount} bands against {len(names)}")
    cells = valid = 0
    for index, wanted in enumerate(names, start=1):
        band = bands_by_name(theirs)[wanted]
        sized = band if factor == 1 else next(
            band.GetOverview(i) for i in range(band.GetOverviewCount())
            if band.GetOverview(i).XSize * factor == band.XSize)
        expected = reflectance(theirs, band, sized.ReadAsArray()).astype(numpy.float32)
        read = ours.GetRasterBand(index)
        values = read.ReadAsArray()
        if read.DataType != gdal.GDT_Float32 or read.GetNoDataValue() is not None:
            problems.append(f"{wanted} is {gdal.GetDataTypeName(read.DataType)} with nodata {read.GetNoDataValue()}")
        if values.shape != expected.shape:
            problems.append(f"{wanted} is {values.shape} against {expected.shape}")
            continue
        wrong = differing(values, expected)
        if wrong:
            problems.append(f"{wanted}: {wrong} of {values.size} cells differ")
        cells += values.size
        valid += int(numpy.isfinite(expected).sum())
    if valid == 0:
        problems.append("gdal's read has no value")
    result(label, problems, f"{cells} cells in {len(names)} bands equal, {valid} with a value")


ten, twenty = ["B04", "B03", "B02", "B08"], ["B05", "B06", "B07", "B8A", "B11", "B12"]
for name, (level, path) in products.items():
    lines = (work / f"{name}.info").read_text().splitlines()
    fields = dict(line.split(": ", 1) for line in lines if ": " in line and not line.startswith("- "))
    described = {line[2:5]: line[7:] for line in lines if line.startswith("- ")}
    problems = []
    expected_names = set()
    for metres in (10, 20, 60):
        dataset = subdataset(name, metres)
        for wanted, band in bands_by_name(dataset).items():
            # gdal lists AOT, WVP and SCL again at the coarser resolutions, and cloud and snow masks geoplumb does not read
            if wanted in ("CLD", "SNW") or wanted in expected_names:
                continue
            expected_names.add(wanted)
            geotransform = ", ".join(f"{value:g}" if abs(value) < 1e5 else f"{value:.0f}" for value in dataset.GetGeoTransform())
            values = "class codes"
            if wanted != "SCL":
                offset, quantification = scaling(dataset, band)
                values = f"offset {offset:g}, quantification value {quantification:g}"
            expected = f"{band.XSize} x {band.YSize}, geotransform: {geotransform}, {values}"
            if described.get(wanted) != expected:
                problems.append(f"{wanted}: {described.get(wanted)} against {expected}")
    if set(described) != expected_names:
        problems.append(f"bands {sorted(described)} against {sorted(expected_names)}")
    dataset = gdal.Open(path)
    for key, item in [("nodata count", "SPECIAL_VALUE_NODATA"), ("saturated count", "SPECIAL_VALUE_SATURATED"),
                      ("processing baseline", "PROCESSING_BASELINE"), ("satellite", "DATATAKE_1_SPACECRAFT_NAME"),
                      ("sensing start", "PRODUCT_START_TIME")]:
        if fields.get(key) != dataset.GetMetadataItem(item):
            problems.append(f"{key} {fields.get(key)} against {dataset.GetMetadataItem(item)}")
    if fields.get("crs") != "EPSG:32632" or fields.get("level") != level:
        problems.append(f"crs {fields.get('crs')}, level {fields.get('level')}")
    result(f"{name} info", problems, f"{len(described)} bands as gdalinfo has them")

    sixty = ["B01", "B09"] if level == "L2A" else ["B01", "B09", "B10"]
    for metres, names, factors in ((10, ten, (1, 2, 4)), (20, twenty, (1, 2)), (60, sixty, (1, 2))):
        for factor in factors:
            compare(f"{name} {metres} m bands at {metres * factor} m", f"{name}-{metres}m", name, metres, names, factor)
for factor in (1, 2):
    compare(f"l2a AOT and WVP at {10 * factor} m", "l2a-atmosphere", "l2a", 10, ["AOT", "WVP"], factor)

twenty_metres = subdataset("l2a", 20)
classes = bands_by_name(twenty_metres)["SCL"].ReadAsArray()
for factor in (1, 2, 4, 8):
    ours = gdal.Open(str(work / f"l2a-scl-{factor}.tif"))
    band = ours.GetRasterBand(1)
    problems = georeferencing_problems(ours, twenty_metres, factor)
    if (band.DataType, band.GetNoDataValue()) != (gdal.GDT_Byte, 0):
        problems.append(f"{gdal.GetDataTypeName(band.DataType)} with nodata {band.GetNoDataValue()}")
    if factor == 1:
        expected = classes
    else:
        side = 5480 // factor
        blocks = classes[:5480, :5480].reshape(side, factor, side, factor)
        counts = numpy.stack([(blocks == code).sum(axis=(1, 3)) for code in range(1, 12)])
        expected = numpy.where(counts.max(axis=0) > 0, counts.argmax(axis=0) + 1, 0)
    values = band.ReadAsArray()
    wrong = -1 if values.shape != expected.shape else int((values != expected).sum())
    if wrong:
        problems.append(f"{wrong} cells differ")
    result(f"l2a SCL at {20 * factor} m", problems,
           f"{values.size} cells equal, classes {sorted(int(v) for v in numpy.unique(values))}")

mixed = gdal.Open(str(work / "l2a-mixed-1.tif"))
ten_metres = subdataset("l2a", 10)
problems = georeferencing_problems(mixed, ten_metres, 1)
red = reflectance(ten_metres, bands_by_name(ten_metres)["B04"], bands_by_name(ten_metres)["B04"].ReadAsArray())
wrong = differing(mixed.GetRasterBand(1).ReadAsArray(), red.astype(numpy.float32))
if wrong:
    problems.append(f"B04: {wrong} cells differ")
bounds = [399960, 5190240, 509760, 5300040]


def on_ten_metres(array, dataset, nodata, resampling, output_type):
    source = gdal.GetDriverByName("MEM").Create("", array.shape[1], array.shape[0], 1, gdal.GDT_Float64)
    source.SetGeoTransform(dataset.GetGeoTransform())
    source.SetProjection(dataset.GetProjection())
    source.GetRasterBand(1).SetNoDataValue(nodata)
    source.GetRasterBand(1).WriteArray(array)
    warped = gdal.Warp("", source, format="MEM", outputBounds=bounds, xRes=10, yRes=10, resampleAlg=resampling,
                       outputType=output_type)
    return warped.ReadAsArray()


nearest = on_ten_metres(classes.astype(numpy.float64), twenty_metres, 0, "near", gdal.GDT_Float64)
# geoplumb writes bands of different sample types as float64 with NaN for nodata
nearest[nearest == 0] = numpy.nan
wrong = differing(mixed.GetRasterBand(2).ReadAsArray(), nearest)
if wrong:
    problems.append(f"SCL: {wrong} cells differ")
measured = [f"B04 and SCL equal in {nearest.size} cells"]
for index, wanted, metres in ((3, "B05", 20), (4, "B01", 60)):
    dataset = subdataset("l2a", metres)
    band = bands_by_name(dataset)[wanted]
    coarse = reflectance(dataset, band, band.ReadAsArray())
    expected = on_ten_metres(coarse, dataset, numpy.nan, "bilinear", gdal.GDT_Float64)
    present = numpy.pad(numpy.isfinite(coarse), 1)
    neighbours = numpy.ones(coarse.shape, dtype=bool)
    for down in (0, 1, 2):
        for right in (0, 1, 2):
            neighbours &= present[down:down + coarse.shape[0], right:right + coarse.shape[1]]
    ratio = metres // 10
    inner = numpy.repeat(numpy.repeat(neighbours, ratio, axis=0), ratio, axis=1)
    values = mixed.GetRasterBand(index).ReadAsArray().astype(numpy.float64)
    difference = numpy.abs(values - expected)[inner]
    worst = float(difference.max())
    if not worst <= 1e-6:
        problems.append(f"{wanted}: max difference {worst}")
    edge = int((numpy.isfinite(values) & ~inner).sum())
    measured.append(f"{wanted} within {worst:.1e} in {int(inner.sum())} cells, {edge} cells beside a missing pixel not compared")
result("l2a B04, SCL, B05 and B01 in one layer at 10 m", problems, "; ".join(measured))

if saturated_seen == 0:
    print("INCONCLUSIVE: no product has a saturated count")
    sys.exit(1)
print(f"{saturated_seen} saturated counts read as nodata")
print("PROOF FAIL" if failures else "PROOF PASS")
sys.exit(1 if failures else 0)
EOF
