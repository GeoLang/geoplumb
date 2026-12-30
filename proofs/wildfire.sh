#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/wildfire.sh
# needs GRASS 8.4 beside GDAL
# copernicus glo-30 warped to a 1000 x 1000 cut of utm 32n at 30 m, and esa worldcover as the map of fuel.
# thresholds, fixed before the first run:
# the exercises on pages 57 and 58 of rothermel 1983, int-gtr-143, print chains an hour with one decimal or none, and
# fire_spread_rate is within half of the last digit and 0.05 percent for the metres of a chain
# r.ros on facets of whole degrees of slope and aspect: it writes whole cm/min, cut off, with 30.5 cm to a foot in
# place of 30.48, so its rate is within 1 cm/min and 0.1 percent, and its heading within 1 degree.
# its living fuel of model 7 has 1500 square feet a cubic foot where table 7 of albini 1976 has 1550, which is up to 0.6
# percent, found after the first run. its raster of living
# fuel is one, so grass and shrubs have the same moisture
# r.ros on the alps reads slope and aspect as whole degrees. half a degree is 4 percent of the slope factor at 30
# degrees and more on gentler slopes, where the wind is most of the rate: median within 1 percent, 99 percent within 10
# fire_arrival_time on level ground against the ellipse worked out here: never early, 1 percent late on average and 6
# percent at most, the detour of its moves
# r.spread draws another ellipse than anderson's, so it gets the base rate that makes them the same. it knows no
# distance along a slope, so both run on heights divided by ten, where that is under 1 percent. it samples a move at
# one cell a row or column and not at every cell it crosses, the first of them twice and its last cell never. over one fuel that is the same: median within 1 percent and
# 99 percent of the cells within 3. in the mosaic of fuel of the alps its minutes are fewer than its ways take, seen in
# the second run. its ways to 300 places are timed at the cells it samples, which are its own minutes within 1 percent
# in 95 percent of them, and over every cell crossed, which is printed
# how late the hours are in a patchwork of fuel is measured on level ground against the same patches in cells cut 3 by
# 3, whose centres lie closer to the edges of a patch: never more than 1 percent early in 99 percent of the cells,
# median within 3 percent and 99 percent of the cells at most 15 percent late, fixed before the first run with it
# fire_path: the hours worked out in numpy along its line over the full heights are its hours within 0.2 percent, and
# the cells of r.spreadpath over the low heights lie within 10 cells of its line on average, since two ways of nearly
# the same time can lie apart
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"
west=360000 south=5140020 east=390000 north=5170020
region="$west $south $east $north"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $region -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/dem.tif" \
  || { echo "FAIL: gdalwarp dem"; exit 1; }
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te $region -r near -of COG -co COMPRESS=DEFLATE "$worldcover" "$work/cover.tif" \
  || { echo "FAIL: gdalwarp cover"; exit 1; }
python3 -I "$(dirname "$0")/compare_wildfire.py" prepare "$work" || { echo "FAIL: test rasters"; exit 1; }

measured() {
  python3 -I -c '
import resource, subprocess, sys, time
begin = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
seconds, peak = time.monotonic() - begin, resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"{sys.argv[1]}: {seconds:.2f} s, {peak:.0f} MiB at the peak")
sys.exit(status)
' "$@"
}
# the script writes layers.toml with one layer for each output and the bbox of each in runs.txt
pids=()
while read -r layer bbox cell suffix; do
  "$geoplumb" run "$work/layers.toml" "$layer" --bbox "$bbox" --crs EPSG:32632 --resolution "$cell" -o "$work/$layer.$suffix" \
    >"$work/$layer.log" 2>&1 || { echo "FAIL: $layer"; cat "$work/$layer.log"; exit 1; } &
  pids+=($!)
