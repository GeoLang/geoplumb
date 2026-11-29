use std::fmt;
use std::sync::Arc;

use cudarc::driver::{
    CudaContext, CudaFunction, CudaSlice, CudaStream, LaunchConfig, PushKernelArg,
};

use crate::chunk::WindowCopy;
use crate::error::{Error, Result};

const BLOCK_SIDE: u32 = 16;

pub struct CudaDevice {
    stream: Arc<CudaStream>,
    copy_window: CudaFunction,
    fill: CudaFunction,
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
        Ok(CudaDevice {
            stream,
            copy_window: module.load_function("copy_window").map_err(cuda_error)?,
            fill: module.load_function("fill").map_err(cuda_error)?,
        })
    }

    pub(crate) fn upload(&self, values: &[f32]) -> Result<CudaSlice<f32>> {
        self.stream.clone_htod(values).map_err(cuda_error)
    }

    pub(crate) fn download(&self, values: &CudaSlice<f32>) -> Result<Vec<f32>> {
        self.stream.clone_dtoh(values).map_err(cuda_error)
    }

    pub(crate) fn nan_buffer(&self, len: usize) -> Result<CudaSlice<f32>> {
        if len == 0 {
            return self.stream.null().map_err(cuda_error);
        }
        let len_word = kernel_word(len)?;
        let mut values = unsafe { self.stream.alloc::<f32>(len) }.map_err(cuda_error)?;
        let nan = f32::NAN;
        let mut launch = self.stream.launch_builder(&self.fill);
        launch.arg(&mut values).arg(&nan).arg(&len_word);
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
}
