#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/sqlite.sh
# writes sqlite databases from natural earth with OGR's python bindings: ogr style with wkb and with wkt geometry,
# spatialite with plain and with compressed geometry, a deflated text column and a STRICT database, holding
# 1:110m countries, 1:10m province outlines as multilines with z, country centroids, a layer of every field type
# OGR's SQLite driver writes, countries near the alps in utm 32n and a spatialite view; and by hand with python's
# sqlite3: values stored in another class than their column declares, json list columns holding json, ogr's
# (count:items) text and neither, spatialite blobs in a column declared wkb, wkb in a column of no declared format, a
# blob that decodes as neither, fgf geometry of every type, two geometry columns in one table, and a plain database
# with no geometry_columns, a view, a WITHOUT ROWID table and a column declared BLOB_POINT_XY_4326.
# thresholds, fixed before the first run:
# read: geoplumb run of each geometry layer to a .gpkg holds every feature OGR's SQLite driver reads with a geometry,
# matched by key, every field but binary ones equal, datetimes as iso 8601 text, polygons with a symmetric difference
# under 1e-9 of their area, lines with a length within 1e-9 of OGR's and every OGR vertex within 1e-9 of geoplumb's
# line, points equal, z and m left out;
# fids: compare_fids.py passes on every read and on tables with deleted rows, a null geometry, keys that fall and no row id,
# inputs added after the first run;
# info: geoplumb info on every database names the layers ogrinfo -so -al -json does in its order, each with the same
# feature count, type of the first geometry column, epsg code, field names and types, and an extent within 1e-9 of
# ogrinfo's, or within float32 rounding in a spatialite database, where ogrinfo reads the spatial index
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces"

python3 -I - "$work" "$countries" "$provinces" <<'EOF' || { echo "FAIL: writing the sqlite inputs"; exit 1; }
import sqlite3
import struct
import sys
from pathlib import Path

from osgeo import ogr, osr

ogr.UseExceptions()
osr.UseExceptions()
work, countries_path, provinces_path = Path(sys.argv[1]), sys.argv[2], sys.argv[3]
driver = ogr.GetDriverByName("SQLite")


def reference(code):
    crs = osr.SpatialReference()
    crs.ImportFromEPSG(code)
    crs.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    return crs


wgs84, utm = reference(4326), reference(32632)
countries = ogr.Open(countries_path)
provinces = ogr.Open(provinces_path)


def polygons(geometry):
    if geometry.GetGeometryType() == ogr.wkbPolygon:
        return [geometry]
    return [geometry.GetGeometryRef(index) for index in range(geometry.GetGeometryCount())]


outlines = []
for index, feature in enumerate(provinces.GetLayer()):
    if index % 25:
        continue
    lines = ogr.Geometry(ogr.wkbMultiLineString25D)
    for polygon in polygons(feature.GetGeometryRef()):
        line = ogr.Geometry(ogr.wkbLineString25D)
        for step, point in enumerate(polygon.GetGeometryRef(0).GetPoints()):
            line.AddPoint(point[0], point[1], step * 1.5)
        lines.AddGeometry(line)
    outlines.append((len(outlines) + 1, feature.GetField("name"), lines))

centroids = [(index + 1, feature.GetField("NAME"), feature.GetGeometryRef().Centroid())
             for index, feature in enumerate(countries.GetLayer())]

to_utm = osr.CoordinateTransformation(wgs84, utm)
alps = []
for feature in countries.GetLayer():
    if feature.GetField("NAME") in {"Switzerland", "Austria", "Italy", "France", "Germany", "Slovenia"}:
        geometry = feature.GetGeometryRef().Clone()
        geometry.Transform(to_utm)
        alps.append((feature.GetField("NE_ID"), feature.GetField("NAME"), geometry))

