#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/suitability.sh
# needs GRASS 8.4 and the example raster_op beside the binary, in examples/ of the same target directory
# a place for a solar field in a 1000 x 1000 cut of copernicus glo-30 at 30 m: slope, height and distance to houses
# and esa worldcover, with the weights from six pairwise comparisons. thresholds, fixed before the first run:
# r.mapcalc writes the same formula in double precision, so every score is within 1e-9 and the same cells have none
# v.to.rast rules out the cells whose middle is in the polygon as geoplumb does, so at most 3 cells of the whole map
# differ. the sides are straight in longitude and latitude as rfc 7946 has them, up to 1.5 m from straight in utm, so
# grass gets them with a corner every 0.001 degrees
# the weights are those of numpy's eigenvector within 1e-9
# the layer file op on the same bands in a vrt gives the cells of the raster op bit for bit, and so does a window of it
# worldcover as it comes, in degrees at 10 m, gives the scores of its gdalwarp -r near copy in at least 90 percent of
# the cells: both take one of the nine 10 m cells of a 30 m cell, not always the same one
# the areas of best_areas are the clumps of r.clump over the limit that are large enough, with the same cells, and the
# means of r.univar within 1e-9. with a wanted total, the clumps at the limit found add up to it and those over it do not
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --example raster_op}
raster_op=$(dirname "$geoplumb")/examples/raster_op
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"
west=360000 south=5140020 east=390000 north=5170020
grid=(-t_srs EPSG:32632 -tr 30 30 -te $west $south $east $north)
cog=(-of COG -co COMPRESS=DEFLATE)

gdalwarp -q "${grid[@]}" -r bilinear "${cog[@]}" "$dem" "$work/height.tif" || { echo "FAIL: gdalwarp"; exit 1; }
gdaldem slope -q "$work/height.tif" "$work/slope-plain.tif" || { echo "FAIL: gdaldem"; exit 1; }
gdal_translate -q "${cog[@]}" "$work/slope-plain.tif" "$work/slope.tif" || { echo "FAIL: slope"; exit 1; }
gdalwarp -q "${grid[@]}" -r near "${cog[@]}" "$worldcover" "$work/cover.tif" || { echo "FAIL: cover"; exit 1; }
gdal_translate -q -projwin 7.1 46.75 7.65 46.35 "${cog[@]}" -co OVERVIEW_RESAMPLING=MODE "$worldcover" "$work/cover-degrees.tif" || { echo "FAIL: cover in degrees"; exit 1; }

python3 -I - "$work" <<'PYTHON' || exit 1
import json
import sys

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
osr.UseExceptions()
work = sys.argv[1]
cover = gdal.Open(f"{work}/cover.tif")
memory = gdal.GetDriverByName("MEM").Create("", 1000, 1000, 1, gdal.GDT_Float32)
memory.SetGeoTransform(cover.GetGeoTransform())
memory.SetProjection(cover.GetProjection())
gdal.ComputeProximity(cover.GetRasterBand(1), memory.GetRasterBand(1), ["VALUES=50", "DISTUNITS=GEO"])
gdal.Translate(f"{work}/houses.tif", memory, format="COG", creationOptions=["COMPRESS=DEFLATE"])

utm, degrees = osr.SpatialReference(), osr.SpatialReference()
utm.ImportFromEPSG(32632)
degrees.ImportFromEPSG(4326)
degrees.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
to_degrees = osr.CoordinateTransformation(utm, degrees)
corners = [(366011, 5163007), (374123, 5166033), (377087, 5158019), (369029, 5153041), (366011, 5163007)]
park = [list(to_degrees.TransformPoint(*corner)[:2]) for corner in corners]
shape = ogr.CreateGeometryFromWkt("POLYGON((" + ", ".join(f"{x!r} {y!r}" for x, y in park) + "))")
shape.Segmentize(0.001)
shape.Transform(osr.CoordinateTransformation(degrees, utm))
dataset = ogr.GetDriverByName("GPKG").CreateDataSource(f"{work}/park.gpkg")
layer = dataset.CreateLayer("park", utm, ogr.wkbPolygon)
feature = ogr.Feature(layer.GetLayerDefn())
feature.SetGeometry(shape)
layer.CreateFeature(feature)
del feature, layer, dataset

