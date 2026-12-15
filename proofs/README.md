# proofs

Scripts that compare the current geoplumb with GDAL and Orfeo ToolBox on public data. [docs/gdal-parity.md](../docs/gdal-parity.md) holds the results.

Needs bash, curl, GDAL 3.12 or later with its Python bindings and numpy, and GNU time for `bench.sh`. The warp check in `cli.sh` passes against gdalwarp 3.13 and fails against 3.12, see the reprojection row of the parity table.

```sh
cargo build --release -p geoplumb-server --bin geoplumb --features webp
export GEOPLUMB_BIN=$PWD/target/release/geoplumb
export GEOPLUMB_PROOF_DATA=$HOME/geoplumb-proof-data
proofs/fetch.sh
proofs/cutline.sh
```

The scripts that compare with Orfeo ToolBox also need Orfeo ToolBox 10.0.0, with `OTB_DIR` set to the directory its binary package unpacks to.

`fetch.sh` downloads Copernicus GLO-30 N46 E007, N43 E004 and N43 E005, ESA WorldCover 2021 N45E006, Natural Earth 1:110m countries and 1:10m states and provinces, three NOAA OISST days, an ERA5 crop, Geofabrik's OpenStreetMap extract of Liechtenstein, the GPX and GML files `gpx-gml.sh` reads, two ArcGIS Server query responses `esrijson.sh` reads, GDAL's MapInfo test files `mapinfo.sh` reads, GDAL's RPC and sensor product test files and ESA's Pleiades Neo, SPOT 6 and Pleiades 1B samples `rpc-ortho.sh`, `otb-ortho.sh` and `reflectance.sh` read, the product cuts of OTB's test data `reflectance.sh` reads, and 11 MB of GRIB2 messages from the NOAA and ECMWF buckets, fetched by byte range, about 1.1 GB, and checks each against the sha256 the published results were measured on. `sentinel2-median.sh` reads Earth Search over HTTP and needs no fetch. `netcdf4.sh` also reads one OISST file from NCEI over HTTP, and needs uv to run h5py. `grib.sh`, `rpc-ortho.sh`, `otb-ortho.sh` and `reflectance.sh` need a geoplumb built with `--features jp2`, since one GRIB field and the JPEG 2000 DIMAP products decode only through Grok.

Each script prints one `RESULT <input>: ... PASS` or `FAIL` line per input and ends with `PROOF PASS`, `PROOF FAIL` or `INCONCLUSIVE`. It exits 0 only on `PROOF PASS`. `INCONCLUSIVE` means an input did not have the property the comparison depends on, such as a GDAL file that is not striped.

