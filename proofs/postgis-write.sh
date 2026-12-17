#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/postgis-write.sh
# starts a postgis/postgis:18-3.7 container with podman and writes tables into it with `geoplumb run -o PG:...` and,
# in a second database, with `ogr2ogr -f PostgreSQL`, from the same geojson: natural earth 1:110m countries, 1:10m
# provinces, the countries of central europe in utm 32n, a point on each of those in a laea crs with no epsg code, and
# points whose properties have quotes, tabs, backslashes, sql, json, 64 bit integers and mixed case names.
# thresholds, fixed before the first run:
# compare_features.py passes on every pair of tables read by OGR;
# information_schema gives both tables the same columns with the same types and nullability, in any order,
# geometry_columns the same geometry type and srid, spatial_ref_sys the same authority and code for it, and pg_index
# the same key and gist columns;
# an insert that names no ogc_fid succeeds, so the key's sequence is past the ids written;
# a second geoplumb run into a table that exists fails and changes no row, where ogr2ogr adds every row again with exit
# code 0, which is printed;
# geoplumb refuses a password in the connection string;
# every real in geoplumb's table equals the source's, where ogr2ogr loses at least one. this was added after the first
# run, in which ogr2ogr rounded the thirds among the last layer's values to 15 digits. they are quarters now.
# the container is removed at exit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
compare="$(cd "$(dirname "$0")" && pwd)/compare_features.py"
image=docker.io/postgis/postgis:18-3.7
container=geoplumb-proof-postgis-write-$$
work=$(mktemp -d)
trap 'podman rm -f "$container" >/dev/null 2>&1; rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces"
command -v podman >/dev/null || { echo "INCONCLUSIVE: podman is not installed"; exit 1; }
# grep -q exits at its match, and pipefail counts the SIGPIPE the listing then gets
ogrinfo --formats | grep '^ *PostgreSQL ' >/dev/null || { echo "INCONCLUSIVE: this GDAL has no PostgreSQL driver"; exit 1; }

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
for database in ours gdal; do
  psql_in -d postgres -c "CREATE DATABASE $database" || { echo "FAIL: the database did not start"; exit 1; }
  psql_in -d "$database" -c "CREATE EXTENSION postgis" || { echo "FAIL: create extension"; exit 1; }
done
server="host=127.0.0.1 port=$port user=postgres"

python3 -I - "$countries" "$work" <<'EOF' || exit 2
import json
import sys

from osgeo import ogr

ogr.UseExceptions()


def write(name, features):
    with open(f"{sys.argv[2]}/{name}.geojson", "w") as out:
        json.dump({"type": "FeatureCollection", "features": features}, out)


points = []
for feature in json.load(open(sys.argv[1]))["features"]:
    point = ogr.CreateGeometryFromJson(json.dumps(feature["geometry"])).PointOnSurface()
    if 2 < point.GetX() < 16 and 42 < point.GetY() < 56:
        points.append({**feature, "geometry": json.loads(point.ExportToJson())})
write("points", points)
texts = ["O'Brien", 'say "hi"', "tab\there", "line\nbreak\r\n", "back\\slash \\N \\t", "'; DROP TABLE values; --", "東京 é", "", None]
write("hostile", [{"type": "Feature", "geometry": {"type": "Point", "coordinates": [7.1 + index / 10, 45.5]},
                   "properties": {"number": index, "Mixed-Case": text, "select": index * 5_000_000_000, "it's": index / 4,
                                  'quo"te': index % 2 == 0, "document": {"text": text, "list": [1, {"a": None}]}}}
                  for index, text in enumerate(texts)])
reals = [1 / 3, 0.1 + 0.2, 123456789.12345679, 1.2345678901234567e-10, 5e-324, -1.2345678901234567e308]
write("reals", [{"type": "Feature", "geometry": {"type": "Point", "coordinates": [7.1 + index / 10, 45.5]},
                 "properties": {"number": index, "real": real}} for index, real in enumerate(reals)])
EOF
ogr2ogr -q -clipsrc 2 42 16 56 -t_srs EPSG:32632 -nln europe "$work/europe.geojson" "$countries" || exit 2
laea="+proj=laea +lat_0=51.5 +lon_0=10.5 +datum=WGS84 +units=m"
cp "$countries" "$work/countries.geojson" && cp "$provinces" "$work/provinces.geojson" || exit 2
tables=(countries provinces europe points hostile)
for table in "${tables[@]}" reals; do
  printf '[[layer]]\nname = "%s"\nsource = { kind = "geojson", path = "%s/%s.geojson" }\n' "$table" "$work" "$table"
done >"$work/layers.toml"

