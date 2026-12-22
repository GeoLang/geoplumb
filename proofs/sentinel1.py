# usage: sentinel1.py <product.SAFE> <dem above the ellipsoid> <name>|<polarisation>|<table>|<noise>|<geoplumb tif>...
# computes each output pixel's image position with sarsen and its value with xarray-sentinel's tables, and compares
import sys
from xml.etree import ElementTree

import numpy
import rasterio
import rasterio.windows
import xarray
from pyproj import Transformer
from sarsen import geocoding, orbit, scene
from xarray_sentinel import sentinel1

product, dem_path, outputs = sys.argv[1], sys.argv[2], [entry.split("|") for entry in sys.argv[3:]]


def bilinear(values, column, row):
    left, top = numpy.floor(column).astype(int), numpy.floor(row).astype(int)
    across, down = column - left, row - top
    return (values[top, left] * (1 - across) + values[top, left + 1] * across) * (1 - down) + (
        values[top + 1, left] * (1 - across) + values[top + 1, left + 1] * across
    ) * down


def image_positions(annotation, grid):
    rows, columns = numpy.mgrid[0 : grid.height, 0 : grid.width]
    x = grid.transform.c + (columns + 0.5) * grid.transform.a
    y = grid.transform.f + (rows + 0.5) * grid.transform.e
    longitude, latitude = Transformer.from_crs(grid.crs, "EPSG:4326", always_xy=True).transform(x, y)
    with rasterio.open(dem_path) as dem:
        cells = dem.read(1).astype(float)
        height = bilinear(
            cells,
            (longitude - dem.transform.c) / dem.transform.a - 0.5,
            (latitude - dem.transform.f) / dem.transform.e - 0.5,
        )
    coordinates = {"y": numpy.arange(grid.height), "x": numpy.arange(grid.width)}
    ground = scene.make_nd_dataarray(
        [xarray.DataArray(values, coords=coordinates, dims=("y", "x")) for values in (longitude, latitude, height)]
    )
    geocentric = scene.transform_dem_3d(ground, source_crs="EPSG:4979")
    state = sentinel1.open_orbit_dataset(annotation)
    interpolator = orbit.OrbitPolyfitInterpolator.from_position(state.position, deg=7)
    acquisition = geocoding.backward_geocode(
        geocentric, interpolator, zero_doppler_distance=1e-7, maxiter=20, method="newton"
    )
    slant_range = (acquisition.dem_distance**2).sum("axis") ** 0.5
    ground_range = sentinel1.slant_range_time_to_ground_range(
        acquisition.azimuth_time,
        slant_range * 2 / 299792458,
        sentinel1.open_coordinate_conversion_dataset(annotation),
    )
    image = ElementTree.parse(annotation).getroot().find("imageAnnotation/imageInformation")
    first_line = numpy.datetime64(image.find("productFirstLineUtcTime").text, "ns")
    seconds = (acquisition.azimuth_time.values - first_line) / numpy.timedelta64(1, "s")
    return (
        seconds / float(image.find("azimuthTimeInterval").text),
        ground_range.transpose("y", "x").values / float(image.find("rangePixelSpacing").text),
        first_line,
        float(image.find("azimuthTimeInterval").text),
    )


def noise_power(noise_file, line, pixel, first_line, interval):
    vectors = sentinel1.open_noise_range_dataset(noise_file)
    times = (vectors.azimuth_time.values - first_line) / numpy.timedelta64(1, "s")
    noise = numpy.zeros(line.shape)
    for block in ElementTree.parse(noise_file).getroot().iter("noiseAzimuthVector"):
        bound = {name: int(block.find(name).text) for name in ("firstAzimuthLine", "lastAzimuthLine", "firstRangeSample", "lastRangeSample")}
        inside = (
            (line >= bound["firstAzimuthLine"])
            & (line <= bound["lastAzimuthLine"])
            & (pixel >= bound["firstRangeSample"])
            & (pixel <= bound["lastRangeSample"])
        )
        own = (vectors.pixel >= bound["firstRangeSample"]) & (vectors.pixel <= bound["lastRangeSample"])
        table = vectors.noiseRangeLut.astype(float).assign_coords(line=times)[:, own.values]
        range_noise = table.interp(
            line=xarray.DataArray(line[inside] * interval), pixel=xarray.DataArray(pixel[inside])
        ).values
        nodes, values = (numpy.array(block.find(name).text.split(), float) for name in ("line", "noiseAzimuthLut"))
        noise[inside] = range_noise * numpy.interp(line[inside], nodes, values)
    return noise


def main():
    failed = False
    with rasterio.open(outputs[0][4]) as grid:
        line, pixel, first_line, interval = image_positions(f"{product}/annotation/iw-vv.xml", grid)
    nearest_line = numpy.floor(line + 0.5).astype(int)
    nearest_pixel = numpy.floor(pixel + 0.5).astype(int)
    from_boundary = numpy.minimum(
        numpy.abs(line + 0.5 - numpy.round(line + 0.5)), numpy.abs(pixel + 0.5 - numpy.round(pixel + 0.5))
    )
    window = rasterio.windows.Window(
        nearest_pixel.min(), nearest_line.min(), numpy.ptp(nearest_pixel) + 1, numpy.ptp(nearest_line) + 1
    )
    for name, polarisation, table, removes_noise, path in outputs:
        with rasterio.open(f"{product}/measurement/iw-{polarisation}.tiff") as measurement:
            amplitude = measurement.read(1, window=window).astype(float)
        amplitude = amplitude[nearest_line - window.row_off, nearest_pixel - window.col_off]
        tables = sentinel1.open_calibration_dataset(f"{product}/annotation/calibration/calibration-iw-{polarisation}.xml")
        scale = tables[table].astype(float).interp(
            line=xarray.DataArray(nearest_line, dims=("y", "x")), pixel=xarray.DataArray(nearest_pixel, dims=("y", "x"))
        )
        power = amplitude**2
        largest_power = power
        if removes_noise == "noise removed":
            noise_file = f"{product}/annotation/calibration/noise-iw-{polarisation}.xml"
            noise = noise_power(noise_file, nearest_line, nearest_pixel, first_line, interval)
            power = power - noise
            largest_power = numpy.maximum(largest_power, noise)
        expected = power / scale.values**2
        expected[amplitude == 0] = numpy.nan
        with rasterio.open(path) as output:
            found = output.read(1).astype(float)
        # xarray-sentinel's tables are float32, so the noise is rounded at its own size
        size = largest_power / scale.values**2
        same = numpy.abs(found - expected) <= 1e-6 * size
        same |= numpy.isnan(found) & numpy.isnan(expected)
        near_boundary = from_boundary <= 0.01
        share = same.mean()
        unexplained = int((~same & ~near_boundary).sum())
        passed = share >= 0.99 and unexplained == 0 and numpy.isfinite(expected).mean() > 0.9
        failed |= not passed
        largest = numpy.nanmax(numpy.abs(found - expected)[same] / size[same])
        print(
            f"RESULT {name}: {found.shape[1]}x{found.shape[0]}, {share:.4%} the same source pixel with values within "
            f"{largest:.2g}, {int((~same).sum())} others, {unexplained} of them over 0.01 pixel from a rounding "
            f"boundary, {int((expected < 0).sum())} values below 0 {'PASS' if passed else 'FAIL'}"
        )
    sys.exit(3 if failed else 0)


main()
