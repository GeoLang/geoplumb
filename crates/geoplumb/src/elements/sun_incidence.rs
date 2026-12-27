use crate::bands::{RasterBands, narrowed, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{Fanin, FaninInput, InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::elements::solar::EarthPositions;
use crate::error::{Error, Result};
use crate::resample::sample_point;
use crate::window::{Bbox, DirtyArea, GridSpec, WindowReq};
use terrano_core::{SunPosition, sun_on_slopes};

// mount everest is 8849 m high, so no summit shades ground past this height over the tangent of the sun's elevation
const HIGHEST_SUMMIT_METRES: f64 = 9000.0;
const LONGEST_SHADOW_CELLS: f64 = 4096.0;
// the 3x3 slope reaches one cell, and sunbeams of neighbouring cells turn by less than one more
const MARGIN_CELLS: f64 = 2.0;

struct Ground {
    positions: EarthPositions,
    data_bounds: Option<Bbox>,
}

pub struct SunIncidence {
    sun: SunPosition,
    ground: Option<Ground>,
}

struct TowardSun {
    east: f64,
    west: f64,
    north: f64,
    south: f64,
}

impl SunIncidence {
    pub fn new(sun: SunPosition) -> SunIncidence {
        SunIncidence { sun, ground: None }
    }

    fn ground(&self) -> &Ground {
        self.ground
            .as_ref()
            .expect("the engine configures every transform before it computes")
    }

    fn longest_shadow(&self, bbox: &Bbox, resolution: f64) -> Result<TowardSun> {
        let ground = self.ground();
        let mut reach = TowardSun {
            east: 0.0,
            west: 0.0,
            north: 0.0,
            south: 0.0,
        };
        let Some(bbox) = ground
            .data_bounds
            .map_or(Some(*bbox), |bounds| bounds.intersection(bbox))
        else {
            return Ok(reach);
        };
        let metres = HIGHEST_SUMMIT_METRES * self.sun.zenith_degrees.to_radians().tan();
        let (sin_azimuth, cos_azimuth) = self.sun.azimuth_degrees.to_radians().sin_cos();
        for (x, y) in [
            (bbox.min_x, bbox.min_y),
            (bbox.min_x, bbox.max_y),
            (bbox.max_x, bbox.min_y),
            (bbox.max_x, bbox.max_y),
        ] {
            let (columns, rows) = ground
                .positions
                .cell(x, y, resolution)?
                .columns_and_rows(metres * sin_azimuth, metres * cos_azimuth);
            let cells = columns.abs().max(rows.abs());
            if cells > LONGEST_SHADOW_CELLS {
                return Err(Error::SunPosition(format!(
                    "shadows of a sun {} degrees from overhead reach up to {cells:.0} DEM cells of {resolution}, and at \
                     most {LONGEST_SHADOW_CELLS} are followed, so it needs a DEM of larger cells or a higher sun",
                    self.sun.zenith_degrees
                )));
            }
            reach.east = reach.east.max(columns * resolution);
            reach.west = reach.west.max(-columns * resolution);
            reach.south = reach.south.max(rows * resolution);
            reach.north = reach.north.max(-rows * resolution);
        }
        Ok(reach)
    }
}

impl Transform for SunIncidence {
    fn identity(&self) -> String {
        format!("SunIncidence sun={:?}", self.sun)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: one_band(ValueKind::Continuous),
            passthrough: FieldMask {
                bands: false,
                dtypes: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(2),
                dtypes: SetField::one(BandDtypes::from(Dtype::F32)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        let SunPosition {
            zenith_degrees,
            azimuth_degrees,
        } = self.sun;
        if !(0.0..90.0).contains(&zenith_degrees) {
            return Err(Error::SunPosition(format!(
                "the sun's zenith angle is from 0 overhead to below 90 at the horizon, got {zenith_degrees}"
            )));
        }
        if !(-360.0..=360.0).contains(&azimuth_degrees) {
            return Err(Error::SunPosition(format!(
                "the sun's azimuth is in degrees clockwise from north, got {azimuth_degrees}"
            )));
        }
        self.ground = Some(Ground {
            positions: EarthPositions::new(input.crs())?,
            data_bounds: area.data_bounds,
        });
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        let reach = self.longest_shadow(&out.bbox, out.resolution)?;
        let toward_sun = Bbox::new(
            out.bbox.min_x - reach.west,
            out.bbox.min_y - reach.south,
            out.bbox.max_x + reach.east,
            out.bbox.max_y + reach.north,
        );
        Ok(out.with_window(
            toward_sun.expand(MARGIN_CELLS * out.resolution),
            out.resolution,
        ))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        let Ok(reach) = self.longest_shadow(dirty, resolution) else {
            return DirtyArea::All;
        };
        let away_from_sun = Bbox::new(
            dirty.min_x - reach.east,
            dirty.min_y - reach.north,
            dirty.max_x + reach.west,
            dirty.max_y + reach.south,
        );
        DirtyArea::Bbox(away_from_sun.expand(MARGIN_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let dem = input.raster()?;
        let resolution = dem.resolution;
        let cells = |metres: f64| (metres / resolution).round() as usize;
        let first_row = cells(dem.bbox.max_y - out.bbox.max_y);
        let first_column = cells(out.bbox.min_x - dem.bbox.min_x);
        let window = (
            first_row..first_row + cells(out.bbox.height()),
            first_column..first_column + cells(out.bbox.width()),
        );
        let Ground {
            positions,
            data_bounds,
        } = self.ground();
        let heights = dem.band_within(0, *data_bounds)?;
        let on_slopes = sun_on_slopes(&heights, self.sun, window, |row, column| {
            let x = dem.bbox.min_x + (column as f64 + 0.5) * resolution;
            let y = dem.bbox.max_y - (row as f64 + 0.5) * resolution;
            positions.cell(x, y, resolution)
        })?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(vec![
                narrowed_raster(Dtype::F32, &on_slopes.incidence_cosine)?,
                narrowed_raster(Dtype::F32, &on_slopes.shaded)?,
            ])?,
            bbox: out.bbox,
            resolution,
            crs: dem.crs.clone(),
        }))
    }
}

// a point between four cell centres is less than one cell from each
const INTERPOLATION_MARGIN_CELLS: f64 = 2.0;

struct Inputs {
    image_bounds: Option<Bbox>,
    incidence_resolution: f64,
}

pub struct SunIncidenceBand {
    image_bands: u16,
    inputs: Option<Inputs>,
}

impl SunIncidenceBand {
    pub fn new(image_bands: u16) -> SunIncidenceBand {
        SunIncidenceBand {
            image_bands,
            inputs: None,
        }
    }

    fn inputs(&self) -> &Inputs {
        self.inputs
            .as_ref()
            .expect("the engine configures every fanin before it computes")
    }

    fn incidence_margin(&self, resolution: f64) -> f64 {
        INTERPOLATION_MARGIN_CELLS * self.inputs().incidence_resolution.max(resolution)
    }
}

impl Fanin for SunIncidenceBand {
    fn identity(&self) -> String {
        format!("SunIncidenceBand bands={}", self.image_bands)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Raster(RasterPattern {
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                ..RasterPattern::default()
            })),
            passthrough: FieldMask {
                bands: false,
                dtypes: false,
                chunk_px: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(self.image_bands + 1),
                dtypes: SetField::one(BandDtypes::from(Dtype::F32)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, inputs: &[FaninInput], _output: &Caps) -> Result<()> {
        let [image, incidence] = inputs else {
            return Err(Error::InvalidGraph(format!(
                "the sun incidence band takes an image and then the sun incidence, wired with {} inputs",
                inputs.len()
            )));
        };
        self.inputs = Some(Inputs {
            image_bounds: image.area.data_bounds,
            incidence_resolution: incidence.area.grid.base_resolution,
        });
        Ok(())
    }

    fn output_grid(&self, inputs: &[GridSpec]) -> GridSpec {
        inputs[0]
    }

    fn output_extent(&self, inputs: &[FaninInput]) -> Option<Bbox> {
        inputs[0].area.extent
    }

    fn plans_own_time(&self) -> bool {
        true
    }

    fn plan(&self, out: &WindowReq, k: usize) -> WindowReq {
        match k {
            0 => *out,
            // stac layers of a dem have no scene at the time of the image
            _ => out
                .with_window(
                    out.bbox.expand(self.incidence_margin(out.resolution)),
                    out.resolution,
                )
                .with_time(None),
        }
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        dirty.expand(self.incidence_margin(resolution))
    }

    fn compute(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        let image = inputs[0].raster()?.crop_to(&out.bbox);
        let image_bounds = self.inputs().image_bounds;
        let mut bands = (0..image.bands.band_count())
            .map(|band| narrowed_raster(Dtype::F32, &*image.band_within(band, image_bounds)?))
            .collect::<Result<Vec<_>>>()?;

        let incidence = inputs[1].raster()?;
        let cosines = incidence.band_within(0, None)?;
        let shadows = incidence.band_within(1, None)?;
        let (columns, rows, resolution) = (image.width(), image.height(), image.resolution);
        let direct_light = (0..columns * rows)
            .map(|index| {
                let x = image.bbox.min_x + ((index % columns) as f64 + 0.5) * resolution;
                let y = image.bbox.max_y - ((index / columns) as f64 + 0.5) * resolution;
                let sampled = |band| sample_point(ValueKind::Continuous, band, incidence, x, y);
                match (sampled(&cosines), sampled(&shadows)) {
                    (Some(_), Some(shadow)) if shadow >= 0.5 => 0.0,
                    (Some(cosine), _) => cosine,
                    (None, _) => f64::NAN,
                }
            })
            .collect();
        bands.push(narrowed(
            Dtype::F32,
            columns,
            rows,
            resolution,
            direct_light,
        )?);
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: image.bbox,
            resolution,
            crs: image.crs.clone(),
        }))
    }
}
