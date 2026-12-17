#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/chunk-codecs.sh
# the zarr source on blosc chunks and the netcdf source on zstd and bzip2 chunks, on the packed int16 sst of noaa oisst
# 2024-01-01 in 180 by 360 chunks. zarr-python writes zarr v3 and v2 arrays with each of blosc's lz4, lz4hc, zstd, zlib
# and blosclz under no shuffle, byte shuffle and bit shuffle, as float32, float64 and uint8, at level 0, in blocks of
# 4 KiB, in shards, as noise that blosc stores uncompressed and through zarr-python's numcodecs wrapper. netCDF4-python
# writes netcdf-4 files with zstd and bzip2, with and without shuffle and fletcher32, and h5py with hdf5plugin writes
# plain hdf5 with dimension scales. each array passes when size, geotransform and every cell of `geoplumb run` equal
# gdal's read of the same array turned north up, a nan standing for gdal's nodata. gdal opens no array with the codec
# numcodecs.blosc, so that one is compared with zarr-python's read. then five chunks lose half of their bytes and each
# has to fail the read
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
# netcdf-c installs its zstd and bzip2 filters here, hdf5 looks in /usr/local/hdf5/lib/plugin unless told
export HDF5_PLUGIN_PATH=${HDF5_PLUGIN_PATH:-/usr/lib64/hdf5/plugin}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "${oisst_days[0]}"
command -v uv >/dev/null || { echo "INCONCLUSIVE: uv runs zarr-python, netCDF4-python and h5py to write the files"; exit 1; }

uv run -q --no-project --python 3.13 --with zarr==3.4.2 --with numcodecs==0.17.1 --with netCDF4==1.7.5.1.post1 \
  --with h5py==3.16.0 --with hdf5plugin==7.1.0 python -I - "${oisst_days[0]}" "$work" <<'PYTHON' || exit 2
import sys
import warnings
from collections import Counter
from pathlib import Path

import h5py
import hdf5plugin
import netCDF4
import numcodecs
import numpy
import zarr
from zarr.codecs import BloscCodec
from zarr.codecs.numcodecs import Blosc as NumcodecsWrapper

warnings.filterwarnings("ignore")
source, work = sys.argv[1], Path(sys.argv[2])
with netCDF4.Dataset(source) as day:
    day.set_auto_maskandscale(False)
    packed, lat, lon = day["sst"][0, 0], day["lat"][:].astype("f8"), day["lon"][:].astype("f8")
kelvin = numpy.where(packed == -999, numpy.nan, packed * 0.01 + 273.15)
noise = numpy.random.default_rng(1).integers(-32768, 32767, packed.shape, dtype="i2")
chunks = (180, 360)
layers, pairs = [], []


def add(name, kind, path, array, theirs):
    key = {"zarr": "array", "netcdf": "variable"}[kind]
    layers.append(f'[[layer]]\nname = "{name}"\nsource = {{ kind = "{kind}", path = "{path}", {key} = "{array}" }}\n')
    pairs.append(f"{name}|{path}|{array}|{theirs}")


stores = {}
for version in (2, 3):
    path = work / f"v{version}.zarr"
    root = stores[version] = zarr.open_group(path, mode="w", zarr_format=version)
    for name, values, units in (("lat", lat, "degrees_north"), ("lon", lon, "degrees_east")):
        named = {"dimension_names": [name]} if version == 3 else {}
        coordinate = root.create_array(name, data=values, compressors=None, **named)
        coordinate.attrs["units"] = units
        if version == 2:
            coordinate.attrs["_ARRAY_DIMENSIONS"] = [name]


def zarr_array(version, name, values, compressor, theirs="gdal", **options):
    if version == 3:
        options["dimension_names"] = ["lat", "lon"]
    array = stores[version].create_array(
        name, shape=values.shape, dtype=values.dtype, chunks=chunks, compressors=compressor, **options
    )
    if version == 2:
        array.attrs["_ARRAY_DIMENSIONS"] = ["lat", "lon"]
    array[:] = values
    if theirs == "zarr-python":
        numpy.save(work / f"v{version}-{name}.npy", array[:].astype("f8"))
    add(f"v{version}-{name}", "zarr", work / f"v{version}.zarr", name, theirs)


v3_shuffles = ("noshuffle", "shuffle", "bitshuffle")
for cname in ("lz4", "lz4hc", "zstd", "zlib", "blosclz"):
    for number, shuffle in enumerate(v3_shuffles):
        zarr_array(3, f"{cname}-{shuffle}", packed, BloscCodec(cname=cname, clevel=5, shuffle=shuffle))
        zarr_array(2, f"{cname}-{shuffle}", packed, numcodecs.Blosc(cname=cname, clevel=5, shuffle=number))
