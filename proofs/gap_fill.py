# usage: gap_fill.py <work directory of gap-fill.sh> <sentinel2-series directory> <port of stac_scenes.py>
import datetime
import json
import os
import subprocess
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
work, series, port = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
geoplumb = os.environ["GEOPLUMB_BIN"]
failures = []

# thresholds, set before the first comparison
# the values are whole numbers up to 10000 and both programs compute in doubles, so a few steps of rounding
SAME = 1e-8
# 500 dates kept whole are about 640 MB, 160 MB for each of four chunks, and read eight at a time 3 MB a chunk. twice the
# peak of 30 dates leaves room for the bytes of the files, which are cached
MEMORY_GROWTH = 2.0
# the error on the real series is a property of the method and the place, so it is printed and has no threshold

NODATA = -9999.0
CLEAR, CLOUD = 4, 9
UTM = osr.SpatialReference()
UTM.ImportFromEPSG(32632)
WGS84 = osr.SpatialReference()
WGS84.ImportFromEPSG(4326)
WGS84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)


def expect(ok, text):
    print("ok  " if ok else "FAIL", text, flush=True)
    if not ok:
        failures.append(text)


def read(path):
    dataset = gdal.Open(str(path))
    values = dataset.ReadAsArray().astype(float).reshape(dataset.RasterCount, dataset.RasterYSize, dataset.RasterXSize)
    for index in range(dataset.RasterCount):
        nodata = dataset.GetRasterBand(index + 1).GetNoDataValue()
        if nodata is not None:
            values[index][values[index] == nodata] = numpy.nan
    return values


def write(path, cells, corner, cell_size, kind, nodata):
    rows, cols = cells.shape
    memory = gdal.GetDriverByName("MEM").Create("", cols, rows, 1, kind)
    memory.SetProjection(UTM.ExportToWkt())
    memory.SetGeoTransform((corner[0], cell_size, 0, corner[1], 0, -cell_size))
    memory.GetRasterBand(1).SetNoDataValue(nodata)
    memory.GetRasterBand(1).WriteArray(cells)
    gdal.GetDriverByName("COG").CreateCopy(str(path), memory, options=["COMPRESS=DEFLATE", "OVERVIEWS=NONE"])


def lonlat_box(box):
    west, south, east, north = osr.CoordinateTransformation(UTM, WGS84).TransformBounds(*box, 21)
    return [west, south, east, north]


MEASURE = """
import resource, subprocess, sys, time
begin = time.monotonic()
subprocess.run(sys.argv[1:], check=True, stdout=subprocess.DEVNULL)
print(time.monotonic() - begin, resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024)
"""


class Api:

    def __init__(self, name, scenes, box, cell_size):
        self.name, self.box, self.cell_size = name, box, cell_size
        self.lonlat = lonlat_box(box)
        (work / "api" / name).mkdir(parents=True, exist_ok=True)
        items = [
            {
                "id": f"{name}-{when}",
                "bbox": self.lonlat,
                "properties": {"datetime": when, "proj:epsg": 32632},
                "assets": {asset: {"href": href} for asset, href in assets.items()},
            }
            for when, assets in scenes
        ]
        (work / "api" / name / "items.json").write_text(json.dumps(items))

    def run(self, output, date, composite, assets, box=None, mask=None):
        item_mask = f', item_mask = {{ asset = "{mask[0]}", valid_values = {mask[1]} }}' if mask else ""
        layers = work / f"{output}.toml"
        layers.write_text(f"""
[[layer]]
name = "layer"
gray = {{ min = 0.0, max = 1.0 }}
source = {{ kind = "stac", api = "http://127.0.0.1:{port}/{self.name}", collection = "c", assets = {json.dumps(assets)}, bbox = {self.lonlat}, datetime = "{date}", composite = {composite}{item_mask} }}
""")
        # linux starts a child's peak at its parent's resident memory, so a small python runs geoplumb and measures it
        measured = subprocess.run(
            ["python3", "-I", "-c", MEASURE, geoplumb, "run", str(layers), "layer", "--bbox", ",".join(map(str, box or self.box)),
             "--crs", "EPSG:32632", "--resolution", str(self.cell_size), "-o", str(work / f"{output}.tif")],
            stdout=subprocess.PIPE, text=True)
        if measured.returncode:
            print(f"FAIL geoplumb run {output}")
            sys.exit(3)
        seconds, peak = map(float, measured.stdout.split())
        return read(work / f"{output}.tif"), seconds, peak


