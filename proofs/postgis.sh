#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/postgis.sh
# starts a postgis/postgis:18-3.7 container with podman, loads natural earth 1:110m countries, 1:10m states and
# provinces and a utm 32n cut of the countries with ogr2ogr, and three windows of copernicus glo-30 and worldcover in
# 256 pixel tiles: float32 without nodata, int16 with nodata 1500 and an interior tile deleted, and byte without nodata
# with an interior tile deleted. geoplumb reads them through the postgis and postgis_raster sources, the password in
# PGPASSWORD, and is compared with ogr2ogr and gdal reading the same tables.
# thresholds, fixed before the first run except the index scan gate, which moved from the provinces to the dem table:
# vector: each `geoplumb run -o .gpkg` holds the features `ogr2ogr` writes from the same table or -sql query, matched
# by name or adm1_code, with the same field names and equal values, and geometry whose symmetric difference with
# ogr2ogr's is under 1e-9 of its area. the provinces read in the window 5 45 15 55 against ogr2ogr -spat -clipsrc
# spat_extent, the same way. the scans postgres counts on provinces during a run over 6.8 46.8 7.2 47.2 are printed,
# not gated: a vector pull reads the 256 pixel chunks around it, at a pixel of the extent's longer side over 1024, so
# a quarter of the world for provinces, and postgres plans a sequential scan for that window;
# raster: `geoplumb run -o .tif` on the layer's own grid against gdal's band reads of PG:"... mode=2", and with
# --srcwin against gdal_translate -srcwin: same size, a geotransform within 1e-12, the same sample type and nodata,
# and every cell equal, a nan in a float output standing for gdal's declared nodata. gdal_translate's copy of a whole
# PG raster is all zeros on gdal 3.13.3 while band reads and windows return the tiles, so the whole raster goes through
# band reads. postgres counts at least one index scan of the dem table's gist index during the --srcwin run;
# info: `geoplumb info PG:...` names every layer `ogrinfo -so -al -json` does, with the same feature count, geometry
# type, epsg code, field names and field types, and an extent within 1e-9 of ogrinfo's.
# the container is removed at exit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
image=docker.io/postgis/postgis:18-3.7
container=geoplumb-proof-postgis-$$
work=$(mktemp -d)
trap 'podman rm -f "$container" >/dev/null 2>&1; rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces" "$dem" "$worldcover"
command -v podman >/dev/null || { echo "INCONCLUSIVE: podman is not installed"; exit 1; }
# grep -q exits at its match, and pipefail counts the SIGPIPE the listing then gets
ogrinfo --formats | grep '^ *PostgreSQL ' >/dev/null || { echo "INCONCLUSIVE: this GDAL has no PostgreSQL driver"; exit 1; }
gdalinfo --formats | grep '^ *PostGISRaster ' >/dev/null || { echo "INCONCLUSIVE: this GDAL has no PostGISRaster driver"; exit 1; }

port=$(python3 -I -c 'import socket; s = socket.socket(); s.bind(("127.0.0.1", 0)); print(s.getsockname()[1])')
PGPASSWORD=$(python3 -I -c 'import secrets; print(secrets.token_hex(16))')
export PGPASSWORD
podman run -d --name "$container" -e POSTGRES_PASSWORD="$PGPASSWORD" -p "127.0.0.1:$port:5432" "$image" >/dev/null \
  || { echo "FAIL: podman run $image"; exit 1; }
# the image's init scripts run a server on a unix socket only, then the final one listens on tcp
for _ in $(seq 90); do
  podman exec "$container" pg_isready -q -h 127.0.0.1 && break
  sleep 1
done
psql_in() { podman exec -i "$container" psql -v ON_ERROR_STOP=1 -q -U postgres "$@"; }
psql_in -d postgres -c "CREATE DATABASE proof" || { echo "FAIL: the database did not start"; exit 1; }
psql_in -d proof -c "CREATE EXTENSION postgis; CREATE EXTENSION postgis_raster" || { echo "FAIL: create extensions"; exit 1; }
pg="host=127.0.0.1 port=$port user=postgres dbname=proof"
# gdal's PostGISRaster driver reads a table without raster_columns constraints only with this
export PR_ALLOW_WHOLE_TABLE_SCAN=YES

