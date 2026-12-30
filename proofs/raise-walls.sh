#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/raise-walls.sh, needs GRASS 8.4 or later
# raise_walls on copernicus glo-30 in utm 32n at 30 m. dikes from slope to slope across valleys with a crest level 1 m
# over the water, and rings 25 m high around ground that a stream crosses, high enough for water to go around on steep
# ground. sites are picked with other walls, dikes five cells thick made in numpy and rings 22 m high over all cells that
# gdal_rasterize touches, that hold the water by r.lake and r.watershed, so a wall that lets water through fails at them.
# thresholds, fixed before the first run:
# at 8 dikes or more, by r.lake and by our flood_depth: the ground behind has at least 30 flooded cells without the
# dike and none with it, and at least 95 percent of them again when the dike has a gap of three cells at the stream.
# the few others can be behind the raised cells beside the gap
# at 8 rings or more, by r.watershed -s and by our flow_accumulation with filled depressions: the stream brings at least
# 10 times the area of the ring to a cell in it without the wall, and at most the area of the ring with it
# no way out of any candidate's ring over cells that are not raised, with eight neighbours
# the rings were changed twice, no limit was. of rings 10 m high only 1 of 60 kept the stream out. of rings 15 m high,
# picked with a ring three cells thick of the same height, 5 did, and water went over the top of one of ours, since the
# top follows the ground and a thick ring is higher on the uphill side. of rings 25 m high 19 of 300 keep the stream out
# the same dikes drawn by gdal_rasterize, whose cells touch at corners, leak at one site or more, or nothing is shown
# no cell is lowered, none changes further than a cell and a half from a line, and a raised cell is at the crest
# volumes against the section along the line, crest minus ground every metre, times the width: a line one cell wide
# without gaps at corners covers 30 m times (|cos| + |sin|) of its direction, and one of 90 m covers twice that and 30 m
# times the larger of the two. within 10 percent for all dikes together and 25 percent for each, since the cells beside
# the line are on other ground. the rings have the same height everywhere, so theirs is within 5 percent
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"
here=$(dirname "$0")
bounds=360000,5140020,390000,5170020

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te ${bounds//,/ } -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/alps.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }

run_grass() {
  # <name> <commands>, runs grass commands in the region of the alps
  printf 'set -e\nexport GRASS_VERBOSE=0\nr.in.gdal input=%s output=alps\ng.region raster=alps\n%s\n' "$work/alps.tif" "$2" >"$work/$1.sh"
  grass --tmp-project "$work/alps.tif" --exec bash "$work/$1.sh" >"$work/$1.log" 2>&1 || { cat "$work/$1.log"; echo "FAIL: grass $1"; return 1; }
}
watershed() {
  # <raster> <map>
  [ "$1" = alps ] || echo "r.in.gdal input=$work/$1.tif output=$1"
  echo "r.watershed -s elevation=$1 accumulation=area drainage=direction --overwrite
r.out.gdal -c -f input=area output=$work/$1-area.tif type=Float64
r.out.gdal -c -f input=direction output=$work/$1-direction.tif type=Float64"
}
lakes() {
  # <raster prefix, or alps>, one r.lake for each site of sites.txt
  while read -r number level x y; do
    raster=$1
    [ "$1" = alps ] || { raster=$1-$number; echo "r.in.gdal input=$work/$raster.tif output=${raster//-/_}"; }
    echo "r.lake elevation=${raster//-/_} water_level=$level lake=lake coordinates=$x,$y --overwrite
r.out.gdal -c -f input=lake output=$work/$1-$number-lake.tif type=Float64"
  done <"$work/sites.txt"
}
wait_for_jobs() {
  local job
  for job in "${jobs[@]}"; do wait "$job" || exit 1; done
  jobs=()
}

jobs=()
run_grass original "$(watershed alps)" || exit 1
python3 -I "$here/raise_walls_sites.py" candidates "$work" || exit 1
run_grass test-rings "$(watershed test-rings)" & jobs+=($!)
for walls in alps thick-dike; do run_grass "$walls-lakes" "$(lakes $walls)" & jobs+=($!); done
wait_for_jobs
python3 -I "$here/raise_walls_sites.py" sites "$work" || exit 1

jobs=()
runs() {
  # every <shard>th layer, one after the other
  local name
  for name in $(awk -v shard="$1" 'NR % 4 == shard' "$work/layers.txt"); do
    "$geoplumb" run "$work/layers.toml" "$name" --bbox "$bounds" --crs EPSG:32632 --resolution 30 -o "$work/$name.tif" >"$work/$name.log" 2>&1 \
      || { cat "$work/$name.log"; echo "FAIL: geoplumb run $name"; return 1; }
  done
}
for shard in 0 1 2 3; do runs $shard & jobs+=($!); done
wait_for_jobs
python3 -I -c '
import resource, subprocess, sys, time
start = time.monotonic()
status = subprocess.run(sys.argv[1:], stdout=subprocess.DEVNULL).returncode
seconds = time.monotonic() - start
print(f"geoplumb run of the rings: {seconds:.2f} s, peak {resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024:.0f} MiB")
sys.exit(status)' "$geoplumb" run "$work/layers.toml" rings --bbox "$bounds" --crs EPSG:32632 --resolution 30 -o "$work/again.tif" || exit 1


run_grass rings "$(watershed rings)" & jobs+=($!)
for walls in dike gap gdal; do run_grass "$walls-lakes" "$(lakes $walls)" & jobs+=($!); done
wait_for_jobs

python3 -I "$here/compare_raise_walls.py" "$work" && { echo "PROOF PASS"; exit 0; }
echo "PROOF FAIL"
exit 1
