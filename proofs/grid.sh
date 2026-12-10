#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/grid.sh
# 250000 points at random spots over a 15 km square in utm 32n, heights from copernicus glo-30,
# written as a las file for geoplumb and as geojson for gdal_grid with the same coordinates to the bit.
# a grid layer per algorithm is written by geoplumb run on its own 30 m grid
# and compared with gdal_grid -a nearest, average, invdistnn and linear on the same 500 by 500 cells.
# thresholds, fixed before the first run: the same cells are nodata, and every other cell is within 1e-6 m.
# added after the first run, for linear only: a cell over 1e-6 m off passes when gdal_grid's triangle there, rebuilt
# with scipy's qhull under gdal's options, gives gdal_grid's value and has a neighbour's vertex strictly inside its
# circumcircle by exact arithmetic, so it is no delaunay triangle
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"
west=380000
south=5170000
side=15000
east=$((west + side))
north=$((south + side))
pixel=30

gdalwarp -q -t_srs EPSG:32632 -te $west $south $east $north -tr 10 10 -r bilinear "$dem" "$work/dem.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }

# the las source takes the mean point spacing, sqrt(area / count), as its pixel size, so 250000 points
# with the four corners among them put its grid at exactly 30 m on the square
python3 -I - "$work" $west $south $side <<'EOF' || { echo "INCONCLUSIVE: no point set"; exit 1; }
import json
import struct
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
west, south, side = map(int, sys.argv[2:5])
count = 250000
# las stores coordinates as integers times the scale, and 1/256 keeps every coordinate exact in a double
steps = 256
generator = numpy.random.default_rng(20261209)
corners = numpy.array([[0, 0], [side, 0], [0, side], [side, side]]) * steps
inside = generator.integers(1, side * steps, size=(count - 4, 2))
offsets = numpy.concatenate([corners, inside])
if len(numpy.unique(offsets, axis=0)) != count:
    sys.exit("two points share a position")
raw_x = west * steps + offsets[:, 0]
raw_y = south * steps + offsets[:, 1]

# gdal's python bindings free a dataset nothing names, and its bands with it
dem_dataset = gdal.Open(f"{work}/dem.tif")
dem = dem_dataset.GetRasterBand(1).ReadAsArray()
columns = numpy.minimum(offsets[:, 0] // (10 * steps), dem.shape[1] - 1)
rows = numpy.minimum((side * steps - offsets[:, 1]) // (10 * steps), dem.shape[0] - 1)
raw_z = numpy.round(dem[rows, columns].astype(numpy.float64) * steps).astype(numpy.int64)
x, y, z = raw_x / steps, raw_y / steps, raw_z / steps

records = numpy.zeros(count, dtype=[("x", "<i4"), ("y", "<i4"), ("z", "<i4"), ("intensity", "<u2"),
                                    ("returns", "u1"), ("classification", "u1"), ("scan_angle", "i1"),
                                    ("user_data", "u1"), ("source", "<u2")])
records["x"], records["y"], records["z"] = raw_x, raw_y, raw_z
records["returns"] = 0x11
header = bytearray(227)
header[0:4] = b"LASF"
header[24:26] = bytes([1, 2])
struct.pack_into("<HI", header, 94, 227, 227)
struct.pack_into("<BHI", header, 104, 0, 20, count)
struct.pack_into("<12d", header, 131, *([1 / steps] * 3), 0.0, 0.0, 0.0,
                 x.max(), x.min(), y.max(), y.min(), z.max(), z.min())
with open(f"{work}/points.las", "wb") as file:
    file.write(header)
    file.write(records.tobytes())

features = [{"type": "Feature", "properties": {}, "geometry": {"type": "Point", "coordinates": [a, b, c]}}
            for a, b, c in zip(x.tolist(), y.tolist(), z.tolist())]
with open(f"{work}/points.geojson", "w") as file:
    json.dump({"type": "FeatureCollection", "features": features}, file)
print(f"{count} points, heights {z.min()} to {z.max()} m")
EOF

names=""
# geoplumb's radii are in 30 m pixels, gdal_grid's in metres
grid_case() {
  local name=$1 algorithm=$2 fields=$3
  names="$names $name"
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "las", path = "$work/points.las", crs = 32632 }
gray = { min = 0.0, max = 4000.0 }

[[layer.op]]
kind = "grid"
$fields
TOML
  "$geoplumb" run "$work/$name.toml" "$name" --format gtiff -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  gdal_grid -q -l points -a "$algorithm:nodata=-9999" -txe $west $east -tye $south $north \
    -outsize $((side / pixel)) $((side / pixel)) -ot Float64 -a_srs EPSG:32632 \
    "$work/points.geojson" "$work/$name.gdal.tif" \
    || { echo "FAIL: gdal_grid -a $algorithm"; exit 1; }
}
grid_case nearest nearest:radius1=45:radius2=45 'algorithm = "nearest"
x_radius_pixels = 1.5
y_radius_pixels = 1.5'
grid_case average average:radius1=90:radius2=45:angle=30:min_points=2 'algorithm = "average"
x_radius_pixels = 3.0
y_radius_pixels = 1.5
angle_degrees = 30.0
minimum_points = 2'
grid_case invdistnn invdistnn:power=2:smoothing=15:radius=90:max_points=12:min_points=2 'algorithm = "invdistnn"
power = 2.0
smoothing_pixels = 0.5
radius_pixels = 3.0
maximum_points = 12
minimum_points = 2'
grid_case linear linear:radius=60 'algorithm = "linear"
radius_pixels = 2.0'

# scipy's Delaunay runs qhull, which gdal_grid's linear uses through alg/delaunay.c
uv venv -q --system-site-packages --python "$(command -v python3)" "$work/venv" \
  && uv pip install -q --python "$work/venv" scipy \
  || { echo "INCONCLUSIVE: no python with scipy and gdal"; exit 1; }
# shellcheck disable=SC2086
"$work/venv/bin/python" -I - "$work" $names <<'EOF'
import json
import sys
from fractions import Fraction

import numpy
from osgeo import gdal
from scipy.spatial import Delaunay

gdal.UseExceptions()
work = sys.argv[1]
failures = []


def incircle(a, b, c, d):
    rows = [(Fraction(p[0]) - Fraction(d[0]), Fraction(p[1]) - Fraction(d[1])) for p in (a, b, c)]
    m = [(u, v, u * u + v * v) for u, v in rows]
    return (m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0]))


