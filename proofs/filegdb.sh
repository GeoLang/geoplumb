#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/filegdb.sh
# has ogr2ogr write natural earth 1:110m countries, their centroids and 1:10m states and provinces into one file
# geodatabase, deletes countries 5 to 7 and provinces 1025 to 2048 through ogr, writes countries clipped to
# central europe in utm 32n and the 50 m contours gdal_contour draws on copernicus glo-30 n46 e007 into two more,
# and has ogr write four layers of multipoints with every field type gdal's OpenFileGDB writer takes, some null:
# one plain, one for arcgis pro 3.2, which takes int64, date and time fields, one with utf-16 text and one with
# 6 byte row offsets; and writes points at object ids 1 to 10, 20481 to 20490 and 25605, so the .gdbtablx maps
# which 1024 row blocks it holds;
# then compares geoplumb's filegdb source and `geoplumb info` with OGR's OpenFileGDB driver.
# thresholds, fixed before the first run:
# read: geoplumb run from each layer to a .gpkg holds every feature OGR reads, matched by a key field, every field
# but binary ones equal, dates and times as iso 8601 text to the nearest second, polygons with a symmetric difference under 1e-9 of their
# area, lines with a length within 1e-9 of OGR's and every OGR vertex within 1e-9 of geoplumb's line, points equal;
# info: geoplumb info on each .gdb names the layers ogrinfo -so -al -json does, each with the same feature count,
# geometry type, epsg code, field names and field types, and an extent within 1e-9 of ogrinfo's
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces" "$dem"

world=$work/world.gdb
ogr2ogr -q -f OpenFileGDB "$world" "$countries" -nln countries -nlt MULTIPOLYGON -select NAME,POP_EST,CONTINENT,ISO_A3 \
  || { echo "FAIL: ogr2ogr countries"; exit 1; }
ogr2ogr -q -f OpenFileGDB -update "$world" "$countries" -nln centroids -nlt POINT -dialect sqlite \
  -sql "SELECT NAME, ST_PointOnSurface(geometry) AS geometry FROM ne_110m_admin_0_countries" \
  || { echo "FAIL: ogr2ogr centroids"; exit 1; }
ogr2ogr -q -f OpenFileGDB -update "$world" "$provinces" -nln provinces -nlt MULTIPOLYGON \
  -select adm1_code,name,iso_a2,area_sqkm || { echo "FAIL: ogr2ogr provinces"; exit 1; }
ogr2ogr -q -f OpenFileGDB -clipsrc 2 42 16 56 -t_srs EPSG:32632 "$work/utm.gdb" "$countries" -nln europe_utm \
  -nlt MULTIPOLYGON -select NAME,ISO_A3 || { echo "FAIL: ogr2ogr europe_utm"; exit 1; }
gdal_contour -q -f OpenFileGDB -nln contours -a elev -i 50 "$dem" "$work/contours.gdb" \
  || { echo "FAIL: gdal_contour"; exit 1; }

python3 -I - "$work" <<'EOF' || { echo "FAIL: ogr writes types.gdb and deletes rows"; exit 1; }
import sys
from pathlib import Path

from osgeo import ogr, osr

ogr.UseExceptions()
work = Path(sys.argv[1])
world = ogr.Open(str(work / "world.gdb"), update=1)
for layer_name, first, last in [("countries", 5, 7), ("provinces", 1025, 2048)]:
    layer = world.GetLayerByName(layer_name)
    for fid in range(first, last + 1):
        layer.DeleteFeature(fid)
world = None

