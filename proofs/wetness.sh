#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/wetness.sh, needs GRASS 8.4 or later
# wetness_index on straight slopes facing every 15 degrees, a cone and a funnel against ln(area per metre of contour / slope),
# on copernicus glo-30 in utm 32n at 30 m, over the alps and over the farmland between fribourg and bern, against
# r.topidx and the topographic index of r.watershed, and on the open water of esa worldcover against the slope alone
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"
here=$(dirname "$0")

declare -A bounds=(
  [alps]=360000,5140000,390000,5170000
  [farmland]=356000,5190000,386000,5205000
  [shapes]=360000,5140000,412920,5143630
)
on_grid() {
  # <area> <resampling> <input> <output>
  gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te ${bounds[$1]//,/ } -r "$2" -of COG -co COMPRESS=DEFLATE "$3" "$4" \
    || { echo "FAIL: gdalwarp"; exit 1; }
}
on_grid alps bilinear "$dem" "$work/alps.tif"
on_grid farmland bilinear "$dem" "$work/farmland.tif"
on_grid farmland mode "$worldcover" "$work/cover.tif"
python3 -I "$here/compare_wetness.py" write "$work" || { echo "FAIL: inputs"; exit 1; }

run_grass() {
  local area=$1
  cat >"$work/$area-grass.sh" <<GRASS
set -e
export GRASS_VERBOSE=0
r.in.gdal input=$work/$area.tif output=dem
g.region raster=dem
r.fill.dir input=dem output=once direction=directions
r.fill.dir input=once output=filled direction=directions --overwrite
r.topidx input=filled output=topidx
r.watershed elevation=filled tci=tci
for map in filled topidx tci; do
  r.out.gdal -c -f input=\$map output=$work/$area-grass-\$map.tif type=Float64
done
GRASS
  grass --tmp-project "$work/$area.tif" --exec bash "$work/$area-grass.sh" 2>"$work/$area-grass.log" \
    || { cat "$work/$area-grass.log"; echo "FAIL: GRASS on $area"; return 1; }
}
run_layer() {
  # <area> <dem> <output>
  cat >"$work/$3.toml" <<LAYERS
[[layer]]
name = "wetness"
source = { kind = "cog", path = "$work/$2.tif" }
gray = { min = 0.0, max = 20.0 }
work_area = { crs = "EPSG:32632", region = [${bounds[$1]//,/.0, }.0], resolution = 30.0 }

[[layer.op]]
kind = "wetness_index"
LAYERS
  python3 -I -c '
import resource, subprocess, sys, time
start = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
seconds = time.monotonic() - start
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"     {sys.argv[1]}: {seconds:.2f} s, peak {peak:.0f} MiB")
sys.exit(status)' "$3" "$geoplumb" run "$work/$3.toml" wetness --bbox "${bounds[$1]}" --crs EPSG:32632 \
    --resolution 30 -o "$work/$3.tif"
}
run_area() {
  # both programs get the ground r.fill.dir filled, since r.topidx loses the water of every depression
  run_grass "$1" && gdal_translate -q -of COG "$work/$1-grass-filled.tif" "$work/$1-filled.tif" \
    && run_layer "$1" "$1-filled" "$1-ours"
}

jobs=()
for area in alps farmland shapes; do run_area $area & jobs+=($!); done
run_layer farmland farmland farmland-ground & jobs+=($!)
run_layer alps alps alps-ground & jobs+=($!)
failed=0
for job in "${jobs[@]}"; do wait "$job" || failed=1; done
[ $failed -eq 0 ] || { echo "PROOF FAIL"; exit 1; }
if python3 -I "$here/compare_wetness.py" compare "$work"; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
