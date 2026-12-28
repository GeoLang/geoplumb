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

pub(super) fn strips(grid: &ExportGrid) -> impl Iterator<Item = WindowReq> {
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

// a line has a point at each side between two cell centres that it crosses
fn points_of_contours(heights: &Raster, interval: f64, base: f64) -> f64 {
    let lines_below = |&height: &f64| match heights.is_nodata(height) {
        true => f64::NAN,
        false => ((height - base) / interval).floor(),
    };
    let steps: Vec<f64> = heights.data().iter().map(lines_below).collect();
    let width = heights.width();
    // f64::max gives the other number for NaN
    let crossed = |index: usize, other: usize| (steps[index] - steps[other]).abs().max(0.0);
    let across = (0..steps.len()).filter(|index| (index + 1) % width > 0);
    let down = 0..steps.len() - width;
    across.map(|index| crossed(index, index + 1)).sum::<f64>()
        + down.map(|index| crossed(index, index + width)).sum::<f64>()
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
    let mut points = 0.0;
    for strip in strips(grid) {
        points += points_of_contours(&raster_strip(raster, node, strip).await?, interval, base);
        if points > MOST_CONTOUR_POINTS {
            return Err(format!(
                "the lines have more than {MOST_CONTOUR_POINTS} points, which is the most: choose a larger height between two lines, a larger cell size or a smaller region"
            ));
        }
    }
    Ok(())
}

pub(super) async fn check_outlines(
    raster: &Engine,
    node: NodeId,
    grid: &ExportGrid,
    most_points: f64,
    or_else: &str,
) -> Result<(), String> {
    let mut points = 0.0;
    for strip in strips(grid) {
        points += points_of_outlines(&raster_strip(raster, node, strip).await?);
        if points > most_points {
            return Err(format!(
                "the outlines have more than {most_points} points, which is the most: choose a larger cell size or a smaller region, or {or_else}"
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
        PublishedOp::Polygonize => {
            check_outlines(
                raster,
                node,
                grid,
                MOST_OUTLINE_POINTS,
                "remove small patches with sieve first",
            )
            .await
        }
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