def write_types(layer):
    fields = [("id", ogr.OFTInteger, ogr.OFSTNone), ("small", ogr.OFTInteger, ogr.OFSTInt16),
              ("big", ogr.OFTInteger64, ogr.OFSTNone), ("single", ogr.OFTReal, ogr.OFSTFloat32),
              ("double", ogr.OFTReal, ogr.OFSTNone), ("text", ogr.OFTString, ogr.OFSTNone),
              ("day", ogr.OFTDate, ogr.OFSTNone), ("clock", ogr.OFTTime, ogr.OFSTNone),
              ("moment", ogr.OFTDateTime, ogr.OFSTNone), ("blob", ogr.OFTBinary, ogr.OFSTNone)]
    for name, kind, subtype in fields:
        definition = ogr.FieldDefn(name, kind)
        definition.SetSubType(subtype)
        layer.CreateField(definition)
    for index in range(3000):
        feature = ogr.Feature(layer.GetLayerDefn())
        feature.SetField("id", index)
        if index % 7:
            feature.SetField("small", index % 30000 - 15000)
            feature.SetField("big", index * 3_000_000_007 - 2**62)
            feature.SetField("single", index / 8 - 100)
            feature.SetField("double", index * 1.0000001 - 1500.25)
            feature.SetField("text", f"row {index} ünïcødé ✓")
            feature.SetField("day", 1900 + index % 200, 1 + index % 12, 1 + index % 28, 0, 0, 0, 0)
            feature.SetField("clock", 0, 0, 0, index % 24, index % 60, index % 60, 0)
            feature.SetField("moment", 1950 + index % 100, 1 + index % 12, 1 + index % 28, index % 24, index % 60,
                             index % 60, 0)
            feature.SetFieldBinaryFromHexString("blob", f"{index:08x}")
        points = ogr.Geometry(ogr.wkbMultiPoint)
        for part in range(1 + index % 3):
            point = ogr.Geometry(ogr.wkbPoint)
            point.AddPoint_2D(-179.5 + (index * 0.11 + part) % 359, -89 + (index * 0.07 + part) % 178)
            points.AddGeometry(point)
        feature.SetGeometry(points)
        layer.CreateFeature(feature)


dataset = ogr.GetDriverByName("OpenFileGDB").CreateDataSource(str(work / "types.gdb"))
reference = osr.SpatialReference()
reference.ImportFromEPSG(4326)
# gdal writes int64, date and time fields only for arcgis pro 3.2 and later
for layer_name, options in [("types", []), ("types_pro", ["TARGET_ARCGIS_VERSION=ARCGIS_PRO_3_2_OR_LATER"]),
                            ("types_utf16", ["CONFIGURATION_KEYWORD=TEXT_UTF16"]),
                            ("types_256tb", ["CONFIGURATION_KEYWORD=MAX_FILE_SIZE_256TB"])]:
    write_types(dataset.CreateLayer(layer_name, reference, ogr.wkbMultiPoint, options))
dataset = None

# features written at object ids with gaps of whole 1024 row blocks get a .gdbtablx block bitmap
dataset = ogr.GetDriverByName("OpenFileGDB").CreateDataSource(str(work / "sparse.gdb"))
layer = dataset.CreateLayer("sparse", reference, ogr.wkbPoint)
layer.CreateField(ogr.FieldDefn("n", ogr.OFTInteger))
for fid in [*range(1, 11), *range(20 * 1024 + 1, 20 * 1024 + 11), 25 * 1024 + 5]:
    feature = ogr.Feature(layer.GetLayerDefn())
    feature.SetFID(fid)
    feature.SetField("n", fid)
    feature.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT ({fid % 360 - 180} {fid % 170 - 85})"))
    layer.CreateFeature(feature)
dataset = None
EOF

layers=(
  "countries|$world|NAME"
  "centroids|$world|NAME"
  "provinces|$world|adm1_code"
  "europe_utm|$work/utm.gdb|NAME"
  "contours|$work/contours.gdb|ID"
  "types|$work/types.gdb|id"
  "types_pro|$work/types.gdb|id"
  "types_utf16|$work/types.gdb|id"
  "types_256tb|$work/types.gdb|id"
  "sparse|$work/sparse.gdb|n"
)
: >"$work/layers.toml"
for entry in "${layers[@]}"; do
  IFS='|' read -r layer gdb _ <<<"$entry"
  printf '[[layer]]\nname = "%s"\nsource = { kind = "filegdb", path = "%s", layer = "%s" }\n\n' "$layer" "$gdb" "$layer" \
    >>"$work/layers.toml"
