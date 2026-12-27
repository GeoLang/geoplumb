#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/spline.sh
# needs GRASS 8.4 or later on the path beside gdal and numpy.
# grids 4000 points with a spline layer over a las source and with v.surf.rst at the same tension and smoothing, for
# seven draws of points. the points take the heights of copernicus glo-30 n46 e007, warped to utm 32n at 30 m and cut to
# 30 km of the valais alps, 1000 by 1000 cells: one at each corner, the others on 3996 cell centers. four draws are
# even, with points 474 m apart in the mean, and in three draws 50, 75 and 90% of the points lie in 12 clusters with a
# standard deviation of 700 m. SPLINE_PROOF_SEED is the seed of the draws, 3 by default. both programs write the dem's
# grid. the unsegmented spline, one system of all 4000 points solved by numpy, is computed on every cell. on the first
# draw v.surf.idw with its 12 nearest points, geoplumb's idw layer resampled bilinearly to 30 m and ordinary kriging of
# all points with a fitted spherical variogram, on 40000 random cells, show what the spline gains.
# v.surf.rst is closer to the unsegmented spline in places far from the edge: at the center of the even draws, by about a
# centimetre, and beside some clusters, by up to some tenths of a metre. the lines for the center and for the cells over
# 1 km from the edge show it. they have no limit against v.surf.rst, since both are far closer to the method there than the
# method is to the dem.
# thresholds on every draw:
# over the whole grid and within 480 m of the edge, the root mean square to the unsegmented spline is not above
# v.surf.rst's: both programs leave out far points, and a user of either gets a surface as close to the method's own;
# the unsegmented spline has no seams, so a seam shows as a step from one cell to the next in the difference to it. over
# the whole grid the largest step of the layer is not above that of v.surf.rst, which does not blend its segments. a root
# mean square hides a seam, since it is a few cells wide.
# thresholds on the even draws:
# with smoothing 0 each cell a point lies on is within 4 mm of the point, a millionth of the 3500 m or so the heights
# span, which is the residual the kernel accepts from its solver. the clustered draws have no smoothing 0, the kernel
# refuses their points there as numerically unstable;
# on 200 by 200 cells at the center the layer is within 0.1% of the height span of the unsegmented spline everywhere and
# within 0.1 m in the root mean square, about 0.2% of the 48 m or so by which the method misses the dem, and it steps by
# at most 0.2 m. on 200 by 200 cells at the north-west corner, where all points are on one side, it is within 1% of the
# span;
# the root mean square between the layer and v.surf.rst over all cells is at most 2% of the root mean square error of
# v.surf.rst against the dem, and the two errors against the dem differ by at most 0.5%: the programs cut the points
# into different segments, so they differ, but less than the choice between them matters to a user.
# threshold on the clustered draws: the error of the layer against the dem is at most 0.5% above that of the unsegmented
# spline. v.surf.rst's error is no measure here: its surface is further from the method's, and can be nearer to the dem
# by chance.
# threshold on the first draw: the error of the layer against the dem is under that of both inverse distance surfaces.
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te 375000 5115000 405000 5145000 -r bilinear -ot Float32 "$dem" "$work/dem.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
even_draws=(even-1 even-2 even-3 even-4)
draws=("${even_draws[@]}" clustered-50 clustered-75 clustered-90)
python3 -I - "$work" "${SPLINE_PROOF_SEED:-3}" "${draws[@]}" <<'EOF' || { echo "FAIL: writing the points"; exit 1; }
import struct
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
heights = gdal.Open(str(work / "dem.tif")).ReadAsArray()
seed = int(sys.argv[2])
for draw in sys.argv[3:]:
    kind, number = draw.split("-")
    random = numpy.random.default_rng([seed, int(number)])
    in_clusters = 40 * int(number) if kind == "clustered" else 0
    centers = random.uniform(70, 930, (12, 2))
    spread = centers[random.integers(0, 12, in_clusters)] + random.normal(0, 700 / 30, (in_clusters, 2))
    clustered = numpy.unique(spread.clip(0, 999).astype(int) @ [1000, 1])
    others = numpy.setdiff1d(numpy.arange(1000 * 1000), clustered)
    cells = numpy.concatenate([clustered, random.choice(others, 3996 - len(clustered), replace=False)])
    rows, columns = numpy.divmod(cells, 1000)
    # las holds coordinates as integers times a scale, here centimetres
    x = numpy.concatenate([[0, 1000, 0, 1000], columns + 0.5]) * 3000 + 37_500_000
    y = 514_500_000 - numpy.concatenate([[0, 0, 1000, 1000], rows + 0.5]) * 3000
    z = numpy.round(numpy.concatenate([heights[[0, 0, -1, -1], [0, -1, 0, -1]], heights[rows, columns]]) * 100.0)
    x, y, z = (values.astype(numpy.int64) for values in (x, y, z))
    header = bytearray(227)
    header[0:4] = b"LASF"
    header[24:26] = bytes([1, 2])
    struct.pack_into("<HI", header, 94, 227, 227)
    struct.pack_into("<BHI", header, 104, 0, 20, len(x))
    struct.pack_into("<12d", header, 131, 0.01, 0.01, 0.01, 0, 0, 0, x.max() * 0.01, x.min() * 0.01,
                     y.max() * 0.01, y.min() * 0.01, z.max() * 0.01, z.min() * 0.01)
    with open(work / f"{draw}.las", "wb") as las:
        las.write(header)
        for raw in zip(x, y, z):
            las.write(struct.pack("<3iHBBbBH", *map(int, raw), 0, 0, 0, 0, 0, 0))
    numpy.savetxt(work / f"{draw}.txt", numpy.column_stack([x, y, z]) * 0.01, fmt="%.2f", delimiter="|")
