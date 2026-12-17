#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/gpx-gml.sh
# compares geoplumb's gpx and gml sources and `geoplumb info` with OGR's GPX and GML drivers on the gpx and gml
# files fetch.sh downloads: topografix's fells loop (gpx 1.0 waypoints and routes), an openstreetmap gps trace of
# 4832 points, gdal's gpx test file and 23 gml files from gdal's tests, among them deegree's wfs 1.0, 1.1 and 2.0
# responses, and seven saved WFS GetFeature responses: mapserver's demo server in wfs 1.0 (gml 2), 1.1 (gml 3.1)
# and 2.0 (gml 3.2), geoserver at the deutscher wetterdienst in wfs 1.1 and 2.0, and the mapserver services of pdok
# and nrw in wfs 2.0.
# ogr opens the gml files with DOWNLOAD_SCHEMA=NO, since gdal fetches the schema a wfs response names and geoplumb
# does not, and WRITE_GFS=NO.
# thresholds, fixed before the first run:
# read: geoplumb run from each layer with a geometry to a .fgb, with the crs a layer file names where gdal reads no
# srsName, holds every feature with a geometry OGR
# reads, matched by all their field values, every field named and valued as OGR's, dates and times as iso 8601 text
# to the millisecond and lists as json, polygons with a symmetric difference under 1e-9 of their area, lines with a
# length within 1e-9 of OGR's and every OGR vertex within 1e-9 of geoplumb's line, points equal;
# fids: compare_fids.py passes on geoplumb run of every layer to a .gpkg, without a field named fid, which a .gpkg cannot hold
# beside its key, and on files whose points without lat and lon, features without geometry and ids without a number come
# before others, inputs added after the first run;
# info: geoplumb info on each file names the layers ogrinfo -so -al -json does, in its order, each with the same
# feature count, geometry type, crs authority and code, field names and field types, and an extent within 1e-9
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "${gpx_files[@]}" "${gml_files[@]}"

for entry in "${wfs_responses[@]}"; do
  IFS='|' read -r file sha256 _ <<<"$entry"
  echo "$sha256  $file" | sha256sum -c --quiet || { echo "FAIL: $file is not the response the parity results were measured on"; exit 1; }
done
cat >"$work/fids.gpx" <<'GPX'
<?xml version="1.0"?>
<gpx version="1.1" creator="proof" xmlns="http://www.topografix.com/GPX/1/1">
<wpt><name>adrift</name></wpt><wpt lat="46" lon="7"><name>pier</name></wpt>
<wpt lat="46.1"><name>no lon</name></wpt><wpt lat="46.2" lon="7.2"><name>buoy</name></wpt>
<rte><name>empty</name></rte><rte><name>crossing</name><rtept lat="46" lon="7"/><rtept/><rtept lat="46.1" lon="7.1"/></rte>
<trk><name>still</name><trkseg/></trk>
<trk><name>loop</name><trkseg><trkpt><name>lost</name></trkpt><trkpt lat="46" lon="7"/><trkpt lat="46.2" lon="7.1"/></trkseg></trk>
</gpx>
GPX
python3 -I - "$work" <<'EOF' || { echo "FAIL: writing gml files"; exit 1; }
import sys
from pathlib import Path

# the gml ids of the features of each file, None for a feature without one
ids = {
    "prefixed": ["road.30", "road.5", "road.31", "road.2"],
    "unlike": ["road.30", "road.5", "lane.7", "road.40", "road.2"],
    "repeated": ["road.4", "road.9", "road.4", "road.50"],
    "unnumbered": ["north", "north7", "south", "north3"],
    "numberless": [None, "road.8", "road.9"],
    "long": ["road.12345678901234567890", "road.3", "road.4"],
}
for name, gml_ids in ids.items():
    members = []
    for index, gml_id in enumerate(gml_ids):
        attribute = f' gml:id="{gml_id}"' if gml_id else ""
        point = f'<gml:pos>{index}.5 {index + 40}.25</gml:pos>'
        geometry = "" if index == 0 else f'<ogr:geom><gml:Point srsName="EPSG:4326">{point}</gml:Point></ogr:geom>'
        members.append(f"<gml:featureMember><ogr:road{attribute}>{geometry}<ogr:n>row {index}</ogr:n></ogr:road></gml:featureMember>")
    (Path(sys.argv[1]) / f"fids-{name}.gml").write_text(
        '<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml">'
        + "".join(members) + "</ogr:FeatureCollection>")
