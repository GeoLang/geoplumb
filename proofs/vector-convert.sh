#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/vector-convert.sh
# reads natural earth 1:110m countries as geojson, compares `geoplumb info` with `ogrinfo -so -al -json` on it, on the
# .gpkg and .shp ogr2ogr writes from it and on a csv of one point per country, and compares `geoplumb run -o .gpkg`
# with ogr2ogr -where, -select, -sql, -t_srs, -clipsrc and -clipdst writing a .gpkg from it.
# thresholds:
# info names every layer ogrinfo does, with the same feature count, geometry type, epsg code, field names and field
# types, and an extent within 1e-9 of ogrinfo's. geoplumb types a field from its values, so a .gpkg INTEGER or a .shp
# numeric column that ogrinfo calls Integer64 counts as equal to Integer. a .shp that ogrinfo calls Polygon counts as
# equal to Geometry, geoplumb's name for a layer of polygons and multipolygons;
# compare_fids.py passes on the .shp, the csv, a .shp whose first records are deleted and whose next has no shape, a
# geojson whose feature ids repeat, are missing and follow a feature without geometry, and a geojson with an integer
# property named id, inputs added after the first run;
# each run output holds the features ogr2ogr's does, matched by NAME, with the same field names, equal values, the
# epsg code of ogr2ogr's, and geometry that geos finds valid wherever it finds ogr2ogr's valid. in EPSG:4326 its geometry's symmetric difference with ogr2ogr's is under 1e-9 of the area.
# in a projected crs every ogr2ogr vertex is within 1 mm of geoplumb's outline and the symmetric difference is under
# 1e-2 of the area: geoplumb cuts features at its tile edges in the source crs and projects the cut points, which lie
# on the projected curve of a source segment where ogr2ogr keeps the straight chord between projected vertices
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries"

layer=ne_110m_admin_0_countries
ogr2ogr -q "$work/countries.gpkg" "$countries" || { echo "FAIL: ogr2ogr gpkg"; exit 1; }
ogr2ogr -q -lco ENCODING=UTF-8 "$work/countries.shp" "$countries" || { echo "FAIL: ogr2ogr shapefile"; exit 1; }
python3 -I - "$countries" "$work/points.csv" <<'EOF'
import csv
import json
import sys

from osgeo import ogr

collection = json.load(open(sys.argv[1]))
with open(sys.argv[2], "w", newline="") as out:
    writer = csv.writer(out)
    writer.writerow(["name", "x", "y", "pop_est", "gdp_md"])
    for feature in collection["features"]:
        point = ogr.CreateGeometryFromJson(json.dumps(feature["geometry"])).PointOnSurface()
        properties = feature["properties"]
        writer.writerow([properties["NAME"], repr(point.GetX()), repr(point.GetY()), int(properties["POP_EST"]),
                         repr(float(properties["GDP_MD"]) + 0.25)])
EOF
[ -s "$work/points.csv" ] || { echo "FAIL: no csv written"; exit 1; }

for input in "$countries" "$work/countries.gpkg" "$work/countries.shp"; do
  name=$(basename "$input")
  "$geoplumb" info "$input" >"$work/$name.info" 2>&1 || { cat "$work/$name.info"; echo "FAIL: geoplumb info $name"; exit 1; }
  ogrinfo -so -al -json "$input" >"$work/$name.ogrinfo" || { echo "FAIL: ogrinfo $name"; exit 1; }
done
"$geoplumb" info "$work/points.csv" --x x --y y >"$work/points.csv.info" 2>&1 \
  || { cat "$work/points.csv.info"; echo "FAIL: geoplumb info points.csv"; exit 1; }
ogrinfo -so -al -json -oo X_POSSIBLE_NAMES=x -oo Y_POSSIBLE_NAMES=y -oo KEEP_GEOM_COLUMNS=NO \
  -oo AUTODETECT_TYPE=YES "$work/points.csv" >"$work/points.csv.ogrinfo" || { echo "FAIL: ogrinfo points.csv"; exit 1; }

python3 -I - "$work" <<'EOF' || { echo "FAIL: writing the fid inputs"; exit 1; }
import json
import sys
from pathlib import Path

from osgeo import ogr, osr

ogr.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
reference = osr.SpatialReference()
reference.ImportFromEPSG(4326)
dataset = ogr.GetDriverByName("ESRI Shapefile").CreateDataSource(str(work / "deleted.shp"))
layer = dataset.CreateLayer("deleted", reference, ogr.wkbPoint, ["AUTO_REPACK=NO"])
layer.CreateField(ogr.FieldDefn("n", ogr.OFTInteger))
for index in range(8):
    feature = ogr.Feature(layer.GetLayerDefn())
    feature.SetField("n", index)
    if index != 2:
        feature.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({7 + index / 10} 46)"))
    layer.CreateFeature(feature)
