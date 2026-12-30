import json
import math
import sys

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
step, work = sys.argv[1:3]
CELL = 30.0
WEST, SOUTH, EAST, NORTH = 360000, 5140020, 390000, 5170020
FEET_PER_METRE = 1 / 0.3048
CHAIN_METRES = 66 * 0.3048

# the weather of the facets and the alps: fine dead fuel, wind at the flames, and one moisture for all living fuel
DEAD, LIVING, WIND_FROM = 7, 90, 245
# r.ros reads whole feet a minute
VELOCITY = 766
WIND_KMH = VELOCITY * 0.3048 * 60 / 1000
FUEL_OF_COVER = {10: 8, 20: 5, 30: 1, 40: 3, 60: 6}
EXERCISES = [
    # fuel model, moisture, miles an hour, slope in percent and the chains an hour printed, page 57 and page 58
    ("exercise 10", 3, 2, 3, 5, 96.6, 0.05),
    ("exercise 11", 3, 5, 3, 5, 68.8, 0.05),
    ("exercise 12", 3, 10, 3, 5, 49.1, 0.05),
    ("exercise 14", 1, 3, 5, 0, 119, 0.5),
]
# table 7 of albini 1976, int-gtr-30: surface to volume and load in pounds per square foot of the dead and the living
# fuel, depth in feet and the moisture of extinction
FUEL = {
    1: ([(3500, 0.034)], [], 1.0, 0.12),
    3: ([(1500, 0.138)], [], 2.5, 0.25),
    5: ([(2000, 0.046), (109, 0.023)], [(1500, 0.092)], 2.0, 0.20),
    6: ([(1750, 0.069), (109, 0.115), (30, 0.092)], [], 2.5, 0.25),
    8: ([(2000, 0.069), (109, 0.046), (30, 0.115)], [], 0.2, 0.30),
}
SLOPES, ASPECTS = [0, 3, 10, 18, 27, 40], [0, 35, 90, 160, 225, 310]
FACET = 5
LEVEL_SIDE = 401
# r.spread reads whole cm/min and writes whole minutes, so its rates are a hundred times and its cells fifty
# thousand times as large, and its minutes five hundred times the real ones
RATE_SCALE, SPREAD_CELL = 100, CELL * 5e4
SPREAD_MINUTES = SPREAD_CELL / CELL / RATE_SCALE
START, DESTINATION = (372015, 5150025), (378015, 5158035)
# the patchwork is the middle of the map of fuel on level ground, with the start in it, and once more in cells cut 3 by 3
PATCH_FROM, PATCH_SIDE, PARTS = 250, 500, 3


def write(name, values, west, north, nodata, kind=gdal.GDT_Float64, cell=CELL):
    rows, columns = values.shape
    dataset = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", columns, rows, 1, kind)
    dataset.SetGeoTransform((west, cell, 0, north, 0, -cell))
    if cell != SPREAD_CELL:
        crs = osr.SpatialReference()
        crs.ImportFromEPSG(32632)
        dataset.SetProjection(crs.ExportToWkt())
    if nodata is not None:
        dataset.GetRasterBand(1).SetNoDataValue(nodata)
    dataset.GetRasterBand(1).WriteArray(values)


def read(name, band=1):
    dataset = gdal.Open(f"{work}/{name}.tif")
    values = dataset.GetRasterBand(band).ReadAsArray().astype(float)
    nodata = dataset.GetRasterBand(band).GetNoDataValue()
    if nodata is not None and not math.isnan(nodata):
        values[values == nodata] = numpy.nan
    return values


def lon_lat(x, y):
    utm, wgs84 = osr.SpatialReference(), osr.SpatialReference()
    utm.ImportFromEPSG(32632)
    wgs84.ImportFromEPSG(4326)
    wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    return list(osr.CoordinateTransformation(utm, wgs84).TransformPoint(float(x), float(y))[:2])


