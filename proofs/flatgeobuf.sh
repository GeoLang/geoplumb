#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/flatgeobuf.sh
# reads natural earth 1:110m countries as geojson and the 50 m contours gdal_contour draws on copernicus glo-30
# n46 e007, has ogr2ogr and gdal_contour write them as .fgb, with countries also clipped to central europe in utm 32n,
# and compares geoplumb's flatgeobuf source, `geoplumb run -o .fgb` and `geoplumb info` with OGR.
# thresholds, fixed before the first run:
# read: geoplumb run from each ogr .fgb to a .gpkg holds every feature OGR reads from the .fgb, matched by NAME for
# countries and by ID for contours, every field equal, polygons with a symmetric difference under 1e-9 of their area,
# lines with a length within 1e-9 of OGR's and every OGR vertex within 1e-9 of geoplumb's line;
# write: OGR's read of geoplumb's .fgb, from the geojson and from each ogr .fgb, holds every source feature with the
# same field names, OGR field types and values, the source's epsg code, the same geometry within the read
# thresholds, and a spatial index OGR uses (OLCFastSpatialFilter);
# window: geoplumb run --bbox over countries.fgb holds exactly the features OGR's SetSpatialFilterRect finds on it,
# for four windows, each clipped geometry within 1e-9 of the window's area of OGR's geometry intersected with it;
# info: geoplumb info on every .fgb names the layer ogrinfo -so -al -json does, with the same feature count,
# geometry type, epsg code, field names and field types, and an extent within 1e-9 of ogrinfo's
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$dem"

ogr2ogr -q -f FlatGeobuf "$work/countries.fgb" "$countries" || { echo "FAIL: ogr2ogr countries.fgb"; exit 1; }
ogr2ogr -q -f FlatGeobuf -clipsrc 2 42 16 56 -t_srs EPSG:32632 "$work/europe_utm.fgb" "$countries" \
  || { echo "FAIL: ogr2ogr europe_utm.fgb"; exit 1; }
gdal_contour -q -f FlatGeobuf -a elev -i 50 "$dem" "$work/contours.fgb" || { echo "FAIL: gdal_contour"; exit 1; }

cat >"$work/layers.toml" <<TOML
[[layer]]
name = "countries_geojson"
source = { kind = "geojson", path = "$countries" }

[[layer]]
name = "countries"
source = { kind = "flatgeobuf", path = "$work/countries.fgb" }

[[layer]]
name = "europe_utm"
source = { kind = "flatgeobuf", path = "$work/europe_utm.fgb" }

[[layer]]
name = "contours"
source = { kind = "flatgeobuf", path = "$work/contours.fgb" }
TOML

