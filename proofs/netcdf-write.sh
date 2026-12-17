#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/netcdf-write.sh
# writes classic netcdf files with geoplumb run -o .nc from windows of copernicus glo-30 n46 e007 and esa worldcover, in
# every sample type geoplumb has, in degrees, utm 32n, laea europe and lambert-93, with one band, three bands and bands of
# two types, with cells that are not square and with rows from south to north, and the same sources with
# gdal_translate -of netCDF -co FORMAT=NC2.
# thresholds, fixed before the first run:
# a file with no uint32 band is cdf-2 and one with a uint32 band cdf-5, as ncdump -k names them;
# gdal's read of every file equals gdal's read of its source bit for bit in every cell of every band, with the same size,
# sample types, crs and geotransform, within 1e-9 of a cell where gdal computes it from the coordinates, for uint32 and
# for rows from south to north, the same nodata for integer bands and nan for float bands, whose nodata cells are nan,
# and band variables named as gdal_translate names them. gdal opens cdf-5 only through its multidimensional api;
# the coordinates of every file are within 1e-9 of a cell of the cell centers;
# netcdf4-python masks the source's nodata cells and no others and reads every other cell equal, in the same type;
# geoplumb's netcdf source reads every file back with every cell equal;
# geoplumb refuses a colour table, rotated cells, a crs cf has no grid mapping for and a cell with the type's default fill
# value in a band without nodata, and leaves no file;
# gdal_translate changes the sample type or a cell of at least one source, which shows what the comparison can find
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
command -v uv >/dev/null || { echo "INCONCLUSIVE: no uv to run netcdf4-python"; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

source "$(dirname "$0")/write_sources.sh"
write_sources "$work"
write_expected_arrays "$work"
refused=(palette rotated default_fill swiss)
{
  source_layers "$work"
  for name in "${names[@]}"; do
    for band in 1 2 3; do
      printf '[[layer]]\nname = "%s_%s"\nsource = { kind = "netcdf", path = "%s/%s.nc", variable = "Band%s" }\n' \
        "$name" "$band" "$work" "$name" "$band"
    done
  done
} >"$work/layers.toml"

for name in "${names[@]}"; do
  # uint8 is worldcover, whose colour table gdal_translate -colorinterp leaves in the file
  options=()
  [ "$name" = uint8 ] && options=(--dtype u8)
  "$geoplumb" run "$work/layers.toml" "$name" "${options[@]}" -o "$work/$name.nc" >"$work/$name.log" 2>&1 \
    || { cat "$work/$name.log"; echo "FAIL: geoplumb run $name"; exit 1; }
  gdal_translate -q -of netCDF -co FORMAT=NC2 "$(source_file "$work" "$name")" "$work/gdal_$name.nc" 2>"$work/gdal_$name.log" \
    || { cat "$work/gdal_$name.log"; echo "FAIL: gdal_translate -of netCDF $name"; exit 1; }
  echo "$name $(ncdump -k "$work/$name.nc")" >>"$work/kinds.txt"
done
failed=0
for name in "${refused[@]}"; do
  options=()
  [ "$name" = palette ] && options=(--srcwin 18000,18000,40,40)
  if "$geoplumb" run "$work/layers.toml" "$name" "${options[@]}" -o "$work/$name.nc" >"$work/$name.log" 2>&1 || [ -e "$work/$name.nc" ]; then
    echo "FAIL: geoplumb wrote $name.nc"; failed=1
  else
    echo "RESULT $name: refused, $(tail -n 1 "$work/$name.log") PASS"
  fi
done
for name in "${names[@]}"; do
  bands=1
  [ "$name" = two_types ] && bands=2
  [ "$name" = bands ] && bands=3
  for band in $(seq "$bands"); do
    "$geoplumb" run "$work/layers.toml" "${name}_$band" -o "$work/back_${name}_$band.tif" >"$work/back.log" 2>&1 \
      || { cat "$work/back.log"; echo "FAIL: geoplumb run back ${name}_$band"; failed=1; }
  done
done

python3 -I - "$work" "${names[@]}" <<'EOF' || failed=1
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
work = Path(sys.argv[1])
names = sys.argv[2:]
kinds = dict(line.split(" ", 1) for line in (work / "kinds.txt").read_text().splitlines())
failures = []
gdal_changes = []


def opened_source(name):
    path = work / f"{name}.tif"
    return gdal.Open(str(path if path.exists() else work / f"{name}.vrt"))


class Band:
    def __init__(self, name, cells, nodata):
        self.name, self.cells, self.nodata = name, cells, nodata


def classic(path, band_count):
    subdatasets = [name for name, _ in gdal.Open(str(path)).GetSubDatasets()]
    datasets = [gdal.Open(name) for name in subdatasets] if len(subdatasets) > 1 else [gdal.Open(str(path))]
    bands = [Band(dataset.GetRasterBand(1).GetMetadataItem("NETCDF_VARNAME"), dataset.ReadAsArray(),
                  dataset.GetRasterBand(1).GetNoDataValue()) for dataset in datasets]
    return datasets[0].GetGeoTransform(), datasets[0].GetSpatialRef(), bands


def multidimensional(path, band_count):
    root = gdal.OpenEx(f'NETCDF:"{path}"', gdal.OF_MULTIDIM_RASTER).GetRootGroup()
    arrays = [root.OpenMDArray(f"Band{band + 1}") for band in range(band_count)]
    dataset = arrays[0].AsClassicDataset(1, 0)
    return dataset.GetGeoTransform(), dataset.GetSpatialRef(), [
        Band(array.GetName(), array.ReadAsArray(), array.GetNoDataValueAsDouble()) for array in arrays]


def bits(cells):
    return cells.view(f"u{cells.dtype.itemsize}")


for name in names:
    failures_before = len(failures)
    source = opened_source(name)
    count = source.RasterCount
    wanted_kind = "cdf5" if name == "uint32" else "64-bit offset"
    if kinds[name] != wanted_kind:
        failures.append(f"{name}: ncdump -k says {kinds[name]}, not {wanted_kind}")
    read = multidimensional if name == "uint32" else classic
    geotransform, crs, bands = read(work / f"{name}.nc", count)
    expected = list(source.GetGeoTransform())
    sources = [source.GetRasterBand(band + 1).ReadAsArray() for band in range(count)]
    if name == "south_up":
        # gdal's netcdf driver turns rows stored from south to north
        expected[3], expected[5] = expected[3] + source.RasterYSize * expected[5], -expected[5]
        sources = [cells[::-1] for cells in sources]
    largest_shift = max(abs(a - b) for a, b in zip(geotransform, expected))
    limit = 0 if read is classic and name != "south_up" else 1e-9 * abs(expected[1])
    if largest_shift > limit:
        failures.append(f"{name}: geotransform {geotransform}, the source's {expected}")
    if not crs.IsSame(source.GetSpatialRef()) or crs.GetAuthorityCode(None) != source.GetSpatialRef().GetAuthorityCode(None):
        failures.append(f"{name}: crs {crs.GetName()}, the source's {source.GetSpatialRef().GetName()}")
    if len(bands) != count:
        failures.append(f"{name}: {len(bands)} bands of {count}")
    cells_compared = 0
    gdal_bands = classic(work / f"gdal_{name}.nc", count)[2]
    for index, (band, wanted, theirs) in enumerate(zip(bands, sources, gdal_bands)):
        nodata = source.GetRasterBand(index + 1).GetNoDataValue()
        if band.name != theirs.name:
            failures.append(f"{name}: band {index + 1} is {band.name}, gdal_translate's is {theirs.name}")
        if band.cells.dtype != wanted.dtype:
            failures.append(f"{name}: band {index + 1} is {band.cells.dtype}, the source's {wanted.dtype}")
            continue
        if wanted.dtype.kind == "f":
            if nodata is not None and not numpy.isnan(nodata):
                wanted = numpy.where(wanted == nodata, numpy.array(numpy.nan, wanted.dtype), wanted)
            nodata = numpy.nan
        # gdal takes the type's default fill value for the nodata of a variable that names none
        default_fill = {"int16": -32767, "int32": -2147483647}.get(str(wanted.dtype)) if nodata is None else nodata
        if not numpy.array_equal([band.nodata is None, band.nodata or 0], [default_fill is None, default_fill or 0], equal_nan=True):
            failures.append(f"{name}: band {index + 1} has nodata {band.nodata}, the source {nodata}")
        differing = int((bits(band.cells) != bits(wanted)).sum())
        cells_compared += wanted.size
        if differing:
            failures.append(f"{name}: {differing} cells of band {index + 1} differ from the source")
        back = gdal.Open(str(work / f"back_{name}_{index + 1}.tif")).ReadAsArray()
        masked = sources[index].astype(numpy.float64)
        if nodata is not None and not numpy.isnan(nodata):
            masked[sources[index] == nodata] = numpy.nan
        elif wanted.dtype.kind == "f":
            masked = wanted.astype(numpy.float64)
        if not numpy.array_equal(back, masked, equal_nan=True):
            failures.append(f"{name}: geoplumb's read of band {index + 1} differs from the source")
        if theirs.cells.dtype != wanted.dtype:
            lost = int((theirs.cells.astype(numpy.float64) != sources[index].astype(numpy.float64)).sum())
            gdal_changes.append(f"{name} {wanted.dtype} to {theirs.cells.dtype} with {lost} cells changed")
    print(f"RESULT {name}: {kinds[name]}, {count} of {[str(cells.dtype) for cells in sources]}, {source.RasterXSize} x "
          f"{source.RasterYSize}, {cells_compared} cells equal, geotransform within {largest_shift:.2g} "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")
print(f"gdal_translate -of netCDF -co FORMAT=NC2, with a warning and exit code 0: {'; '.join(gdal_changes)}")
if not gdal_changes:
    failures.append("gdal_translate changed no source")
for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF

mkdir "$work/python" && cat >"$work/python/masks.py" <<'EOF'
import sys
from pathlib import Path

import netCDF4
import numpy
import xarray

work, names = Path(sys.argv[1]), sys.argv[2:]
failures = []
for name in names:
    wanted_file = numpy.load(work / f"{name}.npz")
    dataset = netCDF4.Dataset(work / f"{name}.nc")
    grid = xarray.open_dataset(work / f"{name}.nc")
    for band in wanted_file.files:
        if not band.startswith("Band"):
            continue
        wanted, absent = wanted_file[band], wanted_file[f"absent_{band}"]
        read = dataset[band][:]
        if read.dtype != wanted.dtype or not numpy.array_equal(numpy.ma.getmaskarray(read) | numpy.isnan(read.filled(0)), absent):
            failures.append(f"{name} {band}: netcdf4-python's type {read.dtype} or mask differs")
        elif not numpy.array_equal(read.data[~absent], wanted[~absent]):
            failures.append(f"{name} {band}: netcdf4-python's cells differ")
        values = grid[band].values
        if not numpy.array_equal(numpy.isnan(values), absent) or not numpy.array_equal(values[~absent], wanted[~absent].astype(values.dtype)):
            failures.append(f"{name} {band}: xarray's cells differ")
    y, x = (dataset[dimension.name][:] for dimension in dataset["Band1"].get_dims())
    for axis, centers in [(x, wanted_file["x"]), (y, wanted_file["y"])]:
        if numpy.abs(axis - centers).max() > 1e-9 * abs(centers[1] - centers[0]):
            failures.append(f"{name}: coordinates are {numpy.abs(axis - centers).max()} off the cell centers")
print(f"RESULT python: netcdf4-python and xarray read {len(names)} files {'FAIL' if failures else 'PASS'}")
for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
uv run --no-project -q --with netcdf4 --with xarray python -I "$work/python/masks.py" "$work" "${names[@]}" || failed=1

if [ "$failed" = 0 ]; then echo "PROOF PASS"; else echo "PROOF FAIL: see the FAIL lines above"; exit 1; fi
