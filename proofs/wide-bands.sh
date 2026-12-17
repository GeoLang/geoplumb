#!/usr/bin/env bash
# usage: GEOPLUMB_BIN=<geoplumb> proofs/wide-bands.sh
# writes rasters of two random bands in Int64, UInt64, CInt16, CInt32, CFloat32 and CFloat64 with gdal 3.13.3, 1100 by
# 1032 cells holding the type's limits, values next to 2^53 and, for complex floats, -0, nan and infinite parts, and runs
# geoplumb on them. layouts: strips, odd tiles, bigtiff, band interleave and big-endian, with no codec, deflate, lzw,
# zstd, lzma, packbits and predictor 2, a nodata no f64 has, an internal and an external mask, missing blocks, rows from
# south to north, nodata in an .aux.xml, internal, external and COG driver overviews.
# thresholds, fixed before the first run, every comparison bit for bit and in gdal's type name:
# read: geoplumb run --format gtiff on the file's own grid equals gdal's read in every cell and band, with the same
# nodata, read through gdal's calls for the type, and the same per-dataset mask;
# window: --srcwin inside the file and reaching past its edge equals gdal_translate -srcwin;
# overview: --outsize 50%,50% of a file with overviews equals gdal's read of the overview;
# write: a cog, and gtiffs with each codec, predictor 2 and tiles, equal the source, and every overview of the cog equals
# gdal_translate -of COG -co OVERVIEW_RESAMPLING=NEAREST, which gdal takes by default for complex types;
# translate: --bands, --nodata with a value no f64 has, --nodata none and --dtype with the same type equal gdal_translate;
# vrt: a mosaic with a gap and overlapping files, each cell in the type of the files, equals the cells gdal reads from each
# file laid over the nodata, and gdal's read of the vrt where gdal does not read it through a double;
# envi in each interleave and byte order and hfa: geoplumb run equals gdal's read;
# netcdf and zarr: gdal reads every cell, type and nodata of an int64 and uint64 .nc and .zarr and a cfloat32 and cfloat64
# .zarr as in the source, and zarr-python the cells;
# info and pixel-info: gdal's type name and nodata, and the stored cell;
# refusals: every other output, op and option fails naming gdal's type and leaves no file
set -uo pipefail

