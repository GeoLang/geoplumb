#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/cloud-storage.sh
# reads s3:// urls with the cog, zarr, netcdf, flatgeobuf and geoparquet sources from a private bucket of a versitygw
# s3 gateway in a podman container, which checks the signature of every request, and copernicus glo-30 from aws's
# public copernicus-dem-30m bucket with AWS_NO_SIGN_REQUEST=YES.
# thresholds, fixed before the first run:
# cog and zarr: `geoplumb run` over the file's own grid against gdal's read of the same object through /vsis3/:
# same size and every cell equal;
# netcdf, flatgeobuf and geoparquet: `geoplumb run` of the s3 layer equals `geoplumb run` of the same file on disk,
# every cell or the same geojson features and properties, which netcdf4.sh, flatgeobuf.sh and geoparquet.sh compare with gdal, and
# ogrinfo through /vsis3/ counts the features the geojson holds;
# refusals: without credentials the run fails naming AWS_NO_SIGN_REQUEST, with wrong credentials or with
# AWS_NO_SIGN_REQUEST=YES the private bucket refuses the read, and gdal is refused the same way;
# public bucket: a 900 pixel window of the glo-30 tile read from aws unsigned equals gdal's read of the copy fetch.sh
# downloads, every cell.
# the container is removed at exit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
image=docker.io/versity/versitygw@sha256:6c597c8e9f7aa4ea25ebc1c414349949d1b385a08eac84705e1ec2a876bb8158
container=geoplumb-proof-s3-$$
work=$(mktemp -d)
trap 'podman rm -f "$container" >/dev/null 2>&1; rm -rf "$work"' EXIT
require_inputs "$dem" "$countries" "${oisst_days[0]}"
command -v podman >/dev/null || { echo "INCONCLUSIVE: podman is not installed"; exit 1; }
command -v uv >/dev/null || { echo "INCONCLUSIVE: uv runs boto3 to create the bucket"; exit 1; }

port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
access=$(python3 -I -c 'import secrets; print(secrets.token_hex(10))')
secret=$(python3 -I -c 'import secrets; print(secrets.token_hex(20))')
podman run -d --name "$container" -p "127.0.0.1:$port:7070" --tmpfs /data "$image" \
  --access "$access" --secret "$secret" posix /data >/dev/null || { echo "FAIL: podman run $image"; exit 1; }
endpoint=http://127.0.0.1:$port
for _ in $(seq 30); do
  curl -s -o /dev/null "$endpoint" && break
  sleep 1
done

gdal_translate -q -srcwin 1000 1000 600 400 "$dem" "$work/dem-window.tif" || exit 2
gdal_translate -q -of Zarr -co FORMAT=ZARR_V3 -co COMPRESS=ZSTD "$work/dem-window.tif" "$work/dem.zarr" || exit 2
ogr2ogr -q -f FlatGeobuf "$work/countries.fgb" "$countries" || exit 2
ogr2ogr -q -f Parquet "$work/countries.parquet" "$countries" || exit 2
cp "${oisst_days[0]}" "$work/oisst.nc" || exit 2
cp "$dem" "$work/dem.tif" || exit 2

uv run -q --no-project --with boto3 python -I - "$endpoint" "$access" "$secret" "$work" <<'EOF' || { echo "FAIL: upload"; exit 1; }
import pathlib
import sys
import boto3
endpoint, access, secret, work = sys.argv[1:]
s3 = boto3.client("s3", endpoint_url=endpoint, aws_access_key_id=access, aws_secret_access_key=secret,
                  region_name="us-east-1")
s3.create_bucket(Bucket="proof")
work = pathlib.Path(work)
for name in ("dem.tif", "countries.fgb", "countries.parquet", "oisst.nc"):
    s3.upload_file(str(work / name), "proof", name)
for path in (work / "dem.zarr").rglob("*"):
    if path.is_file():
        s3.upload_file(str(path), "proof", str(path.relative_to(work)))
EOF

signed() {
  env AWS_ACCESS_KEY_ID="$access" AWS_SECRET_ACCESS_KEY="$secret" AWS_REGION=us-east-1 \
    AWS_ENDPOINT="$endpoint" AWS_ALLOW_HTTP=true \
    AWS_S3_ENDPOINT="127.0.0.1:$port" AWS_HTTPS=NO AWS_VIRTUAL_HOSTING=FALSE "$@"
}

