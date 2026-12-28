use std::collections::BTreeMap;

use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::error::Result;
use crate::window::WindowReq;
use terrano_core::Raster;

// one value for all cells with the same code in the last band, for cells with a value in the first
pub struct ValueOfClass {
    values: BTreeMap<i64, f64>,
}

impl ValueOfClass {
    pub fn new(values: BTreeMap<i64, f64>) -> ValueOfClass {
        ValueOfClass { values }
    }
}

impl Transform for ValueOfClass {
    fn identity(&self) -> String {
        format!("ValueOfClass values={:?}", self.values)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Raster(RasterPattern {
                bands: SetField::one(2),
                ..RasterPattern::default()
            })),
            passthrough: FieldMask {
                bands: false,
                dtypes: false,
                value_kinds: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(1),
                dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                ..RasterPattern::default()
            }),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let measured = input.band_within(0, None)?;
        let codes = input.band_within(1, None)?;
        let values = measured
            .data()
            .iter()
            .zip(codes.data())
            .map(
                |(measured, code)| match measured.is_nan() || code.is_nan() {
                    true => f64::NAN,
                    // overviews can have a code that no cell has
                    false => self
                        .values
                        .get(&(*code as i64))
                        .copied()
                        .unwrap_or(f64::NAN),
                },
            )
            .collect();
        let band = Raster::from_vec(
            input.width(),
            input.height(),
            values,
            input.resolution,
            f64::NAN,
        )?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![band])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
