use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use geoplumb_server::ExportQuery;
use geoplumb_server::chips::{
    ChipLayers, ChipLayersQuery, ChipSampler, ChipsQuery, Sampling, Split,
};
use numpy::IntoPyArray;
use numpy::ndarray::{Array2, Array3};
use pyo3::conversion::FromPyObjectOwned;
use pyo3::exceptions::{PyIndexError, PyRuntimeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyDict, PyTuple, PyType};
use terrano_core::Raster;

// torch's CrossEntropyLoss skips this target by default
const UNLABELLED: i64 = -100;

fn runtime_error(message: String) -> PyErr {
    PyRuntimeError::new_err(message)
}

// forked DataLoader workers have no copy of a runtime's threads
fn block_on<T>(work: impl std::future::Future<Output = Result<T, String>>) -> Result<T, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?
        .block_on(work)
}

#[derive(Clone)]
struct LazyChipLayers {
    layers_path: PathBuf,
    query: ChipLayersQuery,
    open: Arc<Mutex<Option<ChipLayers>>>,
}

struct ChipPixels {
    image: Vec<Raster>,
    label: Raster,
    bbox: (f64, f64, f64, f64),
}

impl LazyChipLayers {
    fn read(&self, cell: (usize, usize)) -> Result<ChipPixels, String> {
        let mut open = self.open.lock().unwrap();
        if open.is_none() {
            *open = Some(ChipLayers::open(&self.layers_path, &self.query)?);
        }
        let layers = open.as_ref().expect("opened above");
        let bbox = layers.grid(cell).bbox();
        block_on(async {
            Ok(ChipPixels {
                image: layers.read_image(cell).await?,
                label: layers.read_label(cell).await?,
                bbox: (bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y),
            })
        })
    }
}

const CHIP_OPTIONS: [&str; 12] = [
    "image",
    "label",
    "bbox",
    "crs",
    "resolution",
    "size",
    "seed",
    "validation",
    "block",
    "count",
    "balanced",
    "t",
];

struct ChipOptions<'a, 'py> {
    given: Option<&'a Bound<'py, PyDict>>,
}

impl<'a, 'py> ChipOptions<'a, 'py> {
    fn optional<T: FromPyObjectOwned<'py>>(&self, name: &str) -> PyResult<Option<T>> {
        let Some(value) = self
            .given
            .map(|given| given.get_item(name))
            .transpose()?
            .flatten()
        else {
            return Ok(None);
        };
        if value.is_none() {
            return Ok(None);
        }
        value.extract::<T>().map(Some).map_err(|e| {
            let error: PyErr = e.into();
            PyValueError::new_err(format!("{name}: {error}"))
        })
    }

    fn required<T: FromPyObjectOwned<'py>>(&self, name: &str) -> PyResult<T> {
        self.optional(name)?
            .ok_or_else(|| PyValueError::new_err(format!("Chips needs {name}")))
    }

    fn reject_unknown(&self) -> PyResult<()> {
        for key in self.given.into_iter().flat_map(|given| given.keys()) {
            let key: String = key.extract()?;
            if !CHIP_OPTIONS.contains(&key.as_str()) {
                return Err(PyValueError::new_err(format!(
                    "Chips takes no option {key:?}, it takes {}",
                    CHIP_OPTIONS.join(", ")
                )));
            }
        }
        Ok(())
    }
}

#[pyclass(module = "geoplumb", frozen)]
struct Chips {
    source: LazyChipLayers,
    crs: String,
    chips: Vec<((usize, usize), Split)>,
    mean: Vec<f64>,
    standard_deviation: Vec<f64>,
    class_pixels: BTreeMap<i64, u64>,
}

