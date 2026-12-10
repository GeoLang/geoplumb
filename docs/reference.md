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

- Sources: `stac` (a STAC collection), `cog` (a COG file, local or over HTTP), `gdal` (any raster GDAL opens, in a build with the `gdal` feature), `geojson`, `gpkg` (a GeoPackage feature table), `geoparquet` (a GeoParquet file, local or over HTTP), `shapefile`, `flatgeobuf` (a FlatGeobuf file, local or over HTTP), `kml` (one layer of a KML or KMZ file), `csv` (points in two coordinate columns), `las`, `copc` (a cloud-optimized point cloud, local or over HTTP), `netcdf` (one variable of a NetCDF classic, 64-bit offset, CDF-5 or NetCDF-4 file or a plain HDF5 file, local or over HTTP), `zarr` (one array of a Zarr v2 or v3 store, local or over HTTP), `vrt` (a GDAL VRT of GeoTIFFs), `grib` (one simple-packed GRIB2 field on a regular lat/lon grid), `aaigrid`, `xyz`, `envi` and `hfa` (an Arc/Info ASCII grid, an XYZ text grid, an ENVI raw raster or an ERDAS Imagine `.img`), `xyz_tiles` (web mercator tiles from a url template), `wmts` (one layer of a WMTS service), `wms` (GetMap requests to a WMS service), `postgis` (a PostGIS table or query with a geometry column) and `postgis_raster` (the in-db tiles of a PostGIS raster column).
- Raster ops: `hillshade`, `slope`, `aspect`, `tri`, `tpi`, `roughness`, `bandmath`, `focal`, `mask`, `reclassify`, `unary`, `convolve`, `viewshed`, `cast`, `color_relief`, `fill_nodata`, `sieve` and `proximity`. `viewshed` takes `lon`, `lat`, `height` and `radius` and marks each cell an observer at `lon`, `lat` with an eye `height` above the ground can see 1 and each hidden one 0, with nodata past `radius`, which is in the source CRS units. `tri`, `tpi` and `roughness` write the float32 band `gdaldem TRI`, `TPI` and `roughness` write from the 3x3 cells around each cell, with NaN where gdaldem writes its -9999 nodata: on the raster's edge and next to a nodata cell, as gdaldem does without `-compute_edges`. `tri` takes `algorithm`, `riley` (the default, as in gdaldem) or `wilson`, as `gdaldem TRI -alg` does. None of the three fixes a gray range, so a layer serving one as PNG names its own `gray`. `cast` takes `dtype`, one of `u8`, `i8`, `u16`, `i16`, `u32`, `i32`, `f32` and `f64`, and for an integer `dtype` an optional `nodata`. `color_relief` colours a one-band raster as `gdaldem color-relief -alpha` does, and `fill_nodata`, `sieve` and `proximity` do what `gdal_fillnodata`, `gdal_sieve` and `gdal_proximity` do, see below.
- Raster to vector ops: `contours`, lines every `interval` elevation units counted from `base` (0 when absent), one feature per level with an `elevation` property, and `polygonize`, one feature per class code of a categorical raster with a `value` property. A layer ending in either is a vector layer, and a `rasterize` after them burns the features back into a raster.
- Vector ops: `vec_filter`, `vec_schema`, `vec_expression` and `vec_clip`, and `rasterize`, which burns a constant or a numeric property per feature into a raster. See below.
- Raster clip: `clip_raster`, which turns every pixel whose centre lies outside the polygons of another layer of the file into nodata, as `gdalwarp -cutline` does without `-crop_to_cutline`. See below.
- Point ops: `idw`, which grids LAS or COPC points into one raster band, and `grid`, which grids them with one of `gdal_grid`'s algorithms. See below.
- Model ops: `onnx`, an ONNX model over a raster, in a server built with the `onnx` feature, and `classifier`, a random forest trained on labelled points or polygons when the layer starts. See below.
- Hydrology ops: `flow_direction`, `flow_accumulation`, `watershed` and `stream_order`, each over a one-band DEM. See below.
- Fan-in: several `input` entries, each with its own op chain, joined by `mosaic`, a two-input `combine` or an `onnx` model with several inputs, with an optional chain after the join.

Source behaviour:

