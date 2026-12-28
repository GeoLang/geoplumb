#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/least-cost.sh
# copernicus glo-30 warped to utm 32n at 30 m, 1000 by 1000 cells of the alps, and a cost layer of 1 + slope / 10,
# then cumulative_cost against r.cost -k, walking_time against r.walk -k and least_cost_path against r.path
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

min_x=360000 min_y=5140020 max_x=390000 max_y=5170020
region="[$min_x.0, $min_y.0, $max_x.0, $max_y.0]"
# centres of 30 m cells
start_a="364515 5164005" start_b="381015 5145405" destination="387915 5167305"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $min_x $min_y $max_x $max_y -r bilinear -of COG -co COMPRESS=DEFLATE \
  "$dem" "$work/dem.tif" || { echo "FAIL: gdalwarp"; exit 1; }

lon_lat() {
  python3 -I -c '
import sys
from osgeo import osr
osr.UseExceptions()
utm, wgs84 = osr.SpatialReference(), osr.SpatialReference()
utm.ImportFromEPSG(32632)
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
lon, lat, _ = osr.CoordinateTransformation(utm, wgs84).TransformPoint(float(sys.argv[1]), float(sys.argv[2]))
print([lon, lat])
' "$@"
}
starts="[$(lon_lat $start_a), $(lon_lat $start_b)]"
destination_lon_lat=$(lon_lat $destination)

layer() {
  local name=$1 source=$2 ops=$3
  printf '[[layer]]\nname = "%s"\nsource = { kind = "cog", path = "%s" }\n%s\n%s\n' "$name" "$source" "$work_area" "$ops"
}
gray='gray = { min = 0.0, max = 1.0 }'
cost_from_slope='[[layer.op]]
kind = "slope"
[[layer.op]]
kind = "bandmath"
expr = "1 + b0 / 10"
min = 1.0
max = 10.0'
work_area="work_area = { crs = \"EPSG:32632\", region = $region, resolution = 30.0 }"
search="starts = $starts"
cumulative="[[layer.op]]
kind = \"cumulative_cost\"
$search"
{
  layer cost "$work/dem.tif" "$cost_from_slope"
  layer cumulative "$work/dem.tif" "$gray
$cost_from_slope
$cumulative"
  layer walking "$work/dem.tif" "$gray
[[layer.op]]
kind = \"walking_time\"
$search"
  layer path "$work/dem.tif" "$cost_from_slope
[[layer.op]]
kind = \"least_cost_path\"
destination = $destination_lon_lat
$search"
  layer trail "$work/dem.tif" "[[layer.op]]
kind = \"least_cost_path\"
minimize = \"walking_time\"
destination = $destination_lon_lat
$search"
  layer uniform "$work/uniform.tif" "$gray
$cumulative"
  layer thin-river "$work/thin-river.tif" "$gray
$cumulative"
  layer thick-river "$work/thick-river.tif" "$gray
$cumulative"
} >"$work/layers.toml"

# runs a command and prints its wall clock and peak resident memory
measured() {
  python3 -I -c '
import resource, subprocess, sys, time
begin = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
seconds, peak = time.monotonic() - begin, resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"{sys.argv[1]}: {seconds:.2f} s, {peak:.0f} MiB at the peak")
sys.exit(status)
' "$@"
}
export_layer() {
  local name=$1 output=$2 bbox=${3:-$min_x,$min_y,$max_x,$max_y} resolution=${4:-30}
  measured "geoplumb $name at $resolution m to $output" "$geoplumb" run "$work/layers.toml" "$name" --bbox "$bbox" --crs EPSG:32632 \
    --resolution "$resolution" -o "$work/$output" || { echo "FAIL: export of $output"; exit 1; }
}

# geoplumb opens each layer's source at load, so the files made below have to exist first
cp "$work/dem.tif" "$work/uniform.tif"
cp "$work/dem.tif" "$work/thin-river.tif"
cp "$work/dem.tif" "$work/thick-river.tif"
export_layer cost cost.tif || exit 1
python3 -I - "$work" <<'EOF' || { echo "FAIL: test rasters"; exit 1; }
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
source = gdal.Open(f"{work}/cost.tif")
cost = source.GetRasterBand(1).ReadAsArray().astype(float)
rows, columns = cost.shape


