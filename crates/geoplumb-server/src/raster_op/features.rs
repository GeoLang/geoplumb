use std::collections::HashMap;

use geoplumb::chunk::VectorChunk;
use geoplumb::elements::project_geometry;
use geoplumb::export::{COG_TILE_PX, ExportGrid};
use geoplumb::window::WindowReq;
use geoplumb::{Chunk, Crs, Engine, NodeId, VectorFeature};
use terrano_core::Raster;

use super::published::PublishedOp;

// lines and outlines of noise have no limit but these, and joining them takes 350 and 650 bytes a point
pub(super) const MOST_CONTOUR_POINTS: f64 = 5e5;
pub(super) const MOST_OUTLINE_POINTS: f64 = 3e5;
// of one processor
pub(super) const MOST_LINKING_SECONDS: f64 = 4.0;

fn strips(grid: &ExportGrid) -> impl Iterator<Item = WindowReq> {
    (0..grid.rows).step_by(COG_TILE_PX).map(|first_row| {
        let strip = ExportGrid {
            origin_y: grid.origin_y - first_row as f64 * grid.pixel_size,
            rows: COG_TILE_PX.min(grid.rows - first_row),
            ..*grid
        };
        WindowReq {
            bbox: strip.bbox(),
            resolution: grid.pixel_size,
            time: None,
        }
    })
}

struct ContourSteps {
    // how many lines are below each cell, NaN without a height
    steps: Vec<f64>,
    width: usize,
}

impl ContourSteps {
    fn new(heights: &Raster, interval: f64, base: f64) -> ContourSteps {
        let step = |&height: &f64| match heights.is_nodata(height) {
            true => f64::NAN,
            false => ((height - base) / interval).floor(),
        };
        ContourSteps {
            steps: heights.data().iter().map(step).collect(),
            width: heights.width(),
        }
    }

    // a line has a point at each side between two cell centres that it crosses
    fn points(&self) -> f64 {
        // f64::max gives the other number for NaN
        let crossed =
            |index: usize, other: usize| (self.steps[index] - self.steps[other]).abs().max(0.0);
        (0..self.steps.len())
            .map(|index| {
                let has_right = (index + 1) % self.width > 0;
                let has_below = index + self.width < self.steps.len();
                let across = if has_right {
                    crossed(index, index + 1)
                } else {
                    0.0
                };
                let down = if has_below {
                    crossed(index, index + self.width)
                } else {
                    0.0
                };
                across + down
            })
            .sum()
    }

    fn add_segments(&self, first_row: usize, chunk_px: usize, segments: &mut SegmentCounts) {
        for index in self.width..self.steps.len() {
            let column = index % self.width;
            if column == 0 {
                continue;
            }
            let corners = [index, index - 1, index - self.width, index - self.width - 1]
                .map(|corner| self.steps[corner]);
            if corners.iter().any(|step| step.is_nan()) {
                continue;
            }
            let lowest = corners.iter().copied().fold(f64::INFINITY, f64::min);
            let highest = corners.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let chunk = (
                (first_row + index / self.width) / chunk_px,
                column / chunk_px,
            );
            for level in lowest as i64..highest as i64 {
                *segments.entry((chunk, level)).or_default() += 1.0;
            }
        }
    }
}

// by chunk and by level
type SegmentCounts = HashMap<((usize, usize), i64), f64>;

fn linking_seconds(segments: &SegmentCounts) -> f64 {
    // terrano's contours looks for the next piece of a line among all pieces of its level: 0.26 for each pair
    const NANOSECONDS_PER_PAIR: f64 = 0.4;
    let pairs: f64 = segments.values().map(|count| count * count).sum();
    pairs * NANOSECONDS_PER_PAIR * 1e-9
}

