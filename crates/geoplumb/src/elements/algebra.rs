//! per-cell map algebra and reclassification over terrano ops

use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Dtype, RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{Fanin, FaninInput, Transform};
use crate::error::{Error, Result};
use crate::resample::sample_point;
use crate::window::{Bbox, WindowReq};
use terrano_core::{BinaryOp, Raster, TypedBand, UnaryOp, reclassify};

pub enum AlgebraOp {
    Unary(UnaryOp),
    /// (min, max, class) ranges as terrano's reclassify takes them
    Reclassify(Vec<(f64, f64, f64)>),
}

pub struct MapAlgebra {
    op: AlgebraOp,
    output_dtype: Dtype,
}

// smallest first, each keeping its top value free as the sentinel
const CLASS_DTYPES: [Dtype; 6] = [
    Dtype::U8 {
        nodata: Some(u8::MAX),
    },
    Dtype::I8 {
        nodata: Some(i8::MAX),
    },
    Dtype::U16 {
        nodata: Some(u16::MAX),
    },
    Dtype::I16 {
        nodata: Some(i16::MAX),
    },
    Dtype::U32 {
        nodata: Some(u32::MAX),
    },
    Dtype::I32 {
        nodata: Some(i32::MAX),
    },
];

fn class_dtype(classes: &[(f64, f64, f64)]) -> Dtype {
    let values = classes.iter().map(|(_, _, class)| *class);
    if values.clone().any(|class| class.fract() != 0.0) {
        return Dtype::F64;
    }
    let (lowest, highest) = values.fold((0.0, 0.0), |(lowest, highest): (f64, f64), class| {
        (lowest.min(class), highest.max(class))
    });
    CLASS_DTYPES
        .into_iter()
        .find(|dtype| {
            let range = dtype
                .format()
                .integer_range()
                .expect("class dtypes are integers");
            lowest >= *range.start() as f64 && highest < *range.end() as f64
        })
        .unwrap_or(Dtype::F64)
}

impl MapAlgebra {
    pub fn new(op: AlgebraOp) -> Self {
        let output_dtype = match &op {
            AlgebraOp::Unary(_) => Dtype::F64,
            AlgebraOp::Reclassify(classes) => class_dtype(classes),
        };
        MapAlgebra { op, output_dtype }
    }
}

// the largest of f(a) over a block is f of the largest a only for a non-decreasing f
fn is_non_decreasing(op: &UnaryOp) -> bool {
    match op {
        UnaryOp::Add(_) | UnaryOp::Sqrt | UnaryOp::Log => true,
        UnaryOp::Multiply(factor) => *factor > 0.0,
        UnaryOp::Abs => false,
    }
}

fn peak_rasters() -> CapsSet {
    CapsSet::one(CapsPattern::Raster(RasterPattern {
        value_kinds: SetField::one(BandKinds::from(ValueKind::Peak)),
        ..RasterPattern::default()
    }))
}

impl Transform for MapAlgebra {
    fn identity(&self) -> String {
        let op = match &self.op {
            AlgebraOp::Unary(UnaryOp::Add(v)) => format!("add({v:?})"),
            AlgebraOp::Unary(UnaryOp::Multiply(v)) => format!("multiply({v:?})"),
            AlgebraOp::Unary(UnaryOp::Sqrt) => "sqrt".into(),
            AlgebraOp::Unary(UnaryOp::Abs) => "abs".into(),
            AlgebraOp::Unary(UnaryOp::Log) => "log".into(),
            AlgebraOp::Reclassify(classes) => format!("reclassify({classes:?})"),
        };
        format!("MapAlgebra op={op}")
    }