- `stac` searches items per pulled window and follows `next` links to the end of the results. Each item's CRS comes from the STAC projection extension as GDAL's STACIT driver reads it: the first of `proj:code`, `proj:epsg`, `proj:wkt2` and `proj:projjson`, each taken from the asset before the item properties. A WKT2 or PROJJSON CRS without an EPSG id is used by its definition. An item with an asset that has none of the four is skipped, as GDAL skips the asset. An item whose assets give different CRSs, or a `proj:code` of an authority other than EPSG such as `ESRI:102001`, fails the search that finds it, at startup or on a later pull. The newest item's CRS is the layer's, and items in another CRS are warped onto its grid. The `composite` key picks how the items combine band by band: `latest` (the default, newest item first), `mean`, `median`, `min`, `max`, `percentile`, `stddev` or `count`. `mean`, `min`, `max`, `stddev` and `count` fold item by item, so peak memory is one batch of parallel item reads however many the search returns. `median` and `percentile` need every value at a pixel at once, so they read the window in horizontal strips under a fixed value budget. The `assets` may differ in pixel size, like Sentinel-2's 10 m `red` and 20 m `scl`. The layer's grid is then the finest asset's, and each item's coarser assets are resampled onto it before the composite by each asset's value kind. `item_mask = { asset = "scl", valid_values = [4.0, 5.0, 6.0] }` masks each item before the composite. The named asset is read with each item on the layer's grid, nearest, and where its code is nodata or not in `valid_values` that item has no value in any band. Every composite skips those values, `latest` taking the newest item with a value, and a pixel masked in every item is nodata. The mask asset is not a band of the layer, so `median` and the other blending composites stay allowed over the `assets`. A `mask` op, by contrast, masks the composite. See `examples/stac_tiles.rs` for Copernicus DEM hillshade.
- `cog` fetches only the tiles a pull touches, from the file overview nearest the request, single- or multi-band, in the file's sample format: `source = { kind = "cog", path = "dem.tif" }`, or `url = "https://example.com/dem.tif"` in place of `path` for a file on a server that answers range requests. Range requests over a url carry `If-Match` with the ETag of the file opened, or `If-Unmodified-Since` with its Last-Modified when the ETag is weak or missing, and every response must carry the same ETag or Last-Modified and file size, so a file replaced on the server fails the tiles not yet cached instead of serving wrong pixels. A url with neither header, or with no Content-Length, fails at startup. `poll_seconds = 60` checks the file for a new version at that interval, see below.
- `gdal` reads only the window a pull touches, from the file overview nearest the request, each band in its own sample format. A band GDAL stores as signed byte, 64-bit integer or complex is read as f64. It refuses a rotated or sheared geotransform at startup. A CRS without an EPSG authority is read from the PROJJSON GDAL gives for it. GDAL's own `AVERAGE` overviews count NaN as a value unless the file declares NaN as nodata.
- `geojson` reads a feature collection whole at startup, then simplifies it per level and clips it to the pulled window.
- `gpkg` reads a GeoPackage feature table tile by tile through the file's rtree index, decoding only the rows a pull touches, then simplifies and clips them like `geojson`: `source = { kind = "gpkg", path = "parcels.gpkg", table = "parcels", crs = 4326 }`. `table` defaults to the first feature table and `crs` to the table's srs: its EPSG code where the organization is EPSG and the code equals the `srs_id`, as GDAL reads it, else its WKT definition. An srs whose definition projicio cannot read, such as GDAL's `undefined`, needs a `crs`. A file without the rtree is refused.
- `geoparquet` reads a GeoParquet file row group by row group, from a local `path` or a `url` that answers range requests, with the same ETag rules as `cog`: `source = { kind = "geoparquet", path = "buildings.parquet" }`. The primary geometry column of the `geo` metadata has to be WKB. A pull reads only the row groups whose bbox covering column statistics touch its window, and every row group when the file has no covering column, then decodes and clips the rows like `gpkg`. Feature ids are row numbers from 0, as OGR numbers them. `crs` defaults to the column's PROJJSON crs, OGC:CRS84 when the metadata has none, read as `EPSG:4326` in lon/lat order. A crs of `null` needs a `crs`. The extent is the column's `bbox`, or the union of the covering statistics, and a file with neither is refused. Properties come from boolean, integer, float and string columns. Columns of other types, such as dates, binary, lists and structs, are left out.
- `shapefile` reads a shapefile whole at startup and serves it like `geojson`: `source = { kind = "shapefile", path = "parcels.shp" }`. The `.shx` and `.dbf` beside the `.shp` are required, with uppercase extensions when the `.shp` has one. The `.shp` and every file beside it are opened without following symlinks, and a symlink at any of them fails startup naming it. The crs is the EPSG code the `.prj`'s outer `PROJCS` or `GEOGCS` names, not one of an inner node. A `.prj` with no EPSG authority there, as ESRI writes them, takes the one EPSG code projicio identifies it as at confidence 90 or more, as GDAL's `FindBestMatch` does. A `.prj` that matches no single code is read as a CRS without a code. A missing `.prj` needs `crs = 32633` in the source. Multi-part polygons become multipolygons, each hole going to the outer ring before it. Attributes keep their dBase type: text, logical, date as `YYYY-MM-DD`, and a numeric column reads as integers when every value in it is whole, otherwise as floats. Text is decoded the way GDAL picks the encoding: the first line of a `.cpg` beside the `.dbf`, else the language driver id in the `.dbf` header (87, GDAL's default, is ISO-8859-1), else UTF-8. An encoding geoplumb has no decoder for, such as the DOS code page CP437, fails startup naming it, and text that is not UTF-8 in a file declaring nothing fails too. A multipatch record fails startup.
- `flatgeobuf` reads a FlatGeobuf file window by window through its packed Hilbert R-tree, decoding only the features whose envelopes touch the pulled window, then simplifies and clips them like `geojson`: `source = { kind = "flatgeobuf", path = "parcels.fgb" }`, or `url = "https://example.com/parcels.fgb"` in place of `path` for a file on a server that answers range requests, under the same ETag rules as a `cog` url. Reads go in 64 KiB blocks, which a url shares through the range cache. `crs` defaults to the header's: its EPSG code where the organization is EPSG or missing, as GDAL reads it, else its WKT. A header with neither needs a `crs`. Feature ids are the feature's position in the file. Properties take the header's column types: the integer types read as integers, `Float` and `Double` as floats, `Bool` as a boolean, `String`, `Json` and `DateTime` as text, a column a feature holds no value for as null, and `Binary` columns are dropped. Z and M values are dropped. A file without a spatial index, with curve, TIN or polyhedral geometries, or with per-feature columns is refused.
- `kml` reads one layer of a KML file, or of the first `.kml` in a KMZ archive, whole at startup and serves it like `geojson`: `source = { kind = "kml", path = "sites.kml", layer = "harbour" }`. Layers are named as GDAL's LIBKML driver, the one `ogrinfo` opens a `.kml` with, names them: a Document holding placemarks of its own is a layer named after its `<name>` or the file stem, and every Folder and nested Document is a layer of its own placemarks, named after its `<name>` with surrounding spaces cut, else `Layer<n>` for its position among its parent's features, with ` (#2)`, ` (#3)` and so on after a name an earlier layer has, ignoring ASCII case. `layer` defaults to the first one, and a layer without a placemark with geometry fails startup. The crs is `EPSG:4326`. Point, LineString, LinearRing (read as a line), Polygon with its inner boundaries and MultiGeometry placemarks are read, a MultiGeometry as the multi type its members share, else as a collection. Altitudes are dropped, and a Model, `gx:Track` or `gx:MultiTrack` fails startup. Every placemark has a `Name` and a `description` property from its `<name>` and `<description>`, as LIBKML reads them. The other fields are LIBKML's: the SimpleFields of the layer Document's Schemas, else those of the root Document's Schema each placemark's first SchemaData names, `int`, `short` and `ushort` read as integers, `uint` as 64-bit integers, `float` and `double` as floats, `bool` as a boolean and any other type as text, else each `<Data>` name as a text field, with characters other than letters, digits and `_` turned into `_`. A field named like one of LIBKML's own (`id`, `Name`, `timestamp` and so on) gets a `2` after it, and a value a placemark does not hold is null. A typed value that does not parse in the layer read fails startup, and an empty one is null where GDAL reads 0. Only that layer's placemarks are read, so a bad placemark in another layer does not fail startup. LIBKML's per-placemark fields `id`, `timestamp`, `begin`, `end`, `altitudeMode`, `tessellate`, `extrude`, `visibility`, `drawOrder` and `icon` are not read, nor are ground overlays and network links. A root Document holding network links and no placemark, as the `doc.kml` `ogr2ogr -f LIBKML` writes into a KMZ, fails startup naming the linked files. The `.kml` in a KMZ fails startup past 256 MiB inflated, and so does any file with elements nested more than 256 deep. A KMZ's SchemaData is read as in a KML file, where LIBKML drops it when the Schema is in the root Document. A file that is not UTF-8 fails startup.
- `csv` reads a CSV of points whole at startup and serves it like `geojson`: `source = { kind = "csv", path = "sites.csv", x = "lon", y = "lat", crs = 4326 }`. `x` and `y` name the coordinate columns, matched exactly, and `crs` is required since CSV carries none. A coordinate that is not a finite number fails startup naming its line. Every other column is a property: a cell that parses as an integer is an integer, then a finite float, otherwise text, and an empty cell is empty text.
- `las` reads a point cloud whole at startup and thins it by voxel decimation per level.
- `copc` fetches only the octree nodes a pull touches, from the root level down to the one its resolution needs, unthinned: `source = { kind = "copc", url = "https://example.com/cloud.copc.laz", crs = 3857 }`, or `path` in place of `url` for a local file. Its `crs` is optional: without one the CRS comes from the file's WKT CRS record, and a file without one fails at startup asking for a `crs`. Like `las` it needs an `idw` or a `grid`.
- `netcdf` serves one variable of a NetCDF classic, 64-bit offset, CDF-5 or NetCDF-4 file, or one dataset of a plain HDF5 file, as one f64 band: `source = { kind = "netcdf", path = "sst.nc", variable = "sst", datetime = "2024-01-01T00:00:00Z/2024-01-04T00:00:00Z", select = { zlev = 0 } }`, or `url = "https://host/sst.nc"` in place of `path`, which reads the file by range requests in 64 KiB blocks. `variable` may name a group path, `forecast/t2m`. Its last two dimensions are y and x, georeferenced from their coordinate variables, found in the variable's group or the nearest enclosing group that has one. A plain HDF5 file needs dimension scales attached to the dataset, as h5py's `dims[i].attach_scale` and xarray write them, and a dataset without them fails at startup naming its dimension. The crs is the layer's `crs`, else the one the variable's CF `grid_mapping` gives through its `spatial_ref`, `crs_wkt` or CF attributes, else EPSG:4326 for latitude and longitude, else the layer fails at startup. Latitude and longitude need a geographic crs. Spacing has to be regular and cells square. Rows are flipped north-up and 0 to 360 longitudes rotated to -180 to 180. `scale_factor` and `add_offset` are applied and `_FillValue` and `missing_value` become nodata. A time dimension (units like `hours since 1900-01-01`, standard or proleptic Gregorian calendar) makes the layer answer `t`: a pull takes the latest step inside its interval, `datetime` when it names none, and an interval holding no step serves nodata. `datetime` is required with a time dimension, and every other extra dimension needs an index in `select`. A pull reads only the chunks its window touches, so a large NetCDF-4 file over HTTP fetches the metadata and those chunks. Files are read by netcdf-reader and hdf5-reader 0.13, pure Rust: HDF5 superblocks 0 to 3, compact, contiguous and chunked layouts with every chunk index, and the deflate, shuffle, fletcher32, SZIP, N-bit, scale-offset and LZ4 filters. A chunk under another filter, such as zstd, blosc or bzip2, fails the pull that reaches it, naming the filter id. Variables of compound, enum, string or other user-defined types are refused at startup.
- `zarr` serves one array of a Zarr store as one band: `source = { kind = "zarr", path = "era5.zarr", array = "t2m", datetime = "2024-01-01T00:00:00Z/2024-01-02T00:00:00Z", select = { level = 3 } }`, or `url = "https://host/era5.zarr"` in place of `path`. Zarr v3 arrays and v2 arrays that convert to v3 by a metadata change are read, holding 8 to 64 bit integers, float32 or float64. A pull reads only the chunks its window touches. The last two dimensions are y and x. Their coordinate arrays sit beside the array in its group and are named by `x_coordinate` and `y_coordinate`, else by the array's `dimension_names` (v3) or `_ARRAY_DIMENSIONS` attribute (v2). Coordinates must be regularly spaced with square cells. The crs is the layer's `crs`, else the one the array's CF `grid_mapping` names in a sibling array's attributes, read as for `netcdf` but without coordinate units, else EPSG:4326 when the coordinates are latitude and longitude, else the layer fails at startup. Latitude and longitude need a geographic crs. Time and `select` work as for `netcdf`. `_FillValue` and `missing_value` mark nodata, a float `_FillValue` also as the base64 text xarray writes for v3, and so does a v2 array's `fill_value` but not a v3 one, which is xarray's rule. `scale_factor` and `add_offset` are applied and make the band f64. Without them the band keeps the array's sample format, except int64 and uint64, which are f64. A pull over many base cells reads all of them, since Zarr has no overviews here, so coarse zooms over a large array are slow. Chunks may be raw or compressed with zstd, gzip or zlib, with crc32c checksums, transposed or sharded. blosc is not read and fails at startup naming the codec. Over HTTP a chunk is one GET, a missing chunk (404) reads as fill, and a sharded array reads its index and inner chunks by range request.
- `vrt` reads a GDAL VRT of GeoTIFFs window by window: `source = { kind = "vrt", path = "mosaic.vrt" }`. The VRT has an `SRS`, a north-up `GeoTransform` with square pixels and `VRTRasterBand`s of `Byte`, `Int8`, `UInt16`, `Int16`, `UInt32`, `Int32`, `Float32` or `Float64`. Each band starts at its `NoDataValue`, or 0 without one, and its `SimpleSource`s and `ComplexSource`s are laid over it in file order, so a later source covers an earlier one, as GDAL reads them. A source maps the `SrcRect` of one band of a GeoTIFF onto its `DstRect` by nearest neighbour, with GDAL's choice of pixel, and a `SourceFilename` with `relativeToVRT="1"` is relative to the VRT's directory. A `ComplexSource` leaves out cells equal to its `NODATA`, compared the way GDAL compares them, and applies `ScaleRatio` and `ScaleOffset`. Values convert to the band's type as `gdal_translate -ot` converts them, and a float band marks its nodata cells with NaN. VRT subclasses such as derived, warped and pansharpened VRTs, other source kinds such as `KernelFilteredSource`, mask bands, `LUT`, `Exponent`, `ColorTableComponent`, `UseMaskBand`, and resampling other than nearest on a source that changes pixel size fail at startup naming what they are. The VRT's overviews and colour tables are not read: a coarser pull reduces the full-resolution pixels by `value_kind`.
- `grib` serves one field of a GRIB2 file: `source = { kind = "grib", path = "gsm.grib2", message = 5 }`, `message` 1-based and counting each field of a multi-field message, the numbering ecCodes uses with multi-field support on. Only the regular lat/lon grid (template 3.0) with square cells and simple packing (template 5.0) are read, and anything else fails at startup naming the template. Bitmap holes are nodata.
- `xyz_tiles` reads web mercator tiles from a url template, as GDAL's WMS driver reads a TMS service description: `source = { kind = "xyz_tiles", url = "https://tiles.example.com/{z}/{x}/{y}.png", max_zoom = 18 }`. `{-y}` in place of `{y}` counts rows from the south, as a TMS server does. A pull reads the zoom whose resolution the engine picks for it, as it picks a COG overview, and fetches only the tiles the pull's chunks touch. Tiles are PNG, JPEG or WebP, the last in a build with the `webp` feature, and give `bands` u8 bands, 3 by default as in GDAL or 4 for an alpha band. A grey tile fills the colour bands, and a tile without alpha gets an opaque alpha band. A tile answered 204 or 404 reads as zeros. A 16 bit PNG tile is refused.
- `wmts` reads one layer of a WMTS service from its GetCapabilities url, as `WMTS:<url>,layer=<layer>` opens it in GDAL: `source = { kind = "wmts", url = "https://example.com/wmts/1.0.0/WMTSCapabilities.xml", layer = "ortho", tile_matrix_set = "WebMercatorQuad", style = "default" }`. `tile_matrix_set` defaults to the layer's first and `style` to its default style, `bands` to 4. Tiles come from the layer's RESTful `ResourceURL`, else from the KVP GetTile url, in PNG when the layer lists it. The extent, its pixel grid and the tile matrices read for each zoom follow GDAL's WMTS driver: the layer's bounding box in the matrix set's CRS, else another of its bounding boxes reprojected, else the matrix set's, aligned on the finest matrix's pixels, with coarser matrices down to 128 pixels on a side. A layer with a `Dimension` is refused.
- `wms` sends GetMap requests from the url GDAL's `WMS:` connection string takes, without the `WMS:`: `source = { kind = "wms", url = "https://example.com/wms?VERSION=1.3.0&LAYERS=dem&CRS=EPSG:4326&BBOX=46,7,47,8&FORMAT=image/png&TRANSPARENT=TRUE" }`. `BBOX` and `SRS`, or `CRS` from version 1.3.0, are required, and the bbox is latitude first under 1.3.0 when the CRS lists northing first, as in GDAL. Each chunk is one GetMap of 1024 pixels a side on GDAL's grid, 2^30 pixels along the bbox's longer side, clamped at its right and bottom edge, so a pull sends the requests GDAL sends for the same window. The layer has 4 bands with `TRANSPARENT=TRUE` and 3 without, and `FORMAT` defaults to PNG or JPEG to match. A 204 response reads as zeros.
- `aaigrid`, `xyz`, `envi` and `hfa` read an Arc/Info ASCII grid, an XYZ text grid, an ENVI raw raster or an ERDAS Imagine `.img` whole at startup and serve every band in the sample format and with the nodata GDAL reads: `source = { kind = "hfa", path = "landcover.img", value_kind = "categorical" }`. A `crs` replaces the file's, which is then not read, so a CRS geoplumb cannot parse does not fail startup. A grid side past 2147483647 cells, GDAL's limit, fails startup, as does a grid too large to allocate. An `xyz` file carries none and needs one, as does a file whose CRS geoplumb does not read, and `geoplumb info` prints `crs: none` for those.
  - `aaigrid` reads the header keys GDAL reads, in any case: `ncols`, `nrows`, `cellsize` or equal `dx` and `dy`, `xllcorner` and `yllcorner` or `xllcenter` and `yllcenter`, and `NODATA_value`. The band is int32 unless a value holds a `.`, `,`, `e` or `E` or `NODATA_value` is not an integer, then float32, or float64 when `NODATA_value` is below float32's smallest normal or past its largest, so `0.0` gives float64 as in GDAL. `null` values read as the lowest float32. A grid starting at `xllcorner -180` whose `ncols` is a multiple of 360 and whose `cellsize` is within 1e-9 of 360 / `ncols` takes exactly 360 / `ncols`, as in GDAL. A header naming more cells than half the file's bytes fails startup, as in GDAL. The CRS is the WKT of the `.prj` beside the file, or an Arc/Info `.prj` of keyword lines as GDAL's `importFromESRI` reads it: `Projection GEOGRAPHIC` in `Units DD`, or `Projection UTM` with a `Zone` from 1 to 60 in `Units METERS`, south of the equator when `Yshift` is not 0, on `Datum WGS84` or `NAD83`. NAD83 UTM takes the northern zones 1 to 23, and other keyword projections fail startup.
  - `xyz` reads lines of x, y and z separated by spaces, commas, tabs or semicolons, a decimal comma when GDAL's driver detects one, leading lines starting with `/` as comments, and a header line naming the columns `x`, `lon*` or `east*`, `y`, `lat*` or `north*`, and `z`, `alt*` or `height`. The points have to lie on a regular grid of square cells, listed row by row in either direction or column by column, and the spacing is the smallest step between consecutive points. Rows are served north-up. A point missing from a row-listed grid is nodata as GDAL sets it: 0 when every z is above 0, else -32768, unless the band is byte or a z is -32768 or lower, which leaves the band without nodata and the cell 0. A column-listed grid with a missing point fails as it does in GDAL. The band is byte, int16, int32 or float32, the narrowest the z values fit, and a column-listed grid is int16 or float32 with int16 values rounded as GDAL rounds them, by adding a half and truncating, so -2 reads as -1.
  - `envi` takes the data file as `path` and finds the `.hdr` as GDAL does, the name with `.hdr` added, then with its extension replaced. It reads `samples`, `lines`, `bands`, `header offset`, `data type` 1, 2, 3, 4, 5, 12 or 13, `byte order`, `interleave` BSQ, BIL or BIP, `data ignore value` as every band's nodata, `map info` for the grid, and `coordinate system string` for the CRS, else a `map info` naming UTM or Geographic Lat/Lon on WGS-84. Complex and 64-bit integer data, gzip-compressed files, `major frame offsets`, a rotated `map info` and map units other than meters and degrees fail startup naming them.
  - `hfa` reads the node tree through the file's own dictionary as GDAL's HFA driver does. Every `Eimg_Layer` is a band, read from uncompressed or run-length compressed blocks of u8, s8, u16, s16, u32, s32, f32 or f64, and a block the file marks invalid is nodata. The nodata is the layer's `Eimg_NonInitializedValue`, the grid comes from `Map_Info`, and the CRS from the ESRI WKT in `ProjectionX`, else from an Imagine geographic projection on WGS 84 in `Map_Info` units of degrees or a UTM one in meters. Other units leave the file without a CRS. 1, 2 and 4-bit and complex layers, run-length compressed f64 blocks, which GDAL refuses too, blocks in an external `.ige` file and rows running south to north fail startup naming them.
- `postgis` reads a PostGIS table or SQL query window by window, as GDAL's PostgreSQL driver reads it: `source = { kind = "postgis", connection = "host=db.example.com user=gis dbname=gis", table = "public.parcels" }`, or `sql = "SELECT ..."` in place of `table`. `connection` takes a libpq key/value string or a `postgresql://` URL. A password in it is refused: the password comes from `PGPASSWORD`, the only libpq environment variable geoplumb reads, and there is no TLS, so `sslmode=require` fails. `table` takes `schema.table` or a table name the search path finds. Each chunk a pull touches runs one query with `geometry && ST_MakeEnvelope(<the chunk's bbox>, <srid>)`, which the column's GiST index can answer, then clips the rows like `gpkg`. As for `gpkg`, a chunk is 256 pixels of the extent's longer side over 1024, a quarter of that side, so on a table spread over the world Postgres plans a sequential scan for a chunk and uses the index only where a chunk holds a small part of the rows. `geometry_column` defaults to the only `geometry` column, and a table or query with several needs it. Geography columns are not read. A feature's id is the table's one integer primary key, as GDAL takes it, else a column named `ogc_fid`, and a query needs an `ogc_fid` column, `SELECT id AS ogc_fid, ...`, since the id keeps a feature cut by chunk seams together. The id column is not a property. Every other column is a property, typed as GDAL types the Postgres type: `bool` as a boolean, `int2`, `int4`, `int8` and `numeric` with a scale of 0 as integers (in a query only up to a width of 10, as GDAL's result layers type them), `float4`, `float8` and other `numeric` as numbers through their text form, as GDAL's `CPLAtof` reads them, `json`, `jsonb` and arrays as JSON values, and every other type, dates and `bytea` among them, as its Postgres text. Z and M ordinates are dropped. The extent is `ST_Extent` of the column, read once at open, and a column with no geometry, mixed srids or a zero-size extent is refused. `crs` defaults to the srid's: its EPSG code where `spatial_ref_sys` names EPSG with the same code, as GDAL reads it, else `srtext`. srid 0 needs a `crs`.
- `postgis_raster` reads a raster column's in-db tiles as one raster, as GDAL's PostGISRaster driver does with `mode=2`: `source = { kind = "postgis_raster", connection = "host=db.example.com user=gis dbname=gis", table = "dem" }`. `connection` takes the same string and `PGPASSWORD` as `postgis`. `column` defaults to the only `raster` column. The raster spans the tiles' union, its pixel size is the tiles', and each tile goes to the pixel its upper left corner rounds to. Every tile has to share one srid and one square, north-up pixel size, and a skewed tile is refused. The bands' types and nodata come from one tile, as in GDAL: `1BB`, `2BUI`, `4BUI` and `8BUI` read as u8, `8BSI` as i8, and the 16 and 32 bit types and `32BF` and `64BF` as their own type. A pull fetches the tiles whose convex hull touches its window through the index raster2pgsql's `-I` builds and lays them over the band's nodata, or zero without one, skipping tile pixels equal to the nodata, so a missing tile reads as nodata. An out-db band fails the pull that reads it.

Every `crs` in a layer file is an EPSG code as a number, `crs = 32633`, or text: `EPSG:<code>`, WKT, PROJJSON or a PROJ string. A `cog` reads its CRS from the GeoTIFF geokeys, user-defined keys included. A CRS keeps its EPSG code where the text or file names one, as GDAL does. Any other CRS is used by its definition, and two such CRSs are the same only when their definitions are, so two spellings of one CRS add a reproject between them. Of a compound CRS only the horizontal part is kept.

`cog`, `gdal`, `stac`, `netcdf`, `zarr`, `vrt`, `grib`, `aaigrid`, `xyz`, `envi` and `hfa` take `value_kind = "categorical"` for class-coded rasters such as land cover, `source = { kind = "cog", path = "landcover.tif", value_kind = "categorical" }`. Coarse levels then take the most frequent code of each block, ties going to the smaller code, and reprojection and tile resampling take the nearest pixel, so every tile value is one of the file's codes or nodata. The default, `continuous`, averages blocks and resamples bilinearly. `value_kind = "peak"` is for measurements whose largest values lie on lines one cell wide, such as contributing area along a channel. Coarse levels then take the largest value of each block, and reprojection and tile resampling take the largest pixel under each output pixel, or the nearest pixel when sampling up, so the line keeps its value at every zoom. A file's own overviews are read as written, so an overview built by averaging still blends codes. An export's `resampling`, or `geoplumb run --resampling`, replaces these rules with one gdalwarp method for every band, see Serving. `reclassify`, `rasterize`, `viewshed`, `flow_direction`, `watershed` and `stream_order` output is categorical whatever their input, `polygonize` and `sieve` take only categorical input and `contours`, `viewshed`, `fill_nodata` and the hydrology ops only continuous, and the terrain ops, `focal`, `bandmath`, `unary`, `convolve`, `idw`, `grid`, `color_relief` and `proximity` output is continuous, except that `unary` `add`, `sqrt`, `log` and `multiply` by a positive factor keep a peak input peak. `flow_accumulation` output is peak. A `stac` source also takes a kind per asset, `value_kind = { scl = "categorical" }`, for a search that stacks measurements with a class-coded band such as Sentinel-2's SCL. Each band is then resampled by its own kind, and an asset left out is continuous. A `combine` samples each input by its own kinds and its output is continuous, so it can join a categorical input with a continuous one. A `mosaic` needs every input on the same kind band for band, and a layer mixing them fails at startup naming `value_kinds`. A `stac` source with a categorical asset takes the `latest`, `min`, `max` or `count` composite, `count` output being continuous. The layer file refuses `mean`, `median`, `percentile` and `stddev` over categorical values, since they blend codes. An `item_mask` asset is always read as categorical and does not count here, since it is not a band of the layer.

Each band keeps the sample format its source stores. A `cog` band has the file's format and nodata. Integer cells past the image edge or in a file tile with no bytes hold the nodata value, or 0 when the file declares none, as GDAL fills them. An integer file with a transparency mask and no nodata is refused at startup unless the source names one, `source = { kind = "cog", path = "landcover.tif", nodata = 0 }`. Cells equal to that value and masked cells are then nodata. A `stac` band has its asset's format under `latest`, `min` and `max` and is f64 under the other composites. A `stac` integer asset with no nodata is refused at startup, since cells outside an item would read as 0 and hide older items. `viewshed` outputs u8 with nodata 255, `color_relief` four u8 bands with no nodata and `proximity` f32, and `fill_nodata` and `sieve` keep the band's format. `reclassify` outputs the smallest integer type that holds every class value with its top value left free as nodata, or f64 when a class value is fractional. `convolve` back to raster is f32, and the other computing ops, `netcdf` and `grib` are f64. A `zarr` band has the array's format with its single `_FillValue` as the integer nodata, and is f64 when packed or 64-bit integer. A `mosaic` whose inputs differ widens the narrower input where no value changes and otherwise fails at startup. A `cast` op converts every band to its `dtype`: a value rounds halves up, saturates at the type's range, and moves one step off `nodata` when it lands on it, down or up at the type's minimum, as GDAL's warp does. A `cast` to an integer type without `nodata` is refused when the band has nodata cells.

A `cog` source with `poll_seconds` serves a file that is replaced while the server runs, such as the latest radar or satellite frame. At that interval the server reads a local file's length and modification time, or sends a HEAD request for a url and reads its ETag, Last-Modified and Content-Length. When they change, it reopens the file and drops every cached tile of the layer over the old and new file extents, so the next request for those tiles reads the new file. Nothing is pushed to clients. The new file must have the same bands, sample formats, value kind, crs, origin and pixel size, A file that differs, or fails to open, is reported on stderr at every check, and the layer goes on reading the file it opened before. Replace a local file by renaming a finished file over it: the server's open handle still reads the old file, and a file rewritten in place can be read half written. A url has no old file to go on reading, so until the next check, and after a refused reload, a tile not yet cached fails with an error. A layer checks at the smallest `poll_seconds` among its sources, its inputs' sources and its cutline layers' sources, and each check covers every polled source of the layer. `poll_seconds = 0` is refused at startup.

Every layer ends reprojected to web mercator and encoded as PNG. Neither step is named in the file. A layer whose chain ends in features, a `geojson`, `gpkg`, `geoparquet`, `flatgeobuf`, `postgis`, `shapefile` or `csv` source with no `rasterize` or a chain ending in `contours` or `polygonize`, is a vector layer instead: it is served only as Mapbox Vector Tiles and names no `gray`. The PNG stretch range comes from the last op that fixes one, or from the layer's own `gray = { min, max }`. A layer has to name `gray` when it ends in `reclassify`, `rasterize`, `idw`, `grid`, `proximity` or a hydrology op, since class numbers, burned values, interpolated heights, distances, direction codes, areas, basin labels and stream orders carry no range. `viewshed` stretches over 0 to 1. A fan-in layer with no range-fixing op after the join has to name it too.

A layer can colour its PNG from a gdaldem colour file instead. `ramp = "relief.txt"` renders the layer's one band through the file's stops in place of the gray stretch, leaving `.tif` tiles, exports and zonal statistics on the values. A `color_relief` op turns the band into four u8 bands, red, green, blue and alpha, which the PNG serves as RGBA and `.tif` tiles and exports write as bands. It has to be the layer's last op, and such a layer names neither `gray` nor `ramp`.

```toml
[[layer.op]]
kind = "color_relief"
color_file = "relief.txt"
selection = "nearest"           # or "exact", "interpolate" when absent
range = { min = 0.0, max = 4800.0 }
```

The colour file is the one `gdaldem color-relief` reads: one stop per line, a value then red, green and blue from 0 to 255 and an optional alpha, or a colour name and an optional alpha, split by spaces, tabs, commas or colons. Lines starting with `#` or `/` are comments. The colour names are gdaldem's sixteen, `white` to `indigo`. A value between two stops interpolates linearly, and values past the first or last stop take its colour. `selection = "exact"` colours only values equal to a stop and leaves the rest transparent, and `"nearest"` takes the closer stop. `nv` gives the colour of nodata cells, which are transparent without it, where gdaldem colours them by their value. `50%` stops sit at that fraction of `range`, which `color_relief` has to name when the file has one, as gdaldem would read the raster's statistics. A `ramp` takes no percent stops and always interpolates. The parser lives in jung-core (`ColorFile`, `ValueRamp`) and is stricter than gdaldem's: a colour channel must be a whole number from 0 to 255, a value must be a number, a line with a value and no colour is an error, and a GMT `.cpt` palette is refused. Equal stops are not moved apart, so a value exactly at a repeated stop takes the first one's colour. With `color_relief`, the warp to web mercator blends channels bilinearly, so pixels beside transparent ones fade toward transparent black, which `ramp` avoids by colouring after the warp.