day1="2024-01-01T00:00:00Z/2024-01-02T00:00:00Z"
cat >"$work/layers.toml" <<EOF
[[layer]]
name = "cog"
source = { kind = "cog", url = "s3://proof/dem.tif" }

[[layer]]
name = "zarr"
source = { kind = "zarr", url = "s3://proof/dem.zarr", array = "dem", crs = 4326 }

[[layer]]
name = "netcdf"
source = { kind = "netcdf", url = "s3://proof/oisst.nc", variable = "sst", datetime = "$day1", select = { zlev = 0 } }

[[layer]]
name = "netcdf-local"
source = { kind = "netcdf", path = "$work/oisst.nc", variable = "sst", datetime = "$day1", select = { zlev = 0 } }

[[layer]]
name = "fgb"
source = { kind = "flatgeobuf", url = "s3://proof/countries.fgb" }

[[layer]]
name = "fgb-local"
source = { kind = "flatgeobuf", path = "$work/countries.fgb" }

[[layer]]
name = "parquet"
source = { kind = "geoparquet", url = "s3://proof/countries.parquet" }

[[layer]]
name = "parquet-local"
source = { kind = "geoparquet", path = "$work/countries.parquet" }

[[layer]]
name = "public"
source = { kind = "cog", url = "s3://copernicus-dem-30m/Copernicus_DSM_COG_10_N46_00_E007_00_DEM/Copernicus_DSM_COG_10_N46_00_E007_00_DEM.tif" }
EOF

failed=0
compare_cells() {
  # compare_cells <name> <geoplumb tif> <gdal dataset>, which may be a /vsis3/ path
  signed python3 -I - "$@" <<'EOF'
import sys
import numpy
from osgeo import gdal
gdal.UseExceptions()
name, ours, theirs = sys.argv[1:]
ours, theirs = gdal.Open(ours), gdal.Open(theirs)
same_size = (ours.RasterXSize, ours.RasterYSize) == (theirs.RasterXSize, theirs.RasterYSize)
differing = -1
if same_size:
    a = ours.GetRasterBand(1).ReadAsArray().astype("float64")
    b = theirs.GetRasterBand(1).ReadAsArray().astype("float64")
    differing = int(numpy.count_nonzero(~((a == b) | (numpy.isnan(a) & numpy.isnan(b)))))
verdict = "PASS" if same_size and differing == 0 else "FAIL"
print(f"RESULT {name}: {ours.RasterXSize}x{ours.RasterYSize} against {theirs.RasterXSize}x{theirs.RasterYSize}, "
      f"{differing} cells differ {verdict}")
sys.exit(verdict != "PASS")
EOF
}

run_on_grid() {
  # run_on_grid <layer> <grid file> <output> [geoplumb options...]
  local layer=$1 grid_file=$2 output=$3
  shift 3
  read -r west south east north pixel epsg < <(file_grid "$grid_file")
  signed "$geoplumb" run "$work/layers.toml" "$layer" "--bbox=$west,$south,$east,$north" --crs "EPSG:$epsg" \
    --resolution "$pixel" "$@" --format gtiff -o "$output" >"$output.log" 2>&1
}

run_on_grid cog "$work/dem.tif" "$work/cog.tif" || { cat "$work/cog.tif.log"; echo "FAIL: run cog"; exit 1; }
compare_cells cog "$work/cog.tif" /vsis3/proof/dem.tif || failed=1

zarr_gdal="ZARR:\"/vsis3/proof/dem.zarr\":/dem"
signed gdal_translate -q "$zarr_gdal" "$work/zarr-gdal.tif" || { echo "FAIL: gdal read of $zarr_gdal"; exit 1; }
# gdal's zarr geotransform comes from the coordinate arrays, its two pixel sides apart in the fifteenth digit
run_on_grid zarr "$work/dem-window.tif" "$work/zarr.tif" || { cat "$work/zarr.tif.log"; echo "FAIL: run zarr"; exit 1; }
compare_cells zarr "$work/zarr.tif" "$work/zarr-gdal.tif" || failed=1

