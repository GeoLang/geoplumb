use std::fmt;
use std::sync::Arc;

use cudarc::driver::{
    CudaContext, CudaFunction, CudaSlice, CudaStream, DevicePtrMut, DeviceRepr, LaunchConfig,
    PushKernelArg,
};

use crate::chunk::WindowCopy;
use crate::elements::onnx::{WindowGrid, packed_channels};
use crate::elements::tensor::ClassRule;
use crate::error::{Error, Result};

const BLOCK_SIDE: u32 = 16;

pub struct CudaDevice {
    stream: Arc<CudaStream>,
    copy_window: CudaFunction,
    fill: CudaFunction,
    normalize: CudaFunction,
    absent_at_output: CudaFunction,
    crop_prediction: CudaFunction,
    pack_prediction: CudaFunction,
    blend: CudaFunction,
    classes: CudaFunction,
    codes_i64_to_float: CudaFunction,
    codes_i32_to_float: CudaFunction,
    codes_u8_to_float: CudaFunction,
}

pub(crate) trait ClassCode: DeviceRepr {
    fn conversion(device: &CudaDevice) -> &CudaFunction;
}

impl ClassCode for i64 {
    fn conversion(device: &CudaDevice) -> &CudaFunction {
        &device.codes_i64_to_float
    }
}

impl ClassCode for i32 {
    fn conversion(device: &CudaDevice) -> &CudaFunction {
        &device.codes_i32_to_float
    }
}

impl ClassCode for u8 {
    fn conversion(device: &CudaDevice) -> &CudaFunction {
        &device.codes_u8_to_float
    }
}

impl fmt::Debug for CudaDevice {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CudaDevice")
            .field("ordinal", &self.stream.context().ordinal())
            .finish_non_exhaustive()
    }
}

fn cuda_error(detail: impl fmt::Debug) -> Error {
    Error::Gpu(format!("cuda: {detail:?}"))
}

fn kernel_word(value: usize) -> Result<u32> {
    u32::try_from(value)
        .map_err(|_| Error::Gpu(format!("cuda: {value} exceeds the 32 bit kernel indices")))
}

fn square_grid(side: u32) -> LaunchConfig {
    LaunchConfig {
        grid_dim: (side.div_ceil(BLOCK_SIDE), side.div_ceil(BLOCK_SIDE), 1),
        block_dim: (BLOCK_SIDE, BLOCK_SIDE, 1),
        shared_mem_bytes: 0,
    }
}

impl CudaDevice {
    pub fn open(ordinal: usize) -> Result<CudaDevice> {
        // cudarc panics on its first call into a missing libcuda or libnvrtc
        let libraries_present = unsafe {
            cudarc::driver::sys::is_culib_present() && cudarc::nvrtc::sys::is_culib_present()
        };
        if !libraries_present {
            return Err(Error::Gpu(
                "cuda: libcuda or libnvrtc is not on the library path".into(),
            ));
        }
        let context = CudaContext::new(ordinal).map_err(cuda_error)?;
        let stream = context.new_stream().map_err(cuda_error)?;
        let ptx = cudarc::nvrtc::compile_ptx(include_str!("kernels.cu")).map_err(cuda_error)?;
        let module = context.load_module(ptx).map_err(cuda_error)?;
        let function = |name: &str| module.load_function(name).map_err(cuda_error);
        Ok(CudaDevice {
            copy_window: function("copy_window")?,
            fill: function("fill")?,
            normalize: function("normalize")?,
            absent_at_output: function("absent_at_output")?,
            crop_prediction: function("crop_prediction")?,
            pack_prediction: function("pack_prediction")?,
            blend: function("blend")?,
            classes: function("classes")?,
            codes_i64_to_float: function("codes_i64_to_float")?,
            codes_i32_to_float: function("codes_i32_to_float")?,
            codes_u8_to_float: function("codes_u8_to_float")?,
            stream,
        })
    }

    pub(crate) fn stream(&self) -> &Arc<CudaStream> {
        &self.stream
    }

    // every caller writes each element before anything reads it
    pub(crate) fn unwritten<T: DeviceRepr>(&self, len: usize) -> Result<CudaSlice<T>> {
        unsafe { self.stream.alloc::<T>(len) }.map_err(cuda_error)
    }

    pub(crate) fn zeroed_mask(&self, len: usize) -> Result<CudaSlice<u8>> {
        self.stream.alloc_zeros(len).map_err(cuda_error)
    }

    pub(crate) fn upload(&self, values: &[f32]) -> Result<CudaSlice<f32>> {
        self.stream.clone_htod(values).map_err(cuda_error)
    }

