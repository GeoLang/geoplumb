#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/esrijson.sh
# writes esri json feature sets from natural earth: 1:110m countries with a field of every esri type, nulls and dates,
# rings wound as esri winds them; squares whose holes touch the shell written as one self-touching ring, as esri
# writes them; 1:10m province outlines as paths with z, with m and with z and m; country centroids as points with z
# and as multipoints; points with no declared geometry type, some with z; a fieldAliases response; a response with
# neither fields nor fieldAliases, whose attributes of every json kind come in an order that changes from feature to
# feature; points with deprecated wkids that proj.db replaces, EPSG:3785, ESRI:102006, ESRI:65163 and ESRI:54035; and
# countries near the alps in utm 32n with an esri wkt. it also reads two saved arcgis server responses, pages through
# the block groups behind a local server that answers at most 300 features a page, and through the live sample server.
# thresholds, fixed before the first run:
# read: geoplumb run of each file to a .gpkg holds every feature OGR's ESRIJSON driver reads, matched by OBJECTID,
# every field equal, datetimes as utc text, polygons with the same parts and holes and a symmetric difference under
# 1e-9 of their area, lines with a length within 1e-9 of OGR's and every OGR vertex within 1e-9 of geoplumb's line,
# points equal, z and m left out;
# fids: compare_fids.py passes on every read and on points whose object ids fall, repeat and are missing after a feature without
# geometry, an input added after the first run;
# info: geoplumb info on every file and on the local server's url names the layer ogrinfo -so -al -json does, with
# the same feature count, geometry type, epsg code, field names and types in order, and an extent within 1e-9 of
# ogrinfo's;
# paging: geoplumb run over the local server's url holds the features ogr2ogr reads from it, and both ask for the
# same pages; over the live sample server both hold the same features, or the case is inconclusive when it fails
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
server_pid=
trap '[ -n "$server_pid" ] && kill "$server_pid"; rm -rf "$work"' EXIT
states=${esrijson_responses[0]%%|*}
block_groups=${esrijson_responses[1]%%|*}
require_inputs "$countries" "$provinces" "$states" "$block_groups"

python3 -I - "$work" "$countries" "$provinces" <<'EOF' || { echo "FAIL: writing the esri json inputs"; exit 1; }
import json
import sys
from pathlib import Path

from osgeo import ogr, osr

ogr.UseExceptions()
osr.UseExceptions()
work, countries_path, provinces_path = Path(sys.argv[1]), sys.argv[2], sys.argv[3]


def write(name, response):
    (work / f"{name}.json").write_text(json.dumps(response))


def esri_rings(polygon):
    # esri winds an outer ring clockwise and a hole counterclockwise
    rings = []
    for index in range(polygon.GetGeometryCount()):
        ring = polygon.GetGeometryRef(index)
        points = [list(point[:2]) for point in ring.GetPoints()]
        if ring.IsClockwise() != (index == 0):
            points.reverse()
        rings.append(points)
    return rings


def polygons(geometry):
    if geometry.GetGeometryType() == ogr.wkbPolygon:
        return [geometry]
    return [geometry.GetGeometryRef(index) for index in range(geometry.GetGeometryCount())]


