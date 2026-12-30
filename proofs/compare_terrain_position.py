import math
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
failures = []


def bands(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    values = dataset.ReadAsArray()
    return values if values.ndim == 3 else values[None]


def result(name, passed, text):
    print(f"RESULT {name}: {text} {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(f"{name}: {text}")


def windows(shape, reach_rows, reach_columns):
    rows, columns = numpy.arange(shape[0]), numpy.arange(shape[1])
    return (
        numpy.maximum(rows - reach_rows, 0)[:, None],
        numpy.minimum(rows + reach_rows + 1, shape[0])[:, None],
        numpy.maximum(columns - reach_columns, 0)[None],
        numpy.minimum(columns + reach_columns + 1, shape[1])[None],
    )


def table(values):
    summed = numpy.zeros((values.shape[0] + 1, values.shape[1] + 1), values.dtype)
    summed[1:, 1:] = values.cumsum(axis=0).cumsum(axis=1)
    return summed


def deviation_from_tables(heights, tables, reach_rows, reach_columns):
    top, bottom, left, right = windows(heights.shape, reach_rows, reach_columns)
    count = (bottom - top) * (right - left)
    total, squares = (t[bottom, right] - t[top, right] - t[bottom, left] + t[top, left] for t in tables)
    mean = total / count
    with numpy.errstate(invalid="ignore", divide="ignore"):
        return (heights - mean) / numpy.sqrt(squares / count - mean * mean)


heights = bands("utm")[0].astype(float)
grass = {}
for reach in [*range(1, 16), 21]:
    mean, spread = bands(f"mean{reach}")[0], bands(f"spread{reach}")[0]
    with numpy.errstate(invalid="ignore", divide="ignore"):
        grass[reach] = numpy.where(spread > 0, (heights - mean) / spread, 0.0), spread

for reach in (1, 21):
    ours, distance = bands(f"deviation_{30 * reach}")
    theirs, spread = grass[reach]
    difference = numpy.abs(ours - theirs)
    rough = spread > 1e-3
    small = bool((difference[~rough] * spread[~rough] <= 1e-8).all())
    result(
        f"deviation over {2 * reach + 1} cells",
        difference[rough].max() <= 1e-8 and small and (distance == 30 * reach).all(),
        f"{ours.size} cells, largest difference to r.neighbors {difference[rough].max():.1e} on deviations from "
        f"{ours.min():.2f} to {ours.max():.2f}, {int((~rough).sum())} cells with a stddev under 1 mm",
    )

ours, distance = bands("deviation_30_450")
stack = numpy.stack([grass[reach][0] for reach in range(1, 16)])
sizes = numpy.abs(stack)
best = sizes.argmax(axis=0)
largest = numpy.take_along_axis(stack, best[None], 0)[0]
runner_up = numpy.sort(sizes, axis=0)[-2]
tied = sizes.max(axis=0) - runner_up <= 1e-8
calm = numpy.min([grass[reach][1] for reach in range(1, 16)], axis=0) <= 1e-3
free = ~tied & ~calm
wrong = int((distance[free] != 30 * (best[free] + 1)).sum())
difference = numpy.abs(ours - largest)[free].max()
result(
    "largest deviation of 15 windows",
    difference <= 1e-8 and wrong == 0 and free.mean() > 0.95,
    f"{int(free.sum())} of {free.size} cells compared, largest difference {difference:.1e}, {wrong} with another "
    f"distance, {int(tied.sum())} ties and {int(calm.sum())} with a stddev under 1 mm left out",
)

slope = bands("slope")[0].astype(float)
for metres, flatness in ((630, 5.0), (300, 15.0)):
    deviation, spread = grass[metres // 30]
    expected = numpy.select(
        [deviation > 1, deviation > 0.5, deviation < -1, deviation < -0.5, slope > flatness, slope <= flatness],
        [1, 2, 6, 5, 3, 4],
        255,
    )
    ours = bands(f"places_{metres}")[0]
    near = numpy.abs(slope - flatness) <= 1e-4
    for limit in (-1, -0.5, 0.5, 1):
        near |= numpy.abs(deviation - limit) <= 1e-8
    differs = (ours != expected) & ~near
    names = ("ridge", "upper", "middle", "flat", "lower", "valley")
    shares = ", ".join(f"{name} {100 * (ours == code).mean():.1f}%" for code, name in enumerate(names, 1))
    result(
        f"places of {metres} m",
        not differs.any() and near.mean() < 0.01,
        f"{int(differs.sum())} of {ours.size} cells differ from GRASS's, {int(near.sum())} on a break left out, "
        f"{shares}, no class {int((ours == 255).sum())}",
    )

forms = bands("forms")[0]
places = bands("places_630")[0]
for code, name, theirs in ((1, "ridge", (2, 3)), (6, "valley", (9, 10))):
    here = places == code
    covered = numpy.isin(forms, theirs)
    print(
        f"INFO {name} of 630 m: r.geomorphon -m with that search has {100 * covered.mean():.1f}% of the cells as such, "
        f"{100 * (covered & here).sum() / covered.sum():.1f}% of those are {name} here too, and here it is "
        f"{100 * here.mean():.1f}%"
    )


def percent_below(row, column, reach):
    window = heights[max(row - reach, 0) : row + reach + 1, max(column - reach, 0) : column + reach + 1]
    return 100.0 * (window < heights[row, column]).sum() / window.size


def percent_below_everywhere(values, reach_rows, reach_columns):
    padded = numpy.pad(values, ((reach_rows,), (reach_columns,)), constant_values=numpy.nan)
    below = numpy.zeros(values.shape)
    count = numpy.zeros(values.shape)
    for row in range(2 * reach_rows + 1):
        for column in range(2 * reach_columns + 1):
            shifted = padded[row : row + values.shape[0], column : column + values.shape[1]]
            below += shifted < values
            count += ~numpy.isnan(shifted)
    return 100.0 * below / count


ours = bands("percentile_90")[0]
difference = numpy.abs(ours - percent_below_everywhere(heights, 3, 3)).max()
result("percentile over 7 cells", difference < 1e-9, f"{ours.size} cells, largest difference to numpy {difference:.1e}")
ours = bands("percentile_3000")[0]
sampled = numpy.random.default_rng(5).integers(0, 1000, (2000, 2))
difference = max(abs(ours[row, column] - percent_below(row, column, 100)) for row, column in sampled)
result("percentile over 201 cells", difference < 1e-9, f"{len(sampled)} cells, largest difference to numpy {difference:.1e}")
ours, median = bands("percentile_300")[0], bands("median")[0]
wrong = int((((ours > 50) & (heights <= median)) | ((ours < 50) & (heights > median))).sum())
result("percentile and median over 21 cells", wrong == 0, f"{wrong} of {ours.size} cells on the wrong side of r.neighbors' median")

centred = heights - heights.mean()
tables = table(centred), table(centred * centred)
all_windows = numpy.zeros(heights.shape)
for reach in range(1, 101):
    deviation = numpy.nan_to_num(deviation_from_tables(centred, tables, reach, reach))
    all_windows = numpy.maximum(all_windows, numpy.abs(deviation))
kept = numpy.abs(bands("deviation_30_3000")[0]) / all_windows
low, middle = numpy.quantile(kept, [0.01, 0.5])
result(
    "windows a tenth apart",
    low >= 0.95 and kept.max() < 1.001,
    f"against all 100 windows 99% of the cells keep {100 * low:.2f}% of the largest deviation, half keep "
    f"{100 * middle:.2f}%, the worst cell {100 * kept.min():.2f}%",
)

for dtype in (numpy.float32, numpy.float64):
    raw = heights.astype(dtype)
    raw_tables = table(raw), table(raw * raw)
    for reach in (1, 21):
        exact, spread = grass[reach]
        off = numpy.abs(deviation_from_tables(raw, raw_tables, reach, reach) - exact)
        off = numpy.where(numpy.isnan(off), numpy.inf, off)[spread > 1e-3]
        print(
            f"INFO tables in {dtype.__name__} over {2 * reach + 1} cells: {int((off > 0.01).sum())} of {off.size} "
            f"deviations are more than 0.01 off, the largest error is {off.max():.1e}"
        )

degrees = bands("degrees")[0].astype(float)
transform = gdal.Open(f"{work}/degrees.tif").GetGeoTransform()
cell_rows = -transform[5] * math.pi / 180 * 6378137.0
latitude = transform[3] + transform[5] * degrees.shape[0] / 2
cell_columns = transform[1] * math.pi / 180 * 6378137.0 * math.cos(math.radians(latitude))
reach_rows = round(600 / cell_rows)
reach_columns = round(reach_rows * cell_rows / cell_columns)
centred = degrees - degrees.mean()
expected = deviation_from_tables(centred, (table(centred), table(centred * centred)), reach_rows, reach_columns)
difference = numpy.abs(bands("deviation_degrees")[0] - expected).max()
percent = numpy.abs(
    bands("percentile_degrees")[0] - percent_below_everywhere(degrees, reach_rows, reach_columns)
).max()
result(
    "EPSG:4326",
    difference <= 1e-6 and percent < 1e-9 and reach_rows != reach_columns,
    f"windows reach {reach_rows} rows and {reach_columns} columns, largest differences to numpy {difference:.1e} "
    f"and {percent:.1e} percent",
)

for name, whole in (("window", "deviation_30_3000"), ("window_percentile", "percentile_3000")):
    cut, whole = bands(name), bands(whole)
    column, row = (364110 - 360000) // 30, (5170000 - 5160070) // 30
    same = whole[:, row : row + cut.shape[1], column : column + cut.shape[2]]
    differs = int((cut != same).sum())
    result(name, cut.shape == same.shape and differs == 0, f"{differs} of {cut.size} values differ from the whole layer")

for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
