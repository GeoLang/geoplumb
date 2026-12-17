#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> PROJ_DATA=<proj 9.9.0 share/proj> proofs/mapinfo.sh
# reads gdal's mapinfo driver test files at gdal 3.13.3, tab and mif with every object type, field type, charset
# and block size gdal's tests hold, compressed coordinates and deleted records among them, and tab and mif files
# ogr2ogr writes from natural earth: 1:110m countries in EPSG:4326 as tab and mif, the same in utm 33n as tab, and
# 1:10m province outlines over europe as multilines.
# thresholds, fixed before the first run:
# info: geoplumb info on every file gives ogrinfo -so -al -json's layer name, geometry type, field names and types,
# an extent within 1e-9 of ogrinfo's, the feature count of OGR's iteration, and the epsg code or else the name of the
# crs OGR's layer has, with no crs where OGR gives the engineering crs of a NonEarth file;
# read: geoplumb run of every file with a geometry to a .gpkg in the file's own crs, or EPSG:3857 named in the layer
# for a NonEarth file, holds OGR's
# features with a geometry in fid order, every field equal, dates as iso 8601 text, polygons with a symmetric
# difference under 1e-9 of their area, lines with a length within 1e-9 of OGR's and every OGR vertex within 1e-9 of
# the extent from geoplumb's line, and points within 1e-9 of the extent, as sqlite.sh compares them, since geoplumb's
# output keeps the points where it cut features at its tile edges;
# fids: compare_fids.py passes on every read, the files with deleted records among them;
# crs: geoplumb run of every file in a projected crs to EPSG:4326 holds the features of ogr2ogr -t_srs EPSG:4326
# with every ogr2ogr vertex within 1e-7 degrees of geoplumb's geometry and a polygon symmetric difference under 1e-2
# of the area, as vector-convert.sh allows for geoplumb's cuts at its tile edges
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
: "${PROJ_DATA:?set PROJ_DATA to PROJ 9.9.0 share/proj, whose crs names geoplumb compares against}"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces"
# a .id of a table with no geometry is empty
for entry in "${mapinfo_files[@]}"; do
  [ -e "$mapinfo_data/${entry%%|*}" ] || { echo "INCONCLUSIVE: $mapinfo_data/${entry%%|*} is missing, run proofs/fetch.sh"; exit 1; }
done

mkdir "$work/files" "$work/zips"
for entry in "${mapinfo_files[@]}"; do
  file=${entry%%|*}
  case $file in
    *.zip) unzip -q -o "$mapinfo_data/$file" -d "$work/zips" || { echo "FAIL: unzip $file"; exit 1; } ;;
    *) cp "$mapinfo_data/$file" "$work/files/" ;;
  esac
done
mv "$work/zips/"* "$work/files/"

ogr2ogr -q -f "MapInfo File" -select NAME,POP_EST,CONTINENT,ISO_A3 "$work/files/countries.tab" "$countries" \
  || { echo "FAIL: ogr2ogr countries.tab"; exit 1; }
ogr2ogr -q -f "MapInfo File" -dsco FORMAT=MIF -select NAME,POP_EST,CONTINENT,ISO_A3 "$work/files/countries.mif" \
  "$countries" || { echo "FAIL: ogr2ogr countries.mif"; exit 1; }
ogr2ogr -q -f "MapInfo File" -select NAME,POP_EST -clipsrc 9 40 21 60 -t_srs EPSG:32633 \
  "$work/files/countries_utm.tab" "$countries" || { echo "FAIL: ogr2ogr countries_utm.tab"; exit 1; }
ogr2ogr -q -f "MapInfo File" -select name,adm1_code -clipsrc 5 45 15 55 -nlt MULTILINESTRING \
  "$work/files/provinces_lines.tab" "$provinces" || { echo "FAIL: ogr2ogr provinces_lines.tab"; exit 1; }

python3 -I - "$work" <<'EOF' || { echo "FAIL: listing the layers"; exit 1; }
import sys
from pathlib import Path

from osgeo import ogr, osr

ogr.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])


