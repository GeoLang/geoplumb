#!/usr/bin/env bash
# usage: GEOPLUMB_PROOF_DATA=<directory> proofs/fetch-sentinel2-series.sh
# the series gap-fill.sh reads: red, nir and scl of the 31 sentinel-2 l2a scenes of one orbit over farmland west of bern,
# april to august 2024, cut to 5.12 km from the public cogs earth search lists, 20 MB
set -euo pipefail

series=${GEOPLUMB_PROOF_DATA:?set GEOPLUMB_PROOF_DATA to the directory the inputs go into}/sentinel2-series
search="https://earth-search.aws.element84.com/v1/search?collections=sentinel-2-l2a&bbox=7.25,46.95,7.251,46.951&datetime=2024-04-01T00:00:00Z/2024-09-01T00:00:00Z&limit=100"
mkdir -p "$series"
export GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR

python3 -I - "$search" >"$series/scenes.txt" <<'PYTHON'
import json, sys, urllib.request
for item in json.load(urllib.request.urlopen(sys.argv[1]))["features"]:
    print(item["properties"]["datetime"], *(item["assets"][asset]["href"] for asset in ("red", "nir", "scl")))
PYTHON

while read -r datetime red nir scl <&3; do
  for pair in "red $red" "nir $nir" "scl $scl"; do
    read -r band href <<<"$pair"
    gdal_translate -q -projwin 364000 5203960 369120 5198840 -a_nodata 0 -of COG -co COMPRESS=DEFLATE \
      "/vsicurl/$href" "$series/${datetime%%T*}.$band.tif"
  done
done 3<"$series/scenes.txt"
echo "$(wc -l <"$series/scenes.txt") scenes in $series"
