use std::path::PathBuf;
#[cfg(feature = "cuda")]
use std::sync::Arc;
use std::sync::{Condvar, Mutex};

#[cfg(feature = "cuda")]
use cudarc::driver::{CudaSlice, DevicePtr, DeviceRepr};

use ort::environment::Environment;
use ort::session::Session;
use ort::value::{TensorElementType, TensorRef, ValueType};

use crate::caps::{
    CapsPattern, CapsSet, Constraint, Domain, FieldMask, SetField, TensorDtype, TensorPattern,
};
use crate::chunk::{Chunk, TensorChunk, TensorData};
#[cfg(feature = "cuda")]
use crate::cuda::CudaDevice;
use crate::element::Transform;
use crate::elements::file_stamp;
use crate::elements::tensor::ClassRule;
use crate::error::{Error, Result};
use crate::graph::{Graph, NodeId};
use crate::window::{Bbox, WindowReq};

// ort refuses a second environment in a process, even once the first is dropped
static ENVIRONMENT: Mutex<Option<Environment>> = Mutex::new(None);

fn environment() -> Result<Environment> {
    let mut slot = ENVIRONMENT.lock().unwrap();
    if let Some(environment) = slot.as_ref() {
        return Ok(environment.clone());
    }
    let library = std::env::var_os("ORT_DYLIB_PATH")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let (prefix, suffix) = (std::env::consts::DLL_PREFIX, std::env::consts::DLL_SUFFIX);
            PathBuf::from(format!("{prefix}onnxruntime{suffix}"))
        });
    // ort::init panics when onnxruntime is missing, init_from returns the error
    let environment = ort::init_from(&library)
        .map_err(|e| onnx_error(format!("loading onnxruntime: {e}")))?
        .build()
        .map_err(|e| onnx_error(format!("onnxruntime environment: {e}")))?;
    *slot = Some(environment.clone());
    Ok(environment)
}

fn onnx_error(detail: impl std::fmt::Display) -> Error {
    Error::Source(format!("onnx: {detail}"))
}

#[derive(Debug, Clone)]
pub enum Provider {
    Cpu,
    #[cfg(feature = "cuda")]
    Cuda(Arc<CudaDevice>),
}

#[derive(Debug, Clone)]
pub struct OnnxModelConfig {
    pub path: PathBuf,
    pub provider: Provider,
    pub mean: Vec<f32>,
    pub standard_deviation: Vec<f32>,
    pub halo: u32,
    pub overlap: u32,
    pub resolution: f64,
}

struct ModelShape {
    #[cfg(feature = "cuda")]
    output_name: String,
    input_size: usize,
    input_channels: usize,
    output_channels: usize,
    output_element: TensorElementType,
    #[cfg(feature = "cuda")]
    output_rank: usize,
}

impl ModelShape {
    fn output_codes(&self) -> bool {
        is_integer(self.output_element)
    }
}

#[cfg(feature = "cuda")]
struct CudaRun {
    device: Arc<CudaDevice>,
    mean: CudaSlice<f32>,
    standard_deviation: CudaSlice<f32>,
}

const THREADS_PER_SESSION: usize = 4;

struct SessionPool {
    idle: Mutex<PoolState>,
    returned: Condvar,
    capacity: usize,
}

struct PoolState {
    sessions: Vec<Session>,
    opened: usize,
}

pub struct OnnxModel {
    // onnxruntime sessions on cuda must close before the stream they run on
    pool: SessionPool,
    #[cfg(feature = "cuda")]
    cuda: Option<CudaRun>,
    config: OnnxModelConfig,
    environment: Environment,
    shape: ModelShape,
    threads_per_session: usize,
}

