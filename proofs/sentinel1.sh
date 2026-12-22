#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> SARSEN_PYTHON=<python with sarsen 0.9.6> proofs/sentinel1.sh
# a sentinel1 layer against sarsen 0.9.6 and xarray-sentinel, which read the same product's annotation. the product is an
# iw grdh scene of 2025-10-25 over the bernese alps, 10 km by 10 km of it on the layer's grid in utm 32n, over
# copernicus glo-30 n46 e007 shifted to the ellipsoid by gdalwarp. sarsen gives the zero doppler time, the slant range
# and the ground range of every output pixel, xarray-sentinel the calibration and noise tables. each table and both
# polarisations run declared categorical, so each output pixel is one image pixel. thresholds, those of docs/sar-plan.md
# for the comparison with orfeo toolbox, fixed before the first run: at least 99% of the pixels from the same source
# pixel with values within 1e-6 of the larger of the pixel's and the noise's power, and the others within 0.01 pixel of
# a rounding boundary. the first run took 1e-6 of the pixel's power alone, which 3 dark vh pixels were past
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
sarsen=${SARSEN_PYTHON:?set SARSEN_PYTHON to the python of an environment made with uv pip install sarsen==0.9.6}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$sentinel1_grd/manifest.safe"

PROJ_NETWORK=ON gdalwarp -q -s_srs EPSG:4326+3855 -t_srs EPSG:4979 -r near -ot Float64 \
  -te 6.999861111111111 46.00013888888889 7.999861111111111 47.00013888888889 -ts 3600 3600 "$dem" "$work/dem.tif" \
  || { echo "FAIL: shifting the DEM to the ellipsoid"; exit 1; }
cat >"$work/layers.toml" <<TOML
[[layer]]
name = "dem"
source = { kind = "cog", path = "$work/dem.tif" }
TOML
cases=()
for entry in "sigma0|vv|sigmaNought|noise removed" "beta0|vv|betaNought|noise removed" "gamma0|vv|gamma|noise removed" \
  "sigma0|vh|sigmaNought|noise removed" "sigma0|vh|sigmaNought|noise kept"; do
  IFS='|' read -r calibration polarisation table noise <<<"$entry"
  name="$calibration-$polarisation-${noise// /-}"
  remove_noise=true
  [ "$noise" = "noise kept" ] && remove_noise=false
  cat >>"$work/layers.toml" <<TOML

[[layer]]
name = "$name"
source = { kind = "sentinel1", path = "$sentinel1_grd", polarisations = ["${polarisation^^}"], calibration = "$calibration", remove_noise = $remove_noise, value_kind = "categorical", ortho = { dem = "dem", dem_crs = "EPSG:4979", dem_missing_value = 0, crs = "EPSG:32632" } }
TOML
  cases+=("$name|$polarisation|$table|$noise|$work/$name.tif")
done
for entry in "${cases[@]}"; do
  name=${entry%%|*}
  "$geoplumb" run "$work/layers.toml" "$name" --bbox 408000,5152000,418000,5162000 -o "$work/$name.tif" >"$work/$name.log" 2>&1 \
    || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
done
"$sarsen" "$(dirname "$0")/sentinel1.py" "$sentinel1_grd" "$work/dem.tif" "${cases[@]}"
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
