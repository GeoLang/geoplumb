#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")"
rm -f ./*.tif ./*.jp2 ./*.j2k ./*.aux.xml

python3 -I - <<'PY'
import numpy
from osgeo import gdal
gdal.UseExceptions()

def create(name, array, epsg, origin, pixel, nodata=None, colours=None):
    bands = array if array.ndim == 3 else array[numpy.newaxis]
    types = {numpy.dtype("int16"): gdal.GDT_Int16, numpy.dtype("uint8"): gdal.GDT_Byte}
    dataset = gdal.GetDriverByName("GTiff").Create(
        name, bands.shape[2], bands.shape[1], bands.shape[0], types[bands.dtype], ["COMPRESS=DEFLATE"])
    dataset.SetGeoTransform([origin[0], pixel, 0, origin[1], 0, -pixel])
    dataset.SetProjection(f"EPSG:{epsg}")
    for index, values in enumerate(bands, start=1):
        band = dataset.GetRasterBand(index)
        if nodata is not None:
            band.SetNoDataValue(nodata)
        # gdal's GTiff driver sets the colour table only before the first write
        if colours is not None:
            table = gdal.ColorTable()
            for entry, colour in enumerate(colours):
                table.SetColorEntry(entry, colour)
            band.SetRasterColorTable(table)
        band.WriteArray(values)

rows, columns = numpy.mgrid[0:200, 0:300]
elevation = (1000 + 300 * numpy.sin(columns / 40) * numpy.cos(rows / 30) + (rows * columns) % 7).astype("int16")
elevation[:20, :30] = -32768
create("elevation.tif", elevation, 32632, (400000, 5200000), 30, nodata=-32768)

rows, columns = numpy.mgrid[0:120, 0:160]
lonlat = numpy.stack([columns + rows, 2 * columns, 255 - rows]).astype("uint8")
create("lonlat.tif", lonlat, 4326, (7.0, 47.0), 0.001)

classes = ((rows // 30) * 4 + columns // 40).astype("uint8")
create("classes.tif", classes, 4326, (7.0, 47.0), 0.001,
       colours=[(entry * 15, 255 - entry * 15, entry * 7, 255) for entry in range(16)])
PY

lossless="-of JP2OpenJPEG -co QUALITY=100 -co REVERSIBLE=YES"
# shellcheck disable=SC2086
gdal_translate -q $lossless -co BLOCKXSIZE=128 -co BLOCKYSIZE=128 -co RESOLUTIONS=3 elevation.tif elevation.jp2
# gdal gives a JPEG 2000 overview band no nodata, where the full resolution band takes it from the .aux.xml
gdal_translate -q -ovr 0 -a_nodata -32768 -co COMPRESS=DEFLATE elevation.jp2 elevation-overview-1.tif
# shellcheck disable=SC2086
gdal_translate -q $lossless -co CODEC=J2K elevation.tif elevation.j2k
# shellcheck disable=SC2086
gdal_translate -q $lossless -co GeoJP2=NO -co GMLJP2=YES lonlat.tif lonlat-gml.jp2
# shellcheck disable=SC2086
gdal_translate -q $lossless classes.tif classes.jp2
rm -f ./*.tif.aux.xml
