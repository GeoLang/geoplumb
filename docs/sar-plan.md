# Radar imagery

A checked box is built and in `DESIGN.md`, an unchecked one is not.
This is the SAR milestone after `docs/otb-lite-plan.md`: Sentinel-1
backscatter as raster layers, first from archives that are already
terrain corrected, then from ESA's Level-1 products.

Facts marked "checked" were measured on 2026-12-22 on
`S1D_IW_GRDH_1SDV_20261221T171439_20261221T171504_006006_00B9D6_469C`,
an IW scene over the Alps read from Planetary Computer.

## Do ready products answer most uses?

Yes, for IW scenes over land. Flood, forest, crop and change maps need
terrain corrected backscatter, and three archives have it as COGs.

| Archive | Product | Access | Work in geoplumb |
|---|---|---|---|
| Planetary Computer [`sentinel-1-rtc`][pc-rtc] | gamma0 flattened by Small's method, float32 linear power, 10 m UTM, IW, global | signed urls. `msft:requires_account` is true in the collection, but a token requested without an account read the files (checked) | sign the asset urls |
| [OPERA RTC-S1][opera] at ASF | flattened gamma0, 30 m, one item per burst, GLO-30 DEM, land without Antarctica | free Earthdata login (checked: 302 to the login) | bearer token, and a CRS from the file because [CMR STAC][cmr] items have no `proj:` field |
| [CDSE][cdse-s1] Sentinel-1 RTC | gamma0, CARD4L, Copernicus DEM | account | not studied |

Level-1 processing is needed for sigma0 or beta0, EW and stripmap modes,
sea ice and open sea, a DEM of the user's choice, a site with no internet
and any phase product.

## Phases

| Phase | What a user can do after it | Size |
|---|---|---|
| 1 | Serve and export Sentinel-1 RTC mosaics and time composites | small |
| 2 | Despeckle any backscatter layer | small |
| 3 | Serve a downloaded GRD product as sigma0, beta0 or gamma0 on a map | large |
| 4 | Serve the same product terrain flattened, with a layover and shadow mask | medium |
| 5 | Read GRD from the archives without a download, with precise orbits | medium |
| 6 | Serve IW SLC products as deburst intensity | large |

## 1. Ready products through `stac`

```toml
[[layer]]
name = "sentinel1-rtc"
source = { kind = "stac", api = "https://planetarycomputer.microsoft.com/api/stac/v1", collection = "sentinel-1-rtc", assets = ["vv"], bbox = [7.6, 46.4, 8.1, 46.7], datetime = "2025-08-01T00:00:00Z/2025-09-01T00:00:00Z", composite = "median", sas_token = { url = "https://planetarycomputer.microsoft.com/api/sas/v1/token/sentinel-1-rtc", storage_host = "sentinel1euwestrtc.blob.core.windows.net" } }

[[layer.op]]
kind = "bandmath"
expr = "10 * log(b0) / log(10)"
min = -25
max = 5
```

The values are linear power, so composites and overviews average power.
Decibels come last, in `bandmath`. The archive's overviews are means of
linear power (checked), which is what `StacSrc` needs.

`sas_token` is a key of the `stac` source, not a Planetary Computer
case. The endpoint returns `token` and `msft:expiry`, and not the storage
account, so `storage_host` has its host, the only one the token goes to. `RemoteRange` in
`elements/remote.rs` appends the token to each request and fetches a new
one a minute before the expiry, which was 45 minutes later on 2026-12-22.
When the token url or the storage refuses, the error says the collection
may require an account. The unsigned href stays the key
of `StacSrc`'s item pool and of `identity()`, so a new token opens no file
again and leaves the disk cache valid.

- [x] `sas_token` on `stac`, with the token shared by all readers.
- [x] `examples/sentinel1-rtc.toml` and the README entry.
- [ ] OPERA RTC-S1, by demand: a bearer token named by an environment
      variable, dropped when a redirect leaves the host, and an option to
      read an item's CRS and footprint from its COG.

Tests:

- An axum server on localhost returns a first token about to expire, good
  for one request, then one good for a day. It answers 409 to a request
  without a good one, as the archive does. Expected cells are those of the local fixture file it serves. The test
  also counts token requests.
- `proofs/sentinel1-rtc.sh`: one pinned item against `gdal_translate` of
  the same signed url. Every cell equal at the base and at each overview
  whose size GDAL did not round, four of the six for this scene.

