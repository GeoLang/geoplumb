#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/tileset-write.sh
# writes raster and vector tilesets with geoplumb pyramid -o .mbtiles and -o .pmtiles and the same tiles as a directory.
# raster: copernicus glo-30 n46 e007 warped by gdalwarp onto the zoom 12 pixel grid in EPSG:3857 and scaled to bytes, with
# nodata, zooms 9 to 12, against gdal's read and gdal_translate -of MBTILES with gdaladdo.
# vector: natural earth 1:110m countries, their borders as lines and a point on each, zooms 0 to 4, against gdal's read
# and ogr2ogr -f MBTILES.
# thresholds, fixed before the first run:
# every tile of both archives is the directory's tile byte for byte, mvt after gunzip, at the same z/x/y, and no other;
# the protomaps python reader opens every .pmtiles, whose tiles are stored in the order of their ids;
# gdal's read of the raster .mbtiles at each zoom equals the directory's png tiles in alpha and in the gray of every
# opaque pixel, and gdal_translate's .mbtiles in both at the top zoom, with the same geotransform;
# the metadata has every item gdal's has but description, version, scheme and the attribute values of tilestats, with the
# same format, type, minzoom, maxzoom, vector_layers fields and tilestats count, geometry, names and types, and with
# bounds equal to --bbox;
# ogr reads every vector tileset with the source's fields in alphabetical order, integer fields as integers, and every
# feature with the source's values; a polygon's symmetric difference with the source is at most its boundary's length
# times two tile units, a line or point is within two tile units of the source;
# geoplumb's mbtiles and pmtiles sources read back as many features as ogr, with equal values
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
command -v uv >/dev/null || { echo "INCONCLUSIVE: no uv to run the pmtiles reader"; exit 1; }
formats=$(ogrinfo --formats)
for driver in MBTiles PMTiles; do
  grep -q " $driver " <<<"$formats" || { echo "INCONCLUSIVE: gdal has no $driver driver"; exit 1; }
done
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$countries"

