use std::collections::BTreeMap;

use smartcore::linalg::basic::arrays::Array;
use smartcore::linalg::basic::matrix::DenseMatrix;
use terrano_core::SunPosition;

use crate::bands::{RasterBands, f64_cells, narrowed};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::hydrology::check_region;
use crate::elements::raster_vector::class_code;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::pca::CovarianceSums;
use crate::window::{Bbox, WindowReq};
use crate::zonal::for_each_tile;

// light from the sky and from slopes nearby keeps grazed ground brighter than any line, over landsat trees 5 times as bright
const SMALLEST_COSINE: f64 = 0.1;
// lakes are level and dark, and tilt a line they are fitted with, while the correction leaves level ground as it is
const LEVEL_GROUND_COSINE_DIFFERENCE: f64 = 0.02;

fn is_level_ground(cosine: f64, zenith_cosine: f64) -> bool {
    (cosine - zenith_cosine).abs() <= LEVEL_GROUND_COSINE_DIFFERENCE
}

// lines over 256 to 511 landsat pixels of one cover put one correction in ten off by a factor of 1.7, over 512 to 1023 by 1.5
const FEWEST_PIXELS: u64 = 500;
// lines that reach 0 at a cosine of 0.05 to 0.1 left slopes that the sun grazes 1.4 to 2.4 times as bright as level ground
const LARGEST_COSINE_AT_ZERO: f64 = 0.05;

#[derive(Clone)]
pub struct BandFit {
    pub c: f64,
    pub correlation: f64,
}

pub struct CoverFit {
    pub class: Option<i64>,
    pub pixels: u64,
    pub bands: Vec<std::result::Result<BandFit, String>>,
}

pub struct TopographicFit {
    pub correction: TopographicCorrection,
    pub covers: Vec<CoverFit>,
}

#[derive(Default)]
struct FitPixels {
    with_every_band: u64,
    on_the_dem: u64,
    with_a_class: u64,
    sums_by_class: BTreeMap<Option<i64>, CovarianceSums>,
}

impl FitPixels {
    fn add_tile(
        &mut self,
        tile: &RasterChunk,
        image_bands: usize,
        zenith_cosine: f64,
    ) -> Result<()> {
        let cells = tile
            .bands
            .bands()
            .iter()
            .map(f64_cells)
            .collect::<Result<Vec<_>>>()?;
        let (image, incidence_and_classes) = cells.split_at(image_bands);
        let mut values = Vec::with_capacity(image_bands + 1);
        for pixel in 0..tile.width() * tile.height() {
            if tile.bands.is_masked_at(pixel) {
                continue;
            }
            values.clear();
            values.extend(image.iter().map_while(|band| band.finite_value(pixel)));
            if values.len() < image_bands {
                continue;
            }
            self.with_every_band += 1;
            let Some(cosine) = incidence_and_classes[0].finite_value(pixel) else {
                continue;
            };
            self.on_the_dem += 1;
            let class = match incidence_and_classes.get(1) {
                None => None,
                Some(classes) => match classes.finite_value(pixel) {
                    None => continue,
                    Some(code) => Some(class_code(code)?),
                },
            };
            self.with_a_class += 1;
            values.push(cosine);
            let sums = self
                .sums_by_class
                .entry(class)
                .or_insert_with(|| CovarianceSums::new(&values));
            if cosine >= SMALLEST_COSINE && !is_level_ground(cosine, zenith_cosine) {
                sums.add(&values);
            }
        }
        Ok(())
    }

    fn counts(&self) -> String {
        format!(
            "Of the region's pixels {} have a value in every band, {} of those have a height in the dem and {} of those a \
             class. Level ground is not fitted",
            self.with_every_band, self.on_the_dem, self.with_a_class
        )
    }
}

fn too_few(sloping: u64) -> String {
    format!("{sloping} pixels are on slopes in direct sun, and a line takes {FEWEST_PIXELS}")
}

fn fitted_line(
    band: usize,
    means: &[f64],
    covariance: &DenseMatrix<f64>,
    zenith_cosine: f64,
) -> std::result::Result<BandFit, String> {
    let cosine = means.len() - 1;
    let cosine_variance = *covariance.get((cosine, cosine));
    if cosine_variance.sqrt() < LEVEL_GROUND_COSINE_DIFFERENCE / 10.0 {
        return Err("every slope has the same angle to the sun, so no line can be fitted".into());
    }
    let shared = *covariance.get((band, cosine));
    let rise = shared / cosine_variance;
    if rise <= 0.0 {
        return Err(
            "it is not brighter on slopes that face the sun, so it has no shading to correct, as in an image that is \
             corrected for the terrain already, such as Sentinel-2 L2A"
                .into(),
        );
    }
    let c = means[band] / rise - means[cosine];
    if c <= -LARGEST_COSINE_AT_ZERO {
        return Err(format!(
            "its line falls to 0 where the cosine of the angle between sun and slope is {:.3}, and has to be above 0 at \
             {LARGEST_COSINE_AT_ZERO}, or the least lit slopes come out too bright. Several land covers in one line do \
             this, and so do few pixels",
            -c
        ));
    }
    if zenith_cosine + c <= 0.0 {
        return Err(format!(
            "its line falls to 0 where the cosine of the angle between sun and slope is {:.3}, and the sun is so low that \
             level ground has {zenith_cosine:.3}",
            -c
        ));
    }
    Ok(BandFit {
        c,
        correlation: shared / (cosine_variance * covariance.get((band, band))).sqrt(),
    })
}