oisst_grid=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.25 --format gtiff)
for layer in netcdf netcdf-local; do
  signed "$geoplumb" run "$work/layers.toml" "$layer" "${oisst_grid[@]}" -o "$work/$layer.tif" >"$work/$layer.log" 2>&1 \
    || { cat "$work/$layer.log"; echo "FAIL: run $layer"; exit 1; }
done
compare_cells netcdf "$work/netcdf.tif" "$work/netcdf-local.tif" || failed=1

world=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001)
for name in fgb parquet; do
  object=countries.$name
  for layer in "$name" "$name-local"; do
    signed "$geoplumb" run "$work/layers.toml" "$layer" "${world[@]}" -o "$work/$layer.geojson" >"$work/$layer.log" 2>&1 \
      || { cat "$work/$layer.log"; echo "FAIL: run $layer"; exit 1; }
  done
  features=$(python3 -I -c 'import json, sys; print(len(json.load(open(sys.argv[1]))["features"]))' "$work/$name.geojson")
  counted=$(signed ogrinfo -so -al "/vsis3/proof/$object" | sed -n 's/^Feature Count: //p')
  equal=$(python3 -I -c 'import json, sys; print(json.load(open(sys.argv[1])) == json.load(open(sys.argv[2])))' \
    "$work/$name.geojson" "$work/$name-local.geojson")
  if [ "$equal" = True ] && [ "$features" = "$counted" ]; then
    echo "RESULT $name: geojson equal to the local file's, $features features, ogrinfo counts $counted PASS"
  else
    echo "RESULT $name: geojson equal to the local file's: $equal, $features features, ogrinfo counts $counted FAIL"
    failed=1
  fi
done

# refused_both <name> <geoplumb error text or -> <env assignments...>: geoplumb and gdal both fail to read dem.tif
refused_both() {
  local name=$1 wanted=$2
  shift 2
  local ours theirs
  env -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY AWS_REGION=us-east-1 AWS_ENDPOINT="$endpoint" AWS_ALLOW_HTTP=true \
    AWS_METADATA_ENDPOINT=http://127.0.0.1:9 "$@" \
    "$geoplumb" run "$work/layers.toml" cog --bbox=7,46,7.01,46.01 --crs EPSG:4326 --resolution 0.001 \
    -o "$work/$name.tif" >"$work/$name.log" 2>&1
  ours=$?
  env -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY AWS_S3_ENDPOINT="127.0.0.1:$port" AWS_HTTPS=NO \
    AWS_VIRTUAL_HOSTING=FALSE "$@" gdalinfo /vsis3/proof/dem.tif >"$work/$name.gdal" 2>&1
  theirs=$?
  if [ "$ours" != 0 ] && [ "$theirs" != 0 ] && { [ "$wanted" = - ] || grep -q "$wanted" "$work/$name.log"; }; then
    echo "RESULT $name: geoplumb and gdal both refused PASS"
  else
    echo "RESULT $name: geoplumb exit $ours, gdal exit $theirs, geoplumb said: $(tail -1 "$work/$name.log") FAIL"
    failed=1
  fi
}
refused_both no-credentials AWS_NO_SIGN_REQUEST
refused_both wrong-credentials - AWS_ACCESS_KEY_ID="$access" AWS_SECRET_ACCESS_KEY=wrong
refused_both unsigned-private - AWS_NO_SIGN_REQUEST=YES

gdal_translate -q -srcwin 1200 1500 900 900 "$dem" "$work/public-gdal.tif" || exit 2
read -r west south east north pixel epsg < <(file_grid "$work/public-gdal.tif")
env -u AWS_ACCESS_KEY_ID -u AWS_SECRET_ACCESS_KEY AWS_NO_SIGN_REQUEST=YES AWS_REGION=eu-central-1 \
  "$geoplumb" run "$work/layers.toml" public "--bbox=$west,$south,$east,$north" --crs "EPSG:$epsg" \
  --resolution "$pixel" --format gtiff -o "$work/public.tif" >"$work/public.log" 2>&1 \
  || { cat "$work/public.log"; echo "FAIL: run public"; exit 1; }
compare_cells public "$work/public.tif" "$work/public-gdal.tif" || failed=1

[ "$failed" = 0 ] && echo "PROOF PASS" || { echo "PROOF FAIL: see the FAIL lines above"; exit 1; }
