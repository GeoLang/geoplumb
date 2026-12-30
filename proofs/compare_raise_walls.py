# usage: compare_raise_walls.py <work directory of raise-walls.sh>
import json
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
CELL, RING_RADIUS, RING_HEIGHT = 30.0, 5.0, 25.0
FEWEST_SITES = 8


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)


dem = read("alps")
rows, columns = dem.shape
down, right = numpy.mgrid[0:rows, 0:columns]
picked = json.load(open(f"{work}/picked.json"))
dikes, rings = picked["dikes"], picked["rings"]
failed = False


def result(name, text, passes):
    global failed
    failed |= not bool(passes)
    print(f"RESULT {name}: {text} {'PASS' if passes else 'FAIL'}")


def sides(line):
    return [(numpy.array(start), numpy.array(end)) for start, end in zip(line, line[1:])]


def distance_to(line):
    nearest = numpy.full(dem.shape, numpy.inf)
    for start, end in sides(line):
        rise, run = end - start
        along = (((down - start[0]) * rise + (right - start[1]) * run) / (rise**2 + run**2)).clip(0, 1)
        nearest = numpy.minimum(nearest, numpy.hypot(down - start[0] - along * rise, right - start[1] - along * run))
    return nearest


def cells_across(start, end):
    # of a line one cell wide whose cells share sides
    rise, run = abs(end - start)
    return (rise + run) / numpy.hypot(rise, run)


def cells_across_wide(start, end):
    # a line of 90 m has the cells around each cell of the line, which reach one cell further along both axes
    rise, run = abs(end - start)
    return 2 * cells_across(start, end) + max(rise, run) / numpy.hypot(rise, run)


def section(line, crest):
    # square metres between the crest and the ground, read every metre along the line
    (start, end), = sides(line)
    count = int(numpy.hypot(*(end - start)) * CELL)
    along = start + (numpy.arange(count) + 0.5)[:, None] / count * (end - start)
    ground = dem[tuple(along.round().astype(int).T)]
    return (crest - ground).clip(0).sum() * numpy.hypot(*(end - start)) * CELL / count


result("sites", f"{len(dikes)} dikes and {len(rings)} rings", min(len(dikes), len(rings)) >= FEWEST_SITES)

for name, lake, dike_lake, gap_lake in (
    ("r.lake", "alps-{}-lake", "dike-{}-lake", "gap-{}-lake"),
    ("our flood_depth", "open-{}-flood", "dike-{}-flood", "gap-{}-flood"),
):
    behind_all, wet_all, shares = [], [], []
    for site in dikes:
        number = site["number"]
        behind = numpy.load(f"{work}/behind-{number}.npy")
        behind_all.append(int(behind[read(lake.format(number)) > 0].sum()))
        wet_all.append(int(behind[read(dike_lake.format(number)) > 0].sum()))
        shares.append((read(gap_lake.format(number))[behind] > 0).mean())
    result(f"{name}, no dike", f"{min(behind_all)} to {max(behind_all)} cells behind it are flooded", min(behind_all) >= 30)
    result(f"{name}, dike", f"dry behind {wet_all.count(0)} of {len(dikes)}, {sum(wet_all)} wet cells", sum(wet_all) == 0)
    result(f"{name}, dike with a gap", f"{min(shares):.1%} of the cells are flooded at least", min(shares) >= 0.95)

leaks = sum(
    bool((read(f"gdal-{site['number']}-lake")[numpy.load(f"{work}/behind-{site['number']}.npy")] > 0).any()) for site in dikes
)
result("dikes of gdal_rasterize", f"r.lake passes {leaks} of {len(dikes)} through the corners", leaks >= 1)
differing = sum(
    int(((read(f"dike-{site['number']}-lake") > 0) != (read(f"dike-{site['number']}-flood") > 0)).sum()) for site in dikes
)
print(f"flood_depth and r.lake over the dikes: {differing} cells differ")

