# RPC orthorectification

A checked box is built and in `DESIGN.md`, an unchecked one is not. The
plan reads a satellite image that has RPC coefficients and no map grid,
and serves it on a north-up map grid over a DEM, as
`gdalwarp -rpc -to RPC_DEM=<dem>` does. It is the RPC part of gap plan
13.7. Rotated geotransforms, GCP polynomials and thin plate splines stay
in 13.7.

## Layer file

```toml
[[layer]]
name = "glo30"
source = { kind = "cog", path = "Copernicus_DSM_COG_10_N46_00_E007_00_DEM.tif" }

[[layer]]
name = "scene"
source = { kind = "cog", path = "pleiades.tif", rpc = { dem = "glo30", dem_crs = "EPSG:4326+3855", crs = "EPSG:32632" } }
```

`rpc` takes GDAL's transformer options under plain names:

| Key | GDAL option | Default |
|---|---|---|
| `crs` | `gdalwarp -t_srs` | EPSG:4326 |
| `dem` | `RPC_DEM`, here the name of another layer | none, the constant `height` is used |
| `dem_crs` | `RPC_DEM_SRS` | none, required with `dem` |
| `dem_interpolation` | `RPC_DEMINTERPOLATION`: `near`, `bilinear`, `cubic` | `bilinear` |
| `dem_missing_value` | `RPC_DEM_MISSING_VALUE` | none, a missing height leaves the pixel nodata |
| `height` | `RPC_HEIGHT` | 0 |
| `height_scale` | `RPC_HEIGHT_SCALE` | 1 |

The layer serves `crs` only. A request in another CRS goes through an
auto-plugged `reproject` and resamples twice, so a layer serving web
tiles sets `crs = "EPSG:3857"`.

A vertical part in `dem_crs`, such as EGM2008 in `EPSG:4326+3855`, shifts
DEM heights to the ellipsoid through projicio's `vgridshift`, as GDAL does
with `RPC_DEM_APPLY_VDATUM_SHIFT` on by default. A `dem` without
`dem_crs` is refused at startup, since geoplumb CRSs drop a file's
vertical part, where GDAL reads such heights as ellipsoidal. Copernicus GLO-30 names only EPSG:4326 while its
heights are above EGM2008, so GDAL puts it up to about 50 m off.
`dem_crs = "EPSG:4979"` declares heights that are ellipsoidal.

## Graph

`SensorOrtho` is a transform in `elements/sensor_ortho.rs`, next to `reproject.rs`.
Its input is the DEM layer in the DEM's CRS, and its output is a raster
in `crs`. It holds the scene's `CogReader` and reads scene tiles inside
`compute`, which runs under `spawn_blocking`. A constant `height` with
no `dem` builds a source over the same model instead.

- `output_grid` ignores the DEM grid. The grid and extent come from
  `suggested_warp_output` with the RPC model as the transform, from the
  scene's edges run through the iterative inverse. The inverse needs DEM
  heights before any pull, so `SensorOrtho::open` computes the grid,
  reading DEM cells straight from the DEM layer's source through
  `SourceDemCells`.
- `plan` asks for the output window's footprint in the DEM CRS, at the
  DEM's base resolution whatever the output resolution, as GDAL reads
  its DEM at full resolution. `plan_windows` splits it in two where it
  crosses 180 degrees.
- `compute` takes each output pixel center to the DEM CRS, interpolates a
  height, shifts it to the ellipsoid, takes the point to longitude,
  latitude and ellipsoidal height, runs the forward model to an image
  pixel, and resamples the scene there, bilinearly for continuous bands
  and by nearest pixel for categorical ones.
- The scene level is picked as `gdalwarp -ovr AUTO` picks an overview
  for a window given by `-te` and `-tr`, and each level has a model with
  its offsets and scales rescaled as `GDALOverviewDataset` rescales them.

## Parts

