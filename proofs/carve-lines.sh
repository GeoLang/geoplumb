#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/carve-lines.sh ["<draw>..."], needs GRASS 8.4 or
# later. carve_lines and blocked_crossings on copernicus glo-30 in utm 32n at 30 m, with road embankments 8 m high, against
# r.carve and against BurnStreamsAtRoads and FillBurn of WhiteboxTools. each draw picks up to 20 other sites at random,
# and every draw has to pass
# a site has no other stream or junction within 4 cells, and the largest area within one cell of the culvert's lower end is
# that of its stream by both programs, since that is what is measured. no ground beside the culvert is lower than
# the stream's next cell, or water leaves the line there. the road crosses the stream once, and is 2.5 m or
# more over the ground before it for 4 cells to both sides
# the last rule leaves out roads that lead the stream aside along the slope. blocked_crossings does not find all of those:
# of 53 below which r.watershed loses the stream, 19 had no point with dams from 2 m and 12 none with dams from 0.5 m
# half of the roads or more have to take over half of the area away, or nothing is shown
# a culvert restores the stream: 90 percent of the area without the road below every one of them, by geoplumb's
# flow_accumulation with filled depressions and by r.watershed -s, both with a line for each culvert and with the lines
# of all streams. the rest can reach the stream further down, since a carved cell takes the slopes beside it another way
# no cell off the lines changes, none is raised, and no line rises on its way down by 1 micrometre
# r.carve spreads the fall by the distance along the line and geoplumb by cells, and a line can clip a cell for a few
# metres. so a cell of r.carve can be off by one place at most, and lies between ours of the cells before and after it.
# culverts that rise in r.carve's output or are cut from another end there are left out and printed
# blocked_crossings with dams from 2 m: a point at every road below which r.watershed loses half of the stream or more, no
# dam higher than the rise of the stream within the distance searched, points on the ground without the embankments only
# where it rises by itself, and none within 3 cells of a carved culvert, the distance the way around is searched in
# two and three roads 4 cells apart are put across streams that are cut to fall all the way and are under an embankment for 3
# cells or less. each road has a point with the height of its crest over the ground after the road before it, within 1 cm.
# a road with a railway 1 m higher beside it on one embankment has none, and the railway has one
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "${all:-$work}"' EXIT
require_inputs "$dem"
here=$(dirname "$0")
draws=${1:-1 2 3 4}
bounds=360000,5140020,390000,5170020

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te ${bounds//,/ } -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/alps.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }

run_grass() {
  # <name> <raster> <commands>, runs grass commands over the raster as the map dem
  printf 'set -e\nexport GRASS_VERBOSE=0\nr.in.gdal input=%s output=dem\ng.region raster=dem\n%s\n' "$work/$2.tif" "$3" >"$work/$1.sh"
  grass --tmp-project "$work/$2.tif" --exec bash "$work/$1.sh" >"$work/$1.log" 2>&1 || { cat "$work/$1.log"; echo "FAIL: grass $1"; return 1; }
}
watershed="r.watershed -s elevation=dem accumulation=area drainage=direction"
to_file() { echo "r.out.gdal -c -f input=$1 output=$work/$2.tif type=Float64"; }

run_grass original alps "$watershed
$(to_file area grass-area)
$(to_file direction grass-direction)" || exit 1

layer() {
  # <name> <raster> <lines or -> <area or heights>
  echo "[[layer]]
name = \"$1\"
source = { kind = \"cog\", path = \"$work/$2.tif\" }
gray = { min = 0.0, max = 1.0 }
work_area = { crs = \"EPSG:32632\", region = [${bounds//,/.0, }.0], resolution = 30.0 }"
  [ "$3" = - ] || echo "[[layer.op]]
kind = \"carve_lines\"
lines = \"$work/$3.geojson\""
  [ "$4" = heights ] || echo "[[layer.op]]
kind = \"flow_accumulation\"
depressions = \"fill\""
}
blocked_by() {
  echo "[[layer.op]]
kind = \"blocked_crossings\"
roads = \"$work/$1.geojson\"
road_property = \"number\"
streams = \"$work/streams.geojson\"
stream_property = \"number\"
road_width_metres = 60.0
least_dam_metres = 2.0"
}

measured='
import resource, subprocess, sys, time
start = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
seconds = time.monotonic() - start
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"geoplumb run {sys.argv[1]}: {seconds:.2f} s, peak {peak:.0f} MiB")
sys.exit(status)'

layer original-area alps - area >"$work/original.toml"
"$geoplumb" run "$work/original.toml" original-area --bbox "$bounds" --crs EPSG:32632 --resolution 30 -o "$work/original-area.tif" >/dev/null \
  || { echo "FAIL: geoplumb run original-area"; exit 1; }

prove() {
  local draw=$1 layer lines name case raster suffix job jobs whitebox
  python3 -I "$here/carve_lines_roads.py" "$work" "$draw" || return 1
  {
    layer roads-area roads - area
    for name in alps roads culverts; do
      lines=-; raster=$name
      [ $name = culverts ] && { lines=culverts; raster=roads; }
      layer $name-blocked $raster $lines heights
      blocked_by roads
    done
    for case in two three shared; do
      layer $case-blocked $case - heights
      blocked_by $case
    done
    for lines in culverts streams; do
      layer $lines-carved roads $lines heights
      layer $lines-area roads $lines area
    done
  } >"$work/layers.toml"

  jobs=()
  for layer in roads-area {culverts,streams}-{carved,area} {alps,roads,culverts,two,three,shared}-blocked; do
    suffix=tif; [[ $layer == *-blocked ]] && suffix=geojson
    python3 -I -c "$measured" "$layer" "$geoplumb" run "$work/layers.toml" "$layer" --bbox "$bounds" --crs EPSG:32632 --resolution 30 -o "$work/$layer.$suffix" &
    jobs+=($!)
  done
  for lines in culverts streams; do
    run_grass rcarve-$lines roads "v.in.ascii -n input=$work/$lines.txt output=lines format=standard
  start=\$(date +%s.%N)
  r.carve raster=dem vector=lines output=carved
  echo \"r.carve of the $lines: \$(python3 -I -c \"import time; print(f'{time.time() - \$start:.2f} s')\")\"
  $(to_file carved rcarve-$lines)" &
    jobs+=($!)
  done
  whitebox=
  [ "$draw" = "${draws%% *}" ] && { whitebox="whitebox-at-roads whitebox-fill-burn"; python3 -I "$here/whitebox_burn.py" "$work" & jobs+=($!); }
  for job in "${jobs[@]}"; do wait "$job" || { echo "FAIL: a run of the comparison"; return 1; }; done
  grep -h "^r.carve of" "$work"/rcarve-*.log

  jobs=()
  for name in roads culverts-carved streams-carved rcarve-culverts rcarve-streams $whitebox; do
    run_grass "$name-flow" "$name" "$watershed
  $(to_file area "${name%-carved}-grass")" &
    jobs+=($!)
  done
  for job in "${jobs[@]}"; do wait "$job" || return 1; done

  local failed=0
  for compared in carve_lines blocked_crossings; do python3 -I "$here/compare_$compared.py" "$work" || failed=1; done
  return $failed
}

all=$work failed=0
for draw in $draws; do
  echo "--- draw $draw"
  work=$all/$draw
  mkdir "$work"
  ln -s "$all"/{alps,grass-area,grass-direction,original-area}.tif "$work/"
  prove "$draw" || { failed=1; echo "draw $draw FAIL"; }
  rm -r "$work"
done
[ $failed -eq 0 ] && { echo "PROOF PASS"; exit 0; }
echo "PROOF FAIL"
exit 1
