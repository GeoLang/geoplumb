#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> PROJ_DATA=<PROJ 9.9.0 share/proj> proofs/filegdb.sh
# has ogr2ogr write natural earth 1:110m countries, their centroids and 1:10m states and provinces into one file
# geodatabase, deletes countries 5 to 7 and provinces 1025 to 2048 through ogr, writes countries clipped to
# central europe in utm 32n and the 50 m contours gdal_contour draws on copernicus glo-30 n46 e007 into two more,
# and has ogr write four layers of multipoints with every field type gdal's OpenFileGDB writer takes, some null:
# one plain, one for arcgis pro 3.2, which takes int64, date and time fields, one with utf-16 text and one with
# 6 byte row offsets; and writes points at object ids 1 to 10, 20481 to 20490 and 25605, so the .gdbtablx maps
# which 1024 row blocks it holds; and has ogr write rich.gdb: curve polygons with z and holes, curves with m,
# lines with z and m, points with z, multipatch buildings with vertical walls, a tin, points in nad83 + navd88 height
# and in utm 32n + egm96 height, two tables, field aliases,
# coded, range and datetime domains, a not null field, a binary column, and one to many and many to many
# relationships;
# then compares geoplumb's filegdb source, `geoplumb info` and `geoplumb convert` with OGR's OpenFileGDB driver
# and ogr2ogr.
# thresholds, fixed before the first run:
# read: geoplumb run from each layer to a .gpkg holds every feature OGR reads, matched by a key field, every field
# but binary ones equal, dates and times as iso 8601 text to the nearest second, polygons with a symmetric difference under 1e-9 of their
# area, lines with a length within 1e-9 of OGR's and every OGR vertex within 1e-9 of geoplumb's line, points equal;
# info: geoplumb info on each .gdb names the layers ogrinfo -so -al -json does, each with the same feature count,
# geometry type, epsg code or the crs name where it has none, field names and field types, and an extent within 1e-9 of ogrinfo's, the same field
# aliases, domain names, nullability and coordinate resolutions, and the same domains and relationships;
# fids: compare_fids.py passes on every read, the deleted and the skipped object ids among them;
# convert: ogrinfo -json -features on geoplumb convert's .gpkg equals it on ogr2ogr -f GPKG's from the same .gdb,
# leaving out the domains, relationships, field aliases and domain names geoplumb does not write, and every
# geometry blob is byte for byte equal; added after the first run: a datetime before 1970 that ogr2ogr writes one
# second later than geoplumb, from gdal's high precision read, is accepted and counted
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
# gdal writes the scope, area and remarks of its proj.db into gpkg crs rows, so they match geoplumb's only on the EPSG v13.102 data projicio holds
: "${PROJ_DATA:?set PROJ_DATA to the share/proj directory of PROJ 9.9.0, which holds EPSG v13.102}"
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

python3 -I - "$work" <<'EOF' || { echo "FAIL: ogr writes rich.gdb"; exit 1; }
import math
import sys
from pathlib import Path

from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
work = Path(sys.argv[1])
path = str(work / "rich.gdb")


def check(result, what):
    # gdal answers these with a bool, which UseExceptions leaves unraised
    if not result:
        raise SystemExit(f"gdal did not {what}: {gdal.GetLastErrorMsg()}")


dataset = ogr.GetDriverByName("OpenFileGDB").CreateDataSource(path)
utm = osr.SpatialReference()
utm.ImportFromEPSG(32632)
domains = [
    ogr.CreateCodedFieldDomain("class_codes", "land use class", ogr.OFTInteger, ogr.OFSTInt16,
                               {"1": "Residential", "2": "Commercial", "3": None}),
    ogr.CreateCodedFieldDomain("zone_codes", "", ogr.OFTString, ogr.OFSTNone, {"A": "Agricultural", "B": "Business"}),
    ogr.CreateRangeFieldDomain("height_range", "height in metres", ogr.OFTInteger, ogr.OFSTNone, 0, True, 500, True),
    ogr.CreateRangeFieldDomain("ratio_range", "", ogr.OFTReal, ogr.OFSTFloat32, 0.125, True, 1.5, True),
    ogr.CreateRangeFieldDomainDateTime("survey_window", "survey dates", "2000-01-01T00:00:00", True,
                                       "2030-12-31T23:59:59", True),
]
domains[1].SetSplitPolicy(ogr.OFDSP_DUPLICATE)
domains[1].SetMergePolicy(ogr.OFDMP_SUM)
for domain in domains:
    check(dataset.AddFieldDomain(domain), f"add the domain {domain.GetName()}")


