# usage: compare_fids.py <label> <geoplumb's .gpkg> <source> <source layer> [<gdal open option> ...]
# compares the fids of geoplumb's .gpkg with the ones OGR's driver gives the source layer and with the ones
# ogr2ogr -preserve_fid writes to a .gpkg, and prints a RESULT line and FAIL lines. without the option ogr2ogr numbers
# the rows from 1 when the source driver names no fid column.
# thresholds: geoplumb's .gpkg holds the fid of every feature OGR reads with a geometry and no other, and under each fid
# an envelope within 1e-6 of the layer's largest coordinate and the same text and integer fields. ogr2ogr's .gpkg has
# the fids OGR reads, where ogr2ogr can write the layer: it fails on a null gml_id and on a kml LinearRing
import sys

from osgeo import gdal, ogr

# OGR reads on after an error about the srid of a column declared BLOB_POINT_XY_4326
gdal.DontUseExceptions()
gdal.PushErrorHandler("CPLQuietErrorHandler")
label, ours_path, source, source_layer, *open_options = sys.argv[1:]
EXACT_TYPES = (ogr.OFTString, ogr.OFTInteger, ogr.OFTInteger64)


def exact_fields(layer):
    definition = layer.GetLayerDefn()
    fields = [definition.GetFieldDefn(index) for index in range(definition.GetFieldCount())]
    return {field.GetName() for field in fields if field.GetType() in EXACT_TYPES and field.GetSubType() != ogr.OFSTJSON}


def with_geometry_by_fid(features, fields):
    return {feature.GetFID(): ({name: feature.GetField(name) for name in fields}, feature.GetGeometryRef().GetEnvelope())
            for feature in features if feature.GetGeometryRef() is not None and not feature.GetGeometryRef().IsEmpty()}


def ogr2ogr_fids():
    dataset = gdal.OpenEx(source, gdal.OF_VECTOR, open_options=open_options)
    translated = gdal.VectorTranslate("/vsimem/theirs.gpkg", dataset, format="GPKG", layers=[source_layer],
                                      preserveFID=True, layerName="theirs")
    layer = translated.GetLayerByName("theirs") if translated else None
    return {feature.GetFID() for feature in layer} if layer else None


source_dataset = gdal.OpenEx(source, gdal.OF_VECTOR, open_options=open_options)
ours_dataset = gdal.OpenEx(ours_path, gdal.OF_VECTOR)
ours_layer, theirs_layer = ours_dataset.GetLayer(0), source_dataset.GetLayerByName(source_layer)
fields = exact_fields(ours_layer) & exact_fields(theirs_layer)
# gdal's GML driver gives other fids on a second read of a layer with a gml id it takes no number from
their_features = [feature for feature in theirs_layer]
ours, theirs = with_geometry_by_fid(ours_layer, fields), with_geometry_by_fid(their_features, fields)
read = {feature.GetFID() for feature in their_features}
written = ogr2ogr_fids()
failures = []
if not theirs:
    failures.append("OGR reads no feature with a geometry")
if written is not None and written != read:
    failures.append(f"ogr2ogr writes the fids {sorted(written)[:10]}, OGR reads {sorted(read)[:10]}")
if set(ours) != set(theirs):
    failures.append(f"fids missing {sorted(set(theirs) - set(ours))[:5]}, extra {sorted(set(ours) - set(theirs))[:5]}")
largest = max((abs(value) for _, envelope in theirs.values() for value in envelope), default=1.0)
for fid in sorted(set(ours) & set(theirs)):
    (our_values, our_envelope), (their_values, their_envelope) = ours[fid], theirs[fid]
    if our_values != their_values:
        failures.append(f"fid {fid}: geoplumb {our_values}, ogr {their_values}"[:400])
    if max(abs(a - b) for a, b in zip(our_envelope, their_envelope)) > 1e-6 * largest:
        failures.append(f"fid {fid}: geoplumb's envelope is {our_envelope}, ogr's {their_envelope}")
fid_range = f"{min(theirs)} to {max(theirs)}" if theirs else "none"
print(f"RESULT fids {label}: geoplumb {len(ours)} fids against ogr's {len(theirs)} of {len(read)} features, {fid_range}, "
      f"{len(fields)} fields, ogr2ogr {'cannot write the layer' if written is None else f'writes {len(written)} fids'} {'FAIL' if failures else 'PASS'}")
for failure in failures[:20]:
    print(f"FAIL: fids {label}: {failure}")
sys.exit(3 if failures else 0)
