use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::error::{Error, Result};
use crate::window::WindowReq;
use terrano_core::{Criterion, Raster, RuledOutValues, Scoring, check_criteria, suitability};

pub struct Suitability {
    criteria: Vec<Criterion>,
    ruled_out: Vec<RuledOutValues>,
}

impl Suitability {
    pub fn new(criteria: Vec<Criterion>, ruled_out: Vec<RuledOutValues>) -> Suitability {
        Suitability {
            criteria,
            ruled_out,
        }
    }
}

impl Transform for Suitability {
    fn identity(&self) -> String {
        format!(
            "Suitability criteria={:?} ruled_out={:?}",
            self.criteria, self.ruled_out
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask {
                bands: false,
                value_kinds: false,
                dtypes: false,
                masked: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(1),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, input: &Caps, _area: InputArea, _output: &Caps) -> Result<()> {
        let refused = |reason: String| Error::InvalidGraph(format!("suitability: {reason}"));
        check_criteria(&self.criteria, &self.ruled_out).map_err(|e| refused(e.to_string()))?;
        let input = input.raster();
        let scored = self.criteria.iter().map(|criterion| criterion.band);
        let ruled_out = self.ruled_out.iter().map(|values| values.band);
        if let Some(missing) = scored
            .chain(ruled_out)
            .find(|band| *band >= usize::from(input.bands))
        {
            return Err(refused(format!(
                "there is no band b{missing}, the last one is b{}",
                input.bands - 1
            )));
        }
        let is_numbers = |band: usize| input.value_kinds.band(band) != ValueKind::Categorical;
        let averages = "read as numbers, whose averages are codes of other classes. Pick its raster under the rasters of classes, and there as well if it is the first one. In a layer file give its source value_kind = \"categorical\"";
        for Criterion { band, scoring, .. } in &self.criteria {
            if matches!(scoring, Scoring::Classes(_)) && is_numbers(*band) {
                return Err(refused(format!(
                    "b{band} has a table of classes and is {averages}"
                )));
            }
        }
        for RuledOutValues { band, from, to } in &self.ruled_out {
            if from == to && is_numbers(*band) {
                return Err(refused(format!(
                    "b{band} has the one value {from} ruled out, as for a class, and is {averages}. For measured values rule out a range"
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
        let bands = input.bands.bands().iter();
        let bands = bands.map(|band| Ok(band.to_raster()?));
        let bands = bands.collect::<Result<Vec<_>>>()?;
        let bands: Vec<&Raster> = bands.iter().map(|band| band.as_ref()).collect();
        let scores = suitability(&bands, &self.criteria, &self.ruled_out)?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![scores])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