for fid in (0, 1, 5):
    layer.DeleteFeature(fid)
feature = layer = dataset = None


def write_geojson(name, features):
    document = {"type": "FeatureCollection", "features": [
        {"type": "Feature", **members, "geometry": None if index == 0 else {"type": "Point", "coordinates": [7 + index / 10, 46]}}
        for index, members in enumerate(features)]}
    (work / name).write_text(json.dumps(document))


write_geojson("feature_ids.geojson", [
    {"properties": {"n": index}} if feature_id is None else {"id": feature_id, "properties": {"n": index}}
    for index, feature_id in enumerate([50, 9, None, 2, 9, 4, None, 7])])
write_geojson("id_property.geojson", [{"properties": {"id": value, "n": index}}
                                      for index, value in enumerate([30, 20, None, 10, 20])])
EOF
for input in countries.shp deleted.shp feature_ids.geojson id_property.geojson points.csv; do
  layer_name=${input%.*}
  open_options=()
  case $input in
    *.csv)
      source='kind = "csv", x = "x", y = "y", crs = "EPSG:4326"'
      open_options=(X_POSSIBLE_NAMES=x Y_POSSIBLE_NAMES=y AUTODETECT_TYPE=YES)
      ;;
    *.shp) source='kind = "shapefile"' ;;
    *) source='kind = "geojson"' ;;
  esac
  printf '[[layer]]\nname = "fids"\nsource = { %s, path = "%s" }\n' "$source" "$work/$input" >"$work/fids.toml"
  case $input in
    countries.shp) window=(--bbox=-180,-90,180,90 --resolution 0.00001) ;;
    points.csv) window=(--bbox=-180,-90,180,90 --resolution 0.1) ;;
    *) window=(--bbox=6,45,9,47 --resolution 0.0001) ;;
  esac
  "$geoplumb" run "$work/fids.toml" fids "${window[@]}" --crs EPSG:4326 \
    -o "$work/$input.fids.gpkg" >"$work/$input.log" 2>&1 || { cat "$work/$input.log"; echo "FAIL: run $input"; exit 1; }
  compare_fids "$input" "$work/$input.fids.gpkg" "$work/$input" "$layer_name" "${open_options[@]}"
done

# each case: name, ogr2ogr options, the op lines of the geoplumb layer, then --crs and --bbox of geoplumb run
cases=(
  "where_equal_ignores_case|-where|CONTINENT = 'europe'|where = \"CONTINENT = 'europe'\"|EPSG:4326|-180,-90,180,90"
  "where_number|-where|POP_EST > 1e8 OR GDP_MD < 1000|where = \"POP_EST > 1e8 OR GDP_MD < 1000\"|EPSG:4326|-180,-90,180,90"
  "where_between_in_not|-where|POP_EST BETWEEN 1e6 AND 5e6 AND NOT CONTINENT IN ('Africa', 'asia')|where = \"POP_EST BETWEEN 1e6 AND 5e6 AND NOT CONTINENT IN ('Africa', 'asia')\"|EPSG:4326|-180,-90,180,90"
  "where_like|-where|NAME LIKE 'S%' OR NAME ILIKE '%LAND' OR NAME LIKE '_ran'|where = \"NAME LIKE 'S%' OR NAME ILIKE '%LAND' OR NAME LIKE '_ran'\"|EPSG:4326|-180,-90,180,90"
  "where_null|-where|NAME_ALT IS NOT NULL OR (NOTE_BRK IS NULL AND \"LEVEL\" = 1)|where = \"NAME_ALT IS NOT NULL OR (NOTE_BRK IS NULL AND \\\"LEVEL\\\" = 1)\"|EPSG:4326|-180,-90,180,90"
  "where_keyword_field|-where|TYPE <> 'Sovereign country' AND ISO_A3 != '-99'|where = \"TYPE <> 'Sovereign country' AND ISO_A3 != '-99'\"|EPSG:4326|-180,-90,180,90"
  "select|-select|NAME,pop_est,CONTINENT|kind = \"vec_schema\"\nselect = [\"NAME\", \"pop_est\", \"CONTINENT\"]|EPSG:4326|-180,-90,180,90"
  "sql|-sql|SELECT NAME, POP_EST, ISO_A3 FROM $layer WHERE CONTINENT = 'South America' AND POP_EST > 1e7|where = \"CONTINENT = 'South America' AND POP_EST > 1e7\"\n\n[[layer.op]]\nkind = \"vec_schema\"\nselect = [\"NAME\", \"POP_EST\", \"ISO_A3\"]|EPSG:4326|-180,-90,180,90"
  "t_srs|-t_srs EPSG:32632 -where|CONTINENT = 'Africa'|where = \"CONTINENT = 'Africa'\"|EPSG:32632|-5000000,-5000000,7000000,5000000"
  "clipsrc|-clipsrc 2 42 16 56 -where|NAME <> ''|where = \"NAME <> ''\"|EPSG:4326|2,42,16,56"
  "clipsrc_t_srs|-clipsrc 2 42 16 56 -t_srs EPSG:32632 -where|NAME <> ''|kind = \"vec_clip\"\nboundary = \"$work/clip.geojson\"|EPSG:32632|-1000000,4000000,1500000,7000000"
  "clipdst|-t_srs EPSG:3035 -clipdst 3500000 2500000 5000000 3500000 -where|NAME <> ''|where = \"NAME <> ''\"|EPSG:3035|3500000,2500000,5000000,3500000"
)
cat >"$work/clip.geojson" <<'JSON'
{"type": "FeatureCollection", "features": [{"type": "Feature", "properties": {},
 "geometry": {"type": "Polygon", "coordinates": [[[2, 42], [16, 42], [16, 56], [2, 56], [2, 42]]]}}]}