# bands: 0 slope, 1 height, 2 houses, 3 cover
comparisons = [(0, 1, 3), (0, 2, 2), (0, 3, 4), (2, 1, 2), (1, 3, 2), (2, 3, 2)]
importance = numpy.eye(4)
for more, less, times in comparisons:
    importance[more, less], importance[less, more] = times, 1 / times
values, vectors = numpy.linalg.eig(importance)
largest = values.real.argmax()
weights = vectors[:, largest].real / vectors[:, largest].real.sum()
ratio = (values[largest].real - 4) / 3 / 0.90
with open(f"{work}/expected.json", "w") as file:
    json.dump({"weights": weights.tolist(), "ratio": ratio}, file)
print("numpy weights", weights.round(4).tolist(), "consistency ratio", round(ratio, 4))

cover_scores = {30: 1.0, 40: 0.6, 60: 0.8, 20: 0.4, 10: 0.1}
tables = {
    "lines": [{"band": 0, "worst": 25, "best": 2}],
    "ranges": [
        {"band": 1, "zero_below": 400, "best_from": 800, "best_to": 1800, "zero_above": 2600},
        {"band": 2, "zero_below": 100, "best_from": 300, "best_to": 1500, "zero_above": 6000},
    ],
    "classes": [{"band": 3, "class": code, "score": score} for code, score in cover_scores.items()],
    "comparisons": [{"more_important": a, "less_important": b, "times": t} for a, b, t in comparisons],
    "ruled_out": [{"band": 0, "from": 30, "to": 90}, {"band": 3, "from": 80, "to": 80}],
}
op = {"kind": "suitability", "others": ["height", "houses"], "class_rasters": ["cover"], **tables}
json.dump({"op": op}, open(f"{work}/plain.json", "w"))
json.dump({"op": {**op, "ruled_out_areas": [[park]]}}, open(f"{work}/park.json", "w"))
turned = [{"more_important": a, "less_important": b, "times": 9 if (a, b) == (0, 1) else t} for a, b, t in comparisons[:3]]
turned += [{"more_important": 1, "less_important": 2, "times": 7}, {"more_important": 1, "less_important": 3, "times": 2}, {"more_important": 3, "less_important": 2, "times": 6}]
json.dump({"op": {**op, "comparisons": turned}}, open(f"{work}/turned.json", "w"))
importance = numpy.eye(4)
for row in turned:
    more, less, times = row.values()
    importance[more, less], importance[less, more] = times, 1 / times
values, vectors = numpy.linalg.eig(importance)
of_turned = numpy.abs(vectors[:, values.real.argmax()].real)
misfit = numpy.abs(numpy.log(importance * of_turned[None, :] / of_turned[:, None]))
expected = json.load(open(f"{work}/expected.json"))
expected["turned_least_consistent"] = sorted(int(place) for place in numpy.unravel_index(misfit.argmax(), misfit.shape))
with open(f"{work}/expected.json", "w") as file:
    json.dump(expected, file)

gdal.BuildVRT(f"{work}/bands.vrt", [f"{work}/{name}.tif" for name in ("slope", "height", "houses", "cover")], separate=True).FlushCache()


def rows(name):
    fields = lambda row: ", ".join(f"{field} = {value}" if field in ("band", "more_important", "less_important") else f"{field} = {float(value)}" for field, value in row.items())
    return f"{name} = [" + ", ".join("{ " + fields(row) + " }" for row in tables[name]) + "]"


