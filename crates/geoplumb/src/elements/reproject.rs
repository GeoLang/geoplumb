use std::borrow::Cow;
use std::collections::BTreeSet;

use crate::bands::RasterBands;
use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask, RasterPattern,
    SetField, VectorPattern,
};
use crate::chunk::{Chunk, RasterChunk, VectorChunk, VectorFeature, clip_geometry};
use crate::element::{InputArea, Transform};
use crate::elements::proj_grids::proj_grid_versions;
use crate::error::{Error, Result};
use crate::resample::{
    OutputGrid, Resampling, ScaleWindow, kernel_scale, mapped_in_parallel, resampled_band,
    resampled_bands,
};
use crate::window::{Bbox, DirtyArea, GridSpec, WindowReq};
use projicio_core::Coord3d;
use projicio_core::iso19111;
use projicio_core::iso19111::operation::ParameterValue;
use terrano_core::TypedBand;
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

pub struct Reproject {
    to: Crs,
    output_anchor: Option<GridAnchor>,
    resampling: Option<GridResampling>,
    input_cells_per_pixel: f64,
    configured: Option<ConfiguredReprojection>,
}

#[derive(Clone, Copy, Debug)]
pub struct GridResampling {
    pub method: Resampling,
    pub scale_extent: Bbox,
}

struct ConfiguredReprojection {
    from: Crs,
    data_bounds: Option<Bbox>,
    kind: ReprojectedKind,
    forward: CrsTransform,
    inverse: CrsTransform,
    poles: Vec<ProjectedPole>,
}

#[derive(Clone, Copy)]
struct ProjectedPole {
    latitude: f64,
    x: f64,
    y: f64,
}

pub(crate) trait PointTransform: Sync {
    fn convert(&self, point: Coord3d) -> std::result::Result<Coord3d, projicio_core::Error>;
}

impl PointTransform for projicio_core::Transform {
    fn convert(&self, point: Coord3d) -> std::result::Result<Coord3d, projicio_core::Error> {
        projicio_core::Transform::convert(self, point)
    }
}

enum CrsTransform {
    // projicio checks latitudes even between equal crs, and stored cells count past 90
    SameCrs,
    Projected(Box<projicio_core::Transform>),
}

impl PointTransform for CrsTransform {
    fn convert(&self, point: Coord3d) -> std::result::Result<Coord3d, projicio_core::Error> {
        match self {
            CrsTransform::SameCrs => Ok(point),
            CrsTransform::Projected(transform) => transform.convert(point),
        }
    }
}

fn crs_transform(from: &Crs, to: &Crs) -> Result<CrsTransform> {
    if from == to {
        return Ok(CrsTransform::SameCrs);
    }
    projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
        .map(|transform| CrsTransform::Projected(Box::new(transform)))
        .map_err(|e| Error::Projection(e.to_string()))
}

pub fn projected_envelope(from: &Crs, to: &Crs, bbox: &Bbox) -> Result<Bbox> {
    envelope_with_interior(from, &crs_transform(from, to)?, bbox)
}

enum ReprojectedKind {
    Raster { value_kinds: BandKinds },
    Vector { latitude_band: Option<LatitudeBand> },
}

#[derive(Clone, Copy)]
struct LatitudeBand {
    south: f64,
    north: f64,
}

// epsg 3857's area of use ends where web mercator y reaches the half width of its square
const WEB_MERCATOR_MAX_LATITUDE: f64 = 85.051_128_779_806_59;

fn latitude_band(from: &Crs, to: &Crs) -> Result<Option<LatitudeBand>> {
    let geographic = from.is_geographic()?;
    // projicio's web mercator puts the poles far outside its square
    Ok(
        (geographic && *to == Crs::web_mercator()).then_some(LatitudeBand {
            south: -WEB_MERCATOR_MAX_LATITUDE,
            north: WEB_MERCATOR_MAX_LATITUDE,
        }),
    )
}

fn reproject_constraint(crs: SetField<Crs>) -> Constraint {
    Constraint::AnyOf(vec![
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask::without_crs_resolution(),
            output: CapsPattern::Raster(RasterPattern {
                crs: crs.clone(),
                ..RasterPattern::default()
            }),
        },
        Constraint::Derived {
            input: CapsSet::any_vector(),
            passthrough: FieldMask::without_crs_resolution(),
            output: CapsPattern::Vector(VectorPattern {
                crs,
                ..VectorPattern::default()
            }),
        },
    ])
}

#[derive(Clone, Copy)]
struct GridAnchor {
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
}

impl Reproject {
    pub fn new(to: Crs) -> Self {
        Reproject {
            to,
            output_anchor: None,
            resampling: None,
            input_cells_per_pixel: 1.0,
            configured: None,
        }
    }

    pub fn onto_grid(
        to: Crs,
        origin_x: f64,
        origin_y: f64,
        base_resolution: f64,
        resampling: Option<GridResampling>,
    ) -> Self {
        Reproject {
            output_anchor: Some(GridAnchor {
                origin_x,
                origin_y,
                base_resolution,
            }),
            resampling,
            ..Reproject::new(to)
        }
    }

    // an average or the most common value of one input cell is that cell
    pub fn reading_cells_per_pixel(self, input_cells_per_pixel: f64) -> Self {
        Reproject {
            input_cells_per_pixel,
            ..self
        }
    }

    // overviews of the output are for drawing, and would read every input cell again
    fn input_resolution(&self, out: &WindowReq, resolution: f64) -> f64 {
        let is_base = self
            .output_anchor
            .is_some_and(|anchor| out.resolution <= anchor.base_resolution * (1.0 + 1e-9));
        match is_base {
            true => resolution / self.input_cells_per_pixel,
            false => resolution,
        }
    }

    /// auto-plug template: like `constraint` but with the target crs left
    /// free, so the solver retargets it to whatever the demanding side needs
    pub fn adapter() -> crate::element::Adapter {
        crate::element::Adapter {
            template: reproject_constraint(SetField::Any),
            build: Box::new(|target| {
                let crs = match target {
                    CapsPattern::Raster(raster) => &raster.crs,
                    CapsPattern::Vector(vector) => &vector.crs,
                    CapsPattern::PointCloud(_) | CapsPattern::Tensor(_) => return None,
                };
                let SetField::OneOf(crss) = crs else {
                    return None;
                };
                Some(Box::new(Reproject::new(crss[0].clone())))
            }),
        }
    }

    fn configured(&self) -> &ConfiguredReprojection {
        self.configured.as_ref().expect("configured")
    }

    fn proj_grids(&self) -> BTreeSet<String> {
        let from = self.configured.as_ref().map(|configured| &configured.from);
        let Some(from) = from.filter(|from| **from != self.to) else {
            return BTreeSet::new();
        };
        proj_grid_versions(&from.transform_input(), &self.to.transform_input())
            .expect("configure built a transform between the same crs")
    }
}

// gdalwarpoperation.cpp's DEFAULT_STEP_COUNT, points per edge
const SAMPLE_STEPS: usize = 21;

fn sample_steps(min: f64, max: f64) -> impl Iterator<Item = f64> {
    (0..SAMPLE_STEPS).map(move |step| min + (max - min) * step as f64 / (SAMPLE_STEPS - 1) as f64)
}

fn edges(b: &Bbox) -> [Vec<Coord3d>; 4] {
    let along_x = |y: f64| {
        sample_steps(b.min_x, b.max_x)
            .map(|x| Coord3d::new(x, y, 0.0))
            .collect()
    };
    let along_y = |x: f64| {
        sample_steps(b.min_y, b.max_y)
            .map(|y| Coord3d::new(x, y, 0.0))
            .collect()
    };
    [
        along_x(b.max_y),
        along_x(b.min_y),
        along_y(b.min_x),
        along_y(b.max_x),
    ]
}

fn grid_samples(b: &Bbox, edge_inset: f64) -> Vec<Coord3d> {
    // gdal adds a row and a column half a pixel inside each edge, where the edge itself can fail
    let with_insets = |min: f64, max: f64| -> Vec<f64> {
        std::iter::once(min + edge_inset)
            .chain(sample_steps(min, max))
            .chain(std::iter::once(max - edge_inset))
            .collect()
    };
    let xs = with_insets(b.min_x, b.max_x);
    with_insets(b.min_y, b.max_y)
        .into_iter()
        .flat_map(|y| xs.iter().map(move |&x| Coord3d::new(x, y, 0.0)))
        .collect()
}