geoplumb=${GEOPLUMB_BIN:?set GEOPLUMB_BIN to a geoplumb built with cargo build --release -p geoplumb-server --bin geoplumb}
command -v uv >/dev/null || { echo "INCONCLUSIVE: no uv to run zarr-python"; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

cat >"$work/wide.py" <<'EOF'
import sys
from pathlib import Path

import numpy
from osgeo import gdal, osr

gdal.UseExceptions()
osr.UseExceptions()
gdal.PushErrorHandler("CPLQuietErrorHandler")
COLUMNS, ROWS = 1100, 1032
KINDS = {
    "int64": (gdal.GDT_Int64, numpy.int64),
    "uint64": (gdal.GDT_UInt64, numpy.uint64),
    "cint16": (gdal.GDT_CInt16, numpy.int16),
    "cint32": (gdal.GDT_CInt32, numpy.int32),
    "cfloat32": (gdal.GDT_CFloat32, numpy.float32),
    "cfloat64": (gdal.GDT_CFloat64, numpy.float64),
}
# gdal's envi driver writes a 64 bit nodata past 2^53 as the double nearest to it
SMALL_NODATA = {kind: 9999 if kind == "uint64" else -9999 for kind in KINDS}
NODATA = {"int64": -(2**63) + 1, "uint64": 2**64 - 2, "cint16": -9999, "cint32": -9999, "cfloat32": -9999.5, "cfloat64": -9999.1}


def cells(kind, band):
    _, part = KINDS[kind]
    random = numpy.random.default_rng([band, *kind.encode()])
    shape = (ROWS, COLUMNS)
    if numpy.issubdtype(part, numpy.integer):
        limits = numpy.iinfo(part)
        special = numpy.array([limits.min, limits.max, 0, limits.max - 1], part)
        if limits.bits == 64:
            special = numpy.append(special, numpy.array([2**53 + 1, 2**53 - 1, 2**62 + 1], part))
        parts = [random.integers(limits.min, limits.max, shape, part, endpoint=True) for _ in range(2)]
    else:
        special = numpy.array([-0.0, numpy.nan, numpy.inf, -numpy.inf, numpy.finfo(part).max, numpy.finfo(part).tiny], part)
        parts = [(random.standard_normal(shape) * 1e6).astype(part) for _ in range(2)]
    for seed, values in enumerate(parts):
        at = numpy.random.default_rng(seed).integers(0, values.size, 4000)
        values.reshape(-1)[at] = numpy.resize(special, at.size)
    if not kind.startswith("c"):
        return parts[0]
    # numpy has no complex integers, and complex128 holds a pair of int32 exactly
    joined = numpy.empty(shape, numpy.complex64 if part == numpy.float32 else numpy.complex128)
    joined.real, joined.imag = parts
    return joined


def create(path, kind, size=(COLUMNS, ROWS), bands=2, options=(), driver="GTiff", geotransform=(500000, 10, 0, 5000000, 0, -10)):
    target = gdal.GetDriverByName(driver).Create(str(path), *size, bands, KINDS[kind][0], list(options))
    target.SetGeoTransform(geotransform)
    target.SetSpatialRef(osr.SpatialReference(epsg=32632))
    return target


def nodata_of(band):
    if band.DataType == gdal.GDT_Int64:
        return band.GetNoDataValueAsInt64()
    if band.DataType == gdal.GDT_UInt64:
        return band.GetNoDataValueAsUInt64()
    return band.GetNoDataValue()


def stored(band):
    # gdal's numpy type for CInt32 is complex64, which rounds its parts, so cells are compared as the bytes gdal reads
    sample_bytes = gdal.GetDataTypeSizeBytes(band.DataType)
    return numpy.frombuffer(band.ReadRaster(), numpy.uint8).reshape(band.YSize, band.XSize, sample_bytes)


def parts(band):
    part = next(part for data_type, part in KINDS.values() if data_type == band.DataType)
    return stored(band).copy().view(part)


def same(ours, theirs):
    return ours.DataType == theirs.DataType and numpy.array_equal(stored(ours), stored(theirs))
EOF
export PYTHONPATH=$work

python3 - "$work" <<'EOF' || { echo "FAIL: writing the sources"; exit 1; }
import sys
from pathlib import Path

from wide import *

work = Path(sys.argv[1])
tiled = ["TILED=YES", "BLOCKXSIZE=256", "BLOCKYSIZE=256"]
layouts = {
    "strips": [],
    "odd_tiles_deflate": ["TILED=YES", "BLOCKXSIZE=48", "BLOCKYSIZE=80", "COMPRESS=DEFLATE"],
    "bigtiff_lzw": [*tiled, "BIGTIFF=YES", "COMPRESS=LZW"],
    "band_zstd": [*tiled, "INTERLEAVE=BAND", "COMPRESS=ZSTD"],
    "band_strips_lzma": ["INTERLEAVE=BAND", "COMPRESS=LZMA"],
    "packbits": ["COMPRESS=PACKBITS"],
    "predictor2_deflate": ["COMPRESS=DEFLATE", "PREDICTOR=2"],
    "predictor2_band_lzw": [*tiled, "INTERLEAVE=BAND", "COMPRESS=LZW", "PREDICTOR=2"],
    "predictor2_zstd": [*tiled, "COMPRESS=ZSTD", "PREDICTOR=2"],
    "big_endian": ["ENDIANNESS=BIG"],
    "big_endian_deflate": ["ENDIANNESS=BIG", "COMPRESS=DEFLATE"],
    "big_endian_predictor2": [*tiled, "ENDIANNESS=BIG", "COMPRESS=LZW", "PREDICTOR=2"],
}
names = []


def holed(kind, band, nodata=NODATA):
    values = cells(kind, band)
    values[100:300, 200:700] = nodata[kind]
    return values


def written(name, kind, options=(), nodata=False, mask=False, rows=slice(None), source=cells, **create_options):
    path = work / f"{name}.tif"
    target = create(path, kind, options=options, **create_options)
    if nodata:
        target.GetRasterBand(1).SetNoDataValue(NODATA[kind])
    for band in (1, 2):
        target.GetRasterBand(band).WriteArray(source(kind, band)[rows])
    if mask:
        target.CreateMaskBand(gdal.GMF_PER_DATASET)
        opaque = numpy.full((ROWS, COLUMNS), 255, numpy.uint8)
        opaque[50:90, 10:900] = 0
        target.GetRasterBand(1).GetMaskBand().WriteArray(opaque)
    target = None
    names.append(name)
    return path


for kind in KINDS:
    for layout, options in layouts.items():
        # gdal refuses predictor 2 on 128 bit samples
        if kind != "cfloat64" or "predictor2" not in layout:
            written(f"{kind}_{layout}", kind, options)
    written(f"{kind}_nodata", kind, tiled, nodata=True, source=holed)
    written(f"{kind}_nodata_aux_xml", kind, ["PROFILE=BASELINE"], nodata=True, source=holed)
    written(f"{kind}_south_up", kind, geotransform=(500000, 10, 0, 4989680, 0, 10))
    with gdal.config_option("GDAL_TIFF_INTERNAL_MASK", "YES"):
        written(f"{kind}_mask", kind, [*tiled, "COMPRESS=DEFLATE"], mask=True)
    with gdal.config_option("GDAL_TIFF_INTERNAL_MASK", "NO"):
        written(f"{kind}_external_msk", kind, tiled, mask=True)
    for declared in (False, True):
        name = f"{kind}_sparse{'_nodata' if declared else ''}"
        target = create(work / f"{name}.tif", kind, options=[*tiled, "SPARSE_OK=TRUE"])
        if declared:
            target.GetRasterBand(1).SetNoDataValue(NODATA[kind])
        target.GetRasterBand(1).WriteArray(cells(kind, 1)[:256, :256], 256, 256)
        target = None
        names.append(name)
    for external in (False, True):
        name = f"{kind}_{'external_ovr' if external else 'overviews'}"
        path = written(name, kind, tiled)
        with gdal.OpenEx(str(path), gdal.OF_READONLY if external else gdal.OF_UPDATE) as target:
            target.BuildOverviews("NEAREST", [2, 4])
    gdal.Translate(str(work / f"{kind}_cog.tif"), str(work / f"{kind}_nodata.tif"), format="COG").Close()
    names.append(f"{kind}_cog")
    # two tiles that overlap by 40 columns and leave a gap below the second
    for tile, (column, rows) in enumerate(((0, 200), (260, 120))):
        for declared in (False, True):
            values = cells(kind, tile + 1)[:rows, :300]
            target = create(work / f"{kind}_tile{tile}{'_nodata' if declared else ''}.tif", kind, (300, rows), 1,
                            geotransform=(500000 + column * 10, 10, 0, 5000000, 0, -10))
            if declared:
                values[20:60, 10:200] = SMALL_NODATA[kind]
                target.GetRasterBand(1).SetNoDataValue(SMALL_NODATA[kind])
            target.GetRasterBand(1).WriteArray(values)
            target = None
    if kind not in ("cint16", "cint32"):
        for interleave in ("BSQ", "BIL", "BIP"):
            target = create(work / f"{kind}_{interleave.lower()}.img", kind, driver="ENVI", options=[f"INTERLEAVE={interleave}"])
            for band in (1, 2):
                target.GetRasterBand(band).SetNoDataValue(SMALL_NODATA[kind])
                target.GetRasterBand(band).WriteArray(holed(kind, band, SMALL_NODATA))
            target = None
        data = (work / f"{kind}_bsq.img").read_bytes()
        part = KINDS[kind][1]
        (work / f"{kind}_byteswapped.img").write_bytes(numpy.frombuffer(data, part).byteswap().tobytes())
        header = (work / f"{kind}_bsq.hdr").read_text().replace("byte order = 0", "byte order = 1")
        (work / f"{kind}_byteswapped.hdr").write_text(header)
    if kind in ("cfloat32", "cfloat64"):
        target = create(work / f"{kind}_hfa.img", kind, driver="HFA")
        for band in (1, 2):
            target.GetRasterBand(band).WriteArray(cells(kind, band))
        target = None
(work / "names.txt").write_text("\n".join(names) + "\n")
target = gdal.GetDriverByName("GTiff").Create(str(work / "cfloat16.tif"), 4, 4, 1, gdal.GDT_CFloat16)
target.SetGeoTransform((500000, 10, 0, 5000000, 0, -10))
target = None
EOF

kinds=(int64 uint64 cint16 cint32 cfloat32 cfloat64)
declare -A gdal_types=([int64]=Int64 [uint64]=UInt64 [cint16]=CInt16 [cint32]=CInt32 [cfloat32]=CFloat32 [cfloat64]=CFloat64)
declare -A dtypes=([int64]=i64 [uint64]=u64 [cint16]=ci16 [cint32]=ci32 [cfloat32]=cf32 [cfloat64]=cf64)
declare -A new_nodata=([int64]=9223372036854775806 [uint64]=18446744073709551615 [cint16]=-7 [cint32]=-7 [cfloat32]=0.1 [cfloat64]=nan)
mapfile -t names <"$work/names.txt"
failed=0
: >"$work/layers.toml"
layer() { printf '[[layer]]\nname = "%s"\nsource = { kind = "%s", path = "%s" }\n%s\n' "$1" "$2" "$3" "${4:-}" >>"$work/layers.toml"; }
run() {
  local layer=$1 out=$2
  shift 2
  "$geoplumb" run "$work/layers.toml" "$layer" "$@" -o "$work/$out" >"$work/run.log" 2>&1 \
    || { echo "FAIL: run $layer $*: $(grep -v "^$" "$work/run.log" | tail -n 1)"; failed=1; }
}
translate() { gdal_translate -q "$@" 2>"$work/gdal.log" || { echo "FAIL: gdal_translate $*"; cat "$work/gdal.log"; exit 1; }; }

for name in "${names[@]}"; do layer "$name" cog "$work/$name.tif"; done
for kind in "${kinds[@]}"; do
  for declared in "" _nodata; do
    tiles=("$work/${kind}_tile0$declared.tif" "$work/${kind}_tile1$declared.tif")
    "$geoplumb" build-vrt -o "$work/${kind}_ours$declared.vrt" "${tiles[@]}" >"$work/build.log" 2>&1 \
      || { echo "FAIL: build-vrt $kind: $(cat "$work/build.log")"; failed=1; }
    gdalbuildvrt -q "$work/${kind}_theirs$declared.vrt" "${tiles[@]}" 2>/dev/null || exit 1
    layer "${kind}_vrt_ours$declared" vrt "$work/${kind}_ours$declared.vrt"
    layer "${kind}_vrt_theirs$declared" vrt "$work/${kind}_theirs$declared.vrt"
  done
  for file in "$work/${kind}"_{bsq,bil,bip,byteswapped}.img; do
    [ -e "$file" ] && layer "$(basename "$file" .img)" envi "$file"
  done
  [ -e "$work/${kind}_hfa.img" ] && layer "${kind}_hfa" hfa "$work/${kind}_hfa.img"
  layer "${kind}_hillshade" cog "$work/${kind}_strips.tif" $'[[layer.op]]\nkind = "hillshade"\nazimuth = 315.0\naltitude = 45.0'
  layer "${kind}_bandmath" cog "$work/${kind}_strips.tif" $'[[layer.op]]\nkind = "bandmath"\nexpr = "b1 + 1"\nmin = 0.0\nmax = 1.0'
  layer "${kind}_cast" cog "$work/${kind}_strips.tif" $'[[layer.op]]\nkind = "cast"\ndtype = "f64"'
  layer "${kind}_reclassify" cog "$work/${kind}_strips.tif" $'gray = { min = 0.0, max = 1.0 }\n[[layer.op]]\nkind = "reclassify"\nclasses = [{ min = 0.0, max = 1.0, value = 1.0 }]'
done
printf '[[layer]]\nname = "cfloat16"\nsource = { kind = "cog", path = "%s" }\n' "$work/cfloat16.tif" >"$work/cfloat16.toml"
printf '[[layer]]\nname = "nodata"\nsource = { kind = "cog", path = "%s", nodata = 5.0 }\n' "$work/int64_strips.tif" >"$work/nodata.toml"

for name in "${names[@]}"; do
  run "$name" "$name.run.tif" --format gtiff
  "$geoplumb" info "$work/$name.tif" >"$work/$name.info" 2>&1
done
for kind in "${kinds[@]}"; do
  for suffix in vrt_ours vrt_theirs vrt_ours_nodata vrt_theirs_nodata bsq bil bip byteswapped hfa; do
    grep -q "\"${kind}_$suffix\"" "$work/layers.toml" && run "${kind}_$suffix" "${kind}_$suffix.run.tif" --format gtiff
  done
  base=${kind}_nodata
  run "$base" "$kind.inside.tif" --format gtiff --srcwin 37,61,700,513
  translate -srcwin 37 61 700 513 "$work/$base.tif" "$work/$kind.inside.gdal.tif"
  run "$base" "$kind.edge.tif" --format gtiff --srcwin -30,900,600,300
  translate -srcwin -30 900 600 300 "$work/$base.tif" "$work/$kind.edge.gdal.tif"
  run "${kind}_strips" "$kind.unmarked_edge.tif" --format gtiff --srcwin 900,-50,400,300
  translate -srcwin 900 -50 400 300 "$work/${kind}_strips.tif" "$work/$kind.unmarked_edge.gdal.tif"
  for overviews in overviews external_ovr cog; do
    run "${kind}_$overviews" "${kind}_$overviews.half.tif" --format gtiff --outsize 50%,50%
  done
  run "$base" "$kind.cog.tif"
  translate -of COG -co OVERVIEW_RESAMPLING=NEAREST "$work/$base.tif" "$work/$kind.cog.gdal.tif"
  run "${kind}_mask" "$kind.mask_cog.tif"
  for codec in deflate lzw zstd; do
    run "$base" "$kind.$codec.tif" --format gtiff --compress "$codec" --tiled
    [ "$kind" = cfloat64 ] || run "$base" "$kind.${codec}_2.tif" --format gtiff --compress "$codec" --predictor 2
  done
  run "$base" "$kind.bands.tif" --format gtiff --bands 2,1,2
  translate -b 2 -b 1 -b 2 "$work/$base.tif" "$work/$kind.bands.gdal.tif"
  run "$base" "$kind.new_nodata.tif" --format gtiff --nodata "${new_nodata[$kind]}"
  translate -a_nodata "${new_nodata[$kind]}" "$work/$base.tif" "$work/$kind.new_nodata.gdal.tif"
  run "$base" "$kind.no_nodata.tif" --format gtiff --nodata none
  translate -a_nodata none "$work/$base.tif" "$work/$kind.no_nodata.gdal.tif"
  run "$base" "$kind.same_dtype.tif" --format gtiff --dtype "${dtypes[$kind]}"
  translate -ot "${gdal_types[$kind]}" "$work/$base.tif" "$work/$kind.same_dtype.gdal.tif"
  case $kind in int64 | uint64) run "$base" "$kind.nc" ;; esac
  case $kind in int64 | uint64 | cfloat32 | cfloat64) run "$base" "$kind.zarr" ;; esac
  for cell in "0 0" "300 150" "1099 1031" "17 500"; do
    # shellcheck disable=SC2086
    "$geoplumb" pixel-info "$work/$base.tif" $cell | tr '\n' ' ' >>"$work/$kind.cells"
  done