def write(name, values):
    dataset = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", columns, rows, 1, gdal.GDT_Float64)
    dataset.SetGeoTransform(source.GetGeoTransform())
    dataset.SetProjection(source.GetProjection())
    dataset.GetRasterBand(1).SetNoDataValue(float("nan"))
    dataset.GetRasterBand(1).WriteArray(values)


write("uniform", numpy.ones_like(cost))
# a river from the north-west corner to the south-east one, whose cells touch at their corners, between the two starts and the destination
diagonal = numpy.arange(rows)
thin = cost.copy()
thin[diagonal, diagonal] = numpy.nan
write("thin-river", thin)
thick = thin.copy()
thick[diagonal[:-1], diagonal[1:]] = numpy.nan
write("thick-river", thick)
EOF

outputs=("cumulative ours.tif" "walking walking.tif" "path path.geojson" "trail trail.geojson" "uniform ours-uniform.tif"
  "thin-river ours-thin.tif" "thick-river ours-thick.tif" "cumulative quadrant.tif 375000,$min_y,$max_x,5155020" "cumulative coarse.tif $min_x,$min_y,$max_x,$max_y 60")
pids=()
for output in "${outputs[@]}"; do
  export_layer $output &
  pids+=($!)
done
for pid in "${pids[@]}"; do wait "$pid" || exit 1; done
export_layer cumulative alone.tif
export_layer walking alone.tif

cat >"$work/grass.sh" <<EOF
set -eu
for name in dem cost uniform thin-river thick-river; do
  r.in.gdal --quiet input=$work/\$name.tif output=\${name/-/_}