def segment_lengths(layer):
    def walk(geometry):
        if geometry.GetGeometryCount():
            for index in range(geometry.GetGeometryCount()):
                yield from walk(geometry.GetGeometryRef(index))
            return
        points = geometry.GetPoints() or []
        for (x0, y0, *_), (x1, y1, *_) in zip(points, points[1:]):
            if (x0, y0) != (x1, y1):
                yield ((x1 - x0) ** 2 + (y1 - y0) ** 2) ** 0.5
    layer.ResetReading()
    for feature in layer:
        if feature.GetGeometryRef() is not None:
            yield from walk(feature.GetGeometryRef())


with open(work / "layers.txt", "w") as layers:
    for path in sorted((work / "files").iterdir()):
        if path.suffix.lower() not in (".tab", ".mif"):
            continue
        dataset = ogr.Open(str(path))
        layer = dataset.GetLayer(0)
        reference = layer.GetSpatialRef()
        earth = reference is not None and not reference.IsLocal()
        with_geometry = any(feature.GetGeometryRef() is not None and not feature.GetGeometryRef().IsEmpty()
                            for feature in layer)
        if with_geometry:
            west, east, south, north = layer.GetExtent()
            pad = max(east - west, north - south, 1.0)
            bbox = f"{west - pad!r},{south - pad!r},{east + pad!r},{north + pad!r}"
            # geoplumb reads a layer unsimplified at or below its median segment length, so the run takes that length
            lengths = sorted(segment_lengths(layer))
            resolution = lengths[len(lengths) // 2] if lengths else pad / 1000
            # a NonEarth file has no crs geoplumb reads, so its layer names one, which leaves the coordinates as they are
            crs_text = reference.ExportToWkt(["FORMAT=WKT2_2019"]) if earth else "EPSG:3857"
            (work / f"{path.name}.wkt").write_text(crs_text)
            wgs84_window = ""
            if earth and reference.IsProjected():
                wgs84 = osr.SpatialReference()
                wgs84.ImportFromEPSG(4326)
                wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
                transform = osr.CoordinateTransformation(reference, wgs84)
                west84, south84, east84, north84 = transform.TransformBounds(west, south, east, north, 21)
                pad84 = max(east84 - west84, north84 - south84, 1.0)
                wgs84_window = f"{west84 - pad84!r},{south84 - pad84!r},{east84 + pad84!r},{north84 + pad84!r}|{pad84 / 2e4!r}"
            print(f"{path.name}|{bbox}|{resolution!r}|{wgs84_window or '|'}|{'' if earth else 'EPSG:3857'}", file=layers)
        else:
            print(f"{path.name}|||||", file=layers)
EOF

{
  while IFS='|' read -r file _ _ _ _ layer_crs; do
    printf '[[layer]]\nname = "%s"\nsource = { kind = "mapinfo", path = "%s"%s }\n\n' "$file" "$work/files/$file" \
      "${layer_crs:+, crs = \"$layer_crs\"}"
  done <"$work/layers.txt"
} >"$work/layers.toml"

while IFS='|' read -r file bbox resolution wgs84_bbox wgs84_resolution _; do
  "$geoplumb" info "$work/files/$file" >"$work/$file.info" 2>&1 \
    || { cat "$work/$file.info"; echo "FAIL: info $file"; exit 1; }
  ogrinfo -so -al -json "$work/files/$file" >"$work/$file.ogrinfo" 2>/dev/null || { echo "FAIL: ogrinfo $file"; exit 1; }
  [ -n "$bbox" ] || continue
  "$geoplumb" run "$work/layers.toml" "$file" --bbox="$bbox" --crs "$(cat "$work/$file.wkt")" \
    --resolution "$resolution" -o "$work/$file.native.gpkg" >"$work/$file.log" 2>&1 \
    || { cat "$work/$file.log"; echo "FAIL: run $file"; exit 1; }
  compare_fids "$file" "$work/$file.native.gpkg" "$work/files/$file" "${file%.*}"
  [ -n "$wgs84_bbox" ] || continue
  "$geoplumb" run "$work/layers.toml" "$file" --bbox="$wgs84_bbox" --crs EPSG:4326 --resolution "$wgs84_resolution" \
    -o "$work/$file.wgs84.gpkg" >"$work/$file.log" 2>&1 || { cat "$work/$file.log"; echo "FAIL: run $file to EPSG:4326"; exit 1; }
  ogr2ogr -q -f GPKG -t_srs EPSG:4326 "$work/$file.ogr84.gpkg" "$work/files/$file" \
    || { echo "FAIL: ogr2ogr $file to EPSG:4326"; exit 1; }
done <"$work/layers.txt"

python3 -I - "$work" <<'EOF'
import json
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work = Path(sys.argv[1])
failures = []
counts = {"info": 0, "read": 0, "crs": 0}


def vertices(geometry):
    if geometry.GetGeometryCount():
        for index in range(geometry.GetGeometryCount()):
            yield from vertices(geometry.GetGeometryRef(index))
    else:
        yield from geometry.GetPoints() or []


def geometry_difference(ours, theirs, size):
    # natural earth's sudan and united states rings touch themselves, which geos refuses to overlay
    ours, theirs = [g if g.IsValid() else g.MakeValid() for g in (ours, theirs)]
    dimension = theirs.GetDimension()
    if dimension == 2:
        return ours.SymDifference(theirs).GetArea() / theirs.GetArea()
    if dimension == 1:
        length = theirs.Length()
        worst = abs(ours.Length() - length) / length if length else ours.Length()
        for x, y, *_ in vertices(theirs):
            worst = max(worst, ours.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")) / size)
        return worst
    our_points, their_points = sorted(vertices(ours)), sorted(vertices(theirs))
    if len(our_points) != len(their_points):
        return float("inf")
    return max((max(abs(a[0] - b[0]), abs(a[1] - b[1])) / size for a, b in zip(our_points, their_points)), default=0.0)


def ogr_value(feature, index):
    if not feature.IsFieldSetAndNotNull(index):
        return None
    kind = feature.GetFieldDefnRef(index).GetType()
    if kind == ogr.OFTDateTime:
        return feature.GetFieldAsISO8601DateTime(index)
    if kind == ogr.OFTDate:
        return feature.GetFieldAsString(index).replace("/", "-")
    return feature.GetField(index)


def values(feature):
    return {feature.GetFieldDefnRef(index).GetName(): ogr_value(feature, index)
            for index in range(feature.GetFieldCount())}


def opened_layer(path):
    # gdal's python bindings free a layer with its dataset, so the dataset is returned beside it
    dataset = ogr.Open(str(path))
    return dataset, dataset.GetLayer(0)


def with_geometry(path):
    dataset, layer = opened_layer(path)
    return [feature.Clone() for feature in layer
            if feature.GetGeometryRef() is not None and not feature.GetGeometryRef().IsEmpty()]


def info_lines(path):
    lines = path.read_text().splitlines()
    summary = {line.split(": ", 1)[0]: line.split(": ", 1)[1] for line in lines if ": " in line and not line.startswith("- ")}
    fields = [tuple(line[2:].split(": ", 1)) for line in lines if line.startswith("- ")]
    return summary, fields


def check_info(name):
    before = len(failures)
    summary, fields = info_lines(work / f"{name}.info")
    [layer] = json.loads((work / f"{name}.ogrinfo").read_text())["layers"]
    dataset, theirs_layer = opened_layer(work / "files" / name)
    iterated = len(list(theirs_layer))
    geometry_fields = layer.get("geometryFields", [])
    expected_type = geometry_fields[0]["type"] if geometry_fields else "None"
    expected = {"layer": layer["name"], "geometry": expected_type, "features": str(iterated)}
    for key, value in expected.items():
        if summary.get(key) != value:
            failures.append(f"info {name} {key}: geoplumb {summary.get(key)!r}, ogrinfo {value!r}")
    their_fields = [(field["name"], field["type"] + (f"({field['subType']})" if "subType" in field else ""))
                    for field in layer["fields"]]
    if fields != their_fields:
        failures.append(f"info {name} fields: geoplumb {fields}, ogrinfo {their_fields}")
    extent = geometry_fields[0].get("extent") if geometry_fields else None
    our_extent = summary.get("extent", "none")
    if extent is None:
        if our_extent != "none":
            failures.append(f"info {name} extent: geoplumb {our_extent}, ogrinfo none")
    else:
        ours = [float(value) for value in our_extent.split(", ")] if our_extent != "none" else None
        size = max(extent[2] - extent[0], extent[3] - extent[1], 1.0)
        if ours is None or max(abs(a - b) for a, b in zip(ours, extent)) > 1e-9 * size:
            failures.append(f"info {name} extent: geoplumb {our_extent}, ogrinfo {extent}")
    # ogrinfo -json gives a mif layer no coordinateSystem, so the crs comes from OGR's layer
    reference = theirs_layer.GetSpatialRef()
    if reference is None or reference.IsLocal():
        expected_crs = "none"
    elif reference.GetAuthorityName(None) == "EPSG":
        expected_crs = f"EPSG:{reference.GetAuthorityCode(None)}"
    else:
        expected_crs = reference.GetName()
    if summary.get("crs") != expected_crs:
        failures.append(f"info {name} crs: geoplumb {summary.get('crs')!r}, ogrinfo {expected_crs!r}")
    counts["info"] += 1
    print(f"RESULT info {name}: {summary.get('features')} features, {summary.get('geometry')}, "
          f"{len(fields)} fields, crs {summary.get('crs')} {'PASS' if len(failures) == before else 'FAIL'}")


def check_read(name):
    before = len(failures)
    ours = with_geometry(work / f"{name}.native.gpkg")
    theirs = with_geometry(work / "files" / name)
    dataset, theirs_layer = opened_layer(work / "files" / name)
    west, east, south, north = theirs_layer.GetExtent()
    size = max(east - west, north - south, 1e-6)
    if len(ours) != len(theirs):
        failures.append(f"read {name}: {len(ours)} features, ogr {len(theirs)}")
    worst = 0.0
    for position, (our_feature, their_feature) in enumerate(zip(ours, theirs)):
        ours_values, theirs_values = values(our_feature), values(their_feature)
        for field, value in theirs_values.items():
            if ours_values.get(field) != value:
                failures.append(f"read {name} #{position} {field}: geoplumb {ours_values.get(field)!r}, ogr {value!r}")
        difference = geometry_difference(our_feature.GetGeometryRef(), their_feature.GetGeometryRef(), size)
        worst = max(worst, difference)
        if difference >= 1e-9:
            failures.append(f"read {name} #{position}: geometry differs by {difference:.3g}")
    counts["read"] += 1
    print(f"RESULT read {name}: geoplumb {len(ours)} features against ogr {len(theirs)}, largest geometry "
          f"difference {worst:.3g} {'PASS' if len(failures) == before else 'FAIL'}")


def check_crs(name):
    before = len(failures)
    ours = with_geometry(work / f"{name}.wgs84.gpkg")
    theirs = with_geometry(work / f"{name}.ogr84.gpkg")
    if len(ours) != len(theirs):
        failures.append(f"crs {name}: {len(ours)} features, ogr2ogr {len(theirs)}")
    worst_vertex = worst_area = 0.0
    for position, (our_feature, their_feature) in enumerate(zip(ours, theirs)):
        our_geometry, their_geometry = our_feature.GetGeometryRef(), their_feature.GetGeometryRef()
        for x, y, *_ in vertices(their_geometry):
            worst_vertex = max(worst_vertex, our_geometry.Distance(ogr.CreateGeometryFromWkt(f"POINT ({x!r} {y!r})")))
        if their_geometry.GetDimension() == 2:
            our_geometry, their_geometry = [g if g.IsValid() else g.MakeValid() for g in (our_geometry, their_geometry)]
            worst_area = max(worst_area, our_geometry.SymDifference(their_geometry).GetArea() / their_geometry.GetArea())
    if worst_vertex >= 1e-7 or worst_area >= 1e-2:
        failures.append(f"crs {name}: vertex distance {worst_vertex:.3g}, area difference {worst_area:.3g}")
    counts["crs"] += 1
    print(f"RESULT crs {name}: geoplumb {len(ours)} features against ogr2ogr {len(theirs)}, largest vertex distance "
          f"{worst_vertex:.3g} degrees, area difference {worst_area:.3g} {'PASS' if len(failures) == before else 'FAIL'}")


for line in (work / "layers.txt").read_text().splitlines():
    name, bbox, _, wgs84_bbox, _, _ = line.split("|")
    check_info(name)
    if bbox:
        check_read(name)
    if wgs84_bbox:
        check_crs(name)

print(f"RESULT {counts['info']} infos, {counts['read']} reads, {counts['crs']} crs runs")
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
