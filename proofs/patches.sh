#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/patches.sh
# needs the example raster_op beside it, cargo build --release -p geoplumb-server --bin geoplumb --example raster_op
# needs GRASS 8.4 beside GDAL
# 10 by 10 km of esa worldcover around bern in utm 32n at 10 m, and the op patches with cells that touch at their sides
# thresholds, fixed before the first run:
# the patches are the clumps of r.clump in every cell, and those of r.clump -d when cells touch at their corners too, with
# the water emptied
# size, perimeter and shape of each patch are those of r.object.geometry -m, and the numbers of the report those of
# r.li.patchnum, patchdensity, mps, padsd, edgedensity -b, shannon, simpson, pielou and richness, all within the last
# digit GRASS prints: both count the same cells
# the distance of each patch to the next of its class is the least of r.distance between the clumps, on a cut of 3 by 3 km,
# since r.distance compares every pair of cells
# changed after the first run, each with a check of its cause:
# r.li prints 15 digits and its squares are summed in another order, so 1e-12 of the value is allowed too
# r.li.edgedensity with a patch_type counts only the left and upper sides of the class, and gives half. the class alone on
# an empty map has all its sides, and its density there times the share of the class is the density on the map
# r.distance compares a cell with the one two rows above it in place of the one below, and leaves out cells at the lower
# rim of a clump. the distances are compared with those of all rim cells in numpy, and r.distance with those of its cells
# 3000 by 3000 cells of the file as they are have too many corners for a map: the result has no features, and the same
# report as with a smallest patch for the map that leaves few enough
set -euo pipefail

source "$(dirname "$0")/inputs.sh"
here=$(cd "$(dirname "$0")" && pwd)
raster_op=$(dirname "${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a release geoplumb}")/examples/raster_op
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$worldcover"

warp() {
  gdalwarp -q -t_srs EPSG:32632 -tr 10 10 -r near -te "${@:3}" -of COG -co COMPRESS=DEFLATE "$1" "$work/$2.tif"
}
warp "$worldcover" cover 376000 5195000 386000 5205000
warp "$worldcover" cut 380000 5199000 383000 5202000
gdal_calc.py --quiet -A "$work/cover.tif" --calc "A*(A!=80)" --NoDataValue 0 --outfile "$work/water.tif"
gdal_translate -q -of COG "$work/water.tif" "$work/dry.tif"

for map in cover cut dry; do
  touching=sides
  [ $map = dry ] && touching=sides_and_corners
  python3 -I "$here/compare_patches.py" run "$raster_op" "$work/$map.tif" \
    "{\"kind\": \"patches\", \"connectedness\": \"$touching\"}" "$work/$map.geojson" "$work/$map.json"
  ogr2ogr -t_srs EPSG:32632 "$work/$map.gpkg" "$work/$map.geojson" -nln patches
done

gdal_translate -q -srcwin 12000 12000 3000 3000 -of COG -co COMPRESS=DEFLATE "$worldcover" "$work/large.tif"
for smallest in 0 200000; do
  python3 -I "$here/compare_patches.py" run "$raster_op" "$work/large.tif" \
    "{\"kind\": \"patches\", \"smallest_drawn_square_metres\": $smallest}" "$work/large-$smallest.geojson" "$work/large-$smallest.json"
done

cat >"$work/grass.sh" <<GRASS
set -euo pipefail
mkdir -p \$HOME/.grass8/r.li
printf 'SAMPLINGFRAME 0|0|1|1\nSAMPLEAREA 0.0|0.0|1.0|1.0\n' >\$HOME/.grass8/r.li/whole
clumps() {
  r.in.gdal --quiet input=$work/\$1.tif output=\$1
  g.region raster=\$1
  r.clump --quiet \$2 input=\$1 output=clumps_\$1
  r.out.gdal --quiet -c input=clumps_\$1 output=$work/clumps_\$1.tif format=GTiff type=Int32 nodata=0
  r.object.geometry -m --quiet input=clumps_\$1 output=$work/geometry_\$1.txt separator=comma
}
index() {
  echo "\$1 \$2 \$(cut -d'|' -f2 \$HOME/.grass8/r.li/output/index)" >>$work/indices.txt
}
clumps cut ""
clumps dry -d
clumps cover ""
for module in patchnum patchdensity mps padsd shannon simpson pielou richness; do
  r.li.\$module --quiet --overwrite input=cover config=whole output=index
  index map \$module
done
r.li.edgedensity -b --quiet --overwrite input=cover config=whole output=index
index map edgedensity
for class in \$(r.stats -n --quiet input=cover); do
  r.li.edgedensity -b --quiet --overwrite input=cover config=whole output=index patch_type=\$class
  index \$class edgedensity
  r.mapcalc --quiet --overwrite "only = if(cover == \$class, \$class, null())"
  r.li.edgedensity -b --quiet --overwrite input=only config=whole output=index
  index \$class edgedensity_alone
  for module in patchnum mps padsd; do
    r.li.\$module --quiet --overwrite input=only config=whole output=index
    index \$class \$module
  done
done
g.region raster=cut
for class in \$(r.stats -n --quiet input=cut); do
  r.mapcalc --quiet --overwrite "of_class = if(cut == \$class, clumps_cut, null())"
  r.distance --quiet map=of_class,of_class separator=comma >>$work/distances.txt
done
GRASS
HOME=$work grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 \
  || { echo "FAIL: grass"; tail -20 "$work/grass.log"; exit 1; }

python3 -I "$here/compare_patches.py" compare "$work"
