#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/gap-fill.sh
# stac layers with the gapfill composite against r.series.interp and t.rast.gapfill, on a made series with known values
# and on the sentinel-2 series proofs/fetch-sentinel2-series.sh downloads. gap_fill.py has the checks and thresholds.
# with GEOPLUMB_PROOF_PICTURES set, pictures of one date before and after are written there
set -uo pipefail

: "${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}"
series=${GEOPLUMB_PROOF_DATA:?set GEOPLUMB_PROOF_DATA to the directory proofs/fetch-sentinel2-series.sh downloads into}/sentinel2-series
[ -s "$series/scenes.txt" ] || { echo "FAIL: no series in $series, run proofs/fetch-sentinel2-series.sh"; exit 1; }
here=$(cd "$(dirname "$0")" && pwd)
work=$(mktemp -d)
server=
trap '[ -n "$server" ] && kill "$server"; rm -rf "$work"' EXIT
mkdir "$work/api"

python3 -I "$here/stac_scenes.py" "$work/api" "$work/port" &
server=$!
for _ in $(seq 100); do [ -s "$work/port" ] && break; sleep 0.1; done
[ -s "$work/port" ] || { echo "FAIL: the stac server did not start"; exit 1; }

python3 -I "$here/gap_fill.py" "$work" "$series" "$(cat "$work/port")"
status=$?
case $status in
  0) echo "PROOF PASS" ;;
  3) echo "PROOF FAIL: see the FAIL lines above" ;;
  *) echo "PROOF FAIL: the checks stopped with $status" ;;
esac
exit $((status != 0))