def add_field(layer, name, kind, subtype=ogr.OFSTNone, width=0, alias=None, domain=None, nullable=True):
    definition = ogr.FieldDefn(name, kind)
    definition.SetSubType(subtype)
    definition.SetWidth(width)
    if alias:
        definition.SetAlternativeName(alias)
    if domain:
        definition.SetDomainName(domain)
    definition.SetNullable(nullable)
    layer.CreateField(definition)


def write(layer, wkts, values):
    for index, wkt in enumerate(wkts):
        feature = ogr.Feature(layer.GetLayerDefn())
        for name, value in values(index).items():
            if value is None:
                continue
            if isinstance(value, bytes):
                feature.SetFieldBinaryFromHexString(name, value.hex())
            else:
                feature.SetField(name, value)
        if wkt:
            feature.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        layer.CreateFeature(feature)


def parcel(index):
    x, y, z = 500000 + index % 20 * 100, 5000000 + index // 20 * 100, index * 0.5
    if index % 4 == 0:
        return f"CURVEPOLYGON Z (CIRCULARSTRING Z ({x} {y} {z},{x + 40} {y} {z},{x} {y} {z}))"
    if index % 4 == 1:
        return (f"CURVEPOLYGON Z (COMPOUNDCURVE Z (({x} {y} {z},{x} {y + 40} {z}),"
                f"CIRCULARSTRING Z ({x} {y + 40} {z},{x + 20} {y + 60} {z},{x + 40} {y + 40} {z}),"
                f"({x + 40} {y + 40} {z},{x + 40} {y} {z},{x} {y} {z})),"
                f"({x + 10} {y + 10} {z},{x + 10} {y + 20} {z},{x + 20} {y + 20} {z},{x + 20} {y + 10} {z},"
                f"{x + 10} {y + 10} {z}))")
    if index % 4 == 2:
        return (f"MULTISURFACE Z (CURVEPOLYGON Z (CIRCULARSTRING Z ({x} {y} {z},{x + 30} {y} {z},{x} {y} {z})),"
                f"(({x + 50} {y} {z},{x + 50} {y + 30} {z},{x + 80} {y + 30} {z},{x + 50} {y} {z})))")
    return f"POLYGON Z (({x} {y} {z},{x} {y + 50} {z},{x + 50} {y + 50} {z},{x + 50} {y} {z},{x} {y} {z}))"


parcels = dataset.CreateLayer("parcels", utm, ogr.wkbMultiSurfaceZ)
add_field(parcels, "class", ogr.OFTInteger, ogr.OFSTInt16, alias="Land use class", domain="class_codes")
add_field(parcels, "zone", ogr.OFTString, width=4, alias="Zone", domain="zone_codes")
add_field(parcels, "height", ogr.OFTInteger, domain="height_range")
add_field(parcels, "ratio", ogr.OFTReal, ogr.OFSTFloat32, domain="ratio_range")
add_field(parcels, "surveyed", ogr.OFTDateTime, domain="survey_window")
add_field(parcels, "scan", ogr.OFTBinary)
add_field(parcels, "note", ogr.OFTString, alias="Survey note", nullable=False)
write(parcels, [parcel(index) for index in range(200)], lambda index: {
    "class": None if index % 7 == 0 else 1 + index % 3,
    "zone": None if index % 5 == 0 else "AB"[index % 2],
    "height": index % 500,
    "ratio": None if index % 3 == 0 else 0.125 + index % 11 / 8,
    "surveyed": None if index % 6 == 0 else f"20{index % 30:02d}-{1 + index % 12:02d}-{1 + index % 28:02d}T"
                                             f"{index % 24:02d}:{index % 60:02d}:{index % 60:02d}",
    "scan": None if index % 4 == 0 else bytes(range(index % 50)),
    "note": f"parcel {index}",
})