field_types = [
    ("key", ogr.OFTInteger, ogr.OFSTNone),
    ("count", ogr.OFTInteger, ogr.OFSTNone),
    ("big", ogr.OFTInteger64, ogr.OFSTNone),
    ("ratio", ogr.OFTReal, ogr.OFSTNone),
    ("single", ogr.OFTReal, ogr.OFSTFloat32),
    ("small", ogr.OFTInteger, ogr.OFSTInt16),
    ("flag", ogr.OFTInteger, ogr.OFSTBoolean),
    ("label", ogr.OFTString, ogr.OFSTNone),
    ("day", ogr.OFTDate, ogr.OFSTNone),
    ("clock", ogr.OFTTime, ogr.OFSTNone),
    ("moment", ogr.OFTDateTime, ogr.OFSTNone),
    ("payload", ogr.OFTBinary, ogr.OFSTNone),
    ("ints", ogr.OFTIntegerList, ogr.OFSTNone),
    ("bigs", ogr.OFTInteger64List, ogr.OFSTNone),
    ("reals", ogr.OFTRealList, ogr.OFSTNone),
    ("names", ogr.OFTStringList, ogr.OFSTNone),
]
list_setters = {"ints": "SetFieldIntegerList", "bigs": "SetFieldInteger64List", "reals": "SetFieldDoubleList",
                "names": "SetFieldStringList"}


def field_values(index):
    if index % 7 == 3:
        return {"key": index + 1}
    return {
        "key": index + 1,
        "count": (index - 80) * 1_000_003,
        "big": (index - 80) * 123_456_789_013,
        "ratio": index / 7.0,
        "single": index * 0.25,
        "small": index - 100,
        "flag": index % 2,
        "label": f"country {index} été",
        "day": (2000 + index % 30, index % 12 + 1, index % 28 + 1, 0, 0, 0, 0),
        "clock": (0, 0, 0, index % 24, index % 60, (index * 7) % 60, 0),
        "moment": (2020, index % 12 + 1, index % 28 + 1, index % 24, index % 60, (index * 7) % 60 + 0.125,
                   [0, 100, 108, 92][index % 4]),
        "payload": bytes([index % 256, 0, 255]),
        "ints": [index, -index, index % 5][: index % 4],
        "bigs": [index * 10_000_000_019, -1],
        "reals": [index / 3.0, 0.5],
        "names": [f"n{index}", "été", ""][: 1 + index % 3],
    }


def add_layer(dataset, name, geometry_type, crs, fields, rows, options=()):
    layer = dataset.CreateLayer(name, crs, geometry_type, list(options))
    for field_name, kind, subtype in fields:
        definition = ogr.FieldDefn(field_name, kind)
        definition.SetSubType(subtype)
        layer.CreateField(definition)
    for values, geometry in rows:
        feature = ogr.Feature(layer.GetLayerDefn())
        for field_name, value in values.items():
            if field_name in {"day", "clock", "moment"}:
                feature.SetField(field_name, *value)
            elif field_name == "payload":
                feature.SetFieldBinaryFromHexString(field_name, value.hex())
            elif field_name in list_setters:
                getattr(feature, list_setters[field_name])(feature.GetFieldIndex(field_name), value)
            else:
                feature.SetField(field_name, value)
        feature.SetGeometry(geometry)
        layer.CreateFeature(feature)


def write(name, dataset_options, layer_options=(), compressed_layer_options=(), fields_options=(), with_fields=True,
          with_alps=False):
    dataset = driver.CreateDataSource(str(work / f"{name}.sqlite"), list(dataset_options))
    dataset.CopyLayer(countries.GetLayer(), "countries", list(layer_options) + list(compressed_layer_options))
    key_name = [("key", ogr.OFTInteger, ogr.OFSTNone), ("name", ogr.OFTString, ogr.OFSTNone)]
    add_layer(dataset, "lines_z", ogr.wkbMultiLineString25D, wgs84, key_name,
              [({"key": key, "name": province}, lines) for key, province, lines in outlines],
              list(layer_options) + list(compressed_layer_options))
    add_layer(dataset, "centroids", ogr.wkbPoint, wgs84, key_name,
              [({"key": key, "name": country}, point) for key, country, point in centroids], layer_options)
    if with_fields:
        add_layer(dataset, "fields", ogr.wkbPoint, wgs84, field_types,
                  [(field_values(index), point) for index, (_, _, point) in enumerate(centroids)],
                  list(layer_options) + list(fields_options))
    if with_alps:
        add_layer(dataset, "alps_utm", ogr.wkbMultiPolygon, utm,
                  [("key", ogr.OFTInteger, ogr.OFSTNone), ("name", ogr.OFTString, ogr.OFSTNone)],
                  [({"key": key, "name": country}, ogr.ForceToMultiPolygon(geometry)) for key, country, geometry in alps],
                  layer_options)
    dataset = None