impl OnnxModel {
    pub fn open(config: OnnxModelConfig) -> Result<OnnxModel> {
        if !(config.resolution.is_finite() && config.resolution > 0.0) {
            return Err(onnx_error(format!(
                "resolution must be positive, got {}",
                config.resolution
            )));
        }
        if config
            .standard_deviation
            .iter()
            .any(|s| !(s.is_finite() && *s != 0.0))
        {
            return Err(onnx_error(format!(
                "std must be finite and nonzero, got {:?}",
                config.standard_deviation
            )));
        }
        let environment = environment()?;
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let threads_per_session = THREADS_PER_SESSION.min(cores);
        let capacity = match config.provider {
            Provider::Cpu => (cores / THREADS_PER_SESSION).max(1),
            #[cfg(feature = "cuda")]
            Provider::Cuda(_) => 1,
        };
        let first = open_session(&environment, &config, threads_per_session)?;
        let shape = model_shape(&first)?;
        if config.mean.len() != shape.input_channels
            || config.standard_deviation.len() != shape.input_channels
        {
            return Err(onnx_error(format!(
                "the model takes {} channels, got {} mean and {} std values",
                shape.input_channels,
                config.mean.len(),
                config.standard_deviation.len()
            )));
        }
        if 2 * config.halo as usize >= shape.input_size {
            return Err(onnx_error(format!(
                "a halo of {} leaves no pixels of the model's {} px input",
                config.halo, shape.input_size
            )));
        }
        let kept_px = shape.input_size - 2 * config.halo as usize;
        if 2 * config.overlap as usize > kept_px {
            return Err(onnx_error(format!(
                "an overlap of {} exceeds half of the {kept_px} px each window keeps",
                config.overlap
            )));
        }
        if config.overlap > 0 && shape.output_codes() {
            return Err(onnx_error(
                "the model outputs class codes, which cannot be blended, so overlap must be 0",
            ));
        }
        #[cfg(feature = "cuda")]
        let cuda = match &config.provider {
            Provider::Cpu => None,
            Provider::Cuda(device) => Some(CudaRun {
                device: device.clone(),
                mean: device.upload(&config.mean)?,
                standard_deviation: device.upload(&config.standard_deviation)?,
            }),
        };
        Ok(OnnxModel {
            pool: SessionPool {
                idle: Mutex::new(PoolState {
                    sessions: vec![first],
                    opened: 1,
                }),
                returned: Condvar::new(),
                capacity,
            },
            #[cfg(feature = "cuda")]
            cuda,
            config,
            environment,
            shape,
            threads_per_session,
        })
    }

    fn domain(&self) -> Domain {
        #[cfg(feature = "cuda")]
        if self.cuda.is_some() {
            return Domain::Cuda;
        }
        Domain::System
    }

    pub fn class_rule(&self, threshold: Option<f32>) -> Result<ClassRule> {
        match (
            self.shape.output_codes(),
            self.shape.output_channels,
            threshold,
        ) {
            (true, _, None) => Ok(ClassRule::Codes),
            (false, 1, Some(threshold)) => Ok(ClassRule::SigmoidThreshold(threshold)),
            (false, 1, None) => Err(onnx_error(
                "a model with one float output channel needs a threshold",
            )),
            (false, _, None) => Ok(ClassRule::Argmax),
            (_, channels, Some(_)) => Err(onnx_error(format!(
                "a threshold applies to one float output channel, the model outputs {channels} {}",
                if self.shape.output_codes() {
                    "channel of class codes"
                } else {
                    "channels"
                }
            ))),
        }
    }

    fn run(&self, input: &[f32]) -> Result<Vec<f32>> {
        let mut session = self.take_session()?;
        let size = self.shape.input_size;
        let tensor =
            TensorRef::from_array_view(([1, self.shape.input_channels, size, size], input))
                .map_err(onnx_error)?;
        let result = session
            .run(ort::inputs![tensor])
            .map_err(onnx_error)
            .and_then(|outputs| output_values(&outputs[0], &self.shape));
        self.return_session(session);
        result
    }

    #[cfg(feature = "cuda")]
    fn run_on_device(&self, cuda: &CudaRun, input: &CudaSlice<f32>) -> Result<CudaSlice<f32>> {
        let mut session = self.take_session()?;
        let result = match self.shape.output_element {
            TensorElementType::Float32 => self.bound_run::<f32>(&mut session, cuda, input),
            TensorElementType::Int64 => self
                .bound_run::<i64>(&mut session, cuda, input)
                .and_then(|codes| cuda.device.codes_to_float(&codes)),
            TensorElementType::Int32 => self
                .bound_run::<i32>(&mut session, cuda, input)
                .and_then(|codes| cuda.device.codes_to_float(&codes)),
            TensorElementType::Uint8 => self
                .bound_run::<u8>(&mut session, cuda, input)
                .and_then(|codes| cuda.device.codes_to_float(&codes)),
            element => unreachable!("model_shape accepts no {element:?} output"),
        };
        self.return_session(session);
        result
    }

