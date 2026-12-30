import subprocess
import sys
import time

import numpy
from osgeo import gdal, ogr

gdal.UseExceptions()
part, work, geoplumb, whitebox, copernicus, *lidar = sys.argv[1:]
ANGLES = {"light": 10, "medium": 20, "strong": 45}
RADIUS = 5
PASSES = 5
LARGEST_CHANGE = 0.5
NOISE_METRES = 0.1
NEIGHBOURS = [(row, col) for row in (-1, 0, 1) for col in (-1, 0, 1) if (row, col) != (0, 0)]
GEOPLUMB_RULES = {"reads_past_edges": False, "in_place": False, "counts_itself": True, "stops_at_limit": True}
WHITEBOX_RULES = {rule: not value for rule, value in GEOPLUMB_RULES.items()}
failures = []


def check(name, passed, text):
    print(f"RESULT {name}: {text} {'PASS' if passed else 'FAIL'}", flush=True)
    if not passed:
        failures.append(name)


def read(path):
    dataset = gdal.Open(path)
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(float)
    if band.GetNoDataValue() is not None:
        values[values == band.GetNoDataValue()] = numpy.nan
    return values


def write(name, heights, like, column=0, row=0):
    source = gdal.Open(like)
    left, width, _, top, _, height = source.GetGeoTransform()
    path = f"{work}/{name}.tif"
    dataset = gdal.GetDriverByName("GTiff").Create(path, heights.shape[1], heights.shape[0], 1, gdal.GDT_Float32)
    dataset.SetProjection(source.GetProjection())
    dataset.SetGeoTransform((left + column * width, width, 0, top + row * height, 0, height))
    dataset.GetRasterBand(1).SetNoDataValue(-9999)
    dataset.GetRasterBand(1).WriteArray(heights)
    dataset.FlushCache()
    return path


def measured(name, command):
    # a child of this process starts with its peak memory
    timer = """
import resource, subprocess, sys, time
start = time.monotonic()
status = subprocess.run(sys.argv[2:], stdout=subprocess.DEVNULL).returncode
usage = resource.getrusage(resource.RUSAGE_CHILDREN)
print(f"{sys.argv[1]}: {time.monotonic() - start:.2f} s, {usage.ru_utime:.1f} s of processors, {usage.ru_maxrss // 1024} MB", flush=True)
sys.exit(status)
"""
    sys.stdout.flush()
    if subprocess.run([sys.executable, "-I", "-c", timer, name, *command]).returncode:
        sys.exit(f"FAIL: {name}")


def geoplumb_smooth(name, raster, strength, largest_change=LARGEST_CHANGE, then="", arguments=()):
    with open(f"{work}/{name}.toml", "w") as layer:
        layer.write(f"""
[[layer]]
name = "smooth"
source = {{ kind = "cog", path = "{raster}" }}
gray = {{ min = 0.0, max = 1.0 }}

[[layer.op]]
kind = "smooth_terrain"
strength = "{strength}"
largest_change_metres = {largest_change}
{then}
""")
    output = f"{work}/{name}.out.tif"
    measured(f"geoplumb {name}", [geoplumb, "run", f"{work}/{name}.toml", "smooth", *arguments, "-o", output])
    return output


def whitebox_smooth(name, raster, angle):
    output = f"{work}/{name}.whitebox.tif"
    settings = [f"--filter={2 * RADIUS + 1}", f"--norm_diff={angle}", f"--num_iter={PASSES}", f"--max_diff={LARGEST_CHANGE}"]
    files = [f"--dem={raster}", f"--output={output}"]
    measured(f"whitebox {name}", [whitebox, "--run=FeaturePreservingSmoothing", *files, *settings])
    return output


def moved(values, row, col, outside):
    padded = numpy.pad(values, RADIUS, constant_values=outside)
    height, width = values.shape
    return padded[RADIUS + row : RADIUS + row + height, RADIUS + col : RADIUS + col + width]


def slopes(heights, cell_x, cell_y, reads_past_edges=False):
    around = {(row, col): moved(heights, row, col, numpy.nan) for row in (-1, 0, 1) for col in (-1, 0, 1)}
    if reads_past_edges:
        around = {place: numpy.where(numpy.isnan(values), heights, values) for place, values in around.items()}

    def mean_rise(lines):
        total, weights = numpy.zeros_like(heights), numpy.zeros_like(heights)
        for weight, (before, middle, after) in zip((1, 2, 1), lines):
            rise = (after - before) / 2
            rise = numpy.where(numpy.isnan(after), middle - before, rise)
            rise = numpy.where(numpy.isnan(before), after - middle, rise)
            present = ~numpy.isnan(rise)
            total += weight * numpy.where(present, rise, 0)
            weights += weight * present
        return total / weights

    east = mean_rise([[around[row, col] for col in (-1, 0, 1)] for row in (-1, 0, 1)])
    south = mean_rise([[around[row, col] for row in (-1, 0, 1)] for col in (-1, 0, 1)])
    return east / cell_x, south / cell_y


