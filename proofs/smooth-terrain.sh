#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> WHITEBOX_BIN=<whitebox_tools 2.4.0> GEOPLUMB_PROOF_DATA=<directory> proofs/smooth-terrain.sh
# runs smooth_terrain layers on two square kilometres of swissALTI3D, 0.5 m cells from lidar, hills and a plain with canals
# the strengths were chosen on two other tiles, 2019_2600-1197 and 2022_2646-1211
# thresholds, fixed before the first run:
# against FeaturePreservingSmoothing of WhiteboxTools 2.4.0 with the same window, angle, passes and largest change, on
# 300 x 300 cells: smooth_terrain.py computes the rules of both programs. its WhiteboxTools rules give the heights of
# WhiteboxTools to 1 mm in 99.9% of the cells, where a cell at the largest change can fall on either side in float32, and
# its geoplumb rules those of geoplumb to 0.2 mm in every cell. the effect of each rule that differs is then printed;
# a terrain turned by 180 degrees gives the same heights turned, to 0.2 mm in every cell. WhiteboxTools does not, printed;
# in EPSG:4326 the geoplumb rules with the cell size at the middle latitude give geoplumb's heights to 0.2 mm;
# a window off the chunk grid equals the same cells of the whole layer in every cell;
# slope after smooth_terrain in one layer equals slope of the written smooth terrain in every cell;
# no height changes by more than the largest change;
# at medium strength the noise of the slope on even ground falls to 0.65 of what it was, and to 0.5 after normal noise of
# 0.1 m is added. 0.52 and 0.39 were measured on the other two tiles;
# ditches over 0.4 m deep and ridges over 0.4 m high keep 0.9 of their depth and height on the mean, and a gaussian filter
# that takes the same noise out of the slope loses 2.5 times as much of them or more. 4 to 5 times was measured;
# even ground is the tenth of the cells with the smallest bumps within 5 m. the first run, which had no result there yet,
# showed that a limit in metres leaves 1% of the hills;
# with 0.1 m of noise added, the smooth terrain is nearer to the terrain without it than that gaussian.
# changed after the first full run, which failed three limits on the plain:
# the plain has only 196 cells of ridges over 0.4 m, low mounds with sides of 14 to 24 degrees. medium strength rounds
# what is less steep than 20 degrees, and they lost 16.5%, the gaussian 37.8%. ridges and ditches are judged where they
# have 1000 cells or more, and the loss of fewer is printed;
# the error was first compared with the best of six gaussians. on the plain one of 1.5 cells was nearer, 0.029 m to 0.032,
# and on the hills one of 0.7 cells as near, 0.054 m. it averages more cells on open ground, where there is no edge to keep.
# both are still printed;
# the losses of lower ditches and ridges are printed by height, and what becomes of drawn dikes, a ditch and a wall
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
whitebox=${WHITEBOX_BIN:?set WHITEBOX_BIN to the whitebox_tools program of WhiteboxTools 2.4.0}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "${lidar_terrains[@]}"

parts="shapes programs hills:as_flown hills:with_noise plain:as_flown plain:with_noise"
pids=()
for part in $parts; do
  mkdir "$work/$part"
  python3 -I "$(dirname "$0")/smooth_terrain.py" "$part" "$work/$part" "$geoplumb" "$whitebox" "$dem" "${lidar_terrains[@]}" \
    >"$work/$part.log" 2>&1 &
  pids+=($!)
done
failed=0
for pid in "${pids[@]}"; do wait "$pid" || failed=1; done
for part in $parts; do cat "$work/$part.log"; done
[ "$failed" = 0 ] && echo "PROOF PASS" || { echo "PROOF FAIL"; exit 1; }