open(f"{work}/layers.toml", "w").write(f'''[[layer]]
name = "suitability"
source = {{ kind = "vrt", path = "{work}/bands.vrt", value_kind = "categorical" }}

[[layer.op]]
kind = "suitability"
''' + "\n".join(rows(name) for name in tables) + "\n")
w = weights.tolist()
line = "if(slope >= 25, 0., if(slope <= 2, 1., (25. - slope) / 23.))"
height = "if(height <= 400, 0., if(height < 800, (height - 400.) / 400., if(height <= 1800, 1., if(height < 2600, (2600. - height) / 800., 0.))))"
houses = "if(houses <= 100, 0., if(houses < 300, (houses - 100.) / 200., if(houses <= 1500, 1., if(houses < 6000, (6000. - houses) / 4500., 0.))))"
classes = "null()"
for code, score in cover_scores.items():
    classes = f"if(cover == {code}, {score}, {classes})"
total = f"{w[0]!r} * {line} + {w[1]!r} * {height} + {w[2]!r} * {houses} + {w[3]!r} * {classes}"
open(f"{work}/formula.txt", "w").write(f"plain = double(if((slope >= 30 && slope <= 90) || cover == 80, null(), {total}))\n")
PYTHON

rasters=(height="$work/height.tif" houses="$work/houses.tif")
cat >"$work/measured.py" <<'PYTHON'
import resource
import subprocess
import sys
import time

started = time.monotonic()
status = subprocess.run(sys.argv[1:]).returncode
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"measured {peak:.0f} MiB and {time.monotonic() - started:.1f} s", file=sys.stderr)
sys.exit(status)
PYTHON
run_op() {
  python3 -I "$work/measured.py" "$raster_op" "$work/$1.json" "$work/$2" "$work/$3" "${@:4}" >"$work/$3.summary" 2>"$work/run.log" || { echo "FAIL: raster op $1"; cat "$work/run.log"; exit 1; }
  echo "$3: $(tr '\n' ' ' <"$work/run.log")"
}
run_op plain slope.tif plain.tif "${rasters[@]}" cover="$work/cover.tif"
cat "$work/plain.tif.summary"
run_op park slope.tif park.tif "${rasters[@]}" cover="$work/cover.tif"
run_op plain slope.tif degrees.tif "${rasters[@]}" cover="$work/cover-degrees.tif"
if "$raster_op" "$work/turned.json" "$work/slope.tif" "$work/none.tif" "${rasters[@]}" cover="$work/cover.tif" 2>"$work/refusal.txt"; then
  echo "FAIL: contradicting comparisons were taken"; exit 1
fi
echo "refused: $(cat "$work/refusal.txt")"
run_layer() {
  "$geoplumb" run "$work/layers.toml" suitability --bbox "$1" --crs EPSG:32632 --resolution 30 -o "$work/$2" >"$work/run.log" 2>&1 || { echo "FAIL: layer"; cat "$work/run.log"; exit 1; }
}
run_layer "$west,$south,$east,$north" layer.tif
run_layer "367800,5149020,382830,5162010" window.tif

cat >"$work/limit.json" <<'JSON'
{"op": {"kind": "best_areas", "smallest_square_metres": 50000, "lowest_score": 0.8}}
JSON
cat >"$work/total.json" <<'JSON'
{"op": {"kind": "best_areas", "smallest_square_metres": 50000, "total_square_metres": 50000000}}
JSON
run_op limit plain.tif limit.geojson
run_op total plain.tif total.geojson
cat "$work/total.geojson.summary"
found_limit=$(python3 -I -c 'import json, sys; print(repr(json.load(open(sys.argv[1]))["features"][0]["properties"]["score_limit"]))' "$work/total.geojson")
cat >"$work/areas.toml" <<TOML
[[layer]]
name = "areas"
source = { kind = "cog", path = "$work/plain.tif" }
work_area = { crs = "EPSG:32632", region = [$west.0, $south.0, $east.0, $north.0], resolution = 30.0 }

