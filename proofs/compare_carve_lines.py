# usage: compare_carve_lines.py <work directory of carve-lines.sh>
import json
import os
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
CELL = 30.0


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)


def lines_of(name):
    return json.load(open(f"{work}/{name}-utm.json"))


transform = gdal.Open(f"{work}/roads.tif").GetGeoTransform()
roads, sites = read("roads"), json.load(open(f"{work}/sites.json"))
failed = False


def result(name, text, passes):
    global failed
    failed |= not passes
    print(f"RESULT {name}: {text} {'PASS' if passes else 'FAIL'}")


def cells_of(line):
    # the corners of the culverts are a third of a cell apart, and those of the streams are the middles of cells
    cells = []
    for x, y in line:
        cell = int((transform[3] - y) // CELL), int((x - transform[0]) // CELL)
        if not cells or cells[-1] != cell:
            cells.append(cell)
    return cells


def rises(heights, name):
    # the lines whose ground rises from the higher to the lower end, and the largest rise
    count, largest = 0, 0.0
    for line in lines_of(name):
        cells = cells_of(line)
        if roads[cells[0]] < roads[cells[-1]]:
            cells.reverse()
        profile = numpy.array([heights[cell] for cell in cells])
        rise = (profile - numpy.minimum.accumulate(profile)).max()
        count += rise > 1e-6
        largest = max(largest, rise)
    return count, largest


def below_the_roads(area):
    # the largest share of the area without a road that passes within a cell of the lower end of each culvert
    found = []
    for site in sites:
        row, column = site["lower"]
        found.append(abs(area[row - 1 : row + 2, column - 1 : column + 2]).max())
    return numpy.array(found)


for engine, without_road, names in [
    ("geoplumb with depressions filled", "original-area", {"road": "roads-area", "culverts carved": "culverts-area", "streams carved": "streams-area"}),
    ("r.watershed -s", "grass-area", {
        "road": "roads-grass", "culverts carved": "culverts-grass", "streams carved": "streams-grass",
        "culverts by r.carve": "rcarve-culverts-grass", "streams by r.carve": "rcarve-streams-grass",
        "BurnStreamsAtRoads": "whitebox-at-roads-grass", "FillBurn": "whitebox-fill-burn-grass",
    }),
]:
    expected = below_the_roads(read(without_road))
    names = {name: area for name, area in names.items() if os.path.exists(f"{work}/{area}.tif")}
    shares = {name: below_the_roads(read(area)) / expected for name, area in names.items()}
    blocked = (shares["road"] < 0.5).sum()
    if blocked < len(sites) / 2:
        print(f"INCONCLUSIVE: the roads block {blocked} of {len(sites)} streams in {engine}")
        sys.exit(1)
    print(f"{engine}: the road leaves less than half of the area below it at {blocked} of {len(sites)} sites")
    for name, share in shares.items():
        passing = (share >= 0.9).sum()
        text = f"{passing} of {len(sites)} sites have 90 % of the area below the road, least {share.min():.1%}, median {numpy.median(share):.1%}"
        if name.endswith("carved"):
            result(f"{engine}, {name}", text, passing == len(sites))
        else:
            print(f"{engine}, {name}: {text}")

for name in ("culverts", "streams"):
    carved, by_grass = read(f"{name}-carved"), read(f"rcarve-{name}")
    under_lines = numpy.zeros(roads.shape, bool)
    for line in lines_of(name):
        for cell in cells_of(line):
            under_lines[cell] = True
    changed = carved != roads
    result(
        f"{name}, other cells",
        f"{(changed & ~under_lines).sum()} cells changed off the lines, {(carved > roads).sum()} raised, {changed.sum()} lowered",
        not (changed & ~under_lines).any() and not (carved > roads).any(),
    )
    count, largest = rises(carved, name)
    result(f"{name}, ground along the lines", f"{count} of {len(lines_of(name))} rise, by {largest:.2g} m at most", count == 0)
    count, largest = rises(by_grass, name)
    print(f"{name} by r.carve: {count} of {len(lines_of(name))} rise, by {largest:.2f} m at most")
    difference = abs(carved - by_grass)[under_lines]
    near = (difference <= 0.5).mean()
    text = f"{near:.1%} of {under_lines.sum()} cells within 0.5 m of r.carve, median {numpy.median(difference):.3f} m, largest {difference.max():.2f} m"
    print(f"{name}, heights: {text}")

carved, by_grass = read("culverts-carved"), read("rcarve-culverts")
between, compared = 0, 0
for number, line in enumerate(lines_of("culverts")):
    cells = cells_of(line)
    ours, theirs = [numpy.array([heights[cell] for cell in cells]) for heights in (carved, by_grass)]
    if (numpy.diff(theirs) > 1e-6).any():
        print(f"culvert {number} is left out, r.carve's rises by {numpy.diff(theirs).max():.2f} m")
        continue
    if roads[cells[0]] <= roads[cells[-1]]:
        print(f"culvert {number} is left out, its end below the road is the higher one, and r.carve takes the other one as higher")
        continue
    if theirs[0] < roads[cells[0]] - 1e-3:
        print(f"culvert {number} is left out, r.carve starts at the lower end and takes {roads[cells[0]] - theirs[0]:.2f} m off the upper one")
        continue
    before, after = numpy.append(ours[0], ours[:-1]), numpy.append(ours[1:], ours[-1])
    between += ((theirs <= before + 0.01) & (theirs >= after - 0.01)).sum()
    compared += len(cells)
result("culverts against r.carve", f"{between} of {compared} cells are between ours of the cell before and the one after", between == compared and compared >= 30)

for name in ("culverts-carved", "rcarve-culverts", "whitebox-at-roads", "streams-carved", "rcarve-streams", "whitebox-fill-burn"):
    if not os.path.exists(f"{work}/{name}.tif"):
        continue
    cut = roads - read(name)
    print(
        f"{name}: {(cut > 1e-6).sum()} cells lowered, {cut.clip(0).sum() * CELL**2 / 1e3:.0f} thousand m3, deepest {cut.max():.1f} m, "
        f"{(cut < -1e-3).sum()} cells raised"
    )
sys.exit(failed)