struct TransformedSamples {
    envelope: Bbox,
    samples: usize,
    failed: usize,
}

fn transformed_samples(t: &impl PointTransform, points: &[Coord3d]) -> TransformedSamples {
    let mut envelope = Bbox::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    let mut failed = 0;
    for &point in points {
        match t.convert(point) {
            Ok(Coord3d { x, y, .. }) if !x.is_nan() && !y.is_nan() => {
                envelope = envelope.union(&Bbox::new(x, y, x, y));
            }
            _ => failed += 1,
        }
    }
    TransformedSamples {
        envelope,
        samples: points.len(),
        failed,
    }
}

fn with_sides_of_jumps(t: &impl PointTransform, edges: &[Vec<Coord3d>; 4], sampled: Bbox) -> Bbox {
    let point = |x: f64, y: f64| Bbox::new(x, y, x, y);
    let mut envelope = sampled;
    for pair in edges.iter().flat_map(|edge| edge.windows(2)) {
        let (mut start, mut end) = (pair[0], pair[1]);
        let (Some(mut start_output), Some(mut end_output)) =
            (converted(t, start), converted(t, end))
        else {
            continue;
        };
        // longitudes jump from 180 to -180 at the antimeridian, and samples beside it can be degrees away from it
        if (start_output.0 - end_output.0).abs() <= sampled.width() / 2.0 {
            continue;
        }
        for _ in 0..BOUNDARY_SEARCH_STEPS {
            let middle = Coord3d::new((start.x + end.x) / 2.0, (start.y + end.y) / 2.0, 0.0);
            let Some(middle_output) = converted(t, middle) else {
                break;
            };
            let jumps_before_middle =
                (start_output.0 - middle_output.0).abs() > (middle_output.0 - end_output.0).abs();
            if jumps_before_middle {
                (end, end_output) = (middle, middle_output);
            } else {
                (start, start_output) = (middle, middle_output);
            }
        }
        envelope = envelope
            .union(&point(start_output.0, start_output.1))
            .union(&point(end_output.0, end_output.1));
    }
    envelope
}

fn envelope(t: &impl PointTransform, b: &Bbox, edge_inset: f64) -> Result<Bbox> {
    // adapted from gdal 3.12's GDALWarpOperation::ComputeSourceWindow, without its special points and retries
    let edges = edges(b);
    let on_edges = transformed_samples(t, &edges.concat());
    if on_edges.failed == 0 {
        return Ok(with_sides_of_jumps(t, &edges, on_edges.envelope));
    }
    let grid = transformed_samples(t, &grid_samples(b, edge_inset));
    // gdal gives up when fewer than five points transform
    if grid.failed + 5 > grid.samples {
        return Err(Error::Projection(format!(
            "too many points ({} out of {}) failed to transform, unable to compute the envelope of {b:?}",
            grid.failed, grid.samples
        )));
    }
    Ok(with_sides_of_jumps(t, &edges, grid.envelope))
}

fn largest_steps_between_samples(t: &impl PointTransform, edges: &[Vec<Coord3d>; 4]) -> (f64, f64) {
    edges
        .iter()
        .flat_map(|edge| edge.windows(2))
        .filter_map(|pair| Some((converted(t, pair[0])?, converted(t, pair[1])?)))
        .fold((0.0, 0.0), |(across, up), (start, end)| {
            (
                (start.0 - end.0).abs().max(across),
                (start.1 - end.1).abs().max(up),
            )
        })
}

fn envelope_with_interior(from: &Crs, forward: &impl PointTransform, b: &Bbox) -> Result<Bbox> {
    let of_edges = envelope(forward, b, 0.0)?;
    if !from.is_geographic()? {
        return Ok(of_edges);
    }
    // transverse mercator sends the equator 90 degrees from its central meridian to infinity, so a globe reaches far past its projected edges
    let of_interior = transformed_samples(forward, &grid_samples(b, 0.0)).envelope;
    let (across, up) = largest_steps_between_samples(forward, &edges(b));
    let edges_enclose_interior = of_interior.min_x >= of_edges.min_x - across
        && of_interior.max_x <= of_edges.max_x + across
        && of_interior.min_y >= of_edges.min_y - up
        && of_interior.max_y <= of_edges.max_y + up;
    Ok(match edges_enclose_interior {
        true => of_edges,
        false => of_edges.union(&of_interior),
    })
}

fn projected_poles(from: &Crs, forward: &impl PointTransform) -> Result<Vec<ProjectedPole>> {
    const SAME_POINT: f64 = 1e-3;
    if !from.is_geographic()? {
        return Ok(Vec::new());
    }
    // polar projections have one point for every longitude of a pole, and no edge of a window around it reaches its latitude
    let pole = |latitude: f64| {
        let at = |longitude: f64| converted(forward, Coord3d::new(longitude, latitude, 0.0));
        let (x, y) = at(0.0)?;
        let (other_x, other_y) = at(90.0)?;
        ((x - other_x).hypot(y - other_y) < SAME_POINT).then_some(ProjectedPole { latitude, x, y })
    };
    Ok([-90.0, 90.0].into_iter().filter_map(pole).collect())
}

/// ground distance a `step` at (x, y) maps to under `t`, the local scale
/// factor that rescales a resolution across the projection
pub(crate) fn local_scale(t: &impl PointTransform, x: f64, y: f64, step: f64) -> Result<f64> {
    let convert = |x: f64| {
        t.convert(Coord3d::new(x, y, 0.0)).map_err(|e| {
            Error::Projection(format!("the scale of a {step} step at ({x}, {y}): {e}"))
        })
    };
    let start = convert(x)?;
    let end = convert(x + step)?;
    Ok((end.x - start.x).hypot(end.y - start.y).max(1e-12))
}

/// the source window a warp reads to fill `bbox` at `resolution`: the
/// inverse-projected envelope widened by `margin_cells` for the kernel, and
/// the source resolution the local scale factor asks for
pub(crate) fn inverse_window(
    inverse: &impl PointTransform,
    bbox: &Bbox,
    resolution: f64,
    margin_cells: f64,
) -> Result<(Bbox, f64)> {
    let envelope = envelope(inverse, bbox, resolution / 2.0)?;
    let cx = (bbox.min_x + bbox.max_x) / 2.0;
    let cy = (bbox.min_y + bbox.max_y) / 2.0;
    let source_resolution = local_scale(inverse, cx, cy, resolution)?;
    Ok((
        envelope.expand(margin_cells * source_resolution),
        source_resolution,
    ))
}

fn input_coverage(input: &RasterChunk) -> Option<Cow<'_, TypedBand>> {
    let mut bands = input.bands.bands().iter();
    // gdalwarp writes 0 outside the input in an integer band without nodata, the same value as a stored 0
    bands
        .any(|band| !Dtype::of(band).marks_absent_cells())
        .then(|| input.bands.mask_or_all_valid())
}

fn with_uncovered_cells_masked(
    bands: Vec<TypedBand>,
    coverage: Option<TypedBand>,
) -> Result<RasterBands> {
    match coverage {
        Some(TypedBand::U8 { samples, nodata }) if samples.values().contains(&0) => {
            RasterBands::with_mask(bands, TypedBand::U8 { samples, nodata })
        }
        _ => RasterBands::new(bands),
    }
}