The hydrology ops take `crs = "EPSG:<code>"` or any other layer-file `crs`, a projected CRS the DEM is reprojected into, and `region = [min_x, min_y, max_x, max_y]` in that CRS. A CRS in longitude and latitude is refused at startup. The region is computed whole, once per zoom level, and every tile is cut out of that result, with nodata outside the region. The region border is the outlet, so flow from outside it is not counted and a basin crossing it is cut there. Depressions and flats are filled before flow is routed, so flow crosses them. `flow_direction` gives ESRI D8 codes, 1 east, 2 south-east, 4 south and so on to 128 north-east, and 0 where no neighbour is lower. `flow_accumulation` gives the contributing area in CRS units squared, the cell included. `watershed` gives one label per outlet. `stream_order` takes `threshold`, an area in CRS units squared, and gives the Strahler order of the cells whose contributing area is at least that, with nodata elsewhere. Ops after a hydrology op run in its CRS. A tile or export at a zoom level where the region is over the engine's pixel cap answers 400 naming the finest resolution that fits. The cap grows with `GEOPLUMB_CACHE_BYTES`.

```toml
[[layer.op]]
kind = "stream_order"
crs = "EPSG:32632"
region = [381990.0, 5145210.0, 419010.0, 5183190.0]
threshold = 1000350.0
```

