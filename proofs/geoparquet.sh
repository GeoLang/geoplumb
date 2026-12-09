#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/geoparquet.sh
# reads natural earth 1:110m countries and 1:10m states and provinces as geojson, has ogr2ogr write each as geoparquet
# with its defaults, and compares geoplumb's read and write of geoparquet with ogr's.
# thresholds, fixed before the first run:
# `geoplumb info` on each ogr2ogr .parquet names the layer ogrinfo -so -al -json does, with the same feature count,
# geometry type, epsg code, field names and field types, and an extent within 1e-9 of ogrinfo's;
# read: `geoplumb run -o .gpkg` from a geoparquet source over the ogr2ogr .parquet holds every feature ogr reads from
# it, matched by NAME or adm1_code, with the same field names, equal values and a symmetric difference under 1e-9 of
# the feature's area;
# write: ogr reads `geoplumb run -o .parquet` from the countries geojson source with every source feature, the source's
# field names and ogr field types, equal values, epsg 4326 and a symmetric difference under 1e-9 of the area. the same
# holds for a utm 32n geopackage ogr2ogr wrote, written with --crs EPSG:32632, with epsg 32632. a .parquet geoplumb
# wrote from its read of each ogr2ogr .parquet equals ogr's read of that .parquet the same way. the provinces are not
# written from their geojson: VecSrc cuts antarctica at tile edges and the dissolve leaves an invalid multipolygon
# 1e-3 of its area off, in a .gpkg output as well ogr finds WKB geometry, a covering
# bbox column, one row group per 65536 rows and snappy compression in every .parquet geoplumb writes;
# window: over http, from a countries .parquet ogr2ogr wrote with 8 rows per row group sorted by bbox, `geoplumb run
# --bbox` holds the features ogr2ogr -spat -clipsrc spat_extent writes, matched by NAME with a symmetric difference
# under 1e-9 of the area, and the byte ranges geoplumb requests fall in exactly the row groups whose rows' bboxes touch
# a tile geoplumb pulls, which is fewer than every row group. the tiles are the 256-pixel squares of the grid anchored
# at the file extent's west and north edges with a pixel of the extent's longer side over 1024
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
server=
trap '[ -n "$server" ] && kill "$server"; rm -rf "$work"' EXIT
require_inputs "$countries" "$provinces"
ogrinfo --formats | grep -q '^ *Parquet ' || { echo "INCONCLUSIVE: this GDAL has no Parquet driver"; exit 1; }

world=(--bbox=-180,-90,180,90 --crs EPSG:4326 --resolution 0.00001)
for name in countries provinces; do
  input=${!name}
  ogr2ogr -q -f Parquet "$work/$name.parquet" "$input" || { echo "FAIL: ogr2ogr $name.parquet"; exit 1; }
  "$geoplumb" info "$work/$name.parquet" >"$work/$name.info" 2>&1 \
    || { cat "$work/$name.info"; echo "FAIL: geoplumb info $name.parquet"; exit 1; }
  ogrinfo -so -al -json "$work/$name.parquet" >"$work/$name.ogrinfo" || { echo "FAIL: ogrinfo $name.parquet"; exit 1; }
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "geoparquet", path = "$work/$name.parquet" }

[[layer]]
name = "${name}_geojson"
source = { kind = "geojson", path = "$input" }
TOML
  runs=("$name read.gpkg" "$name roundtrip.parquet")
  [ "$name" = countries ] && runs+=("${name}_geojson write.parquet")
  for run in "${runs[@]}"; do
    read -r layer output <<<"$run"
    "$geoplumb" run "$work/$name.toml" "$layer" "${world[@]}" -o "$work/$name.$output" >"$work/$name.$output.log" 2>&1 \
      || { cat "$work/$name.$output.log"; echo "FAIL: run $layer -o $output"; exit 1; }
  done
done

