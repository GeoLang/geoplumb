#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/solar.sh
# needs GRASS 8.4 or later
# copernicus glo-30 warped to utm 32n at 30 m, 1000 by 1000 cells around 7.65 e 46.645 n, clear sky energy and hours of
# direct sun on 21 june and 21 december against r.sun with terrain shadows, turbidity 3, albedo 0.2 and a 0.1 hour step
# limits, set before the first comparison: the mean energy is within 1% of r.sun's in june and 2% in december,
# since both sum one published model over one dem and december light arrives under 20 degrees, where shadows weigh more.
# 95% of the cells are within 3% of the mean energy in june and 6% in december, which is 20 minutes of direct sun at
# 500 W/m2 around noon in june and 10 in december, for shadow edges sampled along other rays at other times.
# the first limits on hours of sun were 0.1 on average and 0.5 on 95% of the cells, a few r.sun steps for each edge.
# r.slope.aspect leaves the outer ring of a raster null, r.sun then has no height there, and a sunbeam that reaches a
# cell with no height ends r.sun's shadow test for the rest of the day (GRASS issue 8519). with that ring the december
# limits on energy failed too, so the slope and aspect maps come from a dem two cells wider on each side.
# the limits on hours still failed, june with 0.118 on average and 0.644 on 95% of the cells, december with 0.609 on 95%.
# r.sun takes the height of the nearest cell along the sunbeam and grid north as north, geoplumb interpolates between
# two cells and turns by the 1 degree to true north. so the limits on hours compare with sunbeams numpy follows:
# at quarter cell steps with interpolated heights and true north, 95% of 200 random cells are within 0.2 hours of
# geoplumb and the mean within 0.05, and on 200 cells more than 0.5 hours apart geoplumb is nearer than r.sun on 90%.
# with the height of the nearest cell and grid north, r.sun's mean is within 0.05 and r.sun is nearer on 90%.
# r.sun leaves the direct light out of the light the ground reflects onto a slope that faces away from the sun, against
# equations 34 and 36 of hofierka and suri 2002, geoplumb includes it unless terrain past the cell's hillside hides the sun.
# numpy adds up that light for 20000 random cells, and r.sun plus that light has to meet the energy limits above on them.
# on the quarter of them with the most of that light the first run also asked for the energy limits, and for a median
# difference within a quarter of the light's median. december failed the first with 8.30%, and 9.08% without that light:
# those cells are steep, so shadow edges weigh more than in the whole raster. june failed the second with 157%: the
# irradiance above the atmosphere of 21 june is 0.09% higher here than in r.sun, 7 Wh/m2 where that light is 8.
# both numbers are still printed, and the reflected light is compared alone instead, geoplumb with albedo 0.2 less geoplumb
# with albedo 0 against r.sun's refl_rad plus that light. limits set before that comparison, of the mean reflected light on
# the quarter: 2% in june and 5% in december on average, twice what the difference in sun hours gives, 10% and 25% for 95%
# of the cells, and r.sun without that light has to be outside the limit on the average.
# four quadrant exports equal the whole one bit for bit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"
threads=$(nproc)

min_x=381810 min_y=5152080 max_x=411810 max_y=5182080
mid_x=396810 mid_y=5167080
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $((min_x - 60)) $((min_y - 60)) $((max_x + 60)) $((max_y + 60)) -r bilinear -ot Float32 \
  "$dem" "$work/wide.tif" || { echo "FAIL: gdalwarp"; exit 1; }
gdal_translate -q -srcwin 2 2 1000 1000 -of COG -co COMPRESS=DEFLATE "$work/wide.tif" "$work/dem.tif" \
  || { echo "FAIL: gdal_translate"; exit 1; }

add_layer() {
  local name=$1 date=$2 output=$3 region=$4 albedo=${5:-0.2}
  cat >>"$work/layers.toml" <<LAYER
[[layer]]
name = "$name"
source = { kind = "cog", path = "$work/dem.tif" }
gray = { min = 0.0, max = 10000.0 }

[[layer.op]]
kind = "solar_energy"
crs = "EPSG:32632"
region = [$region]
date = "$date"
output = "$output"
albedo = $albedo

LAYER
}
whole="$min_x.0, $min_y.0, $max_x.0, $max_y.0"
add_layer june-energy 2026-06-21 energy "$whole"
add_layer june-hours 2026-06-21 sun_hours "$whole"
add_layer december-energy 2026-12-21 energy "$whole"
add_layer december-hours 2026-12-21 sun_hours "$whole"
add_layer june-black-ground 2026-06-21 energy "$whole" 0.0
add_layer december-black-ground 2026-12-21 energy "$whole" 0.0
# the middle 500 by 500 cells as a region with no terrain around it
add_layer december-cut 2026-12-21 energy "$((min_x + 7500)).0, $((min_y + 7500)).0, $((max_x - 7500)).0, $((max_y - 7500)).0"

