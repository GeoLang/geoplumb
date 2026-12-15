#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<otb 10.0.0> proofs/kmeans.sh
# clusters sensor images with a kmeans layer and with otb's KMeansClassification: 700 by 700 pixel crops of a pleiades
# neo product of 6 bands into 5 clusters and of a spot 6 product of 4 bands into 8, both trained on every pixel.
# otb starts from random pixels and geoplumb from k-means++, so two runs of either can end in different clusters. what
# does not depend on the start is whether a set of centroids is a result of k-means at all: started from it, k-means
# stays there. so geoplumb's centroids go to otb as -centroids.in, with -maxit 1000. otb assigns every pixel itself,
# averages, and repeats until no pixel changes cluster. a run that stopped early, a wrong mean, a distance without
# otb's scaling by each band's standard deviation or a wrong assignment is moved by otb to other centroids and ids.
# a control gives otb the same centroids moved by 0.25 standard deviations and -maxit 1, to show that otb reads the
# file and that moved centroids give other ids.
# staying put does not show that the clusters are good ones, so the sum over all pixels of the squared distance to
# their cluster's mean, in standard deviations, is compared with five otb runs from random starts. a kmeans layer with
# the default max_samples is compared with them too. otb 10.0.0's binary package crashes in shark without
# -centroids.in, where a matrix row conversion calls itself until the stack is full, so each random start is a
# -centroids.in of random pixels, the start shark picks.
# thresholds, fixed before the first run:
# otb trains on every pixel, counted in its sample file, and the control changes the id of over 1% of the pixels;
# geoplumb's grid is the input's, in one byte band, and each centroid it prints is the mean of its cluster's pixels
# within 1e-9, relative;
# from geoplumb's centroids, otb moves none by more than 1e-3 standard deviations in any band and gives at most 1e-4
# of the pixels another id;
# geoplumb's sum of squares is at most 1.05 times the median of otb's five, for both layers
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

size=700
pixels=$((size * size))
west=640001
north=4830001
pixel=2
# name, product, clusters
cases="pneo:pneo_ms:5 spot6:spot6_ms:8"

run_kmeans() {
  # <otb output> <argument>... runs otb on the crop in $name, trained on every pixel
  local output=$1
  shift
  run_otb KMeansClassification -in "$work/$name.tif" -nc "$clusters" -ts "$pixels" \
    -out "$work/$output.tif" uint8 "$@" >"$work/$output.log" 2>&1 \
    || { cat "$work/$output.log"; echo "FAIL: otb on $output"; exit 1; }
}

for case in $cases; do
  IFS=: read -r name key clusters <<<"$case"
  gdal_translate -q -srcwin 700 700 $size $size -a_srs EPSG:32631 \
    -a_ullr $west $north $((west + size * pixel)) $((north - size * pixel)) "${product[$key]}" "$work/$name.tif" \
    || { echo "FAIL: gdal_translate on $name"; exit 1; }
  read -r west_edge south_edge east_edge north_edge resolution epsg < <(file_grid "$work/$name.tif")
  for training in every_pixel default; do
    run=$name.$training
    max_samples=""
    [ "$training" = every_pixel ] && max_samples="max_samples = $pixels"
    cat >"$work/$run.toml" <<TOML
[[layer]]
name = "$name"
source = { kind = "cog", path = "$work/$name.tif" }
gray = { min = 0.0, max = 8.0 }

[[layer.op]]
kind = "kmeans"
crs = "EPSG:$epsg"
region = [$west_edge, $south_edge, $east_edge, $north_edge]
resolution = $resolution
clusters = $clusters
$max_samples
TOML
    "$geoplumb" run "$work/$run.toml" "$name" --bbox "$west_edge,$south_edge,$east_edge,$north_edge" \
      --crs "EPSG:$epsg" --resolution "$resolution" -o "$work/$run.tif" >"$work/$run.log" 2>&1 \
      || { cat "$work/$run.log"; echo "FAIL: geoplumb run on $run"; exit 1; }
  done
  python3 -I - "$work" "$name" <<'EOF' || { echo "FAIL: writing the starts of $name"; exit 1; }
import re
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work, name = Path(sys.argv[1]), sys.argv[2]
log = (work / f"{name}.every_pixel.log").read_text()
centroids = numpy.array([[float(value) for value in row.split(",")] for row in re.findall(r"cluster \d+ at \[([^\]]+)\]", log)])
image = gdal.Open(str(work / f"{name}.tif")).ReadAsArray()
moved = centroids + 0.25 * image.reshape(len(image), -1).std(axis=1)
numpy.savetxt(work / f"{name}.centroids", centroids, fmt="%.17g")
numpy.savetxt(work / f"{name}.moved_centroids", moved, fmt="%.17g")
for seed in range(1, 6):
    start = numpy.random.default_rng(seed).choice(image[0].size, len(centroids), replace=False)
    numpy.savetxt(work / f"{name}.random{seed}_centroids", image.reshape(len(image), -1)[:, start].T, fmt="%d")