EOF

layer() {
  cat <<TOML
[[layer]]
name = "$1-$2"
source = { kind = "las", path = "$work/$1.las", crs = "EPSG:32632" }
gray = { min = 0.0, max = 5000.0 }

[[layer.op]]
TOML
}
for draw in "${draws[@]}"; do
  layer "$draw" smoothed
  printf 'kind = "spline"\nresolution = 30.0\n\n'
done >"$work/layers.toml"
for draw in "${even_draws[@]}"; do
  layer "$draw" exact
  printf 'kind = "spline"\nresolution = 30.0\nsmoothing = 0.0\n\n'
done >>"$work/layers.toml"
layer "${draws[0]}" idw >>"$work/layers.toml"
echo 'kind = "idw"' >>"$work/layers.toml"
cat >"$work/measured.py" <<'EOF'
import resource
import subprocess
import sys
import time

start = time.monotonic()
status = subprocess.run(sys.argv[2:]).returncode
peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
print(f"MEASURED {sys.argv[1]}: {time.monotonic() - start:.1f} s, peak memory {peak:.0f} MB", flush=True)
sys.exit(status)
EOF
for name in "${draws[@]/%/-smoothed}" "${even_draws[@]/%/-exact}" "${draws[0]}-idw"; do
  python3 -I "$work/measured.py" "geoplumb $name" "$geoplumb" run "$work/layers.toml" "$name" \
    --bbox 375000,5115000,405000,5145000 -o "$work/$name.tif" >"$work/$name.log" 2>&1 \
    || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  grep MEASURED "$work/$name.log"
done
gdalwarp -q -tr 30 30 -te 375000 5115000 405000 5145000 -r bilinear "$work/${draws[0]}-idw.tif" "$work/idw-30m.tif" \
  || { echo "FAIL: gdalwarp on the idw layer"; exit 1; }

cat >"$work/grass.sh" <<EOF
set -e
g.region n=5145000 s=5115000 w=375000 e=405000 res=30
for draw in ${draws[*]}; do
  points=points_\${draw/-/_}
  v.in.ascii --quiet -z input=$work/\$draw.txt output=\$points separator=pipe x=1 y=2 z=3
  smooths=0.1
  [[ \$draw == even-* ]] && smooths="0.1 0"
  for smooth in \$smooths; do
    python3 -I $work/measured.py "v.surf.rst \$draw smooth=\$smooth" v.surf.rst --quiet input=\$points \
      elevation=rst_\$smooth tension=40 smooth=\$smooth nprocs=4 --overwrite
    echo "tension of \$draw: \$(r.info -h rst_\$smooth | grep -o 'dnorm=[0-9.]*')"
    r.out.gdal --quiet -c input=rst_\$smooth output=$work/\$draw-rst_\$smooth.tif format=GTiff type=Float64
  done
