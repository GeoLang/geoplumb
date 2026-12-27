use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask,
    RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::check_crs_and_region;
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::{Raster, Storm, estimated_runoff_cell_steps, runoff};

const MOST_TILE_CELL_STEPS: f64 = 2e8;

pub struct Runoff {
    crs: Crs,
    region: Bbox,
    storm: Storm,
    data_bounds: Option<Bbox>,
}

impl Runoff {
    pub fn new(crs: Crs, region: Bbox, storm: Storm) -> Runoff {
        Runoff {
            crs,
            region,
            storm,
            data_bounds: None,
        }
    }

    fn dem(&self, out: &WindowReq, input: &Chunk) -> Result<Raster> {
        let input = input.raster()?.crop_to(&out.bbox);
        let mut dem = input.band_within(0, self.data_bounds)?.into_owned();
        dem.cell_size = input.resolution * self.crs.metres_per_unit()?;
        Ok(dem)
    }
}

impl Transform for Runoff {
    fn identity(&self) -> String {
        format!(
            "Runoff crs={:?} region={:?} storm={:?}",
            self.crs, self.region, self.storm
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
                bands: SetField::one(3),
                // a bilinear sample spreads water through a wall one cell wide
                value_kinds: SetField::one(BandKinds::from(ValueKind::Peak)),
                dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.storm
            .check()
            .map_err(|e| Error::InvalidGraph(e.to_string()))?;
        check_crs_and_region("runoff", &self.crs, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn check_tile_run(&self, out: &WindowReq, input: &Chunk) -> Result<()> {
        let dem = self.dem(out, input)?;
        let cell_steps = estimated_runoff_cell_steps(&dem, &self.storm)?;
        if cell_steps <= MOST_TILE_CELL_STEPS {
            return Ok(());
        }
        let duration_minutes = self.storm.duration_seconds / 60.0;
        Err(Error::RunoffTooLong {
            duration_minutes,
            cell_metres: dem.cell_size,
            longest_duration_minutes: duration_minutes * MOST_TILE_CELL_STEPS / cell_steps,
        })
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let dem = self.dem(out, input)?;
        let input = input.raster()?.crop_to(&out.bbox);
        // forked python workers hang waiting on the threads of rayon's global pool
        let pool = rayon::ThreadPoolBuilder::new()
            .build()
            .expect("rayon starts the runoff threads");
        let water = pool.install(|| runoff(&dem, &self.storm))?;
        let bands = [water.depth, water.discharge, water.discharge_per_metre].map(|mut band| {
            band.cell_size = input.resolution;
            band
        });
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(bands.into())?,
            ..input
        }))
    }
}
