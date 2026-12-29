import resource
import subprocess
import sys
import time

import numpy as np

CELL = 0.2
WINDOW, DROPPED = 512, 32
KEPT = WINDOW - 2 * DROPPED
PART = 14 * KEPT
MEAN = np.array([105.08, 110.87, 101.82], "f4")[:, None, None]
STANDARD_DEVIATION = np.array([52.17, 45.38, 44.0], "f4")[:, None, None]


def run(program):
    started = time.time()
    status = subprocess.run(program, check=False).returncode
    mebibytes = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
    print(f"{time.time() - started:.0f} s after the stop, {mebibytes:.0f} MiB at most")
    if status or mebibytes > 1024:
        sys.exit(f"FAIL: exit {status}, {mebibytes:.0f} MiB")


def expect(photo, model, output):
    import onnxruntime
    from osgeo import gdal

    gdal.UseExceptions()
    averaged = gdal.Warp(
        "", photo, format="MEM", xRes=CELL, yRes=CELL, resampleAlg="average"
    )
    image = (averaged.ReadAsArray()[:3].astype("f4") - MEAN) / STANDARD_DEVIATION
    _, rows, columns = image.shape
    ends = [(0, 0)] + [(DROPPED, DROPPED + -side % KEPT) for side in (rows, columns)]
    image = np.pad(image, ends)
    options = onnxruntime.SessionOptions()
    options.intra_op_num_threads = 4
    session = onnxruntime.InferenceSession(
        model, options, providers=["CPUExecutionProvider"]
    )
    expected = np.zeros((rows + KEPT, columns + KEPT), bool)
    for row in range(0, rows, KEPT):
        for column in range(0, columns, KEPT):
            window = image[None, :, row : row + WINDOW, column : column + WINDOW]
            classes = session.run(None, {"image": window})[0][0].argmax(0)
            kept = classes[DROPPED:-DROPPED, DROPPED:-DROPPED]
            expected[row : row + KEPT, column : column + KEPT] = kept == 0
    np.save(output, expected[:rows, :columns])


def compare(expected_file, parts):
    expected = np.load(expected_file)
    rows, columns = expected.shape
    found = np.zeros_like(expected)
    corners = [
        (row, column)
        for row in range(0, rows, PART)
        for column in range(0, columns, PART)
    ]
    for index, (row, column) in enumerate(corners):
        height, width = min(PART, rows - row), min(PART, columns - column)
        bits = np.unpackbits(
            np.fromfile(f"{parts}/{index}.mask", "u1"), bitorder="little"
        )
        found[row : row + height, column : column + width] = bits[
            : height * width
        ].reshape(height, width)
    equal = (found == expected).mean()
    union = (found | expected).sum()
    print(
        f"{100 * equal:.3f}% of the cells equal, IoU {(found & expected).sum() / union:.4f}, {100 * expected.mean():.1f}% building"
    )
    if equal < 0.995:
        sys.exit("FAIL: another mask than onnxruntime in python")


match sys.argv[1]:
    case "run":
        run(sys.argv[2:])
    case "expect":
        expect(*sys.argv[2:])
    case "compare":
        compare(*sys.argv[2:])