def route(index):
    x, y, m = 600000 + index % 20 * 100, 5100000 + index // 20 * 100, index
    if index % 3 == 0:
        return f"CIRCULARSTRING M ({x} {y} {m},{x + 20} {y + 20} {m + 1},{x + 40} {y} {m + 2})"
    if index % 3 == 1:
        return (f"COMPOUNDCURVE M (({x} {y} {m},{x + 10} {y} {m + 1}),"
                f"CIRCULARSTRING M ({x + 10} {y} {m + 1},{x + 20} {y + 10} {m + 2},{x + 30} {y} {m + 3}))")
    return f"MULTICURVE M (({x} {y} {m},{x + 5} {y + 5} {m}),({x + 20} {y} {m},{x + 25} {y + 5} {m}))"


routes = dataset.CreateLayer("routes", utm, ogr.wkbMultiCurveM)
add_field(routes, "name", ogr.OFTString)
write(routes, [route(index) for index in range(150)], lambda index: {"name": f"route {index}"})

tracks = dataset.CreateLayer("tracks", utm, ogr.wkbMultiLineStringZM)
add_field(tracks, "speed", ogr.OFTReal)
write(tracks, [
    "MULTILINESTRING ZM (("
    + ",".join(f"{700000 + index * 50 + step * 7} {5200000 + math.sin(step + index) * 30!r} {step} {step * 2}"
               for step in range(2 + index % 9))
    + "))" for index in range(150)], lambda index: {"speed": index / 3})

wells = dataset.CreateLayer("wells", utm, ogr.wkbPoint25D)
add_field(wells, "depth", ogr.OFTInteger64)
write(wells, [f"POINT Z ({800000 + index * 13.25} {5300000 + index * 7.5} {-index * 1.5})" for index in range(300)],
      lambda index: {"depth": index * 1_000_000_007})


def building(index):
    x, y, height = 900000 + index % 10 * 50, 5400000 + index // 10 * 50, 5 + index % 7
    corners = [(x, y), (x + 20, y), (x + 20, y + 15), (x, y + 15)]
    floor = ",".join(f"{a} {b} 0" for a, b in corners + corners[:1])
    roof = ",".join(f"{a} {b} {height}" for a, b in corners + corners[:1])
    walls = []
    for (a, b), (c, d) in zip(corners, corners[1:] + corners[:1]):
        walls.append(f"(({a} {b} 0,{c} {d} 0,{c} {d} {height},{a} {b} {height},{a} {b} 0))")
    return f"MULTIPOLYGON Z ((({floor})),(({roof})),{','.join(walls)})"


buildings = dataset.CreateLayer("buildings", utm, ogr.wkbMultiPolygon25D, ["CREATE_MULTIPATCH=YES"])
add_field(buildings, "levels", ogr.OFTInteger)
write(buildings, [building(index) for index in range(60)], lambda index: {"levels": 1 + index % 7})


def tin(index):
    x, y = 1000000 + index % 10 * 100, 5500000 + index // 10 * 100
    triangles = []
    for row in range(2):
        for column in range(2):
            a = (x + column * 10, y + row * 10, (row + column + index) % 5)
            b = (x + column * 10 + 10, y + row * 10, (row + column + index + 1) % 5)
            c = (x + column * 10, y + row * 10 + 10, (row + column + index + 2) % 5)
            d = (x + column * 10 + 10, y + row * 10 + 10, (row + column + index + 3) % 5)
            for p, q, r in [(a, b, c), (b, d, c)]:
                triangles.append("((" + ",".join(" ".join(map(str, point)) for point in (p, q, r, p)) + "))")
    return f"TIN Z ({','.join(triangles)})"


terrain = dataset.CreateLayer("terrain", utm, ogr.wkbTINZ)
add_field(terrain, "tile", ogr.OFTInteger)
write(terrain, [tin(index) for index in range(40)], lambda index: {"tile": index})

