#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/vector-tiles.sh
# has ogr write natural earth 1:110m countries with a string, an int64, a real and a boolean field, their points on
# surface and their borders into a geopackage, has ogr2ogr write that as an MVT directory, an MBTiles file and a
# PMTiles file to zoom 3, copies the MVT directory without its metadata.json, and has tippecanoe write the 1:10m
# states and provinces to zoom 4 as an MBTiles file with feature ids, a PMTiles file without tilestats and an
# uncompressed tile directory; then compares geoplumb's mvt, mbtiles and pmtiles sources and `geoplumb info` with
# OGR's MVT, MBTiles and PMTiles drivers.
# thresholds, fixed before the first run:
# read: geoplumb run from each layer to a .gpkg in EPSG:3857 holds as many features as OGR reads, the n-th in fid
# order matching OGR's n-th in fid order: the same field names, every value equal, the same geometry type,
# polygons with a symmetric difference under 1e-9 of their area, lines with a length within 1e-9 of OGR's and
# every OGR vertex within 1e-6 m of geoplumb's line, points equal. A polygon outside those limits is counted apart
# when OGR's clip of the tile's unclipped feature (OGR_MVT_CLIP=NO) to the tile is a geometry collection and OGR's
# read equals its polygons without the third, which gdal's SanitizeClippedGeometry loses, while geoplumb's equals
# all of them;
# info: geoplumb info on each tileset names the layers ogrinfo -so -al -json does, each with the same feature
# count, geometry type, epsg code, field names and field types, and an extent within 1e-6 m of ogrinfo's
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces"
command -v tippecanoe >/dev/null || { echo "INCONCLUSIVE: tippecanoe is not installed"; exit 1; }
for driver in MVT MBTiles PMTiles; do
  ogrinfo --formats | grep "^ *$driver " >/dev/null || { echo "INCONCLUSIVE: this GDAL has no $driver driver"; exit 1; }
done

python3 -I - "$countries" "$work/source.gpkg" <<'EOF' || { echo "FAIL: ogr writes source.gpkg"; exit 1; }
import sys

from osgeo import ogr

ogr.UseExceptions()
source = ogr.Open(sys.argv[1])
countries = source.GetLayer()
dataset = ogr.GetDriverByName("GPKG").CreateDataSource(sys.argv[2])
reference = countries.GetSpatialRef()
layers = {
    "countries": (ogr.wkbMultiPolygon, [("NAME", ogr.OFTString, ogr.OFSTNone), ("pop", ogr.OFTInteger64, ogr.OFSTNone),
                                        ("gdp_ratio", ogr.OFTReal, ogr.OFSTNone),
                                        ("european", ogr.OFTInteger, ogr.OFSTBoolean)]),
    "centroids": (ogr.wkbPoint, [("NAME", ogr.OFTString, ogr.OFSTNone), ("rank", ogr.OFTInteger, ogr.OFSTNone)]),
    "borders": (ogr.wkbUnknown, [("ISO_A3", ogr.OFTString, ogr.OFSTNone)]),
}
created = {}
for name, (geometry_type, fields) in layers.items():
    layer = dataset.CreateLayer(name, reference, geometry_type)
    for field, kind, subtype in fields:
        definition = ogr.FieldDefn(field, kind)
        definition.SetSubType(subtype)
        layer.CreateField(definition)
    created[name] = layer
for index, country in enumerate(countries):
    geometry = country.GetGeometryRef()
    rows = {
        "countries": ({"NAME": country["NAME"], "pop": int(country["POP_EST"]) * 1000,
                       "gdp_ratio": country["GDP_MD"] / 7, "european": int(country["CONTINENT"] == "Europe")},
                      ogr.ForceToMultiPolygon(geometry.Clone())),
        "centroids": ({"NAME": country["NAME"], "rank": index}, geometry.PointOnSurface()),
        "borders": ({"ISO_A3": country["ISO_A3"]}, geometry.Boundary()),
    }
    for name, (values, shape) in rows.items():
        feature = ogr.Feature(created[name].GetLayerDefn())
        for field, value in values.items():
            feature.SetField(field, value)
        feature.SetGeometry(shape)
        created[name].CreateFeature(feature)
dataset = None
EOF

for format in MVT MBTiles PMTiles; do
  target=$work/gdal.${format,,}
  [ "$format" = MVT ] && target=$work/gdal_mvt
  ogr2ogr -q -f "$format" "$target" "$work/source.gpkg" -dsco MAXZOOM=3 || { echo "FAIL: ogr2ogr -f $format"; exit 1; }