`fill_nodata`, `sieve` and `proximity` give what `gdal_fillnodata`, `gdal_sieve` and `gdal_proximity` give on the same raster, cell for cell.

`fill_nodata` sets each nodata cell of a one-band continuous raster to the inverse distance weighted mean of the nearest valid cell in each of four quadrants within `maximum_distance` pixels (`-md`, 100 when absent), then runs `smoothing_iterations` passes of a 3x3 mean over the filled cells (`-si`, 0 when absent). A cell with no valid cell in reach stays nodata. Values pass through float32 as in GDAL, so an f64 band comes back rounded to f32 precision. The band must be f32 or f64, since GDAL rounds its fill into an integer band before smoothing, so `cast` an integer band to `f32` first. Each tile reads `maximum_distance` plus `smoothing_iterations` plus one pixels around it, and the raster's edge is the edge of the search, as in GDAL.

`sieve` replaces each region of one value in a one-band categorical raster that is smaller than `threshold` cells (`-st`, 2 when absent) with the value of its largest neighbouring region, and when that region is small too, with the value of the first region at the threshold reached by following largest neighbours. `connectedness` is 4 or 8 (`-4`, `-8`, 4 when absent). Nodata cells stay nodata and border no region, so a small region surrounded by nodata stays. The band must be an integer type, since GDAL reads it as 64-bit integers.