# compound crss with no epsg code, which gdal's GeoPackage driver writes as WKT2 only over a geographic crs
gauges_reference = osr.SpatialReference()
gauges_reference.SetFromUserInput("EPSG:4269+5703")
gauges = dataset.CreateLayer("gauges", gauges_reference, ogr.wkbPoint25D)
add_field(gauges, "station", ogr.OFTInteger)
write(gauges, [f"POINT Z ({-69.5 + index * 0.01} {46 + index * 0.005} {index * 0.25})" for index in range(25)],
      lambda index: {"station": index})
benchmarks_reference = osr.SpatialReference()
benchmarks_reference.SetFromUserInput("EPSG:32632+5773")
benchmarks = dataset.CreateLayer("benchmarks", benchmarks_reference, ogr.wkbPoint25D)
add_field(benchmarks, "mark", ogr.OFTInteger)
write(benchmarks, [f"POINT Z ({600000 + index * 31.5} {5100000 + index * 17.25} {400 + index * 0.5})"
                   for index in range(25)], lambda index: {"mark": index})

owners = dataset.CreateLayer("owners", None, ogr.wkbNone)
add_field(owners, "parcel_id", ogr.OFTInteger)
add_field(owners, "name", ogr.OFTString, alias="Owner name")
write(owners, [None] * 120, lambda index: {"parcel_id": 1 + index % 200, "name": f"owner {index}"})
inspections = dataset.CreateLayer("inspections", None, ogr.wkbNone)
add_field(inspections, "inspector", ogr.OFTString)
write(inspections, [None] * 30, lambda index: {"inspector": f"inspector {index}"})
dataset = None

# gdal's OpenFileGDB refuses relationships on the geodatabase it is still creating
dataset = gdal.OpenEx(path, gdal.OF_VECTOR | gdal.OF_UPDATE)
owned = gdal.Relationship("parcel_owners", "parcels", "owners", gdal.GRC_ONE_TO_MANY)
owned.SetLeftTableFields(["OBJECTID"])
owned.SetRightTableFields(["parcel_id"])
owned.SetType(gdal.GRT_COMPOSITE)
owned.SetForwardPathLabel("owned by")
inspected = gdal.Relationship("parcel_inspections", "parcels", "inspections", gdal.GRC_MANY_TO_MANY)
inspected.SetLeftTableFields(["OBJECTID"])
inspected.SetRightTableFields(["OBJECTID"])
inspected.SetBackwardPathLabel("inspected parcels")
for relationship in [owned, inspected]:
    check(dataset.AddRelationship(relationship), f"add the relationship {relationship.GetName()}")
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
for entry in "${layers[@]}"; do
  IFS='|' read -r layer gdb _ <<<"$entry"
  compare_fids "$layer" "$work/$layer.read.gpkg" "$gdb" "$layer"
done
for gdb in world utm contours types sparse rich; do
  "$geoplumb" convert "$work/$gdb.gdb" -o "$work/$gdb.geoplumb.gpkg" >"$work/$gdb.convert" 2>&1 \
    || { cat "$work/$gdb.convert"; echo "FAIL: geoplumb convert $gdb.gdb"; exit 1; }
  ogr2ogr -f GPKG "$work/$gdb.ogr2ogr.gpkg" "$work/$gdb.gdb" 2>/dev/null || { echo "FAIL: ogr2ogr $gdb.gdb"; exit 1; }
  for written in geoplumb ogr2ogr; do
    ogrinfo -json -features "$work/$gdb.$written.gpkg" >"$work/$gdb.$written.json" 2>/dev/null \
      || { echo "FAIL: ogrinfo $gdb.$written.gpkg"; exit 1; }
  done
  "$geoplumb" info "$work/$gdb.gdb" >"$work/$gdb.info" 2>&1 || { cat "$work/$gdb.info"; echo "FAIL: geoplumb info $gdb.gdb"; exit 1; }
  ogrinfo -so -al -json "$work/$gdb.gdb" >"$work/$gdb.ogrinfo" || { echo "FAIL: ogrinfo $gdb.gdb"; exit 1; }
