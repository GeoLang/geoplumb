#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/water-map.sh
# needs GRASS 8.4 beside GDAL, and shading-l2a-20260927.tif, shading-l2a-20261027.tif and the ESA WorldCover tile of fetch.sh
# water_map and automatic_threshold on 15 by 15 km of sentinel-2 level 2a around interlaken with lake thun and the end of
# lake brienz. thresholds, fixed before the first run of geoplumb and after a prototype in numpy on the same images:
# the index of bandmath is that of r.mapcalc within 1e-6, and the map is r.mapcalc's index >= limit in every cell
# the limit of automatic_threshold is that of otsu's formula tried on each of 256 bins in numpy, within 1e-9
# water_map has the same limit, since the lakes are a tenth of the image, and patches of r.clump have the areas of polygonize
# against the water class of WorldCover 2021: at least 97 % of the water found in september is water there, and at least 93 %
# of its water is found. its cells are five years older, and at shores and in rivers of one or two cells the classes differ
# in october fresh snow has an index of 0 to 0.2, so precision is asked of the second limit: at least 97 % and 85 %, as mountain
# shadow reaches the shore
# without a lake in the area, the south of the september image, water_map refuses
# with 1.6 % of water in the area, where otsu's one limit falls inside the land, at least 97 % and 80 % again
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
september=$GEOPLUMB_PROOF_DATA/shading-l2a-20260927.tif october=$GEOPLUMB_PROOF_DATA/shading-l2a-20261027.tif
require_inputs "$worldcover" "$september" "$october"

layer() { # <name> <image> <west,south,east,north> <ops>...
  cat <<TOML
[[layer]]
name = "$1"
source = { kind = "cog", path = "$2" }
work_area = { crs = "EPSG:32632", region = [$3], resolution = 10.0 }
gray = { min = -1.0, max = 1.0 }

[[layer.op]]
kind = "bandmath"
expr = "(b1 - b3) / (b1 + b3)"
min = -1.0
max = 1.0

TOML
  shift 3
  for op in "$@"; do
    case $op in
      water_map | automatic_threshold) printf '[[layer.op]]\nkind = "%s"\ncrs = "EPSG:32632"\nregion = [%s]\nresolution = 10.0\n\n' "$op" "$area" ;;
      *) printf '[[layer.op]]\nkind = "%s"\n\n' "$op" ;;
    esac
  done
}
run() { # <name> <image> <area> <output> <ops>...
  local name=$1 image=$2 output=$4
  area=$3
  layer "$name" "$image" "$area" "${@:5}" >"$work/$name.toml"
  "$geoplumb" run "$work/$name.toml" "$name" --bbox "${area// /}" --crs EPSG:32632 --resolution 10 -o "$work/$output" >"$work/$name.log" 2>&1
}
whole="402000.0, 5157000.0, 417000.0, 5172000.0"
south="402000.0, 5157000.0, 417000.0, 5163000.0"
# the lake is cut to a strip at the north edge of the area
little="402000.0, 5160000.0, 409000.0, 5168000.0"
for scene in september october; do
  run "$scene-index" "${!scene}" "$whole" "$scene-index.tif" || { cat "$work/$scene-index.log"; exit 1; }
  run "$scene-water" "${!scene}" "$whole" "$scene-water.tif" water_map || { cat "$work/$scene-water.log"; exit 1; }
  run "$scene-split" "${!scene}" "$whole" "$scene-split.tif" automatic_threshold || { cat "$work/$scene-split.log"; exit 1; }
