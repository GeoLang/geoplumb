#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rm -rf compound.gdb

python3 -I - <<'PY'
from osgeo import ogr, osr
ogr.UseExceptions()

dataset = ogr.GetDriverByName("OpenFileGDB").CreateDataSource("compound.gdb")
for name, crs, points in [
    ("gauges", "EPSG:4269+5703", [(-69.5, 46.0, 1.25), (-70.25, 44.5, 12.5)]),
    ("benchmarks", "EPSG:32632+5773", [(600000, 5100000, 430.5), (610000, 5110000, 512.75)]),
]:
    reference = osr.SpatialReference()
    reference.SetFromUserInput(crs)
    layer = dataset.CreateLayer(name, reference, ogr.wkbPoint25D)
    for x, y, z in points:
        feature = ogr.Feature(layer.GetLayerDefn())
        feature.SetGeometry(ogr.CreateGeometryFromWkt(f"POINT Z ({x} {y} {z})"))
        layer.CreateFeature(feature)
dataset = None
PY