EOF
  run_kmeans "$name.otb" -centroids.in "$work/$name.centroids" -centroids.out "$work/$name.otb.centroids" -maxit 1000 -cleanup 0
  run_kmeans "$name.otb_moved" -centroids.in "$work/$name.moved_centroids" -maxit 1
  for seed in 1 2 3 4 5; do
    run_kmeans "$name.otb_random$seed" -centroids.in "$work/$name.random${seed}_centroids" -maxit 1000
  done
done

# shellcheck disable=SC2086
python3 -I - "$work" $cases <<'EOF'
import statistics
import sys
from pathlib import Path

import numpy
from osgeo import gdal, ogr

gdal.UseExceptions()
ogr.UseExceptions()
work = Path(sys.argv[1])
failures = []
inconclusive = []


def ids_of(name):
    return gdal.Open(str(work / f"{name}.tif")).ReadAsArray().ravel()


for case in sys.argv[2:]:
    name, _, clusters = case.split(":")
    clusters = int(clusters)
    failures_before = len(failures)
    source = gdal.Open(str(work / f"{name}.tif"))
    image = source.ReadAsArray().astype(float)
    image = image.reshape(len(image), -1).T
    mean, deviation = image.mean(axis=0), image.std(axis=0, ddof=1)

    samples = ogr.Open(str(work / f"{name}.otb.tif_sampleSelect.shp"))
    trained_on = samples.GetLayer(0).GetFeatureCount()
    if trained_on != len(image):
        inconclusive.append(f"{name}: otb trained on {trained_on} of {len(image)} pixels")

    def squares(ids):
        total = 0.0
        for cluster in numpy.unique(ids):
            members = image[ids == cluster] / deviation
            total += ((members - members.mean(axis=0)) ** 2).sum()
        return total

    dataset = gdal.Open(str(work / f"{name}.every_pixel.tif"))
    if dataset.RasterCount != 1 or dataset.GetRasterBand(1).DataType != gdal.GDT_Byte:
        failures.append(f"{name}: {dataset.RasterCount} bands of {gdal.GetDataTypeName(dataset.GetRasterBand(1).DataType)}")
    if any(abs(a - b) > 1e-9 for a, b in zip(dataset.GetGeoTransform(), source.GetGeoTransform())):
        failures.append(f"{name}: geotransform {dataset.GetGeoTransform()}, input {source.GetGeoTransform()}")
    ours = ids_of(f"{name}.every_pixel")
    if ours.size != len(image) or sorted(numpy.unique(ours)) != list(range(clusters)):
        failures.append(f"{name}: {ours.size} cells with ids {numpy.unique(ours)}")
        continue
    centroids = numpy.loadtxt(work / f"{name}.centroids")
    cluster_means = numpy.array([image[ours == cluster].mean(axis=0) for cluster in range(clusters)])
    mean_difference = (numpy.abs(centroids - cluster_means) / cluster_means).max()
    if not mean_difference <= 1e-9:
        failures.append(f"{name}: geoplumb prints centroids up to {mean_difference:.1e} from the means of its clusters")

    otb_centroids = numpy.loadtxt(work / f"{name}.otb.centroids")
    movement = numpy.abs(otb_centroids - (centroids - mean) / deviation).max()
    if not movement <= 1e-3:
        failures.append(f"{name}: otb moves a centroid by {movement} standard deviations")
    changed = (ids_of(f"{name}.otb") != ours).mean()
    if not changed <= 1e-4:
        failures.append(f"{name}: otb gives {changed:.2e} of the pixels another id")
    control = (ids_of(f"{name}.otb_moved") != ours).mean()
    if not control > 0.01:
        inconclusive.append(f"{name}: moved centroids give {control:.2e} of the pixels another id")

    otb_squares = [squares(ids_of(f"{name}.otb_random{seed}")) for seed in range(1, 6)]
    median = statistics.median(otb_squares)
    ratios = {}
    for training in ("every_pixel", "default"):
        ratios[training] = squares(ids_of(f"{name}.{training}")) / median
        if not ratios[training] <= 1.05:
            failures.append(f"{name}: the {training} layer's sum of squares is {ratios[training]:.4f} of otb's median, whose runs are {[round(float(value / median), 4) for value in otb_squares]}")
    print(f"RESULT {name}: {clusters} clusters of {len(image)} pixels, otb moves centroids by {movement:.1e} and {changed:.1e} of the ids, "
          f"{control:.2f} in the control, sum of squares {ratios['every_pixel']:.4f} and with default samples {ratios['default']:.4f} "
          f"of otb's median, otb's from {min(otb_squares) / median:.4f} to {max(otb_squares) / median:.4f} "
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
