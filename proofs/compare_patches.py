import json
import re
import resource
import subprocess
import sys
import time
from concurrent.futures import ThreadPoolExecutor

import numpy
from osgeo import gdal, ogr

gdal.UseExceptions()
ogr.UseExceptions()
HECTARE = 1e4


def run_op(program, raster, op, output, printed):
    request = printed + ".request"
    with open(request, "w") as file:
        json.dump({"op": json.loads(op)}, file)
    start = time.monotonic()
    result = subprocess.run([program, request, raster, output], check=True, capture_output=True, text=True)
    seconds = time.monotonic() - start
    peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
    mebibytes, estimated_seconds = re.search(r"estimated (\d+) MiB and ([\d.]+) s", result.stderr).groups()
    with open(printed, "w") as file:
        file.write(result.stdout)
    print(
        f"{raster.rsplit('/', 1)[1]}: {seconds:.2f} s and {peak:.0f} MiB, "
        f"estimated {estimated_seconds} s and {mebibytes} MiB"
    )


def read(path):
    return gdal.Open(path).ReadAsArray()


def measures(path):
    vectors = ogr.Open(path)
    names = ("value", "square_metres", "perimeter_metres", "shape_index", "nearest_metres")
    return {
        feature.GetFID(): {name: feature.GetField(name) for name in names} for feature in vectors.GetLayer(0)
    }


def drawn_numbers(work, name):
    grid = gdal.Open(f"{work}/{name}.tif")
    numbers = gdal.GetDriverByName("MEM").Create("", grid.RasterXSize, grid.RasterYSize, 1, gdal.GDT_Int32)
    numbers.SetGeoTransform(grid.GetGeoTransform())
    numbers.SetProjection(grid.GetProjection())
    drawn = gdal.OpenEx(f"{work}/{name}.gpkg", gdal.OF_VECTOR)
    options = gdal.RasterizeOptions(
        SQLStatement="SELECT CAST(fid AS INTEGER) AS number, geom FROM patches", SQLDialect="SQLite", attribute="number"
    )
    gdal.Rasterize(numbers, drawn, options=options)
    return numbers.ReadAsArray()


class Check:
    failed = False

    def that(self, holds, text):
        print(("ok    " if holds else "FAIL  ") + text)
        self.failed |= not holds


def clump_of_patch(check, work, name):
    ours, clumps = drawn_numbers(work, name), read(f"{work}/clumps_{name}.tif")
    pairs = numpy.unique(numpy.stack([ours.ravel(), clumps.ravel()]), axis=1)
    pairs = pairs[:, (pairs != 0).any(axis=0)]
    count = len(numpy.unique(clumps[clumps != 0]))
    is_the_same = pairs.shape[1] == count and all(len(set(side)) == count for side in pairs) and (pairs != 0).all()
    check.that(is_the_same, f"{name}: the outlines cover the {count} clumps of r.clump cell for cell")
    return dict(pairs.T.tolist())


def check_patches(check, work, name):
    clump_of = clump_of_patch(check, work, name)
    with open(f"{work}/geometry_{name}.txt") as lines:
        header, *rows = [line.strip().split(",") for line in lines]
    geometry = {int(row[0]): dict(zip(header[1:], map(float, row[1:]))) for row in rows}
    patches = measures(f"{work}/{name}.gpkg")
    differences = {"square_metres": [], "perimeter_metres": [], "shape_index": []}
    for number, patch in patches.items():
        theirs = geometry[clump_of[number]]
        for measure, expected in (
            ("square_metres", theirs["area"]),
            ("perimeter_metres", theirs["perimeter"]),
            ("shape_index", 1.0 / theirs["compact_square"]),
        ):
            differences[measure].append(abs(patch[measure] / expected - 1.0))
    for measure, relative in differences.items():
        largest = max(relative)
        # r.object.geometry prints six digits after the point, and compact_square goes down to 0.02
        limit = 5e-5 if measure == "shape_index" else 1e-9
        check.that(largest <= limit, f"{name}: {measure} of {len(relative)} patches within {largest:.1e} of r.object.geometry")
    return patches, clump_of


def share_and_upper_left_density(cells, class_code):
    is_class = cells == class_code
    sides = (is_class[:, 1:] & ~is_class[:, :-1]).sum() + (is_class[1:] & ~is_class[:-1]).sum()
    # 10 m of side over 100 m2 of cell, in m per ha
    return is_class.mean(), sides * 10.0 / (cells.size * 100.0) * HECTARE


