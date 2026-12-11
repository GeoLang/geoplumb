#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> GEOPLUMB_PROOF_DATA=<directory> proofs/geotiff-matrix.sh
# writes geotiffs with gdal's own tools from a 516 by 388 copernicus glo-30 window (float32), an esa worldcover
# window (byte with a colour table) and three distinct byte bands scaled from the dem:
# tool: the output of gdal_translate, gdalwarp, gdal_calc, gdal_merge, gdaldem, gdal_rasterize, gdal_grid,
# gdal_proximity, gdal_fillnodata, gdal_sieve, gdal_viewshed, nearblack, rgb2pct, gdal_create, gdalbuildvrt then
# gdal_translate, and the `gdal raster` and `gdal vector` equivalents, each with default options;
# dtype: every gdal data type, complex ones with a nonzero imaginary part;
# predictor2 and predictor3: deflate with each predictor on every real data type;
# compress: every codec gdal's GTiff driver lists on float32, byte and int16, jpeg grey, rgb, ycbcr and 12 bit, webp,
# lerc lossy and ccitt on one bit;
# nbits: 1, 2, 4, 12 and 16 bit samples; layout: tiles of odd and oversized blocks, one-row, seven-row and single
# strips, bigtiff, band and pixel interleave, tile interleave and big-endian;
# palette, alpha, mask (internal per-dataset masks under several codecs, an external .msk), sparse (missing blocks),
# nodata on every type including nan, metadata (scale and offset, PROFILE=BASELINE and GeoTIFF);
# geo: epsg geographic and projected codes, user-defined and wkt-only crs, compound crs, PixelIsPoint, rotated,
# south-up and non-square pixels, gcps, rpcs, no georeferencing; overview and cog: gdaladdo internal and external
# overviews and the COG driver.
# a case gdal fails to write prints a SKIP line with gdal's error.
# thresholds, per file:
# geoplumb info opens it and gives gdal's size and band count;
# geoplumb run on the file's own grid gives gdal's size, band count and geotransform within 1e-9, and a crs osr's
# IsSame finds equivalent to gdal's;
# every cell gdal reads as valid equals geoplumb's, and every cell gdal's nodata or per-dataset mask marks invalid is
# nodata in geoplumb's output, lossy webp within one level;
# where gdal reports an overview half the base size, geoplumb run --outsize 50%,50% equals gdal's read of it;
# a south-up file reads north-up, compared with gdal's read flipped;
# 64 bit integer and complex files fail at info naming the type, and files with non-square pixels, a rotated
# geotransform, gcps or rpcs only, or no geotransform open in info and fail at run naming the reason
set -uo pipefail

source "$(dirname "$0")/inputs.sh"
geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb --features webp}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
require_inputs "$dem" "$worldcover" "$countries"

inputs=$work/inputs
mkdir "$inputs"
dem_window=$inputs/dem.tif
dem_east=$inputs/dem_east.tif
dem_holes=$inputs/dem_holes.tif
landcover=$inputs/landcover.tif
rgb=$inputs/rgb.tif
rgba=$inputs/rgba.tif
float_alpha=$inputs/float_alpha.tif
tree_cover=$inputs/tree_cover.tif
points=$inputs/points.csv
colours=$inputs/colours.txt