done
v.surf.idw --quiet input=points_${draws[0]/-/_} output=idw npoints=12 power=2
r.out.gdal --quiet -c input=idw output=$work/grass-idw.tif format=GTiff type=Float64
EOF
grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 \
  || { cat "$work/grass.log"; echo "FAIL: grass"; exit 1; }
grep MEASURED "$work/grass.log"

OPENBLAS_NUM_THREADS=1 python3 -I - "$work" "${draws[@]}" <<'EOF'
import re
import sys
from multiprocessing import Pool
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []


def check(holds, message):
    print(("ok    " if holds else "FAIL  ") + message)
    if not holds:
        failures.append(message)


def read(name):
    dataset = gdal.Open(str(work / name))
    values = dataset.ReadAsArray().astype(numpy.float64)
    grid = dataset.GetGeoTransform()
    if grid != (375000.0, 30.0, 0.0, 5145000.0, 0.0, -30.0) or values.shape != (1000, 1000):
        sys.exit(f"FAIL: {name} is on another grid, {grid} {values.shape}")
    if not numpy.isfinite(values).all():
        sys.exit(f"FAIL: {name} has {int((~numpy.isfinite(values)).sum())} cells without a height")
    return values


def rms(values):
    return float(numpy.sqrt(numpy.mean(numpy.square(values))))


dem = read("dem.tif")
span = float(dem.max() - dem.min())
x_centers = 375000 + 30 * (numpy.arange(1000) + 0.5)
y_centers = 5145000 - 30 * (numpy.arange(1000) + 0.5)
side = numpy.sqrt(300 * 30000 * 30000 / 4000)
scale = (40.0 / 2 / side) ** 2
grass_sides = sorted(set(re.findall(r"dnorm=([0-9.]+)", (work / "grass.log").read_text())))
print(f"heights span {span:.0f} m, tension divides distances by {side:.3f} m, v.surf.rst by {', '.join(grass_sides)} m")

# the integral of (1 - exp(-t)) / t from 0, by the midpoint rule, which is E1(x) + ln(x) + 0.5772
STEP = 1.0 / 20000
middles = (numpy.arange(40 * 20000) + 0.5) * STEP
table = numpy.concatenate([[0.0], numpy.cumsum(-numpy.expm1(-middles) / middles) * STEP])


def radial(squared):
    steps = numpy.minimum(squared, 39.0) / STEP
    index = steps.astype(numpy.int64)
    share = steps - index
    near = table[index] * (1 - share) + table[index + 1] * share
    return numpy.where(squared < 39.0, near, numpy.log(numpy.maximum(squared, 1.0)) + numpy.euler_gamma)


def squared_distances(a, b):
    return (a[:, None, 0] - b[None, :, 0]) ** 2 + (a[:, None, 1] - b[None, :, 1]) ** 2


def solved(kernel, heights):
    system = numpy.ones((len(heights) + 1, len(heights) + 1))
    system[:-1, :-1] = kernel
    system[-1, -1] = 0.0
    return numpy.linalg.solve(system, numpy.append(heights, 0.0))


def summed(solution, kernel, positions, cells):
    parts = [
        kernel(squared_distances(cells[first:first + 1000], positions)) @ solution[:-1]
        for first in range(0, len(cells), 1000)
    ]
    return numpy.concatenate(parts) + solution[-1]


def read_points(draw):
    points = numpy.loadtxt(work / f"{draw}.txt", delimiter="|")
    return points[:, :2], points[:, 2]


def unsegmented_spline(draw):
    positions, heights = read_points(draw)
    weights = solved(-radial(scale * squared_distances(positions, positions)) + 0.1 * numpy.eye(len(heights)), heights)
    cells = numpy.stack(numpy.meshgrid(x_centers, y_centers), axis=-1).reshape(-1, 2)
    return summed(weights, lambda squared: -radial(scale * squared), positions, cells).reshape(1000, 1000)


