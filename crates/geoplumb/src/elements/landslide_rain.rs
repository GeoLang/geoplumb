use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask,
    RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    DepressionRouting, check_crs_and_region, check_ground_distances, drained_dem,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::{HillsideSoil, landslide_rain};

fn check_soil(soil: &HillsideSoil) -> Result<()> {
    let refused = |reason: String| Err(Error::InvalidGraph(format!("landslide rain {reason}")));
    for (name, value) in [
        ("soil depth", soil.depth_metres),
        ("conductivity", soil.conductivity_metres_per_day),
    ] {
        if !(value.is_finite() && value > 0.0) {
            return refused(format!("needs a positive {name}, got {value}"));
        }
    }
    let density = soil.kilograms_per_cubic_metre;
    if !(density.is_finite() && density > 1000.0) {
        return refused(format!(
            "needs a wet soil heavier than water, over 1000 kg/m3, got {density}"
        ));
    }
    let angle = soil.friction_angle_degrees;
    if !(angle > 0.0 && angle < 90.0) {
        return refused(format!(
            "needs a friction angle between 0 and 90 degrees, got {angle}"
        ));
    }
    let cohesion = soil.cohesion_pascals;
    if !(cohesion.is_finite() && cohesion >= 0.0) {
        return refused(format!("needs a cohesion of 0 or more, got {cohesion} Pa"));
    }
    Ok(())
}

pub struct LandslideRain {
    crs: Crs,
    region: Bbox,
    soil: HillsideSoil,
    data_bounds: Option<Bbox>,
}

impl LandslideRain {
    pub fn new(crs: Crs, region: Bbox, soil: HillsideSoil) -> LandslideRain {
        LandslideRain {
            crs,
            region,
            soil,
            data_bounds: None,
        }
    }
}

impl Transform for LandslideRain {
    fn identity(&self) -> String {
        format!(
            "LandslideRain crs={:?} region={:?} soil={:?}",
            self.crs, self.region, self.soil
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Raster(RasterPattern {
                bands: SetField::one(1),
                crs: SetField::one(self.crs.clone()),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                ..RasterPattern::default()
            })),
            passthrough: FieldMask {
                bands: false,
                value_kinds: false,
                dtypes: false,
                masked: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(2),
                value_kinds: SetField::one(BandKinds::from_bands(vec![
                    ValueKind::Continuous,
                    ValueKind::Categorical,
                ])),
                dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_soil(&self.soil)?;
        check_crs_and_region("landslide rain", &self.crs, &self.region)?;
        check_ground_distances("landslide rain", &self.crs)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let drained = drained_dem(out, input, self.data_bounds, DepressionRouting::default())?;
        let cell_metres = drained.resolution * self.crs.metres_per_unit()?;
        let mut channels = drained
            .bands
            .band(0)
            .expect("one band")
            .to_raster()?
            .into_owned();
        channels.cell_size = cell_metres;
        let ground = input.raster()?.crop_to(&out.bbox);
        let mut dem = ground.band_within(0, self.data_bounds)?.into_owned();
        dem.cell_size = cell_metres;
        let stability = landslide_rain(&dem, &channels, &self.soil);
        let bands = [stability.rain_mm_per_day, stability.state].map(|mut band| {
            band.cell_size = drained.resolution;
            band
        });
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(bands.into())?,
            ..drained
        }))
    }
}
