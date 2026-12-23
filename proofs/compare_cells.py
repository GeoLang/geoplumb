import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = 0
for line in (work / "cases.txt").read_text().splitlines():
    name, ours_command, theirs_command = line.split("|")
    ours, theirs = gdal.Open(str(work / f"{name}-geoplumb.tif")), gdal.Open(str(work / f"{name}-gdal.tif"))
    problems = []
    sizes = [(d.RasterXSize, d.RasterYSize, d.RasterCount) for d in (ours, theirs)]
    if sizes[0] != sizes[1]:
        problems.append(f"size {sizes[0]} against {sizes[1]}")
    transforms = ours.GetGeoTransform(), theirs.GetGeoTransform()
    if any(abs(a - b) > 1e-9 * max(abs(a), abs(b), 1) for a, b in zip(*transforms)):
        problems.append(f"geotransform {transforms[0]} against {transforms[1]}")
    cells = different_values = 0
    if not problems:
        for index in range(1, ours.RasterCount + 1):
            a, b = ours.GetRasterBand(index), theirs.GetRasterBand(index)
            if (a.DataType, a.GetNoDataValue()) != (b.DataType, b.GetNoDataValue()):
                problems.append(
                    f"band {index} is {gdal.GetDataTypeName(a.DataType)} with nodata {a.GetNoDataValue()}, "
                    f"gdal's {gdal.GetDataTypeName(b.DataType)} with {b.GetNoDataValue()}"
                )
            x, y = a.ReadAsArray(), b.ReadAsArray()
            cells += x.size
            different_values = max(different_values, len(numpy.unique(y)))
            unequal = (x != y) & ~((x != x) & (y != y))
            if unequal.any():
                largest = numpy.abs(x.astype(float) - y.astype(float))[unequal].max()
                problems.append(f"band {index}: {int(unequal.sum())} of {x.size} cells differ, max {largest}")
        if different_values < 3:
            problems.append(f"gdal's file has only {different_values} different values")
    summary = "; ".join(problems) if problems else f"{cells} cells in {ours.RasterCount} bands equal"
    print(f"RESULT {name}: {ours_command} against {theirs_command}: {summary} {'FAIL' if problems else 'PASS'}")
    failures += bool(problems)
sys.exit(1 if failures else 0)
