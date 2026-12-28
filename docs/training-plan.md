# Training from the graph

A checked box is built and in `DESIGN.md`, an unchecked one is not.

Most of the work in training a geospatial model is the data: imagery
composited and cloud masked, labels rasterized onto the imagery's grid,
everything reprojected, normalized and cut into chips. A layer file already
describes that work, so geoplumb produces the training data and PyTorch
trains. The model then serves through the `onnx` op over the same layer
chain, so the preprocessing at training and at serving is one definition.

Deep learning training in Rust, through burn or onnxruntime's training
api, is not planned: architectures would be ported to burn, or training
artifacts generated in Python anyway.

## 1. Chips

`geoplumb chips` writes training chips from two layers of one layer file:

```sh
geoplumb chips layers.toml --image s2-median --label landcover \
  --bbox 380000,5150000,420000,5190000 --crs EPSG:32632 --resolution 10 \
  --size 256 --count 2000 --balanced --seed 7 \
  --validation 0.2 --block 4 -o chips
```

- The window `--bbox`, `--crs`, `--resolution` and `--t` mean what they do
  on `geoplumb run`. Chips are the cells of a grid of `--size` pixels from
  the window's north-west corner.
- Without `--count` every cell is taken, with it `--count` cells chosen by
  `--seed`. `--balanced` reads every cell's label first and
  takes each chip from the unused cell richest in the class with the fewest
  pixels so far.
- A cell is skipped when its label has no labelled pixel or its image has
  an absent pixel.
- The label layer ends in one categorical band of an integer dtype, a
  `reclassify`, a `rasterize` of labelled polygons or a categorical `cog`.
- Neighbouring chips are alike, so a random split leaks between training
  and validation. Blocks of `--block` by `--block` cells go wholly to one
  split, a fraction `--validation` of them to validation, chosen by
  `--seed`.
- Output: `<dir>/train/images/<id>.tif`, `<dir>/train/labels/<id>.tif` and
  the same under `validation/`, each a COG in its layer's sample format,
  which rasterio and TorchGeo read. `<dir>/chips.jsonl` has one line per
  chip with its id, split, bbox and pixel count per class.
  `<dir>/stats.json` has each image band's mean and standard deviation over
  the training chips, the values the `onnx` op's `mean` and `std` take, and
  the pixel count per class, for loss weights.

## 2. Classical models in the graph

A `classifier` op trains a random forest when the layer starts, from
labelled points or polygons and the image chain's values under them, and
classifies every pixel of a pull. Earth Engine's classifiers work this way.
Over foundation model embeddings (inference plan, phase 3) it maps land
cover from a few hundred labels.

```toml
[[layer.op]]
kind = "classifier"
labels = { kind = "gpkg", path = "labels.gpkg" }
property = "class"
crs = "EPSG:32632"
resolution = 10
max_samples_per_class = 5000
trees = 100
seed = 0
```

- The features are the raster bands of the chain before the op. An
  embedding model's channels arrive as bands through an `onnx` op with
  `output = "values"`.
- `labels` is a vector source: `geojson`, `gpkg`, `shapefile` or `csv`.
- A point trains on the pixel under it, a polygon on every pixel centre
  inside it. Other geometries fail the layer.
- The chain is pulled in `crs` at `resolution` under the labels. Pixels
  with any band nodata are skipped.
- Each class keeps at most `max_samples_per_class` pixels, chosen by
  `seed`, so a large polygon cannot outweigh the rest.
- `property` holds integer class codes from 0 to 254. Anything else fails
  the layer, naming the feature. 255 is the output's nodata.
- A class with no usable pixel fails the layer, with its feature count.
- A random forest in `forest.rs`, with `trees` and `seed` exposed and the
  rest at scikit-learn's defaults. Not behind a cargo feature.
- Out-of-bag accuracy, overall and per class, goes to stderr at load. It
  reads high for polygon labels, whose pixels resemble their neighbours.
- With the server's disk cache, the forest is saved and read at the next
  start, keyed by the chain, the labels and the settings. A time-varying
  chain retrains at every start.
- Output is one categorical u8 band. A pixel with any band nodata is
  nodata, and so is every pixel of a pull coarser than twice `resolution`.
- The op goes in a layer's own chain, after any fanin.

## 3. Python

`crates/geoplumb-python` is a PyO3 module. `geoplumb.Chips` runs the
selection `geoplumb chips` runs and keeps the chip list and the training
statistics. `split()` gives a map-style dataset that pulls each chip through
the graph, so a PyTorch `DataLoader` reads chips without files, shuffles
them and reads them in worker processes.

## Phases

- [x] `geoplumb chips` with grid and random sampling, block split,
      `chips.jsonl` and `stats.json`.
- [x] Balanced sampling: each chip from the cell richest in the class with
      the fewest pixels so far.
- [x] `classifier` op with a random forest.
- [x] Cache a trained forest on disk across restarts.
- [x] Python chip dataset.
