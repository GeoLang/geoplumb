#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/groundwater.sh
# groundwater_level and groundwater_pollution written by geoplumb run, checked against exact solutions, against a mass
# balance added up here from the written levels, and against grass r.gwflow and r.solute.transport. needs grass 8.4 and
# the example raster_op beside geoplumb, cargo build --release -p geoplumb-server --bin geoplumb --example raster_op
#
# limits, and why, written before the first comparison:
# dupuit 1862: 1 mm, the flow between two cells is the parabola itself
# theis 1935: 3% where the level falls by over 5 cm, at 50 m or more from the well, five cells. each step in time is 1.15
# times the one before it and the fall lags half a step, which is 0.07 on the well function
# mass balance: 0.1% of the water that seeps in, what the op itself refuses at
# r.gwflow confined: 1 cm on levels hundreds of metres apart, both have the same volumes and the same mean conductivity
# r.gwflow unconfined: 99% of the cells within 0.5 m, the two take another mean of the depth of two cells
# ogata and banks 1961: 2% of the concentration at the source
# a spill in a uniform flow: 5% of the highest concentration of the exact cloud, which is three cells wide across the flow
# the same spill at 45 degrees to the cells: its centre within a cell and its width along the flow within 3%, and 20% for the
# width across it, since a kernel test with cells as large as the dispersivity along the flow gave 15% there
# the highest concentration of that spill: from 20% below to 3% above the exact one. an earlier run printed 16% below. a
# cloud that is too weak can hide a polluted well, and nothing in the method makes it too strong at an angle to the cells
# a spill on cells of 30 m with a dispersivity of 10 m: less than two thirds of the exact highest concentration, since a run
# of the op gave 45%, and the note that the result does not call a well clean. on cells of 5 m, which gave 94%, within 10%
# and without the note
# a river between a pollutant and a well: over 0.1 mg/l in the well without the river, 0 with it, and the note about rivers
# level ground 5 km wide with a river in its middle: 1 mm, the level is a parabola up to the ground and level from there on
# r.solute.transport: its cloud is upstream weighted and wider, so its centre has to be within two cells of ours
#
# changed after the first comparison, all limits stayed:
# the confined layer lies below every river, since r.gwflow counts a layer as full only where the level is above its top
# drain_leak of r.gwflow is 0.01 1/s and not 0.0001, which left the water of its springs up to 2.6 m above the ground
# the rest of the difference in the confined layer is the mean of two thicknesses, harmonic here and arithmetic in r.gwflow
# the pumped layer is 2.4 km wide and the cut 6 km, for the time r.gwflow takes
set -uo pipefail

here=$(dirname "$0")
source "$here/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

min_x=360000 min_y=5140020 max_x=390000 max_y=5170020
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $min_x $min_y $max_x $max_y -r bilinear -ot Float64 "$dem" "$work/dem.tif" ||
  { echo "FAIL: gdalwarp"; exit 1; }
gdal_translate -q -of COG -co COMPRESS=DEFLATE "$work/dem.tif" "$work/dem-cog.tif"
cat >"$work/streams.toml" <<EOF
[[layer]]
name = "area"
source = { kind = "cog", path = "$work/dem-cog.tif" }
gray = { min = 0.0, max = 1.0 }
work_area = { crs = "EPSG:32632", region = [$min_x.0, $min_y.0, $max_x.0, $max_y.0], resolution = 30.0 }
[[layer.op]]
kind = "flow_accumulation"
EOF
"$geoplumb" run "$work/streams.toml" area --bbox $min_x,$min_y,$max_x,$max_y --crs EPSG:32632 --resolution 30 -o "$work/area.tif" >/dev/null ||
  { echo "FAIL: flow accumulation"; exit 1; }

proof() { python3 -I "$here/groundwater.py" "$1" "$work"; }
proof inputs || { echo "FAIL: inputs"; exit 1; }

# runs a command and prints its wall clock and peak resident memory
measured() {
  python3 -I -c '
import resource, subprocess, sys, time
begin = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
seconds, peak = time.monotonic() - begin, resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"{sys.argv[1]}: {seconds:.1f} s, {peak:.0f} MiB at the peak")
sys.exit(status)
' "$@"
}
raster_op=$(dirname "$geoplumb")/examples/raster_op
while read -r name; do
  "$raster_op" "$work/$name.json" "$work/$name-top.tif" "$work/$name.tif" >"$work/$name-report.json" ||
    { echo "FAIL: raster op $name"; exit 1; }
done <"$work/raster-ops.txt"
while read -r name bbox resolution; do
  measured "geoplumb $name" "$geoplumb" run "$work/layers.toml" "$name" --bbox "$bbox" --crs EPSG:32632 --resolution "$resolution" \
    -o "$work/$name.tif" || { echo "FAIL: export of $name"; exit 1; }
done <"$work/layers.txt"

pids=()
for case in theis cut cloud oblique; do
  measured "grass $case" grass --tmp-project "$work/$case-top.tif" --exec bash "$work/$case-grass.sh" 2>"$work/$case.log" & pids+=($!)
done
for pid in "${pids[@]}"; do wait "$pid" || { tail -20 "$work"/{theis,cut,cloud,oblique}.log; echo "FAIL: grass"; exit 1; }; done
proof compare