def nearest_clear(days, clear):
    # -1 where a cell has no clear date on that side
    shape = clear.shape[1:]
    before, after = numpy.full(shape, -1), numpy.full(shape, -1)
    for index in numpy.argsort(days):
        if days[index] <= 0:
            before[clear[index]] = index
    for index in numpy.argsort(days)[::-1]:
        if days[index] >= 0:
            after[clear[index]] = index
    return before, after


def grass(name, days, paths, pairs):
    directory = work / f"grass-{name}"
    directory.mkdir()
    lines = ["set -euo pipefail"]
    for index in sorted({index for pair in pairs for index in pair}):
        lines.append(f"r.in.gdal --quiet -o input={paths[index]} output=date{index}")
    lines.append(f"g.region raster=date{pairs[0][0]}")
    for before, after in pairs:
        output = f"pair_{before}_{after}"
        lines.append(f"r.series.interp --quiet input=date{before},date{after} datapos={days[before]},{days[after]} "
                     f"output={output} samplingpos=0 method=linear")
        lines.append(f"r.out.gdal --quiet -c input={output} output={directory}/{output}.tif type=Float64 nodata={NODATA}")
    script = directory / "run.sh"
    script.write_text("\n".join(lines))
    done = subprocess.run(["grass", "--tmp-project", "EPSG:32632", "--exec", "bash", str(script)], capture_output=True, text=True)
    if done.returncode:
        print(done.stderr, f"FAIL grass {name}")
        sys.exit(3)
    return {(before, after): read(directory / f"pair_{before}_{after}.tif")[0] for before, after in pairs}


def compare_with_grass(name, days, paths, clear, longest_gap, filled):
    before, after = nearest_clear(days, clear)
    both = (before >= 0) & (after >= 0) & (before != after)
    pairs = sorted(set(zip(before[both].tolist(), after[both].tolist())))
    maps = grass(name, days, paths, pairs)
    compared, too_long, largest, unfilled = 0, 0, 0.0, 0
    for (first, last), theirs in maps.items():
        cells = (before == first) & (after == last)
        if days[last] - days[first] > longest_gap:
            too_long += int(cells.sum())
            unfilled += int(numpy.isfinite(filled[cells]).sum())
            continue
        compared += int(cells.sum())
        difference = numpy.abs(filled[cells] - theirs[cells])
        largest = max(largest, float(numpy.nan_to_num(difference, nan=numpy.inf).max()))
    expect(compared > 1000 and largest <= SAME,
           f"{name}: {compared} filled cells against r.series.interp between {len(pairs)} pairs of dates, largest difference {largest:.2g}")
    expect(unfilled == 0, f"{name}: {too_long} cells GRASS fills over a gap longer than {longest_gap} days are nodata")


def utc(day_number, hour=10):
    return (datetime.datetime(2024, 6, 15, hour) + datetime.timedelta(days=day_number)).strftime("%Y-%m-%dT%H:%M:%SZ")