def largest_step(error):
    return max(numpy.abs(numpy.diff(error, axis=axis)).max() for axis in (0, 1))


from_edge = 30 * numpy.minimum(*(numpy.minimum(cells, 999 - cells) for cells in numpy.indices((1000, 1000))))
draws = sys.argv[2:]
with Pool(4) as pool:
    unsegmented = dict(zip(draws, pool.map(unsegmented_spline, draws, chunksize=1)))
for draw in draws:
    even = draw.startswith("even")
    positions, heights = read_points(draw)
    smoothed, rst_smoothed = read(f"{draw}-smoothed.tif"), read(f"{draw}-rst_0.1.tif")
    ours, theirs = smoothed - unsegmented[draw], rst_smoothed - unsegmented[draw]
    print(f"== {draw}")
    for place, cells in (("whole grid", from_edge >= 0), ("within 480 m of the edge", from_edge < 480),
                         ("over 1 km from the edge", from_edge >= 1000)):
        print(f"RESULT {draw}, {place}, minus the unsegmented spline: "
              f"geoplumb rms {rms(ours[cells]):.4f} m, largest {numpy.abs(ours[cells]).max():.3f} m, "
              f"v.surf.rst rms {rms(theirs[cells]):.4f} m, largest {numpy.abs(theirs[cells]).max():.3f} m")
        if place != "over 1 km from the edge":
            check(rms(ours[cells]) <= rms(theirs[cells]), f"{draw}, {place}: rms not above v.surf.rst's")
    step, their_step = largest_step(ours), largest_step(theirs)
    print(f"RESULT {draw}, whole grid, largest step between two cells: geoplumb {step:.3f} m, v.surf.rst {their_step:.3f} m")
    check(step <= their_step, f"{draw}, whole grid: largest step not above v.surf.rst's")

    center, corner = numpy.s_[400:600, 400:600], numpy.s_[:200, :200]
    for place, window in (("center", center), ("north-west corner", corner)):
        print(f"RESULT {draw}, {place}, minus the unsegmented spline: "
              f"geoplumb rms {rms(ours[window]):.4f} m, largest {numpy.abs(ours[window]).max():.3f} m, "
              f"largest step {largest_step(ours[window]):.4f} m, "
              f"v.surf.rst rms {rms(theirs[window]):.4f} m, largest {numpy.abs(theirs[window]).max():.3f} m, "
              f"largest step {largest_step(theirs[window]):.4f} m")
    if even:
        check(numpy.abs(ours[center]).max() <= 0.001 * span, f"{draw}, center: largest difference at most {0.001 * span:.2f} m")
        check(rms(ours[center]) <= 0.1, f"{draw}, center: rms at most 0.1 m")
        check(largest_step(ours[center]) <= 0.2, f"{draw}, center: step at most 0.2 m")
        check(numpy.abs(ours[corner]).max() <= 0.01 * span, f"{draw}, corner: largest difference at most {0.01 * span:.2f} m")

    surfaces = [("0.1", smoothed, rst_smoothed)]
    if even:
        exact, rst_exact = read(f"{draw}-exact.tif"), read(f"{draw}-rst_0.tif")
        surfaces.append(("0", exact, rst_exact))
        columns = ((positions[4:, 0] - 375000) / 30).astype(int)
        rows = ((5145000 - positions[4:, 1]) / 30).astype(int)
        off_points, rst_off_points = (numpy.abs(surface[rows, columns] - heights[4:]).max() for surface in (exact, rst_exact))
        print(f"RESULT {draw}, smoothing 0 at the points: geoplumb off by up to {off_points:.2g} m, v.surf.rst {rst_off_points:.2g} m")
        check(off_points <= 0.004, f"{draw}: smoothing 0 passes within 4 mm of every point")

    for smoothing, ours, theirs in surfaces:
        difference = numpy.abs(ours - theirs)
        our_error, their_error = rms(ours - dem), rms(theirs - dem)
        print(f"RESULT {draw}, smoothing {smoothing}, geoplumb against v.surf.rst: rms {rms(difference):.4f} m, "
              f"median {numpy.median(difference):.4f} m, 99th percentile {numpy.percentile(difference, 99):.3f} m, "
              f"largest {difference.max():.2f} m. error against the dem {our_error:.3f} m and {their_error:.3f} m")
        if even:
            check(rms(difference) <= 0.02 * their_error, f"{draw}, smoothing {smoothing}: rms at most {0.02 * their_error:.2f} m")
            check(abs(our_error - their_error) <= 0.005 * their_error, f"{draw}, smoothing {smoothing}: errors within 0.5%")
        else:
            method_error = rms(unsegmented[draw] - dem)
            print(f"RESULT {draw}, error of the unsegmented spline against the dem: {method_error:.3f} m")
            check(our_error <= 1.005 * method_error, f"{draw}: error at most 0.5% above the unsegmented spline's")

