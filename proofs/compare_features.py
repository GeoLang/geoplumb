# usage: compare_features.py <label> <geoplumb's dataset> <layer> <ogr2ogr's dataset> <layer> <key field> [--any-winding]
# compares two vector layers read by OGR, features matched by the key field, and prints a RESULT line and FAIL lines.
# thresholds: the same crs by OGR's IsSame, the same field names and OGR types, the same keys, every value equal, json
# fields equal as json, the same geometry type but for a part count of one, polygons with a symmetric difference under
# 1e-9 of the area and, without --any-winding, rings wound the same way, lines with a length within 1e-9 and every
# vertex of either within 1e-9 of the longer side of the extent from the other, points within 1e-9 of their largest
# coordinate
import json
import sys

from osgeo import ogr

ogr.UseExceptions()
label, ours_path, ours_layer, theirs_path, theirs_layer, key, *options = sys.argv[1:]
any_winding = "--any-winding" in options
TOLERANCE = 1e-9
failures = []


def fields(layer):
    definition = layer.GetLayerDefn()
    described = {}
    for index in range(definition.GetFieldCount()):
        field = definition.GetFieldDefn(index)
        kind = field.GetFieldTypeName(field.GetType())
        if field.GetSubType() != ogr.OFSTNone:
            kind += f"({ogr.GetFieldSubTypeName(field.GetSubType())})"
        described[field.GetName()] = kind
    return described


def value(feature, name, kind):
    if feature.IsFieldNull(name) or not feature.IsFieldSet(name):
        return None
    if kind == "String(JSON)":
        return json.loads(feature.GetFieldAsString(name))
    return feature.GetField(name)


def rings(geometry):
    if geometry.GetGeometryName() == "LINEARRING":
        return [geometry]
    return [ring for index in range(geometry.GetGeometryCount()) for ring in rings(geometry.GetGeometryRef(index))]


def windings(geometry):
    # winding of the outer rings and of the holes, each once
    outer, holes = set(), set()
    polygons = [geometry] if geometry.GetGeometryName() == "POLYGON" else [
        geometry.GetGeometryRef(index) for index in range(geometry.GetGeometryCount())]
    for polygon in polygons:
        for index, ring in enumerate(rings(polygon)):
            (holes if index else outer).add(ring.IsClockwise())
    return outer, holes


def vertices(line):
    if line.GetGeometryCount():
        return [point for index in range(line.GetGeometryCount()) for point in vertices(line.GetGeometryRef(index))]
    return line.GetPoints()


def farthest_vertex(line, other):
    def distance(x, y):
        point = ogr.Geometry(ogr.wkbPoint)
        point.AddPoint_2D(x, y)
        return point.Distance(other)
    return max(distance(x, y) for x, y, *_ in vertices(line))


def geometry_difference(a, b):
    west, east, south, north = b.GetEnvelope()
    if b.GetDimension() == 2:
        return a.SymDifference(b).GetArea() / b.GetArea()
    if b.GetDimension() == 1:
        side = max(east - west, north - south)
        return max(abs(a.Length() - b.Length()) / b.Length(), farthest_vertex(a, b) / side, farthest_vertex(b, a) / side)
    size = max(abs(value) for value in (west, east, south, north))
    return max(abs(x - y) for x, y in zip(a.GetEnvelope(), b.GetEnvelope())) / size


ours_dataset, theirs_dataset = ogr.Open(ours_path), ogr.Open(theirs_path)
ours, theirs = ours_dataset.GetLayerByName(ours_layer), theirs_dataset.GetLayerByName(theirs_layer)
if not ours.GetSpatialRef().IsSame(theirs.GetSpatialRef()):
    failures.append(f"crs {ours.GetSpatialRef().GetName()}, ogr2ogr {theirs.GetSpatialRef().GetName()}")
ours_fields, theirs_fields = fields(ours), fields(theirs)
if ours_fields != theirs_fields:
    differing = {name: (ours_fields.get(name), theirs_fields.get(name))
                 for name in set(ours_fields) | set(theirs_fields) if ours_fields.get(name) != theirs_fields.get(name)}
    failures.append(f"fields differ, as (geoplumb, ogr2ogr): {differing}")
ours_by_key = {feature.GetField(key): feature for feature in ours}
theirs_by_key = {feature.GetField(key): feature for feature in theirs}
if len(ours_by_key) != ours.GetFeatureCount() or len(theirs_by_key) != theirs.GetFeatureCount():
    failures.append(f"{key} is not unique")
if set(ours_by_key) != set(theirs_by_key):
    failures.append(f"missing {list(set(theirs_by_key) - set(ours_by_key))[:5]}, "
                    f"extra {list(set(ours_by_key) - set(theirs_by_key))[:5]}")
compared, worst = 0, 0.0
for feature_key in set(ours_by_key) & set(theirs_by_key):
    a, b = ours_by_key[feature_key], theirs_by_key[feature_key]
    for name in set(ours_fields) & set(theirs_fields):
        compared += 1
        x, y = value(a, name, ours_fields[name]), value(b, name, theirs_fields[name])
        if x != y:
            failures.append(f"{feature_key} {name}: geoplumb {x!r}, ogr2ogr {y!r}")
    x, y = a.GetGeometryRef(), b.GetGeometryRef()
    if x.GetGeometryName().removeprefix("MULTI") != y.GetGeometryName().removeprefix("MULTI"):
        failures.append(f"{feature_key}: {x.GetGeometryName()}, ogr2ogr {y.GetGeometryName()}")
        continue
    if y.GetDimension() == 2 and not any_winding:
        (outer, holes), (theirs_outer, theirs_holes) = windings(x), windings(y)
        # a ring that touches itself at a point can be a hole in one polygon and part of the outer ring in the other
        if outer != theirs_outer or (holes and theirs_holes and holes != theirs_holes):
            failures.append(f"{feature_key}: rings wind as {windings(x)}, ogr2ogr {windings(y)}")
    difference = geometry_difference(x, y)
    worst = max(worst, difference)
    if difference >= TOLERANCE:
        failures.append(f"{feature_key}: geometry differs by {difference:.3g}")
print(f"RESULT {label}: {len(ours_by_key)} features against ogr2ogr's {len(theirs_by_key)}, {len(theirs_fields)} fields, "
      f"{compared} values, largest geometry difference {worst:.3g} {'FAIL' if failures else 'PASS'}")
for failure in failures[:20]:
    print(f"FAIL: {label}: {failure}")
sys.exit(3 if failures else 0)