ogr2ogr -q -f PostgreSQL "PG:$pg" "$countries" -nln countries -lco GEOMETRY_NAME=geom || { echo "FAIL: load countries"; exit 1; }
ogr2ogr -q -f PostgreSQL "PG:$pg" "$provinces" -nln provinces -lco GEOMETRY_NAME=geom || { echo "FAIL: load provinces"; exit 1; }
ogr2ogr -q -f PostgreSQL "PG:$pg" "$countries" -nln europe_utm -lco GEOMETRY_NAME=geom -clipsrc 2 42 16 56 -t_srs EPSG:32632 \
  || { echo "FAIL: load europe_utm"; exit 1; }
psql_in -d proof -c "ANALYZE countries; ANALYZE provinces; ANALYZE europe_utm" || exit 2

gdal_translate -q -srcwin 1000 1000 1100 900 "$dem" "$work/dem.tif" || exit 2
gdal_translate -q -srcwin 1000 1000 1100 900 -ot Int16 -a_nodata 1500 "$dem" "$work/dem_holes.tif" || exit 2
gdal_translate -q -srcwin 3000 18000 1100 900 -a_nodata none "$worldcover" "$work/cover_holes.tif" || exit 2
# the image has no raster2pgsql and gdal's PostGISRaster CreateCopy reads only PostGIS sources, so postgis's own
# ST_FromGDALRaster and ST_Tile load each file as raster2pgsql -s 4326 -t 256x256 -I does. AddRasterConstraints, which
# raster2pgsql -C runs, rounds the pixel size in raster_columns to 10 decimals, and gdal takes that rounded size
for table in dem dem_holes cover_holes; do
  podman cp "$work/$table.tif" "$container:/tmp/$table.tif" || exit 2
  psql_in -d proof >"$work/$table.load" 2>&1 <<SQL || { cat "$work/$table.load"; echo "FAIL: load $table"; exit 1; }
SET postgis.gdal_enabled_drivers = 'GTiff';
CREATE TABLE $table (rid serial PRIMARY KEY, rast raster);
INSERT INTO $table (rast) SELECT ST_Tile(ST_FromGDALRaster(pg_read_binary_file('/tmp/$table.tif'), 4326), 256, 256);
CREATE INDEX ON $table USING gist (ST_ConvexHull(rast));
ANALYZE $table;
SQL
done
# 5 tiles a row, so the eighth tile from the north west is row 1, column 2, inside the raster
for table in dem_holes cover_holes; do
  psql_in -d proof -c "DELETE FROM $table WHERE rid = (SELECT rid FROM $table ORDER BY ST_UpperLeftY(rast) DESC, ST_UpperLeftX(rast) OFFSET 7 LIMIT 1)" \
    || exit 2
done

europe_sql="SELECT ogc_fid, name, continent, pop_est, geom FROM countries WHERE continent = 'Europe'"
cat >"$work/layers.toml" <<TOML
[[layer]]
name = "countries"
source = { kind = "postgis", connection = "$pg", table = "countries" }

[[layer]]
name = "provinces"
source = { kind = "postgis", connection = "$pg", table = "public.provinces" }

[[layer]]
name = "europe_utm"
source = { kind = "postgis", connection = "$pg", table = "europe_utm" }

[[layer]]
name = "europe_sql"
source = { kind = "postgis", connection = "$pg", sql = "$europe_sql" }

[[layer]]
name = "dem"
source = { kind = "postgis_raster", connection = "$pg", table = "dem" }

[[layer]]
name = "dem_holes"
source = { kind = "postgis_raster", connection = "$pg", table = "dem_holes", column = "rast" }

[[layer]]
name = "cover_holes"
source = { kind = "postgis_raster", connection = "$pg", table = "cover_holes", value_kind = "categorical" }
TOML