def modelled(heights, cells, angle, reads_past_edges, in_place, counts_itself, stops_at_limit):
    cell_x, cell_y = cells
    smallest_cosine = numpy.cos(numpy.radians(angle))

    def weight_of(east, south, row, col):
        length = numpy.sqrt(1 + east**2 + south**2)
        product = east * moved(east, row, col, 0) + south * moved(south, row, col, 0) + 1
        present = moved(numpy.ones_like(east), row, col, 0)
        cosine = present * product / length / moved(length, row, col, 1)
        return numpy.maximum(cosine - smallest_cosine, 0) ** 2

    east, south = slopes(heights, cell_x, cell_y, reads_past_edges)
    sums = numpy.zeros((3, *heights.shape))
    for row in range(-RADIUS, RADIUS + 1):
        for col in range(-RADIUS, RADIUS + 1):
            weight = weight_of(east, south, row, col)
            sums += weight * numpy.stack([moved(east, row, col, 0), moved(south, row, col, 0), numpy.ones_like(east)])
    east, south = sums[0] / sums[2], sums[1] / sums[2]
    weights = numpy.stack([weight_of(east, south, *neighbour) for neighbour in NEIGHBOURS])
    rises = numpy.stack([
        moved(east, row, col, 0) * col * cell_x + moved(south, row, col, 0) * row * cell_y for row, col in NEIGHBOURS
    ])
    itself = (1 - smallest_cosine) ** 2 if counts_itself else 0.0
    totals = weights.sum(0) + itself

    def limited(new, original):
        if stops_at_limit:
            return numpy.clip(new, original - LARGEST_CHANGE, original + LARGEST_CHANGE)
        return numpy.where(abs(new - original) <= LARGEST_CHANGE, new, original)

    current = heights.copy()
    if not in_place:
        for _ in range(PASSES):
            around = numpy.stack([moved(current, *neighbour, 0) for neighbour in NEIGHBOURS])
            new = (weights * (around - rises)).sum(0) + itself * current
            new = numpy.divide(new, totals, out=heights.copy(), where=totals > 0)
            current = limited(new, heights)
        return current
    rows, cols = heights.shape
    padded = numpy.pad(current, 1).ravel().tolist()
    offsets = [row * (cols + 2) + col for row, col in NEIGHBOURS]
    steps = (-(weights * rises).sum(0)).ravel().tolist()
    weights = weights.reshape(8, -1).T.tolist()
    totals = totals.ravel().tolist()
    originals = heights.ravel().tolist()
    for _ in range(PASSES):
        for cell, original in enumerate(originals):
            if totals[cell] == 0:
                continue
            place = (cell // cols + 1) * (cols + 2) + cell % cols + 1
            new = steps[cell] + itself * padded[place]
            for weight, offset in zip(weights[cell], offsets):
                new += weight * padded[place + offset]
            new /= totals[cell]
            if stops_at_limit:
                new = min(max(new, original - LARGEST_CHANGE), original + LARGEST_CHANGE)
            elif abs(new - original) > LARGEST_CHANGE:
                new = original
            padded[place] = new
    return numpy.array(padded).reshape(rows + 2, cols + 2)[1:-1, 1:-1]


def gaussian(heights, cells):
    reach = int(4 * cells + 1)
    weights = numpy.exp(-(numpy.arange(-reach, reach + 1) ** 2) / (2 * cells**2))
    weights /= weights.sum()
    for _ in range(2):
        padded = numpy.pad(heights, ((reach, reach), (0, 0)), mode="edge")
        heights = sum(weight * padded[at : at + heights.shape[0]] for at, weight in enumerate(weights)).T
    return heights


def extreme(heights, radius, choose):
    for _ in range(2):
        padded = numpy.pad(heights, ((radius, radius), (0, 0)), mode="edge")
        heights = choose.reduce([padded[at : at + heights.shape[0]] for at in range(2 * radius + 1)]).T
    return heights


def below_its_banks(heights):
    # ditches up to 6 m wide
    return extreme(extreme(heights, 6, numpy.maximum), 6, numpy.minimum) - heights


def compare_with_whitebox():
    original = read(lidar[0])[700:1000, 1000:1300]
    path = write("small", original, lidar[0], 1000, 700)
    for strength, angle in ANGLES.items():
        of_whitebox = read(whitebox_smooth(f"small_{strength}", path, angle))
        of_geoplumb = read(geoplumb_smooth(f"small_{strength}", path, strength))
        cells = (0.5, 0.5)
        whitebox_model = modelled(original, cells, angle, **WHITEBOX_RULES)
        agree = (abs(whitebox_model - of_whitebox) <= 0.001).mean()
        check(f"whitebox_rules_{strength}", agree >= 0.999, f"{agree:.4%} of the cells within 1 mm")
        farthest = abs(modelled(original, cells, angle, **GEOPLUMB_RULES) - of_geoplumb).max()
        check(f"geoplumb_rules_{strength}", farthest <= 0.0002, f"largest difference {farthest * 1000:.3f} mm")
        difference = abs(of_geoplumb - of_whitebox)
        print(f"  geoplumb and whitebox: median {numpy.median(difference) * 1000:.1f} mm, 99% {numpy.percentile(difference, 99) * 1000:.0f} mm, largest {difference.max() * 1000:.0f} mm")
        for rule in GEOPLUMB_RULES:
            changed = modelled(original, cells, angle, **{**WHITEBOX_RULES, rule: GEOPLUMB_RULES[rule]})
            difference = abs(changed - whitebox_model)
            print(f"  whitebox with {rule} as in geoplumb: moves {(difference > 0.001).mean():.1%} of the cells over 1 mm, mean {difference.mean() * 1000:.2f} mm, largest {difference.max() * 1000:.0f} mm")
    turned = write("turned", original[::-1, ::-1], lidar[0])
    of_geoplumb = read(geoplumb_smooth("turned", turned, "medium"))[::-1, ::-1]
    farthest = abs(of_geoplumb - read(f"{work}/small_medium.out.tif")).max()
    check("turned", farthest <= 0.0002, f"largest difference {farthest * 1000:.3f} mm")
    difference = abs(read(whitebox_smooth("turned", turned, 20))[::-1, ::-1] - read(f"{work}/small_medium.whitebox.tif"))
    print(f"  whitebox turned: {(difference > 0.001).mean():.1%} of the cells differ by over 1 mm, largest {difference.max() * 1000:.0f} mm")


def compare_in_degrees():
    column, row = 1500, 1200
    original = read(copernicus)[row : row + 300, column : column + 300]
    path = write("degrees", original, copernicus, column, row)
    left, width, _, top, _, height = gdal.Open(path).GetGeoTransform()
    metres = 6378137 * numpy.pi / 180
    middle = numpy.radians(top + height * 150)
    of_geoplumb = read(geoplumb_smooth("degrees", path, "medium"))
    cells = (width * metres * numpy.cos(middle), -height * metres)
    farthest = abs(modelled(original, cells, 20, **GEOPLUMB_RULES) - of_geoplumb).max()
    check("degrees", farthest <= 0.0002, f"largest difference {farthest * 1000:.3f} mm")
    of_whitebox = read(whitebox_smooth("degrees", path, 20))
    latitude = numpy.degrees(numpy.radians(-height * 300) / 2)
    in_metres = modelled(original, cells, 20, **WHITEBOX_RULES)
    print(f"  whitebox takes {latitude:.3f} degrees as the latitude, it is {numpy.degrees(middle):.1f}")
    for name, heights in {"geoplumb": of_geoplumb, "whitebox": of_whitebox, "whitebox rules in metres": in_metres}.items():
        changed = abs(heights - original)
        print(f"  {name}: mean change {changed.mean():.3f} m, {(changed == 0).mean():.1%} of the cells unchanged")


def compare_windows():
    whole = read(geoplumb_smooth("whole", lidar[1], "medium"))
    left, width, _, top, _, height = gdal.Open(lidar[1]).GetGeoTransform()
    column, row, columns, rows = 373, 291, 700, 611
    box = (left + column * width, top + (row + rows) * height, left + (column + columns) * width, top + row * height)
    window = ("--bbox", ",".join(map(str, box)), "--crs", "EPSG:2056", "--resolution", str(width))
    part = read(geoplumb_smooth("window", lidar[1], "medium", arguments=window))
    differing = (part != whole[row : row + rows, column : column + columns]).sum()
    check("window", part.shape == (rows, columns) and differing == 0, f"{differing} of {part.size} cells differ")
    slope = '[[layer.op]]\nkind = "slope"\n'
    chained = read(geoplumb_smooth("then_slope", lidar[1], "medium", then=slope))
    with open(f"{work}/slope.toml", "w") as layer:
        source = f'source = {{ kind = "cog", path = "{work}/whole.out.tif" }}'
        layer.write(f'[[layer]]\nname = "slope"\n{source}\n{slope}')
    measured("geoplumb slope", [geoplumb, "run", f"{work}/slope.toml", "slope", "-o", f"{work}/slope.tif"])
    of_file = read(f"{work}/slope.tif")
    differing = (~((chained == of_file) | numpy.isnan(chained) & numpy.isnan(of_file))).sum()
    check("slope_after", differing == 0, f"{differing} of {of_file.size} cells differ")


def contours(heights, name):
    raster = gdal.Open(write(name, heights, lidar[0]))
    dataset = ogr.GetDriverByName("Memory").CreateDataSource("lines")
    lines = dataset.CreateLayer("lines", None, ogr.wkbLineString)
    lines.CreateField(ogr.FieldDefn("height", ogr.OFTReal))
    gdal.ContourGenerate(raster.GetRasterBand(1), 0.5, 0, [], 1, -9999, lines, -1, 0)
    lengths = numpy.array([line.GetGeometryRef().Length() for line in lines])
    return f"{lengths.sum() / 1000:.0f} km of 0.5 m contours, {(lengths < 10).sum()} pieces under 10 m"


def box_mean(heights, radius):
    for _ in range(2):
        padded = numpy.pad(heights, ((radius, radius), (0, 0)), mode="edge")
        heights = sum(padded[at : at + heights.shape[0]] for at in range(2 * radius + 1)).T / (2 * radius + 1)
    return heights


def measure_what_stays(name, path, noise_name):
    cells = (0.5, 0.5)
    fewest_judged = 1000
    terrain = read(path)[500:1500, 500:1500]
    noise = numpy.random.default_rng(7).normal(0, NOISE_METRES, terrain.shape)
    start, most_left = (terrain + noise, 0.5) if noise_name == "with_noise" else (terrain, 0.65)
    start = start.astype(numpy.float32).astype(float)
    name = f"{name}_{noise_name}"
    broad = gaussian(terrain, 6)
    bumps = extreme(abs(terrain - broad), 10, numpy.maximum)
    even = bumps <= numpy.percentile(bumps, 10)

    def steepness(heights):
        return numpy.degrees(numpy.arctan(numpy.hypot(*slopes(heights, *cells))))

    broad_steepness = steepness(broad)

    def slope_noise(heights):
        return (steepness(heights) - broad_steepness)[even].std()

    depth, rise = below_its_banks(terrain), below_its_banks(-terrain)
    ditches, ridges = depth > 0.4, rise > 0.4
    judged = [mask.sum() >= fewest_judged for mask in (ditches, ridges)]

    def lost(heights):
        return [
            1 - below_its_banks(heights)[ditches].mean() / depth[ditches].mean(),
            1 - below_its_banks(-heights)[ridges].mean() / rise[ridges].mean(),
        ]

    def error(heights):
        return numpy.sqrt(((heights - terrain) ** 2).mean())

    def described(heights):
        ditches_lose, ridges_lose = lost(heights)
        errors = f", {error(heights):.4f} m from the terrain" if noise_name == "with_noise" else ""
        return f"slope noise {slope_noise(heights):.2f} degrees, ditches lose {ditches_lose:.1%}, ridges {ridges_lose:.1%}, {contours(heights, 'lines')}{errors}"

    print(f"{name}: {ditches.sum()} ditch cells, {ridges.sum()} ridge cells")
    print(f"  before: {described(start)}")
    raster = write(name, start, path, 500, 500)

    def print_loss_by_height(smooth, blurred):
        for kind, sign, extent in (("ditches", 1, depth), ("ridges", -1, rise)):
            smooth_extent, blurred_extent = below_its_banks(sign * smooth), below_its_banks(sign * blurred)
            for least, most in ((0.1, 0.15), (0.15, 0.2), (0.2, 0.3), (0.3, 0.4), (0.4, 0.6), (0.6, 1.0), (1.0, 99.0)):
                within = (extent > least) & (extent <= most)
                if not within.any():
                    continue
                left, blurred_left = (after[within].mean() / extent[within].mean() for after in (smooth_extent, blurred_extent))
                print(f"    {kind} of {least} to {most} m, {within.sum()} cells: lose {1 - left:.0%}, gaussian {1 - blurred_left:.0%}")

    for strength in ANGLES:
        smooth = read(geoplumb_smooth(f"{name}_{strength}", raster, strength))
        farthest = abs(smooth - start).max()
        check(f"{name}_{strength}_change", farthest <= LARGEST_CHANGE + 1e-3, f"largest change {farthest:.4f} m")
        left = slope_noise(smooth)
        low, high = 0.2, 4.0
        for _ in range(8):
            middle = (low + high) / 2
            low, high = (middle, high) if slope_noise(gaussian(start, middle)) > left else (low, middle)
        blurred = gaussian(start, high)
        side = 1
        while slope_noise(boxed := box_mean(start, side)) > left:
            side += 1
        print(f"  {strength}: {described(smooth)}")
        print(f"  gaussian of {high:.2f} cells: {described(blurred)}")
        print(f"  mean of {2 * side + 1} x {2 * side + 1} cells: {described(boxed)}")
        if strength != "medium":
            continue
        print_loss_by_height(smooth, blurred)
        share = left / slope_noise(start)
        check(f"{name}_calm", share <= most_left, f"{share:.2f} of the slope noise is left")
        of_smooth = [loss for loss, counts in zip(lost(smooth), judged) if counts]
        of_gaussian = [loss for loss, counts in zip(lost(blurred), judged) if counts]
        check(f"{name}_kept", max(of_smooth) <= 0.1, f"{len(of_smooth)} of 2 judged, loses {max(of_smooth):.1%} at most")
        passed = all(blur >= 2.5 * max(loss, 0.001) for blur, loss in zip(of_gaussian, of_smooth))
        check(f"{name}_gaussian", passed, f"the gaussian loses {', '.join(f'{loss:.1%}' for loss in of_gaussian)} to {', '.join(f'{loss:.1%}' for loss in of_smooth)}")
        if noise_name == "with_noise":
            check(f"{name}_error", error(smooth) < error(blurred), f"{error(smooth):.4f} m from the terrain, the gaussian {error(blurred):.4f} m")
            others = {width: error(gaussian(start, width)) for width in (0.5, 0.7, 1, 1.5, 2, 3)}
            best = min(others, key=others.get)
            print(f"  the nearest gaussian has {best} cells and is {others[best]:.4f} m from the terrain")


def print_shapes():
    side = 81
    across = numpy.abs(numpy.arange(side) - side // 2).astype(float)

    def dike(height, crest, cell):
        # sides of 1:2
        return height - numpy.clip((across * cell - crest / 2) / 2, 0, height)

    shapes = [
        ("dike 1 m high and one cell wide, cells of 2 m", 2.0, numpy.where(across == 0, 1.0, 0.0)),
        ("ditch 1 m deep and one cell wide, cells of 2 m", 2.0, numpy.where(across == 0, -1.0, 0.0)),
        ("dike 2 m high, crest 6 m, cells of 2 m", 2.0, dike(2.0, 6.0, 2.0)),
        ("dike 1.5 m high, crest 3 m, cells of 1 m", 1.0, dike(1.5, 3.0, 1.0)),
        ("wall 2 m high and 9 cells wide, cells of 1 m", 1.0, numpy.where(across <= 4, 2.0, 0.0)),
    ]
    for index, (name, cell, profile) in enumerate(shapes):
        path = f"{work}/shape{index}.tif"
        dataset = gdal.GetDriverByName("GTiff").Create(path, side, side, 1, gdal.GDT_Float32)
        dataset.SetProjection(gdal.Open(lidar[0]).GetProjection())
        dataset.SetGeoTransform((2600000, cell, 0, 1200000, 0, -cell))
        dataset.GetRasterBand(1).WriteArray(numpy.tile(profile, (side, 1)))
        # gdal writes the whole file only when it is closed
        dataset = None
        middle = [read(geoplumb_smooth(f"shape{index}_{strength}", path, strength))[side // 2] for strength in ANGLES]
        farthest = max(abs(smooth - profile).max() for smooth in middle)
        check(f"shape{index}_change", farthest <= LARGEST_CHANGE + 1e-3, f"largest change {farthest:.4f} m")
        extent = numpy.max if profile.max() > 0 else numpy.min
        heights = ", ".join(f"{strength} {extent(smooth):.2f}" for strength, smooth in zip(ANGLES, middle))
        steepest = ", ".join(f"{numpy.abs(numpy.diff(smooth)).max():.2f}" for smooth in middle)
        print(f"{name}: {extent(profile):.2f} m becomes {heights}, the largest step of {numpy.abs(numpy.diff(profile)).max():.2f} m {steepest}")


if part == "shapes":
    print_shapes()
elif part == "programs":
    compare_with_whitebox()
    compare_in_degrees()
    compare_windows()
else:
    tile, noise_name = part.split(":")
    measure_what_stays(tile, lidar[("hills", "plain").index(tile)], noise_name)
sys.exit(bool(failures))
