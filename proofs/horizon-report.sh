#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/horizon-report.sh
# needs GRASS 8.4 or later
# copernicus glo-30 warped to utm 32n at 30 m, 1000 by 1000 cells around 7.65 e 46.645 n, horizon_report at 40 points,
# ten of them in the lowest and ten on the steepest tenth of the ground, on 21 march and 21 december 2026
# limits, set before the comparison they are for:
# r.horizon takes the height of the nearest cell and geoplumb interpolates between two, so they are up to half a cell
# apart sideways. on a crest that falls 1 m for each 2 m that is 7 m, 0.4 degrees at 1 km. where r.horizon's horizon is
# over 1 km away the mean difference is within 0.1 degrees and 95% of the directions are within 0.5. over all directions,
# also with a horizon a few cells away, the mean is within 0.5
# numpy follows the same rays with interpolated heights and north from osr: 95% within 0.1 degrees. where geoplumb and
# r.horizon are over 1 degree apart these rays are nearer geoplumb on 90%
# numpy that samples as r.horizon does is within 0.2 degrees of r.horizon on 95% of the directions
# the first and last sun of a date against numpy with the sun of meeus chapter 25 at each half minute: 95% within
# 2 minutes, since geoplumb keeps the declination of noon all day, up to 0.1 degrees off at an equinox
# the sun hours of the year at 40 points of a cut of 120 by 120 cells: numpy with interpolated heights is within 0.5% of
# geoplumb and 95% of the 480 months are within 0.1 hours a day, and numpy that samples as r.sun does is within 1% and
# 0.2 hours a day of r.sun's insolation time summed over 365 days
# the reach in the report: in numpy no direction the report counts as closed changes when all ground of the wide dem up
# to the highest cell of the cut is put around the cut, and the number of open directions is within 2 of numpy's
# three differences to GRASS are printed without a limit, since the two tools take the ground between cells differently:
# 95% of all directions: r.horizon takes the height of the nearest cell once per cell length, which moves a horizon a
# few cells away by up to 28 degrees. against finer ground geoplumb is the nearer one
# the hours of the year: r.sun also counts no sun while the averaged slope of the cell faces away, and geoplumb leaves
# that out. cells are lower than the ridges inside them, so both have too much sun, and the averaged slope makes up for a
# part of it. r.sun's total is the nearer one: against ground of three to five times finer cells geoplumb has 2% too much
# and sampling as r.sun does 0.8%
# 95% of the months: each tool is about 1 hour a day off the finer ground
# the limits above test the search on interpolated cells, and not how well cells stand for the ground
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

min_x=381810 min_y=5152080 max_x=411810 max_y=5182080
cut_west=396000 cut_north=5168010 cut_side=3600
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $((min_x - 60)) $((min_y - 60)) $((max_x + 60)) $((max_y + 60)) -r bilinear -ot Float32 \
  "$dem" "$work/wide.tif" || { echo "FAIL: gdalwarp"; exit 1; }
gdal_translate -q -srcwin 2 2 1000 1000 -of COG -co COMPRESS=DEFLATE "$work/wide.tif" "$work/dem.tif" || { echo "FAIL: gdal_translate"; exit 1; }

