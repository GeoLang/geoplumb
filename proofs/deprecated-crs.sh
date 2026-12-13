#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/deprecated-crs.sh
# writes natural earth 1:110m countries between 85 s and 85 n as a GeoPackage in web mercator whose srs row names the
# deprecated EPSG:3785, and plain in EPSG:4326, then reads them with the deprecated codes EPSG:3785, which proj.db's
# deprecation table replaces with EPSG:3857, and EPSG:4172, which it gives two replacements.
# thresholds, fixed before the first run:
# info: geoplumb info on the EPSG:3785 GeoPackage prints the epsg code ogrinfo -so -json reports;
# run: geoplumb run of the EPSG:4326 layer to a .gpkg with --crs EPSG:3785 and --crs EPSG:4172 holds every feature
# of ogr2ogr -t_srs's output by NAME with a polygon symmetric difference under 1e-9 of the feature's area in EPSG:4172
# and under 1e-2 in EPSG:3785, as in vector-convert.sh: geoplumb cuts features at its tile edges in the source crs and
# projects the cut points, where ogr2ogr keeps the straight chord. the epsg code is the one ogrinfo reports for
# ogr2ogr's output
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries"

ogr2ogr -q -f GPKG -clipsrc -180 -85 180 85 -nln countries "$work/wgs84.gpkg" "$countries" \
  || { echo "FAIL: ogr2ogr wgs84.gpkg"; exit 1; }
ogr2ogr -q -f GPKG -t_srs EPSG:3857 -nln countries "$work/deprecated.gpkg" "$work/wgs84.gpkg" \
  || { echo "FAIL: ogr2ogr deprecated.gpkg"; exit 1; }
python3 -I - "$work/deprecated.gpkg" <<'EOF' || { echo "FAIL: renaming the srs to EPSG:3785"; exit 1; }
import sqlite3
import sys

from osgeo import gdal, osr

osr.UseExceptions()
# gdal swaps a deprecated code for its replacement on import unless told not to
gdal.SetConfigOption("OSR_USE_NON_DEPRECATED", "NO")
deprecated = osr.SpatialReference()
deprecated.ImportFromEPSG(3785)
connection = sqlite3.connect(sys.argv[1])
connection.execute(
    "INSERT INTO gpkg_spatial_ref_sys (srs_name, srs_id, organization, organization_coordsys_id, definition) "
    "VALUES (?, 3785, 'EPSG', 3785, ?)", (deprecated.GetName(), deprecated.ExportToWkt()))
connection.execute("UPDATE gpkg_contents SET srs_id = 3785 WHERE table_name = 'countries'")
connection.execute("UPDATE gpkg_geometry_columns SET srs_id = 3785 WHERE table_name = 'countries'")
connection.commit()
EOF

cat >"$work/layers.toml" <<TOML
[[layer]]
name = "wgs84"
source = { kind = "gpkg", path = "$work/wgs84.gpkg" }
TOML

"$geoplumb" info "$work/deprecated.gpkg" >"$work/deprecated.info" 2>&1 \
  || { cat "$work/deprecated.info"; echo "FAIL: geoplumb info deprecated.gpkg"; exit 1; }
ogrinfo -so -al -json "$work/deprecated.gpkg" >"$work/deprecated.ogrinfo" 2>/dev/null \
  || { echo "FAIL: ogrinfo deprecated.gpkg"; exit 1; }
