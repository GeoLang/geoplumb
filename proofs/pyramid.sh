#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/pyramid.sh
# writes xyz png tiles with geoplumb pyramid and with gdal2tiles --xyz -z 9-12 -w none over two byte rasters in
# EPSG:3857 on the zoom 12 pixel grid, 4 x 4 tiles of 256 px from tile 2128 1448: esa worldcover warped with
# gdalwarp -r mode, with classes 60 and 80 as nodata 0, read as categorical against gdal2tiles -r mode, and copernicus glo-30
# n46 e007 warped with gdalwarp -r bilinear and scaled to bytes 1 to 255 in 16 m steps from 300 m, with cells under
# 1000 m as nodata 0, read as continuous with gray = { min = 0.0, max = 255.0 } against gdal2tiles -r average.
# geoplumb pyramid gets the rasters' extent in degrees, half a pixel in from each edge.
# thresholds, fixed before the first run:
# each raster holds at least 1% nodata and at least 5 values besides it, so the alpha and the gray show;
# both tools write the same tile paths, and in every tile and zoom the alpha and the gray of every opaque pixel are
# equal. gdal2tiles drops the alpha of a tile with no transparent pixel, which reads as alpha 255
# added after the first run, for -r average below the top zoom only: gdal2tiles 3.13 runs gdal raster tile, which reads
# an overview tile from the zoom above through RasterIO on a source window it computes in floating point,
# 512.0000000000013 pixels for 256 at zoom 11, so the four cells' weights differ by about 1e-12 and exact halves round
# either way. so each gdal2tiles tile below the top is rebuilt from gdal2tiles' own four tiles one zoom up, a missing
# one transparent: the alpha is the mean of the four alphas rounded half up, and the gray is the mean of the cells with
# alpha above 0 rounded half up, 0 when there are none. gdal2tiles' alpha equals the rebuilt alpha in every pixel, and its
# gray equals the rebuilt gray in every pixel, or where that mean is k + 0.5 equals k or k + 1. geoplumb against
# gdal2tiles is printed for every zoom, and gates only the top zoom and -r mode
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

read -r west south east north pixel < <(python3 -I -c '
zoom, column, row, tiles = 12, 2128, 1448, 4
half_world = 20037508.342789244
tile = 2 * half_world / 2 ** zoom
west, north = -half_world + column * tile, half_world - row * tile
print(*map(repr, [west, north - tiles * tile, west + tiles * tile, north, tile / 256]))')
gdalwarp -q -t_srs EPSG:3857 -te "$west" "$south" "$east" "$north" -tr "$pixel" "$pixel" -r mode "$worldcover" \
  "$work/worldcover_warped.tif" || { echo "FAIL: gdalwarp worldcover"; exit 1; }
gdalwarp -q -t_srs EPSG:3857 -te "$west" "$south" "$east" "$north" -tr "$pixel" "$pixel" -r bilinear "$dem" \
  "$work/dem_warped.tif" || { echo "FAIL: gdalwarp dem"; exit 1; }
python3 -I - "$work" <<'EOF' || { echo "FAIL: writing the byte rasters"; exit 1; }
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])


def write(name, source, values):
    raster = gdal.GetDriverByName("GTiff").Create(str(work / f"{name}.tif"), values.shape[1], values.shape[0], 1,
                                                  gdal.GDT_Byte, ["TILED=YES", "COMPRESS=DEFLATE"])
    raster.SetGeoTransform(source.GetGeoTransform())
    raster.SetProjection(source.GetProjection())
    band = raster.GetRasterBand(1)
    band.SetNoDataValue(0)
    band.WriteArray(values)