- [x] Coefficients. A `.RPB` or `_RPC.TXT` beside the image, in the
      order `GDALLoadRPBFile` and `GDALLoadRPCFile` in
      `gcore/gdal_mdreader.cpp` look for them, then the GeoTIFF tag 50844
      from `CogReader::rpc_coefficients` in geotiff-reader 0.2.4. GDAL
      reads the tag only when no sidecar gave RPCs, and formats each tag
      value with `%.15g` before parsing it back, so the port rounds tag
      values to 15 significant digits. DIMAP `RPC_*.XML` comes with a
      real scene.
- [x] The model, ported from GDAL 3.13.3 `alg/gdal_rpc.cpp`:
      `RPCTransformPoint` from longitude, latitude and height to pixel and
      line, and `RPCInverseTransformPoint`, the iterative inverse that
      intersects the line of sight with the DEM, with its pixel error
      threshold and iteration count.
- [x] Heights. Both of GDAL's paths: `GDALRPCGetDEMHeight` through
      `GDALInterpolateAtPoint` for single points, and the whole-line path
      with `CubicSplineKernel` from `gdal_rpc.cpp`, each where GDAL uses
      it. The missing value, the vertical shift and the retry across the
      antimeridian for a world DEM.
- [x] Grid. `suggested_warp_output` takes the RPC model in place of a
      projicio transform.
- [x] Pulls and overviews, as under Graph.
- [x] `geoplumb info` prints the RPC grid.

## Proofs

`proofs/rpc-ortho.sh` compares `geoplumb run` with
`gdalwarp -rpc -et 0 -to RPC_DEM=... -to RPC_DEM_SRS=...` and
`geoplumb info` with `gdalinfo`. Inputs:

- [x] GDAL's own RPC test files: `gcore/data/byte_rpc.tif` with its RPCs
  in the tag, and its pixels beside `test_rpc.txt` and `md_dg.RPB`, and
  `utilities/data/unstable_rpc_with_dem_*.tif` in EPSG:3857 as GDAL's
  warp tests run it. That DEM has pixels of 0.0059954 by 0.0058056
  degrees and geoplumb reads only square ones, so the proof resamples it
  to square pixels for both. `rpc.vrt` is left out, as geoplumb reads
  RPCs only beside or inside a GeoTIFF.
- [x] A synthetic scene over the GLO-30 tile `fetch.sh` already downloads:
  WorldCover N45E006 resampled to 3400 by 3248 pixels over Lauterbrunnen
  and the Jungfrau, 900 m to 4158 m, given the coefficients of
  `md_dg.RPB` with its ground, image and height scales doubled and its
  offsets moved to 7.93 E 46.555 N. md_dg's own scales stretched over a
  whole tile would put the image far outside the range its polynomials
  are normalised to. GDAL's `RPC` metadata domain writes it into tag
  50844. The script runs it at native resolution and over the whole
  scene at two and four times that pixel size, the sizes geoplumb
  computes the layer at. See `docs/gdal-parity.md` for the results.
- [x] `geoplumb info` against `gdalinfo` of `gdalwarp -rpc` with no
  options, which warps to EPSG:4326 at height 0, on each scene above.

Thresholds, fixed before the first run: the grid equal to gdalwarp's,
pixel values equal for `near`, within 1e-6 of the range for `bilinear`,
and nodata on the same pixels.

DEM heights equal GDAL's bit for bit over a DEM in EPSG:4326 or
EPSG:4979, which GDAL reads with no coordinate transform. A DEM in a
projected CRS such as UTM, or with a geoid such as `EPSG:4326+3855`, goes
through projicio where GDAL goes through PROJ, and the two can give a
coordinate or a geoid height a few ulps apart. Heights then differ in
their last digits, and image pixels by up to about 5e-11, so the unit
test holds them within 1e-9 pixel.

projicio finds geoid grids where PROJ looks for them, see projicio's
`horizontal_shift_grid::search_proj_directories`. A DEM CRS whose
geoid grid is missing is refused, where GDAL falls back to an operation
that leaves heights unshifted. Each image is run with a
constant height and with a DEM and `dem_crs` naming EGM2008, at native
resolution with `-ovr NONE`, at a coarser one with `-ovr AUTO`, and in
EPSG:4326 and a UTM `crs`.

A real scene comes with DIMAP support, from a Pleiades sample whose
terms allow it.