def prepare():
    layers, runs = [], []

    def layer(name, dem, fuel, op, size, further="", fuel_models=None, cell=CELL):
        west, north, columns, rows = size
        south, east = north - rows * cell, west + columns * cell
        table = ""
        if fuel_models:
            rows_of_table = ", ".join(f"{{ class = {c}, fuel_model = {m} }}" for c, m in fuel_models.items())
            table = f"fuel_models = [{rows_of_table}]\n"
        gray = "" if op == "fire_path" else "gray = { min = 0.0, max = 1.0 }\n"
        layers.append(
            f'[[layer]]\nname = "{name}"\nsource = {{ kind = "cog", path = "{work}/{dem}.tif" }}\n{gray}'
            f"work_area = {{ crs = \"EPSG:32632\", region = [{west}.0, {south}, {east}, {north}.0], resolution = {cell} }}\n"
            f'[[layer.op]]\nkind = "{op}"\nfuel = "{fuel}"\n{table}{further}\n'
        )
        suffix = "geojson" if op == "fire_path" else "tif"
        runs.append(f"{name} {west},{south},{east},{north} {cell} {suffix}")

    def fuel_layer(name):
        layers.append(
            f'[[layer]]\nname = "{name}"\ngray = {{ min = 0.0, max = 100.0 }}\n'
            f'source = {{ kind = "cog", path = "{work}/{name}.tif", value_kind = "categorical" }}\n'
        )

    def weather(dead, kmh, wind_from, living=LIVING):
        return (
            f"wind_kmh = {kmh}\nwind_from = {wind_from}\nwind_at_flames_percent = 100\ndead_moisture_percent = {dead}\n"
            f"grass_moisture_percent = {living}\nshrub_moisture_percent = {living}\n"
        )

    for name, model, moisture, miles, slope, _, _ in EXERCISES:
        name = name.replace(" ", "-")
        rows, columns = numpy.indices((9, 9))
        write(f"{name}-dem", columns * CELL * slope / 100, WEST, NORTH, None)
        write(f"{name}-fuel", numpy.full((9, 9), model), WEST, NORTH, None, gdal.GDT_Byte)
        fuel_layer(f"{name}-fuel")
        # the wind blows up the slope, to the east
        layer(name, f"{name}-dem", f"{name}-fuel", "fire_spread_rate", (WEST, NORTH, 9, 9), weather(moisture, miles * 1.609344, 270))

    # a facet of five by five cells for each fuel model, slope and aspect, and the middle cells of each are compared
    models = range(1, 14)
    shape = (len(SLOPES) * len(ASPECTS) * FACET, len(models) * FACET)
    dem, facets = numpy.zeros(shape), {name: numpy.zeros(shape, int) for name in ("model", "slope", "aspect")}
    rows, columns = numpy.indices((FACET, FACET))
    for down, (slope, aspect) in enumerate((s, a) for s in SLOPES for a in ASPECTS):
        # grass counts aspect from east against the clock, the way down
        away = math.cos(math.radians(aspect)) * columns - math.sin(math.radians(aspect)) * rows
        for across, model in enumerate(models):
            place = numpy.s_[down * FACET : (down + 1) * FACET, across * FACET : (across + 1) * FACET]
            dem[place] = 1000 - math.tan(math.radians(slope)) * away * CELL
            for name, value in (("model", model), ("slope", slope), ("aspect", aspect)):
                facets[name][place] = value
    write("facets-dem", dem, WEST, NORTH, None)
    for name, values in facets.items():
        write(f"facets-{name}", values, WEST, NORTH, None, gdal.GDT_Int32)
    fuel_layer("facets-model")
    layer("facets-rate", "facets-dem", "facets-model", "fire_spread_rate", (WEST, NORTH, shape[1], shape[0]), weather(DEAD, WIND_KMH, WIND_FROM))
    with open(f"{work}/weather.sh", "w") as script:
        for name, value in (("thin", DEAD), ("middle", DEAD + 1), ("thick", DEAD + 2), ("living", LIVING), ("velocity", VELOCITY), ("direction", (WIND_FROM + 180) % 360)):
            script.write(f'r.mapcalc --quiet expression="{name} = {value}"\n')

    cover = read("cover")
    model = numpy.zeros(cover.shape, int)
    for code, fuel_model in FUEL_OF_COVER.items():
        model[cover == code] = fuel_model
    write("alps-model", model, WEST, NORTH, 0, gdal.GDT_Int32)
    full = read("dem")
    write("low", full / 10, WEST, NORTH, None)
    fuel_layer("cover")
    size = (WEST, NORTH, 1000, 1000)
    alps_weather = weather(DEAD, WIND_KMH, WIND_FROM)
    start = f"starts = [{lon_lat(*START)}]\n"
    hours = "hours = 1000.0\n"
    path = f"destination = {lon_lat(*DESTINATION)}\n"
    layer("alps-rate", "dem", "cover", "fire_spread_rate", size, alps_weather, FUEL_OF_COVER)
    layer("alps-hours", "dem", "cover", "fire_arrival_time", size, start + hours + alps_weather, FUEL_OF_COVER)
    layer("alps-way", "dem", "cover", "fire_path", size, start + path + alps_weather, FUEL_OF_COVER)
    layer("low-rate", "low", "cover", "fire_spread_rate", size, alps_weather, FUEL_OF_COVER)
    layer("low-way", "low", "cover", "fire_path", size, start + path + alps_weather, FUEL_OF_COVER)
    layer("low-hours", "low", "cover", "fire_arrival_time", size, start + hours + alps_weather, FUEL_OF_COVER)

    patch = numpy.s_[PATCH_FROM : PATCH_FROM + PATCH_SIDE, PATCH_FROM : PATCH_FROM + PATCH_SIDE]
    corner = (WEST + int(PATCH_FROM * CELL), NORTH - int(PATCH_FROM * CELL))
    for name, parts in (("patchwork", 1), ("patchwork-cut", PARTS)):
        cell, fuel = CELL / parts, cover[patch].repeat(parts, 0).repeat(parts, 1)
        write(f"{name}-fuel", fuel, *corner, None, gdal.GDT_Byte, cell)
        write(f"{name}-dem", numpy.zeros(fuel.shape), *corner, None, cell=cell)
        fuel_layer(f"{name}-fuel")
        layer(f"{name}-hours", f"{name}-dem", f"{name}-fuel", "fire_arrival_time", (*corner, *fuel.shape), start + hours + alps_weather, FUEL_OF_COVER, cell)

    # with little wind the small slopes turn the heading
    write("smooth-fuel", numpy.ones(cover.shape, int), WEST, NORTH, None, gdal.GDT_Byte)
    fuel_layer("smooth-fuel")
    breeze = weather(DEAD, 3, WIND_FROM)
    layer("smooth-rate", "low", "smooth-fuel", "fire_spread_rate", size, breeze)
    layer("smooth-hours", "low", "smooth-fuel", "fire_arrival_time", size, start + hours + breeze)

    write("level", numpy.zeros((LEVEL_SIDE, LEVEL_SIDE)), WEST, NORTH, None)
    write("level-fuel", numpy.ones((LEVEL_SIDE, LEVEL_SIDE), int), WEST, NORTH, None, gdal.GDT_Byte)
    fuel_layer("level-fuel")
    middle = LEVEL_SIDE // 2 * CELL + CELL / 2
    level = (WEST, NORTH, LEVEL_SIDE, LEVEL_SIDE)
    start = f"starts = [{lon_lat(WEST + middle, NORTH - middle)}]\n"
    layer("level-rate", "level", "level-fuel", "fire_spread_rate", level, alps_weather)
    layer("level-hours", "level", "level-fuel", "fire_arrival_time", level, start + hours + alps_weather)
    open(f"{work}/layers.toml", "w").write("\n".join(layers))
    open(f"{work}/runs.txt", "w").write("\n".join(runs) + "\n")
    row, column = rows_and_columns([DESTINATION])[0]
    open(f"{work}/destination.txt", "w").write(f"{(column + 0.5) * SPREAD_CELL},{(1000 - row - 0.5) * SPREAD_CELL}")