done
cp -r "$work/gdal_mvt" "$work/bare_mvt" && rm "$work/bare_mvt/metadata.json"
tippecanoe_common=(-q -f -l provinces -Z0 -z4 --no-tile-size-limit --no-feature-limit -y name -y area_sqkm -y scalerank -y latitude)
tippecanoe "${tippecanoe_common[@]}" --generate-ids -o "$work/tippecanoe.mbtiles" "$provinces" \
  || { echo "FAIL: tippecanoe mbtiles"; exit 1; }
tippecanoe "${tippecanoe_common[@]}" --no-tile-stats -o "$work/tippecanoe.pmtiles" "$provinces" \
  || { echo "FAIL: tippecanoe pmtiles"; exit 1; }
tippecanoe "${tippecanoe_common[@]}" --no-tile-compression -e "$work/tippecanoe_mvt" "$provinces" \
  || { echo "FAIL: tippecanoe directory"; exit 1; }

tilesets=(
  "gdal_mvt|mvt|$work/gdal_mvt/3|countries centroids borders"
  "bare_mvt|mvt|$work/bare_mvt/3|countries centroids borders"
  "gdal_mbtiles|mbtiles|$work/gdal.mbtiles|countries centroids borders"
  "gdal_pmtiles|pmtiles|$work/gdal.pmtiles|countries centroids borders"
  "tippecanoe_mbtiles|mbtiles|$work/tippecanoe.mbtiles|provinces"
  "tippecanoe_pmtiles|pmtiles|$work/tippecanoe.pmtiles|provinces"
  "tippecanoe_mvt|mvt|$work/tippecanoe_mvt/4|provinces"
)
: >"$work/layers.toml"
for entry in "${tilesets[@]}"; do
  IFS='|' read -r tileset kind path layers <<<"$entry"
  for layer in $layers; do
    printf '[[layer]]\nname = "%s_%s"\nsource = { kind = "%s", path = "%s", layer = "%s" }\n\n' \
      "$tileset" "$layer" "$kind" "$path" "$layer" >>"$work/layers.toml"
  done
done

world=-20037508.342789244,-20037508.342789244,20037508.342789244,20037508.342789244
for entry in "${tilesets[@]}"; do
  IFS='|' read -r tileset _ path layers <<<"$entry"
  for layer in $layers; do
    "$geoplumb" run "$work/layers.toml" "${tileset}_$layer" "--bbox=$world" --crs EPSG:3857 --resolution 1 \
      -o "$work/${tileset}_$layer.gpkg" >"$work/run.log" 2>&1 || { cat "$work/run.log"; echo "FAIL: run ${tileset}_$layer"; exit 1; }
  done
  "$geoplumb" info "$path" >"$work/$tileset.info" 2>&1 || { cat "$work/$tileset.info"; echo "FAIL: geoplumb info $tileset"; exit 1; }
  ogrinfo -so -al -json "$path" >"$work/$tileset.ogrinfo" || { echo "FAIL: ogrinfo $tileset"; exit 1; }
done

python3 -I - "$work" "${tilesets[@]}" <<'EOF'
import json
import math
import sys
from pathlib import Path

from osgeo import gdal, ogr

ogr.UseExceptions()
work = Path(sys.argv[1])
tilesets = [entry.split("|") for entry in sys.argv[2:]]
failures = []
zooms = {"gdal": 3, "bare": 3, "tippecanoe": 4}
half_world = 6378137.0 * math.pi


def tile_of(kind, fid, zoom):
    # gdal numbers a directory's tile x-major and an mbtiles or pmtiles tile y-major in the low 2 * zoom bits
    low = fid & ((1 << 2 * zoom) - 1)
    high, low_bits = low >> zoom, low & ((1 << zoom) - 1)
    return (high, low_bits) if kind == "mvt" else (low_bits, high)


def gdal_clip_box(zoom, x, y):
    # the corners gdal's OGRMVTLayer puts in m_oClipPoly, in its order
    size = 2 * half_world / (1 << zoom)
    left, top = -half_world + x * size, half_world - y * size
    right, bottom = left + 4096 * size / 4096, top - 4096 * size / 4096
    ring = ogr.Geometry(ogr.wkbLinearRing)
    for corner in [(left, bottom), (left, top), (right, top), (right, bottom), (left, bottom)]:
        ring.AddPoint_2D(*corner)
    box = ogr.Geometry(ogr.wkbPolygon)
    box.AddGeometry(ring)
    return box