## 2. `despeckle`

`kind = "despeckle"`, `filter = "lee"`, `radius = 2`, `looks = 4.4`.
`frost` takes `deramp`, 0.1 in OTB, in place of `looks`. All are required. The input is linear
power, not decibels or amplitude. The kernels go in a new terrano module
next to `focal_stats`. The element is a transform in
`elements/despeckle.rs` with the `Constraint`, `plan`, `spread` and crop
of `Focal`, and an `OpConfig` variant.

Every filter works on the window of `2 * radius + 1` pixels. `m` is its
mean, `v` its variance divided by `n - 1`, `I` the center,
`Ci² = v / m²` and `Cu² = 1 / looks`.

| Filter | Output | Paper |
|---|---|---|
| `lee` | `m + w (I - m)`, `w = 1 - Cu²/Ci²` | [Lee 1980][lee] |
| `kuan` | the same with `w = (1 - Cu²/Ci²) / (1 + Cu²)` | [Kuan 1985][kuan] |
| `frost` | `Σ I_k e^(-A d_k) / Σ e^(-A d_k)`, `A = deramp · Ci²`, `d_k` the distance to the center in pixels | [Frost 1982][frost] |
| `gammamap` | `(b m + √(b² m² + 4 a L m I)) / 2a` with `a = (1 + Cu²)/(Ci² - Cu²)`, `b = a - L - 1`, `L = looks`, where `Cu < Ci < √2 Cu`. `I` above that range | [Lopes 1993][lopes] |

`lee`, `kuan` and `gammamap` return `m` where `Ci² < Cu²`. These are the
formulas in OTB 8.1.2's `Modules/Filtering/ImageNoise`. The papers
themselves are behind a paywall and were not read, and the 10.0.0 source
was not reachable, so the proof runs the 10.0.0 binary. SNAP is no
reference for `frost`, since it uses the larger of the row and column
distance, and it has no `kuan`.

- The halo is `radius` pixels.
- Absent pixels are left out of `m`, `v` and the Frost sums, and an absent
  center stays absent. `gammamap` is absent for a negative center whose
  square root has a negative argument. OTB repeats edge pixels, so the two differ within
  `radius` of an edge.
- `looks` is for the layer's base resolution. A pixel of ladder level `k`
  is the mean of `4^k` pixels, so the op uses `looks · 4^k` there. Without
  it a zoomed out map is smoothed too much. `InputArea` gains the input's
  `GridSpec` so `configure` has the base resolution. An archive's pixels
  overlap in resolution (20 by 22 m at 10 m spacing), so the real looks
  grow more slowly at first and the filter smooths slightly less.
- An IW GRDH product has 4.4 looks, and 4.3 in IW3
  ([Product Definition 2.13][pd], table 7-6). Resampling to a map grid
  changes the number, so `looks` stays the user's.

- [x] Kernels, op, reference entry.
- [x] `proofs/despeckle.sh` run against OTB 10.0.0: every cell within 6e-8.

Tests:

- Hand-computed 3 by 3 windows for each branch of each filter.
- On constant power times gamma noise of 4 looks from a seeded generator,
  the mean stays within 1% and `Ci` drops. The expected mean is the
  constant. `gammamap` gets 3%: it returns the most probable power, which
  is below the mean, by 1.9% at radius 2 in a numpy version of the
  formulas above.
- One pull and the same area in small tiles give equal cells.
- `proofs/despeckle.sh` against OTB 10.0.0's `Despeckle` on an RTC crop
  for all four filters at radius 1 and 3, with looks 4.5 and deramp
  0.125, which OTB's float32 parameters have exactly. Threshold: relative 1e-5 away
  from edges, for OTB's float32.

## 3. `sentinel1` source

```toml
[[layer]]
name = "sigma0"
source = { kind = "sentinel1", path = "S1D_IW_GRDH_….SAFE", polarisations = ["VV", "VH"], calibration = "sigma0", ortho = { dem = "glo30", dem_crs = "EPSG:4326+3855", dem_missing_value = 0, crs = "EPSG:32632" } }
```

`ortho` has the keys of the `rpc` table. `dem_missing_value = 0` puts the
sea at the geoid, since `Dem` shifts that value too. A slice is about 250
by 170 km, so `dem` is a `vrt` over some twelve GLO-30 tiles.

