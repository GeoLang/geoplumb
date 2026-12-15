#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<otb 10.0.0> proofs/confusion-matrix.sh
# measures a classified raster against validation features with geoplumb accuracy and with otb's ComputeConfusionMatrix:
# a 2400 x 2401 esa worldcover window against 400 seeded random lon/lat triangles as geojson and against 20000 random
# points, and the window warped to utm 32n at 10 m with gdalwarp -r near, whose corners are nodata, against the same
# triangles in lon/lat and, as a shapefile, in utm 32n.
# a feature's class is the worldcover class at its centre, or for three features in ten another class drawn at random,
# class 0 and a class worldcover lacks included, and the classes 30 and 80 are never drawn, so some pixels are
# classified as a class no feature has.
# otb gets -nodatalabel 0, worldcover's nodata, and -ref.vector.nodata -1, since it leaves out features of class 0 by
# default.
# thresholds, fixed before the first run:
# otb's matrix has at least 5 reference classes, a classified class no reference has, at least 100000 pixels for the
# triangles and 10000 for the points, and an overall accuracy between 0.2 and 0.95;
# geoplumb's classes and every cell of its matrix are equal to otb's, and the precision, recall and f-score of every
# class, kappa and the overall accuracy are equal at the 6 significant digits otb prints
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$worldcover"

gdal_translate -q -srcwin 18000 18000 2400 2401 -of COG -co COMPRESS=LZW "$worldcover" "$work/lonlat.tif" \
  || { echo "FAIL: gdal_translate"; exit 1; }
gdalwarp -q -t_srs EPSG:32632 -tr 10 10 -tap -r near -of COG -co COMPRESS=LZW "$work/lonlat.tif" "$work/utm.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
python3 -I - "$work" <<'EOF_FEATURES' || { echo "FAIL: writing the validation features"; exit 1; }
import json
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
dataset = gdal.Open(f"{work}/lonlat.tif")
classes = dataset.ReadAsArray()
west, pixel, _, north, _, _ = dataset.GetGeoTransform()
rows, columns = classes.shape
random = numpy.random.default_rng(20261215)
other_classes = [0, 10, 20, 40, 50, 60, 70, 90]


def validation_class(column, row):
    at_centre = int(classes[int(row), int(column)])
    if random.random() < 0.3 or at_centre in (30, 80):
        return int(random.choice(other_classes))
    return at_centre


def coordinates(column, row):
    return [west + float(column) * pixel, north - float(row) * pixel]


def write(name, features):
    with open(f"{work}/{name}.geojson", "w") as file:
        json.dump({"type": "FeatureCollection", "features": [
            {"type": "Feature", "properties": {"code": code}, "geometry": {"type": kind, "coordinates": shape}}
            for code, kind, shape in features]}, file)


triangles = []
for column, row in zip(random.uniform(60, columns - 60, 400), random.uniform(60, rows - 60, 400)):
    angles = random.uniform(0, 2 * numpy.pi) + numpy.array([0, 2, 4]) * numpy.pi / 3
    radii = random.uniform(15, 60, 3)
    corners = [coordinates(column + radius * numpy.cos(angle), row + radius * numpy.sin(angle))
               for angle, radius in zip(angles, radii)]
    triangles.append((validation_class(column, row), "Polygon", [[*corners, corners[0]]]))
write("triangles", triangles)
write("points", [(validation_class(column, row), "Point", coordinates(column, row))
                 for column, row in zip(random.uniform(0, columns, 20000), random.uniform(0, rows, 20000))])
EOF_FEATURES
ogr2ogr -t_srs EPSG:32632 "$work/triangles_utm.shp" "$work/triangles.geojson" \
  || { echo "FAIL: ogr2ogr"; exit 1; }

# name, classified raster, validation file, geoplumb source kind
cases="triangles:lonlat:triangles.geojson:geojson
points:lonlat:points.geojson:geojson
triangles_lonlat_on_utm:utm:triangles.geojson:geojson
triangles_utm_shapefile:utm:triangles_utm.shp:shapefile"
names=""
while IFS=: read -r name raster validation kind; do
  names="$names $name"
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "classified"
source = { kind = "cog", path = "$work/$raster.tif", value_kind = "categorical" }

