#!/usr/bin/env bash
# usage: bash make_fixtures.sh
set -euo pipefail
cd "$(dirname "$0")"
uv run -q --no-project --python 3.13 --with numcodecs==0.17.1 --with netCDF4==1.7.5.1.post1 python -I - <<'PYTHON'
from pathlib import Path

import netCDF4
import numcodecs
import numpy

rows, columns = 16, 32
cells = (numpy.arange(rows)[:, None] * 100 + numpy.arange(columns)).astype("<f4")
for name, options in {
    "lz4-shuffle": {"cname": "lz4", "shuffle": 1},
    "lz4hc-bitshuffle": {"cname": "lz4hc", "shuffle": 2},
    "blosclz-shuffle": {"cname": "blosclz", "shuffle": 1},
    "zlib-noshuffle": {"cname": "zlib", "shuffle": 0},
    "zstd-bitshuffle": {"cname": "zstd", "shuffle": 2},
    "stored": {"cname": "lz4", "clevel": 0},
}.items():
    Path(f"{name}.blosc").write_bytes(numcodecs.Blosc(**options).encode(cells))
for codec in ("zstd", "bzip2"):
    with netCDF4.Dataset(f"{codec}.nc", "w") as dataset:
        for name, values, units in (
            ("lat", 15.5 - numpy.arange(rows), "degrees_north"),
            ("lon", 0.5 + numpy.arange(columns), "degrees_east"),
        ):
            dataset.createDimension(name, len(values))
            variable = dataset.createVariable(name, "f8", (name,))
            variable.units, variable[:] = units, values
        field = dataset.createVariable("field", "f4", ("lat", "lon"), chunksizes=(8, 16), compression=codec, shuffle=True)
        field[:] = cells
PYTHON
