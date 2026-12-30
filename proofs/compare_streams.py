# usage: compare_streams.py points|rasters|compare <work directory of streams.sh>
import csv
import sys

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
osr.UseExceptions()
step, work = sys.argv[1:]
SIDE, CELL = 1000, 30.0
WEST, NORTH = 360000.0, 5170020.0
RAINDROPS = 12

# grass prints lengths with 6 decimals
LENGTH_METRES = 0.001
# grass has float32 heights, 0.0002 m apart at 3000 m
FALL_METRES = 0.001
# r.stream.extract crosses depressions by another rule than geoplumb
STREAM_AGREEMENT = 0.90
# streams near the threshold are in one network and not in the other
PIECES = 0.10
TOTAL_LENGTH = 0.05
# a junction that moves up or down a valley gives its slopes to another piece in r.watershed
BASIN_AGREEMENT = 0.80
# r.drain can take the other one of two neighbours with the same slope
SAME_DROPS = RAINDROPS - 1
failures = []


def check(name, passed, measured):
    print(f"RESULT {name}: {measured} {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(name)


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray()


def write(name, cells, kind):
    grid = gdal.Open(f"{work}/dem.tif")
    written = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", SIDE, SIDE, 1, kind)
    written.SetGeoTransform(grid.GetGeoTransform())
    written.SetProjection(grid.GetProjection())
    if kind == gdal.GDT_Int32:
        written.GetRasterBand(1).SetNoDataValue(0)
    written.GetRasterBand(1).WriteArray(cells)


def features(name):
    opened = ogr.Open(f"{work}/{name}.gpkg")
    for feature in opened.GetLayer(0):
        yield feature.GetFID(), feature.items(), feature.GetGeometryRef().Clone()


def cells_of(points):
    # a pull in parts leaves a point where a line crosses from one to the next, which is no cell centre
    points = numpy.array(points)
    columns, rows = (points[:, 0] - WEST) / CELL - 0.5, (NORTH - points[:, 1]) / CELL - 0.5
    offset = numpy.maximum(abs(columns - columns.round()), abs(rows - rows.round()))
    is_centre = offset < 1e-6
    return numpy.column_stack([rows.round(), columns.round()]).astype(int)[is_centre], int((~is_centre).sum())


def line_cells(name):
    lines, seams = {}, 0
    for number, properties, geometry in features(name):
        assert geometry.GetGeometryName() == "LINESTRING", geometry.GetGeometryName()
        cells, seam_points = cells_of([point[:2] for point in geometry.GetPoints()])
        seams += seam_points
        lines[number] = (properties, cells)
    return lines, seams


ESRI_STEPS = {1: (0, 1), 2: (1, 1), 4: (1, 0), 8: (1, -1), 16: (0, -1), 32: (-1, -1), 64: (-1, 0), 128: (-1, 1)}


def follow_directions(cells, directions):
    steps = numpy.diff(cells, axis=0)
    codes = directions[cells[:-1, 0], cells[:-1, 1]]
    return all(ESRI_STEPS.get(int(code)) == tuple(step) for code, step in zip(codes, steps))


def within_one_cell(mask):
    padded = numpy.pad(mask, 1)
    return numpy.logical_or.reduce([padded[r : r + SIDE, c : c + SIDE] for r in range(3) for c in range(3)])


def table(name):
    with open(f"{work}/{name}.csv") as file:
        return {int(row["stream"]): row for row in csv.DictReader(file)}


if step == "points":
    wgs84, utm = osr.SpatialReference(), osr.SpatialReference()
    wgs84.ImportFromEPSG(4326)
    wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    utm.ImportFromEPSG(32632)
    to_degrees = osr.CoordinateTransformation(utm, wgs84)
    random = numpy.random.default_rng(11)
    with open(f"{work}/points.txt", "w") as file:
        for number in range(1, RAINDROPS + 1):
            row, column = random.integers(100, SIDE - 100, 2)
            x, y = WEST + (column + 0.5) * CELL, NORTH - (row + 0.5) * CELL
            longitude, latitude, _ = to_degrees.TransformPoint(float(x), float(y))
            file.write(f"{number} {longitude!r} {latitude!r} {x} {y}\n")
    sys.exit()

directions = read("flow_direction").astype(int)
area = read("flow_accumulation")
lines, seams = line_cells("stream_lines")

if step == "rasters":
    # r.watershed counts 45 degree steps counterclockwise from 1 for north-east
    steps = numpy.zeros(directions.shape, numpy.int32)
    for ours, theirs in {1: 8, 2: 7, 4: 6, 8: 5, 16: 4, 32: 3, 64: 2, 128: 1}.items():
        steps[directions == ours] = theirs
    write("steps", steps, gdal.GDT_Int16)
    write("accumulation", area / CELL**2, gdal.GDT_Float64)
    ends = {tuple(cells[-1]) for _, cells in lines.values()}
    starts = {tuple(cells[0]) for _, cells in lines.values()}
    pieces = numpy.zeros(directions.shape, numpy.int32)
    for number, (_, cells) in lines.items():
        pieces[cells[:, 0], cells[:, 1]] = number
    for number, (_, cells) in lines.items():
        pieces[tuple(cells[0])] = number
    # where streams meet in the last cell before the edge no piece starts
    for cell in ends - starts:
        meeting = [cells for _, cells in lines.values() if tuple(cells[-1]) == cell]
        if len(meeting) > 1:
            pieces[cell] = 0
    write("pieces", pieces, gdal.GDT_Int32)
    sys.exit()

pieces = read("pieces")
heights = read("dem").astype(float)
is_stream = area >= 500000
on_lines = numpy.zeros_like(is_stream)
broken, apart, wrong_area = 0, 0, 0
for number, (properties, cells) in lines.items():
    on_lines[cells[:, 0], cells[:, 1]] = True
    broken += not follow_directions(cells, directions)
    downstream = properties["flows_into"]
    if downstream is not None:
        apart += tuple(cells[-1]) != tuple(lines[downstream][1][0])
    own = cells[pieces[cells[:, 0], cells[:, 1]] == number]
    wrong_area += properties["upstream_square_metres"] != area[tuple(own[-1])]
check("lines along flow_direction", broken == 0, f"{len(lines)} lines, {broken} leave the directions, {seams} points between cell centres")
check("shared points", apart == 0, f"{apart} lines end beside the first point of the next one")
check("upstream area against flow_accumulation", wrong_area == 0, f"{wrong_area} of {len(lines)} differ")
off_lines = is_stream & ~on_lines
alone = sum(directions[row, column] == 0 for row, column in zip(*numpy.nonzero(off_lines)))
check("cells of the lines", not (on_lines & ~is_stream).any() and off_lines.sum() == alone,
    f"{on_lines.sum()} of {is_stream.sum()} stream cells, {alone} streams start in their last cell")
strahler = read("stream_order")
wrong = sum((strahler[pieces == number] != properties["strahler_order"]).any() for number, (properties, _) in lines.items())
check("strahler order against stream_order", wrong == 0, f"{wrong} of {len(lines)} pieces differ")

ordered = table("ordered")
check("pieces of r.stream.order", ordered.keys() == lines.keys(), f"{len(ordered)} and {len(lines)}")
different = {"flows_into": 0, "strahler_order": 0, "shreve_order": 0, "horton_order": 0}
length_difference, fall_difference = 0.0, 0.0
for number in ordered.keys() & lines.keys():
    theirs, ours = ordered[number], lines[number][0]
    next_stream = int(theirs["next_stream"])
    different["flows_into"] += (next_stream if next_stream > 0 else None) != ours["flows_into"]
    for order in ("strahler", "shreve", "horton"):
        different[f"{order}_order"] += int(theirs[order]) != ours[f"{order}_order"]
    if ours["flows_into"] is not None:
        length_difference = max(length_difference, abs(float(theirs["length"]) - ours["length_metres"]))
        # elev_drop is 0 for a piece that ends higher than it starts, and out_drop is the step into the next piece
        fall = float(theirs["source_elev"]) - float(theirs["outlet_elev"]) + float(theirs["out_drop"])
        fall_difference = max(fall_difference, abs(fall - ours["fall_metres"]))
for name, count in different.items():
    check(f"{name} against r.stream.order", count == 0, f"{count} of {len(lines)} pieces differ")
check("length against r.stream.order", length_difference < LENGTH_METRES, f"largest difference {length_difference:.2e} m")
check("fall against r.stream.order", fall_difference < FALL_METRES, f"largest difference {fall_difference:.2e} m")
outlets = [number for number, (properties, _) in lines.items() if properties["flows_into"] is None]
last = [abs(float(ordered[number]["length"]) - lines[number][0]["length_metres"]) for number in outlets if number in ordered]
print(f"{len(outlets)} pieces flow into no other, r.stream.order's length of these differs by up to {max(last):.3f} m")
uphill = sum(properties["fall_metres"] < 0 for properties, _ in lines.values())
print(f"{uphill} pieces end higher than they start, through a cut")

basin_layer = gdal.OpenEx(f"{work}/stream_basins.gpkg")
name = basin_layer.GetLayer(0).GetName()
gdal.Rasterize(f"{work}/our_basins.tif", basin_layer, layers=[name], attribute="piece", outputType=gdal.GDT_Int32,
    outputBounds=(WEST, NORTH - SIDE * CELL, WEST + SIDE * CELL, NORTH), xRes=CELL, yRes=CELL)
our_basins = read("our_basins")
theirs = read("piece_basins")
check("basins against r.stream.basins", (our_basins == theirs).all(), f"{(our_basins != theirs).sum()} of {our_basins.size} cells differ, {(our_basins == 0).sum()} are in no basin")
basins = {number: (properties, geometry) for number, properties, geometry in features("stream_basins")}
check("a basin for each line", basins.keys() == lines.keys(), f"{len(basins)} basins")
inflow = dict.fromkeys(lines, 0.0)
for properties, _ in lines.values():
    if properties["flows_into"] is not None:
        inflow[properties["flows_into"]] += properties["upstream_square_metres"]
wrong = sum(basins[number][0]["square_metres"] + inflow[number] != properties["upstream_square_metres"] for number, (properties, _) in lines.items())
check("basin area and that of the tributaries", wrong == 0, f"{wrong} pieces where they are not the upstream area")
outline = max(abs(geometry.GetArea() - properties["square_metres"]) for properties, geometry in basins.values())
invalid = sum(not geometry.IsValid() for _, geometry in basins.values())
check("outlines", outline < 1 and invalid == 0, f"area within {outline:.1e} m2, {invalid} invalid")

own = read("own") > 0
of_ours = (on_lines & within_one_cell(own)).sum() / on_lines.sum()
of_theirs = (own & within_one_cell(on_lines)).sum() / own.sum()
check("cells against r.stream.extract", min(of_ours, of_theirs) >= STREAM_AGREEMENT, f"{100 * of_ours:.1f} % of ours and {100 * of_theirs:.1f} % of theirs within one cell")
own_ordered = table("own_ordered")
check("pieces against r.stream.extract", abs(len(own_ordered) / len(lines) - 1) < PIECES, f"{len(lines)} and {len(own_ordered)}")
our_length = sum(properties["length_metres"] for properties, _ in lines.values())
their_length = sum(float(row["length"]) for row in own_ordered.values())
check("total length against r.stream.extract", abs(their_length / our_length - 1) < TOTAL_LENGTH, f"{our_length / 1000:.1f} and {their_length / 1000:.1f} km")
split = table("split_ordered")
print(f"r.stream.extract with its default, flow split over all lower neighbours: {len(split)} pieces, {sum(float(row['length']) for row in split.values()) / 1000:.1f} km")
# r.stream.extract has an order 5: two springs near row 594, column 814 meet above the main stream there and one by one in it here
for order in ("strahler", "horton"):
    ours = numpy.bincount([properties[f"{order}_order"] for properties, _ in lines.values()])[1:]
    print(f"pieces by {order} order: ours {ours.tolist()}, r.stream.extract {numpy.bincount([int(row[order]) for row in own_ordered.values()])[1:].tolist()}")

watershed = read("basins")
both = (our_basins > 0) & (watershed > 0)
pairs, counts = numpy.unique(numpy.column_stack([our_basins[both], watershed[both]]), axis=0, return_counts=True)
best_theirs, best_ours = {}, {}
for (ours, other), count in zip(pairs.tolist(), counts.tolist()):
    best_theirs[ours] = max(best_theirs.get(ours, (0, 0)), (count, other))
    best_ours[other] = max(best_ours.get(other, (0, 0)), (count, ours))
common = sum(count for ours, (count, other) in best_theirs.items() if best_ours[other][1] == ours)
matched = sum(best_ours[other][1] == ours for ours, (_, other) in best_theirs.items())
check("basins against r.watershed", common / both.sum() >= BASIN_AGREEMENT,
    f"{100 * common / both.sum():.1f} % of the cells are in the same basin, {matched} of {len(basins)} have a partner, r.watershed has {watershed.max() // 2} numbers and {numpy.unique(watershed[watershed > 0]).size} basins")


def grass_path(name):
    cells = numpy.loadtxt(f"{work}/{name}.csv", delimiter=",", ndmin=2)
    return {(int((NORTH - y) // CELL), int((x - WEST) // CELL)) for x, y in cells[:, :2]}


def neighbours(cell):
    row, column = cell
    for down, right in ESRI_STEPS.values():
        if 0 <= row + down < SIDE and 0 <= column + right < SIDE:
            yield (row + down, column + right), numpy.hypot(down, right)


def steepest_descent(ground, start, crosses_flats):
    path = [start]
    while True:
        lower = [((ground[path[-1]] - ground[other]) / distance, other) for other, distance in neighbours(path[-1]) if ground[other] < ground[path[-1]]]
        level = [other for other, _ in neighbours(path[-1]) if ground[other] == ground[path[-1]] and other not in path]
        if not lower and crosses_flats:
            lower = [(1, other) for other in level if any(ground[further] < ground[other] for further, _ in neighbours(other))]
        if not lower:
            return path
        path.append(max(lower, key=lambda step: step[0])[1])


# r.drain first raises each hollow of one cell to its lowest neighbour and walks on from there
raised = heights.copy()
around = numpy.min([numpy.roll(heights, step, (0, 1))[1:-1, 1:-1] for step in ESRI_STEPS.values()], axis=0)
raised[1:-1, 1:-1] = numpy.maximum(heights[1:-1, 1:-1], around)
same_edge, same_hollow, same_drain, along_watershed = 0, 0, 0, []
for number in range(1, RAINDROPS + 1):
    for end, name in (("edge", "edge"), ("first_hollow", "drain")):
        (properties, cells), = line_cells(f"drop-{number}-{end}")[0].values()
        ours, theirs = set(map(tuple, cells)), grass_path(f"{name}{number}")
        straight = (numpy.diff(cells, axis=0) == 0).any(axis=1)
        length = CELL * (straight.sum() + (~straight).sum() * numpy.sqrt(2))
        fall = heights[tuple(cells[0])] - heights[tuple(cells[-1])]
        right = abs(properties["length_metres"] - length) < 1e-6 and abs(properties["fall_metres"] - fall) < 1e-6
        if end == "edge":
            on_edge = not {0, SIDE - 1}.isdisjoint(cells[-1])
            same_edge += ours == theirs and right and on_edge and properties["ends"] == "edge"
            watershed_path = numpy.zeros_like(on_lines)
            watershed_path[tuple(numpy.array(sorted(grass_path(f"watershed{number}"))).T)] = True
            along_watershed.append(within_one_cell(watershed_path)[cells[:, 0], cells[:, 1]].mean())
            edge_length = length
        else:
            start = tuple(cells[0].tolist())
            same_hollow += list(map(tuple, cells.tolist())) == steepest_descent(heights, start, False) and right
            same_drain += theirs == set(steepest_descent(raised, start, True))
            only = f", {len(ours - theirs)} cells only ours, {len(theirs - ours)} only r.drain" if ours != theirs else ""
            print(f"drop {number}: {edge_length:.0f} m to the edge, {length:.0f} m to a {properties['ends']}{only}")
check("raindrops against r.path on the same directions", same_edge == RAINDROPS, f"{same_edge} of {RAINDROPS} have the same cells, length and fall")
check("raindrops to the first hollow against numpy", same_hollow == RAINDROPS, f"{same_hollow} of {RAINDROPS} have the same cells, length and fall")
check("r.drain against the same descent after it raised the hollows of one cell", same_drain >= SAME_DROPS, f"{same_drain} of {RAINDROPS} have the same cells")
print(f"share of the path within a cell of the one along r.watershed's directions: median {numpy.median(along_watershed):.3f}, lowest {min(along_watershed):.3f}")
if failures:
    print(f"PROOF FAIL: {', '.join(failures)}")
    sys.exit(1)
print("PROOF PASS")
