use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask,
    RasterPattern, SetField, ValueKind, VectorPattern,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::check_crs_and_region;
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};
use serde_json::Value;
use terrano_core::{GridPlace, HeightLine, SpotHeight, heights_from_contours};
use topoi_core::Coord;
use topoi_core::geojson::FeatureGeometry;

// a contour just outside the region shapes the ground at its edge
const LEAST_MARGIN_CELLS: usize = 32;

pub fn contour_margin_cells(margin: f64, resolution: f64) -> usize {
    LEAST_MARGIN_CELLS.max((margin / resolution).ceil() as usize)
}

#[derive(Default)]
struct MeasuredHeights {
    lines: Vec<HeightLine>,
    spots: Vec<SpotHeight>,
}

impl MeasuredHeights {
    fn add(
        &mut self,
        geometry: &FeatureGeometry,
        height: f64,
        place: &impl Fn(&Coord) -> GridPlace,
    ) -> Result<()> {
        let mut add_line = |coords: &[Coord]| {
            self.lines.push(HeightLine {
                height,
                places: coords.iter().map(place).collect(),
            });
        };
        match geometry {
            FeatureGeometry::LineString(line) => add_line(line.coords()),
            FeatureGeometry::MultiLineString(lines) => {
                for line in lines.linestrings() {
                    add_line(line.coords());
                }
            }
            FeatureGeometry::Point(point) => self.spots.push(SpotHeight {
                height,
                place: place(&point.0),
            }),
            FeatureGeometry::MultiPoint(points) => {
                self.spots
                    .extend(points.points().iter().map(|point| SpotHeight {
                        height,
                        place: place(&point.0),
                    }));
            }
            FeatureGeometry::GeometryCollection(members) => {
                for member in members {
                    self.add(member, height, place)?;
                }
            }
            // a tile cuts areas along its edges, which are no contours
            FeatureGeometry::Polygon(_) | FeatureGeometry::MultiPolygon(_) => {
                return Err(Error::Source(
                    "heights_from_contours takes lines and points, and the layer has areas: take their outlines as lines".into(),
                ));
            }
        }
        Ok(())
    }

    fn check_heights_differ(&self) -> Result<()> {
        let of_lines = self.lines.iter().map(|line| line.height);
        let mut heights = of_lines.chain(self.spots.iter().map(|spot| spot.height));
        match heights.next() {
            Some(first) if heights.all(|height| height == first) => Err(Error::Source(format!(
                "heights_from_contours: all lines and points here have the height {first}, which makes level ground. Pick the column with the heights, or take an area with contours of other heights"
            ))),
            _ => Ok(()),
        }
    }
}

pub struct HeightsFromContours {
    property: String,
    crs: Crs,
    region: Bbox,
    resolution: f64,
    // in units of the crs
    margin: f64,
    input_resolution: f64,
}

impl HeightsFromContours {
    // the property is the height of each line and point
    pub fn new(
        property: String,
        crs: Crs,
        region: Bbox,
        resolution: f64,
    ) -> Result<HeightsFromContours> {
        if !(resolution.is_finite() && resolution > 0.0) {
            return Err(Error::InvalidGraph(format!(
                "heights_from_contours resolution has to be positive, got {resolution}"
            )));
        }
        Ok(HeightsFromContours {
            property,
            crs,
            region,
            resolution,
            margin: 0.0,
            input_resolution: f64::NAN,
        })
    }

    pub fn with_margin(self, margin: f64) -> HeightsFromContours {
        HeightsFromContours { margin, ..self }
    }
}

impl Transform for HeightsFromContours {
    fn identity(&self) -> String {
        format!(
            "HeightsFromContours property={:?} crs={:?} region={:?} resolution={:?} margin={:?}",
            self.property, self.crs, self.region, self.resolution, self.margin
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Vector(VectorPattern {
                crs: SetField::one(self.crs.clone()),
                ..VectorPattern::default()
            })),
            passthrough: FieldMask {
                crs: true,
                chunk_px: true,
                resolution: false,
                dtypes: false,
                bands: false,
                value_kinds: false,
                masked: false,
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(1),
                dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.input_resolution = area.grid.base_resolution;
        check_crs_and_region("heights_from_contours", &self.crs, &self.region)
    }

    fn output_grid(
        &self,
        input: &GridSpec,
        _input_extent: Option<Bbox>,
    ) -> Result<(GridSpec, Option<Bbox>)> {
        let grid = GridSpec {
            origin_x: self.region.min_x,
            origin_y: self.region.max_y,
            base_resolution: self.resolution,
            ..*input
        };
        Ok((grid, Some(self.region)))
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        // VecSrc drops the corners of its lines above its base resolution
        let margin = contour_margin_cells(self.margin, out.resolution) as f64 * out.resolution;
        Ok(out.with_window(out.bbox.expand(margin), self.input_resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.vector()?;
        let resolution = out.resolution;
        let columns = (out.bbox.width() / resolution).round() as usize;
        let rows = (out.bbox.height() / resolution).round() as usize;
        let margin_cells = contour_margin_cells(self.margin, resolution);
        let margin = margin_cells as f64;
        let place = |coord: &Coord| GridPlace {
            column: (coord.x - out.bbox.min_x) / resolution - 0.5 + margin,
            row: (out.bbox.max_y - coord.y) / resolution - 0.5 + margin,
        };
        let mut measured = MeasuredHeights::default();
        for feature in &input.features {
            let height = feature
                .properties
                .get(&self.property)
                .and_then(Value::as_f64);
            let height = height.ok_or_else(|| {
                Error::Source(format!(
                    "heights_from_contours: feature {} has no number in {}, leave such features out with vec_filter",
                    feature.id, self.property
                ))
            })?;
            measured.add(&feature.geometry, height, &place)?;
        }
        measured.check_heights_differ()?;
        let mut data = vec![f64::NAN; columns * rows];
        if !(measured.lines.is_empty() && measured.spots.is_empty()) {
            let (wide_columns, wide_rows) = (columns + 2 * margin_cells, rows + 2 * margin_cells);
            let heights = heights_from_contours(
                wide_columns,
                wide_rows,
                resolution,
                &measured.lines,
                &measured.spots,
            )?;
            for (cell, value) in data.iter_mut().enumerate() {
                let (row, column) = (cell / columns + margin_cells, cell % columns + margin_cells);
                *value = heights.data()[row * wide_columns + column];
            }
        }
        let band = terrano_core::Raster::from_vec(columns, rows, data, resolution, f64::NAN)?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![band])?,
            bbox: out.bbox,
            resolution,
            crs: input.crs.clone(),
        }))
    }
}