codes=(3785 4172)
for code in "${codes[@]}"; do
  case $code in
    3785) window=(--bbox=-20037508.342789244,-19971868.88040857,20037508.342789244,19971868.88040857 --resolution 1000) ;;
    *) window=(--bbox=-180,-85,180,85 --resolution 0.01) ;;
  esac
  "$geoplumb" run "$work/layers.toml" wgs84 "${window[@]}" --crs "EPSG:$code" -o "$work/$code.ours.gpkg" \
    >"$work/$code.log" 2>&1 || { cat "$work/$code.log"; echo "FAIL: run --crs EPSG:$code"; exit 1; }
  # ogr2ogr 3.13.3 fails on the deprecation warning, which counts as an error while it reads the layer definition
  imported=$(python3 -I -c '
import sys
from osgeo import osr
osr.UseExceptions()
reference = osr.SpatialReference()
reference.ImportFromEPSG(int(sys.argv[1]))
print(f"{reference.GetAuthorityName(None)}:{reference.GetAuthorityCode(None)}")' "$code" 2>/dev/null) \
    || { echo "FAIL: osr ImportFromEPSG($code)"; exit 1; }
  ogr2ogr -q -f GPKG -t_srs "$imported" "$work/$code.theirs.gpkg" "$work/wgs84.gpkg" \
    || { echo "FAIL: ogr2ogr -t_srs $imported"; exit 1; }
done

python3 -I - "$work" "${codes[@]}" <<'EOF'
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work, codes = Path(sys.argv[1]), sys.argv[2:]
failures = []


def epsg_code(reference):
    return f"EPSG:{reference.GetAuthorityCode(None)}" if reference.GetAuthorityName(None) == "EPSG" else "none"


before = len(failures)
[ogrs] = json.loads((work / "deprecated.ogrinfo").read_text())["layers"]
projjson = ogrs["geometryFields"][0]["coordinateSystem"]["projjson"]
expected = f"EPSG:{projjson['id']['code']}"
lines = (work / "deprecated.info").read_text().splitlines()
crs = next((line.split(": ", 1)[1] for line in lines if line.startswith("crs: ")), None)
if crs != expected:
    failures.append(f"info deprecated.gpkg: crs {crs}, ogrinfo {expected}")
print(f"RESULT info deprecated.gpkg (srs EPSG:3785): crs {crs} against ogrinfo's {expected} "
      f"{'PASS' if len(failures) == before else 'FAIL'}")

for code in codes:
    before = len(failures)
    ours_dataset = ogr.Open(str(work / f"{code}.ours.gpkg"))
    theirs_dataset = ogr.Open(str(work / f"{code}.theirs.gpkg"))
    ours, theirs = ours_dataset.GetLayer(0), theirs_dataset.GetLayer(0)
    our_code, their_code = epsg_code(ours.GetSpatialRef()), epsg_code(theirs.GetSpatialRef())
    if our_code != their_code:
        failures.append(f"run --crs EPSG:{code}: crs {our_code}, ogr2ogr {their_code}")
    ours_by_name = {feature.GetField("NAME"): feature.Clone() for feature in ours}
    theirs_by_name = {feature.GetField("NAME"): feature.Clone() for feature in theirs}
    if sorted(ours_by_name) != sorted(theirs_by_name):
        failures.append(f"run --crs EPSG:{code}: {len(ours_by_name)} features, ogr2ogr {len(theirs_by_name)}")
    worst = 0.0
    threshold = 1e-2 if code == "3785" else 1e-9
    for name in set(ours_by_name) & set(theirs_by_name):
        # natural earth's sudan and united states rings touch themselves, which geos refuses to overlay
        ours_geometry, theirs_geometry = [g if g.IsValid() else g.MakeValid() for g in
                                          (ours_by_name[name].GetGeometryRef(), theirs_by_name[name].GetGeometryRef())]
        difference = ours_geometry.SymDifference(theirs_geometry).GetArea() / theirs_geometry.GetArea()
        worst = max(worst, difference)
        if difference >= threshold:
            failures.append(f"run --crs EPSG:{code} {name}: geometry differs by {difference:.3g}")
    print(f"RESULT run --crs EPSG:{code}: crs {our_code} against ogr2ogr's {their_code}, {len(ours_by_name)} features, "
          f"largest geometry difference {worst:.3g} {'PASS' if len(failures) == before else 'FAIL'}")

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
