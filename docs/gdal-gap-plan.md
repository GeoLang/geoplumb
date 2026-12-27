# What geoplumb is missing against GDAL, and how to add it

A checked box is built and in `DESIGN.md`, an unchecked one is not. The engine design
(pull graph, kinded caps, resolution ladder, coalescing cache, disk tier,
invalidation, time as a pull parameter, async range reads) is finished and
described in `DESIGN.md`. What follows is the gap between that engine and a
raster and vector stack that needs no GDAL, ordered by coverage gained per
day of work. Estimates are from the design doc and the trait signatures, not
from a full read of every file, so take them as order of magnitude.

Where GDAL still is today, across the org:

- `geolang` (Python): `rasterio` and `pyogrio` for layer reads and
  `read_info`, the QGIS `gdal` provider under `run_qgis_algorithm`. `GDAL_SKIP`
  removes `VRT`, `OGR_VRT` and `GDALG` at import so an uploaded document
  cannot name a local file.
- `verne-gdb`: none. It reads and writes through geoplumb, and its tests
  build their geodatabases with GDAL's python bindings.
- geoplumb: none. A format with no native reader in geoplumb is not read.

Pure-Rust coverage today: terrano reads COGs compressed with deflate or LZW or
uncompressed and writes deflate or uncompressed ones (horizontal and floating-point predictors, u8 through f64, multi-band pixel
interleaved), GRIB2 simple packing, NetCDF classic and 64-bit offset. geodukt
reads and writes GeoJSON, GeoPackage, Shapefile and CSV. projicio covers 5935
EPSG codes with Helmert and NTv2 grid shifts. nubis reads LAS and has an
octree.

## 1. A feature-gated `gdal` raster source

Deleted, with the `OgrSrc` it planned. geoplumb has no `gdal` source and no
`gdal` feature.

## 2. `RangeRead` by shared reference

One to two days, most of it in terrano. `CogSrc` serializes every range read
on its file behind a mutex because `RangeRead::read_range` and
`CogReader::read_window` take `&mut self`. `RemoteRange` is already
multiplexed internally, so the mutex is only the trait signature.

- [x] terrano: `RangeRead::read_range` and `read_ranges` take `&self`. The
      `std::fs::File` impl uses `read_exact_at` on unix and `seek_read` on
      windows instead of seek plus read. The `&[u8]` impl is unchanged. The
      test `RecordingReader` counts through a `Cell`.
- [x] terrano: `CogReader::open` keeps `&mut` on its own `source` only during
      open. `read_window` and `read_window_bands` take `&self`. `levels` and
      `meta` are read-only already.
- [x] geoplumb: `CogSrc` drops the `Arc<Mutex<_>>`, concurrent chunks of one
      pull read concurrently. `RemoteRange` drops its `&mut`.
- [x] A test that pulls two chunks of one COG from two tasks and asserts the
      range reads interleave (the recording reader logs order).

This is a breaking change to terrano's public trait, so it lands as a
terrano release (0.3.0) and a geoplumb bump together. tiletopia's cog route
is adapted in its own commit and takes the change at its next lock bump.

## 3. Windowed point source

- [x] Plain LAS tile index. At open, point indices are binned by tile of
      the base grid into a `HashMap<(i64, i64), Vec<usize>>`, and a tile read
      scans the bins its bbox touches instead of the whole cloud. The cloud
      stays resident.
- [x] COPC. `CopcSrc` reads the octree hierarchy at open and fetches only
      the nodes a window at a ladder level touches, through `copc-reader`
      0.10 over a local file or geoplumb's `RemoteRange`, so a remote COPC over
      HTTP works. The COPC level maps onto the ladder level directly, which
      replaces the per-level voxel thinning for this source. copc-reader
      merges chunk fetches less than 64 KiB apart, so a tile of a small
      file reads most of it. The crs comes from the layer, or else from the
      file's WKT CRS record through copc-reader's `wkt_crs`, which the
      GeoLang fork of copc-rust adds.

## 4. Windowed vector source

Two to three days. `VecSrc` holds the collection resident with an in-memory
rtree over envelopes. A GeoPackage carries its own rtree in SQLite.

- [x] `GpkgSrc` over rusqlite, opening the file read-only and reading a
      tile as one query against the layer's `rtree_<table>_<geom>` virtual
      table, decoding only those rows. The WKB and GeoPackage-binary
      decoder that geodukt-io carried moved to topoi-core as `wkb`, and
      geodukt-io calls it, so the two cannot drift. `ptolemy-geopackage`
      was not used: its `DataStore` is async over ptolemy-core's geo-types
      features, which would need a geometry conversion and pull ptolemy-core
      in for one query. Resident memory is a pool of open connections.
- [x] Simplification per ladder level is unchanged, it already happens per
      tile read.
- [x] A fixture of a few thousand features and an assertion on the row
      count read per tile, plus a whole-window pull compared fragment for
      fragment against `VecSrc` over the same features.

## 5. Small items

- [x] STAC assets within an item read in parallel, each asset read under
      the same 64-in-flight cap item reads used, bands joined in asset order.
- [x] Disk cache across processes, one to two days. The spill store is a
      fresh directory per engine because nothing identifies the graph. Add
      an element identity hash: each element contributes a stable
      description (`CogSrc` the file path and its IFD byte length, `StacSrc`
      the api, collection, assets and composite, each transform its
      parameters) and the engine hashes those with the fixated caps. The
      store directory is named by the hash, a matching directory on open is
      reused, a mismatch is a new directory. Element identity goes on the
      `Source`, `Transform` and `Fanin` traits as a required method so a new
      element cannot forget it.

## 6. Memory domains and the GPU tensor path

The solver is kind-blind, so the caps change is small. The cost is in the
chunk type, the cache and the runtime. A 3x3 convolve alone does not pay
for the upload and download around it, the path pays when a tensor stays
on the device for something heavier, so the convolve here is the proof
that the solver splices uploads correctly, not a speedup. Decisions:
inference stays a separate decision (DESIGN.md puts it outside this repo,
panoptes holds the ONNX code); one `wgpu` device per graph, handed in by
the driver through `Graph::with_gpu`, never a process-wide device; the
ubuntu CI leg installs lavapipe so the shader path runs on every push;
two slices, batching alone in the second, recorded per `GpuContext` with no
engine change.

Slice 1, the domain:

- [x] `TensorPattern` gains a `domain: SetField<Domain>` with `System` and
      `Wgpu`, defaulting to `OneOf([System])`. Raster, point and vector
      patterns stay system-only. This is glass2glass's memory-domain idea,
      narrowed to the one kind that has a GPU consumer.
- [x] `TensorChunk::data` becomes an enum: `System(Vec<f32>)` or
      `Wgpu(wgpu::Buffer)` with its context. `Chunk` stays an enum over kinds.
- [x] Two adapters, `Upload` and `Download`, registered by
      `Graph::with_gpu` the way the reproject adapter is, so a `System`
      producer wired into a `Wgpu` consumer gets an upload inserted by the
      solver and a mismatch never reaches `compute`.
- [x] A `WgpuConvolve` transform: the 3x3 kernel as a compute shader over
      the chunk, halo handled by `plan` as today. `TensorConv` on the CPU
      stays as the `System` element.
- [x] Cache rules: a `Wgpu` chunk counts against the context's own GPU byte
      budget, never spills, and is dropped on eviction. `Entry::Ready`
      carries which budget it is in.
- [x] `geoplumb` gains a `wgpu` feature. The server builds without it. The
      gpu tests skip without an adapter unless `GEOPLUMB_REQUIRE_GPU` is
      set, which the ubuntu CI leg sets after installing lavapipe.

Slice 2, batching:

- [x] Dispatches are recorded into one open command encoder per
      `GpuContext` and submitted only when a download needs the results or
      sixty-four dispatches are pending, so a pull's chunks share a
      submission whichever node they belong to. The engine stays out of
      it, which is where the GPU wins over per-chunk submit.

