#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/pyramid-shard.sh
# writes zooms 5 to 11 of copernicus glo-30 n46 e007, esa worldcover n45e006 and natural earth provinces with geoplumb
# pyramid, whole and with --shard in 2, 3, 7 and tiles + 3 parts. The parts of one count are processes writing into one
# directory, 7 at a time. The parts of a raster layer write zoom 11, and one --overviews-only process the zooms below.
# The bbox is wider than both rasters and has sea in the south, so every layer has empty tiles.
# thresholds, fixed before the first run: a second whole run equals the first, the parts' directory equals the whole
# run's in every path and byte, the tile counts the processes print add up to the whole run's, so no tile is written
# twice, every whole run has at least 2 equal tiles, as empty ones are, and --overviews-only without one empty zoom 11
# tile fails with its z/x/y.
# then times zooms 8 to 13 over the dem's extent, 3 rounds of one process on one cpu against 4 shards at once on one cpu
# each and the overview step on one cpu, and prints the medians. The times gate nothing, the tiles have to be equal
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT
require_inputs "$dem" "$worldcover" "$provinces"

cat >"$work/layers.toml" <<TOML
[[layer]]
name = "dem"
source = { kind = "cog", path = "$dem" }
gray = { min = 300.0, max = 4500.0 }

[[layer]]
name = "worldcover"
source = { kind = "cog", path = "$worldcover", value_kind = "categorical" }

[[layer]]
name = "provinces"
source = { kind = "geojson", path = "$provinces" }
TOML

pyramid() {
  local layer=$1 min_zoom=$2 output=$3
  shift 3
  "$geoplumb" pyramid "$work/layers.toml" "$layer" --bbox 5.5,42.5,9.5,47.5 --min-zoom "$min_zoom" --max-zoom 11 \
    -o "$output" "$@"
}
export -f pyramid
export geoplumb work

failed=0
for layer in dem worldcover provinces; do
  whole=$work/$layer.whole
  for output in "$whole" "$work/$layer.again"; do
    pyramid "$layer" 5 "$output" >"$output.log" 2>&1 || { cat "$output.log"; echo "FAIL: geoplumb pyramid on $layer"; exit 1; }
  done
  diff -r "$whole" "$work/$layer.again" >/dev/null || { echo "FAIL: two whole runs of $layer differ"; failed=1; }
  tiles=$(find "$whole" -type f | wc -l)
  equal=$(find "$whole" -type f -exec sha256sum {} + | cut -d' ' -f1 | sort | uniq -c | sort -rn | awk 'NR == 1 { print $1 }')
  [ "$equal" -gt 1 ] || { echo "INCONCLUSIVE: $layer has no two equal tiles"; exit 1; }
  shard_min_zoom=11
  [ "$layer" = provinces ] && shard_min_zoom=5
  for count in 2 3 7 $((tiles + 3)); do
    output=$work/$layer.$count
    verdict=PASS
    seq 0 $((count - 1)) | xargs -P 7 -I{} bash -c 'pyramid "$1" "$2" "$3" --shard "$4/$5" >"$3.part$4.log" 2>&1' _ \
      "$layer" "$shard_min_zoom" "$output" {} "$count" || verdict=FAIL
    if [ "$layer" != provinces ]; then
      pyramid "$layer" 5 "$output" --overviews-only >"$output.part-overviews.log" 2>&1 || verdict=FAIL
    fi
    printed=$(cat "$output".part*.log | awk '/ tiles written to / { sum += $1 } END { print sum + 0 }')
    diff -r "$whole" "$output" >"$output.diff" || verdict=FAIL
    [ "$printed" = "$tiles" ] || verdict=FAIL
    [ $verdict = PASS ] || failed=1
    echo "RESULT $layer in $count parts: $(find "$output" -type f | wc -l) files, $printed written, $(wc -l <"$output.diff") differ" \
      "from the whole run's $tiles, $equal of them the same tile $verdict"
    rm -rf "${work:?}/$layer.$count"
  done
done

holed=$work/holed
cp -r "$work/dem.whole" "$holed"
empty_tile=$(cd "$holed" && find 11 -name '*.png' -exec sha256sum {} + | sort | awk '
  { count[$1]++; path[$1] = $2 }
  END { for (hash in count) if (count[hash] > most) { most = count[hash]; common = path[hash] } print common }')
rm "${holed:?}/${empty_tile:?}"
verdict=FAIL
if ! message=$(pyramid dem 5 "$holed" --overviews-only 2>&1) && [[ $message == *"tile ${empty_tile%.png}"* ]]; then
  verdict=PASS
fi
[ $verdict = PASS ] || failed=1
echo "RESULT dem without the empty tile $empty_tile: $message $verdict"

timed() {
  local cpu=$1 min_zoom=$2 output=$3
  shift 3
  taskset -c "$cpu" "$geoplumb" pyramid "$work/layers.toml" dem --bbox 7.01,46.01,7.99,46.99 --min-zoom "$min_zoom" \
    --max-zoom 13 -o "$output" "$@" >/dev/null || echo failed >>"$work/timed.failed"
}
elapsed() { awk -v started="$1" -v ended="$2" 'BEGIN { print ended - started }'; }
median() { sort -g "$1" | sed -n 2p; }
for round in 1 2 3; do
  timed_whole=$work/timed_whole.$round timed_shards=$work/timed_shards.$round
  started=$EPOCHREALTIME
  timed 0 8 "$timed_whole"
  whole_ended=$EPOCHREALTIME
  for shard in 0 1 2 3; do timed "$shard" 13 "$timed_shards" --shard "$shard/4" & done
  wait
  shards_ended=$EPOCHREALTIME
  timed 0 8 "$timed_shards" --overviews-only
  overviews_ended=$EPOCHREALTIME
  elapsed "$started" "$whole_ended" >>"$work/whole.seconds"
  elapsed "$whole_ended" "$shards_ended" >>"$work/shards.seconds"
  elapsed "$shards_ended" "$overviews_ended" >>"$work/overviews.seconds"
  elapsed "$whole_ended" "$overviews_ended" >>"$work/both_steps.seconds"
  diff -r "$timed_whole" "$timed_shards" >/dev/null || echo differ >>"$work/timed.failed"
done
verdict=PASS
[ -e "$work/timed.failed" ] && { verdict=FAIL; failed=1; }
whole_seconds=$(median "$work/whole.seconds") both_seconds=$(median "$work/both_steps.seconds")
echo "RESULT dem times, $(find "$timed_whole" -type f | wc -l) tiles, $(find "$timed_whole/13" -type f | wc -l) at zoom 13:" \
  "one process $whole_seconds s ($(tr '\n' ' ' <"$work/whole.seconds")), 4 shards $(median "$work/shards.seconds") s and overviews" \
  "$(median "$work/overviews.seconds") s, together $both_seconds s ($(tr '\n' ' ' <"$work/both_steps.seconds"))," \
  "speedup $(awk -v whole="$whole_seconds" -v both="$both_seconds" 'BEGIN { printf "%.2f", whole / both }') $verdict"

[ $failed = 0 ] && { echo "PROOF PASS"; exit 0; }
echo "PROOF FAIL: see the FAIL lines above"
exit 1
