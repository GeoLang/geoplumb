# usage: compare_covers.py <work directory> <day>
# each band, ndvi and ndmi over the trees, grass and rock of the whole scene, on the fifth most turned to the sun and the
# fifth least turned to it, before, after with one line for the whole scene and after with a line per class
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, day = sys.argv[1:]
failures = []


def cells(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    values = dataset.ReadAsArray().astype(float)
    nodata = dataset.GetRasterBand(1).GetNoDataValue()
    if nodata is not None and not numpy.isnan(nodata):
        values[values == nodata] = numpy.nan
    return values


def fifths(angle, values):
    low, high = numpy.quantile(angle, [0.2, 0.8])
    return numpy.corrcoef(angle, values)[0, 1], values[angle < low], values[angle > high]


def ratio(a, b):
    return (a - b) / (a + b)


images = {"before": cells(f"landsat-{day}"), "one line": cells(f"ours-landsat-{day}"), "per class": cells(f"ours-covers-{day}")}
angle, cover = cells(f"angle-landsat-{day}"), cells("cover")
one_line, per_class = (numpy.isfinite(images[name]).all(axis=0) for name in ("one line", "per class"))
print(f"{day}: {per_class.mean():.1%} of the cells have every band with classes, {one_line.mean():.1%} without")
for name, code in (("trees", 10), ("grass", 30), ("rock", 60)):
    here = (cover == code) & numpy.isfinite(angle) & one_line
    corrected = here & per_class
    print(f"  {name}: {int(corrected.sum())} cells of {int(here.sum())}")
    if corrected.sum() < 0.95 * here.sum():
        failures.append(f"{name}: no value in {1 - corrected.sum() / here.sum():.1%} of its cells")
        continue
    sun = angle[corrected]
    for index, band in enumerate(("blue", "green", "red", "near infrared", "short wave infrared")):
        links = {}
        for image, values in images.items():
            correlation, shaded, sunny = fifths(sun, values[index][corrected])
            links[image] = correlation, sunny.mean() / shaded.mean()
        print(f"    {band:19} " + ", ".join(f"{image} r {r:5.2f} sunny over shaded {side:4.2f}" for image, (r, side) in links.items()))
        was, now = links["before"], links["per class"]
        if not (abs(now[0]) <= abs(was[0]) / 3 and abs(numpy.log(now[1])) <= abs(numpy.log(was[1])) / 3):
            failures.append(f"{name} {band}: {was} before, {now} after")
        if name == "trees" and band != "red" and not (abs(now[0]) <= 0.1 and abs(now[1] - 1) <= 0.1):
            failures.append(f"{name} {band}: {now} after")
    for index, (first, second) in (("ndvi", (3, 2)), ("ndmi", (3, 4))):
        links = {}
        for image, values in images.items():
            correlation, shaded, sunny = fifths(sun, ratio(values[first][corrected], values[second][corrected]))
            links[image] = correlation, numpy.median(shaded), numpy.median(sunny)
        print(f"    {index:19} " + ", ".join(f"{image} r {r:5.2f} shaded {low:.3f} sunny {high:.3f}" for image, (r, low, high) in links.items()))
        correlation, shaded, sunny = links["per class"]
        if not (abs(correlation) <= 0.3 and abs(sunny - shaded) <= 0.1):
            failures.append(f"{name} {index}: {links['per class']}")
for failure in failures:
    print(f"FAIL: covers {day} {failure}")
print(f"RESULT covers {day}: {'FAIL' if failures else 'PASS'}")
sys.exit(1 if failures else 0)
