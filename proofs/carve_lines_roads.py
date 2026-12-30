# usage: carve_lines_roads.py <work directory of a draw of carve-lines.sh> <draw>
# reads alps.tif, r.watershed's grass-area.tif and grass-direction.tif and geoplumb's original-area.tif, writes roads.tif, the alps with a road
# embankment across 20 valleys, two.tif, three.tif and shared.tif with roads a few cells apart, sites.json, and the lines
# of culverts, streams and roads as <name>.geojson in degrees and <name>.txt for v.in.ascii. the draw seeds the choice of
# the sites
import collections
import json
import math
import sys

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work, draw = sys.argv[1], int(sys.argv[2])
CELL = 30.0
ROAD_HEIGHT = 8.0
HIGHEST_OVER_GROUND = 20.0
# a 3 percent road grade, so that water behind a road spills at its lower end and not at the stream
GRADE = 0.03
# from the stream to the lower end of the road, or the water is back in its stream within the length of a culvert
NEAREST_SPILL, WIDEST = 10, 60
SITE_SPACING = 25
SITES, FEWEST_SITES = 20, 10
# of the lowest road cell a stream can reach over the ground before the road, half a metre over the least dam searched for
LEAST_DAM = 2.5
# the way around is searched 3 cells to each side of a crossing
CELLS_BESIDE = 4
# another stream this close is measured in place of the site's
OWN_STREAM_CELLS = 4
STREAM_CELLS = 1000
SMALLEST_CATCHMENT = 1000
# from the stream cell in the middle of the road to each end of a culvert
CULVERT_REACH = 3

alps = gdal.Open(f"{work}/alps.tif")
dem = alps.ReadAsArray().astype(float)
transform, projection = alps.GetGeoTransform(), alps.GetProjection()
area = abs(gdal.Open(f"{work}/grass-area.tif").ReadAsArray())
area_by_geoplumb = gdal.Open(f"{work}/original-area.tif").ReadAsArray() / CELL**2
direction = abs(gdal.Open(f"{work}/grass-direction.tif").ReadAsArray()).astype(int)
rows, columns = dem.shape
# r.watershed numbers its directions counter clockwise from 1, north east
STEPS = {1: (-1, 1), 2: (-1, 0), 3: (-1, -1), 4: (0, -1), 5: (1, -1), 6: (1, 0), 7: (1, 1), 8: (0, 1)}


def below(cell):
    step = STEPS.get(int(direction[cell]))
    if step is None:
        return None
    row, column = cell[0] + step[0], cell[1] + step[1]
    return (row, column) if 0 <= row < rows and 0 <= column < columns else None


stream_cells = [tuple(cell) for cell in numpy.argwhere(area >= STREAM_CELLS).tolist()]
inflows = {}
for cell in stream_cells:
    receiver = below(cell)
    if receiver and area[receiver] >= STREAM_CELLS:
        inflows.setdefault(receiver, []).append(cell)


# a stream reaches from its first cell or a junction to the next junction
streams = []
for cell in stream_cells:
    if len(inflows.get(cell, [])) == 1:
        continue
    line = [cell]
    while (after := below(line[-1])) and area[after] >= STREAM_CELLS:
        line.append(after)
        if len(inflows.get(after, [])) != 1:
            break
    if len(line) > 1:
        streams.append(line)

stream_of = {}
for number, line in enumerate(streams):
    for cell in line:
        stream_of.setdefault(cell, set()).add(number)


def is_alone(path, reach):
    # no other stream near the path, so none of its cells is a junction either
    own = stream_of[path[0]]
    return len(own) == 1 and all(
        stream_of.get((row + down, column + right), own) == own
        for row, column in path
        for down in range(-reach, reach + 1)
        for right in range(-reach, reach + 1)
    )


def is_measured_alone(cell):
    # the largest area within a cell is that of the stream, also where geoplumb's stream takes another way over filled ground
    around = tuple(slice(place - 1, place + 2) for place in cell)
    return all(abs(of[around].max() / area[cell] - 1) <= 0.05 for of in (area, area_by_geoplumb))


def is_lowest_ground(path):
    # water leaves a line where the ground beside it is lower than the next cell of its bed
    beds = numpy.minimum.accumulate([dem[cell] for cell in path])
    return all(
        dem[row + down, column + right] >= beds[place + 1] or (row + down, column + right) in path
        for place, (row, column) in enumerate(path[:-1])
        for down in (-1, 0, 1)
        for right in (-1, 0, 1)
    )


def along_the_stream(cell, reach):
    path = [cell]
    for _ in range(reach):
        upper = inflows.get(path[0])
        lower = below(path[-1])
        if not upper or not lower:
            return None
        path = [max(upper, key=lambda other: area[other]), *path, lower]
    return path


