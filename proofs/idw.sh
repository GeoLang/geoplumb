#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/idw.sh
# grids points with an idw layer over a las source and with gdal_grid -a invdist over the same points in a geopackage:
# 40000 points over 50 km of utm 32n, seeded random but for one at each corner, each taking the height of copernicus
# glo-30 n46 e007 warped to utm 32n at 30 m under it. an idw layer computes on its las source's grid, anchored at the
# points' north-west corner with the mean point spacing, 250 m here, as pixel size, so geoplumb run writes the middle
# 30 km on the layer's own grid and gdal_grid gets that grid through -txe, -tye and -outsize. the cases are the op's
# defaults, power 2 with a 4 pixel radius and 1 point, against
# invdist:power=2:smoothing=0:radius1=1000:radius2=1000:max_points=0:min_points=1, power 3 with 1 pixel and 2 points,
# and power 1 with 8 pixels and 1 point.
# thresholds:
# in every case at least 50% of gdal's cells are valid, and in the 1 pixel case at least 1% are nodata;
# geoplumb run gives one float64 band on gdal's grid with the same nodata cells as gdal_grid's, and every other cell
# within a relative 1e-13 of gdal's: gdal_grid weighs a point by 1 / pow(d², power / 2) and sums the points in file
# order, the op weighs by 1 / pow(d, power) and sums bin by bin. summing n weights in two orders differs by up to
# about n float64 roundings, 2.8e-14 for the 250 points the 2000 m radius holds at most, in both the weighted sum and
# the sum of weights
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -tap -r bilinear -of COG -co COMPRESS=DEFLATE "$dem" "$work/utm.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
python3 -I - "$work/utm.tif" "$work/points.las" "$work/points.gpkg" <<'EOF' || { echo "FAIL: writing the points"; exit 1; }
import struct
import sys

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
dem = gdal.Open(sys.argv[1])
origin_x, pixel_x, _, origin_y, _, pixel_y = dem.GetGeoTransform()
heights = dem.ReadAsArray()
random = numpy.random.default_rng(20261209)
# las holds coordinates as integers times a scale, here centimetres, and both files hold the values the las decodes to
scale = 0.01
west, east, south, north = 36_000_000, 41_000_000, 513_000_000, 518_000_000
x = numpy.concatenate([[west, east, west, east], random.integers(west, east, 39996)])
y = numpy.concatenate([[south, south, north, north], random.integers(south, north, 39996)])
x_metres, y_metres = x * scale, y * scale
heights_under = heights[((y_metres - origin_y) / pixel_y).astype(int), ((x_metres - origin_x) / pixel_x).astype(int)]
z = numpy.round(heights_under.astype(numpy.float64) / scale).astype(numpy.int64)
z_metres = z * scale
header = bytearray(227)
header[0:4] = b"LASF"
header[24:26] = bytes([1, 2])
struct.pack_into("<HI", header, 94, 227, 227)
struct.pack_into("<BHI", header, 104, 0, 20, len(x))
struct.pack_into("<12d", header, 131, scale, scale, scale, 0, 0, 0,
                 x_metres.max(), x_metres.min(), y_metres.max(), y_metres.min(), z_metres.max(), z_metres.min())
with open(sys.argv[2], "wb") as las:
    las.write(header)
    for raw in zip(x, y, z):
        las.write(struct.pack("<3iHBBbBH", *map(int, raw), 0, 0, 0, 0, 0, 0))
utm = osr.SpatialReference()
utm.ImportFromEPSG(32632)
source = ogr.GetDriverByName("GPKG").CreateDataSource(sys.argv[3])
layer = source.CreateLayer("points", utm, ogr.wkbPoint)
layer.CreateField(ogr.FieldDefn("z", ogr.OFTReal))
layer.StartTransaction()
for point_x, point_y, point_z in zip(x_metres, y_metres, z_metres):
    feature = ogr.Feature(layer.GetLayerDefn())
    point = ogr.Geometry(ogr.wkbPoint)
    point.AddPoint_2D(float(point_x), float(point_y))
    feature.SetGeometry(point)
    feature.SetField("z", float(point_z))
    layer.CreateFeature(feature)
layer.CommitTransaction()
source = None
EOF

# name, power, radius in pixels, minimum points, empty for the op's defaults
cases="defaults:::
power3_radius1_min2:3:1:2
power1_radius8:1:8:1"
names=""
while IFS=: read -r name power radius min_points; do
  names="$names $name"
  options=""
  [ -n "$power" ] && options=$'\n'"power = $power"$'\n'"radius_px = $radius"$'\n'"min_points = $min_points"
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "las", path = "$work/points.las", crs = "EPSG:32632" }
gray = { min = 0.0, max = 1.0 }

