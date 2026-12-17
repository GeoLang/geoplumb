#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> proofs/cf-calendars.sh
# the time axis of the netcdf and zarr sources on the cf calendars noleap, 365_day, 360_day, julian, all_leap and
# 366_day. xarray writes daily files with cftime dates around the end of february and the end of the year in 1900, 2000
# and 2001, every cell of a step with a value of its own, and one 360_day file has a reference date of february 30.
# gdal gives a step's raw time value and its cells, and cftime gives the step's date: julian dates change to the
# gregorian date of the same instant by cftime's change_calendar, dates of the other calendars keep year, month and day,
# and a date the gregorian calendar has not is on no day. a case passes when `geoplumb run` on every gregorian day
# around the steps equals gdal's cells of the step with that date, or is nodata on a day with no step
set -uo pipefail

geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
command -v uv >/dev/null || { echo "INCONCLUSIVE: uv runs xarray and cftime to write the files"; exit 1; }

uv run -q --no-project --python 3.13 --with xarray==2026.9.0 --with cftime==1.6.6.1 --with netCDF4==1.7.5.1.post1 \
  --with zarr==3.4.2 python -I - "$work" <<'PYTHON' || exit 2
import datetime
import sys
from pathlib import Path

import cftime
import numpy
import xarray

work = Path(sys.argv[1])
WINDOWS = [("1900-02-25", 12), ("1900-12-24", 14), ("2000-02-25", 12), ("2000-12-24", 14), ("2001-02-25", 12), ("2001-12-24", 14)]
CASES = [
    ("noleap", "noleap", "days since 1850-01-01"),
    ("365_day", "365_day", "hours since 1850-1-1 0:0:0"),
    ("360_day", "360_day", "days since 1850-01-01"),
    ("360_day-from-february-30", "360_day", "minutes since 1899-02-30 06:30:00"),
    ("julian", "julian", "days since 1850-01-01"),
    ("all_leap", "all_leap", "days since 1850-01-01"),
    ("366_day", "366_day", "seconds since 1899-02-29 00:00:00"),
]


def gregorian_day(date, calendar):
    if calendar == "julian":
        date = date.change_calendar("proleptic_gregorian")
    try:
        return datetime.date(date.year, date.month, date.day)
    except ValueError:
        return None


layers, expected = [], []
for name, calendar, units in CASES:
    dates = []
    for start, count in WINDOWS:
        dates += list(xarray.date_range(start + " 12:00", periods=count, freq="D", calendar=calendar, use_cftime=True))
    cells = numpy.arange(len(dates) * 16, dtype="f8").reshape(len(dates), 4, 4)
    data = xarray.Dataset(
        {"t2m": (("time", "lat", "lon"), cells)},
        coords={
            "time": dates,
            "lat": ("lat", [3.5, 2.5, 1.5, 0.5], {"units": "degrees_north"}),
            "lon": ("lon", [0.5, 1.5, 2.5, 3.5], {"units": "degrees_east"}),
        },
    )
    encoding = {"time": {"units": units, "calendar": calendar, "dtype": "f8"}}
    data.to_netcdf(work / f"{name}.nc", encoding=encoding, engine="netcdf4")
    data.to_zarr(work / f"{name}.zarr", encoding=encoding, zarr_format=3, consolidated=False)
    for kind, suffix, key in (("netcdf", "nc", "variable"), ("zarr", "zarr", "array")):
        layers.append(
            f'[[layer]]\nname = "{name}-{kind}"\nsource = {{ kind = "{kind}", path = "{work}/{name}.{suffix}", {key} = "t2m", '
            'datetime = "1900-01-01T00:00:00Z/2003-01-01T00:00:00Z" }\n'
        )
    raw = cftime.date2num(dates, units, calendar)
    assert [str(date) for date in cftime.num2date(raw, units, calendar)] == [str(date) for date in dates]
    steps = {}
    undated = []
    for date, value in zip(dates, raw):
        day = gregorian_day(date, calendar)
        if day is None:
            undated.append(str(date)[:10])
        else:
            assert day not in steps
            steps[day] = float(value)
    print(f"{name}: {len(dates)} steps, not in the gregorian calendar: {', '.join(undated) or 'none'}")
    days = sorted({day + datetime.timedelta(shift) for day in steps for shift in (-2, -1, 0, 1, 2)})
    expected += [f"{name}|{day}|{day + datetime.timedelta(1)}|{steps.get(day, '-')}" for day in days]
(work / "layers.toml").write_text("\n".join(layers))
(work / "expected.txt").write_text("\n".join(expected) + "\n")
PYTHON

while IFS='|' read -r name day next _; do
  for kind in netcdf zarr; do
    "$geoplumb" run "$work/layers.toml" "$name-$kind" --t "${day}T00:00:00Z/${next}T00:00:00Z" --format gtiff \
      -o "$work/$name-$kind-$day.tif" || { echo "FAIL: geoplumb run $name-$kind on $day"; exit 1; }
  done
done <"$work/expected.txt"

python3 -I - "$work" <<'PYTHON'
import sys
from collections import defaultdict
from pathlib import Path

import numpy
from osgeo import gdal

gdal.UseExceptions()
work = Path(sys.argv[1])
days = defaultdict(list)
for line in (work / "expected.txt").read_text().splitlines():
    name, day, _, raw = line.split("|")
    days[name].append((day, None if raw == "-" else float(raw)))
failures = 0
for name, wanted in days.items():
    by_kind = {}
    dataset = gdal.Open(f'NETCDF:"{work}/{name}.nc":t2m')
    by_kind["netcdf"] = {
        float(band.GetMetadataItem("NETCDF_DIM_time")): band.ReadAsArray()
        for band in map(dataset.GetRasterBand, range(1, dataset.RasterCount + 1))
    }
    group = gdal.OpenEx(str(work / f"{name}.zarr"), gdal.OF_MULTIDIM_RASTER).GetRootGroup()
    times, cells = group.OpenMDArray("time").ReadAsArray(), group.OpenMDArray("t2m").ReadAsArray()
    by_kind["zarr"] = {float(time): step for time, step in zip(times, cells)}
    for kind, steps in by_kind.items():
        wrong = []
        for day, raw in wanted:
            raster = gdal.Open(str(work / f"{name}-{kind}-{day}.tif"))
            ours = raster.GetRasterBand(1).ReadAsArray()
            same = numpy.isnan(ours).all() if raw is None else (ours == steps[raw]).all()
            if not same:
                wrong.append(f"{day} reads {ours[0, 0]}, gdal has {'no step' if raw is None else steps[raw][0, 0]}")
        failures += bool(wrong)
        dated = sum(raw is not None for _, raw in wanted)
        verdict = "FAIL " + "; ".join(wrong[:5]) if wrong else f"PASS {dated} days equal gdal's step, {len(wanted) - dated} days without a step are nodata"
        print(f"RESULT {name} {kind}: {verdict}")
print("PROOF FAIL" if failures else "PROOF PASS")
sys.exit(1 if failures else 0)
PYTHON
