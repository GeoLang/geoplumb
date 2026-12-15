import json
import shutil
import tempfile
from pathlib import Path

import numpy as np
from osgeo import gdal, osr

gdal.UseExceptions()

NODATA = -9999.0
HEIGHT = 7.0
HEIGHT_SCALE = 1.5
MISSING_VALUE = -50.0
# twice md_dg.RPB's line and sample offsets
IMAGE_COLUMNS = 1700
IMAGE_ROWS = 1624
NODATA_CELLS = (
    {(10, 10), (11, 10), (30, 20)}
    | {(column, row) for column in range(44, 48) for row in range(4, 8)}
    | {(column, row) for column in range(40, 42) for row in range(30, 32)}
)


def cell(column, row):
    if (column, row) in NODATA_CELLS:
        return NODATA
    return 50 + 4 * column + 2.5 * row + ((7 * column + 3 * row) % 11) * 0.5


def write_dem(path, epsg, geotransform, columns, rows):
    values = np.array(
        [[cell(column, row) for column in range(columns)] for row in range(rows)],
        dtype=np.float32,
    )
    dataset = gdal.GetDriverByName("GTiff").Create(str(path), columns, rows, 1, gdal.GDT_Float32)
    dataset.SetGeoTransform(geotransform)
    srs = osr.SpatialReference()
    srs.ImportFromEPSG(epsg)
    dataset.SetSpatialRef(srs)
    band = dataset.GetRasterBand(1)
    band.SetNoDataValue(NODATA)
    band.WriteArray(values)
    dataset = None
    return {
        "geotransform": [repr(value) for value in gdal.Open(str(path)).GetGeoTransform()],
        "columns": columns,
        "rows": rows,
        "epsg": epsg,
    }


def as_text(point):
    return [repr(point[0]), repr(point[1])]


def geographic_point(pixel, line):
    return (12.57 + pixel * 0.0005, 41.885 - line * 0.0005)


def row_of(line, first_pixel, step, count):
    return [geographic_point(first_pixel + step * index, line) for index in range(count)]


work = Path(tempfile.mkdtemp())
scene = work / "scene.tif"
gdal.GetDriverByName("GTiff").Create(str(scene), 16, 16, 1, gdal.GDT_Byte)
shutil.copy("md_dg.RPB", work / "scene.RPB")

