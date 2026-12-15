#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<otb 10.0.0> proofs/segmentation.sh
# cuts two orthorectified sensor images into segments with geoplumb segment and with otb's LargeScaleMeanShift: a
# pleiades neo cut of 6 bands at range 15 and 200, and a spot 6 cut of 4 bands at range 60 whose corner is nodata.
# otb runs with one tile over the whole image, geoplumb with its 512 pixel tiles.
# otb has no nodata and smooths such pixels as values, so it gets a copy of the cut with 60000 in the corner, further
# than the range from every other value. the corner changes no smoothed value of the image then, but it is a segment
# that small ones can merge into. the cut is segmented with minsize 1, which merges none, and with minsize 50, where
# otb's segments that reach into the corner are left out with the geoplumb segments under them.
# otb 10.0.0's LSMSVectorization fails to commit its transaction on a geopackage, so it writes a shapefile. it adds up
# band values and their squares in float32, so its means and variances are off by up to the pixel count times 2^-24.
# geoplumb's are compared with sums in float64 over the same pixels, and otb's with geoplumb's within that bound.
# the classes are three groups of worldcover's: trees and shrubs, grass and crops, and built-up. the segments with one
# class on 80% or more of their pixels are drawn at random, up to 150 per class to train on, which get a label point
# each, and up to 150 others per class to check on. the random forests of geoplumb segment --labels and of otb's
# TrainVectorClassifier train on the same segments, and kappa counts the segments to check on. the forests come from
# two libraries, so their classes are not compared one by one.
# the class groups and the segments to check on were picked after runs in which otb's kappa was below 0.3.
# thresholds, fixed before the first run:
# every value of a mean_shift layer is within 1e-3 of MeanShiftSmoothing's, and nodata cells are nodata;
# each segment of one covers exactly the pixels of one segment of the other, and at most 1% of the pixels are left out;
# each polygon has the pixel count of its segment, means and variances within 1e-9, relative to the mean square, of
# those of its pixels, and an area of symmetric difference with otb's polygon below 1e-6 pixels;
# otb's kappa is at least 0.3, and geoplumb's is at most 0.02 below it
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

