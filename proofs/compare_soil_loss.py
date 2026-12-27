# usage: compare_soil_loss.py write|compare <work directory of soil-loss.sh>
import heapq
import sys

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
step, work = sys.argv[1:]
CELL = 30.0
LONGEST = {"alps": 121.92, "farmland": 121.92, "plane": 304.8}
STEEPEST = 0.6

# thresholds, set before the first comparison
# both sides use horn's gradient on one dem in float64. the flow shares here are those of the dem before its depressions
# are cut and filled, so only cells away from depressions and flats are compared, where the cuts out of depressions
# still differ. on all cells a share of 0.95 was set first and missed with 0.88 on the farmland
SAME_INPUTS_RELATIVE = 1e-6
SAME_INPUTS_SHARE = 0.98
SAME_INPUTS_MEAN = 0.01
# straight slopes of 5 to 40 percent facing every 15 degrees, and the mean over a cone and over a funnel
SHAPES_RELATIVE = 0.05
# heights of the plane are float32, one step of which at 500 m is 0.00003 m against a fall of 6 m over the gradient's cells
PLANE_RELATIVE = 1e-4
# accumulations of drainage.sh had a rank correlation of 0.992 with r.watershed's, and the length limit cuts off channels
GRASS_CHAIN_RANK = 0.95
GRASS_CHAIN_MEAN = 0.05
# length_slope is printed and has no limit: a rank correlation of 0.5 with ours was set first and missed with 0.39.
# r.watershed takes the steepness from the ridge down to the cell, so a cell nothing drains into counts as level ground.
# with each cell's slope in place of that and 304.8 m on both sides the rank correlation is 0.68 in the alps and 0.95 on the farmland.
# apart from that slope_len.c adds a cell on arrival and another on departure, which the plane shows
LENGTH_SLOPE_RELATIVE = 1e-3
# soil cells of 500 m are resampled bilinearly by geoplumb and by gdalwarp from another crs, in float32
SOIL_LOSS_RELATIVE = 0.01
SOIL_LOSS_SHARE = 0.99


def save(name, values, origin, cell, epsg):
    reference = osr.SpatialReference()
    reference.ImportFromEPSG(epsg)
    reference.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    rows, columns = values.shape
    memory = gdal.GetDriverByName("MEM").Create("", columns, rows, 1, gdal.GDT_Float32)
    memory.SetGeoTransform((origin[0], cell, 0, origin[1], 0, -cell))
    memory.SetProjection(reference.ExportToWkt())
    memory.GetRasterBand(1).WriteArray(values.astype(numpy.float32))
    gdal.GetDriverByName("COG").CreateCopy(f"{work}/{name}.tif", memory)