as_bytes = (packed & 255).astype("u1")
for dtype, values in (("float32", kelvin.astype("f4")), ("float64", kelvin), ("uint8", as_bytes)):
    for shuffle in ("shuffle", "bitshuffle"):
        zarr_array(3, f"{dtype}-{shuffle}", values, BloscCodec(cname="lz4", shuffle=shuffle))
zarr_array(3, "level-0", packed, BloscCodec(cname="zstd", clevel=0, shuffle="shuffle"))
zarr_array(3, "noise", noise, BloscCodec(cname="lz4", clevel=5, shuffle="noshuffle"))
for cname in ("lz4", "zstd"):
    zarr_array(3, f"{cname}-4-kib-blocks", packed, BloscCodec(cname=cname, shuffle="shuffle", blocksize=4096))
zarr_array(3, "sharded", packed, BloscCodec(cname="zstd", shuffle="bitshuffle"), shards=(360, 720))
zarr_array(3, "numcodecs-wrapper", packed, NumcodecsWrapper(cname="lz4", clevel=5, shuffle=1), theirs="zarr-python")

headers = Counter()
for store in ("v2.zarr", "v3.zarr"):
    for chunk in (work / store).rglob("*"):
        parts = chunk.relative_to(work / store).parts
        if not chunk.is_file() or parts[0] in ("lat", "lon", "sharded") or parts[-1].startswith((".z", "zarr.json")):
            continue
        header = chunk.read_bytes()[:16]
        flags, size, block = header[2], *numpy.frombuffer(header[4:12], "<u4")
        headers["chunks"] += 1
        if flags & 2:
            headers["stored uncompressed"] += 1
            continue
        headers["split blocks" if not flags & 16 else "unsplit blocks"] += 1
        headers["more than one block"] += int(size > block)
print("blosc headers: " + ", ".join(f"{count} {name}" for name, count in headers.items()))
for wanted in ("stored uncompressed", "split blocks", "unsplit blocks", "more than one block"):
    assert headers[wanted], f"no chunk has {wanted}"


def netcdf_file(name, values, **compression):
    path = work / f"{name}.nc"
    with netCDF4.Dataset(path, "w") as dataset:
        dataset.createDimension("lat", len(lat))
        dataset.createDimension("lon", len(lon))
        for axis, coordinates, units in (("lat", lat, "degrees_north"), ("lon", lon, "degrees_east")):
            variable = dataset.createVariable(axis, "f8", (axis,), **compression)
            variable.units, variable[:] = units, coordinates
        sst = dataset.createVariable("sst", values.dtype, ("lat", "lon"), chunksizes=chunks, fill_value=values.dtype.type(-999), **compression)
        sst.set_auto_maskandscale(False)
        if values.dtype == "i2":
            sst.scale_factor = numpy.float32(0.01)
        sst[:] = values
    add(name, "netcdf", path, "sst", "gdal")


for codec in ("zstd", "bzip2"):
    for shuffle in (False, True):
        netcdf_file(f"netcdf4-{codec}{'-shuffle' * shuffle}", packed, compression=codec, shuffle=shuffle)
    netcdf_file(f"netcdf4-{codec}-fletcher32", packed, compression=codec, shuffle=True, fletcher32=True)
    netcdf_file(f"netcdf4-{codec}-float32", kelvin.astype("f4"), compression=codec)

for codec, options in (("zstd", hdf5plugin.Zstd(clevel=9)), ("bzip2", hdf5plugin.BZip2(blocksize=1))):
    path = work / f"h5py-{codec}.h5"
    with h5py.File(path, "w") as plain:
        for axis, coordinates, units in (("lat", lat, b"degrees_north"), ("lon", lon, b"degrees_east")):
            plain[axis] = coordinates
            plain[axis].attrs["units"] = units
            plain[axis].make_scale(axis)
        sst = plain.create_dataset("sst", data=packed, chunks=chunks, shuffle=True, **options)
        for index, axis in enumerate(("lat", "lon")):
            sst.dims[index].attach_scale(plain[axis])
    add(f"h5py-{codec}", "netcdf", path, "sst", "gdal")

(work / "layers.toml").write_text("\n".join(layers))
(work / "pairs.txt").write_text("\n".join(pairs) + "\n")

