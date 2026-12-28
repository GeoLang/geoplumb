#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/basin-report.sh
# needs GRASS 8.4 with the add-on r.lfp beside GDAL
# copernicus glo-30 warped to a 1000 x 1000 cut of utm 32n at 30 m, and basin_report above five points two cells beside
# a stream. thresholds, fixed before the first run:
# along geoplumb's own flow_direction, r.water.outlet has the same basin in every cell and r.lfp a path of the same
# length within 1 cm, since both walk the same directions
# the mean slope is that of r.slope.aspect within 0.01 percent points, both take horn's formula and grass has float32 heights
# the mean height and the height curve are those of numpy within 1 mm, and the outlet is the nearest stream cell
# r.watershed leaves depressions at other cells than geoplumb's cuts, so its basins above the nearest cell of its own
# streams differ, and at least four of five have an area within 5 percent
# curve_number_runoff on esa worldcover equals the formula of neh 630 in numpy in every cell within 1e-9 mm
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"
west=360000 south=5140020 east=390000 north=5170020
stream_area=500000

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $west $south $east $north -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/dem.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
gdal_translate -q -srcwin 18000 18000 2000 2000 -of COG "$worldcover" "$work/cover.tif" || { echo "FAIL: gdal_translate"; exit 1; }

raster_layer() {
  cat <<TOML
[[layer]]
name = "$1"
source = { kind = "cog", path = "$work/dem.tif" }
gray = { min = 0.0, max = 500.0 }
work_area = { crs = "EPSG:32632", region = [$west.0, $south.0, $east.0, $north.0], resolution = 30.0 }

[[layer.op]]
kind = "$1"

TOML
}
{ raster_layer flow_direction; raster_layer flow_accumulation; } >"$work/layers.toml"
run_layer() {
  "$geoplumb" run "$work/$1.toml" "$2" --bbox "$west,$south,$east,$north" --crs EPSG:32632 --resolution 30 -o "$work/$3" >"$work/run.log" 2>&1 \
    || { echo "FAIL: $2"; cat "$work/run.log"; exit 1; }
}
for layer in flow_direction flow_accumulation; do run_layer layers $layer $layer.tif; done

python3 -I - "$work" $stream_area <<'PYTHON' || exit 1
import json
import sys

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work, stream_area = sys.argv[1], float(sys.argv[2])
area = gdal.Open(f"{work}/flow_accumulation.tif").ReadAsArray()
directions = gdal.Open(f"{work}/flow_direction.tif").ReadAsArray()

# r.watershed counts 45 degree steps counterclockwise from 1 for north-east
steps = numpy.zeros(directions.shape, numpy.int16)
for ours, theirs in {1: 8, 2: 7, 4: 6, 8: 5, 16: 4, 32: 3, 64: 2, 128: 1}.items():
    steps[directions == ours] = theirs
grid = gdal.Open(f"{work}/dem.tif")
written = gdal.GetDriverByName("GTiff").Create(f"{work}/steps.tif", 1000, 1000, 1, gdal.GDT_Int16)
written.SetGeoTransform(grid.GetGeoTransform())
written.SetProjection(grid.GetProjection())
written.GetRasterBand(1).WriteArray(steps)
written = None

wgs84, utm = osr.SpatialReference(), osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
utm.ImportFromEPSG(32632)
to_degrees = osr.CoordinateTransformation(utm, wgs84)
random = numpy.random.default_rng(7)
rows, columns = numpy.nonzero(area >= stream_area)
points, layers = [], []
for square_kilometres in (0.7, 3, 12, 50, 200):
    inside = (rows > 20) & (rows < 980) & (columns > 20) & (columns < 980)
    ratio = numpy.abs(numpy.log(area[rows, columns] / (square_kilometres * 1e6)))
    candidates = numpy.nonzero(inside & (ratio < 0.2))[0]
    chosen = candidates[random.integers(len(candidates))] if len(candidates) else numpy.nonzero(inside)[0][ratio[inside].argmin()]
    # a third of a cell off the center of the cell two cells away
    x = 360000 + 30 * (columns[chosen] + 2 + 0.83)
    y = 5170020 - 30 * (rows[chosen] + 1 + 0.4)
    longitude, latitude, _ = to_degrees.TransformPoint(float(x), float(y))
    centers_x, centers_y = 360000 + 30 * (columns + 0.5), 5170020 - 30 * (rows + 0.5)
    distances = numpy.hypot(centers_x - x, centers_y - y)
    nearest = distances.argmin()
    points.append({"x": x, "y": y, "row": int(rows[nearest]), "column": int(columns[nearest]), "moved": float(distances[nearest])})
    layers.append(f'''[[layer]]
name = "basin{len(points)}"
source = {{ kind = "cog", path = "{work}/dem.tif" }}
work_area = {{ crs = "EPSG:32632", region = [360000.0, 5140020.0, 390000.0, 5170020.0], resolution = 30.0 }}

[[layer.op]]
kind = "basin_report"
outlet = [{longitude!r}, {latitude!r}]
snap_metres = 150.0
threshold = {stream_area}
storm_depth_mm = 80.0
curve_number = 70.0
''')
json.dump(points, open(f"{work}/points.json", "w"))
open(f"{work}/basins.toml", "w").write("\n".join(layers))
open(f"{work}/outlets.txt", "w").write("".join(
    f"{360000 + 30 * (p['column'] + 0.5)} {5170020 - 30 * (p['row'] + 0.5)}\n" for p in points))
