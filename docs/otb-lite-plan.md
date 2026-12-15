# OTB lite

A checked box is built and in `DESIGN.md`, an unchecked one is not.
OTB lite is the optical part of Orfeo ToolBox 10.0.0 that takes a raw
Pleiades, SPOT 6/7 or WorldView scene to a classified map: sensor
orthorectification, reflectance, pansharpening, features and
classification. Each part is proven against the OTB 10.0.0 application of
the same name, and against GDAL where GDAL has one. The proofs
need OTB's binary package, unpacked under `OTB_DIR`.

geoplumb already covers OTB's `BandMath`, `RadiometricIndices` through
band math, `Mosaic` without its colour balancing, `Superimpose` through
`reproject`, `ExtractROI`, `Rasterization`, `ZonalStatistics`, the `mean` mode of
`Smoothing` through `focal`, and `TrainImagesClassifier` with `ImageClassifier` for
a random forest.

## Parts

- [x] Sensor orthorectification, as `OrthoRectification`. RPC over a DEM
      and geoid as in `docs/rpc-ortho-plan.md`, with the readers in
      `docs/sensor-products-plan.md`. Its output grid modes reduce to
      geoplumb's `suggested_warp_output` grid or a named one. On ESA's
      Pleiades Neo, SPOT 6 and Pleiades 1B products, at height 0 in
      EPSG:4326 and over Copernicus GLO-30 in UTM 31N, 18 comparisons of
      31 to 431 million values: every `nn` value is equal, and every
      `linear` one is within 0.5 of OTB's float32, which geoplumb rounds
      to the product's integers.
      Both take the DEM's heights as ellipsoidal, so OTB's geoid is not
      compared.
- [x] OTB's default interpolator, `bco`, which is bicubic, for `rpc`
      layers, as `resampling = "cubic"`. On the same products and grids, 9
      comparisons of 31 to 431 million values: every one is within 0.5 of
      OTB's float32 clamped to uint16, which geoplumb rounds. At most 0.5%
      of the values are left out, those within 3 output pixels of the
      image's edge, where OTB repeats the edge pixels and geoplumb is
      bilinear as gdalwarp is.
- [x] Reflectance, as `OpticalCalibration` at level `toa`: digital numbers
      to top-of-atmosphere reflectance from the gains, biases, solar
      irradiance, sun elevation and acquisition date in the metadata, for
      Pleiades, SPOT 6/7 and WorldView 2. Sentinel-2 L1C is already
      reflectance, and `bandmath` applies its quantification value and
      band offset.
      Levels `toatoim` and `toc` need an atmosphere model and stay out.
- [x] Pansharpening, as `Pansharpening` and `BundleToPerfectSensor`: the
      multispectral bands resampled onto the panchromatic grid, then the
      `rcs` method. `lmvm` and `bayes` by demand. GDAL's pansharpened VRT
      uses a weighted Brovey method, a second proof target if geoplumb
      offers it too.
- [x] Dimensionality reduction, as `DimensionalityReduction` with method
      `pca`. The statistics need a pass over the whole layer before any
      tile computes, as `classifier` trains before it serves.
- [x] Texture, as `HaralickTextureExtraction` with its `simple` set of
      eight features, a focal op over a grey-level co-occurrence matrix.
- [x] Unsupervised classification, as `KMeansClassification`, next to
      `classifier`, trained on a sample of the layer when it starts.
- [x] Accuracy, as `ComputeConfusionMatrix`: a classified layer against
      validation points or polygons.

## After OTB lite

- Segmentation, as `LargeScaleMeanShift`. Segments cross tile edges, so
  it needs the stitching problem solved first, as dissolve does.
- SAR, a second milestone: a Sentinel-1 reader, `SARCalibration` with
  thermal noise removal, `Despeckle` with `lee`, `frost`, `gammamap` and
  `kuan`, and orthorectification through a SAR sensor model, about the
  size of RPC orthorectification on its own. SLC deburst after that.
- Stereo DEM extraction, registration, hyperspectral unmixing and
  polarimetry stay out.
