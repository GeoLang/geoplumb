#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/kml.sh
# has ogr2ogr -f KML write natural earth 1:110m countries, zips that file as a .kmz, writes a kml of nested folders
# with a schema, untyped data, every geometry kind and a placemark without geometry, and compares geoplumb's read and
# write of kml with OGR's LIBKML driver, the one ogrinfo opens a .kml with.
# thresholds, fixed before the first run:
# read: geoplumb run from each kml layer to a .gpkg holds every placemark with geometry OGR reads from that layer, or
# for the .kmz from the .kml it zips, matched by Name, every field geoplumb reads named and valued as OGR's, every OGR
# field geoplumb does not read one of the per-placemark fields LIBKML adds (id, timestamp, begin, end, altitudeMode,
# tessellate, extrude, visibility, drawOrder, icon), every vertex of either geometry within 1e-9 of the other in 2d
# and polygon areas within 1e-9.
# fids: compare_fids.py passes on every read and on a layer whose placemarks follow a ground overlay, a placemark without
# geometry, a placemark whose id ends in a fid and a folder with such an id, inputs added after the first run;
# write: OGR's read of `geoplumb run -o .kml` from the countries geojson, and from geoplumb's read of ogr2ogr's .kml,
# holds every feature OGR reads from ogr2ogr's .kml with the same field names, field types and values, reals within
# 1e-12, and geometry within the read thresholds, the folder of the geojson write is named as ogr2ogr names it, and
# GDAL's KML driver reads the same placemark names from geoplumb's .kml as from ogr2ogr's.
# info: geoplumb info on every .kml lists the layers ogrinfo -so -al -json does, in its order, with the same feature
# count, geometry type, epsg code, fields as in read, and an extent within 1e-9 of the envelope of OGR's features.
# geoplumb info on the .kmz prints what it prints on the .kml inside it
# network links: geoplumb info on the .kmz ogr2ogr -f LIBKML writes from the nested kml fails, naming every
# layers/<name>.kml its doc.kml links to
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries"
ogrinfo --formats | grep '^ *LIBKML ' >/dev/null || { echo "INCONCLUSIVE: this GDAL has no LIBKML driver"; exit 1; }

ogr2ogr -q -f KML "$work/countries.kml" "$countries" || { echo "FAIL: ogr2ogr countries.kml"; exit 1; }
python3 -I -c '
import sys, zipfile
with zipfile.ZipFile(sys.argv[2], "w", zipfile.ZIP_DEFLATED) as archive:
    archive.write(sys.argv[1], "doc.kml")
' "$work/countries.kml" "$work/countries.kmz" || { echo "FAIL: zip countries.kmz"; exit 1; }

cat >"$work/sites.kml" <<'KML'
<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2">
<Document><name>sites</name>
<Schema name="site" id="site">
  <SimpleField name="visits" type="int"/>
  <SimpleField name="serial" type="uint"/>
  <SimpleField name="depth" type="double"/>
  <SimpleField name="open" type="bool"/>
  <SimpleField name="kind" type="string"/>
  <SimpleField name="id" type="string"/>
</Schema>
<Placemark><name>beacon</name><description>on the pier &amp; lit</description>
  <ExtendedData><SchemaData schemaUrl="#site"><SimpleData name="visits">3</SimpleData>
  <SimpleData name="open">true</SimpleData></SchemaData></ExtendedData>
  <Point><coordinates>7.25,46.5,1200</coordinates></Point></Placemark>
