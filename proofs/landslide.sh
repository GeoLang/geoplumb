#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/landslide.sh, needs GRASS 8.4 or later
# landslide_rain on copernicus glo-30 in utm 32n at 30 m over the alps, with the default soil and with a soil held by roots,
# against the equation of montgomery and dietrich 1994 on the slopes of r.slope.aspect and the accumulation of r.watershed,
# which is what the grass add-on r.shalstab computes without a cohesion, on straight slopes against the exact rain,
# and the states around a hole cut into the heights
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"
bounds=360000,5140000,390000,5170000
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te ${bounds//,/ } -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/alps.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }

python3 -I "$(dirname "$0")/compare_landslide.py" write "$work" || { echo "FAIL: inputs"; exit 1; }

layer() {
  # <name> <heights> [settings]
  printf '[[layer]]\nname = "%s"\nsource = { kind = "cog", path = "%s" }\ngray = { min = 0.0, max = 400.0 }\n' "$1" "$work/$2.tif"
  printf 'work_area = { crs = "EPSG:32632", region = [%s.0], resolution = 30.0 }\n' "${bounds//,/.0, }"
  printf '[[layer.op]]\nkind = "landslide_rain"\n%s\n' "${3:-}"
}
# compare_landslide.py has the same soils
slopes=(roof-0 roof-20 roof-45)
{
  layer default alps
  layer holed-default holed
  for slope in "${slopes[@]}"; do layer "$slope-rain" "$slope"; done
  layer roots alps $'soil_depth_metres = 1.5\nsoil_kilograms_per_cubic_metre = 1800.0\nfriction_angle_degrees = 35.0\ncohesion_kilopascals = 4.0\nconductivity_metres_per_day = 20.0'
} >"$work/layers.toml"

run_layer() {
  python3 -I -c '
import resource, subprocess, sys, time
start = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
seconds = time.monotonic() - start
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"     {sys.argv[1]}: {seconds:.2f} s, peak {peak:.0f} MiB")
sys.exit(status)' "$1" "$geoplumb" run "$work/layers.toml" "$1" --bbox $bounds --crs EPSG:32632 --resolution 30 -o "$work/$1.tif"
}
run_grass() {
  cat >"$work/grass.sh" <<GRASS
set -e
export GRASS_VERBOSE=0
r.in.gdal input=$work/alps.tif output=dem
g.region raster=dem
r.slope.aspect elevation=dem slope=slope min_slope=0 precision=DCELL
r.watershed elevation=dem accumulation=accumulation
for map in slope accumulation; do
  r.out.gdal -c -f input=\$map output=$work/grass-\$map.tif type=Float64
done
GRASS
  grass --tmp-project "$work/alps.tif" --exec bash "$work/grass.sh" 2>"$work/grass.log" \
    || { cat "$work/grass.log"; echo "FAIL: GRASS"; return 1; }
}

jobs=()
run_layer default & jobs+=($!)
run_layer holed-default & jobs+=($!)
run_layer roots & jobs+=($!)
for slope in "${slopes[@]}"; do run_layer "$slope-rain" & jobs+=($!); done
run_grass & jobs+=($!)
failed=0
for job in "${jobs[@]}"; do wait "$job" || failed=1; done
[ $failed -eq 0 ] || { echo "PROOF FAIL"; exit 1; }
if python3 -I "$(dirname "$0")/compare_landslide.py" compare "$work"; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