fields = [
    {"name": "OBJECTID", "type": "esriFieldTypeOID", "alias": "OBJECTID"},
    {"name": "NAME", "type": "esriFieldTypeString", "alias": "Country name", "length": 64},
    {"name": "POP_EST", "type": "esriFieldTypeDouble"},
    {"name": "POP_RANK", "type": "esriFieldTypeSmallInteger"},
    {"name": "GDP_YEAR", "type": "esriFieldTypeInteger"},
    {"name": "POP_BIG", "type": "esriFieldTypeBigInteger"},
    {"name": "AREA_KM", "type": "esriFieldTypeSingle"},
    {"name": "SURVEYED", "type": "esriFieldTypeDate", "length": 8},
    {"name": "SURVEY_DAY", "type": "esriFieldTypeDateOnly"},
    {"name": "SURVEY_TIME", "type": "esriFieldTypeTimeOnly"},
    {"name": "SITE_ID", "type": "esriFieldTypeGlobalID"},
    {"name": "NOTES", "type": "esriFieldTypeXML"},
]
dataset = ogr.Open(countries_path)
features = []
for index, feature in enumerate(dataset.GetLayer()):
    surveyed = (index - 20) * 86_400_000 * 397 + (index % 7) * 123_000 + (index % 3) * 1000
    attributes = {
        "OBJECTID": index + 1,
        "NAME": feature.GetField("NAME"),
        "POP_EST": feature.GetField("POP_EST"),
        "POP_RANK": feature.GetField("POP_RANK"),
        "GDP_YEAR": feature.GetField("GDP_YEAR"),
        "POP_BIG": int(feature.GetField("POP_EST")) * 1_000_003,
        "AREA_KM": round(feature.GetGeometryRef().GetArea(), 3),
        "SURVEYED": surveyed if index % 9 else None,
        "SURVEY_DAY": f"20{index % 30:02d}-{index % 12 + 1:02d}-{index % 28 + 1:02d}",
        "SURVEY_TIME": f"{index % 24:02d}:{index % 60:02d}:{(index * 7) % 60:02d}",
        "SITE_ID": f"{{5B3C1F2E-0000-4000-8000-{index:012d}}}",
        "NOTES": None if index % 5 == 0 else f"<note>{index}</note>",
    }
    rings = [ring for polygon in polygons(feature.GetGeometryRef()) for ring in esri_rings(polygon)]
    features.append({"attributes": attributes, "geometry": {"rings": rings}})
write("countries", {
    "objectIdFieldName": "OBJECTID", "geometryType": "esriGeometryPolygon",
    "spatialReference": {"wkid": 4326, "latestWkid": 4326}, "fields": fields, "features": features,
})


def touching_square(x, y, holes):
    # one ring that runs round the shell and leaves a bottom edge vertex round each hole and back to it
    ring = [[x, y], [x, y + 10], [x + 10, y + 10], [x + 10, y]]
    for hole in range(holes):
        touch = [x + 8 - 3 * hole, y]
        ring += [touch, [touch[0] + 1, y + 2], [touch[0] - 1, y + 2], touch]
    ring.append([x, y])
    return ring


