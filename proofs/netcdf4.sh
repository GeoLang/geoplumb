#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/netcdf4.sh
# the netcdf source on netcdf-4 and plain hdf5 files against gdal_translate NETCDF:"file":var -unscale -ot Float64:
# noaa oisst v2.1 (packed int16, deflate and shuffle, time and zlev ahead of lat and lon, longitudes 0 to 360) on its
# own grid, through the -180 to 180 grid geoplumb serves it on, and over http range requests from ncei, and an era5
# 2 m temperature crop. then a netcdf-4 stack of three oisst days with sst and anom as two depths, chunked 180 by 360,
# read at day 3 depth 1, and the same stack rewritten by h5py as plain hdf5 with dimension scales and fletcher32 at
# superblock 0 and 3. each pair passes when size, geotransform, crs and every cell are equal, a nan standing for
# gdal's nodata
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "${oisst_days[@]}" "$era5"
command -v uv >/dev/null || { echo "INCONCLUSIVE: uv runs h5py to write the plain hdf5 files"; exit 1; }
oisst_url=https://www.ncei.noaa.gov/data/sea-surface-temperature-optimum-interpolation/v2.1/access/avhrr/202401/oisst-avhrr-v02r01.20240101.nc

python3 -I - "$work/stack.nc" "${oisst_days[@]}" <<'EOF' || exit 2
import sys
import numpy
from osgeo import gdal
gdal.UseExceptions()
output, *days = sys.argv[1:]
roots = [gdal.OpenEx(day, gdal.OF_MULTIDIM_RASTER).GetRootGroup() for day in days]
stack = gdal.GetDriverByName("netCDF").CreateMultiDimensional(output, [], ["FORMAT=NC4"]).GetRootGroup()
def coordinate(name, values, units):
    dimension = stack.CreateDimension(name, None, None, len(values))
    array = stack.CreateMDArray(name, [dimension], gdal.ExtendedDataType.Create(gdal.GDT_Float64))
    array.Write(values.astype("float64"))
    if units:
        array.CreateAttribute("units", [], gdal.ExtendedDataType.CreateString()).Write(units)
    return dimension
dimensions = [
    coordinate("time", numpy.concatenate([root.OpenMDArray("time").ReadAsArray() for root in roots]),
               "days since 1978-01-01 12:00:00"),
    coordinate("depth", numpy.array([0.0, 1.0]), None),
    coordinate("lat", roots[0].OpenMDArray("lat").ReadAsArray(), "degrees_north"),
    coordinate("lon", roots[0].OpenMDArray("lon").ReadAsArray(), "degrees_east"),
]
sst = stack.CreateMDArray("sst", dimensions, gdal.ExtendedDataType.Create(gdal.GDT_Int16),
                          ["BLOCKSIZE=1,1,180,360", "COMPRESS=DEFLATE"])
sst.SetNoDataValueDouble(-999)
sst.SetScale(0.01)
sst.SetOffset(0.0)
sst.Write(numpy.stack([
    numpy.stack([root.OpenMDArray(name).ReadAsArray()[0, 0] for name in ("sst", "anom")]) for root in roots
]))
EOF

for library_version in earliest latest; do
  uv run -q --no-project --with h5py python -I - "$work/stack.nc" "$work/plain-$library_version.h5" "$library_version" <<'EOF' || exit 2
import sys
import h5py
stack_path, output, library_version = sys.argv[1:]
with h5py.File(stack_path, "r") as stack, h5py.File(output, "w", libver=library_version) as plain:
    scales = []
    for name in ("time", "depth", "lat", "lon"):
        scale = plain.create_dataset(name, data=stack[name][...])
        if "units" in stack[name].attrs:
            scale.attrs["units"] = stack[name].attrs["units"]
        scale.make_scale(name)
        scales.append(scale)
    sst = plain.create_dataset("sst", data=stack["sst"][...], chunks=(1, 1, 180, 360),
                               compression="gzip", shuffle=True, fletcher32=True)
    for name in ("scale_factor", "add_offset", "_FillValue"):
        sst.attrs[name] = stack["sst"].attrs[name]
    for index, scale in enumerate(scales):
        sst.dims[index].attach_scale(scale)
EOF
done

day1="2024-01-01T00:00:00Z/2024-01-02T00:00:00Z"
three_days="2024-01-01T00:00:00Z/2024-01-04T00:00:00Z"
cat >"$work/layers.toml" <<EOF
[[layer]]
name = "oisst"
source = { kind = "netcdf", path = "${oisst_days[0]}", variable = "sst", datetime = "$day1", select = { zlev = 0 } }

[[layer]]
name = "oisst-url"
source = { kind = "netcdf", url = "$oisst_url", variable = "sst", datetime = "$day1", select = { zlev = 0 } }

[[layer]]
name = "era5"
source = { kind = "netcdf", path = "$era5", variable = "t2m", datetime = "2025-09-01T00:00:00Z/2025-09-02T00:00:00Z" }

[[layer]]
name = "stack"
source = { kind = "netcdf", path = "$work/stack.nc", variable = "sst", datetime = "$three_days", select = { depth = 1 } }

[[layer]]
name = "plain-earliest"
source = { kind = "netcdf", path = "$work/plain-earliest.h5", variable = "sst", datetime = "$three_days", select = { depth = 1 } }

[[layer]]
name = "plain-latest"
source = { kind = "netcdf", path = "$work/plain-latest.h5", variable = "sst", datetime = "$three_days", select = { depth = 0 } }
EOF

