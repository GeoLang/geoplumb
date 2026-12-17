#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/geojson-write.sh
# writes .geojson with `geoplumb run`, with and without --rfc7946, and with `ogr2ogr`, with and without
# -lco RFC7946=YES, from the same file: natural earth 1:110m countries, the ones of central europe in utm 32n, and a
# point on each of those reprojected to EPSG:3035 and back to lon/lat. also `geoplumb tile-index` against
# `gdaltindex -f GeoJSON` on two pieces of copernicus glo-30 in utm 32n.
# thresholds, fixed before the first run:
# compare_features.py passes on every pair but the reprojected rfc 7946 points, which are within 5e-8 degrees, half of
# the last of the 7 decimals ogr2ogr rounds to;
# the "name" and "crs" members are the same as ogr2ogr's, or absent where ogr2ogr writes none;
# `geoplumb info` gives each file the epsg code ogr reads from it;
# geoplumb refuses a crs without an epsg code, which ogr2ogr leaves out of the file with exit code 0, and --rfc7946 in
# another crs than EPSG:4326, and leaves no file
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
compare="$(cd "$(dirname "$0")" && pwd)/compare_features.py"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$dem"
mkdir "$work/ours" "$work/gdal"

python3 -I - "$countries" "$work" <<'EOF' || exit 2
import json
import sys

from osgeo import ogr

ogr.UseExceptions()
countries = json.load(open(sys.argv[1]))["features"]
for feature in countries:
    feature.pop("bbox", None)
points = []
for feature in countries:
    point = ogr.CreateGeometryFromJson(json.dumps(feature["geometry"])).PointOnSurface()
    if 2 < point.GetX() < 16 and 42 < point.GetY() < 56:
        points.append({**feature, "geometry": json.loads(point.ExportToJson())})
for name, features in [("countries", countries), ("points", points)]:
    with open(f"{sys.argv[2]}/{name}.geojson", "w") as out:
        # ogr2ogr copies a geojson without a crs member to one without it, and names CRS84 for every other EPSG:4326 source
        crs = {"type": "name", "properties": {"name": "urn:ogc:def:crs:OGC:1.3:CRS84"}}
        json.dump({"type": "FeatureCollection", "crs": crs, "features": features}, out)
EOF
ogr2ogr -q -clipsrc 2 42 16 56 -t_srs EPSG:32632 -nln europe "$work/europe.geojson" "$work/countries.geojson" || exit 2
ogr2ogr -q -t_srs EPSG:32632 -nln points_utm "$work/points_utm.geojson" "$work/points.geojson" || exit 2
for layer in countries europe points points_utm; do
  printf '[[layer]]\nname = "%s"\nsource = { kind = "geojson", path = "%s/%s.geojson" }\n' "$layer" "$work" "$layer"
done >"$work/layers.toml"

failed=0
world=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001)
europe=(--bbox=0,40,20,60 --crs EPSG:4326 --resolution 0.001)
utm=(--bbox=-200000,4500000,1100000,6300000 --crs EPSG:32632 --resolution 1000)
laea="+proj=laea +lat_0=52 +lon_0=10 +x_0=4321000 +y_0=3210000 +ellps=GRS80 +units=m"
run() {
  local output=$1
  shift
  "$geoplumb" run "$work/layers.toml" "$@" -o "$work/ours/$output.geojson" >"$work/$output.log" 2>&1
}
pair() {
  local output=$1 layer=$2 window=$3
  shift 3
  local -n arguments=$window
  local rfc7946=()
  [[ $output == *_rfc7946 ]] && rfc7946=(--rfc7946)
  run "$output" "$layer" "${arguments[@]}" "${rfc7946[@]}" || { cat "$work/$output.log"; echo "FAIL: geoplumb run $output"; exit 1; }
  ogr2ogr -q "$@" "$work/gdal/$output.geojson" "$work/$layer.geojson" || { echo "FAIL: ogr2ogr $output"; exit 1; }
}
laea_europe=(--bbox=2500000,1500000,6500000,5500000 --crs EPSG:3035 --resolution 1000)
pair countries countries world
pair countries_rfc7946 countries world -lco RFC7946=YES
pair europe europe utm
pair points_3035 points laea_europe -t_srs EPSG:3035
pair points_rfc7946 points_utm europe -lco RFC7946=YES
for layer in countries:countries countries_rfc7946:countries europe:europe points_3035:points; do
  output=${layer%:*}
  # only rfc 7946 sets a winding, without it ogr2ogr keeps the source's and geoplumb the one its tile merge gives
  winding=(--any-winding)
  [[ $output == *_rfc7946 ]] && winding=()
  python3 -I "$compare" "$output" "$work/ours/$output.geojson" "${layer#*:}" "$work/gdal/$output.geojson" "${layer#*:}" NAME \
    "${winding[@]}" || failed=1