JSON

for case in "${cases[@]}"; do
  IFS='|' read -r name options argument ops crs bbox <<<"$case"
  read -r -a option_words <<<"$options"
  ogr2ogr -q "${option_words[@]}" "$argument" "$work/$name.ogr.gpkg" "$countries" \
    || { echo "FAIL: ogr2ogr $name"; exit 1; }
  case $ops in
    kind*) op_lines=$ops ;;
    *) op_lines="kind = \"vec_filter\"\n$ops" ;;
  esac
  printf '[[layer]]\nname = "%s"\nsource = { kind = "geojson", path = "%s" }\n\n[[layer.op]]\n%b\n' \
    "$name" "$countries" "$op_lines" >"$work/$name.toml"
  resolution=0.00001
  [ "$crs" = EPSG:4326 ] || resolution=1000
  "$geoplumb" run "$work/$name.toml" "$name" --bbox="$bbox" --crs "$crs" --resolution "$resolution" \
    -o "$work/$name.geoplumb.gpkg" >"$work/$name.log" 2>&1 || { cat "$work/$name.log"; echo "FAIL: run $name"; exit 1; }
done

python3 -I - "$work" "$(basename "$countries")" "${cases[@]%%|*}" <<'EOF'
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work = Path(sys.argv[1])
failures = []


def geoplumb_layers(text):
    layers = []
    for block in text.strip().split("\n\n"):
        layer = {"fields": {}}
        for line in block.splitlines():
            if line.startswith("- "):
                field, kind = line[2:].rsplit(": ", 1)
                layer["fields"][field] = kind
            elif line != "fields:":
                key, value = line.split(": ", 1)
                layer[key] = value
        layers.append(layer)
    return {layer["layer"]: layer for layer in layers}


def ogr_type(field):
    subtype = field.get("subType")
    return f"{field['type']}({subtype})" if subtype else field["type"]


for name in [sys.argv[2], "countries.gpkg", "countries.shp", "points.csv"]:
    failures_before = len(failures)
    ours = geoplumb_layers((work / f"{name}.info").read_text())
    theirs = {layer["name"]: layer for layer in json.loads((work / f"{name}.ogrinfo").read_text())["layers"]}
    if sorted(ours) != sorted(theirs):
        failures.append(f"info {name}: layers {sorted(ours)}, ogrinfo {sorted(theirs)}")
    worst_extent = 0.0
    for layer_name in sorted(set(ours) & set(theirs)):
        mine, ogrs = ours[layer_name], theirs[layer_name]
        geometry_field = ogrs["geometryFields"][0]
        if int(mine["features"]) != ogrs["featureCount"]:
            failures.append(f"info {name} {layer_name}: {mine['features']} features, ogrinfo {ogrs['featureCount']}")
        # ogr calls a polygon shapefile Polygon and reads its multi-part records as multipolygons
        shapefile_polygons = name.endswith(".shp") and (mine["geometry"], geometry_field["type"]) == ("Geometry", "Polygon")
        if mine["geometry"] != geometry_field["type"] and not shapefile_polygons:
            failures.append(f"info {name} {layer_name}: geometry {mine['geometry']}, ogrinfo {geometry_field['type']}")
        projjson = (geometry_field.get("coordinateSystem") or {}).get("projjson", {})
        code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else "none"
        if mine["crs"] != code:
            failures.append(f"info {name} {layer_name}: crs {mine['crs']}, ogrinfo {code}")
        extent = [float(value) for value in mine["extent"].split(", ")]
        worst_extent = max(abs(a - b) for a, b in zip(extent, geometry_field["extent"]))
        if worst_extent > 1e-9:
            failures.append(f"info {name} {layer_name}: extent {extent}, ogrinfo {geometry_field['extent']}")
        ogr_fields = {field["name"]: ogr_type(field) for field in ogrs["fields"]}
        if sorted(mine["fields"]) != sorted(ogr_fields):
            failures.append(f"info {name} {layer_name}: fields {sorted(mine['fields'])}, ogrinfo {sorted(ogr_fields)}")
        for field in sorted(set(mine["fields"]) & set(ogr_fields)):
            pair = (mine["fields"][field], ogr_fields[field])
            if pair[0] != pair[1] and pair != ("Integer", "Integer64"):
                failures.append(f"info {name} {layer_name} {field}: {pair[0]}, ogrinfo {pair[1]}")
    print(f"RESULT info {name}: {len(ours)} layers against ogrinfo's {len(theirs)}, largest extent difference "
          f"{worst_extent:.3g} {'PASS' if len(failures) == failures_before else 'FAIL'}")


