# Sensor products

A checked box is built and in `DESIGN.md`, an unchecked one is not.
This is the reader half of OTB lite's orthorectification part, see
`docs/otb-lite-plan.md`. It opens the sensor products of Pleiades,
Pleiades Neo, SPOT 6/7, WorldView 2 and QuickBird as `rpc` layers, each
product one scene however many files it is split into. Only the RPCs are
read. The radiometric facts reflectance needs come with reflectance.

Each reader copies GDAL 3.13.3's: `frmts/dimap/dimapdataset.cpp`,
`frmts/til/tildataset.cpp`, `gcore/mdreader/reader_pleiades.cpp` and
`gcore/mdreader/reader_digital_globe.cpp`. Where GDAL substitutes a
default for a missing value or skips a file it cannot read, geoplumb
fails at startup naming the file and the value.

## Parts

- [x] RPCs from a DigitalGlobe `<isd>` XML beside an image, the `RPB`
      node GDAL reads when there is no `.RPB`. GDAL reads the second
      top-level node of the file, so it finds no RPCs in a file without
      an `<?xml?>` line or with a comment before `<isd>`. geoplumb
      searches the root element.
- [x] Tile mosaic. An `rpc` scene reads from a list of GeoTIFF tiles
      placed at pixel offsets. A single GeoTIFF is one tile at the origin with
      its own overviews. A mosaic of several tiles has overview `k` where
      every tile has an overview of `ceil(size / 2^k)` pixels and every
      offset divides by `2^k`, each tile's overview placed at its offset
      divided by `2^k`. GDAL builds DIMAP overview `k` as an average
      resample of the mosaic to `floor(size / 2^k)` pixels, which equals
      the tile overviews side by side only when the image size divides
      by `2^k`. Elsewhere the two differ by that resample, and geoplumb
      reads the tile overviews unresampled. Tiles must share a sample
      format. Areas no tile covers read as nodata where the layer names
      one, as 0 otherwise, as in GDAL.
- [x] `dimap` source: `source = { kind = "dimap", path = "DIM_x.XML",
      rpc = { ... } }`. DIMAP v2 only (`METADATA_FORMAT` version 2.0 or
      later), a product DIM with `Raster_Data`, and a
      `METADATA_PROFILE` of `PHR_SENSOR`, `S6_SENSOR`, `S7_SENSOR` or
      `PNEO_SENSOR`. Tiles from `Data_Files/Data_File` with `tile_R`,
      `tile_C` and `DATA_FILE_PATH`, placed at `NTILES_SIZE` steps and cut
      to `NCOLS` by `NROWS`. `MS-FS` and `PMS-FS` products take bands 1
      to 3 from the RGB file and 4 to 6 from the NED file. A positive
      overlap fails, where GDAL keeps only R1C1. RPCs from the `RPC Model`
      component, `Global_RFM` or `Rational_Function_Model`, with
      `LINE_OFF` and `SAMP_OFF` less 1 except under `PNEO_SENSOR`. With
      no `height` and no `dem`, the height is the DIM's
      `Dataset_Extent/Center/H`, as gdalwarp takes `HEIGHT_DEFAULT`.
- [x] `til` source: `source = { kind = "til", path = "x.TIL", rpc = {
      ... } }`. Tiles from `TILE_<n>.filename` at `ULColOffset` and
      `ULRowOffset`, the lower right offsets inclusive, cut to the `.IMD`'s
      `numColumns` by `numRows`. RPCs from the `.RPB` or `<isd>` XML of
      the `.TIL`'s name. GDAL never reads tile overviews for a `.TIL`, and
      geoplumb does as for DIMAP.
- [x] JPEG 2000 tiles in a build with the `jp2` feature, read by pixel
      window through the decoder the `jp2` source uses, with the
      resolution levels as tile overviews.
- [x] `geoplumb info` on a `DIM_*.XML` or `.TIL`: size, bands, sample
      format, tiles, overviews and the rpc grid.

## Proofs

Against gdalwarp 3.13.3 with `-rpc -et 0 -ovr NONE` on the layer's own
grid, then at two and four times its pixel size where both read the same
overview:

- [x] GDAL's `md_dg_2.tif` beside `md_dg_2.XML`.
- [x] GDAL's `dimap2` test products, with numeric RPCs written into their
      placeholder RPC files: the two tile single component product, under
      `PHR_SENSOR` and `PNEO_SENSOR`. Its 20 by 20 `IMG_foo_R1C1.TIF` has
      a 10 by 5 overview, so geoplumb offers no mosaic overview where GDAL
      offers one, and the proof rebuilds that tile with a 10 by 10
      overview so both read the mosaic overview at four times.
- [x] GDAL's `til` test files, with `md_dg.RPB` beside the `.TIL`.
- [x] Real Pleiades 1B, Pleiades Neo and SPOT 6 sensor products,
      multispectral and panchromatic. ESA serves samples over La Crau
      with no sign-up, © CNES and Airbus, so `fetch.sh` downloads them and
      none is vendored. Each image is one JPEG 2000 file, or an RGB and a
      NED file, in 2048 pixel codestream tiles with five overviews, so no
      real product here has several tiles or GeoTIFF files. All are
      delivered as reflectance. At four times the pixel size GDAL reads a
      GeoTIFF copy with the JPEG 2000 overviews, because its DIMAP
      driver's overviews are other pixels where a side is odd. Under
      `https://earth.esa.int/eogateway/ftp/missions/sample-data/third-party-missions/`:
      - `pleiades/Polygon1_SO24012539-2-01_DS_PHR1B_202404231033373_FR1_PX_E005N43_0118_03298.zip`,
        Pleiades 1B Primary, 505 MB
      - `pleiades-neo/WO_000194880_1_1_SAL24178541-1_ACQ_PNEO4_03432708887687.zip`,
        Pleiades Neo Primary subset, 149 MB
      - `spot-6/LaCrauFrance_SO24012490-2-01_DS_SPOT6_202404211020526_FR1_FR1_FR1_FR1_E005N44_01263.zip`,
        SPOT 6, 152 MB
- [ ] A WorldView or QuickBird sensor product. No free one was found.

Against OTB 10.0.0's `OrthoRectification`:

- [x] The same ESA products, with the results in `docs/otb-lite-plan.md`.

Thresholds, fixed before the first run: gdalwarp's grid, near values
equal, bilinear values within 1e-6 of the range, nodata on the same
pixels. Added after the first run on the real products: a bilinear
integer value may differ by 1 where gdalwarp's unrounded value is within
1e-6 of a half.
