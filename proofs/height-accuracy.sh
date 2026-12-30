#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/height-accuracy.sh
# needs the example raster_op beside the binary, in examples/ of the same target directory, and gdal 3.10 or later.
# runs the two raster ops of a client with a contour plan and survey points. copernicus glo-30 n46 e007 in utm 32n at 30 m,
# 1000 by 1000 cells, is the ground.
# height_accuracy gets 2000 places with the height gdallocationinfo -r bilinear reads there, plus a known error with a mean
# of 0.1 m and a standard deviation of 0.3 m, and 20 places beside the raster. it runs on the utm raster and on the tile in
# degrees. thresholds: each error within 5 mm of the known one, since the heights are float32 with steps of 0.2 mm and a
# place that is off by a millimetre changes a height by as much on steep ground, and the mean error, rmse, 1.96 times the rmse,
# 95th percentile and largest error within 5 mm of those numpy computes from the known errors.
# heights_from_contours gets the 100 m contours of the raster in longitude and latitude, simplified by 10 m to stay under
# the 100000 corners a request may have. thresholds: the result is within 0.5 m in the root mean square of the layer file
# op on the same lines in utm, and the run stays under the time and memory the op estimated. then height_accuracy measures
# it with the places above, and its rmse is within 5 mm of that of the heights gdallocationinfo reads there in both rasters.
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --example raster_op}
raster_op=$(dirname "$geoplumb")/examples/raster_op
[ -x "$raster_op" ] || { echo "FAIL: no raster_op at $raster_op, build it with --example raster_op"; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"

gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te 360000 5140000 390000 5170000 -r bilinear -ot Float32 -of COG "$dem" "$work/ground.tif" \
  || { echo "FAIL: gdalwarp"; exit 1; }
python3 -I - "$work" "$dem" "$geoplumb" "$raster_op" <<'EOP'
import json
import re
import resource
import subprocess
import sys
import time
from pathlib import Path

import numpy
from osgeo import gdal, ogr, osr

gdal.UseExceptions()
work, dem, geoplumb, raster_op = Path(sys.argv[1]), *sys.argv[2:]
ground = str(work / "ground.tif")
failures = []


def check(holds, message):
    print(("ok    " if holds else "FAIL  ") + message)
    if not holds:
        failures.append(message)


def rms(values):
    return float(numpy.sqrt(numpy.mean(numpy.square(values))))


def run_op(name, op, raster):
    request = work / f"{name}.json"
    request.write_text(json.dumps({"op": op, "region": None, "cell_size_metres": None, "metres_per_height_unit": None}))
    start = time.monotonic()
    ran = subprocess.run([raster_op, request, raster, work / name], capture_output=True, text=True)
    seconds = time.monotonic() - start
    if ran.returncode:
        sys.exit(f"FAIL: {name}: {ran.stderr}")
    peak = resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss / 1024
    print(f"MEASURED {name}: {seconds:.1f} s, peak memory of the largest run so far {peak:.0f} MB, {ran.stderr.strip()}")
    estimate = re.search(r"estimated (\d+) MiB and ([0-9.]+) s", ran.stderr)
    return json.loads(ran.stdout), seconds, peak, int(estimate[1]), float(estimate[2])


def heights_at(raster, places):
    lines = "\n".join(f"{x!r} {y!r}" for x, y in places)
    command = ["gdallocationinfo", "-valonly", "-r", "bilinear", "-l_srs", "EPSG:4326", raster]
    read = subprocess.run(command, input=lines, capture_output=True, text=True, check=True)
    return numpy.array([float(line) for line in read.stdout.split()])


random = numpy.random.default_rng(7)
utm, degrees = osr.SpatialReference(), osr.SpatialReference()
utm.ImportFromEPSG(32632)
degrees.ImportFromEPSG(4326)
for reference in (utm, degrees):
    reference.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
to_degrees = osr.CoordinateTransformation(utm, degrees)
inside = numpy.column_stack([random.uniform(360100, 389900, 2000), random.uniform(5140100, 5169900, 2000)])
places = [to_degrees.TransformPoint(x, y)[:2] for x, y in inside]
beside = [to_degrees.TransformPoint(395000, 5141000 + 1000 * index)[:2] for index in range(20)]


def points(heights, of_beside):
    pairs = [*zip(heights, places), *((of_beside, place) for place in beside)]
    return [{"value": float(height), "geometry": {"type": "Point", "coordinates": place}} for height, place in pairs]


names = {
    "Mean error, model less survey": lambda errors: errors.mean(),
    "Root mean square error (RMSE)": rms,
    "Accuracy at 95 % by NSSDA (1.96 x RMSE)": lambda errors: 1.96 * rms(errors),
    "95th percentile of the errors": lambda errors: numpy.percentile(numpy.abs(errors), 95),
    "Largest error": lambda errors: numpy.abs(errors).max(),
}
known = random.normal(0.1, 0.3, 2000)
for name, raster, outside in (("utm", ground, 20), ("degrees", dem, 0)):
    op = {"kind": "height_accuracy", "points": points(heights_at(raster, places) - known, 0.0)}
    if name == "degrees":
        op["points"] = op["points"][:2000]
    summary = run_op(f"accuracy-{name}", op, raster)[0]
    report = {value["name"]: value["value"] for value in summary["values"]}
    features = json.loads((work / f"accuracy-{name}").read_text())["features"]
    found = numpy.array([feature["properties"]["error"] for feature in features[:2000]], dtype=float)
    off = numpy.abs(found - known).max()
    print(f"RESULT accuracy on the raster in {name}: errors of the points off by up to {1000 * off:.2f} mm, report {report}")
    check(off <= 0.005, f"{name}: each error within 5 mm")
    check(report["Points compared"] == 2000 and report.get("Points without a height in the model", 0) == outside,
          f"{name}: 2000 points compared and {outside} without a height")
    for value, measure in names.items():
        check(abs(report[value] - measure(known)) <= 0.005, f"{name}: {value} within 5 mm of numpy's")

subprocess.run(["gdal_contour", "-q", "-i", "100", "-a", "elev", "-f", "GPKG", ground, work / "all.gpkg"], check=True)
subprocess.run(["ogr2ogr", "-f", "GPKG", "-simplify", "10", work / "plan.gpkg", work / "all.gpkg"], check=True)
subprocess.run(["ogr2ogr", "-f", "GeoJSON", "-t_srs", "EPSG:4326", "-lco", "COORDINATE_PRECISION=9", work / "plan.geojson",
                work / "plan.gpkg"], check=True)
lines = json.loads((work / "plan.geojson").read_text())["features"]
contours = [{"value": line["properties"]["elev"], "geometry": line["geometry"]} for line in lines]
op = {"kind": "heights_from_contours", "contours": contours}
_, seconds, peak, estimated_peak, estimated_seconds = run_op("heights", op, ground)
check(peak <= estimated_peak and seconds <= estimated_seconds, "heights_from_contours: under its estimated memory and time")
(work / "layers.toml").write_text(f"""
[[layer]]
name = "plan"
source = {{ kind = "gpkg", path = "{work}/plan.gpkg" }}
work_area = {{ crs = "EPSG:32632", region = [360000.0, 5140000.0, 390000.0, 5170000.0], resolution = 30.0 }}
gray = {{ min = 0.0, max = 5000.0 }}

[[layer.op]]
kind = "heights_from_contours"
property = "elev"
""")
subprocess.run([geoplumb, "run", work / "layers.toml", "plan", "--bbox", "360000,5140000,390000,5170000", "--crs", "EPSG:32632",
                "--resolution", "30", "--format", "gtiff", "-o", work / "layer.tif"], check=True, capture_output=True)
subprocess.run(["gdalwarp", "-q", "-te", "360000", "5140000", "390000", "5170000", "-tr", "30", "30", "-of", "COG",
                work / "heights", work / "heights.tif"], check=True)
of_op, of_layer, real = (gdal.Open(str(work / name)).ReadAsArray().astype(float) for name in ("heights.tif", "layer.tif", "ground.tif"))
both = numpy.isfinite(of_op) & numpy.isfinite(of_layer)
difference = (of_op - of_layer)[both]
print(f"RESULT the op against the layer file op on {100 * both.mean():.1f}% of the cells: rms {rms(difference):.3f} m, "
      f"largest {numpy.abs(difference).max():.2f} m, rms error to the ground {rms((of_op - real)[both]):.2f} m")
check(both.mean() > 0.97, "over 97% of the cells are compared")
check(rms(difference) <= 0.5, "the op is within 0.5 m of the layer file op")
summary = run_op("accuracy-rebuilt", {"kind": "height_accuracy", "points": points(heights_at(ground, places), 0.0)}, str(work / "heights.tif"))[0]
report = {value["name"]: value["value"] for value in summary["values"]}
expected = rms(heights_at(str(work / "heights.tif"), places) - heights_at(ground, places))
print(f"RESULT rebuilt ground at the places: {report}, rms of gdal's heights {expected:.3f} m")
check(abs(report["Root mean square error (RMSE)"] - expected) <= 0.005, "the rmse at the places is within 5 mm of gdal's")
sys.exit(1 if failures else 0)
EOP
status=$?
if [ $status -eq 0 ]; then echo "PROOF PASS"; exit 0; fi
echo "PROOF FAIL"
exit 1
