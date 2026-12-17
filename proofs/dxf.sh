#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/dxf.sh
# reads gdal's dxf driver test files at gdal 3.13.3 and dxf files ogr2ogr writes from natural earth: 1:110m countries as
# hatches in layers named by continent, their centroids as mtext labels and 1:10m province outlines over europe as
# polylines in utm 33n. ogr opens the files with its default options, and decodes those of release AC1021 on as utf-8,
# which autocad writes there and gdal decodes by $DWGCODEPAGE.
# thresholds, fixed before the first run:
# info: geoplumb info gives ogrinfo -so -al -json's layer name, geometry type, feature count and field names and types,
# and an extent within 1e-9 of ogrinfo's;
# read: geoplumb run to a .gpkg holds ogr's features with a geometry in fid order with every field equal, points and
# lines with every vertex of each within 1e-9 of the extent from the other and lengths within 1e-9 of it, and polygons
# with a symmetric difference under 1e-9 of their area, since geoplumb's output keeps the points where it cut features
# at its tile edges;
# fids: compare_fids.py passes on every read;
# refused: five broken files fail with the reason, where gdal logs an error or a warning and gives what it read so far;
# differences: on files written below, where gdal loses or misplaces geometry or text without an error, gdal gives
# the first value of each case and geoplumb the second.
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces"
for entry in "${dxf_files[@]}"; do
  require_inputs "$dxf_data/${entry%%|*}"
done

mkdir "$work/files"
for entry in "${dxf_files[@]}"; do
  cp "$dxf_data/${entry%%|*}" "$work/files/"
done
ogr2ogr -q -f DXF "$work/files/countries_hatches.dxf" "$countries" -dialect SQLite \
  -sql "SELECT geometry, CONTINENT AS Layer FROM ne_110m_admin_0_countries" \
  || { echo "FAIL: ogr2ogr countries_hatches.dxf"; exit 1; }
ogr2ogr -q -f DXF "$work/files/countries_labels.dxf" "$countries" -dialect SQLite \
  -sql "SELECT ST_Centroid(geometry) AS geometry, 'LABEL(f:\"Arial\",s:2g,t:\"' || NAME || '\")' AS OGR_STYLE, NAME AS Text FROM ne_110m_admin_0_countries" \
  || { echo "FAIL: ogr2ogr countries_labels.dxf"; exit 1; }
ogr2ogr -q -f DXF "$work/files/provinces_lines.dxf" "$provinces" -t_srs EPSG:32633 -clipsrc 9 40 21 60 \
  -nlt MULTILINESTRING -select "" || { echo "FAIL: ogr2ogr provinces_lines.dxf"; exit 1; }

python3 -I - "$work" <<'EOF' || { echo "FAIL: listing the files"; exit 1; }
import sys
from pathlib import Path

from osgeo import gdal, ogr

ogr.DontUseExceptions()
gdal.PushErrorHandler("CPLQuietErrorHandler")
work = Path(sys.argv[1])


def segment_lengths(geometry):
    if geometry.GetGeometryCount():
        for index in range(geometry.GetGeometryCount()):
            yield from segment_lengths(geometry.GetGeometryRef(index))
        return
    points = geometry.GetPoints() or []
    for (x0, y0, *_), (x1, y1, *_) in zip(points, points[1:]):
        if (x0, y0) != (x1, y1):
            yield ((x1 - x0) ** 2 + (y1 - y0) ** 2) ** 0.5