def made_series():
    rows, cols, cell_size, longest_gap = 330, 610, 30, 20
    corner = (400000, 5200000)
    box = (corner[0], corner[1] - rows * cell_size, corner[0] + cols * cell_size, corner[1])
    days = [-23, -16, -11, -7, -4, -1, 0, 2, 3, 9, 14, 20, 26]
    random = numpy.random.default_rng(7)
    at_day_0 = random.integers(0, 5000, (rows, cols)).astype(float)
    per_day = random.integers(-40, 41, (rows, cols)).astype(float)
    clear = random.random((len(days), rows, cols)) < 0.3
    directory = work / "api" / "files"
    directory.mkdir()
    scenes, noise_paths = [], []
    for index, day in enumerate(days):
        line = numpy.where(clear[index], at_day_0 + per_day * day, NODATA)
        noise = numpy.where(clear[index], random.integers(0, 10000, (rows, cols)), NODATA)
        for asset, cells in (("line", line), ("noise", noise)):
            write(directory / f"{asset}{index}.tif", cells, corner, cell_size, gdal.GDT_Float32, NODATA)
        noise_paths.append(directory / f"noise{index}.tif")
        # hours from 0 to 23, since only the date counts
        scenes.append((utc(day, index * 23 // (len(days) - 1)), {"line": f"files/line{index}.tif", "noise": f"files/noise{index}.tif"}))
    api = Api("made", scenes, box, cell_size)
    composite = f"{{ gapfill = {{ longest_gap_days = {longest_gap} }} }}"
    filled, _, _ = api.run("made", utc(0), composite, ["line", "noise"])

    before, after = nearest_clear(days, clear)
    day_of = numpy.array(days, float)
    both = (before >= 0) & (after >= 0)
    gap = numpy.where(both, day_of[after] - day_of[before], numpy.inf)
    known = gap <= longest_gap
    error = numpy.abs(filled[0][known] - at_day_0[known]).max()
    expect(error <= SAME, f"made: {int(known.sum())} cells on a straight line over time have its value on the date, largest error {error:.2g}")
    expect(not numpy.isfinite(filled[:, ~known]).any(),
           f"made: {int((~known).sum())} cells with no clear date on one side, or a gap over {longest_gap} days, are nodata in every band")
    nearest = numpy.where(known, numpy.minimum(-day_of[before], day_of[after]), numpy.nan)
    expect(numpy.array_equal(filled[2], nearest, equal_nan=True),
           f"made: the days band is the distance to the nearest clear date, 0 on the {int(clear[days.index(0)].sum())} cells clear on it")
    compare_with_grass("made", days, noise_paths, clear, longest_gap, filled[1])

    differ = 0
    for first_row, first_col, height, width in ((0, 0, 100, 300), (37, 41, 290, 500), (250, 255, 3, 5), (0, 300, 330, 310)):
        part = (box[0] + first_col * cell_size, box[3] - (first_row + height) * cell_size,
                box[0] + (first_col + width) * cell_size, box[3] - first_row * cell_size)
        window, _, _ = api.run("window", utc(0), composite, ["line", "noise"], box=part)
        whole = filled[:, first_row : first_row + height, first_col : first_col + width]
        differ += int((window != whole)[~(numpy.isnan(window) & numpy.isnan(whole))].sum())
    expect(differ == 0, f"made: {differ} cells of four windows across chunk edges differ from the whole layer")

    whole_maps(directory, corner, cell_size, box)


def whole_maps(directory, corner, cell_size, box):
    # t.rast.gapfill fills only dates that have no map at all
    random = numpy.random.default_rng(8)
    rows, cols = round((box[3] - box[1]) / cell_size), round((box[2] - box[0]) / cell_size)
    scenes, register = [], []
    for day in (-4, 3):
        write(directory / f"full{day}.tif", random.integers(0, 10000, (rows, cols)), corner, cell_size, gdal.GDT_Float32, NODATA)
        scenes.append((utc(day), {"full": f"files/full{day}.tif"}))
        start = datetime.date(2024, 6, 15) + datetime.timedelta(days=day)
        register += [f"r.in.gdal --quiet -o input={directory}/full{day}.tif output=day{'before' if day < 0 else 'after'}",
                     f"t.register --quiet type=raster input=series maps=day{'before' if day < 0 else 'after'} "
                     f"start={start} end={start + datetime.timedelta(days=1)}"]
    script = work / "gapfill.sh"
    script.write_text("\n".join([
        "set -euo pipefail", "t.create --quiet type=strds temporaltype=absolute output=series title=series description=series",
        *register, "g.region raster=daybefore", "t.rast.gapfill --quiet input=series basename=gap",
        f"r.out.gdal --quiet -c input=gap_2024_06_15 output={work}/gapfill.tif type=Float64 nodata={NODATA}"]))
    done = subprocess.run(["grass", "--tmp-project", "EPSG:32632", "--exec", "bash", str(script)], capture_output=True, text=True)
    if done.returncode:
        print(done.stderr, "FAIL t.rast.gapfill")
        sys.exit(3)
    filled, _, _ = Api("full", scenes, box, cell_size).run("full", utc(0), "{ gapfill = { longest_gap_days = 7 } }", ["full"])
    difference = numpy.abs(filled[0] - read(work / "gapfill.tif")[0]).max()
    expect(difference <= SAME, f"made: a date with no scene against t.rast.gapfill, {filled[0].size} cells, largest difference {difference:.2g}")


def memory():
    # 30 files under many names. a cell clear in none of the 15 on one side needs every date
    side, cell_size, corner = 512, 10, (400000, 5200000)
    box = (corner[0], corner[1] - side * cell_size, corner[0] + side * cell_size, corner[1])
    random = numpy.random.default_rng(9)
    directory = work / "api" / "deep"
    directory.mkdir()
    for index in range(30):
        for band in ("red", "nir"):
            smooth = numpy.kron(random.integers(100, 9000, (16, 16)), numpy.ones((32, 32)))
            write(directory / f"{band}{index}.tif", smooth, corner, cell_size, gdal.GDT_UInt16, 0)
        code = numpy.where(random.random((side, side)) < 0.02, CLEAR, CLOUD)
        write(directory / f"scl{index}.tif", code, corner, cell_size, gdal.GDT_Byte, 0)
    peaks = {}
    for count in (30, 500):
        scenes = []
        for day in range(-count // 2, count // 2):
            assets = {band: f"deep/{band}-{day}.tif" for band in ("red", "nir", "scl")}
            for band, href in assets.items():
                name = work / "api" / href
                if not name.exists():
                    name.symlink_to(f"{band}{day % 30}.tif")
            scenes.append((utc(day), assets))
        composite = f"{{ gapfill = {{ longest_gap_days = {count + 1} }} }}"
        _, seconds, peaks[count] = Api(f"deep{count}", scenes, box, cell_size).run(
            "deep", utc(0), composite, ["red", "nir"], mask=("scl", [float(CLEAR)]))
        print(f"     {count} dates of {side} by {side} cells, two bands and a mask: {seconds:.2f} s, {peaks[count]:.0f} MiB at the peak")
    growth = peaks[500] / peaks[30]
    expect(growth <= MEMORY_GROWTH, f"memory: 500 dates take {growth:.2f} times the peak of 30")


def real_series():
    longest_gap = 60
    kept_codes = [4.0, 5.0, 6.0]
    (work / "api" / "series").symlink_to(series)
    datetimes = sorted(line.split()[0] for line in (series / "scenes.txt").read_text().splitlines())
    names = [when[:10] for when in datetimes]
    dates = [datetime.date.fromisoformat(name) for name in names]
    red, nir, scl = (numpy.stack([read(series / f"{name}.{band}.tif")[0] for name in names]) for band in ("red", "nir", "scl"))
    scl = numpy.kron(scl, numpy.ones((1, 2, 2)))
    clear = numpy.isin(scl, kept_codes) & numpy.isfinite(red) & numpy.isfinite(nir)
    fractions = clear.mean(axis=(1, 2))
    print("     clear per date:", " ".join(f"{name[5:]} {fraction:.0%}" for name, fraction in zip(names, fractions)))
    transform = gdal.Open(str(series / f"{names[0]}.red.tif")).GetGeoTransform()
    corner, cell_size = (transform[0], transform[3]), transform[1]
    rows, cols = red.shape[1:]
    box = (corner[0], corner[1] - rows * cell_size, corner[0] + cols * cell_size, corner[1])
    assets = {name: {band: f"series/{name}.{band}.tif" for band in ("red", "nir", "scl")} for name in names}
    composite = f"{{ gapfill = {{ longest_gap_days = {longest_gap} }} }}"
    mask = ("scl", kept_codes)

    # squares of 320 m, every second one hidden, so holes have the size of small clouds
    square = numpy.add.outer(numpy.arange(rows // 2) // 16, numpy.arange(cols // 2) // 16) % 2 == 0
    hidden_square = numpy.kron(square, numpy.ones((2, 2))).astype(bool)
    targets = [index for index, fraction in enumerate(fractions) if fraction >= 0.5 and 0 < index < len(names) - 1]
    truth, filled_values, nearest_before, nearest_after, gaps = [], [], [], [], []
    untouched = largest = hidden_count = filled_count = 0
    middle = targets[len(targets) // 2]
    for target in targets:
        code = gdal.Open(str(series / f"{names[target]}.scl.tif")).ReadAsArray()
        write(work / "api" / f"hidden-{names[target]}.tif", numpy.where(square, CLOUD, code), corner, 2 * cell_size, gdal.GDT_Byte, 0)
        scenes = [(when, dict(assets[name])) for when, name in zip(datetimes, names)]
        scenes[target][1]["scl"] = f"hidden-{names[target]}.tif"
        filled, _, _ = Api(f"hidden-{names[target]}", scenes, box, cell_size).run(
            f"hidden-{names[target]}", f"{names[target]}T00:00:00Z", composite, ["red", "nir"], mask=mask)
        days = [(date - dates[target]).days for date in dates]
        left_clear = clear.copy()
        left_clear[target] &= ~hidden_square
        shown = left_clear[target]
        untouched += int((filled[0][shown] != red[target][shown]).sum() + (filled[1][shown] != nir[target][shown]).sum()
                         + (filled[2][shown] != 0).sum())
        before, after = nearest_clear(days, left_clear)
        day_of = numpy.array(days, float)
        both = (before >= 0) & (after >= 0)
        gap = numpy.where(both, day_of[after] - day_of[before], numpy.inf)
        filled_cells = ~shown & (gap <= longest_gap)
        wrong = numpy.isfinite(filled[:, ~shown & ~filled_cells]).sum()
        untouched += int(wrong)
        at = numpy.nonzero(filled_cells)
        weight = -day_of[before[at]] / gap[at]
        for band, stack in ((0, red), (1, nir)):
            first, last = stack[before[at], at[0], at[1]], stack[after[at], at[0], at[1]]
            largest = max(largest, float(numpy.abs(filled[band][at] - (first + (last - first) * weight)).max(initial=0.0)))
        if target == middle:
            red_paths = []
            for index, name in enumerate(names):
                path = work / f"masked{index}.tif"
                write(path, numpy.where(left_clear[index], red[index], NODATA), corner, cell_size, gdal.GDT_Float32, NODATA)
                red_paths.append(path)
            compare_with_grass(f"sentinel-2-{names[target]}", days, red_paths, left_clear, longest_gap, filled[0])
        hidden = clear[target] & hidden_square
        hidden_count += int(hidden.sum())
        at = numpy.nonzero(hidden & filled_cells)
        filled_count += len(at[0])
        truth.append(numpy.stack([red[target][at], nir[target][at]]))
        filled_values.append(filled[:2][:, at[0], at[1]])
        gaps.append(gap[at])
        earlier_wins = -day_of[before[at]] <= day_of[after[at]]
        later_wins = -day_of[before[at]] < day_of[after[at]]
        for wins, nearest in ((earlier_wins, nearest_before), (later_wins, nearest_after)):
            chosen = numpy.where(wins, before[at], after[at])
            nearest.append(numpy.stack([red[chosen, at[0], at[1]], nir[chosen, at[0], at[1]]]))
    expect(untouched == 0, f"sentinel-2: on {len(targets)} dates the clear cells keep their values with 0 days, and the cells with no clear date near are nodata")
    expect(largest <= SAME, f"sentinel-2: the filled cells of both bands equal the weighted mean computed by numpy, largest difference {largest:.2g}")
    print(f"     {hidden_count} clear cells hidden on {len(targets)} dates, {filled_count} filled over at most {longest_gap} days, dates " + " ".join(names[target][5:] for target in targets))

    truth, *guesses = (numpy.concatenate(part, axis=1) / 10000 for part in (truth, filled_values, nearest_before, nearest_after))
    ndvi = lambda bands: (bands[1] - bands[0]) / (bands[1] + bands[0])
    gaps = numpy.concatenate(gaps)
    for shortest, longest in ((2, 30), (31, longest_gap)):
        cells = (gaps >= shortest) & (gaps <= longest)
        print(f"     {int(cells.sum())} hidden cells over gaps of {shortest} to {longest} days, errors in reflectance and ndvi:")
        for name, of in (("red", lambda bands: bands[0]), ("nir", lambda bands: bands[1]), ("ndvi", ndvi)):
            for method, guess in zip(("gap fill", "nearest date, a tie to the earlier", "nearest date, a tie to the later"), guesses):
                error = of(guess[:, cells]) - of(truth[:, cells])
                print(f"RESULT {name} {method}: rmse {numpy.sqrt((error**2).mean()):.4f}, mean absolute error {numpy.abs(error).mean():.4f}, "
                      f"median {numpy.median(numpy.abs(error)):.4f}, bias {error.mean():+.4f}")

    pictures = os.environ.get("GEOPLUMB_PROOF_PICTURES")
    if pictures:
        scenes = [(when, assets[name]) for when, name in zip(datetimes, names)]
        candidates = [index for index in range(3, len(names) - 3)]
        target = min(candidates, key=lambda index: abs(fractions[index] - 0.5))
        api = Api("series-as-is", scenes, box, cell_size)
        filled, _, _ = api.run("picture", f"{names[target]}T00:00:00Z", composite, ["red", "nir"], mask=mask)
        before = numpy.where(clear[target], numpy.stack([red[target], nir[target]]), numpy.nan)
        picture(f"{pictures}/unmasked.png", numpy.stack([red[target], nir[target]]))
        picture(f"{pictures}/before.png", before)
        picture(f"{pictures}/after.png", filled[:2])
        days = numpy.where(numpy.isfinite(filled[2]), 255 - filled[2] * 8, 0).clip(0, 255)
        write_png(f"{pictures}/days.png", numpy.stack([days] * 3))
        print(f"     pictures of {names[target]}, {fractions[target]:.0%} clear, {numpy.isfinite(filled[0]).mean():.1%} after filling, in {pictures}")


def picture(path, red_nir):
    red, nir = red_nir / 10000
    shown = numpy.stack([nir / 0.5, red / 0.2, red / 0.2]).clip(0, 1) * 255
    write_png(path, numpy.where(numpy.isfinite(shown), shown, 128))


def write_png(path, bands):
    memory = gdal.GetDriverByName("MEM").Create("", bands.shape[2], bands.shape[1], 3, gdal.GDT_Byte)
    memory.WriteArray(bands.astype(numpy.uint8))
    gdal.GetDriverByName("PNG").CreateCopy(path, memory)


made_series()
real_series()
memory()
sys.exit(3 if failures else 0)