### Product

A product is a `.SAFE` directory. `manifest.safe` lists for each
polarisation:

| File | What is read |
|---|---|
| `measurement/*.tiff` | amplitude `DN`, uint16, 0 for no value |
| `annotation/*.xml` | first line time, `azimuthTimeInterval`, pixel spacing, `orbitList`, `coordinateConversionList`, `geolocationGrid`, `thermalNoiseCorrectionPerformed`, `bistaticDelayCorrectionApplied` |
| `annotation/calibration/calibration-*.xml` | `sigmaNought`, `betaNought`, `gamma` and `dn` on a grid of lines and pixels |
| `annotation/calibration/noise-*.xml` | `noiseRangeVectorList` and `noiseAzimuthVectorList` |

The format is [Product Specification 3.17.1][ps] of July 2026.
[IPF 4.11][ipf] was the newest processor listed. The example is from 4.03.
Each file has the IPF version in its TIFF Software tag and the manifest.

geotiff-reader reads a measurement file. Checked with version 0.3.0, the
one in geoplumb's lock file: the 26456 by 16678 COG opens with 7 levels,
ZSTD, nodata 0 and 210 tiepoints as `Georeferencing::Tiepoints`, and all
107380 cells of the smallest overview equal GDAL's. By the specification
an original SAFE TIFF is one uint16 band, BigTIFF above 4 GB. That layout
is supported too, but no original file was tried. `CogSrc` needs a pixel
grid and refuses both, so the scene goes through `SceneImage`, whose
`PixelReader` has no such need.

An original SAFE has no overviews, so a zoomed out tile reads the whole
image. The README entry has the `gdaladdo -ro -r rms` command, whose `.ovr`
`open_local_tiff` already reads. It has to be `rms`: the average of
amplitudes gave 0.15 dB too little power at the first overview of a test
window and 0.74 dB over 8 by 8 pixels (checked). The archive's COG
overviews are RMS (checked).

### Calibration and noise