done

gdalwarp -q -t_srs EPSG:32632 -tr 100 100 "$dem" "$work/utm.tif" || exit 2
gdal_translate -q -srcwin 0 0 300 400 "$work/utm.tif" "$work/west.tif" || exit 2
gdal_translate -q -srcwin 300 0 300 400 "$work/utm.tif" "$work/east.tif" || exit 2
"$geoplumb" tile-index -o "$work/ours/tiles.geojson" "$work/west.tif" "$work/east.tif" || { echo "FAIL: geoplumb tile-index"; failed=1; }
gdaltindex -q -f GeoJSON "$work/gdal/tiles.geojson" "$work/west.tif" "$work/east.tif" || exit 2
python3 -I "$compare" tile-index "$work/ours/tiles.geojson" tiles "$work/gdal/tiles.geojson" tiles location || failed=1

refused() {
  local output=$1
  if run "$@" || [ -e "$work/ours/$output.geojson" ]; then echo "FAIL: geoplumb wrote $output.geojson"; failed=1; fi
}
refused no_code points --bbox=2500000,1500000,6500000,5500000 --crs "$laea" --resolution 1000
refused utm_rfc7946 europe "${utm[@]}" --rfc7946
ogr2ogr -q -t_srs "$laea" "$work/gdal/no_code.geojson" "$work/points.geojson"
no_code_status=$?
for output in countries countries_rfc7946 europe points_3035 points_rfc7946 tiles; do
  "$geoplumb" info "$work/ours/$output.geojson" | sed -n "s/^crs: /$output /p"
done >"$work/infos"

python3 -I - "$work" "$no_code_status" <<'EOF' || failed=1
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work, no_code_status = Path(sys.argv[1]), int(sys.argv[2])
failures = []
infos = dict(line.split() for line in (work / "infos").read_text().splitlines())
outputs = ["countries", "countries_rfc7946", "europe", "points_3035", "points_rfc7946", "tiles"]
for output in outputs:
    ours, theirs = (json.load(open(work / side / f"{output}.geojson")) for side in ["ours", "gdal"])
    for member in ["name", "crs"]:
        # ogr2ogr names a layer after the file it reads, which is the geoplumb layer's name here
        if ours.get(member) != theirs.get(member):
            failures.append(f"{output}: {member} {ours.get(member)}, ogr2ogr {theirs.get(member)}")
    dataset = ogr.Open(str(work / "gdal" / f"{output}.geojson"))
    reference = dataset.GetLayer(0).GetSpatialRef()
    if infos.get(output) != f"EPSG:{reference.GetAuthorityCode(None)}":
        failures.append(f"{output}: geoplumb info gives {infos.get(output)}, ogr {reference.GetName()}")
print(f"RESULT members: name, crs and geoplumb info of {len(outputs)} files {'FAIL' if failures else 'PASS'}")


def points(side):
    collection = json.load(open(work / side / "points_rfc7946.geojson"))
    return {feature["properties"]["NAME"]: feature["geometry"]["coordinates"] for feature in collection["features"]}


ours, theirs = points("ours"), points("gdal")
farthest = max(abs(a - b) for name in theirs for a, b in zip(ours[name], theirs[name], strict=True))
passed = ours.keys() == theirs.keys() and farthest <= 5.01e-8
print(f"RESULT points_rfc7946: {len(ours)} points against ogr2ogr's {len(theirs)}, {farthest:.3g} degrees apart "
      f"{'PASS' if passed else 'FAIL'}")
if not passed:
    failures.append("points_rfc7946")
dropped = "crs" not in json.load(open(work / "gdal/no_code.geojson"))
print(f"ogr2ogr in a crs without an epsg code exits {no_code_status} and writes {'no' if dropped else 'a'} crs member")
for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
echo "geoplumb's refusals: $(tail -qn 1 "$work/no_code.log" "$work/utm_rfc7946.log" | tr '\n' ' ')"

if [ "$failed" = 0 ]; then echo "PROOF PASS"; else echo "PROOF FAIL: see the FAIL lines above"; exit 1; fi
