#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/zarr-write.sh
# writes zarr v3 stores with geoplumb run -o .zarr from the sources netcdf-write.sh uses, and the same sources with
# gdal_translate -of Zarr -co FORMAT=ZARR_V3.
# thresholds, fixed before the first run:
# gdal's read of every store equals gdal's read of its source bit for bit in every cell of every band, with the same size,
# sample types and crs, the geotransform gdal computes from the coordinates within 1e-9 of a cell, the same nodata for
# integer bands and nan for float bands, whose nodata cells are nan. gdal takes fill_value for the nodata of a v3 array, so
# it reports 0 for an integer band without nodata;
# zarr-python and xarray open every store, read the source's types, and xarray masks the source's nodata cells and no others;
# the coordinates of every store are within 1e-9 of a cell of the cell centers;
# geoplumb's zarr source reads every store back with every cell equal;
# every chunk file is gzip, and a chunk of nodata cells alone has none;
# a store that exists is replaced, and a directory that is no zarr store is refused and left as it was;
# geoplumb refuses a colour table, rotated cells and a crs cf has no grid mapping for, and leaves no store
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
command -v uv >/dev/null || { echo "INCONCLUSIVE: no uv to run zarr-python"; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

source "$(dirname "$0")/write_sources.sh"
write_sources "$work"
write_expected_arrays "$work"
{
  source_layers "$work"
  for name in "${names[@]}"; do
    for band in 1 2 3; do
      printf '[[layer]]\nname = "%s_%s"\nsource = { kind = "zarr", path = "%s/%s.zarr", array = "Band%s" }\n' \
        "$name" "$band" "$work" "$name" "$band"
    done
  done
} >"$work/layers.toml"

failed=0
for name in "${names[@]}"; do
  # uint8 is worldcover, whose colour table gdal_translate -colorinterp leaves in the file
  options=()
  [ "$name" = uint8 ] && options=(--dtype u8)
  for _ in write replace; do
    "$geoplumb" run "$work/layers.toml" "$name" "${options[@]}" -o "$work/$name.zarr" >"$work/$name.log" 2>&1 \
      || { cat "$work/$name.log"; echo "FAIL: geoplumb run $name"; exit 1; }
  done
  gdal_translate -q -of Zarr -co FORMAT=ZARR_V3 "$(source_file "$work" "$name")" "$work/gdal_$name.zarr" 2>"$work/gdal_$name.log" \
    || { cat "$work/gdal_$name.log"; echo "FAIL: gdal_translate -of Zarr $name"; exit 1; }
done
for name in palette rotated swiss; do
  options=()
  [ "$name" = palette ] && options=(--srcwin 18000,18000,40,40)
  if "$geoplumb" run "$work/layers.toml" "$name" "${options[@]}" -o "$work/$name.zarr" >"$work/$name.log" 2>&1 || [ -e "$work/$name.zarr" ]; then
    echo "FAIL: geoplumb wrote $name.zarr"; failed=1
  else
    echo "RESULT $name: refused, $(tail -n 1 "$work/$name.log") PASS"
  fi
done
mkdir "$work/papers.zarr" && echo kept >"$work/papers.zarr/letter.txt"
if "$geoplumb" run "$work/layers.toml" int16 -o "$work/papers.zarr" >"$work/papers.log" 2>&1 || [ "$(ls "$work/papers.zarr")" != letter.txt ]; then
  echo "FAIL: geoplumb replaced a directory that is no store"; failed=1
else
  echo "RESULT directory: refused, $(tail -n 1 "$work/papers.log") PASS"
fi
[ -z "$(find "$work" -maxdepth 1 -name '.tmp*')" ] || { echo "FAIL: a temp directory is left"; failed=1; }
for name in "${names[@]}"; do
  bands=1
  [ "$name" = two_types ] && bands=2
  [ "$name" = bands ] && bands=3
  for band in $(seq "$bands"); do
    "$geoplumb" run "$work/layers.toml" "${name}_$band" --dtype f64 -o "$work/back_${name}_$band.tif" >"$work/back.log" 2>&1 \
      || { cat "$work/back.log"; echo "FAIL: geoplumb run back ${name}_$band"; failed=1; }
  done
done

python3 -I - "$work" "${names[@]}" <<'EOF' || failed=1
import gzip
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
chunks = left_out = 0
for name in sys.argv[2:]:
    failures_before = len(failures)
    path = work / f"{name}.tif"
    source = gdal.Open(str(path if path.exists() else work / f"{name}.vrt"))
    shifts, cells_compared = [], 0
    for index in range(1, source.RasterCount + 1):
        dataset = gdal.Open(f'ZARR:"{work / name}.zarr":/Band{index}')
        band, source_band = dataset.GetRasterBand(1), source.GetRasterBand(index)
        cells, wanted, nodata = band.ReadAsArray(), source_band.ReadAsArray(), source_band.GetNoDataValue()
        shifts.append(max(abs(a - b) for a, b in zip(dataset.GetGeoTransform(), source.GetGeoTransform())))
        if shifts[-1] > 1e-9 * abs(source.GetGeoTransform()[5]):
            failures.append(f"{name}: geotransform {dataset.GetGeoTransform()}, the source's {source.GetGeoTransform()}")
        crs, source_crs = dataset.GetSpatialRef(), source.GetSpatialRef()
        if not crs.IsSame(source_crs) or crs.GetAuthorityCode(None) != source_crs.GetAuthorityCode(None):
            failures.append(f"{name}: crs {crs.GetName()}, the source's {source_crs.GetName()}")
        absent = numpy.zeros(wanted.shape, bool) if nodata is None else (wanted == nodata) | numpy.isnan(wanted)
        if wanted.dtype.kind == "f":
            wanted = numpy.where(absent, numpy.array(numpy.nan, wanted.dtype), wanted)
            nodata = numpy.nan
        elif nodata is None:
            nodata = 0
        if not numpy.array_equal(band.GetNoDataValue(), nodata, equal_nan=True):
            failures.append(f"{name}: band {index} has nodata {band.GetNoDataValue()}, the source {nodata}")
        unsigned = f"u{wanted.dtype.itemsize}"
        if cells.dtype != wanted.dtype or not numpy.array_equal(cells.view(unsigned), wanted.view(unsigned)):
            failures.append(f"{name}: band {index} is {cells.dtype} or differs from the source's {wanted.dtype}")
        cells_compared += cells.size
        back = gdal.Open(str(work / f"back_{name}_{index}.tif")).ReadAsArray()
        masked = numpy.where(absent, numpy.nan, wanted.astype(numpy.float64))
        if name == "south_up":
            back = back[::-1] if numpy.array_equal(back[0], masked[-1], equal_nan=True) else back
        if not numpy.array_equal(back, masked, equal_nan=True):
            failures.append(f"{name}: geoplumb's read of band {index} differs from the source")
        for first_row in range(0, wanted.shape[0], 512):
            for first_column in range(0, wanted.shape[1], 512):
                chunk = wanted[first_row:first_row + 512, first_column:first_column + 512]
                only_fill = bool(numpy.array_equal(chunk, numpy.full_like(chunk, nodata), equal_nan=True))
                stored = work / f"{name}.zarr/Band{index}/c/{first_row // 512}/{first_column // 512}"
                if stored.exists() == only_fill:
                    failures.append(f"{name}: band {index} chunk {first_row // 512} {first_column // 512} is {'' if only_fill else 'not '}stored")
                elif only_fill:
                    left_out += 1
                else:
                    gzip.decompress(stored.read_bytes())
                    chunks += 1
    print(f"RESULT {name}: {source.RasterCount} bands, {source.RasterXSize} x {source.RasterYSize}, {cells_compared} cells equal, "
          f"geotransform within {max(shifts):.2g} {'PASS' if len(failures) == failures_before else 'FAIL'}")
print(f"RESULT chunks: {chunks} gzip chunks, {left_out} of fill values left out {'PASS' if not failures and left_out else 'FAIL'}")
if not left_out:
    failures.append("no source has a chunk of nodata cells alone")
for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF

mkdir "$work/python" && cat >"$work/python/stores.py" <<'EOF'
import sys
import warnings
from pathlib import Path

import numpy
import xarray
import zarr

warnings.filterwarnings("ignore", message="Failed to open Zarr store with consolidated metadata")
warnings.filterwarnings("ignore", message=".*onsolidated metadata")
work, names = Path(sys.argv[1]), sys.argv[2:]
failures, refused = [], []
for name in names:
    expected = numpy.load(work / f"{name}.npz")
    group = zarr.open_group(work / f"{name}.zarr", mode="r")
    dataset = xarray.open_zarr(work / f"{name}.zarr", consolidated=False)
    for band in expected.files:
        if not band.startswith("Band"):
            continue
        wanted, absent = expected[band], expected[f"absent_{band}"]
        if group[band].dtype != wanted.dtype or not numpy.array_equal(group[band][:][~absent], wanted[~absent]):
            failures.append(f"{name} {band}: zarr-python's type or cells differ")
        values = dataset[band].values
        if not numpy.array_equal(numpy.isnan(values), absent) or not numpy.array_equal(values[~absent], wanted[~absent].astype(values.dtype)):
            failures.append(f"{name} {band}: xarray's cells differ")
    y, x = dataset["Band1"].dims
    for axis, centers in [(group[x][:], expected["x"]), (group[y][:], expected["y"])]:
        if numpy.abs(axis - centers).max() > 1e-9 * abs(centers[1] - centers[0]):
            failures.append(f"{name}: coordinates are {numpy.abs(axis - centers).max()} off the cell centers")
    try:
        zarr.open_group(work / f"gdal_{name}.zarr", mode="r")[f"gdal_{name}"][:]
    except Exception as error:
        refused.append(f"{name}: {type(error).__name__} {error}")
print(f"zarr-python {zarr.__version__} fails on {len(refused)} of gdal_translate's {len(names)} stores: {refused[:1]}")
print(f"RESULT python: zarr-python and xarray read {len(names)} stores {'FAIL' if failures else 'PASS'}")
for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
uv run --no-project -q --with zarr --with xarray python -I "$work/python/stores.py" "$work" "${names[@]}" || failed=1

if [ "$failed" = 0 ]; then echo "PROOF PASS"; else echo "PROOF FAIL: see the FAIL lines above"; exit 1; fi
