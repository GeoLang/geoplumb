#!/usr/bin/env bash
# usage: GEOPLUMB_PROOF_DATA=<directory> proofs/fetch.sh
set -euo pipefail
source "$(dirname "$0")/inputs.sh"

fetch() {
  local url=$1 file=$2 sha256=$3
  if [ ! -s "$file" ]; then
    curl -sSfL -o "$file.part" "$url"
    mv "$file.part" "$file"
  fi
  echo "$sha256  $file" | sha256sum -c --quiet || { echo "$file is not the file the parity results were measured on"; exit 1; }
}

mkdir -p "$GEOPLUMB_PROOF_DATA"
# copernicus glo-30 public, aws open data bucket copernicus-dem-30m
fetch https://copernicus-dem-30m.s3.amazonaws.com/Copernicus_DSM_COG_10_N46_00_E007_00_DEM/Copernicus_DSM_COG_10_N46_00_E007_00_DEM.tif \
  "$dem" 426e3d1492d94e4f23d444843f852ff5be675da5c4c14e661b5642006864047d
# esa worldcover 2021 v200, aws open data bucket esa-worldcover in eu-central-1
fetch https://esa-worldcover.s3.eu-central-1.amazonaws.com/v200/2021/map/ESA_WorldCover_10m_2021_v200_N45E006_Map.tif \
  "$worldcover" 9d4d371430b1aaec777228df59616cb503a9b62fe192c1de855036c43b07e75d
# natural earth 1:110m admin 0 countries at release v5.1.2 of the natural earth vector repository
fetch https://raw.githubusercontent.com/nvkelso/natural-earth-vector/v5.1.2/geojson/ne_110m_admin_0_countries.geojson \
  "$countries" 6866c877d39cba9c357620878839b336d569f8c662d3cfab4cb1dbe2d39c977f
# natural earth 1:10m admin 1 states and provinces at the same release
fetch https://raw.githubusercontent.com/nvkelso/natural-earth-vector/v5.1.2/geojson/ne_10m_admin_1_states_provinces.geojson \
  "$provinces" 22d0e3ad85eb3e27f17cabf8ba2d50e554fbc27a87796ff891d958185da62fb5
# noaa oisst v2.1 daily, netcdf-4, from ncei
oisst_url=https://www.ncei.noaa.gov/data/sea-surface-temperature-optimum-interpolation/v2.1/access/avhrr/202401
fetch "$oisst_url/oisst-avhrr-v02r01.20240101.nc" "${oisst_days[0]}" \
  fd2f772cbe1633b20ab0c53ed76b874406f933bbd97062d611827c5d8a73bc4c
fetch "$oisst_url/oisst-avhrr-v02r01.20240102.nc" "${oisst_days[1]}" \
  150c1ac6b727bc9ec1245fbc0feef57be0e1765c504e506e80da3bef86bff6c0
fetch "$oisst_url/oisst-avhrr-v02r01.20240103.nc" "${oisst_days[2]}" \
  06fe5c0662ed7d3b84e4a35688f0cf837d2487df5c10a52d5a81adda833e9bb9
# an era5 monthly 2 m temperature crop as cfgrib writes it, from gdal's netcdf driver tests
fetch https://raw.githubusercontent.com/OSGeo/gdal/70c2c234407de095ed9c36654def88e53566f1e0/autotest/gdrivers/data/netcdf/era5_t2m.nc \
  "$era5" e997d4885dd037498e93bc42055e1adc0b0d269b35d1fda9e608df28e76bc956
# geofabrik's openstreetmap extract of liechtenstein of 2026-12-09
fetch https://download.geofabrik.de/europe/liechtenstein/liechtenstein-261209.osm.pbf \
  "$liechtenstein" a4e1ad4f736e85258f4a528bfb0304aff239954015b3c4f2d7d80447be843f10
echo "inputs in $GEOPLUMB_PROOF_DATA"
