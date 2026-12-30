# usage: compare_wetness.py <write|compare> <work directory>, the inputs and the checks of wetness.sh
import sys

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
command, work = sys.argv[1:]

CELL = 30.0
SIDE = 121
TILT = 0.1
DIRECTIONS = range(0, 360, 15)
RIM = 1500.0

# the slope is a mean over the lower neighbours, at most 8 percent low, which is 0.08 in the logarithm, and flow in 8 directions
# puts up to 5 percent of error on the area of a straight slope
SHAPE_MEAN_DIFFERENCE = 0.15
# r.topidx splits water by slope and not by its fifth power, so single cells differ and their order over a mountain range does not
TOPIDX_RANK = 0.90
TOPIDX_MEDIAN_DIFFERENCE = 0.25
# r.watershed splits water as we do, and divides by the added sides of an octagon toward all lower neighbours, whatever their share.
# a slope has four lower neighbours as a rule, whose sides are 1.66 cells long. the difference this makes is taken off for each cell
TCI_RANK = 0.95
TCI_MEDIAN_REST = 0.05
# the chance that a cell of open water is wetter than another cell, 0.5 without a relation. lakes are level in this dem, so the
# slope alone finds most of them, and the drained ground has to add to that. 0.857 and 0.917 were known when this was set
WATER_CHANCE_OVER_SLOPE = 0.03


