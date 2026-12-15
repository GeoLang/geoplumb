# Segmentation

Everything here is built and in `DESIGN.md`.
`geoplumb segment` cuts a raster layer into segments of similar
neighbouring pixels, writes them as polygons or as a raster, and gives
each segment a class when it is run with labels. The segments equal
those of Orfeo ToolBox 10.0.0's `LargeScaleMeanShift` pixel for pixel.

The source it follows is `otbMeanShiftSmoothingImageFilter.hxx` and
`otbLabelImageSmallRegionMergingFilter.hxx` in OTB, and
`otbLargeScaleMeanShift.cxx`, `otbLSMSSegmentation.cxx`,
`otbSmallRegionsMerging.cxx` and `otbLSMSVectorization.cxx` in its
`otb-modules/segmentation` repository, all at tag 10.0.0.

## Command

```bash
geoplumb segment <layers.toml> <layer> -o <output> [--radius 5] [--range 15] [--min-size 50] [--labels <layer> --property <name>]
```

`--radius`, `--range` and `--min-size` are OTB's `spatialr`, `ranger` and
`minsize` with its defaults. `<layer>` is a raster layer of continuous
bands. `--labels` names a layer of the same file with points or polygons
and no op, as `accuracy --reference` does.

A vector output has one feature per segment with `pixels`, `mean_b1` and
`variance_b1` and so on for each band of `<layer>`, and `class` with
`--labels`. The variance divides by `pixels - 1` and is 0 for one pixel,
as in OTB. A `.tif` output has the segment numbers, or with `--labels`
the class codes, which `accuracy` can then check as a categorical `cog`.

## Parts

- [x] `mean_shift` raster op: `kind = "mean_shift"`, `radius`, `range`.
      Each pixel starts at its position and band values and moves to the
      mean of the pixels with `(d_xy / radius)^2 + (d_bands / range)^2
      <= 1` until the squared move is below 0.1 or for 100 steps, OTB's
      defaults. The output is the final band values. A pixel can move
      `radius` pixels per step, so the op plans `100 * radius + 1` pixels
      around its window, as OTB does.
- [x] Speed of that op on the Pleiades Neo multispectral scene against
      OTB's `MeanShiftSmoothing`.
- [x] Segments. Two 4-connected pixels are in one segment when their
      smoothed values are less than `range / 2` apart and their moves
      from where they started less than `radius / 2`. Each tile is
      numbered alone and written to a temporary file, then segments that
      meet across a tile edge are joined. Memory has the table of
      segments and the edge rows and columns of the tiles. A nodata pixel
      is in no segment.
- [x] Small segments. For each size from 1 to `min-size - 1`, every
      segment of that size is merged into the 4-connected neighbour with
      the closest mean of `<layer>`'s bands, and the means are updated
      after each size. Between two equally close neighbours the lower
      segment number is taken. Segments are numbered by their first pixel
      in row order, the order of OTB's numbers with one tile.
- [x] Output as polygons and as `.tif`, with the pixel count, means and
      variances.
- [x] Classes. A segment takes part in training when a label point lies
      in it or label polygons of one class cover the centres of more than
      half of its pixels. The random forest of `classifier` trains on
      each segment's pixel count, means and variances, and every segment
      gets a class. A segment with labels of two classes fails the
      command.

## Proof

`proofs/segmentation.sh` has the cases and the thresholds. Two tile sizes
are compared in `crates/geoplumb/tests/segmentation.rs`, since the tile
size is not an argument of the command.