    #[cfg(feature = "cuda")]
    fn bound_run<T: ort::value::PrimitiveTensorElementType + DeviceRepr + std::fmt::Debug>(
        &self,
        session: &mut Session,
        cuda: &CudaRun,
        input: &CudaSlice<f32>,
    ) -> Result<CudaSlice<T>> {
        use ort::memory::{AllocationDevice, Allocator, AllocatorType, MemoryInfo, MemoryType};
        use ort::session::{OutputSelector, RunOptions};
        use ort::value::{DynTensorValueType, Shape, Tensor, TensorRefMut};

        let stream = cuda.device.stream();
        let size = self.shape.input_size;
        let output_dims: Vec<i64> = match self.shape.output_rank {
            4 => vec![
                1,
                self.shape.output_channels as i64,
                size as i64,
                size as i64,
            ],
            3 => vec![1, size as i64, size as i64],
            rank => unreachable!("model_shape accepts no rank {rank} output"),
        };
        let ordinal = i32::try_from(stream.context().ordinal()).map_err(onnx_error)?;
        let memory = MemoryInfo::new(
            AllocationDevice::CUDA,
            ordinal,
            AllocatorType::Device,
            MemoryType::Default,
        )
        .map_err(onnx_error)?;
        // ort 2.0.0-rc.15 deadlocks binding a borrowed device tensor to an IoBinding, a plain run takes it as is
        let allocator = Allocator::new(session, memory.clone()).map_err(onnx_error)?;
        let output = Tensor::<T>::new(&allocator, output_dims).map_err(onnx_error)?;
        let options = RunOptions::new().map_err(onnx_error)?.with_outputs(
            OutputSelector::default().preallocate(self.shape.output_name.clone(), output),
        );
        let (input_pointer, _input_sync) = input.device_ptr(stream);
        // the input pointer stays valid until the run returns, which is after the device finishes with it
        let input_tensor = unsafe {
            TensorRefMut::<f32>::from_raw(
                memory,
                input_pointer as *mut _,
                Shape::new([
                    1,
                    self.shape.input_channels as i64,
                    size as i64,
                    size as i64,
                ]),
            )
        }
        .map_err(onnx_error)?;
        let mut outputs = session
            .run_with_options(ort::inputs![input_tensor], &options)
            .map_err(onnx_error)?;
        let output = outputs
            .remove(&self.shape.output_name)
            .expect("the run fills the output it was given")
            .downcast::<DynTensorValueType>()
            .map_err(onnx_error)?;
        // the copy runs on the stream the model ran on, ahead of any later reuse of ort's output memory
        unsafe {
            cuda.device.copied_from_raw::<T>(
                output.data_ptr() as u64,
                self.shape.output_channels * size * size,
            )
        }
    }

    fn take_session(&self) -> Result<Session> {
        let mut state = self.pool.idle.lock().unwrap();
        loop {
            if let Some(session) = state.sessions.pop() {
                return Ok(session);
            }
            if state.opened < self.pool.capacity {
                state.opened += 1;
                drop(state);
                let opened =
                    open_session(&self.environment, &self.config, self.threads_per_session);
                if opened.is_err() {
                    self.pool.idle.lock().unwrap().opened -= 1;
                    self.pool.returned.notify_one();
                }
                return opened;
            }
            state = self.pool.returned.wait(state).unwrap();
        }
    }

    fn return_session(&self, session: Session) {
        self.pool.idle.lock().unwrap().sessions.push(session);
        self.pool.returned.notify_one();
    }
}