    fn constraint(&self) -> Constraint {
        let pinned = |input, value_kind| {
            Constraint::pinned_value_kind_and_dtype(input, value_kind, self.output_dtype)
        };
        match &self.op {
            AlgebraOp::Unary(op) if is_non_decreasing(op) => Constraint::AnyOf(vec![
                pinned(peak_rasters(), ValueKind::Peak),
                pinned(CapsSet::any_raster(), ValueKind::Continuous),
            ]),
            AlgebraOp::Unary(_) => pinned(CapsSet::any_raster(), ValueKind::Continuous),
            AlgebraOp::Reclassify(_) => pinned(CapsSet::any_raster(), ValueKind::Categorical),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let bands = input
            .bands
            .bands()
            .iter()
            .map(|band| {
                let band = band.to_raster()?;
                let computed = match &self.op {
                    AlgebraOp::Unary(op) => band.apply_unary(op),
                    AlgebraOp::Reclassify(classes) => reclassify(&band, classes),
                };
                match self.output_dtype {
                    Dtype::F64 => Ok(TypedBand::F64(computed)),
                    narrow => narrowed_raster(narrow, &computed),
                }
            })
            .collect::<Result<_>>()?;
        let full = RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(full.crop_to(&out.bbox)))
    }
}

struct CombineInput {
    value_kinds: BandKinds,
    data_bounds: Option<Bbox>,
}

pub struct Combine {
    op: BinaryOp,
    inputs: Option<[CombineInput; 2]>,
}

impl Combine {
    pub fn new(op: BinaryOp) -> Self {
        Combine { op, inputs: None }
    }
}

impl Fanin for Combine {
    fn identity(&self) -> String {
        let op = match self.op {
            BinaryOp::Add => "add",
            BinaryOp::Subtract => "subtract",
            BinaryOp::Multiply => "multiply",
            BinaryOp::Divide => "divide",
            BinaryOp::Min => "min",
            BinaryOp::Max => "max",
        };
        format!("Combine op={op}")
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            CapsSet::any_raster(),
            ValueKind::Continuous,
            Dtype::F64,
        )
    }

    fn configure(&mut self, inputs: &[FaninInput], _output: &Caps) -> Result<()> {
        let [first, second] = inputs else {
            return Err(Error::InvalidGraph(format!(
                "combine needs exactly two inputs, wired with {}",
                inputs.len()
            )));
        };
        self.inputs = Some([first, second].map(|input| CombineInput {
            value_kinds: input.caps.raster().value_kinds.clone(),
            data_bounds: input.area.data_bounds,
        }));
        Ok(())
    }

    fn compute(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        let [first, second] = self.inputs.as_ref().expect("configured");
        let first_chunk = inputs[0].raster()?.cropped_to_extent(first.data_bounds);
        let second_chunk = inputs[1].raster()?.cropped_to_extent(second.data_bounds);
        let res = out.resolution;
        let cols = (out.bbox.width() / res).round() as usize;
        let rows = (out.bbox.height() / res).round() as usize;
        let on_grid = |chunk: &RasterChunk, value_kind: ValueKind, bi: usize| -> Result<Raster> {
            let band = chunk
                .bands
                .band(bi)
                .expect("negotiated bands")
                .to_raster()?;
            let mut data = Vec::with_capacity(cols * rows);
            for row in 0..rows {
                let y = out.bbox.max_y - (row as f64 + 0.5) * res;
                for col in 0..cols {
                    let x = out.bbox.min_x + (col as f64 + 0.5) * res;
                    data.push(sample_point(value_kind, &band, chunk, x, y).unwrap_or(band.nodata));
                }
            }
            Ok(Raster::from_vec(cols, rows, data, res, band.nodata).expect("combine dims"))
        };
        let bands: Vec<Raster> = (0..first_chunk.bands.band_count())
            .map(|bi| {
                let first_band = on_grid(&first_chunk, first.value_kinds.band(bi), bi)?;
                let second_band = on_grid(&second_chunk, second.value_kinds.band(bi), bi)?;
                Ok(first_band
                    .apply_binary(&second_band, &self.op)
                    .expect("equal dims by construction"))
            })
            .collect::<Result<_>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(bands).expect("uniform bands"),
            bbox: out.bbox,
            resolution: res,
            crs: first_chunk.crs.clone(),
        }))
    }
}