    pub(crate) fn download<T: DeviceRepr>(&self, values: &CudaSlice<T>) -> Result<Vec<T>> {
        self.stream.clone_dtoh(values).map_err(cuda_error)
    }

    pub(crate) unsafe fn copied_from_raw<T: DeviceRepr>(
        &self,
        source: u64,
        len: usize,
    ) -> Result<CudaSlice<T>> {
        let mut copy = self.unwritten::<T>(len)?;
        {
            let (destination, _destination_sync) = copy.device_ptr_mut(&self.stream);
            unsafe {
                cudarc::driver::result::memcpy_dtod_async(
                    destination,
                    source,
                    len * size_of::<T>(),
                    self.stream.cu_stream(),
                )
            }
            .map_err(cuda_error)?;
        }
        Ok(copy)
    }

    pub(crate) fn filled_buffer(&self, len: usize, value: f32) -> Result<CudaSlice<f32>> {
        if len == 0 {
            return self.stream.null().map_err(cuda_error);
        }
        let len_word = kernel_word(len)?;
        let mut values = self.unwritten(len)?;
        let mut launch = self.stream.launch_builder(&self.fill);
        launch.arg(&mut values).arg(&value).arg(&len_word);
        unsafe { launch.launch(LaunchConfig::for_num_elems(len_word)) }.map_err(cuda_error)?;
        Ok(values)
    }

    pub(crate) fn copy_window(
        &self,
        source: &CudaSlice<f32>,
        destination: &mut CudaSlice<f32>,
        copy: &WindowCopy,
    ) -> Result<()> {
        if copy.cols == 0 || copy.rows == 0 || copy.channels == 0 {
            return Ok(());
        }
        assert!(
            copy.source_col0 + copy.cols <= copy.source_cols
                && copy.source_row0 + copy.rows <= copy.source_rows
                && copy.destination_col0 + copy.cols <= copy.destination_cols
                && copy.destination_row0 + copy.rows <= copy.destination_rows
                && source.len() == copy.channels * copy.source_cols * copy.source_rows
                && destination.len()
                    == copy.channels * copy.destination_cols * copy.destination_rows,
            "window copy outside its buffers"
        );
        let words = [
            copy.source_cols,
            copy.source_rows,
            copy.destination_cols,
            copy.destination_rows,
            copy.source_col0,
            copy.source_row0,
            copy.destination_col0,
            copy.destination_row0,
            copy.cols,
            copy.rows,
        ]
        .into_iter()
        .map(kernel_word)
        .collect::<Result<Vec<u32>>>()?;
        let config = LaunchConfig {
            grid_dim: (
                kernel_word(copy.cols)?.div_ceil(BLOCK_SIDE),
                kernel_word(copy.rows)?.div_ceil(BLOCK_SIDE),
                kernel_word(copy.channels)?,
            ),
            block_dim: (BLOCK_SIDE, BLOCK_SIDE, 1),
            shared_mem_bytes: 0,
        };
        let mut launch = self.stream.launch_builder(&self.copy_window);
        launch.arg(source).arg(destination);
        for word in &words {
            launch.arg(word);
        }
        unsafe { launch.launch(config) }.map_err(cuda_error)?;
        Ok(())
    }

    pub(crate) fn normalize(
        &self,
        window: &CudaSlice<f32>,
        mean: &CudaSlice<f32>,
        standard_deviation: &CudaSlice<f32>,
        absent: &mut CudaSlice<u8>,
    ) -> Result<CudaSlice<f32>> {
        let plane = absent.len();
        let planes = window.len() / plane;
        assert!(
            window.len() == planes * plane && planes.is_multiple_of(mean.len()),
            "window, mask and mean disagree in size"
        );
        let mut values = self.unwritten(window.len())?;
        let (channels_word, planes_word, plane_word) = (
            kernel_word(mean.len())?,
            kernel_word(planes)?,
            kernel_word(plane)?,
        );
        let mut launch = self.stream.launch_builder(&self.normalize);
        launch
            .arg(window)
            .arg(mean)
            .arg(standard_deviation)
            .arg(&mut values)
            .arg(absent)
            .arg(&channels_word)
            .arg(&planes_word)
            .arg(&plane_word);
        unsafe { launch.launch(LaunchConfig::for_num_elems(plane_word)) }.map_err(cuda_error)?;
        Ok(values)
    }