done

python3 - "$work" "${names[@]}" <<'EOF' || failed=1
import json
import subprocess
import sys
from pathlib import Path

from wide import *

work = Path(sys.argv[1])
names = sys.argv[2:]
failures = []
comparisons = 0


def check(name, passed, found):
    global comparisons
    comparisons += 1
    print(f"RESULT {name}: {found} {'PASS' if passed else 'FAIL'}")
    if not passed:
        failures.append(name)


def opened(path):
    try:
        return gdal.Open(str(path))
    except RuntimeError:
        return None


def text(nodata):
    return "none" if nodata is None else str(int(nodata)) if nodata == int(nodata) else str(nodata)


def compare(name, ours_path, theirs, flipped=False, masks=True):
    ours = opened(ours_path)
    if ours is None:
        return check(name, False, "geoplumb wrote no file")
    problems = []
    if ours.RasterCount != theirs.RasterCount:
        return check(name, False, f"{ours.RasterCount} bands, gdal {theirs.RasterCount}")
    cells_compared = 0
    for index in range(1, theirs.RasterCount + 1):
        band, want = ours.GetRasterBand(index), theirs.GetRasterBand(index)
        if band.DataType != want.DataType:
            problems.append(f"band {index} is {gdal.GetDataTypeName(band.DataType)}, gdal {gdal.GetDataTypeName(want.DataType)}")
            continue
        values, wanted = stored(band), stored(want)
        wanted = wanted[::-1].copy() if flipped else wanted
        masked = numpy.zeros(wanted.shape[:2], bool)
        if masks and want.GetMaskFlags() == gdal.GMF_PER_DATASET:
            opacity = want.GetMaskBand().ReadAsArray()
            if not numpy.array_equal(band.GetMaskBand().ReadAsArray() != 0, opacity != 0):
                problems.append(f"band {index} has another mask")
            masked = opacity == 0
        elif band.GetMaskFlags() != want.GetMaskFlags():
            problems.append(f"band {index} has mask flags {band.GetMaskFlags()}, gdal {want.GetMaskFlags()}")
        if values.shape != wanted.shape:
            problems.append(f"{values.shape} cells, gdal {wanted.shape}")
            continue
        differing = (values != wanted).any(axis=-1) & ~masked
        cells_compared += int((~masked).sum())
        if differing.any():
            problems.append(f"band {index}: {int(differing.sum())} cells differ")
        if str(nodata_of(band)) != str(nodata_of(want)):
            problems.append(f"band {index} has nodata {nodata_of(band)}, gdal {nodata_of(want)}")
    check(name, not problems, "; ".join(problems) or f"{gdal.GetDataTypeName(theirs.GetRasterBand(1).DataType)}, {cells_compared} cells equal, nodata {nodata_of(theirs.GetRasterBand(1))}")