prepare() {
  "$@" >>"$inputs/prepare.log" 2>&1 || { cat "$inputs/prepare.log"; echo "FAIL: $*"; exit 1; }
}
three_bands="-ot Byte -b 1 -b 1 -b 1 -scale_1 300 4600 0 255 -scale_2 300 4600 255 0 -scale_3 300 2500 0 255"
prepare gdal_translate -q -srcwin 1200 1200 516 388 "$dem" "$dem_window"
prepare gdal_translate -q -srcwin 1716 1200 516 388 "$dem" "$dem_east"
# gdal_translate fills a window reaching past the source with the nodata it assigns
prepare gdal_translate -q -srcwin -150 -100 516 388 -a_nodata -9999 "$dem_window" "$dem_holes"
prepare gdal_translate -q -srcwin 18000 18000 516 388 "$worldcover" "$landcover"
# shellcheck disable=SC2086
prepare gdal_translate -q $three_bands "$dem_window" "$rgb"
printf '300 0 0 128\n1500 0 160 0\n2500 200 160 60\n4600 255 255 255\nnv 0 0 0 0\n' >"$colours"
prepare gdaldem color-relief -q -alpha "$dem_holes" "$colours" "$rgba"
prepare gdal raster nodata-to-alpha -q "$dem_holes" "$float_alpha"
prepare python3 -I -m osgeo_utils.gdal_calc -A "$landcover" --outfile "$tree_cover" --calc "A==10" --type Byte --NoDataValue none --quiet
prepare gdal_translate -q -of XYZ -outsize 40 30 "$dem_window" "$inputs/points.xyz"
{ echo x,y,z; tr -s ' ' , <"$inputs/points.xyz"; } >"$points"
read -r center_x center_y < <(python3 -I -c '
import sys
from osgeo import gdal
gdal.UseExceptions()
dataset = gdal.Open(sys.argv[1])
origin_x, pixel_x, _, origin_y, _, pixel_y = dataset.GetGeoTransform()
print(origin_x + pixel_x * dataset.RasterXSize / 2, origin_y + pixel_y * dataset.RasterYSize / 2)
' "$dem_window")

names=()
skipped=()
# written <name> <command>..., where an argument @out stands for the case's .tif
written() {
  local name=$1 out=$work/$1.tif argument
  shift
  local command=()
  for argument in "$@"; do command+=("${argument//@out/$out}"); done
  if "${command[@]}" >"$work/$name.gdal.log" 2>&1 && [ -s "$out" ]; then
    names+=("$name")
  else
    skipped+=("$name: $(grep -m1 -i -E 'error|refuse|not supported' "$work/$name.gdal.log" || tail -1 "$work/$name.gdal.log")")
  fi
}
# translate <name> <gdal_translate arguments>... <input>
translate() {
  local name=$1
  shift
  written "$name" gdal_translate -q "$@" @out
}
# edited <name> <input> <command>..., run after the input is copied to @out
edited() {
  local name=$1 input=$2
  shift 2
  written "$name" bash -c 'cp "$1" "$2" && "${@:3}"' _ "$input" @out "$@"
}
gdal_edit=(python3 -I -m osgeo_utils.gdal_edit)

written tool_gdal_translate gdal_translate -q -srcwin 1200 1200 516 388 "$dem" @out
written tool_gdalwarp gdalwarp -q -t_srs EPSG:32632 "$dem_window" @out
written tool_gdalwarp_dstalpha gdalwarp -q -t_srs EPSG:32632 -dstalpha "$dem_window" @out
written tool_gdalwarp_dstnodata gdalwarp -q -t_srs EPSG:32632 -dstnodata -9999 "$dem_window" @out
written tool_gdal_calc python3 -I -m osgeo_utils.gdal_calc -A "$dem_window" --outfile @out --calc "A*2" --quiet
written tool_gdal_merge python3 -I -m osgeo_utils.gdal_merge -q -o @out "$dem_window" "$dem_east"
written tool_gdaldem_hillshade gdaldem hillshade -q "$dem_window" @out
written tool_gdaldem_slope gdaldem slope -q -s 111120 "$dem_window" @out
written tool_gdaldem_color_relief gdaldem color-relief -q -alpha "$dem_holes" "$colours" @out
written tool_gdal_rasterize gdal_rasterize -q -a MAPCOLOR7 -tr 0.5 0.5 "$countries" @out
written tool_gdal_grid gdal_grid -q -oo X_POSSIBLE_NAMES=x -oo Y_POSSIBLE_NAMES=y -zfield z "$points" @out
written tool_gdal_proximity python3 -I -m osgeo_utils.gdal_proximity -q "$landcover" @out -values 10
written tool_gdal_fillnodata python3 -I -m osgeo_utils.gdal_fillnodata -q "$dem_holes" @out
written tool_gdal_sieve python3 -I -m osgeo_utils.gdal_sieve -q -st 20 "$landcover" @out
written tool_gdal_viewshed gdal_viewshed -q -ox "$center_x" -oy "$center_y" "$dem_window" @out
written tool_nearblack nearblack -q -o @out "$rgb"
written tool_rgb2pct python3 -I -m osgeo_utils.rgb2pct "$rgb" @out
written tool_gdal_create gdal_create -q -outsize 516 388 -ot Int16 -burn 7 -a_srs EPSG:4326 -a_ullr 7.3 46.6 7.4433333333333 46.4922222222222 @out
# gdal fills blocks nothing wrote when it closes the file, and an uncompressed last strip gets the full strip height
written tool_gdal_create_empty gdal_create -q -outsize 516 388 -ot Byte -a_srs EPSG:4326 -a_ullr 7.3 46.6 7.4433333333333 46.4922222222222 @out
written tool_gdalbuildvrt_translate bash -c 'gdalbuildvrt -q "$1.vrt" "$2" "$3" && gdal_translate -q "$1.vrt" "$1"' _ @out "$dem_window" "$dem_east"
written cli_convert gdal raster convert -q "$dem_window" @out
written cli_reproject gdal raster reproject -q --dst-crs EPSG:32632 "$dem_window" @out
written cli_calc gdal raster calc -q --calc "A*2" -i "A=$dem_window" -o @out
written cli_mosaic gdal raster mosaic -q "$dem_window" "$dem_east" @out
written cli_hillshade gdal raster hillshade -q "$dem_window" @out
written cli_slope gdal raster slope -q "$dem_window" @out
written cli_color_map gdal raster color-map -q --color-map "$colours" --add-alpha "$dem_holes" @out
written cli_rasterize gdal vector rasterize -q -a MAPCOLOR7 --resolution 0.5,0.5 "$countries" @out
written cli_grid gdal vector grid nearest -q --oo X_POSSIBLE_NAMES=x --oo Y_POSSIBLE_NAMES=y --zfield z "$points" @out
written cli_proximity gdal raster proximity -q --target-values 10 "$landcover" @out
written cli_fill_nodata gdal raster fill-nodata -q "$dem_holes" @out
written cli_sieve gdal raster sieve -q --size-threshold 20 "$landcover" @out
written cli_viewshed gdal raster viewshed -q --position "$center_x,$center_y" "$dem_window" @out
written cli_stack gdal raster stack -q "$dem_window" "$dem_east" @out
written cli_clip gdal raster clip -q --window 10,20,300,200 "$dem_window" @out
written cli_resize gdal raster resize -q --size 50%,50% "$dem_window" @out
written cli_nodata_to_alpha gdal raster nodata-to-alpha -q "$dem_holes" @out
written cli_rgb_to_palette gdal raster rgb-to-palette -q "$rgb" @out
written cli_set_type gdal raster set-type -q --ot Int16 "$dem_window" @out
written cli_reclassify gdal raster reclassify -q -m "[300,1500)=1; [1500,2500)=2; DEFAULT=3" "$dem_window" @out
written cli_create gdal raster create -q --size 516,388 --ot UInt16 --burn 7 --crs EPSG:32632 --bbox 380000,5160000,395480,5171640 @out
written cli_pipeline gdal raster pipeline -q read "$dem_window" ! reproject --dst-crs EPSG:3857 ! write @out
edited cli_overview_add "$dem_window" gdal raster overview add -q @out

declare -A type_scale=(
  [Byte]="-scale 300 4600 0 255"
  [Int8]="-scale 300 4600 -128 127"
  [UInt16]="-scale 300 4600 0 65535"
  [Int16]="-scale 300 4600 -32768 32767"
  [UInt32]="-scale 300 4600 0 4294967295"
  [Int32]="-scale 300 4600 -2147483648 2147483647"
  [UInt64]="-scale 300 4600 0 18000000000000000000"
  [Int64]="-scale 300 4600 -9000000000000000000 9000000000000000000"
  [Float16]=""
  [Float32]=""
  [Float64]=""
)
real_types=(Byte Int8 UInt16 Int16 UInt32 Int32 UInt64 Int64 Float16 Float32 Float64)
for type in "${real_types[@]}"; do
  # shellcheck disable=SC2086
  translate "dtype_${type,,}" -ot "$type" ${type_scale[$type]} "$dem_window"
  # shellcheck disable=SC2086
  translate "predictor2_${type,,}" -ot "$type" ${type_scale[$type]} -co COMPRESS=DEFLATE -co PREDICTOR=2 "$dem_window"
  case $type in
    # gdal fails on PREDICTOR=3 with integer types
    Float*) translate "predictor3_${type,,}" -ot "$type" -co COMPRESS=DEFLATE -co PREDICTOR=3 "$dem_window" ;;
  esac
