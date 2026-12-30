#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/plant-water-use.sh
# needs GRASS 8.4 beside GDAL
# plant_water_use on 1000 x 1000 cells of the alps in utm 32n at 30 m, with the heights of copernicus glo-30 and random
# weather. thresholds, fixed before the first run:
# the worked examples 18 and 20 of FAO 56 have 3.88 and 4.56 mm, and 5.0 mm with hargreaves. the paper works with rounded
# steps, so the results are within 0.03 mm, and 0.05 mm of the last, which has one digit
# in every cell of random weather the result is that of the equations written once more in numpy, within 1e-5 mm in float32
# i.evapo.pm is the hourly equation, so its net radiation is that of the day over 24 and its result times 24. in saturated air
# only radiation is left, and it is within 3 %: it takes the latent heat at the temperature of the air, FAO 56 that at 20 degrees
# in dry air it stays below: its density of the air is P / (T * 287 / 100) with P in kPa, a tenth of the 1.2 kg/m3 of real air,
# so its share of wind and dry air has to be a tenth of ours within 5 %
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem"
gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -te 360000 5140020 390000 5170020 -r bilinear "$dem" "$work/dem.tif" || exit 1

cat >"$work/weather.py" <<'PYTHON'
import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()


def radiation_above_the_air(day, latitude):
    angle, latitude = 2 * numpy.pi * day / 365, numpy.radians(latitude)
    declination = 0.409 * numpy.sin(angle - 1.39)
    sunset = numpy.arccos(-numpy.tan(latitude) * numpy.tan(declination))
    return 24 * 60 / numpy.pi * 0.0820 * (1 + 0.033 * numpy.cos(angle)) * (
        sunset * numpy.sin(latitude) * numpy.sin(declination) + numpy.cos(latitude) * numpy.cos(declination) * numpy.sin(sunset))


def saturation(celsius):
    return 0.6108 * numpy.exp(17.27 * celsius / (celsius + 237.3))


def net_radiation(highest, lowest, humidity, wind, solar, height, above):
    vapour = humidity / 100 * (saturation(highest) + saturation(lowest)) / 2
    clear = numpy.clip(solar / ((0.75 + 2e-5 * height) * above), 0.3, 1)
    emitted = 4.903e-9 * ((highest + 273.16) ** 4 + (lowest + 273.16) ** 4) / 2
    return 0.77 * solar - emitted * (0.34 - 0.14 * numpy.sqrt(vapour)) * (1.35 * clear - 0.35)


def penman_monteith(highest, lowest, humidity, wind, solar, height, above):
    mean = (highest + lowest) / 2
    full = (saturation(highest) + saturation(lowest)) / 2
    slope = 4098 * saturation(mean) / (mean + 237.3) ** 2
    gamma = 0.000665 * 101.3 * ((293 - 0.0065 * height) / 293) ** 5.26
    below = slope + gamma * (1 + 0.34 * wind)
    net = net_radiation(highest, lowest, humidity, wind, solar, height, above)
    return 0.408 * slope * net / below + gamma * 900 / (mean + 273) * wind * full * (1 - humidity / 100) / below


def hargreaves(highest, lowest, above):
    return 0.0023 * ((highest + lowest) / 2 + 17.8) * numpy.sqrt(highest - lowest) * 0.408 * above


def write(path, bands, geotransform, epsg):
    rows, columns = numpy.shape(bands[0])
    written = gdal.GetDriverByName("GTiff").Create(path, columns, rows, len(bands), gdal.GDT_Float32, ["TILED=YES", "COMPRESS=DEFLATE"])
    reference = osr.SpatialReference()
    reference.ImportFromEPSG(epsg)
    written.SetProjection(reference.ExportToWkt())
    written.SetGeoTransform(geotransform)
    for index, band in enumerate(bands):
        written.GetRasterBand(index + 1).WriteArray(numpy.asarray(band, numpy.float32))


def latitudes(dataset):
    reference, degrees = osr.SpatialReference(wkt=dataset.GetProjection()), osr.SpatialReference()
    degrees.ImportFromEPSG(4326)
    degrees.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    reference.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    west, cell, _, north, _, _ = dataset.GetGeoTransform()
    rows, columns = numpy.indices((dataset.RasterYSize, dataset.RasterXSize))
    points = numpy.column_stack([(west + (columns.ravel() + 0.5) * cell), (north - (rows.ravel() + 0.5) * cell)])
    placed = osr.CoordinateTransformation(reference, degrees).TransformPoints(points)
    return numpy.array(placed)[:, 1].reshape(rows.shape)