for name in names:
    compare(f"read {name}", work / f"{name}.run.tif", gdal.Open(str(work / f"{name}.tif")), flipped=name.endswith("south_up"))
    source = gdal.Open(str(work / f"{name}.tif"))
    band = source.GetRasterBand(1)
    wanted = {f"sample format: {gdal.GetDataTypeName(band.DataType)}", f"nodata: {text(nodata_of(band))}"}
    lines = set((work / f"{name}.info").read_text().splitlines())
    check(f"info {name}", wanted <= lines, ", ".join(sorted(wanted)))

for kind in KINDS:
    for window in ("inside", "edge", "unmarked_edge", "bands", "new_nodata", "no_nodata", "same_dtype"):
        compare(f"{'window' if 'e' == window[-1] and 'dtype' not in window else 'translate'} {kind} {window}",
                work / f"{kind}.{window}.tif", gdal.Open(str(work / f"{kind}.{window}.gdal.tif")))
    for overviews in ("overviews", "external_ovr", "cog"):
        source = gdal.Open(str(work / f"{kind}_{overviews}.tif"))
        half = opened(work / f"{kind}_{overviews}.half.tif")
        equal = half is not None and all(
            same(half.GetRasterBand(band), source.GetRasterBand(band).GetOverview(0)) for band in (1, 2))
        check(f"overview {kind}_{overviews}", equal, "the 550 x 516 overview gdal reads" if equal else "differs from gdal's overview")
    base = gdal.Open(str(work / f"{kind}_nodata.tif"))
    for output in ("cog", "deflate", "lzw", "zstd", *(() if kind == "cfloat64" else ("deflate_2", "lzw_2", "zstd_2"))):
        compare(f"write {kind} {output}", work / f"{kind}.{output}.tif", base)
    ours, theirs = gdal.Open(str(work / f"{kind}.cog.tif")), gdal.Open(str(work / f"{kind}.cog.gdal.tif"))
    levels = [band.GetOverviewCount() for band in (ours.GetRasterBand(1), theirs.GetRasterBand(1))]
    equal = all(same(ours.GetRasterBand(band).GetOverview(level), theirs.GetRasterBand(band).GetOverview(level))
                for band in (1, 2) for level in range(min(levels)))
    check(f"write {kind} cog overviews", equal and levels[0] == levels[1] and levels[0] > 0, f"{levels[0]} levels, gdal {levels[1]}, {'equal' if equal else 'not equal'}")
    compare(f"write {kind} masked cog", work / f"{kind}.mask_cog.tif", gdal.Open(str(work / f"{kind}_mask.tif")))

    for declared in ("", "_nodata"):
        part = KINDS[kind][1]
        nodata = SMALL_NODATA[kind] if declared else None
        mosaic = numpy.zeros((200, 560, 2 if kind.startswith("c") else 1), part)
        mosaic[:, :, 0] = nodata or 0
        ignoring_nodata = mosaic.copy()
        for tile, column in enumerate((0, 260)):
            source = gdal.Open(str(work / f"{kind}_tile{tile}{declared}.tif"))
            values = parts(source.GetRasterBand(1))
            rows = slice(0, values.shape[0]), slice(column, column + 300)
            ignoring_nodata[rows] = values
            keep = numpy.ones(values.shape[:2], bool) if nodata is None else values[:, :, 0] != nodata
            mosaic[rows][keep] = values[keep]
        for writer in ("ours", "theirs"):
            ours = opened(work / f"{kind}_vrt_{writer}{declared}.run.tif")
            equal = ours is not None and parts(ours.GetRasterBand(1)).tobytes() == mosaic.tobytes() and nodata_of(ours.GetRasterBand(1)) == nodata
            vrt = gdal.Open(str(work / f"{kind}_{writer}{declared}.vrt"))
            read_by_gdal = parts(vrt.GetRasterBand(1))
            if read_by_gdal.tobytes() == mosaic.tobytes():
                found, explained = "equal", True
            elif kind.startswith("c"):
                # gdal 3.13.3 lays the nodata cells of a complex ComplexSource over the files below it
                found, explained = "lays nodata cells over valid ones", read_by_gdal.tobytes() == ignoring_nodata.tobytes()
            else:
                # gdal 3.13.3 reads a ComplexSource of 64 bit integers through a double, and 2^64 comes out as 0
                through_double = mosaic.astype(numpy.float64)
                through_double[through_double == 2.0**64] = 0
                found = f"rounds {int((read_by_gdal != mosaic).sum())} cells to a double"
                explained = declared and numpy.allclose(read_by_gdal.astype(numpy.float64), through_double, rtol=1e-15, atol=0)
            check(f"vrt {kind} {writer}{declared}", equal and explained, f"{mosaic.shape[0] * mosaic.shape[1]} cells {'equal' if equal else 'differ'}, gdal's read of the vrt {found}")

    for suffix in ("bsq", "bil", "bip", "byteswapped", "hfa"):
        path = work / f"{kind}_{suffix}.img"
        if path.exists():
            source = gdal.Open(str(path))
            if suffix == "byteswapped" and not kind.startswith("c"):
                # gdal 3.13.3 writes data ignore value for 64 bit integers and reads it back only from the .aux.xml
                for band in (1, 2):
                    source.GetRasterBand(band).SetNoDataValue(SMALL_NODATA[kind])
            compare(f"read {kind} {'' if suffix == 'hfa' else 'envi '}{suffix}", work / f"{kind}_{suffix}.run.tif", source, masks=False)

    expected = []
    for column, row in ((0, 0), (300, 150), (1099, 1031), (17, 500)):
        for band in (1, 2):
            expected.append(parts(base.GetRasterBand(band))[row, column])
    printed = (work / f"{kind}.cells").read_text().split()

    def equal_cell(printed_cell, cell):
        if not kind.startswith("c"):
            return int(printed_cell) == int(cell[0])
        real, imaginary = printed_cell.removesuffix("i").rsplit("+", 1)
        return numpy.array_equal(numpy.array([real, imaginary], KINDS[kind][1]), cell)

    equal = len(printed) == len(expected) and all(map(equal_cell, printed, expected))
    check(f"pixel-info {kind}", equal, " ".join(printed))

    for suffix, read in (("nc", 'NETCDF:"{}"'), ("zarr", 'ZARR:"{}"')):
        path = work / f"{kind}.{suffix}"
        if not path.exists():
            continue
        # gdal opens a cdf-5 file only through its multidimensional api
        root = gdal.OpenEx(read.format(path), gdal.OF_MULTIDIM_RASTER).GetRootGroup()
        for index in (1, 2):
            array = root.OpenMDArray(f"Band{index}")
            data_type = array.GetDataType().GetNumericDataType()
            nodata = (array.GetNoDataValueAsInt64() if kind == "int64" else array.GetNoDataValueAsUInt64() if kind == "uint64"
                      else array.GetNoDataValueAsRaw())
            if kind.startswith("c"):
                nodata = complex(*numpy.frombuffer(nodata, KINDS[kind][1]))
            wanted = complex(KINDS[kind][1](NODATA[kind]), 0) if kind.startswith("c") else NODATA[kind]
            if (kind, suffix) == ("uint64", "zarr"):
                # gdal 3.13.3 reads a fill_value past the int64 range as the largest int64
                nodata = json.loads((path / f"Band{index}/zarr.json").read_text())["fill_value"]
            values = numpy.frombuffer(array.Read(), numpy.uint8).reshape(ROWS, COLUMNS, -1)
            equal = data_type == KINDS[kind][0] and numpy.array_equal(values, stored(base.GetRasterBand(index))) and nodata == wanted
            check(f"write {kind} {suffix} band {index}", equal, f"{gdal.GetDataTypeName(data_type)}, {ROWS * COLUMNS} cells {'equal' if equal else 'or the nodata differ'}, nodata {nodata}")
        if suffix == "nc":
            found = subprocess.run(["ncdump", "-k", str(path)], capture_output=True, text=True).stdout.strip()
            check(f"write {kind} nc is cdf-5", found == "cdf5", found)
