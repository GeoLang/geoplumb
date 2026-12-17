#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/shapefile-write.sh
# writes shapefiles with `geoplumb run -o .shp` and with `ogr2ogr -lco ENCODING=UTF-8` from the same geojson and
# compares them: natural earth 1:110m countries, their borders as lines, a point on each with every field, the
# countries of central europe in utm 32n, 1:10m provinces, and points with field names and numbers a .dbf has trouble
# with. the geojson has its properties in alphabetical order, the order geoplumb writes fields in.
# thresholds, fixed before the first run:
# compare_features.py passes on every layer, the .prj and .cpg files are the same bytes, and the .dbf files are the same
# bytes after their date, also in a crs with no epsg code;
# the .shp and .shx of the points, which no tile edge cuts, are the same bytes too;
# the field names match ogr2ogr's but for the ones ogr2ogr cuts inside a utf-8 character, which geoplumb cuts before it;
# every real reads back equal to the source's, where ogr2ogr loses at least one;
# geoplumb refuses two shape types and a text over 254 bytes, and leaves no file
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
compare="$(cd "$(dirname "$0")" && pwd)/compare_features.py"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces"
mkdir "$work/ours" "$work/gdal" "$work/latin1"

python3 -I - "$countries" "$provinces" "$work" <<'EOF' || exit 2
import json
import sys

from osgeo import ogr

ogr.UseExceptions()
countries_path, provinces_path, work = sys.argv[1:]


def write(name, features):
    for index, feature in enumerate(features):
        feature.pop("bbox", None)
        feature["properties"] = dict(sorted(feature["properties"].items()))
    with open(f"{work}/{name}.geojson", "w") as out:
        json.dump({"type": "FeatureCollection", "features": features}, out)


def derived(features, geometry_of):
    return [{"type": "Feature", "properties": feature["properties"],
             "geometry": json.loads(geometry_of(ogr.CreateGeometryFromJson(json.dumps(feature["geometry"]))).ExportToJson())}
            for feature in features]


def point(properties, x):
    return {"type": "Feature", "properties": properties, "geometry": {"type": "Point", "coordinates": [x, 45.5]}}


countries = json.load(open(countries_path))["features"]
write("countries", countries)
write("points", derived(countries, lambda geometry: geometry.PointOnSurface()))
write("borders", derived(countries, lambda geometry: geometry.Boundary()))
write("provinces", json.load(open(provinces_path))["features"])
write("europe_points", [feature for feature in derived(countries, lambda geometry: geometry.PointOnSurface())
                        if 2 < feature["geometry"]["coordinates"][0] < 16 and 42 < feature["geometry"]["coordinates"][1] < 56])
names = ["NAME", "name", "Name2", "population_2020", "population_2021", "population_2022", "x.y:z", "nine char ten",
         "averyveryé", "région_été", "東京都の人口"]
write("names", [point({name: index for index, name in enumerate(names)}, 7.5)])
reals = [0.1, 1.5, -123456789.123, 0.12345678901234568, 1.2345678901234e-10, 1e24, -2.5e200, 5e-324, 1234567.891]
write("reals", [point({"id": index, "real": real, "long": 9007199254740993 + index, "text": "x" * index},
                      7.5 + index / 100) for index, real in enumerate(reals)])
write("mixed", countries[:1] + [point({"a": 1}, 7.5)])
write("long", [point({"note": "x" * 255}, 7.5)])
EOF
ogr2ogr -q -clipsrc 2 42 16 56 -t_srs EPSG:32632 "$work/europe.geojson" "$work/countries.geojson" || exit 2
laea="+proj=laea +lat_0=52 +lon_0=10 +x_0=4321000 +y_0=3210000 +ellps=GRS80 +units=m"
layers=(countries points borders europe europe_points provinces names reals mixed long)
for layer in "${layers[@]}"; do
  printf '[[layer]]\nname = "%s"\nsource = { kind = "geojson", path = "%s/%s.geojson" }\n' "$layer" "$work" "$layer"
done >"$work/layers.toml"

world=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001)
degree=(--bbox=7,45,8,46 --crs EPSG:4326 --resolution 0.00001)
failed=0
run() {
  local output=$1 layer=$2
  shift 2
  "$geoplumb" run "$work/layers.toml" "$layer" "$@" -o "$work/ours/$output.shp" >"$work/$output.log" 2>&1
}
for layer in countries points borders provinces names reals; do
  case $layer in names | reals) window=("${degree[@]}") ;; *) window=("${world[@]}") ;; esac
  run "$layer" "$layer" "${window[@]}" || { cat "$work/$layer.log"; echo "FAIL: geoplumb run $layer"; exit 1; }
  ogr2ogr -q -lco ENCODING=UTF-8 "$work/gdal/$layer.shp" "$work/$layer.geojson" 2>/dev/null || { echo "FAIL: ogr2ogr $layer"; exit 1; }
done
run europe europe --bbox=-200000,4500000,1100000,6300000 --crs EPSG:32632 --resolution 1000 \
  || { cat "$work/europe.log"; echo "FAIL: geoplumb run europe"; exit 1; }