done
for type in CInt16 CInt32 CFloat32 CFloat64; do
  written "dtype_${type,,}" python3 -I -m osgeo_utils.gdal_calc -A "$dem_window" --outfile @out --type "$type" --calc "A+1j*(5000-A)" --quiet
done

for codec in NONE LZW DEFLATE ZSTD LZMA PACKBITS LERC LERC_DEFLATE LERC_ZSTD; do
  translate "compress_${codec,,}_float32" -co COMPRESS="$codec" "$dem_window"
  translate "compress_${codec,,}_byte" -co COMPRESS="$codec" "$landcover"
  # shellcheck disable=SC2086
  translate "compress_${codec,,}_int16" -ot Int16 ${type_scale[Int16]} -co COMPRESS="$codec" "$dem_window"
done
if gdalinfo --format GTiff | grep -q '<Value>JXL</Value>'; then
  # shellcheck disable=SC2086
  translate compress_jxl_rgb -co COMPRESS=JXL $three_bands "$dem_window"
  translate compress_jxl_float32 -co COMPRESS=JXL "$dem_window"
else
  skipped+=("compress_jxl: this gdal's GTiff driver lists no JXL codec")
fi
translate compress_lerc_lossy_float32 -co COMPRESS=LERC -co MAX_Z_ERROR=0.5 "$dem_window"
translate compress_jpeg_grey -ot Byte -scale 300 4600 0 255 -co COMPRESS=JPEG "$dem_window"
translate compress_jpeg_rgb -co COMPRESS=JPEG "$rgb"
translate compress_jpeg_ycbcr -co COMPRESS=JPEG -co PHOTOMETRIC=YCBCR "$rgb"
translate compress_jpeg_ycbcr_tiled -co COMPRESS=JPEG -co PHOTOMETRIC=YCBCR -co TILED=YES "$rgb"
translate compress_jpeg_12bit -ot UInt16 -scale 300 4600 0 4095 -co NBITS=12 -co COMPRESS=JPEG "$dem_window"
translate compress_webp_rgb -co COMPRESS=WEBP "$rgb"
translate compress_webp_lossless_rgba -co COMPRESS=WEBP -co WEBP_LOSSLESS=YES "$rgba"
translate compress_webp_grey -ot Byte -scale 300 4600 0 255 -co COMPRESS=WEBP "$dem_window"
for codec in CCITTRLE CCITTFAX3 CCITTFAX4; do
  translate "compress_${codec,,}_1bit" -co NBITS=1 -co COMPRESS="$codec" "$tree_cover"
done

