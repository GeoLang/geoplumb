# usage: sentinel1_otb.py <work directory of sentinel1-otb.sh> <product.SAFE> <first line of the window> <name>...
# compares geoplumb's image pixels and values with orfeo toolbox's, and computes the error of OTB's azimuth time
import sys
from pathlib import Path
from xml.etree import ElementTree

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
work, product, first_line, names = Path(sys.argv[1]), Path(sys.argv[2]), int(sys.argv[3]), sys.argv[4:]


def read(name):
    return gdal.Open(str(work / name)).ReadAsArray().astype(float)


def geoplumb_positions():
    scales = {
        float(value)
        for polarisation in ("vv", "vh")
        for table in ElementTree.parse(product / f"annotation/calibration/calibration-iw-{polarisation}.xml").iter("betaNought")
        for value in table.text.split()
    }
    assert len(scales) == 1, scales
    positions = numpy.sqrt(read("positions.run.tif")) * scales.pop()
    line, pixel = numpy.round(positions).astype(int)
    assert numpy.abs(positions - [line, pixel]).max() < 0.01 and line.min() > 0 and pixel.min() > 0
    return line, pixel


def bilinear(values, column, row):
    left, top = numpy.floor(column).astype(int), numpy.floor(row).astype(int)
    across, down = column - left, row - top
    return (values[top, left] * (1 - across) + values[top, left + 1] * across) * (1 - down) + (
        values[top + 1, left] * (1 - across) + values[top + 1, left + 1] * across
    ) * down


def geocentric(longitude, latitude, height):
    longitude, latitude = numpy.radians(longitude), numpy.radians(latitude)
    flattening = 1 / 298.257223563
    eccentricity = flattening * (2 - flattening)
    normal = 6378137 / numpy.sqrt(1 - eccentricity * numpy.sin(latitude) ** 2)
    return numpy.stack(
        [
            (normal + height) * numpy.cos(latitude) * numpy.cos(longitude),
            (normal + height) * numpy.cos(latitude) * numpy.sin(longitude),
            (normal * (1 - eccentricity) + height) * numpy.sin(latitude),
        ],
        axis=-1,
    )


def ground_points(grid):
    rows, columns = numpy.mgrid[0 : grid.RasterYSize, 0 : grid.RasterXSize]
    left, pixel_size, _, top, _, _ = grid.GetGeoTransform()
    map_points = numpy.stack([left + (columns + 0.5) * pixel_size, top - (rows + 0.5) * pixel_size], axis=-1)
    geographic = osr.SpatialReference()
    geographic.ImportFromEPSG(4326)
    geographic.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
    transformation = osr.CoordinateTransformation(grid.GetSpatialRef(), geographic)
    points = numpy.array(transformation.TransformPoints(map_points.reshape(-1, 2)))
    longitude, latitude = points[:, 0].reshape(rows.shape), points[:, 1].reshape(rows.shape)
    dem = gdal.Open(str(work / "dem/dem.tif"))
    west, across, _, north, _, down = dem.GetGeoTransform()
    height = bilinear(dem.ReadAsArray(), (longitude - west) / across - 0.5, (latitude - north) / down - 0.5)
    return geocentric(longitude, latitude, height)


class Annotation:
    def __init__(self):
        root = ElementTree.parse(product / "annotation/iw-vv.xml").getroot()
        image = root.find("imageAnnotation/imageInformation")
        first_time = numpy.datetime64(image.find("productFirstLineUtcTime").text, "ns")
        self.interval = float(image.find("azimuthTimeInterval").text)

        def lines(element, name):
            seconds = (numpy.datetime64(element.find(name).text, "ns") - first_time) / numpy.timedelta64(1, "s")
            return seconds / self.interval

        def vector(element, name):
            return [float(element.find(name).find(axis).text) for axis in "xyz"]

        states = list(root.iter("orbit"))
        self.times = numpy.array([lines(state, "time") for state in states])
        self.positions = numpy.array([vector(state, "position") for state in states])
        self.velocities = numpy.array([vector(state, "velocity") for state in states])
        points = list(root.iter("geolocationGridPoint"))
        self.grid_lines = numpy.array([lines(point, "azimuthTime") for point in points])
        self.grid_points = geocentric(
            *(numpy.array([float(point.find(name).text) for point in points]) for name in ("longitude", "latitude", "height"))
        )

    def zero_doppler_line(self, points):
        orbit = [numpy.polynomial.Polynomial.fit(self.times, self.positions[:, axis], 7) for axis in range(3)]
        line = numpy.full(points.shape[:-1], self.grid_lines.mean())
        for _ in range(8):
            position, velocity, acceleration = (
                numpy.stack([polynomial.deriv(order)(line) if order else polynomial(line) for polynomial in orbit], axis=-1)
                for order in range(3)
            )
            toward = points - position
            line -= (toward * velocity).sum(-1) / ((toward * acceleration).sum(-1) - (velocity**2).sum(-1))
        return line

    # SarSensorModel::ZeroDopplerTimeLookupInternal and OptimizeTimeOffsetsFromGcps
    def otb_line(self, points):
        def between_state_vectors(points):
            doppler = points @ self.velocities.T - (self.positions * self.velocities).sum(-1)
            before = numpy.argmax((doppler[..., 1:] < 0) != (doppler[..., :-1] < 0), axis=-1)
            first, second = (numpy.take_along_axis(doppler, (before + step)[..., None], -1)[..., 0] for step in (0, 1))
            return self.times[before] + (self.times[before + 1] - self.times[before]) * first / (first - second)

        return between_state_vectors(points) + (self.grid_lines - between_state_vectors(self.grid_points)).mean()