An inference element (ONNX through `ort`, following g2g-ml's element) is
another one to two weeks on top. `DESIGN.md` currently puts inference
outside this repo, so that is a decision before it is a task.

## 7. The long horizon: can GDAL go to nothing

The question splits by who brings the file.

For the stack's own paths, yes, in two to three years at one or two
engineers, each format users bring getting a pure-Rust reader, most used
first. What that porting list looks like today, by what the org already
touches:

- COG tile compressions beyond deflate, LZW, ZSTD, JPEG and WebP: LERC has a
  C binding crate and no pure-Rust decoder that I know of.
- NetCDF-4 and HDF5, the largest raster gap. The `netcdf` source reads
  them in pure Rust through netcdf-reader and hdf5-reader 0.13 (10.20),
  with zstd chunks through `ruzstd` and bzip2 chunks through `bzip2-rs`
  (13.2). HDF5 blosc chunks stay on GDAL. `ZarrSrc` over `zarrs` is built
  (8.8), with zstd through `ruzstd` and blosc through `blusc` (13.2).
- GRIB2 complex and JPEG 2000 packing, built in 13.2.
- FileGDB, the one verne needs. OpenFileGDB is a documented
  reverse-engineered format and GDAL's driver is the reference. A Rust reader
  for tables, geometry and the catalogue XML is two to four months, and it
  lets Verne handle FileGDB without its GDAL feature.
- Vector long tail: FlatGeobuf (`flatgeobuf` crate exists), GeoParquet
  (no ptolemy crate depends on `parquet` or `arrow`), KML (verne has it), GML and WFS (XML, two weeks),
  DXF (`dxf` crate), MapInfo TAB (no crate, a month).

GeoPlumb and Panoptes can be built with GDAL layer sources. GeoPlumb reads
Zarr v2 and v3 directly and runs ONNX inference through its optional ONNX or
CUDA paths. Panoptes also runs ONNX inference and can pull GeoPlumb layers.
TileTopia uses the shared COG reader for window reads and GeoPlumb
for analysis tiles.

- Coordinate transforms: Projicio handles EPSG codes, Helmert, NTv2,
  geoid and vertical grids, and time-dependent transforms. Register grids
  locally before use.
- The QGIS `gdal` provider in `geolang`'s `run_qgis_algorithm`. This is not a
  format, it is every gdal processing algorithm a user can name. It goes
  away only when the geodukt and geoplumb operator sets cover what users
  ask for, which `viewtopia/DESIGN_TODO.md` already says to grow by demand.

For a public user who brings any file GDAL opens, no. MrSID and ECW are
proprietary SDKs and never pure Rust by license. JPEG 2000 through Kakadu
is the same. The remaining hundred-plus GDAL drivers have no users in this
stack, and matching GDAL's behaviour where it is under-specified (nodata
and mask semantics, color tables, PAM sidecars, metadata domains, warp
kernel edge handling) is open-ended work that only differential testing
against GDAL would bound. The honest end state is the one the owner
decision already names: pure Rust for every format that has a user, GDAL
behind a feature for the rest, and the feature off in every default build.

## 8. Output, correctness and algorithm gaps

Sections 1 to 6 are about reading. These are about what comes out, checked
2026-11-26 against every repo in the org. Where another repo already does the
job, geoplumb takes it over and that repo calls geoplumb, so there is one
code path (owner decision 2026-11-26).

Waves run in parallel worktrees under `/home/aaron/src/GeoLang/.worktrees/`,
each with its own `CARGO_TARGET_DIR`. Agents write code and run `cargo fmt`
only. A scripted gate builds and tests each settled tree, and a box is ticked
only after a proof script passes on real input, recorded in
`/home/aaron/tmp/geolang-fix/proof-ledger.tsv`.

### Wave 1

- [x] 8.0 terrano-core lock bump, 357778f to 62842f8. The locked `CogReader`
      reads a GDAL-written overview's pixel width as a denormal (about
      4e-321 on ESA WorldCover), so `select_level` never picks an overview
      and a z6 tile reads the full-resolution level: geoplumb-server went
      past 4 GB and was killed. terrano master reads the widths right and
      tiletopia already locks it. The bump also brings `write_cog_tiles`
      for 8.4. Lands alone, before the wave 1 merges, together with the
      `needless_range_loop` fix in `TensorConv::compute` that Rust 1.100
      clippy (stable since 2026-11-09) flags, which fails master's next CI
      run otherwise. Both sit in the `geoplumb-baseline` worktree.
- [x] 8.1 Categorical rasters. Every resampling path is bilinear or block
      average, so land cover, `reclassify` and `rasterize` output blend class
      codes at coarse levels and across a reprojection. Raster caps gain a
      `value_kind` field, `Continuous` or `Categorical`, negotiated like dtype
      and covered by a new `FieldMask` bit. Sources declare it, `cog`, `gdal`
      and `stac` taking `value_kind = "categorical"` in a layer file.
      `reclassify` and `rasterize` pin `Categorical` on their output, the
      terrain, focal, bandmath, unary, convolve and idw elements pin
      `Continuous`, everything else passes it through. Categorical data
      decimates by mode (ties to the smaller code) and warps and resamples by
      nearest neighbour, in `RasterSrc`, `cog::decimate` (`CogSrc`),
      `warp_to_grid` (`Reproject`, cross-crs `StacSrc` items),
      `resample_to_grid`, `Mosaic` and `Combine`. Continuous output stays
      byte-identical. Proof: an ESA WorldCover COG served categorical, every
      tile value at z6 to z12 and in EPSG:4326 and 3857 a WorldCover class
      code or nodata.
- [x] 8.2 One MVT encoder. `fenestra-core/src/mvt.rs` holds the org's only
      MVT encoder. Its format-only part (`MvtFeature`, `MvtGeometry`,
      `MvtValue`, `MvtLayer`, `encode_tile`) moves to `jung-mvt` beside the
      decoder, fenestra calls it there, and the GeoJSON conversions stay in
      fenestra. Proof: fenestra's tile route output byte-identical before and
      after, and a jung-mvt round trip test.
- [x] 8.3 NetCDF and GRIB2 sources. terrano reads NetCDF classic and 64-bit
      offset and simple-packed GRIB2, and no repo calls either reader. A
      `NetcdfSrc` (one variable, georeferenced from its lat/lon or x/y
      coordinate variables, a time dimension resolved per pull time) and a
      `GribSrc` (one message, regular lat/lon grid template), both layer
      file source kinds. Proof: a public NOAA or Copernicus file served as
      tiles whose values match the reader's own decode at sampled pixels.
      terrano's readers fail on real files (GRIB2 section 3 read three
      octets off, sign-magnitude integers read as two's complement, no
      bitmap or multi-field messages; NetCDF record variables and 1-D
      coordinate variables unreadable, NC_BYTE unsigned), so they are fixed
      in terrano (worktree `terrano-grib-netcdf`) and geoplumb holds no
      format parsing. Real data: NOAA OISST v2.1 NetCDF classic from
      CoastWatch ERDDAP, JMA GSM GRIB2 (simple packing, 103 fields).

- [x] 8.1b Value kind per band. Raster caps carry `value_kinds`, one kind
      per band, and a `stac` source declares kinds per asset
      (`value_kind = { scl = "categorical" }`), so SCL quality codes resample
      by mode and nearest while reflectance averages. Chunks carry no kind,
      every resampling site reads the negotiated caps. Proof: Sentinel-2 L2A
      `nir08` with `scl` from Earth Search at z7 to z12 holds only SCL codes
      where a continuous control blends 348,982 pixels, and the categorical
      mask keeps 28,332 clear pixels the control drops.

### Wave 2

- [x] 8.4 Export. tiletopia's `/api/v1/analysis/export/{op}` pulls three
      fixed ops whole into memory as a web mercator COG under a 4096x4096
      cap. geoplumb gets `export::write_cog`: a grid in the node's own crs,
      streamed through terrano's `write_cog_tiles` one tile at a time, the
      overviews pulled from the engine at coarser resolutions rather than
      averaged, resampling per `value_kind`. `geoplumb-server` gets
      `GET /export/{layer}?bbox&crs&resolution&t`, bbox in the target crs as
      gdalwarp's `-te`, building an engine for the layer ending in that crs.
      tiletopia's export route then calls `export::write_cog` and its own
      grid and encode code is deleted, which is still open. The grid is
      sized as gdalwarp sizes `-te` with `-tr`. Proof: ESA WorldCover exported
      in EPSG:32632 at 20 m passes `validate_cloud_optimized_geotiff.py
      --full-check`, holds only class codes at every level where a
      continuous control blends 233597 pixels, and agrees with `gdalwarp -r
      near` on 99.39% of base pixels.