PYTHON
cat >"$work/write.py" <<'PYTHON'
import sys

import numpy
from osgeo import gdal

work = sys.argv[1]
sys.path.insert(0, work)
import weather

# 4 by 4 cells around uccle and lyon, whose latitudes are on the middle line
for name, latitude, bands in (
    ("uccle", 50.8, (21.5, 12.3, 100 * 1.409 / ((weather.saturation(21.5) + weather.saturation(12.3)) / 2), 2.078, 22.07, 100)),
    ("lyon", 45.72, (26.6, 14.8, 100 * 1.68 / ((weather.saturation(26.6) + weather.saturation(14.8)) / 2), 2, 22.29, 200)),
):
    weather.write(f"{work}/{name}.tif", [numpy.full((4, 4), value) for value in bands], (4, 0.001, 0, latitude + 0.002, 0, -0.001), 4326)
    weather.write(f"{work}/{name}-temperatures.tif", [numpy.full((4, 4), value) for value in bands[:2]], (4, 0.001, 0, latitude + 0.002, 0, -0.001), 4326)

dem = gdal.Open(f"{work}/dem.tif")
height = dem.ReadAsArray()
latitude = weather.latitudes(dem)
numpy.save(f"{work}/latitude.npy", latitude)
above = weather.radiation_above_the_air(187, latitude)
random = numpy.random.default_rng(56)
draw = lambda low, high: random.uniform(low, high, height.shape)
lowest, wind, sun = draw(-5, 25), draw(0.5, 8), draw(0.15, 0.75)
grid = dem.GetGeoTransform()
humidity = draw(20, 100)
weather.write(f"{work}/random.tif", [lowest + draw(1, 20), lowest, humidity, wind, sun * above, height], grid, 32632)
# one temperature all day, since i.evapo.pm takes one
warm = numpy.maximum(lowest, 1)
weather.write(f"{work}/dry.tif", [warm, warm, numpy.minimum(humidity, 90), wind, sun * above, height], grid, 32632)
weather.write(f"{work}/saturated.tif", [warm, warm, numpy.full(height.shape, 100), wind, sun * above, height], grid, 32632)
PYTHON
python3 "$work/write.py" "$work" || exit 1

run() { # <image> <weather> <date> <output> <arguments for the grid>...
  cat >"$work/layer.toml" <<TOML
[[layer]]
name = "water"
source = { kind = "cog", path = "$work/$1.tif" }
gray = { min = 0.0, max = 10.0 }

[[layer.op]]
kind = "plant_water_use"
weather = "$2"
date = "$3"
TOML
  "$geoplumb" run "$work/layer.toml" water "${@:5}" -o "$work/$4.tif" >"$work/run.log" 2>&1 || { echo "FAIL: $4"; cat "$work/run.log"; exit 1; }
}
alps=(--bbox 360000,5140020,390000,5170020 --crs EPSG:32632 --resolution 30)
run uccle every 2025-07-06 uccle-water --bbox 4,50.798,4.004,50.802 --crs EPSG:4326 --resolution 0.001
run lyon every 2025-07-15 lyon-water --bbox 4,45.718,4.004,45.722 --crs EPSG:4326 --resolution 0.001
run lyon-temperatures temperatures 2025-07-15 lyon-hargreaves --bbox 4,45.718,4.004,45.722 --crs EPSG:4326 --resolution 0.001
for name in random dry saturated; do run $name every 2025-07-06 $name-water "${alps[@]}"; done
gdal_translate -q -b 1 -b 2 "$work/random.tif" "$work/random-temperatures.tif"
run random-temperatures temperatures 2025-07-06 random-hargreaves "${alps[@]}"

python3 - "$work" <<'PYTHON' || exit 1
import sys

import numpy
from osgeo import gdal

work = sys.argv[1]
sys.path.insert(0, work)
import weather