fn open_session(
    environment: &Environment,
    config: &OnnxModelConfig,
    threads: usize,
) -> Result<Session> {
    let mut builder = Session::builder(environment)
        .map_err(onnx_error)?
        .with_intra_threads(threads)
        .map_err(onnx_error)?;
    #[cfg(feature = "cuda")]
    if let Provider::Cuda(device) = &config.provider {
        let stream = device.stream();
        let ordinal = i32::try_from(stream.context().ordinal()).map_err(onnx_error)?;
        // sessions drop before the stream, by the field order of OnnxModel
        let cuda = unsafe {
            ort::ep::CUDA::default()
                .with_device_id(ordinal)
                .with_compute_stream(stream.cu_stream() as *mut ())
        };
        builder = builder
            .with_execution_providers([cuda.build().error_on_failure()])
            .map_err(onnx_error)?;
    }
    builder
        .commit_from_file(&config.path)
        .map_err(|e| onnx_error(format!("{}: {e}", config.path.display())))
}

fn tensor_outlet(dtype: &ValueType) -> Option<(TensorElementType, &[i64])> {
    Some((dtype.tensor_type()?, &dtype.tensor_shape()?[..]))
}

fn is_integer(element: TensorElementType) -> bool {
    matches!(
        element,
        TensorElementType::Int64 | TensorElementType::Int32 | TensorElementType::Uint8
    )
}

fn model_shape(session: &Session) -> Result<ModelShape> {
    let [input] = session.inputs() else {
        return Err(onnx_error(format!(
            "the model has {} inputs, one is supported",
            session.inputs().len()
        )));
    };
    let [output] = session.outputs() else {
        return Err(onnx_error(format!(
            "the model has {} outputs, one is supported",
            session.outputs().len()
        )));
    };
    let Some((TensorElementType::Float32, &[batch, channels, height, width])) =
        tensor_outlet(input.dtype())
    else {
        return Err(onnx_error(format!(
            "input {} is {:?}, an f32 [N, C, H, W] tensor is supported",
            input.name(),
            input.dtype()
        )));
    };
    if !matches!(batch, 1 | -1) || channels < 1 || height < 1 || height != width {
        return Err(onnx_error(format!(
            "input {} is [{batch}, {channels}, {height}, {width}], a fixed square [1, C, H, H] is supported",
            input.name()
        )));
    }
    let Some((element, dims)) = tensor_outlet(output.dtype()) else {
        return Err(onnx_error(format!(
            "output {} is not a tensor",
            output.name()
        )));
    };
    if element != TensorElementType::Float32 && !is_integer(element) {
        return Err(onnx_error(format!(
            "output {} is {element:?}, f32 or integer class codes are supported",
            output.name()
        )));
    }
    let (output_channels, spatial) = match *dims {
        [_, k, h, w] if k >= 1 => (k as usize, [h, w]),
        [_, h, w] => (1, [h, w]),
        _ => {
            return Err(onnx_error(format!(
                "output {} has shape {dims:?}, [N, K, H, W] or [N, H, W] is supported",
                output.name()
            )));
        }
    };
    if spatial.iter().any(|&d| d != -1 && d != height) {
        return Err(onnx_error(format!(
            "output {} is {spatial:?} pixels against a {height} px input, a different output size is not supported",
            output.name()
        )));
    }
    if is_integer(element) && output_channels != 1 {
        return Err(onnx_error(format!(
            "output {} has {output_channels} channels of integers, one channel of class codes is supported",
            output.name()
        )));
    }
    Ok(ModelShape {
        #[cfg(feature = "cuda")]
        output_name: output.name().to_string(),
        input_size: height as usize,
        input_channels: channels as usize,
        output_channels,
        output_element: element,
        #[cfg(feature = "cuda")]
        output_rank: dims.len(),
    })
}

