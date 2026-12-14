#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rm -f objects.* compressed.* cyrillic.* all_geoms.*

# mapinfo's own all_geoms table holds arcs, rectangles, ellipses, texts, font and custom symbols, a multipoint and a
# collection, which gdal cannot write
gdal_data=https://raw.githubusercontent.com/OSGeo/gdal/v3.13.3/autotest/ogr/data/mitab
for entry in \
  tab:f0b030fc4a9a80acd45d8a2981626a0d89233334bed020ce54e6a6a5615ea264 \
  dat:81bc78c2721694653ca09d6ecafde69aef459492521a18bf519ca4a1fac4f066 \
  map:67724ed437d29c496cfa50c642f86541f1dd5fcbd171d1407683cfed435d44f2 \
  id:2efe691185be74769ba618a01a890a5a9f89e01425ac5e0f7191666edb1f5b20; do
  extension=${entry%%:*}
  curl -sSfL -o "all_geoms.$extension" "$gdal_data/all_geoms.$extension"
  echo "${entry#*:}  all_geoms.$extension" | sha256sum -c --quiet
done

python3 -I - <<'PY'
from osgeo import ogr, osr
ogr.UseExceptions()

driver = ogr.GetDriverByName("MapInfo File")

def write(name, epsg, rows, fields, layer_options=()):
    dataset = driver.CreateDataSource(f"{name}.tab")
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(epsg)
    layer = dataset.CreateLayer(name, srs, ogr.wkbUnknown, options=list(layer_options))
    for field_name, kind, subtype, width, precision in fields:
        definition = ogr.FieldDefn(field_name, kind)
        definition.SetSubType(subtype)
        definition.SetWidth(width)
        definition.SetPrecision(precision)
        layer.CreateField(definition)
    for wkt, values, style in rows:
        feature = ogr.Feature(layer.GetLayerDefn())
        for key, value in values.items():
            if isinstance(value, tuple):
                feature.SetField(key, *value)
            else:
                feature.SetField(key, value)
        if wkt:
            feature.SetGeometry(ogr.CreateGeometryFromWkt(wkt))
        if style:
            feature.SetStyleString(style)
        layer.CreateFeature(feature)
    dataset = None

name_only = [("name", ogr.OFTString, ogr.OFSTNone, 20, 0)]
every_type = name_only + [
    ("count", ogr.OFTInteger, ogr.OFSTNone, 0, 0),
    ("small", ogr.OFTInteger, ogr.OFSTInt16, 0, 0),
    ("big", ogr.OFTInteger64, ogr.OFSTNone, 0, 0),
    ("ratio", ogr.OFTReal, ogr.OFSTNone, 0, 0),
    ("amount", ogr.OFTReal, ogr.OFSTNone, 10, 2),
    ("day", ogr.OFTDate, ogr.OFSTNone, 0, 0),
    ("clock", ogr.OFTTime, ogr.OFSTNone, 0, 0),
    ("stamp", ogr.OFTDateTime, ogr.OFSTNone, 0, 0),
    ("flag", ogr.OFTInteger, ogr.OFSTBoolean, 0, 0),
]
shapes = [
    ("POINT (2.5 49.25)", {"name": "point", "count": -7, "small": 12, "big": 123456789012345, "ratio": 0.1,
                           "amount": 12.34, "day": (2024, 2, 29, 0, 0, 0, 0), "clock": (0, 0, 0, 23, 59, 58.5, 0),
                           "stamp": (2022, 3, 23, 14, 56, 1.25, 0), "flag": 1}, None),
    ("POINT (3 50)", {"name": "label"}, 'LABEL(t:"hello",s:12pt,a:30)'),
    ("LINESTRING (0 0,3 4)", {"name": "line"}, None),
    ("LINESTRING (0 0,3 4,5 1)", {"name": "pline"}, None),
    ("MULTILINESTRING ((0 0,1 1),(2 2,3 3,4 4))", {"name": "multipline"}, None),
    ("POLYGON ((0 0,10 0,10 10,0 10,0 0),(2 2,4 2,4 4,2 2))", {"name": "hole"}, None),
    ("MULTIPOLYGON (((0 0,1 0,1 1,0 0)),((5 5,6 5,6 6,5 5),(5.2 5.1,5.8 5.1,5.8 5.7,5.2 5.1)))",
     {"name": "multipolygon"}, None),
    (None, {"name": "none"}, None),
    ("POINT (7 8)", {"name": "deleted"}, None),
    ("POINT (9 10)", {"name": "last"}, None),
]
write("objects", 4326, shapes, every_type)
dataset = ogr.Open("objects.tab", update=1)
dataset.GetLayer(0).DeleteFeature(9)
dataset = None
# bounds this wide give one integer unit per decimetre, so lines and regions this small are stored compressed
compressed = [(wkt, {"name": values["name"]}, style) for wkt, values, style in shapes if values["name"] != "deleted"]
write("compressed", 3857, compressed, name_only,
      ["BOUNDS=-100000000,-100000000,100000000,100000000"])
write("cyrillic", 4326, [("POINT (37.6 55.75)", {"name": "Москва"}, None)], name_only, ["ENCODING=CP1251"])
PY
