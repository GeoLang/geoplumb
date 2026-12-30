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

# fetch_ranges <url> <file> <sha256> <byte range>... joins the ranges, whole grib messages found through the .idx or
# .index file beside each forecast file
fetch_ranges() {
  local url=$1 file=$2 sha256=$3 range
  shift 3
  if [ ! -s "$file" ]; then
    : >"$file.part"
    for range in "$@"; do
      curl -sSf --retry 3 -r "$range" "$url" >>"$file.part"
    done
    mv "$file.part" "$file"
  fi
  echo "$sha256  $file" | sha256sum -c --quiet || { echo "$file is not the file the parity results were measured on"; exit 1; }
}

# fetch_sentinel2 <bucket directory> <product directory> <metadata file> <sha256 of its files' sorted sha256sum lines>
#   <file in the granule>...
fetch_sentinel2() {
  local url=https://storage.googleapis.com/gcp-public-data-sentinel-2/$1/$(basename "$2") directory=$2 metadata=$3 sha256=$4
  local images granule file
  shift 4
  if [ ! -d "$directory" ]; then
    rm -rf "$directory.part"
    curl -sSf --create-dirs -o "$directory.part/$metadata" "$url/$metadata"
    images=$(grep -o '<IMAGE_FILE>[^<]*' "$directory.part/$metadata" | sed 's/<IMAGE_FILE>//' | grep -v _TCI)
    granule=$(head -n 1 <<<"$images" | cut -d/ -f1,2)
    for file in "$granule/MTD_TL.xml" "${@/#/$granule/}" ${images//$'\n'/.jp2 }.jp2; do
      curl -sSf --retry 3 --create-dirs -o "$directory.part/$file" "$url/$file"
    done
    mv "$directory.part" "$directory"
  fi
  [ "$(cd "$directory" && find . -type f | LC_ALL=C sort | xargs sha256sum | sha256sum)" = "$sha256  -" ] \
    || { echo "$directory is not the product the parity results were measured on"; exit 1; }
}

mkdir -p "$GEOPLUMB_PROOF_DATA"
# copernicus glo-30 public, aws open data bucket copernicus-dem-30m
fetch https://copernicus-dem-30m.s3.amazonaws.com/Copernicus_DSM_COG_10_N46_00_E007_00_DEM/Copernicus_DSM_COG_10_N46_00_E007_00_DEM.tif \
  "$dem" 426e3d1492d94e4f23d444843f852ff5be675da5c4c14e661b5642006864047d
fetch https://copernicus-dem-30m.s3.amazonaws.com/Copernicus_DSM_COG_10_N60_00_E007_00_DEM/Copernicus_DSM_COG_10_N60_00_E007_00_DEM.tif \
  "$northern_dem" c944705ce545f2ab1da4ca304f4e174b00c45ea239c0fe6a8cd775c08979a86f
crau_dem_sha256=(
  3fdd8d56c7d236389c7dffdd2bdd613d7dbff631410a9f5cdd7ddc9a19096b43
  66e133cc87539928d41d495b6a06645d522923c39131a25cd721afb12b8052fc
)
for index in "${!crau_dems[@]}"; do
  tile=$(basename "${crau_dems[$index]}" .tif)
  fetch "https://copernicus-dem-30m.s3.amazonaws.com/$tile/$tile.tif" "${crau_dems[$index]}" "${crau_dem_sha256[$index]}"
done
# esa worldcover 2021 v200, aws open data bucket esa-worldcover in eu-central-1
fetch https://esa-worldcover.s3.eu-central-1.amazonaws.com/v200/2021/map/ESA_WorldCover_10m_2021_v200_N45E006_Map.tif \
  "$worldcover" 9d4d371430b1aaec777228df59616cb503a9b62fe192c1de855036c43b07e75d
fetch https://esa-worldcover.s3.eu-central-1.amazonaws.com/v200/2021/map/ESA_WorldCover_10m_2021_v200_N42E003_Map.tif \
  "$crau_worldcover" 5e53545a20a2093b6f1939a79d530302601f536fbfdad3c29359784ce22c356d
# the r.valley.bottom addon of grass
fetch https://raw.githubusercontent.com/OSGeo/grass-addons/5cb968f55a99751846ac9af8070831e07b9710e5/src/raster/r.valley.bottom/r.valley.bottom.py \
  "$valley_bottom_script" 5d35200f7d85df3546010f4a1ba16b27d6d9f35205bb101f024850e3f7601998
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
# a gpx 1.0 file of waypoints and routes from topografix, the authors of gpx
fetch https://www.topografix.com/fells_loop.gpx "${gpx_files[0]}" \
  9fe612578fe1cb8a35e30b386ec24cbe3a6c85e33881c1e8ff5f05b201629a3e
# a public gpx 1.1 track of 4832 points from the openstreetmap gps traces
fetch https://www.openstreetmap.org/trace/8800000/data "${gpx_files[1]}" \
  c53eced37438d65b62ee03c23d6aed3701e2680c171026b855805e7d4843ec66
# gpx and gml files from gdal's driver tests at gdal 3.13.3, the wfs ones written by deegree
gdal_data=https://raw.githubusercontent.com/OSGeo/gdal/v3.13.3/autotest/ogr/data
fetch "$gdal_data/gpx/test.gpx" "${gpx_files[2]}" 899e340a4cef8f025c025f9b268795660ea636834766565c7f1a0b7a5bf1bb43
fetch "$gdal_data/gml/archsites.gml" "$GEOPLUMB_PROOF_DATA/gdal-archsites.gml" \
  b15f6c09e5d625a93df18307ad3acebe2fb03373be68d4bc7b0f724be52207a3
fetch "$gdal_data/gml/bom.gml" "$GEOPLUMB_PROOF_DATA/gdal-bom.gml" \
  7e5bfc86167902fdadaca34eeca291a0246182dc94533ba189979e2a742eb805
fetch "$gdal_data/gml/choicepolygonmultipolygon.gml" "$GEOPLUMB_PROOF_DATA/gdal-choicepolygonmultipolygon.gml" \
  dfbc72435a4ade337e1ea9030fee3f5ba04d9bba2f597b92a2ff55f7d61a1175
fetch "$gdal_data/gml/datetime.gml" "$GEOPLUMB_PROOF_DATA/gdal-datetime.gml" \
  09528bcca7ea33506884944e36724ddafbf1e0d14393453805750544e61fc6d6
fetch "$gdal_data/gml/expected_gml_gml32.gml" "$GEOPLUMB_PROOF_DATA/gdal-expected_gml_gml32.gml" \
  6f4abafbc25f01cc7ef164eacb04be62adc40e44b7a1dbf19b903a0596aa660d
fetch "$gdal_data/gml/expected_gml_gml3.gml" "$GEOPLUMB_PROOF_DATA/gdal-expected_gml_gml3.gml" \
  9631e378138179a6d4cd086ac784be7bcb05d71f3d5375d87cbc5a7f2add6a1c
fetch "$gdal_data/gml/expected_gml_gml3degree.gml" "$GEOPLUMB_PROOF_DATA/gdal-expected_gml_gml3degree.gml" \
  77d7ee0857d4fb31a26456c0ae649dfd1fdb5c7692c2f77f22b9d1701dbc038c
fetch "$gdal_data/gml/feature_with_gml_description.gml" "$GEOPLUMB_PROOF_DATA/gdal-feature_with_gml_description.gml" \
  2b4a8ea78a3f95bf21ae23606a9c3ad36650ffa176a6785c4c6b7b834f19a40c
fetch "$gdal_data/gml/first_feature_without_geometry.gml" "$GEOPLUMB_PROOF_DATA/gdal-first_feature_without_geometry.gml" \
  f1ccc08145f72855dac62f335651f804e3c0843efe45d02c904d7b59bb7b97aa
fetch "$gdal_data/gml/global_geometry.xml" "$GEOPLUMB_PROOF_DATA/gdal-global_geometry.gml" \
  681c8e60c7c7621a0806f1abc10b0afd76c60f74404ed490edcac3c8930cab49
fetch "$gdal_data/gml/gmlattributes.gml" "$GEOPLUMB_PROOF_DATA/gdal-gmlattributes.gml" \
  ee5910977aeaf128b7ee24361107ce1fefa4331516ff4e2ba21d60dca74e571d
fetch "$gdal_data/gml/gnis_pop_100.gml" "$GEOPLUMB_PROOF_DATA/gdal-gnis_pop_100.gml" \
  95fa577c77f59298581449fbe5900c93a93fb31e3c8b3583d5c6bf9df2895916
fetch "$gdal_data/gml/gnis_pop_110.gml" "$GEOPLUMB_PROOF_DATA/gdal-gnis_pop_110.gml" \
  5327300d4917383e5e336371797741933cae541e22ea9a15695677cc85af624b
fetch "$gdal_data/gml/multiple_geometry_fields_srs_detection.gml" "$GEOPLUMB_PROOF_DATA/gdal-multiple_geometry_fields_srs_detection.gml" \
  8c395d9ca944d2a5ff2573d9947b0a79a923fa349ab8a7eb30ec7ecc20cad376
fetch "$gdal_data/gml/same_nested_property_name.gml" "$GEOPLUMB_PROOF_DATA/gdal-same_nested_property_name.gml" \
  253bb778b7b6c60c2eeed4d6c48da5939e0a2bc5a6094c172cc4f8fafce1bf85
fetch "$gdal_data/gml/testfmegml.gml" "$GEOPLUMB_PROOF_DATA/gdal-testfmegml.gml" \
  80760295aee20be0d0273489cf692a13bce5f9e1cd4dea8614e430804cb4470d
fetch "$gdal_data/gml/testlistfields.gml" "$GEOPLUMB_PROOF_DATA/gdal-testlistfields.gml" \
  f6cefd2ff9f430ceffed80e0cf98da50697548147babd7fdbdbd702e8aab6df0
fetch "$gdal_data/gml/ticket_2349_test_1.gml" "$GEOPLUMB_PROOF_DATA/gdal-ticket_2349_test_1.gml" \
  017f1ad24152222b8a222215adf6d54554f41c556cfc077a54945c269d902ca4
fetch "$gdal_data/gml/utf8.gml" "$GEOPLUMB_PROOF_DATA/gdal-utf8.gml" \
  5f1af099d86c0d49d8ee0bbb345bac17a6adeffa85d2fcbdfeaee2400ee6853f
fetch "$gdal_data/gml/wfs10.xml" "$GEOPLUMB_PROOF_DATA/gdal-wfs10.gml" \
  4a8a1c6e005e3fbd4ba0bb798b71ab93085a6bf216e734e094180b6cae90f7bc
fetch "$gdal_data/gml/wfs11.xml" "$GEOPLUMB_PROOF_DATA/gdal-wfs11.gml" \
  2f0cdfdebe536b0482fc4263ca785a2c1d5da9f799b9fb1c64fdc550626a12b0
fetch "$gdal_data/gml/wfs20.xml" "$GEOPLUMB_PROOF_DATA/gdal-wfs20.gml" \
  379fb2e810dcd986bab038b09930b9c09f972fabb006bcbe7d6484054023dc7a
fetch "$gdal_data/gml/wfs_200_multiplelayers.gml" "$GEOPLUMB_PROOF_DATA/gdal-wfs_200_multiplelayers.gml" \
  734cbbd5c174ad0b3d830002a4561973658fd698a28703eddf0cfd0bfbf4cac9
for entry in "${wfs_responses[@]}"; do
  IFS='|' read -r file sha256 url <<<"$entry"
  # wfs servers stamp each response with the time it was sent
  if [ ! -s "$file" ]; then
    curl -sSfL "$url" | sed 's/ timeStamp="[^"]*"//' >"$file.part"
    mv "$file.part" "$file"
  fi
  fetch "$url" "$file" "$sha256"
done
for entry in "${esrijson_responses[@]}"; do
  IFS='|' read -r file sha256 url <<<"$entry"
  fetch "$url" "$file" "$sha256"
done
mkdir -p "$mapinfo_data"
for entry in "${mapinfo_files[@]}"; do
  IFS='|' read -r file sha256 <<<"$entry"
  fetch "$gdal_data/mitab/$file" "$mapinfo_data/$file" "$sha256"
done
mkdir -p "$dxf_data"
for entry in "${dxf_files[@]}"; do
  IFS='|' read -r file sha256 <<<"$entry"
  fetch "$gdal_data/dxf/$file" "$dxf_data/$file" "$sha256"
done
gdal_autotest=https://raw.githubusercontent.com/OSGeo/gdal/v3.13.3/autotest
fetch "$gdal_autotest/gcore/data/byte_rpc.tif" "$gdal_rpc_byte" \
  2a5fe896e413a895b98b863c7bc24919fd7afeef732003e7ed922bb79012962a
fetch "$gdal_autotest/gcore/data/test_rpc.txt" "$gdal_rpc_text" \
  01c0eae3cb4884649322fae00cfba4759ef57599a3ddf4ee578c6bced1a83eb9
fetch "$gdal_autotest/utilities/data/unstable_rpc_with_dem_source.tif" "$gdal_rpc_unstable" \
  810628376626254dad3d976fe5a2100fc22fa43bb61341da32b3feee75887f24
fetch "$gdal_autotest/utilities/data/unstable_rpc_with_dem_elevation.tif" "$gdal_rpc_unstable_dem" \
  3b5fe0fbe176014854a86ba4df4a31fa9d1c46dd43207f862f49b7610484d6a5
fetch "$gdal_autotest/gcore/data/md_dg_2.tif" "$gdal_rpc_isd" \
  526158dc544dbee2378c8e096ff32d3f8a3b4e6dc8b0d841688535d71611cbe2
mkdir -p "$gdal_dimap" "$gdal_til"
dimap_sha256=(
  c6c9d1a90940143808c68fd13aac4b20c5c7bd98341a42ff08347cccfee7aef5
  c5fa79ad4947575d5f0ca7b41d60e6c814e8292a409079f8931b8852473f0d80
  51e0234e8f90bc9d3da81a8beaecae0a187fd75e964457869372ea97519eed8e
  32c06564dc97a1af9658295ebba28f2003eca64cb65b081010a8f8a9dc2bd145
)
for index in "${!gdal_dimap_files[@]}"; do
  file=${gdal_dimap_files[$index]}
  fetch "$gdal_autotest/gdrivers/data/dimap2/single_component/$file" "$gdal_dimap/$file" "${dimap_sha256[$index]}"
done
til_sha256=(
  8e05fcbe6ce9221a0024f5d3beb3d1033a72df471b3e4182d6a9b223a04e518c
  07acc956b408940d8654e01c39818006a927cd922deefc5729393917c2c4a95c
  59ed6e9dd19291bbdc230092ab7f6bc46fb0537ee4c9eec15dd58021cd9c12be
)
for index in "${!gdal_til_files[@]}"; do
  file=${gdal_til_files[$index]}
  fetch "$gdal_autotest/gdrivers/data/til/$file" "$gdal_til/$file" "${til_sha256[$index]}"
done
esa_samples=https://earth.esa.int/eogateway/ftp/missions/sample-data/third-party-missions
for entry in \
  "pleiades-neo/WO_000194880_1_1_SAL24178541-1_ACQ_PNEO4_03432708887687.zip|$esa_pneo|01b9790211d36350defbf067ba44e8c9bfb6236e474fbcdcdd6faeb7f92a5d0b" \
  "spot-6/LaCrauFrance_SO24012490-2-01_DS_SPOT6_202404211020526_FR1_FR1_FR1_FR1_E005N44_01263.zip|$esa_spot6|d04044afbaf2c2b699ae61501f4a273a7e0d8f6566f745cccde30f67df0f32b4" \
  "pleiades/Polygon1_SO24012539-2-01_DS_PHR1B_202404231033373_FR1_PX_E005N43_0118_03298.zip|$esa_phr1b|bdaa5972b49873ff276e944154f93f25f1463016356d4c9abaed7bf7970ba430"; do
  IFS='|' read -r file directory sha256 <<<"$entry"
  fetch "$esa_samples/$file" "$directory.zip" "$sha256"
  if [ ! -d "$directory" ]; then
    rm -rf "$directory.part"
    unzip -q "$directory.zip" -d "$directory.part"
    mv "$directory.part" "$directory"
  fi
done
mkdir -p "$otb_data"
for entry in "${otb_data_files[@]}"; do
  IFS='|' read -r file sha256 <<<"$entry"
  fetch "https://gitlab.orfeo-toolbox.org/orfeotoolbox/data/-/raw/main/Input/$file" "$otb_data/$file" "$sha256"
done
# grib2 from the noaa and ecmwf open data buckets on aws: hrrr 2 m temperature and composite reflectivity, hrrr alaska
# 2 m temperature, gfs and gfs surface flux soil moisture and 2 m temperature, ecmwf 2 m temperature and snow depth
hrrr=https://noaa-hrrr-bdp-pds.s3.amazonaws.com/hrrr.20261210
fetch_ranges "$hrrr/conus/hrrr.t00z.wrfsfcf00.grib2" "${grib_files[0]}" \
  491c219b4301a42e6d785cff24e515393360f40f4e6cb428573ff713db4ba410 0-429964 37662607-38829848
fetch_ranges "$hrrr/alaska/hrrr.t00z.wrfsfcf00.ak.grib2" "${grib_files[1]}" \
  2ccf382c64c74146b91c2db8684dc288db6e129ceb210348c6120a2ca3e1bfdb 27001693-27670795
gfs=https://noaa-gfs-bdp-pds.s3.amazonaws.com/gfs.20261210/00/atmos
fetch_ranges "$gfs/gfs.t00z.pgrb2.0p25.f000" "${grib_files[2]}" \
  398c22ca060352ec6e1123bfb0a7a42f1b837a9f258088db1d59a74b090b545d 396192188-396556817 402360128-403230983
fetch_ranges "$gfs/gfs.t00z.sfluxgrbf000.grib2" "${grib_files[3]}" \
  bddafb6ca03a2cd6592f8da853fedc5d1cc4526bfaec9376e436598d86c2042b 27397786-29037028 61061855-64475943
fetch_ranges https://ecmwf-forecasts.s3.eu-central-1.amazonaws.com/20261210/00z/ifs/0p25/oper/20261210000000-0h-oper-fc.grib2 \
  "${grib_files[4]}" ee9ee774471d158a1edd517642be505b2796b314ae6bbc829fe549088d859f44 3935324-4251097 20506060-20603408
if [ ! -s "${grib_files[5]}" ]; then
  curl -sSf --retry 3 https://noaa-mrms-pds.s3.amazonaws.com/CONUS/MergedReflectivityQCComposite_00.50/20261210/MRMS_MergedReflectivityQCComposite_00.50_20261210-000041.grib2.gz \
    | gunzip >"${grib_files[5]}.part"
  mv "${grib_files[5]}.part" "${grib_files[5]}"
fi
echo "f3addaf7ee442662a1c23b57c6e33bfe0b1134d302926353258ec01524254dcc  ${grib_files[5]}" | sha256sum -c --quiet \
  || { echo "${grib_files[5]} is not the file the parity results were measured on"; exit 1; }
# sentinel-1 grd from microsoft planetary computer, whose tokens need no account
python3 -I "$(dirname "$0")/sentinel1_scene.py" S1A_IW_GRDH_1SDV_20251025T172340_20251025T172405_061585_07B12B \
  "$sentinel1_grd" 7800 11400 16000 20300
echo "62325ee40fe3212d7eb0112e6236bc742e9ba4fc26d932784243c00322519a2e  $sentinel1_grd/measurement/iw-vv.tiff
ac43872ed06eac11204f6b086770790523748f26936a72b3ac1901074222d16f  $sentinel1_grd/measurement/iw-vh.tiff" | sha256sum -c --quiet \
  || { echo "$sentinel1_grd is not the product the parity results were measured on"; exit 1; }
# sentinel-2 products from google's public bucket gcp-public-data-sentinel-2, 300 MB
fetch_sentinel2 tiles/32/T/MT "$sentinel2_l1c" MTD_MSIL1C.xml 7ab97fc2142bc5caeeeda8bd5707da63e8a62661eacd8d7739f915984ff5b0db
fetch_sentinel2 tiles/32/T/MT "$sentinel2_l1c_before_offsets" MTD_MSIL1C.xml 8fb12042db3616efa45d1fab5cb5421ac1af2cbab02ce6e45f37a0149bf158d2
# gdal gives its 20 and 60 m datasets no overviews without the cloud and snow masks
fetch_sentinel2 L2/tiles/32/T/MT "$sentinel2_l2a" MTD_MSIL2A.xml beda0d5a5ddeaf44b022367c42b0539d69508c4d09261298d66b8863a7815e38 QI_DATA/MSK_{CLDPRB,SNWPRB}_{20,60}m.jp2
"$(dirname "$0")/fetch_shading.sh"
# swisstopo's open data
swissalti3d=https://data.geo.admin.ch/ch.swisstopo.swissalti3d
fetch "$swissalti3d/swissalti3d_2025_2624-1204/$(basename "${lidar_terrains[0]}")" "${lidar_terrains[0]}" \
  e3a0dea7bf7dc26504b03a7932889179dce7c330b0715e69bfc29f144d5030be
fetch "$swissalti3d/swissalti3d_2025_2574-1204/$(basename "${lidar_terrains[1]}")" "${lidar_terrains[1]}" \
  5b0201f84e903345c8265dc1eb771a1136eb03ebfdbd6a11bf35dc095a8a954b
echo "inputs in $GEOPLUMB_PROOF_DATA"