`proximity` gives each cell of a one-band raster the distance to its nearest target cell, as f32. The targets are the cells holding one of `values` (`-values`), or every nonzero cell when it is absent. A nodata cell is tested by its stored value like any other cell, as in GDAL, so with nodata 255 and no `values` it is a target. The band must be an integer type, since GDAL reads it as 32-bit integers. `distance_units` is `"pixels"` (the default) or `"georeferenced"`, GDAL's `-distunits PIXEL` and `GEO`, and sets the unit of the distance and of `maximum_distance` (`-maxdist`). A cell past `maximum_distance` gets `nodata` (`-nodata`), 65535 when absent as in GDAL, and `nodata = nan` makes it nodata. `fixed_buffer_value` (`-fixed-buf-val`) replaces every distance within reach, and `use_input_nodata = true` (`-use_input_nodata YES`) gives an input nodata cell `nodata` too. A layer ending in `proximity` names its own `gray`.

`sieve` and `proximity` run over one region, once per zoom level, the way the hydrology ops do, and every tile is cut out of that result. The region is `region = [min_x, min_y, max_x, max_y]` in the CRS of the op's input when given, cut to the input's extent, else the input's whole extent. A region outside the input's extent fails at startup. A zoom level where the region is over the engine's pixel cap answers 400, as for the hydrology ops.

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

