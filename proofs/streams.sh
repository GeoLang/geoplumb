#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> GRASS_STREAM_MODULES=<directory> proofs/streams.sh
# needs GRASS 8.4 beside GDAL. GRASS_STREAM_MODULES has the add-ons r.stream.order and r.stream.basins, and on arm64 also
# r.stream.extract of the same GRASS version, compiled with -fsigned-char: debian's build ends in a segmentation fault
# there, since it keeps negative directions in a char
# r.stream.extract runs with d8cut=0, flow to one neighbour as in geoplumb, and once with its default, only printed
# stream_lines, stream_basins and raindrop_path on a 1000 x 1000 cut of copernicus glo-30 in utm 32n at 30 m
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
modules=${GRASS_STREAM_MODULES:?set GRASS_STREAM_MODULES to the directory of r.stream.order and r.stream.basins}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"
here=$(dirname "$0")
west=360000 south=5140020 east=390000 north=5170020
stream_area=500000

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $west $south $east $north -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/dem.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }

python3 -I "$here/compare_streams.py" points "$work" || exit 1

layer() {
  # <name> <kind> <settings>
  cat <<TOML
[[layer]]
name = "$1"
source = { kind = "cog", path = "$work/dem.tif" }
gray = { min = 0.0, max = 1.0 }
work_area = { crs = "EPSG:32632", region = [$west.0, $south.0, $east.0, $north.0], resolution = 30.0 }

[[layer.op]]
kind = "$2"
${3:-}

TOML
}
jobs_to_run=("flow_direction tif" "flow_accumulation tif" "stream_order tif" "stream_lines gpkg" "stream_basins gpkg")
{
  layer flow_direction flow_direction
  layer flow_accumulation flow_accumulation
  layer stream_order stream_order "threshold = $stream_area.0"
  layer stream_lines stream_lines "threshold = $stream_area.0"
  layer stream_basins stream_basins "threshold = $stream_area.0"
} >"$work/layers.toml"
while read -r number longitude latitude _; do
  for end in edge first_hollow; do
    layer "drop-$number-$end" raindrop_path "start = [$longitude, $latitude]
ends_at = \"$end\"" >>"$work/layers.toml"
    jobs_to_run+=("drop-$number-$end gpkg")
  done
done <"$work/points.txt"

run_layer() {
  python3 -I -c '
import resource, subprocess, sys, time
start = time.monotonic()
run = subprocess.run(sys.argv[2:], capture_output=True, text=True)
seconds = time.monotonic() - start
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
if run.returncode or "drop" not in sys.argv[1]:
    print(f"{sys.argv[1]}: {seconds:.2f} s, peak {peak:.0f} MiB {run.stderr if run.returncode else str()}")
sys.exit(run.returncode)' "$1" "$geoplumb" run "$work/layers.toml" "$1" --bbox "$west,$south,$east,$north" --crs EPSG:32632 \
    --resolution 30 -o "$work/$1.$2"
}
export -f run_layer
export geoplumb work west south east north
printf '%s\n' "${jobs_to_run[@]}" | xargs -P 4 -L 1 bash -c 'run_layer "$0" "$1"' || { echo "FAIL: geoplumb"; exit 1; }

python3 -I "$here/compare_streams.py" rasters "$work" || exit 1

cat >"$work/grass.sh" <<GRASS
set -euo pipefail
export PATH=$modules:\$PATH
for name in dem steps pieces accumulation; do r.in.gdal --quiet input=$work/\$name.tif output=\$name; done
g.region raster=dem
r.stream.order --quiet -a stream_rast=pieces direction=steps elevation=dem accumulation=accumulation stream_vect=ordered
v.db.select ordered separator=comma file=$work/ordered.csv
r.stream.basins --quiet direction=steps stream_rast=pieces basins=piece_basins
r.out.gdal --quiet -c input=piece_basins output=$work/piece_basins.tif format=GTiff type=Int32 nodata=0
started=\$(date +%s%N)
r.stream.extract --quiet d8cut=0 elevation=dem threshold=$(python3 -I -c "print($stream_area / 900)") stream_raster=own stream_vector=own direction=own_steps
echo "r.stream.extract: \$(((\$(date +%s%N) - started) / 1000000)) ms"
r.out.gdal --quiet -c input=own output=$work/own.tif format=GTiff type=Int32 nodata=0
r.watershed --quiet -s elevation=dem threshold=$((stream_area / 900)) accumulation=counts drainage=drainage basin=basins
r.out.gdal --quiet -c input=basins output=$work/basins.tif format=GTiff type=Int32 nodata=0
r.stream.order --quiet -a stream_rast=own direction=own_steps elevation=dem accumulation=counts stream_vect=own_ordered
v.db.select own_ordered separator=comma file=$work/own_ordered.csv
r.stream.extract --quiet elevation=dem threshold=$(python3 -I -c "print($stream_area / 900)") stream_raster=split direction=split_steps
r.stream.order --quiet stream_rast=split direction=split_steps elevation=dem accumulation=counts stream_vect=split_ordered
v.db.select split_ordered separator=comma file=$work/split_ordered.csv
while read -r number _ _ x y; do
  r.path --quiet input=steps format=45degree raster_path=edge\$number start_coordinates=\$x,\$y
  r.path --quiet input=drainage format=45degree raster_path=watershed\$number start_coordinates=\$x,\$y
  r.drain --quiet input=dem output=drain\$number start_coordinates=\$x,\$y
  for path in edge watershed drain; do
    r.stats --quiet -1gn input=\$path\$number separator=comma output=$work/\$path\$number.csv
  done
done <$work/points.txt
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 || { echo "FAIL: grass"; tail -20 "$work/grass.log"; exit 1; }
grep "r.stream.extract:" "$work/grass.log"

python3 -I "$here/compare_streams.py" compare "$work"