pub(crate) fn warp_to_grid(
    input: &RasterChunk,
    out: &WindowReq,
    inverse: &impl PointTransform,
    to: &Crs,
    value_kinds: &BandKinds,
) -> Result<RasterChunk> {
    let res = out.resolution;
    let cols = (out.bbox.width() / res).round() as usize;
    let rows = (out.bbox.height() / res).round() as usize;
    // gdal's warp kernel leaves pixels whose center fails to transform at nodata
    let transformed_center = |index: usize| {
        let (row, col) = (index / cols, index % cols);
        let center = Coord3d::new(
            out.bbox.min_x + (col as f64 + 0.5) * res,
            out.bbox.max_y - (row as f64 + 0.5) * res,
            0.0,
        );
        inverse
            .convert(center)
            .ok()
            .filter(|point| !point.x.is_nan() && !point.y.is_nan())
            .map(|point| (point.x, point.y))
    };
    let coverage = input_coverage(input);
    let samples_points_once = input.bands.band_count() == 1 && coverage.is_none();
    let shared_points = (!samples_points_once)
        .then(|| mapped_in_parallel(cols * rows, || (), |_, index| transformed_center(index)));
    let source_point = |index: usize| match &shared_points {
        Some(points) => points[index],
        None => transformed_center(index),
    };
    let center_x = (out.bbox.min_x + out.bbox.max_x) / 2.0;
    let center_y = (out.bbox.min_y + out.bbox.max_y) / 2.0;
    let grid = OutputGrid {
        cols,
        rows,
        cell_size: res,
        cell_size_in_input_crs: local_scale(inverse, center_x, center_y, res)?,
    };
    let bands = input
        .bands
        .bands()
        .iter()
        .enumerate()
        .map(|(bi, band)| resampled_band(band, value_kinds.band(bi), input, &grid, source_point))
        .collect::<Result<_>>()?;
    let coverage = coverage
        .map(|coverage| resampled_band(&coverage, value_kinds.band(0), input, &grid, source_point))
        .transpose()?;
    Ok(RasterChunk {
        bands: with_uncovered_cells_masked(bands, coverage)?,
        bbox: out.bbox,
        resolution: res,
        crs: to.clone(),
    })
}

fn warp_by_method(
    input: &RasterChunk,
    out: &WindowReq,
    inverse: &impl PointTransform,
    to: &Crs,
    resampling: GridResampling,
) -> Result<RasterChunk> {
    let res = out.resolution;
    let cols = (out.bbox.width() / res).round() as usize;
    let rows = (out.bbox.height() / res).round() as usize;
    let to_input_pixel = |col: f64, row: f64| {
        let output_point =
            Coord3d::new(out.bbox.min_x + col * res, out.bbox.max_y - row * res, 0.0);
        let point = inverse.convert(output_point).ok()?;
        (!point.x.is_nan() && !point.y.is_nan()).then_some((
            (point.x - input.bbox.min_x) / input.resolution,
            (input.bbox.max_y - point.y) / input.resolution,
        ))
    };
    let extent = resampling.scale_extent;
    let scale_window = ScaleWindow {
        first_column: (extent.min_x - out.bbox.min_x) / res,
        first_row: (out.bbox.max_y - extent.max_y) / res,
        columns: ((extent.width() / res).round() as usize).max(1),
        rows: ((extent.height() / res).round() as usize).max(1),
    };
    let coverage = input_coverage(input);
    let mut bands = resampled_bands(
        resampling.method,
        input.bands.bands().iter().chain(coverage.as_deref()),
        (cols, rows),
        res,
        || kernel_scale(to_input_pixel, &scale_window),
        to_input_pixel,
    )?;
    let coverage = coverage.and_then(|_| bands.pop());
    Ok(RasterChunk {
        bands: with_uncovered_cells_masked(bands, coverage)?,
        bbox: out.bbox,
        resolution: res,
        crs: to.clone(),
    })
}

/// canonical grid anchors for the common target crs
fn canonical_origin(crs: &Crs) -> Option<(f64, f64)> {
    if *crs == Crs::web_mercator() {
        return Some((-20037508.342789244, 20037508.342789244));
    }
    if *crs == Crs::wgs84() {
        return Some((-180.0, 90.0));
    }
    None
}

impl Transform for Reproject {
    fn identity(&self) -> String {
        let resampling = self
            .resampling
            .map(|resampling| {
                format!(
                    " resampling={resampling:?} cells_per_pixel={:?}",
                    self.input_cells_per_pixel
                )
            })
            .unwrap_or_default();
        let proj_grids = self.proj_grids();
        match self.output_anchor {
            None => format!(
                "Reproject to={:?}{resampling} proj_grids={proj_grids:?}",
                self.to
            ),
            Some(anchor) => format!(
                "Reproject to={:?} grid={},{},{}{resampling} proj_grids={proj_grids:?}",
                self.to, anchor.origin_x, anchor.origin_y, anchor.base_resolution
            ),
        }
    }

    fn constraint(&self) -> Constraint {
        reproject_constraint(SetField::one(self.to.clone()))
    }

    fn configure(&mut self, input: &Caps, area: InputArea, output: &Caps) -> Result<()> {
        let from = input.crs();
        let to = output.crs();
        let kind = match input {
            Caps::Raster(raster) => ReprojectedKind::Raster {
                value_kinds: raster.value_kinds.clone(),
            },
            Caps::Vector(_) if self.resampling.is_some() => {
                return Err(Error::InvalidGraph(
                    "a resampling method applies to a raster, and the input is features"
                        .to_string(),
                ));
            }
            Caps::Vector(_) => ReprojectedKind::Vector {
                latitude_band: latitude_band(from, to)?,
            },
            other => {
                unreachable!("negotiation hands a reproject raster or vector caps, got {other:?}")
            }
        };
        let forward = crs_transform(from, to)?;
        let poles = projected_poles(from, &forward)?;
        self.configured = Some(ConfiguredReprojection {
            from: from.clone(),
            data_bounds: area.data_bounds,
            kind,
            forward,
            inverse: crs_transform(to, from)?,
            poles,
        });
        Ok(())
    }

    fn output_grid(
        &self,
        input: &GridSpec,
        input_extent: Option<Bbox>,
    ) -> Result<(GridSpec, Option<Bbox>)> {
        let configured = self.configured();
        let projected_extent = || {
            input_extent
                .map(|extent| {
                    envelope_with_interior(&configured.from, &configured.forward, &extent)
                })
                .transpose()
        };
        if let Some(anchor) = self.output_anchor {
            let grid = GridSpec {
                origin_x: anchor.origin_x,
                origin_y: anchor.origin_y,
                base_resolution: anchor.base_resolution,
                chunk_px: input.chunk_px,
                chunk_px_halving_levels: 0,
            };
            return Ok((grid, projected_extent()?));
        }
        // gdal keeps the source grid when the crs does not change
        if configured.from == self.to {
            let (origin_x, origin_y) = output_origin(&configured.forward, &self.to, input)?;
            let grid = GridSpec {
                origin_x,
                origin_y,
                ..*input
            };
            return Ok((grid, input_extent));
        }
        if let ReprojectedKind::Vector { .. } = configured.kind {
            let grid = probed_vector_grid(&configured.forward, &self.to, input)?;
            return Ok((grid, projected_extent()?));
        }
        let input_extent = input_extent.ok_or_else(|| {
            Error::Projection(format!(
                "a raster reproject into {} sizes its grid from its input's extent, and the input reports none",
                self.to
            ))
        })?;
        let input_pixels = ReprojectedInputPixels {
            forward: &configured.forward,
            inverse: &configured.inverse,
            min_x: input_extent.min_x,
            max_y: input_extent.max_y,
            resolution: input.base_resolution,
        };
        let suggested = suggested_warp_output(
            &input_pixels,
            input_extent.width() / input.base_resolution,
            input_extent.height() / input.base_resolution,
        )?;
        let clamped = mercator_clamped_extent(
            &configured.from,
            &self.to,
            &configured.forward,
            &input_extent,
        )?;
        // gdalwarp keeps the suggested resolution when no sample over the clamped extent transforms
        let (extent, resolution) = match clamped {
            Some(clamped) => (
                clamped,
                resolution_over_target_extent(&configured.inverse, &clamped, input.base_resolution)
                    .unwrap_or(suggested.resolution),
            ),
            None => (suggested.extent, suggested.resolution),
        };
        let (origin_x, origin_y) = output_origin(&configured.forward, &self.to, input)?;
        let grid = GridSpec {
            origin_x,
            origin_y,
            base_resolution: resolution,
            chunk_px: input.chunk_px,
            chunk_px_halving_levels: 0,
        };
        Ok((grid, Some(extent)))
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        let margin_cells = self
            .resampling
            .map_or(2.0, |resampling| resampling.method.margin_cells());
        let configured = self.configured();
        let (mut bbox, resolution) =
            inverse_window(&configured.inverse, &out.bbox, out.resolution, margin_cells)?;
        // the edge point closest to a pole can lie between two samples of that edge
        let sample_spacing = out.bbox.width().max(out.bbox.height()) / (SAMPLE_STEPS - 1) as f64;
        let near_window = out.bbox.expand(sample_spacing);
        for pole in &configured.poles {
            let is_near_window = (near_window.min_x..=near_window.max_x).contains(&pole.x)
                && (near_window.min_y..=near_window.max_y).contains(&pole.y);
            if is_near_window {
                bbox.min_y = bbox.min_y.min(pole.latitude);
                bbox.max_y = bbox.max_y.max(pole.latitude);
            }
        }
        // longitudes jump at 180 degrees, so the envelope of a window across it reaches around the earth
        if let (ReprojectedKind::Raster { .. }, Some(bounds)) =
            (&configured.kind, configured.data_bounds)
        {
            bbox = bbox.clamped_to(&bounds.expand(margin_cells * resolution), resolution);
        }
        Ok(out.with_window(bbox, self.input_resolution(out, resolution)))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        // dirty boxes come with no cell size in the input crs, so the grid samples their edges twice
        let configured = self.configured();
        match envelope_with_interior(&configured.from, &configured.forward, dirty) {
            Ok(envelope) => DirtyArea::Bbox(envelope.expand(2.0 * resolution)),
            Err(_) => DirtyArea::All,
        }
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let configured = self.configured();
        match &configured.kind {
            ReprojectedKind::Raster { value_kinds } => match self.resampling {
                None => warp_to_grid(
                    &input.raster()?.cropped_to_extent(configured.data_bounds),
                    out,
                    &configured.inverse,
                    &self.to,
                    value_kinds,
                ),
                Some(resampling) => warp_by_method(
                    &input.raster()?.cropped_to_extent(configured.data_bounds),
                    out,
                    &configured.inverse,
                    &self.to,
                    resampling,
                ),
            }
            .map(Chunk::Raster),
            ReprojectedKind::Vector { latitude_band } => project_features(
                input.vector()?,
                out,
                &configured.forward,
                *latitude_band,
                &self.to,
            )
            .map(Chunk::Vector),
        }
    }
}

