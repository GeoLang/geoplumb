#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/mbtiles-raster.sh
# the mbtiles_raster source and geoplumb info on image mbtiles against gdal's MBTiles driver. copernicus glo-30 n46 e007
# in a colour ramp is written by gdal_translate -of MBTILES as png with an alpha band, 8 bit paletted png, jpeg and webp
# in 256 pixel tiles and as png in 512 pixel tiles, each with overview zooms from gdaladdo, then as png with a third of
# its tiles deleted, as png with no bounds, minzoom or maxzoom in its metadata, and by geoplumb pyramid.
# thresholds:
# geoplumb run on the whole file, and on its largest window of a multiple of 8 pixels with --outsize at a half and a
# quarter, which both sides read from the two zooms below, equals gdal_translate in size, geotransform, sample type and
# every cell of the 4 bands;
# geoplumb info gives gdalinfo's size, geotransform and block size, and its overview sizes, after which geoplumb lists
# the coarser zooms gdal leaves out below 256 pixels
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features webp}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

cat >"$work/ramp.txt" <<'RAMP'
200 20 80 30
800 90 150 60
1500 200 180 110
2500 150 110 90
3500 250 250 250
4500 120 200 255
RAMP
gdaldem color-relief -q -alpha "$dem" "$work/ramp.txt" "$work/colour.tif" || exit 2
# write <name> <overview factors> <gdal_translate options>
write() {
  gdal_translate -q -of MBTILES "${@:3}" "$work/colour.tif" "$work/$1.mbtiles" || exit 2
  # shellcheck disable=SC2086
  gdaladdo -q -r average "$work/$1.mbtiles" $2 || exit 2
}
write png "2 4 8 16 32" -co TILE_FORMAT=PNG
write png8 "2 4 8" -co TILE_FORMAT=PNG8
write jpeg "2 4 8" -b 1 -b 2 -b 3 -co TILE_FORMAT=JPEG
write webp "2 4 8" -co TILE_FORMAT=WEBP
write png512 "2 4 8" -co TILE_FORMAT=PNG -co BLOCKSIZE=512
cp "$work/png.mbtiles" "$work/holes.mbtiles"
cp "$work/png.mbtiles" "$work/bare.mbtiles"
python3 -I - "$work" <<'PYTHON' || exit 2
import sqlite3
import sys

holes = sqlite3.connect(f"{sys.argv[1]}/holes.mbtiles")
deleted = holes.execute("DELETE FROM tiles WHERE (tile_column + tile_row) % 3 = 0").rowcount
assert deleted > 10, deleted
holes.commit()
bare = sqlite3.connect(f"{sys.argv[1]}/bare.mbtiles")
bare.execute("DELETE FROM metadata WHERE name IN ('bounds', 'minzoom', 'maxzoom')")
bare.commit()
PYTHON
cat >"$work/pyramid.toml" <<TOML
[[layer]]
name = "relief"
source = { kind = "cog", path = "$work/colour.tif" }
TOML
"$geoplumb" pyramid "$work/pyramid.toml" relief --bbox 7.1,46.1,7.9,46.9 --min-zoom 8 --max-zoom 11 \
  -o "$work/pyramid.mbtiles" || { echo "FAIL: geoplumb pyramid"; exit 1; }

: >"$work/cases.txt"
names=(png png8 jpeg webp png512 holes bare pyramid)
for name in "${names[@]}"; do
  printf '[[layer]]\nname = "%s"\nsource = { kind = "mbtiles_raster", path = "%s" }\n\n' \
    "$name" "$work/$name.mbtiles" >>"$work/layers.toml"
done
for name in "${names[@]}"; do
  gdalinfo -json "$work/$name.mbtiles" >"$work/$name.json" || exit 2
  "$geoplumb" info "$work/$name.mbtiles" >"$work/$name.info" || { echo "FAIL: geoplumb info $name"; exit 1; }
  read -r width height < <(python3 -I -c "
import json
import sys

width, height = json.load(open(sys.argv[1]))['size']
print(width // 8 * 8, height // 8 * 8)" "$work/$name.json")
  for factor in 1 2 4; do
    case=$name-zoom-$factor
    window="0 0 $width $height"
    size="$((width / factor)) $((height / factor))"
    if [ $factor = 1 ]; then
      ours=() theirs=()
    else
      ours=(--srcwin "${window// /,}" --outsize "${size/ /,}")
      # shellcheck disable=SC2206
      theirs=(-srcwin $window -outsize $size)
    fi
    "$geoplumb" run "$work/layers.toml" "$name" "${ours[@]}" --format gtiff -o "$work/$case-geoplumb.tif" \
      || { echo "FAIL: geoplumb run $name ${ours[*]}"; exit 1; }
    gdal_translate -q "${theirs[@]}" "$work/$name.mbtiles" "$work/$case-gdal.tif" || exit 2
    echo "$case|geoplumb run $name ${ours[*]}|gdal_translate ${theirs[*]}" >>"$work/cases.txt"
  done
done
status=0
python3 -I "$(dirname "$0")/compare_cells.py" "$work" || status=1
python3 -I - "$work" "${names[@]}" <<'PYTHON' || status=1
import json
import sys

work, names = sys.argv[1], sys.argv[2:]
failures = 0
for name in names:
    theirs = json.load(open(f"{work}/{name}.json"))
    lines = open(f"{work}/{name}.info").read().splitlines()
    ours = dict(line.split(": ", 1) for line in lines if ": " in line)
    overviews = [[int(side) for side in line[2:].split(" x ")] for line in lines if line.startswith("- ")]
    band = theirs["bands"][0]
    their_overviews = [overview["size"] for overview in band["overviews"]]
    geotransform = [float(number) for number in ours["geotransform"].split(", ")]
    problems = []
    if [int(side) for side in ours["size"].split(" x ")] != theirs["size"]:
        problems.append(f"size {ours['size']} against {theirs['size']}")
    if any(abs(a - b) > 1e-6 for a, b in zip(geotransform, theirs["geoTransform"])):
        problems.append(f"geotransform {geotransform} against {theirs['geoTransform']}")
    if [int(ours["tile size"])] * 2 != band["block"]:
        problems.append(f"tile size {ours['tile size']} against {band['block']}")
    if overviews[: len(their_overviews)] != their_overviews:
        problems.append(f"overviews {overviews} against {their_overviews}")
    print(f"RESULT info {name}: {'; '.join(problems) or f'{len(their_overviews)} overviews equal'} {'FAIL' if problems else 'PASS'}")
    failures += bool(problems)
sys.exit(1 if failures else 0)
PYTHON
if [ $status -ne 0 ]; then
  echo "PROOF FAIL"
  exit 1
fi
echo PROOF PASS
