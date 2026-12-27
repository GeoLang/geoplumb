# usage: drainage_walls.py <work directory of drainage.sh>
# writes level-<set>.tif and graded-<set>.tif, the alps with walls across wide valleys, the sites of each set, and
# plain.tif with its channel
import json
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
CELL = 30.0
WALL_HEIGHT = 10.0
# a crest across a lower side valley is up to 104 m over its ground, which is no road embankment
HIGHEST_OVER_GROUND = 15.0
# a 3% road grade
GRADE = 0.03
# ground under the crest on the line of the wall, in cells
NARROWEST, WIDEST = 10, 60
SITE_SPACING = 60
SMALLEST_CATCHMENT = 2000
SITES_PER_SET = 20
# whose streams the sites of each set are picked on
SITE_SETS = ["r.watershed", "r.watershed", "r.watershed", "fill", "breach"]


def read(path):
    dataset = gdal.Open(path)
    return dataset.GetRasterBand(1).ReadAsArray().astype(float), dataset.GetGeoTransform(), dataset.GetProjection()


def write(name, values, transform, projection):
    rows, columns = values.shape
    memory = gdal.GetDriverByName("MEM").Create("", columns, rows, 1, gdal.GDT_Float32)
    memory.SetGeoTransform(transform)
    memory.SetProjection(projection)
    memory.GetRasterBand(1).WriteArray(values)
    gdal.GetDriverByName("COG").CreateCopy(f"{work}/{name}.tif", memory, options=["COMPRESS=DEFLATE", "OVERVIEWS=NONE"])


dem, transform, projection = read(f"{work}/alps.tif")
rows, columns = dem.shape
# r.watershed numbers its directions counter clockwise from 1, north east
GRASS_STEPS = {1: (-1, 1), 2: (-1, 0), 3: (-1, -1), 4: (0, -1), 5: (1, -1), 6: (1, 0), 7: (1, 1), 8: (0, 1)}
ESRI_STEPS = {1: (0, 1), 2: (1, 1), 4: (1, 0), 8: (1, -1), 16: (0, -1), 32: (-1, -1), 64: (-1, 0), 128: (-1, 1)}


def flow_of(method):
    if method == "r.watershed":
        return abs(read(f"{work}/alps-grass-single.tif")[0]), abs(read(f"{work}/alps-grass-direction.tif")[0]), GRASS_STEPS
    area = read(f"{work}/alps-accumulation-{method}.tif")[0]
    return area / CELL**2, read(f"{work}/alps-direction-{method}.tif")[0], ESRI_STEPS


def follow(direction, steps, row, column, count):
    for _ in range(count):
        step = steps[int(direction[row, column])]
        row, column = row + step[0], column + step[1]
    return row, column


def wall_line(row, column, across, crest_at):
    # cell offsets along the wall whose ground lies under the crest, out from the stream on both sides
    offsets = [0]
    for side in (1, -1):
        for reach in range(1, WIDEST + 1):
            along = side * reach
            r, c = round(row + across[0] * along), round(column + across[1] * along)
            if not (0 <= r < rows and 0 <= c < columns):
                return None
            if dem[r, c] >= crest_at(along):
                break
            offsets.append(along)
        else:
            return None
    return offsets


def with_wall(ground, row, column, along, across, crest, line):
    reach = WIDEST + 2
    window = (slice(max(0, row - reach), row + reach + 1), slice(max(0, column - reach), column + reach + 1))
    down, right = numpy.mgrid[window[0].start : min(rows, window[0].stop), window[1].start : min(columns, window[1].stop)]
    down, right = down - row, right - column
    offset = down * across[0] + right * across[1]
    thickness = abs(down * along[0] + right * along[1])
    under_wall = (thickness <= 1.0) & (offset >= min(line) - 1) & (offset <= max(line) + 1)
    raised = numpy.where(under_wall, numpy.maximum(ground[window], crest(offset)), ground[window])
    return window, raised, (raised - dem[window]).max()


def walls_of_a_set(method, seed):
    accumulation, direction, steps = flow_of(method)
    sites = []
    walled = {"level": dem.copy(), "graded": dem.copy()}
    candidates = numpy.argwhere(accumulation >= SMALLEST_CATCHMENT)
    numpy.random.default_rng(seed).shuffle(candidates)
    for row, column in candidates.tolist():
        margin = min(row, column, rows - 1 - row, columns - 1 - column)
        if margin < SITE_SPACING or any(max(abs(row - s["row"]), abs(column - s["column"])) < SITE_SPACING for s in sites):
            continue
        down_row, down_column = follow(direction, steps, row, column, 8)
        length = numpy.hypot(down_row - row, down_column - column)
        if length < 5:
            continue
        along = ((down_row - row) / length, (down_column - column) / length)
        across = (-along[1], along[0])
        crests = {
            "level": lambda offset: dem[row, column] + WALL_HEIGHT + 0 * offset,
            "graded": lambda offset: dem[row, column] + WALL_HEIGHT + GRADE * CELL * offset,
        }
        lines = {name: wall_line(row, column, across, crest) for name, crest in crests.items()}
        if None in lines.values() or not NARROWEST <= len(lines["level"]) <= WIDEST:
            continue
        walls = {
            name: with_wall(walled[name], row, column, along, across, crest, lines[name])
            for name, crest in crests.items()
        }
        if any(highest > HIGHEST_OVER_GROUND for _, _, highest in walls.values()):
            continue
        for name, (window, raised, _) in walls.items():
            walled[name][window] = raised
        sites.append({"row": row, "column": column, "along": along, "catchment": accumulation[row, column]})
        if len(sites) == SITES_PER_SET:
            break
    return sites, walled


site_sets = []
for number, method in enumerate(SITE_SETS, 1):
    sites, walled = walls_of_a_set(method, number)
    for name, values in walled.items():
        write(f"{name}-{number}", values, transform, projection)
    site_sets.append({"streams of": method, "sites": sites})
    print(f"set {number}: {len(sites)} sites on the streams of {method}")

side = 300
row, column = numpy.mgrid[0:side, 0:side]
channel = numpy.round(150 + 60 * numpy.sin(numpy.arange(side) / 25)).astype(int)
centre = channel[:, None]
plain = 500 - 0.015 * row + 0.015 * abs(column - centre)
plain[numpy.arange(side), channel] -= 1.0
plain += numpy.random.default_rng(2).normal(0, 0.3, plain.shape)
write("plain", plain, (360000.0, CELL, 0, 5149000.0, 0, -CELL), projection)
json.dump({"site sets": site_sets, "channel": channel.tolist()}, open(f"{work}/walls.json", "w"))