write("ogr_wkb", [], fields_options=["COMPRESS_COLUMNS=label"])
write("ogr_wkt", [], layer_options=["FORMAT=WKT"])
write("spatialite", ["SPATIALITE=YES"], with_alps=True)
write("spatialite_compressed", ["SPATIALITE=YES"], compressed_layer_options=["COMPRESS_GEOM=YES"], with_fields=False)
# gdal's STRICT tables check dates with LIKE '[0-9]...', which matches no text, so they stay null
strict = driver.CreateDataSource(str(work / "strict.sqlite"))
add_layer(strict, "fields", ogr.wkbPoint, wgs84, field_types,
          [({field: value for field, value in field_values(index).items() if field not in {"day", "clock", "moment"}},
            point) for index, (_, _, point) in enumerate(centroids)],
          ["STRICT=YES"])
strict = None

# a spatialite view over the countries, registered as SpatiaLite registers one
connection = sqlite3.connect(work / "spatialite.sqlite")
connection.executescript("""
    CREATE VIEW big_countries AS SELECT ogc_fid AS ogc_fid, ne_id, name, pop_est, GEOMETRY AS geometry
        FROM countries WHERE pop_est > 50000000;
    INSERT INTO views_geometry_columns (view_name, view_geometry, view_rowid, f_table_name, f_geometry_column, read_only)
        VALUES ('big_countries', 'geometry', 'ogc_fid', 'countries', 'geometry', 1);
""")
connection.commit()
spatialite_blobs = connection.execute("SELECT ne_id, GEOMETRY FROM countries ORDER BY ogc_fid").fetchall()
connection.close()


def wkb_point(x, y):
    return struct.pack("<BIdd", 1, 1, x, y)


def fgf_tuples(points, dimensions):
    # fgf follows x and y with z where bit 0 of the dimension word is set and m where bit 1 is
    extra = bin(dimensions).count("1")
    return struct.pack("<i", len(points)) + b"".join(struct.pack(f"<{2 + extra}d", x, y, *[7.0] * extra)
                                                     for x, y in points)


def fgf_point(x, y, dimensions=0):
    return struct.pack("<ii", 1, dimensions) + fgf_tuples([(x, y)], dimensions)[4:]


def fgf_line(points, dimensions=0):
    return struct.pack("<ii", 2, dimensions) + fgf_tuples(points, dimensions)


def fgf_polygon(rings, dimensions=0):
    return struct.pack("<iii", 3, dimensions, len(rings)) + b"".join(fgf_tuples(ring, dimensions) for ring in rings)


def fgf_collection(kind, members):
    return struct.pack("<ii", kind, len(members)) + b"".join(members)


def square_ring(x, y, side):
    return [(x, y), (x + side, y), (x + side, y + side), (x, y + side), (x, y)]


def fgf_shape(index, x, y):
    shapes = [
        lambda: fgf_point(x, y, 1),
        lambda: fgf_line([(x, y), (x + 1, y + 0.5), (x + 2, y - 0.25)]),
        lambda: fgf_polygon([square_ring(x - 1, y - 1, 2), square_ring(x - 0.5, y - 0.5, 0.5)], 2),
        lambda: fgf_collection(6, [fgf_polygon([square_ring(x, y, 1)], 3), fgf_polygon([square_ring(x + 2, y, 1)])]),
        lambda: fgf_collection(7, [struct.pack("<i", 0), fgf_point(x, y), fgf_line([(x, y), (x + 1, y + 1)])]),
        lambda: fgf_collection(4, [fgf_point(x, y), fgf_point(x + 0.5, y + 0.5, 3)]),
    ]
    return shapes[index % len(shapes)]()