ogr2ogr -q -t_srs EPSG:32632 -clipsrc 2 42 16 56 "$work/europe_utm.gpkg" "$countries" || { echo "FAIL: ogr2ogr utm"; exit 1; }
read -r utm_bbox < <(python3 -I -c '
import sys
from osgeo import ogr
ogr.UseExceptions()
dataset = ogr.Open(sys.argv[1])
west, east, south, north = dataset.GetLayer().GetExtent()
print(f"{west - 1000!r},{south - 1000!r},{east + 1000!r},{north + 1000!r}")
' "$work/europe_utm.gpkg")
cat >"$work/utm.toml" <<TOML
[[layer]]
name = "europe_utm"
source = { kind = "gpkg", path = "$work/europe_utm.gpkg" }
TOML
"$geoplumb" run "$work/utm.toml" europe_utm "--bbox=$utm_bbox" --crs EPSG:32632 --resolution 1 -o "$work/europe_utm.parquet" \
  >"$work/europe_utm.log" 2>&1 || { cat "$work/europe_utm.log"; echo "FAIL: run europe_utm"; exit 1; }

window_bbox="5 45 15 55"
ogr2ogr -q -f Parquet -lco ROW_GROUP_SIZE=8 -lco SORT_BY_BBOX=YES "$work/sorted.parquet" "$countries" \
  || { echo "FAIL: ogr2ogr sorted.parquet"; exit 1; }
read -r -a spat <<<"$window_bbox"
ogr2ogr -q -spat "${spat[@]}" -clipsrc spat_extent "$work/window.ogr.gpkg" "$work/sorted.parquet" \
  || { echo "FAIL: ogr2ogr -spat"; exit 1; }
cat >"$work/serve.py" <<'EOF'
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

body = open(sys.argv[1], "rb").read()
log = open(sys.argv[2], "a", buffering=1)


class RangeHandler(BaseHTTPRequestHandler):
    def headers_for(self, status, length):
        self.send_response(status)
        self.send_header("ETag", '"proof"')
        self.send_header("Content-Length", str(length))

    def do_HEAD(self):
        self.headers_for(200, len(body))
        self.end_headers()

    def do_GET(self):
        first, last = (int(value) for value in self.headers["Range"].removeprefix("bytes=").split("-"))
        log.write(f"{first} {last}\n")
        self.headers_for(206, last - first + 1)
        self.send_header("Content-Range", f"bytes {first}-{last}/{len(body)}")
        self.end_headers()
        self.wfile.write(body[first:last + 1])

    def log_message(self, *arguments):
        pass


server = ThreadingHTTPServer(("127.0.0.1", 0), RangeHandler)
print(server.server_address[1], flush=True)
server.serve_forever()
EOF
python3 -I "$work/serve.py" "$work/sorted.parquet" "$work/ranges.log" >"$work/port" &
server=$!
until [ -s "$work/port" ]; do sleep 0.1; done
cat >"$work/window.toml" <<TOML
[[layer]]
name = "window"
source = { kind = "geoparquet", url = "http://127.0.0.1:$(cat "$work/port")/sorted.parquet" }
TOML
"$geoplumb" run "$work/window.toml" window "--bbox=${window_bbox// /,}" --crs EPSG:4326 --resolution 0.00001 \
  -o "$work/window.gpkg" >"$work/window.log" 2>&1 || { cat "$work/window.log"; echo "FAIL: run window"; exit 1; }

python3 -I - "$work" "$countries" "$provinces" "$window_bbox" <<'EOF'
import json
import math
import struct
import sys
from pathlib import Path

from osgeo import ogr

ogr.UseExceptions()
work = Path(sys.argv[1])
sources = {"countries": sys.argv[2], "provinces": sys.argv[3]}
keys = {"countries": "NAME", "provinces": "adm1_code", "europe_utm": "NAME", "window": "NAME"}
window = [float(value) for value in sys.argv[4].split()]
failures = []


def geoplumb_info(text):
    layer = {"fields": {}}
    for line in text.strip().splitlines():
        if line.startswith("- "):
            field, kind = line[2:].rsplit(": ", 1)
            layer["fields"][field] = kind
        elif line != "fields:":
            key, value = line.split(": ", 1)
            layer[key] = value
    return layer


def ogr_type(field):
    subtype = field.get("subType")
    return f"{field['type']}({subtype})" if subtype else field["type"]


for name in sources:
    failures_before = len(failures)
    mine = geoplumb_info((work / f"{name}.info").read_text())
    [theirs] = json.loads((work / f"{name}.ogrinfo").read_text())["layers"]
    geometry_field = theirs["geometryFields"][0]
    projjson = (geometry_field.get("coordinateSystem") or {}).get("projjson", {})
    code = f"EPSG:{projjson['id']['code']}" if "id" in projjson else "none"
    pairs = [("layer", mine["layer"], theirs["name"]), ("features", int(mine["features"]), theirs["featureCount"]),
             ("geometry", mine["geometry"], geometry_field["type"]), ("crs", mine["crs"], code),
             ("fields", mine["fields"], {field["name"]: ogr_type(field) for field in theirs["fields"]})]
    for label, ours, ogrs in pairs:
        if ours != ogrs:
            failures.append(f"info {name}.parquet {label}: geoplumb {ours}, ogrinfo {ogrs}")
    extent = [float(value) for value in mine["extent"].split(", ")]
    worst_extent = max(abs(a - b) for a, b in zip(extent, geometry_field["extent"]))
    if worst_extent > 1e-9:
        failures.append(f"info {name}.parquet: extent {extent}, ogrinfo {geometry_field['extent']}")
    print(f"RESULT info {name}.parquet: {mine['features']} features, {len(mine['fields'])} fields of ogrinfo's "
          f"{len(theirs['fields'])}, geometry {mine['geometry']}, largest extent difference {worst_extent:.3g} "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")


def epsg(layer):
    reference = layer.GetSpatialRef()
    return reference.GetAuthorityCode(None) if reference else None


def field_types(layer):
    definition = layer.GetLayerDefn()
    types = {}
    for index in range(definition.GetFieldCount()):
        field = definition.GetFieldDefn(index)
        subtype = field.GetSubType()
        name = ogr.GetFieldTypeName(field.GetType())
        types[field.GetName()] = f"{name}({ogr.GetFieldSubTypeName(subtype)})" if subtype else name
    return types


def compare(label, ours_path, theirs_path, key, wanted_epsg, check_types):
    failures_before = len(failures)
    ours_dataset, theirs_dataset = ogr.Open(str(ours_path)), ogr.Open(str(theirs_path))
    ours, theirs = ours_dataset.GetLayer(0), theirs_dataset.GetLayer(0)
    if epsg(ours) != wanted_epsg:
        failures.append(f"{label}: epsg {epsg(ours)}, wanted {wanted_epsg}")
    our_types, their_types = field_types(ours), field_types(theirs)
    if sorted(our_types) != sorted(their_types):
        failures.append(f"{label}: fields {sorted(set(our_types) ^ set(their_types))} differ")
    if check_types:
        for field in sorted(set(our_types) & set(their_types)):
            if our_types[field] != their_types[field]:
                failures.append(f"{label} {field}: type {our_types[field]}, ogr {their_types[field]}")
    ours_by_key = {feature.GetField(key): feature for feature in ours}
    theirs_by_key = {feature.GetField(key): feature for feature in theirs}
    missing = sorted(set(theirs_by_key) - set(ours_by_key))
    extra = sorted(set(ours_by_key) - set(theirs_by_key))
    if missing or extra:
        failures.append(f"{label}: missing {missing[:5]}, extra {extra[:5]}")
    worst = 0.0
    for feature_key in sorted(set(ours_by_key) & set(theirs_by_key)):
        ours_feature, theirs_feature = ours_by_key[feature_key], theirs_by_key[feature_key]
        for field in set(our_types) & set(their_types):
            if ours_feature.GetField(field) != theirs_feature.GetField(field):
                failures.append(f"{label} {feature_key} {field}: geoplumb {ours_feature.GetField(field)!r}, "
                                f"ogr {theirs_feature.GetField(field)!r}")
        a, b = ours_feature.GetGeometryRef(), theirs_feature.GetGeometryRef()
        # natural earth's sudan and united states rings touch themselves, which geos refuses to overlay
        a, b = [geometry if geometry.IsValid() else geometry.MakeValid() for geometry in (a, b)]
        area = b.GetArea()
        ratio = a.SymDifference(b).GetArea() / area if area else a.SymDifference(b).GetArea()
        worst = max(worst, ratio)
        if ratio >= 1e-9:
            failures.append(f"{label} {feature_key}: symmetric difference {ratio:.3g} of the area")
    print(f"RESULT {label}: geoplumb {len(ours_by_key)} features against ogr {len(theirs_by_key)}, "
          f"{len(our_types)} fields, largest symmetric difference {worst:.3g} of a feature's area "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")


def check_layout(label, path):
    dataset = ogr.Open(str(path))
    layer = dataset.GetLayer(0)
    geo = json.loads(layer.GetMetadataItem("geo", "_PARQUET_METADATA_"))
    column = geo["columns"][geo["primary_column"]]
    row_groups = int(layer.GetMetadataItem("NUM_ROW_GROUPS", "_PARQUET_"))
    sizes = [int(layer.GetMetadataItem(f"ROW_GROUPS[{index}].NUM_ROWS", "_PARQUET_")) for index in range(row_groups)]
    codecs = {layer.GetMetadataItem(f"ROW_GROUPS[{index}].COLUMNS[0].COMPRESSION", "_PARQUET_")
              for index in range(row_groups)}
    rows = layer.GetFeatureCount()
    wanted_sizes = [min(65536, rows - start) for start in range(0, rows, 65536)]
    problems = []
    if column["encoding"] != "WKB":
        problems.append(f"encoding {column['encoding']}")
    if "bbox" not in column.get("covering", {}):
        problems.append("no covering bbox")
    if sizes != wanted_sizes:
        problems.append(f"row groups of {sizes} rows, wanted {wanted_sizes}")
    if codecs != {"snappy"}:
        problems.append(f"compression {codecs}")
    failures.extend(f"{label}: {problem}" for problem in problems)
    print(f"RESULT {label} layout: geoparquet {geo['version']}, {column['encoding']}, covering "
          f"{json.dumps(column.get('covering'))}, row groups of {sizes} rows, {codecs} "
          f"{'FAIL' if problems else 'PASS'}")


for name, source in sources.items():
    compare(f"read {name}.parquet", work / f"{name}.read.gpkg", work / f"{name}.parquet", keys[name], "4326", False)
    if name == "countries":
        compare(f"write {name}", work / f"{name}.write.parquet", source, keys[name], "4326", True)
        check_layout(f"write {name}", work / f"{name}.write.parquet")
    compare(f"round trip {name}.parquet", work / f"{name}.roundtrip.parquet", work / f"{name}.parquet", keys[name],
            "4326", True)
    check_layout(f"round trip {name}", work / f"{name}.roundtrip.parquet")
compare("write europe_utm", work / "europe_utm.parquet", work / "europe_utm.gpkg", "NAME", "32632", True)
check_layout("write europe_utm", work / "europe_utm.parquet")
compare("window", work / "window.gpkg", work / "window.ogr.gpkg", "NAME", "4326", False)


class Compact:
    def __init__(self, data):
        self.data, self.position = data, 0

    def byte(self):
        self.position += 1
        return self.data[self.position - 1]

    def varint(self):
        shift = result = 0
        while True:
            byte = self.byte()
            result |= (byte & 0x7F) << shift
            shift += 7
            if byte < 0x80:
                return result

    def zigzag(self):
        value = self.varint()
        return (value >> 1) ^ -(value & 1)

    def value(self, kind):
        if kind in (1, 2):
            return kind == 1
        if kind == 3:
            return self.byte()
        if kind in (4, 5, 6):
            return self.zigzag()
        if kind == 7:
            self.position += 8
            return None
        if kind == 8:
            length = self.varint()
            self.position += length
            return self.data[self.position - length:self.position]
        if kind in (9, 10):
            header = self.byte()
            size = header >> 4 if header >> 4 != 15 else self.varint()
            element = header & 0x0F
            # thrift's compact protocol writes a list's booleans one byte each
            return [self.byte() == 1 if element in (1, 2) else self.value(element) for _ in range(size)]
        if kind == 12:
            fields, field = {}, 0
            while header := self.byte():
                field = field + (header >> 4) if header >> 4 else self.zigzag()
                fields[field] = self.value(header & 0x0F)
            return fields
        raise ValueError(f"thrift type {kind} is not in the parquet footer")


# parquet's footer: thrift FileMetaData, its 4-byte length, then PAR1
data = (work / "sorted.parquet").read_bytes()
footer_length = struct.unpack("<I", data[-8:-4])[0]
metadata = Compact(data[-8 - footer_length:-8]).value(12)
spans, first_row = [], 0
for row_group in metadata[4]:
    starts, ends = [], []
    for chunk in row_group[1]:
        column = chunk[3]
        start = min(offset for offset in (column.get(11), column[9]) if offset)
        starts.append(start)
        ends.append(start + column[7])
    spans.append((min(starts), max(ends), first_row, first_row + row_group[3]))
    first_row += row_group[3]

dataset = ogr.Open(str(work / "sorted.parquet"))
layer = dataset.GetLayer(0)
envelopes = {feature.GetFID(): feature.GetGeometryRef().GetEnvelope() for feature in layer}
west, east, south, north = layer.GetExtent()
pixel = max(east - west, north - south) / 1024
tile = 256 * pixel
columns = range(math.floor((window[0] - west) / tile), math.ceil((window[2] - west) / tile))
rows = range(math.floor((north - window[3]) / tile), math.ceil((north - window[1]) / tile))
tiles = [(west + c * tile, north - (r + 1) * tile, west + (c + 1) * tile, north - r * tile) for c in columns for r in rows]
wanted = set()
for index, (_, _, row_start, row_end) in enumerate(spans):
    group = [envelopes[fid] for fid in range(row_start, row_end)]
    group_west, group_east = min(e[0] for e in group), max(e[1] for e in group)
    group_south, group_north = min(e[2] for e in group), max(e[3] for e in group)
    if any(group_west <= t[2] and group_east >= t[0] and group_south <= t[3] and group_north >= t[1] for t in tiles):
        wanted.add(index)
footer_start = len(data) - 8 - footer_length
fetched, stray = set(), []
for line in (work / "ranges.log").read_text().splitlines():
    first, last = (int(value) for value in line.split())
    if first >= footer_start:
        continue
    groups = {index for index, (start, end, _, _) in enumerate(spans) if first < end and last >= start}
    if len(groups) != 1 or not spans[min(groups)][0] <= first <= last < spans[min(groups)][1]:
        stray.append((first, last))
    fetched |= groups
failures_before = len(failures)
if fetched != wanted:
    failures.append(f"window: geoplumb fetched row groups {sorted(fetched)}, the pulled tiles touch {sorted(wanted)}")
if stray:
    failures.append(f"window: byte ranges {stray[:5]} span or miss the row groups")
if len(fetched) >= len(spans):
    failures.append(f"window: geoplumb fetched all {len(spans)} row groups")
print(f"RESULT window row groups: geoplumb fetched {len(fetched)} of {len(spans)} row groups {sorted(fetched)}, "
      f"the {len(tiles)} pulled tiles touch {sorted(wanted)} {'PASS' if len(failures) == failures_before else 'FAIL'}")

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
