import json
import math
import sys

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
step, work = sys.argv[1:]
DAY = 86400.0
WEST, NORTH = 360000.0, 5170020.0
YEAR = 365.25


def write(name, bands, cell):
    rows, columns = bands[0].shape
    dataset = gdal.GetDriverByName("GTiff").Create(f"{work}/{name}.tif", columns, rows, len(bands), gdal.GDT_Float64)
    dataset.SetGeoTransform((WEST, cell, 0.0, NORTH, 0.0, -cell))
    reference = osr.SpatialReference()
    reference.ImportFromEPSG(32632)
    dataset.SetProjection(reference.ExportToWkt())
    for index, values in enumerate(bands, 1):
        dataset.GetRasterBand(index).WriteArray(values)


def read(name, band=1):
    dataset = gdal.Open(f"{work}/{name}.tif")
    values = dataset.GetRasterBand(band).ReadAsArray().astype(float)
    nodata = dataset.GetRasterBand(band).GetNoDataValue()
    return values if nodata is None or math.isnan(nodata) else numpy.where(values == nodata, numpy.nan, values)


utm, degrees = osr.SpatialReference(), osr.SpatialReference()
utm.ImportFromEPSG(32632)
degrees.ImportFromEPSG(4326)
degrees.SetAxisMappingStrategy(osr.OAMS_TRADITIONAL_GIS_ORDER)
to_degrees = osr.CoordinateTransformation(utm, degrees)


def cells_with(value, mask, cell):
    rows, columns = numpy.nonzero(mask)
    places = [(WEST + (column + 0.5) * cell, NORTH - (row + 0.5) * cell) for row, column in zip(rows, columns)]
    places = [list(place[:2]) for place in to_degrees.TransformPoints(places)]
    return f'{{ value = {float(value)!r}, geometry = {{ type = "MultiPoint", coordinates = {json.dumps(places)} }} }}'


layers = []


def layer(name, kind, shape, cell, settings, spread=None):
    rows, columns = shape
    region = [WEST, NORTH - rows * cell, WEST + columns * cell, NORTH]
    bands = settings.pop("bands", '["top"]')
    source = settings.pop("source", f"{name}-top")
    water = {"bands": bands, **settings}
    if spread is None:
        text = "\n".join(f"{key} = {value}" for key, value in water.items())
    else:
        text = "water = { " + ", ".join(f"{key} = {value}" for key, value in water.items()) + " }\n"
        text += "\n".join(f"{key} = {value}" for key, value in spread.items())
    with open(f"{work}/layers.toml", "a") as file:
        file.write(
            f'[[layer]]\nname = "{name}"\nsource = {{ kind = "cog", path = "{work}/{source}.tif" }}\n'
            f"gray = {{ min = 0.0, max = 1.0 }}\n"
            f'work_area = {{ crs = "EPSG:32632", region = {region}, resolution = {cell} }}\n'
            f'[[layer.op]]\nkind = "{kind}"\n{text}\n'
        )
    with open(f"{work}/layers.txt", "a") as file:
        file.write(f"{name} {','.join(map(repr, region))} {cell}\n")


# between two rivers 5 km apart, with rain
DUPUIT = dict(shape=(41, 501), cell=10.0, conductivity=5.0, recharge=0.002, west=20.0, east=10.0)
# a well in the middle of a confined layer 2.4 km wide
THEIS = dict(side=241, cell=10.0, transmissivity=200.0, storage=1e-3, pumped=1000.0, days=0.5)
# water that moves 1 m a day to the east
CLOUD = dict(shape=(121, 241), cell=10.0, days=600.0, porosity=0.25, along=10.0, across=1.0, spill=(60, 40), thickness=10.0)
FRONT_DAYS = 600.0
# the same water at 45 degrees to the cells
OBLIQUE = dict(shape=(121, 121), spill=(35, 35))
# the same water in a layer whose cells have another size than the raster
COARSE = dict(cells=60, cell=30.0, spill=10, days=300.0)
# a pollutant, a river and a well, ten metres a cell, from west to east
BLOCKED = dict(shape=(81, 161), cell=10.0, days=1500.0, source=31, river=70, well=90)
# level ground with a river along its middle
LEVEL = dict(cells=250, cell=20.0, river=398.0, ground=400.0, thickness=25.0, conductivity=10.0, recharge_mm=250.0)
CUT = dict(rows=slice(300, 500), columns=slice(300, 500), cell=30.0, bottom=100.0)
CUT_FLOW = dict(conductivity=1.0, recharge=0.3)
CUT_WELL, CUT_PUMPED = (100, 100), 2000.0
WHOLE = dict(thickness=30.0, conductivity=5.0, recharge=0.3)
STREAM_SQUARE_METRES = 2e6