cat >"$work/points.py" <<'PYTHON'
import sys

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work, min_x, max_y, cut_west, cut_north, cut_side = sys.argv[1], *map(int, sys.argv[2:])
heights = gdal.Open(f"{work}/dem.tif").ReadAsArray().astype(float)
utm, wgs84 = osr.SpatialReference(), osr.SpatialReference()
utm.ImportFromEPSG(32632)
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
to_degrees = osr.CoordinateTransformation(utm, wgs84)
random = numpy.random.default_rng(11)
down, right = numpy.gradient(heights, 30)
steepness = numpy.hypot(down, right)
inside = numpy.zeros(heights.shape, bool)
inside[10:-10, 10:-10] = True
groups = [(heights <= numpy.percentile(heights, 10), 10), (steepness >= numpy.percentile(steepness, 90), 10), (inside, 20)]
whole = numpy.concatenate([random.choice(numpy.argwhere(group & inside), count, replace=False) for group, count in groups])
top, left = (max_y - cut_north) // 30, (cut_west - min_x) // 30
cells = cut_side // 30
in_cut = numpy.stack([random.integers(top + 3, top + cells - 3, 40), random.integers(left + 3, left + cells - 3, 40)], axis=1)
layers = []
for name, places, region in [
        ("whole", whole, [min_x, max_y - 30000, min_x + 30000, max_y]),
        ("cut", in_cut, [cut_west, cut_north - cut_side, cut_west + cut_side, cut_north])]:
    with open(f"{work}/{name}.txt", "w") as file:
        for number, (row, column) in enumerate(places):
            x, y = min_x + 30 * (column + 0.5), max_y - 30 * (row + 0.5)
            longitude, latitude, _ = to_degrees.TransformPoint(float(x), float(y))
            date = ["2026-12-21", "2026-03-21"][number % 2]
            file.write(f"{row} {column} {x} {y} {longitude!r} {latitude!r} {date}\n")
            layers.append(f'''[[layer]]
name = "{name}{number}"
source = {{ kind = "cog", path = "{work}/dem.tif" }}
work_area = {{ crs = "EPSG:32632", region = {[float(edge) for edge in region]}, resolution = 30.0 }}

[[layer.op]]
kind = "horizon_report"
point = [{longitude!r}, {latitude!r}]
date = "{date}"
''')
open(f"{work}/layers.toml", "w").write("\n".join(layers))
PYTHON
python3 -I "$work/points.py" "$work" $min_x $max_y $cut_west $cut_north $cut_side || { echo "FAIL: points"; exit 1; }

run_layer() {
  "$geoplumb" run "$work/layers.toml" "$1" --bbox "$2" --crs EPSG:32632 --resolution 30 -o "$work/$1.geojson" >"$work/$1.log" 2>&1 \
    || { echo "FAIL: $1"; cat "$work/$1.log"; exit 1; }
}
started=$(date +%s.%N)
for number in $(seq 0 39); do run_layer "whole$number" "$min_x,$min_y,$max_x,$max_y"; done
python3 -I - "$geoplumb" run "$work/layers.toml" whole0 --bbox "$min_x,$min_y,$max_x,$max_y" --crs EPSG:32632 --resolution 30 -o "$work/timed.geojson" <<'PYTHON'
import resource
import subprocess
import sys
import time

started = time.monotonic()
subprocess.run(sys.argv[1:], check=True)
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"one report on 1000 by 1000 cells in {time.monotonic() - started:.1f} s, {usage.ru_utime:.1f} s of cpu, peak {usage.ru_maxrss / 1024:.0f} MiB")
PYTHON
for number in $(seq 0 39); do
  run_layer "cut$number" "$cut_west,$((cut_north - cut_side)),$((cut_west + cut_side)),$cut_north"
done

cat >"$work/r.horizon.sh" <<'GRASS'
set -e
work=$1
r.in.gdal --quiet input="$work/dem.tif" output=dem
g.region raster=dem
while read -r row column x y rest; do
  r.horizon --quiet -d -c -l elevation=dem direction=0 step=1 coordinates="$x,$y" >"$work/r.horizon-$row-$column.csv"
done <"$work/whole.txt"
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/r.horizon.sh" "$work" 2>"$work/r.horizon.log" \
  || { cat "$work/r.horizon.log"; echo "FAIL: r.horizon"; exit 1; } &
horizon_job=$!