done

read -r utm_bbox < <(python3 -I -c '
import sys
from osgeo import ogr
ogr.UseExceptions()
dataset = ogr.Open(sys.argv[1])
west, east, south, north = dataset.GetLayer().GetExtent()
print(f"{west - 1000!r},{south - 1000!r},{east + 1000!r},{north + 1000!r}")
' "$work/utm.gdb")
for entry in "${layers[@]}"; do
  IFS='|' read -r layer _ _ <<<"$entry"
  case $layer in
    europe_utm) area=("--bbox=$utm_bbox" --crs EPSG:32632 --resolution 1) ;;
    contours) area=(--bbox=6.9,45.9,8.1,47.1 --crs EPSG:4326 --resolution 0.00001) ;;
    *) area=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001) ;;
  esac
  "$geoplumb" run "$work/layers.toml" "$layer" "${area[@]}" -o "$work/$layer.read.gpkg" >"$work/$layer.log" 2>&1 \
    || { cat "$work/$layer.log"; echo "FAIL: run $layer"; exit 1; }
done
for gdb in world utm contours types sparse; do
  "$geoplumb" info "$work/$gdb.gdb" >"$work/$gdb.info" 2>&1 || { cat "$work/$gdb.info"; echo "FAIL: geoplumb info $gdb.gdb"; exit 1; }
  ogrinfo -so -al -json "$work/$gdb.gdb" >"$work/$gdb.ogrinfo" || { echo "FAIL: ogrinfo $gdb.gdb"; exit 1; }
done

python3 -I - "$work" "${layers[@]}" <<'EOF'
import datetime
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work = Path(sys.argv[1])
layers = [entry.split("|") for entry in sys.argv[2:]]
failures = []