done
g.region raster=cost
r.mapcalc --quiet expression="no_friction = 0.0"
starts=${start_a/ /,},${start_b/ /,}
coefficients="walk_coeff=0.72,6,2,-2 slope_factor=-0.2125565616700221"
measured_grass() { python3 -I -c '
import resource, subprocess, sys, time
begin = time.monotonic()
status = subprocess.run(sys.argv[2:]).returncode
print(f"{sys.argv[1]}: {time.monotonic() - begin:.2f} s, {resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024:.0f} MiB at the peak")
sys.exit(status)
' "\$@"; }
measured_grass "r.cost -k" r.cost --quiet -k input=cost output=grass_cost outdir=cost_direction start_coordinates=\$starts memory=1000
pids=()
r.cost --quiet input=cost output=grass_cost_8 start_coordinates=\$starts memory=1000 & pids+=(\$!)
r.cost --quiet -k input=uniform output=grass_uniform start_coordinates=\$starts memory=1000 & pids+=(\$!)
r.cost --quiet input=uniform output=grass_uniform_8 start_coordinates=\$starts memory=1000 & pids+=(\$!)
r.cost --quiet -k input=thin_river output=grass_thin start_coordinates=\$starts memory=1000 & pids+=(\$!)
for pid in "\${pids[@]}"; do wait "\$pid"; done
pids=()
r.cost --quiet -k input=thick_river output=grass_thick start_coordinates=\$starts memory=1000 & pids+=(\$!)
r.walk --quiet -k elevation=dem friction=no_friction output=grass_walking outdir=walking_direction start_coordinates=\$starts memory=1000 \$coefficients & pids+=(\$!)
r.walk --quiet -k elevation=dem friction=no_friction output=grass_walking_default start_coordinates=\$starts memory=1000 & pids+=(\$!)
for pid in "\${pids[@]}"; do wait "\$pid"; done
r.path --quiet input=cost_direction vector_path=grass_path start_coordinates=${destination/ /,}
r.path --quiet input=walking_direction vector_path=grass_trail start_coordinates=${destination/ /,}
for name in grass_path grass_trail; do v.out.ascii --quiet input=\$name type=line format=standard output=$work/\$name.txt; done
for name in grass_cost grass_cost_8 grass_uniform grass_uniform_8 grass_thin grass_thick grass_walking grass_walking_default; do
  r.out.gdal --quiet -c input=\$name output=$work/\$name.tif format=GTiff type=Float64 nodata=-1
done
EOF
grass --tmp-project "$work/cost.tif" --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 || { tail -20 "$work/grass.log"; echo "FAIL: grass"; exit 1; }
grep 'at the peak' "$work/grass.log"

python3 -I - "$work" "$start_a $start_b" "$destination" <<'EOF'
import json
import math
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
starts = numpy.array(sys.argv[2].split(), dtype=float).reshape(2, 2)
destination = tuple(map(float, sys.argv[3].split()))
CELL, WEST, NORTH = 30.0, 360000.0, 5170020.0
# both tools add up the same step costs in f64 in another order, and a sum of a thousand steps rounds to within 1e-12
SAME_SUM = 1e-9
# with moves at 0, 26.57 and 45 degrees the worst direction is halfway to the first long move, 1 / cos(13.28 degrees)
LONGEST_DETOUR_16 = 1.0 / math.cos(math.atan(0.5) / 2) - 1
failures = []


def base(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(float)
    nodata = band.GetNoDataValue()
    if nodata is not None and not math.isnan(nodata):
        values[values == nodata] = numpy.nan
    return values


def check(name, passed, detail):
    print(f"{'ok' if passed else 'FAIL'}: {name}: {detail}")
    if not passed:
        failures.append(name)


def compare(name, ours, theirs):
    same_cells = numpy.isfinite(ours) == numpy.isfinite(theirs)
    both = numpy.isfinite(ours) & numpy.isfinite(theirs) & (theirs > 0)
    difference = numpy.abs(ours[both] / theirs[both] - 1)
    check(
        name,
        same_cells.all() and both.sum() > 100_000 and difference.max() < SAME_SUM,
        f"{both.sum()} cells, largest relative difference {difference.max():.2e}, mean {difference.mean():.2e}, "
        f"{(~same_cells).sum()} cells with a value in one only",
    )


cost, dem = base("cost"), base("dem")
ours = base("ours")
# r.cost measures distance in cells
grass_cost = base("grass_cost") * CELL
compare("cumulative_cost against r.cost -k", ours, grass_cost)
walking = base("walking")
compare("walking_time against r.walk -k with 5 km/h, 10 minutes per 300 m and 12 degrees unrounded", walking, base("grass_walking"))
default = base("grass_walking_default")
reached = default > 0
print(f"walking_time against r.walk -k with its rounded defaults: largest relative difference {numpy.abs(walking[reached] / default[reached] - 1).max():.2e}")

quadrant = base("quadrant")
expected = ours[500:, 500:]
check("a quadrant exported alone equals the whole", numpy.array_equal(quadrant, expected, equal_nan=True), f"{quadrant.shape} cells")

rows, columns = numpy.indices(cost.shape)
x, y = WEST + (columns + 0.5) * CELL, NORTH - (rows + 0.5) * CELL
straight = numpy.min([numpy.hypot(x - start[0], y - start[1]) for start in starts], axis=0)
away = straight > 0
detour = lambda values: values[away] / straight[away] - 1
uniform, uniform_8 = base("ours-uniform"), base("grass_uniform_8") * CELL
compare("cumulative_cost of a uniform cost against r.cost -k", uniform, base("grass_uniform") * CELL)
check(
    "distance over a uniform cost",
    detour(uniform).min() > -1e-9 and detour(uniform).max() <= LONGEST_DETOUR_16 + 1e-9,
    f"over the straight line by {100 * detour(uniform).mean():.2f}% on average and {100 * detour(uniform).max():.2f}% at most",
)
print(f"r.cost with 8 moves is over it by {100 * detour(uniform_8).mean():.2f}% on average and {100 * detour(uniform_8).max():.2f}% at most")
cost_8 = base("grass_cost_8") * CELL
reached = grass_cost > 0
extra = cost_8[reached] / grass_cost[reached] - 1
print(f"over the slope cost 8 moves cost {100 * extra.mean():.2f}% more than 16 on average and {100 * extra.max():.2f}% at most")
coarse = base("coarse")
at_coarse = ours.reshape(500, 2, 500, 2).mean(axis=(1, 3))
far = numpy.isfinite(coarse) & numpy.isfinite(at_coarse) & (at_coarse > numpy.nanpercentile(at_coarse, 10))
change = numpy.abs(coarse[far] / at_coarse[far] - 1)
print(f"cumulative_cost computed at 60 m differs from the 30 m one by {100 * numpy.median(change):.2f}% in the median cell and {100 * numpy.percentile(change, 99):.2f}% in the 99th percentile")

compare("a river two cells thick, no way across, against r.cost -k", base("ours-thick"), base("grass_thick") * CELL)
thin, grass_thin = base("ours-thin"), base("grass_thin")
crossed = numpy.isfinite(grass_thin) & (columns > rows)
start_sides = {column > row for column, row in ((int((start[0] - WEST) // CELL), int((NORTH - start[1]) // CELL)) for start in starts)}
check(
    "a river of cells that touch at their corners",
    start_sides == {False} and crossed.sum() > 100_000 and not numpy.isfinite(thin[columns >= rows]).any()
    # slope is nodata on the outermost cells, so there the two agree on no value
    and numpy.array_equal(numpy.isfinite(thin[columns < rows]), numpy.isfinite(grass_thin[columns < rows])),
    f"r.cost -k crosses it to {crossed.sum()} cells, cumulative_cost to {numpy.isfinite(thin[columns > rows]).sum()}",
)


def cost_of_move(row, column, row_step, column_step):
    cells = [(row, column), (row + row_step, column + column_step)]
    if abs(row_step) == 2:
        cells += [(row + row_step // 2, column), (row + row_step // 2, column + column_step)]
    if abs(column_step) == 2:
        cells += [(row, column + column_step // 2), (row + row_step, column + column_step // 2)]
    return sum(cost[cell] for cell in cells) / len(cells) * math.hypot(row_step, column_step) * CELL


def seconds_of_move(row, column, row_step, column_step):
    distance = math.hypot(row_step, column_step) * CELL
    climb = float(dem[row + row_step, column + column_step]) - float(dem[row, column])
    if climb >= 0:
        return distance * 0.72 + 6 * climb
    steep = -climb / distance > math.tan(math.radians(12))
    return distance * 0.72 + (2 if steep else -2) * -climb


def total(vertices, move):
    cells = [(int((NORTH - y) // CELL), int((x - WEST) // CELL)) for x, y in vertices]
    # r.path leaves out the vertices inside a straight run
    result = 0.0
    for (row, column), (next_row, next_column) in zip(cells, cells[1:]):
        steps = math.gcd(next_row - row, next_column - column)
        row_step, column_step = (next_row - row) // steps, (next_column - column) // steps
        assert max(abs(row_step), abs(column_step)) <= 2, (row_step, column_step)
        for step in range(steps):
            result += move(row + step * row_step, column + step * column_step, row_step, column_step)
    return result


for name, property_name, theirs_name, accumulated, move in [
    ("path", "cost", "grass_path", grass_cost, cost_of_move),
    ("trail", "walking_time", "grass_trail", base("grass_walking"), seconds_of_move),
]:
    features = json.load(open(f"{work}/{name}.geojson"))["features"]
    line = features[0]["geometry"]
    vertices = line["coordinates"]
    stated = features[0]["properties"][property_name]
    ends = tuple(vertices[0]) in {tuple(start) for start in starts} and tuple(vertices[-1]) == destination
    added_up = total(vertices, move)
    lines = [text.split() for text in open(f"{work}/{theirs_name}.txt")]
    first = next(index for index, words in enumerate(lines) if words and words[0] == "L")
    theirs = [(float(words[0]), float(words[1])) for words in lines[first + 1 : first + 1 + int(lines[first][1])]]
    # r.path starts at the destination
    theirs_total = total(theirs[::-1], move)
    grass_value = accumulated[int((NORTH - destination[1]) // CELL), int((destination[0] - WEST) // CELL)]
    check(
        f"{name}, one line from a start to the destination",
        len(features) == 1 and line["type"] == "LineString" and ends,
        f"{len(vertices)} vertices",
    )
    check(
        f"{property_name} of {name}",
        max(abs(value / stated - 1) for value in (added_up, theirs_total, grass_value)) < SAME_SUM,
        f"property {stated:.6f}, added up along the line {added_up:.6f}, along r.path's {theirs_total:.6f}, grass at the destination {grass_value:.6f}",
    )
print(f"RESULT least cost over 1000 by 1000 cells of the alps: {'PASS' if not failures else 'FAIL ' + ', '.join(failures)}")
sys.exit(1 if failures else 0)
EOF
status=$?
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