connection = sqlite3.connect(work / "handmade.sqlite")
connection.executescript("""
    CREATE TABLE spatial_ref_sys (srid INTEGER UNIQUE, auth_name TEXT, auth_srid TEXT, srtext TEXT);
    CREATE TABLE geometry_columns (f_table_name VARCHAR, f_geometry_column VARCHAR, geometry_type INTEGER,
        coord_dimension INTEGER, srid INTEGER, geometry_format VARCHAR);
    CREATE TABLE mixed (ogc_fid INTEGER PRIMARY KEY, key INTEGER, count INTEGER, big BIGINT, ratio REAL,
        label TEXT, flag BOOLEAN, small INTEGER_INT16, day DATE, moment DATETIME, clock TIME, undeclared,
        ints JSONINTEGERLIST, bigs JSONINTEGER64LIST, reals JSONREALLIST, names JSONSTRINGLIST, GEOMETRY BLOB);
    CREATE TABLE fgf_shapes (ogc_fid INTEGER PRIMARY KEY, key INTEGER, GEOMETRY BLOB);
    CREATE TABLE sniffed (ogc_fid INTEGER PRIMARY KEY, key INTEGER, GEOMETRY BLOB);
    CREATE TABLE unformatted (ogc_fid INTEGER PRIMARY KEY, key INTEGER, GEOMETRY BLOB);
    CREATE TABLE twice (ogc_fid INTEGER PRIMARY KEY, key INTEGER, outline TEXT, centre TEXT);
    INSERT INTO geometry_columns VALUES ('mixed', 'geometry', 1, 2, 4326, 'WKB');
    INSERT INTO geometry_columns VALUES ('sniffed', 'geometry', 0, 2, 4326, 'WKB');
    INSERT INTO geometry_columns VALUES ('unformatted', 'geometry', 0, 2, 4326, NULL);
    INSERT INTO geometry_columns VALUES ('twice', 'outline', 3, 2, 4326, 'WKT');
    INSERT INTO geometry_columns VALUES ('twice', 'centre', 1, 2, 4326, 'WKT');
    INSERT INTO geometry_columns VALUES ('fgf_shapes', 'geometry', 0, 2, 4326, 'FGF');
""")
connection.execute("INSERT INTO spatial_ref_sys VALUES (4326, 'EPSG', '4326', ?)", (wgs84.ExportToWkt(),))
mixed_rows = [
    (1, 7, 12, 1.5, "plain", 1, 7, "2024-02-03", "2024-02-03 04:05:06", "12:34:56", 1),
    (2, "12abc", "123", "2.5x", 3.25, "yes", 40000, 2460000.5, "2024-02-03T04:05:06.789Z", "01:02", "text"),
    (3, 3.7, 4.9, 7, 42, "off", -5, 5, 2460000.25, 3.5, 2.5),
    (4, 5_000_000_000, -9_000_000_000_000_000_000, "-1e3", b"ABC", 2, "17", "2024/13/45", "not a date", None, None),
    (5, None, None, None, None, "maybe", None, None, "2024-02-03 04:05", None, b"\x01"),
    (6, "-7", "", "", "", "0", "", "", "", "", ""),
]
for index, values in enumerate(mixed_rows):
    connection.execute("INSERT INTO mixed (key, count, big, ratio, label, flag, small, day, moment, clock, undeclared, "
                       "GEOMETRY) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                       values + (wkb_point(index * 10.0, index * -5.0),))
list_rows = [
    (1, "[1,2,3]", "[5000000000,-1]", "[1.5,2]", '["a","b"]'),
    (2, '[1, "2", null, 3.7, true]', "(2:4,5)", "(2:1.5,2.5)", '[1, null, "x", 2.5, true]'),
    (3, "[]", "[]", "[]", "[]"),
    (4, "(3:1,2)", "junk", "(1:7)", "(2:a,b)"),
    (5, 7, 3.5, b"[1]", "plain text"),
    (6, "(0:)", "(0:)", "(0:)", "(0:)"),
]
connection.executemany("UPDATE mixed SET ints = ?, bigs = ?, reals = ?, names = ? WHERE key = ?",
                       [values[1:] + values[:1] for values in list_rows])
connection.execute("INSERT INTO mixed (key, GEOMETRY) VALUES (7, x'00010203')")
connection.execute("INSERT INTO mixed (key, GEOMETRY) VALUES (8, NULL)")
connection.executemany("INSERT INTO sniffed (key, GEOMETRY) VALUES (?, ?)", spatialite_blobs)
wkb = sqlite3.connect(work / "ogr_wkb.sqlite").execute("SELECT ne_id, GEOMETRY FROM countries").fetchall()
connection.executemany("INSERT INTO unformatted (key, GEOMETRY) VALUES (?, ?)", wkb)
for key, _, point in centroids:
    square = (f"POLYGON (({point.GetX() - 1} {point.GetY() - 1}, {point.GetX() + 1} {point.GetY() - 1}, "
              f"{point.GetX() + 1} {point.GetY() + 1}, {point.GetX() - 1} {point.GetY() + 1}, "
              f"{point.GetX() - 1} {point.GetY() - 1}))")
    connection.execute("INSERT INTO twice (key, outline, centre) VALUES (?, ?, ?)", (key, square, point.ExportToWkt()))
connection.executemany("INSERT INTO fgf_shapes (key, GEOMETRY) VALUES (?, ?)",
                       [(key, fgf_shape(key, point.GetX(), point.GetY())) for key, _, point in centroids])
connection.commit()
connection.close()

connection = sqlite3.connect(work / "plain.db")
connection.executescript("""
    CREATE TABLE zones (id INTEGER PRIMARY KEY, code SMALLINT, area DOUBLE PRECISION, label VARCHAR(20),
        opened TIMESTAMP, flag INTEGER_BOOLEAN, ratio FLOAT_FLOAT32, notes CLOB, raw BLOB, loose);
    CREATE TABLE codes (code TEXT PRIMARY KEY, total BIGINT) WITHOUT ROWID;
    CREATE TABLE "Mixed Case" (value NUMERIC);
    CREATE TABLE shapes (id INTEGER PRIMARY KEY, key INTEGER, shape BLOB_POINT_XY_4326);
    CREATE VIEW open_zones AS SELECT id, label, opened FROM zones WHERE flag;
    INSERT INTO zones VALUES (1, 4, 2.5, 'north', '2024-01-02 03:04:05', 1, 0.5, 'n', x'00', 4000000000);
    INSERT INTO zones VALUES (2, 9, 3, 'south', 2460000.5, 0, 1.25, NULL, NULL, 'x');
    INSERT INTO codes VALUES ('a', 9), ('b', 10);
    INSERT INTO "Mixed Case" VALUES (1.5);
""")
connection.executemany("INSERT INTO shapes (key, shape) VALUES (?, ?)",
                       [(key, wkb_point(point.GetX(), point.GetY())) for key, _, point in centroids])
connection.commit()
connection.close()

connection = sqlite3.connect(work / "fids.db")
connection.executescript("""
    CREATE TABLE gaps (key INTEGER, shape BLOB_POINT_XY_4326);
    CREATE TABLE keyed (id INTEGER PRIMARY KEY, key INTEGER, shape BLOB_POINT_XY_4326);
    CREATE TABLE without_rowid (name TEXT PRIMARY KEY, key INTEGER, shape BLOB_POINT_XY_4326) WITHOUT ROWID;
""")
for index in range(12):
    shape = wkb_point(index, index / 2) if index != 4 else None
    connection.execute("INSERT INTO gaps VALUES (?, ?)", (index, shape))
    connection.execute("INSERT INTO keyed VALUES (?, ?, ?)", (900 - 70 * index, index, shape))
    connection.execute("INSERT INTO without_rowid VALUES (?, ?, ?)", (f"n{index * 7 % 12:02d}", index, shape))
connection.execute("DELETE FROM gaps WHERE key IN (0, 1, 6)")
connection.commit()
connection.close()

with open(work / "runs.txt", "w") as runs:
    for database, layers in [
        ("ogr_wkb", ["countries", "lines_z", "centroids", "fields"]),
        ("ogr_wkt", ["countries", "lines_z", "centroids", "fields"]),
        ("spatialite", ["countries", "lines_z", "centroids", "fields", "big_countries"]),
        ("spatialite_compressed", ["countries", "lines_z", "centroids"]),
        ("strict", ["fields"]),
        ("handmade", ["mixed", "sniffed", "unformatted", "twice", "fgf_shapes"]),
    ]:
        for layer in layers:
            print(f"{database}|{database}.sqlite|{layer}|EPSG:4326|", file=runs)
    print("spatialite|spatialite.sqlite|alps_utm|EPSG:32632|", file=runs)
    # gdal gives a column declared BLOB_POINT_XY_4326 no crs, so the layer names one
    print("plain|plain.db|shapes|EPSG:4326|4326", file=runs)
    for layer in ["gaps", "keyed", "without_rowid"]:
        print(f"fids|fids.db|{layer}|EPSG:4326|4326", file=runs)
EOF

databases=(ogr_wkb ogr_wkt spatialite spatialite_compressed strict handmade)
{
  while IFS='|' read -r database file layer _ source_crs; do
    printf '[[layer]]\nname = "%s-%s"\nsource = { kind = "sqlite", path = "%s", layer = "%s"%s }\n\n' \
      "$database" "$layer" "$work/$file" "$layer" "${source_crs:+, crs = $source_crs}"
  done <"$work/runs.txt"
} >"$work/layers.toml"

read -r utm_bbox < <(python3 -I -c '
import sys
from osgeo import ogr
ogr.UseExceptions()
dataset = ogr.Open(sys.argv[1])
west, east, south, north = dataset.GetLayerByName("alps_utm").GetExtent()
print(f"{west - 1000!r},{south - 1000!r},{east + 1000!r},{north + 1000!r}")
' "$work/spatialite.sqlite")
while IFS='|' read -r database file layer crs _; do
  case $crs in
    # compressed spatialite rings decode a float delta below -90 on antarctica's edge
    EPSG:4326) window=(--bbox=-181,-91,181,91 --resolution 0.00001) ;;
    *) window=("--bbox=$utm_bbox" --resolution 1) ;;
  esac
  "$geoplumb" run "$work/layers.toml" "$database-$layer" "${window[@]}" --crs "$crs" -o "$work/$database-$layer.gpkg" \
    >"$work/$database-$layer.log" 2>&1 || { cat "$work/$database-$layer.log"; echo "FAIL: run $database-$layer"; exit 1; }
  compare_fids "$database $layer" "$work/$database-$layer.gpkg" "$work/$file" "$layer"