with open(work / "layers.txt", "w") as layers:
    for path in sorted((work / "files").iterdir()):
        dataset = ogr.Open(str(path))
        geometries = [feature.GetGeometryRef().Clone() for feature in dataset.GetLayer(0) if feature.GetGeometryRef()] \
            if dataset else []
        if not geometries:
            print(f"{path.name}||", file=layers)
            continue
        envelopes = [geometry.GetEnvelope() for geometry in geometries if not geometry.IsEmpty()]
        west, east = min(e[0] for e in envelopes), max(e[1] for e in envelopes)
        south, north = min(e[2] for e in envelopes), max(e[3] for e in envelopes)
        pad = max(east - west, north - south, 1e-6 * max(map(abs, (west, south, east, north, 1.0))))
        # geoplumb reads a layer unsimplified at or below its median segment length, so the run takes half of ogr's
        lengths = sorted(length for geometry in geometries for length in segment_lengths(geometry))
        resolution = lengths[len(lengths) // 2] / 2 if lengths else pad / 1000
        print(f"{path.name}|{west - pad!r},{south - pad!r},{east + pad!r},{north + pad!r}|{resolution!r}", file=layers)
EOF

while IFS='|' read -r file bbox resolution; do
  "$geoplumb" info "$work/files/$file" >"$work/$file.info" 2>&1 || { mv "$work/$file.info" "$work/$file.refusal"; continue; }
  ogrinfo -so -al -json "$work/files/$file" >"$work/$file.ogrinfo" 2>/dev/null || { echo "FAIL: ogrinfo $file"; exit 1; }
  printf '[[layer]]\nname = "dxf"\nsource = { kind = "dxf", path = "%s", crs = "EPSG:3857" }\n' "$work/files/$file" >"$work/layer.toml"
  "$geoplumb" run "$work/layer.toml" dxf --bbox="$bbox" --crs EPSG:3857 --resolution "$resolution" -o "$work/$file.gpkg" \
    >"$work/$file.log" 2>&1 || { cat "$work/$file.log"; echo "FAIL: run $file"; exit 1; }
  [ -n "$bbox" ] || continue
  release=$(grep -a -m1 -A2 ACADVER "$work/files/$file" | grep -ao 'AC[0-9]\+')
  open_options=()
  [[ $release > AC1020 ]] && open_options=(ENCODING=UTF-8)
  compare_fids "$file" "$work/$file.gpkg" "$work/files/$file" entities "${open_options[@]}"
done <"$work/layers.txt"

python3 -I - "$work" "$geoplumb" <<'EOF'
import json
import re
import subprocess
import sys
from pathlib import Path

from osgeo import gdal, ogr

ogr.DontUseExceptions()
gdal.PushErrorHandler("CPLQuietErrorHandler")
work = Path(sys.argv[1])
failures = []
counts = {"info": 0, "read": 0, "refused": 0, "differences": 0}
REFUSALS = {
    "clusterfuzz-testcase-minimized-dxf_fuzzer-5400376672124928.dxf": "is not a group code",
    "clusterfuzz-testcase-minimized-shape_fuzzer-6126814756995072.dxf": "is not a group code",
    "header_extended.dxf": "the file ends inside its ENTITIES section",
    "insert-recursive-pair.dxf": "block RECURSIVEBLOCK1 is inserted inside itself",
    "insert-too-many-errors.dxf": "is not a group code",
}
# gdal adds the corner of the image to the boundary of a WIPEOUT, here a bow tie
IMAGE_CORNERS = {("wipeout.dxf", 0), ("BINARY_wipeout.dxf", 0)}


def union(polygons):
    joined = ogr.Geometry(ogr.wkbGeometryCollection)
    for polygon in polygons:
        joined.AddGeometry(polygon)
    return joined.UnaryUnion() if polygons else ogr.Geometry(ogr.wkbPolygon)


class Parts:
    def __init__(self, geometry, size):
        self.points, self.lines, self.polygons = [], [], []
        self.size = size
        self.add(geometry)

    def add(self, geometry):
        kind = ogr.GT_Flatten(geometry.GetGeometryType())
        if kind == ogr.wkbPoint:
            self.points.append(geometry.GetPoint_2D())
        elif kind == ogr.wkbLineString:
            self.add_line([point[:2] for point in geometry.GetPoints() or []])
        elif kind == ogr.wkbPolygon:
            rings = [[point[:2] for point in geometry.GetGeometryRef(index).GetPoints()]
                     for index in range(geometry.GetGeometryCount())]
            polygon = ogr.Geometry(ogr.wkbPolygon)
            for points in rings:
                ring = ogr.Geometry(ogr.wkbLinearRing)
                for x, y in points:
                    ring.AddPoint_2D(x, y)
                polygon.AddGeometry(ring)
            valid = polygon if polygon.IsValid() else polygon.MakeValid()
            if valid is None or valid.GetArea() <= 1e-12 * self.size ** 2:
                # a wall seen from above has no area, so its ring is compared as a line
                for ring in rings:
                    self.add_line(ring)
            else:
                self.polygons.append(valid)
        else:
            for index in range(geometry.GetGeometryCount()):
                self.add(geometry.GetGeometryRef(index))

    def add_line(self, points):
        # geoplumb's output leaves out a line whose vertices are all one point
        if len(set(points)) > 1:
            self.lines.append(points)


def line_collection(lines):
    joined = ogr.Geometry(ogr.wkbMultiLineString)
    for points in lines:
        line = ogr.Geometry(ogr.wkbLineString)
        for x, y in points:
            line.AddPoint_2D(x, y)
        joined.AddGeometry(line)
    return joined


def farthest_vertex(lines, others):
    farthest = 0.0
    for points in lines:
        for x, y in points:
            farthest = max(farthest, others.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
    return farthest


def geometry_difference(ours, theirs, size):
    ours, theirs = Parts(ours, size), Parts(theirs, size)
    if len(ours.points) != len(theirs.points) or bool(ours.lines) != bool(theirs.lines) \
            or bool(ours.polygons) != bool(theirs.polygons):
        return float("inf")
    worst = max((max(abs(a[0] - b[0]), abs(a[1] - b[1])) / size
                 for a, b in zip(sorted(ours.points), sorted(theirs.points))), default=0.0)
    if theirs.lines:
        our_lines, their_lines = line_collection(ours.lines), line_collection(theirs.lines)
        worst = max(worst, abs(our_lines.Length() - their_lines.Length()) / size,
                    farthest_vertex(ours.lines, their_lines) / size, farthest_vertex(theirs.lines, our_lines) / size)
    if theirs.polygons:
        our_union, their_union = union(ours.polygons), union(theirs.polygons)
        worst = max(worst, our_union.SymDifference(their_union).GetArea() / their_union.GetArea())
    return worst


def opened(path):
    # gdal decodes utf-8 text by $DWGCODEPAGE, and autocad writes utf-8 from release AC1021 on
    version = re.search(rb"\$ACADVER\s+1\s+AC(\d+)", path.read_bytes()[:4096]) if path.suffix == ".dxf" else None
    return gdal.OpenEx(str(path), open_options=["ENCODING=UTF-8"] if version and int(version[1]) >= 1021 else [])


def features(path):
    dataset = opened(path)
    return [feature.Clone() for feature in dataset.GetLayer(0)] if dataset else []


def with_geometry(all_features):
    return [feature for feature in all_features if feature.GetGeometryRef() and not feature.GetGeometryRef().IsEmpty()]


def values(feature):
    return {name: feature.GetField(name) if feature.IsFieldSetAndNotNull(name) else None
            for name in ("Layer", "PaperSpace", "SubClasses", "Linetype", "EntityHandle", "Text")}


def without_image_corner(geometry):
    ring = geometry.GetGeometryRef(0)
    boundary = ogr.Geometry(ogr.wkbLinearRing)
    for index in range(1, ring.GetPointCount() - 1):
        boundary.AddPoint_2D(*ring.GetPoint_2D(index))
    polygon = ogr.Geometry(ogr.wkbPolygon)
    polygon.AddGeometry(boundary)
    return polygon


def check(name):
    before = len(failures)
    refusal = work / f"{name}.refusal"
    if refusal.exists() or name in REFUSALS:
        text = refusal.read_text().strip() if refusal.exists() else "read"
        if name not in REFUSALS or REFUSALS[name] not in text:
            failures.append(f"{name}: {text}")
        counts["refused"] += 1
        print(f"RESULT refused {name}: {text.rsplit(name + ': ', 1)[-1]} {'PASS' if len(failures) == before else 'FAIL'}")
        return
    info = {}
    for line in (work / f"{name}.info").read_text().splitlines():
        key, value = line.removeprefix("- ").split(":", 1)
        info[key] = value.strip()
    layer = json.loads((work / f"{name}.ogrinfo").read_text())["layers"][0]
    geometry_field = layer["geometryFields"][0]
    expected = {"layer": layer["name"], "geometry": geometry_field["type"], "features": str(layer["featureCount"]), "crs": "none"}
    expected |= {field["name"]: field["type"] + (f"({field['subType']})" if "subType" in field else "")
                 for field in layer["fields"]}
    for key, value in expected.items():
        if info.get(key) != value:
            failures.append(f"info {name} {key}: geoplumb {info.get(key)!r}, ogrinfo {value!r}")
    extent = geometry_field["extent"]
    size = max(extent[2] - extent[0], extent[3] - extent[1], 1.0)
    if max(abs(a - float(b)) for a, b in zip(extent, info["extent"].split(","))) > 1e-9 * size:
        failures.append(f"info {name} extent: geoplumb {info['extent']}, ogrinfo {extent}")
    counts["info"] += 1
    ours, theirs = with_geometry(features(work / f"{name}.gpkg")), with_geometry(features(work / "files" / name))
    if len(ours) != len(theirs):
        failures.append(f"read {name}: {len(ours)} features, ogr {len(theirs)}")
    worst = 0.0
    for index, (our, their) in enumerate(zip(ours, theirs)):
        our_values, their_values = values(our), values(their)
        if our_values != their_values:
            failures.append(f"read {name} #{index}: geoplumb {our_values}, ogr {their_values}")
        geometry = their.GetGeometryRef()
        if (name, index) in IMAGE_CORNERS:
            geometry = without_image_corner(geometry)
        difference = geometry_difference(our.GetGeometryRef(), geometry, size)
        worst = max(worst, difference)
        if difference > 1e-9:
            failures.append(f"read {name} #{index}: geometry differs by {difference:.3g}")
    counts["read"] += 1
    unread = f", not read: {info['not read']}" if "not read" in info else ""
    print(f"RESULT read {name}: {len(ours)} features against ogr {len(theirs)}, largest geometry difference {worst:.3g}"
          f"{unread} {'PASS' if len(failures) == before else 'FAIL'}")


def total(measure):
    return lambda found: round(sum(measure(feature.GetGeometryRef()) for feature in found), 2)


def texts(found):
    return [feature.GetField("Text") for feature in found]


def first_x(found):
    return round(found[0].GetGeometryRef().GetPoint_2D(0)[0], 6)


def top(found):
    return round(max(feature.GetGeometryRef().GetEnvelope()[3] for feature in found), 6)


length, area = total(ogr.Geometry.Length), total(ogr.Geometry.GetArea)
SQUARE_SOLID = "0 SOLID|10 {0}|20 {0}|11 {1}|21 {0}|12 {0}|22 {1}|13 {1}|23 {1}|"
POINT_BLOCK = "0 BLOCK|2 DOT|0 POINT|10 1|20 0|0 ENDBLK|"
CLOSED_KNOTS = "".join(f"40 {knot}|" for knot in range(-3, 8))
CLOSED_POINTS = "".join(f"10 {x}|20 {y}|" for x, y in [(0, 0), (4, 0), (4, 4), (0, 4), (0, 0), (4, 0), (4, 4)])
MESH = "".join(f"0 VERTEX|10 {x}|20 {y}|70 64|" for x in range(3) for y in range(2))
SPLINE_EDGE = ("72 4|94 2|73 0|74 0|95 6|96 3|40 0|40 0|40 0|40 1|40 1|40 1|10 0|20 0|10 1|20 0|10 2|20 0|"
               "72 1|10 2|20 0|11 2|21 2|72 1|10 2|20 2|11 0|21 2|72 1|10 0|20 2|11 0|21 0|97 0|")
# name, blocks, entities, measure, gdal's value, geoplumb's value
DIFFERENCES = [
    ("a counterclockwise bulge of more than half a circle", "", "0 LWPOLYLINE|90 2|10 0|20 0|42 2|10 4|20 0|", length, 4.64, 11.07),
    ("an arc of 270 degrees ending at -180", "", "0 ARC|10 0|20 0|40 1|50 270|51 -180|", length, 1.57, 4.71),
    ("a closed spline with unclamped knots", "", f"0 SPLINE|70 11|71 3|72 11|73 7|{CLOSED_KNOTS}{CLOSED_POINTS}", length, 18.6, 11.68),
    ("a polygon mesh of 3 by 2 vertices", "", f"0 POLYLINE|66 1|70 16|71 3|72 2|{MESH}0 SEQEND|", area, 0, 2.0),
    ("a hatch edge of a spline before autocad 2010", "", f"0 HATCH|2 SOLID|91 1|92 1|93 4|{SPLINE_EDGE}", area, 0, 4.0),
    ("a triangle SOLID without a fourth corner", "", "0 SOLID|10 5|20 5|11 7|21 5|12 5|22 6|", area, 7.5, 1.0),
    ("a rectangular WIPEOUT", "", "0 WIPEOUT|10 0|20 0|11 4|21 0|12 0|22 2|13 1|23 1|71 1|91 2|14 -0.5|24 -0.5|14 0.5|24 0.5|", area, 0, 8.0),
    ("a fill inside another fill of a block", f"0 BLOCK|2 BADGE|{SQUARE_SOLID.format(0, 10)}{SQUARE_SOLID.format(4, 6)}0 ENDBLK|",
     "0 INSERT|2 BADGE|", lambda found: round(union(Parts(found[0].GetGeometryRef(), 10).polygons).GetArea(), 2), 96.0, 100.0),
    ("an array of 0 columns and 3 rows", POINT_BLOCK, "0 INSERT|2 DOT|70 0|71 3|45 5|", len, 1, 3),
    ("the base point of a block with a mirrored insert", POINT_BLOCK + "0 BLOCK|2 SHEET|10 10|20 0|0 INSERT|2 DOT|10 -12|20 0|230 -1|0 ENDBLK|",
     "0 INSERT|2 SHEET|", first_x, 21.0, 1.0),
    ("the attribute of an insert inside a block", POINT_BLOCK + "0 BLOCK|2 SHEET|0 INSERT|66 1|2 DOT|0 ATTRIB|10 1|20 1|1 P-7|2 TAG|0 SEQEND|0 ENDBLK|",
     "0 INSERT|2 SHEET|", texts, [None], [None, "P-7"]),
    ("the offset of a cloned DIMENSION", "0 BLOCK|2 *D1|0 LINE|10 0|20 0|11 5|21 0|0 ENDBLK|", "0 DIMENSION|2 *D1|12 0|22 100|", top, 0.0, 100.0),
    ("a DIMENSION in a block before its own block", "0 BLOCK|2 PLAN|0 DIMENSION|2 *D1|1  |0 ENDBLK|0 BLOCK|2 *D1|0 LINE|10 0|20 0|11 5|21 0|0 ENDBLK|",
     "0 INSERT|2 PLAN|", length, 0.0, 5.0),
    ("a LEADER flipped against a vertical direction", "", "0 LEADER|71 0|73 0|74 1|41 2|10 0|20 0|30 0|10 3|20 0|30 0|211 0|221 1|231 0|1001 ACAD|1070 77|1070 1|",
     top, 2.09, 0.0),
    ("an MTEXT format code cut by the 250 byte chunks", "", "0 MTEXT|3 {\\fAr|3 ial;Pump|1  station}|", texts, ["ial;Pump station"], ["Pump station"]),
    ("a stacked fraction in an MTEXT", "", "0 MTEXT|1 \\S3/4; inch|", texts, ["34inch"], ["3/4 inch"]),
    ("a caret before a digit in a TEXT", "", "0 TEXT|1 x^2|", texts, ["xr"], ["x^2"]),
    ("a unicode escape in a TEXT", "", "0 TEXT|1 caf\\U+00E9|", texts, ["caf\\U+00E9"], ["café"]),
    ("a euro sign in code page 1252", "", "0 TEXT|1 \x80 5|", texts, ["\x80 5"], ["€ 5"]),
]


def check_differences():
    for number, (what, blocks, entities, measure, gdal_value, geoplumb_value) in enumerate(DIFFERENCES):
        before = len(failures)
        groups = (f"0 SECTION|2 HEADER|9 $ACADVER|1 AC1015|0 ENDSEC|0 SECTION|2 BLOCKS|{blocks}0 ENDSEC|"
                  f"0 SECTION|2 ENTITIES|{entities}0 ENDSEC|0 EOF")
        path = work / f"difference_{number}.dxf"
        path.write_text("".join("\n".join((group.split(" ", 1) + [""])[:2]) + "\n" for group in groups.split("|")), encoding="latin-1")
        layer = work / "difference.toml"
        layer.write_text(f'[[layer]]\nname = "dxf"\nsource = {{ kind = "dxf", path = "{path}", crs = "EPSG:3857" }}\n')
        output = path.with_suffix(".gpkg")
        run = subprocess.run([sys.argv[2], "run", str(layer), "dxf", "--bbox=-200,-200,200,200", "--crs", "EPSG:3857",
                              "--resolution", "0.02", "-o", str(output)], capture_output=True, text=True)
        if run.returncode:
            failures.append(f"difference {what}: {run.stderr.strip()}")
            continue
        found = [measure(features(path)), measure(features(output))]
        if found != [gdal_value, geoplumb_value]:
            failures.append(f"difference {what}: gdal and geoplumb give {found}, expected {[gdal_value, geoplumb_value]}")
        counts["differences"] += 1
        print(f"RESULT difference {what}: gdal {found[0]}, geoplumb {found[1]} {'PASS' if len(failures) == before else 'FAIL'}")


for line in (work / "layers.txt").read_text().splitlines():
    check(line.split("|")[0])
check_differences()

print(f"RESULT {counts['info']} infos, {counts['read']} reads, {counts['refused']} refusals, {counts['differences']} differences")
for failure in failures[:80]:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
status=$?
[ "$status" -eq 0 ] && status=$fid_status

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
