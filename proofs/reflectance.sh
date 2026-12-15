#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb built with --features jp2> GEOPLUMB_PROOF_DATA=<directory> OTB_DIR=<otb 10.0.0> proofs/reflectance.sh
# dimap and til layers with toa_reflectance = true against OTB 10.0.0's OpticalCalibration -level toa -clamp false.
# no complete digital number product of these satellites is free, so every product metadata file here is edited or
# written by this script, and geoplumb and otb read the same one:
# - digital numbers with their own calibration: the cuts of a pleiades 1a, a worldview 2 and a quickbird product in
#   otb's test data, multispectral and panchromatic. their metadata is there only as ossim's .geom, whose gains,
#   absCalFactors, irradiances, sun elevation and dates are written into a .TIL and .IMD, or for pleiades into esa's
#   pleiades 1b DIM. worldview 2's effective bandwidths are not in the .geom and come from otb's own table.
# - esa's pleiades 1b and spot 6 products, delivered with RADIOMETRIC_PROCESSING=REFLECTANCE, with their DIM rewritten
#   as BASIC: each radiance gain multiplied by the 10000 of Band_Reflectance, so a pixel gives the same radiance in
#   one step. the unedited DIM is a layer too, and must give what otb gives for the rewritten one.
# two differences of otb are kept out: it applies the first Band_Radiance of a DIM to the first band of the image, where
# esa's pleiades DIM lists B0 to B3 and the image is B2 B1 B0 B3, so the rewritten DIMs list their bands in image order,
# and it takes spot 6's sun elevation from the top left of the scene, so it is given the center's.
# otb's output is orthorectified with gdalwarp -rpc -et 0 at height 0 in EPSG:4326, -r near against a categorical layer
# and -r bilinear against a continuous one, over the middle 2000 by 2000 pixels of the layer's own grid or all of it.
# thresholds, fixed before the first run:
# otb gives the same reflectance within 1e-6 for the written products as for the cuts beside their .geom, except for the
# pleiades multispectral one, whose .geom lists its values in an order other than its bands;
# geoplumb and otb have values in the same cells, at least 1000 of them and within 1e-6 of each other, and at least
# half of otb's are between 0.01 and 1;
# a pleiades neo layer, which otb reads and geoplumb does not, fails naming PNEO_SENSOR
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
source "$(dirname "$0")/otb.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features jp2}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
declare -A dim
for entry in "${esa_dimaps[@]}"; do
  dim[${entry%%|*}]=${entry#*|}
done
otb_inputs=("${otb_data_files[@]%%|*}")
require_inputs "${dim[@]}" "${otb_inputs[@]/#/$otb_data/}"

# prints name, layer source kind, layer image, image otb reads, file otb's reading is checked against or -, sun elevation
python3 -I - "$work" "$otb_data" "$(dirname "$0")/../crates/geoplumb/tests/rpc_fixture/md_dg.RPB" \
  "${dim[phr1b_ms]}" "${dim[phr1b_pan]}" "${dim[spot6_ms]}" "${dim[spot6_pan]}" >"$work/products.txt" <<'PYTHON' \
  || { echo "FAIL: writing the products"; exit 1; }
import shutil
import sys
import xml.etree.ElementTree as ElementTree
from pathlib import Path

from osgeo import gdal

gdal.UseExceptions()
work, otb_data, rpb = Path(sys.argv[1]), Path(sys.argv[2]), sys.argv[3]
phr1b_ms, phr1b_pan, spot6_ms, spot6_pan = map(Path, sys.argv[4:])
measurements_path = "Radiometric_Data/Radiometric_Calibration/Instrument_Calibration/Band_Measurement_List"
# most of the cuts have a south-up geotransform, and geoplumb reads a south-up GeoTIFF from its last row
gdal.SetConfigOption("GDAL_PAM_ENABLED", "NO")
without_georeferencing = ["TILED=YES", "PROFILE=BASELINE"]
channels = ["RED_CHANNEL", "GREEN_CHANNEL", "BLUE_CHANNEL", "ALPHA_CHANNEL"]


def basic_dim(dim):
    # the DIM with one gain per band from pixel to radiance, its bands in image order
    tree = ElementTree.parse(dim)
    root = tree.getroot()
    root.find(".//RADIOMETRIC_PROCESSING").text = "BASIC"
    measurements = root.find(measurements_path)
    reflectance = {band.findtext("BAND_ID"): band for band in measurements.findall("Band_Reflectance")}
    for radiance in measurements.findall("Band_Radiance"):
        from_pixel = reflectance[radiance.findtext("BAND_ID")]
        gain = float(radiance.findtext("GAIN"))
        bias = float(radiance.findtext("BIAS")) + float(from_pixel.findtext("BIAS")) / gain
        radiance.find("GAIN").text = repr(gain * float(from_pixel.findtext("GAIN")))
        radiance.find("BIAS").text = repr(bias)
    for band in reflectance.values():
        measurements.remove(band)
    display = root.find(".//Band_Display_Order")
    image_order = list(dict.fromkeys(display.findtext(channel) for channel in channels if display.find(channel) is not None))
    measurements[:] = sorted(measurements, key=lambda band: image_order.index(band.findtext("BAND_ID")))
    return tree


def center_sun_elevation(root):
    for values in root.iter("Located_Geometric_Values"):
        if values.findtext("LOCATION_TYPE") == "Center":
            return values.find("Solar_Incidences/SUN_ELEVATION")


def geom_values(name):
    lines = (otb_data / f"{name}.geom").read_text().splitlines()
    pairs = (line.split(":", 1) for line in lines if line.startswith("support_data."))
    return {key.removeprefix("support_data."): value.replace('"', "").strip(" ;") for key, value in pairs}


def report(name, kind, layer_image, otb_image, checked_against="-", sun_elevation="-"):
    print(name, kind, layer_image, otb_image, checked_against, sun_elevation, sep="|")


for name, dim in [("phr1b_ms", phr1b_ms), ("phr1b_pan", phr1b_pan), ("spot6_ms", spot6_ms), ("spot6_pan", spot6_pan)]:
    directory = work / name
    directory.mkdir()
    for file in dim.parent.iterdir():
        if file != dim:
            (directory / file.name).symlink_to(file)
    tree = basic_dim(dim)
    tree.write(directory / dim.name, encoding="UTF-8", xml_declaration=True)
    sun_elevation = center_sun_elevation(tree.getroot()).text if name.startswith("spot6") else "-"
    report(f"{name}.basic", "dimap", directory / dim.name, directory / dim.name, sun_elevation=sun_elevation)
    report(f"{name}.delivered", "dimap", dim, directory / dim.name, sun_elevation=sun_elevation)

for name, template in [("phr_xs", phr1b_ms), ("phr_pan", phr1b_pan)]:
    geom = geom_values(name)
    directory = work / name
    directory.mkdir()
    image = gdal.Translate(str(directory / "image.tif"), str(otb_data / f"{name}.tif"), creationOptions=without_georeferencing)
    tree = basic_dim(template)
    root = tree.getroot()
    dimensions = root.find("Raster_Data/Raster_Dimensions")
    dimensions.find("NCOLS").text, dimensions.find("NROWS").text = str(image.RasterXSize), str(image.RasterYSize)
    for tiling in dimensions.findall("Tile_Set"):
        dimensions.remove(tiling)
    access = root.find("Raster_Data/Data_Access")
    access.find("DATA_FILE_FORMAT").text = "image/tiff"
    access.find("Data_Files/Data_File/DATA_FILE_PATH").set("href", "image.tif")
    strip = root.find("Dataset_Sources/Source_Identification/Strip_Source")
    strip.find("MISSION_INDEX").text = strip.find("INSTRUMENT_INDEX").text = geom["instrument_index"]
    strip.find("IMAGING_DATE").text, strip.find("IMAGING_TIME").text = geom["image_date"].split("T")
    root.find(".//PRODUCTION_DATE").text = geom["production_date"]
    center_sun_elevation(root).text = geom["elevation_angle"].split()[1]
    measurements = root.find(measurements_path)
    # ossim's lists are in the order of B0 to B3, as their irradiances 1915 1830 1594 1060 are blue to near infrared
    bands = ["P"] if name == "phr_pan" else ["B0", "B1", "B2", "B3"]
    for field, path in [("physical_gain", "Band_Radiance/GAIN"), ("physical_bias", "Band_Radiance/BIAS"),
                        ("solar_irradiance", "Band_Solar_Irradiance/VALUE")]:
        kind, value_name = path.split("/")
        values = dict(zip(bands, geom[field].split(), strict=True))
        for measurement in measurements.findall(kind):
            measurement.find(value_name).text = values[measurement.findtext("BAND_ID")]
    rpc_file = next(component.find("COMPONENT_PATH").get("href") for component in root.iter("Component")
                    if component.findtext("COMPONENT_TITLE") == "RPC Model")
    shutil.copy(template.parent / rpc_file, directory)
    tree.write(directory / f"DIM_{name}.XML", encoding="UTF-8", xml_declaration=True)
    dim = directory / f"DIM_{name}.XML"
    report(name, "dimap", dim, dim, otb_data / f"{name}.tif" if name == "phr_pan" else "-")

# otb's WorldView2ImageMetadataInterface uses these for a .geom, and reads the .IMD's otherwise
bandwidths = {"P": 0.2846, "C": 0.0473, "B": 0.0543, "G": 0.063, "Y": 0.0374, "R": 0.0574, "RE": 0.0393, "N": 0.0989,
              "N2": 0.0996}
for name in ["WV2_MUL_ROI_1000_100", "WV2_PAN_ROI_1000_100", "QB_MUL_ROI_1000_100", "QB_PAN_ROI_1000_100"]:
    geom = geom_values(name)
    directory = work / name
    directory.mkdir()
    image = gdal.Translate(str(directory / f"{name}.tif"), str(otb_data / f"{name}.tif"), outputType=gdal.GDT_UInt16,
                           creationOptions=without_georeferencing)
    shutil.copy(rpb, directory / f"{name}.RPB")
    columns, rows = image.RasterXSize, image.RasterYSize
    lines = [f"generationTime = {geom['generation_date']};", f'bandId = "{geom["band_id"]}";',
             f"bitsPerPixel = {geom['bits_per_pixel']};", f"numRows = {rows};", f"numColumns = {columns};"]
    for band in geom["band_name_list"].split():
        factor = geom.get(f"{band}_band_absCalFactor") or geom["absCalFactor"]
        lines += [f"BEGIN_GROUP = BAND_{band}", f"\tTDILevel = {geom['TDI_level']};", f"\tabsCalFactor = {factor};",
                  f"\teffectiveBandwidth = {bandwidths[band]};", f"END_GROUP = BAND_{band}"]
    lines += ["BEGIN_GROUP = IMAGE_1", f'\tsatId = "{geom["sat_id"]}";', f"\tfirstLineTime = {geom['tlc_date']};",
              f"\tmeanSunAz = {geom['azimuth_angle']};", f"\tmeanSunEl = {geom['elevation_angle']};",
              f"\tmeanSatAz = {geom['sat_azimuth_angle']};", f"\tmeanSatEl = {geom['sat_elevation_angle']};",
              "END_GROUP = IMAGE_1", "END;", ""]
    (directory / f"{name}.IMD").write_text("\n".join(lines))
    (directory / f"{name}.TIL").write_text(
        f'numTiles = 1;\nBEGIN_GROUP = TILE_1\n\tfilename = "{name}.tif";\n\tULColOffset = 0;\n\tULRowOffset = 0;\n'
        f"\tLRColOffset = {columns - 1};\n\tLRRowOffset = {rows - 1};\nEND_GROUP = TILE_1\nEND;\n")
    report(name, "til", directory / f"{name}.TIL", directory / f"{name}.tif", otb_data / f"{name}.tif")
PYTHON

calibrate() {
  # calibrate <image> <output> <sun elevation or -> runs otb once per output
  [ -e "$2" ] && return
  local sun=()
  [ "$3" = - ] || sun=(-acqui.sun.elev "$3")
  run_otb OpticalCalibration -in "$1" -level toa -clamp false "${sun[@]}" -out "$2" float >"$2.log" 2>&1 \
    || { cat "$2.log"; echo "FAIL: otb on $1"; exit 1; }
}

names=""
while IFS='|' read -r name kind layer_image otb_image checked_against sun_elevation; do
  names="$names $name"
  product=${name%%.*}
  calibrate "$otb_image" "$work/$product.otb.tif" "$sun_elevation"
  [ "$checked_against" = - ] || calibrate "$checked_against" "$work/$product.geom.tif" -
  # gdalwarp's default grid is the layer's own
  read -r bbox pixel < <(python3 -I - "$otb_image" "$work/$product.otb.tif" "$work/$product.otb.vrt" <<'PYTHON'
import sys
from osgeo import gdal
gdal.UseExceptions()
product = gdal.Open(sys.argv[1])
calibrated = gdal.Translate(sys.argv[3], sys.argv[2], format="VRT")
calibrated.SetMetadata(product.GetMetadata("RPC"), "RPC")
calibrated.FlushCache()
grid = gdal.Warp("", product, format="VRT", rpc=True, errorThreshold=0, transformerOptions=["RPC_HEIGHT=0"])
left, pixel, _, top, _, _ = grid.GetGeoTransform()
columns, rows = min(grid.RasterXSize, 2000), min(grid.RasterYSize, 2000)
left += (grid.RasterXSize - columns) // 2 * pixel
top -= (grid.RasterYSize - rows) // 2 * pixel
print(f"{left!r},{top - rows * pixel!r},{left + columns * pixel!r},{top!r} {pixel!r}")
PYTHON
)
  [ -n "${pixel:-}" ] || { echo "FAIL: no rpc grid for $name"; exit 1; }
  for value_kind in categorical continuous; do
    case $value_kind in
      categorical) method=near ;;
      continuous) method=bilinear ;;
    esac
    cat >"$work/$name.$method.toml" <<TOML