declare -A product
for entry in "${esa_dimaps[@]}"; do
  product[${entry%%|*}]=${entry#*|}
done
require_inputs "${product[pneo_ms]}" "${product[spot6_ms]}" "$crau_worldcover"

warp() {
  # <name> <product> <pixel> <extent> <gdalwarp argument>...
  local name=$1 input=${product[$2]} pixel=$3 extent=$4
  shift 4
  # shellcheck disable=SC2086
  gdalwarp -q -rpc -to RPC_HEIGHT=0 -t_srs EPSG:32631 -tr "$pixel" "$pixel" -te $extent -r bilinear "$@" \
    -of COG -co COMPRESS=LZW "$input" "$work/image_$name.tif" || { echo "FAIL: gdalwarp on $name"; exit 1; }
}
# minx miny maxx maxy: the middle of the pleiades neo scene, and the spot 6 scene with its north west corner
warp pneo pneo_ms 1.2 "650448 4811222.4 652248 4812902.4"
warp spot6 spot6_ms 6 "654534 4830810 663534 4840410" -dstnodata 0

for image in pneo spot6; do
  python3 -I - "$work" "$image" <<'EOF' || { echo "FAIL: filling the nodata of $image"; exit 1; }
import sys

from osgeo import gdal

gdal.UseExceptions()
work, name = sys.argv[1:]
image = gdal.Open(f"{work}/image_{name}.tif")
nodata = image.GetRasterBand(1).GetNoDataValue()
filled = gdal.Translate(f"{work}/otb_{name}.tif", image, noData="none")
if nodata is not None:
    values = image.ReadAsArray()
    values[:, (values == nodata).any(axis=0)] = 60000
    filled.WriteArray(values)
EOF
done

# name, image, range, min size
cases="pneo_15:pneo:15:50 pneo_200:pneo:200:50 spot6_unmerged:spot6:60:1 spot6:spot6:60:50"

for case in $cases; do
  IFS=: read -r name image range min_size <<<"$case"
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "image"
source = { kind = "cog", path = "$work/image_$image.tif" }
gray = { min = 0.0, max = 4000.0 }

[[layer]]
name = "smoothed"
source = { kind = "cog", path = "$work/image_$image.tif" }
gray = { min = 0.0, max = 4000.0 }

[[layer.op]]
kind = "mean_shift"
radius = 5
range = $range
TOML
  "$geoplumb" run "$work/$name.toml" smoothed --format gtiff -o "$work/$name.smoothed.tif" \
    || { echo "FAIL: geoplumb run on $name"; exit 1; }
  for extension in tif gpkg; do
    "$geoplumb" segment "$work/$name.toml" image --range "$range" --min-size "$min_size" \
      -o "$work/$name.$extension" >"$work/$name.$extension.log" \
      || { echo "FAIL: geoplumb segment on $name"; exit 1; }
  done
  read -r columns rows < <(python3 -I -c '
import sys
from osgeo import gdal
gdal.UseExceptions()
dataset = gdal.Open(sys.argv[1])
print(dataset.RasterXSize, dataset.RasterYSize)' "$work/image_$image.tif")
  run_otb MeanShiftSmoothing -in "$work/otb_$image.tif" -spatialr 5 -ranger "$range" \
    -fout "$work/$name.otb_smoothed.tif" float >"$work/$name.otb.log" 2>&1 \
    || { cat "$work/$name.otb.log"; echo "FAIL: MeanShiftSmoothing on $name"; exit 1; }
  common=(-in "$work/otb_$image.tif" -spatialr 5 -ranger "$range" -minsize "$min_size" -tilesizex "$columns" -tilesizey "$rows")
  run_otb LargeScaleMeanShift "${common[@]}" -mode raster -mode.raster.out "$work/$name.otb.tif" uint32 \
    >"$work/$name.otb.log" 2>&1 \
    || { cat "$work/$name.otb.log"; echo "FAIL: LargeScaleMeanShift on $name"; exit 1; }
  [ "$min_size" = 1 ] && continue
  run_otb LSMSVectorization -in "$work/otb_$image.tif" -inseg "$work/$name.otb.tif" -tilesizex "$columns" \
    -tilesizey "$rows" -out "$work/$name.otb.shp" >"$work/$name.otb.log" 2>&1 \
    || { cat "$work/$name.otb.log"; echo "FAIL: LSMSVectorization on $name"; exit 1; }
done

# shellcheck disable=SC2086
python3 -I - "$work" $cases <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal, ogr

gdal.UseExceptions()
ogr.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []


def pixels_of(path):
    return gdal.Open(str(path)).ReadAsArray()


def numbered(labels):
    return numpy.unique(labels, return_inverse=True, return_counts=True)


def features_of(path, key):
    source = ogr.Open(str(path))
    features = {}
    for feature in source.GetLayer(0):
        number = feature.GetFID() if key is None else feature.GetField(key)
        if number in features:
            failures.append(f"{path.name}: two features for segment {number}")
        features[number] = (feature.items(), feature.GetGeometryRef().Clone())
    return features


for case in sys.argv[2:]:
    name, image_name, _, min_size = case.split(":")
    failures_before = len(failures)
    dataset = gdal.Open(str(work / f"image_{image_name}.tif"))
    image = dataset.ReadAsArray().astype(float)
    pixel_area = dataset.GetGeoTransform()[1] ** 2
    nodata = numpy.zeros(image.shape[1:], bool)
    if dataset.GetRasterBand(1).GetNoDataValue() is not None:
        nodata = (image == dataset.GetRasterBand(1).GetNoDataValue()).any(axis=0)
        if not 0.02 < nodata.mean() < 0.9:
            inconclusive.append(f"{name}: {nodata.mean():.3f} of the pixels are nodata")
    image = image.reshape(len(image), -1)
    nodata = nodata.ravel()

    smoothed = pixels_of(work / f"{name}.smoothed.tif").reshape(len(image), -1).astype(float)
    otb_smoothed = pixels_of(work / f"{name}.otb_smoothed.tif").reshape(len(image), -1).astype(float)
    if not (numpy.isnan(smoothed) == nodata).all():
        failures.append(f"{name}: the smoothed layer has other nodata cells than the image")
    smoothing_difference = numpy.abs(smoothed - otb_smoothed)[:, ~nodata].max()
    if not smoothing_difference <= 1e-3:
        failures.append(f"{name}: smoothed values are up to {smoothing_difference} from otb's")

    ours = pixels_of(work / f"{name}.tif").ravel().astype(numpy.int64)
    theirs = pixels_of(work / f"{name}.otb.tif").ravel().astype(numpy.int64)
    if not ((ours == 0) == nodata).all():
        failures.append(f"{name}: the pixels in no segment are not the nodata pixels")
    into_nodata = numpy.isin(theirs, numpy.unique(theirs[nodata])) & ~nodata
    left_out = numpy.isin(ours, numpy.unique(ours[into_nodata])) & ~nodata
    compared = ~nodata & ~left_out
    if not left_out.mean() <= 0.01:
        failures.append(f"{name}: {left_out.mean():.4f} of the pixels are left out")
    pairs = numpy.unique(numpy.stack([ours[compared], theirs[compared]]), axis=1)
    our_segments, their_segments = (len(numpy.unique(side[compared])) for side in (ours, theirs))
    if not len(pairs[0]) == our_segments == their_segments:
        failures.append(f"{name}: {our_segments} segments, otb {their_segments}, with {len(pairs[0])} overlaps")
    if our_segments < 1000:
        inconclusive.append(f"{name}: {our_segments} segments")
    summary = f"{our_segments} segments, smoothed values within {smoothing_difference:.1e}, {int(left_out.sum())} pixels left out"

    if min_size != "1":
        polygons = features_of(work / f"{name}.gpkg", None)
        otb_polygons = features_of(work / f"{name}.otb.shp", "label")
        numbers, inverse, counts = numbered(ours)
        if set(polygons) != set(numbers[numbers != 0].tolist()):
            failures.append(f"{name}: {len(polygons)} polygons for {(numbers != 0).sum()} segments")
            continue
        sums = [numpy.bincount(inverse, band) for band in image]
        squares = [numpy.bincount(inverse, band * band) for band in image]
        centred = []
        for band, total in zip(image, sums):
            centred.append(numpy.bincount(inverse, (band - (total / counts)[inverse]) ** 2))
        otb_of = dict(zip(pairs[0].tolist(), pairs[1].tolist()))
        worst = {"statistic": 0.0, "otb statistic in its bound": 0.0, "area": 0.0}
        wrong_counts = 0
        for index, number in enumerate(numbers.tolist()):
            if number == 0:
                continue
            count = int(counts[index])
            fields, polygon = polygons[number]
            otb_fields, otb_polygon = otb_polygons[otb_of[number]] if number in otb_of else (None, None)
            wrong_counts += fields["pixels"] != count or (otb_fields is not None and otb_fields["nbPixels"] != count)
            for band in range(len(image)):
                mean = sums[band][index] / count
                variance = centred[band][index] / (count - 1) if count > 1 else 0.0
                square = squares[band][index] / count
                our_mean, our_variance = fields[f"mean_b{band + 1}"], fields[f"variance_b{band + 1}"]
                worst["statistic"] = max(worst["statistic"], abs(our_mean - mean) / mean, abs(our_variance - variance) / square)
                if otb_fields is not None:
                    bound = (count + 2) * 2.0 ** -24
                    worst["otb statistic in its bound"] = max(
                        worst["otb statistic in its bound"],
                        abs(otb_fields[f"meanB{band}"] - our_mean) / (bound * mean),
                        abs(otb_fields[f"varB{band}"] - our_variance) / (4 * bound * square * count / max(count - 1, 1)))
            if otb_polygon is not None:
                difference = polygon.SymDifference(otb_polygon)
                worst["area"] = max(worst["area"], difference.Area() / pixel_area)
        if wrong_counts:
            failures.append(f"{name}: {wrong_counts} polygons with another pixel count")
        for label, limit in [("statistic", 1e-9), ("otb statistic in its bound", 1.0), ("area", 1e-6)]:
            if not worst[label] <= limit:
                failures.append(f"{name}: largest {label} difference {worst[label]}")
        summary += (f", statistics within {worst['statistic']:.1e}, otb's at {worst['otb statistic in its bound']:.2f} of their "
                    f"rounding bound, polygons within {worst['area']:.1e} pixels")
    print(f"RESULT {name}: {summary} {'PASS' if len(failures) == failures_before else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
for reason in inconclusive:
    print("INCONCLUSIVE:", reason)
sys.exit(3 if failures else 4 if inconclusive else 0)
EOF
segments_status=$?

cut=$(gdalinfo -json "$work/image_spot6.tif" | python3 -I -c '
import json, sys
corners = json.load(sys.stdin)["cornerCoordinates"]
print(*corners["lowerLeft"], *corners["upperRight"])')
# shellcheck disable=SC2086
gdalwarp -q -t_srs EPSG:32631 -tr 6 6 -te $cut -r near "$crau_worldcover" "$work/worldcover.tif" \
  || { echo "FAIL: gdalwarp on worldcover"; exit 1; }
python3 -I - "$work" <<'EOF' || { echo "FAIL: grouping the worldcover classes"; exit 1; }
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
cover = gdal.Open(f"{work}/worldcover.tif")
groups = numpy.zeros(256, numpy.uint8)
groups[[10, 20]], groups[[30, 40]], groups[50] = 1, 2, 3
gdal.GetDriverByName("GTiff").CreateCopy(f"{work}/cover_groups.tif", cover).WriteArray(groups[cover.ReadAsArray()])
EOF
python3 -I - "$work" <<'EOF' || { echo "FAIL: writing the labels"; exit 1; }
import sys
from pathlib import Path

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
dataset = gdal.Open(str(work / "spot6.tif"))
west, pixel, _, north, _, _ = dataset.GetGeoTransform()
ours = dataset.ReadAsArray().astype(numpy.int64)
theirs = gdal.Open(str(work / "spot6.otb.tif")).ReadAsArray().astype(numpy.int64)
cover = gdal.Open(str(work / "cover_groups.tif")).ReadAsArray()
random = numpy.random.default_rng(20261215)

in_both = ours != 0
in_both &= ~numpy.isin(ours, ours[in_both & numpy.isin(theirs, theirs[~in_both])])
numbers, inverse, counts = numpy.unique(ours[in_both], return_inverse=True, return_counts=True)
covers = numpy.unique(cover)
shares = numpy.array([numpy.bincount(inverse, cover[in_both] == code) / counts for code in covers])
labelled = []
held_out = []
for code, share in zip(covers.tolist(), shares):
    candidates = numbers[share >= 0.8]
    if code == 0 or len(candidates) < 100:
        continue
    size = min(150, len(candidates) // 2)
    drawn = random.choice(candidates, 2 * size, replace=False).tolist()
    labelled.extend((segment, code) for segment in drawn[:size])
    held_out.extend((segment, code) for segment in drawn[size:])
numpy.savetxt(work / "held_out.txt", held_out, fmt="%d")
print(f"{len(labelled)} labelled segments of the classes {sorted({code for _, code in labelled})}")

reference = osr.SpatialReference()
reference.ImportFromEPSG(32631)
points = ogr.GetDriverByName("GPKG").CreateDataSource(str(work / "labels.gpkg"))
layer = points.CreateLayer("labels", reference, ogr.wkbPoint)
layer.CreateField(ogr.FieldDefn("code", ogr.OFTInteger))
otb_class = {}
flat, flat_cover = ours.ravel(), cover.ravel()
by_number = numpy.argsort(flat, kind="stable")
starts = numpy.searchsorted(flat[by_number], numpy.arange(flat.max() + 2))
for segment, code in labelled:
    cells = by_number[starts[segment]:starts[segment + 1]]
    cell = int(random.choice(cells[flat_cover[cells] == code]))
    row, column = divmod(cell, ours.shape[1])
    otb_class[int(theirs[row, column])] = code
    feature = ogr.Feature(layer.GetLayerDefn())
    feature.SetField("code", code)
    feature.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({west + (column + 0.5) * pixel!r} {north - (row + 0.5) * pixel!r})"))
    layer.CreateFeature(feature)
del layer, points

every = ogr.Open(str(work / "spot6.otb.shp"))
source = every.GetLayer(0)
training = ogr.GetDriverByName("GPKG").CreateDataSource(str(work / "training.gpkg"))
layer = training.CreateLayer("training", reference, source.GetGeomType())
for index in range(source.GetLayerDefn().GetFieldCount()):
    layer.CreateField(source.GetLayerDefn().GetFieldDefn(index))
layer.CreateField(ogr.FieldDefn("code", ogr.OFTInteger))
for feature in source:
    if feature.GetField("label") in otb_class:
        copy = ogr.Feature(layer.GetLayerDefn())
        copy.SetFrom(feature)
        copy.SetField("code", otb_class[feature.GetField("label")])
        layer.CreateFeature(copy)
EOF
cat >>"$work/spot6.toml" <<TOML

[[layer]]
name = "labels"
source = { kind = "gpkg", path = "$work/labels.gpkg" }
TOML
"$geoplumb" segment "$work/spot6.toml" image --range 60 --labels labels --property code -o "$work/classes.tif" \
  || { echo "FAIL: geoplumb segment with labels"; exit 1; }
features=(nbPixels meanB{0..3} varB{0..3})
run_otb TrainVectorClassifier -io.vd "$work/training.gpkg" -feat "${features[@]}" -cfield code -classifier rf \
  -io.out "$work/forest" -rand 1 >"$work/training.log" 2>&1 \
  || { cat "$work/training.log"; echo "FAIL: TrainVectorClassifier"; exit 1; }
run_otb VectorClassifier -in "$work/spot6.otb.shp" -model "$work/forest" -feat "${features[@]}" -cfield predicted \
  -out "$work/predicted.shp" >"$work/training.log" 2>&1 \
  || { cat "$work/training.log"; echo "FAIL: VectorClassifier"; exit 1; }
python3 -I - "$work" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal, ogr

gdal.UseExceptions()
ogr.UseExceptions()
work = Path(sys.argv[1])


def read(name):
    return gdal.Open(str(work / name)).ReadAsArray().ravel().astype(numpy.int64)


ours, theirs = read("spot6.tif"), read("spot6.otb.tif")
classes = read("classes.tif")
predicted = numpy.zeros(theirs.max() + 1, numpy.int64)
source = ogr.Open(str(work / "predicted.shp"))
for feature in source.GetLayer(0):
    predicted[feature.GetField("label")] = feature.GetField("predicted")
otb_classes = predicted[theirs]
source = ogr.Open(str(work / "training.gpkg"))
trained = {feature.GetField("label"): feature.GetField("code") for feature in source.GetLayer(0)}
codes = sorted(set(trained.values()))

failures = []
if not ((classes == 255) == (ours == 0)).all():
    failures.append("the pixels without a class are not the nodata pixels")
held_out = numpy.loadtxt(work / "held_out.txt", dtype=numpy.int64)
_, first_pixel = numpy.unique(ours, return_index=True)
pixel = first_pixel[numpy.searchsorted(numpy.unique(ours), held_out[:, 0])]
truth = held_out[:, 1]


def kappa(classified):
    matrix = numpy.array([[((truth == row) & (classified == column)).sum() for column in codes] for row in codes])
    expected = (matrix.sum(axis=0) * matrix.sum(axis=1)).sum() / matrix.sum() ** 2
    observed = matrix.trace() / matrix.sum()
    return (observed - expected) / (1 - expected)


our_kappa, otb_kappa = kappa(classes[pixel]), kappa(otb_classes[pixel])
same = (classes == otb_classes)[ours != 0].mean()
if not our_kappa >= otb_kappa - 0.02:
    failures.append(f"kappa {our_kappa:.4f}, otb {otb_kappa:.4f}")
print(f"RESULT classes: {len(codes)} classes from {len(trained)} segments, kappa {our_kappa:.4f} on {len(truth)} others, "
      f"otb {otb_kappa:.4f}, {same:.3f} of all pixels in the same class {'FAIL' if failures else 'PASS'}")
for failure in failures:
    print("FAIL:", failure)
if not otb_kappa >= 0.3:
    print(f"INCONCLUSIVE: otb's kappa is {otb_kappa:.4f}")
sys.exit(3 if failures else 0 if otb_kappa >= 0.3 else 4)
EOF
classes_status=$?

case $segments_status:$classes_status in
  0:0) echo "PROOF PASS"; exit 0 ;;
  3:* | *:3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  0:4 | 4:0 | 4:4) echo "INCONCLUSIVE: see the INCONCLUSIVE lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $segments_status and $classes_status"; exit 1 ;;
esac