translate nbits1 -co NBITS=1 "$tree_cover"
translate nbits1_deflate -co NBITS=1 -co COMPRESS=DEFLATE "$tree_cover"
translate nbits1_tiled_lzw -co NBITS=1 -co TILED=YES -co COMPRESS=LZW "$tree_cover"
translate nbits2 -ot Byte -scale 300 4600 0 3 -co NBITS=2 "$dem_window"
translate nbits4 -ot Byte -scale 300 4600 0 15 -co NBITS=4 "$dem_window"
translate nbits4_lzw -ot Byte -scale 300 4600 0 15 -co NBITS=4 -co COMPRESS=LZW "$dem_window"
translate nbits12 -ot UInt16 -scale 300 4600 0 4095 -co NBITS=12 "$dem_window"
translate nbits12_deflate -ot UInt16 -scale 300 4600 0 4095 -co NBITS=12 -co COMPRESS=DEFLATE "$dem_window"
translate nbits16_float32 -co NBITS=16 "$dem_window"

translate layout_tiled -co TILED=YES "$dem_window"
translate layout_tiled_48x80 -co TILED=YES -co BLOCKXSIZE=48 -co BLOCKYSIZE=80 "$dem_window"
translate layout_tiled_1024 -co TILED=YES -co BLOCKXSIZE=1024 -co BLOCKYSIZE=1024 "$dem_window"
translate layout_strip_rows1 -co BLOCKYSIZE=1 "$dem_window"
translate layout_strip_rows7 -co BLOCKYSIZE=7 -co COMPRESS=LZW "$dem_window"
translate layout_strip_single -co BLOCKYSIZE=388 "$dem_window"
translate layout_bigtiff_tiled_lzw -co BIGTIFF=YES -co TILED=YES -co COMPRESS=LZW "$landcover"
translate layout_bigtiff_float64 -ot Float64 -co BIGTIFF=YES "$dem_window"
translate layout_interleave_band -co INTERLEAVE=BAND "$rgb"
translate layout_interleave_pixel -co INTERLEAVE=PIXEL "$rgb"
translate layout_interleave_band_lzw -co INTERLEAVE=BAND -co COMPRESS=LZW "$rgb"
translate layout_interleave_pixel_float32_predictor3 -ot Float32 -b 1 -b 1 -b 1 -scale_2 0 5000 5000 0 -scale_3 0 5000 0 2500 -co INTERLEAVE=PIXEL -co COMPRESS=DEFLATE -co PREDICTOR=3 "$dem_window"
translate layout_cog_interleave_tile -of COG -co INTERLEAVE=TILE "$rgb"
translate layout_big_endian -co ENDIANNESS=BIG "$dem_window"
translate layout_big_endian_int16_lzw_predictor2 -ot Int16 -co ENDIANNESS=BIG -co COMPRESS=LZW -co PREDICTOR=2 "$dem_window"

translate palette "$landcover"
translate palette_tiled_lzw -co TILED=YES -co COMPRESS=LZW "$landcover"
translate palette_nbits4 -ot Byte -scale 300 4600 0 15 -co NBITS=4 "$landcover"

translate alpha_rgba "$rgba"
translate alpha_rgba_deflate_tiled -co COMPRESS=DEFLATE -co TILED=YES "$rgba"
translate alpha_float32 "$float_alpha"

translate mask_rgb -b 1 -b 2 -b 3 -mask 4 "$rgba"
translate mask_rgb_tiled_deflate -b 1 -b 2 -b 3 -mask 4 -co TILED=YES -co COMPRESS=DEFLATE "$rgba"
translate mask_rgb_lzw -b 1 -b 2 -b 3 -mask 4 -co COMPRESS=LZW "$rgba"
translate mask_rgb_jpeg_ycbcr -b 1 -b 2 -b 3 -mask 4 -co TILED=YES -co COMPRESS=JPEG -co PHOTOMETRIC=YCBCR "$rgba"
translate mask_float32 -b 1 -mask 2 "$float_alpha"
translate mask_float32_tiled_zstd -b 1 -mask 2 -co TILED=YES -co COMPRESS=ZSTD "$float_alpha"
translate mask_external_msk -b 1 -b 2 -b 3 -mask 4 --config GDAL_TIFF_INTERNAL_MASK NO "$rgba"
edited mask_rgb_overviews "$work/mask_rgb_tiled_deflate.tif" gdaladdo -q @out

translate sparse_tiled_nodata -co SPARSE_OK=TRUE -co TILED=YES -co BLOCKXSIZE=64 -co BLOCKYSIZE=64 "$dem_holes"
translate sparse_tiled_lzw_nodata -co SPARSE_OK=TRUE -co TILED=YES -co BLOCKXSIZE=64 -co BLOCKYSIZE=64 -co COMPRESS=LZW "$dem_holes"
translate sparse_striped_nodata -co SPARSE_OK=TRUE "$dem_holes"
written sparse_tiled_zero python3 -I -c '
import sys
from osgeo import gdal
gdal.UseExceptions()
source = gdal.Open(sys.argv[1])
target = gdal.GetDriverByName("GTiff").Create(sys.argv[2], source.RasterXSize, source.RasterYSize, 1, gdal.GDT_Float32, options=["SPARSE_OK=TRUE", "TILED=YES"])
target.SetGeoTransform(source.GetGeoTransform())
target.SetProjection(source.GetProjection())
target.GetRasterBand(1).WriteArray(source.GetRasterBand(1).ReadAsArray(256, 0, 256, 256), 256, 0)
' "$dem_window" @out