def epsg(layer):
    reference = layer.GetSpatialRef()
    return reference.GetAuthorityCode(None) if reference else None


def json_vertices(coordinates):
    if isinstance(coordinates[0], (int, float)):
        yield coordinates
        return
    for part in coordinates:
        yield from json_vertices(part)


def by_name(layer):
    features = {}
    for feature in layer:
        features[feature.GetField("NAME")] = feature
    return features


for name in sys.argv[3:]:
    failures_before = len(failures)
    ours_dataset = ogr.Open(str(work / f"{name}.geoplumb.gpkg"))
    theirs_dataset = ogr.Open(str(work / f"{name}.ogr.gpkg"))
    ours, theirs = ours_dataset.GetLayer(0), theirs_dataset.GetLayer(0)
    if epsg(ours) != epsg(theirs):
        failures.append(f"{name}: epsg {epsg(ours)}, ogr2ogr {epsg(theirs)}")
    our_fields = sorted(field.GetName() for field in ours.schema)
    their_fields = sorted(field.GetName() for field in theirs.schema)
    if our_fields != their_fields:
        failures.append(f"{name}: fields {our_fields}, ogr2ogr {their_fields}")
    ours_by_name, theirs_by_name = by_name(ours), by_name(theirs)
    missing = sorted(set(theirs_by_name) - set(ours_by_name))
    extra = sorted(set(ours_by_name) - set(theirs_by_name))
    if missing or extra:
        failures.append(f"{name}: missing {missing[:5]}, extra {extra[:5]}")
    projected = epsg(theirs) != "4326"
    area_threshold = 1e-2 if projected else 1e-9
    worst = worst_vertex = 0.0
    for feature_name in sorted(set(ours_by_name) & set(theirs_by_name)):
        ours_feature, theirs_feature = ours_by_name[feature_name], theirs_by_name[feature_name]
        for field in set(our_fields) & set(their_fields):
            if ours_feature.GetField(field) != theirs_feature.GetField(field):
                failures.append(f"{name} {feature_name} {field}: geoplumb {ours_feature.GetField(field)!r}, "
                                f"ogr2ogr {theirs_feature.GetField(field)!r}")
        a, b = ours_feature.GetGeometryRef(), theirs_feature.GetGeometryRef()
        if not a.IsValid() and b.IsValid():
            failures.append(f"{name} {feature_name}: geoplumb's geometry is invalid and ogr2ogr's valid")
        # natural earth's sudan and united states rings touch themselves, which geos refuses to overlay
        a, b = [geometry if geometry.IsValid() else geometry.MakeValid() for geometry in (a, b)]
        area = b.GetArea()
        ratio = a.SymDifference(b).GetArea() / area if area else a.SymDifference(b).GetArea()
        worst = max(worst, ratio)
        if ratio >= area_threshold:
            failures.append(f"{name} {feature_name}: symmetric difference {ratio:.3g} of the area")
        if projected:
            outline = a.Boundary()
            for vertex in json_vertices(json.loads(b.ExportToJson())["coordinates"]):
                point = ogr.CreateGeometryFromWkt(f"POINT ({vertex[0]!r} {vertex[1]!r})")
                worst_vertex = max(worst_vertex, outline.Distance(point))
            if worst_vertex >= 1e-3:
                failures.append(f"{name} {feature_name}: an ogr2ogr vertex {worst_vertex:.3g} m off geoplumb's outline")
    vertex_note = f", farthest ogr2ogr vertex {worst_vertex:.3g} m off geoplumb's outline" if projected else ""
    print(f"RESULT {name}: geoplumb {len(ours_by_name)} features against ogr2ogr {len(theirs_by_name)}, "
          f"{len(our_fields)} fields, largest symmetric difference {worst:.3g} of a feature's area{vertex_note} "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

for failure in failures[:40]:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
status=$?
[ "$status" -eq 0 ] && status=$fid_status

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