<Folder><name>harbour</name>
  <Placemark><name>quay</name>
    <ExtendedData><SchemaData schemaUrl="#site"><SimpleData name="visits">12</SimpleData>
    <SimpleData name="serial">4000000000</SimpleData><SimpleData name="depth">4.75</SimpleData>
    <SimpleData name="open">0</SimpleData><SimpleData name="kind"><![CDATA[stone <old>]]></SimpleData>
    <SimpleData name="id">Q-1</SimpleData></SchemaData></ExtendedData>
    <LineString><coordinates>7.0,46.0 7.1,46.05 7.2,46.0</coordinates></LineString></Placemark>
  <Placemark><name>basin</name><Polygon>
    <outerBoundaryIs><LinearRing><coordinates>7.0,46.1 7.4,46.1 7.4,46.4 7.0,46.4 7.0,46.1</coordinates></LinearRing></outerBoundaryIs>
    <innerBoundaryIs><LinearRing><coordinates>7.1,46.2 7.2,46.2 7.2,46.3 7.1,46.2</coordinates></LinearRing></innerBoundaryIs>
  </Polygon></Placemark>
  <Folder><name>moorings</name>
    <Placemark><name>buoys</name>
      <ExtendedData><Data name="colour code"><value>red</value></Data><Data name="chain"><value>long</value></Data></ExtendedData>
      <MultiGeometry><Point><coordinates>7.3,46.2</coordinates></Point><Point><coordinates>7.31,46.21</coordinates></Point></MultiGeometry></Placemark>
    <Placemark><name>log</name></Placemark>
    <Folder>
      <Placemark><name>wreck</name><MultiGeometry>
        <Point><coordinates>7.05,46.35</coordinates></Point>
        <LineString><coordinates>7.05,46.35 7.06,46.36</coordinates></LineString>
      </MultiGeometry></Placemark>
    </Folder>
  </Folder>
</Folder>
<Folder><name>Harbour</name>
  <Placemark><name>islands</name><MultiGeometry>
    <Polygon><outerBoundaryIs><LinearRing><coordinates>8.0,47.0 8.1,47.0 8.1,47.1 8.0,47.0</coordinates></LinearRing></outerBoundaryIs></Polygon>
    <Polygon><outerBoundaryIs><LinearRing><coordinates>8.2,47.2 8.3,47.2 8.3,47.3 8.2,47.2</coordinates></LinearRing></outerBoundaryIs></Polygon>
  </MultiGeometry></Placemark>
  <Placemark><name>fence</name><LinearRing><coordinates>8.5,47.5 8.6,47.5 8.6,47.6 8.5,47.5</coordinates></LinearRing></Placemark>
</Folder>
<Folder><name>empty</name></Folder>
</Document></kml>
KML

cat >"$work/fids.kml" <<'KML'
<?xml version="1.0" encoding="UTF-8"?>
<kml xmlns="http://www.opengis.net/kml/2.2">
<Document><name>1st pier.v2</name>
<GroundOverlay><name>chart</name></GroundOverlay>
<Placemark><name>log</name></Placemark>
<Placemark><name>first</name><Point><coordinates>7,46</coordinates></Point></Placemark>
<Placemark id="_1st_pier.v2.40"><name>numbered</name><Point><coordinates>7.1,46</coordinates></Point></Placemark>
<Placemark id="pier.60"><name>other id</name><Point><coordinates>7.2,46</coordinates></Point></Placemark>
<Placemark id="_1st_pier.v2.12"><name>lower</name><Point><coordinates>7.3,46</coordinates></Point></Placemark>
<Folder id="_1st_pier.v2.77"><name>shed</name></Folder>
<Placemark><name>after the folder</name><Point><coordinates>7.4,46</coordinates></Point></Placemark>
<Placemark><name>last</name><Point><coordinates>7.5,46</coordinates></Point></Placemark>
</Document></kml>
KML

# geoplumb layer, kml file, kml layer
reads=(
  "countries countries.kml ne_110m_admin_0_countries"
  "countries_kmz countries.kmz ne_110m_admin_0_countries"
  "sites sites.kml sites"
  "harbour sites.kml harbour"
  "moorings sites.kml moorings"
  "unnamed sites.kml Layer2"
  "harbour_two sites.kml Harbour (#2)"
)
{
  echo '[[layer]]'
  echo 'name = "ne_110m_admin_0_countries"'
  echo "source = { kind = \"geojson\", path = \"$countries\" }"
  for read in "${reads[@]}"; do
    read -r layer file kml_layer <<<"$read"
    echo '[[layer]]'
    echo "name = \"$layer\""
    echo "source = { kind = \"kml\", path = \"$work/$file\", layer = \"$kml_layer\" }"
  done
} >"$work/layers.toml"