table = {10: 60, 20: 56, 30: 69, 40: 78, 50: 92, 60: 86, 80: 98}
rows = "\n".join(f"  {{ class = {name}.0, value = {number}.0 }}," for name, number in table.items())
open(f"{work}/cover.toml", "w").write(f'''[[layer]]
name = "runoff"
source = {{ kind = "cog", path = "{work}/cover.tif", value_kind = "categorical" }}
gray = {{ min = 0.0, max = 80.0 }}

[[layer.op]]
kind = "curve_number_runoff"
storm_depth_mm = 80.0
curve_numbers = [
{rows}
]
''')
PYTHON
for number in 1 2 3 4 5; do run_layer basins basin$number basin$number.geojson; done
"$geoplumb" run "$work/cover.toml" runoff -o "$work/runoff.tif" >"$work/run.log" 2>&1 || { echo "FAIL: runoff"; cat "$work/run.log"; exit 1; }

cat >"$work/grass.sh" <<GRASS
set -euo pipefail
r.in.gdal --quiet input=$work/dem.tif output=dem
r.in.gdal --quiet input=$work/steps.tif output=steps
g.region raster=dem
r.slope.aspect --quiet elevation=dem slope=slope format=percent
r.out.gdal --quiet -c input=slope output=$work/slope.tif format=GTiff type=Float32 nodata=-9999
r.watershed --quiet -s elevation=dem accumulation=accumulation drainage=drainage
r.out.gdal --quiet -c input=accumulation output=$work/accumulation.tif format=GTiff type=Float64 nodata=-9999999
number=0
while read -r x y; do
  number=\$((number + 1))
  r.water.outlet --quiet input=steps output=basin\$number coordinates=\$x,\$y
  r.out.gdal --quiet -c input=basin\$number output=$work/grass\$number.tif format=GTiff type=Byte nodata=0
  echo "\$x|\$y|\$number" | v.in.ascii --quiet input=- output=outlet\$number cat=3
  r.lfp --quiet direction=steps format=45degree outlets=outlet\$number lfp=path\$number
  echo "path \$number \$(v.to.db -p --quiet map=path\$number option=length columns=length separator=comma | tail -1)"
done <$work/outlets.txt
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 || { echo "FAIL: grass"; tail -20 "$work/grass.log"; exit 1; }

python3 -I - "$work" $stream_area <<'PYTHON' || exit 1
import json
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, stream_area = sys.argv[1], float(sys.argv[2])
points = json.load(open(f"{work}/points.json"))
accumulation = gdal.Open(f"{work}/accumulation.tif").ReadAsArray()
rows, columns = numpy.nonzero(numpy.abs(accumulation) * 900 >= stream_area)
with open(f"{work}/own_outlets.txt", "w") as file:
    for point in points:
        x, y = 360000 + 30 * (columns + 0.5), 5170020 - 30 * (rows + 0.5)
        nearest = numpy.hypot(x - point["x"], y - point["y"]).argmin()
        file.write(f"{x[nearest]} {y[nearest]} {int(accumulation[rows[nearest], columns[nearest]] < 0)}\n")
PYTHON
cat >"$work/grass_own.sh" <<GRASS
set -uo pipefail
r.in.gdal --quiet input=$work/dem.tif output=dem || exit 1
g.region raster=dem
r.watershed --quiet -s elevation=dem drainage=drainage || exit 1
number=0
while read -r x y incomplete; do
  number=\$((number + 1))
  r.water.outlet --quiet input=drainage output=own\$number coordinates=\$x,\$y || exit 1
  r.out.gdal --quiet -c input=own\$number output=$work/own\$number.tif format=GTiff type=Byte nodata=0 || exit 1
done <$work/own_outlets.txt
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/grass_own.sh" >"$work/grass_own.log" 2>&1 || { echo "FAIL: r.watershed"; tail -20 "$work/grass_own.log"; exit 1; }

python3 -I - "$work" <<'PYTHON'
import json
import re
import sys

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
osr.UseExceptions()
work = sys.argv[1]
failures = []