fn output_values(output: &ort::value::DynValue, shape: &ModelShape) -> Result<Vec<f32>> {
    let (dims, values): (Vec<i64>, Vec<f32>) = if shape.output_codes() {
        if let Ok((dims, values)) = output.try_extract_tensor::<i64>() {
            (dims.to_vec(), values.iter().map(|&v| v as f32).collect())
        } else if let Ok((dims, values)) = output.try_extract_tensor::<i32>() {
            (dims.to_vec(), values.iter().map(|&v| v as f32).collect())
        } else {
            let (dims, values) = output.try_extract_tensor::<u8>().map_err(onnx_error)?;
            (
                dims.to_vec(),
                values.iter().map(|&v| f32::from(v)).collect(),
            )
        }
    } else {
        let (dims, values) = output.try_extract_tensor::<f32>().map_err(onnx_error)?;
        (dims.to_vec(), values.to_vec())
    };
    let size = shape.input_size;
    if values.len() != shape.output_channels * size * size {
        return Err(onnx_error(format!(
            "the model returned shape {dims:?}, expected {} channels of {size} by {size}",
            shape.output_channels
        )));
    }
    Ok(values)
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct WindowGrid {
    pub model_px: usize,
    pub halo: usize,
    pub overlap: usize,
}

impl WindowGrid {
    pub(crate) fn kept_px(&self) -> usize {
        self.model_px - 2 * self.halo
    }

    pub(crate) fn stride_px(&self) -> usize {
        self.kept_px() - self.overlap
    }

    fn input_window(&self, cell: &Bbox, resolution: f64) -> Bbox {
        let before = self.halo as f64 * resolution;
        let after = (self.kept_px() + self.halo) as f64 * resolution;
        Bbox {
            min_x: cell.min_x - before,
            max_x: cell.min_x + after,
            max_y: cell.max_y + before,
            min_y: cell.max_y - after,
        }
    }

    fn weight(&self, offset: usize) -> f32 {
        if self.overlap == 0 {
            return 1.0;
        }
        let overlap = self.overlap as f32;
        let rising = (offset as f32 + 0.5) / overlap;
        let falling = ((self.kept_px() - offset) as f32 - 0.5) / overlap;
        rising.min(falling).min(1.0)
    }
}

impl OnnxModel {
    fn window_grid(&self) -> WindowGrid {
        WindowGrid {
            model_px: self.shape.input_size,
            halo: self.config.halo as usize,
            overlap: self.config.overlap as usize,
        }
    }

    pub fn add_to(self, graph: &mut Graph, parent: NodeId) -> NodeId {
        let grid = self.window_grid();
        let output_channels = self.shape.output_channels;
        let domain = self.domain();
        let windows = graph.add_transform(parent, Box::new(ModelWindows { model: self }));
        if grid.overlap == 0 {
            return windows;
        }
        graph.add_transform(
            windows,
            Box::new(BlendWindows {
                output_channels,
                stride_px: grid.stride_px(),
                domain,
            }),
        )
    }
}

fn tensor_pattern(channels: usize, domain: Domain) -> TensorPattern {
    TensorPattern {
        dtype: SetField::one(TensorDtype::F32),
        channels: SetField::one(channels as u16),
        domain: SetField::one(domain),
        ..TensorPattern::default()
    }
}

// this block order is repeated in the cuda kernels pack_prediction and blend
const EAST_SOUTH_BLOCKS: [(usize, usize); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];

pub(crate) fn packed_channels(output_channels: usize) -> usize {
    EAST_SOUTH_BLOCKS.len() * (output_channels + 1)
}

struct ModelWindows {
    model: OnnxModel,
}

impl ModelWindows {
    fn channels(&self) -> usize {
        let output_channels = self.model.shape.output_channels;
        if self.model.config.overlap == 0 {
            output_channels
        } else {
            packed_channels(output_channels)
        }
    }

    fn pack(&self, prediction: &[f32], absent: &[bool]) -> Vec<f32> {
        let grid = self.model.window_grid();
        let (size, halo, kept, stride) =
            (grid.model_px, grid.halo, grid.kept_px(), grid.stride_px());
        let output_channels = self.model.shape.output_channels;
        let block_plane = stride * stride;
        let mut data = vec![0.0f32; packed_channels(output_channels) * block_plane];
        for (block, (east, south)) in EAST_SOUTH_BLOCKS.iter().enumerate() {
            let first_channel = block * (output_channels + 1);
            for y in 0..stride {
                for x in 0..stride {
                    let (u, v) = (east * stride + x, south * stride + y);
                    let window_index = (halo + v) * size + halo + u;
                    if u >= kept || v >= kept || absent[window_index] {
                        continue;
                    }
                    let weight = grid.weight(u) * grid.weight(v);
                    let cell = y * stride + x;
                    for c in 0..output_channels {
                        data[(first_channel + c) * block_plane + cell] =
                            prediction[c * size * size + window_index] * weight;
                    }
                    data[(first_channel + output_channels) * block_plane + cell] = weight;
                }
            }
        }
        data
    }

    fn crop(&self, prediction: &[f32], absent: &[bool]) -> Vec<f32> {
        let grid = self.model.window_grid();
        let (size, halo) = (grid.model_px, grid.halo);
        let output_channels = self.model.shape.output_channels;
        let mut data = Vec::with_capacity(output_channels * grid.kept_px() * grid.kept_px());
        for c in 0..output_channels {
            for row in halo..size - halo {
                for col in halo..size - halo {
                    let i = row * size + col;
                    data.push(if absent[i] {
                        f32::NAN
                    } else {
                        prediction[c * size * size + i]
                    });
                }
            }
        }
        data
    }
}

impl Transform for ModelWindows {
    fn identity(&self) -> String {
        let c = &self.model.config;
        format!(
            "OnnxModel path={} {} provider={:?} mean={:?} standard_deviation={:?} halo={} overlap={} resolution={:?}",
            c.path.display(),
            file_stamp(&c.path),
            c.provider,
            c.mean,
            c.standard_deviation,
            c.halo,
            c.overlap,
            c.resolution
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Tensor(tensor_pattern(
                self.model.shape.input_channels,
                self.model.domain(),
            ))),
            passthrough: FieldMask {
                crs: true,
                resolution: true,
                chunk_px: false,
                bands: false,
                dtypes: false,
                value_kinds: false,
            },
            output: CapsPattern::Tensor(TensorPattern {
                chunk_px: SetField::one(self.model.window_grid().stride_px() as u32),
                ..tensor_pattern(self.channels(), self.model.domain())
            }),
        }
    }

    fn plan(&self, out: &WindowReq) -> WindowReq {
        let window = self
            .model
            .window_grid()
            .input_window(&out.bbox, out.resolution);
        out.with_window(window, out.resolution)
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        let grid = self.model.window_grid();
        dirty.expand((grid.kept_px() + grid.halo) as f64 * resolution)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.tensor()?;
        let grid = self.model.window_grid();
        let data = if out.resolution > 2.0 * self.model.config.resolution {
            let absent_value = if grid.overlap == 0 { f32::NAN } else { 0.0 };
            let len = self.channels() * grid.stride_px() * grid.stride_px();
            self.filled(len, absent_value)?
        } else {
            let size = grid.model_px;
            let window = input.crop_to(&grid.input_window(&out.bbox, out.resolution))?;
            if window.width() != size || window.height() != size {
                return Err(onnx_error(format!(
                    "the input window is {} by {} px, the model takes {size} by {size}",
                    window.width(),
                    window.height()
                )));
            }
            self.predict(&window)?
        };
        Ok(Chunk::Tensor(TensorChunk {
            data,
            channels: self.channels() as u16,
            bbox: out.bbox,
            resolution: out.resolution,
            crs: input.crs,
        }))
    }
}