world=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001)
# geoplumb gives a layer of only points a base resolution of its extent over 1024, about 1e-5 degrees for moorings,
# and a world pull at that resolution exceeds geoplumb's tile cap
moorings_window=(--bbox=7.2,46.1,7.4,46.3 --crs EPSG:4326 --resolution 0.00001)
run() {
  local layer=$1 output=$2
  shift 2
  "$geoplumb" run "$work/layers.toml" "$layer" "$@" -o "$work/$output" >"$work/$output.log" 2>&1 \
    || { cat "$work/$output.log"; echo "FAIL: run $layer -o $output"; exit 1; }
}
for read in "${reads[@]}"; do
  read -r layer _ <<<"$read"
  window=("${world[@]}")
  [[ $layer == moorings ]] && window=("${moorings_window[@]}")
  run "$layer" "$layer.read.gpkg" "${window[@]}"
done
printf '[[layer]]\nname = "fids"\nsource = { kind = "kml", path = "%s", layer = "1st pier.v2" }\n' "$work/fids.kml" >"$work/fids.toml"
"$geoplumb" run "$work/fids.toml" fids --bbox=6,45,8,47 --crs EPSG:4326 --resolution 0.0001 -o "$work/fids.read.gpkg" \
  >"$work/fids.log" 2>&1 || { cat "$work/fids.log"; echo "FAIL: run fids"; exit 1; }
for read in "${reads[@]}" "fids fids.kml 1st pier.v2"; do
  read -r layer file kml_layer <<<"$read"
  compare_fids "$file $kml_layer" "$work/$layer.read.gpkg" "$work/${file/.kmz/.kml}" "$kml_layer"
done
run ne_110m_admin_0_countries countries.written.kml "${world[@]}"
run countries countries.roundtrip.kml "${world[@]}"

for input in countries.kml sites.kml countries.written.kml countries.kmz; do
  "$geoplumb" info "$work/$input" >"$work/$input.info" 2>&1 \
    || { cat "$work/$input.info"; echo "FAIL: geoplumb info $input"; exit 1; }
done
ogr2ogr -q -f LIBKML "$work/sites.libkml.kmz" "$work/sites.kml" || { echo "FAIL: ogr2ogr sites.libkml.kmz"; exit 1; }
if "$geoplumb" info "$work/sites.libkml.kmz" >"$work/sites.libkml.kmz.info" 2>&1; then
  echo "FAIL: geoplumb info reads the network links of sites.libkml.kmz as layers"; exit 1
fi
for linked in sites harbour moorings Layer2 "Harbour (#2)" empty; do
  grep -qF "layers/$linked.kml" "$work/sites.libkml.kmz.info" \
    || { cat "$work/sites.libkml.kmz.info"; echo "FAIL: geoplumb info on sites.libkml.kmz does not name layers/$linked.kml"; exit 1; }
done
echo "RESULT network links: geoplumb info on sites.libkml.kmz names its 6 linked layers PASS"
for input in countries.kml sites.kml countries.written.kml; do
  ogrinfo -so -al -json "$work/$input" >"$work/$input.ogrinfo" || { echo "FAIL: ogrinfo $input"; exit 1; }
done

python3 -I - "$work" "${reads[@]}" <<'EOF'
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work = Path(sys.argv[1])
reads = [line.split(" ", 2) for line in sys.argv[2:]]
failures = []
unread_libkml_fields = {"id", "timestamp", "begin", "end", "altitudeMode", "tessellate", "extrude", "visibility",
                        "drawOrder", "icon"}


def libkml_layer(path, name):
    dataset = ogr.GetDriverByName("LIBKML").Open(str(path))
    return dataset, dataset.GetLayerByName(name)


def field_types(layer):
    definition = layer.GetLayerDefn()
    types = {}
    for index in range(definition.GetFieldCount()):
        field = definition.GetFieldDefn(index)
        subtype = field.GetSubType()
        name = ogr.GetFieldTypeName(field.GetType())
        types[field.GetName()] = f"{name}({ogr.GetFieldSubTypeName(subtype)})" if subtype else name
    return types


def by_name(layer, with_geometry):
    features = {}
    for feature in layer:
        if with_geometry and feature.GetGeometryRef() is None:
            continue
        features[feature.GetField("Name")] = feature.Clone()
    return features


def vertices(geometry):
    if geometry.GetGeometryCount():
        for index in range(geometry.GetGeometryCount()):
            yield from vertices(geometry.GetGeometryRef(index))
    else:
        yield from geometry.GetPoints() or []


