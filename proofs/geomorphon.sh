#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/geomorphon.sh
# runs geomorphon layers against GRASS r.geomorphon -m with the same search and flat, cell by cell, on copernicus glo-30
# warped to utm 32n at 30 m, 1000 x 1000 cells, and on a cut of the tile in EPSG:4326.
# thresholds, fixed before the first run:
# each of the ten landforms covers 100 inner cells or more in GRASS's output of one of the runs, so none goes untested.
# steep mountains have few flat cells and shoulders at 1 degree, so one run has a flatness of 15 degrees. that run was
# added after the first one, which had counted the second ring's shoulders;
# the outermost ring of cells is nodata in both, since a direction there has no cell;
# from the third ring inwards 99.99% of the cells agree in utm 32n. GRASS subtracts heights in float32 and geoplumb in
# float64, so only a cell where two angles, or an angle and the threshold, are equal to 1e-5 of their size may differ,
# and every differing cell is checked for that;
# the second ring is counted apart. a direction there sees one cell, so its steepest and shallowest angle are one
# angle, which GRASS takes as level because the two are equally large. geoplumb counts it as higher or lower ground.
# every differing cell of that ring has to become GRASS's class once such directions are counted as level;
# on an exact plane of 3.8 degrees each direction is that same case, and geoplumb gives slope in every cell inside the
# outer ring. GRASS's classes are printed;
# beside a hole of nodata GRASS counts a direction whose first cell is nodata as level, and geoplumb reads the cells
# behind it and writes nodata when there is none. every cell beside a hole has to equal the class computed here by the
# rule of each. elsewhere only cells with one cell between them and a hole wider than the search may differ, and have to
# become GRASS's class as those of the second ring do;
# in EPSG:4326 99.9% of the cells agree, since GRASS measures geodesic distances and geoplumb takes one scale for the
# layer, as its slope and gdaldem do, which is up to 0.4% off. 99.9990% was measured;
# a window off the chunk grid equals the same cells of the whole layer in every cell;
# a warp to EPSG:3857 equals gdalwarp -r near of the whole layer in 99.9% of the cells, the rest being pixel centres on
# the edge of two cells;
# found in the first run, where 99.90% to 99.94% of the inner cells agreed: r.geomorphon leaves the last row of the
# region out of every line of sight, so cells within the search distance of the south edge differ. GRASS therefore reads
# each raster with one more row of height 0 below it. a line of sight that reached that row would drop by the whole
# height of the alps, so the thresholds above also check that the row is left out. a run without the extra row may
# differ in the rows within the search distance of the south edge and nowhere else;
# at 120 m cells the 500 m search agrees better with the mode of the 30 m classes than a search of as many cells does
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te 360000 5140000 390000 5170000 -r bilinear "$dem" "$work/utm.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
gdal_translate -q -srcwin 1200 900 700 600 "$dem" "$work/degrees.tif" || { echo "FAIL: gdal_translate"; exit 1; }
python3 -I - "$work" <<'EOF' || { echo "FAIL: making the inputs"; exit 1; }
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]


def with_a_row_below(name):
    raster = gdal.Open(f"{work}/{name}.tif")
    longer = gdal.GetDriverByName("GTiff").Create(
        f"{work}/{name}.longer.tif", raster.RasterXSize, raster.RasterYSize + 1, 1, gdal.GDT_Float32
    )
    longer.SetProjection(raster.GetProjection())
    longer.SetGeoTransform(raster.GetGeoTransform())
    band = longer.GetRasterBand(1)
    if raster.GetRasterBand(1).GetNoDataValue() is not None:
        band.SetNoDataValue(raster.GetRasterBand(1).GetNoDataValue())
    band.WriteArray(numpy.zeros((1, raster.RasterXSize)), 0, raster.RasterYSize)
    band.WriteArray(raster.GetRasterBand(1).ReadAsArray())
    longer.FlushCache()