With `A` the chosen calibration table and `η` the noise, from
[ESA's calibration note][cal] and [denoising note 2.3][noise]:

`value = (DN² - η) / A²`, `η = noiseRangeLut · noiseAzimuthLut`

- `beta0` is power per slant range area, `sigma0` per area of flat ground
  and `gamma0` per area facing the radar. All three here are for the
  ellipsoid, without slopes.
- `A` is bilinear in line and pixel. The range noise is interpolated by
  `azimuthTime`, because line numbers before IPF 3.71 are off. The azimuth
  noise is interpolated inside its block of lines and samples, and range
  vectors are not interpolated across a subswath edge.
- Stripmap products have no azimuth part, which is a factor of 1.
- A pixel with `η = 0` is nodata: ESA uses 0 for a missing noise value.
- A product with `thermalNoiseCorrectionPerformed` true is not corrected
  again. `remove_noise = false` turns the step off.
- Negative values are kept. That is the rule in ESA's note for pixels
  that are averaged later, and every overview and resampling averages. OTB clips
  them to 0.
- Calibration comes before resampling, so power is averaged, not
  amplitude. An overview pixel takes the tables at its place in the full
  image.

Border noise: from IPF 2.90 (March 2018) the processor writes 0 there
([ESA's note 2.2][border]), and nodata 0 is enough. Older products have
small nonzero values along the edges and are refused, see Open questions.

### Geometry

For a ground point `P` in earth-centered coordinates and a satellite at
`S(t)` with velocity `V(t)`, following
[ESA's geocoding guide][geocode]:

1. Solve `(P - S(t)) · V(t) = 0` for `t`, the zero Doppler time. Newton
   steps from the neighbouring pixel's `t`.
2. `R = |P - S(t)|`, `line = (t - t_first) / azimuthTimeInterval`.
3. Ground range from `srgrCoefficients` at `R - sr0`, evaluated for the
   records before and after `t` and interpolated linearly in time.
   `pixel = ground range / spacing`.

Annotated coordinates are at pixel centers. The model adds 0.5 for
geoplumb's corner convention. `S(t)` is the Hermite polynomial of degree 7
through the positions and velocities of four state vectors, which are 10 s
apart in the annotation. A cubic through four positions is 2 mm off.

Two checks on the example with a throwaway script:

- Steps 1 and 2 match all 210 geolocation grid points within 0.02 mm in
  `R` and 2 µs in `t`, about 0.001 line.
- The grid's pixel numbers come from the record before `t` without
  interpolation, up to 21 m of slant range or 2.9 pixels away from step 3.
  The image matches step 3. At six record updates the uninterpolated form
  jumps 10 to 25 pixels at far range, and the image moves by 0 or 1. So
  the grid is a test for `R` and `t` only, and never a source of pixel
  positions.

The inverse, from pixel, line and height to the ground, starts at the
nearest grid point and iterates. Over a DEM it brackets the height, because
steps from one height to the next do not settle on slopes that face the radar. `suggested_warp_output` needs it for the
layer's grid.

Heights must be above the ellipsoid. A height error moves a pixel by
`error / tan(incidence)`, 1.7 times the error at 30°, so a 50 m geoid
offset is an 85 m shift. GLO-30 with `dem_crs = "EPSG:4326+3855"` goes
through the EGM2008 grid as `rpc` does now.

Expected error without further corrections: about -3.0 m in range and
+2.0 m in azimuth for IW, from the guide's table 12. The range part is
atmospheric delay. Both are under one 10 m pixel and stay uncorrected.

### Where it fits

- A `SensorModel` trait has ground to pixel for a row of points and pixel
  to ground. `SensorScene`, `SensorSource` and `SensorOrtho` in
  `elements/sensor_ortho.rs` have the suggested grid, the overview table and
  the resampling, and `elements/sensor_heights.rs` the DEM. `rpc.rs` keeps
  the RPC model and its files.
- The scene's radiometry is none, a scale per band, or tables evaluated at
  the window's lines and pixels.
- `SceneImage::one_file_per_band` makes the polarisations bands. `mosaic`
  drops the archive's overviews, whose sizes are rounded down.
- `elements/sentinel1.rs` has the product reader on `xml.rs`,
  `elements/range_doppler.rs` the model. `sensor_scene()` in `config.rs`
  returns a `sentinel1` source like the others, and `add_source_node`
  builds it.
- The solver and engine have no part in it.

`plan` requests the DEM at its base resolution for an `rpc` scene of 20 km.
A whole Sentinel-1 slice is about 47 million GLO-30 cells for one zoomed
out tile, so for this source it requests the DEM near the output
resolution. `VrtSrc` decodes the base cells for that, whatever the
resolution: a 640 m tile over the slice waits for the whole DEM.

Measured on 4 cores of an aarch64 machine shared with other builds: a tile
of 256 by 256 pixels takes 38 ms of one core, 5 ms of it for step 1, plus 15
ms to read the DEM. Opening the layer over 15 GLO-30 tiles takes 3 to 5 s,
the DEM along the image's edges.

### Parts

- [x] `SensorModel` and the renames, with every `rpc` test unchanged.
- [ ] The `rpc` proofs again, on a machine with GDAL 3.12 or later. The
      cases of `rpc-ortho.sh` without JPEG 2000 passed against GDAL
      3.13.3: 8 grids of `geoplumb info` and 48 rasters. ESA's products,
      the JPEG 2000 DIMAP and `otb-ortho.sh` have not run.
- [x] Product reader, with the archive's file names (`iw-vv.xml`) as well
      as ESA's.
- [x] Calibration and noise.
- [x] Range-Doppler model, forward and inverse.
- [x] `sentinel1` in the layer file, `geoplumb info <dir>.SAFE`.
- [x] A bench of one tile, `examples/sentinel1_tile_bench.rs`.
- [x] `proofs/sentinel1.sh` against sarsen, and the reflectors.
- [x] Calibration and noise against OTB 10.0.0's `SARCalibration`, in
      `proofs/sentinel1-otb.sh`.
- [x] Orthorectification against OTB 10.0.0's `OrthoRectification`, in the
      same script. 96.31% of the pixels are the same source pixel as OTB
      takes, and 99.85% after the error of OTB's azimuth time is removed,
      which is the comparison the 99% below applies to. Against sarsen it
      is 99.99%. See `gdal-parity.md`.
- [x] The second opinion of SNAP 14, by hand on three whole products with
      SRTM heights, `gamma0` with noise removed at the product's pixel size:
      IW over the Alps and over the Dutch coast, EW over the south of
      Iceland. Blocks of 512 cells are within 0.31 cells and their mean power
      within 0.08 dB in VV and HH. The DEM file had to be moved by half a
      cell, since SNAP reads an external GeoTIFF that far to the south east.

### Tests

- Geolocation grid: `R` within 1 mm and `t` within 5 µs of the annotation,
  a cut of which is the fixture. Expected values are ESA's.
- Pixel positions at 60 points: expected values from sarsen 0.9.6, saved as
  JSON beside the script that made them. Within 0.001 pixel.
- Forward then inverse returns the start within 0.001 pixel.
- Tables: values at annotated nodes equal the XML, and between nodes a
  hand-computed bilinear value. A subswath edge and `η = 0` each have one.
- The archive's `schema-product-vv` asset points to the RFI file, not the
  annotation (checked). A product given that file fails naming it.
- `proofs/sentinel1.sh` against sarsen and xarray-sentinel, which are python
  and run on aarch64, with the thresholds of the OTB comparison below.
- `proofs/sentinel1-otb.sh` against OTB 10.0.0: `SARCalibration` with
  `-removenoise 1` and each `-lut` at the image pixel of each output pixel,
  and `OrthoRectification` with `nn` on the same grid and a DEM already
  shifted to the ellipsoid, against a `categorical` layer. Thresholds: at least 99% of the pixels the same
  source pixel, and those within relative 1e-6 after clipping at 0. The
  other 1% must be within 0.01 pixel of a rounding boundary.
- The same scene through SNAP 14's `Calibration` and `Terrain-Correction`
  as a second opinion: shift by cross-correlation under 0.1 pixel.
- Absolute position, by hand once: JPL's surveyed reflectors at Rosamond,
  against the guide's table 12. The coordinates of the Surat Basin ones were
  not found without an account. The result is in `gdal-parity.md`.

The proof scene is one IW GRDH over the GLO-30 tile N46E007, older than a
month so its precise orbit exists. `fetch.sh` downloads the tiles of one
window, 100 MB, into files of the full size.

## 4. Terrain flattening

`calibration = "gamma0_terrain"`, which needs `dem`. A slope facing the
radar puts more ground into a pixel and looks brighter.
[Small 2011][small] divides by the ground area each pixel really has:

1. Cut the DEM into two triangles per cell, sampled at least as finely as
   the image.
2. Project each triangle onto the plane perpendicular to the line of
   sight, and add its area to the four image pixels around its position,
   by bilinear weights. Skip triangles in shadow.
3. For ground range images multiply by the ground to slant spacing ratio.
4. `gamma0_terrain = beta0 / (area / beta0 reference area)`. Pixels under
   5% of the flat area are nodata.

It is an option of `SensorOrtho`, because it needs the model, the DEM and
beta0 before resampling. It is not an op, since an op has only map pixels.

Halo: ground at another height that falls in the same image pixel is up to
`relief / tan(incidence)` away, 7 km for 4000 m at 30°. `plan` widens the
DEM window by that. The relief comes from a table of lowest and highest
heights per DEM chunk, built in one pass over the DEM under the scene when
the layer starts. The image window is widened by the filter's one pixel.
So tiles stay independent and this is not a region transform.

At coarse levels both the DEM and the image are coarser and slopes are
flatter, so the correction is weaker there. The proof reports by how much.

- [ ] Area image, flattening, and the relief table.
- [ ] `layover_shadow_mask = true` adds a categorical band.

Tests:

- A flat DEM gives the ellipsoid `gamma0` within 0.05 dB.
- A tilted plane: the expected factor is the plane's projected area,
  computed by hand from its normal and the line of sight.
- One pull and small tiles give equal cells over a ridge.
- `proofs/sentinel1-flattening.sh` against SNAP 14's
  `Terrain-Flattening` then `Terrain-Correction` over the Alps, with the
  same DEM. Thresholds: median difference within 0.1 dB, 90% of pixels
  within 1 dB, shadow left out. Then the archive's RTC of the same scene,
  reported without a threshold because it uses another DEM. OTB has no
  flattening.

## 5. GRD from the archives

| Archive | Access |
|---|---|
| Planetary Computer `sentinel-1-grd` | signed urls, no account (checked) |
| [Copernicus Data Space][cdse-s3] | `s3://eodata`, free account and S3 keys. `AWS_ENDPOINT` and `AWS_REGION=default` |
| [AWS `sentinel-s1-l1c`][aws] | requester pays, eu-central-1 |

All three have the measurement as a COG. The conversion time in Planetary
Computer's manifest equals the one in the CDSE item, so both should be the
same file with RMS overviews. Only Planetary Computer's was read. The CDSE
settings and AWS reads were not tried.

In Planetary Computer and AWS the files are `iw-vv.xml` and `iw-vv.tiff`,
and in CDSE they have ESA's names with `-cog` before the extension (checked
in the STAC items of all three). Planetary Computer's manifest has ESA's
names (checked). The manifests of the other two were not read.

- [x] `SceneImage` over any `RangeRead`, so the product can be at a `url`.
      The key is `url` beside `path`, as on the other sources.
- [x] A STAC item as a scene: `item = "<url>"`. Annotation paths come from
      the manifest and the known file names, not from the
      `schema-product-*` assets.
- [x] `orbit = "<file>.EOF"`: state vectors every 10 s from a RESORB or
      POEORB file. POEORB has about 20 days of delay and 5 cm accuracy,
      PREORB 1 m ([SentiWiki][proc]). RESORB and POEORB are within
      3 cm in the guide, so this matters for near real time products and
      InSAR. ASF's public bucket [`s1-orbits`][orbits] needs no account
      (checked). In the fixture's product the PREORB orbit is 4 to 5 cm
      from the POEORB one. A vector whose `Quality` is `DEGRADED` is
      refused, that file has 61 of them in 9361.
- [x] A mosaic of slices of one pass, by the `mosaic` fan-in. Slices are
      contiguous: the next one starts one line after the last (checked on
      three slices). `resolution` in `ortho` puts them on one pixel grid,
      since each slice's suggested grid has another origin and pixel size,
      and `mosaic` would resample all but one a second time.

Checked on 2026-12-22 against Planetary Computer: `sigma0` of VV and
`gamma0` of VH read through the STAC item have the same source pixel as
sarsen on 99.994% of the pixels of the phase 3 window, as from the disk.
With the POEORB file 99.86% of the pixels are unchanged. The two slices of
`examples/sentinel1-slices.toml` leave none of the 1000 by 1000 pixels
across their seam missing.

Tests: a local HTTP server with a product gives equal cells to the path and
is asked for under a tenth of the image's bytes. An orbit file gives state
vectors equal to its text, and moves the scene by less than 1 m against the
annotation. Two slices of a synthetic pass join with every cell equal to one
of them and none missing.

A `stac` source that calibrates and orthorectifies every item of a search
is left out. Phase 1 has that use, and each item costs a grid and a DEM
pass at open.

## 6. SLC deburst

An IW SLC product has three subswath files per polarisation, each a stack
of bursts of complex int16. The TIFF lists them one after another with
repeated lines at each seam. geotiff-reader reads CInt16. geoplumb treats
complex bands as copy-only, so the source turns each pixel into
`re² + im²` when it reads, and no complex band reaches the graph.

- [ ] Burst table from `swathTiming`: first line time, first and last
      valid sample per line.
- [ ] The model maps `t` to a burst and line, with the seam at the middle
      of the overlap, and `R` straight to a sample.
- [ ] Subswaths joined at the middle of their overlap.
- [ ] Noise and calibration tables per subswath.
- [ ] Multilook in the overview table, since an SLC has no overviews and
      its pixels are about 3 by 14 m.

Tests: a burst seam over a uniform synthetic scene has no missing and no
repeated line. `proofs/sentinel1-slc.sh` against SNAP's `TOPSAR-Deburst`,
`Calibration` and `Terrain-Correction`, and against phase 3 on the GRD of
the same slice: mean power over 1 km blocks within 0.2 dB.

## InSAR

Out of this plan. It would need:

- Complex bands through the graph: resampling, multilook and arithmetic,
  where `copy_only_dtype_not_listed` refuses them today.
- Two SLC scenes aligned within about 0.001 pixel in azimuth, with precise
  orbits and enhanced spectral diversity at burst overlaps, after removing
  and restoring the TOPS phase ramp.
- Flat earth and topographic phase from the DEM, then coherence and
  adaptive phase filtering.
- Phase unwrapping, a whole-scene problem, so a region transform or an
  outside tool such as SNAPHU, whose licence needs a check first.

Coherence alone is the first useful step. Ready products exist here too:
OPERA's displacement product, and [CDSE's openEO interferograms][openeo].

## Open questions

1. **May a layer depend on Planetary Computer?** Its RTC collection says
   an account is required, though anonymous tokens work today.
   Recommendation: yes, as an example file and never as a default, with
   an error message about the account when a token is refused.
2. **Stop after phase 2 until somebody needs Level-1?** Phases 1 and 2
   serve land mapping for a small part of the work. Recommendation: build
   1 and 2 now, and start 3 only for sigma0, sea ice, offline sites or a
   DEM of the user's own.
3. **Refuse GRD products from before March 2018?** ESA reprocessing or the
   RTC archive covers most uses, and the border mask is a separate
   algorithm to build and prove. Recommendation: refuse, naming the IPF
   version.
4. **Add SNAP 14 to the proof tools?** OTB has no terrain flattening, so
   phase 4 has no other reference. It is a 1 GB Java install.
   Recommendation: yes, unpacked under `SNAP_DIR` as OTB is under
   `OTB_DIR`.

[pc-rtc]: https://planetarycomputer.microsoft.com/dataset/sentinel-1-rtc
[opera]: https://www.jpl.nasa.gov/go/opera/products/rtc-product/
[cmr]: https://cmr.earthdata.nasa.gov/stac/ASF
[cdse-s1]: https://documentation.dataspace.copernicus.eu/Data/SentinelMissions/Sentinel1.html
[cdse-s3]: https://documentation.dataspace.copernicus.eu/APIs/S3.html
[aws]: https://registry.opendata.aws/sentinel-1
[orbits]: https://s1-orbits.s3.us-west-2.amazonaws.com/
[ipf]: https://sar-mpc.eu/processor/ipf/
[proc]: https://sentiwiki.copernicus.eu/web/s1-processing
[ps]: https://sentiwiki.copernicus.eu/__attachments/a_5d8a355336074550216faed21c971c0c65afa039c4636b3e29bfd9f93298421a/S1-RS-MDA-52-7441-Sentinel-1Product-Specification-v3.17.1.pdf
[pd]: https://sentiwiki.copernicus.eu/__attachments/a_343020cd67157ee306363c81c9963d6e0ed60b436ea1d5e9bace1595d8ab40b9/S1-RS-MDA-52-7440_Sentinel-1-Product-Definition-v2.13.pdf
[cal]: https://sentiwiki.copernicus.eu/__attachments/a_362015d79d4b31d2ec7bfc41d6edf57727461ab4812ae4fbc7d634df98d3db58/ESA-EOPG-CSCOP-TN-0002%20-%20Sentienl-1%20Radiometric%20Calibration%20of%20Products%202015%20-%201.0.pdf
[noise]: https://sentiwiki.copernicus.eu/__attachments/a_ab979d8ca949ffba50f47622706a34e8ee5e7afef2989b82c9d4d351d45c492d/DI-MPC-TN-MPC-0392%20-%20Thermal%20Denoising%20of%20Products%20Generated%20by%20Sentinel-1%20IPF%202024%20-%202.3.pdf
[border]: https://sentiwiki.copernicus.eu/__attachments/a_4fc26fd4a229d5c1683dc387d0921bd271c1f062506a8bdaf28594f8b62b1053/OI-MPC-OTH-MPC-0243%20-%20Sentinel-1%20masking%20no%20value%20pixels%20grd%20products%20note%202023%20-%202.2.pdf
[geocode]: https://sentiwiki.copernicus.eu/__attachments/a_5059b2b5c28fa73b9b3da518fee6c8954a5e3c687d33a2c091764622c81fd741/UZH-S1-GC-AD%20-%20Guide%20to%20Sentinel-1%20Geocoding%202022%20-%201.12.pdf
[small]: https://ai4edatasetspublicassets.blob.core.windows.net/assets/pdfs/sentinel-1/2011_Flattening_Gamma.pdf
[lee]: https://doi.org/10.1109/TPAMI.1980.4766994
[kuan]: https://doi.org/10.1109/TPAMI.1985.4767641
[frost]: https://doi.org/10.1109/TPAMI.1982.4767223
[lopes]: https://doi.org/10.1080/01431169308953999
[openeo]: https://dataspace.copernicus.eu/node/3933