: >"$work/pairs.txt"
# run_pair <name> <layer> "<geoplumb run options>" <netcdf file> <variable> <time value or -> <depth or -> <rotated>
run_pair() {
  local name=$1 layer=$2 ours=$3 file=$4 variable=$5 time=$6 depth=$7 rotated=$8
  # shellcheck disable=SC2086
  "$geoplumb" run "$work/layers.toml" "$layer" $ours --format gtiff -o "$work/$name-geoplumb.tif" \
    || { echo "FAIL: geoplumb run $layer $ours"; exit 1; }
  local band
  band=$(python3 -I - "NETCDF:\"$file\":$variable" "$time" "$depth" <<'EOF'
import sys
from osgeo import gdal
gdal.UseExceptions()
dataset = gdal.Open(sys.argv[1])
wanted = {"NETCDF_DIM_time": sys.argv[2], "NETCDF_DIM_depth": sys.argv[3]}
for index in range(1, dataset.RasterCount + 1):
    metadata = dataset.GetRasterBand(index).GetMetadata()
    if all(value == "-" or float(metadata[key]) == float(value) for key, value in wanted.items()):
        print(index)
        break
EOF
  ) || exit 2
  [ -n "$band" ] || { echo "FAIL: gdal has no band of $file at time $time depth $depth"; exit 1; }
  # gdal 3.13 gives lat/lon coordinates without a grid_mapping no crs unless told to assume WGS 84
  gdal_translate -q --config GDAL_NETCDF_ASSUME_LONGLAT YES -unscale -ot Float64 -b "$band" \
    "NETCDF:\"$file\":$variable" "$work/$name-gdal.tif" \
    || { echo "FAIL: gdal_translate $file"; exit 2; }
  echo "$name|$rotated|geoplumb run $layer $ours|gdal_translate -unscale -ot Float64 -b $band NETCDF:$(basename "$file"):$variable" >>"$work/pairs.txt"
}

own_grid="--bbox 0,-90,360,90"
run_pair oisst oisst "$own_grid" "${oisst_days[0]}" sst - - no
run_pair oisst-served oisst "" "${oisst_days[0]}" sst - - yes
run_pair oisst-url oisst-url "$own_grid" "${oisst_days[0]}" sst - - no
run_pair era5 era5 "" "$era5" t2m - - no
run_pair stack-day3-depth1 stack "$own_grid --t 2024-01-03T00:00:00Z/2024-01-04T00:00:00Z" "$work/stack.nc" sst 16803 1 no
run_pair plain-superblock0-day3-depth1 plain-earliest "$own_grid --t 2024-01-03T00:00:00Z/2024-01-04T00:00:00Z" \
  "$work/plain-earliest.h5" sst 16803 1 no
run_pair plain-superblock3-day2-depth0 plain-latest "$own_grid --t 2024-01-02T00:00:00Z/2024-01-03T00:00:00Z" \
  "$work/plain-latest.h5" sst 16802 0 no

python3 -I - "$work" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
failures = []
for line in (work / "pairs.txt").read_text().splitlines():
    name, rotated, ours_command, theirs_command = line.split("|")
    ours, theirs = gdal.Open(str(work / f"{name}-geoplumb.tif")), gdal.Open(str(work / f"{name}-gdal.tif"))
    x, y = ours.GetRasterBand(1).ReadAsArray(), theirs.GetRasterBand(1).ReadAsArray()
    expected_transform = list(theirs.GetGeoTransform())
    if rotated == "yes":
        # geoplumb serves 0 to 360 longitudes from -180, gdal keeps the file's column order
        half = y.shape[1] // 2
        y = numpy.concatenate([y[:, half:], y[:, :half]], axis=1)
        expected_transform[0] -= 180.0
    problems = []
    if x.shape != y.shape:
        problems.append(f"size {x.shape} against {y.shape}")
    if any(abs(a - b) > 1e-9 for a, b in zip(ours.GetGeoTransform(), expected_transform)):
        problems.append(f"geotransform {ours.GetGeoTransform()} against {tuple(expected_transform)}")
    ours_crs, theirs_crs = osr.SpatialReference(wkt=ours.GetProjection()), osr.SpatialReference(wkt=theirs.GetProjection())
    if not ours_crs.IsSame(theirs_crs, ["IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES"]):
        problems.append(f"crs {ours_crs.GetName()} against {theirs_crs.GetName()}")
    cells = absent = 0
    if not problems:
        theirs_nodata = theirs.GetRasterBand(1).GetNoDataValue()
        ours_absent = numpy.isnan(x)
        theirs_absent = numpy.isnan(y) | (y == theirs_nodata if theirs_nodata is not None else False)
        same = (x == y) | (ours_absent & theirs_absent)
        cells, absent = x.size, int(ours_absent.sum())
        if (~same).any():
            difference = numpy.abs(x - y)[~same]
            problems.append(f"{int((~same).sum())} of {cells} cells differ, max {numpy.nanmax(difference)}")
    summary = "; ".join(problems) if problems else f"{cells} cells equal, {absent} of them nodata"
    verdict = "FAIL" if problems else "PASS"
    print(f"RESULT {name}: {ours_command} against {theirs_command}: {summary} {verdict}")
    if problems:
        failures.append(name)
print("PROOF FAIL" if failures else "PROOF PASS")
sys.exit(1 if failures else 0)
EOF
