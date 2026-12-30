use std::collections::HashMap;
use std::ops::Range;

use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, VectorChunk, VectorFeature};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{check_crs_and_region, check_ground_distances};
use crate::elements::raster_vector::{
    class_code, class_outlines, points_of_outlines, raster_to_features,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use serde_json::json;
use terrano_core::{Connectedness, NO_PATCH, Patch, Raster, label_patches, measure_patches};
use topoi_core::MultiPolygon;
use topoi_core::geojson::FeatureGeometry;

// about a million corners, since most points are corners of two patches or more
pub const MOST_PATCH_POINTS: f64 = 5e5;
pub const MOST_PATCHES: usize = 2_000_000;

#[derive(Debug, Clone, Copy)]
pub struct PatchSettings {
    pub connectedness: Connectedness,
    pub smallest_drawn_square_metres: f64,
    pub most_points: f64,
}

pub struct PatchGrid {
    pub window: WindowReq,
    pub crs: Crs,
}

pub struct MeasuredPatches {
    pub patches: Vec<Patch>,
    // none when the outlines have more points than the settings allow
    pub features: Option<Vec<VectorFeature>>,
}

impl PatchSettings {
    pub fn measure(&self, classes: Raster, grid: &PatchGrid) -> Result<MeasuredPatches> {
        let cell_metres = grid.window.resolution * grid.crs.metres_per_unit()?;
        let width = classes.width();
        let labels = label_patches(&classes, self.connectedness);
        if labels.values.len() > MOST_PATCHES {
            return Err(Error::TooManyPatches {
                found: labels.values.len(),
                most: MOST_PATCHES,
            });
        }
        drop(classes);
        let patches = measure_patches(&labels, width);
        let square_metres = |patch: &Patch| patch.cells as f64 * cell_metres.powi(2);
        let is_drawn: Vec<bool> = patches
            .iter()
            .map(|patch| square_metres(patch) >= self.smallest_drawn_square_metres)
            .collect();
        let drawn = DrawnPatches {
            patch_of_cell: labels.patches,
            width,
            is_drawn,
        };
        if drawn.has_more_points_than(self.most_points)? {
            return Ok(MeasuredPatches {
                patches,
                features: None,
            });
        }
        let features = drawn.outlines(grid)?.into_iter().map(|outline| {
            let patch = &patches[outline.id as usize - 1];
            let nearest = patch.cells_to_nearest.map(|cells| cells * cell_metres);
            let properties = [
                ("value", json!(class_code(patch.value)?)),
                ("square_metres", json!(square_metres(patch))),
                ("perimeter_metres", json!(patch.sides as f64 * cell_metres)),
                ("shape_index", json!(patch.shape_index())),
                ("nearest_metres", json!(nearest)),
            ];
            Ok(VectorFeature {
                properties: properties
                    .map(|(name, value)| (name.to_string(), value))
                    .into(),
                ..outline
            })
        });
        let features = Some(features.collect::<Result<_>>()?);
        Ok(MeasuredPatches { patches, features })
    }
}

struct DrawnPatches {
    patch_of_cell: Vec<u32>,
    width: usize,
    is_drawn: Vec<bool>,
}

impl DrawnPatches {
    fn height(&self) -> usize {
        self.patch_of_cell.len() / self.width
    }

    fn drawn_patch(&self, index: usize) -> Option<u32> {
        let patch = self.patch_of_cell[index];
        (patch != NO_PATCH && self.is_drawn[patch as usize]).then_some(patch)
    }

    fn numbers(&self, rows: Range<usize>, columns: Range<usize>) -> Result<Raster> {
        let (width, height) = (columns.len(), rows.len());
        let cells = rows
            .flat_map(|row| columns.clone().map(move |column| row * self.width + column))
            .map(|index| self.drawn_patch(index).map_or(f64::NAN, f64::from));
        Ok(Raster::from_vec(
            width,
            height,
            cells.collect(),
            1.0,
            f64::NAN,
        )?)
    }

    fn crossings(&self, rows: Range<usize>) -> f64 {
        let corners = rows.flat_map(|row| (1..self.width).map(move |column| (row, column)));
        let crossings = corners.filter(|&(row, column)| {
            let bottom_right = row * self.width + column;
            let around = [
                bottom_right,
                bottom_right - 1,
                bottom_right - self.width - 1,
                bottom_right - self.width,
            ]
            .map(|index| self.drawn_patch(index));
            (0..4).all(|side| around[side] != around[(side + 1) % 4])
        });
        crossings.count() as f64
    }

    fn has_more_points_than(&self, most: f64) -> Result<bool> {
        const STRIP_ROWS: usize = 256;
        let mut points = 0.0;
        // points_of_outlines counts between the rows of a strip, so strips share a row
        for first_row in (0..self.height()).step_by(STRIP_ROWS) {
            let end_row = self.height().min(first_row + STRIP_ROWS + 1);
            points += points_of_outlines(&self.numbers(first_row..end_row, 0..self.width)?);
            // outlines of noise take twice the memory at a corner where four sides meet
            points += self.crossings(first_row + 1..end_row);
            if points > most {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn outlines(&self, grid: &PatchGrid) -> Result<Vec<VectorFeature>> {
        // polygonize takes up to 300 bytes for each cell side of a patch
        const BLOCK_CELLS: usize = 512;
        let WindowReq {
            bbox, resolution, ..
        } = grid.window;
        let x = |column: usize| bbox.min_x + column as f64 * resolution;
        let y = |row: usize| bbox.max_y - row as f64 * resolution;
        let mut fragments = Vec::new();
        for first_row in (0..self.height()).step_by(BLOCK_CELLS) {
            for first_column in (0..self.width).step_by(BLOCK_CELLS) {
                let end_row = self.height().min(first_row + BLOCK_CELLS);
                let end_column = self.width.min(first_column + BLOCK_CELLS);
                let numbers = self.numbers(first_row..end_row, first_column..end_column)?;
                let block = WindowReq {
                    bbox: Bbox::new(x(first_column), y(end_row), x(end_column), y(first_row)),
                    ..grid.window
                };
                let outlines = class_outlines(numbers, &block)?.into_iter();
                fragments.extend(outlines.map(|(patch, polygons)| VectorFeature {
                    id: patch as u64 + 1,
                    geometry: FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons)),
                    properties: HashMap::new(),
                }));
            }
        }
        let whole = VectorChunk::new(fragments, bbox, resolution, grid.crs.clone());
        Ok(whole.dissolve().features)
    }
}

pub struct Patches {
    crs: Crs,
    region: Bbox,
    settings: PatchSettings,
    data_bounds: Option<Bbox>,
}

impl Patches {
    pub fn new(crs: Crs, region: Bbox, settings: PatchSettings) -> Patches {
        Patches {
            crs,
            region,
            settings,
            data_bounds: None,
        }
    }
}

impl Transform for Patches {
    fn identity(&self) -> String {
        format!(
            "Patches crs={:?} region={:?} settings={:?}",
            self.crs, self.region, self.settings
        )
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(1),
            crs: SetField::one(self.crs.clone()),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Categorical)),
            ..RasterPattern::default()
        })))
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("patches", &self.crs, &self.region)?;
        check_ground_distances("patches", &self.crs)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let classes = input.band_within(0, self.data_bounds)?.into_owned();
        let grid = PatchGrid {
            window: *out,
            crs: self.crs.clone(),
        };
        let most = self.settings.most_points;
        let measured = self.settings.measure(classes, &grid)?;
        let features = measured
            .features
            .ok_or(Error::TooManyPatchPoints { most })?;
        Ok(Chunk::Vector(VectorChunk::new(
            features,
            out.bbox,
            out.resolution,
            input.crs.clone(),
        )))
    }
}