def geometry_difference(ours, theirs):
    ours, theirs = ours.Clone(), theirs.Clone()
    ours.FlattenTo2D()
    theirs.FlattenTo2D()
    worst = 0.0
    if theirs.GetDimension() == 2:
        area = theirs.GetArea()
        worst = abs(ours.GetArea() - area) / area if area else abs(ours.GetArea())
    # geoplumb's geometry keeps every source vertex and adds the points where tile edges cut it
    for a, b in ((ours, theirs), (theirs, ours)):
        b_vertices = {(x, y) for x, y, *_ in vertices(b)}
        for x, y, *_ in vertices(a):
            if (x, y) not in b_vertices:
                worst = max(worst, b.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
    return worst


def values_equal(ours, theirs):
    if isinstance(ours, float) and isinstance(theirs, float):
        return abs(ours - theirs) <= 1e-12 * max(1.0, abs(theirs))
    return ours == theirs


def compare(name, ours, theirs, with_geometry):
    our_types, their_types = field_types(ours), field_types(theirs)
    missing_fields = set(their_types) - set(our_types) - unread_libkml_fields
    extra_fields = set(our_types) - set(their_types)
    if missing_fields or extra_fields:
        failures.append(f"{name}: fields missing {sorted(missing_fields)}, extra {sorted(extra_fields)}")
    ours_by_name, theirs_by_name = by_name(ours, with_geometry), by_name(theirs, with_geometry)
    missing = sorted(set(theirs_by_name) - set(ours_by_name), key=str)
    extra = sorted(set(ours_by_name) - set(theirs_by_name), key=str)
    if missing or extra:
        failures.append(f"{name}: missing {missing[:5]}, extra {extra[:5]}")
    worst = 0.0
    for key in set(ours_by_name) & set(theirs_by_name):
        our_feature, their_feature = ours_by_name[key], theirs_by_name[key]
        # the placemark id LIBKML reads is the layer name and the placemark's position, which geoplumb writes as GDAL does
        for field in (set(our_types) & set(their_types)) - unread_libkml_fields:
            if not values_equal(our_feature.GetField(field), their_feature.GetField(field)):
                failures.append(f"{name} {key} {field}: geoplumb {our_feature.GetField(field)!r}, "
                                f"ogr {their_feature.GetField(field)!r}")
        their_geometry = their_feature.GetGeometryRef()
        if their_geometry is None:
            continue
        difference = geometry_difference(our_feature.GetGeometryRef(), their_geometry)
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"{name} {key}: geometry differs by {difference:.3g}")
    return our_types, their_types, len(ours_by_name), len(theirs_by_name), worst


for layer, file, kml_layer in reads:
    before = len(failures)
    ours_dataset = ogr.Open(str(work / f"{layer}.read.gpkg"))
    # LIBKML drops the SchemaData of a kmz whose Schema is in the root Document, so the kmz is held to the kml in it
    theirs_dataset, theirs = libkml_layer(work / file.replace(".kmz", ".kml"), kml_layer)
    our_types, _, our_count, their_count, worst = compare(
        f"read {file} {kml_layer}", ours_dataset.GetLayer(0), theirs, with_geometry=True)
    print(f"RESULT read {file} {kml_layer}: geoplumb {our_count} features against ogr {their_count}, "
          f"{len(our_types)} fields, largest geometry difference {worst:.3g} "
          f"{'PASS' if len(failures) == before else 'FAIL'}")