[[layer.op]]
kind = "best_areas"
smallest_square_metres = 50000.0
lowest_score = 0.8
TOML
"$geoplumb" run "$work/areas.toml" areas --bbox "$west,$south,$east,$north" --crs EPSG:32632 --resolution 30 -o "$work/layer.geojson" >"$work/run.log" 2>&1 || { echo "FAIL: areas layer"; cat "$work/run.log"; exit 1; }

cat >"$work/grass.sh" <<GRASS
set -euo pipefail
for name in slope height houses cover; do r.in.gdal --quiet input=$work/\$name.tif output=\$name; done
g.region raster=slope
r.mapcalc --quiet file=$work/formula.txt
v.in.ogr --quiet input=$work/park.gpkg output=park
v.to.rast --quiet input=park output=park use=val value=1
r.mapcalc --quiet expression="outside = if(isnull(park), plain, null())"
for name in plain outside; do r.out.gdal --quiet -c input=\$name output=$work/grass-\$name.tif format=GTiff type=Float64 nodata=-9999; done
r.in.gdal --quiet input=$work/plain.tif output=scores
clumps() {
  r.mapcalc --quiet expression="over = if(scores \$2, 1, null())" --overwrite
  r.clump --quiet input=over output=\$1
  r.univar --quiet -t map=scores zones=\$1 separator=comma output=$work/\$1.csv
  r.out.gdal --quiet -c input=\$1 output=$work/\$1.tif format=GTiff type=Int32 nodata=0
}
clumps limit ">= 0.8"
clumps at_found ">= $found_limit"
clumps over_found "> $found_limit"
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 || { echo "FAIL: grass"; tail -20 "$work/grass.log"; exit 1; }

python3 -I - "$work" <<'PYTHON'
import csv
import json
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []


