use std::collections::{BTreeMap, HashMap};

use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, FieldMask, RasterPattern, SetField,
    ValueKind, VectorPattern,
};
use crate::chunk::{Chunk, VectorChunk, VectorFeature, clip_geometry};
use crate::element::Transform;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use serde_json::Value;
use terrano_core::{contours, polygonize};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString, MultiLineString, MultiPolygon, Polygon, Ring};

pub(crate) fn one_band(value_kind: ValueKind) -> CapsSet {
    CapsSet::one(CapsPattern::Raster(RasterPattern {
        bands: SetField::one(1),
        value_kinds: SetField::one(BandKinds::from(value_kind)),
        ..RasterPattern::default()
    }))
}

fn raster_to_features(value_kind: ValueKind) -> Constraint {
    Constraint::Derived {
        input: one_band(value_kind),
        passthrough: FieldMask {
            crs: true,
            resolution: true,
            chunk_px: true,
            dtypes: false,
            bands: false,
            value_kinds: false,
            masked: false,
        },
        output: CapsPattern::Vector(VectorPattern::default()),
    }
}

fn ordered_feature_id(index: i64) -> Result<u64> {
    // geopackage fids are signed, and zonal labels and javascript map clients read ids as f64, exact up to 2^53
    const ID_OF_ZERO: i64 = 1 << 52;
    if index.unsigned_abs() > ID_OF_ZERO.unsigned_abs() {
        return Err(Error::Source(format!(
            "a contour level index or class code of {index} is past 2^52 and has no feature id"
        )));
    }
    Ok((ID_OF_ZERO + index) as u64)
}

struct TileAxis {
    start: f64,
    end: f64,
    cells: i64,
    step: f64,
}

impl TileAxis {
    fn x(out: &WindowReq) -> TileAxis {
        TileAxis {
            start: out.bbox.min_x,
            end: out.bbox.max_x,
            cells: (out.bbox.width() / out.resolution).round() as i64,
            step: out.resolution,
        }
    }

    fn y(out: &WindowReq) -> TileAxis {
        TileAxis {
            start: out.bbox.max_y,
            end: out.bbox.min_y,
            cells: (out.bbox.height() / out.resolution).round() as i64,
            step: -out.resolution,
        }
    }

    fn position(&self, cell: i64, within: f64) -> f64 {
        // a seam is the same f64 in both tiles beside it
        if 2 * cell < self.cells {
            self.start + (cell as f64 + within) * self.step
        } else {
            self.end - ((self.cells - cell) as f64 - within) * self.step
        }
    }
}

pub struct Contours {
    interval: f64,
    base: f64,
    input_extent: Option<Bbox>,
}

impl Contours {
    pub fn new(interval: f64, base: f64) -> Contours {
        Contours {
            interval,
            base,
            input_extent: None,
        }
    }
}

impl Transform for Contours {
    fn identity(&self) -> String {
        format!("Contours interval={:?} base={:?}", self.interval, self.base)
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(ValueKind::Continuous)
    }

    fn configure(
        &mut self,
        _input: &Caps,
        input_extent: Option<Bbox>,
        _output: &Caps,
    ) -> Result<()> {
        if !(self.interval.is_finite() && self.interval > 0.0) {
            return Err(Error::InvalidGraph(format!(
                "contours need a positive interval, got {}",
                self.interval
            )));
        }
        if !self.base.is_finite() {
            return Err(Error::InvalidGraph(format!(
                "contours need a finite base, got {}",
                self.base
            )));
        }
        self.input_extent = input_extent;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(out.with_window(out.bbox.expand(out.resolution), out.resolution))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let band = input.band_within(0, self.input_extent)?;
        let (x_axis, y_axis) = (TileAxis::x(out), TileAxis::y(out));
        let halo_columns = ((out.bbox.min_x - input.bbox.min_x) / out.resolution).round() as i64;
        let halo_rows = ((input.bbox.max_y - out.bbox.max_y) / out.resolution).round() as i64;
        let mut levels: BTreeMap<i64, (f64, Vec<LineString>)> = BTreeMap::new();
        for line in contours(&band, self.interval, self.base) {
            let coords = line
                .vertices
                .iter()
                .map(|v| {
                    Coord::new(
                        x_axis.position(v.col as i64 - halo_columns, 0.5 + v.col_fraction),
                        y_axis.position(v.row as i64 - halo_rows, 0.5 + v.row_fraction),
                    )
                })
                .collect();
            levels
                .entry(line.level_index)
                .or_insert_with(|| (line.level, Vec::new()))
                .1
                .push(LineString::new(coords));
        }
        let features = levels
            .into_iter()
            .filter_map(|(index, (elevation, lines))| {
                let lines = FeatureGeometry::MultiLineString(MultiLineString::new(lines));
                let geometry = clip_geometry(&lines, &out.bbox).into_iter().next()?;
                Some(ordered_feature_id(index).map(|id| VectorFeature {
                    id,
                    geometry,
                    properties: HashMap::from([("elevation".to_string(), Value::from(elevation))]),
                }))
            })
            .collect::<Result<_>>()?;
        Ok(Chunk::Vector(VectorChunk::new(
            features,
            out.bbox,
            out.resolution,
            input.crs.clone(),
        )))
    }
}

// f64 represents every integer up to this one and not all above it
const LARGEST_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;

fn class_code(value: f64) -> Result<i64> {
    if value.fract() != 0.0 || value.abs() > LARGEST_EXACT_INTEGER {
        return Err(Error::Source(format!(
            "polygonize takes integer class codes, the raster holds {value}"
        )));
    }
    Ok(value as i64)
}

#[derive(Default)]
pub struct Polygonize {
    input_extent: Option<Bbox>,
}

impl Transform for Polygonize {
    fn identity(&self) -> String {
        "Polygonize".into()
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(ValueKind::Categorical)
    }

    fn configure(
        &mut self,
        _input: &Caps,
        input_extent: Option<Bbox>,
        _output: &Caps,
    ) -> Result<()> {
        self.input_extent = input_extent;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let band = input.band_within(0, self.input_extent)?;
        let (x_axis, y_axis) = (TileAxis::x(out), TileAxis::y(out));
        let mut cells = band.into_owned();
        cells.cell_size = 1.0;
        let mut classes: BTreeMap<i64, Vec<Polygon>> = BTreeMap::new();
        for region in polygonize(&cells) {
            let code = class_code(region.value)?;
            // terrano's ring vertices are whole cell corners, column then row
            let mut rings = region.rings.iter().map(|ring| {
                Ring::new(
                    ring.iter()
                        .map(|&(column, row)| {
                            Coord::new(
                                x_axis.position(column as i64, 0.0),
                                y_axis.position(row as i64, 0.0),
                            )
                        })
                        .collect(),
                )
            });
            let exterior = rings.next().expect("terrano puts the exterior first");
            classes
                .entry(code)
                .or_default()
                .push(Polygon::new(exterior, rings.collect()));
        }
        let features = classes
            .into_iter()
            .map(|(code, polygons)| {
                Ok(VectorFeature {
                    id: ordered_feature_id(code)?,
                    geometry: FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons)),
                    properties: HashMap::from([("value".to_string(), Value::from(code))]),
                })
            })
            .collect::<Result<_>>()?;
        Ok(Chunk::Vector(VectorChunk::new(
            features,
            out.bbox,
            out.resolution,
            input.crs.clone(),
        )))
    }
}
