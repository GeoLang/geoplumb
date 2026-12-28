use crate::bands::{RasterBands, narrowed};
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{Fanin, FaninInput};
use crate::error::Result;
use crate::resample::sample_point;
use crate::window::{Bbox, GridSpec, WindowReq};

// the bands of every input after those of the first, on the cells of the first
pub struct StackedBands {
    kinds: Vec<ValueKind>,
    dtype: Dtype,
    data_bounds: Vec<Option<Bbox>>,
}

impl StackedBands {
    // the kind of each band of all inputs
    pub fn new(kinds: Vec<ValueKind>, dtype: Dtype) -> StackedBands {
        StackedBands {
            kinds,
            dtype,
            data_bounds: Vec::new(),
        }
    }
}

impl Fanin for StackedBands {
    fn identity(&self) -> String {
        format!("StackedBands kinds={:?} dtype={:?}", self.kinds, self.dtype)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask {
                bands: false,
                dtypes: false,
                value_kinds: false,
                chunk_px: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(self.kinds.len() as u16),
                dtypes: SetField::one(BandDtypes::from(self.dtype)),
                value_kinds: SetField::one(BandKinds::from_bands(self.kinds.clone())),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, inputs: &[FaninInput], _output: &Caps) -> Result<()> {
        self.data_bounds = inputs.iter().map(|input| input.area.data_bounds).collect();
        Ok(())
    }

    fn output_grid(&self, inputs: &[GridSpec]) -> GridSpec {
        inputs[0]
    }

    fn compute(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        let resolution = out.resolution;
        let columns = (out.bbox.width() / resolution).round() as usize;
        let rows = (out.bbox.height() / resolution).round() as usize;
        let mut bands = Vec::with_capacity(self.kinds.len());
        for (input, data_bounds) in inputs.iter().zip(&self.data_bounds) {
            let input = input.raster()?.cropped_to_extent(*data_bounds);
            for band in input.bands.bands() {
                let kind = self.kinds[bands.len()];
                let cells = band.to_raster()?;
                let values = (0..columns * rows)
                    .map(|index| {
                        let x = out.bbox.min_x + ((index % columns) as f64 + 0.5) * resolution;
                        let y = out.bbox.max_y - ((index / columns) as f64 + 0.5) * resolution;
                        sample_point(kind, &cells, &input, x, y).unwrap_or(f64::NAN)
                    })
                    .collect();
                bands.push(narrowed(self.dtype, columns, rows, resolution, values)?);
            }
        }
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: out.bbox,
            resolution,
            crs: inputs[0].raster()?.crs.clone(),
        }))
    }
}