impl ModelWindows {
    fn filled(&self, len: usize, value: f32) -> Result<TensorData> {
        #[cfg(feature = "cuda")]
        if let Some(cuda) = &self.model.cuda {
            return Ok(TensorData::Cuda {
                values: Arc::new(cuda.device.filled_buffer(len, value)?),
                device: cuda.device.clone(),
            });
        }
        Ok(TensorData::System(vec![value; len]))
    }

    fn predict(&self, window: &TensorChunk) -> Result<TensorData> {
        let grid = self.model.window_grid();
        #[cfg(feature = "cuda")]
        if let Some(cuda) = &self.model.cuda {
            let (values, _) = window.cuda();
            let device = &cuda.device;
            let normalized = device.normalize(values, &cuda.mean, &cuda.standard_deviation)?;
            let prediction = self.model.run_on_device(cuda, &normalized.values)?;
            let output_channels = self.model.shape.output_channels;
            let data = if grid.overlap == 0 {
                device.crop_prediction(&prediction, &normalized.absent, output_channels, &grid)?
            } else {
                device.pack_prediction(&prediction, &normalized.absent, output_channels, &grid)?
            };
            return Ok(TensorData::Cuda {
                values: Arc::new(data),
                device: device.clone(),
            });
        }
        let plane = grid.model_px * grid.model_px;
        let values = window.system();
        let mut absent = vec![false; plane];
        let mut normalized = vec![0.0f32; values.len()];
        for c in 0..self.model.shape.input_channels {
            let (mean, standard_deviation) = (
                self.model.config.mean[c],
                self.model.config.standard_deviation[c],
            );
            for i in 0..plane {
                let value = values[c * plane + i];
                if value.is_nan() {
                    absent[i] = true;
                } else {
                    normalized[c * plane + i] = (value - mean) / standard_deviation;
                }
            }
        }
        let prediction = self.model.run(&normalized)?;
        Ok(TensorData::System(if grid.overlap == 0 {
            self.crop(&prediction, &absent)
        } else {
            self.pack(&prediction, &absent)
        }))
    }
}

