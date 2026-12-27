# usage: compare_drainage.py <work directory of drainage.sh>
import json
import sys

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = sys.argv[1]
CELL_AREA = 900.0
failures = []

# thresholds, set before the first comparison unless a measurement is named
# 0.9 square kilometres, where channels have formed at 30 m
STREAM_CELLS = 1000
# the rules differ only in how a depression or a flat is crossed, and a line over a wide flat may lie several cells off
STREAM_AGREEMENT = 0.90
# r.watershed sends a cell to its lowest reached neighbour and not to its steepest, which moves single paths on slopes
SINGLE_RANK = 0.90
# multiple flow spreads over the same lower neighbours with the same exponent in both
MULTIPLE_RANK = 0.95
# at 63 level and 61 graded walls of other sites fill crossed 5.0 and 5.1 cells off at the median, breach 1.4 and 3.6
NEARER_BY_CELLS = 1.0
# the site is a cell of the stream, so 1.5 takes in its eight neighbours
AT_THE_STREAM_CELLS = 1.5
# on 11 noise seeds breach kept 0.908 to 0.989 of the drop's path on the channel, fill 0.546 to 0.864
CHANNEL_AGREEMENT = 0.90


def read(name):
    dataset = gdal.Open(f"{work}/{name}.tif")
    return dataset.GetRasterBand(1).ReadAsArray().astype(float)


def expect(ok, text):
    print("ok  " if ok else "FAIL", text)
    if not ok:
        failures.append(text)


def within_one_cell(mask):
    padded = numpy.pad(mask, 1)
    rows, columns = mask.shape
    return numpy.logical_or.reduce(
        [padded[r : r + rows, c : c + columns] for r in range(3) for c in range(3)]
    )


def agreement(ours, theirs):
    # the share of each mask that lies within a cell of the other
    return (ours & within_one_cell(theirs)).sum() / ours.sum(), (theirs & within_one_cell(ours)).sum() / theirs.sum()


def ranks(values):
    _, inverse, counts = numpy.unique(values, return_inverse=True, return_counts=True)
    last = numpy.cumsum(counts)
    return (last - (counts - 1) / 2)[inverse]


ACCUMULATIONS = {
    "fill": ("accumulation-fill", CELL_AREA),
    "breach": ("accumulation-breach", CELL_AREA),
    "breach multiple": ("accumulation-breach-multiple", CELL_AREA),
    "r.watershed -s": ("grass-single", 1.0),
    "r.watershed": ("grass-multiple", 1.0),
}


def accumulation(name, method):
    layer, unit = ACCUMULATIONS[method]
    return abs(read(f"{name}-{layer}")) / unit


ESRI_STEPS = {0: (0, 0), 1: (0, 1), 2: (1, 1), 4: (1, 0), 8: (1, -1), 16: (0, -1), 32: (-1, -1), 64: (-1, 0), 128: (-1, 1)}


def outlets(codes):
    # the cell every cell drains to, by doubling the length of the followed path
    rows, columns = codes.shape
    row, column = numpy.mgrid[0:rows, 0:columns]
    receiver = numpy.zeros(codes.shape, dtype=int)
    for code, (down, right) in ESRI_STEPS.items():
        receiver[codes == code] = ((row + down) * columns + column + right)[codes == code]
    receiver = receiver.ravel()
    for _ in range(21):
        receiver = receiver[receiver]
    return receiver


alps = {method: accumulation("alps", method) for method in ACCUMULATIONS}
cells = alps["fill"].size
for depressions in ("fill", "breach"):
    codes = read(f"alps-direction-{depressions}")
    ends = numpy.unique(outlets(codes))
    row, column = numpy.unravel_index(ends, codes.shape)
    on_edge = (row == 0) | (column == 0) | (row == codes.shape[0] - 1) | (column == codes.shape[1] - 1)
    expect((codes.ravel()[ends] == 0).all() and on_edge.all(), f"{depressions}: every path ends at one of {ends.size} edge cells, no cycle")
    terminal = codes == 0
    drained = alps[depressions][terminal].sum()
    expect(drained == cells, f"{depressions}: {drained:.0f} of {cells} cells of area reach the outlets")
    if depressions == "breach":
        drained = alps["breach multiple"][terminal].sum()
        expect(abs(drained - cells) < 1e-6 * cells, f"breach multiple: {drained:.6f} of {cells} cells of area reach the outlets")