// an outline has a point where the four cells around a corner are not two and two side by side
fn points_of_outlines(classes: &Raster) -> f64 {
    let width = classes.width();
    let cells = classes.data();
    let same = |a: f64, b: f64| a == b || (classes.is_nodata(a) && classes.is_nodata(b));
    let corners = (width..cells.len()).filter(|index| index % width > 0);
    let points = corners.filter(|&index| {
        let (top_left, top_right) = (cells[index - width - 1], cells[index - width]);
        let (bottom_left, bottom_right) = (cells[index - 1], cells[index]);
        let straight_down = same(top_left, bottom_left) && same(top_right, bottom_right);
        let straight_across = same(top_left, top_right) && same(bottom_left, bottom_right);
        !straight_down && !straight_across
    });
    points.count() as f64
}

async fn raster_strip(engine: &Engine, node: NodeId, strip: WindowReq) -> Result<Raster, String> {
    let pulled = engine.pull(node, strip).await.and_then(Chunk::into_raster);
    let pulled = pulled.map_err(|e| e.to_string())?;
    let cells = pulled.bands.band(0).expect("one band").to_raster();
    cells
        .map(|cells| cells.into_owned())
        .map_err(|e| e.to_string())
}

async fn check_contours(
    raster: &Engine,
    node: NodeId,
    grid: &ExportGrid,
    interval: f64,
    base: f64,
) -> Result<(), String> {
    let chunk_px = raster.caps(node).raster().chunk_px as usize;
    let mut points = 0.0;
    let mut segments = SegmentCounts::new();
    for (index, strip) in strips(grid).enumerate() {
        let steps = ContourSteps::new(&raster_strip(raster, node, strip).await?, interval, base);
        points += steps.points();
        if points > MOST_CONTOUR_POINTS {
            return Err(format!(
                "the lines have more than {MOST_CONTOUR_POINTS} points, which is the most: choose a larger height between two lines, a larger cell size or a smaller region"
            ));
        }
        steps.add_segments(index * COG_TILE_PX, chunk_px, &mut segments);
        if linking_seconds(&segments) > MOST_LINKING_SECONDS {
            return Err(
                "the ground is too rough for lines at this height between them: smooth it with focal first, or choose a larger height or cell size"
                    .into(),
            );
        }
    }
    Ok(())
}

async fn check_outlines(raster: &Engine, node: NodeId, grid: &ExportGrid) -> Result<(), String> {
    let mut points = 0.0;
    for strip in strips(grid) {
        points += points_of_outlines(&raster_strip(raster, node, strip).await?);
        if points > MOST_OUTLINE_POINTS {
            return Err(format!(
                "the outlines have more than {MOST_OUTLINE_POINTS} points, which is the most: choose a larger cell size or a smaller region, or remove small patches with sieve first"
            ));
        }
    }
    Ok(())
}

pub(super) async fn check_features(
    op: &PublishedOp,
    raster: &Engine,
    node: NodeId,
    grid: &ExportGrid,
) -> Result<(), String> {
    match op {
        PublishedOp::Contours { interval, base } => {
            check_contours(raster, node, grid, *interval, *base).await
        }
        PublishedOp::Polygonize => check_outlines(raster, node, grid).await,
        _ => Ok(()),
    }
}

pub(super) async fn features_of(
    engine: &Engine,
    node: NodeId,
    grid: &ExportGrid,
) -> Result<Vec<VectorFeature>, String> {
    let mut fragments = Vec::new();
    for strip in strips(grid) {
        let pulled = engine
            .pull(node, strip)
            .await
            .and_then(Chunk::into_vector)
            .map_err(|e| e.to_string())?;
        fragments.extend(pulled.crop_to(&strip.bbox).features);
    }
    let crs = engine.caps(node).crs().clone();
    let whole = VectorChunk::new(fragments, grid.bbox(), grid.pixel_size, crs);
    Ok(whole.dissolve().features)
}

pub(super) fn in_lonlat(
    features: Vec<VectorFeature>,
    crs: &Crs,
) -> Result<Vec<VectorFeature>, String> {
    let to_lonlat =
        projicio_core::Transform::new(&crs.transform_input(), &Crs::wgs84().transform_input())
            .map_err(|e| e.to_string())?;
    features
        .into_iter()
        .map(|feature| {
            Ok(VectorFeature {
                geometry: project_geometry(&feature.geometry, &to_lonlat)
                    .map_err(|e| e.to_string())?,
                ..feature
            })
        })
        .collect()
}