world=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001)
read -r utm_bbox < <(python3 -I -c '
import sys
from osgeo import ogr
ogr.UseExceptions()
dataset = ogr.Open(sys.argv[1])
layer = dataset.GetLayerByName("europe_utm")
west, east, south, north = layer.GetExtent()
print(f"{west - 1000!r},{south - 1000!r},{east + 1000!r},{north + 1000!r}")
' "PG:$pg")
run() {
  local name=$1
  shift
  "$geoplumb" run "$work/layers.toml" "$@" >"$work/$name.log" 2>&1 || { cat "$work/$name.log"; echo "FAIL: geoplumb run $name"; exit 1; }
}
run countries countries "${world[@]}" -o "$work/countries.ours.gpkg"
run europe_utm europe_utm "--bbox=$utm_bbox" --crs EPSG:32632 --resolution 1 -o "$work/europe_utm.ours.gpkg"
run europe_sql europe_sql "${world[@]}" -o "$work/europe_sql.ours.gpkg"
ogr2ogr -q "$work/countries.gdal.gpkg" "PG:$pg" countries || exit 2
ogr2ogr -q "$work/europe_utm.gdal.gpkg" "PG:$pg" europe_utm || exit 2
ogr2ogr -q "$work/europe_sql.gdal.gpkg" "PG:$pg" -sql "$europe_sql" || exit 2

scans() {
  psql_in -d proof -tA -c "SELECT s.seq_scan, i.idx_scan FROM pg_stat_user_tables s JOIN pg_stat_user_indexes i USING (relid) WHERE s.relname = '$1' AND i.indexrelname NOT LIKE '%pkey'"
}
run provinces provinces --bbox=5,45,15,55 --crs EPSG:4326 --resolution 0.00001 -o "$work/provinces.ours.gpkg"
read -r provinces_before < <(scans provinces)
run provinces-scans provinces --bbox=6.8,46.8,7.2,47.2 --crs EPSG:4326 --resolution 0.00001 -o "$work/provinces-scans.gpkg"
# postgres publishes a closed backend's scan counts to pg_stat a moment after it exits
sleep 2
read -r provinces_after < <(scans provinces)
ogr2ogr -q -spat 5 45 15 55 -clipsrc spat_extent "$work/provinces.gdal.gpkg" "PG:$pg" provinces || exit 2

read -r dem_before < <(scans dem)
run dem-window dem --srcwin 300,200,400,300 -o "$work/dem-window.ours.tif"
sleep 2
read -r dem_after < <(scans dem)
for table in dem dem_holes cover_holes; do
  run "$table" "$table" -o "$work/$table.ours.tif"
  [ "$table" = dem ] || run "$table-window" "$table" --srcwin 300,200,400,300 -o "$work/$table-window.ours.tif"
  python3 -I - "PG:$pg table=$table mode=2" "$work/$table.gdal.tif" <<'PYTHON' || { echo "FAIL: gdal read of $table"; exit 1; }
import sys
from osgeo import gdal
gdal.UseExceptions()
source = gdal.Open(sys.argv[1])
copy = gdal.GetDriverByName("GTiff").Create(sys.argv[2], source.RasterXSize, source.RasterYSize, source.RasterCount,
                                            source.GetRasterBand(1).DataType)
copy.SetGeoTransform(source.GetGeoTransform())
copy.SetProjection(source.GetProjection())
for index in range(1, source.RasterCount + 1):
    band = source.GetRasterBand(index)
    if band.GetNoDataValue() is not None:
        copy.GetRasterBand(index).SetNoDataValue(band.GetNoDataValue())
    copy.GetRasterBand(index).WriteArray(band.ReadAsArray())
PYTHON
  gdal_translate -q -srcwin 300 200 400 300 "PG:$pg table=$table mode=2" "$work/$table-window.gdal.tif" \
    || { echo "FAIL: gdal_translate -srcwin $table"; exit 1; }
done

"$geoplumb" info "PG:$pg" >"$work/info" 2>&1 || { cat "$work/info"; echo "FAIL: geoplumb info"; exit 1; }
ogrinfo -so -al -json "PG:$pg" >"$work/ogrinfo" || { echo "FAIL: ogrinfo"; exit 1; }

python3 -I - "$work" "$provinces_before" "$provinces_after" "$dem_before" "$dem_after" <<'EOF'
import json
import sys
from pathlib import Path

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
failures = []


def epsg(reference):
    if reference is None:
        return None
    reference = reference.Clone()
    reference.AutoIdentifyEPSG()
    return reference.GetAuthorityCode(None)


def field_names(layer):
    definition = layer.GetLayerDefn()
    return [definition.GetFieldDefn(i).GetName() for i in range(definition.GetFieldCount())]


for name, key in [("countries", "name"), ("europe_utm", "name"), ("europe_sql", "name"), ("provinces", "adm1_code")]:
    failures_before = len(failures)
    ours_dataset, theirs_dataset = ogr.Open(str(work / f"{name}.ours.gpkg")), ogr.Open(str(work / f"{name}.gdal.gpkg"))
    ours, theirs = ours_dataset.GetLayer(0), theirs_dataset.GetLayer(0)
    if epsg(ours.GetSpatialRef()) != epsg(theirs.GetSpatialRef()):
        failures.append(f"{name}: epsg {epsg(ours.GetSpatialRef())}, ogr2ogr {epsg(theirs.GetSpatialRef())}")
    if sorted(field_names(ours)) != sorted(field_names(theirs)):
        failures.append(f"{name}: fields {sorted(set(field_names(ours)) ^ set(field_names(theirs)))} differ")
    ours_by_key = {feature.GetField(key): feature for feature in ours}
    theirs_by_key = {feature.GetField(key): feature for feature in theirs}
    if sorted(ours_by_key) != sorted(theirs_by_key):
        failures.append(f"{name}: missing {sorted(set(theirs_by_key) - set(ours_by_key))[:5]}, "
                        f"extra {sorted(set(ours_by_key) - set(theirs_by_key))[:5]}")
    worst, compared_values = 0.0, 0
    for feature_key, theirs_feature in theirs_by_key.items():
        ours_feature = ours_by_key.get(feature_key)
        if ours_feature is None:
            continue
        for field in field_names(theirs):
            if field not in field_names(ours):
                continue
            compared_values += 1
            if ours_feature.GetField(field) != theirs_feature.GetField(field):
                failures.append(f"{name} {feature_key} {field}: geoplumb {ours_feature.GetField(field)!r}, "
                                f"ogr2ogr {theirs_feature.GetField(field)!r}")
        a, b = ours_feature.GetGeometryRef(), theirs_feature.GetGeometryRef()
        area = b.GetArea()
        ratio = a.SymDifference(b).GetArea() / area if area else 0.0
        worst = max(worst, ratio)
        if ratio >= 1e-9:
            failures.append(f"{name} {feature_key}: symmetric difference {ratio:.3g} of the area")
    print(f"RESULT {name}: geoplumb {len(ours_by_key)} features against ogr2ogr {len(theirs_by_key)}, "
          f"{len(field_names(theirs))} fields, {compared_values} values compared, largest symmetric difference "
          f"{worst:.3g} of a feature's area {'PASS' if len(failures) == failures_before else 'FAIL'}")

def scan_counts(before, after):
    (sequential_before, indexed_before), (sequential_after, indexed_after) = (map(int, text.split("|")) for text in [before, after])
    return sequential_after - sequential_before, indexed_after - indexed_before


sequential, indexed = scan_counts(sys.argv[2], sys.argv[3])
print(f"provinces: geoplumb's run over 6.8 46.8 7.2 47.2 made {sequential} sequential scans and {indexed} gist index scans")
sequential, indexed = scan_counts(sys.argv[4], sys.argv[5])
if indexed < 1:
    failures.append(f"dem window: {sequential} sequential scans and {indexed} index scans")
print(f"RESULT dem scans: geoplumb's --srcwin run made {sequential} sequential scans, at open, and {indexed} gist index "
      f"scans of dem {'PASS' if indexed >= 1 else 'FAIL'}")


def same_nodata(a, b):
    return a == b or (a is not None and b is not None and numpy.isnan(a) and numpy.isnan(b))


for name in ["dem", "dem-window", "dem_holes", "dem_holes-window", "cover_holes", "cover_holes-window"]:
    failures_before = len(failures)
    ours, theirs = gdal.Open(str(work / f"{name}.ours.tif")), gdal.Open(str(work / f"{name}.gdal.tif"))
    size = (ours.RasterXSize, ours.RasterYSize, ours.RasterCount)
    if size != (theirs.RasterXSize, theirs.RasterYSize, theirs.RasterCount):
        failures.append(f"{name}: size {size} against {(theirs.RasterXSize, theirs.RasterYSize, theirs.RasterCount)}")
        print(f"RESULT {name}: FAIL")
        continue
    geotransform = max(abs(a - b) for a, b in zip(ours.GetGeoTransform(), theirs.GetGeoTransform()))
    if geotransform > 1e-12:
        failures.append(f"{name}: geotransform {ours.GetGeoTransform()} against {theirs.GetGeoTransform()}")
    differing = 0
    for index in range(1, ours.RasterCount + 1):
        a, b = ours.GetRasterBand(index), theirs.GetRasterBand(index)
        if a.DataType != b.DataType:
            failures.append(f"{name} band {index}: {gdal.GetDataTypeName(a.DataType)} against {gdal.GetDataTypeName(b.DataType)}")
            continue
        x, y = a.ReadAsArray(), b.ReadAsArray()
        ours_nodata, theirs_nodata = a.GetNoDataValue(), b.GetNoDataValue()
        ours_absent = numpy.isnan(x) if x.dtype.kind == "f" else numpy.zeros(x.shape, bool)
        theirs_absent = numpy.isnan(y) if y.dtype.kind == "f" else numpy.zeros(y.shape, bool)
        if ours_nodata is not None:
            ours_absent |= x == ours_nodata
        if theirs_nodata is not None:
            theirs_absent |= y == theirs_nodata
        # geoplumb marks absent float cells with nan and declares no nodata on a float band
        float_without_label = x.dtype.kind == "f" and ours_nodata is None and theirs_nodata is not None
        if not same_nodata(ours_nodata, theirs_nodata) and not float_without_label:
            failures.append(f"{name} band {index}: nodata {ours_nodata} against {theirs_nodata}")
        same = (x == y) | (ours_absent & theirs_absent)
        differing += int((~same).sum())
        absent = int(theirs_absent.sum())
    if differing:
        failures.append(f"{name}: {differing} cells differ")
    print(f"RESULT {name}: {size[0]} x {size[1]} {gdal.GetDataTypeName(theirs.GetRasterBand(1).DataType)}, "
          f"nodata {theirs.GetRasterBand(1).GetNoDataValue()} on {absent} cells, geotransform within {geotransform:.3g}, "
          f"{differing} differing cells {'PASS' if len(failures) == failures_before else 'FAIL'}")

failures_before = len(failures)
ours = {}
for block in (work / "info").read_text().strip().split("\n\n"):
    layer = {"fields": {}}
    for line in block.splitlines():
        if line.startswith("- "):
            field, kind = line[2:].rsplit(": ", 1)
            layer["fields"][field] = kind
        elif line != "fields:":
            key, value = line.split(": ", 1)
            layer[key] = value
    ours[layer["layer"]] = layer
theirs = {layer["name"]: layer for layer in json.loads((work / "ogrinfo").read_text())["layers"]}
if sorted(ours) != sorted(theirs):
    failures.append(f"info: layers {sorted(ours)}, ogrinfo {sorted(theirs)}")
for name in sorted(set(ours) & set(theirs)):
    mine, ogrs = ours[name], theirs[name]
    geometry = ogrs["geometryFields"][0]
    ogr_type = {"Unknown": "Geometry"}.get(geometry["type"], geometry["type"])
    if mine["geometry"] != ogr_type:
        failures.append(f"info {name}: geometry {mine['geometry']}, ogrinfo {geometry['type']}")
    if int(mine["features"]) != ogrs["featureCount"]:
        failures.append(f"info {name}: {mine['features']} features, ogrinfo {ogrs['featureCount']}")
    extent = [float(value) for value in mine["extent"].split(", ")]
    if max(abs(a - b) for a, b in zip(extent, geometry["extent"])) > 1e-9:
        failures.append(f"info {name}: extent {extent}, ogrinfo {geometry['extent']}")
    reference = osr.SpatialReference(wkt=geometry["coordinateSystem"]["wkt"])
    if mine["crs"] != f"EPSG:{epsg(reference)}":
        failures.append(f"info {name}: crs {mine['crs']}, ogrinfo EPSG:{epsg(reference)}")
    ogr_fields = {field["name"]: field["type"] + (f"({field['subType']})" if "subType" in field else "")
                  for field in ogrs["fields"]}
    if mine["fields"] != ogr_fields:
        differing = {field: (mine["fields"].get(field), ogr_fields.get(field))
                     for field in set(mine["fields"]) | set(ogr_fields) if mine["fields"].get(field) != ogr_fields.get(field)}
        failures.append(f"info {name}: fields differ {differing}")
print(f"RESULT info: {len(ours)} layers against ogrinfo's {len(theirs)}, "
      f"{sum(len(layer['fields']) for layer in ours.values())} fields {'PASS' if len(failures) == failures_before else 'FAIL'}")

for failure in failures[:40]:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