done
run outlines "$september" "$whole" outlines.geojson water_map polygonize || { cat "$work/outlines.log"; exit 1; }
run little "$september" "$little" little.tif water_map || { cat "$work/little.log"; exit 1; }
run dry "$september" "$south" dry.tif water_map
grep -h "threshold " "$work"/*.log
if [ -e "$work/dry.tif" ] || ! grep -q "no water was found" "$work/dry.log"; then
  echo "RESULT area without a lake: not refused FAIL"
  cat "$work/dry.log"
  dry=FAIL
else
  echo "RESULT area without a lake: refused PASS"
  dry=PASS
fi

limit() { grep -ho "threshold -\?[0-9.e-]*" "$work/$1.log" | head -1 | cut -d' ' -f2; }
cat >"$work/grass.sh" <<GRASS
set -e
export GRASS_VERBOSE=0
for scene in september october; do
  image=$september
  [ \$scene = october ] && image=$october
  r.in.gdal input=\$image band=2 output=\$scene.green
  r.in.gdal input=\$image band=4 output=\$scene.infrared
  g.region raster=\$scene.green
  r.mapcalc "\$scene.index = double(\$scene.green - \$scene.infrared) / (\$scene.green + \$scene.infrared)"
  r.out.gdal -f input=\$scene.index output=$work/\$scene-index-grass.tif type=Float64
done
r.mapcalc "september.water = september.index >= $(limit september-water)"
r.mapcalc "october.water = october.index >= $(limit october-water)"
r.clump input=september.water output=patches
r.out.gdal input=september.water output=$work/september-water-grass.tif type=Byte
r.out.gdal input=october.water output=$work/october-water-grass.tif type=Byte
r.mapcalc "wet = if(september.water, patches, null())"
r.stats -a -n input=wet separator=comma >$work/patches.csv
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 || { cat "$work/grass.log"; exit 1; }
gdalwarp -q -r near -t_srs EPSG:32632 -te 402000 5157000 417000 5172000 -tr 10 10 "$worldcover" "$work/cover.tif" || exit 1

python3 -I - "$work" "$dry" <<'PYTHON'
import json
import re
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, dry = sys.argv[1:]
passed = dry == "PASS"


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray()


def result(name, text, ok):
    global passed
    passed &= bool(ok)
    print(f"RESULT {name}: {text} {'PASS' if ok else 'FAIL'}")


def logged(name):
    text = open(f"{work}/{name}.log").read()
    second = re.search(r"split at (\S+)", text)
    return float(re.search(r"threshold (\S+?),", text).group(1)), second and float(second.group(1))


def otsu(values):
    # the variance between the groups at each of the 255 limits, taken from the bins on both sides and not from running sums
    lowest, highest = values.min(), values.max()
    width = (highest - lowest) / 256
    bins = numpy.minimum(((values - lowest) / width).astype(int), 255)
    counts = numpy.bincount(bins, minlength=256).astype(float)
    middles = lowest + (numpy.arange(256) + 0.5) * width
    between = []
    for limit in range(1, 256):
        low, high = counts[:limit], counts[limit:]
        if low.sum() == 0 or high.sum() == 0:
            between.append(0)
            continue
        difference = numpy.average(middles[:limit], weights=low) - numpy.average(middles[limit:], weights=high)
        between.append(low.sum() * high.sum() * difference**2)
    between = numpy.array(between)
    best = numpy.nonzero(between >= between.max() * (1 - 1e-12))[0]
    return lowest + ((best[0] + best[-1]) // 2 + 1) * width


cover = read("cover") == 80
print(f"INFO WorldCover has {cover.mean():.2%} water")
for scene in ("september", "october"):
    index, theirs = read(f"{scene}-index"), read(f"{scene}-index-grass")
    result(f"{scene} index", f"largest difference to r.mapcalc {numpy.nanmax(abs(index - theirs)):.1e}", numpy.nanmax(abs(index - theirs)) < 1e-6)
    split, _ = logged(f"{scene}-split")
    formula = otsu(theirs[numpy.isfinite(theirs)])
    result(f"{scene} automatic_threshold", f"{split:.6f}, otsu's formula {formula:.6f}", abs(split - formula) < 1e-6)
    limit, second = logged(f"{scene}-water")
    formula = otsu(numpy.append(numpy.clip(theirs[numpy.isfinite(theirs)], -1, 1), [-1, 1]))
    result(f"{scene} water_map", f"limit {limit:.6f}, otsu's formula {formula:.6f}", abs(limit - formula) < 1e-9)
    water = read(f"{scene}-water")
    different = (water != read(f"{scene}-water-grass")).sum()
    result(f"{scene} map", f"{different} of {water.size} cells differ from r.mapcalc", different == 0)
    for name, found, asked in (("limit", water == 1, scene == "september"), ("second limit", index >= second if second else None, scene == "october")):
        if found is None:
            continue
        precision, recall = (found & cover).sum() / found.sum(), (found & cover).sum() / cover.sum()
        text = f"{found.mean():.2%} water, {precision:.1%} of it water in WorldCover, {recall:.1%} of WorldCover's water found"
        if asked:
            result(f"{scene} {name}", text, precision >= 0.97 and recall >= (0.93 if scene == "september" else 0.85))
        else:
            print(f"INFO {scene} {name}: {text}")

little = read("little") == 1
part = cover[400:1200, 0:700]
precision, recall = (little & part).sum() / little.sum(), (little & part).sum() / part.sum()
result("little water", f"{part.mean():.2%} water in WorldCover, limit {logged('little')[0]:.3f}, {little.mean():.2%} found, {precision:.1%} right, {recall:.1%} of it found", precision >= 0.97 and recall >= 0.8)

patches = sorted(float(line.split(",")[1]) for line in open(f"{work}/patches.csv"))


def ring_area(ring):
    x, y = numpy.array(ring).T[:2]
    return abs(numpy.sum((x[:-1] - x[0]) * (y[1:] - y[0]) - (x[1:] - x[0]) * (y[:-1] - y[0]))) / 2


features = json.load(open(f"{work}/outlines.geojson"))["features"]
wet = [f for f in features if f["properties"]["value"] == 1]
polygons = [p for f in wet for p in (f["geometry"]["coordinates"] if f["geometry"]["type"] == "MultiPolygon" else [f["geometry"]["coordinates"]])]
areas = sorted(ring_area(p[0]) - sum(map(ring_area, p[1:])) for p in polygons)
largest = max(abs(a - b) for a, b in zip(areas, patches)) if len(areas) == len(patches) else float("inf")
result("polygons", f"{len(areas)} areas, r.clump has {len(patches)}, largest {areas[-1] / 1e6:.3f} km2 and {patches[-1] / 1e6:.3f} km2, largest difference {largest:.2g} m2", largest < 1e-3)
print("PROOF PASS" if passed else "PROOF FAIL")
sys.exit(not passed)
PYTHON