for written, same_folder in [("countries.written.kml", True), ("countries.roundtrip.kml", False)]:
    before = len(failures)
    ours_dataset = ogr.GetDriverByName("LIBKML").Open(str(work / written))
    theirs_dataset = ogr.GetDriverByName("LIBKML").Open(str(work / "countries.kml"))
    ours, theirs = ours_dataset.GetLayer(0), theirs_dataset.GetLayer(0)
    if ours_dataset.GetLayerCount() != 1:
        failures.append(f"write {written}: {ours_dataset.GetLayerCount()} layers")
    if same_folder and ours.GetName() != theirs.GetName():
        failures.append(f"write {written}: folder {ours.GetName()}, ogr2ogr {theirs.GetName()}")
    our_types, their_types, our_count, their_count, worst = compare(
        f"write {written}", ours, theirs, with_geometry=False)
    if our_types != their_types:
        failures.append(f"write {written}: field types {our_types}, ogr2ogr {their_types}")
    classic_names = []
    for path in (work / written, work / "countries.kml"):
        classic = ogr.GetDriverByName("KML").Open(str(path))
        classic_names.append(sorted(feature.GetField("Name") for feature in classic.GetLayer(0)))
    if classic_names[0] != classic_names[1]:
        failures.append(f"write {written}: gdal's KML driver reads {len(classic_names[0])} names, "
                        f"{len(classic_names[1])} from ogr2ogr's")
    print(f"RESULT write {written}: ogr reads {our_count} features against {their_count} from ogr2ogr's .kml, "
          f"{len(our_types)} fields of equal type, largest geometry difference {worst:.3g} "
          f"{'PASS' if len(failures) == before else 'FAIL'}")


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
    return layers


def feature_extent(path, name):
    dataset, layer = libkml_layer(path, name)
    envelopes = [feature.GetGeometryRef().GetEnvelope() for feature in layer
                 if feature.GetGeometryRef() is not None and not feature.GetGeometryRef().IsEmpty()]
    if not envelopes:
        return None
    return [min(e[0] for e in envelopes), min(e[2] for e in envelopes),
            max(e[1] for e in envelopes), max(e[3] for e in envelopes)]


for name in ["countries.kml", "sites.kml", "countries.written.kml"]:
    before = len(failures)
    mine = geoplumb_layers((work / f"{name}.info").read_text())
    theirs = json.loads((work / f"{name}.ogrinfo").read_text())["layers"]
    if [layer["layer"] for layer in mine] != [layer["name"] for layer in theirs]:
        failures.append(f"info {name}: layers {[layer['layer'] for layer in mine]}, "
                        f"ogrinfo {[layer['name'] for layer in theirs]}")
    worst_extent = 0.0
    for my_layer, their_layer in zip(mine, theirs):
        label = f"info {name} {their_layer['name']}"
        geometry_field = their_layer["geometryFields"][0]
        if int(my_layer["features"]) != their_layer["featureCount"]:
            failures.append(f"{label}: {my_layer['features']} features, ogrinfo {their_layer['featureCount']}")
        if my_layer["geometry"] != geometry_field["type"]:
            failures.append(f"{label}: geometry {my_layer['geometry']}, ogrinfo {geometry_field['type']}")
        projjson = geometry_field["coordinateSystem"]["projjson"]
        code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else "none"
        if my_layer["crs"] != code:
            failures.append(f"{label}: crs {my_layer['crs']}, ogrinfo {code}")
        their_fields = {f["name"]: f"{f['type']}({f['subType']})" if f.get("subType") else f["type"]
                        for f in their_layer["fields"]}
        expected_fields = {field: kind for field, kind in their_fields.items() if field not in unread_libkml_fields}
        if my_layer["fields"] != expected_fields:
            failures.append(f"{label}: fields {my_layer['fields']}, ogrinfo {expected_fields}")
        expected_extent = feature_extent(work / name, their_layer["name"])
        if expected_extent is None or my_layer["extent"] == "none":
            if expected_extent is not None or my_layer["extent"] != "none":
                failures.append(f"{label}: extent {my_layer['extent']}, ogr's features {expected_extent}")
            continue
        extent = [float(value) for value in my_layer["extent"].split(", ")]
        difference = max(abs(a - b) for a, b in zip(extent, expected_extent))
        worst_extent = max(worst_extent, difference)
        if difference > 1e-9:
            failures.append(f"{label}: extent {extent}, ogr's features {expected_extent}")
    print(f"RESULT info {name}: {len(mine)} layers against ogrinfo's {len(theirs)}, largest extent difference "
          f"{worst_extent:.3g} {'PASS' if len(failures) == before else 'FAIL'}")

before = len(failures)
if (work / "countries.kmz.info").read_text() != (work / "countries.kml.info").read_text():
    failures.append("info countries.kmz: differs from geoplumb info on the .kml inside it")
print(f"RESULT info countries.kmz: equal to the .kml inside it {'PASS' if len(failures) == before else 'FAIL'}")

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