EOF
files=("${gpx_files[@]}" "${gml_files[@]}" "$work/fids.gpx" "$work"/fids-*.gml)

python3 -I - "$work" "${files[@]}" <<'EOF' || { echo "FAIL: listing layers with ogr"; exit 1; }
import sys
from pathlib import Path

from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
with (open(work / "layers.toml", "w") as toml, open(work / "fids.toml", "w") as fids_toml,
      open(work / "layers.txt", "w") as listing):
    for index, path in enumerate(sys.argv[2:]):
        kind = "gpx" if path.endswith(".gpx") else "gml"
        dataset = gdal.OpenEx(path, gdal.OF_VECTOR, open_options=[] if kind == "gpx" else
                              ["DOWNLOAD_SCHEMA=NO", "WRITE_GFS=NO"])
        for layer in dataset:
            reference = layer.GetSpatialRef()
            extent = layer.GetExtent(can_return_null=True)
            if not extent:
                continue
            west, east, south, north = extent
            crs_override = ""
            if reference is None:
                # a layer whose srsName gdal does not read gets a crs in the layer file, any crs that holds the extent
                epsg = "4326" if -180 <= west <= east <= 180 and -90 <= south <= north <= 90 else "3857"
                crs_override = f', crs = "EPSG:{epsg}"'
            elif reference.GetAuthorityName(None) == "EPSG":
                epsg = reference.GetAuthorityCode(None)
            else:
                continue
            name = f"l{index}_{layer.GetName()}"
            magnitude = max(abs(west), abs(east), abs(south), abs(north), 1.0)
            margin = max((east - west) * 0.01, (north - south) * 0.01, magnitude * 1e-6)
            # a pixel finer than any segment keeps douglas-peucker from dropping a vertex, under tiff's 2^32 pixel side
            resolution = (max(east - west, north - south) + 2 * margin) / 2e9
            source = f'[[layer]]\nname = "{name}"\nsource = {{ kind = "{kind}", path = "{path}", layer = "{layer.GetName()}"{crs_override} }}\n\n'
            toml.write(source)
            fids_toml.write(source)
            if layer.GetLayerDefn().GetFieldIndex("fid") >= 0:
                fids_toml.write('[[layer.op]]\nkind = "vec_schema"\ndrop = ["fid"]\n\n')
            listing.write(f"{name}|{path}|{layer.GetName()}|EPSG:{epsg}|{west - margin!r},{south - margin!r},{east + margin!r},{north + margin!r}|{resolution}\n")
EOF

while IFS='|' read -r name path layer crs bbox resolution; do
  "$geoplumb" run "$work/layers.toml" "$name" "--bbox=$bbox" --crs "$crs" --resolution "$resolution" \
    -o "$work/$name.fgb" >"$work/$name.log" 2>&1 || { cat "$work/$name.log"; echo "FAIL: run $layer of $path"; exit 1; }
  "$geoplumb" run "$work/fids.toml" "$name" "--bbox=$bbox" --crs "$crs" --resolution "$resolution" \
    -o "$work/$name.gpkg" >"$work/$name.log" 2>&1 || { cat "$work/$name.log"; echo "FAIL: run $layer of $path to .gpkg"; exit 1; }
  open_options=()
  [[ $path == *.gml ]] && open_options=(DOWNLOAD_SCHEMA=NO WRITE_GFS=NO)
  compare_fids "$(basename "$path") $layer" "$work/$name.gpkg" "$path" "$layer" "${open_options[@]}"
done <"$work/layers.txt"
for path in "${files[@]}"; do
  base=$(basename "$path")
  "$geoplumb" info "$path" >"$work/$base.info" 2>&1 || { cat "$work/$base.info"; echo "FAIL: geoplumb info $path"; exit 1; }
done

python3 -I - "$work" "${files[@]}" <<'EOF'
import json
import subprocess
import sys
from pathlib import Path

from osgeo import gdal, ogr

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []


def open_source(path):
    options = [] if path.endswith(".gpx") else ["DOWNLOAD_SCHEMA=NO", "WRITE_GFS=NO"]
    return gdal.OpenEx(path, gdal.OF_VECTOR, open_options=options)