def road_at(row, column, path, turned, downhill):
    first, last = path[0], path[-1]
    length = numpy.hypot(last[0] - first[0], last[1] - first[1])
    if length < 5:
        return None
    direction = math.atan2(last[0] - first[0], last[1] - first[1]) + math.radians(turned)
    along = (downhill * math.sin(direction), downhill * math.cos(direction))
    across = (-along[1], along[0])
    crest = lambda offset: dem[row, column] + ROAD_HEIGHT + GRADE * CELL * offset
    ends = []
    for side in (-1, 1):
        for reach in range(1, WIDEST + 1):
            offset = side * reach
            place = round(row + across[0] * offset), round(column + across[1] * offset)
            if not (0 <= place[0] < rows and 0 <= place[1] < columns):
                return None
            if dem[place] >= crest(offset):
                ends.append(offset)
                break
        else:
            return None
    if -ends[0] < NEAREST_SPILL or ends[1] - ends[0] > WIDEST:
        return None
    down, right = numpy.mgrid[0:rows, 0:columns]
    down, right = down - row, right - column
    offset = down * across[0] + right * across[1]
    is_road = (abs(down * along[0] + right * along[1]) <= 1.0) & (offset >= ends[0]) & (offset <= ends[1])
    raised = numpy.where(is_road, numpy.maximum(dem, crest(offset)), dem)
    if (raised - dem).max() > HIGHEST_OVER_GROUND:
        return None
    corners = [(row + across[0] * end, column + across[1] * end) for end in ends]
    return raised, corners


walled = dem.copy()
sites, road_lines, culverts = [], [], []
left_out = collections.Counter()
candidates = [cell for cell in stream_cells if area[cell] >= SMALLEST_CATCHMENT]
random = numpy.random.default_rng(draw)
random.shuffle(candidates)


def is_apart(row, column, others):
    margin = min(row, column, rows - 1 - row, columns - 1 - column)
    return margin >= SITE_SPACING and all(
        max(abs(row - other[0]), abs(column - other[1])) >= SITE_SPACING for other in others
    )


for row, column in candidates:
    if len(sites) == SITES:
        break
    if not is_apart(row, column, [(site["row"], site["column"]) for site in sites]):
        continue
    path = along_the_stream((row, column), CULVERT_REACH)
    if path is None or not is_alone(path, OWN_STREAM_CELLS):
        left_out["another stream or a junction is near"] += 1
        continue
    upper, lower = path[0], path[-1]
    if not is_measured_alone(lower):
        left_out["the area at the lower end is not the stream's"] += 1
        continue
    if not is_lowest_ground(path):
        left_out["lower ground is beside the stream"] += 1
        continue
    roads_here = []
    for turned in (0, 20, -20, 40, -40):
        for downhill in (1, -1):
            road = road_at(row, column, path, turned, downhill)
            if road is None:
                continue
            raised, _ = road
            is_raised = raised > dem
            if is_raised[upper] or is_raised[lower]:
                continue
            under_road = {tuple(cell) for cell in numpy.argwhere(is_raised & (area >= area[row, column] / 2)).tolist()}
            if under_road - set(path):
                left_out["a road crosses the stream twice"] += 1
                continue
            before = next(place for place, cell in enumerate(path) if is_raised[cell]) - 1
            beside = tuple(slice(place - CELLS_BESIDE, place + CELLS_BESIDE + 1) for place in (row, column))
            if raised[beside][is_raised[beside]].min() >= dem[path[before]] + LEAST_DAM:
                roads_here.append(road)
    if not roads_here:
        left_out["no road closes the valley as a dam"] += 1
        continue
    raised, corners = roads_here[0]
    walled = numpy.maximum(walled, raised)
    culverts.append([
        tuple(one + (other - one) * piece / 3 for one, other in zip(here, after))
        for here, after in zip(path, path[1:])
        for piece in range(3)
    ] + [lower])
    road_lines.append(corners)
    sites.append({"row": int(row), "column": int(column), "upper": [int(i) for i in upper], "lower": [int(i) for i in lower]})
print(f"left out: {dict(left_out)}")
if len(sites) < FEWEST_SITES:
    sys.exit(f"INCONCLUSIVE: {len(sites)} sites")

# roads this many cells apart along the stream, a gap of one or two cells between their feet
ROAD_SPACING = 4
# with a dam half a metre or more over the least one searched for
CLEAR_DAMS = 20
HALF_LENGTH = 6
down, right = numpy.mgrid[0:rows, 0:columns]

# each stream cut to its lowest cell so far, so that it rises at a road only
falling = dem.copy()
is_cut = True
while is_cut:
    is_cut = False
    for line in streams:
        places = tuple(numpy.array(line).T)
        lowest = numpy.minimum.accumulate(falling[places])
        is_cut |= bool((lowest < falling[places]).any())
        falling[places] = lowest