export_bbox() {
  local layer=$1 name=$2 bbox=$3
  python3 -I - "$geoplumb" run "$work/layers.toml" "$layer" --bbox "$bbox" --crs EPSG:32632 --resolution 30 -o "$work/$name.tif" <<'PYTHON'
import resource
import subprocess
import sys
import time

started = time.monotonic()
status = subprocess.run(sys.argv[1:]).returncode
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"{sys.argv[4]} in {time.monotonic() - started:.1f} s, {usage.ru_utime:.1f} s of cpu, peak {usage.ru_maxrss / 1024:.0f} MiB")
sys.exit(status)
PYTHON
}
bbox="$min_x,$min_y,$max_x,$max_y"
for layer in june-energy june-hours june-black-ground december-energy december-hours december-black-ground; do
  export_bbox $layer $layer "$bbox" || { echo "FAIL: $layer export"; exit 1; }
done
export_bbox december-cut december-cut "$bbox" || { echo "FAIL: december-cut export"; exit 1; }
export_bbox december-energy south-west "$min_x,$min_y,$mid_x,$mid_y" || { echo "FAIL: south-west export"; exit 1; }
export_bbox december-energy south-east "$mid_x,$min_y,$max_x,$mid_y" || { echo "FAIL: south-east export"; exit 1; }
export_bbox december-energy north-west "$min_x,$mid_y,$mid_x,$max_y" || { echo "FAIL: north-west export"; exit 1; }
export_bbox december-energy north-east "$mid_x,$mid_y,$max_x,$max_y" || { echo "FAIL: north-east export"; exit 1; }

cat >"$work/r.sun.sh" <<'GRASS'
set -e
work=$1 threads=$2
r.in.gdal --quiet input="$work/wide.tif" output=dem
g.region raster=dem
r.slope.aspect --quiet elevation=dem slope=slope aspect=aspect
g.region w="$3" s="$4" e="$5" n="$6"
for season in "june 172" "december 355"; do
  read -r month day <<<"$season"
  started=$(date +%s.%N)
  r.sun --quiet elevation=dem slope=slope aspect=aspect day="$day" linke_value=3 albedo_value=0.2 step=0.1 \
    nprocs="$threads" beam_rad="$month-beam" diff_rad="$month-diffuse" refl_rad="$month-reflected" \
    glob_rad="$month-energy" insol_time="$month-hours"
  echo "r.sun $month in $(echo "$(date +%s.%N) $started" | awk '{printf "%.1f", $1 - $2}') s"
  for band in energy hours beam diffuse reflected; do
    r.out.gdal --quiet -c input="$month-$band" output="$work/grass-$month-$band.tif" format=GTiff type=Float32 nodata=-9999
  done
done
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/r.sun.sh" "$work" "$threads" $min_x $min_y $max_x $max_y 2>"$work/grass.log" \
  || { cat "$work/grass.log"; echo "FAIL: r.sun"; exit 1; }

python3 -I - "$work" <<'EOF'
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []


