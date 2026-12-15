#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb built with --features jp2> GEOPLUMB_PROOF_DATA=<directory> proofs/rpc-ortho.sh
# an rpc layer against gdalwarp -rpc -et 0 on a synthetic scene over lauterbrunnen and the jungfrau, 900 m to 4158 m.
# the scene is worldcover n45e006 cut to the scene's ground and resampled to 3400 by 3248 pixels, with overviews at 3
# and 9, given md_dg.RPB's coefficients with its ground, image and height scales doubled from the image size and its
# offsets moved to 7.93 e 46.555 n, written through gdal's RPC metadata domain into the geotiff rpc tag. it runs as a
# byte image declared categorical against -r near and as a float32 copy declared continuous against -r bilinear and,
# with resampling = "cubic", -r cubic, each at a constant height of 2400 m and over copernicus glo-30 n46 e007 with
# RPC_DEM_SRS=EPSG:4326+3855, in EPSG:4326 and utm 32n. each runs on the layer's own grid against gdalwarp's default
# grid with -ovr NONE, and at two and four times that pixel size over the whole scene with -te -tr and -ovr AUTO, the
# sizes geoplumb computes the layer at, where both widen the kernel, reading the base level at two and the overview at
# 3 at four. gdalwarp warps each of these outputs as one chunk, so its overview and kernel scale come from the whole
# scene as geoplumb's do. gdal's own rpc test files run on the layer's own grid against -r near: byte_rpc.tif with its
# rpcs in the tiff tag, and its pixels without the tag beside test_rpc.txt and beside md_dg.RPB, at height 0 in
# EPSG:4326, and unstable_rpc_with_dem_source.tif over its DEM with RPC_DEM_MISSING_VALUE=0 in EPSG:3857, as gdal's
# warp tests run it. geoplumb reads only square DEM pixels, so that DEM is resampled to its row height for both.
# gdal's sensor product test files run at height 0 in EPSG:4326 against -r near on the layer's own grid: md_dg_2.tif
# beside its <isd> XML, testtil.til beside md_dg.RPB, and the dimap2 single component product with md_dg.RPB's values
# written into its placeholder RPC file under PHR_SENSOR and PNEO_SENSOR, and under PHR_SENSOR with its tiles as
# lossless JPEG 2000. the dimap ones also run at two and four times that pixel size, where both read the base level at
# two and the mosaic overview at four, except the JPEG 2000 tiles, which are too small for overviews. esa's pleiades
# neo, spot 6 and pleiades 1b sensor products, multispectral and panchromatic, each one JPEG 2000 file or two in 2048
# pixel codestream tiles with five overviews, run at height 0 in EPSG:4326 declared categorical against -r near and
# continuous against -r bilinear and -r cubic, on the layer's own grid and at two and four times that pixel size, with
# gdalwarp's -wm 9000 so it warps each output as one chunk. at four times, where both read the overview at 2, gdalwarp
# reads the product's pixels and JPEG 2000 overviews from a GeoTIFF copy, as gdal's DIMAP driver gives other pixels
# than the JPEG 2000 overview of an image with an odd width or height.
# geoplumb info's rpc grid is checked against gdalwarp -rpc with no options, which warps to EPSG:4326 at height 0 or a
# DIM's Center.H, on all fifteen scenes
# thresholds, fixed before the first run: gdalwarp's grid, the same size and each geotransform term within 1e-9 of a
# pixel, the same cells valid, and on cells valid in both, near values equal and bilinear and cubic values within 1e-6
# of the scene's value range, which is equality on the integer outputs. added after the first run on esa's products
# and before the first cubic run: a bilinear or cubic integer value may differ by 1 where gdalwarp's unrounded float64
# value is within 1e-6 of a half, as the two round it to different sides. widened to 1e-4 for cubic after its first run,
# where one pleiades neo panchromatic value is 2.5e-6 from a half and the two differ by up to 4.1e-5 before rounding
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features jp2}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover" "$gdal_rpc_byte" "$gdal_rpc_text" "$gdal_rpc_unstable" "$gdal_rpc_unstable_dem" \
  "$gdal_rpc_isd" "${gdal_dimap_files[@]/#/$gdal_dimap/}" "${gdal_til_files[@]/#/$gdal_til/}" \
  "${esa_dimaps[@]#*|}"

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

python3 -I - "$gdal_rpc_byte" "$work/byte_text.tif" "$work/byte_rpb.tif" <<'EOF' \
  || { echo "FAIL: copying byte_rpc.tif without its rpcs"; exit 1; }
import sys

from osgeo import gdal

gdal.UseExceptions()
values = gdal.Open(sys.argv[1]).ReadAsArray()
for path in sys.argv[2:]:
    copy = gdal.GetDriverByName("GTiff").Create(path, values.shape[1], values.shape[0], 1, gdal.GDT_Byte)
    copy.GetRasterBand(1).WriteArray(values)
    copy = None
    assert not gdal.Open(path).GetMetadata("RPC"), path
EOF
cp "$gdal_rpc_byte" "$work/byte_tag.tif"
cp "$gdal_rpc_text" "$work/byte_text_rpc.txt"
cp "$(dirname "$0")/../crates/geoplumb/tests/rpc_fixture/md_dg.RPB" "$work/byte_rpb.RPB"
cp "$gdal_rpc_unstable" "$work/unstable.tif"
gdalwarp -q -tr 0.005805555555685 0.005805555555685 -r bilinear "$gdal_rpc_unstable_dem" "$work/unstable_dem.tif" \
  || { echo "FAIL: resampling the unstable DEM"; exit 1; }

for image in landcover byte_tag byte_text byte_rpb unstable; do
  "$geoplumb" info "$work/$image.tif" >"$work/$image.info.txt" || { echo "FAIL: geoplumb info on $image"; exit 1; }
  gdalwarp -q -rpc -et 0 -of VRT "$work/$image.tif" "$work/$image.default.vrt" \
    || { echo "FAIL: gdalwarp $image to the default grid"; exit 1; }
done

names=""
for image in byte_tag byte_text byte_rpb; do
  cat >"$work/$image.toml" <<TOML
[[layer]]
name = "scene"
source = { kind = "cog", path = "$work/$image.tif", value_kind = "categorical", nodata = 0, rpc = { height = 0, crs = "EPSG:4326" } }
TOML
  "$geoplumb" run "$work/$image.toml" scene -o "$work/$image.native.run.tif" >"$work/$image.log" 2>&1 \
    || { cat "$work/$image.log"; echo "FAIL: geoplumb run on $image"; exit 1; }
  gdalwarp -q -rpc -r near -et 0 -ovr NONE -srcnodata 0 -dstnodata 0 "$work/$image.tif" "$work/$image.native.gdal.tif" \
    || { echo "FAIL: gdalwarp on $image"; exit 1; }
  names="$names $image.native:near"
done
cat >"$work/unstable.toml" <<TOML
[[layer]]
name = "dem"
source = { kind = "cog", path = "$work/unstable_dem.tif" }

[[layer]]
name = "scene"
source = { kind = "cog", path = "$work/unstable.tif", value_kind = "categorical", nodata = 0, rpc = { dem = "dem", dem_crs = "EPSG:4326", dem_missing_value = 0, crs = "EPSG:3857" } }
TOML
"$geoplumb" run "$work/unstable.toml" scene -o "$work/unstable.native.run.tif" >"$work/unstable.log" 2>&1 \
  || { cat "$work/unstable.log"; echo "FAIL: geoplumb run on unstable"; exit 1; }
gdalwarp -q -rpc -to "RPC_DEM=$work/unstable_dem.tif" -to RPC_DEM_MISSING_VALUE=0 -t_srs EPSG:3857 -r near -et 0 \
  -ovr NONE -srcnodata 0 -dstnodata 0 "$work/unstable.tif" "$work/unstable.native.gdal.tif" \
  || { echo "FAIL: gdalwarp on unstable"; exit 1; }
names="$names unstable.native:near"

# prints the bbox and pixel size of a raster's grid coarsened by a factor, its pixel count rounded up
coarse_grid() {
  python3 -I - "$1" "$2" <<'EOF'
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
}

# md_dg_2.tif uses the old deflate code 32946, which gdal reads and terrano-core does not
gdal_translate -q -co COMPRESS=DEFLATE "$gdal_rpc_isd" "$work/isd.tif" || { echo "FAIL: rewriting md_dg_2.tif"; exit 1; }
cp "$(dirname "$0")/../crates/geoplumb/tests/rpc_fixture/md_dg_2.XML" "$work/isd.XML"
cp -r "$gdal_til" "$work/til"
cp "$(dirname "$0")/../crates/geoplumb/tests/rpc_fixture/md_dg.RPB" "$work/til/testtil.RPB"
# IMG_foo_R1C1.TIF is 20 by 20 with a 10 by 5 overview, so geoplumb offers no mosaic overview where gdal offers one
gdal_translate -q -co TILED=YES -co COMPRESS=LZW "$gdal_dimap/IMG_foo_R1C1.TIF" "$work/R1C1.tif" \
  && gdaladdo -q -r nearest "$work/R1C1.tif" 2 || { echo "FAIL: rebuilding IMG_foo_R1C1.TIF's overview"; exit 1; }
for profile in phr pneo; do
  cp -r "$gdal_dimap" "$work/dimap_$profile"
  # gdal deletes DIM_foo.XML and RPC_foo.XML when it writes over a tile they name
  cp "$work/R1C1.tif" "$work/dimap_$profile/IMG_foo_R1C1.TIF"
done
python3 -I - "$(dirname "$0")/../crates/geoplumb/tests/rpc_fixture/md_dg.RPB" "$work" <<'EOF' \
  || { echo "FAIL: writing md_dg.RPB's values into RPC_foo.XML"; exit 1; }
import re
import shutil
import sys
from pathlib import Path

from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[2])
gdal.GetDriverByName("GTiff").Create(str(work / "rpb.tif"), 1, 1, 1, gdal.GDT_Byte)
shutil.copy(sys.argv[1], work / "rpb.RPB")
rpc = gdal.Open(str(work / "rpb.tif")).GetMetadata("RPC")
# gdal moves the corner pixel of PHR_SENSOR RPCs from 1,1 to 0,0, and PNEO_SENSOR ones are 0,0 already
for profile, corner in [("PHR_SENSOR", 1), ("PNEO_SENSOR", 0)]:
    path = work / f"dimap_{profile.split('_')[0].lower()}" / "RPC_foo.XML"
    text = path.read_text()
    text = text.replace("<METADATA_PROFILE>PHR_SENSOR</METADATA_PROFILE>", f"<METADATA_PROFILE>{profile}</METADATA_PROFILE>")
    for key in ["LAT_OFF", "LONG_OFF", "HEIGHT_OFF", "LINE_SCALE", "SAMP_SCALE", "LAT_SCALE", "LONG_SCALE", "HEIGHT_SCALE"]:
        text = re.sub(rf"<{key}>[^<]*</{key}>", f"<{key}>{rpc[key]}</{key}>", text)
    for key in ["LINE_OFF", "SAMP_OFF"]:
        text = re.sub(rf"<{key}>[^<]*</{key}>", f"<{key}>{float(rpc[key]) + corner}</{key}>", text)
    for key in ["LINE_NUM_COEFF", "LINE_DEN_COEFF", "SAMP_NUM_COEFF", "SAMP_DEN_COEFF"]:
        values = rpc[key].split()
        text = re.sub(rf"<{key}_(\d+)>[^<]*</{key}_\d+>",
                      lambda match: f"<{key}_{match.group(1)}>{values[int(match.group(1)) - 1]}</{key}_{match.group(1)}>",
                      text)
    path.write_text(text)
