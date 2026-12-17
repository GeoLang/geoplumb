#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/osm.sh
# reads geofabrik's liechtenstein extract with geoplumb's osm source, one layer file entry per layer gdal's OSM
# driver gives, and with ogr2ogr into a geopackage, both with gdal's default osmconf.ini, and compares them.
# thresholds:
# read: geoplumb run from each of the points, lines, multilinestrings, multipolygons and other_relations layers to a
# .gpkg holds every feature ogr2ogr reads, matched by osm_id, or osm_way_id for a multipolygon built from a closed
# way, with the same field names and every field equal, multipolygons with a symmetric difference under 1e-9 of their
# area, as filegdb.sh measures polygons, and other geometries with every vertex of either within 1e-9 of the other,
# polygon areas and line lengths within 1e-9 of ogr's relative to them and points equal;
# fids: compare_fids.py passes on every read, whose fids are osm ids;
# info: geoplumb info on the .osm.pbf names the layers ogrinfo -so -al -json does, in its order, with the same
# geometry type, epsg code, field names and field types and an extent within 1e-9 of ogrinfo's, and a feature count
# equal to the count ogr2ogr reads, since ogrinfo prints -1 for every OSM layer
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$liechtenstein"
ogrinfo --formats | grep '^ *OSM ' >/dev/null || { echo "INCONCLUSIVE: this GDAL has no OSM driver"; exit 1; }

layers=(points lines multilinestrings multipolygons other_relations)
ogr2ogr -q -f GPKG "$work/ogr.gpkg" "$liechtenstein" "${layers[@]}" || { echo "FAIL: ogr2ogr"; exit 1; }
ogrinfo -so -al -json "$liechtenstein" >"$work/ogrinfo.json" || { echo "FAIL: ogrinfo"; exit 1; }