fn output_origin(forward: &impl PointTransform, to: &Crs, input: &GridSpec) -> Result<(f64, f64)> {
    if let Some(origin) = canonical_origin(to) {
        return Ok(origin);
    }
    let origin = forward
        .convert(Coord3d::new(input.origin_x, input.origin_y, 0.0))
        .map_err(|e| {
            Error::Projection(format!(
                "the grid origin ({}, {}) into {to}: {e}",
                input.origin_x, input.origin_y
            ))
        })?;
    Ok((origin.x, origin.y))
}

fn probed_vector_grid(
    forward: &impl PointTransform,
    to: &Crs,
    input: &GridSpec,
) -> Result<GridSpec> {
    // vector base resolutions are segment lengths and can be degrees wide, so the probe stays one cell from the origin
    let cx = input.origin_x + input.base_resolution;
    let cy = input.origin_y - input.base_resolution;
    let (origin_x, origin_y) = output_origin(forward, to, input)?;
    Ok(GridSpec {
        origin_x,
        origin_y,
        base_resolution: local_scale(forward, cx, cy, input.base_resolution)?,
        chunk_px: input.chunk_px,
        chunk_px_halving_levels: 0,
    })
}

pub(crate) struct SuggestedWarpOutput {
    pub(crate) resolution: f64,
    pub(crate) extent: Bbox,
}

pub(crate) trait ImagePixelTransform {
    fn output_point(&self, pixel: f64, line: f64) -> Result<Option<(f64, f64)>>;
    fn image_pixel(&self, x: f64, y: f64) -> Result<Option<(f64, f64)>>;
}

struct ReprojectedInputPixels<'a> {
    forward: &'a CrsTransform,
    inverse: &'a CrsTransform,
    min_x: f64,
    max_y: f64,
    resolution: f64,
}

impl ImagePixelTransform for ReprojectedInputPixels<'_> {
    fn output_point(&self, pixel: f64, line: f64) -> Result<Option<(f64, f64)>> {
        let x = self.min_x + pixel * self.resolution;
        let y = self.max_y - line * self.resolution;
        Ok(converted(self.forward, Coord3d::new(x, y, 0.0)))
    }

    fn image_pixel(&self, x: f64, y: f64) -> Result<Option<(f64, f64)>> {
        let input = converted(self.inverse, Coord3d::new(x, y, 0.0));
        Ok(input.map(|(x, y)| {
            (
                (x - self.min_x) / self.resolution,
                (self.max_y - y) / self.resolution,
            )
        }))
    }
}

// gdal's GDALSuggestedWarpOutput2 retries a sign change or a failed point between two samples this many times
const BOUNDARY_SEARCH_STEPS: usize = 16;

pub(crate) fn converted(t: &impl PointTransform, point: Coord3d) -> Option<(f64, f64)> {
    t.convert(point).ok().map(|point| (point.x, point.y))
}

fn antimeridian_wrap_sign(outputs: &[Option<(f64, f64)>]) -> Option<f64> {
    // gdal reads -180 as 180 when every other longitude lies east of 0, and 180 as -180 in the mirror case
    let on_side = |sign: f64, x: f64| {
        (sign * x > 0.0 && sign * x <= 180.0) || (x - sign * -180.0).abs() < 1e-8
    };
    let mut xs = outputs.iter().flatten().map(|&(x, _)| x);
    let first = xs.next()?;
    let sign = [-1.0, 1.0].into_iter().find(|&sign| on_side(sign, first))?;
    xs.all(|x| on_side(sign, x)).then_some(sign)
}

#[derive(Clone, Copy)]
struct WarpSample {
    pixel: f64,
    line: f64,
    // gdal searches between a sample and the one before it only along the top and bottom edges and the rows of its grid
    row_step: Option<RowStep>,
}

#[derive(Clone, Copy)]
struct RowStep {
    column: usize,
    row: usize,
}

#[derive(Clone, Copy)]
struct RowSample {
    pixel: f64,
    output: Option<(f64, f64)>,
}

struct WarpSampling {
    columns: f64,
    rows: f64,
    steps: usize,
}

fn boundary_points(
    transform: &impl ImagePixelTransform,
    sampling: &WarpSampling,
    row_step: RowStep,
    before_output: Option<(f64, f64)>,
    after_output: Option<(f64, f64)>,
) -> Result<Vec<(f64, f64)>> {
    let steps = sampling.steps as f64;
    let mut before = RowSample {
        pixel: (row_step.column - 1) as f64 * sampling.columns / steps,
        output: before_output,
    };
    let mut after = RowSample {
        pixel: row_step.column as f64 * sampling.columns / steps,
        output: after_output,
    };
    let line = row_step.row as f64 * sampling.rows / steps;
    let mut found = Vec::new();
    for _ in 0..BOUNDARY_SEARCH_STEPS {
        let sign_change =
            matches!((before.output, after.output), (Some(b), Some(a)) if b.0 * a.0 < 0.0);
        if before.output.is_some() && after.output.is_some() && !sign_change {
            break;
        }
        let middle = (before.pixel + after.pixel) / 2.0;
        match transform.output_point(middle, line)? {
            Some(point) => {
                found.push(point);
                let probe = RowSample {
                    pixel: middle,
                    output: Some(point),
                };
                match before.output.is_none_or(|b| b.0 * point.0 < 0.0) {
                    true => after = probe,
                    false => before = probe,
                }
            }
            None if before.output.is_none() => before.pixel = middle,
            None if after.output.is_none() => after.pixel = middle,
            None => break,
        }
    }
    Ok(found)
}

const MERCATOR_VARIANT_A_METHOD: i32 = 9804;
const POPULAR_VISUALISATION_PSEUDO_MERCATOR_METHOD: i32 = 1024;
const MERCATOR_SPHERICAL_METHOD: i32 = 1026;
const LONGITUDE_OF_NATURAL_ORIGIN_PARAMETER: i32 = 8802;

fn is_greenwich_mercator_1sp(crs: &iso19111::Crs) -> bool {
    let horizontal = match crs {
        iso19111::Crs::Bound(bound) => &*bound.source_crs,
        other => other,
    };
    let iso19111::Crs::Projected(projected) = horizontal else {
        return false;
    };
    let method = projected
        .conversion
        .method
        .identifiers
        .iter()
        .find(|identifier| identifier.code_space == "EPSG")
        .and_then(|identifier| identifier.code.parse::<i32>().ok());
    let on_a_sphere = projected.base_crs.datum().ellipsoid().is_sphere();
    // gdal writes these as WKT1's Mercator_1SP, the projection gdalwarp's latitude clamp checks for
    let written_as_mercator_1sp = match method {
        Some(MERCATOR_VARIANT_A_METHOD | POPULAR_VISUALISATION_PSEUDO_MERCATOR_METHOD) => true,
        Some(MERCATOR_SPHERICAL_METHOD) => on_a_sphere,
        _ => false,
    };
    // gdal's GetNormProjParm reads a missing central meridian as 0
    let central_meridian = projected
        .conversion
        .parameter_values
        .iter()
        .find(|value| value.parameter.epsg_code() == LONGITUDE_OF_NATURAL_ORIGIN_PARAMETER)
        .map_or(0.0, |value| match &value.value {
            ParameterValue::Measure(measure) => measure.value,
            _ => f64::NAN,
        });
    written_as_mercator_1sp && central_meridian == 0.0
}