worldcover = gdal.Open(str(work / "worldcover_warped.tif"))
classes = worldcover.ReadAsArray()
classes[(classes == 60) | (classes == 80)] = 0
write("worldcover", worldcover, classes)
dem = gdal.Open(str(work / "dem_warped.tif"))
heights = dem.ReadAsArray().astype(numpy.float64)
scaled = numpy.clip(numpy.round((heights - 300) / 16), 1, 255).astype(numpy.uint8)
scaled[heights < 1000] = 0
write("dem", dem, scaled)
EOF
read -r west_degrees south_degrees east_degrees north_degrees < <(python3 -I -c '
import sys
from osgeo import gdal, osr
gdal.UseExceptions()
dataset = gdal.Open(sys.argv[1])
origin_x, pixel, _, origin_y, _, _ = dataset.GetGeoTransform()
mercator = osr.SpatialReference()
mercator.ImportFromEPSG(3857)
wgs84 = osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
to_degrees = osr.CoordinateTransformation(mercator, wgs84)
west, north = to_degrees.TransformPoint(origin_x + pixel / 2, origin_y - pixel / 2)[:2]
east, south = to_degrees.TransformPoint(origin_x + (dataset.RasterXSize - 0.5) * pixel,
                                        origin_y - (dataset.RasterYSize - 0.5) * pixel)[:2]
print(*map(repr, [west, south, east, north]))' "$work/worldcover.tif")

# name, raster, value kind, gdal2tiles resampling
cases="worldcover_mode:worldcover:categorical:mode
dem_average:dem:continuous:average"
while IFS=: read -r name raster value_kind resampling; do
  gray=""
  [ "$value_kind" = continuous ] && gray=$'\n'"gray = { min = 0.0, max = 255.0 }"
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "cog", path = "$work/$raster.tif", value_kind = "$value_kind" }$gray
TOML
  "$geoplumb" pyramid "$work/$name.toml" "$name" --bbox "$west_degrees,$south_degrees,$east_degrees,$north_degrees" \
    --min-zoom 9 --max-zoom 12 -o "$work/$name.ours" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb pyramid on $name"; exit 1; }
  python3 -I -m osgeo_utils.gdal2tiles -q --xyz -z 9-12 -r "$resampling" -w none "$work/$raster.tif" \
    "$work/$name.gdal" >"$work/$name.gdal.log" 2>&1 || { cat "$work/$name.gdal.log"; echo "FAIL: gdal2tiles on $name"; exit 1; }
  echo "$name $raster $resampling" >>"$work/cases.txt"
done <<<"$cases"

python3 -I - "$work" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []


def gray_and_alpha(path):
    if not path.exists():
        return numpy.zeros((256, 256), int), numpy.zeros((256, 256), int)
    pixels = gdal.Open(str(path)).ReadAsArray().astype(int)
    if pixels.ndim == 2:
        return pixels, numpy.full(pixels.shape, 255)
    return pixels[0], pixels[1]