`vec_filter` keeps the features its `where` clause is true for, as `ogr2ogr -where` does on a GeoJSON or shapefile source: `where = "CONTINENT = 'Europe' AND POP_EST > 1e7"`. The clause is the WHERE subset of OGR SQL: `=`, `<>` or `!=`, `<`, `<=`, `>`, `>=`, `AND`, `OR`, `NOT`, `[NOT] IN (...)`, `[NOT] BETWEEN ... AND ...`, `[NOT] LIKE` and `[NOT] ILIKE` with `%`, `_` and an optional `ESCAPE`, and `IS [NOT] NULL`, over field names, strings in single quotes and numbers. A field name in double quotes may be a keyword, and field names match ignoring ASCII case. Strings compare ignoring ASCII case, `LIKE` excepted. GDAL 3.13 compares `<` and `>` ignoring case too, where the OGR SQL page has them case sensitive. A comparison with a null or missing property is unknown, and only a true clause keeps a feature, so `NOT n = 10` drops a feature without `n`. A JSON boolean compares as 1 or 0. A number compared with a string, or an array or object property compared with anything, fails the pull, where OGR fails the command up front from the field's declared type, and a field no feature has reads as null where OGR fails. Arithmetic, functions and subqueries fail when the layer starts. `ogr2ogr -where` on a GeoPackage source runs in SQLite instead, whose `=` is case sensitive. `vec_schema` keeps the properties `select` names, matched ignoring ASCII case as `ogr2ogr -select` does, and not named in `drop`, then renames them per `rename` and adds the `add` defaults a feature lacks. `vec_clip` cuts every feature to the polygons of the GeoJSON file `boundary` names, in the CRS of the chain before it.

`classifier` trains a random forest when the layer starts and classifies every pixel of the chain before it into one categorical band. `labels` is a `geojson`, `gpkg`, `shapefile` or `csv` source of points and polygons, and `property` names the integer class code of each feature, from 0 to 254. The chain before the op is pulled in `crs` at `resolution` under the labels: a point trains on the pixel under it, a polygon on every pixel whose centre it covers, and a pixel with any band nodata is skipped. Each class keeps at most `max_samples_per_class` pixels (5000 when absent), chosen by `seed` (0). The forest has `trees` trees (100) at scikit-learn's defaults otherwise. A label feature with another geometry or a bad class code, or a class left with no usable pixel, fails the layer. The out-of-bag accuracy, overall and per class, goes to stderr when the layer starts, and it reads high for polygon labels, whose neighbouring pixels are alike. A pixel with any band nodata classifies to nodata, and so does every pixel of a request coarser than twice `resolution`. With `GEOPLUMB_DISK_CACHE` set, the trained forest and its accuracy report are saved there as `classifier-<key>.json` and read at the next start instead of training again. The key covers the chain before the op, its sources' identities included, the label features and the op's settings, so editing any of them trains a new forest. A chain with a time-varying source such as `stac` trains at every start and saves nothing. `geoplumb run` and `geoplumb chips` have no disk cache and always train. The op goes in the layer's own chain, after any fanin, and like `reclassify` the layer names its own `gray` or `ramp`.

```toml
[[layer.op]]
kind = "classifier"
labels = { kind = "gpkg", path = "/data/labels.gpkg" }
property = "class"
crs = "EPSG:32632"
resolution = 10.0
```

`clip_raster` takes `cutline`, the name of a layer in the same file whose chain ends in polygons, such as a `geojson` or `gpkg` layer or one ending in `polygonize`. The output keeps the raster's grid, bands, sample format and value kind. A pixel stays when its centre lies inside a polygon of the cutline layer and outside its holes, the rule `rasterize` burns by, and every other pixel of every band becomes nodata. The cutline layer is reprojected into the raster's CRS, and each tile reads only the features that reach it. At zoom levels coarser than the cutline's vertex spacing its polygons are simplified first, as they are for `rasterize`. Its features have to be polygons or multipolygons, and it cannot have a `clip_raster` of its own. Nodata is the band's own, NaN in a float band and the sentinel in an integer band that has one. An integer band without a sentinel needs `nodata`, which becomes its sentinel, and a kept pixel equal to it moves one step off it, as in `cast`. `nodata` on a band that already marks absent cells fails at startup. A clipped layer carries no colour table into exports.