- [x] 8.5 Vector layers. A layer whose chain ends in vector features is
      served as `/tiles/{layer}/{z}/{x}/{y}.mvt` through jung-mvt, with the
      `rasterize` requirement on `geojson` and `gpkg` dropped for it.
      `Reproject` and `VecReproject` are one element over a new
      `Constraint::AnyOf`, and vector features from a geographic crs are
      clipped to web mercator's latitude band before projecting. Arrays and
      objects go out as JSON text, nulls are left out. Proof: `ogrinfo` reads
      served Natural Earth tiles at z0, z2 and z5, every required country is
      present, a `vec_filter` lets only its continent through, `mvt_id` is the
      source index and every polygon winds exterior positive, holes negative.
- [x] 8.6 Raster to vector elements. `Contours` and `Polygonize` over
      terrano's kernels as cross-kind transforms, seam-consistent across
      tiles, servable through 8.5. `Viewshed` as a transform whose plan is
      the observer's radius, not the output window. terrano's `contours`
      builds levels by repeated addition from the window minimum and places
      crossings as `col + t`, so adjacent tiles round differently, and its
      saddle choice looks inverted. Fixed in terrano a4cc373 (levels from
      `base + k * interval`, vertices as cell plus fraction, saddles paired
      as `gdal_contour` pairs them) rather than padded around in geoplumb,
      since tiletopia calls it too. All three elements and their layer ops
      are in geoplumb. `Contours` is proven: over 900 x 900 pixels of
      Copernicus GLO-30 pulled in 256 px chunks, every 100 m level has
      `gdal_contour`'s length, and no line ends inside the window.
      `Polygonize` is proven: over 1024 x 1024 pixels of ESA WorldCover
      pulled in 256 px chunks and dissolved, every class has gdal
      Polygonize's polygon count, hole count and area, no invalid polygon,
      and a symmetric difference under 1e-5 cells. That needed terrano's
      pinch turn fixed (7ed5e85), topoi's union made OGC-valid on an i64
      grid (4d791e9), whose hole binding i_overlay 9.2.1 fixed upstream
      (iOverlay#104, topoi 2654af7),
      and `dissolve` unioning each id in one call. `Viewshed` is proven: a
      10 km disc on Copernicus GLO-30 warped to UTM 32N at 30 m, exported
      through `/export`, equals its four quadrant exports bit for bit and
      agrees with `gdal_viewshed -cc 0` on 99.4% of the cells inside the
      disc, the rest split both ways between the two line of sight
      methods. A tile wholly outside the disc answers nodata without
      reading the DEM.

### Wave 3

- [x] 8.7 Global operations. Flow accumulation, watershed and stream order
      depend on a whole upstream basin, so no fixed halo works. A region
      transform computes once per ladder level and pull time over a
      declared region, under a pixel cap. The four hydrology ops are proven
      against pysheds with `depressions = "fill"` (`hydrology.sh`), which is
      not the default. tiletopia's
      `/api/v1/analysis/terrain` and `/viewshed` run as geoplumb graphs
      (tiletopia 008c4c4), and Lake Thun's outlet drains 0.997 of terrano's
      area at 90 m through the route, with flow accumulation as the `peak`
      value kind.
- [x] 8.8 Zarr source over `zarrs` 0.23 (MIT or Apache-2.0, the current
      Rust Zarr crate). Built. A `zarr` layer source,
      `ZarrSrc`, reads one array of a v3 store or a v3-compatible v2 store,
      local or over HTTP, pulling only the chunks a window touches. It
      shares `NetcdfSrc`'s CF reading: coordinates from the layer or the
      array's dimension names, regular spacing, time per pull, `select` for
      other dimensions, packing and fill values, and EPSG:4326 only for
      lat/lon coordinates without a layer `crs`. Bands keep the array's
      dtype when unpacked. HTTP goes through `RemoteRange`, its retries and
      its range cache, not `zarrs_http` or `object_store`. Codecs are
      pure Rust (owner decision 2026-11-27): raw, gzip, zlib, crc32c,
      sharding, transpose, and zstd through a decode-only `ruzstd` codec.
      blosc failed naming the codec, `blusc` depending on the C zstd crate,
      and is read since 13.2. Proof: NOAA OISST
      v2.1 written by xarray as a v3 zstd float32 store and a v2 zlib int16
      store packed by 0.01, read by `geoplumb run` over a 20 by 15 degree
      window from disk and over HTTP: every cell equals the stored value,
      unpacked for v2, with nodata exactly at the fill cells, and a blosc
      store is refused naming blosc. xarray writes v2 coordinates with blosc
      by default, so a v2 store needs another compressor named for them.
- [x] 8.9 Native dtype. terrano's `TypedBand` holds each band in its file
      format, raster caps carry a dtype per band, and `CogSrc` and `StacSrc`
      serve the file's own format through export and `.tif`
      tiles, palette included. Proven on WorldCover and Copernicus GLO-30
      against `gdal_translate` and `gdalwarp` (`native-dtype.sh`).
- [x] 8.10 Colour ramps on png tiles, dogfooding `jung-core`'s `ColorRamp`,
      and CRS input beyond EPSG codes in projicio.
      Built: jung-core reads gdaldem colour files (`ColorFile`) and colours
      values with them (`ValueRamp`, beside `ColorRamp` and sharing its
      channel interpolation). A raster layer takes `ramp = "<colour file>"`
      in place of `gray`, and a layer ending in `color_relief` (9.4) serves
      RGBA PNG. Both colour through `ColorRelief::rgba`, which the 9.4 proof
      checks against gdaldem. CRS input beyond EPSG codes is track H:
      `--crs`, `/export?crs=` and every layer-file `crs` take WKT, PROJJSON
      and PROJ strings. GeoTIFF geokeys, a shapefile `.prj`, a GeoPackage
      srs, a GDAL dataset, NetCDF and Zarr CF attributes, the COPC WKT
      record and STAC `proj:` fields give a CRS without a code, and GeoTIFF
      and GeoPackage export write one. Proofs custom-crs.sh and
      custom-crs-sources.sh compare against GDAL.

## 9. Routine use: what makes a user pick geoplumb over GDAL

Routine GDAL work is a one-line command on a file: `gdalwarp`,
`gdal_translate`, `gdaldem`, `gdal_calc`, `ogr2ogr`. GDAL 3.11 added
`gdal raster pipeline` and 3.12 added `gdal pipeline`, which chain steps into a
graph from the shell. geoplumb runs from a layer file, served by
`geoplumb-server` or written to disk by the `geoplumb` command, from the Rust
library and from four examples. The items are in
the order a first-time user meets them. 9.1 to 9.3 come first: a command
that opens the user's file and writes it back in its own dtype.

- [x] 9.1 A `geoplumb` command that reads the layer TOML `geoplumb-server`
      reads (`config::Config`) and writes to disk instead of serving.
      `geoplumb run <layers.toml> <layer> --bbox --crs --resolution [--t] -o
      out.tif` writes a COG through `export::write_cog`. A vector layer writes
      `-o out.geojson` or `out.gpkg`. `geoplumb pyramid`
      writes what the `pyramid` example writes. `geoplumb info <file>` prints
      size, bands, dtype, CRS, geotransform, overviews, nodata and compression,
      in place of `gdalinfo`. The server's four-minute timeout and export pixel
      cap protect a shared process and do not apply on the command line.
      Built: the binary in `geoplumb-server`, jobs always through a TOML
      file, `run` to `.tif`, `.geojson` (EPSG:4326 only) and `.gpkg` (any
      EPSG crs, written by `elements::write_geopackage`), `info`, and
      `pyramid`, which writes a layer's xyz tiles as a z/x/y directory of
      the bytes `/tiles` serves.
      Proof: on a GDAL LZW COG of Copernicus GLO-30, `info` matches
      `gdalinfo` and `run` to UTM 32N at 30 m matches
      `gdalwarp -r bilinear -et 0` within 0.65 mm on every pixel. `run` to
      `.gpkg` from Natural Earth 1:110m countries as a shapefile in WGS84,
      the same reprojected to UTM 32N, and a csv of one point per country:
      GDAL's `validate_gpkg.py` reports nothing, OGR reads each in the
      `--crs` given, and every feature's attributes equal OGR's read with
      geometry within 5.3e-16 of its area.
- [x] 9.2 Open every GeoTIFF GDAL writes with its defaults. Built: striped
      GeoTIFF, BigTIFF and band interleave (PlanarConfiguration 2), raw, LZW,
      deflate or ZSTD with either predictor, including the floating-point
      predictor over pixel-interleaved bands, JPEG through libjpeg-turbo and
      lossless or lossy WebP, PackBits, LZMA, LERC bare or inside deflate
      or zstd, CCITT on 1 bit samples, NBITS 1 to 7 and 9 to 15,
      Float16 as f32, striped internal masks, a last strip GDAL padded to
      full height, south-up rows, no GeoKeyDirectory, and the CRS, nodata
      and GeoTransform of a local `.aux.xml`, PROFILE=BASELINE included, and
      the overviews of a local `.ovr` and mask of a local `.msk` when the
      tiff has none of its own. Refused at startup, naming the reason:
      GCP-only, RPC-only and ungeoreferenced
      files, which `geoplumb info` still opens.
      Proof: `gdal_translate` on Copernicus GLO-30 and an ESA WorldCover
      window, where `geoplumb run` over each file's own grid equals GDAL's
      read of every pixel and band, JPEG and WebP included.
      Integer samples under an internal mask with no nodata, which a
      plain `gdal_translate` of a masked RGB COG writes, are read with
      the mask. `geoplumb run` writes the mask back on the layer's grid
      or one of its levels, and a `cast` to a type with a nodata turns
      masked cells into that nodata.
      `geotiff-matrix.sh` writes 220 files with GDAL 3.13.3, and 219 pass
      or are refused as above, comparing both files' per-dataset masks.
      Equal Earth and Mollweide outputs of `gdalwarp -t_srs` are written
      as GDAL writes them, Equal Earth with its CRS in an `.aux.xml`.
      A compound CRS in the geokeys reads as its horizontal part,
      compared with GDAL's CRS stripped of its vertical part.
      Left by demand, with creation options: 12 bit JPEG. A CRS given as
      WKT or PROJ JSON is 8.10. Vector: the `shapefile` and `csv` layer
      sources are built, read by geoplumb itself, dBase text in the
      encoding GDAL picks. Proof: the 9.1 `.gpkg` inputs, read as
      shapefile and csv, equal OGR's read. A `.prj` matching no EPSG code
      reads as a CRS without a code. FlatGeobuf and GeoParquet are left
      (section 7).
- [x] 9.3 Native dtype on output, which is 8.9. A byte raster exports as
      Byte, where it used to come back as Float64.
- [x] 9.4 GDAL operators with no geoplumb element. Nothing in geoplumb or
      terrano clips a raster to a polygon as `gdalwarp -cutline` does
      (`vec_clip` clips features only), fills nodata (`gdal_fillnodata`),
      sieves (`gdal_sieve`), computes proximity (`gdal_proximity`), colours
      by elevation (`gdaldem color-relief`, part of 8.10), computes TRI, TPI or
      roughness (`gdaldem`), or resamples cubic or lanczos (`gdalwarp -r`).
      Cutline clip and colour relief first, the rest by demand.
      Built: the cutline clip, `ClipRaster` and the `clip_raster` layer op
      with `cutline` naming a polygon layer of the same file, pixel centre
      rule, holes cut out, every band masked in its own dtype, `nodata` for
      an integer band without one. Proof: on Copernicus GLO-30 and an ESA
      WorldCover window, each clipped by a polygon with a hole, `geoplumb
      run` equals `gdalwarp -cutline` in every cell. On the Copernicus tile
      warped to UTM 32N with the cutline in WGS84, 231 of 9.9 million cells
      are kept by one tool only, each within one pixel of the boundary.
      Built: `ColorRelief`, `gdaldem color-relief -alpha` over jung-core's
      `ValueRamp`, with `-exact_color_entry` and `-nearest_color_entry` as
      `selection`, and percent stops against an explicit `range`. Layer op
      `color_relief`. Proof: on Copernicus GLO-30 with absolute stops, the
      same stops nearest and percent stops over the band's exact range, and
      on an ESA WorldCover window with one exact colour per class, all four
      bands equal `gdaldem color-relief -alpha` in every cell. Cutline clip
      and colour relief are done, the rest of 9.4 is by demand.
- [x] 9.5 A parity table users can read and rerun. The measured agreement
      with GDAL is in 8.4 and 8.6 of this file, and the proof scripts that
      produced it are outside the repo. Move them into `geoplumb/proofs/`
      with the steps that fetch their public inputs, and publish
      `docs/gdal-parity.md`: one row per operator with the GDAL command it was
      compared to, the input, the measure and the result.
      Built: `proofs/` holds one script per operator family against the
      binary in `GEOPLUMB_BIN`, and `proofs/fetch.sh` downloads the three
      public inputs into `GEOPLUMB_PROOF_DATA` and checks their sha256.
      `docs/gdal-parity.md` holds the results of one run of every script
      through `geoplumb run` on GDAL 3.12.4, all passing except the warp in
      `cli.sh`, which passes against gdalwarp 3.13.3 (max 0.67 mm) and
      differs from gdalwarp 3.12.4 by a median of 11 cm with the same PROJ
      9.8.1. The hydrology proofs compare against pysheds, not GDAL, and stay
      out.
- [x] 9.6 A benchmark against GDAL. None exists. A bench script timing wall
      clock and peak memory for hillshade, warp, contours and export on the
      proof inputs, geoplumb against the GDAL command from 9.5.
      Built: `proofs/bench.sh` runs each pair three times under
      `/usr/bin/time -v` over the Copernicus tile and prints the medians as
      a markdown table. The numbers are in `docs/gdal-parity.md`: geoplumb
      is slower on hillshade, warp and COG export and faster on contours,
      at higher peak memory.
- [x] 9.7 The case GDAL handles worst, as the first example in the docs: a
      cloud-free Sentinel-2 median over a bbox written as a COG by one
      `geoplumb run` over a `stac` layer with a `mask` over SCL and the
      `median` composite, pulled window by window without downloading whole
      scenes. Before claiming the advantage, write the same job with GDAL
      3.12 (the STACIT driver and whatever median it offers) and put both
      side by side.
      Built: `examples/sentinel2-median.toml`, a README section, and
      `proofs/sentinel2-median.sh`, which times one `geoplumb run` against a
      GDAL 3.12 pipeline and compares the two outputs. STACIT mosaics a
      search with the newest item on top and has no per-item mask or median,
      so the GDAL side lists items from the STAC API itself, then runs
      `gdalwarp` and `gdal raster calc` per item and band and
      `gdal raster mosaic --pixel-function median` per band. Over 19 items
      the two outputs are equal in every cell of all three bands, and
      `geoplumb run` takes 31.5 s against GDAL's 93.2 s.

geoplumb is AGPL and GDAL is MIT. That does not matter for command line use,
it does for anyone linking the crate. It is a licence decision, not a task.

## 10. Half of routine GDAL use

The target is half of what people run GDAL for, counted as the programs and
formats below, not as GDAL's 240 or so drivers. A box is ticked when a script
in `proofs/` compares geoplumb's result with the GDAL command on its line and
the result is a row in `docs/gdal-parity.md`. Sizes are single-track
estimates in weeks and include the proof.

Covered with a parity row: `gdalinfo` on a raster, `gdalwarp` near and
bilinear with `-cutline`, `gdaldem hillshade`, `color-relief`, `slope` and
`aspect`, `gdal_calc`, `gdal_merge`, `gdal_grid -a invdist`,
`gdal_rasterize`, `gdal2tiles`, `gdal_contour`, `gdal_polygonize`,
`gdal_viewshed`, `gdal_translate -of COG`, the STAC median against
`gdal raster mosaic`, GeoTIFF read and written as GDAL writes it, PNG, JPEG
and WebP output, and GeoJSON, GeoPackage, shapefile and CSV I/O. Built with
no parity row: the NetCDF classic, Zarr, GRIB2 simple packing, LAS and COPC
readers.

- [x] 10.1 Parity rows for what is built: `rasterize` against
      `gdal_rasterize`, `idw` against `gdal_grid -a invdist`, `bandmath`
      against `gdal_calc`, `mosaic` against `gdal_merge`, `slope` and
      `aspect` against `gdaldem`, `geoplumb pyramid` against `gdal2tiles`.
      One week.
      Built: parity rows for `slope` and `aspect` (`proofs/slope-aspect.sh`,
      every cell equal), `bandmath` (`proofs/bandmath.sh`, every cell equal),
      `mosaic` (`proofs/mosaic.sh`, every cell equal), `idw` (`proofs/idw.sh`,
      within a relative 1e-13), `geoplumb pyramid` (`proofs/pyramid.sh`, every
      pixel equal with `-r mode`, and with `-r average` below the top zoom
      equal to the tile rebuilt from gdal2tiles' zoom above, exact halves
      either way) and `rasterize` (`proofs/rasterize.sh`, every cell equal on
      the layer's own grid for polygons, 20000 points, and lines against
      `-at`). gdal_rasterize `-at` burns a segment that rises less than 0.01
      pixel along the row of its left end, so 2 cells differ on the 1:110m
      country outlines cut into 0.01 degree segments. Off the vector source's
      grid, `run` burns at the grid's pixel size and resamples: at 0.005
      degrees the 1:10m provinces burn at 0.0156 and 21461 of 1400000 cells
      differ.
- [x] 10.2 `gdalwarp -r` cubic, cubicspline, lanczos, average, mode, min,
      max and med. One to two weeks.
- [x] 10.3 `gdaldem TRI`, `TPI` and `roughness`. Under a week.
      Built: `tri` with `riley` and `wilson`, `tpi` and `roughness` layer
      ops. Proof: `proofs/terrain-indices.sh`, 10 cases on Copernicus
      GLO-30 N46E007 with and without nodata holes, every cell bit-equal.
- [x] 10.4 `gdal_fillnodata`, `gdal_sieve` and `gdal_proximity`, the rest
      of 9.4. One to two weeks.
      Built: `fill_nodata`, `sieve` and `proximity` layer ops with a
      `region`. Proof: `proofs/raster-cleanup.sh`, 7 cases, every cell
      equal. Left: `fill_nodata` raises on integer bands and `sieve` and
      `proximity` on float bands, where GDAL rounds.
- [x] 10.5 `gdal_grid` nearest, average, invdistnn and linear. One week.
      Built: the `grid` op over `las` and `copc` sources. Proof:
      `proofs/grid.sh` on 250000 points, nearest, average and invdistnn
      equal in every cell. linear differs in 86 cells, by up to 3.2 m, all
      inside triangles qhull gives gdal_grid that are no Delaunay triangles.
      Left: a cell whose triangle's circumcircle reaches past
      `triangulation_margin_pixels` can differ from gdal_grid, and
      gdal_grid's data metrics.
- [x] 10.6 `gdal_translate` `-ot`, `-scale`, `-srcwin`, `-projwin`, `-b`,
      `-outsize` and `-a_nodata` as `geoplumb run` options. One to two
      weeks.
      Built: `run` without `--crs` and `--resolution` writes a raster layer
      on its own grid, cut by `--bbox` (widened as `-projwin`) or
      `--srcwin`, sized by `--outsize`, and `--bands`, `--dtype`,
      `--scale` and `--nodata` run in the `translate` element before any
      reprojection. Proof: `proofs/translate.sh`, every cell equal in 15
      cases. Left: fractional `-srcwin`, non-square `-outsize` pixels, GDAL's
      nearest neighbour at sizes between overviews, a nodata on float
      outputs, and per-band `-scale_n`.
- [x] 10.7 `gdallocationinfo` and `gdaltindex`. Days.
      Built: `geoplumb pixel-info` and `geoplumb tile-index` on files, as
      `info` takes them. Proof: `proofs/translate.sh`, 9 points and 4
      footprints equal. Left: `gdaltindex -t_srs` and footprints in mixed
      CRSs.
- [x] 10.8 Plain GeoTIFF output: LZW, ZSTD, predictors 2 and 3, strips, no
      overviews, as `gdal_translate -co` writes them. terrano writes deflate
      COGs only. One to two weeks.
- [x] 10.9 PNG, JPEG and WebP output, against `gdal_translate -of`. Under a
      week.
- [x] 10.10 FlatGeobuf read and write, over the `flatgeobuf` crate. One
      week.
      Built: a `flatgeobuf` layer source from a `path` or a `url`, read
      window by window through the packed Hilbert R-tree, `geoplumb run -o
      .fgb` with the spatial index, and `geoplumb info` on a `.fgb` from
      its header.
- [x] 10.11 GeoParquet read and write. One to two weeks.
      Built: a `geoparquet` source, local or over HTTP, that reads only
      the row groups whose bbox covering statistics touch a pull, `.parquet`
      output as `ogr2ogr -f Parquet` writes it, and `geoplumb info` on a
      `.parquet`, over the `parquet` crate behind the default `geoparquet`
      feature. Proof: `proofs/geoparquet.sh`. Left: native GeoArrow
      encodings, date, binary, list and struct columns, and polygon ring
      orientation on write.
- [x] 10.12 KML read and write. verne reads KML. One week.
      Built: a `kml` source over `.kml` and `.kmz`, one layer per folder as
      LIBKML splits them, `.kml` output and `geoplumb info`. Proof:
      `proofs/kml.sh`, every case equal. Left: the KMZs `ogr2ogr -f LIBKML`
      writes with a NetworkLink per layer raise instead of being followed.
- [x] 10.13 `ogrinfo`, as `geoplumb info` on a vector file. Days.
      Built: `geoplumb info` on a `.geojson`, `.gpkg`, `.shp` or `.csv`,
      field types from the values as OGR's GeoJSON driver types them.
- [x] 10.14 `ogr2ogr` `-where`, `-select`, `-t_srs`, `-clipsrc`, and `-sql`
      limited to a SELECT with WHERE on one table. Two to three weeks.
      Built: `vec_filter` takes an OGR SQL WHERE clause, parsed by
      sqlparser, and `vec_schema` a `select` list. `-sql` is the two
      together, `-t_srs` was already `--crs`, `-clipdst` with a rectangle
      `--bbox` and `-clipsrc` `vec_clip`. In a projected CRS geoplumb keeps
      its tile cut points on the projected curve, up to 0.3% of a
      country's area away from ogr2ogr's chords.
- [x] 10.15 JPEG 2000 read through excalibur. One to two weeks.
      Built: a `jp2` source reading `.jp2` and
      `.j2k` window by window through excalibur 0.1.5, u8, u16
      and i16 bands, georeferencing from the `.aux.xml`, the GeoJP2 box or
      the GMLJP2 grid in GDAL's order, nodata from the `.aux.xml`, palettes,
      and GDAL's overviews as resolution levels, and `geoplumb info` on
      both. GeoJP2 boxes open with geolang-geotiff-reader 0.1.1, which
      reads a missing SampleFormat as unsigned as TIFF 6.0 says. Proof:
      `proofs/jp2.sh`, 10 files against JP2OpenJPEG, lossless equal in
      every cell, lossy within 1 count. Left: world files, MSIG boxes, GML
      `srsName`s that point into a GML dictionary, rotated grids, image
      offsets on the reference grid, subsampled and 4:2:0 components, 1 bit
      alpha promotion, palette alpha, reads over HTTP, and chunks sized to
      the file's tiles.
- [x] 10.16 VRT read and write, and `gdalbuildvrt`. Two to three weeks.
      Built: a `vrt` source over GeoTIFFs with `SimpleSource` and
      `ComplexSource` (`NODATA`, `ScaleOffset`, `ScaleRatio`), choosing
      pixels and comparing nodata as GDAL does, `geoplumb build-vrt` with
      `-resolution highest|lowest|average`, `-te`, `-tr`, `-srcnodata`,
      `-vrtnodata` and `-separate`, and `geoplumb info` on a `.vrt`. Proof:
      `proofs/vrt.sh`, 32 comparisons equal in every cell. Left:
      `VRTDerivedRasterBand` and pixel functions, warped VRTs,
      `KernelFilteredSource`, `LUT` and `Exponent`, mask bands, the VRT's own overviews,
      colour tables, resampling other than nearest across pixel sizes,
      sources other than GeoTIFF, nested VRTs among them, `vrt://`, and
      `.vrt` as a `run` output.
- [x] 10.17 AAIGrid, XYZ, ENVI and ERDAS IMG read. Days each.
      Built: `aaigrid`, `xyz`, `envi` and `hfa` sources and `geoplumb info`
      on them, AAIGrid with ESRI WKT and Arc/Info keyword `.prj` files.
      Proof: `proofs/raster-formats.sh`, 14 files, every cell equal.
- [x] 10.18 WMS, WMTS and XYZ tile sources. One to two weeks.
      Built: an `xyz_tiles` source from a url template, a `wmts` source from a
      GetCapabilities url with RESTful and KVP tiles, and a `wms` source
      from GDAL's `WMS:` url, PNG, JPEG and WebP images, the zoom, extent,
      grid and requests as GDAL's WMS and WMTS drivers pick them. Proof:
      `proofs/tile-sources.sh`, 18 cases equal in every cell against a
      local server. Left: disk caching, auth headers and a user agent,
      WMTS dimensions, `ExtendBeyondDateLine` and GDAL's fixes for swapped
      axes, tile sizes other than 256 for `xyz_tiles`, GDAL's `WMS:` extensions
      and a bbox from the CRS's area of use, `geoplumb info` on a service,
      and gdal_translate's pick of the coarser zoom between two zooms.
- [x] 10.19 PostGIS vector and raster read. One to two weeks.
      Built: a `postgis` source over a table or an SQL query with a
      geometry column, each chunk one `&&` query, the srid's crs, the
      integer primary key or `ogc_fid` as id and properties typed as GDAL's
      PostgreSQL driver types them, a `postgis_raster` source reading a
      raster column's in-db tiles as one raster as PostGISRaster does with
      `mode=2`, and `geoplumb info PG:...`, the password from `PGPASSWORD`
      through the postgres crate 0.19. Proof: `proofs/postgis.sh`, 481
      features and 62670 values equal to ogr2ogr's, 6 raster reads equal
      in every cell, 3 infos equal. Left: TLS, `.pgpass` and the other
      libpq variables, geography columns, Z and M, curved geometries,
      queries without an `ogc_fid` column and tables without an integer
      key, GDAL's text forms of timestamps and its binary `bytea`, a
      table's extra geometry columns, empty tables in `info`, GDAL's `PG:`
      options (`tables`, `schemas`, `where`), `mode=1`, out-db bands,
      raster overviews, skewed tiles and tiles of several pixel sizes, a
      `crs` for srid 0 rasters, raster tables in `info`, overlapping tiles
      in GDAL's order, chunks small enough for the index on a world-wide
      vector table, and an identity that changes when a table's rows do.
- [x] 10.20 NetCDF-4 and HDF5 read.
      Built: the `netcdf` source reads NetCDF-4 and plain HDF5 with
      dimension scales through netcdf-reader and hdf5-reader 0.13, pure
      Rust, from a path or a `url` by range requests, and a pull reads only
      the chunks its window touches. Classic files go through the same
      reader. Proof: `proofs/netcdf4.sh`, 7 comparisons with
      `gdal_translate NETCDF:` equal in every cell on OISST, ERA5, a
      chunked stack and h5py files at superblock 0 and 3. zstd and bzip2
      chunks are read since 13.2. Left: blosc
      chunks, compound and enum variables, HDF5 datasets without
      dimension scales, 2-D lat/lon coordinates, and a default NetCDF fill
      value when a variable declares no `_FillValue`.

The total is about 21 to 32 weeks single track. Section 8 closed about ten
items in eight days with parallel worktrees, which puts this list at 6 to 10
weeks if its items run alike. 10.14 and 10.20 are the two most likely not to.

## 11. Peak memory

`proofs/bench.sh` on the 48 thread machine at 3a2fc25 has geoplumb faster
than GDAL on all four jobs and peaking higher: hillshade 518 MB against
281, warp 1022 against 684, contours 825 against 192, COG export 291
against 286. heaptrack on a 16 thread machine puts the peak in the places
below. Each saving was measured there with the change behind a switch and
the output byte-identical. The switches are in
`/home/aaron/tmp/geolang-fix/memory/exp/`. With 11.1 to 11.3 built, the
48 thread machine measures hillshade 364 MB against GDAL's 301, warp 513
against 643, contours 323 against 192 and COG export 288 against 285.

- [x] 11.1 `cli.rs` builds a contour GeoJSON as a `serde_json::Value` tree
      (425 MB) and a whole-file string (128 MB for 74 MB) before writing.
      Streaming the features to the file: contours 800 to 420 MB.
- [x] 11.2 `pull_assembled` pulls every chunk key a window covers, so a one
      pixel halo or a warp source window reads and caches whole 1024 px
      chunks of NaN past the raster's edge, 48 of hillshade's 70 reads.
      Dropping keys outside the node's extent: hillshade 475 to 255 MB and
      faster, warp 770 to 550.
- [x] 11.3 `warp_to_grid` holds the source point of every output pixel,
      24 bytes each, about 126 MB. Computing them in the resample loop:
      warp 770 to 570 MB.
- [x] 11.4 glibc keeps freed buffers in per-thread arenas, 8 per core, so
      the peak grows with the core count. The `geoplumb` binary sets
      `mallopt(M_MMAP_THRESHOLD, 1 MiB)` in `main`, for 1.5 to 4.5 times the
      minor page faults: hillshade 324 to 222 MB, warp 409 to 309, contours
      528 to 363, COG export 189 to 155.
- [x] 11.5 A pull at a transform or fanin node starts at most
      `available_parallelism` chunks at a time. On top of 11.4 and 11.6:
      contours 361 to 342 MB, a hillshade 24000 px wide 498 to 337,
      hillshade and warp unchanged.
- [x] 11.6 Hillshade and the bilinear warp read their input at its stored
      type and widen each value as it is read, and the warp writes the output
      type directly. A one band warp also computes each source point in the
      resample loop again, which 11.3 did until the coverage mask of integer
      bands brought the array of points back. On top of 11.4: hillshade 222
      to 173 MB, warp 309 to 232, contours unchanged. `resampled_bands`, the
      `--resampling` path, still widens to f64 and stores its points, and so
      does `Contours`, which needs terrano's `contours` to read f32 cells.
- [ ] 11.7 The CLI cache budget is 256 MB, more than any bench job, so
      nothing is evicted. On top of 11.4 to 11.6, 64 MB takes hillshade 171
      to 152 MB, warp 231 to 154, contours 342 to 322 and COG export 155 to
      146 in the same time. A hillshade 24000 px wide goes from 337 to 170 MB
      but from 2.0 to 2.9 s, since two rows of its 1024 px chunks no longer
      fit and are computed again. The budget also sets the hydrology and
      viewshed region cap, so the two need separating first.

11.4 to 11.7 were measured on a 20 core aarch64 machine, in a container of 4
CPUs on Debian bookworm's glibc 2.36, median of three runs, every output
byte-identical. The GDAL docker image preloads tcmalloc, where 11.4 has no
effect. 11.4 to 11.6 together, with GDAL 3.13.3 on glibc 2.43 beside them:

| job | peak MB before | peak MB after | GDAL peak MB | wall s before | wall s after |
| --- | ---: | ---: | ---: | ---: | ---: |
| hillshade | 324 | 172 | 272 | 0.50 | 0.51 |
| warp | 430 | 231 | 508 | 1.42 | 1.60 |
| contours | 515 | 343 | 203 | 2.13 | 2.10 |
| COG export | 189 | 155 | 213 | 0.67 | 0.74 |

Contours stay over GDAL's 203 MB because of the end of the run and not the
kernels. The process is at 195 MB or less while the chunks compute, then
rises to 343 MB as `Engine::pull`, `VectorChunk::crop_to` and
`VectorChunk::dissolve` each copy the whole layer beside the cached chunks.

- [ ] 11.8 Pass the features of a vector `geoplumb run` from chunk to file
      with fewer than those four copies.

## 12. The next drivers

GDAL publishes no usage counts, so the order below is a judgment of what
routine GIS work receives most often, leaving out what geoplumb reads
already or section 10 lists. A box is ticked on the terms of section 10: a
script in `proofs/` compares geoplumb's read with GDAL's on the same file
and the result is a row in `docs/gdal-parity.md`. 12.1 to 12.4 come first.

- [x] 12.1 OpenFileGDB: Esri file geodatabase (`.gdb`) vector read, the
      format GDAL reads without the Esri SDK.
- [x] 12.2 OSM: `.osm.pbf` read into GDAL's `points`, `lines`,
      `multilinestrings`, `multipolygons` and `other_relations` layers.
      Built: the `osm` source and `geoplumb info` on an `.osm.pbf`, read
      whole at startup through osmpbf 0.3.8, with the layers, fields, area
      rules and ring nesting of GDAL's default `osmconf.ini`. `.osm` XML is
      not read.
- [x] 12.3 SRTMHGT: `.hgt` elevation tiles, 1 and 3 arc-second.
- [x] 12.4 EHdr: `.bil`, `.bip` and `.bsq` with an Esri `.hdr`, next to the
      ENVI reader.
- [x] 12.5 MVT, MBTiles and PMTiles vector tile read.
      Built: `VectorTileSrc` and the `mvt`, `mbtiles` and `pmtiles` layer
      sources over the `pmtiles` crate, rusqlite and a protobuf reader of
      its own, at GDAL's default zoom, each tile's copy of a feature
      clipped to its tile and numbered with GDAL's FID, fields and types
      from `vector_layers` and tilestats. A pull decodes only the tiles
      under its window. `geoplumb info` on tilesets. Proof: 15 layers and
      19491 features of GDAL and tippecanoe tilesets equal OGR's read, and
      129 polygons keep a part GDAL's clip loses.
- [x] 12.6 GPX and GML read, GML being what a WFS source needs.
      Built: the `gpx` source reads GDAL's five GPX layers with its fields
      and extension fields, and the `gml` source one feature type of a GML
      2, 3.1 or 3.2 file or saved WFS response with fields, geometry type
      and srsName axis order as GDAL infers them without a `.gfs` or
      `.xsd`. `proofs/gpx-gml.sh` compares 40 layers and 33 `info` runs
      with GDAL 3.13.3.
- [x] 12.7 DXF read.
      Built: the `dxf` source and `geoplumb info` on text and binary `.dxf`,
      read whole at startup with GDAL's `entities` fields, blocks inserted,
      arcs and splines with GDAL's vertices. Entity kinds GDAL skips by
      default, ASM solids among them, are skipped and counted.
      `proofs/dxf.sh` passes 52 infos, 52 reads, 5 refusals and 19
      differences.
- [x] 12.8 MapInfo TAB and MIF read.
      Built: the `mapinfo` source and `geoplumb info` on native `.tab` and on
      `.mif`, read whole at startup, every object type, field type and charset
      GDAL reads, and GDAL's CoordSys to CRS through generated tables.
      `proofs/mapinfo.sh` passes 31 infos, 24 reads and 12 reprojections.
- [x] 12.9 SQLite/SpatiaLite and ESRIJSON read, the latter being an ArcGIS
      FeatureServer's response.
      Built: the `esrijson` source from a file or a query url paged as GDAL
      pages it, fields guessed for a response that names none, deprecated
      wkids read as their one replacement from proj.db's `deprecation`
      table, and `geoplumb info` on both, rings nested by one port of GDAL
      3.13's organizePolygons that the `osm` and `filegdb` sources share,
      self-touching rings split as GEOS splits them. The `sqlite` source
      and `geoplumb info` on OGR-style, SpatiaLite and plain databases, with
      SpatiaLite blobs, compressed ones included, WKB, WKT and FGF, and JSON
      list columns. `proofs/esrijson.sh` passes 19 reads, 18 infos and the
      paging, `proofs/sqlite.sh` 24 reads and 28 infos.
- [x] 12.10 SENTINEL2: L1C and L2A SAFE products, after 10.15.
      Built: the `sentinel2` source over a `.SAFE` directory, bands of 10, 20
      and 60 m with AOT, WVP and SCL in one layer on the finest band's grid,
      as reflectance with the product's offsets and quantification value, and
      `geoplumb info`. Proof: `proofs/sentinel2.sh`, two L1C products and one
      L2A product against GDAL's SENTINEL2 driver. Left: products over HTTP,
      since the `jp2` reader maps local files, products from before December
      2016 with several granules, L1B, TCI, the cloud and snow probability
      and quality masks, and zoomed out pixels along the swath edge, where
      the images' lower resolutions average count 0 with the values.
- [ ] 12.11 HDF4, for older MODIS and other NASA products.
- [x] 12.12 MBTiles raster read and a WCS source.
      Built: the `mbtiles_raster` source and `geoplumb info` on PNG, JPEG
      and WebP tiles, at GDAL's grid, with the zooms as overviews, and the
      `wcs` source from a WCS 2.0.1 server, one GetCoverage per chunk and
      `SCALESIZE` where the server scales. `proofs/mbtiles-raster.sh`
      and `proofs/wcs.sh`. Out: WCS 1.x, coverages with a time or height
      axis, and `/vsicurl/` MBTiles.
- [ ] 12.13 DTED, BAG and NITF read.

ECW and MrSID stay out: GDAL reads both only through proprietary SDKs.

## 13. The large gaps

What a routine user still hits after sections 9 to 12, in build order. A
box is ticked on the terms of section 10, against GDAL 3.13.3. A codec
comes from a pure-Rust crate when one passes the proof, else from the C
library behind a cargo feature. The readers 12.7 to 12.13 are tracked in
section 12, and drivers past 12.13 are not read.

- [x] 13.1 Cloud storage. Every source that reads a url today, `cog`,
      `copc`, `netcdf`, `zarr`, `geoparquet`, `flatgeobuf` and STAC
      assets, also reads `s3://`, `gs://` and `az://` through object_store
      0.14, a `RangeRead` over its ranged get. Credentials come from the
      environment and instance metadata as object_store reads them, never
      from the layer TOML. An unsigned read needs `AWS_NO_SIGN_REQUEST=YES`
      as in GDAL, and without credentials a read fails naming that
      variable. The STAC `s3://` to https rewrite goes. Requester-pays
      buckets read with `AWS_REQUEST_PAYER=requester`. Proof: a private
      bucket in a MinIO container, read by GDAL through `/vsis3/`.
      Built: `RemoteRange` in `elements/remote.rs` reads http(s) through
      reqwest 0.13 and the three cloud schemes through object_store 0.14.2,
      both with aws-lc-rs for TLS. `proofs/cloud-storage.sh` runs a
      versitygw S3 gateway in place of MinIO, whose images are no longer
      published: the `cog` and `zarr` sources equal GDAL's `/vsis3/` read
      in every cell, `netcdf`, `flatgeobuf` and `geoparquet` equal their
      read of the file on disk, geoplumb and GDAL both refuse a read without
      credentials, with wrong ones and unsigned, and the public GLO-30 tile
      reads unsigned from AWS. `gs://`, `az://` and requester-pays reads
      are built and not proven.
- [x] 13.2 Codecs. GRIB2: terrano's parser, grib 0.18 and grib-reader 0.4
      are compared with GDAL on HRRR, GFS and ECMWF messages, and the one
      that matches replaces terrano's parser. Packings 5.2, 5.3, 5.40, 5.41
      and 5.42, grids Lambert conformal, polar stereographic and Gaussian,
      a Gaussian grid read with GDAL's evenly spaced rows.
      Built for GRIB2: grib-rs 0.21 equals GDAL bit for bit on every message
      it decodes, grib-reader 0.8 is within 2.2e-5 and terrano reads 5.0
      only, so the `grib` source reads through grib-rs. geoplumb decodes 5.4
      itself, and 5.40 through excalibur. Gaussian grids read
      through 13.7. `proofs/grib.sh` passes 15 of 15, every field equal to
      GDAL in every cell. Zarr blosc, pure
      Rust only if a crate reads the Blosc1 chunks zarr-python writes. HDF5
      and NetCDF-4 zstd and bzip2 chunks. CF `noleap`, `360_day` and
      `julian` calendars.
      Built for chunks and calendars: `blusc` 0.0.8 no longer depends on the
      C zstd crate and decodes 18480 of 18480 chunks numcodecs wrote, so
      Zarr blosc goes through it. zstd and bzip2 chunks are custom filters
      in hdf5-reader's registry. `proofs/chunk-codecs.sh` passes 52 of 52
      arrays, 51 equal to GDAL in every cell and one under the name
      `numcodecs.blosc`, which GDAL cannot open, equal to zarr-python.
      `julian`, `noleap`, `all_leap` and `360_day` axes are read, julian by
      instant and the others by date, and a step on 30 February is in no
      interval. `proofs/cf-calendars.sh` passes 14 of 14 against GDAL's
      cells and cftime's dates. Left: HDF5 blosc chunks, and `standard`
      dates before 1582-10-15.
- [x] 13.3 Compound EPSG codes. GeoTIFF geokeys, FileGDB WKIDs, GML
      srsNames and a WKT, PROJJSON or PROJ string give a compound CRS's
      horizontal part, as `DESIGN.md` says. `Crs::from_epsg` keeps a
      compound code whole, so `EPSG:5498` in a layer `crs`, `--crs`, a
      GeoPackage or PostGIS srs or a FlatGeobuf header is a compound `Crs`
      whose `geo_keys` fails. `Crs::parse` refuses GDAL's
      `EPSG:4269+5703` form. `from_epsg` takes the horizontal component
      and its code, and `parse` reads `EPSG:<horizontal>+<vertical>`.
      A raster output to a compound `--crs` is refused, since geoplumb
      shifts no heights (13.9). A vector output takes the horizontal part,
      where ogr2ogr writes the compound CRS. Proof: a GeoPackage and a
      FlatGeobuf in EPSG:5498 and a layer `crs` of `EPSG:4326+5773`, read
      and written in a compound `--crs` against ogr2ogr with the vertical
      part stripped, and the raster refusal. Days.
      Built: `proofs/compound-crs.sh`, 2 infos and 3 runs equal to GDAL
      3.13.3 with a largest geometry difference of 1.74e-15, and the raster
      run refused.
- [x] 13.5 Writers. Shapefile, GeoJSON in any CRS, NetCDF classic (CDF-2
      and CDF-5) with CF georeferencing, Zarr v3 through zarrs, MBTiles and
      PMTiles from the `pyramid` and MVT tiles, a PostGIS table, and JPEG
      2000 through excalibur. NetCDF-4 by demand.
      Built, the vector half: `.shp`, `.geojson` in any CRS with an EPSG code
      and `--rfc7946`, and `-o PG:<connection>`, with
      `proofs/shapefile-write.sh`, `proofs/geojson-write.sh` and
      `proofs/postgis-write.sh`. The `geojson` source and `info` read the
      `crs` member.
      Built, the raster half: `.nc` as CDF-2 and, for a uint32 band or a size
      CDF-2 cannot hold, CDF-5, `.zarr` as Zarr v3 with gzip chunks, `.jp2`
      as lossless JPEG 2000, and `pyramid -o` `.mbtiles` and `.pmtiles`, with
      `proofs/netcdf-write.sh`, `proofs/zarr-write.sh`, `proofs/jp2-write.sh`
      and `proofs/tileset-write.sh`. NetCDF and Zarr refuse a CRS CF has no
      grid mapping for, EPSG:2056 among them. Left by demand: NetCDF-4, lossy
      JPEG 2000 and sharded Zarr.
- [x] 13.6 Int64, UInt64 and complex samples as band kinds of their own.
      Read, windows, `translate` and export keep them bit for bit, and
      every other element refuses them naming the kind.
      Built: `cog`, `vrt`, `envi` and complex `hfa` read them, GeoTIFF, COG,
      NetCDF (64 bit integers) and Zarr (64 bit integers and complex floats)
      are written, and the solver refuses every other use. Proof:
      `proofs/wide-bands.sh`, 429 of 429 comparisons and 74 refusals
      against GDAL 3.13.3. Limit: the `netcdf` and `zarr` sources read 64
      bit integers as f64, so a value past 2^53 is rounded. Read as Int64
      or UInt64 bands, those arrays get no tiles and no ops. Left: CFloat16
      is refused, and `cast` takes none of these types.
- [ ] 13.7 Rotated geotransforms and non-square pixels: the source warps
      onto a square north-up grid at open, as gdalwarp does. GCP-only and
      RPC-only files read through gdalwarp's transformers: polynomials of
      order 1 to 3, thin plate spline, and RPC at a constant height.
      RPC with a DEM by demand.
      Built: rotated geotransforms and non-square pixels in `cog` and `vrt`,
      and non-square cells in `grib`, Gaussian grids included, `netcdf`,
      `zarr`, `aaigrid`, `xyz`, `envi`, `hfa`, `srtmhgt` and `ehdr`, on the
      grid of `gdalwarp -tr square`. `geoplumb run` copies the cells with the
      file's geotransform when the layer has no op. Proof:
      `proofs/pixel-grids.sh`, 49 comparisons, with Copernicus GLO-30
      N60E007 whole, and both Gaussian fields of `proofs/grib.sh`. Left:
      GCP-only and RPC-only files, a rotated GeoTIFF output, which needs a
      ModelTransformation in terrano's writer, one resampling in place of
      two under `--crs`, and the `stac`, `jp2` and `postgis_raster` sources
      and rotated ENVI files.
- [ ] 13.8 `ogr2ogr -sql` with `LEFT JOIN` between layers of one source on
      attribute keys, as OGR SQL joins. No spatial SQL.
- [ ] 13.9 Vertical shifts. A raster carries the vertical CRS of its
      source, a layer marks which bands hold heights, and a raster output
      to a compound `--crs` shifts those bands through projicio's geoid
      grids. A height band whose source has no vertical CRS is refused,
      where gdalwarp takes it as heights above the ellipsoid: on Copernicus
      GLO-30 N46E007, whose heights are above EGM2008 and whose file names
      only EPSG:4326, `gdalwarp -t_srs EPSG:4326+5773` shifts them by up to
      50 m. By demand.
- [x] 13.10 GDAL's FIDs from sources read whole at startup. `VecSrc::new` numbers
      features by position among those with a geometry, so a `.gpkg` output of
      a shapefile, sqlite, esrijson, gml, kml, osm, gpx, filegdb, mapinfo or dxf
      layer has other fids than ogr2ogr's. Each reader gives the FID GDAL
      gives the feature, and `VecSrc` keeps it. The FID goes in a new
      `id: Option<u64>` on topoi's `Feature`, which also holds GeoJSON's `id`,
      and `VecSrc::new` numbers by position only the features without one.
      Built: every format above, and `csv` and `geojson`. The proofs of each
      format run `proofs/compare_fids.py`, which compares geoplumb's `.gpkg`
      with OGR's read and with `ogr2ogr -preserve_fid`, since ogr2ogr alone
      numbers the rows from 1 when the driver names no FID column: 201
      layers with 107176 fids equal to GDAL 3.13.3's, features without
      geometry, deleted records and skipped points before others among them.
      A repeated id gets the next free number, as GDAL's GeoJSON driver does
      it, and a negative SQLite row id or OSM id fails the layer. Left: a
      `.geojson` output has no ids, where ogr2ogr keeps the ids of a GeoJSON
      input, and GDAL writes a string `id` as a field, which geoplumb drops.
- [ ] 13.11 GDAL comparison of the MapInfo objects GDAL's tests and writer
      lack: compressed arcs, rectangles, ellipses, font and custom symbols and
      text, uncompressed multipoints and collections, and V800 collections,
      whose section count geoplumb reads where GDAL skips it. OGR's writer
      splits multipoints and collections and writes symbols uncompressed, so
      a Python tool writes `.tab`, `.dat`, `.map` and `.id` files holding them,
      and `proofs/mapinfo.sh` compares geoplumb with ogrinfo on those files.

## Order

1. Section 2, `RangeRead` by shared reference: a small change that removes
   the one serialization point on the hot path.
2. Sections 3 and 4, windowed point and vector sources: they stop two
   sources from holding whole files resident.
3. Section 5, the small items.
4. Section 6, GPU, when a workload needs it. Nothing above depends on it.

Every box in sections 1 to 6 is ticked. What remains is the inference decision (section 6), section 7, section 10, section 11,
section 12 and section 13.