def multipolygon(polygons):
    collected = ogr.Geometry(ogr.wkbMultiPolygon)
    for polygon in polygons:
        collected.AddGeometry(polygon)
    return collected


unclipped_cache = {}


def gdal_dropped_third_polygon(tileset, kind, path, layer_name, their_feature, our_geometry, fields):
    # when geos returns a geometry collection, gdal's SanitizeClippedGeometry loses the third polygon in it:
    # std::move empties poTargetSingleGeom, so the third polygon lands there and is never added
    zoom = zooms[tileset.split("_")[0]]
    key = (tileset, layer_name)
    if key not in unclipped_cache:
        by_tile = {}
        # gdal's MVT directory layer opens its tiles without passing on the CLIP open option
        with gdal.config_option("OGR_MVT_CLIP", "NO"):
            dataset = gdal.OpenEx(path, gdal.OF_VECTOR)
            for feature in dataset.GetLayerByName(layer_name):
                by_tile.setdefault(tile_of(kind, feature.GetFID(), zoom), []).append(feature.Clone())
        unclipped_cache[key] = by_tile
    x, y = tile_of(kind, their_feature.GetFID(), zoom)
    box = gdal_clip_box(zoom, x, y)
    for candidate in unclipped_cache[key].get((x, y), []):
        if any(value(candidate, field) != value(their_feature, field) for field in fields):
            continue
        clipped = candidate.GetGeometryRef().Intersection(box)
        if clipped.GetGeometryName() != "GEOMETRYCOLLECTION":
            continue
        polygons = [part.Clone() for part in clipped if part.GetGeometryName() == "POLYGON"]
        if len(polygons) < 3:
            continue
        kept = multipolygon(polygons[:2] + polygons[3:])
        whole = multipolygon(polygons)
        if (kept.SymDifference(their_feature.GetGeometryRef()).GetArea() < 1e-9 * kept.GetArea()
                and whole.SymDifference(our_geometry).GetArea() < 1e-9 * whole.GetArea()):
            return True
    return False


def vertices(geometry):
    if geometry.GetGeometryCount():
        for index in range(geometry.GetGeometryCount()):
            yield from vertices(geometry.GetGeometryRef(index))
    else:
        yield from geometry.GetPoints() or []