ogr2ogr -q -lco ENCODING=UTF-8 "$work/gdal/europe.shp" "$work/europe.geojson" 2>/dev/null || exit 2
run points_laea europe_points --bbox=2500000,1500000,6500000,5500000 --crs "$laea" --resolution 1000 \
  || { cat "$work/points_laea.log"; echo "FAIL: geoplumb run points_laea"; exit 1; }
ogr2ogr -q -lco ENCODING=UTF-8 -t_srs "$laea" "$work/gdal/points_laea.shp" "$work/europe_points.geojson" 2>/dev/null || exit 2

for layer_key in countries:NAME points:NAME borders:NAME europe:NAME provinces:adm1_code points_laea:NAME; do
  layer=${layer_key%:*}
  python3 -I "$compare" "$layer" "$work/ours/$layer.shp" "$layer" "$work/gdal/$layer.shp" "$layer" "${layer_key#*:}" || failed=1
done

# ogr2ogr's default encoding, for the count of texts it loses
ogr2ogr -q "$work/latin1/countries.shp" "$work/countries.geojson" 2>"$work/latin1.log" || exit 2
latin1_status=$?
for layer_window in mixed:-180,-90,180,90 long:7,45,8,46; do
  layer=${layer_window%%:*}
  if run "$layer" "$layer" "--bbox=${layer_window#*:}" --crs EPSG:4326 --resolution 0.01 || compgen -G "$work/ours/$layer.*" >/dev/null; then
    echo "FAIL: geoplumb wrote $layer.shp"; failed=1
  fi
done

python3 -I - "$work" "$latin1_status" <<'EOF' || failed=1
import json
import sys
from pathlib import Path

from osgeo import gdal, ogr

gdal.UseExceptions()
ogr.UseExceptions()
work, latin1_status = Path(sys.argv[1]), int(sys.argv[2])
failures = []


def content(side, layer, extension):
    data = (work / side / f"{layer}.{extension}").read_bytes()
    # bytes 1 to 3 of a .dbf are the date of the write
    return data[:1] + data[4:] if extension == "dbf" else data


whole = {"countries": "dbf prj cpg", "borders": "dbf prj cpg", "europe": "dbf prj cpg", "provinces": "dbf prj cpg",
         "points": "shp shx dbf prj cpg", "points_laea": "dbf prj cpg"}
for layer, extensions in whole.items():
    for extension in extensions.split():
        if content("ours", layer, extension) != content("gdal", layer, extension):
            failures.append(f"{layer}.{extension} differs from ogr2ogr's")
print(f"RESULT bytes: {sum(len(extensions.split()) for extensions in whole.values())} files compared with ogr2ogr's "
      f"{'FAIL' if failures else 'PASS'}")


def raw_names(side):
    header = content(side, "names", "dbf")
    length = int.from_bytes(header[5:7], "little")
    return [header[at:at + 11].split(b"\0")[0] for at in range(29, length - 4, 32)]


failed_before = len(failures)
ours, theirs = raw_names("ours"), raw_names("gdal")
cut_characters = 0
for a, b in zip(ours, theirs, strict=True):
    try:
        b.decode()
        same = a == b
    except UnicodeDecodeError:
        cut_characters += 1
        same = a == b.decode(errors="ignore").encode()
    if not same:
        failures.append(f"field {a!r} where ogr2ogr has {b!r}")
print(f"RESULT names: {len(ours)} fields, {cut_characters} of ogr2ogr's end in half a character, geoplumb's "
      f"{[name.decode() for name in ours]} {'FAIL' if len(failures) > failed_before or not cut_characters else 'PASS'}")

failed_before = len(failures)
source = [feature["properties"] for feature in json.load(open(work / "reals.geojson"))["features"]]


def lost(side):
    # the .dbf text, since ogr reads an integer of 19 digits as a real
    dataset = ogr.Open(str(work / side / "reals.shp"))
    layer = dataset.GetLayer(0)
    return [(wanted["real"], feature["real"]) for wanted, feature in zip(source, layer, strict=True)
            if feature["real"] != wanted["real"]]


if lost("ours"):
    failures.append(f"reals lost: {lost('ours')}")
print(f"RESULT reals: geoplumb's .shp loses {len(lost('ours'))} of {len(source)}, ogr2ogr's {len(lost('gdal'))}: "
      f"{lost('gdal')} {'FAIL' if len(failures) > failed_before or not lost('gdal') else 'PASS'}")

dataset, right = ogr.Open(str(work / "latin1/countries.shp")), ogr.Open(str(work / "gdal/countries.shp"))
layer, right_layer = dataset.GetLayer(0), right.GetLayer(0)
names = [field.GetName() for field in right_layer.schema if field.GetType() == ogr.OFTString]
changed = sum(a[name] != b[name] for a, b in zip(layer, right_layer) for name in names)
print(f"ogr2ogr without -lco ENCODING=UTF-8 exits {latin1_status} and changes {changed} texts of the countries")
for failure in failures[:20]:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
echo "geoplumb's refusals: $(tail -qn 1 "$work/mixed.log" "$work/long.log" | tr '\n' ' ')"

if [ "$failed" = 0 ]; then echo "PROOF PASS"; else echo "PROOF FAIL: see the FAIL lines above"; exit 1; fi