fn resolution_over_target_extent(
    inverse: &impl PointTransform,
    target: &Bbox,
    source_pixel: f64,
) -> Option<f64> {
    // adapted from gdalwarp's resolution for a target extent given without one, without its fallback through the source geotransform
    const SAMPLES_PER_SIDE: usize = 10;
    let epsilon = target.width().min(target.height()) / 1000.0;
    let origin = converted(inverse, Coord3d::new(target.min_x, target.min_y, 0.0))?;
    converted(inverse, Coord3d::new(target.max_x, target.max_y, 0.0))?;
    let in_source_pixels = |(x, y): (f64, f64)| {
        (
            (x - origin.0) / source_pixel,
            ((y - origin.1) / -source_pixel).abs(),
        )
    };
    let along = |index: usize, min: f64, length: f64| {
        min + index as f64 * length / (SAMPLES_PER_SIDE - 1) as f64
    };
    let neighbour = |index: usize, value: f64| match index == SAMPLES_PER_SIDE - 1 {
        true => value - epsilon,
        false => value + epsilon,
    };
    let mut pairs = Vec::new();
    for row in 0..SAMPLES_PER_SIDE {
        for column in 0..SAMPLES_PER_SIDE {
            let x = along(column, target.min_x, target.width());
            let y = along(row, target.min_y, target.height());
            let [Some(at), Some(east), Some(north)] =
                [(x, y), (neighbour(column, x), y), (x, neighbour(row, y))].map(|(x, y)| {
                    converted(inverse, Coord3d::new(x, y, 0.0)).map(in_source_pixels)
                })
            else {
                continue;
            };
            if at.0 < 0.0 || at.1 < 0.0 {
                continue;
            }
            let across = epsilon / (east.0 - at.0).hypot(east.1 - at.1);
            let up = epsilon / (north.0 - at.0).hypot(north.1 - at.1);
            if across.is_finite() && up.is_finite() {
                pairs.push((across, up));
            }
        }
    }
    // gdal drops samples under a tenth of the median, first across, then up, then of their mean
    pairs.sort_by(|a, b| a.0.total_cmp(&b.0));
    let across_median = pairs.get(pairs.len() / 2)?.0;
    pairs.retain(|pair| pair.0 > across_median / 10.0);
    pairs.sort_by(|a, b| a.1.total_cmp(&b.1));
    let up_median = pairs.get(pairs.len() / 2)?.1;
    let mut resolutions: Vec<f64> = pairs
        .iter()
        .filter(|pair| pair.1 > up_median / 10.0)
        .map(|pair| (pair.0 + pair.1) / 2.0)
        .collect();
    resolutions.sort_by(f64::total_cmp);
    let median = *resolutions.get(resolutions.len() / 2)?;
    resolutions
        .into_iter()
        .find(|&resolution| resolution > median / 10.0)
}

fn mercator_clamped_extent(
    from: &Crs,
    to: &Crs,
    forward: &impl PointTransform,
    extent: &Bbox,
) -> Result<Option<Bbox>> {
    // adapted from gdalwarp's clamp of a geographic source to the latitudes where mercator northings stay finite
    const LONGITUDE_TOLERANCE: f64 = 1e-3;
    if !from.is_geographic()? || !is_greenwich_mercator_1sp(&to.projicio()?) {
        return Ok(None);
    }
    let within_longitudes =
        extent.min_x >= -180.0 - LONGITUDE_TOLERANCE && extent.max_x <= 180.0 + LONGITUDE_TOLERANCE;
    let crosses = |latitude: f64| extent.max_y > latitude && extent.min_y < latitude;
    if !within_longitudes
        || !(crosses(WEB_MERCATOR_MAX_LATITUDE) || crosses(-WEB_MERCATOR_MAX_LATITUDE))
    {
        return Ok(None);
    }
    let lower_left = Coord3d::new(
        extent.min_x.max(-180.0),
        extent.min_y.max(-WEB_MERCATOR_MAX_LATITUDE),
        0.0,
    );
    let upper_right = Coord3d::new(
        extent.max_x.min(180.0),
        extent.max_y.min(WEB_MERCATOR_MAX_LATITUDE),
        0.0,
    );
    let (Some(lower_left), Some(upper_right)) = (
        converted(forward, lower_left),
        converted(forward, upper_right),
    ) else {
        return Ok(None);
    };
    Ok(Some(Bbox::new(
        lower_left.0,
        lower_left.1,
        upper_right.0,
        upper_right.1,
    )))
}

pub(crate) fn suggested_warp_output(
    transform: &impl ImagePixelTransform,
    columns: f64,
    rows: f64,
) -> Result<SuggestedWarpOutput> {
    // adapted from gdal 3.13's GDALSuggestedWarpOutput2, without its geolocation and pole cases, TransformBounds, border adjustment and clamps at 180 and -90
    // gdal samples every 50 pixels, with 20 to 100 steps per edge
    let steps = ((columns.min(rows) / 50.0 + 0.5) as usize).clamp(20, 100);
    let sampling = WarpSampling {
        columns,
        rows,
        steps,
    };
    let step = 1.0 / steps as f64;
    let ratio = |index: usize| match index == steps {
        true => 1.0,
        false => index as f64 * step,
    };
    let sample = |column: usize, row: usize, on_a_row: bool| WarpSample {
        pixel: ratio(column) * columns,
        line: ratio(row) * rows,
        row_step: on_a_row.then_some(RowStep { column, row }),
    };
    let edges: Vec<WarpSample> = (0..=steps)
        .map(|index| sample(index, 0, true))
        .chain((0..=steps).map(|index| sample(index, steps, true)))
        .chain((0..=steps).map(|index| sample(0, index, false)))
        .chain((0..=steps).map(|index| sample(steps, index, false)))
        .collect();
    let output_points = |samples: &[WarpSample]| -> Result<Vec<Option<(f64, f64)>>> {
        samples
            .iter()
            .map(|sample| transform.output_point(sample.pixel, sample.line))
            .collect()
    };
    let mut outputs = output_points(&edges)?;
    if let Some(sign) = antimeridian_wrap_sign(&outputs) {
        for (x, y) in outputs.iter_mut().flatten() {
            if (*x - sign * -180.0).abs() >= 1e-8 {
                continue;
            }
            let west = transform.image_pixel(sign * -180.0, *y)?;
            let east = transform.image_pixel(sign * 180.0, *y)?;
            let both_sides_invert_alike = matches!((west, east), (Some(w), Some(e)) if (w.0 - e.0).abs() < 1e-8 && (w.1 - e.1).abs() < 1e-8);
            if both_sides_invert_alike {
                *x = sign * 180.0;
            }
        }
    }
    let pixel_tolerance = columns / steps as f64;
    let line_tolerance = rows / steps as f64;
    let mut edges_hold = true;
    for (sample, output) in edges.iter().zip(&outputs) {
        let reverted = match output {
            Some((x, y)) => transform.image_pixel(*x, *y)?,
            None => None,
        };
        let holds = reverted.is_some_and(|(pixel, line)| {
            (pixel - sample.pixel).abs() <= pixel_tolerance
                && (line - sample.line).abs() <= line_tolerance
        });
        if !holds {
            edges_hold = false;
            break;
        }
    }
    let samples = match edges_hold {
        true => edges,
        false => {
            let rows_of_samples: Vec<WarpSample> = (0..=steps)
                .flat_map(|row| (0..=steps).map(move |column| sample(column, row, true)))
                .collect();
            outputs = output_points(&rows_of_samples)?;
            rows_of_samples
        }
    };
    let mut envelope = Bbox::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    let mut include = |(x, y): (f64, f64)| envelope = envelope.union(&Bbox::new(x, y, x, y));
    let mut failed = 0;
    for (index, sample) in samples.iter().enumerate() {
        if let Some(row_step) = sample.row_step
            && row_step.column > 0
            && (outputs[index - 1].is_some() || outputs[index].is_some())
        {
            let found = boundary_points(
                transform,
                &sampling,
                row_step,
                outputs[index - 1],
                outputs[index],
            )?;
            for point in found {
                include(point);
            }
        }
        match outputs[index] {
            Some(point) => include(point),
            None => failed += 1,
        }
    }
    let sample_count = outputs.len();
    if failed + 10 > sample_count {
        return Err(Error::Projection(format!(
            "too many points ({failed} out of {sample_count}) failed to transform, unable to compute output bounds of an image of {columns} by {rows} pixels"
        )));
    }
    let corner_to_corner = match (outputs[0], outputs[sample_count - 1]) {
        (Some(first), Some(last)) => (last.0 - first.0, last.1 - first.1),
        _ => (0.0, 0.0),
    };
    let (dx, dy) = match corner_to_corner {
        (dx, dy) if dx == 0.0 || dy == 0.0 => (envelope.width(), envelope.height()),
        diagonal => diagonal,
    };
    // gdal takes both diagonals with sqrt, which can differ from hypot in the last bit
    let diagonal = (dx * dx + dy * dy).sqrt();
    let resolution = diagonal / (columns * columns + rows * rows).sqrt();
    // gdal rounds the output to whole pixels and moves the right and bottom edges onto them
    let output_columns = (envelope.width() / resolution + 0.5).floor();
    let output_rows = (envelope.height() / resolution + 0.5).floor();
    Ok(SuggestedWarpOutput {
        resolution,
        extent: Bbox::new(
            envelope.min_x,
            envelope.max_y - output_rows * resolution,
            envelope.min_x + output_columns * resolution,
            envelope.max_y,
        ),
    })
}