def geometry_difference(ours, theirs):
    # a difference of 1 or more fails: the relative area or length difference over 1e-9, the vertex distance over 1e-6 m
    if theirs.GetDimension() == 2:
        # gdal's clipped tile polygons can touch themselves, which geos refuses to overlay
        ours, theirs = [g if g.IsValid() else g.MakeValid() for g in (ours, theirs)]
        return ours.SymDifference(theirs).GetArea() / theirs.GetArea() / 1e-9
    if theirs.GetDimension() == 0:
        ours_points = sorted((x, y) for x, y, *_ in vertices(ours))
        theirs_points = sorted((x, y) for x, y, *_ in vertices(theirs))
        if ours_points != theirs_points:
            return float("inf")
        return 0.0
    length = theirs.Length()
    worst = abs(ours.Length() - length) / length / 1e-9
    for x, y, *_ in vertices(theirs):
        worst = max(worst, ours.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")) / 1e-6)
    return worst


def value(feature, name):
    if name not in [feature.GetFieldDefnRef(i).GetName() for i in range(feature.GetFieldCount())]:
        return None
    if not feature.IsFieldSetAndNotNull(name):
        return None
    got = feature.GetField(name)
    return int(got) if isinstance(got, bool) else got


for tileset, kind, path, layers in tilesets:
    theirs_dataset = ogr.Open(path)
    for layer_name in layers.split():
        before = len(failures)
        label = f"{tileset} {layer_name}"
        theirs_layer = theirs_dataset.GetLayerByName(layer_name)
        theirs = sorted((feature.Clone() for feature in theirs_layer), key=lambda feature: feature.GetFID())
        ours_dataset = ogr.Open(str(work / f"{tileset}_{layer_name}.gpkg"))
        ours = [feature.Clone() for feature in ours_dataset.GetLayer(0)]
        definition = theirs_layer.GetLayerDefn()
        their_fields = [definition.GetFieldDefn(i).GetName() for i in range(definition.GetFieldCount())]
        our_definition = ours_dataset.GetLayer(0).GetLayerDefn()
        our_fields = [our_definition.GetFieldDefn(i).GetName() for i in range(our_definition.GetFieldCount())]
        if set(our_fields) != set(their_fields):
            failures.append(f"{label}: fields {sorted(our_fields)}, ogr {sorted(their_fields)}")
        if len(ours) != len(theirs):
            failures.append(f"{label}: geoplumb {len(ours)} features, ogr {len(theirs)}")
        worst = 0.0
        gdal_drops = 0
        for our_feature, their_feature in zip(ours, theirs):
            for field in their_fields:
                expected, got = value(their_feature, field), value(our_feature, field)
                if got != expected:
                    failures.append(f"{label} fid {their_feature.GetFID()} {field}: geoplumb {got!r}, ogr {expected!r}")
            our_geometry, their_geometry = our_feature.GetGeometryRef(), their_feature.GetGeometryRef()
            if our_geometry.GetGeometryName() != their_geometry.GetGeometryName():
                failures.append(f"{label} fid {their_feature.GetFID()}: geoplumb {our_geometry.GetGeometryName()}, "
                                f"ogr {their_geometry.GetGeometryName()}")
                continue
            difference = geometry_difference(our_geometry, their_geometry)
            if difference >= 1 and their_geometry.GetDimension() == 2 and gdal_dropped_third_polygon(
                    tileset, kind, path, layer_name, their_feature, our_geometry, their_fields):
                gdal_drops += 1
                continue
            worst = max(worst, difference)
            if difference >= 1:
                failures.append(f"{label} fid {their_feature.GetFID()}: geometry differs by {difference:.3g}")
        print(f"RESULT read {label}: geoplumb {len(ours)} features against ogr {len(theirs)}, {len(their_fields)} "
              f"fields, {gdal_drops} polygons gdal loses a part of, largest other geometry difference {worst:.3g} of the threshold {'PASS' if len(failures) == before else 'FAIL'}")


def geoplumb_layers(text):
    parsed = {}
    for block in text.strip().split("\n\n"):
        layer = {"fields": {}}
        for line in block.strip().splitlines():
            if line.startswith("- "):
                field, kind = line[2:].rsplit(": ", 1)
                layer["fields"][field] = kind
            elif line != "fields:":
                key, text_value = line.split(": ", 1)
                layer[key] = text_value
        parsed[layer["layer"]] = layer
    return parsed


for tileset, _, _, _ in tilesets:
    mine = geoplumb_layers((work / f"{tileset}.info").read_text())
    ogrs = {layer["name"]: layer for layer in json.loads((work / f"{tileset}.ogrinfo").read_text())["layers"]}
    if sorted(mine) != sorted(ogrs):
        failures.append(f"info {tileset}: layers {sorted(mine)}, ogrinfo {sorted(ogrs)}")
    for name in sorted(set(mine) & set(ogrs)):
        before = len(failures)
        layer, theirs = mine[name], ogrs[name]
        geometry_field = theirs["geometryFields"][0]
        if int(layer["features"]) != theirs["featureCount"]:
            failures.append(f"info {tileset} {name}: {layer['features']} features, ogrinfo {theirs['featureCount']}")
        if layer["geometry"] != geometry_field["type"]:
            failures.append(f"info {tileset} {name}: geometry {layer['geometry']}, ogrinfo {geometry_field['type']}")
        projjson = geometry_field["coordinateSystem"]["projjson"]
        code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else "none"
        if layer["crs"] != code:
            failures.append(f"info {tileset} {name}: crs {layer['crs']}, ogrinfo {code}")
        extent = [float(part) for part in layer["extent"].split(", ")]
        worst_extent = max(abs(a - b) for a, b in zip(extent, geometry_field["extent"]))
        if worst_extent > 1e-6:
            failures.append(f"info {tileset} {name}: extent {extent}, ogrinfo {geometry_field['extent']}")
        ogr_fields = {f["name"]: f"{f['type']}({f['subType']})" if f.get("subType") else f["type"]
                      for f in theirs["fields"]}
        if layer["fields"] != ogr_fields:
            failures.append(f"info {tileset} {name}: fields {layer['fields']}, ogrinfo {ogr_fields}")
        print(f"RESULT info {tileset} {name}: {layer['features']} features, {layer['geometry']}, {layer['crs']}, "
              f"{len(layer['fields'])} fields, largest extent difference {worst_extent:.3g} "
              f"{'PASS' if len(failures) == before else 'FAIL'}")

for failure in failures[:40]:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
