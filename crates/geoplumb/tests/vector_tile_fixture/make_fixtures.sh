#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rm -rf mvt fixture.mbtiles fixture.pmtiles source.gpkg

python3 -I - <<'PY'
from osgeo import ogr, osr
ogr.UseExceptions()

wgs84 = osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
dataset = ogr.GetDriverByName("GPKG").CreateDataSource("source.gpkg")
layers = {
    # a square across the meridian and the equator, which zoom 1 cuts into four tiles, and a square with a hole
    "areas": (ogr.wkbPolygon, [("name", ogr.OFTString, ogr.OFSTNone), ("rank", ogr.OFTInteger, ogr.OFSTNone)], [
        ({"name": "cross", "rank": 1}, "POLYGON ((-20 -20,20 -20,20 20,-20 20,-20 -20))"),
        ({"name": "frame", "rank": 2},
         "POLYGON ((40 40,80 40,80 70,40 70,40 40),(50 50,70 50,70 60,50 60,50 50))"),
    ]),
    "places": (ogr.wkbPoint, [("name", ogr.OFTString, ogr.OFSTNone), ("population", ogr.OFTInteger64, ogr.OFSTNone),
                              ("ratio", ogr.OFTReal, ogr.OFSTNone), ("capital", ogr.OFTInteger, ogr.OFSTBoolean)], [
        ({"name": "west", "population": 5000000000, "ratio": 0.25, "capital": 1}, "POINT (-100 30)"),
        ({"name": "east", "population": 12, "ratio": -1.5, "capital": 0}, "POINT (120 -30)"),
    ]),
    "roads": (ogr.wkbLineString, [("ref", ogr.OFTString, ogr.OFSTNone)], [
        ({"ref": "a1"}, "LINESTRING (-60 10,60 10)"),
    ]),
}
for name, (geometry_type, fields, rows) in layers.items():
    layer = dataset.CreateLayer(name, wgs84, geometry_type)
    for field, kind, subtype in fields:
        definition = ogr.FieldDefn(field, kind)
        definition.SetSubType(subtype)
        layer.CreateField(definition)
    for values, wkt in rows:
        feature = ogr.Feature(layer.GetLayerDefn())
        for field, value in values.items():
            feature.SetField(field, value)
        feature.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        layer.CreateFeature(feature)
dataset = None
PY

ogr2ogr -f MVT mvt source.gpkg -dsco MAXZOOM=1
ogr2ogr -f MBTiles fixture.mbtiles source.gpkg -dsco MAXZOOM=1
ogr2ogr -f PMTiles fixture.pmtiles source.gpkg -dsco MAXZOOM=1
rm source.gpkg
