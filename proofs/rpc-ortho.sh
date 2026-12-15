#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/rpc-ortho.sh
# an rpc layer against gdalwarp -rpc -et 0 on a synthetic scene over lauterbrunnen and the jungfrau, 900 m to 4158 m.
# the scene is worldcover n45e006 cut to the scene's ground and resampled to 3400 by 3248 pixels, with overviews at 3
# and 9, given md_dg.RPB's coefficients with its ground, image and height scales doubled from the image size and its
# offsets moved to 7.93 e 46.555 n, written through gdal's RPC metadata domain into the geotiff rpc tag. it runs as a
# byte image declared categorical against -r near and as a float32 copy declared continuous against -r bilinear, each
# at a constant height of 2400 m and over copernicus glo-30 n46 e007 with RPC_DEM_SRS=EPSG:4326+3855, in EPSG:4326 and
# utm 32n. each runs on the layer's own grid against gdalwarp's default grid with -ovr NONE, and at two and four times
# that pixel size over the whole scene with -te -tr and -ovr AUTO, the sizes geoplumb computes the layer at, where
# both widen the kernel, reading the base level at two and the overview at 3 at four. gdalwarp warps each of these
# outputs as one chunk, so its overview and kernel scale come from the whole scene as geoplumb's do
# thresholds, fixed before the first run: gdalwarp's grid, the same size and each geotransform term within 1e-9 of a
# pixel, the same cells valid, and on cells valid in both, near values equal and bilinear values within 1e-6 of the
# scene's value range
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover"

python3 -I - "$(dirname "$0")/../crates/geoplumb/tests/rpc_fixture/md_dg.RPB" "$worldcover" "$work" <<'EOF' \
  || { echo "FAIL: writing the scene"; exit 1; }
import shutil
import sys
from pathlib import Path

from osgeo import gdal