def read(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype("float64")
    nodata = band.GetNoDataValue()
    return numpy.where(values == nodata, numpy.nan, values) if nodata is not None else values


# x east and y north of the middle cell's centre, one shape after the other from west to east
middle = SIDE // 2
y, x = numpy.meshgrid((middle - numpy.arange(SIDE)) * CELL, (numpy.arange(SIDE) - middle) * CELL, indexing="ij")
# off the middle, so that no cell centre is on a ridge or a top
radius = numpy.hypot(x + 7.0, y + 4.0)


def below_ridge(degrees):
    angle = numpy.radians(degrees)
    return (x + 7.0) * numpy.sin(angle) + (y + 4.0) * numpy.cos(angle)


# each side of a roof faces one direction
SHAPES = {f"roof {degrees}": abs(below_ridge(degrees)) for degrees in DIRECTIONS if degrees < 180}
SHAPES |= {"cone": radius, "funnel": abs(RIM - radius)}

if command == "write":
    # 5 columns of nodata between two shapes
    columns = len(SHAPES) * (SIDE + 5)
    heights = numpy.full((SIDE, columns), -9999.0)
    for index, down in enumerate(SHAPES.values()):
        first = index * (SIDE + 5)
        # water leaves the funnel at its middle
        is_drain = (index == len(SHAPES) - 1) & (radius < 90)
        heights[:, first : first + SIDE] = numpy.where(is_drain, -9999.0, 2000.0 - TILT * down)
    dataset = gdal.GetDriverByName("GTiff").Create(f"{work}/shapes.tif", columns, SIDE, 1, gdal.GDT_Float64)
    dataset.SetGeoTransform((360000.0, CELL, 0.0, 5143630.0, 0.0, -CELL))
    crs = osr.SpatialReference()
    crs.ImportFromEPSG(32632)
    dataset.SetProjection(crs.ExportToWkt())
    dataset.GetRasterBand(1).SetNoDataValue(-9999.0)
    dataset.GetRasterBand(1).WriteArray(heights)
    dataset = None
    sys.exit(0)

failures = 0


def expect(holds, text):
    global failures
    failures += not holds
    print(f"{'ok  ' if holds else 'FAIL'} {text}")


def ranks(values):
    _, inverse, counts = numpy.unique(values, return_inverse=True, return_counts=True)
    last = numpy.cumsum(counts)
    return (last - (counts - 1) / 2)[inverse]


def rank_correlation(a, b):
    return numpy.corrcoef(ranks(a), ranks(b))[0, 1]


programs = {"ours": read("shapes-ours"), "r.topidx": read("shapes-grass-topidx"), "tci": read("shapes-grass-tci")}


def differences(shape, exact, band):
    first = list(SHAPES).index(shape) * (SIDE + 5)
    return {name: (values[:, first : first + SIDE] - exact)[band] for name, values in programs.items()}


# the area above the lower side of the cell, over its contour, over the slope
rows = {name: [] for name in programs}
for degrees in DIRECTIONS:
    down = below_ridge(degrees)
    along = x * numpy.cos(numpy.radians(degrees)) - y * numpy.sin(numpy.radians(degrees))
    band = (down > 150) & (down < 900) & (abs(along) < 450)
    exact = numpy.log((numpy.maximum(down, 1) + CELL / 2) / TILT)
    for name, values in differences(f"roof {degrees % 180}", exact, band).items():
        rows[name].append(values.mean())
print("     straight slopes of 10 percent facing 0, 15, 30 ... 345 degrees, mean difference to the exact index")
for name, means in rows.items():
    print(f"     {name:8} {' '.join(f'{mean:+.2f}' for mean in means)}")
worst = max(abs(mean) for mean in rows["ours"])
expect(worst <= SHAPE_MEAN_DIFFERENCE, f"straight slopes: largest mean difference to the exact index {worst:.3f}")
for shape, area in (("cone", radius / 2), ("funnel", numpy.maximum(RIM**2 - radius**2, 0) / (2 * numpy.maximum(radius, 1)))):
    band = (radius > 300) & (radius < 1200)
    exact = numpy.log((area + CELL / 2) / TILT)
    means = {name: values.mean() for name, values in differences(shape, exact, band).items()}
    expect(abs(means["ours"]) <= SHAPE_MEAN_DIFFERENCE, f"{shape}: mean difference to the exact index " + ", ".join(f"{name} {mean:+.3f}" for name, mean in means.items()))

def longer_contour_of_tci(heights):
    padded = numpy.pad(heights, 1, constant_values=numpy.nan)
    rows, columns = heights.shape
    lower, total, south, east = (numpy.zeros(heights.shape) for _ in range(4))
    for down in (-1, 0, 1):
        for right in (-1, 0, 1):
            if down == right == 0:
                continue
            fall = heights - padded[1 + down : 1 + down + rows, 1 + right : 1 + right + columns]
            fall = numpy.where(fall > 0, fall, 0)
            weight = (fall / numpy.hypot(down, right)) ** 5
            lower += fall > 0
            total += weight
            south += weight * down
            east += weight * right
    with numpy.errstate(invalid="ignore", divide="ignore"):
        return numpy.log(lower * numpy.tan(numpy.pi / 8) * numpy.hypot(south, east) / total)


for area in ("alps", "farmland"):
    ours = read(f"{area}-ours")
    inside = numpy.zeros(ours.shape, dtype=bool)
    inside[1:-1, 1:-1] = True
    both_have_the_same_cells = all((numpy.isfinite(indices) == inside).all() for indices in (ours, read(f"{area}-ground")))
    expect(both_have_the_same_cells, f"{area}: every cell inside the outer ring has an index and none in the ring")
    heights = read(f"{area}-filled")
    for name, by_design, limit, rank_limit in (
        ("topidx", numpy.zeros(ours.shape), TOPIDX_MEDIAN_DIFFERENCE, TOPIDX_RANK),
        ("tci", longer_contour_of_tci(heights), TCI_MEDIAN_REST, TCI_RANK),
    ):
        theirs = read(f"{area}-grass-{name}")
        both = inside & numpy.isfinite(theirs) & numpy.isfinite(by_design)
        rank = rank_correlation(ours[both], theirs[both])
        difference = ours[both] - theirs[both]
        rest = difference - by_design[both]
        spread = numpy.quantile(abs(rest - numpy.median(rest)), [0.5, 0.9])
        expect(
            rank >= rank_limit and abs(numpy.median(rest)) <= limit,
            f"{area}: against {name}, rank correlation {rank:.4f}, median difference {numpy.median(difference):+.3f}, "
            f"{numpy.median(rest):+.3f} after its contour, half of the cells within {spread[0]:.3f} of that and 90% within {spread[1]:.3f}, "
            f"{(inside & ~numpy.isfinite(theirs)).sum()} cells without their value",
        )
    print(f"     {area}: 1% {numpy.quantile(ours[inside], 0.01):.2f}, median {numpy.median(ours[inside]):.2f}, 99% {numpy.quantile(ours[inside], 0.99):.2f}, highest {ours[inside].max():.2f}")

ground, cover = read("farmland-ground"), read("cover")
valid = numpy.isfinite(ground)
OPEN_WATER = 80
water = valid & (cover == OPEN_WATER)
others = valid & ~water
heights = read("farmland")
rows_down, columns_right = numpy.gradient(heights, CELL)
slope = numpy.hypot(rows_down, columns_right)


def chance_to_be_higher(values):
    order = ranks(values[valid])[water[valid]]
    return (order.sum() - water.sum() * (water.sum() + 1) / 2) / (water.sum() * others.sum())


of_index, of_slope = chance_to_be_higher(ground), chance_to_be_higher(-slope)
expect(
    of_index >= of_slope + WATER_CHANCE_OVER_SLOPE,
    f"farmland: a cell of open water has a higher index than another one with a chance of {of_index:.3f}, and a lower slope with {of_slope:.3f}, "
    f"{water.sum()} cells, {(slope[water] == 0).mean():.2f} of them level",
)

print(f"RESULT copernicus glo-30 in EPSG:32632 at 30 m and shapes: {'PASS' if not failures else 'FAIL'}")
sys.exit(1 if failures else 0)
