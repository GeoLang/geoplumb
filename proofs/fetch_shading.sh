#!/usr/bin/env bash
# usage: GEOPLUMB_PROOF_DATA=<directory> proofs/fetch_shading.sh, run by fetch.sh
# cuts 15 by 15 km around lauterbrunnen out of sentinel-2 tile 32TMS on two days, level 1c from google's public bucket and
# level 2a from the aws open data bucket sentinel-cogs, and landsat 8 collection 2 level 2 on two other days from planetary
# computer, whose tokens need no account, all as blue, green, red, near and short wave infrared, 45 MB in all, and the second
# short wave infrared band of one day of each, 5 MB
set -euo pipefail
source "$(dirname "$0")/inputs.sh"
export GDAL_DISABLE_READDIR_ON_OPEN=EMPTY_DIR GDAL_HTTP_MAX_RETRY=3
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
window=(-te 402000 5157000 417000 5172000 -tr 10 10)
compressed=(-co COMPRESS=DEFLATE -co TILED=YES)

# checked <file> <sha256 of its bands' gdal checksums>
checked() {
  [ "$(gdalinfo -checksum "$1" | grep -o 'Checksum=.*' | sha256sum)" = "$2  -" ] \
    || { echo "$1 is not the cut the results were measured on"; exit 1; }
}

# cut_bands <output> <url with BAND in it> <gdal_translate arguments>...
cut_bands() {
  local output=$1 url=$2 band
  shift 2
  [ -s "$output" ] && return
  for band in B02 B03 B04 B08 B11; do
    gdalwarp -q -overwrite -r bilinear "${window[@]}" "/vsicurl/${url/BAND/$band}" "$work/$band.tif"
  done
  gdalbuildvrt -q -overwrite -separate "$work/bands.vrt" "$work"/B{02,03,04,08,11}.tif
  gdal_translate -q "$@" "${compressed[@]}" "$work/bands.vrt" "$work/cut.tif"
  mv "$work/cut.tif" "$output"
}

level_1c=https://storage.googleapis.com/gcp-public-data-sentinel-2/tiles/32/T/MS
level_2a=https://sentinel-cogs.s3.us-west-2.amazonaws.com/sentinel-s2-l2a-cogs/32/T/MS/2026
while read -r day granule cogs l1c_checksums l2a_checksums scl_checksums; do
  # processing baseline 05.13 has a RADIO_ADD_OFFSET of -1000 and a QUANTIFICATION_VALUE of 10000
  cut_bands "$GEOPLUMB_PROOF_DATA/shading-l1c-$day.tif" "$level_1c/${granule}_BAND.jp2" -ot Float32 -scale 1000 11000 0 1
  cut_bands "$GEOPLUMB_PROOF_DATA/shading-l2a-$day.tif" "$level_2a/$cogs/BAND.tif"
  classes=$GEOPLUMB_PROOF_DATA/shading-scl-$day.tif
  [ -s "$classes" ] || gdalwarp -q -r near "${window[@]}" "${compressed[@]}" "/vsicurl/$level_2a/$cogs/SCL.tif" "$classes"
  checked "$GEOPLUMB_PROOF_DATA/shading-l1c-$day.tif" "$l1c_checksums"
  checked "$GEOPLUMB_PROOF_DATA/shading-l2a-$day.tif" "$l2a_checksums"
  checked "$classes" "$scl_checksums"