above = weather.radiation_above_the_air(187, numpy.load(f"{work}/latitude.npy"))
grid = gdal.Open(f"{work}/dem.tif").GetGeoTransform()
for name in ("dry", "saturated"):
    bands = gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)
    # i.evapo.pm takes a tenth off as the heat that goes into the ground
    hourly = weather.net_radiation(*bands, above) / 24 / 0.9
    weather.write(f"{work}/{name}-net.tif", [hourly], grid, 32632)
PYTHON
cat >"$work/grass.sh" <<GRASS
set -e
for name in dry saturated; do
  r.in.gdal input=$work/\$name-net.tif output=\$name.net
  for band in 1 3 4 6; do r.in.gdal input=$work/\$name.tif band=\$band output=\$name.b\$band; done
  g.region raster=\$name.net
  r.mapcalc "\$name.grass = 0.12"
  i.evapo.pm elevation=\$name.b6 temperature=\$name.b1 relativehumidity=\$name.b3 windspeed=\$name.b4 netradiation=\$name.net cropheight=\$name.grass output=\$name.water
  r.out.gdal -f input=\$name.water output=$work/\$name-grass.tif type=Float64
done
# the same net radiation without a deficit leaves the part of radiation
r.mapcalc "full = 100.0"
i.evapo.pm elevation=dry.b6 temperature=dry.b1 relativehumidity=full windspeed=dry.b4 netradiation=dry.net cropheight=dry.grass output=radiation
r.out.gdal -f input=radiation output=$work/dry-radiation-grass.tif type=Float64
GRASS
grass --tmp-project EPSG:32632 --exec bash "$work/grass.sh" >"$work/grass.log" 2>&1 || { cat "$work/grass.log"; exit 1; }

python3 - "$work" <<'PYTHON'
import sys

import numpy
from osgeo import gdal

work = sys.argv[1]
sys.path.insert(0, work)
import weather

passed = True


def read(name):
    return gdal.Open(f"{work}/{name}.tif").ReadAsArray().astype(float)


def result(name, text, ok):
    global passed
    passed &= bool(ok)
    print(f"RESULT {name}: {text} {'PASS' if ok else 'FAIL'}")


for name, output, printed, within in (("example 18", "uccle-water", 3.88, 0.03), ("example 20", "lyon-water", 4.56, 0.03), ("example 20, hargreaves", "lyon-hargreaves", 5.0, 0.05)):
    value = read(output)[2, 2]
    result(name, f"{value:.3f} mm, FAO 56 prints {printed}", abs(value - printed) <= within)
above = weather.radiation_above_the_air(187, numpy.load(f"{work}/latitude.npy"))
bands = read("random")
for name, output, expected in (
    ("penman and monteith", "random-water", weather.penman_monteith(*bands, above)),
    ("hargreaves", "random-hargreaves", weather.hargreaves(bands[0], bands[1], above)),
):
    difference = abs(read(output) - expected).max()
    result(name, f"largest difference to the equations in numpy {difference:.1e} mm over {expected.min():.2f} to {expected.max():.2f}", difference < 1e-5)
ours, theirs = read("saturated-water"), read("saturated-grass") * 24
relative = abs(theirs / ours - 1)
result("saturated air", f"i.evapo.pm differs by {numpy.median(relative):.2%} in the median and {relative.max():.2%} at most", relative.max() <= 0.03)
dry, dry_theirs = read("dry"), read("dry-grass") * 24
slope = 4098 * weather.saturation(dry[0]) / (dry[0] + 237.3) ** 2
gamma = 0.000665 * 101.3 * ((293 - 0.0065 * dry[5]) / 293) ** 5.26
radiation = 0.408 * slope * weather.net_radiation(*dry, above) / (slope + gamma * (1 + 0.34 * dry[3]))
share_of_ours, share_of_theirs = read("dry-water") - radiation, dry_theirs - read("dry-radiation-grass") * 24
counted = share_of_ours > 0.5
ratio = numpy.median(share_of_theirs[counted] / share_of_ours[counted])
print(f"INFO dry air: i.evapo.pm has {numpy.median(dry_theirs):.2f} mm in the median and geoplumb {numpy.median(read('dry-water')):.2f}")
result("dry air", f"the part of wind and dry air of i.evapo.pm is {ratio:.3f} of ours, 0.1 with its density of the air", 0.095 <= ratio <= 0.105)
print("PROOF PASS" if passed else "PROOF FAIL")
sys.exit(not passed)
PYTHON