print(f"{comparisons - len(failures)} of {comparisons} comparisons pass")
sys.exit(3 if failures else 0)
EOF

for kind in int64 uint64 cfloat32 cfloat64; do
  python3 - "$work" "$kind" <<'EOF' || failed=1
import sys
from pathlib import Path

from wide import *

work, kind = Path(sys.argv[1]), sys.argv[2]
source = gdal.Open(str(work / f"{kind}_nodata.tif"))
for band in (1, 2):
    numpy.save(work / f"{kind}_{band}.npy", source.GetRasterBand(band).ReadAsArray())
EOF
done
env -u PYTHONPATH uv run --no-project --quiet --with zarr python - "$work" <<'EOF' || failed=1
import sys
from pathlib import Path

import numpy
import zarr

work = Path(sys.argv[1])
failed = False
for kind in ("int64", "uint64", "cfloat32", "cfloat64"):
    for band in (1, 2):
        wanted = numpy.load(work / f"{kind}_{band}.npy")
        cells = zarr.open_group(str(work / f"{kind}.zarr"), mode="r")[f"Band{band}"][:]
        equal = cells.dtype == wanted.dtype and cells.tobytes() == wanted.tobytes()
        failed |= not equal
        print(f"RESULT zarr-python {kind} band {band}: {cells.dtype}, {cells.size} cells {'equal PASS' if equal else 'differ FAIL'}")