translate nodata_float32_nan -srcwin -150 -100 516 388 -a_nodata nan "$dem_window"
translate nodata_float32_lowest -srcwin -150 -100 516 388 -a_nodata -3.4028234663852886e+38 "$dem_window"
translate nodata_float32_fraction -srcwin -150 -100 516 388 -a_nodata 0.1 "$dem_window"
translate nodata_float64_nan -ot Float64 -srcwin -150 -100 516 388 -a_nodata nan "$dem_window"
translate nodata_byte_255 -ot Byte -scale 300 4600 0 254 -srcwin -150 -100 516 388 -a_nodata 255 "$dem_window"
translate nodata_int8_lowest -ot Int8 -scale 300 4600 -127 127 -srcwin -150 -100 516 388 -a_nodata -128 "$dem_window"
translate nodata_uint16_highest -ot UInt16 -srcwin -150 -100 516 388 -a_nodata 65535 "$dem_window"
translate nodata_int16_lowest -ot Int16 -srcwin -150 -100 516 388 -a_nodata -32768 "$dem_window"
translate nodata_uint32_highest -ot UInt32 -srcwin -150 -100 516 388 -a_nodata 4294967295 "$dem_window"
translate nodata_int32_lowest -ot Int32 -srcwin -150 -100 516 388 -a_nodata -2147483648 "$dem_window"
translate nodata_int64_lowest -ot Int64 -srcwin -150 -100 516 388 -a_nodata -9223372036854775808 "$dem_window"

translate metadata_scale_offset -ot Int16 -scale 300 4600 -30000 30000 -a_scale 0.0716666 -a_offset 2450 "$dem_window"
translate metadata_profile_baseline -co PROFILE=BASELINE "$dem_window"
translate metadata_profile_baseline_tfw -co PROFILE=BASELINE -co TFW=YES "$dem_window"
translate metadata_profile_geotiff_nodata -co PROFILE=GeoTIFF "$dem_holes"

written geo_epsg32632 gdalwarp -q -t_srs EPSG:32632 -tr 30 30 -r near "$dem_window" @out
written geo_epsg3857 gdalwarp -q -t_srs EPSG:3857 -r near "$dem_window" @out
written geo_epsg2056 gdalwarp -q -t_srs EPSG:2056 -tr 30 30 -r near "$dem_window" @out
written geo_epsg3035 gdalwarp -q -t_srs EPSG:3035 -tr 30 30 -r near "$dem_window" @out
for code in 4258 4269 4230 2154 21781 28992 3413 3031 32661 5070 27700 2193; do
  translate "geo_epsg$code" -a_srs "EPSG:$code" "$dem_window"
done
written geo_user_laea gdalwarp -q -t_srs "+proj=laea +lat_0=46.5 +lon_0=7.5 +datum=WGS84 +units=m" -tr 30 30 -r near "$dem_window" @out
translate geo_user_tmerc_towgs84 -a_srs "+proj=tmerc +lat_0=0 +lon_0=9 +k=0.9996 +x_0=500000 +y_0=0 +ellps=intl +towgs84=-87,-98,-121,0,0,0,0 +units=m" "$dem_window"
translate geo_user_geographic -a_srs "+proj=longlat +a=6378000 +rf=300 +no_defs" "$dem_window"
written geo_wkt_eqearth gdalwarp -q -t_srs "+proj=eqearth +datum=WGS84" -tr 30 30 -r near "$dem_window" @out
written geo_wkt_robinson gdalwarp -q -t_srs "+proj=robin +datum=WGS84" -tr 30 30 -r near "$dem_window" @out
written geo_esri54009 gdalwarp -q -t_srs ESRI:54009 -tr 30 30 -r near "$dem_window" @out
translate geo_geotiff_1_1 -co GEOTIFF_VERSION=1.1 "$dem_window"
translate geo_compound_4326_3855 -a_srs EPSG:4326+3855 "$dem_window"
translate geo_compound_9518 -a_srs EPSG:9518 "$dem_window"
translate geo_epsg4979 -a_srs EPSG:4979 "$dem_window"
# copernicus glo-30 has AREA_OR_POINT=Point, and gdal copies it into every file made from the dem
translate geo_pixel_is_point -mo AREA_OR_POINT=Point "$dem_window"
translate geo_pixel_is_area -mo AREA_OR_POINT=Area "$dem_window"
translate geo_nonsquare -outsize 516 194 "$dem_window"
# 516 by 388 pixels of 1/3600 degree, the bottom edge given as the top
translate geo_south_up -a_ullr 7.333 46.559 7.476333333333333 46.666777777777778 "$dem_window"
edited geo_rotated "$dem_window" "${gdal_edit[@]}" -a_ulurll 7.33 46.67 7.47 46.68 7.32 46.56 @out
edited geo_none "$dem_window" "${gdal_edit[@]}" -unsetgt -a_srs "" @out
edited geo_crs_without_geotransform "$dem_window" "${gdal_edit[@]}" -unsetgt @out
edited geo_geotransform_without_crs "$dem_window" "${gdal_edit[@]}" -a_srs "" @out
translate geo_gcps -a_srs EPSG:4326 -gcp 0 0 7.333 46.667 -gcp 516 0 7.476 46.667 -gcp 0 388 7.333 46.559 -gcp 516 388 7.476 46.559 "$work/geo_none.tif"
written geo_rpc python3 -I -c '
import sys
from osgeo import gdal
gdal.UseExceptions()
target = gdal.Translate(sys.argv[2], sys.argv[1])
line_numerator = ["0", "0", "-1"] + ["0"] * 17
sample_numerator = ["0", "1"] + ["0"] * 18
denominator = ["1"] + ["0"] * 19
target.SetMetadata({
    "LINE_OFF": "194", "SAMP_OFF": "258", "LAT_OFF": "46.613", "LONG_OFF": "7.405", "HEIGHT_OFF": "1500",
    "LINE_SCALE": "194", "SAMP_SCALE": "258", "LAT_SCALE": "0.054", "LONG_SCALE": "0.072", "HEIGHT_SCALE": "1500",
    "LINE_NUM_COEFF": " ".join(line_numerator), "LINE_DEN_COEFF": " ".join(denominator),
    "SAMP_NUM_COEFF": " ".join(sample_numerator), "SAMP_DEN_COEFF": " ".join(denominator),
}, "RPC")
' "$work/geo_none.tif" @out

