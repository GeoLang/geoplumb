#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rm -rf curves.gdb curves_expected.json

python3 -I - <<'PY'
import json
from osgeo import ogr, osr
ogr.UseExceptions()

dataset = ogr.GetDriverByName("OpenFileGDB").CreateDataSource("curves.gdb")
utm = osr.SpatialReference()
utm.ImportFromEPSG(32632)

layers = {
    "arcs": (ogr.wkbMultiCurve, [
        "CIRCULARSTRING (0 0,1 1,2 0)",
        "COMPOUNDCURVE ((10 0,12 0),CIRCULARSTRING (12 0,13 1,14 0),(14 0,16 0,16 2),CIRCULARSTRING (16 2,17 3,18 2))",
        "MULTICURVE ((20 0,21 1),COMPOUNDCURVE (CIRCULARSTRING (22 0,23 1,24 0),(24 0,25 0)),CIRCULARSTRING (26 0,27 1,28 0,29 -1,30 0))",
        # a full circle, read back as five points
        "CIRCULARSTRING (40 0,42 0,40 0)",
        "LINESTRING (50 0,51 1)",
    ]),
    "arcs_z": (ogr.wkbMultiCurveZ, [
        "CIRCULARSTRING Z (0 0 1,1 1 2,2 0 3)",
        "COMPOUNDCURVE Z ((10 0 5,12 0 6),CIRCULARSTRING Z (12 0 6,13 1 7,14 0 8))",
        "CIRCULARSTRING Z (40 0 1,42 0 2,40 0 3)",
    ]),
    "arcs_m": (ogr.wkbMultiCurveM, [
        "CIRCULARSTRING M (0 0 1,1 1 2,2 0 3)",
        "MULTICURVE M ((20 0 1,21 1 2),CIRCULARSTRING M (22 0 3,23 1 4,24 0 5))",
    ]),
    "arcs_zm": (ogr.wkbMultiCurveZM, [
        "COMPOUNDCURVE ZM ((10 0 5 1,12 0 6 2),CIRCULARSTRING ZM (12 0 6 2,13 1 7 3,14 0 8 4))",
    ]),
    "surfaces": (ogr.wkbMultiSurface, [
        # a full circle
        "CURVEPOLYGON (CIRCULARSTRING (0 0,10 0,0 0))",
        # an outer ring of arcs and lines around a circular hole
        "CURVEPOLYGON (COMPOUNDCURVE ((100 0,100 100),CIRCULARSTRING (100 100,150 150,200 100),(200 100,200 0,100 0)),"
        "CIRCULARSTRING (140 40,160 40,140 40))",
        # two outer rings with holes, and an island in the second hole
        "MULTISURFACE (CURVEPOLYGON (CIRCULARSTRING (300 0,400 0,300 0),(330 -10,330 10,370 10,370 -10,330 -10)),"
        "CURVEPOLYGON ((500 -50,500 50,600 50,600 -50,500 -50),CIRCULARSTRING (520 0,580 0,520 0)),"
        "CURVEPOLYGON (CIRCULARSTRING (540 0,560 0,540 0)))",
        # a hole whose first vertex lies between the true arc and its stroked chords, which gdal reads as an island
        "CURVEPOLYGON (CIRCULARSTRING (700 0,900 0,700 0),(899.909 3.489,890 0,890 2,899.909 3.489))",
        # a hole that lies above the arc's three points, inside the box the arc bulges to
        "CURVEPOLYGON (COMPOUNDCURVE (CIRCULARSTRING (1100 0,1114.6446609 35.3553391,1200 0),(1200 0,1100 0)),"
        "(1145 40,1155 40,1150 45,1145 40))",
        "POLYGON ((1000 0,1000 10,1010 10,1010 0,1000 0))",
    ]),
    "surfaces_z": (ogr.wkbMultiSurfaceZ, [
        "CURVEPOLYGON Z (COMPOUNDCURVE Z ((100 0 1,100 100 2),CIRCULARSTRING Z (100 100 2,150 150 3,200 100 4),(200 100 4,200 0 5,100 0 1)),"
        "CIRCULARSTRING Z (140 40 7,160 40 8,140 40 7))",
    ]),
    "surfaces_zm": (ogr.wkbMultiSurfaceZM, [
        "MULTISURFACE ZM (CURVEPOLYGON ZM (CIRCULARSTRING ZM (300 0 1 10,400 0 2 20,300 0 1 30)),"
        "CURVEPOLYGON ZM ((500 -50 1 1,500 50 2 2,600 50 3 3,600 -50 4 4,500 -50 1 5)))",
    ]),
}

for name, (geometry_type, wkts) in layers.items():
    layer = dataset.CreateLayer(name, utm, geometry_type)
    for wkt in wkts:
        feature = ogr.Feature(layer.GetLayerDefn())
        feature.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        layer.CreateFeature(feature)
dataset = None

expected = {}
dataset = ogr.Open("curves.gdb")
for name in layers:
    expected[name] = {}
    for feature in dataset.GetLayerByName(name):
        geometry = feature.GetGeometryRef()
        expected[name][str(feature.GetFID())] = {
            "type": ogr.GeometryTypeToName(geometry.GetGeometryType()),
            "wkb": geometry.ExportToIsoWkb().hex(),
        }
with open("curves_expected.json", "w") as out:
    json.dump(expected, out, indent=1)
    out.write("\n")
PY