class Bed:
    # table 6 of andrews 2018, rmrs-gtr-371, for the moisture of the facets and the alps
    def __init__(self, code):
        dead, living, depth, extinction = FUEL[code]
        moistures = [(DEAD + thicker) / 100 for thicker in range(3)]
        dead = [(s, load, m) for (s, load), m in zip(dead, moistures)]
        living = [(s, load, LIVING / 100) for s, load in living]
        surface = sum(s * load for s, load, _ in dead + living)
        self.sigma = sigma = sum(s * s * load for s, load, _ in dead + living) / surface
        density = sum(load for _, load, _ in dead + living) / depth
        self.packing = packing = density / 32
        self.relative = relative = packing / (3.348 * sigma**-0.8189)
        living_extinction = extinction
        if living:
            fine = sum(load * math.exp(-138 / s) for s, load, _ in dead)
            fine_moisture = sum(m * load * math.exp(-138 / s) for s, load, m in dead) / fine
            to_living = fine / sum(load * math.exp(-500 / s) for s, load, _ in living)
            living_extinction = max(extinction, 2.9 * to_living * (1 - fine_moisture / extinction) - 0.226)
        burning = self.burning(dead, extinction) + self.burning(living, living_extinction)
        power = sigma**1.5
        exponent = 133 * sigma**-0.7913
        reaction = power / (495 + 0.0594 * power) * relative**exponent * math.exp(exponent * (1 - relative))
        intensity = reaction * burning * 8000 * 0.174 * 0.01**-0.19
        flux = math.exp((0.792 + 0.681 * sigma**0.5) * (packing + 0.1)) / (192 + 0.2595 * sigma)
        sink = density * sum(s * load / surface * math.exp(-138 / s) * (250 + 1116 * m) for s, load, m in dead + living)
        self.still_feet_per_minute = intensity * flux / sink

    @staticmethod
    def burning(particles, extinction):
        if not particles:
            return 0.0
        surface = sum(s * load for s, load, _ in particles)
        size_class = lambda s: sum(s < limit for limit in (1200, 192, 96, 48, 16))
        net = 0.0
        for s, load, _ in particles:
            net += load * (1 - 0.0555) * sum(o * l for o, l, _ in particles if size_class(o) == size_class(s)) / surface
        ratio = min(1, sum(s * load * m for s, load, m in particles) / surface / extinction)
        return net * (1 - 2.59 * ratio + 5.11 * ratio**2 - 3.52 * ratio**3)