edited overview_internal_striped "$dem_window" gdaladdo -q @out
edited overview_internal_tiled_average "$work/layout_tiled.tif" gdaladdo -q -r average @out 2 4
edited overview_external_ovr "$dem_window" gdaladdo -q -ro @out
edited overview_internal_palette "$landcover" gdaladdo -q -r nearest @out 2 4
edited overview_internal_jpeg_ycbcr "$work/compress_jpeg_ycbcr_tiled.tif" gdaladdo -q --config COMPRESS_OVERVIEW JPEG --config PHOTOMETRIC_OVERVIEW YCBCR @out 2 4
edited overview_internal_bigtiff "$work/layout_bigtiff_float64.tif" gdaladdo -q @out 2 4
translate cog_float32 -of COG "$dem_window"
translate cog_palette -of COG "$landcover"
translate cog_nodata -of COG "$dem_holes"
translate cog_rgb_jpeg -of COG -co COMPRESS=JPEG "$rgb"
translate cog_rgba_jpeg -of COG -co COMPRESS=JPEG "$rgba"
translate cog_rgb_webp -of COG -co COMPRESS=WEBP "$rgb"
translate cog_float32_lerc -of COG -co COMPRESS=LERC "$dem_window"
translate cog_float64_predictor -of COG -ot Float64 -co PREDICTOR=YES "$dem_window"
translate cog_int16_zstd -of COG -ot Int16 -co COMPRESS=ZSTD "$dem_window"
translate cog_bigtiff -of COG -co BIGTIFF=YES "$dem_window"
translate cog_no_overviews -of COG -co OVERVIEWS=NONE "$dem_window"

for name in "${names[@]}"; do
  file=$work/$name.tif
  printf '[[layer]]\nname = "%s"\nsource = { kind = "cog", path = "%s" }\n' "$name" "$file" >"$work/$name.toml"
  timeout 120 "$geoplumb" info "$file" >"$work/$name.info" 2>&1
  echo $? >"$work/$name.info.status"
  timeout 120 "$geoplumb" run "$work/$name.toml" "$name" --format gtiff -o "$work/$name.run.tif" >"$work/$name.run.log" 2>&1
  echo $? >"$work/$name.run.status"
  timeout 120 "$geoplumb" run "$work/$name.toml" "$name" --format gtiff --outsize 50%,50% -o "$work/$name.overview.tif" >"$work/$name.overview.log" 2>&1
done

printf '%s\n' "${skipped[@]}" >"$work/skipped.txt"
python3 -I - "$work" "${names[@]}" <<'EOF'
import os
import re
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work = Path(sys.argv[1])
names = sys.argv[2:]
failures = []


def first_error(log):
    lines = [line.strip() for line in log.read_text(errors="replace").splitlines() if line.strip()]
    return lines[-1] if lines else "no output"


def nodata_of(band):
    if band.DataType == gdal.GDT_Int64:
        return band.GetNoDataValueAsInt64()
    if band.DataType == gdal.GDT_UInt64:
        return band.GetNoDataValueAsUInt64()
    return band.GetNoDataValue()


def invalid_cells(band, values, nan_is_nodata):
    # geoplumb writes float nodata as nan without a GDAL_NODATA tag
    invalid = numpy.isnan(values) if values.dtype.kind == "f" and nan_is_nodata else numpy.zeros(values.shape, bool)
    nodata = nodata_of(band)
    if nodata is not None:
        invalid |= numpy.isnan(values) if numpy.isnan(float(nodata)) else values == nodata
    # gdal GMF_PER_DATASET alone marks an internal or external mask, alpha bands add GMF_ALPHA and stay bands
    if band.GetMaskFlags() == gdal.GMF_PER_DATASET:
        invalid |= band.GetMaskBand().ReadAsArray() == 0
    return invalid