[[layer.op]]
kind = "idw"$options
TOML
  "$geoplumb" run "$work/$name.toml" "$name" --bbox 370000,5140000,400000,5170000 -o "$work/$name.run.tif" \
    >"$work/$name.run.log" 2>&1 || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  read -r west south east north pixel _ < <(file_grid "$work/$name.run.tif")
  [ -n "${pixel:-}" ] || { echo "FAIL: no square-pixel grid in geoplumb's output for $name"; exit 1; }
  read -r columns rows radius_metres < <(python3 -I -c '
import sys
west, south, east, north, pixel, radius = map(float, sys.argv[1:])
print(round((east - west) / pixel), round((north - south) / pixel), repr(radius * pixel))
' "$west" "$south" "$east" "$north" "$pixel" "${radius:-4}")
  algorithm="invdist:power=${power:-2}:smoothing=0:radius1=$radius_metres:radius2=$radius_metres:max_points=0"
  algorithm="$algorithm:min_points=${min_points:-1}:nodata=-9999"
  gdal_grid -q -l points -zfield z -a "$algorithm" -txe "$west" "$east" -tye "$north" "$south" \
    -outsize "$columns" "$rows" -ot Float64 "$work/points.gpkg" "$work/$name.gdal.tif" \
    || { echo "FAIL: gdal_grid on $name"; exit 1; }
done <<<"$cases"

# shellcheck disable=SC2086
python3 -I - "$work" $names <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []


def with_nan(dataset):
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(numpy.float64)
    if band.GetNoDataValue() is not None:
        values[values == band.GetNoDataValue()] = numpy.nan
    return values


for name in sys.argv[2:]:
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.gdal.tif"))
    theirs = with_nan(theirs_dataset)
    nodata_theirs = numpy.isnan(theirs)
    if nodata_theirs.mean() > 0.5 or (name == "power3_radius1_min2" and nodata_theirs.mean() < 0.01):
        inconclusive.append(f"{name}: {nodata_theirs.mean():.2%} of gdal's cells are nodata")
    band = ours_dataset.GetRasterBand(1)
    if ours_dataset.RasterCount != 1 or band.DataType != gdal.GDT_Float64:
        failures.append(f"{name}: {ours_dataset.RasterCount} bands of {gdal.GetDataTypeName(band.DataType)}")
        continue
    ours = with_nan(ours_dataset)
    if ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb {ours.shape}, gdal {theirs.shape}")
        continue
    if ours_dataset.GetGeoTransform() != theirs_dataset.GetGeoTransform():
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, gdal {theirs_dataset.GetGeoTransform()}")
    nodata_one_only = numpy.isnan(ours) ^ nodata_theirs
    if nodata_one_only.any():
        row, col = numpy.argwhere(nodata_one_only)[0]
        failures.append(f"{name}: {int(nodata_one_only.sum())} cells nodata in one output only, first at row {row} col {col}: "
                        f"geoplumb {ours[row, col]}, gdal {theirs[row, col]}")
    both = ~numpy.isnan(ours) & ~nodata_theirs
    relative = numpy.zeros(ours.shape)
    relative[both] = numpy.abs(ours[both] - theirs[both]) / numpy.abs(theirs[both])
    beyond = relative > 1e-13
    if beyond.any():
        row, col = numpy.argwhere(beyond)[0]
        failures.append(f"{name}: {int(beyond.sum())} cells differ by more than a relative 1e-13, first at row {row} col {col}: "
                        f"geoplumb {ours[row, col]!r}, gdal {theirs[row, col]!r}")
    print(f"RESULT {name}: {ours.shape[1]} x {ours.shape[0]} cells of {ours_dataset.GetGeoTransform()[1]:g} m, "
          f"{int(nodata_theirs.sum())} nodata in gdal's, {int(nodata_one_only.sum())} nodata in one output only, "
          f"{int((relative > 0).sum())} of {int(both.sum())} valid cells differ, largest relative difference "
          f"{relative.max():.2g} {'PASS' if len(failures) == failures_before else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
for reason in inconclusive:
    print("INCONCLUSIVE:", reason)
sys.exit(3 if failures else 4 if inconclusive else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  4) echo "INCONCLUSIVE: see the INCONCLUSIVE lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
