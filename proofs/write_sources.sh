#!/usr/bin/env bash
# sourced by netcdf-write.sh and zarr-write.sh: windows of copernicus glo-30 n46 e007 and esa worldcover in every sample
# type geoplumb has and in four crss, and the sources a writer refuses

names=(float32 float64 int16 uint16 int32 uint32 int8 uint8 bands utm laea lambert93 two_types south_up no_nodata hole)

translate() { gdal_translate -q "$@" || { echo "FAIL: gdal_translate $*"; exit 1; }; }
warp() { gdalwarp -q "$@" || { echo "FAIL: gdalwarp $*"; exit 1; }; }

source_file() {
  local directory=$1 name=$2
  if [ -e "$directory/$name.tif" ]; then echo "$directory/$name.tif"; else echo "$directory/$name.vrt"; fi
}

source_layers() {
  local directory=$1 name file kind
  for name in "${names[@]}" rotated default_fill swiss; do
    file=$(source_file "$directory" "$name")
    kind=cog
    [ "${file##*.}" = vrt ] && kind=vrt
    printf '[[layer]]\nname = "%s"\nsource = { kind = "%s", path = "%s" }\n' "$name" "$kind" "$file"
  done
  printf '[[layer]]\nname = "palette"\nsource = { kind = "cog", path = "%s" }\n' "$worldcover"
}

write_sources() {
  local directory=$1
  window=(-srcwin 2300 900 1100 1030)
  translate "${window[@]}" "$dem" "$directory/float32.tif"
  translate "${window[@]}" -ot Float64 -a_nodata 431.5 "$dem" "$directory/float64.tif"
  translate "${window[@]}" -ot Int16 -a_nodata 1500 "$dem" "$directory/int16.tif"
  translate "${window[@]}" -ot UInt16 -scale 0 5000 0 65000 -a_nodata 40000 "$dem" "$directory/uint16.tif"
  translate "${window[@]}" -ot Int32 -scale 0 5000 -2000000000 2000000000 "$dem" "$directory/int32.tif"
  translate "${window[@]}" -ot UInt32 -scale 0 5000 0 4000000000 -a_nodata 7 "$dem" "$directory/uint32.tif"
  translate "${window[@]}" -ot Int8 -scale 0 5000 -128 127 -a_nodata -50 "$dem" "$directory/int8.tif"
  translate -srcwin 18000 18000 1400 1301 -colorinterp gray "$worldcover" "$directory/uint8.tif"
  translate "${window[@]}" -b 1 -b 1 -b 1 -ot Byte -scale_1 0 5000 -scale_2 0 5000 255 0 -scale_3 400 4500 "$dem" "$directory/bands.tif"
  warp -t_srs EPSG:32632 -tr 30 30 -r near -ot Int16 -dstnodata -9999 "$directory/float32.tif" "$directory/utm.tif"
  warp -t_srs EPSG:3035 -tr 40 25 -r near -dstnodata -9999 "$directory/float32.tif" "$directory/laea.tif"
  warp -t_srs EPSG:2154 -tr 30 30 -r near -dstnodata nan "$directory/float32.tif" "$directory/lambert93.tif"
  gdalbuildvrt -q -separate "$directory/two_types.vrt" "$directory/int16.tif" "$directory/float32.tif" || exit 2
  python3 -I - "$directory" <<'EOF' || { echo "FAIL: writing the sources"; exit 1; }
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
work = Path(sys.argv[1])
source = gdal.Open(str(work / "int16.tif"))
x, width, _, y, _, height = source.GetGeoTransform()
south = y + source.RasterYSize * height


def write(name, values, geotransform, projection=source.GetProjection(), nodata=None):
    raster = gdal.GetDriverByName("GTiff").Create(str(work / f"{name}.tif"), values.shape[1], values.shape[0], 1,
                                                  gdal.GDT_Int16)
    raster.SetGeoTransform(geotransform)
    raster.SetProjection(projection)
    raster.GetRasterBand(1).WriteArray(values)
    if nodata is not None:
        raster.GetRasterBand(1).SetNoDataValue(nodata)


cells = source.ReadAsArray()
gdal.Translate(str(work / "south_up.vrt"), source, format="VRT", outputBounds=[x, south, x + source.RasterXSize * width, y])
write("rotated", cells, (x, width, width / 2, y, width / 2, height))
write("default_fill", numpy.where(cells == cells[5, 5], -32767, cells), source.GetGeoTransform())
swiss = osr.SpatialReference()
swiss.ImportFromEPSG(2056)
write("swiss", cells[:40, :40], (2600000, 30, 0, 1200000, 0, -30), swiss.ExportToWkt())
write("no_nodata", cells, source.GetGeoTransform())
cells[:600, :600] = 1500
write("hole", cells, source.GetGeoTransform(), nodata=1500)
EOF
}

# x, y, each band and its absent cells as numpy arrays, for python readers that run without gdal
write_expected_arrays() {
  local directory=$1
  python3 -I - "$directory" "${names[@]}" <<'EOF' || exit 2
import sys
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
for name in sys.argv[2:]:
    path = work / f"{name}.tif"
    source = gdal.Open(str(path if path.exists() else work / f"{name}.vrt"))
    x, width, _, y, _, height = source.GetGeoTransform()
    arrays = {"x": x + (numpy.arange(source.RasterXSize) + 0.5) * width,
              "y": y + (numpy.arange(source.RasterYSize) + 0.5) * height}
    for index in range(1, source.RasterCount + 1):
        band = source.GetRasterBand(index)
        cells, nodata = band.ReadAsArray(), band.GetNoDataValue()
        arrays[f"Band{index}"] = cells
        arrays[f"absent_Band{index}"] = (cells == nodata) | numpy.isnan(cells) if nodata is not None else numpy.isnan(cells)
    numpy.savez(work / f"{name}.npz", **arrays)
EOF
}