dems = {
    "geographic": write_dem(work / "geographic.tif", 4326, (12.57, 0.0005, 0, 41.885, 0, -0.0005), 60, 40),
    "world": write_dem(work / "world.tif", 4326, (-180, 1, 0, 90, 0, -1), 360, 180),
    # gdal reads DEM heights a row at a time only where the whole output row fits inside the DEM
    "whole_scene": write_dem(work / "whole_scene.tif", 4326, (12.55, 0.0005, 0, 41.9, 0, -0.0005), 120, 80),
}
wgs84 = osr.SpatialReference()
wgs84.ImportFromEPSG(4326)
wgs84.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
utm = osr.SpatialReference()
utm.ImportFromEPSG(32633)
utm.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
west, north, _ = osr.CoordinateTransformation(wgs84, utm).TransformPoint(12.555, 41.895)
dems["utm"] = write_dem(work / "utm.tif", 32633, (west // 30 * 30, 30, 0, north // 30 * 30, 0, -30), 140, 120)

single_points = [
    geographic_point(pixel, line)
    for pixel, line in [
        (5.3, 7.8),
        (10.4, 10.6),
        (10.9, 10.2),
        (30.5, 20.5),
        (45.7, 6.1),
        (46.0, 6.5),
        (41.0, 31.0),
        (0.2, 0.1),
        (59.9, 39.95),
        (60.000001, 20.0),
        (59.99, 40.000004),
        (60.2, 20.0),
        (-1.0, 5.0),
        (25.0, -0.5),
    ]
]
rows = [
    row_of(10.7, 2.13, 3.1, 12),
    row_of(6.4, 40.2, 0.5, 12),
    row_of(31.2, 36.0, 0.4, 12),
    row_of(15.0, -3.0, 2.0, 12),
    row_of(10.7, 2.13, 3.1, 9),
]
image_points = [
    (0.5, 0.5),
    (100.0, 200.0),
    (1600.25, 1500.75),
    (850.0, 812.0),
    (1650.0, 50.0),
    (30.0, 1600.0),
    (900.0, 100.0),
    (1200.0, 700.0),
]
world_points = [(372.5798, 41.8791), (-347.4202, 41.8791)]

cases = []
for dem, interpolation, missing_value, dem_crs in [
    (dem, interpolation, missing_value, None)
    for dem, missing_values in [("geographic", [None, MISSING_VALUE]), ("utm", [None])]
    for interpolation in ["near", "bilinear", "cubic"]
    for missing_value in missing_values
] + [("world", "bilinear", None, None), ("geographic", "bilinear", None, "EPSG:4326+3855")]:
    options = [
        "METHOD=RPC",
        f"RPC_DEM={work / (dem + '.tif')}",
        f"RPC_DEMINTERPOLATION={interpolation}",
        f"RPC_HEIGHT={HEIGHT}",
        f"RPC_HEIGHT_SCALE={HEIGHT_SCALE}",
    ]
    if missing_value is not None:
        options.append(f"RPC_DEM_MISSING_VALUE={missing_value}")
    if dem_crs is not None:
        options.append(f"RPC_DEM_SRS={dem_crs}")
    transformer = gdal.Transformer(gdal.Open(str(scene)), None, options)

    def case(direction, points, expected):
        cases.append(
            {
                "dem": dem,
                "interpolation": interpolation,
                "missing_value": None if missing_value is None else repr(missing_value),
                "dem_crs": dem_crs,
                "direction": direction,
                "points": [as_text(point) for point in points],
                "expected": [None if found is None else as_text(found) for found in expected],
            }
        )

    def one_by_one(direction, points):
        found = [transformer.TransformPoint(direction == "forward", x, y, 0) for x, y in points]
        case(direction, points, [point[:2] if success else None for success, point in found])

    if dem == "world":
        one_by_one("forward", world_points)
        continue
    one_by_one("forward", single_points)
    one_by_one("inverse", image_points)
    for row in rows if dem == "geographic" else rows[:1]:
        found, successes = transformer.TransformPoints(True, [(x, y, 0) for x, y in row])
        case("forward_row", row, [point[:2] if success else None for point, success in zip(found, successes)])

image = work / "image.tif"
gdal.GetDriverByName("GTiff").Create(str(image), IMAGE_COLUMNS, IMAGE_ROWS, 1, gdal.GDT_Byte)
shutil.copy("md_dg.RPB", work / "image.RPB")
grids = []
for dem, interpolation, crs in [
    (None, None, "EPSG:4326"),
    (None, None, "EPSG:32633"),
    ("geographic", "bilinear", "EPSG:4326"),
    ("utm", "cubic", "EPSG:32633"),
    ("world", "bilinear", "EPSG:4326"),
    ("whole_scene", "bilinear", "EPSG:4326"),
]:
    options = ["METHOD=RPC", f"DST_SRS={crs}", f"RPC_HEIGHT={HEIGHT}", f"RPC_HEIGHT_SCALE={HEIGHT_SCALE}"]
    if dem is not None:
        options += [f"RPC_DEM={work / (dem + '.tif')}", f"RPC_DEMINTERPOLATION={interpolation}"]
    dataset = gdal.Open(str(image))
    output = gdal.SuggestedWarpOutput(dataset, gdal.Transformer(dataset, None, options))
    geotransform = output.geotransform
    # gdal's border adjustment makes the two pixel sizes differ, and geoplumb grids have one
    assert geotransform[1] == -geotransform[5], (dem, crs, geotransform)
    grids.append(
        {
            "dem": dem,
            "interpolation": interpolation,
            "missing_value": None,
            "dem_crs": None,
            "crs": crs,
            "min_x": repr(output.xmin),
            "max_y": repr(output.ymax),
            "resolution": repr(geotransform[1]),
            "columns": output.width,
            "rows": output.height,
        }
    )

values = (np.arange(IMAGE_COLUMNS)[None, :] * 3 + np.arange(IMAGE_ROWS)[:, None] * 5) % 251
pattern = gdal.GetDriverByName("GTiff").Create(
    "rpc_scene.tif", IMAGE_COLUMNS, IMAGE_ROWS, 1, gdal.GDT_Byte, ["COMPRESS=DEFLATE", "PREDICTOR=2"]
)
pattern.GetRasterBand(1).WriteArray(values.astype(np.uint8))
pattern.BuildOverviews("AVERAGE", [3, 9])
pattern = None
shutil.copy("rpc_scene.tif", work / "scene.tif")
shutil.copy("md_dg.RPB", work / "scene.RPB")
warps = []
# gdalwarp warps the whole scene at the grid's pixel size times a power of two, as geoplumb computes it, and a window of
# 40 by 30 pixels is kept. at two the base level is read with a widened kernel, at four the overview at 3
for dem, crs, resampling, column, row, coarsening in [
    (None, "EPSG:32633", "bilinear", 600, 700, 1),
    ("whole_scene", "EPSG:4326", "near", 900, 800, 1),
    (None, "EPSG:32633", "bilinear", 250, 300, 2),
    (None, "EPSG:32633", "near", 75, 75, 4),
    ("whole_scene", "EPSG:4326", "bilinear", 400, 350, 2),
    ("whole_scene", "EPSG:4326", "bilinear", 200, 175, 4),
    (None, "EPSG:32633", "cubic", 600, 700, 1),
    ("whole_scene", "EPSG:4326", "cubic", 400, 350, 2),
]:
    grid = next(grid for grid in grids if grid["dem"] == dem and grid["crs"] == crs)
    resolution = float(grid["resolution"]) * coarsening
    west, north = float(grid["min_x"]), float(grid["max_y"])
    columns, rows = -(-grid["columns"] // coarsening), -(-grid["rows"] // coarsening)
    options = [f"RPC_HEIGHT={HEIGHT}", f"RPC_HEIGHT_SCALE={HEIGHT_SCALE}"]
    if dem is not None:
        options += [f"RPC_DEM={work / (dem + '.tif')}", "RPC_DEMINTERPOLATION=bilinear"]
    warped = gdal.Warp(
        "",
        str(work / "scene.tif"),
        format="MEM",
        dstSRS=crs,
        outputBounds=[west, north - rows * resolution, west + columns * resolution, north],
        xRes=resolution,
        yRes=resolution,
        resampleAlg=resampling,
        errorThreshold=0,
        rpc=True,
        transformerOptions=options,
    )
    window_west = west + column * resolution
    window_north = north - row * resolution
    values = warped.GetRasterBand(1).ReadAsArray()[row : row + 30, column : column + 40]
    assert values.shape == (30, 40) and (values != 0).mean() > 0.9, (dem, crs, coarsening)
    warps.append(
        {
            "dem": dem,
            "interpolation": None if dem is None else "bilinear",
            "missing_value": None,
            "dem_crs": None,
            "crs": crs,
            "resampling": resampling,
            "bounds": [
                repr(value)
                for value in [window_west, window_north - 30 * resolution, window_west + 40 * resolution, window_north]
            ],
            "resolution": repr(resolution),
            "values": values.flatten().tolist(),
        }
    )

header = {
    "height": repr(HEIGHT),
    "height_scale": repr(HEIGHT_SCALE),
    "nodata": repr(NODATA),
    "image_columns": IMAGE_COLUMNS,
    "image_rows": IMAGE_ROWS,
    "dems": dems,
}
lines = [json.dumps(case, separators=(",", ":")) for case in cases]
grid_lines = [json.dumps(grid, separators=(",", ":")) for grid in grids]
warp_lines = [json.dumps(warp, separators=(",", ":")) for warp in warps]
Path("gdal_rpc.json").write_text(
    json.dumps(header, separators=(",", ":"))[:-1]
    + ',"cases":[\n'
    + ",\n".join(lines)
    + '\n],"grids":[\n'
    + ",\n".join(grid_lines)
    + '\n],"warps":[\n'
    + ",\n".join(warp_lines)
    + "\n]}\n"
)
shutil.rmtree(work)