copy = gdal.GetDriverByName("GTiff").CreateCopy(f"{work}/holes.tif", gdal.Open(f"{work}/utm.tif"))
band = copy.GetRasterBand(1)
heights = band.ReadAsArray()
heights[500, 500] = -9999
heights[200:203, 700:703] = -9999
heights[600:650, 100:180] = -9999
band.SetNoDataValue(-9999)
band.WriteArray(heights)
copy.FlushCache()

plane = gdal.GetDriverByName("GTiff").Create(f"{work}/plane.tif", 100, 100, 1, gdal.GDT_Float32)
plane.SetProjection(copy.GetProjection())
plane.SetGeoTransform((360000, 30, 0, 5170000, 0, -30))
plane.GetRasterBand(1).WriteArray(numpy.tile(2.0 * numpy.arange(100), (100, 1)))
plane.FlushCache()
for name in ("utm", "holes", "plane", "degrees"):
    with_a_row_below(name)
EOF

cat >"$work/grass.sh" <<'EOF'
set -e
r.in.gdal --quiet input="$1" output=dem
g.region raster=dem
python3 -I "$4/measured.py" "r.geomorphon $(basename "$5")" r.geomorphon -m --quiet elevation=dem forms=forms search="$2" flat="$3"
r.out.gdal --quiet -c input=forms output="$5" type=Byte nodata=255 createopt=COMPRESS=DEFLATE
EOF
cat >"$work/measured.py" <<'EOF'
import resource
import subprocess
import sys
import time

start = time.monotonic()
status = subprocess.run(sys.argv[2:]).returncode
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"{sys.argv[1]}: {time.monotonic() - start:.2f} s, {usage.ru_maxrss // 1024} MB")
sys.exit(status)
EOF

run_layer() {
  # name of the output, raster, search, flatness, further arguments of geoplumb run
  local name=$1 raster=$2 search=$3 flatness=$4
  shift 4
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "landforms"
source = { kind = "cog", path = "$work/$raster.tif" }
gray = { min = 0.0, max = 10.0 }

[[layer.op]]
kind = "geomorphon"
search_metres = $search.0
flatness_degrees = $flatness
TOML
  python3 -I "$work/measured.py" "geoplumb $name" "$geoplumb" run "$work/$name.toml" landforms "$@" -o "$work/$name.tif" \
    >"$work/$name.log" 2>&1 || { cat "$work/$name.log"; echo "FAIL: geoplumb run for $name"; exit 1; }
  grep "MB$" "$work/$name.log"
}

# name, raster, search in metres, flatness in degrees
cases="utm_500:utm:500:1.0
utm_90:utm:90:0.5
utm_1500:utm:1500:4.0
utm_300:utm:300:15.0
holes_500:holes:500:1.0
plane_500:plane:500:1.0
degrees_500:degrees:500:1.0"
pids=()
start_grass() {
  # name of the output, raster, search, flatness
  grass --tmp-project "$work/$2.tif" --exec bash "$work/grass.sh" "$work/$2.tif" "$3" "$4" "$work" "$work/$1.grass.tif" \
    >"$work/$1.grass.log" 2>&1 &
  pids+=($!)
}
while IFS=: read -r name raster search flatness; do
  start_grass "$name" "$raster.longer" "$search" "$flatness"
done <<<"$cases"
start_grass utm_500_same_rows utm 500 1.0
while IFS=: read -r name raster search flatness; do
  run_layer "$name" "$raster" "$search" "$flatness"
done <<<"$cases"
run_layer window utm 500 1.0 --bbox 364110,5145100,376050,5160070 --crs EPSG:32632 --resolution 30
run_layer level_metres utm 500 1.0 --bbox 360000,5140120,389880,5170000 --crs EPSG:32632 --resolution 120
run_layer level_cells utm 2000 1.0 --bbox 360000,5140120,389880,5170000 --crs EPSG:32632 --resolution 120
run_layer mercator utm 500 1.0 --bbox 806000,5852000,842000,5888000 --crs EPSG:3857 --resolution 45
gdalwarp -q -t_srs EPSG:3857 -te 806000 5852000 842000 5888000 -tr 45 45 -r near -et 0 "$work/utm_500.tif" \
  "$work/mercator.gdal.tif" || { echo "FAIL: gdalwarp to EPSG:3857"; exit 1; }
