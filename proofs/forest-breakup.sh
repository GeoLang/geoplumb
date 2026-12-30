#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/forest-breakup.sh
# needs GRASS 8.4 beside GDAL
# forest_fragmentation and the diversity of a window on esa worldcover around bern in utm 32n at 10 m
# thresholds, fixed before the first run:
# forest_fragmentation with a radius of 1, 4 and 13 cells is the formula of riitters and others 2000 in every one of 10 by
# 10 km of cells, written out in numpy cell pair by cell pair. debian's GRASS has no r.forestfrag, which is an add-on
# shannon, simpson, pielou and richness in a window of 7 by 7 cells are those of numpy within 1e-12 on 3 by 3 km, and those
# of r.li with a moving window within 1e-9 where the whole window is inside the raster
set -euo pipefail

source "$(dirname "$0")/inputs.sh"
here=$(cd "$(dirname "$0")" && pwd)
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$worldcover"

area_cover=376000,5195000,386000,5205000 area_cut=380000,5199000,383000,5202000
for map in cover cut; do
  area=area_$map
  gdalwarp -q -t_srs EPSG:32632 -tr 10 10 -r near -te ${!area//,/ } -of COG -co COMPRESS=DEFLATE "$worldcover" "$work/$map.tif"
done
layer() {
  local area=area_$2
  cat <<TOML >>"$work/layers.toml"
[[layer]]
name = "$1"
source = { kind = "cog", path = "$work/$2.tif", value_kind = "categorical" }
gray = { min = 0.0, max = 6.0 }

[[layer.op]]
$3

TOML
  echo "$1 ${!area}" >>"$work/runs.txt"
}
for radius in 1 4 13; do
  layer forest$radius cover "kind = \"forest_fragmentation\"
forest_classes = [10.0]
radius = $radius"
done
for measure in shannon simpson pielou richness; do
  layer $measure cut "kind = \"focal\"
op = \"$measure\"
radius = 3"
done
while read -r name area; do
  "$geoplumb" run "$work/layers.toml" "$name" --bbox "$area" --crs EPSG:32632 --resolution 10 -o "$work/$name.tif"
done <"$work/runs.txt"

cat >"$work/grass.sh" <<GRASS
set -euo pipefail
mkdir -p \$HOME/.grass8/r.li
printf 'SAMPLINGFRAME 0|0|1|1\nSAMPLEAREA -1|-1|0.0233333333333333|0.0233333333333333\nMOVINGWINDOW\n' >\$HOME/.grass8/r.li/window
r.in.gdal --quiet input=$work/cut.tif output=cut
g.region raster=cut
for measure in shannon simpson pielou richness; do
  r.li.\$measure --quiet input=cut config=window output=\$measure
  r.out.gdal --quiet -c input=\$measure output=$work/grass_\$measure.tif format=GTiff type=Float64 nodata=-9999
done
GRASS
HOME=$work grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 \
  || { echo "FAIL: grass"; tail -20 "$work/grass.log"; exit 1; }

python3 -I "$here/compare_forest_breakup.py" "$work"
