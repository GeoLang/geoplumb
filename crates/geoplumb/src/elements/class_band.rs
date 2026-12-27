use crate::bands::{RasterBands, narrowed, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{Fanin, FaninInput};
use crate::error::{Error, Result};
use crate::resample::sample_point;
use crate::window::{Bbox, GridSpec, WindowReq};

pub struct ClassBand {
    image_bands: u16,
    class_bounds: Option<Bbox>,
}

impl ClassBand {
    pub fn new(image_bands: u16) -> ClassBand {
        ClassBand {
            image_bands,
            class_bounds: None,
        }
    }

    fn with_class_last<T: Copy + PartialEq>(&self, image: T, class: T) -> Vec<T> {
        let mut bands = vec![image; usize::from(self.image_bands)];
        bands.push(class);
        bands
    }
}

impl Fanin for ClassBand {
    fn identity(&self) -> String {
        format!("ClassBand bands={}", self.image_bands)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask {
                bands: false,
                dtypes: false,
                value_kinds: false,
                chunk_px: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(self.image_bands + 1),
                dtypes: SetField::one(BandDtypes::from_bands(
                    self.with_class_last(Dtype::F32, Dtype::F64),
                )),
                value_kinds: SetField::one(BandKinds::from_bands(
                    self.with_class_last(ValueKind::Continuous, ValueKind::Categorical),
                )),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, inputs: &[FaninInput], _output: &Caps) -> Result<()> {
        let [_, classes] = inputs else {
            return Err(Error::InvalidGraph(format!(
                "the class band takes an image and then the classes, wired with {} inputs",
                inputs.len()
            )));
        };
        let caps = classes.caps.raster();
        if caps.bands != 1 || caps.value_kinds.band(0) != ValueKind::Categorical {
            return Err(Error::InvalidGraph(format!(
                "a class layer has one band of class codes, value_kind = \"categorical\" in a layer file, \
                 and this one has {} of kind {:?}",
                caps.bands,
                caps.value_kinds.band(0)
            )));
        }
        self.class_bounds = classes.area.data_bounds;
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
            // stac layers of land cover have no scene at the time of the image
            _ => out.with_time(None),
        }
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        dirty.expand(resolution)
    }

    fn compute(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        let image = inputs[0].raster()?.crop_to(&out.bbox);
        let classes = inputs[1].raster()?;
        let codes = classes.band_within(0, self.class_bounds)?;
        let (columns, rows, resolution) = (image.width(), image.height(), image.resolution);
        let nearest_codes = (0..columns * rows)
            .map(|index| {
                let x = image.bbox.min_x + ((index % columns) as f64 + 0.5) * resolution;
                let y = image.bbox.max_y - ((index / columns) as f64 + 0.5) * resolution;
                sample_point(ValueKind::Categorical, &codes, classes, x, y).unwrap_or(f64::NAN)
            })
            .collect();
        let mut bands = (0..image.bands.band_count())
            .map(|band| narrowed_raster(Dtype::F32, &*image.band_within(band, None)?))
            .collect::<Result<Vec<_>>>()?;
        bands.push(narrowed(
            Dtype::F64,
            columns,
            rows,
            resolution,
            nearest_codes,
        )?);
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: image.bbox,
            resolution,
            crs: image.crs.clone(),
        }))
    }
}