gdal.UseExceptions()
rpb, worldcover, work = sys.argv[1], sys.argv[2], Path(sys.argv[3])
shutil.copy(rpb, work / "md_dg.RPB")
gdal.GetDriverByName("GTiff").Create(str(work / "md_dg.tif"), 1, 1, 1, gdal.GDT_Byte)
rpc = gdal.Open(str(work / "md_dg.tif")).GetMetadata("RPC")
scale = 2
columns, rows = 1700 * scale, 1624 * scale
rpc.update(
    LONG_OFF="7.93",
    LAT_OFF="46.555",
    HEIGHT_OFF="2400",
    SAMP_OFF=str(columns // 2),
    LINE_OFF=str(rows // 2),
    SAMP_SCALE=str(float(rpc["SAMP_SCALE"]) * scale),
    LINE_SCALE=str(float(rpc["LINE_SCALE"]) * scale),
    LONG_SCALE=str(float(rpc["LONG_SCALE"]) * scale),
    LAT_SCALE=str(float(rpc["LAT_SCALE"]) * scale),
    HEIGHT_SCALE=str(float(rpc["HEIGHT_SCALE"]) * scale),
)
cover = gdal.Warp(
    "", worldcover, format="MEM", outputBounds=(7.89, 46.525, 7.97, 46.585), width=columns, height=rows,
    resampleAlg="near",
)
for name, data_type, overview_resampling in [("landcover", gdal.GDT_Byte, "NEAREST"),
                                             ("landcover_float", gdal.GDT_Float32, "AVERAGE")]:
    path = work / f"{name}.tif"
    scene = gdal.GetDriverByName("GTiff").Create(
        str(path), columns, rows, 1, data_type, ["COMPRESS=DEFLATE", "TILED=YES"]
    )
    band = scene.GetRasterBand(1)
    band.SetNoDataValue(0)
    band.WriteArray(cover.GetRasterBand(1).ReadAsArray())
    scene.SetMetadata(rpc, "RPC")
    scene.BuildOverviews(overview_resampling, [3, 9])
    scene = None
    sidecars = [p.name for p in work.glob(f"{name}*") if p.suffix.lower() in (".rpb", ".txt", ".xml")]
    assert not sidecars, sidecars
    assert gdal.Open(str(path)).GetMetadata("RPC"), name
EOF

# name, image, value kind, gdalwarp resampling
images="landcover landcover categorical near
float landcover_float continuous bilinear"
# name, crs
crss="geographic EPSG:4326
utm EPSG:32632"
names=""
while read -r image file kind method; do
  while read -r place crs; do
    cat >"$work/$image.$place.toml" <<TOML
[[layer]]
name = "dem"
source = { kind = "cog", path = "$dem" }

[[layer]]
name = "constant"
source = { kind = "cog", path = "$work/$file.tif", value_kind = "$kind", nodata = 0, rpc = { height = 2400, crs = "$crs" } }

[[layer]]
name = "terrain"
source = { kind = "cog", path = "$work/$file.tif", value_kind = "$kind", nodata = 0, rpc = { dem = "dem", dem_crs = "EPSG:4326+3855", crs = "$crs" } }
TOML
    for heights in constant terrain; do
      case $heights in
        constant) to=(-to RPC_HEIGHT=2400) ;;
        terrain) to=(-to "RPC_DEM=$dem" -to RPC_DEM_SRS=EPSG:4326+3855) ;;
      esac
      name=$image.$place.$heights
      "$geoplumb" run "$work/$image.$place.toml" "$heights" -o "$work/$name.native.run.tif" >"$work/$name.log" 2>&1 \
        || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
      gdalwarp -q -rpc "${to[@]}" -t_srs "$crs" -r "$method" -et 0 -ovr NONE \
        "$work/$file.tif" "$work/$name.native.gdal.tif" || { echo "FAIL: gdalwarp on $name"; exit 1; }
      names="$names $name.native:$method"
      for coarsening in 2 4; do
        read -r bbox pixel < <(python3 -I - "$work/$name.native.run.tif" "$coarsening" <<'EOF'
import sys
from osgeo import gdal
gdal.UseExceptions()
native = gdal.Open(sys.argv[1])
coarsening = int(sys.argv[2])
left, pixel, _, top, _, _ = native.GetGeoTransform()
pixel *= coarsening
columns, rows = -(-native.RasterXSize // coarsening), -(-native.RasterYSize // coarsening)
print(f"{left!r},{top - rows * pixel!r},{left + columns * pixel!r},{top!r} {pixel!r}")
EOF
        )
        "$geoplumb" run "$work/$image.$place.toml" "$heights" --bbox "$bbox" --crs "$crs" --resolution "$pixel" \
          -o "$work/$name.coarse$coarsening.run.tif" >"$work/$name.log" 2>&1 \
          || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name at $pixel"; exit 1; }
        gdalwarp -q -rpc "${to[@]}" -t_srs "$crs" -te ${bbox//,/ } -tr "$pixel" "$pixel" -r "$method" -et 0 -ovr AUTO \
          "$work/$file.tif" "$work/$name.coarse$coarsening.gdal.tif" || { echo "FAIL: gdalwarp on $name at $pixel"; exit 1; }
        names="$names $name.coarse$coarsening:$method"
      done
    done
  done <<<"$crss"
done <<<"$images"

# shellcheck disable=SC2086
python3 -I - "$work" $names <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
failures = []
scene_dataset = gdal.Open(str(work / "landcover_float.tif"))
scene = scene_dataset.GetRasterBand(1).ReadAsArray()
scene_range = float(scene[scene != 0].max() - scene[scene != 0].min())


def valid_cells(dataset):
    band = dataset.GetRasterBand(1)
    values = band.ReadAsArray().astype(float)
    nodata = band.GetNoDataValue()
    valid = numpy.isfinite(values)
    if nodata is not None:
        valid &= values != nodata
    return values, valid


for entry in sys.argv[2:]:
    name, method = entry.split(":")
    failures_before = len(failures)
    ours_dataset = gdal.Open(str(work / f"{name}.run.tif"))
    theirs_dataset = gdal.Open(str(work / f"{name}.gdal.tif"))
    ours_size = (ours_dataset.RasterXSize, ours_dataset.RasterYSize)
    theirs_size = (theirs_dataset.RasterXSize, theirs_dataset.RasterYSize)
    ours_transform = ours_dataset.GetGeoTransform()
    theirs_transform = theirs_dataset.GetGeoTransform()
    if ours_size != theirs_size:
        failures.append(f"{name}: geoplumb {ours_size}, gdal {theirs_size}, geotransform {ours_transform}, "
                        f"gdal {theirs_transform}")
        print(f"RESULT {name}: grid differs FAIL")
        continue
    pixel = abs(theirs_transform[1])
    if any(abs(a - b) > 1e-9 * pixel for a, b in zip(ours_transform, theirs_transform)):
        failures.append(f"{name}: geotransform {ours_transform}, gdal {theirs_transform}")
    ours, ours_valid = valid_cells(ours_dataset)
    theirs, theirs_valid = valid_cells(theirs_dataset)
    validity_differs = int((ours_valid != theirs_valid).sum())
    both = ours_valid & theirs_valid
    difference = numpy.abs(ours - theirs)[both]
    tolerance = 0.0 if method == "near" else 1e-6 * scene_range
    outside = int((difference > tolerance).sum())
    largest = float(difference.max()) if difference.size else float("nan")
    if validity_differs:
        failures.append(f"{name}: {validity_differs} cells valid in one output only")
    if outside:
        failures.append(f"{name}: {outside} of {both.sum()} cells differ by more than {tolerance:.3g}")
    if not both.any():
        failures.append(f"{name}: no cell valid in both")
    print(f"RESULT {name}: {ours_size[0]}x{ours_size[1]}, {both.sum()} cells valid in both, {validity_differs} valid "
          f"in one only, {outside} past {tolerance:.3g}, largest difference {largest:.4g} "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
