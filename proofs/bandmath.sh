#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/bandmath.sh
# runs bandmath layers against gdal_calc --type Float64 --NoDataValue -9999 on the same expression: a linear scale of
# copernicus glo-30 n46 e007, where, comparisons, sqrt, abs, min, max, pow, log and exp over a three band stack of its
# 1800 px quarters with every cell under 800 m as nodata, and a linear scale of a 2400 x 2401 esa worldcover window.
# gdal_calc evaluates in the input's sample type, so every calc casts its bands to float64, the type bandmath reads
# them as, and each case passes gdal_calc only the bands its expression names, since gdal_calc writes nodata wherever
# any band it is given is nodata.
# thresholds, fixed before the first run:
# every input has at least 1000 distinct values in gdal's output, or 5 for the comparisons and the worldcover classes,
# so the expression shows;
# geoplumb run gives gdal's grid and one float64 band with the same nodata cells as gdal_calc's, and every other cell
# equal
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

cp "$dem" "$work/dem.tif"
gdal_translate -q -srcwin 18000 18000 2400 2401 -of COG -co COMPRESS=LZW "$worldcover" "$work/worldcover.tif" \
  || { echo "FAIL: gdal_translate"; exit 1; }
python3 -I - "$work/dem.tif" "$work/stack.tif" <<'EOF' || { echo "FAIL: stack"; exit 1; }
import sys

from osgeo import gdal

gdal.UseExceptions()
source = gdal.Open(sys.argv[1])
dem = source.ReadAsArray()
quarters = [dem[:1800, :1800], dem[:1800, 1800:], dem[1800:, :1800]]
stack = gdal.GetDriverByName("GTiff").Create(sys.argv[2], 1800, 1800, 3, gdal.GDT_Float32, ["COMPRESS=DEFLATE", "TILED=YES"])
stack.SetGeoTransform(source.GetGeoTransform())
stack.SetProjection(source.GetProjection())
for index, quarter in enumerate(quarters, start=1):
    quarter[quarter < 800] = -32768
    stack.GetRasterBand(index).SetNoDataValue(-32768)
    stack.GetRasterBand(index).WriteArray(quarter)
EOF

# name|raster|bands named|bandmath expression|gdal_calc expression over A, B and C, bands 1, 2 and 3 of the raster
cases="dem_linear|dem|A|b0 * 0.3048 + 10|A * 0.3048 + 10
stack_where|stack|ABC|where(b0 > 2000, b0 - b1, (b1 + b2) / 2)|where(A > 2000, A - B, (B + C) / 2)
stack_comparisons|stack|ABC|(b0 >= b1) + (b1 < b2) * 2 + (b0 == b2) * 4 + (b0 != b1) * 8 + (b2 <= 1500) * 16|(A >= B) + (B < C) * 2 + (A == C) * 4 + (A != B) * 8 + (C <= 1500) * 16
stack_functions|stack|ABC|sqrt(abs(b0 - b1)) + min(b0, b2) - max(b1, b2) / 3 + pow(b2 / 1000, 1.5)|sqrt(abs(A - B)) + minimum(A, C) - maximum(B, C) / 3 + power(C / 1000, 1.5)
stack_log_exp|stack|AB|log(b0) + exp(b1 / 1000)|log(A) + exp(B / 1000)
worldcover_linear|worldcover|A|b0 * 2.5 - 15|A * 2.5 - 15"
names=""
while IFS='|' read -r name raster named expression calc; do
  names="$names $name"
  file=$work/$raster.tif
  read -r west south east north pixel epsg < <(file_grid "$file")
  [ -n "${epsg:-}" ] || { echo "INCONCLUSIVE: no square-pixel grid with an epsg code for $name"; exit 1; }
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "cog", path = "$file" }

[[layer.op]]
kind = "bandmath"
expr = "$expression"
min = 0.0
max = 1.0
TOML
  run_args=("$work/$name.toml" "$name" --bbox "$west,$south,$east,$north" --crs "EPSG:$epsg" --resolution "$pixel")
  "$geoplumb" run "${run_args[@]}" -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1 \
    || { cat "$work/$name.run.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  calc=${calc//A/A.astype(float64)}
  calc=${calc//B/B.astype(float64)}
  calc=${calc//C/C.astype(float64)}
  bands=()
  band=1
  for letter in $(grep -o . <<<"$named"); do
    bands+=("-$letter" "$file" "--${letter}_band" "$band")
    band=$((band + 1))
  done
  python3 -I -m osgeo_utils.gdal_calc --quiet "${bands[@]}" --calc "$calc" --type Float64 --NoDataValue -9999 \
    --outfile "$work/$name.gdal.tif" >"$work/$name.gdal.log" 2>&1 \
    || { cat "$work/$name.gdal.log"; echo "FAIL: gdal_calc on $name"; exit 1; }
done <<<"$cases"

# shellcheck disable=SC2086
python3 -I - "$work" $names <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []


def with_nan(dataset):
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(numpy.float64)
    if band.GetNoDataValue() is not None:
        values[values == band.GetNoDataValue()] = numpy.nan
    return values


for name in sys.argv[2:]:
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.gdal.tif"))
    theirs = with_nan(theirs_dataset)
    values = len(numpy.unique(theirs[~numpy.isnan(theirs)]))
    if values < (5 if name in ("stack_comparisons", "worldcover_linear") else 1000):
        inconclusive.append(f"{name}: gdal's output holds {values} distinct values")
    band = ours_dataset.GetRasterBand(1)
    if ours_dataset.RasterCount != 1 or band.DataType != gdal.GDT_Float64:
        failures.append(f"{name}: {ours_dataset.RasterCount} bands of {gdal.GetDataTypeName(band.DataType)}")
        continue
    ours = with_nan(ours_dataset)
    if ours.shape != theirs.shape:
        failures.append(f"{name}: geoplumb {ours.shape}, gdal {theirs.shape}")
        continue
    if any(abs(a - b) > 1e-9 for a, b in zip(ours_dataset.GetGeoTransform(), theirs_dataset.GetGeoTransform())):
        failures.append(f"{name}: geotransform {ours_dataset.GetGeoTransform()}, gdal {theirs_dataset.GetGeoTransform()}")
    nodata_ours, nodata_theirs = numpy.isnan(ours), numpy.isnan(theirs)
    nodata_one_only = nodata_ours ^ nodata_theirs
    if nodata_one_only.any():
        failures.append(f"{name}: {int(nodata_one_only.sum())} cells nodata in one output only")
    both = ~nodata_ours & ~nodata_theirs
    differing = both & (ours != theirs)
    if differing.any():
        row, col = numpy.argwhere(differing)[0]
        failures.append(f"{name}: {int(differing.sum())} cells differ, first at row {row} col {col}: geoplumb {ours[row, col]!r}, "
                        f"gdal {theirs[row, col]!r}")
    print(f"RESULT {name}: {values} distinct values in gdal's output, {int(nodata_theirs.sum())} nodata cells in gdal's, "
          f"{int(nodata_one_only.sum())} nodata in one output only, {int(differing.sum())} of {differing.size} cells differ "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
for reason in inconclusive:
    print("INCONCLUSIVE:", reason)
sys.exit(3 if failures else 4 if inconclusive else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  4) echo "INCONCLUSIVE: see the INCONCLUSIVE lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