cat >"$work/r.sun.sh" <<'GRASS'
set -e
work=$1 months=$2 west=$3 south=$4 east=$5 north=$6
r.in.gdal --quiet input="$work/wide.tif" output=dem
# r.slope.aspect leaves the outer ring null, and a sunbeam that reaches a null cell ends r.sun's shadow test
g.region raster=dem w=$((west - 60)) s=$((south - 60)) e=$((east + 60)) n=$((north + 60))
r.slope.aspect --quiet elevation=dem slope=slope aspect=aspect
g.region w="$west" s="$south" e="$east" n="$north"
for month in $months; do
  first=$((10#$(date -d "2026-$month-01" +%j)))
  last=$((first + $(date -d "2026-$month-01 +1 month -1 day" +%-d) - 1))
  hours=""
  for day in $(seq "$first" "$last"); do
    r.sun --quiet elevation=dem slope=slope aspect=aspect day="$day" linke_value=3 albedo_value=0.2 step=0.1 nprocs=1 insol_time="hours$day"
    hours="$hours,hours$day"
  done
  r.series --quiet input="${hours#,}" output=month method=sum --overwrite
  r.out.gdal --quiet -c input=month output="$work/r.sun-$month.tif" format=GTiff type=Float64 nodata=-9999 --overwrite
done
GRASS
jobs_of_months=()
for months in "01 05 09" "02 06 10" "03 07 11" "04 08 12"; do
  grass --tmp-project EPSG:32632 --exec bash "$work/r.sun.sh" "$work" "$months" $cut_west $((cut_north - cut_side)) $((cut_west + cut_side)) $cut_north \
    2>"$work/r.sun-${months%% *}.log" &
  jobs_of_months+=($!)
done
wait $horizon_job || exit 1
for job in "${jobs_of_months[@]}"; do wait "$job" || { cat "$work"/r.sun-*.log; echo "FAIL: r.sun"; exit 1; }; done

cat >"$work/compare.py" <<'PYTHON'
import csv
import json
import sys
from datetime import datetime, timedelta, timezone

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work, top, left, cells = sys.argv[1], *map(int, sys.argv[2:])
heights = gdal.Open(f"{work}/dem.tif").ReadAsArray().astype(float)
earth = 6371000.0
failures = []


def at_most(label, value, limit, unit):
    passes = value <= limit
    print(f"  {label}: {value:.3f} {unit}, limit {limit} {unit}{'' if passes else ' FAIL'}")
    if not passes:
        failures.append(label)


def without_limit(label, value, unit):
    print(f"  {label}: {value:.3f} {unit}, no limit, the reason is in the header")


def places(name):
    lines = [line.split() for line in open(f"{work}/{name}.txt")]
    return [(int(row), int(column), float(x), float(y), float(longitude), float(latitude), date) for row, column, x, y, longitude, latitude, date in lines]


def report(name):
    return json.load(open(f"{work}/{name}.geojson"))["features"][0]["properties"]


wgs84, utm = osr.SpatialReference(), osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
utm.ImportFromEPSG(32632)
to_utm = osr.CoordinateTransformation(wgs84, utm)


def grid_steps(place, azimuths):
    # rows and columns for one metre on the wgs84 ellipsoid in each compass direction
    _, _, x, y, longitude, latitude, _ = place
    phi = numpy.radians(latitude)
    bend = 1 - 0.00669437999014 * numpy.sin(phi) ** 2
    along_meridian, along_parallel = 6378137 * (1 - 0.00669437999014) / bend**1.5, 6378137 / bend**0.5 * numpy.cos(phi)
    axes = [numpy.array(to_utm.TransformPoint(longitude + east, latitude + north)[:2]) - (x, y)
            for east, north in [(numpy.degrees(100 / along_parallel), 0), (0, numpy.degrees(100 / along_meridian))]]
    metres = numpy.outer(numpy.sin(azimuths), axes[0] / 100) + numpy.outer(numpy.cos(azimuths), axes[1] / 100)
    return -metres[:, 1] / 30, metres[:, 0] / 30


close_and_far = numpy.concatenate([[0.01, 0.1, 1], numpy.arange(1, 40 * 16) * 30 / 16, numpy.arange(40 * 4, 1415 * 4) * 7.5])
each_cell_length = numpy.arange(1, 1415) * 30


def steepest_rise(ground, place, azimuths, interpolated=True, true_north=True):
    # of the tangent to the ground in each direction, and the metres to the end of the ground
    row, column = place[0], place[1]
    along = close_and_far if interpolated else each_cell_length
    rows, columns = grid_steps(place, azimuths) if true_north else (-numpy.cos(azimuths) / 30, numpy.sin(azimuths) / 30)
    rows, columns = row + numpy.outer(rows, along), column + numpy.outer(columns, along)
    last_row, last_column = ground.shape[0] - 1, ground.shape[1] - 1
    inside = (rows >= 0) & (columns >= 0) & (rows <= last_row) & (columns <= last_column)
    rows, columns = numpy.where(inside, rows, 0), numpy.where(inside, columns, 0)
    if interpolated:
        above, west = numpy.minimum(rows.astype(int), last_row - 1), numpy.minimum(columns.astype(int), last_column - 1)
        y, x = rows - above, columns - west
        height = ((ground[above, west] * (1 - x) + ground[above, west + 1] * x) * (1 - y)
                  + (ground[above + 1, west] * (1 - x) + ground[above + 1, west + 1] * x) * y)
        metres = numpy.broadcast_to(along, height.shape)
    else:
        above, west = (rows + 0.5).astype(int), (columns + 0.5).astype(int)
        height = ground[above, west]
        metres = 30 * numpy.hypot(above - row, west - column)
    with numpy.errstate(divide="ignore", invalid="ignore"):
        rise = (height - ground[row, column] - metres**2 / (2 * earth)) / metres
    rise[~inside | (metres == 0)] = -numpy.inf
    return rise.max(axis=1), (inside * along).max(axis=1)


def horizon_degrees(ground, place, azimuths, interpolated=True):
    rise, end = steepest_rise(ground, place, azimuths, interpolated)
    return numpy.degrees(numpy.arctan(numpy.maximum(rise, 0))), end


# steps of 0.2 degrees
fine = numpy.radians(numpy.arange(1800) / 5)


def fine_rise(ground, place, interpolated=True, true_north=True):
    return numpy.concatenate([steepest_rise(ground, place, part, interpolated, true_north)[0] for part in numpy.array_split(fine, 9)])


def toward(rises, azimuths):
    return rises[numpy.round(numpy.degrees(azimuths) * 5).astype(int) % 1800]


def sun_at(moment, longitude, latitude):
    # meeus, astronomical algorithms, chapters 12, 22 and 25, without refraction
    days = (moment - datetime(2000, 1, 1, 12, tzinfo=timezone.utc)).total_seconds() / 86400
    century = days / 36525
    anomaly = numpy.radians(357.52911 + 35999.05029 * century - 0.0001537 * century**2)
    center = ((1.914602 - 0.004817 * century) * numpy.sin(anomaly) + 0.019993 * numpy.sin(2 * anomaly) + 0.000289 * numpy.sin(3 * anomaly))
    node = numpy.radians(125.04 - 1934.136 * century)
    ecliptic = numpy.radians(280.46646 + 36000.76983 * century + 0.0003032 * century**2 + center - 0.00569 - 0.00478 * numpy.sin(node))
    obliquity = numpy.radians(23.439291 - 0.0130042 * century + 0.00256 * numpy.cos(node))
    declination = numpy.arcsin(numpy.sin(obliquity) * numpy.sin(ecliptic))
    ascension = numpy.arctan2(numpy.cos(obliquity) * numpy.sin(ecliptic), numpy.cos(ecliptic))
    angle = numpy.radians(280.46061837 + 360.98564736629 * days + longitude) - ascension
    phi = numpy.radians(latitude)
    up = numpy.sin(phi) * numpy.sin(declination) + numpy.cos(phi) * numpy.cos(declination) * numpy.cos(angle)
    east = -numpy.cos(declination) * numpy.sin(angle)
    north = numpy.cos(phi) * numpy.sin(declination) - numpy.sin(phi) * numpy.cos(declination) * numpy.cos(angle)
    return numpy.arctan2(east, north), up / numpy.hypot(east, north)


degrees = numpy.radians(numpy.arange(360))
ours, r_horizon, far, rays, nearest_rays = [], [], [], [], []
first_and_last, sun_hours = [], []
for number, place in enumerate(places("whole")):
    result = report(f"whole{number}")
    ours.append(result["horizon_degrees"])
    lines = [line for line in csv.reader(open(f"{work}/r.horizon-{place[0]}-{place[1]}.csv")) if line[0][:1].isdigit()]
    by_azimuth = {round(float(azimuth)) % 360: (float(height), float(metres)) for azimuth, height, metres in lines}
    if len(by_azimuth) != 360:
        sys.exit(f"FAIL: r.horizon gave {len(by_azimuth)} directions")
    r_horizon.append([by_azimuth[azimuth][0] for azimuth in range(360)])
    far.append([by_azimuth[azimuth][1] > 1000 for azimuth in range(360)])
    rays.append(horizon_degrees(heights, place, degrees)[0])
    nearest_rays.append(horizon_degrees(heights, place, degrees, interpolated=False)[0])

    longitude, latitude, date = place[4:]
    start = datetime.fromisoformat(f"{date}T03:00:00+00:00")
    moments = [start + timedelta(seconds=30 * step) for step in range(17 * 120)]
    sun = [sun_at(moment, longitude, latitude) for moment in moments]
    up = [index for index, (_, rise) in enumerate(sun) if rise > 0]
    azimuths, sun_rise = numpy.array([sun[index] for index in up]).T
    lit = numpy.flatnonzero(sun_rise > toward(fine_rise(heights, place), azimuths))
    periods = [[datetime.fromisoformat(end.replace("Z", "+00:00")) for end in period] for period in result["sun_periods"]]
    if len(lit) and periods:
        ends = [moments[up[lit[0]]], moments[up[lit[-1]]]]
        first_and_last += [abs((ours_at - at).total_seconds()) / 60 for ours_at, at in zip([periods[0][0], periods[-1][1]], ends)]
    elif len(lit) > 4 or periods:
        failures.append(f"sun at point {number}")
        print(f"  point {number}: numpy {len(lit) / 120:.2f} h, geoplumb {periods}")
    sun_hours.append(result["sun_hours"] - len(lit) / 120)
ours, r_horizon, far, rays, nearest_rays = map(numpy.array, (ours, r_horizon, far, rays, nearest_rays))
print(f"horizon at 40 points in 360 directions, mean geoplumb {ours.mean():.3f}, r.horizon {r_horizon.mean():.3f}, numpy {rays.mean():.3f} degrees")
difference = ours - r_horizon
print("  geoplumb less r.horizon at the 1, 5, 25, 50, 75, 95 and 99th percentile:", numpy.round(numpy.percentile(difference, [1, 5, 25, 50, 75, 95, 99]), 3))
print(f"  {100 * far.mean():.1f}% of r.horizon's horizons are over 1 km away")
at_most("over 1 km away, mean difference to r.horizon", abs(difference[far].mean()), 0.1, "degrees")
at_most("over 1 km away, 95% of directions", numpy.percentile(abs(difference[far]), 95), 0.5, "degrees")
at_most("all, mean difference to r.horizon", abs(difference.mean()), 0.5, "degrees")
without_limit("all, 95% of directions", numpy.percentile(abs(difference), 95), "degrees")
at_most("95% of directions against interpolated rays in numpy", numpy.percentile(abs(ours - rays), 95), 0.1, "degrees")
print(f"  interpolated rays: mean {abs(ours - rays).mean():.4f}, largest {abs(ours - rays).max():.3f} degrees")
at_most("95% of directions, r.horizon against numpy that samples as it does", numpy.percentile(abs(r_horizon - nearest_rays), 95), 0.2, "degrees")
apart = abs(difference) > 1
nearer = 100 * (abs(ours - rays) < abs(r_horizon - rays))[apart].mean()
print(f"  {100 * apart.mean():.1f}% of the directions are over 1 degree apart, and interpolated rays are nearer geoplumb on {nearer:.1f}% of them, at least 90%")
if nearer < 90:
    failures.append("directions apart")
print(f"first and last sun at {len(first_and_last) // 2} points, 21 december and 21 march")
at_most("95% against numpy", numpy.percentile(first_and_last, 95), 2, "minutes")
at_most("sun hours of the date, 95% against numpy", numpy.percentile(numpy.abs(sun_hours), 95), 0.05, "h")

cut_places = places("cut")
months = numpy.array([report(f"cut{number}")["sun_hours_by_month"] for number in range(40)])
level = numpy.array([report(f"cut{number}")["sun_hours_by_month_above_level_horizon"] for number in range(40)])
r_sun = numpy.array([gdal.Open(f"{work}/r.sun-{month:02d}.tif").ReadAsArray()[tuple(zip(*[(row - top, column - left) for row, column, *_ in cut_places]))]
                     for month in range(1, 13)]).T
days = numpy.array([31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31])
print(f"sun of 2026 at 40 points of the cut: geoplumb {months.sum(1).mean():.1f} h, r.sun {r_sun.sum(1).mean():.1f} h, level horizon {level.sum(1).mean():.1f} h")
minutes = 4
first = datetime(2026, 1, 1, tzinfo=timezone.utc)
middle = numpy.mean([place[4:6] for place in cut_places], axis=0)
year = [first + timedelta(minutes=minutes * step) for step in range(365 * 24 * 60 // minutes)]
sun = numpy.array([sun_at(moment, *middle) for moment in year])
up = sun[:, 1] > 0
azimuths, sun_rise = sun[up].T
month_of = numpy.array([moment.month - 1 for moment in year])[up]


def hours_by_month(horizon_rise):
    return numpy.bincount(month_of[sun_rise > horizon_rise], minlength=12) * minutes / 60


by_rays, as_r_sun, with_slope = [], [], []
for row, column, *rest in cut_places:
    place = (row - top, column - left, *rest)
    cut = heights[top:top + cells, left:left + cells]
    interpolated = toward(fine_rise(cut, place), azimuths)
    around = heights[row - 1:row + 2, column - 1:column + 2]
    rise_east = ((around[:, 2] - around[:, 0]) * [1, 2, 1]).sum() / 240
    rise_north = ((around[0] - around[2]) * [1, 2, 1]).sum() / 240
    slope_rise = rise_east * numpy.sin(azimuths) + rise_north * numpy.cos(azimuths)
    by_rays.append(hours_by_month(interpolated))
    with_slope.append(hours_by_month(numpy.maximum(interpolated, slope_rise)))
    nearest = toward(fine_rise(cut, place, interpolated=False, true_north=False), azimuths)
    as_r_sun.append(hours_by_month(numpy.maximum(nearest, slope_rise)))
by_rays, as_r_sun, with_slope = map(numpy.array, (by_rays, as_r_sun, with_slope))


def percent_of_the_year(found, expected):
    return 100 * abs(found.sum() / expected.sum() - 1)


def hours_a_day_on_most_months(found, expected):
    return numpy.percentile(abs(found - expected) / days, 95)


without_limit("geoplumb against r.sun, hours of the year", percent_of_the_year(months, r_sun), "%")
without_limit("geoplumb against r.sun, 95% of months", hours_a_day_on_most_months(months, r_sun), "h a day")
for label, found, expected, year_limit, month_limit in [
        ("geoplumb against interpolated rays", months, by_rays, 0.5, 0.1),
        ("r.sun against numpy that samples as it does", r_sun, as_r_sun, 1, 0.2)]:
    at_most(f"{label}, hours of the year", percent_of_the_year(found, expected), year_limit, "%")
    at_most(f"{label}, 95% of months", hours_a_day_on_most_months(found, expected), month_limit, "h a day")
print(f"  numpy: interpolated rays {by_rays.sum(1).mean():.1f} h, without the hours the averaged slope faces away {with_slope.sum(1).mean():.1f} h, as r.sun {as_r_sun.sum(1).mean():.1f} h")
print(f"  largest difference of a year: {100 * abs(months.sum(1) / r_sun.sum(1) - 1).max():.1f} %")

cut = heights[top:top + cells, left:left + cells]
capped = numpy.minimum(heights, cut.max())
wrong, closed_directions, open_that_rise, counted, changed = 0, 0, 0, [], []
for number, place in enumerate(cut_places):
    result = report(f"cut{number}")
    in_cut = (place[0] - top, place[1] - left, *place[2:])
    found, end = horizon_degrees(cut, in_cut, degrees)
    around, _ = horizon_degrees(capped, place, degrees)
    full, _ = horizon_degrees(heights, place, degrees)
    steepness = numpy.tan(numpy.radians(found))
    reach = earth * (numpy.sqrt(steepness**2 + 2 * (cut.max() - heights[place[:2]]) / earth) - steepness)
    # numpy samples every quarter cell, the last height of geoplumb is on a grid line
    closed = reach <= end - 30
    # the sample 1 cm away turns rounding in a height into 1e-8 degrees
    rises = around > found + 1e-6
    wrong += int(rises[closed].sum())
    closed_directions += int(closed.sum())
    open_that_rise += int(rises[~closed].sum())
    counted.append(abs(result["open_directions"] - (reach > end).sum()))
    counted_reach = abs(result["metres_to_hide_the_highest"] / reach.max() - 1)
    if counted_reach > 0.01:
        failures.append(f"reach at point {number}")
    changed.append((full - found).mean())
print(f"reach: with ground up to the highest cell of the cut around it, {wrong} of {closed_directions} closed directions and {open_that_rise} of {14400 - closed_directions} open ones change")
if wrong:
    failures.append("closed directions")
at_most("open directions, largest difference to numpy", max(counted), 2, "directions")
print(f"  the ground around the cut raises the horizon by {numpy.mean(changed):.2f} degrees on average, and by {max(changed):.2f} at one point")
print(f"RESULT horizon_report: {'FAIL ' + '; '.join(failures) if failures else 'PASS'}")
sys.exit(1 if failures else 0)
PYTHON
python3 -I "$work/compare.py" "$work" $(((max_y - cut_north) / 30)) $(((cut_west - min_x) / 30)) $((cut_side / 30))
status=$?
echo "whole proof after the DEM was cut: $(echo "$(date +%s.%N) $started" | awk '{printf "%.0f", $1 - $2}') s"
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