def embankment(path, place, crest, first=-1.0, last=1.0):
    # cells between two distances along the stream, and the line in the middle between them
    row, column = path[place]
    before, after = path[place - 2], path[place + 2]
    length = numpy.hypot(after[0] - before[0], after[1] - before[1])
    along = ((after[0] - before[0]) / length, (after[1] - before[1]) / length)
    distance = (down - row) * along[0] + (right - column) * along[1]
    offset = (right - column) * along[0] - (down - row) * along[1]
    cells = (distance >= first) & (distance <= last) & (abs(offset) <= HALF_LENGTH)
    middle = (first + last) / 2
    corners = [
        (row + along[0] * middle - along[1] * end, column + along[1] * middle + along[0] * end)
        for end in (-HALF_LENGTH, HALF_LENGTH)
    ]
    return cells, crest, corners


def close_roads(path, case):
    ground = [falling[cell] for cell in path]
    if case == "shared":
        # a road and a railway 1 m higher beside it on one embankment
        crest = ground[3] + ROAD_HEIGHT
        return [embankment(path, 6, crest, -2.0, 0.0), embankment(path, 6, crest + 1.0, 0.01, 2.0)]
    places = [4 + ROAD_SPACING * road for road in range({"two": 2, "three": 3}[case])]
    return [embankment(path, place, ground[place] + ROAD_HEIGHT) for place in places]


rasters, lines_of = {"roads": walled}, {"culverts": culverts, "streams": streams, "roads": road_lines}
for case in ("two", "three", "shared"):
    raster, lines, expected, chosen = falling.copy(), [], [], []
    clear_dams = lambda: sum(dam is not None and dam >= LEAST_DAM for dam in expected)
    for cell in candidates:
        if clear_dams() >= CLEAR_DAMS:
            break
        if not is_apart(*cell, chosen):
            continue
        path = [cell]
        while len(path) < 16 and (after := below(path[-1])):
            path.append(after)
        if len(path) < 16 or len(stream_of[cell]) != 1 or not is_alone(path, HALF_LENGTH + 2):
            continue
        made = close_roads(path, case)
        under = sum(cells.astype(int) for cells, _, _ in made)
        covered = [under[cell] > 0 for cell in path]
        first_places = [min(place for place, cell in enumerate(path) if cells[cell]) for cells, _, _ in made]
        # half of 60 m and two cells are read before a road, so its embankment is not longer than that on the stream
        longest = max(sum(bool(cells[cell]) for cell in path) for cells, _, _ in made)
        if longest > 3 or under.max() > 1 or (case != "shared" and not all(not covered[first - 1] for first in first_places)):
            continue
        for road, (cells, crest, corners) in enumerate(made):
            raster[cells] = numpy.maximum(raster[cells], crest)
            lines.append(corners)
            under_road = [place for place, cell in enumerate(path) if cells[cell]]
            before = path[first_places[0] - 1] if case == "shared" else path[under_road[0] - 1]
            is_in_the_other = case == "shared" and road == 0
            dam = max(raster[path[place]] for place in under_road) - falling[before]
            expected.append(None if is_in_the_other else float(dam))
        chosen.append(cell)
    if clear_dams() < CLEAR_DAMS:
        sys.exit(f"INCONCLUSIVE: {clear_dams()} dams at {len(chosen)} sites for {case} roads")
    rasters[case], lines_of[case] = raster, lines
    json.dump(expected, open(f"{work}/{case}-expected.json", "w"))

for name, values in rasters.items():
    written = gdal.GetDriverByName("MEM").Create("", columns, rows, 1, gdal.GDT_Float32)
    written.SetGeoTransform(transform)
    written.SetProjection(projection)
    written.GetRasterBand(1).WriteArray(values)
    gdal.GetDriverByName("COG").CreateCopy(f"{work}/{name}.tif", written, options=["COMPRESS=DEFLATE", "OVERVIEWS=NONE"])
json.dump(sites, open(f"{work}/sites.json", "w"))

wgs84, utm = osr.SpatialReference(), osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
utm.ImportFromEPSG(32632)
to_degrees = osr.CoordinateTransformation(utm, wgs84)
for name, lines in lines_of.items():
    placed = [
        [(transform[0] + CELL * (column + 0.5), transform[3] - CELL * (row + 0.5)) for row, column in line]
        for line in lines
    ]
    features = [
        {
            "type": "Feature",
            "properties": {"number": number},
            "geometry": {
                "type": "LineString",
                "coordinates": [to_degrees.TransformPoint(x, y)[:2] for x, y in line],
            },
        }
        for number, line in enumerate(placed)
    ]
    json.dump({"type": "FeatureCollection", "features": features}, open(f"{work}/{name}.geojson", "w"))
    with open(f"{work}/{name}.txt", "w") as text:
        for line in placed:
            text.write(f"L {len(line)}\n" + "".join(f" {x!r} {y!r}\n" for x, y in line))
    json.dump(placed, open(f"{work}/{name}-utm.json", "w"))
print(f"{len(sites)} roads, {len(streams)} streams, {sum(map(len, streams))} stream cells")
