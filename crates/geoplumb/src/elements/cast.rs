use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandDtypes, Caps, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern, SetField,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{Adapter, Transform};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::{Raster, TypedBand};

pub struct Cast {
    to: BandDtypes,
    lossless_only: bool,
}

fn cast_constraint(to: SetField<BandDtypes>) -> Constraint {
    Constraint::Derived {
        input: CapsSet::one(CapsPattern::Raster(RasterPattern {
            masked: SetField::Any,
            ..RasterPattern::default()
        })),
        passthrough: FieldMask {
            dtypes: false,
            masked: false,
            ..FieldMask::ALL
        },
        output: CapsPattern::Raster(RasterPattern {
            dtypes: to,
            ..RasterPattern::default()
        }),
    }
}

impl Cast {
    pub fn new(to: BandDtypes) -> Cast {
        Cast {
            to,
            lossless_only: false,
        }
    }

    pub fn adapter() -> Adapter {
        Adapter {
            template: cast_constraint(SetField::Any),
            build: Box::new(|target| {
                let CapsPattern::Raster(raster) = target else {
                    return None;
                };
                let SetField::OneOf(dtypes) = &raster.dtypes else {
                    return None;
                };
                let to = dtypes.first()?.clone();
                Some(Box::new(Cast {
                    to,
                    lossless_only: true,
                }))
            }),
        }
    }
}

impl Transform for Cast {
    fn identity(&self) -> String {
        format!("Cast to={:?}", self.to)
    }

    fn constraint(&self) -> Constraint {
        cast_constraint(SetField::one(self.to.clone()))
    }

    fn configure(
        &mut self,
        input: &Caps,
        _input_extent: Option<Bbox>,
        _output: &Caps,
    ) -> Result<()> {
        let input = input.raster();
        for band in 0..usize::from(input.bands) {
            let (from, to) = (input.dtypes.band(band), self.to.band(band));
            if self.lossless_only && from != to && !from.widens_losslessly_to(to) {
                return Err(Error::InvalidGraph(format!(
                    "dtype of band {band} cannot go from {from:?} to {to:?} without losing values"
                )));
            }
            if (input.masked || from.marks_absent_cells()) && !to.marks_absent_cells() {
                return Err(Error::InvalidGraph(format!(
                    "a cast of band {band} from {from:?} to {to:?} has no nodata to mark absent cells"
                )));
            }
        }
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let mask = input.bands.mask().map(TypedBand::to_raster);
        let bands = input
            .bands
            .bands()
            .iter()
            .enumerate()
            .map(|(bi, band)| {
                let to = self.to.band(bi);
                let Some(mask) = &mask else {
                    if Dtype::of(band) == to {
                        return Ok(band.clone());
                    }
                    return Ok(narrowed_raster(to, &band.to_raster()));
                };
                let widened = band.to_raster();
                let values = widened
                    .data()
                    .iter()
                    .zip(mask.data())
                    .map(|(&value, &valid)| if valid == 0.0 { f64::NAN } else { value })
                    .collect();
                let unmasked = Raster::from_vec(
                    widened.width(),
                    widened.height(),
                    values,
                    widened.cell_size,
                    f64::NAN,
                )?;
                Ok(narrowed_raster(to, &unmasked))
            })
            .collect::<Result<_>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