SHAPE_CELLS = 121
SHAPE_NORTH = 5140000 + SHAPE_CELLS * CELL
RIM = 50 * CELL
STEEPNESSES = (5, 10, 20, 40)
DIRECTIONS = range(0, 180, 15)
rows, columns = numpy.mgrid[0:SHAPE_CELLS, 0:SHAPE_CELLS]
x, y = (columns - SHAPE_CELLS // 2) * CELL, (SHAPE_CELLS // 2 - rows) * CELL
radius = numpy.hypot(x, y)


def below_ridge(degrees):
    # metres down from a ridge between cell centres, positive on the side that faces the direction, clockwise from north
    angle = numpy.radians(degrees)
    return (x + 9) * numpy.sin(angle) + (y + 5) * numpy.cos(angle)


if step == "write":
    for percent in STEEPNESSES:
        for degrees in DIRECTIONS:
            save(f"shape-{percent}-{degrees}", 5000 - percent / 100 * abs(below_ridge(degrees)), (360000, SHAPE_NORTH), CELL, 32632)
    save("shape-cone", 5000 - 0.1 * radius, (360000, SHAPE_NORTH), CELL, 32632)
    funnel = numpy.where(radius < 3 * CELL, numpy.nan, 1000 - 0.1 * abs(radius - RIM))
    save("shape-funnel", funnel, (360000, SHAPE_NORTH), CELL, 32632)
    rows, _ = numpy.mgrid[0:41, 0:101]
    save("plane", 500.0 - 0.1 * CELL * rows, (360000, 5141230), CELL, 32632)
    # soil erodibility between 0.02 and 0.05 t ha h / (ha MJ mm) in cells of 500 m of the european grid
    rows, columns = numpy.mgrid[0:60, 0:90]
    erodibility = 0.035 + 0.015 * numpy.sin(rows / 7.0) * numpy.cos(columns / 9.0)
    utm, european = osr.SpatialReference(), osr.SpatialReference()
    utm.ImportFromEPSG(32632)
    european.ImportFromEPSG(3035)
    european.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    x, y, _ = osr.CoordinateTransformation(utm, european).TransformPoint(371000, 5197500)
    save("erodibility", erodibility, (round(x / 500) * 500 - 22500, round(y / 500) * 500 + 15000), 500.0, 3035)
    sys.exit(0)

failures = []


def expect(ok, text):
    print("ok  " if ok else "FAIL", text)
    if not ok:
        failures.append(text)


def read(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(float)
    nodata = band.GetNoDataValue()
    return values if nodata is None or numpy.isnan(nodata) else numpy.where(values == nodata, numpy.nan, values)


def steepness_and_exponent(gradient):
    sine = gradient / numpy.sqrt(1 + gradient**2)
    steepness = numpy.where(gradient < 0.09, 10.8 * sine + 0.03, 16.8 * sine - 0.5)
    ratio = (sine / 0.0896) / (3 * sine**0.8 + 0.56)
    return steepness, ratio / (1 + ratio)


def published_desmet_govers(dx, dy, inflow_area, longest):
    # equation 3 of winchell 2008 with the area cut where area / (cell * x) reaches the longest slope
    gradient = numpy.hypot(dx, dy)
    with numpy.errstate(invalid="ignore", divide="ignore"):
        x = numpy.where(gradient == 0, 1.0, (abs(dx) + abs(dy)) / gradient)
    steepness, m = steepness_and_exponent(gradient)
    most = numpy.maximum(longest * CELL * x - CELL**2, 0)
    area = numpy.minimum(inflow_area, most)
    length = ((area + CELL**2) ** (m + 1) - area ** (m + 1)) / (CELL ** (m + 2) * x**m * 22.13**m)
    return steepness * length


def mean_outflow_step(dem):
    # metres, the length of the mean of the steps to the lower neighbours, weighted by slope to the fifth power
    padded = numpy.pad(dem, 1, constant_values=numpy.nan)
    rows, columns = dem.shape
    total, east, south = numpy.zeros(dem.shape), numpy.zeros(dem.shape), numpy.zeros(dem.shape)
    for down in (-1, 0, 1):
        for right in (-1, 0, 1):
            if down == right == 0:
                continue
            fall = dem - padded[1 + down : 1 + down + rows, 1 + right : 1 + right + columns]
            weight = (numpy.where(fall > 0, fall, 0) / numpy.hypot(down, right)) ** 5
            total, east, south = total + weight, east + weight * right, south + weight * down
    return CELL * numpy.hypot(east, south) / numpy.where(total == 0, 1, total)


def beside_a_depression_or_flat(dem):
    # priority flood (barnes 2014) marks the cells below the level they spill at
    rows, columns = dem.shape
    heights, filled = dem.ravel().tolist(), [None] * dem.size
    on_edge = numpy.ones(dem.shape, dtype=bool)
    on_edge[1:-1, 1:-1] = False
    queue = [(heights[index], index) for index in numpy.flatnonzero(on_edge).tolist()]
    for level, index in queue:
        filled[index] = level
    heapq.heapify(queue)
    while queue:
        level, index = heapq.heappop(queue)
        row, column = divmod(index, columns)
        for other_row in range(max(row - 1, 0), min(row + 2, rows)):
            for other_column in range(max(column - 1, 0), min(column + 2, columns)):
                other = other_row * columns + other_column
                if filled[other] is None:
                    filled[other] = max(level, heights[other])
                    heapq.heappush(queue, (filled[other], other))
    marked = (numpy.array(filled).reshape(dem.shape) > dem) | (mean_outflow_step(dem) == 0)
    padded = numpy.pad(marked, 1)
    return numpy.logical_or.reduce([padded[r : r + rows, c : c + columns] for r in range(3) for c in range(3)])


def segment_factor(gradient, inlet, outlet):
    steepness, m = steepness_and_exponent(gradient)
    return steepness * (outlet ** (m + 1) - inlet ** (m + 1)) / ((outlet - inlet) * 22.13**m)


def corrected_desmet_govers(dem, dx, dy, area, longest):
    gradient = numpy.hypot(dx, dy)
    with numpy.errstate(invalid="ignore", divide="ignore"):
        inside_cell = numpy.where(gradient == 0, CELL, CELL * gradient / (abs(dx) + abs(dy)))
    centre = (area / CELL**2 - 0.5) * mean_outflow_step(dem)
    outlet = numpy.minimum(centre + inside_cell / 2, longest)
    return segment_factor(gradient, numpy.maximum(outlet - inside_cell, 0), outlet)


def ranks(values):
    _, inverse, counts = numpy.unique(values, return_inverse=True, return_counts=True)
    last = numpy.cumsum(counts)
    return (last - (counts - 1) / 2)[inverse]


def rank_correlation(a, b):
    return numpy.corrcoef(ranks(a), ranks(b))[0, 1]


for area in ("alps", "farmland", "plane"):
    ours, dx, dy = read(f"{area}-ls"), read(f"{area}-grass-dx"), read(f"{area}-grass-dy")
    valid = numpy.isfinite(ours)
    ring = numpy.ones(ours.shape, dtype=bool)
    ring[1:-1, 1:-1] = False
    gradient = numpy.hypot(dx, dy)
    # a gradient of exactly 0.6 can round to either side
    inside = ~ring & numpy.where(abs(gradient - STEEPEST) < 1e-9, valid, gradient <= STEEPEST)
    left_out = 1 - inside.sum() / (~ring).sum()
    expect((valid == inside).all(), f"{area}: a value in the {inside.sum()} cells inside the outer ring up to 60 percent steep and in no other, {left_out:.4f} left out")

    dem = read(area)
    same = corrected_desmet_govers(dem, dx, dy, read(f"{area}-area"), LONGEST[area])
    difference = abs(ours - same)[inside] / same[inside]
    undisturbed = ~beside_a_depression_or_flat(dem)[inside]
    share = (difference[undisturbed] <= SAME_INPUTS_RELATIVE).mean()
    expect(
        share >= SAME_INPUTS_SHARE and abs(ours[inside].mean() / same[inside].mean() - 1) <= SAME_INPUTS_MEAN,
        f"{area}: the equations on r.slope.aspect's gradients and our area, {share:.6f} within {SAME_INPUTS_RELATIVE} "
        f"of the {undisturbed.mean():.4f} of cells away from depressions and flats, {(difference <= SAME_INPUTS_RELATIVE).mean():.4f} of all, mean over all {ours[inside].mean() / same[inside].mean() - 1:+.5f}",
    )
    published = published_desmet_govers(dx, dy, read(f"{area}-area") - CELL**2, LONGEST[area])[inside]
    print(f"     {area}: mean of the published equation {published.mean():.3f}, ours is {ours[inside].mean() / published.mean():.3f} times it")
    steep = numpy.hypot(dx, dy)[inside] > 0.5
    limited = read(f"{area}-area")[inside] > LONGEST[area] * CELL
    print(
        f"     {area}: LS mean {ours[inside].mean():.3f}, median {numpy.median(ours[inside]):.3f}, 99% {numpy.quantile(ours[inside], 0.99):.2f}, "
        f"largest {ours[inside].max():.2f}, {steep.mean():.3f} of cells steeper than 50 percent, {limited.mean():.3f} near or over the longest slope"
    )
    if area == "plane":
        continue
    their_area = numpy.maximum(abs(read(f"{area}-grass-accumulation")), 1) * CELL**2
    chain = corrected_desmet_govers(dem, dx, dy, their_area, LONGEST[area])[inside]
    rank, mean = rank_correlation(ours[inside], chain), ours[inside].mean() / chain.mean() - 1
    ratio = abs(ours[inside] / chain - 1)
    expect(
        rank >= GRASS_CHAIN_RANK and abs(mean) <= GRASS_CHAIN_MEAN,
        f"{area}: the equations on r.slope.aspect and r.watershed accumulation, rank correlation {rank:.4f}, mean {mean:+.4f}, "
        f"relative difference median {numpy.median(ratio):.4f}, 95% {numpy.quantile(ratio, 0.95):.3f}",
    )
    theirs = read(f"{area}-grass-length_slope")[inside]
    both = numpy.isfinite(theirs)
    rank = rank_correlation(ours[inside][both], theirs[both])
    over_9_percent = both & (numpy.hypot(dx, dy)[inside] >= 0.09)
    as_level = (theirs[over_9_percent] < 0.0301).mean()
    print(
        f"     {area}: r.watershed length_slope, rank correlation {rank:.3f}, its mean {theirs[both].mean():.3f}, its median {numpy.median(theirs[both]):.3f}, "
        f"{as_level:.3f} of the cells steeper than 9 percent have its value of level ground, 0.03"
    )

def horn(dem):
    dx, dy = numpy.full(dem.shape, numpy.nan), numpy.full(dem.shape, numpy.nan)
    north, south = dem[:-2], dem[2:]
    dx[1:-1, 1:-1] = (
        north[:, 2:] + 2 * dem[1:-1, 2:] + south[:, 2:] - north[:, :-2] - 2 * dem[1:-1, :-2] - south[:, :-2]
    ) / (8 * CELL)
    dy[1:-1, 1:-1] = (
        south[:, :-2] + 2 * south[:, 1:-1] + south[:, 2:] - north[:, :-2] - 2 * north[:, 1:-1] - north[:, 2:]
    ) / (8 * CELL)
    return dx, dy


UNLIMITED = 1e6
print("     straight slopes, mean over 90 to 300 m below the ridge over the handbook's, the published equation and ours")
worst = 0.0
for percent in STEEPNESSES:
    gradient = numpy.array(percent / 100)
    handbook = segment_factor(gradient, 90.0, 300.0)
    before, after = [], []
    for degrees in [*DIRECTIONS, *(180 + turned for turned in DIRECTIONS)]:
        name = f"shape-{percent}-{degrees % 180}"
        angle = numpy.radians(degrees % 180)
        down = below_ridge(degrees % 180) * (1 if degrees < 180 else -1)
        across = x * numpy.cos(angle) - y * numpy.sin(angle)
        band = (down >= 90) & (down < 300) & (abs(across) < 300)
        dx, dy = horn(read(name))
        before.append(published_desmet_govers(dx, dy, read(f"{name}-area") - CELL**2, UNLIMITED)[band].mean() / handbook)
        after.append(read(f"{name}-ls")[band].mean() / handbook)
    worst = max(worst, abs(numpy.array(after) - 1).max())
    for label, ratios in (("published", before), ("ours", after)):
        print(f"     {percent:2} percent, {label:9}, facing 0, 15, 30 ... 345 degrees: {' '.join(f'{ratio:.2f}' for ratio in ratios)}")
expect(worst <= SHAPES_RELATIVE, f"straight slopes: largest difference to the handbook {worst:.4f}")

from_axis = numpy.degrees(numpy.arctan2(abs(x), abs(y)))
from_axis = numpy.minimum(from_axis, 90 - from_axis)
for shape, area_per_contour in (("cone", radius / 2), ("funnel", (RIM**2 - radius**2) / (2 * numpy.maximum(radius, 1)))):
    band = (radius > 10 * CELL) & (radius < 40 * CELL)
    exact = numpy.full(radius.shape, numpy.nan)
    exact[band] = segment_factor(numpy.array(0.1), area_per_contour[band] - CELL / 2, area_per_contour[band] + CELL / 2)
    dx, dy = horn(read(f"shape-{shape}"))
    before = published_desmet_govers(dx, dy, read(f"shape-{shape}-area") - CELL**2, UNLIMITED) / exact
    after = read(f"shape-{shape}-ls") / exact
    sectors = [band & (from_axis >= start) & (from_axis < start + 9) for start in range(0, 45, 9)]
    for label, ratios in (("published", before), ("ours", after)):
        print(f"     {shape}, {label:9}, by 9 degrees from an axis to the diagonal: {' '.join(f'{ratios[sector].mean():.3f}' for sector in sectors)}")
    mean = after[band].mean()
    expect(abs(mean - 1) <= SHAPES_RELATIVE, f"{shape}: mean over the exact factor {mean:.4f}, the published equation {before[band].mean():.4f}")

plane, theirs = read("plane-ls")[:, 50], read("plane-grass-length_slope")[:, 50]
steepness, m = steepness_and_exponent(numpy.array(0.1))
print(f"     plane of 10 percent: S {steepness:.5f}, m {m:.5f}")
worst = 0.0
for row in range(1, 40):
    outlet = min(CELL * (row + 1), LONGEST["plane"])
    inlet = outlet - CELL
    segment = steepness * (outlet ** (m + 1) - inlet ** (m + 1)) / ((outlet - inlet) * 22.13**m)
    worst = max(worst, abs(plane[row] / segment - 1))
expect(worst <= PLANE_RELATIVE, f"plane: the segments worked out by hand, largest relative difference {worst:.2e}")
for row in (2, 3, 4, 8, 9):
    length = CELL * (row + 1)
    whole = steepness * (length / 22.13) ** m
    top = steepness * (CELL / 22.13) ** m
    mean = (top + plane[1 : row + 1].sum()) / (row + 1)
    # its outermost row is not a part of the slope
    cells_down = row - 1
    twice = CELL * (2 * cells_down + 1)
    halved, exponent = steepness_and_exponent(numpy.array(0.1 * CELL * cells_down / twice))
    counted = min(twice, LONGEST["plane"])
    predicted = halved * (counted / 22.13) ** exponent
    print(
        f"     plane, {length:.0f} m long: rusle for the whole slope {whole:.4f}, our mean over it {mean:.4f}, "
        f"r.watershed in its last cell {theirs[row]:.4f}, rusle at twice the length and half the steepness {predicted:.4f}"
    )
    expect(abs(mean / whole - 1) <= PLANE_RELATIVE, f"plane, {length:.0f} m long: our mean is the factor of the whole slope")
    expect(abs(theirs[row] / predicted - 1) <= LENGTH_SLOPE_RELATIVE, f"plane, {length:.0f} m long: r.watershed counts the length twice")

loss, ls, cover = read("farmland-loss"), read("farmland-ls"), read("cover")
factor = numpy.select([cover == 10, cover == 30, cover == 40, cover >= 50], [0.003, 0.05, 0.2, 0.0], numpy.nan)
expected = 1000.0 * read("erodibility-on-grid") * factor * ls
has_loss = numpy.isfinite(loss)
wanted = numpy.isfinite(expected)
extra = (has_loss & ~wanted).sum()
masked = wanted & ~has_loss
expect(extra == 0 and 0 < masked.mean() < 0.1, f"farmland soil loss: no value without all factors, {masked.mean():.4f} of cells are channels of over 10 ha and nodata")
positive = has_loss & (expected > 0)
difference = abs(loss[positive] / expected[positive] - 1)
share = (difference <= SOIL_LOSS_RELATIVE).mean()
expect(
    share >= SOIL_LOSS_SHARE and (loss[has_loss & (expected == 0)] == 0).all(),
    f"farmland soil loss: {share:.4f} within {SOIL_LOSS_RELATIVE} of the product of the factors on gdalwarp's grid, 99.9% {numpy.quantile(difference, 0.999):.4f}",
)
crops = has_loss & (cover == 40)
print(f"     farmland: {loss[crops].mean():.2f} t/ha/yr on cropland at R 1000 and C 0.2, {ls[crops].mean():.2f} its LS")

print(f"RESULT copernicus glo-30 in EPSG:32632 at 30 m, alps, farmland and a plane: {'PASS' if not failures else 'FAIL'}")
sys.exit(1 if failures else 0)
