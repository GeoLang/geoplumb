# Geoplumb reference

[Project overview](../README.md)

[![CI](https://github.com/GeoLang/geoplumb/actions/workflows/ci.yml/badge.svg)](https://github.com/GeoLang/geoplumb/actions)
[![License: AGPL-3.0](https://img.shields.io/badge/License-AGPL--3.0-blue.svg)](../LICENSE)

A pull-based geospatial compute pipeline for the GeoLang GIS stack.

You build a graph of sources and transforms, the engine negotiates caps once, and then you pull windows. A request (bbox plus resolution) travels from the sink to the source, and each element rewrites it on the way, adding a kernel halo or inverse-projecting it. Chunks come back cached and coalesced per node. Only the requested window is computed.

- **Caps negotiation.** Every element declares a constraint over its link caps, per chunk kind: raster, point cloud, vector or tensor. A raster or tensor pattern carries dtype, bands or channels, CRS, resolution range and chunk size. The point cloud and vector patterns carry only CRS, resolution and chunk size. A solver adapted from [glass2glass](https://github.com/Glass2GlassHQ/glass2glass) fixes the graph or fails naming the incompatible link.
- **Window pulls.** Requests snap to a per-node chunk grid on a power-of-two resolution ladder, so results are cacheable and concurrent pulls of one chunk share one computation.
- **Seam-free kernels.** A transform widens its upstream request by its halo and crops the result, so hillshade at chunk borders equals whole-raster hillshade.
- **Batch is a pull.** Materializing a pyramid is a loop over the chunk grid on the same graph the server pulls.
- **Live updates.** `Engine::invalidate` drops the cache that overlaps a dirty window downstream, widened by halos and projected across CRS changes, and sends an `Invalidation` to every `Engine::subscribe` receiver. Below a reproject that cannot project the dirty window, every cached chunk is dropped.

## Elements

A served layer file can name these:

- Sources: `stac` (a STAC collection), `cog` (a COG file, local or over HTTP), `geojson`, `gpkg` (a GeoPackage feature table), `geoparquet` (a GeoParquet file, local or over HTTP), `shapefile`, `filegdb` (one layer of an Esri file geodatabase), `flatgeobuf` (a FlatGeobuf file, local or over HTTP), `esrijson` (an Esri JSON feature set from a file or an ArcGIS query url), `kml` (one layer of a KML or KMZ file), `gpx` (one of GDAL's five GPX layers), `gml` (one feature type of a GML file or saved WFS response), `sqlite` (one table or view of a SQLite or SpatiaLite database), `osm` (one of GDAL's five layers of an OpenStreetMap `.osm.pbf`), `csv` (points in two coordinate columns), `las`, `copc` (a cloud-optimized point cloud, local or over HTTP), `netcdf` (one variable of a NetCDF classic, 64-bit offset, CDF-5 or NetCDF-4 file or a plain HDF5 file, local or over HTTP), `zarr` (one array of a Zarr v2 or v3 store, local or over HTTP), `vrt` (a GDAL VRT of GeoTIFFs), `jp2` (a JPEG 2000 file), `sentinel2` (bands of a Sentinel-2 L1C or L2A `.SAFE` product), `grib` (one GRIB2 field), `aaigrid`, `xyz`, `envi`, `hfa`, `srtmhgt` and `ehdr` (an Arc/Info ASCII grid, an XYZ text grid, an ENVI raw raster, an ERDAS Imagine `.img`, an SRTM `.hgt` tile or an ESRI `.bil`, `.bip` or `.bsq` raster), `xyz_tiles` (web mercator tiles from a url template), `wmts` (one layer of a WMTS service), `wms` (GetMap requests to a WMS service), `wcs` (one coverage of a WCS 2.0.1 service), `mbtiles_raster` (the image tiles of an MBTiles file), `postgis` (a PostGIS table or query with a geometry column), `postgis_raster` (the in-db tiles of a PostGIS raster column), and `mvt`, `mbtiles` and `pmtiles` (one layer of a vector tileset: a zoom level directory of Mapbox Vector Tiles, an MBTiles file or a PMTiles v3 file).
- Raster ops: `hillshade`, `slope`, `aspect`, `tri`, `tpi`, `roughness`, `bandmath`, `trend`, `focal`, `despeckle`, `texture`, `mean_shift`, `smooth_terrain`, `mask`, `reclassify`, `unary`, `convolve`, `viewshed`, `cast`, `color_relief`, `fill_nodata`, `sieve` and `proximity`. `slope` takes `unit`, `degrees` by default or `percent`. `bandmath` has `sqrt`, `abs`, `min`, `max`, `pow`, `log` (natural), `exp`, `sin`, `cos`, `tan` and `atan` in radians, `floor` and `where(condition, a, b)`. `viewshed` takes `observer = [longitude, latitude]`, `height` and `radius` and marks each cell an observer with an eye `height` above the ground can see 1 and each hidden one 0, with the curvature of the earth and a refraction of 1/7 as in `gdal_viewshed`, and nodata past `radius`, which is in the CRS units of the source or of the `work_area`. `tri`, `tpi` and `roughness` write the float32 band `gdaldem TRI`, `TPI` and `roughness` write from the 3x3 cells around each cell, with NaN where gdaldem writes its -9999 nodata: on the raster's edge and next to a nodata cell, as gdaldem does without `-compute_edges`. `tri` takes `algorithm`, `riley` (the default, as in gdaldem) or `wilson`, as `gdaldem TRI -alg` does. None of the three fixes a gray range, so a layer serving one as PNG names its own `gray`. `cast` takes `dtype`, one of `u8`, `i8`, `u16`, `i16`, `u32`, `i32`, `f32` and `f64`, and for an integer `dtype` an optional `nodata`. `color_relief` colours a one-band raster as `gdaldem color-relief -alpha` does, and `fill_nodata`, `sieve` and `proximity` do what `gdal_fillnodata`, `gdal_sieve` and `gdal_proximity` do, see below.
- `trend` computes the change per year of each cell from a raster with one band for each date: `kind = "trend"`, `dates = "2017-06-30, 2018-06-28, 2019, 2020, 2021"`, in the order of the bands. The output is three float64 bands: the median of the changes between all pairs of dates (Sen 1968) where it is significant, the same for every cell, and the chance that values in random order have a trend as strong (Mann 1945, Kendall 1975). Significant is a chance of 0.05 or less. A cell with a value on fewer than 5 dates is nodata. A layer serving a band as PNG names its own `gray`.
- `texture` computes the eight Haralick features of OTB's `HaralickTextureExtraction` with `-texture simple`, from the grey-level co-occurrence matrix of the pixels around each cell: `kind = "texture"`, `min = 0`, `max = 255`, `bins = 8`, `radius = 2`, `offset = [1, 1]`, all required. The input has one band, which a `bandmath` with `expr = "b3"` picks from several. Values are clamped to `min` and `max`, and `min` to `max + 1` is divided into `bins` grey levels, 2 to 256. Every pixel of the square of side `2 * radius + 1` is paired with the one `offset` columns right and rows down, which may lie outside the square, and each pair counts in both directions. The output is eight float32 bands: energy, entropy, correlation, inverse difference moment, inertia, cluster shade, cluster prominence and Haralick correlation. A nodata pixel forms no pair and stays nodata, and a cell with no pair is nodata. `radius` and `offset` are in output pixels. A layer serving a band as PNG names its own `gray`.
- `despeckle` filters the speckle of radar backscatter: `kind = "despeckle"`, `filter = "lee"`, `radius = 2`, `looks = 4.4`, all required. `filter` is `lee`, `kuan`, `gammamap` or `frost`, and `frost` takes `deramp`, 0.1 in OTB, in place of `looks`. The formulas are those of OTB's `Despeckle`, over the square of side `2 * radius + 1` pixels. The input is linear power, not decibels or amplitude, so a `bandmath` to decibels comes after it. `looks` is for the layer's own pixels, 4.4 for an IW GRDH product. A pixel of a zoomed out tile is the mean of several, so `looks` is multiplied by their number there. A larger `looks` smooths less. A nodata pixel stays nodata and has no part in its neighbours' windows, and the window is cut at the raster's edge, where OTB repeats the edge pixels. `gammamap` gives nodata for some negative pixels, where its equation has no real solution. Every band is filtered alone, and the output is float64.
- `mean_shift` smooths a raster as OTB's `MeanShiftSmoothing` does, and keeps the edges between areas of different values: `kind = "mean_shift"`, `radius = 5`, `range = 15`, both required. Each pixel starts at its own position and band values and moves to the mean of the pixels within `radius` pixels and `range` band units of it, over and over, until it moves by less than OTB's default threshold or for 100 steps. The output is the band values it ends at, in float32. A nodata pixel stays nodata and is in no mean. `radius` is in output pixels, and a chunk is computed from the pixels up to `100 * radius + 1` around it.
- `smooth_terrain` takes the noise out of a lidar DEM in metres before `slope` and `contours`: `kind = "smooth_terrain"`, `strength = "medium"`, `largest_change_metres = 0.5`, both with these defaults. It keeps ditches, banks and ridges several cells wide, and is made for cells up to 2 m. See below.
- `profile_curvature` and `tangential_curvature` give how the ground bends, per metre, from the 3x3 cells of a DEM in metres around each cell, or from all cells within `distance_metres`. Profile curvature is measured down the slope and is the `pcurvature` of GRASS `r.slope.aspect`. Tangential curvature is measured across the slope and is the `tcurvature`. Convex ground is positive and concave ground negative. A window with a missing cell and a level cell are nodata. With a distance the curvatures are those of the quadratic surface with the least squares through the square window (Wood 1996), as in `r.param.scale` with `profc`, and with `crosc` times the cosine of the slope, and a distance over 1000 cells answers 400. The output is float64, continuous, and has no gray range, so a layer serving it as PNG names its own `gray` or `ramp`.
- `slope_position`, `largest_deviation` and `height_percentile` say where a cell lies in the ground around it, from a DEM in metres. See below.
- `valley_flatness` is the index of flat valley floors MRVBF of Gallant and Dowling (2003). See below.
- `geomorphon` classifies a DEM in metres into the ten common landforms of Jasiewicz and Stepinski (2013), with the class codes of GRASS `r.geomorphon`: `kind = "geomorphon"`, `search_metres = 500.0`, `flatness_degrees = 1.0`, both required. See below.
- Raster to vector ops: `contours`, lines every `interval` elevation units counted from `base` (0 when absent), one feature per level with an `elevation` property, and `polygonize`, one feature per class code of a categorical raster with a `value` property. A layer ending in either is a vector layer, and a `rasterize` after them burns the features back into a raster.
- `patches` gives each patch of a raster of classes as polygons with its size, shape and distance to the nearest patch of its class. See below.
- `forest_fragmentation` gives each forest cell of a raster of classes one of six codes for how whole the forest around it is: `kind = "forest_fragmentation"`, `forest_classes = [10.0]`, `radius = 4`, both required. `focal` with `op` `"shannon"`, `"simpson"`, `"pielou"` or `"richness"` gives the diversity of the classes in its window. See below.
- Vector ops: `vec_filter`, `vec_schema`, `vec_expression` and `vec_clip`, and `rasterize`, which burns a constant or a numeric property per feature into a raster. See below.
- `heights_from_contours`, a DEM from a layer of contour lines, with spot heights as points of the same layer: `property` is the column with the height of each feature. See below.
- Raster clip: `clip_raster`, which turns every pixel whose centre lies outside the polygons of another layer of the file into nodata, as `gdalwarp -cutline` does without `-crop_to_cutline`. See below.
- Point ops: `idw`, which grids LAS or COPC points into one raster band, `spline`, which lays a smooth surface through them, and `grid`, which grids them with one of `gdal_grid`'s algorithms. See below.
- Model ops: `onnx`, an ONNX model over a raster, in a server built with the `onnx` feature, `classifier`, a random forest trained on labelled points or polygons when the layer starts, `pca`, the principal components of the bands, `kmeans`, clusters of similar pixels, and `water_map` and `automatic_threshold`, which find the value that splits a band in two. See below.
- Image op: `topographic_correction`, which takes the shading of the terrain out of a satellite image with a DEM and the sun's angles. See below.
- Six band ops: `tasseled_cap`, the brightness, greenness and wetness of a satellite image, and `plant_water_use`, the reference evapotranspiration of a day from rasters of weather. See below.
- Hydrology ops: `flow_direction`, `flow_accumulation`, `watershed`, `stream_order`, `height_above_drainage` and `flood_depth`, each over a one-band DEM. See below.
- `stream_lines` gives the streams of a DEM as lines with their orders, length and fall, `stream_basins` the ground of each line as a polygon, and `raindrop_path` the way water takes from a point. See below.
- `carve_lines` cuts culverts and streams into a DEM so that water passes the roads that dam it. See below.
- `raise_walls` puts dikes, walls and berms on a DEM, to find out whether they keep a site dry. See below.
- `blocked_crossings` gives the points where a road crosses a stream that the DEM blocks, with the height of the dam. See below.
- `basin_report` gives the basin above a point as a polygon with its numbers, and its longest flow path as a line. `curve_number_runoff` and `class_values` read a raster of land cover classes. See below.
- `suitability` scores the bands of a raster from 0 to 1 and gives their weighted mean, and `best_areas` turns such a map into ranked polygons. See below.
- `water_hollows` gives the outline, area, volume, depth and water level of each hollow that holds water and the point where it spills over, and `hollow_depth` the depth of that water, over a one-band DEM. See below.
- Least cost ops: `cumulative_cost`, `walking_time` and `least_cost_path`, from start points over a cost raster or a DEM. See below.
- Fire ops: `fire_spread_rate`, `fire_arrival_time` and `fire_path`, the spread of a surface fire over a DEM and a layer with classes of fuel. See below.
- Solar op: `solar_energy`, the clear sky energy or the hours of direct sun of one day over a one-band DEM. See below.
- `solar_energy_of_period` gives the clear sky energy from one date to another, such as a year. See below.
- `horizon_report` gives a point with the height of the horizon in each direction and the hours of sun there. See below.
- Soil loss op: `ls_factor`, the slope length and steepness factor of the soil loss equation RUSLE over a one-band DEM. See below.
- Wet and unstable slopes: `wetness_index`, where the ground stays wet, and `landslide_rain`, the steady rain at which thin soil slides, each over a one-band DEM. See below.
- `runoff` gives the water depth and the flow at the end of a storm over a one-band DEM. See below.
- `groundwater_level` gives the level of the groundwater in one layer of ground, and `groundwater_pollution` the spread of a dissolved pollutant in it. See below.
- Fan-in: several `input` entries, each with its own op chain, joined by `mosaic`, a `combine` of two or more inputs, `pansharpen` or an `onnx` model with several inputs, with an optional chain after the join.

Every `url` a source takes, and every STAC asset href, may name an object in cloud storage: `s3://bucket/key`, `gs://bucket/key` or `az://container/key`. Credentials come from the environment and the machine, never from the layer file. S3 takes `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and `AWS_SESSION_TOKEN`, a web identity token file, or the container's or instance's role, and `AWS_REGION`, `AWS_ENDPOINT` with `AWS_ALLOW_HTTP=true` for an S3-compatible server, and `AWS_REQUEST_PAYER=requester` for a requester-pays bucket. `~/.aws/credentials` and `AWS_PROFILE` are not read. A public bucket reads unsigned only with `AWS_NO_SIGN_REQUEST=YES`, as in GDAL, and an S3 read that fails for want of credentials names that variable. Google Cloud Storage takes `GOOGLE_SERVICE_ACCOUNT` or `GOOGLE_SERVICE_ACCOUNT_KEY`, and Azure `AZURE_STORAGE_ACCOUNT_NAME` with `AZURE_STORAGE_ACCOUNT_KEY` or a service principal's `AZURE_STORAGE_CLIENT_ID`, `AZURE_STORAGE_CLIENT_SECRET` and `AZURE_STORAGE_TENANT_ID`. These are the variables object_store 0.14 reads.

Source behaviour:

- `stac` searches items per pulled window and follows `next` links to the end of the results. Each item's CRS comes from the STAC projection extension as GDAL's STACIT driver reads it: the first of `proj:code`, `proj:epsg`, `proj:wkt2` and `proj:projjson`, each taken from the asset before the item properties. A WKT2 or PROJJSON CRS without an EPSG id is used by its definition. An item with an asset that has none of the four is skipped, as GDAL skips the asset. An item whose assets give different CRSs, or a `proj:code` of an authority other than EPSG such as `ESRI:102001`, fails the search that finds it, at startup or on a later pull. The newest item's CRS is the layer's, and items in another CRS are warped onto its grid. The `composite` key picks how the items combine band by band: `latest` (the default, newest item first), `mean`, `median`, `min`, `max`, `percentile`, `stddev`, `count` or `gapfill`. `mean`, `min`, `max`, `stddev` and `count` fold item by item, so peak memory is one batch of parallel item reads however many the search returns. `median` and `percentile` need every value at a pixel at once, so they read the window in horizontal strips under a fixed value budget. The `assets` may differ in pixel size, like Sentinel-2's 10 m `red` and 20 m `scl`. The layer's grid is then the finest asset's, and each item's coarser assets are resampled onto it before the composite by each asset's value kind. `item_mask = { asset = "scl", valid_values = [4.0, 5.0, 6.0] }` masks each item before the composite. The named asset is read with each item on the layer's grid, nearest, and where its code is nodata or not in `valid_values` that item has no value in any band. Every composite skips those values, `latest` taking the newest item with a value, and a pixel masked in every item is nodata. The mask asset is not a band of the layer, so `median` and the other blending composites stay allowed over the `assets`. A `mask` op, by contrast, masks the composite. See `examples/stac_tiles.rs` for Copernicus DEM hillshade.
- `composite = { gapfill = { longest_gap_days = 30 } }` on a `stac` source fills the holes clouds leave on one date from the dates around it:

  ```toml
  [[layer]]
  name = "ndvi-15-june"
  source = { kind = "stac", api = "https://earth-search.aws.element84.com/v1", collection = "sentinel-2-l2a", assets = ["red", "nir"], bbox = [7.2, 46.9, 7.3, 47.0], datetime = "2024-06-15T00:00:00Z", composite = { gapfill = { longest_gap_days = 30 } }, item_mask = { asset = "scl", valid_values = [4.0, 5.0, 6.0] } }

  [[layer.op]]
  kind = "bandmath"
  expr = "(b1 - b0) / (b1 + b0)"
  min = 0.0
  max = 1.0
  ```

  A cell that is clear on the date keeps its value. Any other cell gets the straight line between the nearest clear date before and the nearest one after, weighted by the days to each. `datetime` names the date, `2024-06-15T00:00:00Z` or an interval within one UTC day. `t` on a request names another one, always as an interval, `2024-06-20T00:00:00Z/2024-06-21T00:00:00Z`, and one over several dates answers 400. No scene has to exist on that date. `longest_gap_days` has no default. It is the number of days from the clear date before the hole to the clear date after it, at least 2, and a cell with a longer gap is nodata. So is a cell with no clear date on one side: nothing is extended past the first or the last clear date. A cell is clear on a date when every band has a value there, so all bands of a filled cell come from the same two dates. The layer has one band more than its assets, the last, with the days to the nearest clear date: 0 where the cell was clear on the date, 1 or more where it was filled, `b2` in the example. Categorical assets are refused, since a line between two class codes is another class. Cloud edges and shadows the mask misses go into the filled values as well.

  On 31 Sentinel-2 dates over one site of fields, meadows and woods in one summer, the NDVI of cells hidden and then filled had a median error of 0.04 for gaps up to 30 days and 0.06 for gaps of 31 to 60 days, and one cell in ten was wrong by more than 0.16. The large errors come from thin cloud that SCL marks as clear, and from fields that grow or are cut between the dates. That is too much for fine comparisons of single fields. The edge of a filled hole can show, since fields change between the dates.

  In another CRS a tile or an export blends neighbouring cells, so a number of days above 0 there means a filled cell is part of the value. At a coarser resolution each scene is read from its overviews and masked before the fill, so there 0 days does not mean that every fine cell was clear: the overview has the cloud of a few cells averaged in, and the mask is read at one point of each coarse cell. Read the source's resolution where that matters.

  `days_band = false` beside `longest_gap_days` leaves the days band out. `kmeans`, `pca`, `classifier`, `topographic_correction`, `onnx`, `mean_shift` and a `pansharpen` fan-in use every band as a measurement, so a layer that would hand them the days fails at startup. A `bandmath` before them also drops the days, since it writes one band. Ops that take one band, such as `slope`, need one of the two as well, and `focal` and other ops that treat each band alone also change the days. `ramp` colours the asset of a layer with one asset. `chips`, `segment` and `export` take all bands, the days last, so set `days_band = false` for training chips and segments.

  The layer covers its `bbox` and is nodata past it, where other `stac` layers go on. At startup, and once for each other date in `t`, it searches that box for `longest_gap_days - 1` days on each side of the date. Over 1000 scenes in that search fail the layer at startup, or the request that names the other date. Sentinel-2's two satellites pass every 5 days, so a site of a few kilometres, with one to four scenes each time, reaches that at a `longest_gap_days` of 600 or more, and a box of 2 by 2 degrees at 46 degrees north, with 12 to 18, at 140 to 200.
- `sas_token` on a `stac` source reads files in Azure storage that need a shared access signature, such as Planetary Computer's: `sas_token = { url = "https://planetarycomputer.microsoft.com/api/sas/v1/token/sentinel-1-rtc", storage_host = "sentinel1euwestrtc.blob.core.windows.net" }`, the last part of `url` being the collection. The url answers with JSON of a `token` and its `msft:expiry`. The token is appended to each asset request to `storage_host`, the host of the asset urls with its port if they have one. An asset on another host is requested without it. All of the source's readers have the same token, and it is replaced a minute before it expires. Without the key such a file fails with status 409. When the token url or the storage refuses, the error says that the collection may require an account. Planetary Computer's `sentinel-1-rtc` is marked as requiring one, but its token url answered without one in December 2026.
- `cog` fetches only the tiles a pull touches, from the file overview nearest the request, single- or multi-band, in the file's sample format: `source = { kind = "cog", path = "dem.tif" }`, or `url = "https://example.com/dem.tif"` in place of `path` for a file on a server that answers range requests. Range requests over a url carry `If-Match` with the ETag of the file opened, or `If-Unmodified-Since` with its Last-Modified when the ETag is weak or missing, and every response must carry the same ETag or Last-Modified and file size, so a file replaced on the server fails the tiles not yet cached instead of serving wrong pixels. A url with neither header, or with no Content-Length, fails at startup. `poll_seconds = 60` checks the file for a new version at that interval, see below. It reads strips or tiles, either interleave, classic TIFF and BigTIFF, uncompressed, LZW, deflate, ZSTD, PackBits, LZMA, 8 bit JPEG and WebP blocks, and GDAL's internal masks. Samples of 1 to 7 bits read as u8, 9 to 15 bits as u16, as GDAL reads NBITS, and 16 bit floats as f32. A south-up file reads north-up. Pixels that are not square and rotated geotransforms read on a square north-up grid, see below. A local file takes its CRS from the `.aux.xml` beside it when that names an SRS, and its nodata from there when the file has no GDAL_NODATA, as GDAL does. Int64, UInt64, CInt16, CInt32, CFloat32 and CFloat64 samples are read for copying only, see below. Each of these fails at startup, naming the reason: CFloat16 samples, LERC, CCITT and 12 bit JPEG blocks, ground control points with no geotransform, RPCs with no geotransform unless the source names `rpc`, no geotransform at all, a geotransform only in the `.aux.xml`, and integer samples under a mask with no nodata, where the layer's `nodata` has to name one. `.ovr` and `.msk` files beside it are not read. `geoplumb info` opens all of these but the CFloat16, LERC, CCITT and 12 bit JPEG ones, and prints a rotated geotransform, the number of ground control points or `rpc: yes` where the file has no plain geotransform. For RPCs from the GeoTIFF tag, a `.RPB` or an `_rpc.txt` it also prints the grid `gdalwarp -rpc` picks with no options, in EPSG:4326 at height 0.
- `rpc` on a `cog` source serves a satellite image on a map grid through its RPC model, as `gdalwarp -rpc -et 0` does: `source = { kind = "cog", path = "scene.tif", rpc = { dem = "glo30", dem_crs = "EPSG:4326+3855", crs = "EPSG:32632" } }`. The coefficients come from an `.RPB`, a DigitalGlobe `<isd>` XML or an `_RPC.TXT` beside the image, else from the GeoTIFF RPC tag. `crs` is the CRS the layer serves, EPSG:4326 by default, and its extent and pixel size are the ones gdalwarp picks. `dem` names another layer, which must be one source with no op and no `work_area`. `dem_crs` is required with it and gives the DEM's vertical datum: `EPSG:4326+3855` for heights above EGM2008, `EPSG:4979` for heights above the ellipsoid. A CRS of heights alone, such as `EPSG:3855`, fails at startup. A geoid grid missing from PROJ's search directories fails at startup, see [PROJ grids](#proj-grids). `dem_interpolation` is `near`, `bilinear` (the default) or `cubic`, `dem_missing_value` is the height used where the DEM has none, and `height` and `height_scale` are GDAL's `RPC_HEIGHT` and `RPC_HEIGHT_SCALE`. The height of the geoid is added in metres, also when the vertical part of `dem_crs` is in feet. Without `dem`, `height` is a constant height over the whole image. DEM cells that are NaN count as missing, see `DESIGN.md`. Continuous bands are resampled bilinearly, or with `resampling = "cubic"` by gdalwarp's `-r cubic`, which is OTB's `bco` away from the image's edges. Categorical bands are resampled by nearest pixel. In an integer image of several bands a pixel is nodata only where every band equals `nodata`. `resolution = 10` sets the pixel size in the units of `crs`, with pixel edges at its multiples, as gdalwarp's `-tr 10 10 -tap`. Images with the same `crs` and `resolution` have one pixel grid, so a `mosaic` joins them without resampling them again. Peak bands, a mask with no nodata, `url` and `poll_seconds` fail at startup. At each zoom the image is read from the overview, and resampled with the kernel scale, gdalwarp picks for the whole scene, see `DESIGN.md`.
- `dimap` serves a Pleiades, Pleiades Neo or SPOT 6/7 sensor product as one `rpc` layer: `source = { kind = "dimap", path = "DIM_x.XML", rpc = { crs = "EPSG:32632" } }`. It takes `value_kind`, `nodata` and the `rpc` table of a `cog` source, and `rpc` is required. The DIM must be DIMAP v2 with `Raster_Data` and a `METADATA_PROFILE` of `PHR_SENSOR`, `S6_SENSOR`, `S7_SENSOR` or `PNEO_SENSOR`. Its GeoTIFF tiles, or `.JP2` tiles, are placed at `NTILES_SIZE` steps, and `MS-FS` and `PMS-FS` products take bands 1 to 3 from the RGB file and 4 to 6 from the NED file. The RPCs come from the DIM's `RPC Model` component. With no `height` and no `dem` the height is the DIM's `Dataset_Extent/Center/H`, or 0 where the DIM has none. A missing tile, RPC file or value, tiles with different sample formats and a positive tile overlap fail at startup. The mosaic has overviews only where every tile has overviews of half its size, see `DESIGN.md`. `geoplumb info DIM_x.XML` prints the size, bands, sample format, tiles, overviews and the rpc grid `gdalwarp -rpc` picks with no options.
- `toa_reflectance = true` on a `dimap` or `til` source serves top-of-atmosphere reflectance as float32 in place of the file's pixels, as OTB's `OpticalCalibration -level toa -clamp false` does: `source = { kind = "dimap", path = "DIM_x.XML", nodata = 0, toa_reflectance = true, rpc = { crs = "EPSG:32632" } }`. Pixels are converted before they are resampled, and values above 1 are kept. A Pleiades or SPOT 6/7 DIM gives each band's `GAIN`, `BIAS` and solar irradiance, the sun elevation at the scene's center and the date. A product with `RADIOMETRIC_PROCESSING` `REFLECTANCE` holds surface reflectance times 10000, which its DIM's `Band_Reflectance` and `Band_Radiance` convert back to radiance first. `DISPLAY` and `SEAMLESS` products and Pleiades Neo fail at startup. A `til` source reads `absCalFactor`, sun elevation and date from the `.IMD` of a 16 bit WorldView 2 or QuickBird product, and fails for another satellite, a `radiometricEnhancement` other than `Off` and a QuickBird product generated before 2003-06-06.
- `til` serves a WorldView or QuickBird `.TIL` mosaic as one `rpc` layer: `source = { kind = "til", path = "x.TIL", rpc = { crs = "EPSG:32632" } }`, with the same fields as `dimap`. The image size comes from the `.IMD` or `<isd>` XML of the `.TIL`'s name, the GeoTIFF or JPEG 2000 tiles from `TILE_<n>.filename` at their `ULColOffset` and `ULRowOffset`, and the RPCs from the `.RPB` or `<isd>` XML. Overviews and `geoplumb info` follow `dimap`.
- `sentinel1` serves a Sentinel-1 GRD product as calibrated backscatter on a map grid: `source = { kind = "sentinel1", path = "S1A_IW_GRDH_….SAFE", polarisations = ["VV", "VH"], calibration = "sigma0", ortho = { dem = "glo30", dem_crs = "EPSG:4326+3855", dem_missing_value = 0, crs = "EPSG:32632" } }`. `path` is the `.SAFE` directory, with ESA's file names or the short ones of the Planetary Computer archive (`iw-vv.xml`). `polarisations` are the bands in order. `calibration` is `sigma0`, `beta0` or `gamma0`, for the ellipsoid without slopes. Values are linear power as float32, so put `10 * log(b0) / log(10)` in a `bandmath` last for decibels. The thermal noise is subtracted, or kept with `remove_noise = false`, and a product whose processor already subtracted it is left alone. Values below 0 stay, and pixels without a value or a noise estimate are nodata. `ortho` has the keys of the `rpc` table. `url = "https://…/S1A_IW_GRDH_….SAFE"` in place of `path` reads the product from an archive, and `item = "https://…/items/S1A_IW_GRDH_…"` takes the product whose `manifest.safe` is an asset of that STAC item. The annotation files are read whole at startup, a few MB, and of the images only the tiles under each pull, with the same ETag rules as `cog`. The file names come from the manifest: ESA's names, the same with `-cog` as in the Copernicus Data Space, or the short ones of Planetary Computer and AWS. A 403 for a name moves on to the next, because S3 answers 403 for a missing file to a caller without list permission, and startup fails with the 403 when no name is found. `sas_token` works as on `stac`, for Planetary Computer `{ url = "https://planetarycomputer.microsoft.com/api/sas/v1/token/sentinel-1-grd", storage_host = "sentinel1euwest.blob.core.windows.net" }`. `orbit = "S1A_OPER_AUX_POEORB_….EOF"` replaces the annotated orbit with the state vectors of a local RESORB or POEORB file, such as those of the public bucket `s1-orbits`. A file of another satellite, one that does not cover the annotated orbit, or one with a state vector there whose `Quality` is not `NOMINAL` fails at startup. `dem_missing_value = 0` puts the sea at the geoid. Without it a pixel with no DEM is nodata, and without `dem` the image lies at `height`. A slice is about 250 by 170 km, so `dem` is usually a `vrt` over some twelve GLO-30 tiles. IW, EW and stripmap GRD products from IPF 2.90, of March 2018, or later are read. An older one, an SLC product, a missing polarisation and an annotation that does not fit its image fail at startup. ESA's original products have no overviews, so a zoomed out tile reads the whole image, until `gdaladdo -ro -r rms measurement/<file>.tiff 2 4 8 16 32 64` writes an `.ovr` beside each. It has to be `rms`, because the pixels are amplitudes and `average` loses power. Consecutive slices of one pass meet at one image line, and a `mosaic` of `sentinel1` inputs with the same `resolution` joins them, see below. `geoplumb info <product>.SAFE` prints the mode, pass, time, processor version, polarisations, image size, overviews and the layer's grid in EPSG:4326 at height 0.
- `geojson` reads a feature collection whole at startup, then simplifies it per level and clips it to the pulled window. Its CRS is the one the `crs` member names, as GDAL reads it, and EPSG:4326 without one. A `crs` member naming a CRS projicio cannot read fails startup.
- `gpkg` reads a GeoPackage feature table tile by tile through the file's rtree index, decoding only the rows a pull touches, then simplifies and clips them like `geojson`: `source = { kind = "gpkg", path = "parcels.gpkg", table = "parcels", crs = 4326 }`. `table` defaults to the first feature table and `crs` to the table's srs: its EPSG code where the organization is EPSG and the code equals the `srs_id`, as GDAL reads it, else its WKT definition. An srs whose definition projicio cannot read, such as GDAL's `undefined`, needs a `crs`. A file without the rtree is refused.
- `geoparquet` reads a GeoParquet file row group by row group, from a local `path` or a `url` that answers range requests, with the same ETag rules as `cog`: `source = { kind = "geoparquet", path = "buildings.parquet" }`. The primary geometry column of the `geo` metadata has to be WKB. A pull reads only the row groups whose bbox covering column statistics touch its window, and every row group when the file has no covering column, then decodes and clips the rows like `gpkg`. Feature ids are row numbers from 0, as OGR numbers them. `crs` defaults to the column's PROJJSON crs, OGC:CRS84 when the metadata has none, read as `EPSG:4326` in lon/lat order. A crs of `null` needs a `crs`. The extent is the column's `bbox`, or the union of the covering statistics, and a file with neither is refused. Properties come from boolean, integer, float and string columns. Columns of other types, such as dates, binary, lists and structs, are left out.
- `shapefile` reads a shapefile whole at startup and serves it like `geojson`: `source = { kind = "shapefile", path = "parcels.shp" }`. The `.shx` and `.dbf` beside the `.shp` are required, with uppercase extensions when the `.shp` has one. The `.shp` and every file beside it are opened without following symlinks, and a symlink at any of them fails startup naming it. The crs is the EPSG code the `.prj`'s outer `PROJCS` or `GEOGCS` names, not one of an inner node. A `.prj` with no EPSG authority there, as ESRI writes them, takes the one EPSG code projicio identifies it as at confidence 90 or more, as GDAL's `FindBestMatch` does. A `.prj` that matches no single code is read as a CRS without a code. A missing `.prj` needs `crs = 32633` in the source. Multi-part polygons become multipolygons, each hole going to the outer ring before it. Attributes keep their dBase type: text, logical, date as `YYYY-MM-DD`, and a numeric column reads as integers when every value in it is whole, otherwise as floats. Text is decoded the way GDAL picks the encoding: the first line of a `.cpg` beside the `.dbf`, else the language driver id in the `.dbf` header (87, GDAL's default, is ISO-8859-1), else UTF-8. An encoding geoplumb has no decoder for, such as the DOS code page CP437, fails startup naming it, and text that is not UTF-8 in a file declaring nothing fails too. A multipatch record fails startup.
- `filegdb` reads one layer of an Esri file geodatabase whole at startup, in pure Rust, as GDAL's OpenFileGDB driver reads it: `source = { kind = "filegdb", path = "parcels.gdb", layer = "parcels" }`. `layer` may be left out when the geodatabase holds one layer. The layers are the tables `GDB_SystemCatalog` lists, without the `GDB_` and `VAT_` tables GDAL hides. Deleted rows are skipped, and `.gdbtable` versions 3 and 4 are read, 64-bit object ids included. The CRS is the ESRI WKT of the geometry field, read as a shapefile's `.prj` is, and a layer with Esri's unknown coordinate system needs a `crs`. Lines read as multilinestrings and polygons as multipolygons, as GDAL returns them. A polygon's rings are nested by containment as GDAL's `organizePolygons` nests them: largest first, each ring inside the smallest larger ring whose envelope holds it and that holds its first vertex, or its next vertex or segment middle when that one lies on the other ring. A ring inside a hole is an island of its own. Z and M values are dropped. Fields keep their types: 16, 32 and 64-bit integers, 32 and 64-bit floats, text in UTF-8 or UTF-16, and GUIDs and XML as text. Dates, times and datetimes read as ISO 8601 text to the nearest second, a datetime with `+00:00` when the layer's definition marks it UTC or with its stored offset. Binary fields and inline rasters are left out. Curved segments, multipatches, layers stored in Esri's Compressed Data Format or Smart Data Compression, and a `.gdbtablx` whose map of missing row blocks is in a layout GDAL does not read fail startup naming them.
- `flatgeobuf` reads a FlatGeobuf file window by window through its packed Hilbert R-tree, decoding only the features whose envelopes touch the pulled window, then simplifies and clips them like `geojson`: `source = { kind = "flatgeobuf", path = "parcels.fgb" }`, or `url = "https://example.com/parcels.fgb"` in place of `path` for a file on a server that answers range requests, under the same ETag rules as a `cog` url. Reads go in 64 KiB blocks, which a url shares through the range cache. `crs` defaults to the header's: its EPSG code where the organization is EPSG or missing, as GDAL reads it, else its WKT. A header with neither needs a `crs`. Feature ids are the feature's position in the file. Properties take the header's column types: the integer types read as integers, `Float` and `Double` as floats, `Bool` as a boolean, `String`, `Json` and `DateTime` as text, a column a feature holds no value for as null, and `Binary` columns are dropped. Z and M values are dropped. A file without a spatial index, with curve, TIN or polyhedral geometries, or with per-feature columns is refused.
- `esrijson` reads an Esri JSON feature set, the answer of an ArcGIS Server query with `f=json`, whole at startup, as GDAL's ESRIJSON driver reads it: `source = { kind = "esrijson", path = "parcels.json" }`, or `url = "https://example.com/arcgis/rest/services/Parcels/FeatureServer/0/query?where=1%3D1&outFields=*&f=json"` in place of `path`. When the answer sets `exceededTransferLimit` and the url names no `resultOffset`, the next pages are asked for with `resultOffset`, and with `resultRecordCount` set to the first page's feature count where the url names none, until a page no longer sets it. Fields come from `fields` with GDAL's types for the Esri ones, every other type as text, or all as text from `fieldAliases`. A response with neither has its fields guessed from the attribute values as GDAL's GeoJSON driver guesses them, a nested object flattened to `<key>.<member>` fields GDAL leaves empty, a field of mixed values read as JSON text, and the fields ordered so each feature's attributes keep their order. `esriFieldTypeDate` milliseconds read as UTC text. `crs` defaults to the `spatialReference` of the response, or of the first feature's geometry where the response has no `geometryType`: `latestWkid`, else `wkid`, looked up as an ESRI code from 53001 when EPSG has none, else `wkt`. A deprecated code reads as its replacement where proj.db's `deprecation` table lists exactly one, as GDAL reads it. Rings are nested by containment as GDAL's organizePolygons nests them, a ring that touches itself to enclose a hole split into shell and hole. Z and M values are dropped.
- `kml` reads one layer of a KML file, or of the first `.kml` in a KMZ archive, whole at startup and serves it like `geojson`: `source = { kind = "kml", path = "sites.kml", layer = "harbour" }`. Layers are named as GDAL's LIBKML driver, the one `ogrinfo` opens a `.kml` with, names them: a Document holding placemarks of its own is a layer named after its `<name>` or the file stem, and every Folder and nested Document is a layer of its own placemarks, named after its `<name>` with surrounding spaces cut, else `Layer<n>` for its position among its parent's features, with ` (#2)`, ` (#3)` and so on after a name an earlier layer has, ignoring ASCII case. `layer` defaults to the first one, and a layer without a placemark with geometry fails startup. The crs is `EPSG:4326`. Point, LineString, LinearRing (read as a line), Polygon with its inner boundaries and MultiGeometry placemarks are read, a MultiGeometry as the multi type its members share, else as a collection. Altitudes are dropped, and a Model, `gx:Track` or `gx:MultiTrack` fails startup. Every placemark has a `Name` and a `description` property from its `<name>` and `<description>`, as LIBKML reads them. The other fields are LIBKML's: the SimpleFields of the layer Document's Schemas, else those of the root Document's Schema each placemark's first SchemaData names, `int`, `short` and `ushort` read as integers, `uint` as 64-bit integers, `float` and `double` as floats, `bool` as a boolean and any other type as text, else each `<Data>` name as a text field, with characters other than letters, digits and `_` turned into `_`. A field named like one of LIBKML's own (`id`, `Name`, `timestamp` and so on) gets a `2` after it, and a value a placemark does not hold is null. A typed value that does not parse in the layer read fails startup, and an empty one is null where GDAL reads 0. Only that layer's placemarks are read, so a bad placemark in another layer does not fail startup. LIBKML's per-placemark fields `id`, `timestamp`, `begin`, `end`, `altitudeMode`, `tessellate`, `extrude`, `visibility`, `drawOrder` and `icon` are not read, nor are ground overlays and network links. A root Document holding network links and no placemark, as the `doc.kml` `ogr2ogr -f LIBKML` writes into a KMZ, fails startup naming the linked files. The `.kml` in a KMZ fails startup past 256 MiB inflated, and so does any file with elements nested more than 256 deep. A KMZ's SchemaData is read as in a KML file, where LIBKML drops it when the Schema is in the root Document. A file that is not UTF-8 fails startup.
- `osm` reads one of the five layers GDAL's OSM driver gives from an OpenStreetMap `.osm.pbf`, whole at startup, with the layers, fields and area rules of GDAL's default `osmconf.ini`: `source = { kind = "osm", path = "liechtenstein.osm.pbf", layer = "multipolygons" }`. `layer` is `points`, `lines`, `multilinestrings`, `multipolygons` or `other_relations`, and the crs is `EPSG:4326`. `points` are the nodes with a tag other than `created_by`, `converted_by`, `source`, `time`, `ele` and `attribution`. A closed way is an area when it has a key of `aeroway`, `amenity`, `boundary`, `building`, `craft`, `geological`, `historic`, `landuse`, `leisure`, `military`, `natural`, `office`, `place`, `shop`, `sport` or `tourism`, or `highway=platform` or `public_transport=platform`, unless it has `area=no`, and any closed way with `area=yes` is one. `lines` are the tagged ways of two or more nodes that are not areas. `multipolygons` are the relations of type `multipolygon` or `boundary` and the area ways with a tag other than `area`, `created_by`, `converted_by`, `note`, `todo`, `fixme` and `FIXME`, except an area way that is the outer ring of such a relation. A relation's rings are its closed member ways and its open ones joined end to end, nested by containment as GDAL's `organizePolygons` nests them, whatever their roles, and a relation with a member way the file lacks is left out. A relation tagged only with its type takes the tags of its first tagged outer way. `multilinestrings` are the relations of type `multilinestring` or `route`, and `other_relations` every other relation as a collection of its member nodes and ways, an area way as a polygon. Member ways with the role `subarea` are skipped, as are nodes a way names that the file lacks. Each layer has the text fields `osm_id`, `osm_way_id` in `multipolygons` for a feature built from a way, the layer's `attributes` from `osmconf.ini`, and `other_tags`, the remaining tags as `"key"=>"value"` pairs without `created_by`, `converted_by`, `source`, `time`, `ele`, `note`, `todo`, `fixme`, `FIXME`, keys starting `openGeoDB:` and, outside `points` and `lines`, `area`. `lines` also has the integer `z_order` of `osmconf.ini`'s `z_order_sql`. Way vertices are rounded to 1e-7 degrees, as GDAL stores them, and points keep the file's precision. Blobs compressed other than with zlib fail startup. The file is held in memory while the layer is built, which suits a city or country extract and not a continent.
- `mvt`, `mbtiles` and `pmtiles` read one layer of a vector tileset as GDAL's MVT, MBTiles and PMTiles drivers read it: `source = { kind = "pmtiles", path = "roads.pmtiles", layer = "roads" }`. `mvt` names a zoom level directory such as `tiles/14`, `mbtiles` and `pmtiles` a file, which is read at its maximum zoom: the metadata's `maxzoom` for MBTiles, else the highest zoom in its `tiles` table, and the header's for PMTiles. `layer` may be left out when the tileset holds one. A pull reads and decodes only the tiles under its window, and a chunk at the base resolution is one tile. Each tile's copy of a feature is a feature of its own, clipped to its tile without the buffer, and a copy clipping leaves empty is dropped, as GDAL does. Feature ids are GDAL's FIDs. The CRS is `EPSG:3857`. Fields come from the metadata's `vector_layers`: `Number` reads as a float, or as an integer when the tilestats saw only integers, `Boolean` as a boolean and other types as text, after an `mvt_id` field with the tile's feature id. A directory without `metadata.json` takes its layers and fields from its first 1000 tiles. Geometries are the multi type tilestats names, else each tile's mix of single and multi types. Tiles may be gzip-compressed, PMTiles tiles also zstd-compressed. A layer whose metadata lists no fields while its tiles carry attributes, which GDAL reads into one `json` field, and a `metadata.json` with a tiling scheme other than web mercator fail startup.
- `gpx` reads one of the layers GDAL's GPX driver gives a GPX file, whole at startup: `source = { kind = "gpx", path = "ride.gpx", layer = "track_points" }`. The layers are `waypoints`, `routes`, `tracks`, `route_points` and `track_points`, `layer` is required, and the crs is `EPSG:4326`. Waypoints and route and track points are points, a route a line and a track a multilinestring of its segments. A point without both `lat` and `lon` is left out, as GDAL leaves it out, and so is an empty track segment, where GDAL keeps an empty part. The fields are GDAL's at its defaults, in its order: `track_fid`, `track_seg_id` and `track_seg_point_id` or `route_fid` and `route_point_id`, counted from 0 as GDAL counts them, then `ele`, `time`, `magvar`, `geoidheight`, `name`, `cmt`, `desc`, `src`, the links, `sym`, `type`, `fix`, `sat`, `hdop`, `vdop`, `pdop`, `ageofdgpsdata` and `dgpsid` for points, and `name`, `cmt`, `desc`, `src`, the links, `number` and `type` for routes and tracks. The links are `link1_href` to `link2_type`, GDAL's two, and a GPX 1.0 file gives points `url` and `urlname` in their place and track points `course` and `speed`. `time` is ISO 8601 text with milliseconds where they are not zero and the time zone as written. When the file declares `xmlns:ogr` or has an `<extensions>` element directly in a waypoint, route, track or `<metadata>` in its first MiB, which is where GDAL 3.13 looks, each child of a feature's `<extensions>` is a field named after the element with `:` turned into `_`, an integer, a float or text as its values read, an element with child elements reading as their markup, which GDAL keeps as text. Z values are dropped, though `info` prints the Z geometry type GDAL declares. A file that is not UTF-8 fails startup.
- `gml` reads one feature type of a GML file, such as a WFS GetFeature response saved to a file, whole at startup, as GDAL's GML driver reads a file with no `.gfs` or `.xsd` beside it: `source = { kind = "gml", path = "parcels.gml", layer = "parcel" }`. Every element under a `featureMember`, `featureMembers`, `member` or other element whose name ends in `member` or `members` is a feature, and its element name is its layer, in the order the file first holds them. `layer` may be left out when the file holds one. Fields come from the feature's leaf elements, named after the element, or after its whole path joined with `|` when a field has the name already, typed from every value as GDAL types them: `Integer`, `Integer64`, `Real`, `Integer(Boolean)` for `true` and `false`, `Date`, `Time`, `DateTime` and `String`, and a list of each when an element repeats in a feature, read as a JSON array. An element with a `uom` gets a `<name>_uom` field, an empty element is null unless it has a `value` attribute, and one marked `xsi:nil="true"` is null. A WFS response, or a file whose first 4 KB hold a `gml:id`, gets a `gml_id` field first, and else one with `fid` attributes gets `fid`. A feature's last geometry element is its geometry, or the one in a `<geometry>` element, and the layer's geometry type is the one its features share, else `Geometry`, a polygon layer with a multipolygon being `Geometry` too, as GDAL merges them. The crs is the srsName every feature's geometry gives, or the one of the collection's `boundedBy` envelope, and `crs` in the source overrides it: `crs = "EPSG:25832"`. Coordinates are swapped to longitude first for an srsName other than `EPSG:<code>` whose crs lists latitude or northing first, so `urn:ogc:def:crs:EPSG::4326` and `http://www.opengis.net/def/crs/EPSG/0/4326` are read latitude first and `EPSG:4326` longitude first, as GDAL reads them. `EPSG:`, `urn:ogc:def:crs:EPSG:`, `http://www.opengis.net/def/crs/EPSG/0/`, `epsg.xml#`, CRS84 and `osgb:BNG` srsNames are read, CRS84 as `EPSG:4326`, and a layer whose srsName is in another form has no crs, so it needs `crs`. `Point`, `LineString`, `LinearRing`, `Polygon`, `Box`, `Envelope`, `MultiPoint`, `MultiLineString`, `MultiCurve`, `MultiPolygon`, `MultiSurface`, `CompositeSurface`, `MultiGeometry`, `Curve` with `LineStringSegment`s, `CompositeCurve`, `Ring`, `Surface` with `PolygonPatch`es, `OrientableCurve` and `OrientableSurface` are read from `coordinates`, `pos`, `posList` or `coord`. Z values are dropped, though `info` prints the Z geometry type GDAL declares. A circular arc, a triangle, a solid or a topology fails its layer, and so does a geometry that does not parse, where GDAL stops reading the layer there. GDAL fetches the schema a WFS response names from the server and reads a `.gfs` or `.xsd` beside the file when there is one, so compare with `-oo DOWNLOAD_SCHEMA=NO` and without those files. WFS join responses, CityGML, AIXM and the Finnish MTK format are not read, nor are gzipped files, and a file that is not UTF-8 or nests elements more than 63 deep fails startup.
- `sqlite` reads one table or view of a SQLite or SpatiaLite database whole at startup, as GDAL's SQLite driver reads it: `source = { kind = "sqlite", path = "parcels.sqlite", layer = "parcels" }`. `layer` may be left out when the database lists one. The layers are those GDAL lists: the tables in `geometry_columns` of an OGR-style or SpatiaLite database in row order, SpatiaLite views from `views_geometry_columns`, or every table and view by name when the database has no `geometry_columns`. A name matches in any case. Geometry is read as the column's `geometry_format` or SpatiaLite type names it: SpatiaLite blobs, compressed ones included, WKB, WKT or FGF. A column declared `BLOB_<type>_<dimension>...` is a geometry column, as GDAL reads one. A column declared WKB whose first blob is SpatiaLite reads as SpatiaLite, as GDAL reads it, and a value that decodes as neither has no geometry. A table with several geometry columns reads the first. Rings keep their stored order, the first as the shell. Fields are typed by the first row's storage class and then the declared type, with STRICT and the CHECK constraints GDAL writes, and values stored in another class are parsed as OGR parses them. Columns declared `JSONINTEGERLIST`, `JSONINTEGER64LIST`, `JSONREALLIST` and `JSONSTRINGLIST` read as lists from JSON or OGR's `(count:items)` text. Binary fields are left out of the properties. `crs` defaults to the layer's srid in `spatial_ref_sys`, read from `srtext`, or for a SpatiaLite 2 or 3 database from the EPSG code, then `srs_wkt`, then `proj4text`. Z and M values are dropped
- `mapinfo` reads a MapInfo native `.tab` or a `.mif` with its `.mid` whole at startup, as GDAL's MapInfo File driver reads them: `source = { kind = "mapinfo", path = "parcels.tab" }`. Fields keep the MapInfo types GDAL maps: `Char` as text, `Integer` and `SmallInt` as integers, `LargeInt` as a 64 bit integer, `Decimal` and `Float` as reals, `Date`, `Time` and `DateTime` as text, and `Logical` as a boolean. Text is decoded from the file's `Charset` as GDAL decodes it, and bytes that are not UTF-8 under `Neutral` or `UTF-8` read as U+FFFD, where GDAL passes them through. Arcs, ellipses, rectangles and rounded rectangles are lines and polygons with GDAL's vertices, text objects, font points and custom points are points, and styles and text strings are dropped. A TAB region's holes are the ones its sections name, and a MIF region's rings are nested as GDAL's organizePolygons nests them. The CRS is GDAL's reading of the CoordSys, under the EPSG code GDAL gives it where that code's definition is the same, such as EPSG:2154 for Lambert-93. A NonEarth file, which GDAL reads as an engineering CRS, needs a `crs`. A record, object or geometry GDAL stops the layer at fails startup. Seamless, view, raster, WMS and `Type DBF` tables fail startup naming their kind. GDAL 3.13.3 applies a MIF multipoint's x transform to its y, and drops the last letter of every `WindowsHebrew` string, where geoplumb does neither.
- `dxf` reads an AutoCAD `.dxf`, text or binary, whole at startup, as GDAL's DXF driver reads its `entities` layer with default options: `source = { kind = "dxf", path = "plan.dxf", crs = 25832 }`. `crs` is required, since a DXF names none. The fields are `Layer`, `PaperSpace`, true in paper space and null in model space, `SubClasses`, `Linetype`, `EntityHandle` and `Text`. A block's shapes become one geometry at each insert, and its texts and attributes become features of their own. Arcs get a vertex every 4 degrees at most and splines 8 for each control point, as in GDAL. Meshes and circles with a thickness are multipolygons of their faces. Z values, colours and other styles are dropped, so entities on hidden or frozen layers are read like the rest. 3DSOLID, BODY, REGION, SURFACE, VIEWPORT, MESH and the other kinds GDAL skips by default are skipped and counted on stderr. A file from release AC1021 on is read as UTF-8, and an older one by its `$DWGCODEPAGE`. An entity with an invalid value fails startup naming the line, and so does a file that is cut short, a block inside itself, blocks more than 128 deep and inserts that expand past 2 GiB.
- `csv` reads a CSV of points whole at startup and serves it like `geojson`: `source = { kind = "csv", path = "sites.csv", x = "lon", y = "lat", crs = 4326 }`. `x` and `y` name the coordinate columns, matched exactly, and `crs` is required since CSV carries none. A coordinate that is not a finite number fails startup naming its line. Every other column is a property: a cell that parses as an integer is an integer, then a finite float, otherwise text, and an empty cell is empty text.
- `las` reads a LAS or LAZ point cloud, point formats 0 to 10, whole at startup and thins it by voxel decimation per level.
- `copc` fetches only the octree nodes a pull touches, from the root level down to the one its resolution needs, unthinned: `source = { kind = "copc", url = "https://example.com/cloud.copc.laz", crs = 3857 }`, or `path` in place of `url` for a local file. Its `crs` is optional: without one the CRS comes from the file's WKT CRS record, and a file without one fails at startup asking for a `crs`. Like `las` it needs an `idw`, a `spline` or a `grid`.
- `netcdf` serves one variable of a NetCDF classic, 64-bit offset, CDF-5 or NetCDF-4 file, or one dataset of a plain HDF5 file, as one f64 band: `source = { kind = "netcdf", path = "sst.nc", variable = "sst", datetime = "2024-01-01T00:00:00Z/2024-01-04T00:00:00Z", select = { zlev = 0 } }`, or `url = "https://host/sst.nc"` in place of `path`, which reads the file by range requests in 64 KiB blocks. `variable` may name a group path, `forecast/t2m`. Its last two dimensions are y and x, georeferenced from their coordinate variables, found in the variable's group or the nearest enclosing group that has one. A plain HDF5 file needs dimension scales attached to the dataset, as h5py's `dims[i].attach_scale` and xarray write them, and a dataset without them fails at startup naming its dimension. The crs is the layer's `crs`, else the one the variable's CF `grid_mapping` gives through its `spatial_ref`, `crs_wkt` or CF attributes, else EPSG:4326 for latitude and longitude, else the layer fails at startup. Latitude and longitude need a geographic crs. Spacing has to be regular along each axis, and cells that are not square read on a square grid, see below. Rows are flipped north-up and 0 to 360 longitudes rotated to -180 to 180. `scale_factor` and `add_offset` are applied and `_FillValue` and `missing_value` become nodata. Integers marked `_Unsigned = "true"` or `"false"` are read with that sign. A time dimension (units like `hours since 1900-01-01`) makes the layer answer `t`: a pull takes the latest step inside its interval, `datetime` when it names none, and an interval holding no step serves nodata. The calendars read and the dates of their steps are described below the source list. `datetime` is required with a time dimension, and every other extra dimension needs an index in `select`. A pull reads only the chunks its window touches, so a large NetCDF-4 file over HTTP fetches the metadata and those chunks. Files are read by netcdf-reader and hdf5-reader 0.13, pure Rust: HDF5 superblocks 0 to 3, compact, contiguous and chunked layouts with every chunk index, and the deflate, shuffle, fletcher32, SZIP, N-bit, scale-offset, LZ4, zstd (32015) and bzip2 (307) filters. A chunk under another filter, such as blosc (32001), fails the pull that reaches it, naming the filter id. So does a zstd or bzip2 chunk that is damaged, naming the codec. Variables of compound, enum, string or other user-defined types are refused at startup.
- `zarr` serves one array of a Zarr store as one band: `source = { kind = "zarr", path = "era5.zarr", array = "t2m", datetime = "2024-01-01T00:00:00Z/2024-01-02T00:00:00Z", select = { level = 3 } }`, or `url = "https://host/era5.zarr"` in place of `path`. Zarr v3 arrays and v2 arrays that convert to v3 by a metadata change are read, holding 8 to 64 bit integers, float32 or float64. A pull reads only the chunks its window touches. The last two dimensions are y and x. Their coordinate arrays sit beside the array in its group and are named by `x_coordinate` and `y_coordinate`, else by the array's `dimension_names` (v3) or `_ARRAY_DIMENSIONS` attribute (v2). Coordinates must be regularly spaced, and cells that are not square read on a square grid, see below. The crs is the layer's `crs`, else the one the array's CF `grid_mapping` names in a sibling array's attributes, read as for `netcdf` but without coordinate units, else EPSG:4326 when the coordinates are latitude and longitude, else the layer fails at startup. Latitude and longitude need a geographic crs. Time and `select` work as for `netcdf`. `_FillValue` and `missing_value` mark nodata, a float `_FillValue` also as the base64 text xarray writes for v3, and so does a v2 array's `fill_value` but not a v3 one, which is xarray's rule. `scale_factor` and `add_offset` are applied and make the band f64. Without them the band keeps the array's sample format, except int64 and uint64, which are f64. A pull over many base cells reads all of them, since Zarr has no overviews here, so coarse zooms over a large array are slow. Chunks may be raw or compressed with blosc, zstd, gzip or zlib, with crc32c checksums, transposed or sharded. Blosc chunks are read with every inner codec zarr-python writes, lz4, lz4hc, zstd, zlib and blosclz, and with no shuffle, byte shuffle or bit shuffle, under the v3 names `blosc` and `numcodecs.blosc` and the v2 id `blosc`. A damaged blosc chunk, or one whose header gives more bytes than the array's chunk has, fails the pull that reaches it. Any other codec fails at startup naming the codec. Over HTTP a chunk is one GET, a missing chunk (404) reads as fill, and a sharded array reads its index and inner chunks by range request.
- `vrt` reads a GDAL VRT of GeoTIFFs window by window: `source = { kind = "vrt", path = "mosaic.vrt" }`. The VRT has an `SRS`, a `GeoTransform` and `VRTRasterBand`s of `Byte`, `Int8`, `UInt16`, `Int16`, `UInt32`, `Int32`, `Float32`, `Float64`, `Int64`, `UInt64`, `CInt16`, `CInt32`, `CFloat32` or `CFloat64`. Each band starts at its `NoDataValue`, or 0 without one, and its `SimpleSource`s and `ComplexSource`s are laid over it in file order, so a later source covers an earlier one, as GDAL reads them. A `GeoTransform` that is rotated, south-up or of pixels that are not square reads on a square north-up grid, see below. A source maps the `SrcRect` of one band of a GeoTIFF onto its `DstRect` by nearest neighbour, with GDAL's choice of pixel, and a `SourceFilename` with `relativeToVRT="1"` is relative to the VRT's directory. A `ComplexSource` leaves out cells equal to its `NODATA`, compared the way GDAL compares them, and applies `ScaleRatio` and `ScaleOffset`. The pixels a GeoTIFF's mask marks invalid, internal or in a `.msk` beside it, are left out too, with `UseMaskBand` or without it, where GDAL leaves them out only with it. `UseMaskBand` over a file without a mask fails startup. Values convert to the band's type as `gdal_translate -ot` converts them, and a float band marks its nodata cells with NaN. A 64 bit integer or complex band takes unscaled sources of its own type from files without a mask. Its `NODATA` and `NoDataValue` are exact, so an `Int64` one that is no integer fails startup: `gdalbuildvrt` 3.13 writes such a value past 2^53 rounded to a double. GDAL 3.13 reads a `ComplexSource` of 64 bit integers through a double and ignores `NODATA` on a complex one, and geoplumb does neither. VRT subclasses such as derived, warped and pansharpened VRTs, other source kinds such as `KernelFilteredSource`, mask bands, `LUT`, `Exponent`, `ColorTableComponent`, and resampling other than nearest on a source that changes pixel size fail at startup naming what they are. A coarser pull reads each GeoTIFF from its coarsest overview that is no coarser than the request, internal or in an `.ovr` beside it, and reduces further by `value_kind`. A GeoTIFF without overviews is decoded at full resolution under the whole pull, and so is a source whose `NODATA`, or its band's `NoDataValue` without one, is not the nodata value of its file, because the overviews average those cells in, and so is every source of a `categorical` or `peak` band. The VRT's own overviews and colour tables are not read.
- `sentinel2` serves bands of a Sentinel-2 L1C or L2A product as reflectance: `source = { kind = "sentinel2", path = "S2B_MSIL2A_….SAFE", bands = ["B04", "B03", "B02", "SCL"] }`. `path` is the `.SAFE` directory on the disk and `bands` are the layer's bands in order: `B01` to `B08`, `B8A`, `B09` to `B12`, and on L2A `AOT`, `WVP` and `SCL` but no `B10`. The CRS, pixel grid and image size come from the granule's `MTD_TL.xml`. Values are float32: `(count + RADIO_ADD_OFFSET) / QUANTIFICATION_VALUE` on L1C and the same with `BOA_ADD_OFFSET` and `BOA_QUANTIFICATION_VALUE` on L2A, with no offset on products from before processing baseline 04.00, which list none. `AOT` has no unit and `WVP` is in centimetres. Count 0 and the count the product lists as `SATURATED` are nodata, and reflectance below 0 stays. `SCL` is categorical u8 with class 0 as nodata, so its tiles have only its class codes. Each band is read from one resolution, as GDAL's SENTINEL2 driver has it: 10 m for `B02`, `B03`, `B04`, `B08`, `AOT` and `WVP`, 20 m for `B05`, `B06`, `B07`, `B8A`, `B11`, `B12` and `SCL`, and 60 m for `B01`, `B09` and `B10`. The layer's grid is that of its finest band, and coarser bands are resampled onto it as `stac` assets are, bilinearly or, for `SCL`, nearest. Zoomed out tiles read the resolution levels of the images. Those average count 0 with the values beside it, so on such a tile the pixels along the edge of the swath have wrong values, mostly too low. `SCL` is always read at 20 m, and a zoomed out tile has the most frequent class of each block. A band the product does not list, a listed image that is missing or cut short, an image whose size differs from the metadata, and a processing baseline other than 02.xx to 05.xx fail at startup. Products from before December 2016, with several granules in one product, and products over HTTP are not read. `geoplumb info <product>.SAFE` prints the level, satellite, time, processing baseline, CRS, special counts, and each band's size, geotransform, offset and quantification value.
- `jp2` reads a JPEG 2000 file, `.jp2` or a bare `.j2k` codestream, window by window through excalibur, as GDAL's JP2OpenJPEG driver reads it: `source = { kind = "jp2", path = "ortho.jp2" }`. Samples of up to 8 bits read as u8 and of 9 to 16 bits as u16 or i16, and every component is a band. The georeferencing is the `SRS` and `GeoTransform` of the `.aux.xml` beside the file where it has them, else the GeoJP2 box, else the GMLJP2 `gml.root-instance` grid, its origin moved from the centre of the top left pixel to its corner and its axes swapped for a latitude-first EPSG `srsName` as GDAL swaps them. The nodata of each band is the `NoDataValue` the `.aux.xml` holds, where `gdal_translate` writes it. A pull coarser than the file reads the coarsest of GDAL's overviews as fine as the pull, each a resolution level of the file, down to the first level 128 pixels or less on both sides. A palette is served as the band's colour table without its alpha, and a paletted file has no overviews, as in GDAL. Rotated or non-square pixels, an image offset on the reference grid, subsampled components, components of different precision, sYCC, eYCC, CMYK and CIE Lab colour spaces, palettes other than three or four 8 bit channels, and signed 8 bit samples fail at startup. So does a file cut short, or one that lacks a tile or a tile-part. Damage inside a tile fails the reads that touch it. World files and GDAL's 1 bit alpha promotion are not read.
- `grib` serves one field of a GRIB2 file: `source = { kind = "grib", path = "gsm.grib2", message = 5 }`, `message` 1-based and counting each field of a multi-field message, the numbering ecCodes uses with multi-field support on. Fields are read through grib-rs 0.21. The grids read are regular lat/lon (template 3.0), polar stereographic (3.20), Lambert conformal (3.30) and Gaussian (3.40), and cells that are not square read on a square grid, see below. A projected grid's CRS and origin are the ones GDAL gives it: the earth the file names, the first grid point projected, and the pole of a polar stereographic grid taken from the sign of LaD. A lat/lon grid is in EPSG:4326, where GDAL uses the sphere the file names. The rows and columns of a Gaussian grid are spaced evenly from the first point to the last, as GDAL spaces them, which puts a row of GFS's 1536 up to 0.0017 degrees off its Gaussian latitude. A global Gaussian grid is served from -180 to 180 degrees like the other lat/lon grids, where GDAL leaves it at 0 to 360. The packings read are simple (5.0), complex (5.2 and 5.3), IEEE (5.4), JPEG 2000 (5.40), PNG (5.41), CCSDS (5.42) and run length (5.200). Values are f32, as GDAL's degrib holds them, 64-bit IEEE ones included. JPEG 2000 decodes through excalibur. Values keep the file's units, as GDAL reads them with `GRIB_NORMALIZE_UNITS=NO`, where GDAL's default turns kelvin into celsius. Another grid, packing or scanning mode fails at startup naming it. Bitmap holes are nodata.
- `xyz_tiles` reads web mercator tiles from a url template, as GDAL's WMS driver reads a TMS service description: `source = { kind = "xyz_tiles", url = "https://tiles.example.com/{z}/{x}/{y}.png", max_zoom = 18 }`. `{-y}` in place of `{y}` counts rows from the south, as a TMS server does. A pull reads the zoom whose resolution the engine picks for it, as it picks a COG overview, and fetches only the tiles the pull's chunks touch. Tiles are PNG, JPEG or WebP, the last in a build with the `webp` feature, and give `bands` u8 bands, 3 by default as in GDAL or 4 for an alpha band. A grey tile fills the colour bands, and a tile without alpha gets an opaque alpha band. A tile answered 204 or 404 reads as zeros. A 16 bit PNG tile is refused.
- `wmts` reads one layer of a WMTS service from its GetCapabilities url, as `WMTS:<url>,layer=<layer>` opens it in GDAL: `source = { kind = "wmts", url = "https://example.com/wmts/1.0.0/WMTSCapabilities.xml", layer = "ortho", tile_matrix_set = "WebMercatorQuad", style = "default" }`. `tile_matrix_set` defaults to the layer's first and `style` to its default style, `bands` to 4. Tiles come from the layer's RESTful `ResourceURL`, else from the KVP GetTile url, in PNG when the layer lists it. The extent, its pixel grid and the tile matrices read for each zoom follow GDAL's WMTS driver: the layer's bounding box in the matrix set's CRS, else another of its bounding boxes reprojected, else the matrix set's, aligned on the finest matrix's pixels, with coarser matrices down to 128 pixels on a side. A layer with a `Dimension` is refused.
- `wms` sends GetMap requests from the url GDAL's `WMS:` connection string takes, without the `WMS:`: `source = { kind = "wms", url = "https://example.com/wms?VERSION=1.3.0&LAYERS=dem&CRS=EPSG:4326&BBOX=46,7,47,8&FORMAT=image/png&TRANSPARENT=TRUE" }`. `BBOX` and `SRS`, or `CRS` from version 1.3.0, are required, and the bbox is latitude first under 1.3.0 when the CRS lists northing first, as in GDAL. Each chunk is one GetMap of 1024 pixels a side on GDAL's grid, 2^30 pixels along the bbox's longer side, clamped at its right and bottom edge, so a pull sends the requests GDAL sends for the same window. The layer has 4 bands with `TRANSPARENT=TRUE` and 3 without, and `FORMAT` defaults to PNG or JPEG to match. A 204 response reads as zeros.
- `wcs` reads one coverage of a WCS 2.0.1 service: `source = { kind = "wcs", url = "https://example.com/geoserver/wcs", coverage = "terrain__dem" }`. `coverage` is the id GetCapabilities lists, `url` keeps its other parameters, such as `map=` or `RANGESUBSET=`, and `value_kind` and `nodata` are as for `cog`. At startup GetCapabilities and DescribeCoverage give the grid, and a GetCoverage of the first cells gives the bands, the sample format and the nodata, for which `nilValue` is read when the server's GeoTIFF has none. Each chunk is one GetCoverage of up to 512 cells a side in `image/tiff`. A zoomed out pull asks a server that lists the scaling extension for the smaller size with `SCALESIZE`, so its cells come from the server's resampling, as in GDAL. From a server without the extension it reads the cells at full resolution and reduces them by `value_kind`, and fails past 16 million cells. Axis order and labels follow the CRS and the grid's offset vectors, so GeoServer, MapServer, rasdaman and ArcGIS need no options. A coverage with a third axis, a rotated grid, a WCS 1.x server and a GeoTIFF with a mask are refused. An answer larger than the cells requested fails the read.
- `mbtiles_raster` reads the PNG, JPEG or WebP tiles of an MBTiles file, the last in a build with the `webp` feature, as GDAL's MBTiles driver does: `source = { kind = "mbtiles_raster", path = "ortho.mbtiles" }`. The grid is that of the last zoom, from `maxzoom` or else the tiles, over the `bounds` of the metadata or else the tiles of that zoom. A coarser pull reads the coarser zoom, and a pull coarser than the first zoom takes the nearest pixels of that one. The layer has 4 u8 bands, or 3 with `bands = 3`. A missing tile is transparent, and so black with 3 bands. Zooms past 22, tiles that are not square or not of 64 to 4096 pixels, tiles over 64 MB and 16 bit PNG tiles are refused. Vector tiles are read by `mbtiles`.
- `aaigrid`, `xyz`, `envi`, `hfa`, `srtmhgt` and `ehdr` read an Arc/Info ASCII grid, an XYZ text grid, an ENVI raw raster, an ERDAS Imagine `.img`, an SRTM tile or an ESRI raw raster whole at startup and serve every band in the sample format and with the nodata GDAL reads: `source = { kind = "hfa", path = "landcover.img", value_kind = "categorical" }`. A `crs` replaces the file's, which is then not read, so a CRS geoplumb cannot parse does not fail startup. A grid side past 2147483647 cells, GDAL's limit, fails startup, as does a grid too large to allocate. An `xyz` file carries none and needs one, as does a file whose CRS geoplumb does not read, and `geoplumb info` prints `crs: none` for those. Cells that are not square read on a square grid, see below.
  - `aaigrid` reads the header keys GDAL reads, in any case: `ncols`, `nrows`, `cellsize` or `dx` and `dy`, `xllcorner` and `yllcorner` or `xllcenter` and `yllcenter`, and `NODATA_value`. The band is int32 unless a value holds a `.`, `,`, `e` or `E` or `NODATA_value` is not an integer, then float32, or float64 when `NODATA_value` is below float32's smallest normal or past its largest, so `0.0` gives float64 as in GDAL. `null` values read as the lowest float32. A grid starting at `xllcorner -180` whose `ncols` is a multiple of 360 and whose `cellsize` is within 1e-9 of 360 / `ncols` takes exactly 360 / `ncols`, as in GDAL. A header naming more cells than half the file's bytes fails startup, as in GDAL. The CRS is the WKT of the `.prj` beside the file, or an Arc/Info `.prj` of keyword lines as GDAL's `importFromESRI` reads it: `Projection GEOGRAPHIC` in `Units DD`, or `Projection UTM` with a `Zone` from 1 to 60 in `Units METERS`, south of the equator when `Yshift` is not 0, on `Datum WGS84` or `NAD83`. NAD83 UTM takes the northern zones 1 to 23, and other keyword projections fail startup.
  - `xyz` reads lines of x, y and z separated by spaces, commas, tabs or semicolons, a decimal comma when GDAL's driver detects one, leading lines starting with `/` as comments, and a header line naming the columns `x`, `lon*` or `east*`, `y`, `lat*` or `north*`, and `z`, `alt*` or `height`. The points have to lie on a regular grid, listed row by row in either direction or column by column, and the spacing is the smallest step between consecutive points. Rows are served north-up. A point missing from a row-listed grid is nodata as GDAL sets it: 0 when every z is above 0, else -32768, unless the band is byte or a z is -32768 or lower, which leaves the band without nodata and the cell 0. A column-listed grid with a missing point fails as it does in GDAL. The band is byte, int16, int32 or float32, the narrowest the z values fit, and a column-listed grid is int16 or float32 with int16 values rounded as GDAL rounds them, by adding a half and truncating, so -2 reads as -1.
  - `envi` takes the data file as `path` and finds the `.hdr` as GDAL does, the name with `.hdr` added, then with its extension replaced. It reads `samples`, `lines`, `bands`, `header offset`, `data type` 1, 2, 3, 4, 5, 6, 9, 12, 13, 14 or 15, `byte order`, `interleave` BSQ, BIL or BIP, `data ignore value` as every band's nodata, `map info` for the grid, and `coordinate system string` for the CRS, else a `map info` naming UTM or Geographic Lat/Lon on WGS-84. A 64 bit integer `data ignore value` that is no integer, which GDAL writes for one past 2^53, gzip-compressed files, `major frame offsets`, a rotated `map info` and map units other than meters and degrees fail startup naming them.
  - `hfa` reads the node tree through the file's own dictionary as GDAL's HFA driver does. Every `Eimg_Layer` is a band, read from uncompressed or run-length compressed blocks of u8, s8, u16, s16, u32, s32, f32 or f64, or uncompressed blocks of c64 or c128, and a block the file marks invalid is nodata. The nodata is the layer's `Eimg_NonInitializedValue`, the grid comes from `Map_Info`, and the CRS from the ESRI WKT in `ProjectionX`, else from an Imagine geographic projection on WGS 84 in `Map_Info` units of degrees or a UTM one in meters. Other units leave the file without a CRS. 1, 2 and 4-bit layers, run-length compressed f64, c64 and c128 blocks, which GDAL refuses too, blocks in an external `.ige` file and rows running south to north fail startup naming them.
  - `srtmhgt` reads a tile as GDAL's SRTMHGT driver does. The name gives the south-west corner, `N46E007.hgt` or `s01w002.hgt`, with the extension `.hgt`, `.hgts`, `.err`, `.img`, `.num`, `.raw` or `.swb`, and the size gives the grid: 1201 or 3601 cells a side or 1801 by 3601 of big-endian int16, 7201 a side of int16, 3601 of u8 or 3601 of float32. Int16 and float32 tiles have nodata -32768 and u8 tiles none. Cell centers sit on whole degrees, so the grid reaches half a cell past the tile's edges, and the CRS is EPSG:4326. `N46E007.SRTMGL1.hgt.zip` reads the `N46E007.hgt` inside it, and `.srtmswbd.raw.zip` the `.raw`. `.hgt.gz` is not read.
  - `ehdr` takes the data file as `path` and reads the `.hdr` beside it with the extension replaced, as GDAL's EHdr driver does, from its first 50 lines: `ncols`, `nrows`, `nbands`, `skipbytes`, `layout` BIL, BIP or BSQ, `byteorder` (big-endian unless it starts with `I` or `L`), `nodata` or `nodata_value`, `nbits` and `pixeltype`, and the grid from `ulxmap` and `ulymap` or `xllcenter`, `xllcorner`, `yllcenter` and `yllcorner`, with `xdim` and `ydim` or `cellsize`. The sample format follows GDAL's rules: `nbits` 8, 16 or 32 with `pixeltype` signed or float, else the file size over the cells when neither is given, float for a `.flt` file, and signed when the nodata is negative. The CRS is the `.prj` beside the file, read as `aaigrid` reads it, else the projection keywords of a `.hdr` that names `Projection`, as WorldClim's do. A header without a grid fails startup, since world files are not read, as do `nbits` 64 and a file shorter than its cells. `.stx` statistics and `.clr` colour tables are not read.
- `postgis` reads a PostGIS table or SQL query window by window, as GDAL's PostgreSQL driver reads it: `source = { kind = "postgis", connection = "host=db.example.com user=gis dbname=gis", table = "public.parcels" }`, or `sql = "SELECT ..."` in place of `table`. `connection` takes a libpq key/value string or a `postgresql://` URL. A password in it is refused: the password comes from `PGPASSWORD`, the only libpq environment variable geoplumb reads, and there is no TLS, so `sslmode=require` fails. `table` takes `schema.table` or a table name the search path finds. Each chunk a pull touches runs one query with `geometry && ST_MakeEnvelope(<the chunk's bbox>, <srid>)`, which the column's GiST index can answer, then clips the rows like `gpkg`. As for `gpkg`, a chunk is 256 pixels of the extent's longer side over 1024, a quarter of that side, so on a table spread over the world Postgres plans a sequential scan for a chunk and uses the index only where a chunk holds a small part of the rows. `geometry_column` defaults to the only `geometry` column, and a table or query with several needs it. Geography columns are not read. A feature's id is the table's one integer primary key, as GDAL takes it, else a column named `ogc_fid`, and a query needs an `ogc_fid` column, `SELECT id AS ogc_fid, ...`, since the id keeps a feature cut by chunk seams together. The id column is not a property. Every other column is a property, typed as GDAL types the Postgres type: `bool` as a boolean, `int2`, `int4`, `int8` and `numeric` with a scale of 0 as integers (in a query only up to a width of 10, as GDAL's result layers type them), `float4`, `float8` and other `numeric` as numbers through their text form, as GDAL's `CPLAtof` reads them, `json`, `jsonb` and arrays as JSON values, and every other type, dates and `bytea` among them, as its Postgres text. Z and M ordinates are dropped. The extent is `ST_Extent` of the column, read once at open, and a column with no geometry, mixed srids or a zero-size extent is refused. `crs` defaults to the srid's: its EPSG code where `spatial_ref_sys` names EPSG with the same code, as GDAL reads it, else `srtext`. srid 0 needs a `crs`.
- `postgis_raster` reads a raster column's in-db tiles as one raster, as GDAL's PostGISRaster driver does with `mode=2`: `source = { kind = "postgis_raster", connection = "host=db.example.com user=gis dbname=gis", table = "dem" }`. `connection` takes the same string and `PGPASSWORD` as `postgis`. `column` defaults to the only `raster` column. The raster spans the tiles' union, its pixel size is the tiles', and each tile goes to the pixel its upper left corner rounds to. Every tile has to share one srid and one square, north-up pixel size, and a skewed tile is refused. The bands' types and nodata come from one tile, as in GDAL: `1BB`, `2BUI`, `4BUI` and `8BUI` read as u8, `8BSI` as i8, and the 16 and 32 bit types and `32BF` and `64BF` as their own type. A pull fetches the tiles whose convex hull touches its window through the index raster2pgsql's `-I` builds and lays them over the band's nodata, or zero without one, skipping tile pixels equal to the nodata, so a missing tile reads as nodata. An out-db band fails the pull that reads it.

A `cog`, `grib`, `netcdf`, `zarr`, `vrt`, `wcs`, `aaigrid`, `xyz`, `envi`, `hfa`, `srtmhgt` or `ehdr` layer whose cells are not square is served on the grid `gdalwarp -tr square` picks: north-up, in the file's CRS, the pixel size the raster's diagonal over its diagonal in cells. So is a `cog` or `vrt` layer with a rotated geotransform. Plain `gdalwarp` without `-t_srs` keeps cells that are not square and gives a rotated raster that same grid. Cells are read as a pull needs them, from the overview nearest the pull, and resampled by `value_kind`: bilinear as `gdalwarp -r bilinear` for continuous bands, the cell under the pixel centre for categorical ones, and the highest cell whose centre a pixel covers for peak ones. Ops, tiles, exports and `--crs` all start from that grid, so an output in another CRS is resampled twice, where `gdalwarp -t_srs` resamples the file's cells once. On Copernicus GLO-30 N60E007 at 30 m in UTM 32N the two differ by 0.19 m on average and up to 9.5 m. `geoplumb run` with no op, `--crs` or `--resolution` copies the cells instead, see below.

Every `crs` in a layer file is an EPSG code as a number, `crs = 32633`, or text: `EPSG:<code>`, WKT, PROJJSON or a PROJ string. A `cog` reads its CRS from the GeoTIFF geokeys, user-defined keys included. A CRS keeps its EPSG code where the text or file names one, as GDAL does. Any other CRS is used by its definition, and two such CRSs are the same only when their definitions are, so two spellings of one CRS add a reproject between them. Of a compound CRS only the horizontal part is kept.

The time axis of a `netcdf` or `zarr` layer is read in the CF calendars `standard` or `gregorian`, `proleptic_gregorian`, `julian`, `noleap` or `365_day`, `all_leap` or `366_day`, and `360_day`. `datetime` and `t` are RFC 3339, which has Gregorian dates only, so the other calendars are converted:

- A `julian` step is at the same instant in both calendars, so its date changes. Julian 2000-01-01 is `2000-01-14`, as cftime's `change_calendar` gives. xarray's `convert_calendar` keeps the Julian date in place of the instant.
- A `noleap`, `all_leap` or `360_day` step keeps its year, month, day and time, as in xarray's `convert_calendar` with `align_on="date"`. `noleap` 1 March 2000 is `2000-03-01`. The time between two steps in `t` can then differ from the time between them in the file.
- A step on a date that is not in the Gregorian calendar has no `t` and is never read: 30 February in `360_day`, and 29 February of a common year in `360_day` and `all_leap`. It is not moved to another day, and the extent in `/layers` leaves it out. xarray drops the same steps. GDAL reads them, since it selects a step by its band number and converts no dates.
- A Gregorian date that is not in the file's calendar, 29 February in `noleap` or the 31st of a month in `360_day`, is an interval with no step and serves nodata.

A layer fails at startup when no step has a Gregorian date, when the date in the time units is not in the file's calendar, when a `standard` axis starts before 1582-10-15, and for any other calendar.

`cog`, `stac`, `netcdf`, `zarr`, `vrt`, `wcs`, `jp2`, `grib`, `aaigrid`, `xyz`, `envi`, `hfa`, `srtmhgt` and `ehdr` take `value_kind = "categorical"` for class-coded rasters such as land cover, `source = { kind = "cog", path = "landcover.tif", value_kind = "categorical" }`. Coarse levels then take the most frequent code of each block, ties going to the smaller code, and reprojection and tile resampling take the nearest pixel, so every tile value is one of the file's codes or nodata. The default, `continuous`, averages blocks and resamples bilinearly. `value_kind = "peak"` is for measurements whose largest values lie on lines one cell wide, such as contributing area along a channel. Coarse levels then take the largest value of each block, and reprojection and tile resampling take the largest pixel under each output pixel, or the nearest pixel when sampling up, so the line keeps its value at every zoom. A `cog` or `stac` file's own overviews are read as written, so an overview built by averaging still blends codes. An export's `resampling`, or `geoplumb run --resampling`, replaces these rules with one gdalwarp method for every band, see Serving. `reclassify`, `rasterize`, `viewshed`, `flow_direction`, `watershed` and `stream_order` output is categorical whatever their input, `polygonize`, `sieve`, `patches` and `forest_fragmentation` take only categorical input and `contours`, `viewshed`, `fill_nodata` and the hydrology ops only continuous, and the terrain ops, `focal`, `bandmath`, `unary`, `convolve`, `idw`, `grid`, `color_relief` and `proximity` output is continuous, except that `unary` `add`, `sqrt`, `log` and `multiply` by a positive factor keep a peak input peak. `flow_accumulation` and `runoff` output is peak. A `stac` source also takes a kind per asset, `value_kind = { scl = "categorical" }`, for a search that stacks measurements with a class-coded band such as Sentinel-2's SCL. Each band is then resampled by its own kind, and an asset left out is continuous. A `combine` samples each input by its own kinds and its output is continuous, so it can join a categorical input with a continuous one. A `mosaic` needs every input on the same kind band for band, and a layer mixing them fails at startup naming `value_kinds`. A `stac` source with a categorical asset takes the `latest`, `min`, `max` or `count` composite, `count` output being continuous. The layer file refuses `mean`, `median`, `percentile`, `stddev` and `gapfill` over categorical values, since they blend codes. An `item_mask` asset is always read as categorical and does not count here, since it is not a band of the layer.

Each band keeps the sample format its source stores. A `cog` band has the file's format and nodata. Integer cells past the image edge or in a file tile with no bytes hold the nodata value, or 0 when the file declares none, as GDAL fills them. An integer file with a transparency mask and no nodata is refused at startup unless the source names one, `source = { kind = "cog", path = "landcover.tif", nodata = 0 }`. Cells equal to that value and masked cells are then nodata. When the file declares another nodata value or none, a zoomed out pull of a `continuous` or `peak` layer reads the file at full resolution, because its overviews average those cells in, so set the value in the file with `gdal_edit -a_nodata` before `gdaladdo` where you can. A `stac` band has its asset's format under `latest`, `min` and `max` and is f64 under the other composites. A `stac` integer asset with no nodata is refused at startup, since cells outside an item would read as 0 and hide older items. `viewshed` and `forest_fragmentation` output u8 with nodata 255, `color_relief` four u8 bands with no nodata and `proximity` f32, and `fill_nodata` and `sieve` keep the band's format. `reclassify` outputs the smallest integer type that holds every class value with its top value left free as nodata, or f64 when a class value is fractional. `convolve` back to raster is f32, and the other computing ops, `netcdf` and `grib` are f64. A `zarr` band has the array's format with its single `_FillValue` as the integer nodata, and is f64 when packed or 64-bit integer. A `mosaic` whose inputs differ widens the narrower input where no value changes and otherwise fails at startup. A `cast` op converts every band to its `dtype`: a value rounds halves up, saturates at the type's range, and moves one step off `nodata` when it lands on it, down or up at the type's minimum, as GDAL's warp does. A `cast` to an integer type without `nodata` is refused when the band has nodata cells.

Int64, UInt64, CInt16, CInt32, CFloat32 and CFloat64 bands are copied and never computed with. `geoplumb run` cuts them with `--srcwin` or `--bbox`, takes `--bands` and `--nodata`, and writes them to GeoTIFF, COG, `.nc` for 64 bit integers and `.zarr` for those and complex floats, with every cell and the nodata unchanged. Every op, `--crs`, `--scale`, another `--dtype`, the tiles of `geoplumb-server` and every other output fail naming the type, and no op converts them, `cast` included. The overviews of a COG, and `--outsize` where the file has no overview that size, take the upper left cell of each block, as `gdal_translate -of COG -co OVERVIEW_RESAMPLING=NEAREST` does where both sides halve evenly. That is GDAL's default for complex types. For 64 bit integers GDAL's default is cubic, computed in doubles, and `gdal_translate -outsize` takes the cell at the centre. Their `nodata` comes from the file, and one on the layer is refused. The `netcdf` and `zarr` sources read 64 bit integers as f64 instead, so their layers take every op and have tiles, and a value past 2^53 is rounded.

A `cog` source with `poll_seconds` serves a file that is replaced while the server runs, such as the latest radar or satellite frame. At that interval the server reads a local file's length and modification time, or sends a HEAD request for a url and reads its ETag, Last-Modified and Content-Length. When they change, it reopens the file and drops every cached tile of the layer over the file's extent, so the next request for those tiles reads the new file. Nothing is pushed to clients. The new file must have the same bands, sample formats, value kind, crs, origin, pixel size, width and height. A file that differs, or fails to open, is reported on stderr at every check, and the layer goes on reading the file it opened before. Replace a local file by renaming a finished file over it: the server's open handle still reads the old file, and a file rewritten in place can be read half written. A url has no old file to go on reading, so until the next check, and after a refused reload, a tile not yet cached fails with an error. A layer checks at the smallest `poll_seconds` among its sources, its inputs' sources and its cutline layers' sources, and each check covers every polled source of the layer. `poll_seconds = 0` is refused at startup.

A `stac` source with `poll_seconds` serves scenes published while the server runs. Without it, a tile or zonal request that names no `t`, or repeats a `t`, gives the scenes of the first one until the server restarts. At that interval the server repeats every search it has made, one for each 2 by 2 degree block and `t` requested, at most 256, so pick an interval the API allows. Where a search lists other scenes than before, the cached tiles over its block are dropped. A scene whose files are replaced under the same asset urls is not noticed.

`work_area = { crs = "EPSG:32632", region = [380000, 5170000, 400000, 5190000], resolution = 10 }` on a layer is the grid the layer is computed on. Its source, or the source of each input of a fan-in, is reprojected onto the grid before any op, so `slope` or `focal` measure on it. `region` is `[min_x, min_y, max_x, max_y]` in units of `crs`, and its west and north edges are where the cells start. The hydrology ops, `solar_energy`, `runoff`, the groundwater ops, `ls_factor`, the least cost ops, `fire_arrival_time`, `fire_path` and `heights_from_contours` compute this region as a whole and need a `work_area`: without one the layer fails at startup. `flood_depth`, `sieve` and `proximity` compute it when the layer has one, else the whole extent of their input. `viewshed` then sees only the ground inside it, and its observer has to be there. All other ops also give the ground outside the region. Cells are resampled by the value kind of each band, also when `crs` is the source's, and a source that already has these cells is not resampled. Points of a `las` or `copc` source are gridded first, and the result of `idw`, `spline` or `grid` is put on the grid.

A point in an op is `[longitude, latitude]` in degrees, such as `observer = [7.65, 46.64]`, whatever the CRS of the layer.

Every layer ends reprojected to web mercator and encoded as PNG. Neither step is named in the file. A layer whose chain ends in features, a `geojson`, `gpkg`, `geoparquet`, `flatgeobuf`, `postgis`, `shapefile`, `filegdb`, `osm`, `gpx`, `gml`, `mvt`, `mbtiles`, `pmtiles` or `csv` source with no `rasterize` or a chain ending in `contours`, `polygonize`, `patches`, `stream_lines`, `stream_basins`, `raindrop_path`, `least_cost_path`, `fire_path`, `basin_report` or `horizon_report`, is a vector layer instead: it is served only as Mapbox Vector Tiles and names no `gray`. The PNG stretch range comes from the last op that fixes one, or from the layer's own `gray = { min, max }`. A layer has to name `gray` when it ends in `reclassify`, `rasterize`, `idw`, `grid`, `proximity`, `topographic_correction`, `cumulative_cost`, `walking_time`, `fire_spread_rate`, `fire_arrival_time`, `geomorphon`, `slope_position`, `largest_deviation`, `height_percentile`, `valley_flatness`, `profile_curvature`, `tangential_curvature`, `solar_energy`, `solar_energy_of_period`, `ls_factor`, `forest_fragmentation`, a groundwater op or a hydrology op, since class numbers, burned values, corrected bands, interpolated heights, distances, costs, seconds, landform codes, curvatures, energies, soil loss factors, direction codes, areas, basin labels, stream orders, heights above a stream and water depths carry no range. `viewshed` stretches over 0 to 1. A fan-in layer with no range-fixing op after the join has to name it too.

A layer can colour its PNG from a gdaldem colour file instead. `ramp = "relief.txt"` renders the layer's one band through the file's stops in place of the gray stretch, leaving `.tif` tiles, exports and zonal statistics on the values. A `color_relief` op turns the band into four u8 bands, red, green, blue and alpha, which the PNG serves as RGBA and `.tif` tiles and exports write as bands. It has to be the layer's last op, and such a layer names neither `gray` nor `ramp`.

```toml
[[layer.op]]
kind = "color_relief"
color_file = "relief.txt"
selection = "nearest"           # or "exact", "interpolate" when absent
range = { min = 0.0, max = 4800.0 }
```

The colour file is the one `gdaldem color-relief` reads: one stop per line, a value then red, green and blue from 0 to 255 and an optional alpha, or a colour name and an optional alpha, split by spaces, tabs, commas or colons. Lines starting with `#` or `/` are comments. The colour names are gdaldem's sixteen, `white` to `indigo`. A value between two stops interpolates linearly, and values past the first or last stop take its colour. `selection = "exact"` colours only values equal to a stop and leaves the rest transparent, and `"nearest"` takes the closer stop. `nv` gives the colour of nodata cells, which are transparent without it, where gdaldem colours them by their value. `50%` stops sit at that fraction of `range`, which `color_relief` has to name when the file has one, as gdaldem would read the raster's statistics. A `ramp` takes no percent stops and always interpolates. The parser lives in jung-core (`ColorFile`, `ValueRamp`) and is stricter than gdaldem's: a colour channel must be a whole number from 0 to 255, a value must be a number, a line with a value and no colour is an error, and a GMT `.cpt` palette is refused. Equal stops are not moved apart, so a value exactly at a repeated stop takes the first one's colour. With `color_relief`, the warp to web mercator blends channels bilinearly, so pixels beside transparent ones fade toward transparent black, which `ramp` avoids by colouring after the warp.

`geomorphon` looks from each cell in eight directions, over the cells whose centre is nearer than `search_metres`. A direction counts as higher ground when its steepest angle up is larger than its steepest angle down, as lower ground when it is the other way round, and as level when neither is over `flatness_degrees`, the rule of Stepinski and Jasiewicz (2011). The numbers of higher and lower directions give the landform. A larger search finds larger landforms. The result equals `r.geomorphon -m` with the same `search` and `flat` apart from four cases. A direction that rises or falls at one constant angle, on an exact plane or where only one cell is in reach, is higher or lower ground here and level in GRASS. A direction goes on behind nodata cells, where GRASS counts it as level when its first cell is nodata. GRASS 8.4 leaves the last row of its region out of every line of sight, which moves cells within the search distance of the south edge. A DEM in degrees takes one scale for the whole layer, east to west at the latitude of its centre, as `slope` does. A cell with no elevation in one of its directions is nodata, so the raster's outer ring is.

The search is in metres, so a zoomed out tile finds landforms of the same size in fewer and larger cells. Once a cell is wider than the search, the classes come from the eight cells around it. A search that does not reach past one cell of the DEM itself is refused at startup. The band is u8 with nodata 255 and categorical, so tiles, overviews and reprojection never average codes. A tile or export where the search is over 1000 of its cells answers 400 with the longest search that fits, 30 km for cells of 30 m. A layer serving it as PNG names its own `gray`, or a `ramp` with a stop per class. A `ramp` colours after the warp, so a tile has only the ten colours, where `color_relief` colours before it and blends them at class borders:

```toml
[[layer]]
name = "landforms"
source = { kind = "cog", path = "dem.tif" }
ramp = "landforms.txt"

[[layer.op]]
kind = "geomorphon"
search_metres = 500.0
flatness_degrees = 1.0
```

`landforms.txt` is [examples/landforms.txt](../examples/landforms.txt):

| code | landform | colour |
|---|---|---|
| 1 | flat | 224 224 224 |
| 2 | peak | 92 26 27 |
| 3 | ridge | 200 62 48 |
| 4 | shoulder | 240 150 92 |
| 5 | spur | 246 200 108 |
| 6 | slope | 250 238 170 |
| 7 | hollow | 196 220 140 |
| 8 | footslope | 122 190 150 |
| 9 | valley | 66 122 190 |
| 10 | pit | 24 40 92 |

The hydrology ops except `flood_depth` need the layer's `work_area`, in a projected CRS. A CRS in longitude and latitude is refused at startup. The region is computed whole, once per zoom level, and every tile is cut out of that result, with nodata outside the region. The region border is the outlet, so flow from outside it is not counted and a basin crossing it is cut there. Flow crosses depressions and flats. `depressions = "breach"`, the default, cuts the path out of a depression that removes the least ground, depth times distance, so flow goes through a dam or a road embankment one to four cells from where the valley meets it as a rule, as through a culvert. Cuts have no depth limit, so a closed basin drains through a thin ridge when that is less ground than its spill point: the deepest cut on 900 square km of the Alps at 30 m is 47 m. `depressions = "fill"` raises a depression to the level it spills at, so flow behind an embankment goes to the lowest point of its crest. `breach` takes longer on very noisy terrain: cutting 2000 by 2000 cells of white noise took 6.2 s, where `fill` took 0.9 s, and 1000 by 1000 cells of the Alps took 0.11 s against 0.10 s. `flow_direction` gives ESRI D8 codes, 1 east, 2 south-east, 4 south and so on to 128 north-east, and 0 where no neighbour is lower. `flow_accumulation` gives the contributing area in CRS units squared, the cell included. With `partition = "multiple"` each cell's flow is split over all its lower neighbours in proportion to slope to the fifth power, which suits wetness on hillslopes, and without it all flow goes to the steepest one. The other ops always use the steepest one. `watershed` gives one label per outlet. `stream_order` takes `threshold`, an area in CRS units squared, and gives the Strahler order of the cells whose contributing area is at least that, with nodata elsewhere. `height_above_drainage` takes the same `threshold` but no `depressions`, and gives each cell's height above the stream cell its flow reaches (HAND), with nodata where the flow leaves the region first. Its streams are those of `stream_order` with `breach`. Heights are the DEM's, before any cut or fill, so ground below its stream is negative. The cells under a value `d` are the ones a river `d` above its bed reaches.  A tile or export at a zoom level where the region is over the engine's pixel cap answers 400 naming the finest resolution that fits. The cap grows with `GEOPLUMB_CACHE_BYTES`.

`stream_lines`, `stream_basins` and `raindrop_path` take a DEM with heights in metres and a layer with a `work_area` like the other hydrology ops, in a projected CRS other than web mercator:

```toml
[[layer.op]]
kind = "stream_lines"      # or "stream_basins"
threshold = 500000.0       # the smallest catchment of a stream, in square metres
```

`stream_lines` follows `flow_direction` from cell centre to cell centre, with depressions breached, and has one line from each spring or junction to the next junction. Lines that meet have the same point there. Water from outside the region is not counted, so a river that comes in from outside has too low an order. Where two streams meet in the last cell before the edge, both lines end there and no line has the order of the two together. Each line has these properties:

| Property | |
|---|---|
| `piece`, `flows_into` | the number of the line, also the feature id in tiles, and that of the line it flows into, `null` where it leaves the region. The numbers change with the threshold, the region and the cell size |
| `strahler_order` | 1 at a spring, and one more where two streams of the same highest order meet |
| `shreve_order` | the number of springs above the end of the line |
| `horton_order` | the Strahler order of the main stream at its mouth, all the way up to its spring. Going up, the main stream is the one with the highest Strahler order at a junction, and among equals the one with the largest catchment |
| `length_metres`, `fall_metres`, `slope` | between the ends of the line, the slope as fall over length. Heights are the DEM's, before any cut, so a line through an embankment can end higher than it starts |
| `upstream_square_metres` | the ground that drains through the last cell before the junction |

`stream_basins` with the same `threshold` gives the ground that drains into each line before it reaches another one, with the same `piece` and `flows_into` and its `square_metres`. Ground that leaves the region without reaching a line is in no basin, and neither is ground that drains straight into a last cell where two lines end. More than 500,000 points of lines or 1,000,000 corners of basins answer 400, before the lines or outlines are made: choose a larger `threshold`.

```toml
[[layer.op]]
kind = "raindrop_path"
start = [7.62, 46.55]      # longitude and latitude
ends_at = "edge"           # or "first_hollow"
```

`raindrop_path` is one line from the cell of `start` with `length_metres`, `fall_metres` and `slope`. With `ends_at = "edge"`, the default, the path crosses depressions as `flow_direction` does and ends at the edge of the region or beside nodata. With `"first_hollow"` it follows the DEM as it is and ends in the first cell without a lower neighbour, which on an unrepaired DEM is a small hollow after a short way as a rule. A path that leaves a hollow can end higher than it starts, and `fall_metres` and `slope` are negative then. `ends` is `edge` at the edge of the region, `beside_no_height` at the border of the DEM inside the region or beside a gap in it, or `hollow`. A start on nodata, or in a cell the water does not leave, answers 400.

`carve_lines` cuts the lines of a GeoJSON file in longitude and latitude into a DEM with heights in metres, and gives the DEM back. The layer needs a `work_area` in a projected CRS other than web mercator:

```toml
[[layer.op]]
kind = "carve_lines"
lines = "/data/culverts.geojson"
width_property = "width"      # optional, metres. Without it every line is 1 m wide
least_width_metres = 2.0      # optional, 0 when absent
extra_depth_metres = 0.5      # optional, 0 when absent

[[layer.op]]
kind = "flow_accumulation"
```

- Lines have to follow the lowest ground of the DEM, not of the map. Water leaves a line where the ground beside it is lower than its bed. On the Alps at 30 m with 20 roads across the valleys, in three draws of the roads, culverts gave 20, 20 and 20 sites at least 90 % of their catchment back. Moved one cell to the side they gave it to 17, 19 and 20, and moved two cells to 13, 13 and 16. Whole streams moved one cell gave it to 16 to 19
- A line runs from the higher to the lower of its two ends, by the DEM, whichever way it is drawn. When both ends are at the same height it runs the way it is drawn. Where the ground rises along it, it is cut to an even fall down to the next cell that is no higher than the last one before the rise. When there is none the line stays level to its end. Ground that falls already is left alone, and no cell is raised
- Draw a culvert from the ground above the embankment to the ground below it. A line that starts or ends on the embankment leaves a part of the dam. On steep ground a road can be lower than the ground above it. It is no dam then and is not cut, but water can run off along its surface, and `extra_depth_metres` keeps it in the line
- `extra_depth_metres` is then taken off the cells of all lines, once where lines meet. The lower end of a culvert becomes a hollow of that depth when the ground after it is not lower
- The cells under a line are always cut, and with a width the cells whose middle is within half of it from the middle of a cell under the line, to the height of the nearest one. Lower ground beside the line stays
- Lines that meet or cross fall together, so a river does not rise after a tributary with a deeper bed. A line that comes back to a cell it left is cut without the loop
- Cells without a height stay without one. Points, areas and closed lines are refused with the number of the shape, and so is a width of 0 or over 100 m, such as a diameter in millimetres. Lines past the region are ignored, but one has to be in it. A line that ends in the cell it starts in has nothing to cut through, and only `extra_depth_metres` lowers its cell

`raise_walls` puts a dike, wall or berm along each line of a GeoJSON file in longitude and latitude on a DEM with heights in metres, and gives the DEM back. It needs the `work_area` of `carve_lines`. Put the op that answers the question after it, such as `flood_depth`, `runoff` or `flow_accumulation`:

```toml
[[layer.op]]
kind = "raise_walls"
lines = "/data/dike.geojson"
top_metres = 412.5
top_measured_from = "sea_level"   # or "ground"
width_property = "width"          # optional, metres. Without it every line is 1 m wide
least_width_metres = 4.0          # optional, 0 when absent

[[layer.op]]
kind = "flood_depth"
water_level = 411.0
starting_points = [[7.62, 46.75]]
```

- From `ground`, `top_metres` is added to the ground of each cell, above 0 and at most 100 m, so the top follows the ground. A higher number is refused, since it is a level sent as a height as a rule. From `sea_level`, cells below that level are raised to it and higher ground stays. It is the level of the DEM's heights, whatever they are measured from
- All lines have the same top. For walls of different heights use the op once for each. Where lines cross, a height is added once
- Water goes around the end of a wall, so draw it until the ground is as high as its top. A closed line is a ring around a site. Points and areas are refused, and a line past the area is ignored when another one is in it
- A wall is at least one cell wide, and with a width it covers the cells `carve_lines` cuts. A width that is an even number of cells is built one cell wider, so 20 m on cells of 10 m gives 30 m. On a DEM with cells larger than the wall it covers more ground than the real one. A width is at most 100 m. Where two of its cells touch only at a corner, the higher of the two cells beside the corner is raised too, or water runs through. Two walls whose cells touch at a corner are joined the same way, so a gap has to be more than one cell wide to be sure to stay open. In an overview the cells are larger and a gap can close
- Compute the next op at the cells the wall was put on. Larger ones average the wall with the ground beside it, so its top sinks and water that stands below the drawn top can pass. When the next op needs larger cells, put the wall on a DEM with those cells
- Set `depressions = "fill"` in the hydrology ops after a wall, or use `flood_depth` or `runoff`, which have no such setting. The default, `breach`, cuts through a dike as it cuts through a road, and `height_above_drainage`, `basin_report` and `ls_factor` always do. So a house below a dike gets the water that the dike turns away, and the ground beyond its end gets none
- Seepage and a dike that fails are not computed
- When the ground under all lines is above the level already, the pull at the cells of the DEM is an error that says so

`blocked_crossings` finds where culverts are missing in a DEM with heights in metres. It takes the same `work_area` as `carve_lines` and ends in points:

```toml
[[layer.op]]
kind = "blocked_crossings"
roads = "/data/roads.geojson"        # lines in longitude and latitude, as in carve_lines
road_property = "number"             # optional, a number of each road that its points get
streams = "/data/streams.geojson"
stream_property = "number"           # optional
road_width_metres = 40.0             # the widest road with its slopes, 40 when absent
least_dam_metres = 0.5               # 0.5 when absent
```

A stream runs from the higher to the lower of its ends. At each road it crosses, the ground along it is read over half of `road_width_metres` and two cells to both sides. `dam_metres` is how much the lowest way across the road is higher than the lowest ground of the stream before it. The way can leave the line of the stream by the same distance and no further, so a stream that passes a road just beside its line is not blocked, and one that has to follow the road to a lower place is. A point is given for a dam of at least `least_dam_metres`.

- Two roads have a dam each when the stream falls by at least `least_dam_metres` under the lower of their two crests between them. Otherwise they are on one embankment, such as two lanes or a road and a railway, and one point is given, with the height of the whole embankment, at the road that is highest where it crosses the stream. One culvert opens both
- A rise of the stream's ground within half of `road_width_metres` and two cells of a road counts as its dam, also when it is not the road's, unless another road is nearer to it. So a setting much wider than the roads gives wrong points
- The streams have to follow the lowest ground of the DEM, as the lines of `carve_lines` do
- A stream that is split at the road, such as at a mapped culvert in OpenStreetMap, has no ground before the road in its line and is not found. Join its parts first
- A road that leads the stream aside along its slope, in place of holding it back, is no dam and is not found
- Where roads are less than 10 m apart, their lines have to lie on their embankments, or a dam can be missed
- `road` and `stream` are the two numbers, 1 without a property
- The op does not tell a culvert from a bridge

`basin_report` takes a DEM with heights in metres and a layer with a `work_area` like the other hydrology ops, in a projected CRS other than web mercator:

```toml
[[layer.op]]
kind = "basin_report"
outlet = [7.62, 46.55]     # longitude and latitude
snap_metres = 100.0        # 0 keeps the cell of the point, which then has to be a stream cell
threshold = 500000.0       # the smallest catchment of a stream, in square metres
storm_depth_mm = 80.0      # optional, together with curve_number
curve_number = 72.0
```

The outlet moves to the nearest cell with a contributing area of at least `threshold`, by distance and not by size, and the op fails with a text when none is within `snap_metres`. Depressions are breached, as in `stream_order`. The first feature is the basin, with these properties:

| Property | |
|---|---|
| `square_metres`, `outlet_moved_metres` | the area, and the distance from the point to the centre of the outlet's cell |
| `reaches_edge` | true when a cell of the basin is at the border of the region or beside nodata. The basin can be larger then, and so can every number that follows from it |
| `mean_slope` | rise over run by Horn's formula, the mean of the cells with eight neighbours |
| `mean_height`, `height_curve` | the heights that 0, 10, 20 to 100 percent of the area lie above, so the first is the highest and the last the lowest |
| `flow_path_metres`, `flow_path_slope` | the longest way water takes to the outlet, between cell centres, and its fall over its length. Heights are the DEM's, before any cut or fill. The line is the second feature |
| `kirpich_minutes` | time of concentration after Kirpich (1940), `0.0195 L^0.77 S^-0.385` with the length in metres, equation 4-15 of the TxDOT Hydraulic Design Manual. `null` when the path does not fall. It was made from seven basins of 1.25 to 112 acres |
| `rain_mm`, `curve_number`, `runoff_mm`, `runoff_cubic_metres` | with a storm: the runoff depth after equations 10-11 and 10-12 of the NRCS National Engineering Handbook, part 630, with first losses of 0.2 S |
| `watershed_lag_minutes` | with a storm: time of concentration after the NRCS lag method, equation 15-4b of the same handbook, from the length of the flow path, the mean slope and the curve number. `null` for a curve number under 50 or over 95, where the handbook does not allow it. The handbook names 19 square miles as the upper limit of the area |

`water_hollows` and `hollow_depth` take a DEM with heights in metres and a layer with a `work_area` like `basin_report`. Each hollow is full to the point where it spills over:

```toml
[[layer.op]]
kind = "water_hollows"
smallest_cubic_metres = 10.0   # the default
```

`water_hollows` has one feature for each hollow, the largest volume first, and then one point for each hollow at the middle of the cell it spills over, with `spill_of_hollow` and `water_level`. The outlines have these properties:

| Property | |
|---|---|
| `hollow` | the number of the hollow, 1 for the largest |
| `square_metres`, `cubic_metres` | the area under water and the volume of the water, from whole cells |
| `greatest_depth`, `mean_depth`, `water_level` | in metres, the level in the heights of the DEM. The mean is the volume over the area |
| `spills_at_edge` | true when the spill point is at the border of the region or beside nodata. The hollow can hold more then |

After them comes one point for each gap, a group of nodata cells that does not touch the border of the region, at the lowest cell beside it. Nodata cells that touch the border are the end of the heights and have no point. At most 1000 have a point, those in the largest hollows first:

| Property | |
|---|---|
| `gap`, `gap_square_metres` | the number and the area of the gap |
| `cubic_metres_when_closed` | the volume of the hollow the gap is in when each gap is ground as high as the lowest cell beside it, 0 when that is under the smallest hollow |
| `gaps_in_all`, `gaps_in_hollows` | the number of all gaps in the region, and of those in a hollow |

`hollow_depth` is a raster of the depths of the same hollows in metres, with nodata on dry ground.

- A hollow inside another counts once, with the outer one and at its level. Cells are connected across sides and corners.
- Water leaves over the border of the region and into nodata, as in the hydrology ops. A hollow that the border cuts is full only to the lowest height there, and one missing cell at the bottom of a hollow empties it. Lidar terrain often has no heights on ponds. `fill_nodata` before this op closes the gaps with ground at the heights beside them, so the hollow around a pond counts and the water in the pond does not.
- Rain, seepage, evaporation, pipes and culverts are not known. The ground behind a road with a culvert is a hollow when the DEM has the road. `runoff` gives the water of one storm.
- A lake is level ground in most DEMs, so only the water above that level counts.
- The smallest hollow is a volume, since the number of hollows over a volume does not change much with the cell size: on 1 km² of level ground by lidar, 67 hollows hold 10 m³ or more in cells of 1 m and 78 in cells of 2 m, where 646 and 320 are deeper than 0.1 m. One cell of 30 m with 0.012 m of water has 10.8 m³, so a DEM like Copernicus GLO-30 needs a larger number: 1430 hollows of 900 km² of the Alps are 1411 from 10 m³ and 257 from 10,000 m³, which have 96.9% of the water. 0 counts every hollow, also those that rounding leaves on level ground after a change of CRS.
- Outlines with more than 300,000 points are refused with a 400, with a smallest hollow that fits when there is one. Coarse zoom levels compute the hollows of their own cells, so export at the resolution of the source for the numbers.

`curve_number_runoff` reads one band of classes and gives two: the runoff depth of a storm in mm and the curve number. `class_values` gives the number of each class, such as Manning's roughness. A class that is not in the table is nodata, and a class can be in it once.

```toml
[[layer.op]]
kind = "curve_number_runoff"
storm_depth_mm = 80.0
curve_numbers = [{ class = 10, value = 60 }, { class = 40, value = 78 }]

[[layer.op]]
kind = "class_values"
values = [{ class = 10, value = 0.1 }, { class = 40, value = 0.035 }]
```

`suitability` gives one band, how suitable each cell is from 0 to 1: the mean of the scores of its bands by their weights. Bands of several files come from a `vrt` source of `gdalbuildvrt -separate`.

```toml
[[layer.op]]
kind = "suitability"
# b0 is the slope: 25 degrees and more score 0, 2 and less score 1
lines = [{ band = 0, worst = 25.0, best = 2.0 }]
# b1 is the distance to a road
ranges = [{ band = 1, zero_below = 50.0, best_from = 200.0, best_to = 1000.0, zero_above = 5000.0 }]
# b2 is land cover
classes = [{ band = 2, class = 30.0, score = 1.0 }, { band = 2, class = 40.0, score = 0.6 }]
weights = [{ band = 0, weight = 3.0 }, { band = 1, weight = 2.0 }, { band = 2, weight = 1.0 }]
ruled_out = [{ band = 0, from = 30.0, to = 90.0 }, { band = 2, from = 80.0, to = 80.0 }]
```

- Each band has one score: a row of `lines`, a row of `ranges` or its rows in `classes`. The score is a straight line between the two values of a row, and 0 or 1 past them. With `zero_below` equal to `best_from` the score steps from 0 to 1.
- `weights` has a row for each band with a score, in any unit, and they are divided by their sum. Or `comparisons` has a row for every two of them, `{ more_important = 0, less_important = 1, times = 3.0 }` with `times` from 1 for equal to 9, for 2 to 10 bands. The weights are then the main eigenvector of the table (Saaty 1980). Comparisons with a consistency ratio over 0.1 are refused. The message names the one that fits the others least. With three bands no single one can be found, so it gives for each comparison what the other two make of it, up to 9, the highest number that can be typed.
- A cell with a value from `from` to `to`, both included, is nodata, whatever its other bands have. So is a cell that is nodata in any band of the tables, also in one that is in `ruled_out` alone, and one whose class is not in the table. A mask with a value inside a park and nothing outside therefore empties the map: give its outside a number that is not ruled out, such as 0, or make polygons of it with `polygonize` for `ruled_out_areas` of the raster op. The report of the raster op says so when such a raster has no value in most of the area.
- A band with a table of `classes`, or with a single value ruled out (`from` equal to `to`), has the value kind `categorical`, since averages of codes are codes of other classes. A range of codes is not refused on a band of numbers, but there it misses cells at the edge of a class or takes in averages, so codes always go on a categorical band. A source with one `value_kind` for all bands can be `categorical` as a whole: its bands of numbers are then not smoothed between cells.

`best_areas` gives the connected cells with high values of a one-band raster as polygons, over the whole `work_area`, whose CRS is projected and in ground distances.

```toml
[[layer.op]]
kind = "best_areas"
smallest_square_metres = 50000.0
lowest_score = 0.8               # or total_square_metres = 2000000.0
```

- Every cell of an area has at least `lowest_score`. With `total_square_metres` the limit is the highest one at which the areas of at least `smallest_square_metres` add up to that total. They can be much larger together, since cells of one score come in at once and small patches count from the moment they are large enough. The report of the raster op has a note when they are over 1.1 times the total.
- Cells that touch at a corner only are not connected. A hole stays a hole.
- `lowest_score` is rounded to f32 for an f32 raster, so that 0.9 includes the cells written as 0.9.
- The properties are `rank`, 1 for the highest mean, `mean_score`, `square_metres` and `score_limit`, the lowest score a cell may have. The ranking compares the means as f32, to about seven digits, and of areas with the same mean the larger one comes first.
- A pull fails when no area is large enough, and when the outlines have over 300,000 corners.

The least cost ops find the cheapest way from the nearest of one or more `starts`, points in degrees, to every cell of the layer's `work_area`, whose CRS is projected. Each zoom level computes the region again on its own cells, so a cost or a path differs a little between zoom levels. Export at the resolution of the source for the numbers to plan with.

- `cumulative_cost` takes any one-band layer as the cost of moving one CRS unit through a cell, such as a slope through `bandmath` or land cover through `reclassify`, and gives the accumulated cost. A step between two cells costs the mean of the cells it crosses times its length.
- `walking_time` takes a DEM in metres and gives the seconds a walker needs from the start: 5 km an hour, 30 minutes for every 300 m climbed (Naismith), 10 minutes less for every 300 m descended and 10 minutes more on descents steeper than 12 degrees (Langmuir, with r.walk's reading that the saving starts at the first metre of descent and not at 5 degrees). The CRS of the `work_area` needs the distances on the ground, such as a UTM zone. Web mercator is refused, but other projections that stretch distances are not: in EPSG:3395 the times at 46 degrees north are 44% too long.
- `least_cost_path` also takes a `destination` and gives the cheapest path as one line from the start to the destination, through cell centers, with its total in the property `cost`. With `minimize = "walking_time"` the input is a DEM and the property is `walking_time` in seconds. A start and a destination in one cell give no line.

A step goes to one of 16 cells, the 8 neighbours and the 8 a knight's move away, so over a uniform cost the result is at most 2.8% above the straight line. A cost of 0 is free. Nodata cells are barriers, also where two of them touch only at a corner, and cells no path reaches are nodata. A start or destination outside the region fails at startup.

A tile, export or zonal request answers 400 with the reason when a start or the destination is on a nodata cell, no path reaches the destination, a cost is negative or infinite, or an elevation is infinite. An input reprojected or resampled on the way has nodata in place of infinite cells.

A barrier narrower than a cell can vanish at coarse zoom levels. Costs and paths then cross it, so the answer can differ by zoom: a destination behind a thin closed barrier can give a line at a coarse zoom and a 400 at a finer one, and so can a start on the barrier.

```toml
# a pipeline that avoids steep ground: each metre costs 1 on the flat and 4 on a slope of 30 degrees
[[layer]]
name = "pipeline"
source = { kind = "cog", path = "dem-utm32.tif" }
work_area = { crs = "EPSG:32632", region = [360000.0, 5140020.0, 390000.0, 5170020.0], resolution = 30.0 }

[[layer.op]]
kind = "slope"

[[layer.op]]
kind = "bandmath"
expr = "1 + b0 / 10"
min = 1.0
max = 10.0

[[layer.op]]
kind = "least_cost_path"
starts = [[7.23, 46.61]]
destination = [7.535, 46.646]
```

`geoplumb run layers.toml pipeline --bbox 360000,5140020,390000,5170020 --crs EPSG:32632 --resolution 30 -o pipeline.geojson` writes the line.

The fire ops estimate how a surface fire spreads, a fire in grass, shrubs, litter and slash, from heights, a map of fuel and one steady weather. They are for planning and not for decisions during a fire. They leave out fire in tree crowns, flying sparks, changing weather, firefighting, and the time a small fire needs to reach its full speed. A real fire can be much faster.

- `fire_spread_rate` gives the rate where the fire is fastest in metres a minute (`b0`) and the direction it heads to in degrees from north (`b1`). The rate is 0 where the fuel is too wet to burn, and `b1` is nodata where the fire is as fast in every direction.
- `fire_arrival_time` gives the hours from the start until the fire is in a cell, up to `hours`. Cells it does not reach are nodata.
- `fire_path` gives the way the fire takes to `destination` as one line with the properties `hours` and `reaches_edge`. The second is true when the fire is at the edge of the region before it is at the place, and then a faster way can lead outside.

```toml
[[layer]]
name = "cover"
source = { kind = "cog", path = "worldcover.tif", value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }

[[layer]]
name = "fire"
source = { kind = "cog", path = "dem-utm32.tif" }
gray = { min = 0.0, max = 6.0 }
work_area = { crs = "EPSG:32632", region = [360000.0, 5140020.0, 390000.0, 5170020.0], resolution = 30.0 }

[[layer.op]]
kind = "fire_arrival_time"
fuel = "cover"                      # the layer with the classes of fuel
fuel_models = [                     # trees, shrubs, grass, crops and sparse plants of ESA WorldCover
  { class = 10, fuel_model = 8 },
  { class = 20, fuel_model = 5 },
  { class = 30, fuel_model = 1 },
  { class = 40, fuel_model = 3 },
  { class = 60, fuel_model = 1 },
]
wind_at_flames_of_classes = [{ class = 10, percent = 15.0 }]
starts = [[7.33, 46.49]]
hours = 6.0
wind_kmh = 25.0                     # 10 m above open ground
wind_from = 270.0
dead_moisture_percent = 6.0
```

The layer of the op has the heights in metres. `fuel` names a layer of classes, and `fuel_models` gives the number of the fuel model of each class. A class that is not in the table stops the fire, so give fields and grass a model too: without grass, a fire in the Alps burnt 0.005 km² in 6 hours in place of 0.6. The report of a published op lists the classes without a fuel model with their areas. Without a table the classes are the numbers themselves, as in the FBFM13 and FBFM40 rasters of LANDFIRE, whose classes 91 to 99 do not burn. A map with any other class is then refused with a 400. There is no table for a land cover map such as ESA WorldCover. The numbers are 1 to 13 (Anderson 1982) and 101 to 109, 121 to 124, 141 to 149, 161 to 165, 181 to 189 and 201 to 204 for GR1 to SB4 (Scott and Burgan 2005). The choice of a fuel model for a land cover is yours, and both reports have photographs of each.

| Setting | Meaning |
|---|---|
| `starts`, `burning_area` | points, and an area that burns from the first minute as the coordinates of a GeoJSON MultiPolygon. One of the two is required. Every cell an area touches burns. A start, or a polygon of the area, that sets no cell on fire answers 400 |
| `wind_kmh`, `wind_from` | the speed 10 m above open ground, and the direction the wind comes from in degrees from north |
| `wind_at_flames_of_classes` | the share of that wind at the flames of single classes, for forest. Without it, the share follows from the depth of the fuel on open ground (Andrews 2012), 24% over litter and 48% over chaparral. Under trees it is less, 7 to 26% in table 6 of that report |
| `wind_at_flames_percent` | one share for all classes that have none of their own. It slows open ground too: with 10% a fire in short grass is six times slower than with the share of open ground, so leave it out where grass or shrubs are part of the area |
| `dead_moisture_percent` | of dead grass, leaves and twigs up to 6 mm. Dead wood up to 25 mm gets 1 percent more and up to 76 mm 2 more, as in the scenarios of Scott and Burgan |
| `grass_moisture_percent`, `shrub_moisture_percent` | of living grass, 60 when absent, and of living shrubs, 90. In the models with curing grass, all grass is dead at 30% and none at 120%. For a dry summer set 30: a fire in model GR2 is then 40% faster than with 60 |

The rate is that of Rothermel (1972) with the changes of Albini (1976), the equations Andrews (2018) lists. Rothermel's limit on the wind is left out, as that report advises. Wind and slope are added as vectors. A fire from one point grows to an ellipse with the start in a focus and the length to width of Finney (1998), at most 8. `fire_arrival_time` is the shortest travel time over these ellipses, as in Finney (2002), by a search over 32 to 68 straight moves a cell, which lie closest together around the heading. On level ground with one fuel the hours are 0.5% too long on average, and up to 5% beside the heading of the longest ellipses. In a patchwork of fuels they are 2 to 5% too long, more where the patches are single cells, and in single places up to twice as long, since the way goes from cell centre to cell centre and not along the edge of a patch. A smaller `resolution` reduces it: cells cut 3 by 3 took the median from 1.8 to 0.6%. The distances are those along the slope, 15% longer than on the map at 30 degrees.

Cells without fuel and cells without a slope, those beside nodata and at the border, do not burn. A road or a river one cell wide stops the fire, also where its cells touch only at a corner. Each zoom level computes the region again on its own cells, where a narrow river can vanish. In them a start without fuel moves to the nearest cell that burns. `fire_arrival_time` and `fire_path` need a `work_area` in a projected CRS whose distances are within 5% of those on the ground, so not web mercator or world mercator. `walking_time` has the same limit.

```toml
[[layer]]
name = "streams"
source = { kind = "cog", path = "dem.tif" }
gray = { min = 0.0, max = 6.0 }
work_area = { crs = "EPSG:32632", region = [381990.0, 5145210.0, 419010.0, 5183190.0], resolution = 30.0 }

[[layer.op]]
kind = "stream_order"
threshold = 1000350.0
```

`flood_depth` gives the depth of the water at `water_level` over each cell that is lower than it and connected to a starting point through such cells, and nodata elsewhere. The level is in the DEM's units and vertical datum. Cells are connected across sides and corners, so water follows a river that runs diagonally and also passes a wall one cell wide that runs diagonally. The region is that of the layer's `work_area` when it has one, as for `sieve` below, and water does not go around through ground outside it. A starting point outside the region fails at startup. One on nodata or on ground at or above the level answers 400 with its coordinates in the op's input CRS and the ground height. Zoomed out past the DEM's cell size, a cell is the mean of its ground, so a point in a narrow valley can be above the level there and floods nothing until zoomed in, with no error.

```toml
[[layer.op]]
kind = "flood_depth"
water_level = 562.5
starting_points = [[7.65, 46.72]]
```

`solar_energy` needs the layer's `work_area` as the hydrology ops do, takes `date = "YYYY-MM-DD"`, and gives the solar energy that falls on each cell over that day under a clear sky, in Wh/m2 of the sloped surface: direct, diffuse and reflected from the ground, with shadows cast by the terrain. `output = "sun_hours"` gives the hours of direct sun instead. `linke_turbidity`, from 1 to 10, is 3 when absent and `albedo` is 0.2, the defaults of GRASS `r.sun`. Heights are in metres. The sun's path comes from the date, its year included, and the longitude and latitude of each cell. The date is from 1800 to 2200. A cell the crs has no place on earth for is an error. Slopes and directions are measured on the ground, so web mercator and polar crs work too. The region is computed whole, and terrain outside it casts no shadow: make the region reach past the area of interest to the mountains around it. A wall or dam one cell thick that runs oblique to the grid lets some sun through, here and in the two ops below, so use cells of half its width. The outermost cells of the region and cells next to nodata have no value. The layer names its own `gray`.

```toml
[[layer]]
name = "december-sun"
source = { kind = "cog", path = "dem.tif" }
gray = { min = 0.0, max = 2000.0 }
work_area = { crs = "EPSG:32632", region = [381810.0, 5152080.0, 411810.0, 5182080.0], resolution = 30.0 }

[[layer.op]]
kind = "solar_energy"
date = "2026-12-21"
```

`wetness_index` shows where the ground stays wet, from a DEM with heights in metres. It is ln(a / s) after Beven and Kirkby (1979): `a` is the ground that drains through a metre of contour, in metres, and `s` the slope. The water of a cell is split over all its lower neighbours as in `flow_accumulation` with `partition = "multiple"` (Quinn and others 1991), and `s` is the mean of the slopes down to them, weighted by the water each one gets. It needs the layer's `work_area` as the hydrology ops do, web mercator is refused, and depressions are cut through as with `breach`. A cut lies on the map as a line of wet cells, also where it runs through a dam or a bridge that stands dry.

Flat ground has a slope of 0 and no finite index. Its cells get the slope of half a height step over the width of a cell, as in Wolock and McCabe (1995), and so does every cell with less slope. The height step is 1 cm, so ground counts as flat under a slope of 0.017 percent in cells of 30 m and of 0.5 percent in cells of 1 m. Lakes and river plains are among the wettest cells and still differ by the ground that drains into them. GRASS `r.topidx` leaves such cells empty. The outermost cells of the region and cells next to nodata have no value. Where a slope runs along such an edge, or up to 30 degrees off it, the first two or three cells inside are too wet, by up to about 0.8 on a straight slope, since part of the water that leaves over the edge comes back in. The region has to reach uphill to the ridges, and should be some cells larger than the ground you look at. The index is higher in larger cells, so compare maps of one cell size, and export at the resolution of the DEM.

```toml
[[layer]]
name = "wetness"
source = { kind = "cog", path = "dem.tif" }
gray = { min = 4.0, max = 16.0 }
work_area = { crs = "EPSG:32632", region = [356000.0, 5190000.0, 386000.0, 5205000.0], resolution = 30.0 }

[[layer.op]]
kind = "wetness_index"
```

`landslide_rain` gives the steady rain, in mm a day, at which thin soil slides on each slope, after Montgomery and Dietrich (1994), the method of SHALSTAB. The lower the rain, the more likely a slide. It takes the same DEM, `work_area` and region as `wetness_index`, and beside such an edge its rain can be less than half of the right one. The result has two bands, and PNG tiles draw the first:

| | `b0`, the rain | `b1`, the state |
|---|---|---|
| the slope is too steep even for dry soil, often bare rock | 0 | 1 |
| the slope slides in enough rain | mm a day | 2 |
| the soil stays when it is wet up to the surface | nodata | 3 |
| the cell or one of its eight neighbours has no height, or lies outside the region | nodata | nodata |

Tiles, and exports that are not on the cells of the `work_area`, mix the rain of neighbouring cells, so ground of state 3 can show a rain and ground of state 1 a rain over 0. The state is never mixed, so read it where the two differ.

`bandmath` with `b1` takes the state out for an op that reads one band. The rain of `b0` goes on until the flow in the soil no longer changes, less what plants and deep ground take up. A storm of a few hours has to be stronger, so use the map to compare slopes. It knows no rock slides, no deep slides and no slope that is cut or built on. Its settings are the soil, one for the whole region:

| Setting | Default | What to set |
|---|---|---|
| `soil_depth_metres` | 1 | depth down to rock or dense ground, straight down |
| `soil_kilograms_per_cubic_metre` | 1600 | weight of the wet soil, 1600 to 2000 as a rule |
| `friction_angle_degrees` | 45 | the steepest slope dry soil without roots stays on, about 35 for sandy soil |
| `cohesion_kilopascals` | 0 | the hold of roots and clay |
| `conductivity_metres_per_day` | 65 | how fast water runs through the soaked soil |

The defaults are those of the SHALSTAB manual. It leaves the cohesion at 0 because roots differ from place to place, and takes 45 degrees, more than most soils have, to make up for it. When you set a cohesion, set the measured friction angle too. The depth times the conductivity is 65 m² a day, measured in the hills of Oregon. The rain is proportional to the conductivity, which differs a hundredfold between soils, so without a measured one read the map as an order of slopes and not as amounts of rain.

```toml
[[layer.op]]
kind = "landslide_rain"
soil_depth_metres = 1.5
friction_angle_degrees = 35.0
cohesion_kilopascals = 4.0
```

Three ops compare the height of a cell with the square window around it that reaches `distance_metres` to each side. Windows end at the raster's edge and leave out nodata.

- `largest_deviation` takes `smallest_distance_metres` and `largest_distance_metres` and gives two bands. The first is the height minus the mean of the window, in standard deviations of the window's heights (Wilson and Gallant 2000), from the window where it is farthest from 0 (Lindsay and others 2015). It is above 0 on hills and below 0 in hollows, and 0 on level ground. The second band is the distance of that window in metres. The windows grow by one cell up to 10 cells and by a tenth past that, and 99 of 100 cells of the Alps at 30 m keep 99.3 percent of the deviation that all windows give. The two distances may be equal.
- `slope_position` takes `distance_metres` and `flatness_degrees`, 5 when absent, and gives the classes of Weiss (2001) by that deviation, as De Reu and others (2013) use it: 1 ridge over 1, 2 upper slope over 0.5, 5 lower slope under -0.5, 6 valley under -1, and between -0.5 and 0.5 it is 3 middle slope, or 4 flat where the slope is `flatness_degrees` or less. Weiss divides by the standard deviation of the whole raster instead, so his classes depend on where a raster ends. A cell between -0.5 and 0.5 in the raster's outer ring or beside nodata has no slope and is nodata. On a plain the deviation is as large for a ditch as for a valley in the mountains.
- `height_percentile` takes `distance_metres` and gives the cells of the window that are lower, in percent. A few wrong heights change it little. Cells of equal height are not lower, so a lake is at 0.

`slope_position` is u8 with nodata 255 and categorical, the others are float64. The distances are on the ground at every zoom, as the search of `geomorphon` is, but a window has at least one cell to each side, so on a level with cells of 640 m a distance of 100 m is 640 m. A distance under one cell of the DEM is refused at startup. One over 1000 cells of a tile or export answers 400 with the longest that fits. Time grows with the logarithm of the distance for the deviation and with the distance for the percentile.

```toml
[[layer]]
name = "sizes-of-hills"
source = { kind = "cog", path = "dem.tif" }
gray = { min = -3.0, max = 3.0 }

[[layer.op]]
kind = "largest_deviation"
smallest_distance_metres = 60.0
largest_distance_metres = 3000.0
```

`solar_energy_of_period` takes `first_date` and `last_date` in place of `date`, both days included, and gives the energy of all days together in kWh/m2. It needs and leaves out the same as `solar_energy`. A period of up to 13 days is added up day by day. For a longer one the energy is computed for 13 declinations of the sun from the lowest to the highest of the period, and each day is interpolated between two of them, so a century takes as long as two weeks. Over the Alps the result is within 0.3% of the sum of all days of a year on 95% of the cells, and within 0.6% for a part of a year. Further north the noon sun of winter is lower, and a winter from November to February is within about 1% at 60 degrees and 2% at 70 degrees. A single cell can be several percent off where a ridge hides the noon sun for a part of the period. The sky is clear on every day, so the sum is higher than what a year with clouds has. A map tile answers 400 when the region has more than 76923 cells, use `geoplumb run` for those.

```toml
[[layer.op]]
kind = "solar_energy_of_period"
first_date = "2026-01-01"
last_date = "2026-12-31"
```

`horizon_report` takes the same `work_area` and DEM as `solar_energy`, a `point` and a `date`, and gives the point, moved to the middle of its cell, with these properties:

```toml
[[layer.op]]
kind = "horizon_report"
point = [7.65, 46.65]
date = "2026-12-21"
```

| Property | |
|---|---|
| `horizon_degrees` | height of the horizon in 360 compass directions, a degree apart from north on. 0 where no ground is higher |
| `sun_periods` | start and end of each time the sun reaches the point on the date, in UTC. A day is the 24 hours around noon at the point, so far from Greenwich it covers two UTC dates |
| `sun_hours`, `sun_hours_by_month` | hours of direct sun on the date, and in each month of its year |
| `sun_hours_above_level_horizon`, `sun_hours_by_month_above_level_horizon` | the same without any terrain |
| `heights_end_metres`, `heights_end_azimuth` | distance to the end of the heights where it is shortest, and that direction |
| `ground_height`, `highest_height` | height of the point's cell and of the highest cell of the region |
| `open_directions` | directions in which a mountain outside the heights, as high as the highest cell, could stand above this horizon |
| `metres_to_hide_the_highest` | distance from which such a mountain is hidden in every direction, by the horizon and the curvature of the earth |
| `crosses_gap` | whether a direction crosses cells without a height, which hide nothing |

The sun reaches the point when its middle is above the horizon. `solar_energy` also takes the slope of the cell, averaged over its neighbours, and counts no direct sun while that slope faces away, so its `sun_hours` can be lower. The bending of light in the air is left out, so over a level horizon the sun is seen some minutes longer than `sun_periods`, and near the polar night up to two hours. In mountains the hours are 1 to 2% too high on average, and at one point 10% and more, since a cell is lower than the ridges inside it. The point is at ground level. Terrain outside the region hides nothing: when `open_directions` is above 0, make the region reach `metres_to_hide_the_highest` from the point. Where higher mountains than `highest_height` stand outside, it has to have them in it, also when `open_directions` is 0. A small region in a valley often gives 0 while the mountains around it hide the sun. A point on the outermost cells of the region or beside a cell without a height answers 400.

`valley_flatness` has no settings and needs the layer's `work_area`, in a projected CRS other than web mercator. Ground that is flat and lower than what lies around it has a high index. Under 0.5 a cell is no valley floor, from 0.5 to 1.5 it is a small or steep one, and each further step is a floor three times as wide and half as steep. The steps, thresholds and smoothing are those of the paper. Two things are not in it and are our choice: a cell three times larger has the mean height of its nine cells, and levels are added while the work area is wider than 39 cells of the last level, so a larger area has higher numbers for wide plains. The steepest flat ground is 16 percent for cells of 25 m and halves when cells are three times as large, so it is 14.3 percent for 30 m. The numbers of rasters with different cell sizes do not compare: the paper adds 1 for cells of 75 m and 2 for cells of 250 m, and this op adds nothing. Level ground has one number. GRASS's addon `r.valley.bottom` smooths over a wider circle than the paper, counts cells of equal height as lower, so it finds no floor on ground that is exactly level, and takes its `t_rf` for `t_vf`.

`ls_factor` gives the slope length and steepness factor of the soil loss equation RUSLE, a number without a unit, from a DEM with heights in metres. It needs the layer's `work_area` as the hydrology ops do, and web mercator is refused. The method is Desmet and Govers (1996): the ground that drains into a cell, split over all lower neighbours, takes the place of the slope's length, so ground where flow converges gets a higher factor. It departs from their published equation in one point: that equation gives slopes that face between the compass points up to 32 percent too little, so the drained ground is divided by the mean step the flow takes to its neighbours and not by the width of the cell across the slope. The mean over a straight slope is then within 5 percent of the factor of the RUSLE handbook, whichever way the slope faces, and within 10 percent where flow spreads or converges evenly. Depressions are cut through as with `breach`. `longest_slope_metres` limits the length, 121.92 (400 feet) when absent. The RUSLE manual of the USDA says that slopes usually do not exceed it. Set the measured length where you know it, such as from a road or ditch down to the next one, and never more than 304.8 (1000 feet), since on most land the runoff gathers in channels before that. In the Alps 304.8 gives a mean factor 1.6 times that of 121.92, on farmland 1.3 times. Cells steeper than 60 percent are nodata, since the table of the handbook ends there, and their runoff still reaches the ground below. The region has to reach uphill to where the runoff starts, and its outermost cells and cells next to nodata have no value. The factor depends on the cell size, so export at the resolution of the DEM. Warp the DEM to the CRS of the `work_area` first and give the export a bbox on its cell edges, otherwise the export is resampled and cells steeper than 60 percent get the values of their neighbours. Give no other input of the layer smaller cells: the layer is worked out on the cells of its finest input. The layer names its own `gray`.

Yearly soil loss in tonnes per hectare is the product `R * K * LS * C * P`, a `combine` that multiplies the layers of the factors, with the constant ones in a `unary` after it. Nothing checks the units, and a mix of SI and US factors gives a wrong number without an error:

| factor | SI unit | from a US value |
|---|---|---|
| `R`, rain | MJ mm / (ha h year) | times 17.02 |
| `K`, soil | t ha h / (ha MJ mm), 0.003 to 0.09 | times 0.1317 |
| `LS`, `C` cover, `P` practice | none | the same |
| soil loss | t / (ha year) | tons per acre times 2.242 |

`K` from US tables, GRASS `r.uslek` among them, is 0.02 to 0.7 and needs the conversion.

```toml
# land cover in cells of 10 m, to be put on the cells of the DEM
[[layer]]
name = "worldcover"
source = { kind = "cog", path = "worldcover.tif", value_kind = "categorical" }

[[layer]]
name = "soil-loss"
fanin = { kind = "combine", op = "multiply" }
gray = { min = 0.0, max = 50.0 }
work_area = { crs = "EPSG:32632", region = [356000.0, 5190000.0, 386000.0, 5205000.0], resolution = 30.0 }

[[layer.input]]
source = { kind = "cog", path = "dem-utm32.tif" }

[[layer.input.op]]
kind = "ls_factor"

# K in t ha h / (ha MJ mm)
[[layer.input]]
source = { kind = "cog", path = "soil-erodibility.tif" }

# C by land cover class, here 0.003 for forest and 0.2 for cropland
[[layer.input]]
source = { kind = "cog", path = "worldcover-30m.tif", value_kind = "categorical" }

[[layer.input.op]]
kind = "reclassify"
classes = [
    { min = 10.0, max = 11.0, value = 0.003 },
    { min = 40.0, max = 41.0, value = 0.2 },
]

# nodata in channels, cells that drain 10 hectares or more
[[layer.input]]
source = { kind = "cog", path = "dem-utm32.tif" }

[[layer.input.op]]
kind = "flow_accumulation"

[[layer.input.op]]
kind = "reclassify"
classes = [{ min = 0.0, max = 100000.0, value = 1.0 }]

# R of 1000 MJ mm / (ha h year) times P of 1
[[layer.op]]
kind = "unary"
op = { multiply = 1000.0 }
```

The first command warps the DEM, the second writes the land cover on its 30 m cells, each with its most frequent class, the third the soil loss. All three have the same bbox and cell size.

```sh
gdalwarp -t_srs EPSG:32632 -tr 30 30 -te 356000 5190000 386000 5205000 -r bilinear -of COG dem.tif dem-utm32.tif
geoplumb run layers.toml worldcover --bbox 356000,5190000,386000,5205000 --crs EPSG:32632 --resolution 30 --resampling mode -o worldcover-30m.tif
geoplumb run layers.toml soil-loss --bbox 356000,5190000,386000,5205000 --crs EPSG:32632 --resolution 30 -o soil-loss.tif
```

The result is the mean yearly loss by sheet and rill erosion over many years. It is not the loss of one storm or one year. Gullies, stream banks and landslides are not in it, and neither is deposition: soil that settles at the foot of a slope or in a hedge still counts as lost, so the sum over a catchment is not the sediment that reaches its stream. Use a terrain model of the bare ground: in a surface model such as Copernicus GLO-30 the edge of a forest or a building is a steep slope with a high factor. A road, ditch or field edge that is not in the DEM does not stop the flow, and the factor below it is too high. The values are higher than those of the European Union's LS map (Panagos and others 2015), which leaves out slopes over 50 percent and has means of 3.7 for grass and 6.6 for forest in Austria. The map was made with the tool `LS-Factor, Field Based` of SAGA. With its default settings that tool gives 1.9 for the last 30 m of a straight slope of 10 percent and 300 m, where the equation of Desmet and Govers gives 6.7: it puts in the drained area per metre of contour, in m, where the equation takes the area in m2. The paper does not give the settings used for the map, so whether this explains its lower values is not known. Do not mix factors from the two in one report.


`runoff` simulates a storm of steady rain on dry ground and gives three bands: `b0` is the water depth in metres at the end of the storm, `b1` the water leaving each cell in m³/s, `b2` the flow per metre of width in m²/s. PNG tiles draw the depth. The DEM is in metres, and a value below -12000 or above 9000 that is not nodata is refused. It needs the layer's `work_area` as the hydrology ops do, and every field is required. This example is for `geoplumb run`: as map tiles, a site of 300 m at 1 m is refused:

```toml
[[layer]]
name = "site-drainage"
source = { kind = "cog", path = "site-1m.tif" }
gray = { min = 0.0, max = 0.3 }
work_area = { crs = "EPSG:32632", region = [382600.0, 5150600.0, 382900.0, 5150900.0], resolution = 1.0 }

[[layer.op]]
kind = "runoff"
rainfall_mm_per_hour = 50.0
infiltration_mm_per_hour = 5.0
duration_minutes = 60.0
roughness = 0.03                # Manning's n, 0.011 for asphalt, 0.03 for short grass, 0.1 for dense brush
```

- Water ponds behind walls and in depressions until it flows over. It crosses the sides of a cell and not its corners, so a ditch one cell wide that runs diagonally on the DEM holds water back. On five 3 km squares of the Alps on 30 m cells, 1 to 32% of the stored water stood in cells that drain over a corner only.
- `b2` is the water that passes each second through a gate one metre wide that stands square to the flow. To get the flow of a channel in m³/s, for a culvert or a ditch, add it up over the channel's cells in the file `geoplumb run` writes at the DEM's CRS and cell size. A map tile is resampled to the largest values, so its sum is too high.
  - A channel along the rows or columns of the DEM: add the cells across it and multiply by the cell size in metres. Three cells of 10 m with 0.2, 0.5 and 0.2 carry 0.9 * 10 = 9 m³/s.
  - A channel at an angle to them: that sum is too high, by 41% at 45 degrees. Take a piece of the channel instead, all its wet cells from bank to bank in five or more whole rows, or whole columns where it runs more east to west. Add the cells, multiply by the area of one cell and divide by the length of the piece, measured along the middle of the channel. A sum of 4.0 on 10 m cells over 71 m of channel is 4.0 * 100 / 71 = 5.6 m³/s.
  - In a valley with a 20 m channel at 0, 27 and 45 degrees to the grid this gave 1% less to 5% more than the rain above it on 10, 5 and 2.5 m cells, with one cell beside each bank. Two large channels in the Alps gave 2% less to 7% more on 30, 10 and 5 m cells, and up to 13% less when the shallow water at their edges was left out. Each further cell of hillside adds a few percent. As a check, once the flow is steady it equals the rain minus the infiltration, times the upstream area, such as from `flow_accumulation`.
- A channel one cell wide, with much lower values on both sides, is read from `b1`: any one of its cells has the flow, within 3% at every angle where its cells touch by their sides. Where such a channel bends, `b2` is 30% too low in the single cell. In a wider channel `b1` does not give the flow: its largest cell was 6 to 91% too low, and the sum over its cells was up to 66% too high, since each cell also counts the water it passes sideways.
- The region border and nodata cells are outlets, and no water enters from outside. Make the region larger than the site, up to the divide where water would flow in.
- Use a CRS with true distances, such as UTM. Web mercator at 46 degrees of latitude makes slopes 1.4 times too gentle.
- Each zoom level is its own run on that level's cells, and coarse cells lose walls and ditches. Flow oblique to the grid spreads sideways on coarse cells and stores too much water: on five 3 km squares of the Alps the water outside depressions went down by 10 to 14% from 30 m to 10 m cells. On two of them, compared with the steady flow along single flow lines, hillsides stored about twice the water on 30 m cells and 30 to 45% too much on 10 m, most of it beside channels. GRASS's `r.sim.water` is closer there, with 55 to 101% and 10 to 21%. In a channel with a known depth `runoff` is closer, 1.5 to 4% too deep with four cells across it against 14 to 19%.
- A storm that ends before the flow is steady gives too low a flow on coarse cells, which is the unsafe side for a culvert. Out of a 1.5 km square of the Alps, against 5 m cells, a storm of 20 minutes gave 34% less on 30 m cells and 15% less on 10 m, one of 30 minutes 26% and 4% less.
- A run uses all cores and gives the same answer on any number of them. A 60 minute storm on eight Arm Cortex-X925 cores took 2 s for 100 by 100 cells at 1 m, 6 s for 200 by 200 and 22 s for 300 by 300, and at 30 m 5 s for 300 by 300 cells and 46 s for 1000 by 1000.
- A tile request waits for the whole run the first time. A tile whose run is estimated at over 2e8 cell steps, 10 s at most on one Cortex-X925 core, answers 400 with the longest `duration_minutes` that fits at that zoom level. A 60 minute storm fits on 110 by 110 cells of an open 1 m slope and on 218 by 218 of the 30 m Alps. The estimate is 1.3 to 4 times too high for a storm of an hour and more for a shorter one. For a longer storm or a larger site, export the layer once with `geoplumb run`, which has no such limit, and serve the file.

`smooth_terrain` follows WhiteboxTools' `FeaturePreservingSmoothing` (Lindsay, Francioni and Cockburn 2019). The direction the ground faces in each cell becomes the mean of those within 5 cells that differ from it by less than an angle, 10 degrees for `light`, 20 for `medium` and 45 for `strong`. The heights are then moved toward the planes of their neighbours five times, and end at most `largest_change_metres` from where they were. Nodata stays nodata. The output is float32. A chunk is computed from the 11 cells around it. Cells are those of the level that is read, so a zoomed out tile is smoothed over more ground. `mean_shift` is for images: it brings near values together, which makes steps out of a slope.

What it does to the ground at `medium`:

- In 0.5 m lidar terrain, ditches and ridges of 0.1 to 0.15 m lost 38 to 50 % of their height, those of 0.2 to 0.3 m 18 to 24 %, and those over 0.4 m up to 4 %. Low mounds over 0.4 m with sides under 24 degrees lost 17 %.
- A dike or ditch 1 m high or deep and one 2 m cell wide loses half of it.
- The edges of a dike or wall move. The top of a dike 2 m high with a crest of 6 m rose by 0.26 m on 2 m cells, and a wall of 2 m on 1 m cells became a ramp from 0.5 to 1.5 m. Take heights for a flood from the original DEM.
- A single wrong cell stays when it is as steep as a wall, such as a spike of 5 m on 1 m cells.
- On cells of 10 m in hills it made the slope less accurate, and a larger change flattened more real ground. The raster op adds a note to its summary for cells over 2.5 m, and when over 3 % of the cells moved by the largest change.

`groundwater_level` gives the level of the groundwater in one layer of ground, in metres above the same zero as the raster, from rain that seeps in, rivers, lakes and wells. With `wells` it has a second band, how far they lower the level. The raster has the heights of the ground, or for a confined layer the heights of its top. It needs the layer's `work_area` as the hydrology ops do. A CRS whose distances are over 5 % off on the ground, such as web or world mercator, is refused.

```toml
[[layer]]
name = "groundwater"
source = { kind = "cog", path = "dem.tif" }
gray = { min = 380.0, max = 460.0 }
work_area = { crs = "EPSG:32632", region = [380000.0, 5150000.0, 383000.0, 5153000.0], resolution = 20.0 }

[[layer.op]]
kind = "groundwater_level"
thickness_metres = 25.0
conductivity_metres_per_day = 10.0     # 0.01 for silt, 10 for sand, 500 for gravel
recharge_mm_per_year = 250.0
fixed_levels = [{ value = 392.5, geometry = { type = "LineString", coordinates = [[7.43, 46.5], [7.47, 46.52]] } }]
wells = [{ value = 800.0, geometry = { type = "Point", coordinates = [7.45, 46.515] } }]
pumping_days = 90.0                    # leave out for the level that lasts
storage = 0.2                          # needed with pumping_days
```

- `fixed_levels` are rivers and lakes with their water level, GeoJSON geometries in longitude and latitude. With `fixed_levels_are = "depths_below_ground"` the value is the depth of the water below the raster, so one number fits a river that falls along its way. A river gives and takes any amount of water at its level, over the whole depth of the layer, so no groundwater passes under it.
- The value of a well is the water it pumps in cubic metres a day, below zero where it puts water into the ground. A well is a point.
- `cover = "unconfined"`, the default, is a layer the water fills up to its level. Water that reaches the ground comes out there, as a spring or wet ground, and leaves the model. `cover = "confined"` is a layer that is always full, below clay or rock that lets no water through.
- `storage` is the water a cubic metre of ground gives off when the level falls by a metre, about 0.2 in open sand, and for a confined layer the water of the whole thickness below a square metre, about 0.0001. With `pumping_days` the pumping starts from the level that lasts without wells.
- `bands` names the bands of the source, `["top"]` when absent. `["top", "bottom", "conductivity", "recharge", "storage"]` in any order and number, with `top` always there, take rasters in the units of the settings, and `bottom` as heights in metres. A setting is used where its band has no value, and the summary of the raster op has the area. The values are used as they are: turn a map of land cover or soil classes into conductivities with `class_values` first, since class 80 counts as 80 m a day.
- No water crosses the border of the region or nodata cells. Make the region reach a river, a lake or a ridge on every side. Ground without a way to a fixed level has no value.

A run fails, and writes nothing, when the level does not converge, when the water that flows in and out differs by over 0.1 percent, and when a well runs dry. A thick layer that lets water through very easily, such as 50 m of gravel, on ground with much relief takes the longest and can end without a level. Cells of another size or a smaller area can help. The model leaves out flow between layers, ground that lets water through better in one direction, mud on river beds, rivers that run dry, and the seasons. It is a first estimate and does not replace a groundwater study. The drawdown in the cell of a well is the mean of the cell, and the water in the well stands lower, by 2.5 to 3.1 m in one test.

`groundwater_pollution` works out the level that lasts first and then gives the concentration of a dissolved pollutant in milligrams per litre after `days`. Rivers and lakes have no value.

```toml
[[layer.op]]
kind = "groundwater_pollution"
water = { thickness_metres = 25.0, conductivity_metres_per_day = 10.0, recharge_mm_per_year = 250.0, fixed_levels = [{ value = 392.5, geometry = { type = "LineString", coordinates = [[7.43, 46.5], [7.47, 46.52]] } }] }
pollutant = [{ value = 50.0, geometry = { type = "Point", coordinates = [7.452, 46.513] } }]
source = "lasting"                     # or "once"
days = 1825.0
porosity = 0.25
dispersivity_metres = 40.0             # a tenth of the way to the place you ask about, there is no default
retardation = 1.0
half_life_days = 900.0                 # leave out for a pollutant that does not break down
```

- `water` takes the settings of `groundwater_level` except `pumping_days`.
- `pollutant` has the concentration in the groundwater at the source. `source = "lasting"`, the default, keeps it there, and `"once"` has it at the start only.
- `porosity` is the share of the ground the water moves through, 0.25 when absent. A lower one makes the pollutant faster.
- `dispersivity_metres` is how much the pollutant spreads along the flow, and has to be given. A tenth of the way from the pollutant to the place you ask about is a common first guess, and field tests are far apart. Run it with a small and a large value, such as a third and three times of that: a small one gives a stronger cloud that arrives later, a large one a weaker cloud that arrives earlier, so neither is on the safe side. Across the flow it is a tenth of that along it.
- Use cells of at most half the dispersivity. Cells spread the cloud too, when the water runs at an angle to them. A spill of 30 by 30 m with a dispersivity of 10 m and water at 45 degrees to the cells had a highest concentration that was 4 to 6 percent too low after 300 and 600 m with cells of 5 m, 14 to 19 percent with cells of 10 m, and 48 to 55 percent with cells of 30 m. With a dispersivity of 3 m and cells of 30 m it was 4.4 times too low. From cells as large as the dispersivity on, the raster op has a note that the result must not be used to call a well clean.
- No pollutant passes under a river or lake: all that reaches one leaves the model, and clean water comes in on the other side. The ground behind a river comes out clean even where it is not, above all toward a pumped well. The raster op has a note when a pollutant reaches a river or lake.
- A polluted point counts as a whole cell with the whole depth of its groundwater: at 100 mg/l the same point was 73 kg in cells of 10 m and 655 kg in cells of 30 m.
- The result is for the day `days` alone. A cloud from a source that was there once can have passed a place before, or reach it later. The raster op reports the concentration at each well, or at the ten wells with the highest.
- `retardation` is how many times slower than the water the pollutant is because it clings to the ground, 1 when absent. `half_life_days` counts for the dissolved part and for the part that clings.

The pollutant is mixed over the whole depth of the layer. Pollutants that float or sink, the way down through dry ground, cracks in rock and a flow that changes over the year are left out. Polluted places in rivers and lakes, and where the ground has no level, are left out. A run whose kilograms do not add up to 0.1 percent is refused, and so is one that takes too many steps in time. Larger cells, fewer days, fewer polluted places or a smaller area around them can help.

Both compute the region as a whole, once per zoom level. A map tile takes at most 200,000 cells for a level that lasts, and 40,000 with `pumping_days` or a pollutant. `geoplumb run` has no such limit. On four processors of an ARM server a level of a million cells of the Alps under 25 m of sand took 5 seconds, 12 with `pumping_days` and 16 with a pollutant after ten years, in half a gigabyte, and four million cells took 32 seconds. Thick layers that let water through easily take longer, 50 m of gravel under 100,000 cells of a plain 28 seconds. More processors are hardly faster. Of about 900 test grounds one ended without a level: 100,000 cells of a plain over 50 m of ground with a conductivity from 0.5 to 5000 m a day.

`fill_nodata`, `sieve` and `proximity` give what `gdal_fillnodata`, `gdal_sieve` and `gdal_proximity` give on the same raster, cell for cell.

`fill_nodata` sets each nodata cell of a one-band continuous raster to the inverse distance weighted mean of the nearest valid cell in each of four quadrants within `maximum_distance` pixels (`-md`, 100 when absent), then runs `smoothing_iterations` passes of a 3x3 mean over the filled cells (`-si`, 0 when absent). A cell with no valid cell in reach stays nodata. Values pass through float32 as in GDAL, so an f64 band comes back rounded to f32 precision. The band must be f32 or f64, since GDAL rounds its fill into an integer band before smoothing, so `cast` an integer band to `f32` first. Each tile reads `maximum_distance` plus `smoothing_iterations` plus one pixels around it, and the raster's edge is the edge of the search, as in GDAL.

`sieve` replaces each region of one value in a one-band categorical raster that is smaller than `threshold` cells (`-st`, 2 when absent) with the value of its largest neighbouring region, and when that region is small too, with the value of the first region at the threshold reached by following largest neighbours. `connectedness` is 4 or 8 (`-4`, `-8`, 4 when absent). Nodata cells stay nodata and border no region, so a small region surrounded by nodata stays. The band must be an integer type, since GDAL reads it as 64-bit integers.

`patches` takes a one-band categorical raster and a layer with a `work_area`, in a projected CRS other than web mercator. A patch is a run of cells with one class:

```toml
[[layer.op]]
kind = "patches"
connectedness = 4                       # 4 when absent, 8 joins cells that touch at a corner
smallest_drawn_square_metres = 5000.0   # 0 when absent, smaller patches are measured and not drawn
```

| Property | |
|---|---|
| `value` | the class code |
| `square_metres`, `perimeter_metres` | the perimeter follows the cell sides and includes the holes and the border of the region |
| `shape_index` | the perimeter over that of a square of the same area, so 1 is a square |
| `nearest_metres` | between the middles of the closest cells of this patch and the nearest other one of its class, `null` when there is none. Patches with one cell between them are two cells apart |

The measures are those of McGarigal and Marks, FRAGSTATS (1995). Its version of 1995 measured the distance between cell edges, later versions and GRASS `r.distance` between cell middles, as here. The outlines have at most 500,000 points, where a corner shared by two or more patches counts once, one where four sides meet counts twice, and one at the border of the area does not count. Land cover with cells of 10 m reaches that at about 20 by 20 km. A tile of a layer past it answers 400. The published op then writes no features and gives its report, with a note that the outlines were left out. More than 2,000,000 patches are an error in both, which `sieve` helps against.

`forest_fragmentation` follows Riitters and others, Global-scale patterns of forest fragmentation, Conservation Ecology 4(2), 2000. In the window of `2 * radius + 1` cells a side, Pf is the share of forest and Pff the share of forest pairs among the neighbours at a side of which one or both are forest. The paper's smallest window is a `radius` of 4.

| Code | Name | |
|---|---|---|
| 1 | interior | Pf is 1 |
| 2 | perforated | Pf is 0.6 or more and over Pff, forest with holes |
| 3 | edge | Pf is 0.6 or more and under Pff, the rim of a large forest |
| 4 | transitional | Pf is 0.4 or more and under 0.6 |
| 5 | patch | Pf is under 0.4 |
| 6 | undetermined | Pf is 0.6 or more and equal to Pff |

Cells of other classes are nodata. Nodata cells and those past the raster's edge are not counted. The paper left out water, so make it nodata first to do the same. The paper's text has edge and perforated the other way round and points to an erratum. The table follows its explanation, that forest is clumped where Pff is the larger one, as the GRASS add-on r.forestfrag does. On a coarser level the window has the same number of larger cells. In degrees it is as wide as high in degrees, so at 47 degrees north 1.5 times as high as wide on the ground. A `work_area` in metres, or `cell_size_metres` for the op, makes it square there.

`shannon` is `-sum(p ln p)` over the shares `p` of the classes in the window, `simpson` is `1 - sum(p^2)`, `richness` the number of classes and `pielou` is `shannon / ln(richness)`, 0 for one class. The window is cut at the raster's edge, and nodata cells are not counted. A layer with one of them names its own `gray`.

`proximity` gives each cell of a one-band raster the distance to its nearest target cell, as f32. The targets are the cells holding one of `values` (`-values`), or every nonzero cell when it is absent. A nodata cell is tested by its stored value like any other cell, as in GDAL, so with nodata 255 and no `values` it is a target. The band must be an integer type, since GDAL reads it as 32-bit integers. `distance_units` is `"pixels"` (the default) or `"georeferenced"`, GDAL's `-distunits PIXEL` and `GEO`, and sets the unit of the distance and of `maximum_distance` (`-maxdist`). A cell past `maximum_distance` gets `nodata` (`-nodata`), 65535 when absent as in GDAL, and `nodata = nan` makes it nodata. `fixed_buffer_value` (`-fixed-buf-val`) replaces every distance within reach, and `use_input_nodata = true` (`-use_input_nodata YES`) gives an input nodata cell `nodata` too. A layer ending in `proximity` names its own `gray`.

`sieve` and `proximity` run over one region, once per zoom level, the way the hydrology ops do, and every tile is cut out of that result. The region is that of the layer's `work_area` when it has one, cut to the input's extent, else the input's whole extent. A region outside the input's extent fails at startup. A zoom level where the region is over the engine's pixel cap answers 400, as for the hydrology ops.

```toml
[[layer.op]]
kind = "proximity"
values = [80]
distance_units = "georeferenced"
maximum_distance = 0.002
nodata = nan
```

`onnx` runs a model on a grid of windows the size of its input and serves its output as classes or values. `mean` and `std` normalize each band, `(value - mean) / std`, and the band count must equal the model's input channels. `halo` drops that many pixels at each window edge, and `overlap` blends neighbouring windows over that many pixels with linear weights, the roles of Raster Vision's `crop_sz` and `stride`. `resolution` is the ground resolution the model was trained at, in the layer's crs units, and a request coarser than twice that is nodata. `output = "classes"` gives one band of class codes, through `threshold` on the sigmoid of a one-channel model or the argmax of a multi-channel one, and a model that outputs class codes passes them through. `output = "values"` gives the scores as f32 bands. `provider` is `cpu` or `cuda`. onnxruntime 1.20 or later is loaded when the layer starts, from `ORT_DYLIB_PATH` or the system library path. `cuda` needs a server built with the `cuda` feature and an onnxruntime built with the CUDA provider, and keeps the windows, the normalization, the blending and the choice of class on the GPU, with the layer's chunks counted against `GEOPLUMB_GPU_CACHE_BYTES`. Like `reclassify`, a layer serving classes or values names its own `gray` or `ramp`.

The model's inputs are f32 `[1, C, H, H]`, `[C, H, H]` or `[1, T, C, H, H]`. Its output is `[N, K, S, S]`, `[N, S, S]` or `[N, K]`, where `S` is a whole multiple or fraction of `H` and `[N, K]` is one value per window. The layer serves the output on a grid `H / S` times the input's pixel size, so a 4x super-resolution model serves pixels a quarter of the input's and an embedding model coarser ones. `halo` and `overlap` count input pixels and must each come to a whole number of output pixels. An output pixel covering several input pixels is nodata only when all of them are. A model with several outputs serves the one `model_output` names, and a model with one output takes no `model_output`.

An input of `[1, T, C, H, H]` takes T dates of a raster of C bands, for a time-series model such as a crop type classifier. The input is pulled T times, over T equal parts of the request's `t` interval, oldest first. A `stac` source makes each part its own composite, so a `t` of one year with a `median` composite and T = 12 gives twelve medians of about a month each. `mean` and `std` list the C bands once and apply to every date. Every tile, zonal and export request to such a layer has to carry `t`, and one without it fails.

`output = "boxes"` serves object detections as polygons in a vector layer, from a model with three outputs named by `box_outputs`: f32 `[N, 4]` boxes as `x1, y1, x2, y2` in input pixels, f32 `[N]` scores and integer `[N]` labels, the outputs torchvision's detection models export. Non-maximum suppression has to be in the model. A box is kept when its score reaches `threshold` and its centre lies inside the window's kept pixels, past the halo, on a pixel with data. The window holding a box's centre is the only one that keeps it, so `overlap` must be 0 and `halo` gives each window the context to see the boxes reaching into it. Each box carries `class` and `score` properties, and a box crossing a tile edge is cut there with one feature id on both sides. `masks` in `box_outputs` names a fourth output, f32 `[N, 1, H, H]` or `[N, H, H]` masks over the input window, the layout torchvision's Mask R-CNN exports, and each feature is then the outline of its mask's pixels at 0.5 or above with data, a multipolygon when the mask has separate pieces, in place of the box. A mask with no such pixel gives no feature.

```toml
[[layer.op]]
kind = "onnx"
model = "/models/cars.onnx"
provider = "cpu"
output = "boxes"
box_outputs = { boxes = "boxes", scores = "scores", labels = "labels" }
threshold = 0.5
mean = [123.7, 116.3, 103.5]
std = [58.4, 57.1, 57.4]
halo = 64
overlap = 0
resolution = 0.3
```

A model with several inputs is a fanin, `fanin = { kind = "onnx", ... }` with the op's keys, joining two or more `input` entries in the order of the model's inputs. `mean` and `std` list the channels of every input in that order, and each input's band count must equal its model input's channels. The inputs share the model's window grid, so every input's window covers the same ground.

```toml
[[layer]]
name = "building-change"
fanin = { kind = "onnx", model = "/models/change.onnx", provider = "cuda", output = "classes", threshold = 0.5, mean = [123.7, 116.3, 103.5, 123.7, 116.3, 103.5], std = [58.4, 57.1, 57.4, 58.4, 57.1, 57.4], halo = 32, overlap = 64, resolution = 0.3 }
gray = { min = 0.0, max = 1.0 }

[[layer.input]]
source = { kind = "cog", path = "/data/before.tif" }

[[layer.input]]
source = { kind = "cog", path = "/data/after.tif" }
```

`pansharpen` is a fanin of a panchromatic input and then a multispectral input, and writes the multispectral bands as float32 on the panchromatic grid, as Orfeo ToolBox's `BundleToPerfectSensor` does with its default `bco` interpolation and method `rcs`. The multispectral bands are resampled onto that grid with the cubic kernel, then each value is multiplied by the panchromatic pixel over the mean of the 19 by 19 panchromatic pixels around it. A mean window or kernel past an image's edge repeats the edge pixels. A cell is nodata where the panchromatic pixel is, and where its centre is outside the multispectral image or in a nodata pixel of it. On a tile coarser than the panchromatic image the mean window keeps its ground size, so from sixteen times the panchromatic pixel size up the tile is the multispectral input. Both inputs need to line up on the ground, such as two orthorectified images, and a multispectral input in another CRS is reprojected first. A `cast` after the join rounds to an integer type.

```toml
[[layer]]
name = "sharp"
fanin = { kind = "pansharpen" }
gray = { min = 0.0, max = 4096.0 }

[[layer.input]]
source = { kind = "cog", path = "/data/panchromatic.tif" }

[[layer.input]]
source = { kind = "cog", path = "/data/multispectral.tif" }
```

`vec_filter` keeps the features its `where` clause is true for, as `ogr2ogr -where` does on a GeoJSON or shapefile source: `where = "CONTINENT = 'Europe' AND POP_EST > 1e7"`. The clause is the WHERE subset of OGR SQL: `=`, `<>` or `!=`, `<`, `<=`, `>`, `>=`, `AND`, `OR`, `NOT`, `[NOT] IN (...)`, `[NOT] BETWEEN ... AND ...`, `[NOT] LIKE` and `[NOT] ILIKE` with `%`, `_` and an optional `ESCAPE`, and `IS [NOT] NULL`, over field names, strings in single quotes and numbers. A field name in double quotes may be a keyword, and field names match ignoring ASCII case. Strings compare ignoring ASCII case, `LIKE` excepted. GDAL 3.13 compares `<` and `>` ignoring case too, where the OGR SQL page has them case sensitive. A comparison with a null or missing property is unknown, and only a true clause keeps a feature, so `NOT n = 10` drops a feature without `n`. A JSON boolean compares as 1 or 0. A number compared with a string, or an array or object property compared with anything, fails the pull, where OGR fails the command up front from the field's declared type, and a field no feature has reads as null where OGR fails. Arithmetic, functions and subqueries fail when the layer starts. `ogr2ogr -where` on a GeoPackage source runs in SQLite instead, whose `=` is case sensitive. `vec_schema` keeps the properties `select` names, matched ignoring ASCII case as `ogr2ogr -select` does, and not named in `drop`, then renames them per `rename` and adds the `add` defaults a feature lacks. `vec_clip` cuts every feature to the polygons of the GeoJSON file `boundary` names, in the CRS of the chain before it.

`classifier` trains a random forest when the layer starts and classifies every pixel of the chain before it into one categorical band. `labels` is a `geojson`, `gpkg`, `shapefile` or `csv` source of points and polygons, and `property` names the integer class code of each feature, from 0 to 254. The chain before the op is pulled in `crs` at `resolution` under the labels: a point trains on the pixel under it, a polygon on every pixel whose centre it covers, and a pixel with any band nodata is skipped. Each class keeps at most `max_samples_per_class` pixels (5000 when absent), chosen by `seed` (0). The forest has `trees` trees (100) at scikit-learn's defaults otherwise. A label feature with another geometry or a bad class code, or a class left with no usable pixel, fails the layer. The out-of-bag accuracy, overall and per class, goes to stderr when the layer starts, and it reads high for polygon labels, whose neighbouring pixels are alike. A pixel with any band nodata classifies to nodata, and so does every pixel of a request coarser than twice `resolution`. With `GEOPLUMB_DISK_CACHE` set, the trained forest and its accuracy report are saved there as `classifier-<key>.json` and read at the next start instead of training again. The key covers the chain before the op, its sources' identities included, the label features, the op's settings and the server build, so editing any of them or upgrading trains a new forest. A chain with a time-varying source such as `stac`, or one whose data can change with no sign of it such as `postgis_raster` or `zarr`, trains at every start and saves nothing. `geoplumb run` and `geoplumb chips` have no disk cache and always train. The op goes in the layer's own chain, after any fanin, and like `reclassify` the layer names its own `gray` or `ramp`.

```toml
[[layer.op]]
kind = "classifier"
labels = { kind = "gpkg", path = "/data/labels.gpkg" }
property = "class"
crs = "EPSG:32632"
resolution = 10.0
```

`pca` replaces the bands of the chain before it with their first `components` principal components, as OTB's `DimensionalityReduction` does with method `pca` at its defaults. When the layer starts, the chain is pulled in `crs` at `resolution` over `region`, `[min_x, min_y, max_x, max_y]` in that CRS, one chunk at a time, for the mean and covariance of the bands. Each output band is float32 with mean 0 and variance 1 over the region, the component of largest variance first, and its sign makes the band with the largest weight count positively. The eigenvalue of every component and its share of the variance go to stderr when the layer starts, which is what to pick `components` by. A pixel with any band nodata is left out of the statistics and is NaN in every component. A component with no variance, such as the second of two equal bands, fails the layer.

`kmeans` groups the pixels of the chain before it into `clusters` clusters, from 2 to 255, as OTB's `KMeansClassification` does, and writes each pixel's cluster id, from 0, into one categorical band. When the layer starts, the chain is pulled over `crs`, `region` and `resolution` as for `pca`, and `max_samples` pixels (10000 when absent), chosen by `seed` (0), train the clusters. Distances are in standard deviations of each band. The ids have no order, so each cluster's centroid, in the layer's units, goes to stderr when the layer starts. A pixel with any band nodata is nodata, and so is every pixel of a request coarser than twice `resolution`. A region whose sample fills fewer than `clusters` clusters fails the layer, and so does a band with one value over the sample.

`pca`, `kmeans` and `topographic_correction` below follow `classifier` in the rest: the result is saved in `GEOPLUMB_DISK_CACHE` as `<kind>-<key>.json`, the op goes in the layer's own chain after any fanin, and the layer names its own `gray` or `ramp`.

```toml
[[layer.op]]
kind = "pca"
crs = "EPSG:32631"
region = [640000.0, 4820000.0, 650000.0, 4830000.0]
resolution = 6.0
components = 3

[[layer.op]]
kind = "kmeans"
crs = "EPSG:32631"
region = [640000.0, 4820000.0, 650000.0, 4830000.0]
resolution = 6.0
clusters = 8
```

`water_map` marks open water: 1 from a threshold on, 0 below it, as one categorical band. It takes a one-band index that is high on water, such as `bandmath` with `(b1 - b3) / (b1 + b3)` over green and near infrared (NDWI, McFeeters 1996) or shortwave infrared (MNDWI, Xu 2006). The threshold is Otsu's (1979): of 256 bins from -1 to 1, the limit with the largest variance between the two sides. It is found once, over `crs`, `region` and `resolution` as for `pca`, so every tile has the same one, and it goes to stderr when the layer starts. The rest of the settings are those of `pca`.

- Where little of the region is water, Otsu's limit falls inside the land. The cells above it are then split again, and so on while the lower side is dry on average, below 0, and the last limit with a gap is used.
- A gap is a dip between two peaks of the histogram to at most half the lower peak. Each peak needs 64 cells of about the same index, 0.64 ha at 10 m, and the wet side one cell in a thousand of the region.
- The layer fails when no limit has a gap, which is the case without water, with nothing but water, with too little of it, and where a city or a wetland fills the gap between water and land, such as a river in a city. It also fails when the wet side is below 0 on average, as brown lakes can be with near infrared, and the error has the limit that was found. Choose a `region` with more shore, use shortwave infrared, or use `reclassify` with a limit of your own.
- Snow, ice, cloud and deep shadow can have the index of water. When the wet side has two peaks itself, stderr has the value between them, which leaves out the lower peak.

`automatic_threshold` does the same for any one-band raster, with one limit on 256 bins from the lowest to the highest value, and fails without a gap between two groups of at least 64 cells. Calm water is low in a radar image, so there it is 0. `sieve` with a `work_area` removes specks after either, and `polygonize` draws the outlines.

```toml
[[layer.op]]
kind = "water_map"
crs = "EPSG:32632"
region = [402000.0, 5157000.0, 417000.0, 5172000.0]
resolution = 10.0
```

`tasseled_cap` turns six bands of reflectance into three, brightness, greenness and wetness, each a weighted sum as in GRASS `i.tasscap`. The bands are blue, green, red, near infrared and shortwave infrared at 1.6 and 2.2 µm, in this order, from 0 to 1. `reflectance` picks the weights:

- `landsat_surface`, Landsat 8 and 9 collection 2 level 2, the weights of Zhai et al. 2022 for five bands. Blue has the weight 0, since its haze is hard to remove, and is still read, so that all three kinds take the same bands. The numbers come from the library ee_extra and were not compared with the table in the paper
- `landsat_at_satellite`, Landsat 8 and 9 level 1, those of Baig et al. 2014
- `sentinel2_at_satellite`, Sentinel-2 level 1C, those of Shi and Xu 2019. We know of no published weights for Sentinel-2 level 2A, whose haze is removed

Counts have to become reflectance first, `0.0000275 * count - 0.2` for Landsat level 2, since the offset would add a constant to each result. A pull fails on a value above 10.

`plant_water_use` is the reference evapotranspiration of FAO Irrigation and Drainage Paper 56 in mm for one `date`, the water that short grass with enough water uses in that day. Times a crop coefficient it is the need of a crop. `weather = "every"` is the equation of Penman and Monteith over six bands: highest and lowest temperature in °C, mean relative humidity in %, wind speed at 2 m in m/s, solar radiation of the day in MJ/m² and height above the sea in m. Weather stations and ERA5 have the wind at 10 m: times 0.75 it is that at 2 m (equation 47 of the paper). Radiation in kWh/m² times 3.6 is MJ/m². `weather = "temperatures"` is that of Hargreaves over the first two alone, which gives too little in strong wind and too much in humid air. The radiation above the air comes from the date and the latitude of each cell. The heat that goes into the ground in a day is taken as 0, as the paper does, so a mean day of a month is a little off in spring and autumn. A pull fails on a temperature above 60 °C, which kelvin and most °F have, a highest temperature under the lowest, a humidity past 100 % or of 1 % or less, which a share from 0 to 1 has, a height outside -500 to 9000 m, and radiation above that above the air, which a mean in W/m² has: times 0.0864 it is MJ/m². In the polar night the first equation has no value, since clouds are measured by the sunlight. On a cold clear winter day both can be a little below 0, which means that plants use no water. FAO 56 calls its radiation of limited validity in winter past 55 degrees of latitude.

```toml
[[layer.op]]
kind = "tasseled_cap"
reflectance = "landsat_surface"
```

```toml
[[layer.op]]
kind = "plant_water_use"
weather = "every"
date = "2026-07-06"
```

`topographic_correction` takes the shading of the terrain out of a satellite image, so that a forest has the same values on the sunny and the shaded side of a mountain. `dem` names another layer of the file, one source with no op and no `work_area`, with heights in metres in any CRS. A tile's `t` applies to the image, not to `dem` and `classes`.

`sun_zenith` and `sun_azimuth` are the sun's angles in degrees when the scene was taken, from straight up and clockwise from true north. A `stac` layer of one scene needs neither: they come from the item's `view:sun_elevation` and `view:sun_azimuth`. Such a layer is refused at startup when the scenes in its `bbox` and `datetime` have different angles or none, and a tile or a `t` that reaches a scene with other angles answers 400. Neighbouring scenes of one pass differ too, and a zoomed out tile reaches them, so make `datetime` as narrow as the scene. For every other source set both. The zenith is 90 less the elevation, a Sentinel-2 `MTD_TL.xml` has them as `Mean_Sun_Angle`, and a Landsat `MTL.txt` as `SUN_ELEVATION` and `SUN_AZIMUTH`. Angles in the layer file are right for one scene only: they are used for every scene of the layer and every `t`, without a check.

Each band is multiplied by `(cos z + c) / (cos i + c)`, where z is the sun's zenith and i the angle between the sun and the slope, as GRASS `i.topo.corr` does with method `c-factor`. The constant `c` comes from a line fitted to the band over `cos i` when the layer starts, over `crs`, `region` and `resolution` as for `pca`. Level ground and lakes are left out of the fit, since the correction does not change them. The constants and the correlation of each band with the sun's angle go to stderr. The bands have to be proportional to reflectance, so take off an offset with `unary` first. The output is float32.

`classes` names another layer of the file with one band of class codes, such as ESA WorldCover from a `cog` or `stac` source with `value_kind = "categorical"`, or a chain that ends in `reclassify`, `classifier` or `kmeans`. Each band then gets a line per class. Each pixel takes the class of the nearest cell, of the most frequent class where the image has larger pixels. Name classes for a scene of mixed land covers. One line for all of them is good enough for a picture, and brings every band closer to right, but a ratio of two bands can come out worse than before: in a Landsat scene of the Alps in October the NDVI of forest was 0.04 lower on the shaded side than on the sunny one before, 0.12 lower after with one line and 0.02 lower with a line per class. A class of unlike plants has the same fault. WorldCover's grass is both meadow and alpine pasture, and in that scene its NDVI above 1700 m differed by less than 0.01 between shaded and sunny slopes before, and by 0.13 to 0.14 after. Split such a class, by height for example, before you use a ratio of bands. An image clipped to one cover with `clip_raster` needs no classes.

These pixels are nodata:

- slopes that face away from the sun, and shadows cast by other terrain. They have no direct light to correct. The DEM is read past the image toward the sun as far as a summit of 9000 m can shade, and past the DEM's edge nothing casts a shadow, so use a DEM that includes the mountains around the image. A low sun over a DEM with small cells, whose shadows reach over 4096 of them, answers 400.
- slopes that the sun grazes, with `cos i` below 0.1, an angle of more than 84 degrees. Light from the sky and from slopes nearby is most of what they get, and the correction would make them too bright.
- with `classes`, slopes where the class layer is nodata, and slopes of a class that has fewer than 500 pixels on lit slopes in `region` or none.
- with `classes`, slopes in one band of one class whose line cannot be used, while the other bands are corrected. A picture has false colours there.

A line cannot be used when the band is no brighter on slopes that face the sun, or when it falls to 0 at a `cos i` of 0.05 or more, where the least lit pixels would come out 1.4 times too bright or more, or when the sun is so low that the line is not above 0 on level ground. Stderr has the reason for each band and class. The layer fails when a band has no line in any class, and without `classes` when one band has none.

Level ground without a line keeps its value, so lakes and most of a town stay in the image. That is ground the sun meets at the angle of a level surface, with `cos i` within 0.02 of `cos z`. A line would change it by at most 4% while the sun is within 56 degrees of overhead, and 7% at 70 degrees. In shadow it is nodata like other ground. To correct the slopes of small classes too, join them to a similar large one with a `reclassify` in the class layer.

Use it on Landsat Collection 2 Level 2 and on Sentinel-2 L1C. Do not use it on Sentinel-2 L2A, whose reflectance ESA's processor has corrected for the terrain already. Mask clouds with `item_mask`.

```toml
[[layer]]
name = "heights"
source = { kind = "cog", path = "/data/dem.tif" }

[[layer]]
name = "land-cover"
source = { kind = "cog", path = "/data/ESA_WorldCover_10m_2021_v200_N45E006_Map.tif", value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }

[[layer]]
name = "without-shading"
source = { kind = "stac", api = "https://planetarycomputer.microsoft.com/api/stac/v1", collection = "landsat-c2-l2", assets = ["blue", "green", "red", "nir08", "swir16"], item_mask = { asset = "qa_pixel", valid_values = [21824, 21952] }, bbox = [7.75, 46.58, 7.88, 46.67], datetime = "2026-09-13T10:16:40Z/2026-09-13T10:17:05Z", sas_token = { url = "https://planetarycomputer.microsoft.com/api/sas/v1/token/landsat-c2-l2", storage_host = "landsateuwest.blob.core.windows.net" } }
gray = { min = 0.0, max = 0.4 }

[[layer.op]]
kind = "unary"
op = { multiply = 0.0000275 }

[[layer.op]]
kind = "unary"
op = { add = -0.2 }

[[layer.op]]
kind = "topographic_correction"
dem = "heights"
classes = "land-cover"
crs = "EPSG:32632"
region = [401985.0, 5156985.0, 417015.0, 5172015.0]
resolution = 30.0
```

`clip_raster` takes `cutline`, the name of a layer in the same file whose chain ends in polygons, such as a `geojson` or `gpkg` layer or one ending in `polygonize`. The output keeps the raster's grid, bands, sample format and value kind. A pixel stays when its centre lies inside a polygon of the cutline layer and outside its holes, the rule `rasterize` burns by, and every other pixel of every band becomes nodata. The cutline layer is reprojected into the raster's CRS, and each tile reads only the features that reach it. At zoom levels coarser than the cutline's vertex spacing its polygons are simplified first, as they are for `rasterize`. Its features have to be polygons or multipolygons, and it cannot have a `clip_raster` of its own. Nodata is the band's own, NaN in a float band and the sentinel in an integer band that has one. An integer band without a sentinel needs `nodata`, which becomes its sentinel, and a kept pixel equal to it moves one step off it, as in `cast`. `nodata` on a band that already marks absent cells fails at startup. A clipped layer carries no colour table into exports.

```toml
[[layer.op]]
kind = "clip_raster"
cutline = "parcels"
nodata = 0
```

`spline` lays a regularized spline with tension through the points of a `las` or `copc` source, the method of GRASS's `v.surf.rst`. Both compute the surface in segments from a part of the points, so their results differ, most near the edge of the points and around clusters of them. Where dense points border a gap, neighbouring segments differ by up to some metres on Alpine terrain, which shows as lines in a hillshade. It has a height at every cell of the points' bounding box, where `idw` leaves cells no point reaches at nodata.

- `tension`, 40 by default, runs from a stiff plate at low values, which can overshoot between points, to a rubber sheet at high ones, with a peak or a pit at each point. It has no unit and means what it does in `v.surf.rst`: distances are multiplied by `tension` over the side of a square with 300 points at the mean density. The density is that of the whole source, so one `tension` gives the same surface at every zoom.
- `smoothing`, 0.1 by default, lets the surface pass beside the points. At 0 it passes through them. A pull fails with an error that says to raise either setting when the points are too close together for a stable solution, at a low `tension` or in dense clusters, with a `smoothing` near 0. In clusters on rough terrain a `smoothing` under 0.0001 can overshoot by more than the heights span before it fails.
- `resolution` is the cell size in crs units of the finest level, the mean point spacing by default as for `idw`. Set it lower to have the shape between the points.

Points less than a hundredth of the typical distance between neighbours apart count as one, at the position of one of them and at their mean height. Remove stray points far from the others first: they lower the mean density, which makes the same `tension` stiffer, as in `v.surf.rst`. A single point gives a flat surface at its height, and points on one north-south or east-west line a surface one cell wide. The crs of the points has to be projected. The surface depends on every point, so each zoom level is computed whole and `resolution` is limited by the memory budget of a region, as for `flow_direction`. A source has at most 1000000 points.

```toml
[[layer.op]]
kind = "spline"
tension = 40.0
smoothing = 0.1
resolution = 5.0
```

`heights_from_contours` makes a DEM from contour lines. It is the surface through the lines that bends least, a thin plate as in Hutchinson's ANUDEM with its setting for contours, so a slope goes on across a contour and a hilltop is round. Two contours are also the limits of the ground between them, and ground inside a single contour does not reach the next height that has no line there. Where the plate leaves these limits, as beside a flat valley floor below steep slopes, it is pulled flatter, step by step, and what is still past them then is put at the limit. A line can be metres off the result where contours lie on each other, as at a wall that is narrower than a cell.

- `property` is the height of each line and point. A feature without a number there fails the pull, leave such features out with `vec_filter`
- The layer needs a `work_area`: its `crs` has to be projected, and its `resolution` is the cell size. Lines in another crs are put into it with every corner
- Points are spot heights, such as hilltops. The surface passes within half a metre of a point on ground in cells of 30 m, and closer on smaller cells, when that point does not contradict a line beside it
- The result is in the unit of `property`. A `unary` op after it changes the unit
- Lines and points that all have one height are refused, since `property` is then the wrong column or the area too small
- Areas are refused. Take the outline of a contour that is stored as an area as a line
- Cells outside the convex hull of all lines and points are nodata. Lines up to 32 cells outside the region count, so where the next contour is farther away the ground at the edge has no heights. A larger `region` or coarser cells reach it
- A line may have gaps. The ends of one contour up to one cell apart are joined, and at a larger gap the ground beside it may pass its two contours by one contour interval
- How high a hilltop is above its last contour is a guess from the slope around it. Where the lines show no slope, as on a valley floor, the ground inside a closed line is level at the height of the line. Add a point where it matters
- A million cells take 2 to 10 seconds, and up to 36 where contours are hundreds of cells apart, again at every zoom level

```toml
[[layer]]
name = "old-site-plan"
source = { kind = "gpkg", path = "contours.gpkg" }
work_area = { crs = "EPSG:32632", region = [380000, 5170000, 382000, 5171500], resolution = 2 }
gray = { min = 400.0, max = 700.0 }

[[layer.op]]
kind = "heights_from_contours"
property = "elevation"
```

`grid` grids the points of a `las` or `copc` source by their heights with the `gdal_grid -a` algorithm named in `algorithm`. Its radii are in output pixels, as `idw`'s are, so a tile at every zoom searches a like neighbourhood, and the `gdal_grid` radius in map units is the pixels times the resolution. A cell no point reaches is NaN, where `gdal_grid` writes its `nodata`, 0 by default.

- `nearest` takes the height of the closest point inside an ellipse with semi-axes `x_radius_pixels` and `y_radius_pixels`, turned counter-clockwise by `angle_degrees`, 0 by default. At angle 0 the search is the square of the larger radius, as `gdal_grid` searches an input of more than 100 points. `gdal_grid` searches the ellipse for 100 points or fewer.
- `average` takes the mean height of the points inside that ellipse, and nodata where fewer than `minimum_points` fall inside, 0 by default.
- `invdistnn` weights the `maximum_points` nearest points within `radius_pixels`, 12 by default, by one over the distance to the `power`, 2 by default. The distance is `sqrt(d² + s²)` with `s` from `smoothing_pixels`, 0 by default. A cell reached by fewer than `minimum_points` is nodata, and a point whose smoothed distance to a cell center is under 3.2e-7 map units gives the cell its height.
- `invdist` is the `idw` op with `power`, `radius_pixels` and `minimum_points` in place of `power`, `radius_px` and `min_points`.
- `linear` interpolates inside the Delaunay triangle around each cell center, and outside the triangulation takes the closest point within `radius_pixels`, or leaves nodata when it is 0. `gdal_grid`'s default of -1 searches every point, which a tile cannot, so `radius_pixels` is required. Each chunk triangulates the points within `triangulation_margin_pixels` of its edge, 16 by default. Where the circumcircle of a cell's triangle reaches past that margin, a point outside the margin can change the triangle, and the cell can then differ from the one `gdal_grid` gives. The triangles along the edge of the points are long and their circumcircles wide, so the cells there are the ones most likely to differ. A cell outside the triangulation of a chunk's points can lie in a triangle with a corner past the margin, and then takes the nearest point where `gdal_grid` interpolates. Where four or more points lie on one circle with no point inside, such as the corners of a square in a lattice, the cells inside are interpolated over triangles fanned from the point with the smallest x, then y, so every chunk splits the square the same way. `gdal_grid` can split it along the other diagonal. `gdal_grid` triangulates with qhull in floating point, which can split four nearly cocircular points along the diagonal that is no Delaunay edge, and the cells in such a triangle differ from geoplumb's. Of the points sharing a position the triangulation keeps the lowest. A triangle `gdal_grid` takes as degenerate, twice its area under 1e-5 square map units, is interpolated here, where `gdal_grid` treats its cells as outside the triangulation.

Points at the same distance from a cell center go to the one with the smallest x, then y, then height, so a chunk and the whole window agree. `gdal_grid` takes the last one its quadtree lists. Not built: the per-quadrant options, `invdist`'s `smoothing`, ellipse and `max_points`, and the data metrics `minimum`, `maximum`, `range`, `count`, `average_distance` and `average_distance_pts`.

```toml
[[layer.op]]
kind = "grid"
algorithm = "invdistnn"
radius_pixels = 3.0
smoothing_pixels = 0.5
minimum_points = 2
```

Only Rust code against the crate can reach these: the in-memory GeoTIFF source (`RasterSrc::from_geotiff`), COG reads over HTTP range requests, the tensor elements (`ToTensor`, `TensorConv`, `ToRaster`, which `convolve` chains), explicit `Reproject`, which takes raster and vector links alike (also inserted automatically on any link that differs only in CRS), the zonal statistics and time-series drivers, and the XYZ tile adapter in `geoplumb::tile`.

## Quick start

```sh
# hillshade XYZ tile server over a synthetic DEM (or GEOPLUMB_DEM=dem.tif)
cargo run --release -p geoplumb --example tile_server

# batch: write the tile pyramid to ./tiles up to zoom 12 from the same graph
cargo run --release -p geoplumb --example pyramid -- 12 tiles

# 100 m contours over a 900 px square of a DEM COG from pixel 2520, 1080, as GeoJSON
cargo run --release -p geoplumb --example raster_vector_geojson -- dem.tif 2520 1080 900 900 contours.geojson contours 100

# one polygon set per class over the same kind of window of a land cover COG
cargo run --release -p geoplumb --example raster_vector_geojson -- landcover.tif 18000 18000 1024 1024 classes.geojson polygonize
```

## Serving

`geoplumb-server` serves one engine per layer. Layers come from the TOML file named by `GEOPLUMB_LAYERS`. There is no default, and the server refuses to start without one.

```sh
cp crates/geoplumb-server/examples/layers.toml /tmp/layers.toml   # then edit it
GEOPLUMB_LAYERS=/tmp/layers.toml cargo run --release -p geoplumb-server
curl localhost:3000/layers
```

| Route | Returns |
|---|---|
| `GET /tiles/{layer}/{z}/{x}/{y}.png` | grayscale PNG over the layer's stretch range, or RGBA through its `ramp` or `color_relief` colours |
| `GET /tiles/{layer}/{z}/{x}/{y}.tif` | one-tile GeoTIFF with every band and web mercator georeferencing, in the layer's sample format |
| `GET /tiles/{layer}/{z}/{x}/{y}.mvt` | a vector layer's features as a Mapbox Vector Tile, one MVT layer named after the layer |
| `POST /zonal/{layer}` | count, sum, min, max and mean per zone, raster layers only |
| `POST /zonal/{layer}/series` | the same per time step |
| `GET /export/{layer}?bbox=&crs=&resolution=[&resampling=]` | a cloud optimized GeoTIFF of the layer over that window, in the layer's sample format |
| `GET /layers` | each layer's `kind` (`raster` or `vector`), source kind, collection, default datetime and temporal extent |
| `GET /health` | `{"status":"ok"}` |

A raster layer answers `.mvt` with 400, and a vector layer answers PNG and `.tif` with 400. An MVT tile holds the features in the tile plus a 64 unit buffer of its 4096 extent, and a feature the engine's chunk seams cut apart comes back as one MVT feature. The MVT id is the feature's position among the features that have a geometry in a geojson file, a shapefile or a csv, counting from 0, or its primary key in a gpkg table. A geometry collection goes out as one MVT feature per geometry type, all with the same id. Null properties are left out, and arrays and objects go out as JSON text. Tiles take `?t=2024-06-01T00:00:00Z/2024-07-01T00:00:00Z` to render at that interval instead of the source's own `datetime`. A zonal body is a GeoJSON FeatureCollection of zones in lon/lat plus `resolution` (web mercator metres) and optional `bbox` and `t`. A series body takes `steps`, a list of intervals, in place of `t`. Four reductions run at once, a fifth is refused with 503, and one that takes over four minutes answers 504.

An export takes `bbox` and `resolution` in the units of `crs`, like gdalwarp's `-te` and `-tr`, and `crs` as `EPSG:<code>` with the authority in any case, or as URL-encoded WKT, PROJJSON or a PROJ string, with no default. A CRS without an EPSG code is written as user-defined GeoTIFF geokeys, and one GDAL writes no geokeys for, such as a Krovak CRS without its code, is refused with 400 naming its projection method. The grid starts at the bbox's west and north edges, and its pixel counts are the bbox's width and height over `resolution`, rounded and at least one, as gdalwarp counts them. Overviews are pulled at their own resolution, not averaged, so a categorical layer keeps its codes at every level. An integer layer writes its nodata as GDAL_NODATA, and a float layer marks nodata with NaN. A layer of bands of different formats is written as f64. A one-band layer whose samples come unchanged from a `cog` with a colour table carries that table into the export and the `.tif` tile, and a layer with a computing op does not. `t` works as on tiles. The file is written under `GEOPLUMB_EXPORT_DIR` before it is streamed, up to about 2.9 GB at the cap, and without that variable an export answers 500. Two exports run at once, a third is refused with 503, one over four minutes answers 504 and stops after the tile it is pulling, as does one whose client disconnects, and one past 16384 x 16384 values (counted over whole 512 px tiles and every band) is refused with 400.

An export also takes `resampling`, gdalwarp's `-r` onto the output grid: `near`, `bilinear`, `cubic`, `cubicspline`, `lanczos`, `average`, `mode`, `min`, `max` or `med`. Without it each band is resampled by its value kind. With it every band is warped onto the output grid by that method, also when the output CRS is the layer's, as gdalwarp does. The warp pulls its input at the finest level of the ladder that is not coarser than the output, which reads a `cog`'s own overview where gdalwarp's default `-ovr AUTO` reads the same one. A level the file has no overview for is first built by value kind, where gdalwarp reads the base level. The methods follow GDAL 3.13's warp kernel. `cubic` is Keys with a = -0.5, `cubicspline` the cubic B-spline and `lanczos` the windowed sinc with 3 lobes. When the output is coarser than the input along an axis, the kernel widens by the ratio of the pixel sizes, averaged as gdalwarp averages it over the input squares under 10 by 10 output pixels spread over the whole output. `bilinear` and `cubic` do not widen while that ratio stays under 2 on both axes, as GDAL's four sample formula does not. An output pixel gets a value only where the input pixel under its centre is valid. Nodata pixels and pixels past the input's edge drop out of the kernel and the remaining weights are renormalized, and a `cubic` missing any of its 16 pixels falls back on `bilinear`. `average`, `mode`, `min`, `max` and `med` take the input pixels touched by the box between the transformed top-left and bottom-right corners of the output pixel. `average` and `mode` weigh the edge pixels by the share the box covers, `med` takes the lower of the two middle values, and `mode` keeps the first value met on a tie. In a band of 32 bit integers or floats, a value becomes the `mode` only once it covers a second pixel, as in GDAL. Integer outputs round halves up. A vector layer refuses `resampling`.

```sh
curl -o dem.tif 'localhost:3000/export/dem?bbox=380000,5170000,400000,5190000&crs=EPSG:32632&resolution=20'
```

| Variable | Default | Sets |
|---|---|---|
| `GEOPLUMB_LAYERS` | none, required | layer TOML path |
| `PORT` | `3000` | listen port |
| `GEOPLUMB_CACHE_BYTES` | 256 MiB | memory cache per layer |
| `GEOPLUMB_GPU_CACHE_BYTES` | 1 GiB | GPU memory cache per layer, used by `provider = "cuda"` |
| `GEOPLUMB_DISK_CACHE` | unset | directory for a disk cache tier of eight times the memory budget per layer, kept across restarts in a subdirectory per layer graph, so an edited layer starts empty and its old subdirectory stays until you delete it. Every layer also starts empty after an upgrade, and at every restart a layer over `stac`, `postgis`, `postgis_raster`, `zarr`, `wms`, `wmts`, `wcs`, `xyz_tiles`, an `mvt` directory, or `copc`, `flatgeobuf` or `geoparquet` over a url does |
| `GEOPLUMB_EXPORT_DIR` | unset, required for `/export` | directory export files are written in before they are streamed, unnamed and gone when the response ends. Put it on disk, not tmpfs |
| `AWS_NO_SIGN_REQUEST` | unset | `YES` reads `s3://` urls unsigned, for a public bucket. The other cloud storage variables are listed under Elements |
| `PGPASSWORD` | unset | password of the `postgis` and `postgis_raster` connections, which may not hold one. `geoplumb run`, its `-o PG:` output and `geoplumb info PG:` read it too |

Endpoints are public, the same as the rest of the public tile path. Tagged releases publish `ghcr.io/geolang/geoplumb`.

The `ndvi` layer in the example file is a cloud-free median. Its search assets are `red` and `nir`, its composite is `median`, and its `item_mask` keeps SCL classes 4, 5 and 6, so each item counts only where its own SCL shows vegetation, bare ground or water. A pixel under cloud, cloud shadow or snow in one item takes the median of the items clear there, and a pixel no item sees clear is transparent. SCL is not a band of the layer, so the `bandmath` reads red as `b0` and nir as `b1`.

```toml
# the smallest useful layer file: hillshade over a public collection
[[layer]]
name = "cop-dem-hillshade"
source = { kind = "stac", api = "https://earth-search.aws.element84.com/v1", collection = "cop-dem-glo-30", assets = ["data"], bbox = [7.0, 46.3, 8.0, 46.9] }

[[layer.op]]
kind = "hillshade"
azimuth = 315.0
altitude = 45.0
```

### PROJ grids

The Docker image has no PROJ grid files, and the server never downloads one. Grids are found in these folders, in order:

1. `PROJ_USER_WRITABLE_DIRECTORY`, else `$XDG_DATA_HOME/proj`, else `$HOME/.local/share/proj` on Linux and `$HOME/Library/Application Support/proj` on macOS. `PROJ_SKIP_READ_USER_WRITABLE_DIRECTORY` set to any value leaves this folder out
2. the folders in `PROJ_DATA`, or in `PROJ_LIB` when `PROJ_DATA` is unset, separated by `:`, or by `;` on Windows
3. `/usr/share/proj` and `/usr/local/share/proj`, only when neither variable is set, and not on Windows

The server prints one warning at startup when none of them has a grid file. Any one grid file stops the warning, also when a layer needs another. Without its grid:

- a datum shift between EPSG codes runs a less accurate operation with no error. NAD27 to NAD83 at 40 N 100 W moves by 1.3 m, and OSGB36 to WGS 84 at 52 N 1.5 W by 1.5 m. The same layer file gives other positions on a host that has the grids
- a layer whose `dem_crs` has geoid heights, such as `EPSG:4326+3855`, fails at startup, and the error names the grids it can use
- a transform from or to a PROJ string with `+nadgrids=<file>` fails. With `+nadgrids=@<file>` it runs unshifted

With `GEOPLUMB_DISK_CACHE` set, a layer whose transform uses a grid starts with an empty cache when that grid is added, replaced or removed.

Download the grids into a folder and mount it at `/usr/share/proj`. Keep the file names of [cdn.proj.org](https://cdn.proj.org). All of them are in the newest `proj-data` archive on [download.osgeo.org/proj](https://download.osgeo.org/proj/), and `projinfo -s EPSG:4267 -t EPSG:4326 --spatial-test intersects` prints the ones a transform uses. `examples/sentinel1-slices.toml` needs one, of 77 MB:

```sh
mkdir -p proj
curl -fo proj/us_nga_egm08_25.tif https://cdn.proj.org/us_nga_egm08_25.tif
docker run --rm -p 3000:3000 \
  -v "$PWD/proj:/usr/share/proj:ro" \
  -v "$PWD/examples/sentinel1-slices.toml:/etc/geoplumb/layers.toml:ro" \
  -e GEOPLUMB_LAYERS=/etc/geoplumb/layers.toml \
  ghcr.io/geolang/geoplumb:<version>
```

The same in a compose file:

```yaml
services:
  geoplumb:
    image: ghcr.io/geolang/geoplumb:<version>
    ports: ["3000:3000"]
    environment:
      GEOPLUMB_LAYERS: /etc/geoplumb/layers.toml
    volumes:
      - ./proj:/usr/share/proj:ro
      - ./examples/sentinel1-slices.toml:/etc/geoplumb/layers.toml:ro
```

Restart the server after adding a grid, and empty `GEOPLUMB_DISK_CACHE`. Tiles cached without the grid are served again otherwise.

## Command line

`geoplumb` writes a layer from the same TOML file to disk instead of serving it. It is the second binary of the `geoplumb-server` crate.

```sh
cargo install --path crates/geoplumb-server --bin geoplumb
geoplumb run <layers.toml> <layer> --bbox minx,miny,maxx,maxy --crs <crs> --resolution <r> [--t <start>/<end>] [--resampling <method>] -o <out>
geoplumb run <layers.toml> <layer> [--bbox minx,miny,maxx,maxy | --srcwin xoff,yoff,xsize,ysize] [--outsize width,height] [--t <start>/<end>] [--resampling <method>] -o <out>
geoplumb run ... [--bands 3,1] [--dtype <type>] [--scale[=src_min,src_max[,dst_min,dst_max]]] [--nodata <value>|none]
geoplumb run ... [--format cog|gtiff] [--compress none|deflate|lzw|zstd] [--predictor 1|2|3] [--tiled]
geoplumb run <layers.toml> <layer> --bbox <bbox> --crs <crs> --resolution <r> -o <out.shp|out.geojson [--rfc7946]|PG:<connection>>
geoplumb run <layers.toml> <layer> [--bbox ... | --srcwin ...] -o <out.nc|out.zarr|out.jp2>
geoplumb pyramid <layers.toml> <layer> --bbox west,south,east,north [--min-zoom <z>] --max-zoom <z> [--t <start>/<end>] [--shard <i>/<n> | --overviews-only] -o <dir|out.mbtiles|out.pmtiles>
geoplumb chips <layers.toml> --image <layer> --label <layer> --bbox minx,miny,maxx,maxy --crs <crs> --resolution <r> [--t <start>/<end>] --size <px> [--count <n> [--balanced]] --seed <s> --validation <fraction> --block <chips> -o <dir>
geoplumb accuracy <layers.toml> <layer> --reference <layer> --property <name> [--t <start>/<end>]
geoplumb segment <layers.toml> <layer> [--radius 5] [--range 15] [--min-size 50] [--labels <layer> --property <name>] [--t <start>/<end>] -o <out>
geoplumb info <file.tif | file.vrt | file.jp2 | file.j2k | product.SAFE | DIM_*.XML | file.TIL | file.asc | file.xyz | file.img | ENVI data file | file.hgt | EHdr data file | file.geojson | file.gpkg | file.shp | file.gdb | file.fgb | file.json (Esri JSON) | ArcGIS query url | file.parquet | file.kml | file.kmz | file.gpx | file.gml | file.osm.pbf | file.sqlite | file.db | file.spatialite | file.tab | file.mif | PG:<connection>>
geoplumb info <file.csv> --x <column> --y <column>
geoplumb pixel-info <file.tif> <x> <y> [--geoloc | --crs <crs>] [--bands 1,2]
geoplumb tile-index -o <index.gpkg|index.geojson> <file.tif>...
geoplumb convert <file.gdb> -o <out.gpkg>
geoplumb build-vrt -o <out.vrt> [--resolution highest|lowest|average | --tr <size>] [--te minx,miny,maxx,maxy] [--srcnodata <values>|none] [--vrtnodata <values>|none] [--separate] <file.tif>...
```

`run` builds the one layer it names. `--bbox`, `--crs`, `--resolution`, `--t` and `--resampling` mean what they mean on `GET /export/{layer}`, with `--crs` text not URL-encoded, and the grid is sized the same way. A raster layer writes a `.tif` or `.tiff` path as a deflate COG, in the layout the export route writes, or with `--format gtiff` as a GeoTIFF without overviews, uncompressed and striped by default as `gdal_translate` writes it. `--compress` and `--predictor` take GDAL's `COMPRESS` and `PREDICTOR` values on either format: `none`, `deflate`, `lzw` or `zstd`, and `1`, `2` for horizontal differencing or `3` for floating point, which takes float bands only. A predictor needs compression. `--tiled` writes the GeoTIFF in 256 px tiles, GDAL's `TILED=YES`. A strip holds about 262144 pixels, where GDAL's holds about 8 KB, and ZSTD is written at zstd's fastest level, where GDAL writes level 9, so GDAL's ZSTD file is smaller. A `.nc`, `.zarr` or `.jp2` path is described below. A `.png`, `.jpg` or `.jpeg`, or `.webp` path gets the image `gdal_translate -of PNG`, `JPEG` or `WEBP` writes at its defaults, with the CRS, geotransform and nodata in `<out>.aux.xml`, where GDAL reads them. A PNG takes one to four u8 or u16 bands as grey, grey and alpha, RGB or RGBA, and a one-band u8 layer's colour table. A JPEG takes one or three u8 bands at quality 75, and a WebP three or four u8 bands, lossy at quality 75. WebP goes through libwebp, a C library, so it needs the `webp` feature: `cargo build --release -p geoplumb-server --features webp`. Any other band count or sample type fails the run, where GDAL refuses some and converts others to bytes. A vector layer writes GeoJSON to a `.geojson` path, a GeoPackage to a `.gpkg` path, a shapefile to a `.shp` path, FlatGeobuf to a `.fgb` path, GeoParquet to a `.parquet` path, KML to a `.kml` path or a PostGIS table to `PG:<connection>`: the features in the bbox, clipped to it and merged back where chunk seams cut them. A `.gpkg` path takes any `--crs`. A CRS without an EPSG code goes into `gpkg_spatial_ref_sys` as WKT1 GDAL with organization `NONE`, under the `srs_id` of a row with the same definition or else the first one free from 100000, as ogr2ogr writes it. The file gets one feature table named after the layer, with a `fid` key holding each feature's id, which is the FID GDAL's driver gives the feature and `ogr2ogr -preserve_fid` writes. ogr2ogr without that option numbers the rows from 1 when the driver names no FID column, as for a shapefile, `.gml`, `.kml`, `.osm.pbf`, `.dxf`, `.tab` or `.mif`. A GeoJSON feature takes a whole number `id`, or the property `id` when no feature has one and every value is a whole number. A feature without an id, and one whose id an earlier feature has, gets the count of features before it, or the next free number, as GDAL's GeoJSON and ESRIJSON drivers give it. A negative row id in SQLite and a negative id in an `.osm.pbf` fail the layer. The table has a `geom` column declared as the one geometry type every feature shares or `GEOMETRY`, a column per property typed `INTEGER`, `REAL`, `BOOLEAN` or `TEXT` from the values it takes, the extent in `gpkg_contents`, and the rtree index and triggers GDAL writes for GeoPackage 1.4. A property named `fid` or `geom` in any case is refused, and so is an empty layer or property name or one holding a NUL or a double quote. A `.fgb` path takes any `--crs` and gets one layer named after the geoplumb layer, with the spatial index and Hilbert-sorted features `ogr2ogr -f FlatGeobuf` writes by default, the one geometry type every feature shares or `Unknown` with a type per feature, a column per property typed `Int`, `Long`, `Double`, `Bool` or `String` from its values as the `info` field types below, sorted by name, and the CRS as its EPSG code where it has one and WKT2 2019. An existing `.fgb` is replaced. When the `.gpkg` path already holds a GeoPackage, the run writes into it in one SQLite transaction: a feature table of the same name, matched ignoring ASCII case, is dropped with its rtree, triggers and rows in `gpkg_contents`, `gpkg_geometry_columns`, `gpkg_extensions`, `gpkg_data_columns` and `gpkg_ogr_contents`, and every other table is kept. A failed run leaves that file as it was. An existing file that is not a GeoPackage, or a table of that name that is tiles or attributes, fails the run and is left alone. A `.parquet` path gets GeoParquet 1.1 as `ogr2ogr -f Parquet` writes it by default: a column per property, typed boolean, int32, int64, double or string from its values as the GeoJSON driver types them, a WKB `geometry` column, a `geometry_bbox` covering column of float32 `xmin`, `ymin`, `xmax` and `ymax` rounded outward, a row group every 65536 rows, Snappy compression, and the `geo` metadata with the geometry types, the bbox and the crs as PROJJSON, left out for `EPSG:4326`. Unlike ogr2ogr it keeps polygon rings in the order they come and writes no `orientation`, and properties are in alphabetical order. A property named `geometry` or `geometry_bbox` is refused. A `.kml` path takes `--crs EPSG:4326` only and gets what `ogr2ogr -f KML` writes: a Document with id `root_doc`, a Schema of the properties and a Folder of placemarks, both named after the layer with every character other than a letter, a digit, `_`, `.` or a non-ASCII one turned into `_`, and placemarks with ids `<layer>.1`, `<layer>.2` and so on. The property named `name` and the one named `description`, ignoring ASCII case, fill `<name>` and `<description>`, and two properties with the same name in different case are refused. Every other property is a SimpleField typed from its values as the `info` field types below, `int` for `Integer` and `Integer(Boolean)`, `float` for `Real` and `string` for `Integer64` and `String`, in alphabetical order, and each placemark holds the ones it has a value for as SimpleData, booleans as `1` and `0` and leading spaces cut, as GDAL writes them. Control characters other than tab, line feed and carriage return are dropped from names, descriptions, field names and values, as GDAL drops them, since XML 1.0 forbids them. Lines and polygons get GDAL's red outline style, and a multi geometry or collection is a MultiGeometry. Coordinates are written with the fewest digits that read back as the same number, where GDAL writes 15 significant digits, and a coordinate outside -180 to 180 and -90 to 90 fails the run, where GDAL wraps the longitude. Any other extension is an error. Every other output is written under a temporary name in the output's directory and renamed when it is complete, so a failed run leaves no file. There is no time limit and no pixel cap. The COG is a classic TIFF, so a run whose compressed tiles pass 4 GiB fails after its last tile.

A `.shp` path takes any `--crs` and gets what `ogr2ogr -lco ENCODING=UTF-8` writes: `.shp`, `.shx`, `.dbf`, `.prj` and a `.cpg` naming UTF-8. ogr2ogr's default is ISO-8859-1, which turns other letters into `?`. Points, multipoints, lines and polygons each need a layer of their own: two shape types or a geometry collection fail the run, with polygons and multipolygons counting as one type, and so do lines and multilines. Outer rings are clockwise. The `.dbf` has a field per property in alphabetical order, typed from its values as the `info` field types below: `L` for `Integer(Boolean)`, `N` 9 wide for `Integer` and 18 wide for `Integer64`, `N` 24 wide with 15 decimals for `Real`, and `C` 80 wide for `String`, each wider where a value needs it. A field name is cut to 10 bytes, at a whole character, `:` becomes `_`, and a name that is taken gets a number, `population` and then `populati_1`, as ogr2ogr numbers them. `run` prints each renamed property. A number that 15 decimals lose is written with more digits or an exponent, which GDAL reads back. Text over 254 bytes, text with a NUL, a file past 2 GB and a CRS with no ESRI WKT fail the run. A shapefile has no place for the spaces at the end of a text, and OGR reads an empty text as null. A layer without properties gets GDAL's `FID` field of record numbers. An existing shapefile is replaced, and its `.qix`, `.sbn` and `.sbx` indexes are removed.

A `.nc` path gets a NetCDF classic file with a variable per band, `Band1`, `Band2` and so on as `gdal_translate -of netCDF` names them, each in the band's sample type with its nodata as `_FillValue`, and NaN for float bands. The grid is given by CF 1.12: `lat` and `lon` or `y` and `x` coordinates of the cell centres and a grid mapping variable, with the `spatial_ref` and `GeoTransform` attributes GDAL writes. Rows are stored in the order the layer has them, north first for a north-up layer, where GDAL stores the southern row first. The file is CDF-2, the 64-bit offset format, with u8 and u16 as signed integers marked `_Unsigned = "true"`. It is CDF-5 where CDF-2 cannot hold it: a u32 or 64 bit integer band, a band over 4 GiB or a side over 2147483647 cells. GDAL 3.13 opens a CDF-5 file only through its multidimensional API, as `gdalmdiminfo 'NETCDF:"out.nc"'`, so `--dtype f64` is the way to a u32 layer for GDAL's other programs. An integer band without nodata that has a cell equal to netCDF's default fill value of its type, -32767 for i16 and -9223372036854775806 for Int64, fails the run, since readers take such a cell as missing.

A `.zarr` path gets a Zarr v3 store: an array per band with the same names, CF coordinates and grid mapping as a `.nc` output, in gzip chunks of 512 x 512 cells. The nodata value is the array's `fill_value` and, for an integer or complex band, its `_FillValue` attribute, which xarray and the `zarr` source read. Zarr v3 requires a `fill_value`, which is 0 for an integer band without nodata, and GDAL reports it as nodata. A chunk of fill values alone has no file. A store that exists is replaced, and any other existing directory fails the run.

A `.nc` and a `.zarr` output have no place for a colour table, for rotated cells or for a CRS CF has no grid mapping for, such as EPSG:2056, and fail the run on them. `--dtype` with the layer's own type drops a colour table. An output one cell wide or high has its cell size in the `GeoTransform` attribute alone, which GDAL reads from a `.nc` and not from a `.zarr`, and the `netcdf` and `zarr` sources read neither.

A `.jp2` path gets a lossless JPEG 2000 file through excalibur with the settings GDAL's JP2OpenJPEG driver uses for `-co QUALITY=100 -co REVERSIBLE=YES`: the reversible 5-3 wavelet, 1024 px tiles, resolution levels down to 128 px, and the CRS and geotransform in a GeoJP2 box and, for a CRS with an EPSG code, a GMLJP2 box. The driver's own default is lossy. A one-band layer's colour table is written as a palette of at most 256 colours. The format has no nodata value, so `<out>.aux.xml` has it, where GDAL and the `jp2` source read it. Bands are u8, u16 or i16, all of one type. The `jp2` source reads at most 16 bits, and GDAL reads a signed 8 bit component as unsigned, so other types fail the run, and so do rotated cells. GDAL reports the file's `COMPRESSION_REVERSIBILITY` as `LOSSLESS (possibly)`, since it takes a plain `LOSSLESS` only from the comments two other encoders write. The whole image is in memory as 32 bit integers while it is compressed, 4 bytes per cell and band, and so is the compressed file. The compressed image is at most 4 GiB.

A `.geojson` path takes a `--crs` with an EPSG code and gets a `name` member with the layer's name and a `crs` member, `urn:ogc:def:crs:OGC:1.3:CRS84` for EPSG:4326 and `urn:ogc:def:crs:EPSG::<code>` for the others, with x before y in any CRS, as ogr2ogr writes it. A CRS without a code is refused, where ogr2ogr leaves the member out and readers take the coordinates as degrees. `--rfc7946` writes what `-lco RFC7946=YES` does: no `crs` member, counterclockwise outer rings and clockwise holes, in `--crs EPSG:4326` only. A coordinate outside -180 to 180 and -90 to 90 fails such a run. The coordinates keep every digit, where ogr2ogr rounds them to 7 decimals, and a feature across the antimeridian is not cut there, where ogr2ogr cuts it.

`-o "PG:host=localhost dbname=gis user=me"` creates a PostGIS table named after the layer, as `ogr2ogr -f PostgreSQL` does. The password comes from `PGPASSWORD`, and one in the connection string is refused, as the `postgis` source refuses it. The connection is not encrypted. Table and column names are in lower case, with `_` in place of `'`, `-` and `#`, and a layer name with a dot names the schema first, `staging.roads`. The table has an `ogc_fid` primary key with each feature's id, the `fid` of a `.gpkg` output, whose sequence goes on after the highest, `BIGSERIAL` where an id passes 32 bits, a `wkb_geometry` column of the one geometry type every feature shares or `GEOMETRY`, a GiST index on it, and a column per property in alphabetical order: `BOOLEAN`, `INTEGER`, `INT8`, `FLOAT8` or `VARCHAR` from its values as the `info` field types below, and `JSON` where every value is an array or an object. The srid is the one `spatial_ref_sys` has for the CRS, and a CRS it lacks gets a new row past the highest srid. Everything runs in one transaction, so a failed run leaves the database as it was. A table that exists fails the run, where ogr2ogr adds the rows to it. A name over 63 bytes, two properties whose names are then the same, and a property named `ogc_fid` or `wkb_geometry` fail it too.

Without `--crs` and `--resolution`, `run` writes a raster layer on its own grid, the pixel size and corner of its source, as `gdal_translate` does. A layer with no op whose file has cells that are not square writes those cells and the file's geotransform, unresampled, and one with ops writes the square grid its ops ran on. Rotated and south-up cells go into a `.png`, `.jpg` or `.webp` with the geotransform in its `.aux.xml`, and a `.tif` or `.jp2` of them fails, since geoplumb writes no rotated GeoTIFF. South-up cells also go into a `.nc` or `.zarr`, whose `y` coordinates then run north. The whole layer is written unless a window is given. `--bbox` is then in the layer's CRS and is widened to whole pixels, as `gdal_translate -projwin` widens it for nearest resampling. `--srcwin` names the window in whole pixels from the layer's top left corner, as `-srcwin` does, and a window reaching past the layer is filled with nodata, or zero without one. `--outsize` sets the output size in pixels, as a percent of the window such as `50%`, truncated, or `0` to keep the window's aspect, rounded, as `-outsize` does. The pixels have to keep the shape of the layer's cells, and a size that gives other pixels fails. The output is pulled from the layer at the coarser resolution, so a `cog` source reads the overview of that size where it has one, as GDAL does. At sizes between overviews the cells are resampled as any coarser pull is, not by GDAL's nearest neighbour.

`--bands`, `--dtype`, `--scale` and `--nodata` apply to a raster layer with or without `--crs`, and run before any reprojection. `--bands` picks bands counted from 1, in the order given, as `-b`. `--dtype` is one of `u8`, `i8`, `u16`, `i16`, `u32`, `i32`, `f32` and `f64`, or the band's own type for a 64 bit integer or complex band, and converts as `-ot` does: half away from zero, clamped to the type's range, NaN to 0, a nodata cell as the value it holds. `--scale=src_min,src_max,dst_min,dst_max` maps one range linearly onto the other without clamping the source, as `-scale` does, in float32 unless a band is 32 bit integer or the output is `i32`, `u32` or `f64`. Without the destination range it is the output type's range, or 0 to 1 for a float type. `--scale` alone takes each band's minimum and maximum over the whole layer, not the window. GDAL takes them from precomputed statistics where the file has them, such as a `.aux.xml` from `gdalinfo -stats`, and otherwise from an overview or a sample of blocks, so its range can be narrower. Nodata cells stay at the output nodata, or zero without one. The output declares the source nodata when the output type holds it, as GDAL does. `--nodata` declares another value instead, without changing any cell, as `-a_nodata` does, and `--nodata none` declares none. Float outputs mark absent cells with NaN and declare no nodata, where GDAL keeps the source nodata value in the cell and declares it, and `--nodata` on a float output fails. These options drop a source palette.

`pixel-info` prints the value of each band at one point of a GeoTIFF, one line per band, what `gdallocationinfo -valonly` prints. The point is pixel and line, the file's CRS with `--geoloc`, or another CRS with `--crs`, as `-l_srs` takes it, x first. The value is the stored sample of the pixel the point falls in, the nodata value included, and 64 bit integers and complex values print in full, a complex one as `real+imaginaryi`, where `gdallocationinfo` prints 15 digits. A point up to 1e-5 pixels past the right or bottom edge reads the last pixel, as GDAL reads it. A point off the file fails. `pixel-info` and `tile-index` take files rather than layers because they describe a file's own pixels and extent, as `info` does.

`tile-index` writes one polygon per GeoTIFF, its four corners from the top left, with the path as given in a `location` field, what `gdaltindex` writes. A `.gpkg` index gets one table named after the file, and a `.geojson` index names the files' CRS in its `crs` member, so it needs an EPSG code. Every file has to be in one CRS, where `gdaltindex` warns and adds a footprint in another CRS unchanged.

`convert` copies every layer `info` lists from an Esri file geodatabase into a GeoPackage, what `ogr2ogr -f GPKG` writes, and prints each layer's feature count. Each table keeps its object ids under the source's object id column name, its geometry column name and its field order. Fields are typed as GDAL types them, `SMALLINT`, `MEDIUMINT`, `INTEGER`, `FLOAT`, `REAL`, `TEXT` or `TEXT(<width>)`, `BLOB`, `DATE` and `DATETIME`, with `NOT NULL` where the source field is not nullable. A UTC datetime ends in `Z`. Geometries keep their Z, M, curves and multipatches, as the GeoPackage geometry types GDAL gives them, with the `gpkg_geom_` rows in `gpkg_extensions` for curve and TIN types and GDAL's coordinate resolution rows in `gpkg_metadata`. A layer with no CRS gets GDAL's `Undefined SRS` row. A table without a geometry field is written as an attributes table. Field domains, relationships, field aliases and default values are not written, where ogr2ogr writes the first three. An existing `.gpkg` keeps its other tables, and a table of the same name is replaced, as `run` replaces one.

`build-vrt` writes the VRT `gdalbuildvrt` writes for GeoTIFFs in one CRS: one band per band of the first file, with one source per file in the order given, so a later file covers an earlier one, or with `--separate` one band per band of each file. The pixel size is the running average of the files' sizes by default, the smallest with `--resolution highest`, the largest with `lowest`, or the one `--tr` gives. The extent is the union of the files' extents, or `--te`, rounded to whole pixels from its top left corner. A band declares the first file's nodata, or the one `--vrtnodata` gives, and a file with nodata, or every file under `--srcnodata`, becomes a `ComplexSource` whose `NODATA` cells are left out. A file with a mask becomes one with `UseMaskBand`. Both options take one value per band, comma separated, the last value standing for the bands past the list, or `none`, and `--srcnodata` alone sets both, as in gdalbuildvrt. A source under the VRT's directory is written relative to it, where gdalbuildvrt writes a path given as absolute as absolute. A file in another CRS, one whose rows run from south to north, or in a mosaic one with another band count or sample type, fails the command where gdalbuildvrt warns and leaves the file out, and pixels have to be square. The VRT holds no overviews, colour tables, colour interpretation, mask band or alpha band.

`pyramid` writes every xyz tile covering a lon/lat bbox from `--min-zoom`, 0 by default, to `--max-zoom`, as `<dir>/z/x/y.png` for a raster layer and `<dir>/z/x/y.mvt` for a vector layer. A `--max-zoom` tile and every `.mvt` holds the bytes `GET /tiles/{layer}/{z}/{x}/{y}` serves for that tile. Each `.png` below `--max-zoom` is built from its four tiles one zoom up, as gdal2tiles builds it with `-r average` for a continuous layer, `-r mode` for a categorical one and `-r max` for a peak one, so it can differ from the tile the server renders at that zoom. Mode takes each band, alpha included, from all four cells, so transparent cells vote, and a tie goes to the value that reached the top count first. Average takes the gray or colour from the cells with alpha above 0 and the alpha from all four. Max takes the values from the cells with alpha above 0 and writes alpha 255 where there is one. Any static file server serves the directory as the layer. Its memory cache takes up to 2 GiB.

`pyramid --shard <i>/<n>` writes one of `n` parts of the tiles, with `i` from 0 to `n - 1`. The parts are disjoint and can run at once on one directory or on several machines, and with more parts than tiles some write nothing. A vector layer is split over all zooms: a part has every tile whose position is `i` modulo `n`, counted from `--max-zoom` down and west to east, then north to south, within a zoom. A part of a raster layer is a run of neighbouring tiles in the same order, so a strip of the bbox. Where the data covers only some of the bbox, some raster parts have mostly empty tiles and finish first. Raster parts write one zoom, so they need `--min-zoom` equal to `--max-zoom`. When all of them are done, one `pyramid --overviews-only` with the first zoom as `--min-zoom` builds the zooms below from the `--max-zoom` tiles in the output directory, and fails with the z/x/y of a tile that is missing there. An empty tile is a file like any other. The directory then has the files of a run without `--shard`, byte for byte. All processes need the same layer file, `--bbox`, `--max-zoom` and `--t`, and a directory without tiles of an older run, since those stand in for missing ones. Neighbouring tiles share source chunks, and each part computes every chunk its tiles touch, so raster parts repeat the chunks along their edges: for zooms 8 to 13 of one Copernicus GLO-30 file, one process took 35.7 s, and 4 parts at once 11.1 s with 1.7 s for the overviews, one cpu per process. An `.mbtiles` or `.pmtiles` output is one file and fails with either option.

With an `-o` path ending in `.mbtiles` or `.pmtiles`, `pyramid` writes the same tiles into one MBTiles 1.3 or PMTiles 3 file: `.png` tiles as they are and `.mvt` tiles gzipped. The metadata has the layer's name, `--bbox` as the bounds, its centre, the zooms and, for a vector layer, `vector_layers` and `tilestats` with each property's type, from which GDAL and the `mbtiles` and `pmtiles` sources tell integer fields from real ones. The tiles are files in a temporary directory beside the output first, so the disk needs room for them twice. An existing file is replaced. GDAL reads PMTiles with vector tiles only, so a raster `.pmtiles` is for web maps.

`chips` writes training data for a model: the chip-sized cells of the window from its north-west corner, every cell or `--count` of them chosen by `--seed`, as an image COG and a label COG each. With `--balanced`, the label of every cell is read first, and each chip is then the unused cell holding the most pixels of the class with the fewest pixels in the chips so far, ties going to the smaller class code and then to the `--seed` order, so a rare class gets the cells richest in it. The label layer ends in one categorical integer band, a `reclassify`, a `cast` after `rasterize`, or a categorical `cog`. A cell whose label has no labelled pixel or whose image has an absent one is skipped. Blocks of `--block` by `--block` cells go wholly to training or validation, a fraction `--validation` of them to validation, so neighbouring chips never straddle the split. The output directory gets `train/images`, `train/labels`, `validation/images` and `validation/labels`, `chips.jsonl` with one line per chip (id, split, bbox, crs, pixels per class), and `stats.json` with each image band's `mean` and `std` over the training chips, the values the `onnx` op takes, and the pixels per class.

`accuracy` prints the confusion matrix of a classified layer and the measures Orfeo ToolBox's `ComputeConfusionMatrix` logs. The layer ends in one categorical integer band, such as a `classifier` or a categorical `cog`. `--reference` names a layer of the same file with a `geojson`, `gpkg`, `shapefile` or `csv` source of validation points or polygons and no op, and `--property` its integer class code. The features are reprojected into the classified layer's CRS and burned onto its own grid, a point on the pixel under it and a polygon on every pixel whose centre it covers, the last feature winning a shared pixel. A nodata pixel of the classified layer is not counted. The output is the reference classes, the classified classes, one comma-separated row of pixel counts per reference class, then precision, recall and F-score per reference class, kappa and the overall accuracy. As in Orfeo ToolBox, pixels classified as a class no reference feature has are in the matrix and not in the measures, and a last line gives their number.

```sh
geoplumb accuracy layers.toml cover --reference validation --property class
```

`segment` cuts a raster layer of continuous bands into segments of similar neighbouring pixels, the ones Orfeo ToolBox's `LargeScaleMeanShift` finds with one tile over the whole image. `--radius`, `--range` and `--min-size` are its `spatialr`, `ranger` and `minsize`, with its defaults. `--range` is in the units of the bands, so 15 suits 8-bit values and reflectance needs a range far below 1. A segment with fewer than `--min-size` pixels is merged into the neighbour with the closest mean. The layer is read at its own resolution, and a nodata pixel is in no segment.

A `.geojson`, `.gpkg`, `.shp`, `.fgb`, `.parquet` or `.kml` path or a `PG:<connection>` gets one polygon per segment with `pixels`, and `mean_b1`, `variance_b1` and so on for each band. The variance is divided by `pixels - 1` and is 0 for one pixel. The feature id is the segment number. A `.kml` path needs a layer in EPSG:4326, and a `.geojson` path one whose CRS has an EPSG code. A `.tif` path gets a COG of the segment numbers, with 0 as nodata.

With `--labels`, each segment also gets a class. `--labels` names a layer of the same file with a `geojson`, `gpkg`, `shapefile` or `csv` source of points or polygons and no op, and `--property` its integer class code from 0 to 254. A segment is labelled when a point is in it, or when polygons of one class cover the centres of more than half of its pixels. A random forest of 100 trees trains on the pixel counts, means and variances of the labelled segments. The polygons then have a `class` property, and the `.tif` has the class codes with 255 as nodata, which `accuracy` checks as a categorical `cog`. A segment with labels of two classes is an error, and so is a class with no labelled segment. The out-of-bag accuracy is printed.

```sh
geoplumb segment layers.toml scene --range 60 --labels training --property class -o fields.gpkg
```

The `geoplumb` Python module in `crates/geoplumb-python` takes the same chips without writing files, for a PyTorch `DataLoader`. `geoplumb.Chips(layers, image=, label=, bbox=, crs=, resolution=, size=, seed=, validation=, block=)` takes the options `chips` takes, plus `count`, `balanced` and `t`, and chooses the same chips in the same order. It has the training split's `mean`, `std` and `class_pixels`. `split("train")` and `split("validation")` give a map-style dataset whose items are dicts of `image` (float32, bands by rows by columns), `mask` (int64 class codes, -100 where unlabelled, the target `CrossEntropyLoss` ignores by default), `bbox` and `crs`. A dataset pickles as its options and chip list, and a worker process opens the layers again at its first item. Run its tests with `uv run --python 3.12 pytest` in that directory, and install it into another environment with `uv pip install crates/geoplumb-python`. The wheel uses the stable ABI of CPython 3.10 and later, and a free-threaded Python gets a build of its own.

`info` prints one `key: value` line each for size, band count, sample format, bits, CRS (`EPSG:<code>`, the CRS name for user-defined geokeys, `none` with no geokeys), geotransform (GDAL order), compression, predictor and nodata, then the overview sizes as a list. The sample format of a 64 bit integer or complex file is GDAL's name for it, such as `Int64` or `CFloat32`. It reads what terrano's `CogReader` reads: classic or BigTIFF, tiled or striped, uncompressed, LZW, deflate, ZSTD, JPEG or WebP, pixel- or band-interleaved. On a `.vrt` it prints size, band count, CRS and geotransform, then one line per band with its sample format, nodata and number of sources. On a `.jp2` or `.j2k` it prints size, band count, sample format, bits, CRS, geotransform, `lossless` or `lossy` as GDAL's `COMPRESSION_REVERSIBILITY`, tile size, resolution levels, the nodata of each band, palette entries and the overview sizes.

On an HFA, AAIGrid, SRTMHGT, XYZ, ENVI or EHdr file, tried in that order as GDAL tries its drivers, by the `EHFA_HEADER_TAG`, a first AAIGrid header key, an SRTM tile name and size, the `.xyz` extension, a `.hdr` starting with `ENVI` and a `.hdr` with `ncols` and `nrows`, `info` prints GDAL's driver name as `format`, then size, band count, sample format, CRS, geotransform and nodata as the source reads them. Bands that differ in sample format or nodata list one value per band.

```
size: 600 x 400
bands: 1
sample format: u16
bits: 16
crs: EPSG:32632
geotransform: 380000, 20, 0, 5190000, 0, -20
compression: deflate
predictor: none
nodata: 0
overviews:
- 300 x 200
- 150 x 100
```

On a `.geojson`, `.gpkg`, `.shp`, `.fgb` or `.csv` file `info` prints what `ogrinfo -so -al` does, for each layer: the name (the file stem, or each feature table of a GeoPackage), the geometry type every feature shares or `Geometry` when they differ, the feature count, the extent as min x, min y, max x, max y, the CRS (the one a GeoJSON's `crs` member names or `EPSG:4326` without one, the table's srs, the `.prj`'s, `none` for a CSV) and every field with its type, in alphabetical order. A GeoPackage's layers are separated by a blank line. A CSV needs `--x` and `--y` naming its coordinate columns, as its layer source does. A field's type comes from its values, as OGR's GeoJSON driver types one: `Integer` while every number is whole and fits 32 bits, `Integer64` past that, `Real` once one has a fraction, `String` once one is text, an array or an object or when every value is null, and `Integer(Boolean)` when all are booleans. So a GeoPackage `INTEGER` column or a 10 digit shapefile number that ogrinfo calls `Integer64` reads `Integer` here when its values fit, and a shapefile number column with decimals whose values are all whole reads `Integer` where ogrinfo says `Real`. ogrinfo calls a polygon shapefile `Polygon`, which is `Geometry` here when it holds multipolygons too. A date reads as a `String`. A `.fgb` file's summary comes from its header, as ogrinfo's does: the header's layer name, geometry type, feature count, envelope and CRS, and its column types as GDAL's FlatGeobuf driver names them, `Integer(Boolean)`, `Integer(Int16)` for `Short`, `Integer` for `Byte`, `UByte`, `UShort` and `Int`, `Integer64` for `UInt` and `Long`, `Real` for `ULong` and `Double`, `Real(Float32)`, `String` for `String` and `Json`, `DateTime` and `Binary`, in the header's order. A `.gdb` directory prints each layer the way `ogrinfo -so -al -json` does, separated by a blank line: the layer name, its geometry type in ogrinfo's spelling with a `Z`, `M` or `ZM` suffix (`MultiPolygonZ`, `MultiLineStringM`, `TinZ`, `Geometry` for a multipatch layer whose first and last features differ, `None` for a table), the feature count, the extent stored with the geometry field, which still covers deleted rows as ogrinfo's does, the CRS, the coordinate resolution the layer's definition gives, and the field types GDAL's OpenFileGDB driver names: `Integer(Int16)`, `Integer`, `Integer64`, `Real(Float32)`, `Real`, `String` for text, GUIDs and XML, `DateTime`, `Date`, `Time` and `Binary`, in the table's order. Under a field, `alias:`, `domain:` and `nullable: false` lines follow where they apply. The field domains and relationship classes of the geodatabase follow the layers, each as a block of its own: a domain's description, `coded` or `range` type, field type, split and merge policies and its coded values or bounds, and a relationship's type, related table type, cardinality, tables and key fields, many to many mapping table and path labels. A layer that cannot be read prints its name and the error in place of its summary, and the other layers are listed as usual.

On a `.kml` or `.kmz` file `info` prints every layer the `kml` source reads, in the order `ogrinfo` lists them, separated by a blank line: the geometry type is `Geometry`, as LIBKML declares no type, the feature count includes placemarks without geometry, the extent is that of the layer's own placemarks, where `ogrinfo` reports the bounds of the placemarks in nested folders too, the CRS is `EPSG:4326`, and the fields are those the source reads, in LIBKML's order. A layer with a placemark the source refuses prints its name and the error in place of its summary, and the other layers are listed as usual.

On an `.osm.pbf` file `info` prints the five layers the `osm` source reads, in the order `ogrinfo` lists them, separated by a blank line: the geometry type GDAL's OSM driver declares (`Point`, `LineString`, `MultiLineString`, `MultiPolygon` and `GeometryCollection`), the number of features the source reads, where `ogrinfo` prints -1, the bounding box in the file's header as every layer's extent, as `ogrinfo` reports it, or `none` without one, `EPSG:4326` and the fields in GDAL's order.
On an `.mbtiles` file of vector tiles, a `.pmtiles` file, or a directory named for a zoom level, `info` prints every layer of the tileset, separated by a blank line, as `ogrinfo -so -al` does: the geometry type tilestats names, else for PMTiles the type every tile's layer holds and `Geometry` when they differ, and `Geometry` for MBTiles and a directory with metadata. The feature count is every feature the tiles list, also the ones clipping drops, as ogrinfo counts them. The extent is the metadata's bounds in web mercator, or for a directory without bounds the extent of its features. The CRS is `EPSG:3857`, and the fields are `mvt_id` and those the source reads, in the metadata's order.

On an `.mbtiles` file of image tiles `info` prints the size, bands, sample format, CRS, geotransform, tile size and overview sizes of the `mbtiles_raster` source, one overview for each zoom below the last.
On a `.gpx` file `info` prints GDAL's five layers and on a `.gml` file each feature type the `gml` source reads, separated by a blank line, as `ogrinfo -so -al` prints them: the geometry type a GPX layer declares or the one a GML layer's features share, the feature count, which counts tracks without points and GML features without geometry, the extent, the CRS and the fields with their types. A layer the source cannot read prints its name and the error in place of its summary, and the other layers are listed as usual.

On a `.dxf` file `info` prints the `entities` layer the `dxf` source reads, as `ogrinfo -so -al` prints it, with no CRS, then a `not read:` line with the count of each kind of entity it skips.

On a `.tab` or `.mif` file `info` prints the layer the `mapinfo` source reads, named after the file, as `ogrinfo -so -al` prints it: the geometry type `ogrinfo -json` gives, which is `Geometry` for every MIF, the feature count of GDAL's iteration, where `ogrinfo` also counts the parts of a MIF collection, the extent GDAL reports, the CRS, none for a NonEarth file, and the fields with their types.

On `PG:<connection>`, the string a `postgis` source takes with the password in `PGPASSWORD`, `info` prints the same summary for each row of `geometry_columns`, as `ogrinfo -so -al PG:...` does: the table name, without the schema when it is `public`, and with the column in parentheses when the table has more than one, the column's declared geometry type, `count(*)`, `ST_Extent` of the column, the CRS a `postgis` source gives it and the columns in table order, typed as that source types them. A table with no integer primary key and no `ogc_fid` column, or with no geometry, fails the command.

On a `.parquet` file `info` reads only the footer. The geometry type comes from the `geo` metadata's `geometry_types`, named as OGR's Parquet driver names it: the one type, the multi type when the list holds a type and its multi form, else `Geometry`. The feature count is the row count, the extent the metadata `bbox`, and each field's type comes from its column type as OGR maps it, so an int16 column is `Integer(Int16)`, a uint32 `Integer64`, a uint64 `Real` and a float32 `Real(Float32)`. Fields are in column order, and columns `geoparquet` does not read are left out.

```
layer: ne_110m_admin_0_countries
geometry: Geometry
features: 177
extent: -180, -90, 180, 83.64513
crs: EPSG:4326
fields:
- ABBREV: String
- ABBREV_LEN: Integer
...
```

`ogr2ogr` options map onto a vector layer and `run`. `-where` is `vec_filter`, `-select` is the `select` of `vec_schema`, and `-sql "SELECT a, b FROM t WHERE c"` on one table is the two together, as geoplumb takes no SQL statement. `-t_srs` is `--crs`. `--bbox` cuts the features as `-clipdst` with a rectangle does, which is `-clipsrc` when the source is already in `--crs`. A `-clipsrc` in the source CRS is a `vec_clip`, cut before the reprojection. `--resolution` is still required, and one at or below the source's base resolution, the median segment length for a file read whole, reads the source unsimplified. In a projected `--crs` the output keeps the points where geoplumb cut features at its tile edges in the source CRS, projected onto the curve of the source segment, where ogr2ogr keeps the straight chord between the projected vertices. Over Natural Earth 1:110m countries in UTM 32N the two differ by up to 0.3% of a country's area, and every ogr2ogr vertex is on geoplumb's outline.

Routine GDAL jobs, each with the `geoplumb` command that does the same over this layer file:

```toml
[[layer]]
name = "dem"
source = { kind = "cog", path = "/data/dem.tif" }

[[layer]]
name = "contours"
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.op]]
kind = "contours"
interval = 10.0

[[layer]]
name = "s2-red-median"
source = { kind = "stac", api = "https://earth-search.aws.element84.com/v1", collection = "sentinel-2-l2a", assets = ["red"], bbox = [7.0, 46.3, 8.0, 46.9], composite = "median" }
```

```sh
# gdalwarp -t_srs EPSG:32632 -te 380000 5170000 400000 5190000 -tr 20 20 -r bilinear -of COG dem.tif dem-utm.tif
geoplumb run layers.toml dem --bbox 380000,5170000,400000,5190000 --crs EPSG:32632 --resolution 20 -o dem-utm.tif

# gdal_contour -i 10 -a elevation dem.tif contours.geojson, over a lon/lat window
geoplumb run layers.toml contours --bbox 7.2,46.5,7.6,46.8 --crs EPSG:4326 --resolution 0.0003 -o contours.geojson

# the same contours in UTM as a GeoPackage, gdal_contour -f GPKG on the warped dem
geoplumb run layers.toml contours --bbox 380000,5170000,400000,5190000 --crs EPSG:32632 --resolution 20 -o contours.gpkg

# gdal_translate -co COMPRESS=LZW -co PREDICTOR=3 on the warped dem, a striped GeoTIFF without overviews
geoplumb run layers.toml dem --bbox 380000,5170000,400000,5190000 --crs EPSG:32632 --resolution 20 --format gtiff --compress lzw --predictor 3 -o dem-lzw.tif

# a summer median of Sentinel-2 red over the same UTM window, pulled from the STAC API window by window
geoplumb run layers.toml s2-red-median --bbox 380000,5170000,400000,5190000 --crs EPSG:32632 --resolution 10 --t 2025-06-01T00:00:00Z/2025-09-01T00:00:00Z -o red-median.tif

# gdal2tiles.py -z 8-12 over a lon/lat window, png tiles stretched over the layer's gray range
geoplumb pyramid layers.toml dem --bbox 7.2,46.5,7.6,46.8 --min-zoom 8 --max-zoom 12 -o tiles

# the contours as one PMTiles file of vector tiles, ogr2ogr -f PMTiles on contours.geojson
geoplumb pyramid layers.toml contours --bbox 7.2,46.5,7.6,46.8 --min-zoom 8 --max-zoom 12 -o contours.pmtiles

# the second of four parts of the contours' tiles, the other three being 0/4, 2/4 and 3/4
geoplumb pyramid layers.toml contours --bbox 7.2,46.5,7.6,46.8 --min-zoom 8 --max-zoom 12 --shard 1/4 -o contours

# the same for the dem's zoom 12, then zooms 8 to 11 from the tiles of all four parts
geoplumb pyramid layers.toml dem --bbox 7.2,46.5,7.6,46.8 --min-zoom 12 --max-zoom 12 --shard 1/4 -o tiles
geoplumb pyramid layers.toml dem --bbox 7.2,46.5,7.6,46.8 --min-zoom 8 --max-zoom 12 --overviews-only -o tiles

# gdal_translate -of netCDF -co FORMAT=NC2 dem.tif dem.nc
geoplumb run layers.toml dem -o dem.nc

# gdal_translate -projwin 7.2 46.8 7.6 46.5 -ot Int16 dem.tif dem-window.tif
geoplumb run layers.toml dem --bbox 7.2,46.5,7.6,46.8 --dtype i16 -o dem-window.tif

# gdal_translate -outsize 50% 50% -scale -ot Byte dem.tif dem-preview.tif
geoplumb run layers.toml dem --outsize 50%,50% --scale --dtype u8 -o dem-preview.tif

# gdalinfo dem-utm.tif
geoplumb info dem-utm.tif

# gdallocationinfo -valonly -wgs84 dem.tif 7.65 46.645
geoplumb pixel-info dem.tif 7.65 46.645 --crs EPSG:4326

# gdaltindex -f GPKG index.gpkg tiles/*.tif
geoplumb tile-index -o index.gpkg tiles/*.tif

# gdalbuildvrt -resolution highest mosaic.vrt tiles/*.tif
geoplumb build-vrt --resolution highest -o mosaic.vrt tiles/*.tif

# ogrinfo -so -al countries.geojson
geoplumb info countries.geojson
```

and over a vector layer file:

```toml
[[layer]]
name = "europe"
source = { kind = "geojson", path = "/data/countries.geojson" }

[[layer.op]]
kind = "vec_filter"
where = "CONTINENT = 'Europe' AND POP_EST > 1e7"

[[layer.op]]
kind = "vec_schema"
select = ["NAME", "POP_EST"]
```

```sh
# ogr2ogr -t_srs EPSG:3035 -clipdst 2000000 1000000 7000000 6000000 -sql "SELECT NAME, POP_EST FROM countries WHERE CONTINENT = 'Europe' AND POP_EST > 1e7" europe.gpkg countries.geojson
geoplumb run layers.toml europe --bbox 2000000,1000000,7000000,6000000 --crs EPSG:3035 --resolution 1000 -o europe.gpkg
```

The Docker image holds `geoplumb-server` only.

## Compared with GDAL

[docs/gdal-parity.md](../docs/gdal-parity.md) lists each operator beside the GDAL command it was checked against, the public input, the measure and the result. The scripts in [proofs/](../proofs/README.md) rerun every comparison against your build, and `proofs/bench.sh` times hillshade, warp, contours and COG export against GDAL.

A cloud-free Sentinel-2 median written as a COG is one command over [examples/sentinel2-median.toml](../examples/sentinel2-median.toml). GDAL 3.12 has no STAC source that keeps items apart, so the same output takes a STAC search of its own, a `gdalwarp` and a `gdal raster calc` per item and band, and a `gdal raster mosaic --pixel-function median` per band, see `proofs/sentinel2-median.sh`.

```sh
geoplumb run examples/sentinel2-median.toml sentinel2-median --bbox 410100,5170020,420000,5179920 --crs EPSG:32632 --resolution 10 -o median.tif
```

[examples/sentinel1-rtc.toml](../examples/sentinel1-rtc.toml) is a median of Sentinel-1 VV backscatter in decibels, from the terrain corrected gamma0 of Planetary Computer. The files are linear power, so composites and overviews average power, and a `bandmath` after them converts to decibels.

```sh
geoplumb run examples/sentinel1-rtc.toml sentinel1-rtc --bbox 410100,5170020,420000,5179920 --crs EPSG:32632 --resolution 10 -o backscatter.tif
```

[examples/sentinel1-slices.toml](../examples/sentinel1-slices.toml) joins two slices of one Sentinel-1 pass, read as STAC items of Planetary Computer's GRD archive over Copernicus GLO-30. `dem` covers the part of the seam that the command writes, and the rest of the two images is at height 0.

```
geoplumb run examples/sentinel1-slices.toml sentinel1-slices --bbox 386000,5222000,396000,5232000 -o slices.tif
```

## Library

```rust
use geoplumb::elements::{Hillshade, RasterSrc, Reproject};
use geoplumb::{Crs, Engine, Graph, WindowReq};

let mut g = Graph::new();
let src = g.add_source(Box::new(RasterSrc::from_geotiff(&bytes)?));
let hs = g.add_transform(src, Box::new(Hillshade::new(315.0, 45.0)));
let rp = g.add_transform(hs, Box::new(Reproject::new(Crs::WEB_MERCATOR)));
let engine = Engine::new(g, 256 << 20)?;   // caps solve happens here

// time is None unless the pull asks for an interval
let chunk = engine.pull(rp, WindowReq { bbox, resolution, time }).await?;
```

### One op on one raster

`geoplumb_server::raster_op` runs one op on a raster for a service that takes requests from its users. `published_ops()` lists the ops a request can have as JSON, one entry per op:

```json
{"kind": "viewshed", "title": "Visible ground", "description": "…",
 "x-input": "elevation", "x-one-band": true, "x-metres": true, "x-output": "raster",
 "properties": {
   "observer": {"title": "Observer", "x-pick": "point", "type": "array", "items": {"type": "number"}, "minItems": 2, "maxItems": 2},
   "height": {"title": "Eye height", "type": "number", "minimum": 0, "maximum": 1000, "x-unit": "m", "default": 2},
   "radius": {"title": "How far", "type": "number", "minimum": 1, "maximum": 50000, "x-unit": "m"}},
 "required": ["observer", "radius"]}
```

- `x-input` is `elevation` for heights, `cost` for the cost of one metre in each cell, `classes` for class codes and `raster` for any raster. Open the source with the value kind that `value_kind_of_input(op)` gives, which is categorical for `classes`.
- `x-one-band` is true for an op that takes a raster of one band. `x-metres` is true for an op that measures on the ground. `x-output` is `raster` for a GeoTIFF or `features` for GeoJSON.
- A setting is a number, a choice from `enum`, a point (`x-pick`, longitude and latitude in degrees), an array of points, an array of objects whose fields are all numbers, the formula of `bandmath`, another raster, or shapes.
- `x-pick` `raster` is the id of another raster, in `others` on `items`, and `x-values` says what it has, `elevation`, `classes` or `raster`. The id is any text the caller knows a raster by. `other_rasters_of_op(op)` lists the ids of a request with the value kind to open each with, and `OpRasters::new(input, others)` takes the opened sources by id.
- `x-pick` `polygons` is the coordinates of a GeoJSON MultiPolygon, and `x-pick` `features` an array of `{"value": number, "geometry": GeoJSON geometry}`, both in longitude and latitude. `x-pick` `class_features` is an array of `{"class": text, "geometry": point or area}`. The most is 100,000 corners.
- `OpRasters::with_known_classes` takes what the caller knows of a raster of classes: the names of its codes, which are in the summary of the op that made it, and the `examples` of the `land_cover` op it comes from. `class_accuracy` matches the check places by name and leaves out the cells of those examples. `sieve`, `most_common_class`, `reproject`, `polygonize` and `patches` pass the names on.
- `x-sets-cells` is true for `reproject` and `pansharpen`, which take no `cell_size_metres`.

| `x-input` | Ops |
|---|---|
| `elevation` | `slope`, `aspect`, `hillshade`, `tri`, `tpi`, `roughness`, `profile_curvature`, `tangential_curvature`, `geomorphon`, `slope_position`, `largest_deviation`, `height_percentile`, `valley_flatness`, `smooth_terrain`, `viewshed`, `solar_energy`, `solar_energy_of_period`, `horizon_report`, `flow_direction`, `flow_accumulation`, `watershed`, `remove_depressions`, `carve_lines`, `raise_walls`, `blocked_crossings`, `stream_order`, `stream_lines`, `stream_basins`, `raindrop_path`, `height_above_drainage`, `basin_report`, `water_hollows`, `hollow_depth`, `flood_depth`, `runoff`, `groundwater_level`, `groundwater_pollution`, `ls_factor`, `wetness_index`, `landslide_rain`, `contours`, `walking_time`, `walking_path`, `fire_spread_rate`, `fire_arrival_time`, `fire_path`, `height_change`, `height_accuracy` |
| `cost` | `cumulative_cost`, `least_cost_path` |
| `raster` | `focal`, `convolve`, `despeckle`, `despeckle_frost`, `mean_shift`, `texture`, `fill_nodata`, `bandmath`, `apply_constant`, `apply_function`, `cast`, `mask`, `reclassify`, `pca`, `kmeans`, `reproject`, `combine`, `clip_to_outline`, `stack_bands`, `mosaic`, `rasterize`, `suitability`, `best_areas`, `heights_from_contours`, `class_statistics`, `pansharpen`, `topographic_correction`, `water_map`, `water_areas`, `automatic_threshold`, `tasseled_cap`, `plant_water_use`, `plant_water_from_temperatures` |
| `classes` | `sieve`, `most_common_class`, `proximity`, `curve_number_runoff`, `manning_roughness`, `polygonize`, `patches`, `forest_fragmentation`, `class_diversity` |

They compute what the ops of a layer file with the same name compute, with these differences. `curve_number_runoff` takes a `soil_group` and has a table for the classes of ESA WorldCover, and `manning_roughness` is `class_values` with such a table, both below. `walking_path` is `least_cost_path` with `minimize = "walking_time"`. `despeckle_frost` is `despeckle` with the `frost` filter. `apply_constant` and `apply_function` are `unary`. `solar_energy`, `horizon_report` and `plant_water_use` take `year`, `month` and `day`, and `solar_energy_of_period` takes them for the first and the last day. `plant_water_from_temperatures` is `plant_water_use` with `weather = "temperatures"`. The `fuel` of the fire ops is another raster, opened as classes, and `hours` is at most 24. `carve_lines` and `raise_walls` take their `lines` as `features`, whose number is the width in metres, and `blocked_crossings` its `roads` and `streams`, with the numbers its points get. The groundwater ops take `bottom_raster`, `conductivity_raster` and `recharge_raster`, and `groundwater_level` also `storage_raster`, in place of `bands`, and `groundwater_pollution` has the settings of the water beside its own. `proximity` gives metres, no value past `maximum_distance` and none on cells without a class. `pca` and `kmeans` are trained on the area of the run, and `kmeans` has a value in every overview. `sieve` and `proximity` round a raster of floats to whole numbers, `fill_nodata` reads whole numbers as f32 and `mask` as f64. These have no op of the same name in a layer file, or another form:

| Op | Result |
|---|---|
| `combine` | the first raster `add`, `subtract`, `multiply`, `divide`, `min` or `max` the `other`, where both have a value |
| `height_change` | the heights less those of `earlier`, in metres, with the volumes in the summary. A change under `error_limit` is 0 |
| `height_accuracy` | the `points` with their height, that of the DEM and the error, the DEM less the point, in metres. The report has the mean error, the root mean square error, the accuracy at 95 % of the US standard NSSDA, which is 1.96 times that, the 95th percentile of the absolute errors and the largest one. `points_unit` is `metres`, `feet` or `us_survey_feet`. A point needs a cell with a height on all sides: one outside the DEM, on its outermost half cell or beside nodata has no error, and the report has their number |
| `clip_to_outline` | the raster where the middle of a cell is inside the polygons, cut to their box |
| `focal`, `most_common_class` | as `focal`, with `sum`, `range` and `standard_deviation` and a round window (`shape`), and the most common code |
| `class_diversity` | `focal` with the `measure` `shannon`, `simpson`, `pielou` or `richness`, and a round window |
| `remove_depressions` | the DEM that the drainage ops compute on, filled or breached and then filled |
| `reproject` | the raster in `epsg` with `cell_size` in its unit. `nearest` and `most_common` read and write codes |
| `stack_bands` | the bands of up to 15 other rasters behind those of the first |
| `mosaic` | up to 16 rasters as one, on the cells of the first. The first with a value is used |
| `suitability` | as the op of a layer file, over the bands of the first raster, then those of `others`, then those of `class_rasters`, which are read as classes. The first raster is read as numbers, so a raster of classes that sets the cells is picked in both places. `ruled_out_areas` are polygons in which no cell has a score |
| `rasterize` | the `value` of each shape, on the cells of the raster. A later shape lies over an earlier one |
| `heights_from_contours` | heights between the lines of `contours`, and through the points of `spot_heights` when there are any, on the cells of the raster where the lines lie. The values of the raster are not used. `height_unit` is the unit of both, `metres`, `feet` or `us_survey_feet`, and the result is in metres. Contours up to half the longer side of the area outside it are used, as far as the ground at its edge needs them. The report has the largest difference between a line and the result, the ground between lines that has no heights, and the number of lines and points outside the raster |
| `class_statistics` | the mean, lowest, highest, sum or standard deviation of the raster in each class of `classes`, at most 1000 classes |
| `pansharpen` | the `colours` with the detail of the raster, the panchromatic band. Both are in one CRS |
| `water_map` | 1 on water and 0 on land, with the areas, the limit and warnings as a report, one of them when more than half of the area is water, which can be snow or cloud. It takes an index of one band, or an image with `green_band` and `infrared_band`. `lowest_index` sets the limit, and patches under `smallest_area`, 1000 m² by default, take the class around them |
| `water_areas` | the same water as one polygon for each lake, pond and river, with its `square_metres` |
| `topographic_correction` | the image with one line for all covers, with the heights of `dem` and the height and direction of the sun |

Another raster is put on the cells of the first by its value kind, and is read as it is when it has the same cells. The result of `combine`, `height_change`, `class_statistics`, `pansharpen` and `topographic_correction` ends where one of the two rasters does. Rasters without common ground, or with other band counts where the bands are paired, are refused. The heights of two DEMs are taken as they are: no op shifts one vertical datum to another. The volumes and areas of `height_change` are on the ground, on the ellipsoid, also when the CRS is in metres: those of UTM cells are up to 0.08 % smaller. Where the result has cells of twice the size of a raster or more, these ops average the raster's own cells and not its overviews, which can lie up to half an overview cell off when a side is odd.

The ops of a layer file that take a path, another layer, features or points are refused, and so is a setting the entry does not list or one past its limits.

The tables of the two land cover ops are used when the request has no table of its own. A row of an own table has a `class` and the curve numbers `a`, `b`, `c` and `d` of the four soil groups, or a `roughness`, and an own table replaces the whole one below. The curve numbers are rows of tables 9-1 and 9-5 of the NRCS National Engineering Handbook, part 630, chapter 9. The choice of the row for a class is ours. The roughnesses are the normal values of Manning's n in table 5-6 of Chow, Open-Channel Hydraulics (1959), as the HEC-RAS manual prints them.

| Class of ESA WorldCover | Row of the handbook | A | B | C | D | Row of Chow | n |
|---|---|---|---|---|---|---|---|
| 10 tree cover | woods, fair | 36 | 60 | 73 | 79 | heavy stand of timber | 0.1 |
| 20 shrubland | brush, fair | 35 | 56 | 70 | 77 | light brush and trees, in summer | 0.06 |
| 30 grassland | pasture, grassland or range, fair | 49 | 69 | 79 | 84 | pasture, high grass | 0.035 |
| 40 cropland | row crops, straight row, good | 67 | 78 | 85 | 89 | mature row crops | 0.035 |
| 50 built-up | commercial and business, 85 % impervious | 89 | 92 | 94 | 95 | rough asphalt | 0.016 |
| 60 bare or sparse | fallow, bare soil | 77 | 86 | 91 | 94 | cultivated ground, no crop | 0.03 |
| 80 permanent water | water surfaces are always 98 | 98 | 98 | 98 | 98 | clean, straight stream | 0.03 |

Snow and ice, herbaceous wetland, mangroves, and moss and lichen have no row in either source. Their cells have no value, and the report gives their area. These n are for water that flows deeper than the plants bend, not for the thin sheet at the top of a slope.

`RasterOpRun::open` takes an opened source, a `RasterOpRequest` and `RasterOpLimits`, and chooses the grid:

- The raster's own cells, when the op does not measure on the ground or the raster is in a projected CRS in metres other than web mercator
- Otherwise the UTM zone at the middle of the area. An area past 84 north or 80 south, or more than 30 degrees of longitude wide, is refused
- `region`, west, south, east and north in degrees, cuts the raster. A source over the whole earth needs one
- `cell_size_metres`, at least 0.001, replaces the cell size, and puts a raster in degrees or web mercator in UTM too
- `metres_per_height_unit` is multiplied with the heights of an op that reads elevation

The border of the area is the edge of the ground for an op that computes its area as a whole: hydrology with `basin_report`, `stream_lines`, `stream_basins` and `raindrop_path`, `best_areas`, `water_hollows`, `hollow_depth`, `carve_lines`, `raise_walls` and `blocked_crossings`, `viewshed`, `solar_energy`, `solar_energy_of_period`, `horizon_report`, `flood_depth`, `runoff`, the groundwater ops, `ls_factor`, `wetness_index`, `landslide_rain`, `valley_flatness`, the cost and walking ops, `fire_arrival_time` and `fire_path`, `sieve`, `proximity` and `patches`.

`RasterOpLimits` has the memory and the time a run may take. A run over one of them, or over 16384 x 16384 values, is refused with the finest cell size that fits, and `focal` also with the largest radius. When the raster fits at its own size after `gdal_translate -of COG -co COMPRESS=DEFLATE`, because the blocks of its file are larger than 512 cells or it has no overviews, the refusal names that command too. When no cell size fits, it says whether converting the file or fewer bands helps. The time is estimated for every op, from the cells, the bands, the blocks and overviews of the file, a change of CRS, and the settings of the op. Measured on an ARM server with 5 processors, the estimate is 1.1 to 4 times the time of a run over a second. A processor that also does other work can take longer than the estimate. Where the time depends on the ground, the estimate is for the worst ground, up to 16 times the time: hydrology with `breach`, `viewshed`, `mean_shift` and `runoff`. That of `patches` and `class_diversity` is for a map where nearly every cell has another class than its neighbour, and land cover took a fifth of it or less, with a round window up to a 22nd. `estimated_time()` and `memory_bytes()` give the estimates of an accepted run. `works_on_single_cells` is true for the ops that look at one cell at a time, which give right values on a copy of the raster with repeated cells.

`RasterOpRun::write` writes to a path. A raster is a deflate COG, with overviews computed on the coarser raster as `/export` does. Features are GeoJSON in longitude and latitude after RFC 7946. A result of more than 500,000 points for `contours` or 300,000 for `polygonize` is refused before it is made, and `stream_lines` and `stream_basins` have the limits of the layer ops, and one of more than 300,000 for `water_hollows` during the run. `result()` says before the run whether the result is a raster, with its bands and whether they are categorical, or features. The report of `landslide_rain` has the area of each state, and the `band_names` and `first_band_drawn_as` that say how to draw its bands. `write` returns a `RasterOpSummary`, which serializes as one of:

```json
{"kind": "classes", "areas": [{"value": 1.0, "name": "visible", "square_metres": 12000.0}], "other_square_metres": 0.0}
{"kind": "values", "bands": [{"lowest": 0.0, "highest": 61.2, "mean": 14.8}]}
{"kind": "features", "count": 1, "length_metres": 2031.4, "cost": 4100.2, "walking_seconds": null}
{"kind": "report", "values": [{"name": "Area", "value": 6030000.0, "unit": "m²"}], "notes": ["The basin reaches the edge of the heights and is not complete. …"]}
{"kind": "height_change", "cut_cubic_metres": 1763.3, "fill_cubic_metres": 1822.6, "net_cubic_metres": 59.3,
 "lowered_square_metres": 5100.0, "raised_square_metres": 4900.0, "unchanged_square_metres": 210.0, "lowest": -2.1, "highest": 3.4}
{"kind": "class_statistics", "classes": [{"value": 10.0, "square_metres": 12000.0, "mean": 21.4, "lowest": 0.0, "highest": 61.2, "standard_deviation": 8.1, "sum": 256800.0}]}
```

`report` is the summary of `basin_report`, `curve_number_runoff`, `horizon_report`, `water_hollows`, `stream_lines`, `raindrop_path`, `patches`, `best_areas`, `suitability`, which has its weights and consistency ratio, the fire ops, the groundwater ops, which list the water, or the kilograms of the pollutant, that came in and went out, and of `smooth_terrain` when it has a note: rows for a table, and sentences on what the numbers leave out. Net is fill minus cut. `patches` has rows for the whole map and for each class, with the class in front, such as `Class 10: patches`: the number of patches and their number per km², the largest patch as a share of the map, the mean and the standard deviation of the patch size, the mean shape, the length of the edges, in metres and in metres per hectare, and the mean distance to the nearest patch. The map has the Shannon and Simpson diversity and the Pielou evenness too. An edge is a side between two classes. The border of the area and of cells without a value is none. The most is 256 classes. `areas` has the 256 values with the largest areas in the order of the values, and `other_square_metres` is the rest. `name` is there for `viewshed`, `geomorphon`, `slope_position`, `flow_direction` and `forest_fragmentation`. `transparent_class()` is the value a map leaves unpainted, the hidden ground of `viewshed`. Areas and lengths are those of the CRS when it is in metres, else those on the ground. A band without any value is `null`. `length_metres` is `null` for polygons, and `cost` and `walking_seconds` are set for a path only.

### Buildings of an aerial photo

`BuildingsPlan` and `BuildingsRun`, with the feature `onnx`, run the op `find_buildings`: polygons of the buildings in a photo, each with its `square_metres`. It is not in `published_ops()`, since it needs the model `panoptes-buildings-v2.onnx` of panoptes' release [`weights-buildings-v2`](https://github.com/GeoLang/panoptes/releases/tag/weights-buildings-v2). `find_buildings_op()` is its entry for a list of ops. The model is FLAIR-INC by IGN under Etalab 2.0, which asks for the source and the date to be named, and the summary has both.

The first three bands have to be red, green and blue with 8 bits, in cells of 0.3 m or less. The photo is averaged to cells of 0.2 m, in its own CRS when that is in metres and else in UTM. The area is at most 25 km². `smallest_square_metres`, 50 when it is not set and at least 10, leaves out smaller results and fills smaller holes.

`BuildingsPlan::new` checks the photo and the request without the model, and has the grid, the memory and the time. It takes the sample format of the file beside the source, since a source can give 8 bit cells as floats. `open` loads the model, which takes 98 MB on the disk, and gives the `BuildingsRun`.

`write` takes a directory for the parts beside the output. A part is 14 by 14 windows of the model, 1.6 km², and its mask is a file with one bit for each cell, written under another name first. A run that was stopped and is started again with the same photo, request and directory computes only the missing parts. `parts()` and `finished_parts(directory)` give the progress. The outlines are made once from all parts, so a building across two parts is whole. They are simplified by 1 m, or by less where edges cross.

On four processors of an ARM server 1 km² took 30 s and 646 MiB, and the outlines of 25 km² of a dense town 17 s and 579 MiB.

```json
{"kind": "buildings", "count": 326, "square_metres": 370340.9, "notes": ["A draft to correct by hand: …", "Model: FLAIR-INC by IGN, 9 August 2024, Etalab Open Licence 2.0."]}
```

### Satellite images of a period

`geoplumb_server::image_periods` computes the statistic of an index or band over the images of a period, the difference of two periods, the trend over years, how unusual a year is, one day with its clouds filled, or the growing season, for a service that takes requests from its users. It makes no request itself: the service sends the searches and downloads the files, which tiletopia does in a job.

1. `ImageSearch::new` checks an `ImagePeriodRequest` against the service's `ImageCollections`. `urls` are the STAC searches, one for each period, or one for all where the collection has `filters_by_cql2`, and `read_page` reads its answer, refuses a next page at another address, and leaves out an image whose files have no https address.
2. `ImageSearch::found` leaves out cloudy images and joins the files of one overpass. `FoundPeriods::planned` takes the first bytes of the files of `sample()` and gives a `PeriodPlan` with the grid, the estimated download and the memory. It refuses what is over the `ImagePeriodLimits` of memory, download and time, with the finest cell size that fits.
3. `PeriodPlan::files` and `blocks` are the files and the byte ranges to download. A file with only those ranges in their places is enough.
4. `write_result` computes the index of each image on the grid, then the bands of each cell, and writes a float32 COG. `image_periods/results.rs` has the bands of each `ImageResult`, whose formulas are in terrano's `series.rs`.

`image_measures.json` has each index with its formula, bands and source, and `image_collections.json` the three built-in collections. A collection has the STAC `api` and `collection`, `cell_size_metres`, the asset of each of `bands`, and `clear_cells`: an `asset` with the `values` of clear cells, or with the `bits_not_set` in them. Radar has no `clear_cells`. `cells_are_values` is for files whose items have no scale and offset. `offset_already_applied` names an item property that is true where the cells already have the offset of `raster:bands`. `token` has the `url` of a token service and the `storage_host` its tokens open.

## Build

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all --all-features
```

The build links no GDAL.

The `wgpu` feature, on `geoplumb` only, adds the GPU tensor path
(`Graph::with_gpu`, `Upload`, `Download`, `WgpuConvolve`) over wgpu, which
needs Vulkan, Metal or DX12 at runtime. Its tests skip without a GPU adapter
unless `GEOPLUMB_REQUIRE_GPU=1` is set. Mesa's lavapipe
(`apt-get install mesa-vulkan-drivers`) is enough to run them.

Geoplumb uses sibling GeoLang crates for raster kernels (`terrano-core`),
CRS transforms (`projicio-core`), point clouds (`nubis-core`) and vector
geometry (`topoi-core`), as Git dependencies on master.

The `onnx` feature, on `geoplumb` and on `geoplumb-server`, adds the `onnx` op. It builds with nothing installed, and its model tests skip without onnxruntime unless `GEOPLUMB_REQUIRE_ONNX=1`. The `cuda` feature, on `geoplumb` and on `geoplumb-server`, turns on `onnx` and adds the CUDA tensor path (`Graph::with_cuda`, `CudaUpload`, `CudaDownload`) through cudarc. It also builds with nothing installed, and loads libcuda and libnvrtc at runtime. The CUDA tests skip unless `GEOPLUMB_REQUIRE_CUDA=1`. They need a GPU build of onnxruntime with `ORT_DYLIB_PATH` pointing at its `libonnxruntime.so`, and the CUDA libraries it was built against, NVRTC among them, and cuDNN on `LD_LIBRARY_PATH`. The PostGIS tests in `crates/geoplumb/tests/postgis_src.rs` skip with a printed line unless `GEOPLUMB_TEST_POSTGIS` names a database to write test schemas into, with the password in `PGPASSWORD`: `podman run -d -e POSTGRES_PASSWORD=test -p 127.0.0.1:54329:5432 docker.io/postgis/postgis:18-3.7`, then `GEOPLUMB_TEST_POSTGIS="host=127.0.0.1 port=54329 user=postgres dbname=postgres" PGPASSWORD=test cargo test`. The raster tests need `CREATE EXTENSION postgis_raster` in that database first. The fixture models in `crates/geoplumb/tests/onnx_fixture` come from `uv run --no-project --with onnx==1.23.2 make_models.py` in that directory. The GeoTIFF in `crates/geoplumb/tests/odd_overview_fixture`, whose GDAL overviews are no exact multiple of its pixel, comes from `bash make_cog.sh` in that directory with the GDAL command line tools installed.

See [DESIGN.md](../DESIGN.md) for the architecture and [CHANGELOG.md](../CHANGELOG.md) for history.

## License

AGPL-3.0-or-later. `crates/geoplumb/src/caps.rs` and `crates/geoplumb/src/solver.rs` are adapted from glass2glass and remain MPL-2.0.