done <"$work/runs.txt"
for database in "${databases[@]}" plain; do
  file=$work/$database.sqlite
  [ "$database" = plain ] && file=$work/plain.db
  "$geoplumb" info "$file" >"$work/$database.info" 2>&1 || { cat "$work/$database.info"; echo "FAIL: info $database"; exit 1; }
  ogrinfo -so -al -json "$file" >"$work/$database.ogrinfo" 2>/dev/null || { echo "FAIL: ogrinfo $database"; exit 1; }
done

python3 -I - "$work" "${databases[@]}" <<'EOF'
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work, databases = Path(sys.argv[1]), sys.argv[2:]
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
        return ours.SymDifference(theirs).GetArea() / theirs.GetArea()
    if dimension == 1:
        length = theirs.Length()
        worst = abs(ours.Length() - length) / length
        # geoplumb's line keeps every source vertex and adds the points where tile edges cut it
        our_vertices = {(x, y) for x, y, *_ in vertices(ours)}
        for x, y, *_ in vertices(theirs):
            if (x, y) not in our_vertices:
                worst = max(worst, ours.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
        return worst
    same_points = sorted(vertices(ours)) == sorted(vertices(theirs))
    return 0.0 if same_points else float("inf")


def ogr_value(feature, index):
    if not feature.IsFieldSetAndNotNull(index):
        return None
    kind = feature.GetFieldDefnRef(index).GetType()
    if kind == ogr.OFTDateTime:
        return feature.GetFieldAsISO8601DateTime(index)
    if kind == ogr.OFTDate:
        return feature.GetFieldAsString(index).replace("/", "-")
    list_getters = {ogr.OFTStringList: feature.GetFieldAsStringList, ogr.OFTIntegerList: feature.GetFieldAsIntegerList,
                    ogr.OFTInteger64List: feature.GetFieldAsInteger64List, ogr.OFTRealList: feature.GetFieldAsDoubleList}
    if kind in list_getters:
        # geoplumb writes a list to the geopackage as compact json text. gdal's python bindings give None for an
        # empty string list, which ogrinfo prints as (0:)
        return json.dumps(list_getters[kind](index) or [], separators=(",", ":"), ensure_ascii=False)
    return feature.GetField(index)


def values(feature):
    return {feature.GetFieldDefnRef(index).GetName(): ogr_value(feature, index)
            for index in range(feature.GetFieldCount())
            if feature.GetFieldDefnRef(index).GetType() != ogr.OFTBinary}


def key_of(feature):
    for field in ("key", "ne_id"):
        if feature.GetFieldIndex(field) >= 0:
            return str(feature.GetField(field))
    raise KeyError("no key field")


def compare(name, ours_path, file, layer):
    before = len(failures)
    ours_dataset = ogr.Open(str(ours_path))
    ours = {key_of(feature): feature.Clone() for feature in ours_dataset.GetLayer(0)}
    theirs = {}
    # gdal looks up the srid of a column declared BLOB_POINT_XY_4326 in a database with no spatial_ref_sys, an error
    # ogrinfo reports and reads on
    with ogr.ExceptionMgr(useExceptions=False):
        theirs_dataset = ogr.Open(str(work / file))
        for feature in theirs_dataset.GetLayerByName(layer):
            geometry = feature.GetGeometryRef()
            if geometry is not None and not geometry.IsEmpty():
                theirs[key_of(feature)] = feature.Clone()
    if sorted(ours) != sorted(theirs):
        failures.append(f"{name}: {len(ours)} features, ogr {len(theirs)}, "
                        f"missing {sorted(set(theirs) - set(ours))[:5]}, extra {sorted(set(ours) - set(theirs))[:5]}")
    worst = 0.0
    for key in sorted(set(ours) & set(theirs)):
        ours_values, theirs_values = values(ours[key]), values(theirs[key])
        for field, value in theirs_values.items():
            if ours_values.get(field) != value:
                failures.append(f"{name} {key} {field}: geoplumb {ours_values.get(field)!r}, ogr {value!r}")
        difference = geometry_difference(ours[key].GetGeometryRef(), theirs[key].GetGeometryRef())
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"{name} {key}: geometry differs by {difference:.3g}")
    print(f"RESULT read {name}: geoplumb {len(ours)} features against ogr {len(theirs)}, largest geometry difference "
          f"{worst:.3g} {'PASS' if len(failures) == before else 'FAIL'}")


