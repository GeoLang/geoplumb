# usage: whitebox_burn.py <work directory of carve-lines.sh>
# BurnStreamsAtRoads and FillBurn of WhiteboxTools 2.4.0 rewritten in python from their rust source, since the program
# is not in the container. writes whitebox-at-roads.tif and whitebox-fill-burn.tif
#
# The MIT License (MIT)
#
# Copyright (c) 2017-2021 John Lindsay
#
# Permission is hereby granted, free of charge, to any person obtaining a copy
# of this software and associated documentation files (the "Software"), to deal
# in the Software without restriction, including without limitation the rights
# to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
# copies of the Software, and to permit persons to whom the Software is
# furnished to do so, subject to the following conditions:
#
# The above copyright notice and this permission notice shall be included in all
# copies or substantial portions of the Software.
#
# THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
# IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
# FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
# AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
# LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
# OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
# SOFTWARE.
import heapq
import json
import math
import sys

from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
CELL = 30.0
# the walk along the stream is less than half of this on each side, 4 cells
ROAD_WIDTH = 300.0
AROUND = [(-1, 1), (0, 1), (1, 1), (1, 0), (1, -1), (0, -1), (-1, -1), (-1, 0)]

roads = gdal.Open(f"{work}/roads.tif")
transform = roads.GetGeoTransform()
heights = roads.ReadAsArray().astype(float)
rows, columns = heights.shape


def cell_of(x, y):
    return math.floor((transform[3] - y) / CELL), math.floor((x - transform[0]) / CELL)


def between(value, one, other):
    return min(one, other) <= value <= max(one, other)


def cells_of(line):
    # the ends, then the crossings with the middle line of each row and of each column
    yield cell_of(*line[0])
    yield cell_of(*line[-1])
    top, left = cell_of(min(x for x, _ in line), max(y for _, y in line))
    bottom, right = cell_of(max(x for x, _ in line), min(y for _, y in line))
    sides = list(zip(line, line[1:]))
    for row in range(top, bottom + 1):
        y = transform[3] - CELL * (row + 0.5)
        for (x1, y1), (x2, y2) in sides:
            if y1 != y2 and between(y, y1, y2):
                yield row, cell_of(x1 + (y - y1) / (y2 - y1) * (x2 - x1), y)[1]
    for column in range(left, right + 1):
        x = transform[0] + CELL * (column + 0.5)
        for (x1, y1), (x2, y2) in sides:
            if x1 != x2 and between(x, x1, x2):
                yield cell_of(x, y1 + (x - x1) / (x2 - x1) * (y2 - y1))[0], column


def read_lines(name):
    return json.load(open(f"{work}/{name}-utm.json"))


def write(name, values):
    written = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", columns, rows, 1, gdal.GDT_Float64)
    written.SetGeoTransform(transform)
    written.SetProjection(roads.GetProjection())
    written.GetRasterBand(1).WriteArray(values)


def burn_streams_at_roads():
    lowered = heights.copy()
    # 1 stream, 2 road, 3 stream within reach of a road, 4 crossing
    kinds = {cell: 1 for line in read_lines("streams") for cell in cells_of(line)}
    reach = math.ceil(ROAD_WIDTH / CELL) // 2
    crossings = []

    def near(cell, step):
        return cell[0] + AROUND[step][0], cell[1] + AROUND[step][1]

    for line in read_lines("roads"):
        for cell in cells_of(line):
            kind = kinds.get(cell, 0)
            if kind == 1:
                crossings.append(cell)
                kinds[cell] = 4
            elif kind == 0:
                kinds[cell] = 2
                # a diagonal road and a diagonal stream can cross without a common cell
                for corner in (0, 2, 4):
                    beside = (corner - 1) % 8, (corner + 1) % 8
                    if kinds.get(near(cell, corner)) == 2 and all(kinds.get(near(cell, step)) == 1 for step in beside):
                        crossings.append(cell)
                        kinds[cell] = 4
    for cell in crossings:
        if any(kinds.get(near(cell, step)) == 4 for step in range(8)):
            kinds[cell] = 1

    def walk(crossing, from_kind, to_kind, visit):
        for step in range(8):
            if kinds.get(near(crossing, step)) != from_kind:
                continue
            stack = [(near(crossing, step), 1)]
            while stack:
                cell, distance = stack.pop()
                visit(cell)
                if distance + 1 < reach:
                    for further in range(8):
                        after = near(cell, further)
                        if kinds.get(after) == from_kind:
                            kinds[after] = to_kind
                            stack.append((after, distance + 1))

    for crossing in crossings:
        if kinds[crossing] != 4:
            continue
        lowest = [heights.max()]

        def find_lowest(cell):
            lowest[0] = min(lowest[0], lowered[cell])

        def lower(cell):
            lowered[cell] = min(lowered[cell], lowest[0])

        walk(crossing, 1, 3, find_lowest)
        lowered[crossing] = lowest[0]
        walk(crossing, 3, 1, lower)
    write("whitebox-at-roads", lowered)


def thinned(cells):
    patterns = [
        ([6, 7, 0], [4, 3, 2]), ([7, 0, 1], [3, 5]), ([0, 1, 2], [4, 5, 6]), ([1, 2, 3], [5, 7]),
        ([2, 3, 4], [6, 7, 0]), ([3, 4, 5], [7, 1]), ([4, 5, 6], [0, 1, 2]), ([5, 6, 7], [1, 3]),
    ]
    did_something = True
    while did_something:
        did_something = False
        for empty, full in patterns:
            for row, column in sorted(cells):
                around = [(row + down, column + right) in cells for down, right in AROUND]
                if not any(around[step] for step in empty) and all(around[step] for step in full):
                    cells.remove((row, column))
                    did_something = True
    return cells


def fill_burn():
    streams = thinned({cell for line in read_lines("streams") for cell in cells_of(line)})
    burned = heights.copy()
    for cell in streams:
        burned[cell] -= 10000.0
    step_up = 10.0 ** (len(str(int(heights.max()))) - 12)
    filled = burned.ravel().tolist()
    is_queued = bytearray(rows * columns)
    queue = []
    for index in range(rows * columns):
        row, column = divmod(index, columns)
        if row in (0, rows - 1) or column in (0, columns - 1):
            is_queued[index] = 1
            queue.append((filled[index], index))
    heapq.heapify(queue)
    while queue:
        height, index = heapq.heappop(queue)
        row, column = divmod(index, columns)
        for down, right in AROUND:
            if not (0 <= row + down < rows and 0 <= column + right < columns):
                continue
            other = index + down * columns + right
            if not is_queued[other]:
                is_queued[other] = 1
                filled[other] = max(filled[other], height + step_up)
                heapq.heappush(queue, (filled[other], other))
    lift = min(heights[cell] - filled[cell[0] * columns + cell[1]] for cell in streams) - 1.0
    for row, column in streams:
        filled[row * columns + column] += lift
    burned.ravel()[:] = filled
    write("whitebox-fill-burn", burned)


burn_streams_at_roads()
fill_burn()
