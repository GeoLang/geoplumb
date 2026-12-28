#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/drainage.sh, needs GRASS 8.4 or later
# the hydrology ops with depressions = "breach" and partition = "multiple" against r.watershed on copernicus glo-30 in
# utm 32n at 30 m, then breach and fill on the same dem with walls of at most 15 m across its wide valleys, at five sets
# of sites, and on a noisy plain with a known channel
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"
here=$(dirname "$0")

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te 360000 5140000 390000 5170000 -r bilinear -of COG -co COMPRESS=DEFLATE \
  "$dem" "$work/alps.tif" || { echo "FAIL: gdalwarp"; exit 1; }

export_layers() {
  # <dem name> <west,south,east,north> <op>-<depressions>[-multiple]..., writes <dem name>-<layer>.tif for each layer
  local name=$1 bounds=$2 layer op depressions partition
  shift 2
  : >"$work/$name.toml"
  for layer in "$@"; do
    IFS=- read -r op depressions partition <<<"$layer"
    cat >>"$work/$name.toml" <<LAYER
[[layer]]
name = "$layer"
source = { kind = "cog", path = "$work/$name.tif" }
gray = { min = 0.0, max = 1.0 }
work_area = { crs = "EPSG:32632", region = [${bounds//,/.0, }.0], resolution = 30.0 }

[[layer.op]]
kind = "flow_$op"
depressions = "$depressions"
${partition:+partition = \"$partition\"}

LAYER
  done
  local failed=0 jobs=()
  for layer in "$@"; do
    python3 -I -c '
import resource, subprocess, sys, time
start = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
seconds = time.monotonic() - start
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"{sys.argv[1]}: {seconds:.2f} s, peak {peak:.0f} MiB")
sys.exit(status)' "$name $layer" "$geoplumb" run "$work/$name.toml" "$layer" --bbox "$bounds" --crs EPSG:32632 \
      --resolution 30 -o "$work/$name-$layer.tif" &
    jobs+=($!)
  done
  for job in "${jobs[@]}"; do wait "$job" || failed=1; done
  [ $failed -eq 0 ] || { echo "FAIL: geoplumb on $name"; exit 1; }
}

run_grass() {
  # <dem name>, writes <dem name>-grass-{single,multiple,direction}.tif
  local name=$1
  cat >"$work/$name-grass.sh" <<GRASS
set -e
export GRASS_VERBOSE=0
r.in.gdal input=$work/$name.tif output=dem
g.region raster=dem
start=\$(date +%s.%N)
r.watershed -s elevation=dem accumulation=single drainage=direction
echo "$name r.watershed -s: \$(python3 -I -c "import time; print(f'{time.time() - \$start:.2f} s')")"
r.watershed elevation=dem accumulation=multiple
for map in single multiple direction; do
  r.out.gdal -c -f input=\$map output=$work/$name-grass-\$map.tif type=Float64
done
GRASS
  grass --tmp-project "$work/$name.tif" --exec bash "$work/$name-grass.sh" 2>"$work/$name-grass.log" \
    || { cat "$work/$name-grass.log"; echo "FAIL: r.watershed on $name"; exit 1; }
}

alps=360000,5140000,390000,5170000
whole="direction-fill direction-breach accumulation-fill accumulation-breach accumulation-breach-multiple"
export_layers alps $alps $whole
run_grass alps
python3 -I "$here/drainage_walls.py" "$work" || { echo "FAIL: walls"; exit 1; }
export_layers plain 360000,5140000,369000,5149000 $whole
run_grass plain
jobs=()
for name in level-{1..5} graded-{1..5}; do
  { export_layers "$name" $alps accumulation-fill accumulation-breach && run_grass "$name"; } >"$work/$name.log" 2>&1 &
  jobs+=($!)
done
for job in "${jobs[@]}"; do wait "$job" || { cat "$work"/level-?.log "$work"/graded-?.log; echo "FAIL: walls"; exit 1; }; done
if python3 -I "$here/compare_drainage.py" "$work"; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