def rivers():
    return read("area") >= STREAM_SQUARE_METRES


def confined_top(ground):
    # a layer 200 m and more thick, whose cover is below every river
    return 300.0 + 0.3 * (ground - ground.min())


def cloud_rivers():
    rows, columns = CLOUD["shape"]
    speed_head = (columns - 1) * CLOUD["cell"] * 0.01
    levels = numpy.full(CLOUD["shape"], numpy.nan)
    levels[:, 0], levels[:, -1] = 50.0 + speed_head, 50.0
    return levels


def oblique_rivers():
    rows, columns = numpy.indices(OBLIQUE["shape"])
    levels = 80.0 - 0.01 * CLOUD["cell"] * (rows + columns) / math.sqrt(2)
    levels[1:-1, 1:-1] = numpy.nan
    return levels


def write_inputs():
    rows, columns = DUPUIT["shape"]
    write("dupuit-top", [numpy.full(DUPUIT["shape"], 100.0)], DUPUIT["cell"])
    west, east = numpy.zeros((2, rows, columns), dtype=bool)
    west[:, 0] = east[:, -1] = True
    fixed = f"[{cells_with(DUPUIT['west'], west, 10.0)}, {cells_with(DUPUIT['east'], east, 10.0)}]"
    layer("dupuit", "groundwater_level", DUPUIT["shape"], 10.0, {
        "fixed_levels": fixed, "thickness_metres": 100.0, "conductivity_metres_per_day": DUPUIT["conductivity"],
        "recharge_mm_per_year": DUPUIT["recharge"] * 1000 * YEAR,
    })

    side = THEIS["side"]
    write("theis-top", [numpy.full((side, side), 20.0)], THEIS["cell"])
    edge = numpy.zeros((side, side), dtype=bool)
    edge[[0, -1], :] = edge[:, [0, -1]] = True
    well = numpy.zeros((side, side), dtype=bool)
    well[side // 2, side // 2] = True
    layer("theis", "groundwater_level", (side, side), THEIS["cell"], {
        "cover": '"confined"', "fixed_levels": f"[{cells_with(50.0, edge, THEIS['cell'])}]", "thickness_metres": 20.0,
        "conductivity_metres_per_day": THEIS["transmissivity"] / 20.0, "recharge_mm_per_year": 0.0,
        "wells": f"[{cells_with(THEIS['pumped'], well, THEIS['cell'])}]", "pumping_days": THEIS["days"],
        "storage": THEIS["storage"],
    })

    terrain, is_river = read("dem"), rivers()
    streams = f"[{cells_with(1.0, is_river, 30.0)}]"
    write("whole-top", [terrain], 30.0)
    layer("whole", "groundwater_level", terrain.shape, 30.0, {
        "fixed_levels": streams, "fixed_levels_are": '"depths_below_ground"', "thickness_metres": WHOLE["thickness"],
        "conductivity_metres_per_day": WHOLE["conductivity"], "recharge_mm_per_year": WHOLE["recharge"] * 1000,
    })

    ground = terrain[CUT["rows"], CUT["columns"]]
    in_cut = is_river[CUT["rows"], CUT["columns"]]
    write("cut-top", [ground, numpy.full_like(ground, CUT["bottom"])], 30.0)
    pumped = numpy.zeros_like(in_cut)
    pumped[CUT_WELL] = True
    of_cut = {
        "source": "cut-top", "bands": '["top", "bottom"]', "fixed_levels": f"[{cells_with(1.0, in_cut, 30.0)}]",
        "fixed_levels_are": '"depths_below_ground"', "thickness_metres": 1.0,
        "conductivity_metres_per_day": CUT_FLOW["conductivity"], "recharge_mm_per_year": CUT_FLOW["recharge"] * 1000,
        "wells": f"[{cells_with(CUT_PUMPED, pumped, 30.0)}]",
    }
    layer("cut-unconfined", "groundwater_level", ground.shape, 30.0, dict(of_cut))
    write("cut-confined-top", [confined_top(ground), numpy.full_like(ground, CUT["bottom"])], 30.0)
    levels = []
    for cell in zip(*numpy.nonzero(in_cut)):
        only = numpy.zeros_like(in_cut)
        only[cell] = True
        levels.append(cells_with(ground[cell] - 1.0, only, 30.0))
    layer("cut-confined", "groundwater_level", ground.shape, 30.0, {
        **of_cut, "source": "cut-confined-top", "cover": '"confined"', "fixed_levels": f"[{', '.join(levels)}]",
        "fixed_levels_are": '"heights"',
    })

    levels = cloud_rivers()
    write("cloud-top", [numpy.full(CLOUD["shape"], CLOUD["thickness"])], CLOUD["cell"])
    fixed = ", ".join(cells_with(level, levels == level, 10.0) for level in (numpy.nanmax(levels), numpy.nanmin(levels)))
    uniform = {
        "source": "cloud-top", "cover": '"confined"', "fixed_levels": f"[{fixed}]", "thickness_metres": CLOUD["thickness"],
        "conductivity_metres_per_day": 25.0, "recharge_mm_per_year": 0.0,
    }
    spread = {"porosity": CLOUD["porosity"], "dispersivity_metres": CLOUD["along"]}
    spill = numpy.zeros(CLOUD["shape"], dtype=bool)
    spill[CLOUD["spill"]] = True
    layer("cloud", "groundwater_pollution", CLOUD["shape"], 10.0, dict(uniform), {
        "pollutant": f"[{cells_with(1000.0, spill, 10.0)}]", "source": '"once"', "days": CLOUD["days"], **spread,
    })
    slanted = oblique_rivers()
    write("oblique-top", [numpy.full(OBLIQUE["shape"], CLOUD["thickness"])], CLOUD["cell"])
    fixed = ", ".join(cells_with(level, slanted == level, 10.0) for level in numpy.unique(slanted[numpy.isfinite(slanted)]))
    slanted_spill = numpy.zeros(OBLIQUE["shape"], dtype=bool)
    slanted_spill[OBLIQUE["spill"]] = True
    layer("oblique", "groundwater_pollution", OBLIQUE["shape"], 10.0, {**uniform, "source": "oblique-top", "fixed_levels": f"[{fixed}]"}, {
        "pollutant": f"[{cells_with(1000.0, slanted_spill, 10.0)}]", "source": '"once"', "days": CLOUD["days"], **spread,
    })
    front = numpy.zeros(CLOUD["shape"], dtype=bool)
    front[:, 1] = True
    layer("front", "groundwater_pollution", CLOUD["shape"], 10.0, dict(uniform), {
        "pollutant": f"[{cells_with(100.0, front, 10.0)}]", "source": '"lasting"', "days": FRONT_DAYS, **spread,
    })
    write_level_ground()
    write_raster_ops()
    write_grass_inputs(ground, in_cut, levels, spill, front)
    write_oblique_grass_inputs(slanted, slanted_spill)


def write_level_ground():
    cells, cell = LEVEL["cells"], LEVEL["cell"]
    write("level-top", [numpy.full((cells, cells), LEVEL["ground"])], cell)
    river = numpy.zeros((cells, cells), dtype=bool)
    river[cells // 2] = True
    layer("level", "groundwater_level", (cells, cells), cell, {
        "fixed_levels": f"[{cells_with(LEVEL['river'], river, cell)}]", "thickness_metres": LEVEL["thickness"],
        "conductivity_metres_per_day": LEVEL["conductivity"], "recharge_mm_per_year": LEVEL["recharge_mm"],
    })


def shapes_with(values, cell):
    shapes = []
    for value in numpy.unique(values[numpy.isfinite(values)]):
        rows, columns = numpy.nonzero(values == value)
        places = [(WEST + (column + 0.5) * cell, NORTH - (row + 0.5) * cell) for row, column in zip(rows, columns)]
        places = [list(place[:2]) for place in to_degrees.TransformPoints(places)]
        shapes.append({"value": float(value), "geometry": {"type": "MultiPoint", "coordinates": places}})
    return shapes


def raster_op(name, top, cell, op):
    write(f"{name}-top", [top], cell)
    # raster_op reads a cog
    gdal.Translate(f"{work}/{name}-cog.tif", f"{work}/{name}-top.tif", format="COG")
    gdal.GetDriverByName("GTiff").Delete(f"{work}/{name}-top.tif")
    gdal.GetDriverByName("GTiff").Rename(f"{work}/{name}-top.tif", f"{work}/{name}-cog.tif")
    with open(f"{work}/{name}.json", "w") as file:
        json.dump({"op": {"kind": "groundwater_pollution", "porosity": CLOUD["porosity"], **op}}, file)
    with open(f"{work}/raster-ops.txt", "a") as file:
        file.write(f"{name}\n")


def write_raster_ops():
    # the spill has the same 30 by 30 m in cells of every size, and the water crosses them at 45 degrees
    for times in (1, 6):
        cell = COARSE["cell"] / times
        cells = COARSE["cells"] * times
        # with its west and north edges in the same place
        rows, columns = (numpy.indices((cells, cells)) + 0.5) * cell
        levels = 80.0 - 0.01 * (rows + columns) / math.sqrt(2)
        levels[1:-1, 1:-1] = numpy.nan
        spill = numpy.full((cells, cells), numpy.nan)
        spilled = slice(COARSE["spill"] * times, (COARSE["spill"] + 1) * times)
        spill[spilled, spilled] = 100.0
        raster_op(f"spill-{cell:.0f}", numpy.full((cells, cells), CLOUD["thickness"]), cell, {
            "cover": "confined", "fixed_levels": shapes_with(levels, cell), "thickness_metres": CLOUD["thickness"],
            "conductivity_metres_per_day": 25.0, "recharge_mm_per_year": 0.0, "pollutant": shapes_with(spill, cell),
            "source": "once", "days": COARSE["days"], "dispersivity_metres": CLOUD["along"],
        })
    shape, cell = BLOCKED["shape"], BLOCKED["cell"]
    middle = shape[0] // 2
    levels, source, well = numpy.full((3, *shape), numpy.nan)
    levels[:, 0], levels[:, -1] = 30.0, 25.0
    source[middle - 1 : middle + 2, BLOCKED["source"]] = 100.0
    well[middle, BLOCKED["well"]] = 100.0
    blocked = levels.copy()
    blocked[:, BLOCKED["river"]] = 27.0
    for name, levels in (("open", levels), ("blocked", blocked)):
        raster_op(name, numpy.full(shape, 40.0), cell, {
            "fixed_levels": shapes_with(levels, cell), "thickness_metres": 40.0, "conductivity_metres_per_day": 20.0,
            "recharge_mm_per_year": 0.0, "pollutant": shapes_with(source, cell), "wells": shapes_with(well, cell),
            "days": BLOCKED["days"], "dispersivity_metres": 20.0,
        })


SOLVED = "solver=cg maxit=100000 error=0.000000000001"


def grass_script(name, imports, body):
    lines = ["set -eu"]
    lines += [f"r.in.gdal --quiet input={work}/{raster}.tif output={raster.replace('-', '_')}" for raster in imports]
    lines += [f"g.region raster={imports[0].replace('-', '_')}", body]
    with open(f"{work}/{name}-grass.sh", "w") as file:
        file.write("\n".join(lines) + "\n")


def exported(*names):
    return "\n".join(
        f"r.out.gdal --quiet -c input={name} output={work}/{name.replace('_', '-')}.tif format=GTiff type=Float64 nodata=-9999"
        for name in names
    )


def write_grass_inputs(ground, in_cut, cloud_levels, spill, front):
    side = THEIS["side"]
    edge = numpy.ones((side, side))
    edge[[0, -1], :] = edge[:, [0, -1]] = 2
    pumped = numpy.zeros((side, side))
    pumped[side // 2, side // 2] = -THEIS["pumped"] / DAY
    write("theis-status", [edge], THEIS["cell"])
    write("theis-well", [pumped], THEIS["cell"])
    # the steps in time that terrano takes
    first = THEIS["days"] * 0.15 / (1.15**50 - 1)
    steps = " ".join(repr(first * 1.15**index * DAY) for index in range(50))
    grass_script("theis", ["theis-top", "theis-status", "theis-well"], f"""
r.mapcalc --quiet expression="zero = 0.0"
r.mapcalc --quiet expression="head = 50.0"
r.mapcalc --quiet expression="conductivity = {THEIS['transmissivity'] / 20 / DAY!r}"
r.mapcalc --quiet expression="storage = {THEIS['storage']!r}"
export GRASS_OVERWRITE=1
for step in {steps}; do
  r.gwflow --quiet {SOLVED} type=confined top=theis_top bottom=zero phead=head status=theis_status hc_x=conductivity \\
    hc_y=conductivity q=theis_well s=storage recharge=zero output=after dtime=$step
  g.copy --quiet raster=after,head
done
{exported("after").replace("after.tif", "grass-theis.tif")}""")

    write("cut-ground", [ground], 30.0)
    write("cut-cover", [confined_top(ground)], 30.0)
    write("cut-status", [numpy.where(in_cut, 2.0, 1.0)], 30.0)
    write("cut-head", [numpy.where(in_cut, ground - 1.0, ground)], 30.0)
    pumped = numpy.zeros_like(ground)
    pumped[CUT_WELL] = -CUT_PUMPED / DAY
    write("cut-well", [pumped], 30.0)
    common = "phead=cut_head status=cut_status hc_x=conductivity hc_y=conductivity q=cut_well s=storage recharge=recharge"
    grass_script("cut", ["cut-ground", "cut-cover", "cut-status", "cut-head", "cut-well"], f"""
r.mapcalc --quiet expression="bottom = {CUT['bottom']!r}"
r.mapcalc --quiet expression="conductivity = {CUT_FLOW['conductivity'] / DAY!r}"
r.mapcalc --quiet expression="recharge = {CUT_FLOW['recharge'] / YEAR / DAY!r}"
r.mapcalc --quiet expression="storage = 0.0001"
r.mapcalc --quiet expression="leak = 0.01"
r.gwflow {SOLVED} type=confined top=cut_cover bottom=bottom {common} output=grass_confined dtime=1000000000000000
r.gwflow {SOLVED} type=unconfined top=cut_ground bottom=bottom {common} drain_bed=cut_ground drain_leak=leak \\
  output=grass_unconfined dtime=1000000000000000
{exported("grass_confined", "grass_unconfined")}""")

    write("cloud-head", [numpy.nan_to_num(cloud_levels, nan=50.0)], CLOUD["cell"])
    write("cloud-status", [numpy.where(numpy.isnan(cloud_levels), 1.0, 2.0)], CLOUD["cell"])
    # status 3 lets the pollutant out
    write("cloud-spill-status", [numpy.where(numpy.isnan(cloud_levels), 1.0, 3.0)], CLOUD["cell"])
    write("cloud-front-status", [numpy.where(front, 2.0, numpy.where(numpy.isnan(cloud_levels), 1.0, 3.0))], CLOUD["cell"])
    write("cloud-spill", [numpy.where(spill, 1.0, 0.0)], CLOUD["cell"])
    write("cloud-front", [numpy.where(front, 0.1, 0.0)], CLOUD["cell"])
    names = ["cloud-top", "cloud-head", "cloud-status", "cloud-spill-status", "cloud-front-status", "cloud-spill", "cloud-front"]
    grass_script("cloud", names, f"""{UNIFORM_FLOW.format(case="cloud", steady="cloud_status")}
for name in spill front; do
  g.copy --quiet raster=cloud_$name,content_$name
  for step in $(seq 60); do
    {TRANSPORT.format(case="cloud")} c=content_$name status=cloud_${{name}}_status output=after_$name
    g.copy --quiet raster=after_$name,content_$name
  done
done
{exported("after_spill", "after_front")}""")


UNIFORM_FLOW = f"""
r.mapcalc --quiet expression="zero = 0.0"
r.mapcalc --quiet expression="one = 1.0"
r.mapcalc --quiet expression="conductivity = {25.0 / DAY!r}"
r.mapcalc --quiet expression="porosity = {CLOUD['porosity']!r}"
r.mapcalc --quiet expression="diffusion = 0.000000000001"
r.gwflow --quiet {SOLVED} type=confined top={{case}}_top bottom=zero phead={{case}}_head status={{steady}} hc_x=conductivity \\
  hc_y=conductivity q=zero s=zero recharge=zero output=head dtime=1000000000000
export GRASS_OVERWRITE=1"""
TRANSPORT = f"""r.solute.transport --quiet solver=bicgstab maxit=10000 error=0.000000000001 top={{case}}_top bottom=zero phead=head \\
    hc_x=conductivity hc_y=conductivity rd=one cs=zero q=zero nf=porosity diff_x=diffusion diff_y=diffusion \\
    al={CLOUD['along']} at={CLOUD['across']} stab=exp dtime={CLOUD['days'] / 60 * DAY!r}"""


def write_oblique_grass_inputs(levels, spill):
    write("oblique-head", [numpy.nan_to_num(levels, nan=70.0)], CLOUD["cell"])
    write("oblique-status", [numpy.where(numpy.isnan(levels), 1.0, 2.0)], CLOUD["cell"])
    write("oblique-spill-status", [numpy.where(numpy.isnan(levels), 1.0, 3.0)], CLOUD["cell"])
    write("oblique-spill", [numpy.where(spill, 1.0, 0.0)], CLOUD["cell"])
    names = [f"oblique-{name}" for name in ("top", "head", "status", "spill-status", "spill")]
    grass_script("oblique", names, f"""{UNIFORM_FLOW.format(case="oblique", steady="oblique_status")}
g.copy --quiet raster=oblique_spill,content
for step in $(seq 60); do
  {TRANSPORT.format(case="oblique")} c=content status=oblique_spill_status output=after_oblique
  g.copy --quiet raster=after_oblique,content
done
{exported("after_oblique")}""")


passed = True


def result(name, text, is_right):
    global passed
    passed &= bool(is_right)
    print(f"RESULT {name}: {text} {'PASS' if is_right else 'FAIL'}")


def well_function(u):
    total, term = -0.5772156649015329 - math.log(u), -1.0
    for n in range(1, 80):
        term *= -u / n
        total += term / n
    return total


def flow_between(level, bottom, conductivity, top=None, mean=lambda one, other: 0.5 * (one + other)):
    """what each cell gives to its neighbours, by the mean depth of the two times their difference"""
    filled = (level if top is None else top) - bottom
    given = numpy.zeros_like(level)
    for axis in (0, 1):
        ahead = [slice(None), slice(None)]
        behind = [slice(None), slice(None)]
        ahead[axis], behind[axis] = slice(1, None), slice(None, -1)
        ahead, behind = tuple(ahead), tuple(behind)
        flow = conductivity * mean(filled[ahead], filled[behind]) * (level[behind] - level[ahead])
        given[behind] += flow
        given[ahead] -= flow
    return given


def compare():
    level = read("dupuit")
    along = numpy.arange(DUPUIT["shape"][1]) * DUPUIT["cell"]
    length = along[-1]
    west, east = DUPUIT["west"], DUPUIT["east"]
    exact = numpy.sqrt(
        west**2 - (west**2 - east**2) * along / length + DUPUIT["recharge"] / DUPUIT["conductivity"] * along * (length - along)
    )
    worst = numpy.abs(level - exact).max()
    result("dupuit between two rivers", f"levels from {level.min():.1f} to {level.max():.1f} m, at most {1000 * worst:.4f} mm off", worst < 0.001)

    side, cell = THEIS["side"], THEIS["cell"]
    rows, columns = numpy.indices((side, side)) - side // 2
    distance = numpy.hypot(rows, columns) * cell
    strength = THEIS["pumped"] / (4 * math.pi * THEIS["transmissivity"])
    ring = (distance >= 50) & (distance < 1000)
    exact = numpy.full((side, side), numpy.nan)
    for metres in numpy.unique(distance[ring]):
        u = metres**2 * THEIS["storage"] / (4 * THEIS["transmissivity"] * THEIS["days"])
        exact[distance == metres] = strength * well_function(u)
    judged = ring & (exact > 0.05)
    ours, grass = read("theis", 2), 50.0 - read("grass-theis")
    off = 100 * numpy.abs(ours / exact - 1)[judged].max()
    grass_off = 100 * numpy.abs(grass / exact - 1)[judged].max()
    result("theis, a pumped well", f"{judged.sum()} cells from 50 to {distance[judged].max():.0f} m, at most {off:.2f}% off, r.gwflow with the same 50 steps {grass_off:.2f}%", off < 3)
    apart = numpy.abs(ours - grass)[ring].max()
    result("theis against r.gwflow", f"at most {1000 * apart:.3f} mm apart, on a fall of up to {ours.max():.2f} m", apart < 0.001)

    terrain, is_river = read("dem"), rivers()
    level = read("whole")
    thickness = WHOLE["thickness"]
    wet = level - (terrain - thickness)
    springs = (level >= terrain) & ~is_river
    print(f"the whole area: {level.size} cells, {is_river.sum()} in rivers, {springs.sum()} with water at the ground, {(wet < 0.01).sum()} dry")

    ground = terrain[CUT["rows"], CUT["columns"]]
    in_cut = is_river[CUT["rows"], CUT["columns"]]
    bottom = numpy.full_like(ground, CUT["bottom"])
    unconfined = read("cut-unconfined")
    springs = (unconfined >= ground) & ~in_cut
    given = flow_between(unconfined, bottom, CUT_FLOW["conductivity"])
    seeped = numpy.full_like(ground, CUT_FLOW["recharge"] / YEAR * 900)
    seeped[CUT_WELL] -= CUT_PUMPED
    seeped[in_cut] = 0
    # what a cell gives less than it gets comes out in a spring or a river
    rest = seeped - given
    ordinary = ~springs & ~in_cut
    unaccounted = numpy.abs(rest[ordinary]).sum() / seeped[seeped > 0].sum()
    rivers_get, rivers_give = rest[in_cut & (rest > 0)].sum(), -rest[in_cut & (rest < 0)].sum()
    into, out = seeped[seeped > 0].sum() + rivers_give, rivers_get + rest[springs].sum() + CUT_PUMPED
    print(f"the cut in m3 a day: {seeped[seeped > 0].sum():.1f} seep in, {rivers_give:.1f} from rivers, {rivers_get:.1f} to rivers, {rest[springs].sum():.1f} at the ground in {springs.sum()} cells, {CUT_PUMPED:.1f} pumped, {into:.3f} in and {out:.3f} out")
    result("mass balance of the cut", f"{100 * unaccounted:.6f}% of the water that seeps in is not accounted for", unaccounted < 0.001)

    grass = read("grass-confined")
    ours = read("cut-confined")
    apart = numpy.abs(ours - grass)
    result("confined against r.gwflow", f"levels from {ours.min():.0f} to {ours.max():.0f} m, at most {1000 * apart.max():.3f} mm apart", apart.max() < 0.01)
    means = {"harmonic": lambda one, other: 2 * one * other / (one + other), "arithmetic": lambda one, other: 0.5 * (one + other)}
    for name, mean in means.items():
        shares = [
            numpy.abs(seeped - flow_between(level, bottom, CUT_FLOW["conductivity"], confined_top(ground), mean))[~in_cut].sum() / seeped[seeped > 0].sum()
            for level in (ours, grass)
        ]
        print(f"the confined balance with the {name} mean of the thickness: {100 * shares[0]:.5f}% not accounted for in ours, {100 * shares[1]:.5f}% in r.gwflow's")
    worst = numpy.unravel_index(apart.argmax(), apart.shape)
    print(f"furthest apart in row {worst[0]} and column {worst[1]}: ours {ours[worst]:.4f} and r.gwflow {grass[worst]:.4f}, median {1000 * numpy.median(apart):.4f} mm")
    grass = read("grass-unconfined")
    apart = numpy.abs(unconfined - grass)
    share = (apart < 0.5).mean()
    result("unconfined against r.gwflow", f"{100 * share:.2f}% of the cells within 0.5 m, median {numpy.median(apart):.4f} m, at most {apart.max():.3f} m apart", share >= 0.99)
    given = flow_between(grass, bottom, CUT_FLOW["conductivity"])
    of_grass = numpy.abs(seeped - given)[~in_cut & (grass < ground)].sum() / seeped[seeped > 0].sum()
    print(f"the same balance for the level of r.gwflow: {100 * of_grass:.4f}% not accounted for")

    front, grass = read("front"), read("after-front") * 1000
    row = CLOUD["shape"][0] // 2
    away = (numpy.arange(CLOUD["shape"][1]) - 1) * CLOUD["cell"]
    days = FRONT_DAYS
    spread = 2 * math.sqrt(CLOUD["along"] * days)
    exact = numpy.array([
        50 * (math.erfc((x - days) / spread) + math.exp(min(x / CLOUD["along"], 700)) * math.erfc((x + days) / spread)) for x in away
    ])
    judged = (away >= 0) & (away < 1500)
    off, grass_off = numpy.abs(front[row] - exact)[judged].max(), numpy.abs(grass[row] - exact)[judged].max()
    result("ogata and banks, a lasting source", f"at most {off:.3f}% of the source off, r.solute.transport {grass_off:.2f}%", off < 2)

    cloud, grass = read("cloud"), read("after-spill") * 1000
    rows, columns = numpy.indices(CLOUD["shape"])
    east = (columns - CLOUD["spill"][1]) * CLOUD["cell"]
    south = (rows - CLOUD["spill"][0]) * CLOUD["cell"]
    days, along, across = CLOUD["days"], CLOUD["along"], CLOUD["across"]
    exact = 1000 * CLOUD["cell"] ** 2 / (4 * math.pi * days * math.sqrt(along * across))
    exact = exact * numpy.exp(-((east - days) ** 2) / (4 * along * days) - south**2 / (4 * across * days))
    free = numpy.isfinite(cloud)
    off, grass_off = (numpy.abs(values - exact)[free].max() / exact.max() for values in (cloud, grass))
    result("a spill in a uniform flow", f"highest {numpy.nanmax(cloud):.3f} and exact {exact.max():.3f} mg/l, at most {100 * off:.2f}% of it off, r.solute.transport highest {numpy.nanmax(grass):.3f} and {100 * grass_off:.1f}% off", off < 0.05)
    centres = [(values[free] * east[free]).sum() / values[free].sum() for values in (cloud, grass)]
    widths = [math.sqrt((values[free] * (east[free] - centre) ** 2).sum() / values[free].sum()) for values, centre in zip((cloud, grass), centres)]
    kept = [100 * values[free].sum() / 1000 for values in (cloud, grass)]
    compare_oblique()
    compare_level_ground()
    compare_raster_ops()
    result("the cloud against r.solute.transport", f"centres at {centres[0]:.1f} and {centres[1]:.1f} m, widths {widths[0]:.1f} and {widths[1]:.1f} m, exact {days:.0f} and {math.sqrt(2 * along * days):.1f}, {kept[0]:.4f}% and {kept[1]:.4f}% of the pollutant left", abs(centres[0] - centres[1]) < 20)


def compare_oblique():
    days, cell = CLOUD["days"], CLOUD["cell"]
    rows, columns = numpy.indices(OBLIQUE["shape"])
    east, south = (columns - OBLIQUE["spill"][1]) * cell, (rows - OBLIQUE["spill"][0]) * cell
    way, aside = (east + south) / math.sqrt(2), (south - east) / math.sqrt(2)
    exact_widths = [math.sqrt(2 * CLOUD[name] * days) for name in ("along", "across")]
    highest = 1000 * cell**2 / (2 * math.pi * exact_widths[0] * exact_widths[1])

    def measured(values):
        values = numpy.nan_to_num(values)
        mean = lambda of: (values * of).sum() / values.sum()
        centre = mean(way)
        return centre, math.sqrt(mean((way - centre) ** 2)), math.sqrt(mean(aside**2)), values.max()

    ours, grass = measured(read("oblique")), measured(read("after-oblique") * 1000)
    texts = [f"centre {centre:.1f} m, widths {along:.1f} and {across:.1f} m, highest {top:.3f} mg/l" for centre, along, across, top in (ours, grass)]
    is_right = abs(ours[0] - days) < cell and abs(ours[1] / exact_widths[0] - 1) < 0.03 and abs(ours[2] / exact_widths[1] - 1) < 0.2 and -0.2 < ours[3] / highest - 1 < 0.03
    result("a spill at 45 degrees to the cells", f"{texts[0]}, r.solute.transport {texts[1]}, exact {days:.0f} m, {exact_widths[0]:.1f} and {exact_widths[1]:.1f} m, {highest:.3f} mg/l", is_right)


def compare_level_ground():
    level = read("level")
    ground, bottom = LEVEL["ground"], LEVEL["ground"] - LEVEL["thickness"]
    rows = numpy.indices(level.shape)[0]
    away = numpy.abs(rows - LEVEL["cells"] // 2) * LEVEL["cell"]
    steepness = LEVEL["recharge_mm"] / 1000 / YEAR / LEVEL["conductivity"]
    river = LEVEL["river"] - bottom
    # from there on the ground is full and all rain comes out where it falls
    full_from = math.sqrt((LEVEL["thickness"] ** 2 - river**2) / steepness)
    along = numpy.minimum(away, full_from)
    exact = bottom + numpy.sqrt(river**2 + steepness * along * (2 * full_from - along))
    worst = numpy.abs(level - exact).max()
    full = 100 * (level >= ground).mean()
    result("wide level ground", f"{level.size} cells, {full:.1f}% full, at most {1000 * worst:.3f} mm off", worst < 0.001)


def compare_raster_ops():
    too_coarse, under_a_river = "do not use this result to call a well clean", "lets nothing pass under a river"
    reports = {}
    for name in ("spill-30", "spill-5", "open", "blocked"):
        with open(f"{work}/{name}-report.json") as file:
            report = json.load(file)
        reports[name] = {row["name"]: row["value"] for row in report["values"]}, " ".join(report["notes"])

    # the spill is a square, so the exact cloud is a product of two differences of the error function, turned by 45 degrees
    days, side = COARSE["days"], COARSE["cell"]
    points = (numpy.arange(200) + 0.5) / 200 * side - side / 2
    east, south = numpy.meshgrid(points, points)
    way, aside = (east + south) / math.sqrt(2), (south - east) / math.sqrt(2)
    along, across = (4 * CLOUD[name] * days for name in ("along", "across"))
    of_a_point = numpy.exp(-(way**2) / along - aside**2 / across) / (math.pi * math.sqrt(along * across))
    exact = 100 * of_a_point.mean() * side**2
    for name, is_coarse in (("spill-30", True), ("spill-5", False)):
        values, notes = reports[name]
        share = values["Highest concentration"] / exact
        is_right = (share < 2 / 3 if is_coarse else abs(share - 1) < 0.1) and (too_coarse in notes) == is_coarse
        result(f"{name} m cells and a dispersivity of 10 m", f"highest {100 * share:.1f}% of the exact {exact:.3f} mg/l, {'with' if too_coarse in notes else 'without'} the note on large cells", is_right)

    at_the_well = [reports[name][0]["Concentration at well 1"] for name in ("open", "blocked")]
    has_note = [under_a_river in reports[name][1] for name in ("open", "blocked")]
    reached = reports["blocked"][0]["Reached rivers and lakes"]
    is_right = at_the_well[0] > 0.1 and at_the_well[1] == 0 and has_note[1] and has_note[0] == ("Reached rivers and lakes" in reports["open"][0])
    result("a river before a well", f"{at_the_well[0]:.3f} mg/l at the well without the river and {at_the_well[1]:.3f} with it, {reached:.0f} kg reached rivers, {'with' if has_note[1] else 'without'} the note on rivers", is_right)


if step == "inputs":
    write_inputs()
else:
    compare()
    print("PROOF PASS" if passed else "PROOF FAIL")
    sys.exit(0 if passed else 1)
