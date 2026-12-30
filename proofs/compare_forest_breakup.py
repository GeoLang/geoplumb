import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
FOREST = 10
NAMES = {1: "interior", 2: "perforated", 3: "edge", 4: "transitional", 5: "patch", 6: "undetermined"}
failed = False


def check(holds, text):
    global failed
    print(("ok    " if holds else "FAIL  ") + text)
    failed |= not holds


def read(name):
    raster = gdal.Open(f"{work}/{name}.tif")
    band = raster.GetRasterBand(1)
    cells = band.ReadAsArray().astype(float)
    nodata = band.GetNoDataValue()
    return cells if nodata is None else numpy.where(cells == nodata, numpy.nan, cells)


def window_sums(cells, radius, before=0, after=0):
    # of a map of pairs, whose last column or row reaches one cell further, the window ends one earlier
    padded = numpy.pad(cells.astype(numpy.int64), radius)
    total = numpy.zeros(cells.shape, numpy.int64)
    for down in range(2 * radius + 1 - before):
        for across in range(2 * radius + 1 - after):
            total += padded[down : down + cells.shape[0], across : across + cells.shape[1]]
    return total


def fragments(forest, radius):
    right, below = numpy.zeros_like(forest), numpy.zeros_like(forest)
    right[:, :-1], below[:-1] = forest[:, 1:], forest[1:]
    inside = numpy.ones_like(forest)
    cells, trees = window_sums(inside, radius), window_sums(forest, radius)
    has_right, has_below = inside.copy(), inside.copy()
    has_right[:, -1] = has_below[-1] = False
    pairs = window_sums((forest | right) & has_right, radius, after=1)
    pairs += window_sums((forest | below) & has_below, radius, before=1)
    both = window_sums(forest & right, radius, after=1) + window_sums(forest & below, radius, before=1)
    share = trees / cells
    with numpy.errstate(invalid="ignore", divide="ignore"):
        clumped = numpy.sign(both * cells - trees * pairs)
    found = numpy.select(
        [share == 1, 5 * trees < 2 * cells, 5 * trees < 3 * cells, clumped < 0, clumped > 0], [1, 5, 4, 2, 3], 6
    )
    return numpy.where(forest, found, numpy.nan)


forest = read("cover") == FOREST
for radius in (1, 4, 13):
    ours, expected = read(f"forest{radius}"), fragments(forest, radius)
    different = (~((ours == expected) | (numpy.isnan(ours) & numpy.isnan(expected)))).sum()
    shares = ", ".join(f"{name} {(ours == code).sum() / forest.sum():.1%}" for code, name in NAMES.items())
    check(different == 0, f"radius {radius}: {different} of {forest.sum()} forest cells differ. {shares}")

cut = read("cut")
counts = numpy.stack([window_sums(cut == code, 3) for code in numpy.unique(cut)]).astype(float)
shares = counts / counts.sum(axis=0)
logarithms = numpy.log(shares, out=numpy.zeros_like(shares), where=shares > 0)
richness, shannon = (counts > 0).sum(axis=0), -(shares * logarithms).sum(axis=0)
evenness = numpy.divide(shannon, numpy.log(richness), out=numpy.zeros_like(shannon), where=richness > 1)
expected = {"shannon": shannon, "simpson": 1 - (shares**2).sum(axis=0), "pielou": evenness, "richness": richness}
whole_window = (slice(3, -3), slice(3, -3))
for measure, cells in expected.items():
    ours, grass = read(measure), read(f"grass_{measure}")
    check(abs(ours - cells).max() <= 1e-12, f"{measure}: within {abs(ours - cells).max():.1e} of numpy")
    has_grass = ~numpy.isnan(grass[whole_window])
    off = abs(ours - grass)[whole_window][has_grass].max()
    one_class = (richness[whole_window][~has_grass] == 1).all()
    check(off <= 1e-9, f"{measure}: within {off:.1e} of r.li.{measure} on {has_grass.sum()} cells")
    check(has_grass.all() or one_class, f"{measure}: r.li has no value on {(~has_grass).sum()} cells, all of one class")
print("FAIL" if failed else "PASS")
sys.exit(failed)