```toml
[[layer.op]]
kind = "clip_raster"
cutline = "parcels"
nodata = 0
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
| `GEOPLUMB_DISK_CACHE` | unset | directory for a disk cache tier of eight times the memory budget per layer, kept across restarts in a subdirectory per layer graph, so an edited layer starts empty and its old subdirectory stays until you delete it |
| `GEOPLUMB_EXPORT_DIR` | unset, required for `/export` | directory export files are written in before they are streamed, unnamed and gone when the response ends. Put it on disk, not tmpfs |
| `PGPASSWORD` | unset | password of the `postgis` and `postgis_raster` connections, which may not hold one. `geoplumb run` and `geoplumb info PG:` read it too |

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

A server built with the `gdal` feature also takes a local raster in any format GDAL reads. `band` is 1-based and optional, and every band is served when it is absent. Startup prints the GDAL driver each `gdal` layer opened with. A build without the feature refuses a layer file naming `gdal` and says so.

```toml
[[layer]]
name = "dem"
source = { kind = "gdal", path = "/data/dem.tif", band = 1 }
```

## Command line

`geoplumb` writes a layer from the same TOML file to disk instead of serving it. It is the second binary of the `geoplumb-server` crate.

```sh
cargo install --path crates/geoplumb-server --bin geoplumb
geoplumb run <layers.toml> <layer> --bbox minx,miny,maxx,maxy --crs <crs> --resolution <r> [--t <start>/<end>] [--resampling <method>] -o <out>
geoplumb run <layers.toml> <layer> [--bbox minx,miny,maxx,maxy | --srcwin xoff,yoff,xsize,ysize] [--outsize width,height] [--t <start>/<end>] [--resampling <method>] -o <out>
geoplumb run ... [--bands 3,1] [--dtype <type>] [--scale[=src_min,src_max[,dst_min,dst_max]]] [--nodata <value>|none]
geoplumb run ... [--format cog|gtiff] [--compress none|deflate|lzw|zstd] [--predictor 1|2|3] [--tiled]
geoplumb pyramid <layers.toml> <layer> --bbox west,south,east,north [--min-zoom <z>] --max-zoom <z> [--t <start>/<end>] -o <dir>
geoplumb chips <layers.toml> --image <layer> --label <layer> --bbox minx,miny,maxx,maxy --crs <crs> --resolution <r> [--t <start>/<end>] --size <px> [--count <n> [--balanced]] --seed <s> --validation <fraction> --block <chips> -o <dir>
geoplumb info <file.tif | file.vrt | file.asc | file.xyz | file.img | ENVI data file | file.geojson | file.gpkg | file.shp | file.fgb | file.parquet | file.kml | file.kmz | PG:<connection>>
geoplumb info <file.csv> --x <column> --y <column>
geoplumb pixel-info <file.tif> <x> <y> [--geoloc | --crs <crs>] [--bands 1,2]
geoplumb tile-index -o <index.gpkg|index.geojson> <file.tif>...
geoplumb build-vrt -o <out.vrt> [--resolution highest|lowest|average | --tr <size>] [--te minx,miny,maxx,maxy] [--srcnodata <values>|none] [--vrtnodata <values>|none] [--separate] <file.tif>...
```

`run` builds the one layer it names. `--bbox`, `--crs`, `--resolution`, `--t` and `--resampling` mean what they mean on `GET /export/{layer}`, with `--crs` text not URL-encoded, and the grid is sized the same way. A raster layer writes a `.tif` or `.tiff` path as a deflate COG, in the layout the export route writes, or with `--format gtiff` as a GeoTIFF without overviews, uncompressed and striped by default as `gdal_translate` writes it. `--compress` and `--predictor` take GDAL's `COMPRESS` and `PREDICTOR` values on either format: `none`, `deflate`, `lzw` or `zstd`, and `1`, `2` for horizontal differencing or `3` for floating point, which takes float bands only. A predictor needs compression. `--tiled` writes the GeoTIFF in 256 px tiles, GDAL's `TILED=YES`. A strip holds about 262144 pixels, where GDAL's holds about 8 KB, and ZSTD is written at zstd's fastest level, where GDAL writes level 9, so GDAL's ZSTD file is smaller. A `.png`, `.jpg` or `.jpeg`, or `.webp` path gets the image `gdal_translate -of PNG`, `JPEG` or `WEBP` writes at its defaults, with the CRS, geotransform and nodata in `<out>.aux.xml`, where GDAL reads them. A PNG takes one to four u8 or u16 bands as grey, grey and alpha, RGB or RGBA, and a one-band u8 layer's colour table. A JPEG takes one or three u8 bands at quality 75, and a WebP three or four u8 bands, lossy at quality 75. WebP goes through libwebp, a C library, so it needs the `webp` feature: `cargo build --release -p geoplumb-server --features webp`. Any other band count or sample type fails the run, where GDAL refuses some and converts others to bytes. A vector layer writes GeoJSON to a `.geojson` path, a GeoPackage to a `.gpkg` path, FlatGeobuf to a `.fgb` path, GeoParquet to a `.parquet` path or KML to a `.kml` path: the features in the bbox, clipped to it and merged back where chunk seams cut them. GeoJSON coordinates are lon/lat, so a `.geojson` output takes `--crs EPSG:4326` only. A `.gpkg` path takes any `--crs`. A CRS without an EPSG code goes into `gpkg_spatial_ref_sys` as WKT1 GDAL with organization `NONE`, under the `srs_id` of a row with the same definition or else the first one free from 100000, as ogr2ogr writes it. The file gets one feature table named after the layer, with a `fid` key, a `geom` column declared as the one geometry type every feature shares or `GEOMETRY`, a column per property typed `INTEGER`, `REAL`, `BOOLEAN` or `TEXT` from the values it takes, the extent in `gpkg_contents`, and the rtree index and triggers GDAL writes for GeoPackage 1.4. A property named `fid` or `geom` in any case is refused, and so is an empty layer or property name or one holding a NUL or a double quote. A `.fgb` path takes any `--crs` and gets one layer named after the geoplumb layer, with the spatial index and Hilbert-sorted features `ogr2ogr -f FlatGeobuf` writes by default, the one geometry type every feature shares or `Unknown` with a type per feature, a column per property typed `Int`, `Long`, `Double`, `Bool` or `String` from its values as the `info` field types below, sorted by name, and the CRS as its EPSG code where it has one and WKT2 2019. An existing `.fgb` is replaced. When the `.gpkg` path already holds a GeoPackage, the run writes into it in one SQLite transaction: a feature table of the same name, matched ignoring ASCII case, is dropped with its rtree, triggers and rows in `gpkg_contents`, `gpkg_geometry_columns`, `gpkg_extensions`, `gpkg_data_columns` and `gpkg_ogr_contents`, and every other table is kept. A failed run leaves that file as it was. An existing file that is not a GeoPackage, or a table of that name that is tiles or attributes, fails the run and is left alone. A `.parquet` path gets GeoParquet 1.1 as `ogr2ogr -f Parquet` writes it by default: a column per property, typed boolean, int32, int64, double or string from its values as the GeoJSON driver types them, a WKB `geometry` column, a `geometry_bbox` covering column of float32 `xmin`, `ymin`, `xmax` and `ymax` rounded outward, a row group every 65536 rows, Snappy compression, and the `geo` metadata with the geometry types, the bbox and the crs as PROJJSON, left out for `EPSG:4326`. Unlike ogr2ogr it keeps polygon rings in the order they come and writes no `orientation`, and properties are in alphabetical order. A property named `geometry` or `geometry_bbox` is refused. A `.kml` path takes `--crs EPSG:4326` only and gets what `ogr2ogr -f KML` writes: a Document with id `root_doc`, a Schema of the properties and a Folder of placemarks, both named after the layer with every character other than a letter, a digit, `_`, `.` or a non-ASCII one turned into `_`, and placemarks with ids `<layer>.1`, `<layer>.2` and so on. The property named `name` and the one named `description`, ignoring ASCII case, fill `<name>` and `<description>`, and two properties with the same name in different case are refused. Every other property is a SimpleField typed from its values as the `info` field types below, `int` for `Integer` and `Integer(Boolean)`, `float` for `Real` and `string` for `Integer64` and `String`, in alphabetical order, and each placemark holds the ones it has a value for as SimpleData, booleans as `1` and `0` and leading spaces cut, as GDAL writes them. Control characters other than tab, line feed and carriage return are dropped from names, descriptions, field names and values, as GDAL drops them, since XML 1.0 forbids them. Lines and polygons get GDAL's red outline style, and a multi geometry or collection is a MultiGeometry. Coordinates are written with the fewest digits that read back as the same number, where GDAL writes 15 significant digits, and a coordinate outside -180 to 180 and -90 to 90 fails the run, where GDAL wraps the longitude. Any other extension is an error. Every other output is written under a temporary name in the output's directory and renamed when it is complete, so a failed run leaves no file. There is no time limit and no pixel cap. The COG is a classic TIFF, so a run whose compressed tiles pass 4 GiB fails after its last tile.

Without `--crs` and `--resolution`, `run` writes a raster layer on its own grid, the pixel size and corner of its source, as `gdal_translate` does. The whole layer is written unless a window is given. `--bbox` is then in the layer's CRS and is widened to whole pixels, as `gdal_translate -projwin` widens it for nearest resampling. `--srcwin` names the window in whole pixels from the layer's top left corner, as `-srcwin` does, and a window reaching past the layer is filled with nodata, or zero without one. `--outsize` sets the output size in pixels, as a percent of the window such as `50%`, truncated, or `0` to keep the window's aspect, rounded, as `-outsize` does. The pixels have to come out square, and a size that gives other pixels fails. The output is pulled from the layer at the coarser resolution, so a `cog` source reads the overview of that size where it has one, as GDAL does. At sizes between overviews the cells are resampled as any coarser pull is, not by GDAL's nearest neighbour.

`--bands`, `--dtype`, `--scale` and `--nodata` apply to a raster layer with or without `--crs`, and run before any reprojection. `--bands` picks bands counted from 1, in the order given, as `-b`. `--dtype` is one of `u8`, `i8`, `u16`, `i16`, `u32`, `i32`, `f32` and `f64`, and converts as `-ot` does: half away from zero, clamped to the type's range, NaN to 0, a nodata cell as the value it holds. `--scale=src_min,src_max,dst_min,dst_max` maps one range linearly onto the other without clamping the source, as `-scale` does, in float32 unless a band is 32 bit integer or the output is `i32`, `u32` or `f64`. Without the destination range it is the output type's range, or 0 to 1 for a float type. `--scale` alone takes each band's minimum and maximum over the whole layer, not the window. GDAL takes them from precomputed statistics where the file has them, such as a `.aux.xml` from `gdalinfo -stats`, and otherwise from an overview or a sample of blocks, so its range can be narrower. Nodata cells stay at the output nodata, or zero without one. The output declares the source nodata when the output type holds it, as GDAL does. `--nodata` declares another value instead, without changing any cell, as `-a_nodata` does, and `--nodata none` declares none. Float outputs mark absent cells with NaN and declare no nodata, where GDAL keeps the source nodata value in the cell and declares it, and `--nodata` on a float output fails. These options drop a source palette.

`pixel-info` prints the value of each band at one point of a GeoTIFF, one line per band, what `gdallocationinfo -valonly` prints. The point is pixel and line, the file's CRS with `--geoloc`, or another CRS with `--crs`, as `-l_srs` takes it, x first. The value is the stored sample of the pixel the point falls in, the nodata value included, and a point up to 1e-5 pixels past the right or bottom edge reads the last pixel, as GDAL reads it. A point off the file fails. `pixel-info` and `tile-index` take files rather than layers because they describe a file's own pixels and extent, as `info` does.

`tile-index` writes one polygon per GeoTIFF, its four corners from the top left, with the path as given in a `location` field, what `gdaltindex` writes. A `.gpkg` index gets one table named after the file, and a `.geojson` index takes files in EPSG:4326 only. Every file has to be in one CRS, where `gdaltindex` warns and adds a footprint in another CRS unchanged.

`build-vrt` writes the VRT `gdalbuildvrt` writes for GeoTIFFs in one CRS: one band per band of the first file, with one source per file in the order given, so a later file covers an earlier one, or with `--separate` one band per band of each file. The pixel size is the running average of the files' sizes by default, the smallest with `--resolution highest`, the largest with `lowest`, or the one `--tr` gives. The extent is the union of the files' extents, or `--te`, rounded to whole pixels from its top left corner. A band declares the first file's nodata, or the one `--vrtnodata` gives, and a file with nodata, or every file under `--srcnodata`, becomes a `ComplexSource` whose `NODATA` cells are left out. Both options take one value per band, comma separated, the last value standing for the bands past the list, or `none`, and `--srcnodata` alone sets both, as in gdalbuildvrt. A source under the VRT's directory is written relative to it, where gdalbuildvrt writes a path given as absolute as absolute. A file in another CRS, or in a mosaic with another band count or sample type, fails the command where gdalbuildvrt warns and leaves the file out, and pixels have to be square. The VRT holds no overviews, colour tables, colour interpretation, mask band or alpha band.

`pyramid` writes every xyz tile covering a lon/lat bbox from `--min-zoom`, 0 by default, to `--max-zoom`, as `<dir>/z/x/y.png` for a raster layer and `<dir>/z/x/y.mvt` for a vector layer. A `--max-zoom` tile and every `.mvt` holds the bytes `GET /tiles/{layer}/{z}/{x}/{y}` serves for that tile. Each `.png` below `--max-zoom` is built from its four tiles one zoom up, as gdal2tiles builds it with `-r average` for a continuous layer, `-r mode` for a categorical one and `-r max` for a peak one, so it can differ from the tile the server renders at that zoom. Mode takes each band, alpha included, from all four cells, so transparent cells vote, and a tie goes to the value that reached the top count first. Average takes the gray or colour from the cells with alpha above 0 and the alpha from all four. Max takes the values from the cells with alpha above 0 and writes alpha 255 where there is one. Any static file server serves the directory as the layer.

`chips` writes training data for a model: the chip-sized cells of the window from its north-west corner, every cell or `--count` of them chosen by `--seed`, as an image COG and a label COG each. With `--balanced`, the label of every cell is read first, and each chip is then the unused cell holding the most pixels of the class with the fewest pixels in the chips so far, ties going to the smaller class code and then to the `--seed` order, so a rare class gets the cells richest in it. The label layer ends in one categorical integer band, a `reclassify`, a `cast` after `rasterize`, or a categorical `cog`. A cell whose label has no labelled pixel or whose image has an absent one is skipped. Blocks of `--block` by `--block` cells go wholly to training or validation, a fraction `--validation` of them to validation, so neighbouring chips never straddle the split. The output directory gets `train/images`, `train/labels`, `validation/images` and `validation/labels`, `chips.jsonl` with one line per chip (id, split, bbox, crs, pixels per class), and `stats.json` with each image band's `mean` and `std` over the training chips, the values the `onnx` op takes, and the pixels per class.

The `geoplumb` Python module in `crates/geoplumb-python` takes the same chips without writing files, for a PyTorch `DataLoader`. `geoplumb.Chips(layers, image=, label=, bbox=, crs=, resolution=, size=, seed=, validation=, block=)` takes the options `chips` takes, plus `count`, `balanced` and `t`, and chooses the same chips in the same order. It has the training split's `mean`, `std` and `class_pixels`. `split("train")` and `split("validation")` give a map-style dataset whose items are dicts of `image` (float32, bands by rows by columns), `mask` (int64 class codes, -100 where unlabelled, the target `CrossEntropyLoss` ignores by default), `bbox` and `crs`. A dataset pickles as its options and chip list, and a worker process opens the layers again at its first item. Run its tests with `uv run --python 3.12 pytest` in that directory, and install it into another environment with `uv pip install crates/geoplumb-python`. The wheel uses the stable ABI of CPython 3.10 and later, and a free-threaded Python gets a build of its own.

`info` prints one `key: value` line each for size, band count, sample format, bits, CRS (`EPSG:<code>`, the CRS name for user-defined geokeys, `none` with no geokeys), geotransform (GDAL order), compression, predictor and nodata, then the overview sizes as a list. It reads what terrano's `CogReader` reads: classic or BigTIFF, tiled or striped, uncompressed, LZW, deflate, ZSTD, JPEG or WebP, pixel- or band-interleaved. On a `.vrt` it prints size, band count, CRS and geotransform, then one line per band with its sample format, nodata and number of sources.

On an HFA, AAIGrid, XYZ or ENVI file, tried in that order as GDAL tries its drivers, by the `EHFA_HEADER_TAG`, a first AAIGrid header key, the `.xyz` extension and a `.hdr` starting with `ENVI`, `info` prints GDAL's driver name as `format`, then size, band count, sample format, CRS, geotransform and nodata as the source reads them. Bands that differ in sample format or nodata list one value per band.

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

On a `.geojson`, `.gpkg`, `.shp`, `.fgb` or `.csv` file `info` prints what `ogrinfo -so -al` does, for each layer: the name (the file stem, or each feature table of a GeoPackage), the geometry type every feature shares or `Geometry` when they differ, the feature count, the extent as min x, min y, max x, max y, the CRS (`EPSG:4326` for GeoJSON, the table's srs, the `.prj`'s, `none` for a CSV) and every field with its type, in alphabetical order. A GeoPackage's layers are separated by a blank line. A CSV needs `--x` and `--y` naming its coordinate columns, as its layer source does. A field's type comes from its values, as OGR's GeoJSON driver types one: `Integer` while every number is whole and fits 32 bits, `Integer64` past that, `Real` once one has a fraction, `String` once one is text, an array or an object or when every value is null, and `Integer(Boolean)` when all are booleans. So a GeoPackage `INTEGER` column or a 10 digit shapefile number that ogrinfo calls `Integer64` reads `Integer` here when its values fit, and a shapefile number column with decimals whose values are all whole reads `Integer` where ogrinfo says `Real`. ogrinfo calls a polygon shapefile `Polygon`, which is `Geometry` here when it holds multipolygons too. A date reads as a `String`. A `.fgb` file's summary comes from its header, as ogrinfo's does: the header's layer name, geometry type, feature count, envelope and CRS, and its column types as GDAL's FlatGeobuf driver names them, `Integer(Boolean)`, `Integer(Int16)` for `Short`, `Integer` for `Byte`, `UByte`, `UShort` and `Int`, `Integer64` for `UInt` and `Long`, `Real` for `ULong` and `Double`, `Real(Float32)`, `String` for `String` and `Json`, `DateTime` and `Binary`, in the header's order.

On a `.kml` or `.kmz` file `info` prints every layer the `kml` source reads, in the order `ogrinfo` lists them, separated by a blank line: the geometry type is `Geometry`, as LIBKML declares no type, the feature count includes placemarks without geometry, the extent is that of the layer's own placemarks, where `ogrinfo` reports the bounds of the placemarks in nested folders too, the CRS is `EPSG:4326`, and the fields are those the source reads, in LIBKML's order. A layer with a placemark the source refuses prints its name and the error in place of its summary, and the other layers are listed as usual.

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

## Build

```sh
cargo fmt --all -- --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all --all-features
```

The default build is pure Rust. The optional `gdal` feature adds the GDAL source
to `geoplumb` and `geoplumb-server`, and links the system libgdal.
`--all-features` needs GDAL development headers (`libgdal-dev` on Debian and
Ubuntu). The pinned Rust GDAL binding includes support for GDAL 3.13.

Build the server with `cargo build --release -p geoplumb-server --features gdal`.
`docker build --build-arg GDAL=1 .` uses Debian bookworm's GDAL and installs
`libgdal32` in the runtime image.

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