#[pymethods]
impl Chips {
    #[new]
    #[pyo3(signature = (layers, **options))]
    fn new(
        py: Python<'_>,
        layers: PathBuf,
        options: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Chips> {
        let options = ChipOptions { given: options };
        let image = options.required("image")?;
        let label = options.required("label")?;
        let bbox = options.required("bbox")?;
        let crs = options.required("crs")?;
        let resolution = options.required("resolution")?;
        let size = options.required("size")?;
        let seed = options.required("seed")?;
        let validation = options.required("validation")?;
        let block = options.required("block")?;
        let count: Option<usize> = options.optional("count")?;
        let balanced = options.optional("balanced")?.unwrap_or(false);
        let t = options.optional("t")?;
        options.reject_unknown()?;
        let sampling = match (count, balanced) {
            (Some(count), true) => Sampling::Balanced { count },
            (Some(count), false) => Sampling::Random { count },
            (None, false) => Sampling::Grid,
            (None, true) => return Err(PyValueError::new_err("balanced needs a count")),
        };
        let query = ChipsQuery {
            layers: ChipLayersQuery {
                image,
                label,
                window: ExportQuery {
                    bbox,
                    crs,
                    resolution,
                    t,
                    resampling: None,
                },
                size,
            },
            sampling,
            seed,
            validation,
            block,
        };
        py.detach(|| {
            let open = ChipLayers::open(&layers, &query.layers)?;
            let (chips, stats) = block_on(async {
                let mut sampler = ChipSampler::new(&open, &query).await?;
                let mut chips = Vec::new();
                while let Some(chip) = sampler.next_chip().await? {
                    chips.push((chip.cell, chip.split));
                }
                Ok::<_, String>((chips, sampler.stats()))
            })?;
            Ok(Chips {
                crs: open.crs().to_string(),
                chips,
                mean: stats.mean,
                standard_deviation: stats.standard_deviation,
                class_pixels: stats.class_pixels,
                source: LazyChipLayers {
                    layers_path: layers,
                    query: query.layers,
                    open: Arc::new(Mutex::new(Some(open))),
                },
            })
        })
        .map_err(runtime_error)
    }

    #[getter]
    fn mean(&self) -> Vec<f64> {
        self.mean.clone()
    }

    #[getter]
    fn std(&self) -> Vec<f64> {
        self.standard_deviation.clone()
    }

    #[getter]
    fn class_pixels(&self) -> BTreeMap<i64, u64> {
        self.class_pixels.clone()
    }

    fn split(&self, name: &str) -> PyResult<ChipDataset> {
        let wanted = match name {
            "train" => Split::Train,
            "validation" => Split::Validation,
            other => {
                return Err(PyValueError::new_err(format!(
                    "split {other:?} is not \"train\" or \"validation\""
                )));
            }
        };
        Ok(ChipDataset {
            source: self.source.clone(),
            crs: self.crs.clone(),
            cells: self
                .chips
                .iter()
                .filter(|(_, split)| *split == wanted)
                .map(|(cell, _)| *cell)
                .collect(),
        })
    }
}

type PickledDataset = (
    PathBuf,
    String,
    String,
    String,
    String,
    f64,
    usize,
    Option<String>,
    String,
    Vec<(usize, usize)>,
);

#[pyclass(module = "geoplumb", frozen)]
struct ChipDataset {
    source: LazyChipLayers,
    crs: String,
    cells: Vec<(usize, usize)>,
}

#[pymethods]
impl ChipDataset {
    #[new]
    fn new(state: PickledDataset) -> ChipDataset {
        let (layers, image, label, bbox, crs, resolution, size, t, chip_crs, cells) = state;
        ChipDataset {
            source: LazyChipLayers {
                layers_path: layers,
                query: ChipLayersQuery {
                    image,
                    label,
                    window: ExportQuery {
                        bbox,
                        crs,
                        resolution,
                        t,
                        resampling: None,
                    },
                    size,
                },
                open: Arc::new(Mutex::new(None)),
            },
            crs: chip_crs,
            cells,
        }
    }

    fn __len__(&self) -> usize {
        self.cells.len()
    }

    fn __getitem__<'py>(&self, py: Python<'py>, index: isize) -> PyResult<Bound<'py, PyDict>> {
        let length = self.cells.len() as isize;
        let position = if index < 0 { index + length } else { index };
        if !(0..length).contains(&position) {
            return Err(PyIndexError::new_err(format!(
                "chip {index} of a dataset of {length}"
            )));
        }
        let cell = self.cells[position as usize];
        let ChipPixels { image, label, bbox } = py
            .detach(|| self.source.read(cell))
            .map_err(runtime_error)?;
        let size = self.source.query.size;
        let image = Array3::from_shape_vec(
            (image.len(), size, size),
            image
                .iter()
                .flat_map(|band| band.data().iter().map(|value| *value as f32))
                .collect(),
        )
        .expect("chip bands are size by size");
        let mask = Array2::from_shape_vec(
            (size, size),
            label
                .data()
                .iter()
                .map(|code| match code.is_nan() {
                    true => UNLABELLED,
                    false => *code as i64,
                })
                .collect(),
        )
        .expect("the chip label is size by size");
        let sample = PyDict::new(py);
        sample.set_item("image", image.into_pyarray(py))?;
        sample.set_item("mask", mask.into_pyarray(py))?;
        sample.set_item("bbox", bbox)?;
        sample.set_item("crs", &self.crs)?;
        Ok(sample)
    }

    fn __reduce__<'py>(
        slf: &Bound<'py, Self>,
    ) -> PyResult<(Bound<'py, PyType>, Bound<'py, PyTuple>)> {
        let dataset = slf.get();
        let query = &dataset.source.query;
        let state: PickledDataset = (
            dataset.source.layers_path.clone(),
            query.image.clone(),
            query.label.clone(),
            query.window.bbox.clone(),
            query.window.crs.clone(),
            query.window.resolution,
            query.size,
            query.window.t.clone(),
            dataset.crs.clone(),
            dataset.cells.clone(),
        );
        Ok((slf.get_type(), (state,).into_pyobject(slf.py())?))
    }
}

#[pymodule]
#[pyo3(name = "geoplumb")]
fn geoplumb_module(module: &Bound<'_, PyModule>) -> PyResult<()> {
    projicio_core::horizontal_shift_grid::search_proj_directories();
    module.add_class::<Chips>()?;
    module.add_class::<ChipDataset>()?;
    Ok(())
}