def iso_text(feature, index, kind):
    year, month, day, hour, minute, second, zone = feature.GetFieldAsDateTime(index)
    milliseconds = round(second * 1000)
    clock = f"{hour:02d}:{minute:02d}:{milliseconds // 1000:02d}"
    if milliseconds % 1000:
        clock += f".{milliseconds % 1000:03d}"
    if kind == ogr.OFTTime:
        return clock
    date = f"{year:04d}-{month:02d}-{day:02d}"
    if kind == ogr.OFTDate:
        return date
    # ogr time zone flags count quarter hours from 100, 100 itself being utc
    suffix = ""
    if zone == 100:
        suffix = "Z"
    elif zone > 1:
        offset = (zone - 100) * 15
        suffix = f"{'-' if offset < 0 else '+'}{abs(offset) // 60:02d}:{abs(offset) % 60:02d}"
    return f"{date}T{clock}{suffix}"


def their_value(feature, definition, index):
    if not feature.IsFieldSetAndNotNull(index):
        return None
    field = definition.GetFieldDefn(index)
    kind = field.GetType()
    if kind in (ogr.OFTDate, ogr.OFTTime, ogr.OFTDateTime):
        return iso_text(feature, index, kind)
    value = feature.GetField(index)
    if kind in (ogr.OFTStringList, ogr.OFTIntegerList, ogr.OFTInteger64List, ogr.OFTRealList):
        if field.GetSubType() == ogr.OFSTBoolean:
            value = [bool(item) for item in value]
        return json.dumps(value, separators=(",", ":"), ensure_ascii=False)
    return value


def vertices(geometry):
    if geometry.GetGeometryCount():
        for index in range(geometry.GetGeometryCount()):
            yield from vertices(geometry.GetGeometryRef(index))
    else:
        yield from geometry.GetPoints() or []