fn project_features(
    input: &VectorChunk,
    out: &WindowReq,
    forward: &impl PointTransform,
    latitude_band: Option<LatitudeBand>,
    to: &Crs,
) -> Result<VectorChunk> {
    let reaching_past_band =
        latitude_band.filter(|band| input.bbox.min_y < band.south || input.bbox.max_y > band.north);
    let inside: Vec<(&VectorFeature, Cow<'_, FeatureGeometry>)> = match reaching_past_band {
        None => input
            .features
            .iter()
            .map(|f| (f, Cow::Borrowed(&f.geometry)))
            .collect(),
        Some(band) => {
            let band_bbox = Bbox::new(
                input.bbox.min_x,
                input.bbox.min_y.max(band.south),
                input.bbox.max_x,
                input.bbox.max_y.min(band.north),
            );
            if band_bbox.min_y >= band_bbox.max_y {
                Vec::new()
            } else {
                input
                    .features
                    .iter()
                    .flat_map(|f| {
                        clip_geometry(&f.geometry, &band_bbox)
                            .into_iter()
                            .map(move |g| (f, Cow::Owned(g)))
                    })
                    .collect()
            }
        }
    };
    let mut coords = Vec::new();
    for (_, geometry) in &inside {
        collect_coords(geometry, &mut coords);
    }
    // vertices only, no densification, the same trade geodukt's reproject makes
    let projected = coords
        .into_iter()
        .map(|point| forward.convert(point))
        .collect::<std::result::Result<Vec<Coord3d>, _>>()
        .map_err(|e| Error::Projection(e.to_string()))?;
    let mut src = projected
        .into_iter()
        .map(|point| Coord::new(point.x, point.y));
    let mut features = Vec::new();
    for (f, geometry) in &inside {
        let geometry = rebuild(geometry, &mut src);
        for geometry in clip_geometry(&geometry, &out.bbox) {
            features.push(VectorFeature {
                id: f.id,
                geometry,
                properties: f.properties.clone(),
            });
        }
    }
    Ok(VectorChunk::new(
        features,
        out.bbox,
        out.resolution,
        to.clone(),
    ))
}

pub fn project_geometry(
    geometry: &FeatureGeometry,
    transform: &projicio_core::Transform,
) -> Result<FeatureGeometry> {
    let mut coords = Vec::new();
    collect_coords(geometry, &mut coords);
    let projected = coords
        .into_iter()
        .map(|point| {
            let converted = transform.convert(point).map_err(|e| {
                Error::Projection(format!("the point ({}, {}): {e}", point.x, point.y))
            })?;
            Ok(Coord::new(converted.x, converted.y))
        })
        .collect::<Result<Vec<Coord>>>()?;
    Ok(rebuild(geometry, &mut projected.into_iter()))
}

fn flat_point(c: &Coord) -> Coord3d {
    Coord3d::new(c.x, c.y, 0.0)
}

fn collect_coords(geometry: &FeatureGeometry, out: &mut Vec<Coord3d>) {
    match geometry {
        FeatureGeometry::Point(p) => out.push(flat_point(&p.0)),
        FeatureGeometry::MultiPoint(mp) => out.extend(mp.points().iter().map(|p| flat_point(&p.0))),
        FeatureGeometry::LineString(l) => out.extend(l.coords().iter().map(flat_point)),
        FeatureGeometry::MultiLineString(mls) => {
            for l in mls.linestrings() {
                out.extend(l.coords().iter().map(flat_point));
            }
        }
        FeatureGeometry::Polygon(p) => collect_polygon(p, out),
        FeatureGeometry::MultiPolygon(mp) => {
            for p in mp.polygons() {
                collect_polygon(p, out);
            }
        }
        FeatureGeometry::GeometryCollection(members) => {
            for m in members {
                collect_coords(m, out);
            }
        }
    }
}

fn collect_polygon(p: &Polygon, out: &mut Vec<Coord3d>) {
    out.extend(p.exterior().coords().iter().map(flat_point));
    for hole in p.interiors() {
        out.extend(hole.coords().iter().map(flat_point));
    }
}

/// rebuild a geometry from projected coordinates, walking exactly the order
/// `collect_coords` wrote them in
fn rebuild(geometry: &FeatureGeometry, src: &mut impl Iterator<Item = Coord>) -> FeatureGeometry {
    let mut take = |n: usize| -> Vec<Coord> { src.take(n).collect() };
    match geometry {
        FeatureGeometry::Point(_) => FeatureGeometry::Point(Point(take(1)[0])),
        FeatureGeometry::MultiPoint(mp) => FeatureGeometry::MultiPoint(MultiPoint::new(
            take(mp.points().len()).into_iter().map(Point).collect(),
        )),
        FeatureGeometry::LineString(l) => {
            FeatureGeometry::LineString(LineString::new(take(l.coords().len())))
        }
        FeatureGeometry::MultiLineString(mls) => {
            FeatureGeometry::MultiLineString(MultiLineString::new(
                mls.linestrings()
                    .iter()
                    .map(|l| LineString::new(take(l.coords().len())))
                    .collect(),
            ))
        }
        FeatureGeometry::Polygon(p) => FeatureGeometry::Polygon(rebuild_polygon(p, src)),
        FeatureGeometry::MultiPolygon(mp) => FeatureGeometry::MultiPolygon(MultiPolygon::new(
            mp.polygons()
                .iter()
                .map(|p| rebuild_polygon(p, src))
                .collect(),
        )),
        FeatureGeometry::GeometryCollection(members) => {
            FeatureGeometry::GeometryCollection(members.iter().map(|m| rebuild(m, src)).collect())
        }
    }
}