def check(name, passed, measured):
    print(f"RESULT {name}: {measured} {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(name)


def mask(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray() == 1


points = json.load(open(f"{work}/points.json"))
dem = gdal.Open(f"{work}/dem.tif").ReadAsArray().astype(float)
slope = gdal.Open(f"{work}/slope.tif").ReadAsArray().astype(float)
slope[slope == -9999] = numpy.nan
lengths = {int(n): float(length) for n, length in re.findall(r"^path (\d) \d+,([\d.]+)", open(f"{work}/grass.log").read(), re.M)}
incomplete = [line.split()[2] == "1" for line in open(f"{work}/own_outlets.txt")]
close_areas = 0
for number, point in enumerate(points, 1):
    gdal.Rasterize(f"{work}/ours{number}.tif", gdal.VectorTranslate(f"{work}/utm{number}.gpkg", f"{work}/basin{number}.geojson", dstSRS="EPSG:32632", selectFields=["square_metres"], where="square_metres is not null"),
        outputBounds=(360000, 5140020, 390000, 5170020), xRes=30, yRes=30, burnValues=[1], outputType=gdal.GDT_Byte)
    ours, theirs = mask(f"ours{number}"), mask(f"grass{number}")
    basin = next(f["properties"] for f in json.load(open(f"{work}/basin{number}.geojson"))["features"] if "square_metres" in f["properties"])
    area = basin["square_metres"]
    check(f"basin {number} against r.water.outlet on the same directions", int((ours != theirs).sum()) == 0 and theirs.sum() * 900 == area,
        f"{area / 1e6:.4f} km2, {int((ours != theirs).sum())} cells differ")
    check(f"outlet {number}", abs(basin["outlet_moved_metres"] - point["moved"]) < 0.01, f"moved {basin['outlet_moved_metres']:.3f} m, numpy {point['moved']:.3f} m")
    length = basin["flow_path_metres"]
    check(f"longest path {number} against r.lfp", abs(length - lengths[number]) < 0.01, f"{length:.3f} m and {lengths[number]:.3f} m")
    mean_slope = float(numpy.nanmean(slope[ours]))
    check(f"mean slope {number} against r.slope.aspect", abs(100 * basin["mean_slope"] - mean_slope) < 0.01, f"{100 * basin['mean_slope']:.4f} % and {mean_slope:.4f} %")
    curve = numpy.percentile(dem[ours], numpy.arange(100, -1, -10))
    largest = max(numpy.abs(curve - basin["height_curve"]).max(), abs(dem[ours].mean() - basin["mean_height"]))
    check(f"heights {number} against numpy", largest < 1e-3, f"largest difference {largest:.2e} m")
    edge = numpy.zeros_like(ours)
    edge[0] = edge[-1] = edge[:, 0] = edge[:, -1] = True
    check(f"edge {number}", basin["reaches_edge"] == bool((ours & edge).any()), f"reaches the edge {basin['reaches_edge']}, r.watershed {incomplete[number - 1]}")
    own = mask(f"own{number}")
    overlap = (ours & own).sum() / (ours | own).sum()
    difference = 100 * (own.sum() * 900 / area - 1)
    close_areas += abs(difference) < 5
    print(f"r.watershed and r.water.outlet {number}: {own.sum() * 900 / 1e6:.4f} km2, {difference:+.2f} %, {100 * overlap:.1f} % of the joined area is common")
    print(f"ours {number}: slope of the path {100 * basin['flow_path_slope']:.2f} %, kirpich {basin['kirpich_minutes']:.1f} min, nrcs lag {basin['watershed_lag_minutes']:.1f} min, runoff {basin['runoff_mm']:.2f} mm, {basin['runoff_cubic_metres']:.0f} m3")
check("areas above r.watershed's streams", close_areas >= 4, f"{close_areas} of 5 within 5 %")

cover = gdal.Open(f"{work}/cover.tif").ReadAsArray()
written = gdal.Open(f"{work}/runoff.tif").ReadAsArray()
numbers = numpy.full(cover.shape, numpy.nan)
for name, number in {10: 60, 20: 56, 30: 69, 40: 78, 50: 92, 60: 86, 80: 98}.items():
    numbers[cover == name] = number
retention = 25400 / numbers - 254
expected = numpy.where(80 > 0.2 * retention, (80 - 0.2 * retention) ** 2 / (80 + 0.8 * retention), 0)
expected[numpy.isnan(numbers)] = numpy.nan
same = numpy.array_equal(numpy.isnan(written[0]), numpy.isnan(expected))
largest = float(numpy.nanmax(numpy.abs(written[0] - expected)))
check("runoff from worldcover", same and largest < 1e-9 and numpy.array_equal(written[1], numbers, equal_nan=True),
    f"{int(numpy.isfinite(expected).sum())} cells of classes {sorted(map(int, numpy.unique(cover)))}, largest difference {largest:.1e} mm, mean {numpy.nanmean(written[0]):.3f} mm")
if failures:
    sys.exit(f"FAIL: {', '.join(failures)}")
print("PASS")
PYTHON
