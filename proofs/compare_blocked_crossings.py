# usage: compare_blocked_crossings.py <work directory of carve-lines.sh>
import json
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
CELL = 30.0
LEAST = 2.0


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)


def lines_of(name):
    return json.load(open(f"{work}/{name}-utm.json"))


transform = gdal.Open(f"{work}/roads.tif").GetGeoTransform()
alps, roads = read("alps"), read("roads")


def rise_near(ground, stream, at):
    # the largest rise on the way down, 3 cells to both sides of a place, and one more as its nearest cell can be the next one
    line = lines_of("streams")[stream]
    cells = [(int((transform[3] - y) // CELL), int((x - transform[0]) // CELL)) for x, y in line]
    place = int(numpy.argmin([numpy.hypot(x - at[0], y - at[1]) for x, y in line]))
    profile = numpy.array([ground[cell] for cell in cells[max(0, place - 4) : place + 5]])
    if ground[cells[0]] < ground[cells[-1]]:
        profile = profile[::-1]
    return (profile - numpy.minimum.accumulate(profile)).max()


failed = False


def result(name, text, passes):
    global failed
    failed |= not passes
    print(f"RESULT {name}: {text} {'PASS' if passes else 'FAIL'}")


found = {}
for name in ("roads", "alps", "culverts"):
    features = json.load(open(f"{work}/{name}-blocked.geojson"))["features"]
    found[name] = {
        (int(of["properties"]["road"]), int(of["properties"]["stream"])): of["properties"] | {"at": of["geometry"]["coordinates"]}
        for of in features
    }
lost = []
original, blocked = [abs(read(name)) for name in ("grass-area", "roads-grass")]
for number, site in enumerate(json.load(open(f"{work}/sites.json"))):
    around = tuple(slice(place - 1, place + 2) for place in site["lower"])
    if blocked[around].max() < 0.5 * original[around].max():
        lost.append(number)
missed = set(lost) - {road for road, _ in found["roads"]}
result("dams found", f"{len(found['roads'])} points, {len(lost)} roads below which r.watershed loses the stream, {len(missed)} of them missed", not missed and len(lost) >= len(json.load(open(f"{work}/sites.json"))) / 2)
heights = [of["dam_metres"] for of in found["roads"].values()]
over = max(of["dam_metres"] - rise_near(roads, pair[1], of["at"]) for pair, of in found["roads"].items())
result("heights of dams", f"{min(heights):.2f} to {max(heights):.2f} m, {over:.3f} m over the rise of the stream there at most", over <= 0.01)

made_up = [pair for pair, of in found["alps"].items() if rise_near(alps, pair[1], of["at"]) < of["dam_metres"] - 0.01]
result("without the embankments", f"{len(found['alps'])} points where the bare ground rises along the stream, {len(made_up)} elsewhere", not made_up)

for case in ("two", "three", "shared"):
    expected = json.load(open(f"{work}/{case}-expected.json"))
    features = json.load(open(f"{work}/{case}-blocked.geojson"))["features"]
    dams = {}
    for of in features:
        dams.setdefault(int(of["properties"]["road"]), []).append(of["properties"]["dam_metres"])
    clear = {road for road, dam in enumerate(expected) if dam is not None and dam >= LEAST + 0.5}
    no_dams = {road for road, dam in enumerate(expected) if dam is None or dam < LEAST - 0.5}
    missed, wrong = clear - set(dams), no_dams & set(dams)
    twice = [road for road, of in dams.items() if len(of) > 1]
    off = max(abs(of[0] - expected[road]) for road, of in dams.items() if road not in wrong)
    result(
        f"roads close together, {case}",
        f"{len(expected)} roads, {len(clear)} clear dams, {len(missed)} missed, {len(wrong)} points without a dam, {len(twice)} given twice, heights off by {off:.3f} m at most",
        not missed and not wrong and not twice and off <= 0.01,
    )
sites = json.load(open(f"{work}/sites.json"))
at_a_culvert = 0
for road, stream in sorted(found["culverts"]):
    site = sites[road]
    of = found["culverts"][road, stream]
    x, y = of["at"]
    cells_away = numpy.hypot((x - transform[0]) / CELL - 0.5 - site["column"], (transform[3] - y) / CELL - 0.5 - site["row"])
    on_bare_ground = (road, stream) in found["alps"]
    # the lowest way is searched 3 cells to each side of a crossing
    at_a_culvert += cells_away <= 3 and not on_bare_ground
    print(
        f"with the culverts carved, road {road} still dams stream {stream} by {of['dam_metres']:.2f} m, {cells_away:.1f} cells "
        f"from the culvert, {'a dam' if on_bare_ground else 'no dam'} without the embankment"
    )
result("with the culverts carved", f"{len(found['culverts'])} points, {at_a_culvert} made by a road within 3 cells of its culvert", at_a_culvert == 0)
sys.exit(failed)