fn rebuild_polygon(p: &Polygon, src: &mut impl Iterator<Item = Coord>) -> Polygon {
    let exterior = Ring::new(src.take(p.exterior().coords().len()).collect());
    let holes = p
        .interiors()
        .iter()
        .map(|h| Ring::new(src.take(h.coords().len()).collect()))
        .collect();
    Polygon::new(exterior, holes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::{ResRange, ValueKind, VectorCaps};
    use crate::elements::RasterSrc;
    use crate::engine::Engine;
    use crate::graph::Graph;
    use crate::window::ChunkKey;
    use terrano_core::{BandedRaster, Raster};

    // EPSG:32632 without its code, under another name
    const RENAMED_UTM_32N_WKT: &str = r#"PROJCS["utm 32 north, renamed",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1],AXIS["Easting",EAST],AXIS["Northing",NORTH]]"#;

    fn configured_reproject(from: Crs, to: Crs) -> Reproject {
        let caps = |crs: Crs| {
            Caps::Vector(VectorCaps {
                crs,
                resolution: ResRange::ANY,
                chunk_px: 256,
            })
        };
        let mut reproject = Reproject::new(to.clone());
        reproject
            .configure(
                &caps(from),
                InputArea {
                    grid: GridSpec {
                        origin_x: 0.0,
                        origin_y: 0.0,
                        base_resolution: 1.0,
                        chunk_px: 256,
                        chunk_px_halving_levels: 0,
                    },
                    extent: None,
                    data_bounds: None,
                },
                &caps(to),
            )
            .unwrap();
        reproject
    }

    fn reprojected_to_wgs84(from: Crs, point: Point) -> Coord {
        let reproject = configured_reproject(from.clone(), Crs::wgs84());
        let input = Chunk::Vector(VectorChunk::new(
            vec![VectorFeature {
                id: 0,
                geometry: FeatureGeometry::Point(point),
                properties: Default::default(),
            }],
            Bbox::new(0.0, 0.0, 1e6, 1e7),
            1.0,
            from,
        ));
        let out = WindowReq {
            bbox: Bbox::new(-180.0, -90.0, 180.0, 90.0),
            resolution: 0.001,
            time: None,
        };
        let output = reproject
            .compute(&out, &input)
            .unwrap()
            .into_vector()
            .unwrap();
        assert_eq!(output.crs, Crs::wgs84());
        let [feature] = &output.features[..] else {
            panic!("{} features came out", output.features.len());
        };
        let FeatureGeometry::Point(Point(coord)) = &feature.geometry else {
            panic!("the point came out as {:?}", feature.geometry);
        };
        *coord
    }

    #[test]
    fn a_crs_without_a_code_reprojects_like_the_epsg_code_it_matches() {
        let renamed = Crs::parse(RENAMED_UTM_32N_WKT).unwrap();
        assert_eq!(renamed.epsg(), None);
        for point in [
            Point::new(500_000.0, 5_190_000.0),
            Point::new(712_345.6, 4_321_987.6),
        ] {
            let with_code = reprojected_to_wgs84(Crs::from_epsg(32632).unwrap(), point);
            let without_code = reprojected_to_wgs84(renamed.clone(), point);
            assert!(
                (with_code.x - without_code.x).abs() < 1e-9
                    && (with_code.y - without_code.y).abs() < 1e-9,
                "{point:?} goes to {with_code:?} from EPSG:32632, {without_code:?} from {renamed}"
            );
        }
    }

    fn globe_output_grid(to: Crs) -> (GridSpec, Bbox) {
        let caps = |crs: Crs| {
            Caps::Raster(crate::caps::RasterCaps {
                dtypes: crate::caps::BandDtypes::from(crate::caps::Dtype::F64),
                bands: 1,
                crs,
                resolution: ResRange::ANY,
                chunk_px: 256,
                value_kinds: BandKinds::from(ValueKind::Continuous),
                masked: false,
            })
        };
        // a 3600 by 1800 pixel globe, as gdal_create -a_ullr -180 90 180 -90 makes it
        let input = GridSpec {
            origin_x: -180.0,
            origin_y: 90.0,
            base_resolution: 0.1,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        };
        let mut reproject = Reproject::new(to.clone());
        reproject
            .configure(
                &caps(Crs::wgs84()),
                InputArea {
                    grid: input,
                    extent: None,
                    data_bounds: None,
                },
                &caps(to),
            )
            .unwrap();
        let (grid, extent) = reproject
            .output_grid(&input, Some(Bbox::new(-180.0, -90.0, 180.0, 90.0)))
            .unwrap();
        (
            grid,
            extent.expect("a raster reproject reports its output extent"),
        )
    }

    fn assert_extent(extent: &Bbox, half_width: f64, half_height: f64) {
        for (got, want) in [
            (extent.min_x, -half_width),
            (extent.min_y, -half_height),
            (extent.max_x, half_width),
            (extent.max_y, half_height),
        ] {
            assert!((got - want).abs() < 1e-3, "{extent:?}");
        }
    }

    #[test]
    fn a_globe_warps_to_web_mercator_on_the_grid_gdalwarp_picks() {
        let (grid, extent) = globe_output_grid(Crs::web_mercator());
        // gdalwarp 3.13 -t_srs EPSG:3857 prints "Clamping output bounds to (-20037508.342789,-20037508.342789) -> (20037508.342789, 20037508.342789)"
        assert_extent(&extent, 20_037_508.342_789_244, 20_037_508.342_789_244);
        // gdalwarp's sampling over that extent, rerun through osr, gives this, and gdalwarp writes 3494 pixels across
        assert!(
            (grid.base_resolution - 11_468.313_052_903_626).abs() < 1e-3,
            "{}",
            grid.base_resolution
        );
        assert_eq!((extent.width() / grid.base_resolution).round(), 3494.0);
    }

    #[test]
    fn a_globe_warps_to_world_mercator_clamped_like_web_mercator() {
        let (_, extent) = globe_output_grid(Crs::from_epsg(3395).unwrap());
        // gdalwarp 3.13 -t_srs EPSG:3395 prints "Clamping output bounds to (-20037508.342789,-19994875.249796) -> (20037508.342789, 19994875.249796)"
        assert_extent(&extent, 20_037_508.342_789_244, 19_994_875.249_795_955);
    }

    #[test]
    fn a_globe_to_a_mercator_off_greenwich_keeps_its_poles() {
        let (_, extent) =
            globe_output_grid(Crs::parse("+proj=merc +lon_0=10 +datum=WGS84 +type=crs").unwrap());
        // gdalwarp clamps only a central meridian of 0, and writes this one up to northing 242485887.608
        assert!(extent.max_y > 2.4e8, "{extent:?}");
    }

    fn planned_from_web_mercator(min_y: f64, max_y: f64) -> Result<WindowReq> {
        let reproject = configured_reproject(Crs::web_mercator(), Crs::wgs84());
        // projicio's prepare_angular_input refuses latitudes past 90 degrees, so web mercator has no image of them
        reproject.plan(&WindowReq {
            bbox: Bbox::new(0.0, min_y, 10.0, max_y),
            resolution: 0.01,
            time: None,
        })
    }

    #[test]
    fn a_window_no_point_of_which_projects_raises_instead_of_reading_itself() {
        let error = planned_from_web_mercator(91.0, 99.0).unwrap_err();
        assert!(matches!(error, Error::Projection(_)), "{error}");
        assert!(error.to_string().contains("529 out of 529"), "{error}");
    }

    #[test]
    fn a_window_partly_past_the_pole_reads_the_envelope_of_the_points_that_project() {
        let planned = planned_from_web_mercator(80.0, 99.0).unwrap();
        let forward = projicio_core::Transform::new("EPSG:4326", "EPSG:3857").unwrap();
        let project = |lon: f64, lat: f64| forward.convert(Coord3d::new(lon, lat, 0.0)).unwrap();
        // 0.01 degrees of longitude at the center
        let source_resolution = 6_378_137.0 * 0.01_f64.to_radians();
        assert!(
            (planned.resolution - source_resolution).abs() < 1e-6,
            "{}",
            planned.resolution
        );
        let south_west = project(0.0, 80.0);
        // the grid samples latitude 80 + 0.95 k, and 89.5 is the last below the pole
        let north_east = project(10.0, 89.5);
        let expected = Bbox::new(south_west.x, south_west.y, north_east.x, north_east.y)
            .expand(2.0 * planned.resolution);
        for (got, expected) in [
            (planned.bbox.min_x, expected.min_x),
            (planned.bbox.min_y, expected.min_y),
            (planned.bbox.max_x, expected.max_x),
            (planned.bbox.max_y, expected.max_y),
        ] {
            assert!(
                (got - expected).abs() < 1e-3,
                "{:?} is not {expected:?}",
                planned.bbox
            );
        }
    }

    #[test]
    fn a_window_across_the_antimeridian_reads_up_to_both_of_its_sides() {
        // tile 1/1/0 with the 64 pixel buffer of an mvt, and 178 to 182 degrees east in UTM zone 60
        let windows = [
            (
                Crs::web_mercator(),
                Bbox::new(-313_086.0, -313_086.0, 20_350_594.0, 20_350_594.0),
            ),
            (
                Crs::from_epsg(32660).unwrap(),
                Bbox::new(606_000.0, 1_000_000.0, 1_045_000.0, 1_100_000.0),
            ),
        ];
        for (crs, bbox) in windows {
            let resolution = bbox.width() / 256.0;
            let planned = configured_reproject(Crs::wgs84(), crs.clone())
                .plan(&WindowReq {
                    bbox,
                    resolution,
                    time: None,
                })
                .unwrap();
            let margin = 2.0 * planned.resolution;
            assert!(planned.bbox.min_x + margin < -179.999, "{crs}: {planned:?}");
            assert!(planned.bbox.max_x - margin > 179.999, "{crs}: {planned:?}");
        }
    }

    #[tokio::test]
    async fn a_window_around_the_south_pole_is_filled_up_to_the_pole() {
        let (columns, rows) = (360, 180);
        // one degree cells that hold the latitude of their center
        let latitudes = (0..columns * rows)
            .map(|index| 89.5 - (index / columns) as f64)
            .collect();
        let globe = Raster::from_vec(columns, rows, latitudes, 1.0, f64::NAN).unwrap();
        let mut graph = Graph::new();
        let source = graph.add_source(Box::new(RasterSrc::new(
            BandedRaster::new(vec![globe]).unwrap(),
            -180.0,
            90.0,
            Crs::wgs84(),
            ValueKind::Continuous,
        )));
        let antarctic = Crs::from_epsg(3031).unwrap();
        let resolution = 10_000.0;
        let onto_grid = Reproject::onto_grid(antarctic, -1.0e6, 1.2e6, resolution, None);
        let node = graph.add_transform(source, Box::new(onto_grid));
        let engine = Engine::new(graph, 64 << 20).unwrap();
        let side = 220;
        let request = WindowReq {
            bbox: Bbox::new(-1.0e6, -1.0e6, 1.2e6, 1.2e6),
            resolution,
            time: None,
        };
        let pulled = engine.pull(node, request).await.unwrap();
        let band = pulled.raster().unwrap().bands.band(0).unwrap();
        let values = band.to_raster().unwrap();
        assert_eq!(values.data().len(), side * side);
        for (index, value) in values.data().iter().enumerate() {
            let x = -1.0e6 + ((index % side) as f64 + 0.5) * resolution;
            let y = 1.2e6 - ((index / side) as f64 + 0.5) * resolution;
            // spherical polar stereographic, with the 108655.09 m PROJ gives for the degree next to the pole
            let diameter = 2.0 * 108_655.09 * 1.0_f64.to_degrees();
            let latitude = 2.0 * (x.hypot(y) / diameter).atan().to_degrees() - 90.0;
            assert!(
                (value - latitude).abs() < 0.6,
                "{value} at {x}, {y}, latitude {latitude}"
            );
        }
    }

    #[test]
    fn a_window_centred_past_the_pole_raises_instead_of_keeping_its_resolution() {
        // the grid samples latitude 80 + 1.05 k, so ten rows project, the center at 90.5 does not
        let error = planned_from_web_mercator(80.0, 101.0).unwrap_err();
        assert!(matches!(error, Error::Projection(_)), "{error}");
        assert!(error.to_string().contains("90.5"), "{error}");
    }

    fn warped_from_web_mercator(input: &RasterChunk, min_y: f64, max_y: f64) -> Vec<f64> {
        let inverse = projicio_core::Transform::new("EPSG:4326", "EPSG:3857").unwrap();
        let out = WindowReq {
            bbox: Bbox::new(0.0, min_y, 10.0, max_y),
            resolution: 1.0,
            time: None,
        };
        let warped = warp_to_grid(
            input,
            &out,
            &inverse,
            &Crs::wgs84(),
            &BandKinds::from(ValueKind::Continuous),
        )
        .unwrap();
        warped
            .bands
            .band(0)
            .unwrap()
            .to_raster()
            .unwrap()
            .data()
            .to_vec()
    }

    #[test]
    fn pixels_past_the_pole_warp_to_nan_and_the_rest_match_a_window_on_the_domain() {
        // 24 by 600 cells of 50 km, from latitude 66.4 to 89.78
        let cell = 50_000.0;
        let data: Vec<f64> = (0..24 * 600).map(f64::from).collect();
        let input = RasterChunk {
            bands: RasterBands::from_rasters(vec![
                Raster::from_vec(24, 600, data, cell, f64::NAN).unwrap(),
            ])
            .unwrap(),
            bbox: Bbox::new(0.0, 1.0e7, 1.2e6, 4.0e7),
            resolution: cell,
            crs: Crs::web_mercator(),
        };
        let past_the_pole = warped_from_web_mercator(&input, 80.0, 100.0);
        let on_the_domain = warped_from_web_mercator(&input, 70.0, 90.0);
        // rows of ten pixels, the first ten rows of the first window centred on 99.5 to 90.5
        let (off, on) = past_the_pole.split_at(100);
        assert!(off.iter().all(|value| value.is_nan()), "{off:?}");
        assert!(on.iter().all(|value| value.is_finite()), "{on:?}");
        assert_eq!(on, &on_the_domain[..100]);
    }

    #[tokio::test]
    async fn a_pull_finer_than_the_base_warps_the_source_at_the_pulled_resolution() {
        // 400 by 200 cells of 0.01 degrees from 7 east, 47 north, a plane in lon and lat
        let cell = 0.01;
        let (columns, rows) = (400, 200);
        let data: Vec<f64> = (0..rows)
            .flat_map(|row| {
                (0..columns).map(move |column| 10.0 * f64::from(column) - f64::from(row))
            })
            .collect();
        let raster =
            Raster::from_vec(columns as usize, rows as usize, data, cell, f64::NAN).unwrap();
        let source = RasterChunk {
            bands: RasterBands::from_rasters(vec![raster.clone()]).unwrap(),
            bbox: Bbox::new(7.0, 45.0, 11.0, 47.0),
            resolution: cell,
            crs: Crs::wgs84(),
        };
        let mut graph = Graph::new();
        let src = graph.add_source(Box::new(RasterSrc::new(
            BandedRaster::new(vec![raster]).unwrap(),
            7.0,
            47.0,
            Crs::wgs84(),
            ValueKind::Continuous,
        )));
        let mercator = graph.add_transform(src, Box::new(Reproject::new(Crs::web_mercator())));
        let engine = Engine::new(graph, 64 << 20).unwrap();
        let grid = *engine.grid(mercator);

        let inverse = projicio_core::Transform::new("EPSG:3857", "EPSG:4326").unwrap();
        let forward = projicio_core::Transform::new("EPSG:4326", "EPSG:3857").unwrap();
        let center = forward.convert(Coord3d::new(9.0, 46.0, 0.0)).unwrap();
        let level = -2;
        let size = grid.chunk_ground_size(level);
        let key = ChunkKey {
            level,
            ix: ((center.x - grid.origin_x) / size).floor() as i64,
            iy: ((grid.origin_y - center.y) / size).floor() as i64,
            time: None,
        };
        let req = WindowReq {
            bbox: grid.chunk_bbox(key),
            resolution: grid.resolution_at(level),
            time: None,
        };
        assert!(req.resolution < grid.base_resolution);

        let pulled = engine
            .pull(mercator, req)
            .await
            .unwrap()
            .into_raster()
            .unwrap();
        assert_eq!(pulled.resolution, req.resolution);
        assert!(
            (pulled.bbox.min_x - req.bbox.min_x).abs() < 1e-6
                && (pulled.bbox.max_y - req.bbox.max_y).abs() < 1e-6,
            "{:?} is not {:?}",
            pulled.bbox,
            req.bbox
        );
        let warped = warp_to_grid(
            &source,
            &req,
            &inverse,
            &Crs::web_mercator(),
            &BandKinds::from(ValueKind::Continuous),
        )
        .unwrap();
        let pulled = pulled.bands.band(0).unwrap().to_raster().unwrap();
        let warped = warped.bands.band(0).unwrap().to_raster().unwrap();
        assert_eq!(pulled.data().len(), 256 * 256);
        for (index, (got, expected)) in pulled.data().iter().zip(warped.data()).enumerate() {
            assert!(
                (got - expected).abs() < 1e-9,
                "pixel {index}: {got} pulled, {expected} warped straight from the source"
            );
        }
    }
}
