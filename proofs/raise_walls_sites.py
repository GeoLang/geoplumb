# usage: raise_walls_sites.py <candidates or sites> <work directory of raise-walls.sh>
# candidates: dikes across valleys and rings around stream cells of alps.tif, and the walls that test them
# sites: the candidates whose test wall holds the water, with their lines, the geoplumb layers and the dikes over the
# cells of gdal_rasterize
import json
import sys

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
ogr.UseExceptions()
osr.UseExceptions()
step, work = sys.argv[1:]
CELL, WEST, NORTH = 30.0, 360000.0, 5170020.0
BOUNDS = "[360000.0, 5140020.0, 390000.0, 5170020.0]"
WATER_OVER_STREAM, CREST_OVER_WATER = 8.0, 1.0
WIDEST = 60
DIKE_CATCHMENT, DIKE_CANDIDATES, DIKES = 20000, 40, 12
# half of the gap at the stream, in cells
HALF_GAP = 2.0
FEWEST_CELLS_BEHIND = 30
RING_CATCHMENT, RING_CANDIDATES, RINGS = 800, 300, 20
RING_RADIUS, RING_HEIGHT, TEST_RING_HEIGHT = 5.0, 25.0, 22.0
RING_CORNERS = 24
DIKE_SPACING, RING_SPACING = 40, 24

alps = gdal.Open(f"{work}/alps.tif")
dem = alps.ReadAsArray().astype(float)
rows, columns = dem.shape
down, right = numpy.mgrid[0:rows, 0:columns]
wgs84, utm = osr.SpatialReference(), osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
utm.ImportFromEPSG(32632)
to_degrees = osr.CoordinateTransformation(utm, wgs84)


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)


def write(name, heights):
    raster = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", columns, rows, 1, gdal.GDT_Float64)
    raster.SetGeoTransform(alps.GetGeoTransform())
    raster.SetProjection(alps.GetProjection())
    raster.GetRasterBand(1).WriteArray(heights)


def place(point):
    row, column = point
    return float(WEST + CELL * (column + 0.5)), float(NORTH - CELL * (row + 0.5))


def distance_to(line):
    nearest = numpy.full(dem.shape, numpy.inf)
    for (row, column), (next_row, next_column) in zip(line, line[1:]):
        rise, run = next_row - row, next_column - column
        along = ((down - row) * rise + (right - column) * run) / (rise**2 + run**2)
        along = along.clip(0, 1)
        nearest = numpy.minimum(nearest, numpy.hypot(down - row - along * rise, right - column - along * run))
    return nearest


def burned(lines, all_touched):
    mask = gdal.GetDriverByName("MEM").Create("", columns, rows, 1, gdal.GDT_Byte)
    mask.SetGeoTransform(alps.GetGeoTransform())
    mask.SetProjection(alps.GetProjection())
    shapes = ogr.GetDriverByName("Memory").CreateDataSource("lines")
    layer = shapes.CreateLayer("lines", utm, ogr.wkbLineString)
    for line in lines:
        shape = ogr.Geometry(ogr.wkbLineString)
        for point in line:
            shape.AddPoint_2D(*place(point))
        feature = ogr.Feature(layer.GetLayerDefn())
        feature.SetGeometry(shape)
        layer.CreateFeature(feature)
    gdal.RasterizeLayer(mask, [1], layer, burn_values=[1], options=["ALL_TOUCHED=TRUE"] if all_touched else [])
    return mask.ReadAsArray() > 0


def candidates():
    area = abs(read("alps-area"))
    direction = abs(read("alps-direction")).astype(int)
    # r.watershed numbers its directions counter clockwise from 1, north east
    steps = {1: (-1, 1), 2: (-1, 0), 3: (-1, -1), 4: (0, -1), 5: (1, -1), 6: (1, 0), 7: (1, 1), 8: (0, 1)}

    def downstream(cell, count):
        for _ in range(count):
            step = steps.get(int(direction[cell]))
            if step is None:
                return None
            cell = cell[0] + step[0], cell[1] + step[1]
            if not (0 <= cell[0] < rows and 0 <= cell[1] < columns):
                return None
        return cell

    def picked(catchment, count, spacing, make):
        cells = [tuple(cell) for cell in numpy.argwhere(area >= catchment).tolist()]
        numpy.random.default_rng(11).shuffle(cells)
        found = []
        is_free = numpy.zeros(dem.shape, bool)
        is_free[spacing:-spacing, spacing:-spacing] = True
        for row, column in cells:
            if len(found) == count or not is_free[row, column]:
                continue
            made = make((row, column))
            if made:
                found.append({"row": row, "column": column, **made})
                is_free[row - spacing + 1 : row + spacing, column - spacing + 1 : column + spacing] = False
        return found

    def dike(cell):
        lower = downstream(cell, 6)
        if lower is None:
            return None
        fall = lower[0] - cell[0], lower[1] - cell[1]
        length = numpy.hypot(*fall)
        if length < 4:
            return None
        across = -fall[1] / length, fall[0] / length
        water = round(float(dem[cell]) + WATER_OVER_STREAM, 2)
        ends = []
        for side in (-1, 1):
            for offset in range(1, WIDEST):
                row, column = (cell[axis] + side * offset * across[axis] for axis in (0, 1))
                if not (0 <= round(row) < rows and 0 <= round(column) < columns):
                    return None
                if dem[round(row), round(column)] >= water + CREST_OVER_WATER + 1:
                    ends.append((row + side * across[0], column + side * across[1]))
                    break
            else:
                return None
        if dem[lower] >= water:
            return None
        return {"water": water, "crest": round(water + CREST_OVER_WATER, 2), "seed": lower, "line": ends, "across": across}

    def ring(cell):
        angles = 2 * numpy.pi * numpy.arange(RING_CORNERS + 1) / RING_CORNERS
        line = [(cell[0] + RING_RADIUS * numpy.sin(angle), cell[1] + RING_RADIUS * numpy.cos(angle)) for angle in angles]
        return {"line": [*line[:-1], line[0]]}

    dikes, rings = picked(DIKE_CATCHMENT, DIKE_CANDIDATES, DIKE_SPACING, dike), picked(RING_CATCHMENT, RING_CANDIDATES, RING_SPACING, ring)
    with open(f"{work}/sites.txt", "w") as text:
        for number, site in enumerate(dikes):
            write(f"thick-dike-{number}", numpy.where(distance_to(site["line"]) <= 2.5, numpy.maximum(dem, site["crest"]), dem))
            text.write("%d %r %r %r\n" % (number, site["water"], *place(site["seed"])))
    is_wall = burned([ring["line"] for ring in rings], all_touched=True)
    write("test-rings", numpy.where(is_wall, dem + TEST_RING_HEIGHT, dem))
    json.dump({"dikes": dikes, "rings": rings}, open(f"{work}/candidates.json", "w"))
    print(f"{len(dikes)} candidates for dikes, {len(rings)} for rings")