draw = draws[0]
positions, heights = read_points(draw)
between_points = squared_distances(positions, positions)
smoothed, exact, rst_smoothed = (read(f"{draw}-{name}.tif") for name in ("smoothed", "exact", "rst_0.1"))
picked = numpy.random.default_rng(1).choice(1000 * 1000, 40000, replace=False)
cell_rows, cell_columns = numpy.divmod(picked, 1000)
upper = numpy.triu_indices(len(heights), 1)
lags = numpy.sqrt(between_points[upper])
halved_squares = 0.5 * (heights[upper[0]] - heights[upper[1]]) ** 2
bins = (lags / 500).astype(int)
near = bins < 20
counts = numpy.bincount(bins[near], minlength=20)
variogram = numpy.bincount(bins[near], halved_squares[near], minlength=20) / counts
mean_lags = numpy.bincount(bins[near], lags[near], minlength=20) / counts


def spherical(distance, reach):
    share = numpy.minimum(distance / reach, 1.0)
    return 1.5 * share - 0.5 * share ** 3


def fit(reach):
    shape = spherical(mean_lags, reach)
    root = numpy.sqrt(counts)
    both = numpy.linalg.lstsq(numpy.column_stack([root, root * shape]), root * variogram, rcond=None)[0]
    nugget, sill = both if both[0] >= 0 else (0.0, (counts * shape * variogram).sum() / (counts * shape ** 2).sum())
    return (counts * (nugget + sill * shape - variogram) ** 2).sum(), nugget, sill, reach


_, nugget, sill, reach = min(fit(reach) for reach in numpy.arange(1000.0, 30000.0, 250.0))
covariance = lambda squared: sill * (1.0 - spherical(numpy.sqrt(squared), reach))
kriging_weights = solved(covariance(between_points) + nugget * numpy.eye(len(heights)), heights)
kriged = summed(kriging_weights, covariance, positions, numpy.column_stack([x_centers[cell_columns], y_centers[cell_rows]]))

surfaces = {
    "geoplumb spline, tension 40, smoothing 0.1": smoothed,
    "geoplumb spline, tension 40, smoothing 0": exact,
    "v.surf.rst, tension 40, smooth 0.1": rst_smoothed,
    "v.surf.idw, 12 points, power 2": read("grass-idw.tif"),
    "geoplumb idw at its defaults, bilinear to 30 m": read("idw-30m.tif"),
}
errors = {name: surface - dem for name, surface in surfaces.items()}
for name, error in errors.items():
    print(f"RESULT error against the dem, {name}: rms {rms(error):.2f} m, mean absolute {numpy.abs(error).mean():.2f} m")
error = kriged - dem[cell_rows, cell_columns]
print(f"RESULT error against the dem, ordinary kriging on 40000 cells, spherical variogram of nugget {nugget:.0f}, "
      f"sill {sill:.0f} m² and range {reach:.0f} m: rms {rms(error):.2f} m, mean absolute {numpy.abs(error).mean():.2f} m, "
      f"the spline on these cells {rms((smoothed - dem)[cell_rows, cell_columns]):.2f} m")
spline_error, *_, grass_idw_error, idw_error = map(rms, errors.values())
check(spline_error < min(grass_idw_error, idw_error), "the spline's error is under both inverse distance errors")

sys.exit(1 if failures else 0)
EOF
status=$?
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
