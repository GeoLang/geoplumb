use std::collections::HashSet;

use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::basin_report::check_storm_rain;
use crate::error::{Error, Result};
use crate::window::WindowReq;
use terrano_core::{Raster, curve_number_runoff_mm};

fn map_cells(cells: &Raster, value: impl Fn(f64) -> Option<f64>) -> Result<Raster> {
    let values = cells
        .data()
        .iter()
        .map(|&cell| match cells.is_nodata(cell) {
            true => f64::NAN,
            false => value(cell).unwrap_or(f64::NAN),
        })
        .collect();
    Ok(Raster::from_vec(
        cells.width(),
        cells.height(),
        values,
        cells.cell_size,
        f64::NAN,
    )?)
}

pub(crate) fn one_band_of(value_kind: ValueKind) -> CapsSet {
    CapsSet::one(CapsPattern::Raster(RasterPattern {
        bands: SetField::one(1),
        value_kinds: SetField::one(BandKinds::from(value_kind)),
        ..RasterPattern::default()
    }))
}

pub struct ClassValues {
    // class and value
    values: Vec<(f64, f64)>,
}

impl ClassValues {
    pub fn new(values: Vec<(f64, f64)>) -> ClassValues {
        ClassValues { values }
    }
}

impl Transform for ClassValues {
    fn identity(&self) -> String {
        format!("ClassValues {:?}", self.values)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            one_band_of(ValueKind::Categorical),
            ValueKind::Continuous,
            Dtype::F64,
        )
    }

    fn configure(&mut self, _input: &Caps, _area: InputArea, _output: &Caps) -> Result<()> {
        let mut classes = HashSet::new();
        if let Some((class, _)) = self
            .values
            .iter()
            .find(|(class, _)| !classes.insert(class.to_bits()))
        {
            return Err(Error::InvalidGraph(format!(
                "class {class} is in the table twice"
            )));
        }
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let classes = input.bands.band(0).expect("one band").to_raster()?;
        let value_of = |cell| {
            let listed = self.values.iter().find(|(class, _)| *class == cell)?;
            Some(listed.1)
        };
        let values = map_cells(&classes, value_of)?;
        drop(classes);
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![values])?,
            ..input
        }))
    }
}

pub struct CurveNumberRunoff {
    rain_mm: f64,
}

impl CurveNumberRunoff {
    pub fn new(rain_mm: f64) -> CurveNumberRunoff {
        CurveNumberRunoff { rain_mm }
    }
}

impl Transform for CurveNumberRunoff {
    fn identity(&self) -> String {
        format!("CurveNumberRunoff rain_mm={:?}", self.rain_mm)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: one_band_of(ValueKind::Continuous),
            passthrough: FieldMask {
                bands: false,
                value_kinds: false,
                dtypes: false,
                masked: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(2),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, _input: &Caps, _area: InputArea, _output: &Caps) -> Result<()> {
        check_storm_rain("curve number runoff", self.rain_mm)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let curve_numbers = input.bands.band(0).expect("one band").to_raster()?;
        let runoff = map_cells(&curve_numbers, |curve_number| {
            Some(curve_number_runoff_mm(self.rain_mm, curve_number))
        })?;
        let curve_numbers = map_cells(&curve_numbers, Some)?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![runoff, curve_numbers])?,
            ..input
        }))
    }
}
