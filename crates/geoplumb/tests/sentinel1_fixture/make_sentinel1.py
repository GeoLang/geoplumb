# usage: python make_sentinel1.py <product.SAFE>, with sarsen 0.9.6 installed
# cuts the xml files beside this script from S1A_IW_GRDH_1SDV_20251025T172340_20251025T172405_061585_07B12B_A629 and
# writes the image positions sarsen computes from the whole annotation to positions.json
import json
import sys
import xml.etree.ElementTree as ElementTree
from pathlib import Path

import numpy
import xarray
from xarray_sentinel import sentinel1
from sarsen import geocoding, orbit, scene

product, here = Path(sys.argv[1]), Path(__file__).parent


def keep(element, names):
    for child in list(element):
        if child.tag not in names:
            element.remove(child)


def write(root, name):
    ElementTree.indent(root, "")
    path = here / name
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(ElementTree.tostring(root, encoding="unicode") + "\n")


def cut_annotation():
    root = ElementTree.parse(product / "annotation/iw-vv.xml").getroot()
    keep(root, {"adsHeader", "generalAnnotation", "imageAnnotation", "coordinateConversion", "geolocationGrid"})
    keep(root.find("generalAnnotation"), {"productInformation", "orbitList"})
    points = root.find("geolocationGrid/geolocationGridPointList")
    for point in list(points):
        if int(point.find("line").text) not in (0, 4004, 8008, 12012, 16681):
            points.remove(point)
    write(root, "annotation/iw-vv.xml")


def cut_vectors(vectors, positions, tables, wanted):
    for vector in vectors:
        nodes = vector.find(positions).text.split()
        kept = [index for index, node in enumerate(nodes) if int(node) in wanted]
        assert len(kept) == len(wanted)
        for name in (positions, *tables):
            values = vector.find(name).text.split()
            vector.find(name).text = " ".join(values[index] for index in kept)
            vector.find(name).set("count", str(len(kept)))


def cut_tables():
    root = ElementTree.parse(product / "annotation/calibration/calibration-iw-vv.xml").getroot()
    vectors = root.find("calibrationVectorList")
    for vector in list(vectors)[3:]:
        vectors.remove(vector)
    tables = ("sigmaNought", "betaNought", "gamma", "dn")
    cut_vectors(vectors, "pixel", tables, {0, 40, 80, 8840, 8880, 26240, 26269})
    write(root, "annotation/calibration/calibration-iw-vv.xml")

    root = ElementTree.parse(product / "annotation/calibration/noise-iw-vv.xml").getroot()
    vectors = root.find("noiseRangeVectorList")
    for vector in list(vectors)[3:]:
        vectors.remove(vector)
    wanted = {0, 40, 80, 8800, 8840, 8852, 8853, 8893, 17649, 17650, 25770, 25810, 26269}
    cut_vectors(vectors, "pixel", ("noiseRangeLut",), wanted)
    for vector in root.find("noiseAzimuthVectorList"):
        cut_vectors([vector], "line", ("noiseAzimuthLut",), {0, 10, 660, 670, 1330, 1340, 16681})
    write(root, "annotation/calibration/noise-iw-vv.xml")


def cut_manifest():
    root = ElementTree.parse(product / "manifest.safe").getroot()
    keep(root, {"metadataSection"})
    section = root.find("metadataSection")
    for child in list(section):
        if child.get("ID") != "processing":
            section.remove(child)
    write(root, "manifest.safe")


def sarsen_positions():
    annotation = product / "annotation/iw-vv.xml"
    generator = numpy.random.default_rng(1)
    count = 60
    along, across = generator.uniform(0.02, 0.98, (2, count))
    # the corners of the geolocation grid, first line first, near range first
    corners = numpy.array([[5.80, 45.43], [9.02, 45.87], [5.41, 46.92], [8.75, 47.31]])
    weights = numpy.array([(1 - along) * (1 - across), (1 - along) * across, along * (1 - across), along * across])
    longitudes, latitudes = corners.T @ weights
    heights = generator.uniform(-50, 4500, count)
    coordinates = {"point": numpy.arange(count)}
    dem = scene.make_nd_dataarray(
        [xarray.DataArray(values, coords=coordinates, dims="point") for values in (longitudes, latitudes, heights)]
    )
    geocentric = scene.transform_dem_3d(dem, source_crs="EPSG:4979")
    state = sentinel1.open_orbit_dataset(annotation)
    interpolator = orbit.OrbitPolyfitInterpolator.from_position(state.position, deg=7)
    acquisition = geocoding.backward_geocode(
        geocentric, interpolator, zero_doppler_distance=1e-7, maxiter=20, method="newton"
    )
    conversion = sentinel1.open_coordinate_conversion_dataset(annotation)
    slant_range = (acquisition.dem_distance**2).sum("axis") ** 0.5
    ground_range = sentinel1.slant_range_time_to_ground_range(
        acquisition.azimuth_time, slant_range * 2 / 299792458, conversion
    )
    image = ElementTree.parse(annotation).getroot().find("imageAnnotation/imageInformation")
    first_line = numpy.datetime64(image.find("productFirstLineUtcTime").text, "ns")
    interval = float(image.find("azimuthTimeInterval").text)
    lines = (acquisition.azimuth_time.values - first_line) / numpy.timedelta64(1, "s") / interval
    pixels = ground_range.values / float(image.find("rangePixelSpacing").text)
    points = [
        dict(zip(("longitude", "latitude", "height", "pixel_center", "line_center"), map(float, values)))
        for values in zip(longitudes, latitudes, heights, pixels, lines)
    ]
    (here / "positions.json").write_text(json.dumps(points, indent=1) + "\n")


cut_annotation()
cut_tables()
cut_manifest()
sarsen_positions()
