use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use terrano_core::{Raster, TASSELED_CAP_BANDS, TasseledCap, TasseledCapSensor, tasseled_cap};

use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::error::{Error, Result};
use crate::window::WindowReq;

pub const TASSELED_CAP_BAND_NAMES: [&str; 3] = ["Brightness", "Greenness", "Wetness"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ReflectanceKind {
    // landsat 8 and 9 collection 2 level 2
    LandsatSurface,
    // landsat 8 and 9 collection 2 level 1
    LandsatAtSatellite,
    // sentinel-2 level 1c
    #[serde(rename = "sentinel2_at_satellite")]
    Sentinel2AtSatellite,
}

impl From<ReflectanceKind> for TasseledCapSensor {
    fn from(kind: ReflectanceKind) -> TasseledCapSensor {
        match kind {
            ReflectanceKind::LandsatSurface => TasseledCapSensor::LandsatSurface,
            ReflectanceKind::LandsatAtSatellite => TasseledCapSensor::LandsatAtSatellite,
            ReflectanceKind::Sentinel2AtSatellite => TasseledCapSensor::Sentinel2AtSatellite,
        }
    }
}

pub(crate) fn measurements_from_bands(input_bands: usize, output_bands: usize) -> Constraint {
    Constraint::Derived {
        input: CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(input_bands as u16),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        })),
        passthrough: FieldMask {
            bands: false,
            dtypes: false,
            value_kinds: false,
            masked: false,
            ..FieldMask::ALL
        },
        output: CapsPattern::Raster(RasterPattern {
            bands: SetField::one(output_bands as u16),
            dtypes: SetField::one(BandDtypes::from(Dtype::F32)),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        }),
    }
}

pub(crate) fn from_every_pixel<const INPUT: usize, const OUTPUT: usize>(
    input: &RasterChunk,
    result_of: impl Fn(usize, [f64; INPUT]) -> Result<[f64; OUTPUT]>,
) -> Result<Chunk> {
    let (columns, rows) = (input.width(), input.height());
    let mut bands: [Vec<f64>; OUTPUT] = std::array::from_fn(|_| vec![f64::NAN; columns * rows]);
    let valid = input.valid_pixels()?;
    let (pixels, _) = valid.values_by_pixel.as_chunks::<INPUT>();
    for (&pixel, values) in valid.pixels.iter().zip(pixels) {
        for (band, value) in bands.iter_mut().zip(result_of(pixel, *values)?) {
            band[pixel] = value;
        }
    }
    let bands = bands.into_iter().map(|cells| {
        let raster = Raster::from_vec(columns, rows, cells, input.resolution, f64::NAN)?;
        narrowed_raster(Dtype::F32, &raster)
    });
    Ok(Chunk::Raster(RasterChunk {
        bands: RasterBands::new(bands.collect::<Result<_>>()?)?,
        bbox: input.bbox,
        resolution: input.resolution,
        crs: input.crs.clone(),
    }))
}

fn check_reflectance(bands: [f64; TASSELED_CAP_BANDS]) -> Result<()> {
    // sentinel-2 counts end at 65535, a reflectance of 6.55
    const HIGHEST_REFLECTANCE: f64 = 10.0;
    match bands.into_iter().find(|value| *value > HIGHEST_REFLECTANCE) {
        Some(count) => Err(Error::Reflectance(format!(
            "a cell has {count}, and reflectance goes from 0 to 1: turn the counts of the image into reflectance first, 0.0000275 * count - 0.2 for Landsat level 2 and (count - 1000) / 10000 for Sentinel-2"
        ))),
        None => Ok(()),
    }
}

pub struct TasseledCapBands {
    pub reflectance: ReflectanceKind,
}

impl Transform for TasseledCapBands {
    fn identity(&self) -> String {
        format!("TasseledCap {:?}", self.reflectance)
    }

    fn constraint(&self) -> Constraint {
        measurements_from_bands(TASSELED_CAP_BANDS, TASSELED_CAP_BAND_NAMES.len())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        from_every_pixel(&input, |_, reflectance: [f64; TASSELED_CAP_BANDS]| {
            check_reflectance(reflectance)?;
            let TasseledCap {
                brightness,
                greenness,
                wetness,
            } = tasseled_cap(reflectance, self.reflectance.into());
            Ok([brightness, greenness, wetness])
        })
    }
}
