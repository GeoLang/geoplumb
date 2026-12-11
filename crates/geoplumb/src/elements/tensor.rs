//! tensor elements, pure rust. `ToTensor` scales raster bands into CHW f32
//! channels, `TensorConv` runs a 3x3 kernel per channel with one pixel of
//! halo, `ToRaster` hands channels back as raster bands

use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Domain, Dtype, FieldMask,
    RasterPattern, SetField, TensorDtype, TensorPattern, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk, TensorChunk, TensorData};
use crate::element::{Adapter, Transform};
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::{Raster, SampleGrid, TypedBand};

/// fields a raster to tensor transform carries over: the common fields plus
/// the plane count, which couples raster bands to tensor channels so a band
/// demand narrows a channel count and vice versa
fn cross_kind_passthrough() -> FieldMask {
    FieldMask {
        crs: true,
        chunk_px: true,
        bands: true,
        dtypes: false,
        resolution: false,
        value_kinds: false,
        masked: false,
    }
}

/// raster bands to tensor channels: channel `i` is band `i` scaled and
/// offset, the usual model normalization. the number of scales fixes the
/// output channel count, so the input must have exactly that many bands
pub struct ToTensor {
    pub scales: Vec<f32>,
    pub offsets: Vec<f32>,
}

fn raster_to_tensor(channels: SetField<u16>) -> Constraint {
    Constraint::Derived {
        input: CapsSet::one(CapsPattern::Raster(RasterPattern::default())),
        passthrough: cross_kind_passthrough(),
        output: CapsPattern::Tensor(TensorPattern {
            dtype: SetField::one(TensorDtype::F32),
            channels,
            ..TensorPattern::default()
        }),
    }
}

impl ToTensor {
    pub fn adapter() -> Adapter {
        Adapter {
            template: raster_to_tensor(SetField::Any),
            build: Box::new(|target| {
                let CapsPattern::Tensor(tensor) = target else {
                    return None;
                };
                let SetField::OneOf(channels) = &tensor.channels else {
                    return None;
                };
                let channels = usize::from(*channels.first()?);
                Some(Box::new(ToTensor {
                    scales: vec![1.0; channels],
                    offsets: vec![0.0; channels],
                }) as Box<dyn Transform>)
            }),
        }
    }
}

impl Transform for ToTensor {
    fn identity(&self) -> String {
        format!(
            "ToTensor scales={:?} offsets={:?}",
            self.scales, self.offsets
        )
    }

    fn constraint(&self) -> Constraint {
        raster_to_tensor(SetField::one(self.scales.len() as u16))
    }

