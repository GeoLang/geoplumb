#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/flood-depth.sh
# needs GRASS 8.4 beside GDAL
# copernicus glo-30 warped to a 1000 x 1000 cut of utm 32n at 30 m. flood_depth layers at two water levels from two
# points, one from both points and one at 800 m from a bank at 796 m, against r.lake. height_above_drainage against heights traced in numpy along
# geoplumb's flow_direction to its stream_order cells, and along r.watershed's directions to its streams.
# thresholds, fixed before the first run except for the bank flood and its overview, added later:
# flood_depth and r.lake flood the same cells, both use eight neighbours. r.lake ignores water in the last column of
# its region, so the region is one empty column wider than the dem, and the cells it misses without that are printed
# depths differ by at most 2^-13 m, one float32 step at 1024 to 2048 m, since r.lake reads the level as float32
# each flood covers between 0.1% and 90% of the dem, and four neighbours reach fewer cells in at least one, so the
# comparison depends on the neighbour rule
# the four quadrant exports of a flood equal its whole export in every cell
# the 60 m overview of the bank's export has no flooded cell, since its cell there is above the level
# a point above the water level fails the export and the message has its coordinates
# height_above_drainage equals the traced heights in every cell, nodata included, both are float64 differences
# the median difference to the heights along r.watershed's directions is at most 4 m, the vertical accuracy
# copernicus states for glo-30, since r.watershed leaves a depression at another cell than geoplumb's cut
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"
west=360000 south=5140020 east=390000 north=5170020
stream_area=1000000

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $west $south $east $north -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/dem.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }

# cell centers of two valleys of the cut that are not connected below 1000 m, and of a bank whose 60 m cell is at 809 m,
# so the overview of its export has no flood
declare -A x=([east]=389715 [west]=362025 [bank]=384645) y=([east]=5168745 [west]=5167965 [bank]=5168535) point=()
for side in east west bank; do
  read -r lon lat < <(python3 -I -c '
import sys
from osgeo import osr
osr.UseExceptions()
wgs84, utm = osr.SpatialReference(), osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
utm.ImportFromEPSG(32632)
lon, lat, _ = osr.CoordinateTransformation(utm, wgs84).TransformPoint(*map(float, sys.argv[1:]))
print(repr(lon), repr(lat))
' "${x[$side]}" "${y[$side]}")
  point[$side]="[$lon, $lat]"
done
point[both]="${point[east]}, ${point[west]}"

flood_layer() {
  cat <<EOF
[[layer]]
name = "$1"
source = { kind = "cog", path = "$work/dem.tif" }
gray = { min = 0.0, max = 500.0 }

[[layer.op]]
kind = "flood_depth"
water_level = $2
starting_points = [$3]

EOF
}
drainage_layer() {
  cat <<EOF
[[layer]]
name = "$1"
source = { kind = "cog", path = "$work/dem.tif" }
gray = { min = 0.0, max = 500.0 }
work_area = { crs = "EPSG:32632", region = [$west.0, $south.0, $east.0, $north.0], resolution = 30.0 }

[[layer.op]]
kind = "$1"
$2

EOF
}
{
  for level in 1000.0 1200.3; do
    for side in east west; do flood_layer "$side-$level" $level "${point[$side]}"; done
  done
  flood_layer bank-800.0 800.0 "${point[bank]}"
  flood_layer both-1000.0 1000.0 "${point[both]}"
  flood_layer dry 700.0 "${point[east]}"
  drainage_layer flow_direction ""
  drainage_layer stream_order "threshold = $stream_area.0"
  drainage_layer height_above_drainage "threshold = $stream_area.0"
} >"$work/layers.toml"

export_layer() {
  python3 -I - "$geoplumb" run "$work/layers.toml" "$1" --bbox "$2" --crs EPSG:32632 --resolution 30 -o "$work/$3.tif" <<'EOF'
import resource
import subprocess
import sys
import time

start = time.monotonic()
status = subprocess.run(sys.argv[1:]).returncode
seconds = time.monotonic() - start
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"{sys.argv[4]}: {seconds:.2f} s, {peak:.0f} MiB peak")
sys.exit(status)
EOF
}
whole="$west,$south,$east,$north"
for layer in {east,west}-{1000.0,1200.3} bank-800.0 both-1000.0 flow_direction stream_order height_above_drainage; do
  export_layer "$layer" "$whole" "$layer" || { echo "FAIL: $layer export"; exit 1; }
