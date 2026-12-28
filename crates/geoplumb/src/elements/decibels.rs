use terrano_core::{Raster, TypedBand};

use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{CapsSet, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::error::{Error, Result};
use crate::window::WindowReq;

pub struct Decibels {
    lowest: f64,
}

impl Decibels {
    pub fn not_below(lowest: f64) -> Decibels {
        Decibels { lowest }
    }

    fn of_power(&self, power: f64) -> f64 {
        match power.is_nan() {
            true => f64::NAN,
            // the logarithm of a power below 0 is NaN, which f64::max replaces
            false => (10.0 * power.log10()).max(self.lowest),
        }
    }
}

impl Transform for Decibels {
    fn identity(&self) -> String {
        format!("Decibels lowest={:?}", self.lowest)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            CapsSet::any_raster(),
            ValueKind::Continuous,
            Dtype::F32,
        )
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let bands = input
            .bands
            .bands()
            .iter()
            .map(|band| {
                let power = band.to_raster()?;
                let decibels = power
                    .data()
                    .iter()
                    .map(|&value| match power.is_nodata(value) {
                        true => f64::NAN,
                        false => self.of_power(value),
                    })
                    .collect();
                let raster = Raster::from_vec(
                    power.width(),
                    power.height(),
                    decibels,
                    input.resolution,
                    f64::NAN,
                )
                .map_err(Error::Terrano)?;
                narrowed_raster(Dtype::F32, &raster)
            })
            .collect::<Result<Vec<TypedBand>>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Crs;
    use crate::window::Bbox;

    #[test]
    fn powers_become_decibels_and_only_an_absent_one_stays_absent() {
        let band = |values: [f64; 4]| Raster::from_vec(2, 2, values.into(), 1.0, f64::NAN).unwrap();
        let bbox = Bbox::new(0.0, 0.0, 2.0, 2.0);
        let input = Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![
                band([1.0, 0.01, -0.3, f64::NAN]),
                band([10.0, 0.0, 1e-7, 100.0]),
            ])
            .unwrap(),
            bbox,
            resolution: 1.0,
            crs: Crs::web_mercator(),
        });
        let request = WindowReq {
            bbox,
            resolution: 1.0,
            time: None,
        };
        let output = Decibels::not_below(-40.0)
            .compute(&request, &input)
            .unwrap();
        let bands: Vec<Vec<f64>> = output
            .raster()
            .unwrap()
            .bands
            .bands()
            .iter()
            .map(|band| band.to_raster().unwrap().data().to_vec())
            .collect();
        assert_eq!(bands[0][..3], [0.0, -20.0, -40.0]);
        assert!(bands[0][3].is_nan());
        assert_eq!(bands[1], [10.0, -40.0, -40.0, 20.0]);
    }
}