    fn configure(
        &mut self,
        _input: &Caps,
        _input_extent: Option<Bbox>,
        _output: &Caps,
    ) -> Result<()> {
        if self.scales.len() != self.offsets.len() {
            return Err(Error::Source(format!(
                "to tensor: {} scales against {} offsets",
                self.scales.len(),
                self.offsets.len()
            )));
        }
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let channels = self.scales.len();
        if input.bands.band_count() != channels {
            return Err(Error::Source(format!(
                "to tensor: {} bands into {channels} channels",
                input.bands.band_count()
            )));
        }
        let plane = input.width() * input.height();
        let mut data = vec![f32::NAN; channels * plane];
        for (c, band) in input.bands.bands().iter().enumerate() {
            let (scale, offset) = (self.scales[c], self.offsets[c]);
            let band = band.to_raster();
            for (i, v) in band.data().iter().enumerate() {
                data[c * plane + i] = *v as f32 * scale + offset;
            }
        }
        Ok(Chunk::Tensor(TensorChunk {
            data: TensorData::System(data),
            channels: channels as u16,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}

/// 3x3 convolution per channel, kernel rows top to bottom. a tap on a NaN
/// or off the input window contributes nothing, zero padding, but a NaN
/// center leaves the output cell NaN
pub struct TensorConv {
    pub kernel: [[f32; 3]; 3],
}

impl Transform for TensorConv {
    fn identity(&self) -> String {
        format!("TensorConv kernel={:?}", self.kernel)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::one(CapsPattern::Tensor(TensorPattern::default())))
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(out.with_window(out.bbox.expand(out.resolution), out.resolution))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.tensor()?;
        let ConvolutionWindow {
            input_cols: in_cols,
            input_rows: in_rows,
            col0,
            row0,
            output_cols: cols,
            output_rows: rows,
        } = ConvolutionWindow::new(out, input);
        let channels = input.channels as usize;
        let values = input.system();
        let mut data = vec![f32::NAN; channels * cols * rows];
        for c in 0..channels {
            let plane = c * in_cols * in_rows;
            let tap = |r: isize, col: isize| -> f32 {
                if r < 0 || col < 0 || r >= in_rows as isize || col >= in_cols as isize {
                    return f32::NAN;
                }
                values[plane + r as usize * in_cols + col as usize]
            };
            for row in 0..rows {
                for col in 0..cols {
                    let (r, cl) = (row0 + row as isize, col0 + col as isize);
                    if tap(r, cl).is_nan() {
                        continue;
                    }
                    let mut sum = 0.0f32;
                    for (ky, kernel_row) in self.kernel.iter().enumerate() {
                        for (kx, weight) in kernel_row.iter().enumerate() {
                            let v = tap(r + ky as isize - 1, cl + kx as isize - 1);
                            if !v.is_nan() {
                                sum += v * weight;
                            }
                        }
                    }
                    data[c * cols * rows + row * cols + col] = sum;
                }
            }
        }
        Ok(Chunk::Tensor(TensorChunk {
            data: TensorData::System(data),
            channels: input.channels,
            bbox: out.bbox,
            resolution: out.resolution,
            crs: input.crs.clone(),
        }))
    }
}

pub(crate) struct ConvolutionWindow {
    pub input_cols: usize,
    pub input_rows: usize,
    pub col0: isize,
    pub row0: isize,
    pub output_cols: usize,
    pub output_rows: usize,
}

impl ConvolutionWindow {
    pub(crate) fn new(out: &WindowReq, input: &TensorChunk) -> ConvolutionWindow {
        let res = out.resolution;
        ConvolutionWindow {
            input_cols: input.width(),
            input_rows: input.height(),
            col0: ((out.bbox.min_x - input.bbox.min_x) / res).round() as isize,
            row0: ((input.bbox.max_y - out.bbox.max_y) / res).round() as isize,
            output_cols: (out.bbox.width() / res).round() as usize,
            output_rows: (out.bbox.height() / res).round() as usize,
        }
    }
}

pub struct ToRaster;

impl Transform for ToRaster {
    fn identity(&self) -> String {
        "ToRaster".into()
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Tensor(TensorPattern::default())),
            passthrough: cross_kind_passthrough(),
            output: CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(BandDtypes::from(Dtype::F32)),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                ..RasterPattern::default()
            }),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.tensor()?.crop_to(&out.bbox)?;
        let (cols, rows) = (input.width(), input.height());
        let bands = (0..input.channels as usize)
            .map(|c| {
                SampleGrid::new(cols, rows, input.resolution, input.channel(c).to_vec())
                    .map(TypedBand::F32)
            })
            .collect::<core::result::Result<Vec<_>, _>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}

pub(crate) const CLASS_DTYPE: Dtype = Dtype::U8 { nodata: Some(255) };

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ClassRule {
    SigmoidThreshold(f32),
    Argmax,
    // models exported with a final ArgMax output the codes themselves
    Codes,
}

pub struct ToClasses {
    pub rule: ClassRule,
}

fn checked_code(code: f32) -> Result<f64> {
    if code.fract() != 0.0 || !(0.0..255.0).contains(&code) {
        return Err(Error::Source(format!(
            "to classes: {code} is not a class code from 0 to 254"
        )));
    }
    Ok(f64::from(code))
}

impl ToClasses {
    fn class_of(&self, scores: &[f32]) -> Result<f64> {
        if scores.iter().any(|v| v.is_nan()) {
            return Ok(f64::NAN);
        }
        match self.rule {
            ClassRule::SigmoidThreshold(threshold) => {
                let probability = 1.0 / (1.0 + (-scores[0]).exp());
                Ok(if probability >= threshold { 1.0 } else { 0.0 })
            }
            ClassRule::Argmax => {
                let mut best = 0;
                for (i, &score) in scores.iter().enumerate() {
                    if score > scores[best] {
                        best = i;
                    }
                }
                Ok(best as f64)
            }
            ClassRule::Codes => checked_code(scores[0]),
        }
    }

    #[cfg(feature = "cuda")]
    fn classes_on_device(
        &self,
        scores: &cudarc::driver::CudaSlice<f32>,
        device: &crate::cuda::CudaDevice,
        channels: usize,
    ) -> Result<Vec<f64>> {
        let classes = device.download(&device.classes(scores, channels, self.rule)?)?;
        classes
            .into_iter()
            .map(|class| match self.rule {
                ClassRule::Codes if !class.is_nan() => checked_code(class),
                _ => Ok(f64::from(class)),
            })
            .collect()
    }

    fn classes_on_host(&self, input: &TensorChunk) -> Result<Vec<f64>> {
        let plane = input.width() * input.height();
        let values = input.system();
        let mut scores = vec![0.0f32; input.channels as usize];
        let mut classes = Vec::with_capacity(plane);
        for i in 0..plane {
            for (c, score) in scores.iter_mut().enumerate() {
                *score = values[c * plane + i];
            }
            classes.push(self.class_of(&scores)?);
        }
        Ok(classes)
    }
}

impl Transform for ToClasses {
    fn identity(&self) -> String {
        format!("ToClasses rule={:?}", self.rule)
    }

    fn constraint(&self) -> Constraint {
        let channels = match self.rule {
            ClassRule::SigmoidThreshold(_) | ClassRule::Codes => SetField::one(1),
            ClassRule::Argmax => SetField::AtLeast(2),
        };
        #[cfg(feature = "cuda")]
        let domain = SetField::OneOf(vec![Domain::System, Domain::Cuda]);
        #[cfg(not(feature = "cuda"))]
        let domain = SetField::one(Domain::System);
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Tensor(TensorPattern {
                channels,
                domain,
                ..TensorPattern::default()
            })),
            passthrough: FieldMask {
                bands: false,
                ..cross_kind_passthrough()
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(1),
                dtypes: SetField::one(BandDtypes::from(CLASS_DTYPE)),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Categorical)),
                ..RasterPattern::default()
            }),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.tensor()?.crop_to(&out.bbox)?;
        let (cols, rows) = (input.width(), input.height());
        let classes = match &input.data {
            #[cfg(feature = "cuda")]
            TensorData::Cuda { values, device } => {
                self.classes_on_device(values, device, input.channels as usize)?
            }
            _ => self.classes_on_host(&input)?,
        };
        let classes = Raster::from_vec(cols, rows, classes, input.resolution, f64::NAN)?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(vec![narrowed_raster(CLASS_DTYPE, &classes)])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