sys.exit(3 if failed else 0)
EOF

# refused <name> <text of the error> <layers.toml> <layer> <output> <option>...
refused() {
  local name=$1 text=$2 layers=$3 layer=$4 out=$work/$5
  shift 5
  if "$geoplumb" run "$layers" "$layer" "$@" -o "$out" >"$work/refused.log" 2>&1 || [ -e "$out" ] \
    || ! grep -q "$text" "$work/refused.log" || grep -q panicked "$work/refused.log"; then
    echo "FAIL: $name: $(tail -n 1 "$work/refused.log")"
    failed=1
  else
    echo "RESULT refused $name: $(tail -n 1 "$work/refused.log") PASS"
  fi
}
for kind in "${kinds[@]}"; do
  type=${gdal_types[$kind]} base=${kind}_strips
  for op in hillshade bandmath cast reclassify; do
    refused "$kind $op" "$type" "$work/layers.toml" "${kind}_$op" refused.tif
  done
  refused "$kind --crs" "$type" "$work/layers.toml" "$base" refused.tif --crs EPSG:4326 --bbox 9.0,45.1,9.1,45.15 --resolution 0.001
  refused "$kind --scale" "$type" "$work/layers.toml" "$base" refused.tif --scale=0,1
  refused "$kind --dtype f64" "$type" "$work/layers.toml" "$base" refused.tif --dtype f64
  refused "$kind --outsize between levels" "$type" "$work/layers.toml" "$base" refused.tif --outsize 825,774
  for format in png jpg; do
    refused "$kind .$format" "$type" "$work/layers.toml" "$base" "refused.$format"
  done
  case $kind in c*) refused "$kind .nc" "$type" "$work/layers.toml" "$base" refused.nc ;; esac
  case $kind in cint*) refused "$kind .zarr" "$type" "$work/layers.toml" "$base" refused.zarr ;; esac
  if "$geoplumb" pyramid "$work/layers.toml" "$base" --bbox 9.0,45.1,9.1,45.15 --min-zoom 10 --max-zoom 10 -o "$work/refused_tiles" >"$work/refused.log" 2>&1 \
    || ! grep -q "$type" "$work/refused.log"; then
    echo "FAIL: $kind pyramid: $(tail -n 1 "$work/refused.log")"
    failed=1
  else
    echo "RESULT refused $kind pyramid: $(tail -n 1 "$work/refused.log") PASS"
  fi
done
refused "cfloat16" CFloat16 "$work/cfloat16.toml" cfloat16 refused.tif
refused "int64 layer nodata" Int64 "$work/nodata.toml" nodata refused.tif

[ "$failed" -eq 0 ] && { echo "PROOF PASS"; exit 0; }
echo "PROOF FAIL: see the FAIL lines above"
exit 1
