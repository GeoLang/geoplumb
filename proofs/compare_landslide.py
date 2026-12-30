# usage: compare_landslide.py <write|compare> <work directory of landslide.sh>
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
command, work = sys.argv[1:]
CELL = 30.0
HOLE = slice(400, 440), slice(500, 560)
STEEPNESS = 0.5
DIRECTIONS = (0, 20, 45)


def below_ridge(degrees):
    # metres down from a ridge between cell centres, on the grid of the alps
    angle = numpy.radians(degrees)
    rows, columns = numpy.mgrid[0:1000, 0:1000]
    return ((columns - 500) * CELL + 7) * numpy.sin(angle) + ((500 - rows) * CELL + 4) * numpy.cos(angle)


if command == "write":
    heights = gdal.GetDriverByName("MEM").CreateCopy("", gdal.Open(f"{work}/alps.tif"))
    band = heights.GetRasterBand(1)
    values = band.ReadAsArray()
    values[HOLE] = -9999
    band.SetNoDataValue(-9999)
    band.WriteArray(values)
    gdal.GetDriverByName("COG").CreateCopy(f"{work}/holed.tif", heights)
    for degrees in DIRECTIONS:
        roof = gdal.GetDriverByName("MEM").Create("", 1000, 1000, 1, gdal.GDT_Float64)
        roof.SetGeoTransform(heights.GetGeoTransform())
        roof.SetProjection(heights.GetProjection())
        roof.GetRasterBand(1).WriteArray(20000 - STEEPNESS * abs(below_ridge(degrees)))
        gdal.GetDriverByName("COG").CreateCopy(f"{work}/roof-{degrees}.tif", roof)
    sys.exit(0)

# metres, kg/m3, degrees, Pa and metres a day, as in landslide.sh
SOILS = {"default": (1.0, 1600.0, 45.0, 0.0, 65.0), "roots": (1.5, 1800.0, 35.0, 4000.0, 20.0)}

# thresholds, set before the first comparison
# both sides use horn's slope, theirs through an angle in degrees, so only cells on a limit can differ
SAME_STATE_SHARE = 0.9999
# the water is the same, but r.watershed's area is divided by the width of a cell, and ours by the width the flow leaves through,
# which is smaller where it runs diagonally: the rain is up to 1.41 times lower there and about 1.1 times on the average slope
RAIN_RANK = 0.95
# a ratio of 1 means that the width of the cell was taken here too, which is 0.92 of the right one
RAIN_MEDIAN_RATIO = (0.75, 0.97)
# exact rain on straight slopes, where the width of a cell is wrong by 23 percent at 45 degrees
STRAIGHT_SLOPE_RELATIVE = 0.03

failures = 0


def expect(holds, text):
    global failures
    failures += not holds
    print(f"{'ok  ' if holds else 'FAIL'} {text}")


def read(name, band=1):
    dataset = gdal.Open(f"{work}/{name}.tif")
    band = dataset.GetRasterBand(band)
    values = band.ReadAsArray().astype("float64")
    nodata = band.GetNoDataValue()
    return numpy.where(values == nodata, numpy.nan, values) if nodata is not None else values


def rank_correlation(a, b):
    return numpy.corrcoef(a.argsort().argsort(), b.argsort().argsort())[0, 1]


angle = numpy.radians(read("grass-slope"))
area = numpy.maximum(abs(read("grass-accumulation")), 1) * CELL**2
inside = numpy.zeros(angle.shape, dtype=bool)
inside[1:-1, 1:-1] = True