| Script | Compares |
|---|---|
| `geotiff-read.sh` | `geoplumb info` and `geoplumb run` against GDAL's read of 31 GeoTIFFs `gdal_translate` writes: LZW, striped, multi-band, ZSTD, BigTIFF, JPEG and WebP |
| `geotiff-matrix.sh` | `geoplumb info` and `geoplumb run` against GDAL's read of 220 GeoTIFFs GDAL 3.13 writes: the default output of 15 GDAL tools in 20 runs and 23 `gdal raster` and `gdal vector` subcommands, every data type, every codec, NBITS, odd tiles and strips, BigTIFF, interleaves, palettes, alpha bands, masks, sparse files, nodata, sidecars, 36 georeferencing variants, overviews and COGs. Files geoplumb refuses by design pass when they fail with the expected error |
| `cli.sh` | `geoplumb info` against `gdalinfo`, `geoplumb run` to UTM 32N against `gdalwarp -r bilinear -et 0` |
| `geotiff-write.sh` | `geoplumb run --format gtiff` and a ZSTD COG against `gdal_translate -co` with LZW, deflate, ZSTD, predictors 2 and 3, strips and tiles, both ways |
| `image-write.sh` | `.png`, `.jpg` and `.webp` outputs against `gdal_translate -of PNG`, `JPEG` and `WEBP` |
| `rpc-ortho.sh` | an `rpc` layer at a constant height and over Copernicus GLO-30 against `gdalwarp -rpc -et 0` with `-r near`, `-r bilinear` and `-r cubic`, on a synthetic scene over the Jungfrau in EPSG:4326 and UTM 32N, on gdalwarp's default grid and over the whole scene at two and four times its pixel size, then gdal's `byte_rpc.tif` with its RPCs in the tag, `_rpc.txt` and `.RPB`, and `unstable_rpc_with_dem_source.tif` over its DEM in EPSG:3857, gdal's sensor product test files as `cog`, `til` and `dimap` layers, md_dg_2's `<isd>` XML, a `.TIL` mosaic and the `dimap2` product under `PHR_SENSOR` and `PNEO_SENSOR` and as JPEG 2000, ESA's Pleiades Neo, SPOT 6 and Pleiades 1B sensor products as `dimap` layers, and `geoplumb info`'s rpc grid against `gdalwarp -rpc` with no options |
| `otb-ortho.sh` | `dimap` layers against Orfeo ToolBox 10.0.0's `OrthoRectification` with interpolator `nn`, `linear` and `bco` on ESA's Pleiades Neo, SPOT 6 and Pleiades 1B sensor products, at height 0 in EPSG:4326 and the multispectral ones over Copernicus GLO-30 in UTM 31N |
| `export-cog.sh` | a categorical COG in UTM 32N against `gdalwarp -r near` and GDAL's COG validator |
| `raster-vector.sh` | `contours` against `gdal_contour` |
| `polygonize.sh` | `polygonize` against GDAL's polygonize |
| `viewshed.sh` | `viewshed` against `gdal_viewshed` |
| `grid.sh` | the `grid` op's `nearest`, `average`, `invdistnn` and `linear` against `gdal_grid -a` on 250000 points at random spots in UTM 32N with Copernicus heights, read from a LAS file and from GeoJSON |
| `native-dtype.sh` | byte and float32 exports against `gdal_translate` and `gdalwarp -r near` |
| `cutline.sh` | `clip_raster` against `gdalwarp -cutline` |
| `resampling.sh` | `geoplumb run --resampling` against `gdalwarp -r` for all ten methods, in EPSG:4326 at 2.5 arcseconds and in UTM 32N, on float32, int16 and float32 with nodata |
| `hillshade.sh` | `hillshade` against `gdaldem hillshade` in EPSG:4326 and UTM 32N |
| `texture.sh` | `texture` against OTB 10.0.0's `HaralickTextureExtraction -texture simple` on a SPOT 6 band as byte and uint16 and Copernicus heights as float32, at OTB's defaults and at other ranges, bins, radii and offsets |
| `reflectance.sh` | `toa_reflectance` on `dimap` and `til` layers against OTB 10.0.0's `OpticalCalibration -level toa` on cuts of Pleiades 1A, WorldView 2 and QuickBird products from OTB's test data and on ESA's Pleiades 1B and SPOT 6 products, with the metadata files written or edited by the script |
| `terrain-indices.sh` | `tri` with `riley` and `wilson`, `tpi` and `roughness` against `gdaldem TRI`, `TRI -alg Wilson`, `TPI` and `roughness` |
| `color-relief.sh` | `color_relief` against `gdaldem color-relief -alpha` |
| `slope-aspect.sh` | `slope` and `aspect` against `gdaldem slope` and `gdaldem aspect` in EPSG:4326 and UTM 32N |
| `bandmath.sh` | `bandmath` against `gdal_calc --type Float64` |
| `mosaic.sh` | a `mosaic` fan-in against `gdal_merge -n`, float and categorical |
| `idw.sh` | `idw` over a `las` source against `gdal_grid -a invdist` |
| `raster-cleanup.sh` | `fill_nodata`, `sieve` and `proximity` against `gdal_fillnodata`, `gdal_sieve` and `gdal_proximity` |
| `translate.sh` | `run --srcwin`, `--bbox` on the layer's grid, `--bands`, `--dtype`, `--scale`, `--outsize` and `--nodata` against `gdal_translate`, `pixel-info` against `gdallocationinfo` and `tile-index` against `gdaltindex` |
| `vrt.sh` | the `vrt` source against GDAL's read of `gdalbuildvrt` VRTs and a hand-written one, `geoplumb build-vrt` against `gdalbuildvrt` with `-separate`, `-resolution`, `-te`, `-tr`, `-srcnodata` and `-vrtnodata`, both read by GDAL, and `geoplumb info` against `gdalinfo` |
| `jp2.sh` | the `jp2` source and `geoplumb info` on `.jp2` and `.j2k` against GDAL's JP2OpenJPEG read of 10 files `gdal_translate -of JP2OpenJPEG` writes: lossless and lossy, one and three bands, u8, u16 and i16, two tile sizes, georeferenced by GeoJP2, GMLJP2 alone and an `.aux.xml`, every overview included |
| `vector-io.sh` | shapefile and CSV sources and `.gpkg` output against `ogr2ogr` and OGR's read |
| `vector-convert.sh` | `geoplumb info` on GeoJSON, GeoPackage, shapefile and CSV against `ogrinfo -so -al`, and `vec_filter`, `vec_schema`, `vec_clip`, `--crs` and `--bbox` against `ogr2ogr -where`, `-select`, `-sql`, `-t_srs`, `-clipsrc` and `-clipdst` |
| `flatgeobuf.sh` | the `flatgeobuf` source, `.fgb` output and `geoplumb info` on a `.fgb` against `ogr2ogr -f FlatGeobuf`, `gdal_contour -f FlatGeobuf`, OGR's read with and without a spatial filter, and `ogrinfo -so -al` |
| `filegdb.sh` | the `filegdb` source and `geoplumb info` on file geodatabases ogr2ogr, gdal_contour and ogr write: natural earth countries with deleted rows, their centroids, 1:10m provinces with a deleted 1024 row block, a utm layer, contour lines, layers of every field type gdal writes in plain, arcgis pro 3.2, utf-16 and 6 byte offset layouts, and points at object ids that leave whole blocks out, against ogr's read of every feature, field and geometry |
| `compound-crs.sh` | `geoplumb info` and `geoplumb run` on a GeoPackage and a FlatGeobuf in EPSG:5498 and a layer `crs` of `EPSG:4326+5773` against ogrinfo and `ogr2ogr -t_srs` with the vertical part stripped, and the refusal of a raster output to a compound `--crs` |
| `deprecated-crs.sh` | `geoplumb info` on a GeoPackage whose srs is EPSG:3785 against ogrinfo, and `geoplumb run` with `--crs EPSG:3785` and `--crs EPSG:4172` against `ogr2ogr -t_srs` with the code `osr.ImportFromEPSG` gives |
| `esrijson.sh` | the `esrijson` source and `geoplumb info` on Esri JSON files written from Natural Earth, with every Esri field type, holes, self-touching rings, paths with Z and M, points, multipoints, no declared geometry type, `fieldAliases`, no field list, deprecated wkids and an ESRI WKT, and on two saved ArcGIS Server responses, against OGR's ESRIJSON driver and `ogrinfo -so -al -json`, and paging through a local query endpoint and the live sample server against `ogr2ogr` |
| `mapinfo.sh` | the `mapinfo` source and `geoplumb info` on GDAL's mitab test files and on TAB and MIF files ogr2ogr writes from Natural Earth, against OGR's MapInfo File driver, `ogrinfo -so -al -json` and `ogr2ogr -t_srs EPSG:4326` |
| `sqlite.sh` | the `sqlite` source and `geoplumb info` on SQLite databases OGR writes, OGR-style with WKB and WKT, SpatiaLite plain and compressed, STRICT and with a deflated column, a SpatiaLite view, and databases written by hand with mixed storage classes, JSON list columns, sniffed geometry formats, FGF, two geometry columns, no `geometry_columns` and a `BLOB_` geometry column, against OGR's SQLite driver and `ogrinfo -so -al -json` |
| `kml.sh` | the `kml` source on a KML, a KMZ and nested folders, `.kml` output and `geoplumb info` on a `.kml` against `ogr2ogr -f KML`, OGR's LIBKML and KML drivers, and `ogrinfo -so -al` |
| `osm.sh` | the `osm` source's five layers and `geoplumb info` on Geofabrik's Liechtenstein `.osm.pbf` against `ogr2ogr` and `ogrinfo -so -al` with GDAL's default `osmconf.ini`, every feature, field and geometry |
| `vector-tiles.sh` | the `mvt`, `mbtiles` and `pmtiles` sources and `geoplumb info` on tilesets `ogr2ogr -f MVT`, `MBTiles` and `PMTiles` and tippecanoe write, and an MVT directory without metadata, against OGR's MVT, MBTiles and PMTiles drivers and `ogrinfo -so -al` |
| `gpx-gml.sh` | the `gpx` and `gml` sources and `geoplumb info` on GPX and GML files against OGR's GPX and GML drivers and `ogrinfo -so -al -json`: topografix's fells loop, an OpenStreetMap trace, GDAL's GPX test file, 23 GML files from GDAL's tests and seven saved WFS GetFeature responses from MapServer, GeoServer, PDOK and NRW |
| `netcdf4.sh` | the `netcdf` source on NetCDF-4 and plain HDF5 files, local and over HTTP, against `gdal_translate NETCDF:"file":var -unscale` |
| `grib.sh` | the `grib` source on HRRR, HRRR Alaska, GFS, ECMWF IFS and MRMS fields and on GDAL's GRIB rewrites in simple, complex, IEEE and JPEG 2000 packing against `gdal_translate -b <message>`, and the refusal of the GFS Gaussian grid |
| `raster-formats.sh` | the `aaigrid`, `xyz`, `envi`, `hfa`, `srtmhgt` and `ehdr` sources and `geoplumb info` on files `gdal_translate -of AAIGrid`, `XYZ`, `ENVI`, `HFA`, `SRTMHGT` and `EHdr` writes from the DEM and WorldCover, an XYZ with missing points, BIL and BIP ENVI, run-length compressed HFA, a zipped SRTM tile, a byte SRTM tile and EHdr rewritten big-endian BSQ and BIP, against GDAL's read of every cell |
| `geoparquet.sh` | `geoplumb info` on GeoParquet against `ogrinfo -so -al`, the `geoparquet` source against OGR's read, `.parquet` output against OGR's read of the source, and a windowed read over HTTP against `ogr2ogr -spat`, with the row groups it fetches |
| `postgis.sh` | the `postgis` source on tables and an SQL query against `ogr2ogr` from `PG:`, a windowed read against `ogr2ogr -spat` with the scans Postgres counts, the `postgis_raster` source against `gdal_translate PG:"... mode=2"` on 256 pixel tiles with nodata and missing tiles, and `geoplumb info PG:` against `ogrinfo -so -al`, in a podman container |
| `cloud-storage.sh` | the `cog`, `zarr`, `netcdf`, `flatgeobuf` and `geoparquet` sources on `s3://` urls of a private bucket in a versitygw container against GDAL's `/vsis3/` read, the refusals without credentials, with wrong ones and unsigned, and the public Copernicus GLO-30 bucket read with `AWS_NO_SIGN_REQUEST=YES`, in a podman container |
| `tile-sources.sh` | the `xyz_tiles`, `wmts` and `wms` sources against GDAL's WMS and WMTS drivers reading the same local tile, WMTS and WMS server, every cell and the urls each fetched |
| `confusion-matrix.sh` | `geoplumb accuracy` against Orfeo ToolBox 10.0.0's `ComputeConfusionMatrix` on a WorldCover window in EPSG:4326 and UTM 32N with random triangles and points as GeoJSON and a shapefile: every cell of the matrix and every measure |
| `pansharpen.sh` | a `pansharpen` fan-in against Orfeo ToolBox 10.0.0's `BundleToPerfectSensor` and `Pansharpening` with method `rcs` on ESA's Pleiades Neo and SPOT 6 products orthorectified by gdalwarp: aligned and shifted grids, a multispectral image ending inside the panchromatic one, and a scene edge with nodata |
| `pca.sh` | `pca` against OTB 10.0.0's `DimensionalityReduction -method pca` on crops of a Pleiades Neo and a SPOT 6 product, with every component and with two, and with nodata: eigenvalues, and every cell of each component up to one sign per band |
| `kmeans.sh` | `kmeans` against OTB 10.0.0's `KMeansClassification` on the same two products: OTB started from geoplumb's centroids has to stay on them and give every pixel the same id, and geoplumb's sum of squared distances is compared with five OTB runs from random pixels |
| `sentinel2-median.sh` | `examples/sentinel2-median.toml` against the closest GDAL 3.12 pipeline, output and wall clock |
| `bench.sh` | wall clock and peak memory of hillshade, warp, contours and COG export against GDAL, median of three runs, as a markdown table |

`color-relief.sh` needs a geoplumb with the `color_relief` op, `vector-io.sh` one with shapefile, CSV and `.gpkg` support, `vector-convert.sh` one whose `vec_filter` takes `where`, `geoparquet.sh` one built with the default `geoparquet` feature and GDAL's Parquet driver, `jp2.sh` one built with `--features jp2`, see the Build section of the reference, and `grid.sh` one with the `grid` op and uv, which installs scipy for qhull into a venv beside GDAL's python bindings. `postgis.sh` needs podman, which pulls `docker.io/postgis/postgis:18-3.7`, and GDAL's PostgreSQL and PostGISRaster drivers. On a build without them the run fails at the layer file. `kml.sh` needs GDAL's LIBKML driver and prints `INCONCLUSIVE` without it. The seven WFS GetFeature responses `gpx-gml.sh` reads come from MapServer's demo server, GeoServer at the Deutscher Wetterdienst, PDOK and NRW, at the URLs `wfs_responses` in `inputs.sh` lists. `fetch.sh` removes the `timeStamp` attribute each server sets to the time it answered before it checks the sha256, and `gpx-gml.sh` checks the same hashes before it runs. `vector-tiles.sh` needs tippecanoe and GDAL's MVT, MBTiles and PMTiles drivers.