done

python3 -I - "$work" "${layers[@]}" <<'EOF'
import datetime
import json
import sqlite3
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


def geoplumb_info(text):
    parsed = {"layer": {}, "domain": {}, "relationship": {}}
    for block in text.strip().split("\n\n"):
        lines = block.strip().splitlines()
        kind, name = lines[0].split(": ", 1)
        entry = {"fields": {}, "values": {}}
        field = None
        for line in lines[1:]:
            if line.startswith("  "):
                key, value = line.strip().split(": ", 1)
                entry["fields"][field][key] = value
            elif line.startswith("- ") and kind == "layer":
                field, field_type = line[2:].rsplit(": ", 1)
                entry["fields"][field] = {"type": field_type}
            elif line.startswith("- "):
                text = line[2:]
                code, label = (text[:-1], "") if text.endswith(":") else text.split(": ", 1)
                entry["values"][code] = label
            elif line not in ("fields:", "values:"):
                key, value = line.split(": ", 1)
                entry[key] = value
        parsed[kind][name] = entry
    return parsed


def camel(text):
    return "".join(word[:1].upper() + word[1:] for word in text.split(" "))


def info_layer_failures(name, layer, theirs):
    found = []
    geometry_fields = theirs["geometryFields"]
    geometry_field = geometry_fields[0] if geometry_fields else None
    if "error" in layer:
        return [f"info {name}: {layer['error']}"], 0.0
    if int(layer["features"]) != theirs["featureCount"]:
        found.append(f"info {name}: {layer['features']} features, ogrinfo {theirs['featureCount']}")
    their_type = geometry_field["type"] if geometry_field else "None"
    if layer["geometry"] != their_type:
        found.append(f"info {name}: geometry {layer['geometry']}, ogrinfo {their_type}")
    code = "none"
    if geometry_field and geometry_field.get("coordinateSystem"):
        projjson = geometry_field["coordinateSystem"]["projjson"]
        code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else projjson["name"]
    if layer["crs"] != code:
        found.append(f"info {name}: crs {layer['crs']}, ogrinfo {code}")
    worst_extent = 0.0
    their_extent = geometry_field.get("extent") if geometry_field else None
    if (layer["extent"] == "none") != (their_extent is None):
        found.append(f"info {name}: extent {layer['extent']}, ogrinfo {their_extent}")
    elif their_extent is not None:
        extent = [float(value) for value in layer["extent"].split(", ")]
        worst_extent = max(abs(a - b) for a, b in zip(extent, their_extent))
        if worst_extent > 1e-9:
            found.append(f"info {name}: extent {extent}, ogrinfo {their_extent}")
    resolutions = {}
    if "coordinate resolution" in layer:
        for part in layer["coordinate resolution"].split(", "):
            axis, value = part.split(" ")
            resolutions[axis] = float(value)
    their_resolutions = {axis: geometry_field[f"{axis}CoordinateResolution"] for axis in ("xy", "z", "m")
                         if geometry_field and f"{axis}CoordinateResolution" in geometry_field}
    if resolutions != their_resolutions:
        found.append(f"info {name}: resolution {resolutions}, ogrinfo {their_resolutions}")
    fields = {}
    for field, details in layer["fields"].items():
        fields[field] = {"type": details["type"], "alias": details.get("alias"), "domain": details.get("domain"),
                         "nullable": details.get("nullable", "true") == "true"}
    their_fields = {
        f["name"]: {"type": f"{f['type']}({f['subType']})" if f.get("subType") else f["type"],
                    "alias": f.get("alias"), "domain": f.get("domainName"),
                    "nullable": f.get("nullable", True)}
        for f in theirs["fields"]}
    if fields != their_fields:
        found.append(f"info {name}: fields {fields}, ogrinfo {their_fields}")
    return found, worst_extent