pub async fn fit_topographic_correction(
    engine: &Engine,
    node: NodeId,
    image_bands: u16,
    region: Bbox,
    sun: SunPosition,
) -> Result<TopographicFit> {
    let failed = |message: String| Error::TopographicCorrection(message);
    check_region("topographic_correction", &region)?;
    let window = WindowReq {
        bbox: region,
        resolution: engine.grid(node).base_resolution,
        time: None,
    };
    let image_bands = usize::from(image_bands);
    let zenith_cosine = sun.zenith_degrees.to_radians().cos();
    let mut pixels = FitPixels::default();
    for_each_tile(engine, node, &window, |tile| {
        pixels.add_tile(tile, image_bands, zenith_cosine)
    })
    .await?;
    let mut covers = Vec::with_capacity(pixels.sums_by_class.len());
    for (class, sums) in &pixels.sums_by_class {
        let bands = if sums.pixels < FEWEST_PIXELS {
            vec![Err(too_few(sums.pixels)); image_bands]
        } else {
            let (means, covariance) = (sums.means(), sums.covariance()?);
            (0..image_bands)
                .map(|band| fitted_line(band, &means, &covariance, zenith_cosine))
                .collect()
        };
        covers.push(CoverFit {
            class: *class,
            pixels: sums.pixels,
            bands,
        });
    }
    if covers.is_empty() {
        return Err(failed(format!("{}. {}", too_few(0), pixels.counts())));
    }
    for band in 0..image_bands {
        let reasons: Vec<String> = covers
            .iter()
            .filter_map(|cover| {
                let reason = cover.bands[band].as_ref().err()?;
                Some(match cover.class {
                    None => reason.clone(),
                    Some(class) => format!("class {class}: {reason}"),
                })
            })
            .collect();
        if reasons.len() == covers.len() {
            return Err(failed(format!(
                "band {} cannot be corrected: {}. {}",
                band + 1,
                reasons.join(". "),
                pixels.counts()
            )));
        }
    }
    Ok(TopographicFit {
        correction: TopographicCorrection {
            zenith_cosine,
            image_bands,
            covers: covers
                .iter()
                .map(|cover| CoverConstants {
                    class: cover.class,
                    c_by_band: cover
                        .bands
                        .iter()
                        .map(|band| Some(band.as_ref().ok()?.c))
                        .collect(),
                })
                .collect(),
        },
        covers,
    })
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
struct CoverConstants {
    class: Option<i64>,
    c_by_band: Vec<Option<f64>>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct TopographicCorrection {
    zenith_cosine: f64,
    image_bands: usize,
    covers: Vec<CoverConstants>,
}

impl TopographicCorrection {
    fn has_classes(&self) -> bool {
        self.covers.iter().any(|cover| cover.class.is_some())
    }
}

impl Transform for TopographicCorrection {
    fn identity(&self) -> String {
        format!(
            "TopographicCorrection zenith_cosine={:?} covers={:?}",
            self.zenith_cosine, self.covers
        )
    }

    fn constraint(&self) -> Constraint {
        let input_bands = self.image_bands + 1 + usize::from(self.has_classes());
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Raster(RasterPattern {
                bands: SetField::one(input_bands as u16),
                ..RasterPattern::default()
            })),
            passthrough: FieldMask {
                bands: false,
                dtypes: false,
                value_kinds: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(self.image_bands as u16),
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
        let input = input.raster()?.crop_to(&out.bbox);
        let (columns, rows) = (input.width(), input.height());
        let cosines = input.band_within(self.image_bands, None)?;
        let classes = match self.has_classes() {
            true => Some(input.band_within(self.image_bands + 1, None)?),
            false => None,
        };
        let cover_of = |pixel: usize| -> Result<Option<&CoverConstants>> {
            let class = match &classes {
                None => None,
                Some(classes) => match classes.data()[pixel] {
                    code if code.is_nan() => return Ok(None),
                    code => Some(class_code(code)?),
                },
            };
            Ok(self.covers.iter().find(|cover| cover.class == class))
        };
        let covers = (0..columns * rows)
            .map(cover_of)
            .collect::<Result<Vec<_>>>()?;
        let bands = (0..self.image_bands)
            .map(|band| {
                let corrected = input
                    .band_within(band, None)?
                    .data()
                    .iter()
                    .zip(cosines.data())
                    .zip(&covers)
                    .map(|((value, &cosine), cover)| {
                        if cosine.is_nan() || cosine < SMALLEST_COSINE {
                            return f64::NAN;
                        }
                        // teillet, guindon and goodenough 1982
                        match cover.and_then(|cover| cover.c_by_band[band]) {
                            Some(c) => value * (self.zenith_cosine + c) / (cosine + c),
                            None if is_level_ground(cosine, self.zenith_cosine) => *value,
                            None => f64::NAN,
                        }
                    })
                    .collect();
                narrowed(Dtype::F32, columns, rows, input.resolution, corrected)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