done
middle_x=$((west + 15000)) middle_y=$((south + 15000))
export_layer east-1200.3 "$west,$middle_y,$middle_x,$north" quadrant-0-0 || exit 1
export_layer east-1200.3 "$middle_x,$middle_y,$east,$north" quadrant-0-1 || exit 1
export_layer east-1200.3 "$west,$south,$middle_x,$middle_y" quadrant-1-0 || exit 1
export_layer east-1200.3 "$middle_x,$south,$east,$middle_y" quadrant-1-1 || exit 1
if export_layer dry "$whole" dry >"$work/dry.txt" 2>&1; then echo "FAIL: a point above the water level gave a flood"; exit 1; fi
grep "starting point" "$work/dry.txt" || { echo "FAIL: the error does not name the point"; cat "$work/dry.txt"; exit 1; }

cat >"$work/grass.sh" <<EOF
set -euo pipefail
r.in.gdal --quiet input=$work/dem.tif output=dem
write() { r.out.gdal --quiet -c input=\$1 output=$work/\$1.tif format=GTiff type=\$2 nodata=-9999; }
g.region raster=dem
r.lake --quiet elevation=dem water_level=1200.3 lake=narrow coordinates=${x[east]},${y[east]}
write narrow Float32
r.watershed --quiet -s elevation=dem accumulation=accumulation drainage=drainage
write accumulation Float64
write drainage Int16
g.region raster=dem e=e+30
for level in 1000.0 1200.3; do
  r.lake --quiet elevation=dem water_level=\$level lake=lake_east_\$level coordinates=${x[east]},${y[east]}
  r.lake --quiet elevation=dem water_level=\$level lake=lake_west_\$level coordinates=${x[west]},${y[west]}
done
r.lake --quiet elevation=dem water_level=800.0 lake=lake_bank_800.0 coordinates=${x[bank]},${y[bank]}
echo "${x[east]}|${y[east]}|1
${x[west]}|${y[west]}|1" | r.in.xyz --quiet input=- output=seeds method=max
r.lake --quiet elevation=dem water_level=1000.0 lake=lake_both_1000.0 seed=seeds
for lake in lake_{east,west}_{1000.0,1200.3} lake_bank_800.0 lake_both_1000.0; do write \$lake Float32; done
EOF
grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 || { echo "FAIL: grass"; tail -20 "$work/grass.log"; exit 1; }

python3 -I - "$work" $stream_area <<'EOF'
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, stream_area = sys.argv[1], float(sys.argv[2])
SIDE = 1000
DEPTH_TOLERANCE = 2.0**-13
failures = []


