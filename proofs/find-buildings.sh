#!/usr/bin/env bash
# usage: FIND_BUILDINGS_BIN=<example find_buildings> ORT_DYLIB_PATH=<libonnxruntime.so> GEOPLUMB_PROOF_DATA=<directory> proofs/find-buildings.sh
# two swissimage photos of chur, 1 by 2 km with cells of 0.1 m, and the model of panoptes' release weights-buildings-v2
# find_buildings is killed after its first part and started again, then checked: the first part is not computed again, at least
# 99.5% of the cells agree with onnxruntime in python on the photo averaged by gdal, and the run took under 1024 MiB
# the op and python run at the same time on four processors each, so it needs eight
set -euo pipefail

program=${FIND_BUILDINGS_BIN:?set FIND_BUILDINGS_BIN to cargo build --release -p geoplumb-server --features onnx --example find_buildings}
data=${GEOPLUMB_PROOF_DATA:?set GEOPLUMB_PROOF_DATA to a directory for the inputs}
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

model=$data/panoptes-buildings-v2.onnx
[ -s "$model" ] || curl -sSfL -o "$model" https://github.com/GeoLang/panoptes/releases/download/weights-buildings-v2/panoptes-buildings-v2.onnx
echo "1995e8c2b4962af5871306ee0cece8188d4a17ad0f1049b75491d5673566b01c  $model" | sha256sum -c --quiet
photo=$data/chur-photo.tif
if [ ! -s "$photo" ]; then
  for tile in 2759-1190 2759-1191; do
    name=swissimage-dop10_2022_$tile
    curl -sSfL -o "$work/$tile.tif" "https://data.geo.admin.ch/ch.swisstopo.swissimage-dop10/$name/${name}_0.1_2056.tif"
  done
  gdalbuildvrt -q "$work/photo.vrt" "$work"/2759-119?.tif
  gdal_translate -q -of COG -co COMPRESS=DEFLATE -co OVERVIEW_RESAMPLING=AVERAGE "$work/photo.vrt" "$work/photo.tif"
  mv "$work/photo.tif" "$photo"
fi

taskset -c 4-7 python3 -I "$here/find_buildings.py" expect "$photo" "$model" "$work/expected.npy" &
expected=$!
mkdir "$work/parts"
taskset -c 0-3 "$program" "$photo" "$model" "$work/parts" "$work/buildings.geojson" >"$work/stopped.log" 2>&1 &
stopped=$!
until [ -e "$work/parts/0.mask" ]; do
  kill -0 $stopped 2>/dev/null || { cat "$work/stopped.log"; echo "FAIL: ended before its first part"; exit 1; }
  sleep 0.2
done
kill -9 $stopped
wait $stopped || true
[ ! -e "$work/parts/1.mask" ] || { echo "FAIL: stopped too late to show anything"; exit 1; }
first_part=$(stat -c %y "$work/parts/0.mask")

python3 -I "$here/find_buildings.py" run taskset -c 0-3 "$program" "$photo" "$model" "$work/parts" "$work/buildings.geojson"
[ "$first_part" = "$(stat -c %y "$work/parts/0.mask")" ] || { echo "FAIL: the first part was computed again"; exit 1; }
wait $expected
python3 -I "$here/find_buildings.py" compare "$work/expected.npy" "$work/parts"
echo PASS
