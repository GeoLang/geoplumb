#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rm -rf fixture.gdb

python3 -I - <<'PY'
from osgeo import ogr, osr
ogr.UseExceptions()

dataset = ogr.GetDriverByName("OpenFileGDB").CreateDataSource("fixture.gdb")
utm = osr.SpatialReference()
utm.ImportFromEPSG(32632)

parcels = dataset.CreateLayer("parcels", utm, ogr.wkbMultiPolygon)
for name, kind, subtype in [("name", ogr.OFTString, ogr.OFSTNone), ("code", ogr.OFTInteger, ogr.OFSTInt16),
                            ("area", ogr.OFTReal, ogr.OFSTNone), ("surveyed", ogr.OFTDateTime, ogr.OFSTNone)]:
    definition = ogr.FieldDefn(name, kind)
    definition.SetSubType(subtype)
    parcels.CreateField(definition)
rows = [
    # a square with a lake that holds an island, written as three rings
    ("lake", 7, 9600.0, (2024, 3, 9, 14, 30, 5),
     "MULTIPOLYGON (((500000 5000000,500100 5000000,500100 5000100,500000 5000100,500000 5000000),"
     "(500020 5000020,500020 5000080,500080 5000080,500080 5000020,500020 5000020)),"
     "((500040 5000040,500060 5000040,500060 5000060,500040 5000060,500040 5000040)))"),
    ("deleted", 8, 1.0, None, "MULTIPOLYGON (((0 0,1 0,1 1,0 1,0 0)))"),
    # a hole whose first vertex lies on the outer ring
    ("notch", -3, 8800.0, None,
     "MULTIPOLYGON (((501000 5000000,501100 5000000,501100 5000100,501000 5000100,501000 5000000),"
     "(501000 5000050,501050 5000080,501050 5000020,501000 5000050)))"),
    # an island in the gap of a u whose first vertex lies on the inner edge of the u's right arm
    ("harbour", 4, 7400.0, None,
     "MULTIPOLYGON (((502000 5000000,502000 5000100,502030 5000100,502030 5000030,502070 5000030,"
     "502070 5000100,502100 5000100,502100 5000000,502000 5000000)),"
     "((502070 5000060,502060 5000050,502050 5000060,502060 5000070,502070 5000060)))"),
]
for name, code, area, surveyed, wkt in rows:
    feature = ogr.Feature(parcels.GetLayerDefn())
    feature.SetField("name", name)
    feature.SetField("code", code)
    feature.SetField("area", area)
    if surveyed:
        feature.SetField("surveyed", *surveyed, 0)
    feature.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
    parcels.CreateFeature(feature)
parcels.DeleteFeature(2)

roads = dataset.CreateLayer("roads", utm, ogr.wkbMultiLineString)
roads.CreateField(ogr.FieldDefn("lanes", ogr.OFTInteger))
feature = ogr.Feature(roads.GetLayerDefn())
feature.SetField("lanes", 2)
feature.SetGeometry(ogr.CreateGeometryFromWkt(
    "MULTILINESTRING ((500000 5000000,500100 5000100),(500200 5000000,500300 5000000,500300 5000100))"))
roads.CreateFeature(feature)
PY