streams = {name: values >= STREAM_CELLS for name, values in alps.items()}
print("stream cells", {name: int(mask.sum()) for name, mask in streams.items()})
for ours, theirs, rank_threshold in (
    ("fill", "r.watershed -s", None),
    ("breach", "r.watershed -s", SINGLE_RANK),
    ("breach multiple", "r.watershed", MULTIPLE_RANK),
):
    of_ours, of_theirs = agreement(streams[ours], streams[theirs])
    ours_ranks, theirs_ranks = ranks(alps[ours].ravel()), ranks(alps[theirs].ravel())
    rank = numpy.corrcoef(ours_ranks, theirs_ranks)[0, 1]
    ratio = abs(numpy.log10(alps[ours] / alps[theirs]))
    text = (
        f"{ours} against {theirs}: {of_ours:.4f} of ours and {of_theirs:.4f} of theirs within one cell, "
        f"rank correlation {rank:.4f}, |log10 ratio| median {numpy.median(ratio):.4f}, 95% {numpy.quantile(ratio, 0.95):.3f}"
    )
    if rank_threshold is None:
        print("    ", text)
    else:
        expect(min(of_ours, of_theirs) >= STREAM_AGREEMENT and rank >= rank_threshold, text)

notes = json.load(open(f"{work}/walls.json"))
reach = 25
row, column = numpy.mgrid[-reach : reach + 1, -reach : reach + 1]
for crest in ("level", "graded"):
    kept, distances = {}, {}
    for method in ("fill", "breach", "r.watershed -s"):
        shares_by_set, distances_by_set = [], []
        for number, site_set in enumerate(notes["site sets"], 1):
            walled = accumulation(f"{crest}-{number}", method)
            shares, crossings = [], []
            for site in site_set["sites"]:
                window = (slice(site["row"] - reach, site["row"] + reach + 1), slice(site["column"] - reach, site["column"] + reach + 1))
                threshold = site["catchment"] / 2
                before, after = alps[method][window] >= threshold, walled[window] >= threshold
                shares.append(min(agreement(after, before)) if after.any() and before.any() else 0.0)
                under_wall = abs(row * site["along"][0] + column * site["along"][1]) <= 1.0
                crossings.append(numpy.hypot(row, column)[after & under_wall].min(initial=numpy.inf))
            shares_by_set.append(shares)
            distances_by_set.append(crossings)
        kept[method], distances[method] = numpy.concatenate(shares_by_set), numpy.concatenate(distances_by_set)
        medians = ", ".join(f"{numpy.median(crossings):.1f}" for crossings in distances_by_set)
        print(
            f"     {crest} walls, {method}: crosses {numpy.median(distances[method]):.1f} cells from the site at the median, by set {medians}, "
            f"within {AT_THE_STREAM_CELLS} at {(distances[method] <= AT_THE_STREAM_CELLS).sum()} of {distances[method].size}, "
            f"{kept[method].mean():.3f} of the stream within one cell of its line without the wall"
        )
    nearer_by = numpy.median(distances["fill"]) - numpy.median(distances["breach"])
    at_the_stream = {method: (values <= AT_THE_STREAM_CELLS).sum() for method, values in distances.items()}
    expect(
        nearer_by >= NEARER_BY_CELLS and at_the_stream["breach"] > at_the_stream["fill"] and kept["breach"].mean() > kept["fill"].mean(),
        f"{crest} walls: breach crosses nearer to the stream than fill, by {nearer_by:.1f} cells at the median, and keeps more of its line",
    )


def path_from(codes, steps, row, column):
    path = numpy.zeros(codes.shape, dtype=bool)
    while 0 <= row < codes.shape[0] and 0 <= column < codes.shape[1] and not path[row, column]:
        path[row, column] = True
        down, right = steps.get(int(codes[row, column]), (0, 0))
        row, column = row + down, column + right
    return path


# r.watershed numbers its directions counter clockwise from 1, north east
GRASS_STEPS = dict(enumerate([(-1, 1), (-1, 0), (-1, -1), (0, -1), (1, -1), (1, 0), (1, 1), (0, 1)], start=1))
START_ROW = 75
channel = numpy.zeros((300, 300), dtype=bool)
channel[numpy.arange(300), notes["channel"]] = True
channel[:START_ROW] = False
kept = {}
# tributaries of a noisy plain gather flow too, so what is compared is the path of a drop put into the channel
for name, codes, steps in (
    ("fill", read("plain-direction-fill"), ESRI_STEPS),
    ("breach", read("plain-direction-breach"), ESRI_STEPS),
    ("r.watershed -s", abs(read("plain-grass-direction")), GRASS_STEPS),
):
    path = path_from(codes, steps, START_ROW, notes["channel"][START_ROW])
    kept[name] = agreement(path, channel)
    print(f"     noisy plain, {name}: {kept[name][0]:.3f} of the path on the channel, {kept[name][1]:.3f} of the channel on the path")
expect(
    min(kept["breach"]) >= CHANNEL_AGREEMENT and min(kept["breach"]) > min(kept["fill"]),
    "noisy plain: breach follows the channel and fill does so less",
)

print(f"RESULT copernicus glo-30 in EPSG:32632 at 30 m, 1000 by 1000 cells: {'PASS' if not failures else 'FAIL'}")
sys.exit(1 if failures else 0)