    pub(crate) fn absent_at_output(
        &self,
        absent: &CudaSlice<u8>,
        input_size: usize,
        output_size: usize,
    ) -> Result<CudaSlice<u8>> {
        let mut output_absent = self.unwritten(output_size * output_size)?;
        let (input_word, output_word) = (kernel_word(input_size)?, kernel_word(output_size)?);
        let mut launch = self.stream.launch_builder(&self.absent_at_output);
        launch
            .arg(absent)
            .arg(&mut output_absent)
            .arg(&input_word)
            .arg(&output_word);
        unsafe { launch.launch(square_grid(output_word)) }.map_err(cuda_error)?;
        Ok(output_absent)
    }

    pub(crate) fn crop_prediction(
        &self,
        prediction: &CudaSlice<f32>,
        absent: &CudaSlice<u8>,
        channels: usize,
        grid: &WindowGrid,
    ) -> Result<CudaSlice<f32>> {
        let kept = grid.kept_px();
        let mut cropped = self.unwritten(channels * kept * kept)?;
        let (channels, size, halo) = (
            kernel_word(channels)?,
            kernel_word(grid.model_px)?,
            kernel_word(grid.halo)?,
        );
        let mut launch = self.stream.launch_builder(&self.crop_prediction);
        launch
            .arg(prediction)
            .arg(absent)
            .arg(&mut cropped)
            .arg(&channels)
            .arg(&size)
            .arg(&halo);
        unsafe { launch.launch(square_grid(kernel_word(kept)?)) }.map_err(cuda_error)?;
        Ok(cropped)
    }

    pub(crate) fn pack_prediction(
        &self,
        prediction: &CudaSlice<f32>,
        absent: &CudaSlice<u8>,
        channels: usize,
        grid: &WindowGrid,
    ) -> Result<CudaSlice<f32>> {
        let stride = grid.stride_px();
        let mut packed = self.unwritten(packed_channels(channels) * stride * stride)?;
        let (channels, size, halo, overlap, stride) = (
            kernel_word(channels)?,
            kernel_word(grid.model_px)?,
            kernel_word(grid.halo)?,
            kernel_word(grid.overlap)?,
            kernel_word(stride)?,
        );
        let mut launch = self.stream.launch_builder(&self.pack_prediction);
        launch
            .arg(prediction)
            .arg(absent)
            .arg(&mut packed)
            .arg(&channels)
            .arg(&size)
            .arg(&halo)
            .arg(&overlap)
            .arg(&stride);
        unsafe { launch.launch(square_grid(stride)) }.map_err(cuda_error)?;
        Ok(packed)
    }

    pub(crate) fn blend(
        &self,
        packed: &CudaSlice<f32>,
        channels: usize,
        stride: usize,
    ) -> Result<CudaSlice<f32>> {
        let mut blended = self.unwritten(channels * stride * stride)?;
        let (channels, stride) = (kernel_word(channels)?, kernel_word(stride)?);
        let mut launch = self.stream.launch_builder(&self.blend);
        launch
            .arg(packed)
            .arg(&mut blended)
            .arg(&channels)
            .arg(&stride);
        unsafe { launch.launch(square_grid(stride)) }.map_err(cuda_error)?;
        Ok(blended)
    }

    pub(crate) fn classes(
        &self,
        scores: &CudaSlice<f32>,
        channels: usize,
        rule: ClassRule,
    ) -> Result<CudaSlice<f32>> {
        let plane = scores.len() / channels;
        let mut classes = self.unwritten(plane)?;
        let (rule, threshold): (u32, f32) = match rule {
            ClassRule::SigmoidThreshold(threshold) => (0, threshold),
            ClassRule::Argmax => (1, 0.0),
            ClassRule::Codes => (2, 0.0),
        };
        let (channels, plane) = (kernel_word(channels)?, kernel_word(plane)?);
        let mut launch = self.stream.launch_builder(&self.classes);
        launch
            .arg(scores)
            .arg(&mut classes)
            .arg(&channels)
            .arg(&plane)
            .arg(&rule)
            .arg(&threshold);
        unsafe { launch.launch(LaunchConfig::for_num_elems(plane)) }.map_err(cuda_error)?;
        Ok(classes)
    }

    pub(crate) fn codes_to_float<T: ClassCode>(
        &self,
        codes: &CudaSlice<T>,
    ) -> Result<CudaSlice<f32>> {
        let mut values = self.unwritten(codes.len())?;
        let len = kernel_word(codes.len())?;
        let mut launch = self.stream.launch_builder(T::conversion(self));
        launch.arg(codes).arg(&mut values).arg(&len);
        unsafe { launch.launch(LaunchConfig::for_num_elems(len)) }.map_err(cuda_error)?;
        Ok(values)
    }
}
