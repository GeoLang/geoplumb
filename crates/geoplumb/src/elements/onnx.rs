use std::borrow::Cow;
use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::PathBuf;
#[cfg(feature = "cuda")]
use std::sync::Arc;
use std::sync::{Condvar, Mutex};

#[cfg(feature = "cuda")]
use cudarc::driver::{CudaSlice, DevicePtr, DeviceRepr};

use ort::environment::Environment;
use ort::session::{
    HasSelectedOutputs, OutputSelector, RunOptions, Session, SessionInputValue, SessionOutputs,
};
use ort::value::{DynValue, TensorElementType, TensorRef, ValueType};
use serde_json::Value;
use terrano_core::{Raster, polygonize};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, MultiPolygon, Polygon, Ring};

use crate::caps::{
    Caps, CapsPattern, CapsSet, Constraint, Domain, FieldMask, SetField, TensorDtype,
    TensorPattern, VectorPattern,
};
use crate::chunk::{Chunk, TensorChunk, TensorData, VectorChunk, VectorFeature};
#[cfg(feature = "cuda")]
use crate::cuda::CudaDevice;
use crate::element::{Fanin, FaninInput, Transform};
use crate::elements::file_stamp;
use crate::elements::tensor::ClassRule;
use crate::elements::time_stack::TimeStack;
use crate::error::{Error, Result};
use crate::graph::{Graph, NodeId};
use crate::spill::Fnv1a;
use crate::window::{Bbox, DirtyArea, GridSpec, WindowReq};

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
pub struct BoxOutputs {
    pub boxes: String,
    pub scores: String,
    pub labels: String,
    pub masks: Option<String>,
    pub threshold: f32,
}

impl BoxOutputs {
    fn output_names(&self) -> Vec<&String> {
        [&self.boxes, &self.scores, &self.labels]
            .into_iter()
            .chain(&self.masks)
            .collect()
    }
}

#[derive(Debug, Clone)]
pub enum ModelHead {
    Raster { output_name: Option<String> },
    Boxes(BoxOutputs),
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
    pub head: ModelHead,
    // one for every four processors when there is none
    pub most_sessions: Option<NonZeroUsize>,
}

struct ModelInput {
    name: String,
    channels: usize,
    dates: Option<usize>,
}

impl ModelInput {
    fn link_channels(&self) -> usize {
        self.dates.unwrap_or(1) * self.channels
    }
}

struct RasterOutput {
    name: String,
    channels: usize,
    element: TensorElementType,
    #[cfg(feature = "cuda")]
    rank: usize,
    size: usize,
}

impl RasterOutput {
    fn codes(&self) -> bool {
        is_integer(self.element)
    }

    fn len(&self) -> usize {
        self.channels * self.size * self.size
    }

    #[cfg(feature = "cuda")]
    fn dims(&self) -> Vec<i64> {
        let (channels, size) = (self.channels as i64, self.size as i64);
        match self.rank {
            4 => vec![1, channels, size, size],
            3 => vec![1, size, size],
            2 => vec![1, channels],
            rank => unreachable!("model_shape accepts no rank {rank} output"),
        }
    }
}

enum Head {
    Raster(RasterOutput),
    Boxes(BoxOutputs),
}

struct ModelShape {
    inputs: Vec<ModelInput>,
    batched: bool,
    input_size: usize,
    head: Head,
}

impl ModelShape {
    fn input_dims(&self, input: &ModelInput) -> Vec<i64> {
        let (size, channels) = (self.input_size as i64, input.channels as i64);
        match (input.dates, self.batched) {
            (Some(dates), _) => vec![1, dates as i64, channels, size, size],
            (None, true) => vec![1, channels, size, size],
            (None, false) => vec![channels, size, size],
        }
    }

    fn input_channels(&self) -> usize {
        self.inputs.iter().map(|input| input.channels).sum()
    }

    fn output_size(&self) -> usize {
        match &self.head {
            Head::Raster(output) => output.size,
            Head::Boxes(_) => self.input_size,
        }
    }
}

struct Detection {
    corners: [f32; 4],
    score: f32,
    label: i64,
    mask: Option<Vec<f32>>,
}