for pid in "${pids[@]}"; do
  wait "$pid" || { cat "$work"/*.grass.log; echo "FAIL: r.geomorphon"; exit 1; }
done
grep -h "MB$" "$work"/*.grass.log

python3 -I - "$work" "$cases" <<'EOF'
import math
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
NAMES = ["flat", "peak", "ridge", "shoulder", "spur", "slope", "hollow", "footslope", "valley", "pit"]
SLOPE = 6
FORMS_BY_LOWER = ["1118899910", "118889990", "14667790", "4466670", "445660", "33550", "3330", "330", "2"]
DIRECTIONS = [(0, 1), (-1, 1), (-1, 0), (-1, -1), (0, -1), (1, -1), (1, 0), (1, 1)]
failures = []
inconclusive = []
most_cells = {}


def read(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    return dataset.GetRasterBand(1).ReadAsArray(), dataset


def read_grass(name):
    # the last row is the extra one
    values, dataset = read(f"{name}.grass")
    values = values[:-1]
    values[-1] = 255
    return values, dataset


def rays_of(heights, row, column, search):
    rays = []
    for row_step, column_step in DIRECTIONS:
        gradients = []
        steps = 1
        while steps * 30 * math.hypot(row_step, column_step) < search:
            at_row, at_column = row + steps * row_step, column + steps * column_step
            if not (0 <= at_row < heights.shape[0] and 0 <= at_column < heights.shape[1]):
                break
            if heights[at_row, at_column] != -9999:
                rise = float(heights[at_row, at_column]) - float(heights[row, column])
                gradients.append(rise / (steps * 30 * math.hypot(row_step, column_step)))
            steps += 1
        rays.append(gradients)
    return rays


def is_rounding(heights, row, column, search, flatness):
    flat = math.tan(math.radians(flatness))
    for gradients in rays_of(heights, row, column, search):
        up, down = abs(max(gradients)), abs(min(gradients))
        steepest = max(up, down)
        if abs(steepest - flat) <= 1e-5 * flat or (steepest > flat and abs(up - down) <= 1e-5 * steepest):
            return True
    return False


def form_of(rays, flatness):
    flat = math.tan(math.radians(flatness))
    lower = higher = 0
    for gradients in rays:
        up, down = max(gradients), min(gradients)
        if max(abs(up), abs(down)) <= flat:
            continue
        higher += up + down > 0
        lower += up + down < 0
    digits = FORMS_BY_LOWER[lower]
    return 10 if (lower, higher) == (0, 8) else int(digits[higher])


def form_by_grass_rule(heights, row, column, search, flatness):
    level = [0.0]
    rays = rays_of(heights, row, column, search)
    for index, (row_step, column_step) in enumerate(DIRECTIONS):
        if len(rays[index]) == 1 or heights[row + row_step, column + column_step] == -9999:
            rays[index] = level
    return form_of(rays, flatness)


def form_by_geoplumb_rule(heights, row, column, search, flatness):
    rays = rays_of(heights, row, column, search)
    return form_of(rays, flatness) if all(rays) else 255


def verdict(before):
    return "PASS" if len(failures) == before else "FAIL"


def print_confusion(ours, theirs):
    print("rows GRASS, columns geoplumb")
    print(" " * 10 + "".join(f"{name:>10}" for name in NAMES))
    for code, name in enumerate(NAMES, 1):
        counts = numpy.bincount(ours[theirs == code], minlength=256)[1:11]
        print(f"{name:>10}" + "".join(f"{count:>10}" for count in counts))


def beside_nodata(missing):
    grown = missing.copy()
    padded = numpy.pad(missing, 1)
    for row_step, column_step in DIRECTIONS:
        grown |= padded[1 + row_step : padded.shape[0] - 1 + row_step, 1 + column_step : padded.shape[1] - 1 + column_step]
    return grown


for case in sys.argv[2].splitlines():
    name, raster, search, flatness = case.split(":")
    search, flatness = float(search), float(flatness)
    before = len(failures)
    heights, _ = read(raster)
    ours, dataset = read(name)
    theirs, grass_dataset = read_grass(name)
    band = dataset.GetRasterBand(1)
    if band.DataType != gdal.GDT_Byte or band.GetNoDataValue() != 255 or dataset.RasterCount != 1:
        failures.append(f"{name}: not one byte band with nodata 255")
    if ours.shape != theirs.shape or not numpy.allclose(
        dataset.GetGeoTransform(), grass_dataset.GetGeoTransform(), rtol=0, atol=1e-7
    ):
        failures.append(f"{name}: the grids differ")
        continue
    ring = numpy.minimum.outer(
        numpy.minimum(numpy.arange(ours.shape[0]), numpy.arange(ours.shape[0])[::-1]),
        numpy.full(ours.shape[1], ours.size),
    )
    columns = numpy.arange(ours.shape[1])
    ring = numpy.minimum(ring, numpy.minimum(columns, columns[::-1]))
    if (ours[ring == 0] != 255).any() or (theirs[ring == 0] != 255).any():
        failures.append(f"{name}: the outer ring is not nodata in both")
    differs = ours != theirs

    if raster == "plane":
        inside = ring >= 1
        if (ours[inside] != SLOPE).any():
            failures.append(f"{name}: geoplumb is not slope in every cell")
        codes, counts = numpy.unique(theirs[inside], return_counts=True)
        shares = ", ".join(f"{NAMES[code - 1]} {count}" for code, count in zip(codes, counts))
        print(f"RESULT {name}: geoplumb gives slope in {int((ours[inside] == SLOPE).sum())} of {inside.sum()} cells, GRASS {shares} {verdict(before)}")
        continue

    if raster == "holes":
        missing = heights == -9999
        beside = beside_nodata(missing) & ~missing
        whole, _ = read("utm_500")
        whole_theirs, _ = read_grass("utm_500")
        away = differs & ~beside & ~(whole != whole_theirs)
        unexplained = [
            (row, column)
            for row, column in numpy.argwhere(away)
            if form_by_grass_rule(heights, row, column, search, flatness) != theirs[row, column]
        ]
        wrong_beside = {
            who: sum(rule(heights, row, column, search, flatness) != classes[row, column] for row, column in numpy.argwhere(beside))
            for who, rule, classes in (("GRASS", form_by_grass_rule, theirs), ("geoplumb", form_by_geoplumb_rule, ours))
        }
        for who, wrong in wrong_beside.items():
            if wrong:
                failures.append(f"{name}: {wrong} cells beside a hole are not {who}'s class by its rule")
        nodata_differs = missing & ((ours != 255) | (theirs != 255))
        if unexplained or nodata_differs.any():
            failures.append(f"{name}: {len(unexplained)} cells not beside a hole differ unexplained, {int(nodata_differs.sum())} hole cells have a class")
        ours_missing = int((beside & (ours == 255)).sum())
        print(
            f"RESULT {name}: {int((differs & beside).sum())} of {int(beside.sum())} cells beside a hole differ, "
            f"{ours_missing} of them nodata in geoplumb, "
            f"{wrong_beside['GRASS']} are not GRASS's class by its rule and {wrong_beside['geoplumb']} not geoplumb's, "
            f"{int(away.sum())} more differ with one cell in reach before a hole, {len(unexplained)} unexplained {verdict(before)}"
        )
        continue

    inner = ring >= 2
    agree = (inner & ~differs).sum() / inner.sum()
    least = 0.999 if raster == "degrees" else 0.9999
    if agree < least:
        failures.append(f"{name}: {100 * agree:.4f}% of the inner cells agree, under {100 * least}%")
    print(f"\n{name}: search {search} m, flatness {flatness} degrees")
    print_confusion(ours[inner], theirs[inner])
    detail = ""
    if raster == "utm":
        unexplained = [
            (row, column)
            for row, column in numpy.argwhere(inner & differs)
            if not is_rounding(heights, row, column, search, flatness)
        ]
        if unexplained:
            failures.append(f"{name}: {len(unexplained)} inner cells differ without a rounding tie, first at {unexplained[0]}")
        second = numpy.argwhere((ring == 1) & differs)
        wrong = [
            (row, column)
            for row, column in second
            if form_by_grass_rule(heights, row, column, search, flatness) != theirs[row, column]
            and not is_rounding(heights, row, column, search, flatness)
        ]
        if wrong:
            failures.append(f"{name}: {len(wrong)} second ring cells are not explained, first at {wrong[0]}")
        detail = f", {len(second)} of {int((ring == 1).sum())} second ring cells differ, {len(wrong)} unexplained"
    for code, landform in enumerate(NAMES, 1):
        most_cells[landform] = max(most_cells.get(landform, 0), int((theirs[inner] == code).sum()))
    print(f"RESULT {name}: {int((inner & differs).sum())} of {int(inner.sum())} inner cells differ, {100 * agree:.4f}% agree{detail} {verdict(before)}")

for landform, count in most_cells.items():
    if count < 100:
        inconclusive.append(f"{landform} covers at most {count} cells in every run")

print()
before = len(failures)
whole, _ = read("utm_500")
same_rows, _ = read("utm_500_same_rows.grass")
differing_rows = numpy.flatnonzero((whole != same_rows)[2:-2, 2:-2].any(axis=1)) + 2
first_row_near_the_edge = whole.shape[0] - math.ceil(500 / 30)
edge = numpy.ones(whole.shape, bool)
edge[1:-1, 1:-1] = False
if differing_rows.size and differing_rows.min() < first_row_near_the_edge or (same_rows[edge] != 255).any():
    failures.append(f"same rows: rows {differing_rows} differ, or the outer ring has a class")
print(
    f"RESULT same rows: without the extra row {int((whole != same_rows)[2:-2, 2:-2].sum())} inner cells differ, in rows "
    f"{differing_rows.min()} to {differing_rows.max()} of {whole.shape[0]} {verdict(before)}"
)

before = len(failures)
window, dataset = read("window")
column, row = round((dataset.GetGeoTransform()[0] - 360000) / 30), round((5170000 - dataset.GetGeoTransform()[3]) / 30)
cut = whole[row : row + window.shape[0], column : column + window.shape[1]]
if cut.shape != window.shape or (cut != window).any():
    failures.append("window: it differs from the whole layer")
print(f"RESULT window: {window.size} cells from column {column} row {row}, {int((cut != window).sum())} differ from the whole layer {verdict(before)}")

before = len(failures)
ours, _ = read("mercator")
near, _ = read("mercator.gdal")
present = int((near != 255).sum())
share = (ours == near).mean()
if share < 0.999 or present < near.size / 2:
    failures.append(f"mercator: {100 * share:.4f}% of the cells equal gdalwarp -r near, {present} of {near.size} with a class")
print(f"RESULT mercator: {100 * share:.4f}% of {ours.size} cells equal gdalwarp -r near, {present} with a class {verdict(before)}")

before = len(failures)
blocks = whole[:996, :996].reshape(249, 4, 249, 4).swapaxes(1, 2).reshape(249, 249, 16)
votes = numpy.stack([(blocks == code).sum(axis=2) for code in range(1, 11)], axis=2)
mode = votes.argmax(axis=2) + 1
shares = {}
for name in ("level_metres", "level_cells"):
    level, _ = read(name)
    inside = (slice(2, -2), slice(2, -2))
    shares[name] = float((level[inside] == mode[inside]).mean())
if shares["level_metres"] <= shares["level_cells"]:
    failures.append("level: a search of as many cells agrees better with the finest level")
print(
    f"RESULT level at 120 m: {100 * shares['level_metres']:.1f}% of the cells have the most common class of their 16 cells "
    f"with the 500 m search, {100 * shares['level_cells']:.1f}% with a search of as many cells {verdict(before)}"
)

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