def geometry_difference(ours, theirs):
    ours, theirs = [g if g.IsValid() else g.MakeValid() for g in (ours, theirs)]
    if theirs.GetDimension() == 2:
        area = theirs.GetArea()
        difference = ours.SymDifference(theirs).GetArea()
        return difference / area if area else difference
    if theirs.GetDimension() == 0:
        ours_points = sorted((x, y) for x, y, *_ in vertices(ours))
        theirs_points = sorted((x, y) for x, y, *_ in vertices(theirs))
        if len(ours_points) != len(theirs_points):
            return float("inf")
        return max((abs(a - b) for p, q in zip(ours_points, theirs_points) for a, b in zip(p, q)), default=0.0)
    length = theirs.Length()
    worst = abs(ours.Length() - length) / length if length else abs(ours.Length())
    # geoplumb's line keeps every source vertex and adds the points where tile edges cut it
    our_vertices = {(x, y) for x, y, *_ in vertices(ours)}
    for x, y, *_ in vertices(theirs):
        if (x, y) not in our_vertices:
            worst = max(worst, ours.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
    return worst


for line in (work / "layers.txt").read_text().splitlines():
    name, path, layer_name, crs, _, _ = line.split("|")
    before = len(failures)
    label = f"{Path(path).name} {layer_name}"
    theirs_dataset = open_source(path)
    theirs = theirs_dataset.GetLayerByName(layer_name)
    definition = theirs.GetLayerDefn()
    field_names = [definition.GetFieldDefn(i).GetName() for i in range(definition.GetFieldCount())]
    ours_dataset = ogr.Open(str(work / f"{name}.fgb"))
    ours = ours_dataset.GetLayer(0)
    if ours is None:
        failures.append(f"{label}: geoplumb wrote no layer")
        print(f"RESULT read {label}: geoplumb wrote no layer FAIL")
        continue
    our_definition = ours.GetLayerDefn()
    our_fields = [our_definition.GetFieldDefn(i).GetName() for i in range(our_definition.GetFieldCount())]
    # flatgeobuf leaves out a column every feature holds null in
    missing = set(field_names) - set(our_fields)
    theirs_by_key, ours_by_key = {}, {}
    for feature in theirs:
        geometry = feature.GetGeometryRef()
        if geometry is None or geometry.IsEmpty():
            continue
        values = [their_value(feature, definition, i) for i in range(len(field_names))]
        for field, value in zip(field_names, values):
            if field in missing and value is not None:
                failures.append(f"{label}: geoplumb has no field {field}, ogr reads {value!r}")
        key = json.dumps([v for f, v in zip(field_names, values) if f not in missing], default=str)
        theirs_by_key.setdefault(key, []).append(geometry.Clone())
    for feature in ours:
        values = [feature.GetField(f) if feature.IsFieldSetAndNotNull(f) else None
                  for f in field_names if f not in missing]
        key = json.dumps(values, default=str)
        ours_by_key.setdefault(key, []).append(feature.GetGeometryRef().Clone())
    only_theirs = sorted(set(theirs_by_key) - set(ours_by_key))
    only_ours = sorted(set(ours_by_key) - set(theirs_by_key))
    for key in only_theirs[:3]:
        failures.append(f"{label}: ogr reads a feature geoplumb does not, {key[:300]}")
    for key in only_ours[:3]:
        failures.append(f"{label}: geoplumb reads a feature ogr does not, {key[:300]}")
    worst = 0.0
    features = 0
    for key in set(theirs_by_key) & set(ours_by_key):
        theirs_geometries = sorted(theirs_by_key[key], key=lambda g: g.Centroid().ExportToWkt())
        ours_geometries = sorted(ours_by_key[key], key=lambda g: g.Centroid().ExportToWkt())
        if len(theirs_geometries) != len(ours_geometries):
            failures.append(f"{label}: {len(ours_geometries)} features against ogr's {len(theirs_geometries)} for {key[:200]}")
            continue
        for our_geometry, their_geometry in zip(ours_geometries, theirs_geometries):
            features += 1
            difference = geometry_difference(our_geometry, their_geometry)
            worst = max(worst, difference)
            if difference >= 1e-9:
                failures.append(f"{label}: geometry differs by {difference:.3g} for {key[:200]}")
    print(f"RESULT read {label}: geoplumb {sum(map(len, ours_by_key.values()))} features against ogr "
          f"{sum(map(len, theirs_by_key.values()))}, {len(field_names)} fields, largest geometry difference "
          f"{worst:.3g} {'PASS' if len(failures) == before else 'FAIL'}")


def geoplumb_layers(text):
    parsed = {}
    for block in [block for block in text.strip().split("\n\n") if block.strip()]:
        layer = {"fields": {}}
        for line in block.strip().splitlines():
            if line.startswith("- "):
                field, kind = line[2:].rsplit(": ", 1)
                layer["fields"][field] = kind
            elif line != "fields:":
                key, value = line.split(": ", 1)
                layer[key] = value
        parsed[layer["layer"]] = layer
    return parsed


for path in sys.argv[2:]:
    mine = geoplumb_layers((work / f"{Path(path).name}.info").read_text())
    options = [] if path.endswith(".gpx") else ["-oo", "DOWNLOAD_SCHEMA=NO", "-oo", "WRITE_GFS=NO"]
    info = json.loads(subprocess.run(["ogrinfo", "-ro", "-so", "-al", "-json", *options, path],
                                     check=True, capture_output=True, text=True).stdout)
    ogrs = {layer["name"]: layer for layer in info["layers"]}
    before = len(failures)
    if list(mine) != list(ogrs):
        failures.append(f"info {Path(path).name}: layers {list(mine)}, ogrinfo {list(ogrs)}")
    for name in [name for name in mine if name in ogrs]:
        layer, theirs = mine[name], ogrs[name]
        label = f"info {Path(path).name} {name}"
        if "error" in layer:
            failures.append(f"{label}: {layer['error']}")
            continue
        geometry_field = theirs["geometryFields"][0] if theirs["geometryFields"] else None
        geometry = geometry_field["type"] if geometry_field else "None"
        if layer["geometry"] != geometry:
            failures.append(f"{label}: geometry {layer['geometry']}, ogrinfo {geometry}")
        if int(layer["features"]) != theirs["featureCount"]:
            failures.append(f"{label}: {layer['features']} features, ogrinfo {theirs['featureCount']}")
        projjson = ((geometry_field or {}).get("coordinateSystem") or {}).get("projjson", {})
        code = f"{projjson['id']['authority']}:{projjson['id']['code']}" if "id" in projjson else "none"
        if layer["crs"] != code:
            failures.append(f"{label}: crs {layer['crs']}, ogrinfo {code}")
        ogr_fields = {f["name"]: f"{f['type']}({f['subType']})" if f.get("subType") else f["type"]
                      for f in theirs["fields"]}
        if layer["fields"] != ogr_fields:
            failures.append(f"{label}: fields {layer['fields']}, ogrinfo {ogr_fields}")
        if geometry_field and "extent" in geometry_field:
            extent = [float(value) for value in layer["extent"].split(", ")]
            if max(abs(a - b) for a, b in zip(extent, geometry_field["extent"])) > 1e-9:
                failures.append(f"{label}: extent {extent}, ogrinfo {geometry_field['extent']}")
    print(f"RESULT info {Path(path).name}: {len(mine)} layers {'PASS' if len(failures) == before else 'FAIL'}")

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