read -r west south east north pixel < <(python3 -I -c '
zoom, column, row, tiles = 12, 2128, 1448, 4
half_world = 20037508.342789244
tile = 2 * half_world / 2 ** zoom
west, north = -half_world + column * tile, half_world - row * tile
print(*map(repr, [west, north - tiles * tile, west + tiles * tile, north, tile / 256]))')
gdalwarp -q -t_srs EPSG:3857 -te "$west" "$south" "$east" "$north" -tr "$pixel" "$pixel" -r bilinear "$dem" \
  "$work/warped.tif" || { echo "FAIL: gdalwarp"; exit 1; }
python3 -I - "$work" "$countries" <<'EOF' || { echo "FAIL: writing the sources"; exit 1; }
import json
import sys
from pathlib import Path

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
work = Path(sys.argv[1])
warped = gdal.Open(str(work / "warped.tif"))
heights = warped.ReadAsArray().astype(numpy.float64)
scaled = numpy.clip(numpy.round((heights - 300) / 16), 1, 255).astype(numpy.uint8)
scaled[heights < 1000] = 0
raster = gdal.GetDriverByName("GTiff").Create(str(work / "dem.tif"), scaled.shape[1], scaled.shape[0], 1, gdal.GDT_Byte)
raster.SetGeoTransform(warped.GetGeoTransform())
raster.SetProjection(warped.GetProjection())
raster.GetRasterBand(1).SetNoDataValue(0)
raster.GetRasterBand(1).WriteArray(scaled)
origin_x, pixel, _, origin_y, _, _ = warped.GetGeoTransform()
mercator, wgs84 = osr.SpatialReference(), osr.SpatialReference()
mercator.ImportFromEPSG(3857)
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
to_degrees = osr.CoordinateTransformation(mercator, wgs84)
corners = [to_degrees.TransformPoint(origin_x + column * pixel, origin_y - row * pixel)[:2]
           for column, row in [(0.5, scaled.shape[0] - 0.5), (scaled.shape[1] - 0.5, 0.5)]]
(work / "bbox.txt").write_text(",".join(repr(number) for corner in corners for number in corner))

kept = ["ISO_A3_EH", "LABEL_X", "MAPCOLOR7", "NAME", "POP_EST"]
features = []
for index, feature in enumerate(json.load(open(sys.argv[2]))["features"]):
    properties = {name: feature["properties"][name] for name in kept}
    properties.update(KEY=index, POP_EST=int(properties["POP_EST"]), large=index % 2 == 0)
    features.append((dict(sorted(properties.items())), ogr.CreateGeometryFromJson(json.dumps(feature["geometry"]))))
for name, geometry_of in [("countries", lambda g: g), ("borders", lambda g: g.Boundary()), ("labels", lambda g: g.PointOnSurface())]:
    layer = [(properties, geometry_of(geometry)) for properties, geometry in features]
    json.dump({"type": "FeatureCollection", "features": [
        {"type": "Feature", "id": index, "properties": {**properties, "KEY": index}, "geometry": json.loads(geometry.ExportToJson())}
        for index, (properties, geometry) in enumerate(layer)]}, open(work / f"{name}.geojson", "w"))
EOF
raster_bbox=$(cat "$work/bbox.txt")
{
  printf '[[layer]]\nname = "dem"\nsource = { kind = "cog", path = "%s/dem.tif" }\ngray = { min = 0.0, max = 255.0 }\n' "$work"
  for name in countries borders labels; do
    printf '[[layer]]\nname = "%s"\nsource = { kind = "geojson", path = "%s/%s.geojson" }\n' "$name" "$work" "$name"
    for archive in mbtiles pmtiles; do
      printf '[[layer]]\nname = "%s_%s"\nsource = { kind = "%s", path = "%s/%s.%s" }\n' "$name" "$archive" "$archive" "$work" "$name" "$archive"
    done
  done
} >"$work/layers.toml"

failed=0
for layer in dem countries borders labels; do
  zooms=(--bbox=-180,-85,180,84 --max-zoom 4)
  [ "$layer" = dem ] && zooms=(--bbox "$raster_bbox" --min-zoom 9 --max-zoom 12)
  for output in "$layer" "$layer.mbtiles" "$layer.pmtiles"; do
    "$geoplumb" pyramid "$work/layers.toml" "$layer" "${zooms[@]}" -o "$work/$output" >"$work/run.log" 2>&1 \
      || { cat "$work/run.log"; echo "FAIL: geoplumb pyramid -o $output"; exit 1; }
  done
done
# gdal's MBTILES driver writes a nodata cell as an opaque 0, and keeps an alpha band
gdal_translate -q -b 1 -b mask -colorinterp gray,alpha -a_nodata none "$work/dem.tif" "$work/dem_alpha.tif" || exit 2
gdal_translate -q -of MBTILES -co TILE_FORMAT=PNG "$work/dem_alpha.tif" "$work/gdal_dem.mbtiles" || { echo "FAIL: gdal_translate"; exit 1; }
gdaladdo -q -r average "$work/gdal_dem.mbtiles" 2 4 8 || { echo "FAIL: gdaladdo"; exit 1; }
for layer in countries borders labels; do
  ogr2ogr -q -f MBTILES -dsco MAXZOOM=4 "$work/gdal_$layer.mbtiles" "$work/$layer.geojson" -nln "$layer" || { echo "FAIL: ogr2ogr $layer"; exit 1; }
  for archive in mbtiles pmtiles; do
    "$geoplumb" run "$work/layers.toml" "${layer}_$archive" --bbox=-20037508.342789244,-20037508.342789244,20037508.342789244,20037508.342789244 \
      --crs EPSG:3857 --resolution 9783.939620502561 -o "$work/back_${layer}_$archive.gpkg" >"$work/run.log" 2>&1 \
      || { cat "$work/run.log"; echo "FAIL: geoplumb run ${layer}_$archive"; failed=1; }
  done
done

python3 -I - "$work" "$raster_bbox" <<'EOF' || failed=1
import gzip
import json
import math
import sqlite3
import sys
from pathlib import Path

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
work = Path(sys.argv[1])
raster_bbox = [float(number) for number in sys.argv[2].split(",")]
failures = []


def check(holds, message):
    if not holds:
        failures.append(message)


def report(name, text, before):
    for failure in failures[before:before + 5]:
        print("FAIL:", failure)
    print(f"RESULT {name}: {text} {'PASS' if len(failures) == before else 'FAIL'}")


def directory_tiles(layer):
    return {(int(path.parts[-3]), int(path.parts[-2]), int(path.stem)): path.read_bytes()
            for path in (work / layer).rglob("*") if path.is_file()}


def mbtiles_content(path):
    database = sqlite3.connect(path)
    tiles = {(z, x, 2 ** z - 1 - row): data for z, x, row, data in database.execute("SELECT * FROM tiles")}
    return tiles, dict(database.execute("SELECT * FROM metadata")), database.execute("PRAGMA application_id").fetchone()[0]


for layer in ["dem", "countries", "borders", "labels"]:
    before = len(failures)
    tiles, metadata, application_id = mbtiles_content(work / f"{layer}.mbtiles")
    gdal_tiles, gdal_metadata, _ = mbtiles_content(work / f"gdal_{layer}.mbtiles")
    if layer != "dem":
        check(all(data[:2] == b"\x1f\x8b" for data in tiles.values()), f"{layer}: a tile that is not gzip")
        tiles = {tile: gzip.decompress(data) for tile, data in tiles.items()}
    expected = directory_tiles(layer)
    check(tiles == expected, f"{layer}.mbtiles: the tiles are not the directory's")
    check(application_id == 0x4D504258, f"{layer}.mbtiles: application id {application_id:#x}")
    missing = set(gdal_metadata) - set(metadata) - {"description", "version", "scheme"}
    check(not missing, f"{layer}.mbtiles: metadata has no {missing}")
    for item in ["format", "type", "minzoom", "maxzoom"]:
        wanted = "9" if layer == "dem" and item == "minzoom" else gdal_metadata[item]
        check(metadata[item] == wanted, f"{layer}.mbtiles: {item} {metadata[item]}, gdal's {wanted}")
    wanted_bounds = raster_bbox if layer == "dem" else [-180, -85, 180, 84]
    check([float(number) for number in metadata["bounds"].split(",")] == wanted_bounds, f"{layer}.mbtiles: bounds {metadata['bounds']}")
    if layer != "dem":
        ours, theirs = json.loads(metadata["json"]), json.loads(gdal_metadata["json"])
        check([(l["id"], l["fields"], l["minzoom"], l["maxzoom"]) for l in ours["vector_layers"]]
              == [(l["id"], l["fields"], l["minzoom"], l["maxzoom"]) for l in theirs["vector_layers"]],
              f"{layer}.mbtiles: vector_layers {ours['vector_layers']}, gdal's {theirs['vector_layers']}")
        stats = lambda root: [(l["layer"], l["count"], l["geometry"], l["attributeCount"],
                               sorted((a["attribute"], a["type"], a.get("min"), a.get("max")) for a in l["attributes"]))
                              for l in root["tilestats"]["layers"]]
        check(stats(ours) == stats(theirs), f"{layer}.mbtiles: tilestats {stats(ours)}, gdal's {stats(theirs)}")
    report(f"{layer}.mbtiles", f"{len(tiles)} tiles equal to the directory's, {len(gdal_tiles)} in gdal's, metadata", before)

before = len(failures)
expected = directory_tiles("dem")
half_world = 20037508.342789244


def mosaic(zoom):
    # gray and alpha of every directory tile of the zoom, and the x and y of the mosaic's first tile
    chosen = [tile for tile in expected if tile[0] == zoom]
    first_x, first_y = min(x for _, x, _ in chosen), min(y for _, _, y in chosen)
    columns, rows = max(x for _, x, _ in chosen) - first_x + 1, max(y for _, _, y in chosen) - first_y + 1
    pixels = numpy.zeros((2, rows * 256, columns * 256), numpy.uint8)
    for _, x, y in chosen:
        read = gdal.Open(str(work / f"dem/{zoom}/{x}/{y}.png")).ReadAsArray()
        pixels[:, (y - first_y) * 256:(y - first_y + 1) * 256, (x - first_x) * 256:(x - first_x + 1) * 256] = read
    return pixels, first_x, first_y


compared = 0
for zoom in range(12, 8, -1):
    wanted, first_x, first_y = mosaic(zoom)
    dataset = gdal.OpenEx(str(work / "dem.mbtiles"), open_options=[f"ZOOM_LEVEL={zoom}", "USE_BOUNDS=NO", "BAND_COUNT=2"])
    x, pixel, _, y, _, _ = dataset.GetGeoTransform()
    tile = 2 * half_world / 2 ** zoom
    column, row = round((x + half_world) / tile * 256) - first_x * 256, round((half_world - y) / tile * 256) - first_y * 256
    check(abs(pixel - tile / 256) < 1e-9, f"dem.mbtiles zoom {zoom}: pixel size {pixel}")
    read = dataset.ReadAsArray()
    padded = numpy.zeros((2, read.shape[1] + abs(row), read.shape[2] + abs(column)), numpy.uint8)
    check(row <= 0 and column <= 0 and read.shape[1] + row >= wanted.shape[1], f"dem.mbtiles zoom {zoom}: gdal reads {read.shape} at {column}, {row}")
    ours = read[:, -row:-row + wanted.shape[1], -column:-column + wanted.shape[2]]
    opaque = wanted[1] > 0
    check(numpy.array_equal(ours[1], wanted[1]) and numpy.array_equal(ours[0][opaque], wanted[0][opaque]),
          f"dem.mbtiles zoom {zoom}: gdal's read differs from the png tiles")
    compared += wanted[1].size
theirs = gdal.OpenEx(str(work / "gdal_dem.mbtiles"), open_options=["BAND_COUNT=2"])
b = theirs.ReadAsArray()
x, pixel, _, y, _, _ = theirs.GetGeoTransform()
wanted, first_x, first_y = mosaic(12)
column, row = (x + half_world) / pixel - first_x * 256, (half_world - y) / pixel - first_y * 256
check(abs(column - round(column)) < 1e-6 and abs(row - round(row)) < 1e-6, f"gdal_translate's pixels are at {column}, {row}")
a = wanted[:, round(row):round(row) + b.shape[1], round(column):round(column) + b.shape[2]]
check(a.shape == b.shape == (2, 1024, 1024), f"dem: {a.shape} pixels where gdal_translate has {b.shape}")
if a.shape == b.shape:
    opaque = b[1] > 0
    check(0.01 < 1 - opaque.mean() < 0.99, "the raster has no nodata to show the alpha")
    check(numpy.array_equal(a[1], b[1]) and numpy.array_equal(a[0][opaque], b[0][opaque]), "dem.mbtiles: differs from gdal_translate's")
report("dem.mbtiles read", f"{compared} pixels in 4 zooms equal to the png tiles, {a[1].size} at zoom 12 equal to gdal_translate's", before)

wgs84, mercator = osr.SpatialReference(), osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
mercator.ImportFromEPSG(3857)
to_mercator = osr.CoordinateTransformation(wgs84, mercator)
world = ogr.CreateGeometryFromWkt(f"POLYGON(({-half_world} {-half_world},{half_world} {-half_world},{half_world} {half_world},{-half_world} {half_world},{-half_world} {-half_world}))")
# web mercator tiles end at this latitude
edge = 85.0511287798066
clip = ogr.CreateGeometryFromWkt(f"POLYGON((-180 {-edge},180 {-edge},180 {edge},-180 {edge},-180 {-edge}))")
tile_unit = 2 * half_world / 2 ** 4 / 4096
for layer in ["countries", "borders", "labels"]:
    for archive in ["mbtiles", "pmtiles"]:
        before = len(failures)
        source_dataset = ogr.Open(str(work / f"{layer}.geojson"))
        source = {}
        for feature in source_dataset.GetLayer(0):
            geometry = feature.GetGeometryRef().Intersection(clip) if layer != "labels" else feature.GetGeometryRef().Clone()
            if geometry.GetGeometryType() == ogr.wkbGeometryCollection:
                # a polygon that touches the clip edge leaves lines beside its area
                geometry = ogr.ForceToMultiPolygon(geometry.Buffer(0))
            geometry.Transform(to_mercator)
            source[feature["KEY"]] = (json.loads(feature.ExportToJson())["properties"], geometry)
        dataset = gdal.OpenEx(str(work / f"{layer}.{archive}"), gdal.OF_VECTOR)
        read_layer = dataset.GetLayer(0)
        fields = [(field.GetName(), field.GetTypeName()) for field in read_layer.schema if field.GetName() != "mvt_id"]
        wanted_fields = [("ISO_A3_EH", "String"), ("KEY", "Integer"), ("LABEL_X", "Real"), ("MAPCOLOR7", "Integer"),
                         ("NAME", "String"), ("POP_EST", "Integer"), ("large", "Integer")]
        check(fields == wanted_fields, f"{layer}.{archive}: fields {fields}")
        pieces, count = {}, 0
        for feature in read_layer:
            count += 1
            properties = json.loads(feature.ExportToJson())["properties"]
            check(properties.pop("mvt_id") == properties["KEY"], f"{layer}.{archive}: feature {properties['KEY']} has another id")
            wanted = source[properties["KEY"]][0]
            check({k: v for k, v in properties.items() if v is not None} == {k: v for k, v in wanted.items() if v is not None},
                  f"{layer}.{archive}: {properties}, the source's {wanted}")
            geometry = feature.GetGeometryRef()
            pieces.setdefault(properties["KEY"], []).append((geometry if geometry.IsValid() else geometry.MakeValid()).Clone())
        check(set(pieces) == set(source), f"{layer}.{archive}: features {set(source) ^ set(pieces)} in one only")
        largest = 0
        for key, parts in pieces.items():
            merged = parts[0]
            for part in parts[1:]:
                merged = merged.Union(part)
            geometry = source[key][1]
            if layer == "countries":
                limit = 2 * tile_unit * geometry.Boundary().Length()
                share = merged.SymmetricDifference(geometry).GetArea() / limit
            else:
                # every vertex of the tiles near the source, and of the source near the tiles
                points = lambda g: [g.GetPoint_2D(0)] if g.GetGeometryCount() == 0 and g.GetPointCount() == 1 else (
                    g.GetPoints() if g.GetGeometryCount() == 0 else [p for i in range(g.GetGeometryCount()) for p in points(g.GetGeometryRef(i))])
                distance = lambda from_geometry, to_geometry: max(
                    ogr.CreateGeometryFromWkt(f"POINT({p[0]!r} {p[1]!r})").Distance(to_geometry) for p in points(from_geometry))
                share = max(distance(merged, geometry), distance(geometry, merged)) / (2 * tile_unit)
            largest = max(largest, share)
            check(share <= 1, f"{layer}.{archive}: feature {key} is {share:.2f} of the limit off the source")
        back_dataset = ogr.Open(str(work / f"back_{layer}_{archive}.gpkg"))
        back = back_dataset.GetLayer(0)
        check(back.GetFeatureCount() == count, f"{layer}.{archive}: geoplumb reads {back.GetFeatureCount()} features, ogr {count}")
        for feature in back:
            properties = json.loads(feature.ExportToJson())["properties"]
            wanted = source[properties["KEY"]][0]
            check(all(properties[name] == value for name, value in wanted.items() if value is not None), f"{layer}.{archive}: geoplumb reads {properties}")
        report(f"{layer}.{archive} read", f"{count} tile features of {len(pieces)} features, values equal, geometry at most "
               f"{largest:.2f} of the limit off", before)
sys.exit(3 if failures else 0)
EOF

mkdir "$work/python" && cat >"$work/python/archives.py" <<'EOF'
import gzip
import sys
from pathlib import Path

from pmtiles.reader import MmapSource, Reader, all_tiles

work = Path(sys.argv[1])
failures = []
for layer in ["dem", "countries", "borders", "labels"]:
    expected = {(int(path.parts[-3]), int(path.parts[-2]), int(path.stem)): path.read_bytes()
                for path in (work / layer).rglob("*") if path.is_file()}
    with open(work / f"{layer}.pmtiles", "rb") as file:
        source = MmapSource(file)
        header, metadata = Reader(source).header(), Reader(source).metadata()
        tiles = {tile: data for tile, data in all_tiles(source)}
        looked_up = {tile: Reader(source).get(*tile) for tile in expected}
    decode = (lambda data: data) if layer == "dem" else gzip.decompress
    if {tile: decode(data) for tile, data in tiles.items()} != expected or tiles != looked_up:
        failures.append(f"{layer}.pmtiles: the tiles are not the directory's")
    bounds = [header[f"{side}_e7"] / 1e7 for side in ["min_lon", "min_lat", "max_lon", "max_lat"]]
    wanted = [float(number) for number in sys.argv[2].split(",")] if layer == "dem" else [-180, -85, 180, 84]
    if any(abs(a - b) > 1e-7 for a, b in zip(bounds, wanted)) or not header["clustered"]:
        failures.append(f"{layer}.pmtiles: bounds {bounds}, clustered {header['clustered']}")
    if (header["min_zoom"], header["max_zoom"]) != ((9, 12) if layer == "dem" else (0, 4)):
        failures.append(f"{layer}.pmtiles: zooms {header['min_zoom']} to {header['max_zoom']}")
    if ("vector_layers" in metadata) != (layer != "dem"):
        failures.append(f"{layer}.pmtiles: metadata {metadata}")
    print(f"RESULT {layer}.pmtiles: {len(tiles)} tiles, {header['tile_contents_count']} stored, tile type {header['tile_type'].name}, "
          f"compression {header['tile_compression'].name} {'FAIL' if failures else 'PASS'}")
for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
uv run --no-project -q --with pmtiles python -I "$work/python/archives.py" "$work" "$raster_bbox" || failed=1

if [ "$failed" = 0 ]; then echo "PROOF PASS"; else echo "PROOF FAIL: see the FAIL lines above"; exit 1; fi