#[cfg(feature = "cuda")]
struct CudaRun {
    device: Arc<CudaDevice>,
    mean: Vec<CudaSlice<f32>>,
    standard_deviation: Vec<CudaSlice<f32>>,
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
        let capacity = config
            .most_sessions
            .map_or(capacity, |most| capacity.min(most.get()));
        let first = open_session(&environment, &config, threads_per_session)?;
        let shape = model_shape(&first, &config.head)?;
        let input_channels = shape.input_channels();
        if config.mean.len() != input_channels || config.standard_deviation.len() != input_channels
        {
            return Err(onnx_error(format!(
                "the model takes {input_channels} channels, got {} mean and {} std values",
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
        match &shape.head {
            Head::Raster(output) if config.overlap > 0 && output.codes() => {
                return Err(onnx_error(
                    "the model outputs class codes, which cannot be blended, so overlap must be 0",
                ));
            }
            Head::Raster(output) => {
                for (key, px) in [("halo", config.halo), ("overlap", config.overlap)] {
                    if !(px as usize * output.size).is_multiple_of(shape.input_size) {
                        return Err(onnx_error(format!(
                            "a {key} of {px} input px is no whole number of output px, the model \
                             outputs {} px for {} px in",
                            output.size, shape.input_size
                        )));
                    }
                }
            }
            Head::Boxes(_) if config.overlap > 0 => {
                return Err(onnx_error(
                    "boxes take no overlap, the halo gives each window its context",
                ));
            }
            Head::Boxes(_) => {}
        }
        #[cfg(feature = "cuda")]
        let cuda = match &config.provider {
            Provider::Cpu => None,
            Provider::Cuda(device) => {
                let mut mean = Vec::with_capacity(shape.inputs.len());
                let mut standard_deviation = Vec::with_capacity(shape.inputs.len());
                let mut first_channel = 0;
                for input in &shape.inputs {
                    let channels = first_channel..first_channel + input.channels;
                    mean.push(device.upload(&config.mean[channels.clone()])?);
                    standard_deviation.push(device.upload(&config.standard_deviation[channels])?);
                    first_channel += input.channels;
                }
                Some(CudaRun {
                    device: device.clone(),
                    mean,
                    standard_deviation,
                })
            }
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

    // a side of what one run of the model gives
    pub fn window_px(&self) -> usize {
        let output_px = self.shape.output_size();
        output_px - 2 * self.config.halo as usize * output_px / self.shape.input_size
    }

    fn domain(&self) -> Domain {
        #[cfg(feature = "cuda")]
        if self.cuda.is_some() {
            return Domain::Cuda;
        }
        Domain::System
    }

    pub fn class_rule(&self, threshold: Option<f32>) -> Result<ClassRule> {
        let Head::Raster(output) = &self.shape.head else {
            return Err(onnx_error("a boxes model has no class raster"));
        };
        match (output.codes(), output.channels, threshold) {
            (true, _, None) => Ok(ClassRule::Codes),
            (false, 1, Some(threshold)) => Ok(ClassRule::SigmoidThreshold(threshold)),
            (false, 1, None) => Err(onnx_error(
                "a model with one float output channel needs a threshold",
            )),
            (false, _, None) => Ok(ClassRule::Argmax),
            (_, channels, Some(_)) => Err(onnx_error(format!(
                "a threshold applies to one float output channel, the model outputs {channels} {}",
                if output.codes() {
                    "channel of class codes"
                } else {
                    "channels"
                }
            ))),
        }
    }

    fn with_session<T>(&self, run: impl FnOnce(&mut Session) -> Result<T>) -> Result<T> {
        let mut session = self.take_session()?;
        let result = run(&mut session);
        self.return_session(session);
        result
    }

    fn host_inputs<'a>(
        &'a self,
        inputs: &'a [Vec<f32>],
    ) -> Result<Vec<(Cow<'a, str>, SessionInputValue<'a>)>> {
        self.shape
            .inputs
            .iter()
            .zip(inputs)
            .map(|(input, values)| {
                let tensor =
                    TensorRef::from_array_view((self.shape.input_dims(input), values.as_slice()))
                        .map_err(onnx_error)?;
                Ok((Cow::from(input.name.as_str()), tensor.into()))
            })
            .collect()
    }

    fn run_raster(&self, output: &RasterOutput, inputs: &[Vec<f32>]) -> Result<Vec<f32>> {
        let options = selected_outputs(&[&output.name])?;
        self.with_session(|session| {
            let outputs = session
                .run_with_options(self.host_inputs(inputs)?, &options)
                .map_err(onnx_error)?;
            raster_values(&outputs[output.name.as_str()], output)
        })
    }

    fn run_boxes(&self, names: &BoxOutputs, inputs: &[Vec<f32>]) -> Result<Vec<Detection>> {
        let options = selected_outputs(&names.output_names())?;
        self.with_session(|session| {
            let outputs = session
                .run_with_options(self.host_inputs(inputs)?, &options)
                .map_err(onnx_error)?;
            detections(&outputs, names, self.shape.input_size)
        })
    }

    #[cfg(feature = "cuda")]
    fn run_raster_on_device(
        &self,
        cuda: &CudaRun,
        output: &RasterOutput,
        inputs: &[CudaSlice<f32>],
    ) -> Result<CudaSlice<f32>> {
        let device = &cuda.device;
        self.with_session(|session| match output.element {
            TensorElementType::Float32 => self.bound_run::<f32>(session, cuda, output, inputs),
            TensorElementType::Int64 => self
                .bound_run::<i64>(session, cuda, output, inputs)
                .and_then(|codes| device.codes_to_float(&codes)),
            TensorElementType::Int32 => self
                .bound_run::<i32>(session, cuda, output, inputs)
                .and_then(|codes| device.codes_to_float(&codes)),
            TensorElementType::Uint8 => self
                .bound_run::<u8>(session, cuda, output, inputs)
                .and_then(|codes| device.codes_to_float(&codes)),
            element => unreachable!("model_shape accepts no {element:?} output"),
        })
    }

    #[cfg(feature = "cuda")]
    fn bound_run<T: ort::value::PrimitiveTensorElementType + DeviceRepr + std::fmt::Debug>(
        &self,
        session: &mut Session,
        cuda: &CudaRun,
        output: &RasterOutput,
        inputs: &[CudaSlice<f32>],
    ) -> Result<CudaSlice<T>> {
        use ort::memory::Allocator;
        use ort::value::{DynTensorValueType, Tensor};

        let memory = device_memory(&cuda.device)?;
        // ort 2.0.0-rc.15 deadlocks binding a borrowed device tensor to an IoBinding, a plain run takes it as is
        let allocator = Allocator::new(session, memory.clone()).map_err(onnx_error)?;
        let preallocated = Tensor::<T>::new(&allocator, output.dims()).map_err(onnx_error)?;
        let options = RunOptions::new().map_err(onnx_error)?.with_outputs(
            OutputSelector::no_default()
                .with(output.name.clone())
                .preallocate(output.name.clone(), preallocated),
        );
        let stream = cuda.device.stream();
        let pointers: Vec<_> = inputs
            .iter()
            .map(|input| input.device_ptr(stream))
            .collect();
        let mut outputs = session
            .run_with_options(self.device_inputs(&memory, &pointers)?, &options)
            .map_err(onnx_error)?;
        drop(pointers);
        let result = outputs
            .remove(&output.name)
            .expect("the run fills the output it was given")
            .downcast::<DynTensorValueType>()
            .map_err(onnx_error)?;
        // the copy runs on the stream the model ran on, ahead of any later reuse of ort's output memory
        unsafe {
            cuda.device
                .copied_from_raw::<T>(result.data_ptr() as u64, output.len())
        }
    }

    #[cfg(feature = "cuda")]
    fn run_boxes_on_device(
        &self,
        cuda: &CudaRun,
        names: &BoxOutputs,
        inputs: &[CudaSlice<f32>],
    ) -> Result<Vec<Detection>> {
        let memory = device_memory(&cuda.device)?;
        let options = selected_outputs(&names.output_names())?;
        let stream = cuda.device.stream();
        self.with_session(|session| {
            let pointers: Vec<_> = inputs
                .iter()
                .map(|input| input.device_ptr(stream))
                .collect();
            // onnxruntime copies outputs it allocates itself back to host memory
            let outputs = session
                .run_with_options(self.device_inputs(&memory, &pointers)?, &options)
                .map_err(onnx_error)?;
            detections(&outputs, names, self.shape.input_size)
        })
    }

    #[cfg(feature = "cuda")]
    fn device_inputs<'a, Guard>(
        &'a self,
        memory: &ort::memory::MemoryInfo,
        pointers: &[(u64, Guard)],
    ) -> Result<Vec<(Cow<'a, str>, SessionInputValue<'a>)>> {
        use ort::value::{Shape, TensorRefMut};

        self.shape
            .inputs
            .iter()
            .zip(pointers)
            .map(|(input, (pointer, _))| {
                // the pointer stays valid until the run returns, which is after the device finishes with it
                let tensor = unsafe {
                    TensorRefMut::<f32>::from_raw(
                        memory.clone(),
                        *pointer as *mut _,
                        Shape::new(self.shape.input_dims(input)),
                    )
                }
                .map_err(onnx_error)?;
                Ok((Cow::from(input.name.as_str()), tensor.into()))
            })
            .collect()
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

#[cfg(feature = "cuda")]
fn device_memory(device: &CudaDevice) -> Result<ort::memory::MemoryInfo<'static>> {
    use ort::memory::{AllocationDevice, AllocatorType, MemoryInfo, MemoryType};

    let ordinal = i32::try_from(device.stream().context().ordinal()).map_err(onnx_error)?;
    MemoryInfo::new(
        AllocationDevice::CUDA,
        ordinal,
        AllocatorType::Device,
        MemoryType::Default,
    )
    .map_err(onnx_error)
}

fn selected_outputs(names: &[&String]) -> Result<RunOptions<HasSelectedOutputs>> {
    let selector = names
        .iter()
        .fold(OutputSelector::no_default(), |selector, name| {
            selector.with(name.as_str())
        });
    Ok(RunOptions::new()
        .map_err(onnx_error)?
        .with_outputs(selector))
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

fn model_input(input: &ort::value::Outlet) -> Result<(ModelInput, bool, usize)> {
    let shape = tensor_outlet(input.dtype());
    let (batched, dates, channels, height, width) = match shape {
        Some((TensorElementType::Float32, &[1 | -1, dates, channels, height, width])) => {
            (true, Some(dates), channels, height, width)
        }
        Some((TensorElementType::Float32, &[1 | -1, channels, height, width])) => {
            (true, None, channels, height, width)
        }
        Some((TensorElementType::Float32, &[channels, height, width])) => {
            (false, None, channels, height, width)
        }
        _ => {
            return Err(onnx_error(format!(
                "input {} is {:?}, an f32 [1, T, C, H, H], [1, C, H, H] or [C, H, H] tensor is supported",
                input.name(),
                input.dtype()
            )));
        }
    };
    if channels < 1 || height < 1 || height != width || dates.is_some_and(|dates| dates < 1) {
        return Err(onnx_error(format!(
            "input {} is {:?}, a fixed square [1, T, C, H, H], [1, C, H, H] or [C, H, H] is supported",
            input.name(),
            shape.map(|(_, dims)| dims)
        )));
    }
    let input = ModelInput {
        name: input.name().to_string(),
        channels: channels as usize,
        dates: dates.map(|dates| dates as usize),
    };
    Ok((input, batched, height as usize))
}

fn model_shape(session: &Session, head: &ModelHead) -> Result<ModelShape> {
    let mut inputs = Vec::with_capacity(session.inputs().len());
    let mut layout = None;
    for outlet in session.inputs() {
        let (input, batched, size) = model_input(outlet)?;
        match layout {
            None => layout = Some((batched, size)),
            Some(first) if first != (batched, size) => {
                return Err(onnx_error(format!(
                    "input {} differs from the first input in its size or batch dimension",
                    input.name
                )));
            }
            Some(_) => {}
        }
        inputs.push(input);
    }
    let Some((batched, input_size)) = layout else {
        return Err(onnx_error("the model has no inputs"));
    };
    let head = match head {
        ModelHead::Raster { output_name } => {
            Head::Raster(raster_output(session, output_name.as_deref(), input_size)?)
        }
        ModelHead::Boxes(names) => {
            box_outputs(session, names, input_size)?;
            Head::Boxes(names.clone())
        }
    };
    Ok(ModelShape {
        inputs,
        batched,
        input_size,
        head,
    })
}

fn output_names(session: &Session) -> Vec<&str> {
    session
        .outputs()
        .iter()
        .map(|output| output.name())
        .collect()
}

fn named_output<'a>(session: &'a Session, name: &str) -> Result<&'a ort::value::Outlet> {
    session
        .outputs()
        .iter()
        .find(|output| output.name() == name)
        .ok_or_else(|| {
            onnx_error(format!(
                "the model has no output {name}, its outputs are {:?}",
                output_names(session)
            ))
        })
}

fn raster_output(
    session: &Session,
    output_name: Option<&str>,
    input_size: usize,
) -> Result<RasterOutput> {
    let output = match (output_name, session.outputs()) {
        (Some(name), _) => named_output(session, name)?,
        (None, [output]) => output,
        (None, _) => {
            return Err(onnx_error(format!(
                "the model has outputs {:?}, name the one to serve",
                output_names(session)
            )));
        }
    };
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
    let input = input_size as i64;
    let (channels, size) = match *dims {
        [_, k, h, w] if k >= 1 && h == w => (k as usize, h),
        [_, h, w] if h == w => (1, h),
        [_, k] if k >= 1 => (k as usize, 1),
        _ => {
            return Err(onnx_error(format!(
                "output {} has shape {dims:?}, [N, K, H, H], [N, H, H] or [N, K] is supported",
                output.name()
            )));
        }
    };
    let size = if size == -1 { input } else { size };
    if size < 1 || (size % input != 0 && input % size != 0) {
        return Err(onnx_error(format!(
            "output {} is {size} px against a {input_size} px input, a whole multiple or \
             fraction of the input is supported",
            output.name()
        )));
    }
    if is_integer(element) && channels != 1 {
        return Err(onnx_error(format!(
            "output {} has {channels} channels of integers, one channel of class codes is supported",
            output.name()
        )));
    }
    Ok(RasterOutput {
        name: output.name().to_string(),
        channels,
        element,
        #[cfg(feature = "cuda")]
        rank: dims.len(),
        size: size as usize,
    })
}

fn box_outputs(session: &Session, names: &BoxOutputs, input_size: usize) -> Result<()> {
    let outlet = |name: &str| -> Result<(TensorElementType, Vec<i64>)> {
        let output = named_output(session, name)?;
        let (element, dims) = tensor_outlet(output.dtype())
            .ok_or_else(|| onnx_error(format!("output {name} is not a tensor")))?;
        Ok((element, dims.to_vec()))
    };
    let (boxes, scores, labels) = (
        outlet(&names.boxes)?,
        outlet(&names.scores)?,
        outlet(&names.labels)?,
    );
    let boxes_fit = boxes.0 == TensorElementType::Float32 && matches!(boxes.1[..], [_, 4]);
    let scores_fit = scores.0 == TensorElementType::Float32 && scores.1.len() == 1;
    let labels_fit = matches!(
        labels.0,
        TensorElementType::Int64 | TensorElementType::Int32
    ) && labels.1.len() == 1;
    if !(boxes_fit && scores_fit && labels_fit) {
        return Err(onnx_error(format!(
            "outputs {} {boxes:?}, {} {scores:?} and {} {labels:?} must be f32 [N, 4] boxes, \
             f32 [N] scores and integer [N] labels",
            names.boxes, names.scores, names.labels
        )));
    }
    let Some(masks_name) = &names.masks else {
        return Ok(());
    };
    let masks = outlet(masks_name)?;
    let size = input_size as i64;
    let side_fits = |side: i64| side == size || side < 0;
    let masks_fit = masks.0 == TensorElementType::Float32
        && match masks.1[..] {
            [_, 1 | -1, height, width] | [_, height, width] => {
                side_fits(height) && side_fits(width)
            }
            _ => false,
        };
    if !masks_fit {
        return Err(onnx_error(format!(
            "output {masks_name} is {masks:?}, masks must be f32 [N, 1, {input_size}, \
             {input_size}] or [N, {input_size}, {input_size}], the input size"
        )));
    }
    Ok(())
}

fn raster_values(output: &DynValue, shape: &RasterOutput) -> Result<Vec<f32>> {
    let (dims, values): (Vec<i64>, Vec<f32>) = if shape.codes() {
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
    if values.len() != shape.len() {
        return Err(onnx_error(format!(
            "the model returned shape {dims:?}, expected {} channels of {} by {}",
            shape.channels, shape.size, shape.size
        )));
    }
    Ok(values)
}

fn integers(output: &DynValue) -> Result<Vec<i64>> {
    if let Ok((_, values)) = output.try_extract_tensor::<i64>() {
        return Ok(values.to_vec());
    }
    let (_, values) = output.try_extract_tensor::<i32>().map_err(onnx_error)?;
    Ok(values.iter().map(|&v| i64::from(v)).collect())
}

fn detections(
    outputs: &SessionOutputs,
    names: &BoxOutputs,
    input_size: usize,
) -> Result<Vec<Detection>> {
    let (box_dims, corners) = outputs[names.boxes.as_str()]
        .try_extract_tensor::<f32>()
        .map_err(onnx_error)?;
    let (_, scores) = outputs[names.scores.as_str()]
        .try_extract_tensor::<f32>()
        .map_err(onnx_error)?;
    let labels = integers(&outputs[names.labels.as_str()])?;
    if corners.len() != 4 * scores.len() || labels.len() != scores.len() {
        return Err(onnx_error(format!(
            "the model returned boxes {box_dims:?} against {} scores and {} labels",
            scores.len(),
            labels.len()
        )));
    }
    let plane = input_size * input_size;
    let masks: Vec<Option<Vec<f32>>> = match &names.masks {
        None => vec![None; scores.len()],
        Some(masks_name) => {
            let (mask_dims, values) = outputs[masks_name.as_str()]
                .try_extract_tensor::<f32>()
                .map_err(onnx_error)?;
            if values.len() != plane * scores.len() {
                return Err(onnx_error(format!(
                    "the model returned masks {mask_dims:?} against {} scores, each mask must \
                     be {input_size} by {input_size}",
                    scores.len()
                )));
            }
            values
                .chunks_exact(plane)
                .map(|mask| Some(mask.to_vec()))
                .collect()
        }
    };
    Ok(corners
        .as_chunks::<4>()
        .0
        .iter()
        .zip(scores)
        .zip(labels)
        .zip(masks)
        .map(|(((&corners, &score), label), mask)| Detection {
            corners,
            score,
            label,
            mask,
        })
        .collect())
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
    pub fn add_to(self, graph: &mut Graph, inputs: &[NodeId]) -> Result<NodeId> {
        if inputs.len() != self.shape.inputs.len() {
            return Err(onnx_error(format!(
                "the model takes {} inputs, the graph gives it {}",
                self.shape.inputs.len(),
                inputs.len()
            )));
        }
        let windows = ModelWindows { model: self };
        let next: Option<Box<dyn Transform>> = match &windows.model.shape.head {
            Head::Raster(_) if windows.model.config.overlap == 0 => None,
            Head::Raster(output) => Some(Box::new(BlendWindows {
                output_channels: output.channels,
                stride_px: windows.output_window_grid().stride_px(),
                domain: windows.model.domain(),
            })),
            Head::Boxes(_) => Some(Box::new(GatherBoxes {
                halo_px: windows.model.config.halo as usize,
            })),
        };
        let stacked: Vec<NodeId> = inputs
            .iter()
            .zip(&windows.model.shape.inputs)
            .map(|(node, input)| match input.dates {
                Some(dates) if dates > 1 => graph.add_fanin(
                    &vec![*node; dates],
                    Box::new(TimeStack {
                        steps: dates,
                        channels: input.channels,
                    }),
                ),
                _ => *node,
            })
            .collect();
        let node = match stacked.as_slice() {
            [input] => graph.add_transform(*input, Box::new(windows)),
            _ => graph.add_fanin(&stacked, Box::new(windows)),
        };
        Ok(match next {
            Some(element) => graph.add_transform(node, element),
            None => node,
        })
    }
}

fn tensor_pattern(channels: SetField<u16>, domain: Domain) -> TensorPattern {
    TensorPattern {
        dtype: SetField::one(TensorDtype::F32),
        channels,
        domain: SetField::one(domain),
        ..TensorPattern::default()
    }
}

// this block order is repeated in the cuda kernels pack_prediction and blend
const EAST_SOUTH_BLOCKS: [(usize, usize); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];

pub(crate) fn packed_channels(output_channels: usize) -> usize {
    EAST_SOUTH_BLOCKS.len() * (output_channels + 1)
}

fn output_absent(absent: &[bool], input_size: usize, output_size: usize) -> Vec<bool> {
    (0..output_size * output_size)
        .map(|cell| {
            let (row, col) = (cell / output_size, cell % output_size);
            if output_size >= input_size {
                let factor = output_size / input_size;
                return absent[(row / factor) * input_size + col / factor];
            }
            let factor = input_size / output_size;
            (0..factor).all(|dy| {
                (0..factor).all(|dx| absent[(row * factor + dy) * input_size + col * factor + dx])
            })
        })
        .collect()
}

fn pack_window(
    prediction: &[f32],
    absent: &[bool],
    channels: usize,
    grid: &WindowGrid,
) -> Vec<f32> {
    let (size, halo, kept, stride) = (grid.model_px, grid.halo, grid.kept_px(), grid.stride_px());
    let block_plane = stride * stride;
    let mut data = vec![0.0f32; packed_channels(channels) * block_plane];
    for (block, (east, south)) in EAST_SOUTH_BLOCKS.iter().enumerate() {
        let first_channel = block * (channels + 1);
        for y in 0..stride {
            for x in 0..stride {
                let (u, v) = (east * stride + x, south * stride + y);
                if u >= kept || v >= kept {
                    continue;
                }
                let window_index = (halo + v) * size + halo + u;
                if absent[window_index] {
                    continue;
                }
                let weight = grid.weight(u) * grid.weight(v);
                let cell = y * stride + x;
                for c in 0..channels {
                    data[(first_channel + c) * block_plane + cell] =
                        prediction[c * size * size + window_index] * weight;
                }
                data[(first_channel + channels) * block_plane + cell] = weight;
            }
        }
    }
    data
}

fn crop_window(
    prediction: &[f32],
    absent: &[bool],
    channels: usize,
    grid: &WindowGrid,
) -> Vec<f32> {
    let (size, halo) = (grid.model_px, grid.halo);
    let mut data = Vec::with_capacity(channels * grid.kept_px() * grid.kept_px());
    for c in 0..channels {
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

struct ModelWindows {
    model: OnnxModel,
}

// torchvision's mask r-cnn thresholds mask pixels at 0.5
const MASK_THRESHOLD: f32 = 0.5;

fn mask_outline(
    mask: &[f32],
    absent: &[bool],
    size: usize,
    window: &Bbox,
    resolution: f64,
) -> Option<FeatureGeometry> {
    let cells = mask
        .iter()
        .zip(absent)
        .map(|(&probability, &absent)| {
            if probability >= MASK_THRESHOLD && !absent {
                1.0
            } else {
                f64::NAN
            }
        })
        .collect();
    let raster = Raster::from_vec(size, size, cells, 1.0, f64::NAN)
        .expect("a mask holds one value per input pixel");
    let mut polygons: Vec<Polygon> = polygonize(&raster)
        .iter()
        .map(|region| {
            // terrano's ring vertices are whole cell corners, column then row
            let mut rings = region.rings.iter().map(|ring| {
                Ring::new(
                    ring.iter()
                        .map(|&(column, row)| {
                            Coord::new(
                                window.min_x + column * resolution,
                                window.max_y - row * resolution,
                            )
                        })
                        .collect(),
                )
            });
            let exterior = rings.next().expect("terrano puts the exterior first");
            Polygon::new(exterior, rings.collect())
        })
        .collect();
    match polygons.len() {
        0 => None,
        1 => Some(FeatureGeometry::Polygon(polygons.remove(0))),
        _ => Some(FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons))),
    }
}

impl ModelWindows {
    fn input_window_grid(&self) -> WindowGrid {
        WindowGrid {
            model_px: self.model.shape.input_size,
            halo: self.model.config.halo as usize,
            overlap: self.model.config.overlap as usize,
        }
    }

    fn output_window_grid(&self) -> WindowGrid {
        let (input_size, output_size) =
            (self.model.shape.input_size, self.model.shape.output_size());
        let to_output = |px: u32| px as usize * output_size / input_size;
        WindowGrid {
            model_px: output_size,
            halo: to_output(self.model.config.halo),
            overlap: to_output(self.model.config.overlap),
        }
    }

    fn input_resolution(&self, output_resolution: f64) -> f64 {
        output_resolution * self.model.shape.output_size() as f64
            / self.model.shape.input_size as f64
    }

    fn raster_channels(&self, output: &RasterOutput) -> usize {
        if self.model.config.overlap == 0 {
            output.channels
        } else {
            packed_channels(output.channels)
        }
    }

    fn windows_identity(&self) -> String {
        let c = &self.model.config;
        format!(
            "OnnxModel path={} {} provider={:?} mean={:?} standard_deviation={:?} halo={} overlap={} resolution={:?} head={:?}",
            c.path.display(),
            file_stamp(&c.path),
            c.provider,
            c.mean,
            c.standard_deviation,
            c.halo,
            c.overlap,
            c.resolution,
            c.head
        )
    }

    fn windows_constraint(&self, input_channels: SetField<u16>) -> Constraint {
        let domain = self.model.domain();
        let input = CapsSet::one(CapsPattern::Tensor(tensor_pattern(input_channels, domain)));
        match &self.model.shape.head {
            Head::Raster(output) => Constraint::Derived {
                input,
                passthrough: FieldMask {
                    crs: true,
                    resolution: output.size == self.model.shape.input_size,
                    ..FieldMask::default()
                },
                output: CapsPattern::Tensor(TensorPattern {
                    chunk_px: SetField::one(self.output_window_grid().stride_px() as u32),
                    ..tensor_pattern(SetField::one(self.raster_channels(output) as u16), domain)
                }),
            },
            Head::Boxes(_) => Constraint::Derived {
                input,
                passthrough: FieldMask {
                    crs: true,
                    resolution: true,
                    ..FieldMask::default()
                },
                output: CapsPattern::Vector(VectorPattern {
                    chunk_px: SetField::one(self.input_window_grid().kept_px() as u32),
                    ..VectorPattern::default()
                }),
            },
        }
    }

    fn scaled_grid(&self, input: &GridSpec) -> GridSpec {
        GridSpec {
            base_resolution: input.base_resolution * self.model.shape.input_size as f64
                / self.model.shape.output_size() as f64,
            ..*input
        }
    }

    fn input_request(&self, out: &WindowReq) -> WindowReq {
        let resolution = self.input_resolution(out.resolution);
        let window = self.input_window_grid().input_window(&out.bbox, resolution);
        out.with_window(window, resolution)
    }

    fn input_spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        let grid = self.input_window_grid();
        dirty.expand((grid.kept_px() + grid.halo) as f64 * self.input_resolution(resolution))
    }

    fn compute_windows(&self, out: &WindowReq, inputs: &[&Chunk]) -> Result<Chunk> {
        let tensors: Vec<&TensorChunk> = inputs
            .iter()
            .map(|input| input.tensor())
            .collect::<Result<_>>()?;
        let crs = tensors[0].crs.clone();
        let resolution = self.input_resolution(out.resolution);
        let coarse = resolution > 2.0 * self.model.config.resolution;
        let window = self.input_window_grid().input_window(&out.bbox, resolution);
        match &self.model.shape.head {
            Head::Raster(output) => {
                let channels = self.raster_channels(output);
                let data = if coarse {
                    let absent_value = if self.model.config.overlap == 0 {
                        f32::NAN
                    } else {
                        0.0
                    };
                    let stride = self.output_window_grid().stride_px();
                    self.filled(channels * stride * stride, absent_value)?
                } else {
                    self.predict_raster(output, &self.windows(&tensors, &window)?)?
                };
                Ok(Chunk::Tensor(TensorChunk {
                    data,
                    channels: channels as u16,
                    bbox: out.bbox,
                    resolution: out.resolution,
                    crs,
                }))
            }
            Head::Boxes(names) => {
                let features = if coarse {
                    Vec::new()
                } else {
                    let windows = self.windows(&tensors, &window)?;
                    let (detections, absent) = self.detect(names, &windows)?;
                    self.box_features(names, &detections, &absent, &window, resolution)
                };
                Ok(Chunk::Vector(VectorChunk::new(
                    features,
                    out.bbox,
                    out.resolution,
                    crs,
                )))
            }
        }
    }

    fn windows(&self, tensors: &[&TensorChunk], window: &Bbox) -> Result<Vec<TensorChunk>> {
        let size = self.model.shape.input_size;
        tensors
            .iter()
            .map(|tensor| {
                let cropped = tensor.crop_to(window)?;
                if cropped.width() != size || cropped.height() != size {
                    return Err(onnx_error(format!(
                        "the input window is {} by {} px, the model takes {size} by {size}",
                        cropped.width(),
                        cropped.height()
                    )));
                }
                Ok(cropped)
            })
            .collect()
    }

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

    fn normalize(&self, windows: &[TensorChunk]) -> (Vec<Vec<f32>>, Vec<bool>) {
        let plane = self.model.shape.input_size * self.model.shape.input_size;
        let mut absent = vec![false; plane];
        let mut normalized = Vec::with_capacity(windows.len());
        let mut first_channel = 0;
        for (input, window) in self.model.shape.inputs.iter().zip(windows) {
            let values = window.system();
            let mut scaled = vec![0.0f32; values.len()];
            for c in 0..input.link_channels() {
                let (mean, standard_deviation) = (
                    self.model.config.mean[first_channel + c % input.channels],
                    self.model.config.standard_deviation[first_channel + c % input.channels],
                );
                for i in 0..plane {
                    let value = values[c * plane + i];
                    if value.is_nan() {
                        absent[i] = true;
                    } else {
                        scaled[c * plane + i] = (value - mean) / standard_deviation;
                    }
                }
            }
            first_channel += input.channels;
            normalized.push(scaled);
        }
        (normalized, absent)
    }

    #[cfg(feature = "cuda")]
    fn normalize_on_device(
        &self,
        cuda: &CudaRun,
        windows: &[TensorChunk],
    ) -> Result<(Vec<CudaSlice<f32>>, CudaSlice<u8>)> {
        let plane = self.model.shape.input_size * self.model.shape.input_size;
        let mut absent = cuda.device.zeroed_mask(plane)?;
        let normalized = windows
            .iter()
            .zip(&cuda.mean)
            .zip(&cuda.standard_deviation)
            .map(|((window, mean), standard_deviation)| {
                cuda.device
                    .normalize(window.cuda().0, mean, standard_deviation, &mut absent)
            })
            .collect::<Result<_>>()?;
        Ok((normalized, absent))
    }

    fn predict_raster(&self, output: &RasterOutput, windows: &[TensorChunk]) -> Result<TensorData> {
        let grid = self.output_window_grid();
        let input_size = self.model.shape.input_size;
        #[cfg(feature = "cuda")]
        if let Some(cuda) = &self.model.cuda {
            let device = &cuda.device;
            let (normalized, absent) = self.normalize_on_device(cuda, windows)?;
            let prediction = self.model.run_raster_on_device(cuda, output, &normalized)?;
            let absent = device.absent_at_output(&absent, input_size, output.size)?;
            let data = if grid.overlap == 0 {
                device.crop_prediction(&prediction, &absent, output.channels, &grid)?
            } else {
                device.pack_prediction(&prediction, &absent, output.channels, &grid)?
            };
            return Ok(TensorData::Cuda {
                values: Arc::new(data),
                device: device.clone(),
            });
        }
        let (normalized, absent) = self.normalize(windows);
        let prediction = self.model.run_raster(output, &normalized)?;
        let absent = output_absent(&absent, input_size, output.size);
        Ok(TensorData::System(if grid.overlap == 0 {
            crop_window(&prediction, &absent, output.channels, &grid)
        } else {
            pack_window(&prediction, &absent, output.channels, &grid)
        }))
    }

    fn detect(
        &self,
        names: &BoxOutputs,
        windows: &[TensorChunk],
    ) -> Result<(Vec<Detection>, Vec<bool>)> {
        #[cfg(feature = "cuda")]
        if let Some(cuda) = &self.model.cuda {
            let (normalized, absent) = self.normalize_on_device(cuda, windows)?;
            let detections = self.model.run_boxes_on_device(cuda, names, &normalized)?;
            let absent = cuda.device.download(&absent)?;
            return Ok((detections, absent.into_iter().map(|a| a != 0).collect()));
        }
        let (normalized, absent) = self.normalize(windows);
        Ok((self.model.run_boxes(names, &normalized)?, absent))
    }

    fn box_features(
        &self,
        names: &BoxOutputs,
        detections: &[Detection],
        absent: &[bool],
        window: &Bbox,
        resolution: f64,
    ) -> Vec<VectorFeature> {
        let grid = self.input_window_grid();
        let size = grid.model_px;
        let kept = grid.halo as f32..(grid.halo + grid.kept_px()) as f32;
        let x = |px: f32| window.min_x + f64::from(px) * resolution;
        let y = |px: f32| window.max_y - f64::from(px) * resolution;
        detections
            .iter()
            .enumerate()
            .filter_map(|(index, detection)| {
                let [x1, y1, x2, y2] = detection.corners;
                let (centre_x, centre_y) = ((x1 + x2) / 2.0, (y1 + y2) / 2.0);
                let in_this_window = kept.contains(&centre_x) && kept.contains(&centre_y);
                if detection.score < names.threshold
                    || !in_this_window
                    || absent[centre_y as usize * size + centre_x as usize]
                {
                    return None;
                }
                let geometry = match &detection.mask {
                    None => FeatureGeometry::Polygon(Polygon::new(
                        Ring::new(vec![
                            Coord::new(x(x1), y(y2)),
                            Coord::new(x(x2), y(y2)),
                            Coord::new(x(x2), y(y1)),
                            Coord::new(x(x1), y(y1)),
                            Coord::new(x(x1), y(y2)),
                        ]),
                        Vec::new(),
                    )),
                    Some(mask) => mask_outline(mask, absent, size, window, resolution)?,
                };
                let mut id = Fnv1a::new();
                for word in [
                    window.min_x.to_bits(),
                    window.max_y.to_bits(),
                    resolution.to_bits(),
                    index as u64,
                ] {
                    id.update(&word.to_le_bytes());
                }
                Some(VectorFeature {
                    id: id.finish(),
                    geometry,
                    properties: HashMap::from([
                        ("class".to_string(), Value::from(detection.label)),
                        ("score".to_string(), Value::from(f64::from(detection.score))),
                    ]),
                })
            })
            .collect()
    }
}

impl Transform for ModelWindows {
    fn identity(&self) -> String {
        self.windows_identity()
    }

    fn constraint(&self) -> Constraint {
        self.windows_constraint(SetField::one(
            self.model.shape.inputs[0].link_channels() as u16
        ))
    }

    fn output_grid(
        &self,
        input: &GridSpec,
        input_extent: Option<Bbox>,
    ) -> Result<(GridSpec, Option<Bbox>)> {
        Ok((self.scaled_grid(input), input_extent))
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(self.input_request(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(self.input_spread(dirty, resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        self.compute_windows(out, &[input])
    }
}

impl Fanin for ModelWindows {
    fn identity(&self) -> String {
        self.windows_identity()
    }

    fn constraint(&self) -> Constraint {
        // fan-in constraints apply to every input link, and the model's inputs differ in channel count
        self.windows_constraint(SetField::Any)
    }

    fn configure(&mut self, inputs: &[FaninInput], _output: &Caps) -> Result<()> {
        for (link, input) in inputs.iter().zip(&self.model.shape.inputs) {
            let channels = usize::from(link.caps.tensor().channels);
            if channels != input.link_channels() {
                return Err(onnx_error(format!(
                    "model input {} takes {} channels, the graph gives it {channels}",
                    input.name,
                    input.link_channels()
                )));
            }
        }
        Ok(())
    }

    fn output_grid(&self, inputs: &[GridSpec]) -> GridSpec {
        self.scaled_grid(&inputs[0])
    }

    fn plan(&self, out: &WindowReq, _k: usize) -> WindowReq {
        self.input_request(out)
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        self.input_spread(dirty, resolution)
    }

    fn compute(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        self.compute_windows(out, &inputs.iter().collect::<Vec<_>>())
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
                SetField::one(packed_channels(self.output_channels) as u16),
                self.domain,
            ))),
            passthrough: FieldMask {
                crs: true,
                resolution: true,
                chunk_px: true,
                bands: false,
                dtypes: false,
                value_kinds: false,
                masked: false,
            },
            output: CapsPattern::Tensor(tensor_pattern(
                SetField::one(self.output_channels as u16),
                self.domain,
            )),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        let cell = self.stride_px as f64 * out.resolution;
        let windows = Bbox {
            min_x: out.bbox.min_x - cell,
            max_y: out.bbox.max_y + cell,
            ..out.bbox
        };
        Ok(out.with_window(windows, out.resolution))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(self.stride_px as f64 * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.tensor()?.crop_to(&self.plan(out)?.bbox)?;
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
                crs: input.crs.clone(),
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
            crs: input.crs.clone(),
        }))
    }
}

struct GatherBoxes {
    halo_px: usize,
}

impl Transform for GatherBoxes {
    fn identity(&self) -> String {
        format!("GatherBoxes halo_px={}", self.halo_px)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::any_vector())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(out.with_window(
            out.bbox.expand(self.halo_px as f64 * out.resolution),
            out.resolution,
        ))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(self.halo_px as f64 * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        Ok(Chunk::Vector(input.vector()?.crop_to(&out.bbox)))
    }
}
