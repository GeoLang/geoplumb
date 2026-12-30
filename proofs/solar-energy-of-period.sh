#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/solar-energy-of-period.sh
# needs GRASS 8.4 or later
# copernicus glo-30 warped to utm 32n at 30 m, a cut of 120 by 120 cells that every tool gets alone, turbidity 3,
# albedo 0.2. solar_energy_of_period, which follows the sun of 13 declinations, over 2026, february with march, and
# october to december, against solar_energy exported for each of the days and added up, and against r.sun run on every
# day of the year with a 0.1 hour step
# limits, set before the first comparison on this cut, of the mean energy of the period:
# against geoplumb's days the year is within 0.05% on average and 0.4% on 95% of the cells, the two parts of a year
# within 0.5% and 1%. they come from another cut, where the days of 2026 interpolated in numpy gave 0.002% and 0.2% for
# the year and up to 0.3% and 0.6% for the parts
# against r.sun the year is within 1% on average and 3% on 95% of the cells, the june limits of solar.sh, since most of
# the energy of a year falls in summer
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

min_x=381810 min_y=5152080 max_x=411810 max_y=5182080
west=387000 south=5172480 east=390600 north=5176080
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $((min_x - 60)) $((min_y - 60)) $((max_x + 60)) $((max_y + 60)) -r bilinear -ot Float32 \
  "$dem" "$work/wide.tif" || { echo "FAIL: gdalwarp"; exit 1; }
gdal_translate -q -of COG -co COMPRESS=DEFLATE "$work/wide.tif" "$work/dem.tif" || { echo "FAIL: gdal_translate"; exit 1; }

cat >"$work/layers.py" <<'PYTHON'
import sys
from datetime import date, timedelta

work, west, south, east, north, *whole = sys.argv[1:]


def layer(name, region, op):
    print(f'''[[layer]]
name = "{name}"
source = {{ kind = "cog", path = "{work}/dem.tif" }}
gray = {{ min = 0.0, max = 10000.0 }}
work_area = {{ crs = "EPSG:32632", region = [{", ".join(f"{edge}.0" for edge in region)}], resolution = 30.0 }}

[[layer.op]]
{op}
''')


cut = [west, south, east, north]
for day in range(365):
    layer(f"day{day + 1}", cut, f'kind = "solar_energy"\ndate = "{date(2026, 1, 1) + timedelta(day)}"')
for name, first, last, region in [("year", "01-01", "12-31", cut), ("february-march", "02-01", "03-31", cut),
                                  ("october-december", "10-01", "12-31", cut), ("whole-year", "01-01", "12-31", whole)]:
    layer(name, region, f'kind = "solar_energy_of_period"\nfirst_date = "2026-{first}"\nlast_date = "2026-{last}"')
PYTHON
python3 -I "$work/layers.py" "$work" $west $south $east $north $min_x $min_y $max_x $max_y >"$work/layers.toml"

export geoplumb work bbox="$west,$south,$east,$north"
run_layer() {
  "$geoplumb" run "$work/layers.toml" "$1" --bbox "$bbox" --crs EPSG:32632 --resolution 30 -o "$work/$1.tif" >"$work/$1.log" 2>&1 \
    || { echo "FAIL: $1"; cat "$work/$1.log"; return 1; }
}
export -f run_layer
{ echo year; echo february-march; echo october-december; seq -f "day%.0f" 1 365; } | xargs -P 4 -I{} bash -c 'run_layer {}' || exit 1

python3 -I - "$geoplumb" run "$work/layers.toml" whole-year --bbox "$min_x,$min_y,$max_x,$max_y" --crs EPSG:32632 --resolution 30 -o "$work/whole-year.tif" <<'PYTHON'
import resource
import subprocess
import sys
import time

started = time.monotonic()
subprocess.run(sys.argv[1:], check=True)
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"a year on 1000 by 1000 cells in {time.monotonic() - started:.1f} s, {usage.ru_utime:.1f} s of cpu, peak {usage.ru_maxrss / 1024:.0f} MiB")
PYTHON

cat >"$work/r.sun.sh" <<'GRASS'
set -e
work=$1 first=$2 west=$3 south=$4 east=$5 north=$6
r.in.gdal --quiet input="$work/wide.tif" output=dem
# r.slope.aspect leaves the outer ring null, and a sunbeam that reaches a null cell ends r.sun's shadow test
g.region raster=dem w=$((west - 60)) s=$((south - 60)) e=$((east + 60)) n=$((north + 60))
r.slope.aspect --quiet elevation=dem slope=slope aspect=aspect
g.region w="$west" s="$south" e="$east" n="$north"
days=""
for day in $(seq "$first" 4 365); do
  r.sun --quiet elevation=dem slope=slope aspect=aspect day="$day" linke_value=3 albedo_value=0.2 step=0.1 nprocs=1 glob_rad="day$day"
  days="$days,day$day"
done
r.series --quiet input="${days#,}" output=sum method=sum
r.out.gdal --quiet -c input=sum output="$work/r.sun-$first.tif" format=GTiff type=Float64 nodata=-9999
GRASS
jobs_of_days=()
for first in 1 2 3 4; do
  grass --tmp-project EPSG:32632 --exec bash "$work/r.sun.sh" "$work" $first $west $south $east $north 2>"$work/r.sun-$first.log" &
  jobs_of_days+=($!)
done
for job in "${jobs_of_days[@]}"; do wait "$job" || { cat "$work"/r.sun-*.log; echo "FAIL: r.sun"; exit 1; }; done

python3 -I - "$work" <<'PYTHON'
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []


def cells(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)[1:-1, 1:-1]


def compare(label, found, expected, mean_limit, cell_limit):
    apart = 100 * (found - expected) / expected.mean()
    print(f"{label}: mean {found.mean():.2f} and {expected.mean():.2f} kWh/m2, largest difference {abs(apart).max():.2f}% of the mean")
    for name, value, limit in [("on average", abs(apart.mean()), mean_limit), ("95% of cells", numpy.percentile(abs(apart), 95), cell_limit)]:
        print(f"  {name}: {value:.3f}%, limit {limit}%{'' if value <= limit else ' FAIL'}")
        if not value <= limit:
            failures.append(f"{label} {name}")


days = numpy.stack([cells(f"day{day}") for day in range(1, 366)]) / 1000
compare("2026 against its 365 days", cells("year"), days.sum(0), 0.05, 0.4)
compare("february and march against their 59 days", cells("february-march"), days[31:90].sum(0), 0.5, 1)
compare("october to december against their 92 days", cells("october-december"), days[273:].sum(0), 0.5, 1)
compare("2026 against r.sun on 365 days", cells("year"), sum(cells(f"r.sun-{first}") for first in range(1, 5)) / 1000, 1, 3)
print(f"RESULT solar_energy_of_period: {'FAIL ' + '; '.join(failures) if failures else 'PASS'}")
sys.exit(1 if failures else 0)
PYTHON
if [ $? -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