def orientation(a, b, c):
    return ((Fraction(b[0]) - Fraction(a[0])) * (Fraction(c[1]) - Fraction(a[1]))
            - (Fraction(b[1]) - Fraction(a[1])) * (Fraction(c[0]) - Fraction(a[0])))


def cells_in_qhull_non_delaunay_triangles(cells, theirs, geotransform):
    features = json.load(open(f"{work}/points.geojson"))["features"]
    xyz = numpy.array([feature["geometry"]["coordinates"] for feature in features])
    # alg/delaunay.c in gdal 3.13 passes these options to qh_new_qhull
    triangulation = Delaunay(xyz[:, :2], qhull_options="Qbb Qc Qz Qt")
    x0, dx, _, y0, _, dy = geotransform
    rows, columns = cells
    centers = numpy.column_stack([x0 + (columns + 0.5) * dx, y0 + (rows + 0.5) * dy])
    simplices = triangulation.find_simplex(centers)
    explained = numpy.zeros(len(rows), dtype=bool)
    for index, simplex in enumerate(simplices):
        if simplex < 0:
            continue
        transform = triangulation.transform[simplex]
        weights = transform[:2] @ (centers[index] - transform[2])
        value = numpy.dot(numpy.append(weights, 1 - weights.sum()), xyz[triangulation.simplices[simplex], 2])
        if abs(value - theirs[rows[index], columns[index]]) > 1e-6:
            continue
        corners = [tuple(xyz[vertex, :2]) for vertex in triangulation.simplices[simplex]]
        sign = 1 if orientation(*corners) > 0 else -1
        opposite = [tuple(xyz[vertex, :2]) for neighbour in triangulation.neighbors[simplex] if neighbour >= 0
                    for vertex in triangulation.simplices[neighbour] if tuple(xyz[vertex, :2]) not in corners]
        explained[index] = any(sign * incircle(*corners, point) > 0 for point in opposite)
    return explained
for name in sys.argv[2:]:
    # gdal's python bindings free a dataset nothing names, and its bands with it
    ours_dataset = gdal.Open(f"{work}/{name}.run.tif")
    theirs_dataset = gdal.Open(f"{work}/{name}.gdal.tif")
    ours = ours_dataset.GetRasterBand(1).ReadAsArray().astype(numpy.float64)
    theirs = theirs_dataset.GetRasterBand(1).ReadAsArray().astype(numpy.float64)
    theirs[theirs == -9999] = numpy.nan
    if ours_dataset.GetGeoTransform() != theirs_dataset.GetGeoTransform() or ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb's grid {ours_dataset.GetGeoTransform()} {ours.shape} is not gdal_grid's "
                        f"{theirs_dataset.GetGeoTransform()} {theirs.shape}")
        print(f"RESULT {name}: grids differ FAIL")
        continue
    ours_empty, theirs_empty = numpy.isnan(ours), numpy.isnan(theirs)
    both = ~ours_empty & ~theirs_empty
    difference = numpy.abs(ours[both] - theirs[both])
    largest = float(difference.max()) if difference.size else 0.0
    differing_cells = numpy.nonzero(both & (numpy.abs(ours - theirs) > 1e-6))
    differing = len(differing_cells[0])
    non_delaunay = 0
    if name == "linear" and differing:
        non_delaunay = int(cells_in_qhull_non_delaunay_triangles(differing_cells, theirs,
                                                                 theirs_dataset.GetGeoTransform()).sum())
    mask_differs = int((ours_empty != theirs_empty).sum())
    passed = differing == non_delaunay and mask_differs == 0 and both.sum() > ours.size // 2
    print(f"RESULT {name}: {int(both.sum())} of {ours.size} cells hold a value in both, {int(theirs_empty.sum())} nodata in gdal_grid, "
          f"{mask_differs} nodata in one only, {differing} differ by over 1e-6 m, {non_delaunay} of them in a qhull "
          f"triangle that is no delaunay triangle, largest difference {largest:.3g} m {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(name)
for failure in failures:
    print("FAIL:", failure)
sys.exit(1 if failures else 0)
EOF
status=$?
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