def epsg(layer):
    reference = layer.GetSpatialRef()
    return reference.GetAuthorityCode(None) if reference else None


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
    if theirs.GetDimension() == 0:
        ours_points = sorted((x, y) for x, y, *_ in vertices(ours))
        theirs_points = sorted((x, y) for x, y, *_ in vertices(theirs))
        if len(ours_points) != len(theirs_points):
            return float("inf")
        return max(abs(a - b) for p, q in zip(ours_points, theirs_points) for a, b in zip(p, q))
    length = theirs.Length()
    worst = abs(ours.Length() - length) / length
    # geoplumb's line keeps every source vertex and adds the points where tile edges cut it
    our_vertices = {(x, y) for x, y, *_ in vertices(ours)}
    for x, y, *_ in vertices(theirs):
        if (x, y) not in our_vertices:
            worst = max(worst, ours.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
    return worst


def their_value(feature, index, kind):
    if not feature.IsFieldSetAndNotNull(index):
        return None
    if kind in (ogr.OFTDate, ogr.OFTTime, ogr.OFTDateTime):
        # gdal's OpenFileGDB keeps fractions of a second, from float rounding, that geoplumb rounds away
        year, month, day, hour, minute, second, zone = feature.GetFieldAsDateTime(index)
        moment = datetime.datetime(max(year, 1), max(month, 1), max(day, 1), hour, minute)
        moment += datetime.timedelta(seconds=round(second))
        text = {ogr.OFTDate: f"{moment:%Y-%m-%d}", ogr.OFTTime: f"{moment:%H:%M:%S}",
                ogr.OFTDateTime: f"{moment:%Y-%m-%dT%H:%M:%S}"}[kind]
        # ogr time zone flags above 100 count quarter hours east of utc
        if zone > 1:
            offset = (zone - 100) * 15
            text += f"{'-' if offset < 0 else '+'}{abs(offset) // 60:02d}:{abs(offset) % 60:02d}"
        return text
    return feature.GetField(index)


for layer_name, gdb, key in layers:
    before = len(failures)
    theirs_dataset = ogr.Open(gdb)
    theirs = theirs_dataset.GetLayerByName(layer_name)
    ours_dataset = ogr.Open(str(work / f"{layer_name}.read.gpkg"))
    ours = ours_dataset.GetLayer(0)
    if epsg(ours) != epsg(theirs):
        failures.append(f"{layer_name}: epsg {epsg(ours)}, ogr {epsg(theirs)}")
    definition = theirs.GetLayerDefn()
    their_fields = {definition.GetFieldDefn(i).GetName(): (i, definition.GetFieldDefn(i).GetType())
                    for i in range(definition.GetFieldCount())
                    if definition.GetFieldDefn(i).GetType() != ogr.OFTBinary}
    our_definition = ours.GetLayerDefn()
    our_fields = {our_definition.GetFieldDefn(i).GetName() for i in range(our_definition.GetFieldCount())}
    if our_fields != set(their_fields):
        failures.append(f"{layer_name}: fields {sorted(our_fields)}, ogr {sorted(their_fields)}")
    theirs_by_key = {feature.GetField(key): feature.Clone() for feature in theirs}
    ours_by_key = {feature.GetField(key): feature.Clone() for feature in ours}
    if len(theirs_by_key) != theirs.GetFeatureCount():
        failures.append(f"{layer_name}: key {key} is not unique in ogr's read")
    missing = sorted(set(theirs_by_key) - set(ours_by_key))
    extra = sorted(set(ours_by_key) - set(theirs_by_key))
    if missing or extra:
        failures.append(f"{layer_name}: missing {missing[:5]}, extra {extra[:5]}")
    worst = 0.0
    nulls = 0
    for value in sorted(set(ours_by_key) & set(theirs_by_key), key=str):
        ours_feature, theirs_feature = ours_by_key[value], theirs_by_key[value]
        for field, (index, kind) in their_fields.items():
            if field not in our_fields:
                continue
            expected = their_value(theirs_feature, index, kind)
            got = ours_feature.GetField(field) if ours_feature.IsFieldSetAndNotNull(field) else None
            nulls += expected is None
            if got != expected:
                failures.append(f"{layer_name} {value} {field}: geoplumb {got!r}, ogr {expected!r}")
        difference = geometry_difference(ours_feature.GetGeometryRef(), theirs_feature.GetGeometryRef())
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"{layer_name} {value}: geometry differs by {difference:.3g}")
    print(f"RESULT read {layer_name}: geoplumb {len(ours_by_key)} features against ogr {len(theirs_by_key)}, "
          f"{len(their_fields)} fields with {nulls} nulls, largest geometry difference {worst:.3g} "
          f"{'PASS' if len(failures) == before else 'FAIL'}")


def geoplumb_layers(text):
    parsed = {}
    for block in text.strip().split("\n\n"):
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


for gdb in ["world", "utm", "contours", "types", "sparse"]:
    mine = geoplumb_layers((work / f"{gdb}.info").read_text())
    ogrs = {layer["name"]: layer for layer in json.loads((work / f"{gdb}.ogrinfo").read_text())["layers"]}
    if sorted(mine) != sorted(ogrs):
        failures.append(f"info {gdb}.gdb: layers {sorted(mine)}, ogrinfo {sorted(ogrs)}")
    for name in sorted(set(mine) & set(ogrs)):
        before = len(failures)
        layer, theirs = mine[name], ogrs[name]
        geometry_field = theirs["geometryFields"][0]
        if int(layer["features"]) != theirs["featureCount"]:
            failures.append(f"info {name}: {layer['features']} features, ogrinfo {theirs['featureCount']}")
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
        if layer["fields"] != ogr_fields:
            failures.append(f"info {name}: fields {layer['fields']}, ogrinfo {ogr_fields}")
        print(f"RESULT info {gdb}.gdb {name}: {layer['features']} features, {layer['geometry']}, {layer['crs']}, "
              f"{len(layer['fields'])} fields, largest extent difference {worst_extent:.3g} "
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