done <"$work/runs.txt"
for pid in "${pids[@]}"; do wait "$pid" || exit 1; done
for layer in alps-hours alps-rate; do
  measured "geoplumb $layer, 1000 x 1000 cells" "$geoplumb" run "$work/layers.toml" $layer --bbox "$west,$south,$east,$north" \
    --crs EPSG:32632 --resolution 30 -o "$work/alone.tif" || { echo "FAIL: $layer alone"; exit 1; }
done
python3 -I "$(dirname "$0")/compare_wildfire.py" ellipses "$work" || { echo "FAIL: ellipses"; exit 1; }

cat >"$work/facets.sh" <<EOF
set -eu
for name in model slope aspect; do r.in.gdal --quiet input=$work/facets-\$name.tif output=\$name; done
g.region raster=model
source $work/weather.sh
r.ros --quiet model=model moisture_1h=thin moisture_10h=middle moisture_100h=thick moisture_live=living velocity=velocity \
  direction=direction slope=slope aspect=aspect base_ros=base max_ros=max direction_ros=heading
for name in base max heading; do r.out.gdal --quiet -c input=\$name output=$work/facets-\$name.tif format=GTiff type=Int32 nodata=-1; done
EOF
cat >"$work/alps.sh" <<EOF
set -eu
r.in.gdal --quiet input=$work/dem.tif output=dem
r.in.gdal --quiet input=$work/alps-model.tif output=model
g.region raster=dem
source $work/weather.sh
r.slope.aspect --quiet elevation=dem slope=slope aspect=aspect
r.ros --quiet model=model moisture_1h=thin moisture_10h=middle moisture_100h=thick moisture_live=living velocity=velocity \
  direction=direction slope=slope aspect=aspect base_ros=base max_ros=max direction_ros=heading
for name in max heading; do r.out.gdal --quiet -c input=\$name output=$work/alps-\$name.tif format=GTiff type=Int32 nodata=-1; done
EOF
spread() {
  cat <<EOF
set -eu
for name in base max heading start; do r.in.gdal -o --quiet input=$work/$1-ellipse-\$name.tif output=\$name; r.null --quiet map=\$name null=0; done
g.region raster=base
begin=\$(date +%s)
r.spread --quiet base_ros=base max_ros=max direction_ros=heading start=start lag=100000000 $2 output=minutes x_output=back_x y_output=back_y
echo "r.spread $2 on $1: \$((\$(date +%s) - begin)) s"
r.out.gdal --quiet -c input=minutes output=$work/$1-$3.tif format=GTiff type=Float64 nodata=-1
if [ $1 = low ]; then
  r.spreadpath --quiet x_input=back_x y_input=back_y coordinates=$(cat "$work/destination.txt") output=way
  for name in x y; do r.out.gdal --quiet -c input=back_\$name output=$work/$1-$3-\$name.tif format=GTiff type=Float64 nodata=-1; done
  r.out.gdal --quiet -c input=way output=$work/$1-$3-way.tif format=GTiff type=Int32 nodata=-1
fi
EOF
}
spread level "" grass >"$work/level.sh"
spread level "least_size=7 comp_dens=1.0" grass-dense >"$work/level-dense.sh"
spread low "least_size=7 comp_dens=0.5" grass >"$work/low.sh"
spread smooth "least_size=7 comp_dens=0.5" grass >"$work/smooth.sh"
pids=()
for script in facets alps level level-dense low smooth; do
  case $script in facets) project=$work/facets-model.tif ;; alps) project=$work/dem.tif ;; *) project=XY ;; esac
  { grass --tmp-project "$project" --exec bash "$work/$script.sh" >"$work/$script.log" 2>&1 \
    || { tail -20 "$work/$script.log"; echo "FAIL: grass $script"; exit 1; }; } &
  pids+=($!)
done
for pid in "${pids[@]}"; do wait "$pid" || exit 1; done
grep -h '^r.spread' "$work"/*.log

python3 -I "$(dirname "$0")/compare_wildfire.py" compare "$work"
status=$?
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