def cells(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(float)
    nodata = band.GetNoDataValue()
    if nodata is not None:
        values[values == nodata] = numpy.nan
    if dataset.GetGeoTransform() != (360000.0, 30.0, 0.0, 5170020.0, 0.0, -30.0):
        failures.append(f"{name} is on the grid {dataset.GetGeoTransform()}")
    return values


def check(name, passed, measured):
    print(f"RESULT {name}: {measured} {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(name)


def connected_by_sides(below, starts):
    flooded = numpy.zeros_like(below)
    pending = [start for start in starts if below[start]]
    for start in pending:
        flooded[start] = True
    while pending:
        row, column = pending.pop()
        for cell in ((row - 1, column), (row + 1, column), (row, column - 1), (row, column + 1)):
            if 0 <= cell[0] < SIDE and 0 <= cell[1] < SIDE and below[cell] and not flooded[cell]:
                flooded[cell] = True
                pending.append(cell)
    return flooded


dem = cells("dem")
STARTS = {"bank": [(49, 821)], "east": [(42, 990)], "west": [(68, 67)], "both": [(42, 990), (68, 67)]}
fewer_by_sides = 0
for side, level in [("east", "1000.0"), ("west", "1000.0"), ("east", "1200.3"), ("west", "1200.3"), ("bank", "800.0"), ("both", "1000.0")]:
    ours, theirs = cells(f"{side}-{level}"), cells(f"lake_{side}_{level}")
    padding, theirs = theirs[:, SIDE:], theirs[:, :SIDE]
    wet, wet_theirs = numpy.isfinite(ours), numpy.isfinite(theirs)
    differing = int((wet != wet_theirs).sum())
    common = wet & wet_theirs
    largest = float(numpy.abs(ours - theirs)[common].max())
    by_sides = int(connected_by_sides(dem < float(level), STARTS[side]).sum())
    fewer_by_sides += by_sides < wet.sum()
    share = wet.mean()
    passed = differing == 0 and largest <= DEPTH_TOLERANCE and 0.001 < share < 0.9 and not numpy.isfinite(padding).any()
    check(
        f"flood_depth from {side} at {level} m against r.lake",
        passed and ours.shape == (SIDE, SIDE),
        f"{int(wet.sum())} and {int(wet_theirs.sum())} flooded cells, {differing} differ, largest depth difference {largest:.2e} m, deepest {numpy.nanmax(ours):.2f} m, four neighbours reach {by_sides}",
    )
check("neighbour rule", fewer_by_sides > 0, f"four neighbours reach fewer cells in {fewer_by_sides} of 6 floods")

bank = gdal.Open(f"{work}/bank-800.0.tif")
overview = bank.GetRasterBand(1).GetOverview(0)
overview_wet = -1 if overview is None else int(numpy.isfinite(overview.ReadAsArray()).sum())
check("flood_depth from a bank that is above the level at 60 m", overview_wet == 0, f"{overview_wet} flooded cells in the overview of its export")

whole = cells("east-1200.3")
narrow = cells("narrow")
print(f"r.lake without the extra column floods {int(numpy.isfinite(narrow).sum())} cells against {int(numpy.isfinite(whole).sum())}")
half = SIDE // 2
quadrants = numpy.block([[gdal.Open(f"{work}/quadrant-{row}-{column}.tif").ReadAsArray() for column in (0, 1)] for row in (0, 1)])
check("flood_depth in four exports", numpy.array_equal(quadrants, gdal.Open(f"{work}/east-1200.3.tif").ReadAsArray(), equal_nan=True), "compared with the whole export")


def heights_along(directions, steps, streams):
    downstream = numpy.arange(SIDE * SIDE).reshape(SIDE, SIDE)
    for code, (row_step, column_step) in steps.items():
        rows, columns = numpy.nonzero((directions == code) & ~streams)
        rows_below, columns_below = rows + row_step, columns + column_step
        inside = (rows_below >= 0) & (rows_below < SIDE) & (columns_below >= 0) & (columns_below < SIDE)
        downstream[rows[inside], columns[inside]] = rows_below[inside] * SIDE + columns_below[inside]
    downstream = downstream.ravel()
    while True:
        further = downstream[downstream]
        if numpy.array_equal(further, downstream):
            break
        downstream = further
    heights = dem.ravel() - dem.ravel()[downstream]
    heights[~streams.ravel()[downstream]] = numpy.nan
    return heights.reshape(SIDE, SIDE)


ESRI = {1: (0, 1), 2: (1, 1), 4: (1, 0), 8: (1, -1), 16: (0, -1), 32: (-1, -1), 64: (-1, 0), 128: (-1, 1)}
# r.watershed counts 45 degree steps counterclockwise from 1 for north-east, negative where the flow leaves the region
GRASS = {1: (-1, 1), 2: (-1, 0), 3: (-1, -1), 4: (0, -1), 5: (1, -1), 6: (1, 0), 7: (1, 1), 8: (0, 1)}
ours = cells("height_above_drainage")
traced = heights_along(cells("flow_direction"), ESRI, numpy.isfinite(cells("stream_order")))
different = int(((ours != traced) & ~(numpy.isnan(ours) & numpy.isnan(traced))).sum())
reached = numpy.isfinite(ours)
check(
    "height_above_drainage against heights traced from flow_direction and stream_order",
    different == 0 and 0.5 < reached.mean(),
    f"{different} of {SIDE * SIDE} cells differ, {int(reached.sum())} reach a stream, {int((ours < 0).sum())} are below it, lowest {numpy.nanmin(ours):.2f} m, median {numpy.nanmedian(ours):.2f} m",
)
theirs = heights_along(numpy.abs(cells("drainage")), GRASS, numpy.abs(cells("accumulation")) * 900.0 >= stream_area)
both = reached & numpy.isfinite(theirs)
difference = numpy.abs(ours - theirs)[both]
check(
    "height_above_drainage against r.watershed's directions",
    numpy.median(difference) <= 4.0 and both.mean() > 0.5,
    f"{int(both.sum())} cells in both, {int((reached & ~both).sum())} in ours only, {int((numpy.isfinite(theirs) & ~both).sum())} in theirs only, median difference {numpy.median(difference):.3f} m, 90th percentile {numpy.percentile(difference, 90):.2f} m, equal in {100 * (difference == 0).mean():.1f}%",
)
for failure in failures:
    print("FAIL:", failure)
sys.exit(1 if failures else 0)
EOF
status=$?
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