def inside(ring):
    return numpy.hypot(down - ring["row"], right - ring["column"]) <= RING_RADIUS - 2


def geojson(name, lines):
    points = lambda line: [to_degrees.TransformPoint(*place(point))[:2] for point in line]
    features = [
        {"type": "Feature", "properties": {}, "geometry": {"type": "LineString", "coordinates": points(line)}}
        for line in lines
    ]
    json.dump({"type": "FeatureCollection", "features": features}, open(f"{work}/{name}.geojson", "w"))


def sites():
    found = json.load(open(f"{work}/candidates.json"))
    dikes = []
    for number, site in enumerate(found["dikes"]):
        behind = (read(f"alps-{number}-lake") > 0) & ~(read(f"thick-dike-{number}-lake") > 0)
        behind &= distance_to(site["line"]) > 2.5
        if behind.sum() >= FEWEST_CELLS_BEHIND and len(dikes) < DIKES:
            dikes.append({**site, "number": number})
            numpy.save(f"{work}/behind-{number}.npy", behind)
    before, after = abs(read("alps-area")), abs(read("test-rings-area"))
    rings = []
    for ring in found["rings"]:
        cells = inside(ring)
        if before[cells].max() >= 10 * numpy.pi * RING_RADIUS**2 and after[cells].max() <= cells.sum() and len(rings) < RINGS:
            rings.append(ring)

    layers = []

    def layer(name, op, *lines):
        layers.append((name, f"""[[layer]]
name = "{name}"
source = {{ kind = "cog", path = "{work}/alps.tif" }}
gray = {{ min = 0.0, max = 1.0 }}
work_area = {{ crs = "EPSG:32632", region = {BOUNDS}, resolution = 30.0 }}
""" + "".join(lines) + op))

    def walls(lines, top, base, width=1.0):
        return f"""[[layer.op]]
kind = "raise_walls"
lines = "{work}/{lines}.geojson"
top_metres = {top!r}
top_measured_from = "{base}"
least_width_metres = {width}
"""

    for site in dikes:
        number, ends, across = site["number"], site["line"], site["across"]
        beside = [
            [(end[0], end[1]), (site["row"] + side * HALF_GAP * across[0], site["column"] + side * HALF_GAP * across[1])]
            for side, end in zip((-1, 1), ends)
        ]
        geojson(f"dike-{number}", [ends])
        write(f"gdal-{number}", numpy.where(burned([ends], all_touched=False), numpy.maximum(dem, site["crest"]), dem))
        geojson(f"gap-{number}", beside)
        longitude, latitude, _ = to_degrees.TransformPoint(*place(site["seed"]))
        flood = f"""[[layer.op]]
kind = "flood_depth"
water_level = {site["water"]!r}
starting_points = [[{longitude!r}, {latitude!r}]]
"""
        crest = site["crest"]
        layer(f"open-{number}-flood", flood)
        for name in ("dike", "gap"):
            layer(f"{name}-{number}", "", walls(f"{name}-{number}", crest, "sea_level"))
            layer(f"{name}-{number}-flood", flood, walls(f"{name}-{number}", crest, "sea_level"))
        layer(f"wide-{number}", "", walls(f"dike-{number}", crest, "sea_level", 90.0))
    geojson("rings", [ring["line"] for ring in rings])
    ring_walls = walls("rings", RING_HEIGHT, "ground")
    layer("rings", "", ring_walls)
    geojson("all-rings", [ring["line"] for ring in found["rings"]])
    layer("all-rings", "", walls("all-rings", RING_HEIGHT, "ground"))
    for name, before_flow in (("open", ""), ("rings", ring_walls)):
        for routing in ("fill", "breach"):
            flow = f'[[layer.op]]\nkind = "flow_accumulation"\ndepressions = "{routing}"\n'
            layer(f"{name}-{routing}-flow", flow, before_flow)
    open(f"{work}/layers.toml", "w").write("\n".join(text for _, text in layers))
    open(f"{work}/layers.txt", "w").write("".join(f"{name}\n" for name, _ in layers))
    with open(f"{work}/sites.txt", "w") as text:
        for site in dikes:
            text.write("%d %r %r %r\n" % (site["number"], site["water"], *place(site["seed"])))
    json.dump({"dikes": dikes, "rings": rings, "all_rings": found["rings"]}, open(f"{work}/picked.json", "w"))
    print(f"{len(dikes)} dikes and {len(rings)} rings whose test wall holds the water, {len(layers)} layers")


if __name__ == "__main__":
    {"candidates": candidates, "sites": sites}[step]()
