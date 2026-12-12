#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rm -rf multipatch.gdb multipatch_expected.json

python3 -I - <<'PY'
import json
from osgeo import ogr, osr
ogr.UseExceptions()

dataset = ogr.GetDriverByName("OpenFileGDB").CreateDataSource("multipatch.gdb")
utm = osr.SpatialReference()
utm.ImportFromEPSG(32632)

# each layer is written as an esri multipatch
layers = {
    "solids": (ogr.wkbMultiPolygon25D, ["CREATE_MULTIPATCH=YES"], [
        "MULTIPOLYGON Z (((0 0 0,10 0 0,10 10 0,0 10 0,0 0 0),(2 2 0,2 4 0,4 4 0,4 2 0,2 2 0)),"
        "((0 0 5,10 0 5,10 10 5,0 10 5,0 0 5)))",
        "MULTIPOLYGON Z (((20 0 1,30 0 2,30 10 3,20 0 1)))",
        "MULTIPOLYGON Z (((40 0 0,50 0 0,50 10 0,40 10 0,40 0 0)))",
    ]),
    "tins": (ogr.wkbTINZ, [], [
        "TIN Z (((0 0 0,1 0 0,0 1 0,0 0 0)),((1 0 0,1 1 1,0 1 0,1 0 0)))",
        "TIN Z (((5 5 1,6 5 2,5 6 3,5 5 1)))",
    ]),
    "mixed": (ogr.wkbGeometryCollection25D, [], [
        "GEOMETRYCOLLECTION Z (TIN Z (((0 0 0,1 0 0,0 1 0,0 0 0))),"
        "POLYGON Z ((10 10 0,12 10 0,12 12 0,10 12 0,10 10 0)))",
        "TIN Z (((20 20 0,21 20 0,20 21 0,20 20 0)))",
    ]),
    "single": (ogr.wkbTINZ, [], [
        "TIN Z (((0 0 0,1 0 0,0 1 0,0 0 0)))",
    ]),
}

for name, (geometry_type, options, wkts) in layers.items():
    layer = dataset.CreateLayer(name, utm, geometry_type, options)
    layer.CreateField(ogr.FieldDefn("label", ogr.OFTString))
    for index, wkt in enumerate(wkts):
        feature = ogr.Feature(layer.GetLayerDefn())
        feature.SetField("label", f"{name} {index}")
        feature.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        layer.CreateFeature(feature)
dataset = None

expected = {}
dataset = ogr.Open("multipatch.gdb")
for name in layers:
    layer = dataset.GetLayerByName(name)
    features = {}
    for feature in layer:
        geometry = feature.GetGeometryRef()
        features[str(feature.GetFID())] = {
            "type": ogr.GeometryTypeToName(geometry.GetGeometryType()),
            "wkb": geometry.ExportToIsoWkb().hex(),
        }
    expected[name] = {
        "layer_type": ogr.GeometryTypeToName(layer.GetGeomType()),
        "features": features,
    }
with open("multipatch_expected.json", "w") as out:
    json.dump(expected, out, indent=1)
    out.write("\n")
PY
