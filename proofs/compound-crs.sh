#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/compound-crs.sh
# has ogr2ogr label natural earth 1:110m countries with the compound EPSG:5498 (NAD83 + NAVD88 height) as a
# GeoPackage and a FlatGeobuf, and writes them plain as a GeoPackage named by a layer crs of EPSG:4326+5773.
# thresholds, fixed before the first run:
# info: geoplumb info on each EPSG:5498 file prints the code of ogrinfo's crs stripped of its vertical part, 4269;
# run: geoplumb run of each layer to a .gpkg in the compound --crs ogr2ogr -t_srs is given holds every feature of
# ogr2ogr's output by NAME, every field equal, a polygon symmetric difference under 1e-9 of the feature's area, and
# a crs equal to ogr2ogr's stripped of its vertical part;
# refusal: geoplumb run of the copernicus dem to a .tif in EPSG:4326+5773 fails naming the vertical part and writes no
# file, where gdalwarp -t_srs EPSG:4326+5773 shifts the heights as if they were above the ellipsoid
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$dem"

ogr2ogr -q -f GPKG -a_srs EPSG:5498 "$work/nad83_navd88.gpkg" "$countries" || { echo "FAIL: ogr2ogr .gpkg"; exit 1; }
ogr2ogr -q -f FlatGeobuf -a_srs EPSG:5498 "$work/nad83_navd88.fgb" "$countries" || { echo "FAIL: ogr2ogr .fgb"; exit 1; }
ogr2ogr -q -f GPKG "$work/wgs84.gpkg" "$countries" || { echo "FAIL: ogr2ogr wgs84.gpkg"; exit 1; }

cat >"$work/layers.toml" <<TOML
[[layer]]
name = "gpkg"
source = { kind = "gpkg", path = "$work/nad83_navd88.gpkg" }

[[layer]]
name = "flatgeobuf"
source = { kind = "flatgeobuf", path = "$work/nad83_navd88.fgb" }

[[layer]]
name = "layer_crs"
source = { kind = "gpkg", path = "$work/wgs84.gpkg", crs = "EPSG:4326+5773" }

[[layer]]
name = "dem"
source = { kind = "cog", path = "$dem" }
TOML

cases=("gpkg nad83_navd88.gpkg EPSG:5498" "flatgeobuf nad83_navd88.fgb EPSG:5498" "layer_crs wgs84.gpkg EPSG:4326+5773")
for case in "${cases[@]}"; do
  read -r layer input crs <<<"$case"
  "$geoplumb" run "$work/layers.toml" "$layer" --bbox=-180,-90,180,90 --crs "$crs" --resolution 0.00001 \
    -o "$work/$layer.ours.gpkg" >"$work/$layer.log" 2>&1 || { cat "$work/$layer.log"; echo "FAIL: run $layer"; exit 1; }
  ogr2ogr -q -f GPKG -s_srs "$crs" -t_srs "$crs" "$work/$layer.theirs.gpkg" "$work/$input" \
    || { echo "FAIL: ogr2ogr -t_srs $crs $input"; exit 1; }
done
for input in nad83_navd88.gpkg nad83_navd88.fgb; do
  "$geoplumb" info "$work/$input" >"$work/$input.info" 2>&1 \
    || { cat "$work/$input.info"; echo "FAIL: geoplumb info $input"; exit 1; }
done

refused=0
if "$geoplumb" run "$work/layers.toml" dem --bbox=7.5,46.5,7.6,46.6 --crs EPSG:4326+5773 --resolution 0.000277777777777778 \
  -o "$work/dem.tif" >"$work/dem.log" 2>&1; then
  echo "RESULT refusal dem.tif --crs EPSG:4326+5773: geoplumb run wrote the file FAIL"
elif ! grep -q "has a vertical part" "$work/dem.log" || [ -e "$work/dem.tif" ]; then
  cat "$work/dem.log"
  echo "RESULT refusal dem.tif --crs EPSG:4326+5773: no vertical part named, or a file left behind FAIL"
else
  refused=1
  echo "RESULT refusal dem.tif --crs EPSG:4326+5773: refused naming the vertical part, no file PASS"
fi

python3 -I - "$work" "${cases[@]}" <<'EOF'
import sys
from pathlib import Path

from osgeo import ogr, osr

ogr.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
cases = [case.split() for case in sys.argv[2:]]
failures = []


def horizontal(reference):
    stripped = reference.Clone()
    stripped.StripVertical()
    stripped.AutoIdentifyEPSG()
    return stripped


def fields(feature):
    return {feature.GetFieldDefnRef(index).GetName(): feature.GetField(index) for index in range(feature.GetFieldCount())}


for input in ["nad83_navd88.gpkg", "nad83_navd88.fgb"]:
    before = len(failures)
    dataset = ogr.Open(str(work / input))
    expected = f"EPSG:{horizontal(dataset.GetLayer(0).GetSpatialRef()).GetAuthorityCode(None)}"
    lines = (work / f"{input}.info").read_text().splitlines()
    crs = next((line.split(": ", 1)[1] for line in lines if line.startswith("crs: ")), None)
    if crs != expected:
        failures.append(f"info {input}: crs {crs}, ogrinfo stripped of its vertical part {expected}")
    print(f"RESULT info {input}: crs {crs} against {expected} {'PASS' if len(failures) == before else 'FAIL'}")

for layer, input, crs in cases:
    before = len(failures)
    ours_dataset = ogr.Open(str(work / f"{layer}.ours.gpkg"))
    theirs_dataset = ogr.Open(str(work / f"{layer}.theirs.gpkg"))
    ours, theirs = ours_dataset.GetLayer(0), theirs_dataset.GetLayer(0)
    expected_reference = horizontal(theirs.GetSpatialRef())
    our_reference = ours.GetSpatialRef()
    if not our_reference.IsSame(expected_reference):
        failures.append(f"run {layer}: crs {our_reference.GetName()}, ogr2ogr's stripped {expected_reference.GetName()}")
    ours_by_name = {feature.GetField("NAME"): feature.Clone() for feature in ours}
    theirs_by_name = {feature.GetField("NAME"): feature.Clone() for feature in theirs}
    if sorted(ours_by_name) != sorted(theirs_by_name):
        failures.append(f"run {layer}: features {len(ours_by_name)}, ogr2ogr {len(theirs_by_name)}")
    worst = 0.0
    for name in set(ours_by_name) & set(theirs_by_name):
        ours_feature, theirs_feature = ours_by_name[name], theirs_by_name[name]
        if fields(ours_feature) != fields(theirs_feature):
            failures.append(f"run {layer} {name}: fields differ")
        # natural earth's sudan and united states rings touch themselves, which geos refuses to overlay
        ours_geometry, theirs_geometry = [g if g.IsValid() else g.MakeValid() for g in
                                          (ours_feature.GetGeometryRef(), theirs_feature.GetGeometryRef())]
        difference = ours_geometry.SymDifference(theirs_geometry).GetArea() / theirs_geometry.GetArea()
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"run {layer} {name}: geometry differs by {difference:.3g}")
    print(f"RESULT run {layer} --crs {crs}: {len(ours_by_name)} features against ogr2ogr's {len(theirs_by_name)}, "
          f"crs {our_reference.GetAuthorityCode(None)}, largest geometry difference {worst:.3g} "
          f"{'PASS' if len(failures) == before else 'FAIL'}")

for failure in failures[:40]:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
status=$?

if [ "$status" = 0 ] && [ "$refused" = 0 ]; then
  status=3
fi
case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