[[layer]]
name = "validation"
source = { kind = "$kind", path = "$work/$validation" }
TOML
  "$geoplumb" accuracy "$work/$name.toml" classified --reference validation --property code >"$work/$name.geoplumb.txt" \
    || { echo "FAIL: geoplumb accuracy on $name"; exit 1; }
  run_otb ComputeConfusionMatrix -in "$work/$raster.tif" -nodatalabel 0 -ref vector -ref.vector.in "$work/$validation" \
    -ref.vector.field code -ref.vector.nodata -1 -out "$work/$name.otb.csv" >"$work/$name.otb.log" 2>&1 </dev/null \
    || { cat "$work/$name.otb.log"; echo "FAIL: ComputeConfusionMatrix on $name"; exit 1; }
done <<<"$cases"

# shellcheck disable=SC2086
python3 -I - "$work" $names <<'EOF'
import re
import sys
from pathlib import Path

work = Path(sys.argv[1])
failures = []
inconclusive = []


def integers(text):
    return [int(value) for value in text.split(",")]


def otb_result(name):
    reference, classified, *matrix = (work / f"{name}.otb.csv").read_text().splitlines()
    log = (work / f"{name}.otb.log").read_text()
    number = r"([-+.\de]+)"
    measures = {}
    for label, pattern in [("precision", "Precision"), ("recall", "Recall"), ("f-score", "F-score")]:
        for code, value in re.findall(rf"{pattern} of class \[(-?\d+)\] vs all: {number}", log):
            measures[f"class {code} {label}"] = value
    measures["kappa"] = re.search(rf"Kappa index: {number}", log)[1]
    measures["overall accuracy"] = re.search(rf"Overall accuracy index: {number}", log)[1]
    return (integers(reference.split(":")[1]), integers(classified.split(":")[1]),
            [integers(row) for row in matrix], measures)


def geoplumb_result(name):
    lines = (work / f"{name}.geoplumb.txt").read_text().splitlines()
    reference = integers(lines[0].removeprefix("reference classes (rows): "))
    classified = integers(lines[1].removeprefix("classified classes (columns): "))
    matrix = [integers(row) for row in lines[2:2 + len(reference)]]
    measures = {}
    for line in lines[2 + len(reference):]:
        label, values = line.split(": ", 1)
        if label.startswith("class "):
            for value in values.split(", "):
                measure, number = value.rsplit(" ", 1)
                measures[f"{label} {measure}"] = number
        elif label in ("kappa", "overall accuracy"):
            measures[label] = values
    return reference, classified, matrix, measures


for name in sys.argv[2:]:
    failures_before = len(failures)
    theirs = otb_result(name)
    ours = geoplumb_result(name)
    reference, classified, matrix, measures = theirs
    pixels = sum(map(sum, matrix))
    accuracy = float(measures["overall accuracy"])
    for shown, reason in [
        (len(reference) >= 5, f"{len(reference)} reference classes"),
        (set(classified) - set(reference), "every classified class is a reference class"),
        (pixels >= (10000 if name == "points" else 100000), f"{pixels} pixels"),
        (0.2 <= accuracy <= 0.95, f"overall accuracy {accuracy}"),
    ]:
        if not shown:
            inconclusive.append(f"{name}: otb's matrix has {reason}")
    for label, our_value, their_value in zip(["reference classes", "classified classes", "matrix"], ours, theirs):
        if our_value != their_value:
            failures.append(f"{name}: {label} {our_value}, otb {their_value}")
    if ours[3].keys() != measures.keys():
        failures.append(f"{name}: measures {sorted(ours[3])}, otb {sorted(measures)}")
    for label in ours[3].keys() & measures.keys():
        if f"{float(ours[3][label]):.6g}" != f"{float(measures[label]):.6g}":
            failures.append(f"{name}: {label} {ours[3][label]}, otb {measures[label]}")
    print(f"RESULT {name}: {pixels} pixels, {len(reference)} reference and {len(classified)} classified classes, "
          f"{len(measures)} measures, kappa {measures['kappa']}, overall accuracy {measures['overall accuracy']} "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
for reason in inconclusive:
    print("INCONCLUSIVE:", reason)
sys.exit(3 if failures else 4 if inconclusive else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  4) echo "INCONCLUSIVE: see the INCONCLUSIVE lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
