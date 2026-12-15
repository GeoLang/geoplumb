#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<otb 10.0.0> proofs/pca.sh
# reduces sensor images with a pca layer and with otb's DimensionalityReduction -method pca at its defaults, which
# centre the bands, keep their scale and whiten: 1300 by 1100 pixel crops of a pleiades neo product of 6 bands and a
# spot 6 product of 4, the pleiades neo crop with a block and a comb of columns set to nodata 0 in every band, given to
# otb as -bv 0, and a crop of 40 by 30 pixels, where dividing by n in place of n - 1 moves an eigenvalue by 8e-4.
# each runs with every component and with two.
# an eigenvector's sign is arbitrary, so each component is compared up to one sign for the whole band.
# otb's -outeigenvalues lists the smallest eigenvalues when -nbcomp is below the band count, so only the run with every
# component is compared on them.
# thresholds, fixed before the first run:
# each of otb's eigenvalues is at least 1.05 times the next, or the components are not defined well enough to compare;
# the eigenvalues geoplumb prints are within 1e-6 of otb's, relative;
# geoplumb's grid is the input's, every component of every valid cell is within 1e-4 of otb's, in standard deviations
# of that component, and exactly the nodata cells are NaN;
# the two components of the second run are the first two of the first run, bit for bit
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

declare -A product
for entry in "${esa_dimaps[@]}"; do
  product[${entry%%|*}]=${entry#*|}
done
require_inputs "${product[pneo_ms]}" "${product[spot6_ms]}"

# name, product, columns, rows
crops="pneo:pneo_ms:1300:1100
spot6:spot6_ms:1300:1100
small:spot6_ms:40:30"
west=640001
north=4830001
pixel=2
while IFS=: read -r name key columns rows; do
  gdal_translate -q -srcwin 700 700 "$columns" "$rows" -a_srs EPSG:32631 \
    -a_ullr $west $north $((west + columns * pixel)) $((north - rows * pixel)) "${product[$key]}" "$work/$name.tif" \
    || { echo "FAIL: gdal_translate on $name"; exit 1; }
done <<<"$crops"
python3 -I - "$work/pneo.tif" "$work/holes.tif" <<'EOF' || { echo "FAIL: writing the nodata crop"; exit 1; }
import sys

from osgeo import gdal

gdal.UseExceptions()
source = gdal.Open(sys.argv[1])
holes = gdal.GetDriverByName("GTiff").CreateCopy(sys.argv[2], source)
for index in range(1, source.RasterCount + 1):
    band = holes.GetRasterBand(index)
    values = band.ReadAsArray()
    if (values == 0).any():
        sys.exit(f"band {index} already has zeros")
    values[200:500, 300:900] = 0
    values[:, ::7] = 0
    band.WriteArray(values)
    band.SetNoDataValue(0)
EOF

cases="pneo:6 spot6:4 small:4 holes:6"
for case in $cases; do
  IFS=: read -r name bands <<<"$case"
  read -r west_edge south_edge east_edge north_edge resolution epsg < <(file_grid "$work/$name.tif")
  background=()
  [ "$name" = holes ] && background=(-bv 0)
  for components in "$bands" 2; do
    run=$name.$components
    cat >"$work/$run.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "cog", path = "$work/$name.tif" }
gray = { min = -3.0, max = 3.0 }

[[layer.op]]
kind = "pca"
crs = "EPSG:$epsg"
region = [$west_edge, $south_edge, $east_edge, $north_edge]
resolution = $resolution
components = $components
TOML
    "$geoplumb" run "$work/$run.toml" "$name" --bbox "$west_edge,$south_edge,$east_edge,$north_edge" \
      --crs "EPSG:$epsg" --resolution "$resolution" -o "$work/$run.run.tif" >"$work/$run.log" 2>&1 \
      || { cat "$work/$run.log"; echo "FAIL: geoplumb run on $run"; exit 1; }
    run_otb DimensionalityReduction -in "$work/$name.tif" -method pca -nbcomp "$components" "${background[@]}" \
      -method.pca.outeigenvalues "$work/$run.eigenvalues" -out "$work/$run.otb.tif" float >"$work/$run.otb.log" 2>&1 \
      || { cat "$work/$run.otb.log"; echo "FAIL: otb on $run"; exit 1; }
  done
done

# shellcheck disable=SC2086
python3 -I - "$work" $cases <<'EOF'
import re
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []


def bands_of(path):
    dataset = gdal.Open(str(path))
    values = dataset.ReadAsArray().astype(float)
    return values, dataset.GetGeoTransform()


for case in sys.argv[2:]:
    name, bands = case.split(":")
    failures_before = len(failures)
    source, source_transform = bands_of(work / f"{name}.tif")
    valid = (source != 0).all(axis=0)
    if name == "holes" and not 0.5 < valid.mean() < 0.9:
        inconclusive.append(f"{name}: {valid.mean():.2f} of the cells are valid")

    theirs_eigenvalues = numpy.array([float(value) for value in re.findall(r"[\d.]+(?:e[+-]?\d+)?", (work / f"{name}.{bands}.eigenvalues").read_text())])
    log = (work / f"{name}.{bands}.log").read_text()
    ours_eigenvalues = numpy.array([float(value) for value in re.findall(r"eigenvalue (\S+)", log)])
    if len(theirs_eigenvalues) != int(bands) or (theirs_eigenvalues[:-1] / theirs_eigenvalues[1:]).min() < 1.05:
        inconclusive.append(f"{name}: otb's eigenvalues are {theirs_eigenvalues}")
        continue
    if ours_eigenvalues.shape != theirs_eigenvalues.shape:
        failures.append(f"{name}: geoplumb printed eigenvalues {ours_eigenvalues}")
        continue
    eigenvalue_difference = (numpy.abs(ours_eigenvalues - theirs_eigenvalues) / theirs_eigenvalues).max()
    if not eigenvalue_difference <= 1e-6:
        failures.append(f"{name}: eigenvalues {ours_eigenvalues}, otb {theirs_eigenvalues}")

    largest = 0.0
    every_component = None
    for components in (int(bands), 2):
        ours, ours_transform = bands_of(work / f"{name}.{components}.run.tif")
        theirs, _ = bands_of(work / f"{name}.{components}.otb.tif")
        if ours.shape != theirs.shape or len(ours) != components:
            failures.append(f"{name} with {components} components: geoplumb {ours.shape}, otb {theirs.shape}")
            continue
        if any(abs(a - b) > 1e-9 for a, b in zip(ours_transform, source_transform)):
            failures.append(f"{name}: geotransform {ours_transform}, input {source_transform}")
        if (numpy.isnan(ours) != ~valid).any():
            failures.append(f"{name} with {components} components: NaN cells are not the nodata cells")
            continue
        for index in range(components):
            ours_cells, theirs_cells = ours[index][valid], theirs[index][valid]
            sign = numpy.sign((ours_cells * theirs_cells).sum())
            difference = numpy.abs(ours_cells - sign * theirs_cells).max()
            largest = max(largest, difference)
            if not difference <= 1e-4:
                failures.append(f"{name} with {components} components: component {index + 1} differs by up to {difference}")
        if every_component is None:
            every_component = ours
        elif not numpy.array_equal(ours, every_component[:components], equal_nan=True):
            failures.append(f"{name}: {components} components are not the first {components} of {bands}")
    print(f"RESULT {name}: {bands} bands, {int(valid.sum())} of {valid.size} cells valid, eigenvalues within {eigenvalue_difference:.1e}, "
          f"components within {largest:.1e} {'PASS' if len(failures) == failures_before else 'FAIL'}")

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