def compare(source, run, tolerance):
    differing = unmasked = 0
    largest = 0.0
    for index in range(1, min(source.RasterCount, run.RasterCount) + 1):
        source_band, run_band = source.GetRasterBand(index), run.GetRasterBand(index)
        theirs, ours = source_band.ReadAsArray(), run_band.ReadAsArray()
        invalid_theirs = invalid_cells(source_band, theirs, nan_is_nodata=False)
        invalid_ours = invalid_cells(run_band, ours, nan_is_nodata=True)
        if numpy.iscomplexobj(theirs):
            difference = numpy.abs(theirs.astype(numpy.complex128) - ours)
        else:
            difference = numpy.abs(theirs.astype(numpy.float64) - ours.astype(numpy.float64))
            # 64 bit integers past 2**53 differ by less than a float64 step, so unequal cells count at least one
            difference[(theirs != ours) & (difference == 0)] = 1
            difference[numpy.isnan(theirs.astype(numpy.float64)) & numpy.isnan(ours.astype(numpy.float64))] = 0
        wrong = ~invalid_theirs & (invalid_ours | ~(difference <= tolerance))
        differing += int(wrong.sum())
        unmasked += int((invalid_theirs & ~invalid_ours).sum())
        valid_difference = difference[~invalid_theirs & ~invalid_ours]
        if valid_difference.size and numpy.isfinite(valid_difference).any():
            largest = max(largest, float(numpy.nanmax(valid_difference)))
    return differing, unmasked, largest


def north_up(source):
    origin_x, pixel_x, row_rotation, origin_y, column_rotation, pixel_y = source.GetGeoTransform()
    if pixel_y < 0 or row_rotation or column_rotation:
        return source
    # gdal reads a south-up file's rows in file order, and geoplumb reads them north-up
    flipped = gdal.GetDriverByName("MEM").Create(
        "", source.RasterXSize, source.RasterYSize, source.RasterCount, source.GetRasterBand(1).DataType
    )
    flipped.SetGeoTransform((origin_x, pixel_x, 0, origin_y + source.RasterYSize * pixel_y, 0, -pixel_y))
    flipped.SetProjection(source.GetProjection())
    for index in range(1, source.RasterCount + 1):
        band, target = source.GetRasterBand(index), flipped.GetRasterBand(index)
        target.WriteArray(band.ReadAsArray()[::-1])
        if band.GetNoDataValue() is not None:
            target.SetNoDataValue(band.GetNoDataValue())
    return flipped


# the step that refuses each case and the text of its error
refusals = {
    "dtype_uint64": ("info", "UInt64 samples are not read"),
    "predictor2_uint64": ("info", "UInt64 samples are not read"),
    "dtype_int64": ("info", "layout: Int64 samples are not read"),
    "predictor2_int64": ("info", "layout: Int64 samples are not read"),
    "nodata_int64_lowest": ("info", "layout: Int64 samples are not read"),
    "dtype_cint16": ("info", "CInt16 samples are not read"),
    "dtype_cint32": ("info", "CInt32 samples are not read"),
    "dtype_cfloat32": ("info", "CFloat32 samples are not read"),
    "dtype_cfloat64": ("info", "CFloat64 samples are not read"),
    "geo_nonsquare": ("run", "are not square"),
    # gdal_grid writes 256 by 256 pixels over the points' extent
    "tool_gdal_grid": ("run", "are not square"),
    "cli_grid": ("run", "are not square"),
    "geo_rotated": ("run", "rotated"),
    "geo_gcps": ("run", "ground control points"),
    "geo_rpc": ("run", "RPCs"),
    "geo_none": ("run", "has no georeferencing"),
    "geo_crs_without_geotransform": ("run", "has no georeferencing"),
}


def same_crs(source, run):
    theirs, ours = source.GetSpatialRef(), run.GetSpatialRef()
    if theirs is None or ours is None:
        return theirs is None and ours is None
    # geoplumb keeps only the horizontal part of a compound or 3D crs
    theirs = theirs.Clone()
    theirs.StripVertical()
    theirs.DemoteTo2D()
    return bool(theirs.IsSame(ours, ["IGNORE_DATA_AXIS_TO_SRS_AXIS_MAPPING=YES", "CRITERION=EQUIVALENT_EXCEPT_AXIS_ORDER_GEOGCRS"]))


def describe(name, source):
    band = source.GetRasterBand(1)
    structure = source.GetMetadata("IMAGE_STRUCTURE")
    block = "x".join(map(str, band.GetBlockSize()))
    parts = [
        f"{source.RasterXSize}x{source.RasterYSize}x{source.RasterCount} {gdal.GetDataTypeName(band.DataType)}",
        f"compression {structure.get('COMPRESSION', 'none')}",
        f"predictor {structure.get('PREDICTOR', '1')}",
        f"interleave {structure.get('INTERLEAVE', '-')}",
        f"block {block}",
    ]
    nbits = band.GetMetadataItem("NBITS", "IMAGE_STRUCTURE")
    if nbits:
        parts.append(f"nbits {nbits}")
    if band.GetColorTable() is not None:
        parts.append("palette")
    if nodata_of(band) is not None:
        parts.append(f"nodata {nodata_of(band)}")
    flags = band.GetMaskFlags()
    if flags & gdal.GMF_ALPHA:
        parts.append("alpha")
    elif flags == gdal.GMF_PER_DATASET:
        parts.append("mask")
    if band.GetOverviewCount():
        parts.append(f"{band.GetOverviewCount()} overviews")
    if source.GetGCPCount():
        parts.append(f"{source.GetGCPCount()} gcps")
    if source.GetMetadata("RPC"):
        parts.append("rpc")
    sidecars = sorted(path.name.removeprefix(f"{name}.tif") for path in work.glob(f"{name}.tif.*"))
    sidecars += [".tfw"] if (work / f"{name}.tfw").exists() else []
    if sidecars:
        parts.append("sidecars " + " ".join(sidecars))
    return ", ".join(parts)