def cells(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    values = dataset.ReadAsArray().astype(float)
    nodata = dataset.GetRasterBand(1).GetNoDataValue()
    if nodata is not None:
        values[values == nodata] = numpy.nan
    return values


def judge(name, holds):
    print(("ok   " if holds else "FAIL ") + name)
    if not holds:
        failures.append(name)


def compared(name, ours, theirs):
    empty, theirs_empty = numpy.isnan(ours), numpy.isnan(theirs)
    both = ~empty & ~theirs_empty
    largest = numpy.abs(ours - theirs)[both].max()
    print(f"{name}: {both.sum()} cells with a score, {(empty != theirs_empty).sum()} cells empty in one alone, largest difference {largest:.3g}")
    return (empty != theirs_empty).sum(), largest, both


plain, park = cells("plain"), cells("park")
print(f"scores from {numpy.nanmin(plain):.3f} to {numpy.nanmax(plain):.3f}, {numpy.isnan(plain).mean():.1%} without one")
judge("the scores say something: over a tenth of the cells is empty and over a tenth has a score", 0.1 < numpy.isnan(plain).mean() < 0.9)
empty, largest, _ = compared("suitability and r.mapcalc", plain, cells("grass-plain"))
judge("r.mapcalc has the same scores in every cell", empty == 0 and largest < 1e-9)
empty, largest, _ = compared("with the polygon ruled out", park, cells("grass-outside"))
judge("v.to.rast rules out the same cells but for 3", empty <= 3 and largest < 1e-9 and numpy.isnan(park).sum() > numpy.isnan(plain).sum() + 10000)

expected = json.load(open(f"{work}/expected.json"))
report = {row["name"]: row["value"] for row in json.load(open(f"{work}/plain.tif.summary"))["values"]}
weights = [report[f"Weight of b{band}"] / 100 for band in range(4)]
judge("the weights are numpy's eigenvector", numpy.abs(numpy.subtract(weights, expected["weights"])).max() < 1e-9)
judge("the consistency ratio is numpy's", abs(report["Consistency ratio of the comparisons, 0.1 is the most"] - expected["ratio"]) < 1e-9)
judge("the area with a score is the cells times 900 m2", report["Area with a score"] == numpy.isfinite(plain).sum() * 900)
judge("a contradiction is refused with the comparison to change", "b0 over b2, 2 times" in open(f"{work}/refusal.txt").read() and expected["turned_least_consistent"] == [0, 2])

layer = cells("layer")
judge("the layer file op equals the raster op bit for bit", numpy.array_equal(layer, plain, equal_nan=True))
window = cells("window")
rows, columns = window.shape
judge("a window of the layer equals the whole", numpy.array_equal(window, layer[267:267 + rows, 260:260 + columns], equal_nan=True) and window.shape == (433, 501))

degrees = cells("degrees")
same = (degrees == plain) | (numpy.isnan(degrees) & numpy.isnan(plain))
print(f"worldcover in degrees at 10 m gives the same score in {same.mean():.2%} of the cells")
judge("worldcover in its own system gives nearly the same map", same.mean() >= 0.9)


def areas_of(name):
    return json.load(open(f"{work}/{name}.geojson"))["features"]


def clumps(name):
    with open(f"{work}/{name}.csv") as file:
        rows = list(csv.DictReader(file))
    return {int(row["zone"]): (int(row["non_null_cells"]), float(row["mean"])) for row in rows if int(row["non_null_cells"]) * 900 >= 50000}


def check_areas(name, clump_name):
    areas, large = areas_of(name), clumps(clump_name)
    source = gdal.OpenEx(f"{work}/{name}.geojson")
    warped = gdal.VectorTranslate("", source, format="Memory", dstSRS="EPSG:32632")
    layer = warped.GetLayer(0)
    zones = gdal.Open(f"{work}/{clump_name}.tif")
    ranks = gdal.GetDriverByName("MEM").Create("", 1000, 1000, 1, gdal.GDT_Int32)
    ranks.SetGeoTransform(zones.GetGeoTransform())
    ranks.SetProjection(zones.GetProjection())
    gdal.RasterizeLayer(ranks, [1], layer, options=["ATTRIBUTE=rank"])
    ranks, zones = ranks.ReadAsArray(), zones.ReadAsArray()
    zones[~numpy.isin(zones, list(large))] = 0
    pairs = {tuple(pair) for pair in numpy.unique(numpy.stack([ranks.ravel(), zones.ravel()]), axis=1).T.tolist()}
    print(f"{name}: {len(areas)} areas with {(ranks > 0).sum()} cells, r.clump has {len(large)} with {(zones > 0).sum()}")
    judge(f"{name}: every polygon has the cells of one clump", len(pairs) == len(areas) + 1 == len(large) + 1 and (0, 0) in pairs)
    zone_of = dict(pairs)
    properties = [area["properties"] for area in areas]
    differences = [abs(of["mean_score"] - large[zone_of[of["rank"]]][1]) for of in properties]
    sizes = all(of["square_metres"] == large[zone_of[of["rank"]]][0] * 900 for of in properties)
    print(f"{name}: means differ from r.univar by up to {max(differences):.3g}")
    judge(f"{name}: sizes are equal and means within 1e-9", sizes and max(differences) < 1e-9)
    means = [of["mean_score"] for of in properties]
    judge(f"{name}: ranked from the highest mean", numpy.float32(means).tolist() == sorted(numpy.float32(means).tolist(), reverse=True) and [of["rank"] for of in properties] == list(range(1, len(areas) + 1)))


check_areas("limit", "limit")
check_areas("total", "at_found")
at, over = (sum(count for count, _ in clumps(name).values()) * 900 for name in ("at_found", "over_found"))
print(f"wanted 50000000 m2: {at} at the limit found, {over} over it")
judge("the limit found is the highest that gives the wanted total", over < 50000000 <= at)
strip = lambda areas: sorted((area["properties"] for area in areas), key=lambda of: of["rank"])
judge("the layer file op gives the same areas", strip(areas_of("layer")) == strip(areas_of("limit")))
for failure in failures:
    print("FAIL:", failure)
sys.exit(1 if failures else 0)
PYTHON
status=$?
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
