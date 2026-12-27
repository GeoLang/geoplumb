# usage: compare_shading.py <work directory> <case> <raster of the cells to judge the link on, 1 is a cell, or whole> <limits>
# limits is none, fitted for a line fitted to the judged cells, or unseen for one fitted to other cells, which leaves
# i.topo.corr out
import re
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, case, judged_cells, limits = sys.argv[1:]
failures = []


def cells(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    values = dataset.ReadAsArray().astype(float)
    nodata = dataset.GetRasterBand(1).GetNoDataValue()
    if nodata is not None and not numpy.isnan(nodata):
        values[values == nodata] = numpy.nan
    return values


def link(angle, values):
    low, high = numpy.quantile(angle, [0.2, 0.8])
    return numpy.corrcoef(angle, values)[0, 1], values[angle > high].mean() / values[angle < low].mean(), values.std() / values.mean()


before, ours, angle = cells(case), cells(f"ours-{case}"), cells(f"angle-{case}")
band_names = ["blue", "green", "red", "near infrared", "short wave infrared"]
our_c = {int(band): float(c) for band, c in re.findall(r"band (\d+) c (\S+) correlation", open(f"{work}/ours-{case}.log").read())}
judged_alone = limits == "unseen"
their_c = [] if judged_alone else [float(c) for c in re.findall(r"C-factor constant = (\S+)", open(f"{work}/c-factor-{case}.log").read())]
if not judged_alone and not len(our_c) == len(their_c) == len(band_names):
    sys.exit(f"{case}: constants {our_c} and {their_c}")
judged = numpy.isfinite(angle)
if judged_cells != "whole":
    judged &= cells(judged_cells) == 1
print(f"{case}: {int(numpy.isfinite(angle).sum())} cells compared, the link judged on {int(judged.sum())}")
for index, name in enumerate(band_names):
    if index + 1 not in our_c:
        kept = numpy.isfinite(ours[index])
        print(f"  {name}: no constant, {int(kept.sum())} cells of level ground have a value, which has to be the one before")
        if not numpy.allclose(ours[index][kept], before[index][kept], rtol=1e-6, atol=0):
            failures.append(f"{name}: changed without a constant")
        continue
    c = our_c[index + 1]
    both = numpy.isfinite(ours[index]) & numpy.isfinite(before[index])
    theirs = {}
    print(f"  {name}: c {c:.5f}")
    if not judged_alone:
        theirs = {method: cells(f"{method}-{case}-{index + 1}") for method in ("c-factor", "minnaert", "percent", "cosine")}
        both &= numpy.isfinite(theirs["c-factor"])
        difference = numpy.abs(ours[index][both] / theirs["c-factor"][both] - 1)
        nearly_all, mean = numpy.quantile(difference, 0.99), abs(ours[index][both].mean() / theirs["c-factor"][both].mean() - 1)
        print(f"    i.topo.corr {their_c[index]:.5f}, 99% of cells within {nearly_all:.3%}, largest {difference.max():.2%}, mean {mean:.4%}")
        if not (abs(c - their_c[index]) <= 0.005 * (their_c[index] + 0.1) and nearly_all <= 0.005 and mean <= 0.001):
            failures.append(f"{name}: not i.topo.corr's")
    here = both & judged
    links = {method: link(angle[here], values[here]) for method, values in {"before": before[index], "geoplumb": ours[index], **theirs}.items()}
    for method, (correlation, ratio, spread) in links.items():
        print(f"    {method:9} correlation {correlation:6.3f}, sun side over shade side {ratio:5.2f}, spread {spread:.2f}")
    was, now = links["before"], links["geoplumb"]
    if limits == "fitted" and not (was[0] >= 0.4 and abs(now[0]) <= 0.1 and abs(now[1] - 1) <= 0.1):
        failures.append(f"{name}: link {was} before, {now} after")
    if judged_alone and not (abs(now[0]) <= was[0] / 3 and abs(numpy.log(now[1])) <= abs(numpy.log(was[1])) / 3):
        failures.append(f"{name}: link {was} before, {now} after")
for failure in failures:
    print(f"FAIL: {case} {failure}")
print(f"RESULT {case}: {'FAIL' if failures else 'PASS'}")
sys.exit(1 if failures else 0)
