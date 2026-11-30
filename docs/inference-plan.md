# Model inference in the graph

A checked box is built and in `DESIGN.md`, an unchecked one is not. The
plan adds an ONNX model element to geoplumb so a model is one more node:
its output is pulled, cached, coalesced, invalidated and served like any
other, and chains into `polygonize`, zonal statistics or export.

## Use cases the design covers

Each case maps onto the same element. The phase column says when it can
be built.

| Case | Input | Output | Phase |
|---|---|---|---|
| Segmentation: land cover, buildings, roads, water, clouds | raster | categorical raster | 1 |
| Regression: canopy height, biomass, population | raster | continuous raster | 1 |
| Change detection, multi-sensor fusion | two or more rasters | categorical raster | 3 |
| Super-resolution, gap filling | raster | raster on a finer grid | 3 |
| Embeddings from a foundation model | raster | N continuous bands on a coarser grid | 3 |
| Scene classification | raster | one value per chunk | 3 |
| Object detection | raster | boxes as vector features | 3 |
| Instance segmentation | raster | polygons | 3 |
| Time-series classification, crop type | T dates of a raster | categorical raster | 4 |
| Point cloud classification | points | classified points | not planned |

## The element

`OnnxModel::open` reads the model and `OnnxModel::add_to` adds it to a
graph as `ModelWindows`, then `BlendWindows` when windows overlap. Its parts:

- Shapes come from the model file. Each input is `[N, C, H, W]` with `N`
  1 or dynamic, or `[C, H, W]`, with `H` equal to `W` and the same for every
  input. `C` is the channel count its input link must carry. A model with
  several inputs is a fan-in, its links in the model's input order.
- The model runs on a global grid of windows. `halo` input pixels are
  dropped at each window edge, and the `H - 2 * halo` kept pixels step by
  `H - 2 * halo - overlap`, the node's chunk size. Each window runs once and
  the cache shares it between the chunks it reaches.
- `overlap` blends neighbouring windows with linear ramps that add to 1, as
  Esri's padding and Raster Vision's stride do. `ModelWindows` packs each
  window's weighted scores and weights for the four cells it reaches, and
  `BlendWindows` divides the summed scores by the summed weights. A pixel's
  value depends on the window grid alone, so every pull gives the same bits.
- `mean` and `std` per channel, in the input's own units, normalize inside
  the element. A NaN input cell is fed as 0 after normalization, the mean,
  and its output cell is NaN.
- `resolution` is the ground resolution the model was trained at. A pull
  coarser than twice that returns NaN without running the model. The input
  is still pulled, since `plan` cannot skip its parent.
- `provider` is `cpu` or `cuda`. Sessions are pooled and grow on demand,
  up to the core count over four on the CPU with four intra-op threads each,
  and to one on a GPU.
- The raster output is the model's only output or the one named,
  `[N, K, S, S]`, `[N, S, S]` or `[N, K]`, f32 or an integer type. An
  integer output is class codes, which exported models with a final
  `ArgMax` give. It arrives as a K-channel tensor on a grid `H / S` times
  the input's pixel size, `[N, K]` being one pixel per window.

Two transforms turn the output tensor into a raster, and the layer file's
`output` key picks one, or `boxes`, which reads three outputs (corners,
scores, labels) and makes features:

- `values`: the existing `ToRaster`, continuous F32, for regression.
- `classes`: `ToClasses`, one categorical U8 band with 255 as nodata. An
  integer model output passes its codes through and takes no overlap. One
  float channel is a logit, class 1 where its sigmoid reaches `threshold`.
  K float channels take the argmax.

The caps say neither what a model's numbers mean nor which bands an RGB
model wants, so `output` and band selection stay explicit.

```toml
[[layer.op]]
kind = "onnx"
model = "/models/buildings.onnx"
provider = "cuda"
output = "classes"
threshold = 0.5
mean = [123.7, 116.3, 103.5]
std = [58.4, 57.1, 57.4]
halo = 32
overlap = 64
resolution = 0.3
```

## Auto-plug

`ToTensor` becomes an adapter in `default_adapters`, so a raster wired into
a tensor consumer gets a `ToTensor` with unit scales spliced in, its channel
count read from the bridged pattern. Normalization lives in `OnnxModel` for
that reason. `convolve` keeps building its own scaled `ToTensor`.

The solver splices one adapter per failing link. A raster in system memory
feeding a model on a `Cuda` tensor needs `ToTensor` then an upload, which no
single adapter bridges. Phase 2 ports glass2glass's `find_chain`: breadth
first over caps states to a maximum depth, shortest chain first,
registration order breaking ties. A chain of one adapter is today's
behaviour.

## GPU

With `provider = "cuda"` and host tensors, onnxruntime copies each chunk to
the device and back per run. A 512 px RGB chunk is 3 MB each way. Data
reaches geoplumb from CPU-decoded COGs, so phase 1 keeps tensors in system
memory.