EOF

cp -r "$work/dimap_phr" "$work/dimap_jp2"
for tile in R1C1 R2C1; do
  gdal_translate -q -of JP2OpenJPEG -co REVERSIBLE=YES -co QUALITY=100 "$gdal_dimap/IMG_foo_$tile.TIF" \
    "$work/$tile.jp2" || { echo "FAIL: writing IMG_foo_$tile.TIF as JPEG 2000"; exit 1; }
  mv "$work/$tile.jp2" "$work/dimap_jp2/IMG_foo_$tile.JP2"
  rm "$work/dimap_jp2/IMG_foo_$tile.TIF"
done
sed -i -e 's/\.TIF"/.JP2"/' -e 's|image/tiff|image/jp2|' "$work/dimap_jp2/DIM_foo.XML"

# name, source kind, image the source opens
products="isd cog $work/isd.tif
til til $work/til/testtil.til
dimap_phr dimap $work/dimap_phr/DIM_foo.XML
dimap_pneo dimap $work/dimap_pneo/DIM_foo.XML
dimap_jp2 dimap $work/dimap_jp2/DIM_foo.XML"
while read -r name kind image; do
  cat >"$work/$name.toml" <<TOML
[[layer]]
name = "scene"
source = { kind = "$kind", path = "$image", value_kind = "categorical", nodata = 0, rpc = { height = 0, crs = "EPSG:4326" } }
TOML
  # md_dg_2.tif has a geotransform, which geoplumb info prints in place of the rpc grid
  if [ "$kind" != cog ]; then
    "$geoplumb" info "$image" >"$work/$name.info.txt" || { echo "FAIL: geoplumb info on $name"; exit 1; }
    gdalwarp -q -rpc -et 0 -of VRT "$image" "$work/$name.default.vrt" \
      || { echo "FAIL: gdalwarp $name to the default grid"; exit 1; }
  fi
  "$geoplumb" run "$work/$name.toml" scene -o "$work/$name.native.run.tif" >"$work/$name.log" 2>&1 \
    || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
  gdalwarp -q -rpc -to RPC_HEIGHT=0 -r near -et 0 -ovr NONE -srcnodata 0 -dstnodata 0 "$image" \
    "$work/$name.native.gdal.tif" || { echo "FAIL: gdalwarp on $name"; exit 1; }
  names="$names $name.native:near"
  [ "$kind" = dimap ] || continue
  for coarsening in 2 4; do
    read -r bbox pixel < <(coarse_grid "$work/$name.native.run.tif" "$coarsening")
    "$geoplumb" run "$work/$name.toml" scene --bbox "$bbox" --crs EPSG:4326 --resolution "$pixel" \
      -o "$work/$name.coarse$coarsening.run.tif" >"$work/$name.log" 2>&1 \
      || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name at $pixel"; exit 1; }
    gdalwarp -q -rpc -to RPC_HEIGHT=0 -te ${bbox//,/ } -tr "$pixel" "$pixel" -r near -et 0 -ovr AUTO \
      -srcnodata 0 -dstnodata 0 "$image" "$work/$name.coarse$coarsening.gdal.tif" \
      || { echo "FAIL: gdalwarp on $name at $pixel"; exit 1; }
    names="$names $name.coarse$coarsening:near"
  done
done <<<"$products"

# copies a DIMAP's pixels, its JPEG 2000 files' overviews and its rpcs into a geotiff
copy_with_overviews() {
  python3 -I - "$1" "$2" <<'EOF'
import sys
from pathlib import Path
from xml.sax.saxutils import escape

from osgeo import gdal

gdal.UseExceptions()
dimap = gdal.Open(sys.argv[1])
files = [gdal.Open(path) for path in dimap.GetFileList() if path.endswith(".JP2")]
source_bands = [file.GetRasterBand(index + 1) for file in files for index in range(file.RasterCount)]
assert len(source_bands) == dimap.RasterCount
copy = gdal.GetDriverByName("GTiff").Create(
    sys.argv[2], dimap.RasterXSize, dimap.RasterYSize, dimap.RasterCount, gdal.GDT_UInt16,
    ["TILED=YES", "BIGTIFF=YES", "INTERLEAVE=BAND"],
)
copy.BuildOverviews("NONE", [2 ** (level + 1) for level in range(source_bands[0].GetOverviewCount())])
for index, source in enumerate(source_bands):
    band = copy.GetRasterBand(index + 1)
    band.WriteArray(source.ReadAsArray())
    for level in range(source.GetOverviewCount()):
        overview, source_overview = band.GetOverview(level), source.GetOverview(level)
        assert (overview.XSize, overview.YSize) == (source_overview.XSize, source_overview.YSize)
        overview.WriteArray(source_overview.ReadAsArray())
copy = None
rpc = dimap.GetMetadata("RPC")
items = "".join(f'<MDI key="{key}">{escape(value)}</MDI>' for key, value in rpc.items())
Path(sys.argv[2] + ".aux.xml").write_text(f'<PAMDataset><Metadata domain="RPC">{items}</Metadata></PAMDataset>')
copied = gdal.Open(sys.argv[2]).GetMetadata("RPC")
assert all(copied[key].strip() == value.strip() for key, value in rpc.items()), copied
EOF
}

# sets the value kind and rpc keys of a layer that gdalwarp's -r method is compared with
layer_resampling() {
  case $1 in
    near) kind=categorical resampling="" ;;
    bilinear) kind=continuous resampling="" ;;
    cubic) kind=continuous resampling=', resampling = "cubic"' ;;
  esac
}