# ogr's features reach past the header's bounding box, members of relations geofabrik keeps whole
read -r bbox < <(python3 -I -c '
import sys
from osgeo import ogr
ogr.UseExceptions()
dataset = ogr.Open(sys.argv[1])
extents = [dataset.GetLayer(index).GetExtent() for index in range(dataset.GetLayerCount())]
west, east = min(e[0] for e in extents), max(e[1] for e in extents)
south, north = min(e[2] for e in extents), max(e[3] for e in extents)
print(f"{west - 0.01!r},{south - 0.01!r},{east + 0.01!r},{north + 0.01!r}")
' "$work/ogr.gpkg")

: >"$work/layers.toml"
for layer in "${layers[@]}"; do
  printf '[[layer]]\nname = "%s"\nsource = { kind = "osm", path = "%s", layer = "%s" }\n\n' "$layer" "$liechtenstein" "$layer" \
    >>"$work/layers.toml"
done
for layer in "${layers[@]}"; do
  "$geoplumb" run "$work/layers.toml" "$layer" "--bbox=$bbox" --crs EPSG:4326 --resolution 0.00001 \
    -o "$work/$layer.read.gpkg" >"$work/$layer.log" 2>&1 || { cat "$work/$layer.log"; echo "FAIL: run $layer"; exit 1; }
done
for layer in "${layers[@]}"; do
  compare_fids "$layer" "$work/$layer.read.gpkg" "$liechtenstein" "$layer"
done
"$geoplumb" info "$liechtenstein" >"$work/geoplumb.info" 2>&1 || { cat "$work/geoplumb.info"; echo "FAIL: geoplumb info"; exit 1; }

python3 -I - "$work" "${layers[@]}" <<'EOF'
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work = Path(sys.argv[1])
layers = sys.argv[2:]
failures = []


def key(feature):
    if feature.IsFieldSetAndNotNull("osm_id"):
        return feature.GetField("osm_id")
    return "way " + feature.GetField("osm_way_id")


def vertices(geometry):
    if geometry.GetGeometryCount():
        for index in range(geometry.GetGeometryCount()):
            yield from vertices(geometry.GetGeometryRef(index))
    else:
        yield from geometry.GetPoints() or []


def relative(ours, theirs):
    return abs(ours - theirs) / theirs if theirs else abs(ours)


def geometry_difference(ours, theirs):
    flat = ogr.GT_Flatten(theirs.GetGeometryType())
    if flat == ogr.wkbMultiPolygon:
        # osm multipolygons with holes sharing an edge are invalid, and geoplumb dissolves them where chunk seams cut
        area = theirs.GetArea()
        ours, theirs = [g if g.IsValid() else g.MakeValid() for g in (ours, theirs)]
        return ours.SymDifference(theirs).GetArea() / area
    worst = 0.0
    if theirs.GetDimension() == 2:
        worst = relative(ours.GetArea(), theirs.GetArea())
    if flat in (ogr.wkbLineString, ogr.wkbMultiLineString):
        worst = max(worst, relative(ours.Length(), theirs.Length()))
    # geoplumb's geometry keeps every source vertex and adds the points where chunk edges cut it
    for a, b in ((ours, theirs), (theirs, ours)):
        b_vertices = {(x, y) for x, y, *_ in vertices(b)}
        for x, y, *_ in vertices(a):
            if (x, y) not in b_vertices:
                worst = max(worst, b.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
    return worst


theirs_dataset = ogr.Open(str(work / "ogr.gpkg"))
counts = {}
for layer_name in layers:
    before = len(failures)
    theirs = theirs_dataset.GetLayerByName(layer_name)
    ours_dataset = ogr.Open(str(work / f"{layer_name}.read.gpkg"))
    ours = ours_dataset.GetLayer(0)
    definition = theirs.GetLayerDefn()
    their_fields = [definition.GetFieldDefn(i).GetName() for i in range(definition.GetFieldCount())]
    our_definition = ours.GetLayerDefn()
    our_fields = {our_definition.GetFieldDefn(i).GetName() for i in range(our_definition.GetFieldCount())}
    if our_fields != set(their_fields):
        failures.append(f"{layer_name}: fields {sorted(our_fields)}, ogr {sorted(their_fields)}")
    theirs_by_key = {key(feature): feature.Clone() for feature in theirs}
    ours_by_key = {key(feature): feature.Clone() for feature in ours}
    counts[layer_name] = len(theirs_by_key)
    if len(theirs_by_key) != theirs.GetFeatureCount():
        failures.append(f"{layer_name}: osm ids are not unique in ogr's read")
    missing = sorted(set(theirs_by_key) - set(ours_by_key))
    extra = sorted(set(ours_by_key) - set(theirs_by_key))
    if missing or extra:
        failures.append(f"{layer_name}: missing {len(missing)} {missing[:5]}, extra {len(extra)} {extra[:5]}")
    worst = 0.0
    values = 0
    for value in sorted(set(ours_by_key) & set(theirs_by_key)):
        ours_feature, theirs_feature = ours_by_key[value], theirs_by_key[value]
        for field in their_fields:
            if field not in our_fields:
                continue
            expected = theirs_feature.GetField(field) if theirs_feature.IsFieldSetAndNotNull(field) else None
            got = ours_feature.GetField(field) if ours_feature.IsFieldSetAndNotNull(field) else None
            values += expected is not None
            if got != expected:
                failures.append(f"{layer_name} {value} {field}: geoplumb {got!r}, ogr {expected!r}")
        difference = geometry_difference(ours_feature.GetGeometryRef(), theirs_feature.GetGeometryRef())
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"{layer_name} {value}: geometry differs by {difference:.3g}")
    print(f"RESULT read {layer_name}: geoplumb {len(ours_by_key)} features against ogr {len(theirs_by_key)}, "
          f"{len(their_fields)} fields with {values} values, largest geometry difference {worst:.3g} "
          f"{'PASS' if len(failures) == before else 'FAIL'}")


def geoplumb_layers(text):
    parsed = []
    for block in text.strip().split("\n\n"):
        layer = {"fields": {}}
        for line in block.strip().splitlines():
            if line.startswith("- "):
                field, kind = line[2:].rsplit(": ", 1)
                layer["fields"][field] = kind
            elif line != "fields:":
                name, value = line.split(": ", 1)
                layer[name] = value
        parsed.append(layer)
    return parsed


mine = geoplumb_layers((work / "geoplumb.info").read_text())
ogrs = json.loads((work / "ogrinfo.json").read_text())["layers"]
if [layer["layer"] for layer in mine] != [layer["name"] for layer in ogrs]:
    failures.append(f"info: layers {[layer['layer'] for layer in mine]}, ogrinfo {[layer['name'] for layer in ogrs]}")
for layer, theirs in zip(mine, ogrs):
    before = len(failures)
    name = theirs["name"]
    geometry_field = theirs["geometryFields"][0]
    if int(layer["features"]) != counts.get(name):
        failures.append(f"info {name}: {layer['features']} features, ogr2ogr reads {counts.get(name)}")
    if layer["geometry"] != geometry_field["type"]:
        failures.append(f"info {name}: geometry {layer['geometry']}, ogrinfo {geometry_field['type']}")
    projjson = geometry_field["coordinateSystem"]["projjson"]
    code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else "none"
    if layer["crs"] != code:
        failures.append(f"info {name}: crs {layer['crs']}, ogrinfo {code}")
    extent = [float(value) for value in layer["extent"].split(", ")]
    worst_extent = max(abs(a - b) for a, b in zip(extent, geometry_field["extent"]))
    if worst_extent > 1e-9:
        failures.append(f"info {name}: extent {extent}, ogrinfo {geometry_field['extent']}")
    ogr_fields = {f["name"]: f"{f['type']}({f['subType']})" if f.get("subType") else f["type"]
                  for f in theirs["fields"]}
    if layer["fields"] != ogr_fields or list(layer["fields"]) != list(ogr_fields):
        failures.append(f"info {name}: fields {layer['fields']}, ogrinfo {ogr_fields}")
    print(f"RESULT info {name}: {layer['features']} features, {layer['geometry']}, {layer['crs']}, "
          f"{len(layer['fields'])} fields, largest extent difference {worst_extent:.3g} "
          f"{'PASS' if len(failures) == before else 'FAIL'}")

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