world=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001)
read -r utm_bbox < <(python3 -I -c '
import sys
from osgeo import ogr
ogr.UseExceptions()
dataset = ogr.Open(sys.argv[1])
west, east, south, north = dataset.GetLayer().GetExtent()
print(f"{west - 1000!r},{south - 1000!r},{east + 1000!r},{north + 1000!r}")
' "$work/europe_utm.fgb")
utm=("--bbox=$utm_bbox" --crs EPSG:32632 --resolution 1)
contour_area=(--bbox=6.9,45.9,8.1,47.1 --crs EPSG:4326 --resolution 0.00001)

run() {
  local layer=$1 output=$2
  shift 2
  "$geoplumb" run "$work/layers.toml" "$layer" "$@" -o "$work/$output" >"$work/$output.log" 2>&1 \
    || { cat "$work/$output.log"; echo "FAIL: run $layer -o $output"; exit 1; }
}
run countries countries.read.gpkg "${world[@]}"
run europe_utm europe_utm.read.gpkg "${utm[@]}"
run contours contours.read.gpkg "${contour_area[@]}"
run countries_geojson countries_geojson.written.fgb "${world[@]}"
run countries countries.written.fgb "${world[@]}"
run europe_utm europe_utm.written.fgb "${utm[@]}"
run contours contours.written.fgb "${contour_area[@]}"
windows=("-20,30,45,75" "100,-50,180,10" "-75,-60,-30,15" "0.5,0.5,1.5,1.5")
for index in "${!windows[@]}"; do
  run countries "window$index.gpkg" "--bbox=${windows[$index]}" --crs EPSG:4326 --resolution 0.00001
done

for input in countries europe_utm contours countries_geojson.written countries.written; do
  "$geoplumb" info "$work/$input.fgb" >"$work/$input.info" 2>&1 \
    || { cat "$work/$input.info"; echo "FAIL: geoplumb info $input.fgb"; exit 1; }
  ogrinfo -so -al -json "$work/$input.fgb" >"$work/$input.ogrinfo" || { echo "FAIL: ogrinfo $input.fgb"; exit 1; }
done

python3 -I - "$work" "$countries" "${windows[@]}" <<'EOF'
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work = Path(sys.argv[1])
countries = sys.argv[2]
windows = sys.argv[3:]
failures = []


def epsg(layer):
    reference = layer.GetSpatialRef()
    return reference.GetAuthorityCode(None) if reference else None


def field_types(layer):
    definition = layer.GetLayerDefn()
    types = {}
    for index in range(definition.GetFieldCount()):
        field = definition.GetFieldDefn(index)
        subtype = field.GetSubType()
        name = ogr.GetFieldTypeName(field.GetType())
        types[field.GetName()] = f"{name}({ogr.GetFieldSubTypeName(subtype)})" if subtype else name
    return types


def keyed(layer, key):
    return {feature.GetField(key): feature.Clone() for feature in layer}


def vertices(geometry):
    if geometry.GetGeometryCount():
        for index in range(geometry.GetGeometryCount()):
            yield from vertices(geometry.GetGeometryRef(index))
    else:
        yield from geometry.GetPoints() or []


def geometry_difference(ours, theirs):
    # natural earth's sudan and united states rings touch themselves, which geos refuses to overlay
    ours, theirs = [g if g.IsValid() else g.MakeValid() for g in (ours, theirs)]
    if theirs.GetDimension() == 2:
        area = theirs.GetArea()
        return ours.SymDifference(theirs).GetArea() / area if area else ours.SymDifference(theirs).GetArea()
    length = theirs.Length()
    worst = abs(ours.Length() - length) / length
    # geoplumb's line keeps every source vertex and adds the points where tile edges cut it
    our_vertices = {(x, y) for x, y, *_ in vertices(ours)}
    for x, y, *_ in vertices(theirs):
        if (x, y) not in our_vertices:
            worst = max(worst, ours.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
    return worst


def compare(name, ours_path, theirs_path, key, types_must_match):
    failures_before = len(failures)
    ours_dataset, theirs_dataset = ogr.Open(str(ours_path)), ogr.Open(str(theirs_path))
    ours, theirs = ours_dataset.GetLayer(0), theirs_dataset.GetLayer(0)
    if epsg(ours) != epsg(theirs):
        failures.append(f"{name}: epsg {epsg(ours)}, ogr {epsg(theirs)}")
    our_types, their_types = field_types(ours), field_types(theirs)
    if sorted(our_types) != sorted(their_types):
        failures.append(f"{name}: fields {sorted(our_types)}, ogr {sorted(their_types)}")
    elif types_must_match and our_types != their_types:
        failures.append(f"{name}: field types {our_types}, ogr {their_types}")
    ours_by_key, theirs_by_key = keyed(ours, key), keyed(theirs, key)
    missing = sorted(set(theirs_by_key) - set(ours_by_key))
    extra = sorted(set(ours_by_key) - set(theirs_by_key))
    if missing or extra:
        failures.append(f"{name}: missing {missing[:5]}, extra {extra[:5]}")
    worst = 0.0
    for value in sorted(set(ours_by_key) & set(theirs_by_key)):
        ours_feature, theirs_feature = ours_by_key[value], theirs_by_key[value]
        for field in set(our_types) & set(their_types):
            if ours_feature.GetField(field) != theirs_feature.GetField(field):
                failures.append(f"{name} {value} {field}: geoplumb {ours_feature.GetField(field)!r}, "
                                f"ogr {theirs_feature.GetField(field)!r}")
        difference = geometry_difference(ours_feature.GetGeometryRef(), theirs_feature.GetGeometryRef())
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"{name} {value}: geometry differs by {difference:.3g}")
    return ours, failures_before, worst, len(ours_by_key), len(theirs_by_key), len(our_types)


for name, key in [("countries", "NAME"), ("europe_utm", "NAME"), ("contours", "ID")]:
    _, before, worst, ours, theirs, fields = compare(
        f"read {name}", work / f"{name}.read.gpkg", work / f"{name}.fgb", key, types_must_match=False)
    print(f"RESULT read {name}.fgb: geoplumb {ours} features against ogr {theirs}, {fields} fields, largest geometry "
          f"difference {worst:.3g} {'PASS' if len(failures) == before else 'FAIL'}")

for name, source, key in [("countries_geojson", countries, "NAME"), ("countries", work / "countries.fgb", "NAME"),
                          ("europe_utm", work / "europe_utm.fgb", "NAME"), ("contours", work / "contours.fgb", "ID")]:
    _, before, worst, ours, theirs, fields = compare(
        f"write {name}", work / f"{name}.written.fgb", source, key, types_must_match=True)
    written_dataset = ogr.Open(str(work / f"{name}.written.fgb"))
    indexed = written_dataset.GetLayer(0).TestCapability(ogr.OLCFastSpatialFilter)
    if not indexed:
        failures.append(f"write {name}: ogr finds no spatial index")
    print(f"RESULT write {name}.written.fgb: ogr reads {ours} features against {theirs} in the source, {fields} fields "
          f"of equal type, largest geometry difference {worst:.3g}, spatial index {'used' if indexed else 'missing'} "
          f"{'PASS' if len(failures) == before else 'FAIL'}")

for index, window in enumerate(windows):
    before = len(failures)
    west, south, east, north = map(float, window.split(","))
    rectangle = ogr.CreateGeometryFromWkt(
        f"POLYGON (({west} {south}, {east} {south}, {east} {north}, {west} {north}, {west} {south}))")
    theirs_dataset = ogr.Open(str(work / "countries.fgb"))
    theirs = theirs_dataset.GetLayer(0)
    theirs.SetSpatialFilterRect(west, south, east, north)
    theirs_by_name = keyed(theirs, "NAME")
    ours_dataset = ogr.Open(str(work / f"window{index}.gpkg"))
    ours_by_name = keyed(ours_dataset.GetLayer(0), "NAME")
    if sorted(ours_by_name) != sorted(theirs_by_name):
        failures.append(f"window {window}: geoplumb {sorted(ours_by_name)}, ogr {sorted(theirs_by_name)}")
    worst = 0.0
    for name in set(ours_by_name) & set(theirs_by_name):
        geometry = theirs_by_name[name].GetGeometryRef()
        clipped = (geometry if geometry.IsValid() else geometry.MakeValid()).Intersection(rectangle)
        ours = ours_by_name[name].GetGeometryRef()
        ours = ours if ours.IsValid() else ours.MakeValid()
        difference = ours.SymDifference(clipped).GetArea() / rectangle.GetArea()
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"window {window} {name}: clipped geometry differs by {difference:.3g} of the window")
    print(f"RESULT window {window}: geoplumb {len(ours_by_name)} features against ogr's spatial filter "
          f"{len(theirs_by_name)}, largest difference {worst:.3g} of the window's area "
          f"{'PASS' if len(failures) == before else 'FAIL'}")