def cells(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(float)
    nodata = band.GetNoDataValue()
    if nodata is not None and not numpy.isnan(nodata):
        values[values == nodata] = numpy.nan
    return values


heights = cells("dem")
highest = numpy.nanmax(heights)
last = heights.shape[0] - 1.001
# grid north at 7.65 e in utm 32n lies this far from true north
turn = numpy.radians((9 - 7.65) * numpy.sin(numpy.radians(46.645)))


def light_r_sun_leaves_out(places, day):
    """Wh/m2 a day, direct light reflected by level ground onto the cells while they face away from the sun"""
    row, column = places.T
    latitude = numpy.radians(46.645 + (499.5 - row) * 30 / 111170)
    day_angle = 2 * numpy.pi * day / 365.25
    declination = numpy.arcsin(0.3978 * numpy.sin(day_angle - 1.4 + 0.0355 * numpy.sin(day_angle - 0.0489)))
    above_atmosphere = 1367 * (1 + 0.03344 * numpy.cos(day_angle - 0.048869))
    z = {(down, right): heights[row + down, column + right] for down in (-1, 0, 1) for right in (-1, 0, 1)}
    rise_east = (z[-1, 1] + 2 * z[0, 1] + z[1, 1] - z[-1, -1] - 2 * z[0, -1] - z[1, -1]) / 240
    rise_north = (z[-1, -1] + 2 * z[-1, 0] + z[-1, 1] - z[1, -1] - 2 * z[1, 0] - z[1, 1]) / 240
    ground_seen = (1 - 1 / numpy.sqrt(1 + rise_east**2 + rise_north**2)) / 2
    total = numpy.zeros(len(places))
    for hour in numpy.arange(0.05, 24, 0.1):
        angle = numpy.radians(15 * (hour - 12))
        up = numpy.sin(latitude) * numpy.sin(declination) + numpy.cos(latitude) * numpy.cos(declination) * numpy.cos(angle)
        east = -numpy.cos(declination) * numpy.sin(angle)
        north = numpy.cos(latitude) * numpy.sin(declination) - numpy.sin(latitude) * numpy.cos(declination) * numpy.cos(angle)
        east, north = (east * numpy.cos(turn) + north * numpy.sin(turn), north * numpy.cos(turn) - east * numpy.sin(turn))
        away = numpy.flatnonzero((up > 0) & (up - rise_east * east - rise_north * north <= 0))
        flat = numpy.hypot(east, north)
        past_hillside = numpy.zeros(len(places), bool)
        blocked = numpy.zeros(len(places), bool)
        followed, along = away, 0.0
        while len(followed):
            along += 0.5
            x = column[followed] + along * east[followed] / flat[followed]
            y = row[followed] - along * north[followed] / flat[followed]
            sunbeam = z[0, 0][followed] + 30 * along * up[followed] / flat[followed] + (30 * along)**2 / (2 * 6371000)
            keep = (x >= 0) & (y >= 0) & (x <= last) & (y <= last) & (sunbeam <= highest)
            followed, x, y, sunbeam = followed[keep], x[keep], y[keep], sunbeam[keep]
            west, top = x.astype(int), y.astype(int)
            x, y = x - west, y - top
            ground = ((heights[top, west] * (1 - x) + heights[top, west + 1] * x) * (1 - y)
                      + (heights[top + 1, west] * (1 - x) + heights[top + 1, west + 1] * x) * y)
            hides = ground > sunbeam
            blocked[followed[hides & past_hillside[followed]]] = True
            past_hillside[followed[~hides]] = True
            followed = followed[~blocked[followed]]
        lit = away[~blocked[away]]
        altitude = numpy.arcsin(up[lit])
        refracted = altitude + 0.061359 * (0.1594 + 1.123 * altitude + 0.065656 * altitude**2) / (1 + 28.9344 * altitude + 277.3971 * altitude**2)
        air_mass = numpy.exp(-z[0, 0][lit] / 8434.5) / (numpy.sin(refracted) + 0.50572 * (numpy.degrees(refracted) + 6.07995)**-1.6364)
        thickness = numpy.where(air_mass <= 20, 1 / (6.6296 + 1.7513 * air_mass - 0.1202 * air_mass**2 + 0.0065 * air_mass**3 - 0.00013 * air_mass**4),
                                1 / (10.4 + 0.718 * air_mass))
        total[lit] += 0.1 * 0.2 * ground_seen[lit] * above_atmosphere * numpy.exp(-0.8662 * 3 * air_mass * thickness) * up[lit]
    return total


def sun_hours_along_rays(row, column, day, true_north, interpolated):
    latitude = numpy.radians(46.645)
    day_angle = 2 * numpy.pi * day / 365.25
    declination = numpy.arcsin(0.3978 * numpy.sin(day_angle - 1.4 + 0.0355 * numpy.sin(day_angle - 0.0489)))
    around = heights[row - 1:row + 2, column - 1:column + 2]
    rise_east = ((around[:, 2] - around[:, 0]) * [1, 2, 1]).sum() / 240
    rise_north = ((around[0] - around[2]) * [1, 2, 1]).sum() / 240
    cells_along = numpy.arange(1, 1415 * 4) / 4 if interpolated else numpy.arange(1, 1415)
    hours = 0.0
    for hour in numpy.arange(0.05, 24, 0.1):
        angle = numpy.radians(15 * (hour - 12))
        up = numpy.sin(latitude) * numpy.sin(declination) + numpy.cos(latitude) * numpy.cos(declination) * numpy.cos(angle)
        if up <= 0:
            continue
        east = -numpy.cos(declination) * numpy.sin(angle)
        north = numpy.cos(latitude) * numpy.sin(declination) - numpy.sin(latitude) * numpy.cos(declination) * numpy.cos(angle)
        if true_north:
            east, north = (east * numpy.cos(turn) + north * numpy.sin(turn), north * numpy.cos(turn) - east * numpy.sin(turn))
        if up - rise_east * east - rise_north * north <= 0:
            continue
        flat = numpy.hypot(east, north)
        columns, rows = column + cells_along * east / flat, row - cells_along * north / flat
        inside = (columns >= 0) & (rows >= 0) & (columns <= last) & (rows <= last)
        columns, rows, metres = columns[inside], rows[inside], 30 * cells_along[inside]
        if interpolated:
            west, top = columns.astype(int), rows.astype(int)
            x, y = columns - west, rows - top
            ground = ((heights[top, west] * (1 - x) + heights[top, west + 1] * x) * (1 - y)
                      + (heights[top + 1, west] * (1 - x) + heights[top + 1, west + 1] * x) * y)
        else:
            nearest_column, nearest_row = (columns + 0.5).astype(int), (rows + 0.5).astype(int)
            ground = heights[nearest_row, nearest_column]
            metres = 30 * numpy.hypot(nearest_column - column, nearest_row - row)
        sunbeam = heights[row, column] + metres * up / flat + metres**2 / (2 * 6371000)
        hours += 0.0 if (ground > sunbeam).any() else 0.1
    return hours


def at_least(label, share, limit):
    print(f"  {label}: {100 * share:.1f}%, at least {limit}%{'' if 100 * share >= limit else ' FAIL'}")
    if 100 * share < limit:
        failures.append(label)


def checked(label, value, limit, unit):
    passes = value <= limit
    print(f"  {label}: {value:.3f}{unit}, limit {limit}{unit}{'' if passes else ' FAIL'}")
    if not passes:
        failures.append(label)


for month, day, mean_limit, cell_limit, reflected_mean_limit, reflected_cell_limit in [
        ("june", 172, 1.0, 3.0, 2, 10), ("december", 355, 2.0, 6.0, 5, 25)]:
    ours, theirs = cells(f"{month}-energy"), cells(f"grass-{month}-energy")
    our_hours, their_hours = cells(f"{month}-hours"), cells(f"grass-{month}-hours")
    judged = numpy.isfinite(ours) & numpy.isfinite(theirs)
    if judged.sum() < 990_000:
        failures.append(f"{month}: only {judged.sum()} cells have both values")
    generator = numpy.random.default_rng(day)
    apart = judged & (abs(our_hours - their_hours) > 0.5)
    sampled = {name: [tuple(cell) for cell in generator.choice(numpy.argwhere(where), 200, replace=False)]
               for name, where in [("random", judged), ("apart", apart)]}
    sampled_hours = {name: numpy.array([(our_hours[cell], their_hours[cell]) for cell in places]).T
                     for name, places in sampled.items()}
    places = numpy.random.default_rng(day + 1000).choice(numpy.argwhere(judged), 20_000, replace=False)
    left_out = light_r_sun_leaves_out(places, day)
    our_reflected = (ours - cells(f"{month}-black-ground"))[tuple(places.T)]
    their_reflected = cells(f"grass-{month}-reflected")[tuple(places.T)]
    without_that_light = (ours - theirs)[tuple(places.T)]
    ours, theirs, our_hours, their_hours = (band[judged] for band in (ours, theirs, our_hours, their_hours))
    mean = theirs.mean()
    difference = ours - theirs
    hours = our_hours - their_hours
    print(f"{month}: {judged.sum()} cells, mean energy geoplumb {ours.mean():.1f} r.sun {mean:.1f} Wh/m2, "
          f"mean sun geoplumb {our_hours.mean():.3f} r.sun {their_hours.mean():.3f} h, "
          f"correlation {numpy.corrcoef(ours, theirs)[0, 1]:.5f}")
    print("  energy difference in % of the mean at the 1, 5, 25, 50, 75, 95 and 99th percentile:",
          numpy.round(100 * numpy.percentile(difference, [1, 5, 25, 50, 75, 95, 99]) / mean, 2))
    checked("mean energy", 100 * abs(difference.mean()) / mean, mean_limit, "%")
    checked("energy, 95% of cells", 100 * numpy.percentile(abs(difference), 95) / mean, cell_limit, "%")
    most_of_it = left_out >= numpy.percentile(left_out, 75)
    for label, group in [("20000 random cells", numpy.ones(len(places), bool)), ("quarter with the most light left out", most_of_it)]:
        light, raw = left_out[group], without_that_light[group]
        added = raw - light
        print(f"  {label}: r.sun leaves out {light.mean():.2f} Wh/m2 on average, {numpy.median(light):.2f} in the median")
        for name, values in [("r.sun as it is", raw), ("r.sun with that light", added)]:
            print(f"    geoplumb over {name}: mean {values.mean():.2f}, median {numpy.median(values):.2f} Wh/m2, "
                  f"95% of cells {100 * numpy.percentile(abs(values), 95) / mean:.3f}% of the mean energy")
        if label == "20000 random cells":
            checked(f"{label}, mean energy with that light", 100 * abs(added.mean()) / mean, mean_limit, "%")
            checked(f"{label}, 95% of cells with that light", 100 * numpy.percentile(abs(added), 95) / mean, cell_limit, "%")
    light, reflected, r_sun_reflected = left_out[most_of_it], our_reflected[most_of_it], their_reflected[most_of_it]
    apart_with_light = reflected - r_sun_reflected - light
    apart_without = 100 * abs((reflected - r_sun_reflected).mean()) / reflected.mean()
    print(f"  reflected light on that quarter: geoplumb {reflected.mean():.2f}, r.sun {r_sun_reflected.mean():.2f}, r.sun with that light {(r_sun_reflected + light).mean():.2f} Wh/m2")
    checked("reflected light, mean with that light", 100 * abs(apart_with_light.mean()) / reflected.mean(), reflected_mean_limit, "%")
    checked("reflected light, 95% of cells with that light", 100 * numpy.percentile(abs(apart_with_light), 95) / reflected.mean(), reflected_cell_limit, "%")
    print(f"  reflected light, mean without that light: {apart_without:.3f}%, over {reflected_mean_limit}%{'' if apart_without > reflected_mean_limit else ' FAIL'}")
    if apart_without <= reflected_mean_limit:
        failures.append("reflected light without that light")
    print(f"  mean sun hours apart: {hours.mean():.3f} h")
    print(f"  sun hours, 95% of cells: {numpy.percentile(abs(hours), 95):.3f} h, more than 0.5 h apart on {100 * apart.sum() / judged.sum():.1f}% of the cells")
    rays = numpy.array([sun_hours_along_rays(*cell, day, True, True) for cell in sampled["random"]])
    found, r_sun = sampled_hours["random"]
    checked("random cells, 95% of geoplumb against rays", numpy.percentile(abs(found - rays), 95), 0.2, " h")
    nearest_rays = numpy.array([sun_hours_along_rays(*cell, day, False, False) for cell in sampled["random"]])
    checked("random cells, mean of geoplumb against interpolated rays", abs((found - rays).mean()), 0.05, " h")
    checked("random cells, mean of r.sun against nearest cell rays", abs((r_sun - nearest_rays).mean()), 0.05, " h")
    print(f"  random cells, mean of interpolated rays over nearest cell rays: {(rays - nearest_rays).mean():.3f} h")
    print(f"  random cells, 95% of r.sun against rays: {numpy.percentile(abs(r_sun - rays), 95):.3f} h")
    found, r_sun = sampled_hours["apart"]
    rays = numpy.array([sun_hours_along_rays(*cell, day, True, True) for cell in sampled["apart"]])
    at_least("cells apart where interpolated rays are nearer geoplumb", (abs(found - rays) < abs(r_sun - rays)).mean(), 90)
    rays = numpy.array([sun_hours_along_rays(*cell, day, False, False) for cell in sampled["apart"]])
    at_least("cells apart where nearest cell rays are nearer r.sun", (abs(r_sun - rays) < abs(found - rays)).mean(), 90)

whole = cells("december-energy")
rows, columns = slice(0, 500), slice(0, 500)
last_rows, last_columns = slice(500, 1000), slice(500, 1000)
pieces = {"north-west": (rows, columns), "north-east": (rows, last_columns),
          "south-west": (last_rows, columns), "south-east": (last_rows, last_columns)}
for name, place in pieces.items():
    if not numpy.array_equal(cells(name), whole[place], equal_nan=True):
        failures.append(f"{name} quadrant differs from the whole export")
print("quadrant exports", "differ from" if any("quadrant" in failure for failure in failures) else "equal", "the whole export")

cut = cells("december-cut")
both = numpy.isfinite(cut)
gain = (cut - whole)[both]
print(f"the middle 15 km as its own region: {100 * (gain > 1).mean():.1f}% of its cells get more december energy "
      f"than with 7.5 km of terrain around it, {100 * gain.mean() / whole[both].mean():.1f}% more on average")
print(f"RESULT copernicus glo-30 in EPSG:32632 at 30 m, 21 june and 21 december: {'FAIL ' + '; '.join(failures) if failures else 'PASS'}")
sys.exit(1 if failures else 0)
EOF
status=$?
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