def domain_failures(name, ours, theirs):
    field_type = theirs["fieldType"] + (f"({theirs['fieldSubType']})" if theirs.get("fieldSubType") else "")
    expected = {"description": theirs.get("description", ""), "type": theirs["type"], "field type": field_type,
                "split policy": theirs["splitPolicy"], "merge policy": theirs["mergePolicy"]}
    got = {key: ours.get(key, "") for key in expected}
    found = [] if got == expected else [f"domain {name}: {got}, ogrinfo {expected}"]
    if theirs["type"] == "coded":
        their_values = {code: label or "" for code, label in theirs["codedValues"].items()}
        if ours["values"] != their_values:
            found.append(f"domain {name}: values {ours['values']}, ogrinfo {their_values}")
    else:
        for ours_key, their_key in (("minimum", "minValue"), ("maximum", "maxValue")):
            their_value = theirs[their_key]
            value = float(ours[ours_key]) if isinstance(their_value, (int, float)) else ours[ours_key]
            if value != their_value or not theirs[f"{their_key}Included"]:
                found.append(f"domain {name}: {ours_key} {ours[ours_key]}, ogrinfo {their_value}")
    return found


def relationship_failures(name, ours, theirs):
    split = lambda text: text.split(", ") if text else []
    got = {
        "type": camel(ours["type"]), "related_table_type": ours["related table type"],
        "cardinality": camel(ours["cardinality"]),
        "left_table_name": ours["left table"], "right_table_name": ours["right table"],
        "left_table_fields": split(ours["left fields"]), "right_table_fields": split(ours["right fields"]),
        "forward_path_label": ours.get("forward label", ""), "backward_path_label": ours.get("backward label", ""),
    }
    if "mapping table" in ours:
        got["mapping_table_name"] = ours["mapping table"]
        got["left_mapping_table_fields"] = split(ours["left mapping fields"])
        got["right_mapping_table_fields"] = split(ours["right mapping fields"])
    return [] if got == theirs else [f"relationship {name}: {got}, ogrinfo {theirs}"]


for gdb in ["world", "utm", "contours", "types", "sparse", "rich"]:
    mine = geoplumb_info((work / f"{gdb}.info").read_text())
    ogrinfo = json.loads((work / f"{gdb}.ogrinfo").read_text())
    ogrs = {layer["name"]: layer for layer in ogrinfo["layers"]}
    if sorted(mine["layer"]) != sorted(ogrs):
        failures.append(f"info {gdb}.gdb: layers {sorted(mine['layer'])}, ogrinfo {sorted(ogrs)}")
    for name in sorted(set(mine["layer"]) & set(ogrs)):
        found, worst_extent = info_layer_failures(name, mine["layer"][name], ogrs[name])
        failures.extend(found)
        layer = mine["layer"][name]
        print(f"RESULT info {gdb}.gdb {name}: {layer.get('features')} features, {layer.get('geometry')}, "
              f"{layer.get('crs')}, {len(layer['fields'])} fields, largest extent difference {worst_extent:.3g} "
              f"{'FAIL' if found else 'PASS'}")
    their_domains = ogrinfo.get("domains", {})
    their_relationships = ogrinfo.get("relationships", {})
    if sorted(mine["domain"]) != sorted(their_domains):
        failures.append(f"info {gdb}.gdb: domains {sorted(mine['domain'])}, ogrinfo {sorted(their_domains)}")
    if sorted(mine["relationship"]) != sorted(their_relationships):
        failures.append(f"info {gdb}.gdb: relationships {sorted(mine['relationship'])}, "
                        f"ogrinfo {sorted(their_relationships)}")
    found = []
    for name in sorted(set(mine["domain"]) & set(their_domains)):
        found += domain_failures(name, mine["domain"][name], their_domains[name])
    for name in sorted(set(mine["relationship"]) & set(their_relationships)):
        found += relationship_failures(name, mine["relationship"][name], their_relationships[name])
    failures.extend(found)
    if their_domains or their_relationships:
        print(f"RESULT info {gdb}.gdb: {len(mine['domain'])} domains against ogrinfo {len(their_domains)}, "
              f"{len(mine['relationship'])} relationships against ogrinfo {len(their_relationships)} "
              f"{'FAIL' if found else 'PASS'}")


