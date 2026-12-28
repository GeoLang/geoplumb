#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/soil-loss.sh, needs GRASS 8.4 or later
# ls_factor on copernicus glo-30 in utm 32n at 30 m, over the alps and over the farmland between fribourg and bern, and
# on a plane, against the same equations on r.slope.aspect and r.watershed output and against r.watershed's length_slope,
# on straight slopes facing every 15 degrees, a cone and a funnel against the factor of their known length,
# then a soil loss layer with a soil raster of 500 m cells in another crs and land cover from esa worldcover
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
  [plane]=360000,5140000,363030,5141230
)
# 121.92 is the default of ls_factor, the plane is 1200 m long and shows lengths up to 304.8
declare -A longest_slope=([alps]=121.92 [farmland]=121.92 [plane]=304.8)
on_grid() {
  # <area> <resampling> <input> <output>
  gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te ${bounds[$1]//,/ } -r "$2" -of COG -co COMPRESS=DEFLATE "$3" "$4" \
    || { echo "FAIL: gdalwarp"; exit 1; }
}
on_grid alps bilinear "$dem" "$work/alps.tif"
on_grid farmland bilinear "$dem" "$work/farmland.tif"
on_grid farmland mode "$worldcover" "$work/cover.tif"
python3 -I "$here/compare_soil_loss.py" write "$work" || { echo "FAIL: inputs"; exit 1; }
on_grid farmland bilinear "$work/erodibility.tif" "$work/erodibility-on-grid.tif"

work_area() {
  # <west,south,east,north>
  printf 'work_area = { crs = "EPSG:32632", region = [%s.0], resolution = 30.0 }\n' "${1//,/.0, }"
}
terrain_op() {
  # <table> <op> [settings]
  printf '[[%s]]\nkind = "%s"\n%s\n' "$1" "$2" "${3:-}"
}
gray='gray = { min = 0.0, max = 1.0 }'
for area in alps farmland plane; do
  setting=""
  [ $area = plane ] && setting="longest_slope_metres = ${longest_slope[plane]}"
  cat >"$work/$area.toml" <<LAYERS
[[layer]]
name = "ls"
source = { kind = "cog", path = "$work/$area.tif" }
$gray
$(work_area "${bounds[$area]}")
$(terrain_op layer.op ls_factor "$setting")

[[layer]]
name = "area"
source = { kind = "cog", path = "$work/$area.tif" }
$gray
$(work_area "${bounds[$area]}")
$(terrain_op layer.op flow_accumulation 'partition = "multiple"')
LAYERS
done
cat >>"$work/farmland.toml" <<LAYERS

[[layer]]
name = "loss"
fanin = { kind = "combine", op = "multiply" }
$gray
$(work_area "${bounds[farmland]}")

[[layer.input]]
source = { kind = "cog", path = "$work/farmland.tif" }
$(terrain_op layer.input.op ls_factor)

[[layer.input]]
source = { kind = "cog", path = "$work/erodibility.tif" }

[[layer.input]]
source = { kind = "cog", path = "$work/cover.tif", value_kind = "categorical" }

[[layer.input.op]]
kind = "reclassify"
classes = [
    { min = 10.0, max = 11.0, value = 0.003 },
    { min = 30.0, max = 31.0, value = 0.05 },
    { min = 40.0, max = 41.0, value = 0.2 },
    { min = 50.0, max = 101.0, value = 0.0 },
]

[[layer.input]]
source = { kind = "cog", path = "$work/farmland.tif" }
$(terrain_op layer.input.op flow_accumulation)

[[layer.input.op]]
kind = "reclassify"
classes = [{ min = 0.0, max = 100000.0, value = 1.0 }]

[[layer.op]]
kind = "unary"
op = { multiply = 1000.0 }
LAYERS

shape_bounds=360000,5140000,363630,5143630
run_shapes() {
  local name layer
  for name in "$@"; do
    cat >"$work/$name.toml" <<LAYERS
[[layer]]
name = "ls"
source = { kind = "cog", path = "$work/$name.tif" }
$gray
$(work_area $shape_bounds)
[[layer.op]]
kind = "ls_factor"
longest_slope_metres = 1000000.0

[[layer]]
name = "area"
source = { kind = "cog", path = "$work/$name.tif" }
$gray
$(work_area $shape_bounds)
[[layer.op]]
kind = "flow_accumulation"
partition = "multiple"
LAYERS
    for layer in ls area; do
      "$geoplumb" run "$work/$name.toml" $layer --bbox $shape_bounds --crs EPSG:32632 --resolution 30 \
        -o "$work/$name-$layer.tif" >/dev/null || { echo "FAIL: geoplumb on $name"; return 1; }
    done
  done
}
run_layer() {
  local area=$1 layer=$2
  python3 -I -c '
import resource, subprocess, sys, time
start = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
seconds = time.monotonic() - start
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"{sys.argv[1]}: {seconds:.2f} s, peak {peak:.0f} MiB")
sys.exit(status)' "$area $layer" "$geoplumb" run "$work/$area.toml" "$layer" --bbox "${bounds[$area]}" --crs EPSG:32632 \
    --resolution 30 -o "$work/$area-$layer.tif"
}
run_grass() {
  local area=$1
  cat >"$work/$area-grass.sh" <<GRASS
set -e
export GRASS_VERBOSE=0
r.in.gdal input=$work/$area.tif output=dem
g.region raster=dem
r.slope.aspect elevation=dem dx=dx dy=dy precision=DCELL
r.watershed elevation=dem accumulation=accumulation
# half of the ground disturbed is the value at which its length exponent is the one of rusle
# a threshold is required, 111 cells are the 10 hectares at which the slope length ends in a stream
r.mapcalc expression="disturbed = 50"
r.watershed elevation=dem disturbed_land=disturbed max_slope_length=${longest_slope[$1]} threshold=111 length_slope=length_slope
for map in dx dy accumulation length_slope; do
  r.out.gdal -c -f input=\$map output=$work/$area-grass-\$map.tif type=Float64
done
GRASS
  grass --tmp-project "$work/$area.tif" --exec bash "$work/$area-grass.sh" 2>"$work/$area-grass.log" \
    || { cat "$work/$area-grass.log"; echo "FAIL: GRASS on $area"; return 1; }
}

jobs=()
for area in alps farmland plane; do
  run_layer $area ls & jobs+=($!)
  run_layer $area area & jobs+=($!)
  run_grass $area & jobs+=($!)
done
run_layer farmland loss & jobs+=($!)
run_shapes $(cd "$work" && ls shape-*.tif | sed 's/\.tif$//') & jobs+=($!)
failed=0
for job in "${jobs[@]}"; do wait "$job" || failed=1; done
[ $failed -eq 0 ] || { echo "PROOF FAIL"; exit 1; }
if python3 -I "$here/compare_soil_loss.py" compare "$work"; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