def eccentricities(rate, model):
    # the wind that gives the rate alone, and equation 13 of finney 1998, rmrs-rp-4
    result = numpy.full(rate.shape, numpy.nan)
    for code in FUEL:
        bed, here = Bed(code), (model == code) & (rate > 0)
        coefficient = 7.47 * math.exp(-0.133 * bed.sigma**0.55) * bed.relative ** (-0.715 * math.exp(-3.59e-4 * bed.sigma))
        factor = numpy.maximum(rate[here] * FEET_PER_METRE / bed.still_feet_per_minute - 1, 0)
        wind = (factor / coefficient) ** (1 / (0.02526 * bed.sigma**0.54)) / FEET_PER_METRE / 60
        ratio = numpy.clip(0.936 * numpy.exp(0.2566 * wind) + 0.461 * numpy.exp(-0.1548 * wind) - 0.397, 1, 8)
        result[here] = numpy.sqrt(1 - ratio**-2)
    return result


def rows_and_columns(points):
    return [(int((NORTH - y) // CELL), int((x - WEST) // CELL)) for x, y in points]


def ellipses():
    for name, model in (("low", read("alps-model")), ("level", read("level-fuel")), ("smooth", read("smooth-fuel"))):
        rate, heading = read(f"{name}-rate"), read(f"{name}-rate", 2)
        eccentricity = eccentricities(rate, model)
        scaled = {"max": rate * 100 * RATE_SCALE, "base": rate * (1 - eccentricity) * 100 * RATE_SCALE, "heading": heading}
        burns = numpy.isfinite(eccentricity)
        for key, values in scaled.items():
            write(f"{name}-ellipse-{key}", numpy.where(burns, numpy.nan_to_num(values).round(), 0).astype(int), 0, SPREAD_CELL * rate.shape[0], None, gdal.GDT_Int32, SPREAD_CELL)
        starts = numpy.zeros(rate.shape, int)
        start = (LEVEL_SIDE // 2, LEVEL_SIDE // 2) if name == "level" else rows_and_columns([START])[0]
        starts[start] = 1
        write(f"{name}-ellipse-start", starts, 0, SPREAD_CELL * rate.shape[0], None, gdal.GDT_Int32, SPREAD_CELL)


failures = []


def check(name, passed, detail):
    print(f"{'ok' if passed else 'FAIL'}: {name}: {detail}")
    if not passed:
        failures.append(name)


def quantiles(values):
    low, middle, high = numpy.percentile(values, [1, 50, 99])
    return f"median {100 * middle:+.2f}%, 1st to 99th percentile {100 * low:+.2f}% to {100 * high:+.2f}%"


def turned(ours, theirs):
    return numpy.abs((ours - theirs + 180) % 360 - 180)


def minutes_along(cells, rate, heading, eccentricity, dem):
    # a thousand short pieces of each straight line, each over the ellipse of its cell
    p = numpy.pad(dem, 1, mode="edge")
    east = ((p[:-2, 2:] + 2 * p[1:-1, 2:] + p[2:, 2:]) - (p[:-2, :-2] + 2 * p[1:-1, :-2] + p[2:, :-2])) / (8 * CELL)
    south = ((p[2:, :-2] + 2 * p[2:, 1:-1] + p[2:, 2:]) - (p[:-2, :-2] + 2 * p[:-2, 1:-1] + p[:-2, 2:])) / (8 * CELL)
    total = 0.0
    for (row, column), (next_row, next_column) in zip(cells, cells[1:]):
        length = math.hypot(next_row - row, next_column - column)
        down, right = (next_row - row) / length, (next_column - column) / length
        along = (numpy.arange(1000) + 0.5) / 1000
        at = (
            numpy.floor(row + 0.5 + along * (next_row - row)).astype(int),
            numpy.floor(column + 0.5 + along * (next_column - column)).astype(int),
        )
        e, head = eccentricity[at], numpy.radians(numpy.nan_to_num(heading[at]))
        head_right, head_down = numpy.sin(head), -numpy.cos(head)
        climb = east[at] * right + south[at] * down
        head_climb = east[at] * head_right + south[at] * head_down
        # the angle between two directions on the slope
        cosine = (right * head_right + down * head_down + climb * head_climb) / numpy.sqrt((1 + climb**2) * (1 + head_climb**2))
        ground = length * CELL / 1000 * numpy.sqrt(1 + climb**2)
        total += (ground / (rate[at] * (1 - e) / (1 - e * cosine))).sum()
    return total


def way_of_r_spread(cell, back_x, back_y):
    way = [cell]
    while way[-1] != rows_and_columns([START])[0]:
        x, y = back_x[way[-1]], back_y[way[-1]]
        way.append((int(1000 - y / SPREAD_CELL), int(x / SPREAD_CELL)))
    return way[::-1]


def minutes_of_samples(cells, rate, heading, eccentricity):
    # r.spread times a move at one cell a row or a column, whichever it crosses more of, and means neighbouring samples.
    # it takes the first of them twice and leaves out the cell the move ends in
    total = 0.0
    for (row, column), (next_row, next_column) in zip(cells, cells[1:]):
        steps = max(abs(next_row - row), abs(next_column - column))
        length = math.hypot(next_row - row, next_column - column)
        toward = math.atan2(next_column - column, row - next_row)
        samples = numpy.array([0, 1, *range(1, steps)]) / steps
        at = (
            numpy.floor(row + (next_row - row) * samples + 0.5).astype(int),
            numpy.floor(column + (next_column - column) * samples + 0.5).astype(int),
        )
        e = eccentricity[at]
        slowness = (1 - e * numpy.cos(toward - numpy.radians(heading[at]))) / (rate[at] * (1 - e))
        total += (slowness[:-1] + slowness[1:]).sum() / 2 * length * CELL / steps
    return total


def compare():
    for name, _, _, _, _, chains, half_digit in EXERCISES:
        rate = read(name.replace(" ", "-"))[4, 4]
        found = rate * 60 / CHAIN_METRES
        check(f"rothermel 1983, {name}", abs(found - chains) < half_digit + 0.0005 * chains, f"{found:.2f} chains an hour, printed {chains}")

    middle = numpy.zeros(read("facets-max").shape, bool)
    middle[2::FACET, 2::FACET] = True
    rate, heading = read("facets-rate")[middle] * 100, read("facets-rate", 2)[middle]
    theirs = read("facets-max")[middle]
    late = numpy.abs(rate - theirs) - 0.001 * rate
    is_model_7 = numpy.arange(rate.size) % 13 == 6
    check("r.ros on 432 facets, rate", numpy.isfinite(rate).all() and late[~is_model_7].max() < 1, f"{rate.min():.0f} to {rate.max():.0f} cm/min, largest difference {numpy.abs(rate - theirs)[~is_model_7].max():.2f} cm/min, {quantiles(rate[~is_model_7] / theirs[~is_model_7] - 1)}")
    of_model_7 = rate[is_model_7] / theirs[is_model_7] - 1
    check("r.ros on 36 facets of fuel model 7, rate", numpy.abs(of_model_7).max() < 0.006, quantiles(of_model_7))
    check("r.ros on 468 facets, heading", turned(heading, theirs_heading := read("facets-heading")[middle]).max() < 1, f"largest difference {turned(heading, theirs_heading).max():.2f} degrees")

    rate, heading = read("alps-rate"), read("alps-rate", 2)
    theirs, theirs_heading = read("alps-max") / 100, read("alps-heading")
    both = (rate > 0) & (theirs > 0)
    ratio = rate[both] / theirs[both] - 1
    check(
        "r.ros on the alps, rate",
        both.sum() > 500_000 and abs(numpy.median(ratio)) < 0.01 and numpy.percentile(numpy.abs(ratio), 99) < 0.1,
        f"{both.sum()} cells, {quantiles(ratio)}, {(numpy.isfinite(rate) != (theirs > 0)).sum()} cells with a rate in one only",
    )
    print(f"r.ros on the alps, heading: median difference {numpy.median(turned(heading[both], theirs_heading[both])):.2f} degrees")

    level_rate, level_heading = read("level-rate")[5, 5], read("level-rate", 2)[5, 5]
    e = eccentricities(numpy.full((1, 1), level_rate), numpy.ones((1, 1)))[0, 0]
    rows, columns = numpy.indices((LEVEL_SIDE, LEVEL_SIDE)) - LEVEL_SIDE // 2
    distance = numpy.hypot(rows, columns)
    from_heading = numpy.arctan2(columns, -rows) - math.radians(level_heading)
    ellipse = distance * CELL * (1 - e * numpy.cos(from_heading)) / (level_rate * (1 - e))
    away = (distance > 20) & numpy.isfinite(read("level-hours"))
    print(f"level grass with wind: {level_rate:.2f} m/min toward {level_heading:.0f} degrees, {1 / math.sqrt(1 - e * e):.2f} times as long as wide")
    late = read("level-hours")[away] * 60 / ellipse[away] - 1
    check("hours on level ground against the ellipse", late.min() > -1e-6 and late.mean() < 0.01 and late.max() < 0.06, f"late by {100 * late.mean():.2f}% on average and {100 * late.max():.2f}% at most")
    for name, settings in (("level-grass", "with its defaults"), ("level-grass-dense", "with its densest moves of 7 cells")):
        late = read(name)[away] / SPREAD_MINUTES / ellipse[away] - 1
        print(f"r.spread {settings} is late by {100 * late.mean():.2f}% on average and {100 * late.max():.2f}% at most")

    ours, theirs = read("low-hours") * 60, read("low-grass") / SPREAD_MINUTES
    both = (ours > 0) & (theirs > 0)
    ratio = ours[both] / theirs[both] - 1
    only_one = ((ours > 0) != (theirs > 0)).sum()
    print(f"hours over the low alps against r.spread: {both.sum()} cells, {quantiles(ratio)}, {only_one} cells reached by one only")
    rate, heading, model = read("low-rate"), read("low-rate", 2), read("alps-model")
    eccentricity, level_ground = eccentricities(rate, model), numpy.zeros(rate.shape)
    back_x, back_y = read("low-grass-x"), read("low-grass-y")
    chosen = numpy.argwhere(both)[numpy.random.default_rng(0).choice(both.sum(), 300, replace=False)]
    stated, sampled, taken = [], [], []
    for cell in map(tuple, chosen):
        way = way_of_r_spread(cell, back_x, back_y)
        stated.append(theirs[cell])
        sampled.append(minutes_of_samples(way, rate, heading, eccentricity))
        # nan where the way crosses a cell that does not burn
        taken.append(minutes_along(way, rate, heading, eccentricity, level_ground))
    stated, sampled, taken = map(numpy.array, (stated, sampled, taken))
    burns = numpy.isfinite(taken)
    print(f"r.spread states {quantiles(stated[burns] / taken[burns] - 1)} of the minutes its own ways take, and {(~burns).sum()} of 300 cross cells that do not burn")
    apart = numpy.abs(stated / sampled - 1)
    check("minutes of r.spread are those of the cells it samples", numpy.percentile(apart, 95) < 0.01, f"{100 * numpy.median(apart):.2f}% apart in the median and {100 * numpy.percentile(apart, 95):.2f}% in the 95th percentile")

    whole, cut = read("patchwork-hours"), read("patchwork-cut-hours")
    # the middle part of each cell has its centre
    cut = cut[PARTS // 2 :: PARTS, PARTS // 2 :: PARTS]
    both = (whole > 0) & (cut > 0)
    late = whole[both] / cut[both] - 1
    low, middle, high = numpy.percentile(late, [1, 50, 99])
    check(
        "hours in a patchwork of fuel against the same ground in cells cut 3 by 3",
        both.sum() > 100_000 and low > -0.01 and abs(middle) < 0.03 and high < 0.15,
        f"{both.sum()} cells, {quantiles(late)}, {((whole > 0) != (cut > 0)).sum()} cells reached by one only",
    )

    ours, theirs = read("smooth-hours") * 60, read("smooth-grass") / SPREAD_MINUTES
    both = (ours > 0) & (theirs > 0)
    ratio = ours[both] / theirs[both] - 1
    check(
        "hours over one fuel on the low alps against r.spread",
        both.sum() > 900_000 and abs(numpy.median(ratio)) < 0.01 and numpy.percentile(numpy.abs(ratio), 99) < 0.03,
        f"{both.sum()} cells, {quantiles(ratio)}",
    )

    rate, heading, model = read("alps-rate"), read("alps-rate", 2), read("alps-model")
    dem, eccentricity = read("dem"), eccentricities(rate, model)
    features = json.load(open(f"{work}/alps-way.geojson"))["features"]
    line = features[0]["geometry"]["coordinates"]
    minutes = features[0]["properties"]["hours"] * 60
    along = minutes_along(rows_and_columns(line), rate, heading, eccentricity, dem)
    hours_there = read("alps-hours")[rows_and_columns([DESTINATION])[0]] * 60
    ends = rows_and_columns([line[0], line[-1]]) == rows_and_columns([START, DESTINATION])
    check("way over the alps", len(features) == 1 and ends and abs(along / minutes - 1) < 0.002 and abs(hours_there / minutes - 1) < 1e-9, f"{minutes:.3f} minutes and {len(line)} vertices, {along:.3f} worked out along the line, {hours_there:.3f} in the raster of hours")

    theirs = numpy.argwhere(read("low-grass-way") > 0)
    line = json.load(open(f"{work}/low-way.geojson"))["features"][0]["geometry"]["coordinates"]
    corners = numpy.array(rows_and_columns(line), dtype=float)
    ours = numpy.concatenate([a + (b - a) * numpy.linspace(0, 1, 50)[:, None] for a, b in zip(corners, corners[1:])])
    apart = numpy.array([numpy.hypot(*(ours - cell).T).min() for cell in theirs])
    check("way over the low alps against r.spreadpath", apart.mean() < 10, f"its {len(theirs)} cells are {apart.mean():.1f} cells from the line on average and {apart.max():.1f} at most")
    print(f"RESULT wildfire: {'PASS' if not failures else 'FAIL ' + ', '.join(failures)}")
    sys.exit(1 if failures else 0)


{"prepare": prepare, "ellipses": ellipses, "compare": compare}[step]()