for entry in "${esa_dimaps[@]}"; do
  IFS='|' read -r product image <<<"$entry"
  copy_with_overviews "$image" "$work/$product.copy.tif" || { echo "FAIL: copying $product"; exit 1; }
  "$geoplumb" info "$image" >"$work/$product.info.txt" || { echo "FAIL: geoplumb info on $product"; exit 1; }
  gdalwarp -q -rpc -et 0 -of VRT "$image" "$work/$product.default.vrt" \
    || { echo "FAIL: gdalwarp $product to the default grid"; exit 1; }
  for method in near bilinear cubic; do
    layer_resampling "$method"
    name=$product.$method
    cat >"$work/$name.toml" <<TOML
[[layer]]
name = "scene"
source = { kind = "dimap", path = "$image", value_kind = "$kind", nodata = 0, rpc = { height = 0, crs = "EPSG:4326"$resampling } }
TOML
    "$geoplumb" run "$work/$name.toml" scene -o "$work/$name.native.run.tif" >"$work/$name.log" 2>&1 \
      || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name"; exit 1; }
    gdal_command=(gdalwarp -q -rpc -to RPC_HEIGHT=0 -r "$method" -et 0 -ovr NONE -wm 9000 -srcnodata 0 -dstnodata 0
      "$image")
    "${gdal_command[@]}" "$work/$name.native.gdal.tif" || { echo "FAIL: gdalwarp on $name"; exit 1; }
    printf '%s\n' "${gdal_command[@]}" >"$work/$name.native.gdal.command"
    names="$names $name.native:$method"
    for coarsening in 2 4; do
      read -r bbox pixel < <(coarse_grid "$work/$name.native.run.tif" "$coarsening")
      "$geoplumb" run "$work/$name.toml" scene --bbox "$bbox" --crs EPSG:4326 --resolution "$pixel" \
        -o "$work/$name.coarse$coarsening.run.tif" >"$work/$name.log" 2>&1 \
        || { cat "$work/$name.log"; echo "FAIL: geoplumb run on $name at $pixel"; exit 1; }
      case $coarsening in
        2) gdal_image=$image ;;
        4) gdal_image=$work/$product.copy.tif ;;
      esac
      gdal_command=(gdalwarp -q -rpc -to RPC_HEIGHT=0 -te ${bbox//,/ } -tr "$pixel" "$pixel" -r "$method" -et 0
        -ovr AUTO -wm 9000 -srcnodata 0 -dstnodata 0 "$gdal_image")
      "${gdal_command[@]}" "$work/$name.coarse$coarsening.gdal.tif" \
        || { echo "FAIL: gdalwarp on $name at $pixel"; exit 1; }
      printf '%s\n' "${gdal_command[@]}" >"$work/$name.coarse$coarsening.gdal.command"
      names="$names $name.coarse$coarsening:$method"
    done
  done
done

# name, image, gdalwarp resampling
images="landcover landcover near
float landcover_float bilinear
float_cubic landcover_float cubic"
# name, crs
crss="geographic EPSG:4326
utm EPSG:32632"
while read -r image file method; do
  layer_resampling "$method"
  while read -r place crs; do
    cat >"$work/$image.$place.toml" <<TOML
[[layer]]
name = "dem"
source = { kind = "cog", path = "$dem" }

[[layer]]
name = "constant"
source = { kind = "cog", path = "$work/$file.tif", value_kind = "$kind", nodata = 0, rpc = { height = 2400, crs = "$crs"$resampling } }

[[layer]]
name = "terrain"
source = { kind = "cog", path = "$work/$file.tif", value_kind = "$kind", nodata = 0, rpc = { dem = "dem", dem_crs = "EPSG:4326+3855", crs = "$crs"$resampling } }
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
        read -r bbox pixel < <(coarse_grid "$work/$name.native.run.tif" "$coarsening")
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
import subprocess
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
    values = dataset.ReadAsArray().astype(float)
    nodata = band.GetNoDataValue()
    valid = numpy.isfinite(values)
    if nodata is not None:
        valid &= values != nodata
    return values, valid


def unrounded_values(name):
    program, *arguments = (work / f"{name}.gdal.command").read_text().splitlines()
    output = work / f"{name}.unrounded.tif"
    subprocess.run([program, "-ot", "Float64", "-wt", "Float64", *arguments, str(output)], check=True)
    values = gdal.Open(str(output)).ReadAsArray()
    output.unlink()
    return values


for info in sorted(work.glob("*.info.txt")):
    image = info.name.removesuffix(".info.txt")
    failures_before = len(failures)
    info_lines = [line for line in info.read_text().splitlines() if line.startswith("rpc grid: ")]
    default_dataset = gdal.Open(str(work / f"{image}.default.vrt"))
    theirs_size = (default_dataset.RasterXSize, default_dataset.RasterYSize)
    theirs_transform = default_dataset.GetGeoTransform()
    if len(info_lines) == 1:
        size_text = info_lines[0].removeprefix("rpc grid: ").split(" in EPSG:4326 at height ")[0]
        transform_text = info_lines[0].split(", geotransform: ")[1]
        ours_size = tuple(int(value) for value in size_text.split(" x "))
        ours_transform = tuple(float(value) for value in transform_text.split(", "))
        pixel = abs(theirs_transform[1])
        transform_differs = any(abs(a - b) > 1e-9 * pixel for a, b in zip(ours_transform, theirs_transform))
        if ours_size != theirs_size or transform_differs:
            failures.append(f"{image} info: geoplumb {ours_size} {ours_transform}, gdal {theirs_size} "
                            f"{theirs_transform}")
    else:
        failures.append(f"{image} info: {len(info_lines)} rpc grid lines")
    print(f"RESULT {image}.info: {theirs_size[0]}x{theirs_size[1]} "
          f"{'PASS' if len(failures) == failures_before else 'FAIL'}")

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
    ties = 0
    if outside and method != "near" and (work / f"{name}.gdal.command").exists():
        unrounded = unrounded_values(name)[both]
        from_half = numpy.abs(unrounded - numpy.floor(unrounded) - 0.5)
        tie_distance = 1e-4 if method == "cubic" else 1e-6
        ties = int(((difference == 1) & (from_half <= tie_distance)).sum())
        outside -= ties
    largest = float(difference.max()) if difference.size else float("nan")
    if validity_differs:
        failures.append(f"{name}: {validity_differs} cells valid in one output only")
    if outside:
        failures.append(f"{name}: {outside} of {both.sum()} cells differ by more than {tolerance:.3g}")
    if not both.any():
        failures.append(f"{name}: no cell valid in both")
    print(f"RESULT {name}: {ours_size[0]}x{ours_size[1]}, {both.sum()} cells valid in both, {validity_differs} valid "
          f"in one only, {outside} past {tolerance:.3g}, {ties} rounding ties, largest difference {largest:.4g} "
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