# each chunk cut to half its length, in copies of one array per codec
damaged = []
for version, name in ((3, "lz4-shuffle"), (3, "zstd-noshuffle"), (2, "zlib-bitshuffle")):
    chunk = next((work / f"v{version}.zarr" / name).rglob("c/0/0" if version == 3 else "0.0"))
    damaged.append(f"v{version}-{name}|{chunk}|0|{chunk.stat().st_size // 2}|blosc chunk is damaged")
for codec in ("zstd", "bzip2"):
    path = work / f"netcdf4-{codec}.nc"
    with h5py.File(path) as file:
        stored = file["sst"].id.get_chunk_info(0)
    damaged.append(f"netcdf4-{codec}|{path}|{stored.byte_offset + stored.size // 2}|{stored.size // 2}|{codec} chunk")
(work / "damaged.txt").write_text("\n".join(damaged) + "\n")
PYTHON

while IFS='|' read -r name _; do
  "$geoplumb" run "$work/layers.toml" "$name" --bbox 0,-90,360,90 --format gtiff -o "$work/$name.tif" \
    || { echo "FAIL: geoplumb run $name"; exit 1; }
done <"$work/pairs.txt"

python3 -I - "$work" <<'PYTHON'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = 0
for line in (work / "pairs.txt").read_text().splitlines():
    name, path, array, reader = line.split("|")
    ours = gdal.Open(str(work / f"{name}.tif"))
    cells = ours.GetRasterBand(1).ReadAsArray().astype("f8")
    ours_nodata = ours.GetRasterBand(1).GetNoDataValue()
    ours_absent = numpy.isnan(cells) | (cells == ours_nodata if ours_nodata is not None else False)
    problems = []
    if reader == "gdal":
        theirs = gdal.Open(f'NETCDF:"{path}":{array}' if not path.endswith(".zarr") else f'ZARR:"{path}":/{array}')
        band = theirs.GetRasterBand(1)
        expected = band.ReadAsArray().astype("f8")
        nodata = band.GetNoDataValue()
        absent = numpy.isnan(expected) | (expected == nodata if nodata is not None else False)
        expected = expected * (band.GetScale() or 1.0) + (band.GetOffset() or 0.0)
        transform = list(theirs.GetGeoTransform())
        if transform[5] > 0:
            # gdal's zarr driver keeps rows stored south to north, geoplumb serves every grid north up
            expected, absent = expected[::-1], absent[::-1]
            transform[3] += transform[5] * len(expected)
            transform[5] = -transform[5]
        if any(abs(a - b) > 1e-9 for a, b in zip(ours.GetGeoTransform(), transform)):
            problems.append(f"geotransform {ours.GetGeoTransform()} against {tuple(transform)}")
    else:
        # zarr-python keeps the array's row order, south to north
        expected = numpy.load(work / f"{name}.npy")[::-1]
        absent = numpy.isnan(expected)
    if cells.shape != expected.shape:
        problems.append(f"size {cells.shape} against {expected.shape}")
    else:
        different = int((~((cells == expected) | (ours_absent & absent))).sum())
        if different:
            problems.append(f"{different} cells differ")
    failures += bool(problems)
    verdict = "FAIL " + ", ".join(problems) if problems else f"PASS {cells.size} cells equal, {int(absent.sum())} nodata"
    print(f"RESULT {name} against {reader}: {verdict}")
print(f"{failures} of the arrays above fail" if failures else "every array equal")
sys.exit(1 if failures else 0)
PYTHON
compared=$?

damaged=0
while IFS='|' read -r name file offset length message; do
  if [ "$offset" = 0 ]; then
    truncate -s "$length" "$file"
  else
    dd if=/dev/zero of="$file" bs=1 seek="$offset" count="$length" conv=notrunc status=none
  fi
  if error=$("$geoplumb" run "$work/layers.toml" "$name" --bbox 0,-90,360,90 --format gtiff -o "$work/damaged.tif" 2>&1); then
    echo "RESULT $name with half of a chunk lost: FAIL, it reads"; damaged=1
  elif [[ $error == *"$message"* ]]; then
    echo "RESULT $name with half of a chunk lost: PASS, $(tail -n 1 <<<"$error" | sed "s|$work/||g")"
  else
    echo "RESULT $name with half of a chunk lost: FAIL, $error"; damaged=1
  fi
done <"$work/damaged.txt"

if [ "$compared" = 0 ] && [ "$damaged" = 0 ]; then echo "PROOF PASS"; else echo "PROOF FAIL"; exit 1; fi