for name, (depth, density, friction_angle, cohesion, conductivity) in SOILS.items():
    ours, state = read(name), read(name, band=2)
    friction = numpy.tan(numpy.radians(friction_angle))
    # the share of the soil that is wet when it slides
    wet = density / 1000 * (1 - numpy.tan(angle) / friction) + cohesion / (9810 * depth * numpy.cos(angle) ** 2 * friction)
    transmissivity = conductivity * depth * numpy.cos(angle)
    rain = 1000 * transmissivity * numpy.sin(angle) * CELL / area * wet
    states = {"slides dry": (wet <= 0, state == 1), "slides in rain": ((wet > 0) & (wet < 1), state == 2), "never slides": (wet >= 1, state == 3)}
    fits = {1: ours == 0, 2: ours > 0, 3: numpy.isnan(ours)}
    expect(all(fits[code][state == code].all() for code in fits), f"{name}: the rain is 0 in state 1, over 0 in state 2 and nodata in state 3")
    coarse = gdal.Open(f"{work}/{name}.tif")
    coarse = coarse.GetRasterBand(2).GetOverview(0).ReadAsArray()
    expect(numpy.isin(coarse[numpy.isfinite(coarse)], [1, 2, 3]).all(), f"{name}: the first overview has no other states")
    expect((numpy.isnan(state) == ~inside).all(), f"{name}: every cell inside the outer ring has a state")
    shares = [(label, (theirs[inside] == found[inside]).mean(), found[inside].mean()) for label, (theirs, found) in states.items()]
    expect(
        min(same for _, same, _ in shares) >= SAME_STATE_SHARE,
        f"{name}: " + ", ".join(f"{label} {found:.3f} of the cells, {same:.6f} the same" for label, same, found in shares),
    )
    both = inside & (ours > 0) & (wet > 0) & (wet < 1)
    ratio = ours[both] / rain[both]
    rank = rank_correlation(ours[both], rain[both])
    middle = numpy.median(ratio)
    expect(
        rank >= RAIN_RANK and RAIN_MEDIAN_RATIO[0] <= middle <= RAIN_MEDIAN_RATIO[1],
        f"{name}: rain of {both.sum()} cells, rank correlation {rank:.4f}, median ratio {middle:.3f}, 5% {numpy.quantile(ratio, 0.05):.3f}, 95% {numpy.quantile(ratio, 0.95):.3f}",
    )
    classes = [(ours[inside] == 0).mean()] + [((ours[inside] > low) & (ours[inside] <= high)).mean() for low, high in ((0, 50), (50, 100), (100, 200), (200, 400), (400, numpy.inf))]
    print(f"     {name}: shares of 0, up to 50, 100, 200, 400 and more mm a day: {' '.join(f'{share:.3f}' for share in classes)}")

depth, density, friction_angle, cohesion, conductivity = SOILS["default"]
for degrees in DIRECTIONS:
    down = abs(below_ridge(degrees))
    band = (down > 300) & (down < 1500)
    band[:200], band[-200:], band[:, :200], band[:, -200:] = False, False, False, False
    wet = density / 1000 * (1 - STEEPNESS / numpy.tan(numpy.radians(friction_angle)))
    exact = 1000 * wet * conductivity * depth * STEEPNESS / (1 + STEEPNESS**2) / (down + CELL / 2)
    ratio = (read(f"roof-{degrees}-rain")[band] / exact[band]).mean()
    expect(abs(ratio - 1) <= STRAIGHT_SLOPE_RELATIVE, f"straight slope facing {degrees} degrees: mean rain {ratio:.3f} times the exact one")

drawn = read("default")[read("default") >= 0]
print(f"     default: highest rain {drawn.max():.0f} mm a day, 98% of the cells with one are under {numpy.quantile(drawn, 0.98):.0f}")

around = numpy.zeros(inside.shape, dtype=bool)
around[tuple(slice(side.start - 1, side.stop + 1) for side in HOLE)] = True
holed, whole = read("holed-default", band=2), read("default", band=2)
known = inside & ~around
expect(
    (numpy.isnan(holed) == ~known).all() and (holed[known] == whole[known]).all() and (whole[around] == 3).any(),
    f"hole of {HOLE[0].stop - HOLE[0].start} x {HOLE[1].stop - HOLE[1].start} cells: no state there and in the ring around it, "
    f"{(whole[around] == 3).sum()} of these cells never slide without the hole, and all other cells keep their state",
)

print(f"RESULT copernicus glo-30 in EPSG:32632 at 30 m, two soils: {'PASS' if not failures else 'FAIL'}")
sys.exit(1 if failures else 0)