for name, before, after, unit in (
    ("r.watershed -s", "alps-area", "rings-area", 1.0),
    ("our flow_accumulation, fill", "open-fill-flow", "rings-fill-flow", CELL**2),
    ("our flow_accumulation, breach", "open-breach-flow", "rings-breach-flow", CELL**2),
):
    before, after = abs(read(before)) / unit, abs(read(after)) / unit
    ring_cells = numpy.pi * RING_RADIUS**2
    arriving, left = [], []
    for ring in rings:
        inside = numpy.hypot(down - ring["row"], right - ring["column"]) <= RING_RADIUS - 2
        arriving.append(before[inside].max() / ring_cells)
        left.append(after[inside].max() / ring_cells)
    text = f"{min(arriving):.0f} to {max(arriving):.0f} times the ring's area drain through it without the wall, at most {max(left):.2f} times with it"
    if name.endswith("breach"):
        print(f"{name}: {text}, over 1 at {sum(share > 1 for share in left)} of {len(rings)}")
    else:
        result(name, text, min(arriving) >= 10 and max(left) <= 1)

def is_open(is_wall, ring):
    # spreads from the middle of the ring until it is past the wall or stops
    reach = int(RING_RADIUS) + 3
    row, column = ring["row"], ring["column"]
    free = ~is_wall[row - reach : row + reach + 1, column - reach : column + reach + 1]
    wet = numpy.zeros_like(free)
    wet[reach, reach] = True
    for _ in range(free.size):
        padded = numpy.pad(wet, 1)
        spread = free & numpy.logical_or.reduce(
            [numpy.roll(padded, (y, x), (0, 1))[1:-1, 1:-1] for y in (-1, 0, 1) for x in (-1, 0, 1)]
        )
        if (spread == wet).all():
            break
        wet = spread
    return wet[0].any()


is_wall = read("all-rings") > dem
open_rings = sum(is_open(is_wall, ring) for ring in picked["all_rings"])
result("rings", f"{open_rings} of {len(picked['all_rings'])} have a way out between their cells", open_rings == 0)

lowered, far, off_crest = 0, 0, 0
volumes = {"dike": [], "wide": []}
for site in dikes:
    from_line, area = distance_to(site["line"]), section(site["line"], site["crest"])
    (start, end), = sides(site["line"])
    for name, reach, width in (("dike", 1.5, CELL * cells_across(start, end)), ("wide", 3.0, CELL * cells_across_wide(start, end))):
        raised = read(f"{name}-{site['number']}")
        change = raised - dem
        lowered += int((change < 0).sum())
        far += int(((change != 0) & (from_line > reach)).sum())
        off_crest += int((abs(raised[change > 0] - site["crest"]) > 1e-9).sum())
        volumes[name].append((change.sum() * CELL**2, area * width))
change = read("rings") - dem
centres = [numpy.hypot(down - ring["row"], right - ring["column"]) for ring in rings]
from_rings = numpy.minimum.reduce([abs(distance - RING_RADIUS) for distance in centres])
lowered += int((change < 0).sum())
far += int(((change != 0) & (from_rings > 1.5)).sum())
off_crest += int((abs(change[change > 0] - RING_HEIGHT) > 1e-9).sum())
result("cells", f"{lowered} lowered, {far} changed off the lines, {off_crest} raised to another height", lowered + far + off_crest == 0)

for name, pairs in volumes.items():
    found, by_hand = numpy.array(pairs).T
    off = found / by_hand - 1
    total = found.sum() / by_hand.sum() - 1
    text = f"{found.sum():.0f} m3, {by_hand.sum():.0f} m3 by hand, {total:+.1%}, each dike {off.min():+.1%} to {off.max():+.1%}"
    result(f"volume of the {name} walls", text, abs(total) <= 0.1 and abs(off).max() <= 0.25)
by_hand = sum(numpy.hypot(*(end - start)) * cells_across(start, end) for ring in rings for start, end in sides(ring["line"]))
by_hand *= CELL**2 * RING_HEIGHT
found = change.sum() * CELL**2
result("volume of the rings", f"{found:.0f} m3, {by_hand:.0f} m3 by hand, {found / by_hand - 1:+.1%}", abs(found / by_hand - 1) <= 0.05)
sys.exit(failed)