def rebuilt_from_zoom_above(root, tile):
    zoom, x, y = int(tile.parts[0]), int(tile.parts[1]), int(tile.stem)
    gray, alpha = numpy.zeros((512, 512), int), numpy.zeros((512, 512), int)
    for down in range(2):
        for right in range(2):
            child = root / str(zoom + 1) / str(2 * x + right) / f"{2 * y + down}.png"
            window = numpy.s_[down * 256:(down + 1) * 256, right * 256:(right + 1) * 256]
            gray[window], alpha[window] = gray_and_alpha(child)
    cells = lambda band: band.reshape(256, 2, 256, 2).transpose(0, 2, 1, 3).reshape(256, 256, 4)
    gray_cells, alpha_cells = cells(gray), cells(alpha)
    opaque = alpha_cells > 0
    count = opaque.sum(axis=2)
    twice_mean = numpy.where(count > 0, 2 * (gray_cells * opaque).sum(axis=2) // numpy.maximum(count, 1), 0)
    exact_half = (count > 0) & ((2 * (gray_cells * opaque).sum(axis=2)) % numpy.maximum(count, 1) == 0) & (twice_mean % 2 == 1)
    rebuilt_gray = numpy.where(count > 0, (twice_mean + 1) // 2, 0)
    rebuilt_alpha = (alpha_cells.sum(axis=2) + 2) // 4
    return rebuilt_gray, rebuilt_alpha, exact_half


for line in (work / "cases.txt").read_text().splitlines():
    name, raster, resampling = line.split()
    source = gdal.Open(str(work / f"{raster}.tif")).ReadAsArray()
    if (source == 0).mean() < 0.01 or len(numpy.unique(source)) < 6:
        inconclusive.append(f"{name}: the raster holds {(source == 0).mean():.2%} nodata and {len(numpy.unique(source))} values")
    ours_root, theirs_root = work / f"{name}.ours", work / f"{name}.gdal"
    ours_tiles = {path.relative_to(ours_root) for path in ours_root.rglob("*.png")}
    theirs_tiles = {path.relative_to(theirs_root) for path in theirs_root.rglob("*.png")}
    if ours_tiles != theirs_tiles:
        failures.append(f"{name}: tiles written by one tool only: {sorted(map(str, ours_tiles ^ theirs_tiles))}")
    zooms = sorted({int(tile.parts[0]) for tile in theirs_tiles & ours_tiles}, reverse=True)
    for zoom in zooms:
        failures_before = len(failures)
        tiles = sorted(tile for tile in theirs_tiles & ours_tiles if int(tile.parts[0]) == zoom)
        pixels = alpha_differing = gray_differing = largest = 0
        rebuilt_alpha_differing = rebuilt_gray_differing = halves = 0
        for tile in tiles:
            ours_gray, ours_alpha = gray_and_alpha(ours_root / tile)
            theirs_gray, theirs_alpha = gray_and_alpha(theirs_root / tile)
            opaque = (ours_alpha == 255) & (theirs_alpha == 255)
            difference = numpy.abs(ours_gray - theirs_gray)[opaque]
            pixels += ours_alpha.size
            alpha_differing += int((ours_alpha != theirs_alpha).sum())
            gray_differing += int((difference > 0).sum())
            largest = max(largest, int(difference.max(initial=0)))
            if resampling == "average" and zoom < zooms[0]:
                rebuilt_gray, rebuilt_alpha, exact_half = rebuilt_from_zoom_above(theirs_root, tile)
                rounded_either_way = exact_half & ((theirs_gray == rebuilt_gray) | (theirs_gray == rebuilt_gray - 1))
                rebuilt_alpha_differing += int((theirs_alpha != rebuilt_alpha).sum())
                rebuilt_gray_differing += int(((theirs_gray != rebuilt_gray) & ~rounded_either_way).sum())
                halves += int(exact_half.sum())
        direct = (f"{len(tiles)} tiles, {alpha_differing} of {pixels} pixels differ in alpha, {gray_differing} opaque "
                  f"pixels differ in gray, largest difference {largest}")
        if resampling == "average" and zoom < zooms[0]:
            if rebuilt_alpha_differing or rebuilt_gray_differing:
                failures.append(f"{name} zoom {zoom}: against the tiles rebuilt from gdal2tiles' zoom {zoom + 1}, "
                                f"{rebuilt_alpha_differing} pixels differ in alpha and {rebuilt_gray_differing} in gray")
            print(f"RESULT {name} zoom {zoom}: against the tiles rebuilt from gdal2tiles' zoom {zoom + 1}, "
                  f"{rebuilt_alpha_differing} of {pixels} pixels differ in alpha and {rebuilt_gray_differing} in gray, "
                  f"{halves} exact halves taken either way; geoplumb against gdal2tiles, not gated: {direct} "
                  f"{'PASS' if len(failures) == failures_before else 'FAIL'}")
            continue
        if alpha_differing or gray_differing:
            failures.append(f"{name} zoom {zoom}: {alpha_differing} pixels differ in alpha and {gray_differing} opaque pixels "
                            f"in gray, largest gray difference {largest}")
        print(f"RESULT {name} zoom {zoom}: {direct} {'PASS' if len(failures) == failures_before else 'FAIL'}")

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