struct BlendWindows {
    output_channels: usize,
    stride_px: usize,
    domain: Domain,
}

impl Transform for BlendWindows {
    fn identity(&self) -> String {
        format!(
            "BlendWindows channels={} stride_px={}",
            self.output_channels, self.stride_px
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Tensor(tensor_pattern(
                packed_channels(self.output_channels),
                self.domain,
            ))),
            passthrough: FieldMask {
                crs: true,
                resolution: true,
                chunk_px: true,
                bands: false,
                dtypes: false,
                value_kinds: false,
            },
            output: CapsPattern::Tensor(tensor_pattern(self.output_channels, self.domain)),
        }
    }

    fn plan(&self, out: &WindowReq) -> WindowReq {
        let cell = self.stride_px as f64 * out.resolution;
        let windows = Bbox {
            min_x: out.bbox.min_x - cell,
            max_y: out.bbox.max_y + cell,
            ..out.bbox
        };
        out.with_window(windows, out.resolution)
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        dirty.expand(self.stride_px as f64 * resolution)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.tensor()?.crop_to(&self.plan(out).bbox)?;
        let stride = self.stride_px;
        let span = 2 * stride;
        if input.width() != span || input.height() != span {
            return Err(onnx_error(format!(
                "the blend input is {} by {} px, expected {span} by {span}",
                input.width(),
                input.height()
            )));
        }
        #[cfg(feature = "cuda")]
        if let TensorData::Cuda { values, device } = &input.data {
            return Ok(Chunk::Tensor(TensorChunk {
                data: TensorData::Cuda {
                    values: Arc::new(device.blend(values, self.output_channels, stride)?),
                    device: device.clone(),
                },
                channels: self.output_channels as u16,
                bbox: out.bbox,
                resolution: out.resolution,
                crs: input.crs,
            }));
        }
        let values = input.system();
        let output_channels = self.output_channels;
        let input_plane = span * span;
        let mut data = vec![f32::NAN; output_channels * stride * stride];
        let mut sums = vec![0.0f32; output_channels];
        for y in 0..stride {
            for x in 0..stride {
                sums.fill(0.0);
                let mut weight = 0.0f32;
                for (block, (east, south)) in EAST_SOUTH_BLOCKS.iter().enumerate() {
                    let row = (1 - south) * stride + y;
                    let col = (1 - east) * stride + x;
                    let pixel = row * span + col;
                    let first_channel = block * (output_channels + 1);
                    for (c, sum) in sums.iter_mut().enumerate() {
                        *sum += values[(first_channel + c) * input_plane + pixel];
                    }
                    weight += values[(first_channel + output_channels) * input_plane + pixel];
                }
                if weight > 0.0 {
                    for (c, sum) in sums.iter().enumerate() {
                        data[c * stride * stride + y * stride + x] = sum / weight;
                    }
                }
            }
        }
        Ok(Chunk::Tensor(TensorChunk {
            data: TensorData::System(data),
            channels: output_channels as u16,
            bbox: out.bbox,
            resolution: out.resolution,
            crs: input.crs,
        }))
    }
}