for name in names:
    source = gdal.Open(str(work / f"{name}.tif"))
    described = describe(name, source)
    findings = []
    passed = True
    info_status = int((work / f"{name}.info.status").read_text())
    run_status = int((work / f"{name}.run.status").read_text())
    if name in refusals:
        step, text = refusals[name]
        info_error = first_error(work / f"{name}.info") if info_status else ""
        run_error = first_error(work / f"{name}.run.log") if run_status else ""
        refused = text in info_error if step == "info" else not info_status and text in run_error
        if not refused:
            failures.append(name)
        print(f"RESULT {name}: [{described}] refused at {step}: {info_error or run_error or 'no error'} "
              f"{'PASS' if refused else 'FAIL'}")
        continue
    if info_status:
        findings.append(f"info error: {first_error(work / f'{name}.info')}")
        passed = False
    else:
        info = (work / f"{name}.info").read_text()
        expected = {"size": f"{source.RasterXSize} x {source.RasterYSize}", "bands": str(source.RasterCount)}
        for key, value in expected.items():
            found = re.search(rf"^{key}: (.*)$", info, re.M)
            if not found or found.group(1).strip() != value:
                findings.append(f"info {key} {found.group(1) if found else None!r}, gdal {value!r}")
                passed = False
    if run_status:
        if not info_status:
            findings.append(f"run error: {first_error(work / f'{name}.run.log')}")
        passed = False
    else:
        run = gdal.Open(str(work / f"{name}.run.tif"))
        source = north_up(source)
        theirs_type = gdal.GetDataTypeName(source.GetRasterBand(1).DataType)
        ours_type = gdal.GetDataTypeName(run.GetRasterBand(1).DataType)
        if ours_type != theirs_type:
            findings.append(f"run writes {ours_type}")
        if (run.RasterXSize, run.RasterYSize, run.RasterCount) != (source.RasterXSize, source.RasterYSize, source.RasterCount):
            findings.append(f"run is {run.RasterXSize}x{run.RasterYSize}x{run.RasterCount}")
            passed = False
        if any(abs(a - b) > 1e-9 for a, b in zip(run.GetGeoTransform(), source.GetGeoTransform())):
            findings.append(f"run geotransform {run.GetGeoTransform()}, gdal {source.GetGeoTransform()}")
            passed = False
        if not same_crs(source, run):
            findings.append("run crs differs from gdal's")
            passed = False
        if (run.RasterXSize, run.RasterYSize) == (source.RasterXSize, source.RasterYSize):
            tolerance = 1 if "webp" in name and "lossless" not in name else 0
            differing, unmasked, largest = compare(source, run, tolerance)
            cells = source.RasterXSize * source.RasterYSize * min(source.RasterCount, run.RasterCount)
            findings.append(f"{differing} of {cells} valid cells differ, largest {largest:g}")
            if unmasked:
                findings.append(f"{unmasked} cells gdal reads as nodata or masked have values")
            passed = passed and not differing and not unmasked
        base = source.GetRasterBand(1)
        overview_file = work / f"{name}.overview.tif"
        if base.GetOverviewCount() and overview_file.exists():
            overview = base.GetOverview(0)
            ours = gdal.Open(str(overview_file))
            if (overview.XSize, overview.YSize) == (ours.RasterXSize, ours.RasterYSize):
                overview_source = gdal.Translate("", source, format="MEM", width=overview.XSize, height=overview.YSize, resampleAlg="nearest")
                for index in range(1, source.RasterCount + 1):
                    overview_source.GetRasterBand(index).WriteArray(source.GetRasterBand(index).GetOverview(0).ReadAsArray())
                differing, _, largest = compare(overview_source, ours, 0)
                findings.append(f"overview 0: {differing} cells differ, largest {largest:g}")
                passed = passed and not differing
    if not passed:
        failures.append(name)
    print(f"RESULT {name}: [{described}] {'; '.join(findings)} {'PASS' if passed else 'FAIL'}")

for line in (work / "skipped.txt").read_text().splitlines():
    if line:
        print("SKIP", line)
print(f"{len(names) - len(failures)} of {len(names)} files pass")
sys.exit(3 if failures else 0)
EOF
status=$?

case $status in
  0) echo "PROOF PASS"; exit 0 ;;
  3) echo "PROOF FAIL: see the FAIL lines above"; exit 1 ;;
  *) echo "UNEXPECTED: the checks exited $status"; exit 1 ;;
esac