def geoplumb_layer(text):
    layer = {"fields": {}}
    for line in text.strip().splitlines():
        if line.startswith("- "):
            field, kind = line[2:].rsplit(": ", 1)
            layer["fields"][field] = kind
        elif line != "fields:":
            key, value = line.split(": ", 1)
            layer[key] = value
    return layer


for name in ["countries", "europe_utm", "contours", "countries_geojson.written", "countries.written"]:
    before = len(failures)
    mine = geoplumb_layer((work / f"{name}.info").read_text())
    [ogrs] = json.loads((work / f"{name}.ogrinfo").read_text())["layers"]
    geometry_field = ogrs["geometryFields"][0]
    if mine["layer"] != ogrs["name"]:
        failures.append(f"info {name}: layer {mine['layer']}, ogrinfo {ogrs['name']}")
    if int(mine["features"]) != ogrs["featureCount"]:
        failures.append(f"info {name}: {mine['features']} features, ogrinfo {ogrs['featureCount']}")
    if mine["geometry"] != geometry_field["type"]:
        failures.append(f"info {name}: geometry {mine['geometry']}, ogrinfo {geometry_field['type']}")
    projjson = geometry_field["coordinateSystem"]["projjson"]
    code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else "none"
    if mine["crs"] != code:
        failures.append(f"info {name}: crs {mine['crs']}, ogrinfo {code}")
    extent = [float(value) for value in mine["extent"].split(", ")]
    worst_extent = max(abs(a - b) for a, b in zip(extent, geometry_field["extent"]))
    if worst_extent > 1e-9:
        failures.append(f"info {name}: extent {extent}, ogrinfo {geometry_field['extent']}")
    ogr_fields = {f["name"]: f"{f['type']}({f['subType']})" if f.get("subType") else f["type"] for f in ogrs["fields"]}
    if mine["fields"] != ogr_fields:
        failures.append(f"info {name}: fields {mine['fields']}, ogrinfo {ogr_fields}")
    print(f"RESULT info {name}.fgb: layer {mine['layer']}, {mine['features']} features, {mine['geometry']}, "
          f"{mine['crs']}, {len(mine['fields'])} fields, largest extent difference {worst_extent:.3g} "
          f"{'PASS' if len(failures) == before else 'FAIL'}")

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