for line in (work / "runs.txt").read_text().splitlines():
    database, file, layer, _, _ = line.split("|")
    compare(f"{database} {layer}", work / f"{database}-{layer}.gpkg", file, layer)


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


def extent_difference(ours, theirs, float32_index):
    worst = 0.0
    for a, b in zip(ours, theirs):
        difference = abs(a - b)
        # sqlite's r-tree holds float32 bounds rounded outward, one float32 step from the exact value at most
        allowed = abs(b) * 2.0**-23 if float32_index else 1e-9
        worst = max(worst, difference)
        if difference > max(allowed, 1e-9):
            return worst, False
    return worst, True


for database in databases + ["plain"]:
    mine = geoplumb_layers((work / f"{database}.info").read_text())
    ogr_layers = json.loads((work / f"{database}.ogrinfo").read_text())["layers"]
    names = [layer["layer"] for layer in mine]
    ogr_names = [layer["name"] for layer in ogr_layers]
    if names != ogr_names:
        failures.append(f"info {database}: layers {names}, ogrinfo {ogr_names}")
    for layer, ogrs in zip(mine, ogr_layers):
        before = len(failures)
        name = f"{database} {ogrs['name']}"
        if "error" in layer:
            failures.append(f"info {name}: {layer['error']}")
            print(f"RESULT info {name}: {layer['error']} FAIL")
            continue
        geometry_fields = ogrs.get("geometryFields", [])
        geometry = geometry_fields[0]["type"] if geometry_fields else "None"
        if int(layer["features"]) != ogrs["featureCount"]:
            failures.append(f"info {name}: {layer['features']} features, ogrinfo {ogrs['featureCount']}")
        if layer["geometry"] != geometry:
            failures.append(f"info {name}: geometry {layer['geometry']}, ogrinfo {geometry}")
        projjson = (geometry_fields[0].get("coordinateSystem") or {}).get("projjson", {}) if geometry_fields else {}
        code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else "none"
        if layer["crs"] != code:
            failures.append(f"info {name}: crs {layer['crs']}, ogrinfo {code}")
        worst_extent = 0.0
        if geometry_fields and "extent" in geometry_fields[0]:
            extent = [float(value) for value in layer["extent"].split(", ")]
            worst_extent, close = extent_difference(extent, geometry_fields[0]["extent"],
                                                    database.startswith("spatialite"))
            if not close:
                failures.append(f"info {name}: extent {extent}, ogrinfo {geometry_fields[0]['extent']}")
        ogr_fields = {f["name"]: f"{f['type']}({f['subType']})" if f.get("subType") else f["type"]
                      for f in ogrs["fields"]}
        if layer["fields"] != ogr_fields:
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