failed=0
world=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001)
utm=(--bbox=-200000,4500000,1100000,6300000 --crs EPSG:32632 --resolution 1000)
local_crs=(--bbox=-1500000,-1500000,1500000,1500000 --crs "$laea" --resolution 1000)
degrees=(--bbox=7,45,9,46 --crs EPSG:4326 --resolution 0.001)
declare -A windows=([countries]=world [provinces]=world [europe]=utm [points]=local_crs [hostile]=degrees [reals]=degrees)
declare -A keys=([countries]=name [provinces]=adm1_code [europe]=name [points]=name [hostile]=number)
run() {
  local table=$1 connection=$2
  local -n window=${windows[$table]}
  "$geoplumb" run "$work/layers.toml" "$table" "${window[@]}" -o "PG:$connection" >"$work/$table.log" 2>&1
}
load() {
  local table=$1 target=()
  [ "$table" = points ] && target=(-t_srs "$laea")
  ogr2ogr -q -f PostgreSQL "PG:$server dbname=gdal" "$work/$table.geojson" -nln "$table" "${target[@]}" >"$work/$table.gdal.log" 2>&1
}
for table in "${tables[@]}"; do
  run "$table" "$server dbname=ours" || { cat "$work/$table.log"; echo "FAIL: geoplumb run $table"; exit 1; }
  load "$table" || { cat "$work/$table.gdal.log"; echo "FAIL: ogr2ogr $table"; exit 1; }
  python3 -I "$compare" "$table" "PG:$server dbname=ours" "$table" "PG:$server dbname=gdal" "$table" "${keys[$table]}" --any-winding || failed=1
done

run reals "$server dbname=ours" || { cat "$work/reals.log"; echo "FAIL: geoplumb run reals"; exit 1; }
load reals || { cat "$work/reals.gdal.log"; echo "FAIL: ogr2ogr reals"; exit 1; }
for database in ours gdal; do
  psql_in -d "$database" -tA -c "SELECT number, real FROM reals ORDER BY number" >"$work/$database.reals" || exit 2
done
python3 -I - "$work" <<'EOF' || failed=1
import json
import sys

source = [feature["properties"]["real"] for feature in json.load(open(f"{sys.argv[1]}/reals.geojson"))["features"]]
lost = {}
for side in ["ours", "gdal"]:
    read = [float(line.split("|")[1]) for line in open(f"{sys.argv[1]}/{side}.reals")]
    lost[side] = [pair for pair in zip(source, read, strict=True) if pair[0] != pair[1]]
passed = not lost["ours"] and lost["gdal"]
print(f"RESULT reals: geoplumb's table loses {len(lost['ours'])} of {len(source)}, ogr2ogr's {len(lost['gdal'])}: "
      f"{lost['gdal']} {'PASS' if passed else 'FAIL'}")
sys.exit(0 if passed else 3)
EOF

definition() {
  psql_in -d "$1" -tA <<SQL
SELECT column_name, data_type, is_nullable FROM information_schema.columns WHERE table_schema = 'public'
  AND table_name = '$2' ORDER BY column_name COLLATE "C";
SELECT 'geometry', type, coord_dimension, srid FROM geometry_columns WHERE f_table_name = '$2';
SELECT 'srs', auth_name, auth_srid FROM spatial_ref_sys JOIN geometry_columns USING (srid) WHERE f_table_name = '$2';
SELECT 'index', am.amname, i.indisprimary, i.indisunique, a.attname FROM pg_index i JOIN pg_class c ON c.oid = i.indexrelid
  JOIN pg_am am ON am.oid = c.relam JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey)
  WHERE i.indrelid = '"$2"'::regclass ORDER BY am.amname;
SQL
}
for table in "${tables[@]}"; do
  definition ours "$table" >"$work/ours.definition" && definition gdal "$table" >"$work/gdal.definition" || exit 2
  if diff "$work/ours.definition" "$work/gdal.definition" >"$work/definition.diff"; then
    echo "RESULT $table definition: $(grep -vc '^index\|^srs\|^geometry|' "$work/ours.definition") columns, $(grep '^geometry|' "$work/ours.definition"), $(grep -c '^index' "$work/ours.definition") indexes PASS"
  else
    echo "RESULT $table definition: FAIL"; head -20 "$work/definition.diff"; failed=1
  fi
done

psql_in -d ours -c "INSERT INTO hostile (number) VALUES (100)" || { echo "FAIL: an insert collides with a written id"; failed=1; }
rows() { psql_in -d "$1" -tA -c "SELECT count(*) FROM countries"; }
before=$(rows ours)
run countries "$server dbname=ours" && { echo "FAIL: geoplumb wrote over a table that exists"; failed=1; }
[ "$before" = "$(rows ours)" ] || { echo "FAIL: rows changed"; failed=1; }
echo "a table that exists: $(tail -n 1 "$work/countries.log")"
load countries
echo "ogr2ogr into a table that exists exits $? and leaves $(rows gdal) rows of $before countries"
run hostile "$server dbname=ours password=$PGPASSWORD" && { echo "FAIL: geoplumb took a password"; failed=1; }
grep -q "$PGPASSWORD" "$work/hostile.log" && { echo "FAIL: geoplumb printed the password"; failed=1; }
echo "a password: $(tail -n 1 "$work/hostile.log")"

if [ "$failed" = 0 ]; then echo "PROOF PASS"; else echo "PROOF FAIL: see the FAIL lines above"; exit 1; fi