def without_unwritten(document):
    # geoplumb convert writes features only, so the gpkg has none of the gdb's domains, relationships or aliases
    document = {key: value for key, value in document.items()
                if key not in ("description", "domains", "relationships")}
    for layer in document.get("layers", []):
        for field in layer.get("fields", []):
            field.pop("alias", None)
            field.pop("domainName", None)
    return document


def accept_early_datetimes(ours, theirs):
    # gdal's OpenFileGDB reads a high precision datetime before 1970 as the next second with a negative fraction,
    # which its GeoPackage writer drops, so ogr2ogr writes one second later than the geodatabase holds
    accepted = 0
    for our_feature, their_feature in zip(ours.get("features", []), theirs.get("features", [])):
        for key, our_value in our_feature.get("properties", {}).items():
            their_value = their_feature.get("properties", {}).get(key)
            if our_value == their_value or not isinstance(our_value, str) or not isinstance(their_value, str):
                continue
            try:
                our_moment = datetime.datetime.strptime(our_value, "%Y/%m/%d %H:%M:%S+00")
                their_moment = datetime.datetime.strptime(their_value, "%Y/%m/%d %H:%M:%S+00")
            except ValueError:
                continue
            if our_moment.year < 1970 and their_moment - our_moment == datetime.timedelta(seconds=1):
                our_feature["properties"][key] = their_value
                accepted += 1
    return accepted


for gdb in ["world", "utm", "contours", "types", "sparse", "rich"]:
    before = len(failures)
    ours = without_unwritten(json.loads((work / f"{gdb}.geoplumb.json").read_text()))
    theirs = without_unwritten(json.loads((work / f"{gdb}.ogr2ogr.json").read_text()))
    our_layers = {layer["name"]: layer for layer in ours.get("layers", [])}
    their_layers = {layer["name"]: layer for layer in theirs.get("layers", [])}
    if sorted(our_layers) != sorted(their_layers):
        failures.append(f"convert {gdb}.gdb: layers {sorted(our_layers)}, ogr2ogr {sorted(their_layers)}")
    early_datetimes = 0
    for name in sorted(set(our_layers) & set(their_layers)):
        early_datetimes += accept_early_datetimes(our_layers[name], their_layers[name])
        if our_layers[name] != their_layers[name]:
            for key in sorted(set(our_layers[name]) | set(their_layers[name])):
                if our_layers[name].get(key) != their_layers[name].get(key):
                    failures.append(f"convert {gdb}.gdb {name}: {key} differs")
    if {k: v for k, v in ours.items() if k != "layers"} != {k: v for k, v in theirs.items() if k != "layers"}:
        failures.append(f"convert {gdb}.gdb: dataset keys differ")
    blobs = 0
    our_file = sqlite3.connect(work / f"{gdb}.geoplumb.gpkg")
    their_file = sqlite3.connect(work / f"{gdb}.ogr2ogr.gpkg")
    for table, column in their_file.execute("SELECT table_name, column_name FROM gpkg_geometry_columns"):
        fid_column = their_file.execute(f'PRAGMA table_info("{table}")').fetchone()[1]
        query = f'SELECT "{fid_column}", "{column}" FROM "{table}" ORDER BY 1'
        theirs_blobs = their_file.execute(query).fetchall()
        ours_blobs = our_file.execute(query).fetchall()
        blobs += len(theirs_blobs)
        if ours_blobs != theirs_blobs:
            different = [fid for (fid, a), (_, b) in zip(theirs_blobs, ours_blobs) if a != b][:5]
            failures.append(f"convert {gdb}.gdb {table}: geometry blobs differ, first fids {different}")
    features = sum(layer.get("featureCount", 0) for layer in their_layers.values())
    print(f"RESULT convert {gdb}.gdb: {len(our_layers)} layers against ogr2ogr {len(their_layers)}, "
          f"{features} features, {blobs} geometry blobs, {early_datetimes} datetimes before 1970 one second "
          f"earlier than ogr2ogr's {'PASS' if len(failures) == before else 'FAIL'}")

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