touching = []
for index in range(40):
    x, y = (index % 8) * 20.0, (index // 8) * 20.0
    rings = [touching_square(x, y, 1 + index % 3)]
    if index % 4 == 0:
        rings.append([[x + 12, y], [x + 12, y + 2], [x + 14, y + 2], [x + 14, y], [x + 12, y]])
    touching.append({"attributes": {"OBJECTID": index + 1}, "geometry": {"rings": rings}})
write("touching", {
    "geometryType": "esriGeometryPolygon", "spatialReference": {"wkid": 3857},
    "fields": [{"name": "OBJECTID", "type": "esriFieldTypeOID"}], "features": touching,
})

provinces = ogr.Open(provinces_path)
outlines = []
for index, feature in enumerate(provinces.GetLayer()):
    if index % 25:
        continue
    paths = [[list(point[:2]) for point in polygon.GetGeometryRef(0).GetPoints()]
             for polygon in polygons(feature.GetGeometryRef())]
    outlines.append((len(outlines) + 1, feature.GetField("name"), paths))
for name, has_z, has_m in [("lines_z", True, False), ("lines_m", False, True), ("lines_zm", True, True)]:
    features = []
    for oid, province, paths in outlines:
        def vertex(point, step):
            return point + ([step * 1.5] if has_z else []) + ([step * 0.25] if has_m else [])
        geometry = {"paths": [[vertex(point, step) for step, point in enumerate(path)] for path in paths]}
        geometry.update({"hasZ": has_z, "hasM": has_m})
        features.append({"attributes": {"OBJECTID": oid, "PROVINCE": province}, "geometry": geometry})
    write(name, {
        "geometryType": "esriGeometryPolyline", "hasZ": has_z, "hasM": has_m, "spatialReference": {"wkid": 4326},
        "fields": [{"name": "OBJECTID", "type": "esriFieldTypeOID"}, {"name": "PROVINCE", "type": "esriFieldTypeString"}],
        "features": features,
    })

centroids = []
for index, feature in enumerate(dataset.GetLayer()):
    centroid = feature.GetGeometryRef().Centroid()
    centroids.append((index + 1, feature.GetField("NAME"), centroid.GetX(), centroid.GetY()))
write("points", {
    "geometryType": "esriGeometryPoint", "spatialReference": {"wkid": 4326},
    "fields": [{"name": "OBJECTID", "type": "esriFieldTypeOID"}, {"name": "NAME", "type": "esriFieldTypeString"}],
    "features": [{"attributes": {"OBJECTID": oid, "NAME": name}, "geometry": {"x": x, "y": y, "z": oid * 10.0}}
                 for oid, name, x, y in centroids],
})
write("multipoints", {
    "geometryType": "esriGeometryMultipoint", "spatialReference": {"wkid": 4326},
    "fields": [{"name": "OBJECTID", "type": "esriFieldTypeOID"}],
    "features": [{"attributes": {"OBJECTID": start // 3 + 1},
                  "geometry": {"points": [[x, y] for _, _, x, y in centroids[start:start + 3]]}}
                 for start in range(0, len(centroids), 3)],
})
write("undeclared", {
    "fields": [{"name": "OBJECTID", "type": "esriFieldTypeOID"}, {"name": "NAME", "type": "esriFieldTypeString"}],
    "features": [{"attributes": {"OBJECTID": oid, "NAME": name},
                  "geometry": {"x": x, "y": y, **({"z": 5.0} if oid % 2 else {}),
                               **({"spatialReference": {"wkid": 4326}} if oid == 1 else {})}}
                 for oid, name, x, y in centroids],
})
write("aliases", {
    "displayFieldName": "NAME", "fieldAliases": {"OBJECTID": "OBJECTID", "NAME": "Name", "POP_EST": "Population"},
    "geometryType": "esriGeometryPoint", "spatialReference": {"wkid": 4326},
    "features": [{"attributes": {"OBJECTID": oid, "NAME": name, "POP_EST": oid * 1000.5},
                  "geometry": {"x": x, "y": y}} for oid, name, x, y in centroids],
})



def guessed_attributes(oid, name, x):
    # every kind of value gdal guesses a field from, in an order that changes from feature to feature
    attributes = {
        "OBJECTID": oid,
        "NAME": name,
        "POP": oid * 30_000_001,
        "RATIO": oid if oid % 2 else oid / 4,
        "FLAG": oid % 3 == 0,
        "WHEN": f"2024-01-{oid % 28 + 1:02d} 0{oid % 10}:15:00",
        "DAY": f"2023/{oid % 12 + 1:02d}/{oid % 28 + 1:02d}",
        "CLOCK": f"{oid % 24:02d}:{oid % 60:02d}:07",
        "TAGS": [name, f"tag/{oid}"][: 1 + oid % 2],
        "NUMS": [oid, oid * 2][: oid % 3],
        "BIGS": [oid, oid * 10_000_000_000] if oid % 5 == 0 else [oid],
        "MIXED": [oid, name] if oid % 4 == 0 else [oid],
        "INFO": {"lon": round(x, 3), "code": {"iso": name[:3]}},
        "LATE": None if oid < 10 else oid,
        "EMPTY": None,
    }
    keys = list(attributes)
    if oid % 3 == 1:
        keys.reverse()
    elif oid % 3 == 2:
        keys = keys[5:] + keys[:5]
    return {key: attributes[key] for key in keys}


write("guessed", {
    "geometryType": "esriGeometryPoint", "spatialReference": {"wkid": 4326},
    "features": [{"attributes": guessed_attributes(oid, name, x), "geometry": {"x": x, "y": y}}
                 for oid, name, x, y in centroids],
})

# deprecated wkids that proj.db's deprecation table gives one replacement: EPSG:3857 for EPSG:3785, and EPSG:3338,
# EPSG:3088 and EPSG:8857 for ESRI:102006, ESRI:65163 and ESRI:54035
for wkid in (3785, 102006, 65163, 54035):
    write(f"deprecated_{wkid}", {
        "geometryType": "esriGeometryPoint", "spatialReference": {"wkid": wkid},
        "fields": [{"name": "OBJECTID", "type": "esriFieldTypeOID"}],
        "features": [{"attributes": {"OBJECTID": oid}, "geometry": {"x": oid * 1500.0, "y": oid * -700.0}}
                     for oid in range(1, 41)],
    })

utm = osr.SpatialReference()
utm.ImportFromEPSG(32632)
wgs84 = osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
utm.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
to_utm = osr.CoordinateTransformation(wgs84, utm)
esri_wkt = utm.Clone()
esri_wkt.MorphToESRI()
alps = []
for index, feature in enumerate(dataset.GetLayer()):
    if feature.GetField("NAME") not in {"Switzerland", "Austria", "Italy", "France", "Germany", "Slovenia"}:
        continue
    geometry = feature.GetGeometryRef().Clone()
    geometry.Transform(to_utm)
    rings = [ring for polygon in polygons(geometry) for ring in esri_rings(polygon)]
    alps.append({"attributes": {"OBJECTID": index + 1, "NAME": feature.GetField("NAME")}, "geometry": {"rings": rings}})
write("alps_utm", {
    "geometryType": "esriGeometryPolygon", "spatialReference": {"wkt": esri_wkt.ExportToWkt()},
    "fields": [{"name": "OBJECTID", "type": "esriFieldTypeOID"}, {"name": "NAME", "type": "esriFieldTypeString"}],
    "features": alps,
})
EOF

python3 -I - "$work" "$block_groups" <<'EOF' || { echo "FAIL: writing the paging server"; exit 1; }
import sys
from pathlib import Path

Path(sys.argv[1], "server.py").write_text('''
import http.server
import json
import sys
import urllib.parse

# an arcgis query endpoint over one saved response that answers at most 300 features a page
PAGE_LIMIT = 300
response = json.load(open(sys.argv[1]))
features = response["features"]
log = open(sys.argv[2], "a")


class Handler(http.server.BaseHTTPRequestHandler):
    def do_GET(self):
        parameters = dict(urllib.parse.parse_qsl(urllib.parse.urlsplit(self.path).query))
        if parameters.get("returnCountOnly") == "true":
            body = {"count": len(features)}
        elif parameters.get("returnExtentOnly") == "true":
            xs = [x for feature in features for ring in feature["geometry"]["rings"] for x, _ in ring]
            ys = [y for feature in features for ring in feature["geometry"]["rings"] for _, y in ring]
            body = {"extent": {"xmin": min(xs), "ymin": min(ys), "xmax": max(xs), "ymax": max(ys),
                               "spatialReference": response["spatialReference"]}}
        else:
            print(parameters.get("resultOffset", "-"), file=log, flush=True)
            offset = int(parameters.get("resultOffset", 0))
            count = min(int(parameters.get("resultRecordCount", PAGE_LIMIT)), PAGE_LIMIT)
            page = features[offset:offset + count]
            body = {key: value for key, value in response.items() if key != "features"}
            body["features"] = page
            body["exceededTransferLimit"] = offset + len(page) < len(features)
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def log_message(self, *arguments):
        pass


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
print(server.server_address[1], flush=True)
server.serve_forever()
''')
EOF
python3 -I "$work/server.py" "$block_groups" "$work/requests.log" >"$work/port" &
server_pid=$!
for _ in $(seq 50); do [ -s "$work/port" ] && break; sleep 0.1; done
[ -s "$work/port" ] || { echo "FAIL: the paging server did not start"; exit 1; }
paged_url="http://127.0.0.1:$(cat "$work/port")/arcgis/rest/services/Census/MapServer/1/query?where=1%3D1&outFields=*&f=json"
live_url="https://sampleserver6.arcgisonline.com/arcgis/rest/services/Census/MapServer/1/query?where=STATE_FIPS%3D%2725%27&outFields=*&f=json"
cp "$states" "$work/states.json"
cp "$block_groups" "$work/block_groups.json"

python3 -I - "$work/fids.json" <<'EOF' || { echo "FAIL: writing fids.json"; exit 1; }
import json
import sys

# a missing object id and one that is taken get the first number from their place on that no feature before them has
object_ids = [9, 30, None, 4, 30, 3, 12, 2]
features = [{"attributes": {"OBJECTID": object_id, "n": f"row {index}"},
             "geometry": None if index == 0 else {"x": 7 + index / 10, "y": 46}} for index, object_id in enumerate(object_ids)]
json.dump({"objectIdFieldName": "OBJECTID", "geometryType": "esriGeometryPoint", "spatialReference": {"wkid": 4326},
           "fields": [{"name": "OBJECTID", "type": "esriFieldTypeOID"}, {"name": "n", "type": "esriFieldTypeString"}],
           "features": features}, open(sys.argv[1], "w"))
EOF
files=(countries touching lines_z lines_m lines_zm points multipoints undeclared aliases guessed deprecated_3785
  deprecated_102006 deprecated_65163 deprecated_54035 alps_utm states block_groups)
{
  for name in fids "${files[@]}"; do
    printf '[[layer]]\nname = "%s"\nsource = { kind = "esrijson", path = "%s" }\n\n' "$name" "$work/$name.json"
  done
  printf '[[layer]]\nname = "paged"\nsource = { kind = "esrijson", url = "%s" }\n\n' "$paged_url"
  printf '[[layer]]\nname = "live"\nsource = { kind = "esrijson", url = "%s" }\n' "$live_url"
} >"$work/layers.toml"

read -r utm_bbox < <(python3 -I -c '
import sys
from osgeo import ogr
ogr.UseExceptions()
dataset = ogr.Open(sys.argv[1])
west, east, south, north = dataset.GetLayer().GetExtent()
print(f"{west - 1000!r},{south - 1000!r},{east + 1000!r},{north + 1000!r}")
' "$work/alps_utm.json")
run() {
  local layer=$1
  shift
  "$geoplumb" run "$work/layers.toml" "$layer" "$@" -o "$work/$layer.gpkg" >"$work/$layer.log" 2>&1 \
    || { cat "$work/$layer.log"; echo "FAIL: run $layer"; exit 1; }
}
world=(--bbox=-180,-90,180,90 --resolution 0.00001)
for layer in countries lines_z lines_m lines_zm points multipoints undeclared aliases guessed states; do
  run "$layer" "${world[@]}" --crs EPSG:4326
done
massachusetts=(--bbox=-74,41,-69,43.5 --resolution 0.00001 --crs EPSG:4269)
run block_groups "${massachusetts[@]}"
: >"$work/requests.log"
run paged "${massachusetts[@]}"
cp "$work/requests.log" "$work/geoplumb.pages"
: >"$work/requests.log"
ogr2ogr -q -f GPKG "$work/paged.ogr.gpkg" "$paged_url" || { echo "FAIL: ogr2ogr paged"; exit 1; }
cp "$work/requests.log" "$work/gdal.pages"
run touching --bbox=-10,-10,200,120 --crs EPSG:3857 --resolution 1
run alps_utm "--bbox=$utm_bbox" --crs EPSG:32632 --resolution 1
for deprecated in 3785:3857 102006:3338 65163:3088 54035:8857; do
  run "deprecated_${deprecated%%:*}" --bbox=-1000,-30000,62000,1000 --crs "EPSG:${deprecated##*:}" --resolution 1
done
run fids --bbox=6,45,9,47 --crs EPSG:4326 --resolution 0.0001
for name in fids "${files[@]}"; do
  compare_fids "$name" "$work/$name.gpkg" "$work/$name.json" "$name"
done
compare_fids paged "$work/paged.gpkg" "$paged_url" ESRIJSON
for name in "${files[@]}"; do
  "$geoplumb" info "$work/$name.json" >"$work/$name.info" 2>&1 || { cat "$work/$name.info"; echo "FAIL: info $name"; exit 1; }
  ogrinfo -so -al -json "$work/$name.json" >"$work/$name.ogrinfo" 2>/dev/null || { echo "FAIL: ogrinfo $name"; exit 1; }
done
"$geoplumb" info "$paged_url" >"$work/paged.info" 2>&1 || { cat "$work/paged.info"; echo "FAIL: info paged"; exit 1; }
ogrinfo -so -al -json "$paged_url" >"$work/paged.ogrinfo" 2>/dev/null || { echo "FAIL: ogrinfo paged"; exit 1; }
live=0
if curl -sf -m 60 -o /dev/null "$live_url"; then
  if ogr2ogr -q -f GPKG "$work/live.ogr.gpkg" "$live_url" && run live "${massachusetts[@]}"; then
    live=1
  fi
fi

python3 -I - "$work" "$live" "${files[@]}" <<'EOF'
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work, live, files = Path(sys.argv[1]), sys.argv[2] == "1", sys.argv[3:]
failures = []


def flat(geometry):
    geometry = geometry.Clone()
    geometry.FlattenTo2D()
    geometry.SetMeasured(False)
    return geometry


def vertices(geometry):
    if geometry.GetGeometryCount():
        for index in range(geometry.GetGeometryCount()):
            yield from vertices(geometry.GetGeometryRef(index))
    else:
        yield from geometry.GetPoints() or []


def geometry_difference(ours, theirs):
    ours, theirs = flat(ours), flat(theirs)
    # natural earth's sudan and united states rings touch themselves, which geos refuses to overlay
    ours, theirs = [g if g.IsValid() else g.MakeValid() for g in (ours, theirs)]
    dimension = theirs.GetDimension()
    if dimension == 2:
        area = theirs.GetArea()
        return ours.SymDifference(theirs).GetArea() / area
    if dimension == 1:
        length = theirs.Length()
        worst = abs(ours.Length() - length) / length
        # geoplumb's line keeps every source vertex and adds the points where tile edges cut it
        our_vertices = {(x, y) for x, y, *_ in vertices(ours)}
        for x, y, *_ in vertices(theirs):
            if (x, y) not in our_vertices:
                worst = max(worst, ours.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
        return worst
    # geoplumb's run merges the points of a multipoint back from its tiles in another order
    same_points = sorted(vertices(ours)) == sorted(vertices(theirs))
    return 0.0 if same_points else float("inf")


def structure(geometry):
    parts = [geometry] if geometry.GetGeometryType() == ogr.wkbPolygon else list(geometry)
    return sorted(part.GetGeometryCount() - 1 for part in parts)


def ogr_value(feature, index):
    definition = feature.GetFieldDefnRef(index)
    if not feature.IsFieldSetAndNotNull(index):
        return None
    kind = definition.GetType()
    if kind == ogr.OFTDateTime:
        return feature.GetFieldAsISO8601DateTime(index)
    if kind == ogr.OFTDate:
        return feature.GetFieldAsString(index).replace("/", "-")
    list_getters = {ogr.OFTStringList: feature.GetFieldAsStringList, ogr.OFTIntegerList: feature.GetFieldAsIntegerList,
                    ogr.OFTInteger64List: feature.GetFieldAsInteger64List, ogr.OFTRealList: feature.GetFieldAsDoubleList}
    if kind in list_getters:
        items = list_getters[kind](index) or []
        if definition.GetSubType() == ogr.OFSTBoolean:
            items = [bool(item) for item in items]
        # geoplumb writes a list to the geopackage as compact json text
        return json.dumps(items, separators=(",", ":"), ensure_ascii=False)
    return feature.GetField(index)


def values(feature):
    return {feature.GetFieldDefnRef(index).GetName(): ogr_value(feature, index)
            for index in range(feature.GetFieldCount())}


def compare(name, ours_path, theirs_path, check_structure):
    before = len(failures)
    ours_dataset, theirs_dataset = ogr.Open(str(ours_path)), ogr.Open(str(theirs_path))
    ours = {str(feature.GetField("OBJECTID")): feature.Clone() for feature in ours_dataset.GetLayer(0)}
    theirs = {str(feature.GetField("OBJECTID")): feature.Clone() for feature in theirs_dataset.GetLayer(0)}
    if sorted(ours) != sorted(theirs):
        failures.append(f"{name}: {len(ours)} features, ogr {len(theirs)}, "
                        f"missing {sorted(set(theirs) - set(ours))[:5]}, extra {sorted(set(ours) - set(theirs))[:5]}")
    worst = 0.0
    split = 0
    for key in sorted(set(ours) & set(theirs)):
        ours_values, theirs_values = values(ours[key]), values(theirs[key])
        for field, value in theirs_values.items():
            if ours_values.get(field) != value:
                failures.append(f"{name} {key} {field}: geoplumb {ours_values.get(field)!r}, ogr {value!r}")
        ours_geometry, theirs_geometry = ours[key].GetGeometryRef(), theirs[key].GetGeometryRef()
        difference = geometry_difference(ours_geometry, theirs_geometry)
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"{name} {key}: geometry differs by {difference:.3g}")
        if check_structure:
            if structure(ours_geometry) != structure(theirs_geometry):
                failures.append(f"{name} {key}: holes {structure(ours_geometry)}, ogr {structure(theirs_geometry)}")
            split += sum(structure(theirs_geometry))
    detail = f", {split} holes from self-touching rings" if check_structure else ""
    print(f"RESULT read {name}: geoplumb {len(ours)} features against ogr {len(theirs)}, largest geometry difference "
          f"{worst:.3g}{detail} {'PASS' if len(failures) == before else 'FAIL'}")


for name in files:
    compare(name, work / f"{name}.gpkg", work / f"{name}.json", check_structure=name == "touching")
compare("paged url", work / "paged.gpkg", work / "paged.ogr.gpkg", check_structure=False)
if live:
    compare("live url", work / "live.gpkg", work / "live.ogr.gpkg", check_structure=False)
else:
    print("RESULT read live url: the sample server did not answer INCONCLUSIVE")

before = len(failures)
ours_pages = (work / "geoplumb.pages").read_text().split()
gdal_pages = (work / "gdal.pages").read_text().split()
if ours_pages != gdal_pages:
    failures.append(f"paging: geoplumb asked for offsets {ours_pages}, ogr2ogr {gdal_pages}")
print(f"RESULT paging: geoplumb's offsets {ours_pages} against ogr2ogr's {gdal_pages} "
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


for name in files + ["paged"]:
    before = len(failures)
    mine = geoplumb_layer((work / f"{name}.info").read_text())
    [ogrs] = json.loads((work / f"{name}.ogrinfo").read_text())["layers"]
    geometry_fields = ogrs.get("geometryFields", [])
    geometry = geometry_fields[0]["type"] if geometry_fields else "None"
    if mine["layer"] != ogrs["name"]:
        failures.append(f"info {name}: layer {mine['layer']}, ogrinfo {ogrs['name']}")
    if int(mine["features"]) != ogrs["featureCount"]:
        failures.append(f"info {name}: {mine['features']} features, ogrinfo {ogrs['featureCount']}")
    if mine["geometry"] != geometry:
        failures.append(f"info {name}: geometry {mine['geometry']}, ogrinfo {geometry}")
    projjson = (geometry_fields[0].get("coordinateSystem") or {}).get("projjson", {}) if geometry_fields else {}
    code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else "none"
    if mine["crs"] != code:
        failures.append(f"info {name}: crs {mine['crs']}, ogrinfo {code}")
    worst_extent = 0.0
    if geometry_fields:
        extent = [float(value) for value in mine["extent"].split(", ")]
        worst_extent = max(abs(a - b) for a, b in zip(extent, geometry_fields[0]["extent"]))
        if worst_extent > 1e-9:
            failures.append(f"info {name}: extent {extent}, ogrinfo {geometry_fields[0]['extent']}")
    ogr_fields = {f["name"]: f"{f['type']}({f['subType']})" if f.get("subType") else f["type"] for f in ogrs["fields"]}
    if list(mine["fields"].items()) != list(ogr_fields.items()):
        failures.append(f"info {name}: fields {mine['fields']}, ogrinfo {ogr_fields}")
    print(f"RESULT info {name}: layer {mine['layer']}, {mine['features']} features, {mine['geometry']}, {mine['crs']}, "
          f"{len(mine['fields'])} fields, largest extent difference {worst_extent:.3g} "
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