failures = []
line, pixel = geoplumb_positions()
grid, otb_grid = gdal.Open(str(work / "positions.run.tif")), gdal.Open(str(work / "line.nn.tif"))
assert grid.GetGeoTransform() == otb_grid.GetGeoTransform() and line.shape == (otb_grid.RasterYSize, otb_grid.RasterXSize)
otb_line, otb_pixel = read("line.nn.tif"), read("pixel.nn.tif")
between_line, between_pixel = read("line.linear.tif"), read("pixel.linear.tif")
print(
    f"orthorectification as OTB writes it: {line.shape[1]}x{line.shape[0]}, "
    f"{((line == otb_line) & (pixel == otb_pixel)).mean():.4%} from the same image pixel, {(line == otb_line).mean():.4%} "
    f"the same line, {(pixel == otb_pixel).mean():.4%} the same pixel of it, at most {int(numpy.abs(line - otb_line).max())} "
    f"line and {int(numpy.abs(pixel - otb_pixel).max())} pixel apart"
)

annotation = Annotation()
points = ground_points(grid)
exact, otb_model = annotation.zero_doppler_line(points), annotation.otb_line(points)
grid_exact, grid_otb = (
    numpy.abs(model(annotation.grid_points) - annotation.grid_lines).max()
    for model in (annotation.zero_doppler_line, annotation.otb_line)
)
error = otb_model - exact
# the images of lines and pixels count from 1 at the window's first pixel
unmodelled = numpy.abs(between_line - 1 + first_line - otb_model).max()
print(
    f"OTB's azimuth time: {error.min():.3f} to {error.max():.3f} lines from the zero doppler time here, and at most "
    f"{unmodelled:.2g} from OTB's image. at the product's {len(annotation.grid_lines)} geolocation grid points at most "
    f"{grid_otb:.2g} lines from ESA's time, the zero doppler time {grid_exact:.2g}"
)

corrected_line = between_line - error
same_pixel = (numpy.floor(corrected_line + 0.5) == line) & (numpy.floor(between_pixel + 0.5) == pixel)
from_boundary = numpy.minimum(
    *(numpy.abs(position + 0.5 - numpy.round(position + 0.5)) for position in (corrected_line, between_pixel))
)
unexplained = int((~same_pixel & (from_boundary > 0.01)).sum())
passed = same_pixel.mean() >= 0.99 and unexplained == 0
if not passed:
    failures.append(f"orthorectification: {same_pixel.mean():.4%} from the same image pixel, {unexplained} not at a boundary")
print(
    f"RESULT orthorectification without the error of OTB's azimuth time: {same_pixel.mean():.4%} from the same image "
    f"pixel, {int((~same_pixel).sum())} others, {unexplained} of them over 0.01 pixel from a rounding boundary "
    f"{'PASS' if passed else 'FAIL'}"
)

for name in names:
    ours, image, with_noise = (read(f"{name}.{kind}.tif") for kind in ("run", "image", "with-noise"))
    theirs, power = image[line - 1, pixel - 1], with_noise[line - 1, pixel - 1]
    absent = numpy.isnan(ours)
    size = numpy.maximum(power, power - ours)
    difference = numpy.abs(ours.clip(0) - theirs)[~absent] / size[~absent]
    outside = int((~(difference <= 1e-6)).sum()) + int((absent != (power == 0)).sum())
    passed = outside == 0 and absent.mean() < 0.1 and (theirs > 0).mean() > 0.9
    if not passed:
        failures.append(f"{name}: {outside} pixels differ from SARCalibration by more than 1e-6")
    print(
        f"RESULT {name}: {difference.size} pixels, {outside} past 1e-6 of SARCalibration's value at the same image pixel, "
        f"largest relative difference {difference.max():.2g}, {int((ours < 0).sum())} below 0 that SARCalibration writes as 0, "
        f"{int(absent.sum())} nodata {'PASS' if passed else 'FAIL'}"
    )

for failure in failures:
    print("FAIL:", failure)
sys.exit(3 if failures else 0)