def check_report(check, work):
    with open(f"{work}/cover.json") as printed:
        report = {row["name"]: row["value"] for row in json.load(printed)["values"]}
    of_map = {
        "patchnum": ("Whole map: patches", 1),
        "patchdensity": ("Whole map: patches per km²", 1),
        "mps": ("Whole map: mean patch size", HECTARE),
        "padsd": ("Whole map: standard deviation of patch size", HECTARE),
        "edgedensity": ("Whole map: edges per hectare", 1),
        "shannon": ("Shannon diversity", 1),
        "simpson": ("Simpson diversity", 1),
        "pielou": ("Pielou evenness", 1),
        "richness": ("Classes", 1),
    }
    classes = set()
    cover = read(f"{work}/cover.tif")
    with open(f"{work}/indices.txt") as lines:
        for line in lines:
            scope, module, theirs = line.split()
            digits = len(theirs.partition(".")[2])
            theirs = float(theirs)
            printed = 1.01 * 10.0**-digits + 1e-12 * theirs
            if scope != "map" and module.startswith("edgedensity"):
                share, upper_left = share_and_upper_left_density(cover, int(scope))
                if module == "edgedensity":
                    check.that(abs(upper_left - theirs) <= printed, f"Class {scope}: r.li.{module} {theirs} is the density of left and upper sides, {upper_left:.6f}")
                    continue
                module, theirs, printed = "edgedensity", theirs * share, printed * share
            name, unit = of_map[module]
            if scope != "map":
                classes.add(scope)
                name = name.replace("Whole map", f"Class {scope}")
            ours = report[name] / unit
            check.that(abs(ours - theirs) <= printed, f"{name}: {ours:.6f}, r.li.{module} {theirs:.6f}, off by {abs(ours - theirs):.1e}")
    counted = {int(name.split()[1][:-1]) for name in report if name.startswith("Class ") and name.endswith("area")}
    check.that(counted == {int(name) for name in classes}, f"the report has the classes {sorted(counted)}")


FAR = numpy.int32(2**30)


def nearest_of_clumps(cells, clumps, is_candidate):
    nearest = {}
    for class_code in numpy.unique(cells):
        rows, columns = (place.astype(numpy.int32) for place in numpy.nonzero(is_candidate & (cells == class_code)))
        own = clumps[rows, columns]

        def squared_distances(first):
            some = slice(first, first + 200)
            squared = (rows[some, None] - rows[None]) ** 2 + (columns[some, None] - columns[None]) ** 2
            return own[some], numpy.where(own[some, None] == own[None], FAR, squared).min(axis=1)

        with ThreadPoolExecutor() as pool:
            for of_cells, squared in pool.map(squared_distances, range(0, len(rows), 200)):
                for clump, least in zip(of_cells, squared):
                    nearest[clump] = min(nearest.get(clump, FAR), least)
    return {clump: 10.0 * float(least) ** 0.5 for clump, least in nearest.items() if least < FAR}


def check_distances(check, work, patches, clump_of):
    nearest = {}
    with open(f"{work}/distances.txt") as lines:
        for line in lines:
            one, other, metres = line.split(",")[:3]
            if one != other:
                for clump in (int(one), int(other)):
                    nearest[clump] = min(nearest.get(clump, numpy.inf), float(metres))
    ours = {clump_of[number]: patch["nearest_metres"] for number, patch in patches.items()}
    ours = {clump: metres for clump, metres in ours.items() if metres is not None}
    clumps = numpy.pad(read(f"{work}/clumps_cut.tif"), 2)
    cells = numpy.pad(read(f"{work}/cut.tif"), 2).astype(int)
    differs = lambda rows, columns: numpy.roll(clumps, (rows, columns), axis=(0, 1)) != clumps
    beside_and_above = differs(0, 1) | differs(0, -1) | differs(1, 0)
    exact = nearest_of_clumps(cells, clumps, (clumps != 0) & (beside_and_above | differs(-1, 0)))
    as_grass = nearest_of_clumps(cells, clumps, (clumps != 0) & (beside_and_above | differs(2, 0)))
    for name, mine, other in (("ours and numpy", ours, exact), ("r.distance and numpy without the lower rims", nearest, as_grass)):
        off = max(abs(mine[clump] - other[clump]) for clump in mine) if mine.keys() == other.keys() else numpy.inf
        check.that(off <= 1e-5, f"distances of {len(mine)} patches, {name}: within {off:.1e} m")
    longer = [nearest[clump] - ours[clump] for clump in ours]
    is_longer = [metres > 1e-5 for metres in longer]
    check.that(min(longer) >= -1e-5, f"r.distance is longer than ours at {sum(is_longer)} patches, by {max(longer):.2f} m at most, and shorter at none")


def check_too_many_corners(check, work):
    reports, counts = [], []
    for smallest in (0, 200000):
        with open(f"{work}/large-{smallest}.json") as printed, open(f"{work}/large-{smallest}.geojson") as written:
            reports.append(json.load(printed))
            counts.append(len(json.load(written)["features"]))
    check.that(counts[0] == 0 < counts[1], f"3000 x 3000 cells have {counts[0]} features, and {counts[1]} from 200000 m2 on")
    check.that(reports[0]["values"] == reports[1]["values"], f"both have the same {len(reports[0]['values'])} rows in their report")
    check.that("not on the map, because" in reports[0]["notes"][0], f"the first note is: {reports[0]['notes'][0]}")


def compare(work):
    check = Check()
    check_too_many_corners(check, work)
    check_patches(check, work, "cover")
    check_patches(check, work, "dry")
    check_distances(check, work, *check_patches(check, work, "cut"))
    check_report(check, work)
    print("FAIL" if check.failed else "PASS")
    sys.exit(check.failed)


if sys.argv[1] == "run":
    run_op(*sys.argv[2:])
else:
    compare(sys.argv[2])