done <<'LIST'
20260927 S2C_MSIL1C_20260927T101801_N0513_R065_T32TMS_20260927T135918.SAFE/GRANULE/L1C_T32TMS_A010760_20260927T102053/IMG_DATA/T32TMS_20260927T101801 9/S2C_32TMS_20260927_0_L2A 69d63c4d85b2547c69bebc6ae5e5583e74ab65960852e4fb57dfdf84933ae9df b44c08c6b7566eedb7c7be2766db89215a97dcca6db5076e28535fc863888835 90b5fce8884f4f8ee8f4a6b81be1840807df640f269dd63c278890c47b0e9087
20261027 S2C_MSIL1C_20261027T102121_N0513_R065_T32TMS_20261027T135821.SAFE/GRANULE/L1C_T32TMS_A011189_20261027T102515/IMG_DATA/T32TMS_20261027T102121 10/S2C_32TMS_20261027_0_L2A c26725983a450aff2dcc9a970c6c3915120395030b8129c066740fec145ef6df 885cd639395dc32738f822c028de3566b67bd0c27e6395885dba51fa8d9067ec 7fcd9e0b54468175d0d5d04f36355532e2d830f3800ca675fa98f618bea73aee
LIST

# the landsat grid has its cell edges 15 m off multiples of 30, 501 by 501 cells
token=$(python3 -I -c 'import json, urllib.request
print(json.load(urllib.request.urlopen("https://planetarycomputer.microsoft.com/api/sas/v1/token/landsat-c2-l2"))["token"])')
while read -r day scene checksums; do
  cut=$GEOPLUMB_PROOF_DATA/shading-landsat-$day.tif
  if [ ! -s "$cut" ]; then
    for band in SR_B2 SR_B3 SR_B4 SR_B5 SR_B6 QA_PIXEL; do
      gdalwarp -q -overwrite -r near -te 401985 5156985 417015 5172015 -tr 30 30 \
        "/vsicurl/https://landsateuwest.blob.core.windows.net/landsat-c2/level-2/standard/oli-tirs/${day:0:4}/195/028/$scene/${scene}_$band.TIF?$token" \
        "$work/$band.tif"
    done
    gdalbuildvrt -q -overwrite -separate "$work/landsat.vrt" "$work"/{SR_B{2,3,4,5,6},QA_PIXEL}.tif
    gdal_translate -q "${compressed[@]}" "$work/landsat.vrt" "$cut"
  fi
  checked "$cut" "$checksums"
done <<'LIST'
20260913 LC08_L2SP_195028_20260913_20260924_02_T1 32c34ff491646b7addbd8f9fe12de622e95996467e60c4ae2be7cb59469fed31
20261015 LC08_L2SP_195028_20261015_20261021_02_T1 905245144225e3586a64ccbb4dd255ca1a37c2c0fe7e19633e12dd88dead588a
LIST

# the second shortwave infrared band of one day of each, for tasseled-cap.sh
cut=$GEOPLUMB_PROOF_DATA/shading-l1c-20260927-swir2.tif
if [ ! -s "$cut" ]; then
  granule=S2C_MSIL1C_20260927T101801_N0513_R065_T32TMS_20260927T135918.SAFE/GRANULE/L1C_T32TMS_A010760_20260927T102053/IMG_DATA/T32TMS_20260927T101801
  gdalwarp -q -overwrite -r bilinear "${window[@]}" "/vsicurl/$level_1c/${granule}_B12.jp2" "$work/B12.tif"
  gdal_translate -q -ot Float32 -scale 1000 11000 0 1 "${compressed[@]}" "$work/B12.tif" "$cut"
fi
checked "$cut" 011be1dfed304a27ed7da34e06272b1a0ebd1b245b827f7e4eb10d4997f71ab4
cut=$GEOPLUMB_PROOF_DATA/shading-landsat-20260913-swir2.tif
if [ ! -s "$cut" ]; then
  scene=LC08_L2SP_195028_20260913_20260924_02_T1
  gdalwarp -q -overwrite -r near -te 401985 5156985 417015 5172015 -tr 30 30 "${compressed[@]}" \
    "/vsicurl/https://landsateuwest.blob.core.windows.net/landsat-c2/level-2/standard/oli-tirs/2026/195/028/$scene/${scene}_SR_B7.TIF?$token" "$cut"
fi
checked "$cut" a6c56cab423f4e3fdf64ba79f18b0810417f435f2614c21a60cb4fffd5a0b159
