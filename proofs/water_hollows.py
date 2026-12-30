# compares the hollows of one terrain for water-hollows.sh
import csv
import json
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, terrain, cell, smallest = sys.argv[1], sys.argv[2], float(sys.argv[3]), float(sys.argv[4])
DEPTH_TOLERANCE = 2.0**-11
failures = []


def check(name, passed, measured):
    print(f"RESULT {terrain}, {name}: {measured} {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(name)


def cells(name):
    return gdal.Open(f"{work}/{terrain}{name}.tif").ReadAsArray().astype(float)


dem = cells("")
rows, columns = dem.shape
west, _, _, north, _, _ = gdal.Open(f"{work}/{terrain}.tif").GetGeoTransform()
depths = cells("-hollow_depth")
wet = numpy.isfinite(depths)
filled_depths = cells("-terraflow")
clumps = cells("-clumps").astype(int)

clump_rows = {int(row["zone"]): row for row in csv.DictReader(open(f"{work}/{terrain}-univar.csv"))}
volume_of_clump = numpy.zeros(clumps.max() + 1)
for clump, row in clump_rows.items():
    volume_of_clump[clump] = float(row["sum"]) * cell**2
counts = (clumps > 0) & (volume_of_clump[clumps] >= smallest)
differing = int((counts != wet).sum())
largest = float(numpy.abs(depths - filled_depths)[wet & counts].max())
check("depth against r.terraflow", differing == 0 and largest <= DEPTH_TOLERANCE,
      f"{int(wet.sum())} wet cells, {differing} differ, depths within {largest:.2g} m")

collection = json.load(open(f"{work}/{terrain}-projected.geojson"))
hollows = [f["properties"] for f in collection["features"] if "cubic_metres" in f["properties"]]
spills = {f["properties"]["spill_of_hollow"]: f["geometry"]["coordinates"] for f in collection["features"] if "spill_of_hollow" in f["properties"]}
numbers = cells("-numbers").astype(int)
matched, area_off, volume_off, depth_off = 0, 0, 0.0, 0.0
order = numpy.argsort(numbers, axis=None, kind="stable")
starts = numpy.searchsorted(numbers.ravel()[order], [h["hollow"] for h in hollows] + [numbers.max() + 1])
cells_of_clump = numpy.bincount(clumps.ravel())
for hollow, start, end in zip(hollows, starts, starts[1:]):
    under = clumps.ravel()[order[start:end]]
    if end == start or (under != under[0]).any() or under[0] == 0 or cells_of_clump[under[0]] != end - start:
        continue
    matched += 1
    row = clump_rows[int(under[0])]
    area_off += abs(hollow["square_metres"] - int(row["non_null_cells"]) * cell**2) > 1e-6
    volume = volume_of_clump[under[0]]
    volume_off = max(volume_off, abs(hollow["cubic_metres"] / volume - 1))
    depth_off = max(depth_off, abs(hollow["greatest_depth"] - float(row["max"])))
total = sum(h["cubic_metres"] for h in hollows)
clump_count = int((volume_of_clump[1:] >= smallest).sum())
check("outlines against r.clump", matched == len(hollows) == clump_count, f"{matched} of {len(hollows)} hollows, {clump_count} clumps of {clumps.max()}")
check("areas and volumes against r.univar", area_off == 0 and volume_off <= 1e-6, f"{area_off} areas differ, volumes within {volume_off:.2g}, {total:.1f} m3 in all")
check("greatest depths against r.univar", depth_off <= DEPTH_TOLERANCE, f"within {depth_off:.2g} m")

wrong_spills, wrong_edges, at_edge = 0, 0, 0
for hollow in hollows:
    x, y = spills[hollow["hollow"]]
    row, column = int((north - y) / cell), int((x - west) / cell)
    around = numbers[max(row - 1, 0) : row + 2, max(column - 1, 0) : column + 2]
    dry_at_level = filled_depths[row, column] == 0 and dem[row, column] == hollow["water_level"]
    wrong_spills += not (dry_at_level and (around == hollow["hollow"]).any())
    on_border = row in (0, rows - 1) or column in (0, columns - 1)
    at_edge += on_border
    wrong_edges += on_border != hollow["spills_at_edge"]
check("spill points", wrong_spills == 0 and wrong_edges == 0, f"{len(spills)} points, {wrong_spills} off their rim, {at_edge} on the border, {wrong_edges} wrong about that")

expected = numpy.where(wet, depths, filled_depths)
whitebox_off = numpy.abs(cells("-bordered-whitebox")[2:-2, 2:-2] - expected)
check("DepthInSink of WhiteboxTools with low ground around the dem", whitebox_off.max() <= DEPTH_TOLERANCE, f"depths within {whitebox_off.max():.2g} m in every cell")
without_border = numpy.abs(cells("-whitebox") - expected)
print(f"{terrain}, DepthInSink on the dem as it is: {int((without_border > DEPTH_TOLERANCE).sum())} cells differ, by up to {without_border.max():.2f} m")
print(f"{terrain}, largest hollows: " + ", ".join(f"{h['cubic_metres']:.0f} m3 on {h['square_metres']:.0f} m2, {h['greatest_depth']:.2f} m deep" for h in hollows[:3]))
sys.exit(bool(failures))