[[layer]]
name = "scene"
source = { kind = "$kind", path = "$layer_image", value_kind = "$value_kind", toa_reflectance = true, rpc = { height = 0, crs = "EPSG:4326" } }
TOML
    "$geoplumb" run "$work/$name.$method.toml" scene --bbox "$bbox" --crs EPSG:4326 --resolution "$pixel" \
      -o "$work/$name.$method.run.tif" >"$work/$name.log" 2>&1 \
      || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
    gdalwarp -q -overwrite -rpc -to RPC_HEIGHT=0 -te ${bbox//,/ } -tr "$pixel" "$pixel" -r "$method" -et 0 -ovr NONE \
      -dstnodata nan "$work/$product.otb.vrt" "$work/$name.$method.otb.tif" || { echo "FAIL: gdalwarp on $name"; exit 1; }
  done
done <"$work/products.txt"

cat >"$work/pneo.toml" <<TOML
[[layer]]
name = "scene"
source = { kind = "dimap", path = "${dim[pneo_ms]}", toa_reflectance = true, rpc = { height = 0 } }
TOML
"$geoplumb" run "$work/pneo.toml" scene -o "$work/pneo.tif" >"$work/pneo.log" 2>&1 && : >"$work/pneo.log"

# shellcheck disable=SC2086
python3 -I - "$work" $names <<'PYTHON'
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
    return dataset.ReadAsArray().reshape(dataset.RasterCount, dataset.RasterYSize, dataset.RasterXSize).astype(float)


for geom in sorted(work.glob("*.geom.tif")):
    product = geom.name.removesuffix(".geom.tif")
    largest = float(numpy.abs(bands_of(geom) - bands_of(work / f"{product}.otb.tif")).max())
    if not largest <= 1e-6:
        failures.append(f"{product}: otb's reflectances from the .geom and the written product differ by {largest}")
    print(f"RESULT {product}.metadata: otb's largest difference from the .geom {largest:.2g} "
          f"{'PASS' if largest <= 1e-6 else 'FAIL'}")

for name in sys.argv[2:]:
    for method in ["near", "bilinear"]:
        failures_before = len(failures)
        ours, theirs = bands_of(work / f"{name}.{method}.run.tif"), bands_of(work / f"{name}.{method}.otb.tif")
        if ours.shape != theirs.shape:
            failures.append(f"{name} {method}: geoplumb {ours.shape}, otb {theirs.shape}")
            continue
        theirs_valid = ~numpy.isnan(theirs)
        one_only = int((numpy.isnan(ours) == theirs_valid).sum())
        both = theirs_valid & ~numpy.isnan(ours)
        plausible = float(((theirs[both] > 0.01) & (theirs[both] < 1)).mean()) if both.any() else 0.0
        if both.sum() < 1000 or plausible < 0.5:
            inconclusive.append(f"{name} {method}: {both.sum()} cells in both, {plausible:.0%} of otb's from 0.01 to 1")
            continue
        difference = numpy.abs(ours - theirs)[both]
        outside = int((difference > 1e-6).sum())
        if one_only:
            failures.append(f"{name} {method}: {one_only} cells have a value in one output only")
        if outside:
            failures.append(f"{name} {method}: {outside} cells differ by more than 1e-6")
        means = " ".join(f"{numpy.nanmean(band):.4f}" for band in theirs)
        print(f"RESULT {name}.{method}: {len(ours)} bands, {both.sum()} cells, {one_only} in one output only, otb's "
              f"means {means}, largest difference {difference.max():.2g} "
              f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

refused = "PNEO_SENSOR" in (work / "pneo.log").read_text()
if not refused:
    failures.append("pneo_ms: the layer does not fail naming PNEO_SENSOR")
print(f"RESULT pneo_ms.refused: {'PASS' if refused else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
for reason in inconclusive:
    print("INCONCLUSIVE:", reason)
sys.exit(3 if failures else 4 if inconclusive else 0)
PYTHON
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  4) echo "INCONCLUSIVE: see the INCONCLUSIVE lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