Phase 2 adds a `Cuda` domain beside `System` and `Wgpu`: a `TensorData`
variant, upload and download adapters, and one GPU byte budget for wgpu and
CUDA chunks. `OnnxModel` on CUDA takes and gives `Cuda` tensors. The window
stitch and crop, normalization with the NaN mask, the model, the crop or
pack of its output and `BlendWindows` run on the device, in NVRTC kernels on
one stream that onnxruntime also runs on. The input is passed by device
pointer. onnxruntime writes the output into its own device memory, copied
once into a cudarc buffer, because ort 2.0.0-rc.15 deadlocks binding a
borrowed device tensor to an `IoBinding`. `ToClasses` takes the scores on
the device and downloads only the class channel, and `ToRaster` runs after a
download. It pays when several GPU steps run in a row: one model feeding
another, or wide embedding outputs. A wgpu to
CUDA adapter later ports `CudaExternalBuffer` from g2g-plugins.

`ort` loads onnxruntime at run time (`load-dynamic`), so builds need
nothing installed. The CUDA provider needs an onnxruntime built with it,
named by `ORT_DYLIB_PATH`. Fedora's package carries MIGraphX, not CUDA.

## Time series

A pull carries one interval, and the engine sets it on every input of a
transform or fan-in. A time-series model needs T sub-intervals of it.

A model input `[1, T, C, H, W]` takes T dates of C channels. `add_to` puts
a `TimeStack` fan-in over T copies of the input node in front of it.
`plan(out, k)` gives input `k` sub-interval `k` of T equal parts of the
pull interval, and the stacked link has T times C channels, date-major,
the memory layout of the rank 5 input, so the model reads it unchanged.
`mean` and `std` are per C and repeat over the dates. Each date is a pull
time at the parent, cached under its own key, so a sliding season reuses
the parts it shares. A `stac` parent turns each part into its composite, a
median say. Parts are equal splits of the interval, not calendar months.
A pull with no time fails.

`Fanin::plans_own_time` marks a fan-in whose plans set their own time, so
the engine keeps it in place of the pull's. Change detection over a pull
time can use it too: two inputs at two offsets from the pull interval.

## Live data

Periodic sources fit the pull engine: geostationary imagery every few
minutes, radar every five, Sentinel every few days. A new acquisition is a
dirty window, `Engine::invalidate` drops the model output over it, and the
next pull computes it again. `Source::refresh` returns the window a source
changed, and `Engine::refresh_sources` invalidates it at every source node.
`LiveSource` wraps a source with a version and an open function and opens
it again when the version changes. The server's `cog` takes
`poll_seconds` and polls a file's stamp or a url's HEAD headers. There is
no push endpoint, and clients are not notified. Frame-rate video belongs
in glass2glass, whose detections can arrive here as a vector source.

## Phases

Phase 1, the element:

- [x] `onnx` cargo feature on `geoplumb` and `geoplumb-server`, `ort` with
      `load-dynamic`.
- [x] `OnnxModel` with halo, normalization, resolution limit, session pool,
      `cpu` and `cuda` providers.
- [x] Overlapping windows blended by `BlendWindows`.
- [x] `ToClasses`.
- [x] `ToTensor::adapter` in `default_adapters`.
- [x] `kind = "onnx"` in the layer file.
- [x] ONNX fixtures and tests: a box sum model matches its reference across
      seams cropped and blended, blended output is the same bits for any
      pull, blending removes the jump at window edges, and coarse pulls are
      nodata. They skip without onnxruntime unless `GEOPLUMB_REQUIRE_ONNX=1`.
- [x] CI with onnxruntime installed and `GEOPLUMB_REQUIRE_ONNX=1`.
- [x] A CUDA run on a GPU build of onnxruntime: 1.32.0 on an RTX 2080 Ti
      matches the CPU provider. It skips unless `GEOPLUMB_REQUIRE_CUDA=1`.

Phase 2, the GPU domain:

- [x] Adapter chains in the solver.
- [x] `Cuda` domain, `TensorData::Cuda`, upload and download adapters.
- [x] Device pointer binding in `OnnxModel`.

Phase 3, other model shapes:

- [x] Several inputs: `OnnxModel` as a `Fanin`.
- [x] Output scale from the shapes, through `output_grid`.
- [x] A `boxes` head to vector features, a box kept by the chunk holding
      its centre.
- [x] One ONNX output chosen by name.
- [x] Instance segmentation: `masks` on the `boxes` head, each kept box
      served as the outline of its mask.

Phase 4, time:

- [x] Fan-in plans that set their own time.
- [x] `TimeStack` and the rank 5 input.
- [x] A live raster source that invalidates on update, `poll_seconds` on
      `cog` in the layer file.
