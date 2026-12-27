//! point cloud source and gridder over nubis, the PDAL slot. `LasSrc` holds
//! a cloud resident and serves tile windows with per-level voxel thinning,
//! `IdwGrid` and `PointGrid` are the cross-kind elements turning point chunks into rasters

use std::cmp::Ordering;
use std::collections::HashMap;

use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask, PointPattern,
    RasterPattern, ResRange, SetField, ValueKind,
};
use crate::chunk::{Chunk, PointChunk, RasterChunk, tile_contains};
use crate::element::{Source, Transform};
use crate::error::{Error, Result};
use crate::spill::Fnv1a;
use crate::window::{Bbox, DirtyArea, GridSpec, WindowReq};
use futures::future::BoxFuture;
use nubis_core::{GridWindow, InterpolatedGrid, Point3, PointCloud, idw_window, thin_voxel};
use spade::handles::{FaceHandle, InnerTag};
use spade::{DelaunayTriangulation, HasPosition, Point2, PositionInTriangulation, Triangulation};
use terrano_core::Raster;

const TILE_PX: u32 = 256;

// rows count down from the origin, as the ladder does
fn bin_of(x: f64, y: f64, origin_x: f64, origin_y: f64, bin_size: f64) -> (i64, i64) {
    (
        ((x - origin_x) / bin_size).floor() as i64,
        ((origin_y - y) / bin_size).floor() as i64,
    )
}

/// in-memory point cloud source. the ladder thins by voxel decimation: a
/// level's chunk keeps roughly one point per cell of that resolution, the
/// point analogue of block-averaged raster decimation. level 0 is the raw
/// cloud
pub struct LasSrc {
    cloud: PointCloud,
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
    crs: Crs,
    bin_size: f64,
    bins: HashMap<(i64, i64), Vec<usize>>,
}

impl LasSrc {
    /// errors on an empty cloud, there is no grid to anchor. the base
    /// resolution is the mean point spacing estimated from bounds and count
    pub fn new(cloud: PointCloud, crs: Crs) -> Result<Self> {
        let (min, max) = cloud
            .bounds()
            .ok_or(Error::Source("empty point cloud".into()))?;
        let area = (max.x - min.x) * (max.y - min.y);
        let base_resolution = if area > 0.0 {
            (area / cloud.len() as f64).sqrt()
        } else {
            1.0
        };
        let bin_size = f64::from(TILE_PX) * base_resolution;
        let mut bins: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
        for (index, point) in cloud.points().iter().enumerate() {
            bins.entry(bin_of(point.x, point.y, min.x, max.y, bin_size))
                .or_default()
                .push(index);
        }
        Ok(LasSrc {
            cloud,
            origin_x: min.x,
            origin_y: max.y,
            base_resolution,
            crs,
            bin_size,
            bins,
        })
    }

    pub fn from_las(
        reader: impl std::io::Read + std::io::Seek + Send + Sync + 'static,
        crs: Crs,
    ) -> Result<Self> {
        let cloud =
            nubis_core::read_las(reader).map_err(|e| Error::Source(format!("las read: {e}")))?;
        LasSrc::new(cloud, crs)
    }

    pub fn candidates(&self, bbox: &Bbox) -> impl Iterator<Item = &Point3> {
        let (first_column, first_row) = bin_of(
            bbox.min_x,
            bbox.max_y,
            self.origin_x,
            self.origin_y,
            self.bin_size,
        );
        let (last_column, last_row) = bin_of(
            bbox.max_x,
            bbox.min_y,
            self.origin_x,
            self.origin_y,
            self.bin_size,
        );
        let columns = (i128::from(last_column) - i128::from(first_column) + 1).max(0);
        let rows = (i128::from(last_row) - i128::from(first_row) + 1).max(0);
        let in_range = |(column, row): (i64, i64)| {
            (first_column..=last_column).contains(&column) && (first_row..=last_row).contains(&row)
        };
        let mut indices: Vec<usize> = if columns == 0 || rows == 0 {
            Vec::new()
        } else if columns.saturating_mul(rows) > self.bins.len() as i128 {
            self.bins
                .iter()
                .filter(|(key, _)| in_range(**key))
                .flat_map(|(_, indices)| indices.iter().copied())
                .collect()
        } else {
            (first_row..=last_row)
                .flat_map(|row| (first_column..=last_column).map(move |column| (column, row)))
                .filter_map(|key| self.bins.get(&key))
                .flat_map(|indices| indices.iter().copied())
                .collect()
        };
        // thin_voxel keeps the first point per voxel, so cloud order must survive
        indices.sort_unstable();
        let points = self.cloud.points();
        indices.into_iter().map(move |index| &points[index])
    }
}

impl Source for LasSrc {
    fn identity(&self) -> String {
        let mut digest = Fnv1a::new();
        for p in self.cloud.points() {
            for v in [p.x, p.y, p.z] {
                digest.update(&v.to_le_bytes());
            }
            digest.update(&p.intensity.to_le_bytes());
            digest.update(&[p.classification.to_u8()]);
        }
        format!(
            "LasSrc points={} origin_x={:?} origin_y={:?} base_resolution={:?} crs={:?} content={:016x}",
            self.cloud.len(),
            self.origin_x,
            self.origin_y,
            self.base_resolution,
            self.crs,
            digest.finish()
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::PointCloud(PointPattern {
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.base_resolution),
            chunk_px: SetField::Any,
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            base_resolution: self.base_resolution,
            chunk_px: TILE_PX,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        let (min, max) = self.cloud.bounds()?;
        Some(Bbox::new(min.x, min.y, max.x, max.y))
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        Box::pin(async move {
            let tile: Vec<_> = self
                .candidates(&req.bbox)
                .filter(|p| tile_contains(&req.bbox, p.x, p.y))
                .copied()
                .collect();
            let tile = PointCloud::from_points(tile);
            let points = if req.resolution > self.base_resolution {
                thin_voxel(&tile, req.resolution)
            } else {
                tile
            };
            Ok(Chunk::PointCloud(Box::new(PointChunk {
                points,
                bbox: req.bbox,
                resolution: req.resolution,
                crs: self.crs.clone(),
            })))
        })
    }
}

pub(super) fn gridded_points_constraint() -> Constraint {
    Constraint::Derived {
        input: CapsSet::one(CapsPattern::PointCloud(PointPattern::default())),
        passthrough: FieldMask {
            crs: true,
            chunk_px: true,
            dtypes: false,
            bands: false,
            resolution: false,
            value_kinds: false,
            masked: false,
        },
        output: CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
            bands: SetField::one(1),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        }),
    }
}

fn single_band_chunk(out: &WindowReq, band: Raster, crs: Crs) -> Chunk {
    Chunk::Raster(RasterChunk {
        bands: RasterBands::from_rasters(vec![band]).expect("single band"),
        bbox: out.bbox,
        resolution: out.resolution,
        crs,
    })
}

fn cell_counts(out: &WindowReq) -> (usize, usize) {
    (
        (out.bbox.width() / out.resolution).round() as usize,
        (out.bbox.height() / out.resolution).round() as usize,
    )
}

pub(super) fn node_window(out: &WindowReq) -> GridWindow {
    let (width, height) = cell_counts(out);
    // nubis puts its nodes at the origin, which is the center of the bottom left cell
    GridWindow {
        origin_x: out.bbox.min_x + 0.5 * out.resolution,
        origin_y: out.bbox.min_y + 0.5 * out.resolution,
        width,
        height,
        cell_size: out.resolution,
    }
}

pub(super) fn node_grid_chunk(out: &WindowReq, grid: &InterpolatedGrid, crs: Crs) -> Chunk {
    let (columns, rows) = (grid.width, grid.height);
    let mut data = vec![f64::NAN; columns * rows];
    for row in 0..rows {
        // nubis grids have their bottom row first
        let start = (rows - 1 - row) * columns;
        for column in 0..columns {
            let value = grid.data[start + column];
            if value != grid.nodata {
                data[row * columns + column] = value;
            }
        }
    }
    let band = Raster::from_vec(columns, rows, data, grid.cell_size, f64::NAN).expect("grid dims");
    single_band_chunk(out, band, crs)
}

/// inverse distance weighted gridding, points in and a single-band raster
/// out. the search radius is in output pixels so every ladder level greets
/// a comparable neighborhood
pub struct IdwGrid {
    pub power: f64,
    pub radius_px: f64,
    pub min_points: usize,
}

impl Default for IdwGrid {
    fn default() -> Self {
        IdwGrid {
            power: 2.0,
            radius_px: 4.0,
            min_points: 1,
        }
    }
}

impl Transform for IdwGrid {
    fn identity(&self) -> String {
        format!(
            "IdwGrid power={:?} radius_px={:?} min_points={}",
            self.power, self.radius_px, self.min_points
        )
    }

    fn constraint(&self) -> Constraint {
        gridded_points_constraint()
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(out.with_window(
            out.bbox.expand(self.radius_px * out.resolution),
            out.resolution,
        ))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(self.radius_px * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.points()?;
        let grid = idw_window(
            &input.points,
            &node_window(out),
            self.power,
            self.radius_px * out.resolution,
            self.min_points,
        )
        .ok_or(Error::Source("idw window rejected its parameters".into()))?;
        Ok(node_grid_chunk(out, &grid, input.crs.clone()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SearchEllipse {
    pub x_radius_pixels: f64,
    pub y_radius_pixels: f64,
    pub angle_degrees: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GridAlgorithm {
    Nearest(SearchEllipse),
    Average {
        search: SearchEllipse,
        minimum_points: usize,
    },
    InverseDistanceNearest {
        power: f64,
        smoothing_pixels: f64,
        radius_pixels: f64,
        maximum_points: usize,
        minimum_points: usize,
    },
    Linear {
        radius_pixels: f64,
        triangulation_margin_pixels: f64,
    },
}

pub struct PointGrid {
    algorithm: GridAlgorithm,
}

impl PointGrid {
    pub fn new(algorithm: GridAlgorithm) -> Result<PointGrid> {
        let require = |holds: bool, message: String| {
            if holds {
                Ok(())
            } else {
                Err(Error::InvalidGraph(message))
            }
        };
        let positive = |name: &str, value: f64| {
            require(
                value.is_finite() && value > 0.0,
                format!("grid {name} has to be positive, got {value}"),
            )
        };
        match algorithm {
            GridAlgorithm::Nearest(search) | GridAlgorithm::Average { search, .. } => {
                positive("x_radius_pixels", search.x_radius_pixels)?;
                positive("y_radius_pixels", search.y_radius_pixels)?;
                require(
                    search.angle_degrees.is_finite(),
                    format!(
                        "grid angle_degrees has to be finite, got {}",
                        search.angle_degrees
                    ),
                )?;
            }
            GridAlgorithm::InverseDistanceNearest {
                power,
                smoothing_pixels,
                radius_pixels,
                maximum_points,
                ..
            } => {
                positive("radius_pixels", radius_pixels)?;
                require(
                    power.is_finite(),
                    format!("grid power has to be finite, got {power}"),
                )?;
                require(
                    smoothing_pixels.is_finite() && smoothing_pixels >= 0.0,
                    format!("grid smoothing_pixels has to be zero or more, got {smoothing_pixels}"),
                )?;
                require(
                    maximum_points > 0,
                    "grid maximum_points has to be at least 1".into(),
                )?;
            }
            GridAlgorithm::Linear {
                radius_pixels,
                triangulation_margin_pixels,
            } => {
                require(
                    radius_pixels.is_finite() && radius_pixels >= 0.0,
                    format!("grid radius_pixels has to be zero or more, got {radius_pixels}"),
                )?;
                positive("triangulation_margin_pixels", triangulation_margin_pixels)?;
            }
        }
        Ok(PointGrid { algorithm })
    }

    fn halo_pixels(&self) -> f64 {
        match self.algorithm {
            GridAlgorithm::Nearest(search) | GridAlgorithm::Average { search, .. } => {
                search.x_radius_pixels.max(search.y_radius_pixels)
            }
            GridAlgorithm::InverseDistanceNearest { radius_pixels, .. } => radius_pixels,
            GridAlgorithm::Linear {
                radius_pixels,
                triangulation_margin_pixels,
            } => radius_pixels.max(triangulation_margin_pixels),
        }
    }
}

struct MapEllipse {
    x_radius: f64,
    y_radius: f64,
    cosine: f64,
    sine: f64,
}

impl MapEllipse {
    fn new(search: SearchEllipse, resolution: f64) -> MapEllipse {
        let angle = search.angle_degrees.to_radians();
        MapEllipse {
            x_radius: search.x_radius_pixels * resolution,
            y_radius: search.y_radius_pixels * resolution,
            cosine: angle.cos(),
            sine: angle.sin(),
        }
    }

    fn reach(&self) -> f64 {
        self.x_radius.max(self.y_radius)
    }

    fn contains(&self, offset_x: f64, offset_y: f64) -> bool {
        // GDALGridMovingAverage's ellipse test term for term, so points on the edge fall the same way
        let rotated_x = offset_x * self.cosine + offset_y * self.sine;
        let rotated_y = offset_y * self.cosine - offset_x * self.sine;
        let x_squared = self.x_radius * self.x_radius;
        let y_squared = self.y_radius * self.y_radius;
        y_squared * rotated_x * rotated_x + x_squared * rotated_y * rotated_y
            <= x_squared * y_squared
    }
}

struct PointBins<'a> {
    pitch: f64,
    bins: HashMap<(i64, i64), Vec<&'a Point3>>,
}

impl<'a> PointBins<'a> {
    fn new(points: &'a [Point3], pitch: f64) -> PointBins<'a> {
        let mut bins: HashMap<(i64, i64), Vec<&'a Point3>> = HashMap::new();
        for point in points {
            bins.entry(bin_of(point.x, point.y, 0.0, 0.0, pitch))
                .or_default()
                .push(point);
        }
        PointBins { pitch, bins }
    }

    fn near(&self, x: f64, y: f64) -> impl Iterator<Item = &'a Point3> + '_ {
        let (column, row) = bin_of(x, y, 0.0, 0.0, self.pitch);
        (row - 1..=row + 1)
            .flat_map(move |row| (column - 1..=column + 1).map(move |column| (column, row)))
            .filter_map(move |key| self.bins.get(&key))
            .flatten()
            .copied()
    }
}

fn position_order(a: &Point3, b: &Point3) -> Ordering {
    a.x.total_cmp(&b.x)
        .then(a.y.total_cmp(&b.y))
        .then(a.z.total_cmp(&b.z))
}

// a tile's window lists points in another order than the whole cloud, so ties go by position
fn distance_order(a: &(f64, &Point3), b: &(f64, &Point3)) -> Ordering {
    a.0.total_cmp(&b.0).then_with(|| position_order(a.1, b.1))
}

fn nearest_value<'a>(candidates: impl Iterator<Item = &'a Point3>, x: f64, y: f64) -> f64 {
    candidates
        .map(|point| {
            let (offset_x, offset_y) = (point.x - x, point.y - y);
            (offset_x * offset_x + offset_y * offset_y, point)
        })
        .min_by(distance_order)
        .map_or(f64::NAN, |(_, point)| point.z)
}

fn grid_cells(out: &WindowReq, mut value_at: impl FnMut(f64, f64) -> f64) -> Raster {
    let (columns, rows) = cell_counts(out);
    let mut data = Vec::with_capacity(columns * rows);
    for row in 0..rows {
        // gdal_grid steps cell centers down from the top edge
        let y = out.bbox.max_y - (row as f64 + 0.5) * out.resolution;
        for column in 0..columns {
            let x = out.bbox.min_x + (column as f64 + 0.5) * out.resolution;
            data.push(value_at(x, y));
        }
    }
    Raster::from_vec(columns, rows, data, out.resolution, f64::NAN).expect("grid dims")
}

struct HeightVertex {
    position: Point2<f64>,
    z: f64,
}

impl HasPosition for HeightVertex {
    type Scalar = f64;

    fn position(&self) -> Point2<f64> {
        self.position
    }
}

fn interpolate_in_cocircular_polygon(
    face: FaceHandle<'_, InnerTag, HeightVertex, (), (), ()>,
    x: f64,
    y: f64,
) -> f64 {
    // spade keeps the diagonal it inserted first in a cocircular quad, and chunks insert in different orders
    let coordinate = |p: Point2<f64>| robust::Coord { x: p.x, y: p.y };
    let [a, b, c] = face.positions().map(coordinate);
    let mut polygon = face.vertices().to_vec();
    let mut faces = vec![face];
    while let Some(face) = faces.pop() {
        for edge in face.adjacent_edges() {
            let across = edge.rev();
            let Some(neighbour) = across.face().as_inner() else {
                continue;
            };
            let opposite = across.prev().from();
            if polygon.contains(&opposite)
                || robust::incircle(a, b, c, coordinate(opposite.position())) != 0.0
            {
                continue;
            }
            let after_from = polygon
                .iter()
                .position(|vertex| *vertex == edge.from())
                .expect("edge in polygon")
                + 1;
            polygon.insert(after_from, opposite);
            faces.push(neighbour);
        }
    }
    let smallest = (0..polygon.len())
        .min_by(|&i, &j| {
            let (p, q) = (polygon[i].position(), polygon[j].position());
            p.x.total_cmp(&q.x).then(p.y.total_cmp(&q.y))
        })
        .expect("polygon has three vertices");
    polygon.rotate_left(smallest);
    let origin = polygon[0].position();
    let fan_triangle = 1 + polygon[2..polygon.len() - 1]
        .iter()
        .take_while(|vertex| {
            let to = vertex.position();
            (to.x - origin.x) * (y - origin.y) - (to.y - origin.y) * (x - origin.x) > 0.0
        })
        .count();
    let [first, second, third] = [polygon[0], polygon[fan_triangle], polygon[fan_triangle + 1]];
    let (p1, p2, p3) = (first.position(), second.position(), third.position());
    let determinant = (p2.y - p3.y) * (p1.x - p3.x) + (p3.x - p2.x) * (p1.y - p3.y);
    let weight1 = ((p2.y - p3.y) * (x - p3.x) + (p3.x - p2.x) * (y - p3.y)) / determinant;
    let weight2 = ((p3.y - p1.y) * (x - p3.x) + (p1.x - p3.x) * (y - p3.y)) / determinant;
    weight1 * first.data().z
        + weight2 * second.data().z
        + (1.0 - weight1 - weight2) * third.data().z
}

fn linear_grid(points: &[Point3], out: &WindowReq, radius_pixels: f64) -> Result<Raster> {
    let mut sorted: Vec<&Point3> = points.iter().collect();
    sorted.sort_by(|a, b| position_order(a, b));
    let vertices = sorted
        .into_iter()
        .map(|point| HeightVertex {
            position: Point2::new(point.x, point.y),
            z: point.z,
        })
        .collect();
    // spade keeps the first of the vertices sharing a position
    let triangulation = DelaunayTriangulation::<HeightVertex>::bulk_load_stable(vertices)
        .map_err(|e| Error::Source(format!("linear grid triangulation: {e}")))?;
    let fallback = MapEllipse::new(
        SearchEllipse {
            x_radius_pixels: radius_pixels,
            y_radius_pixels: radius_pixels,
            angle_degrees: 0.0,
        },
        out.resolution,
    );
    let bins = (radius_pixels > 0.0).then(|| PointBins::new(points, fallback.reach()));
    Ok(grid_cells(out, |x, y| {
        let located_face = match triangulation.locate(Point2::new(x, y)) {
            PositionInTriangulation::OnVertex(vertex) => {
                return triangulation.vertex(vertex).data().z;
            }
            PositionInTriangulation::OnFace(face) => Some(triangulation.face(face)),
            PositionInTriangulation::OnEdge(edge) => {
                let edge = triangulation.directed_edge(edge);
                edge.face().as_inner().or(edge.rev().face().as_inner())
            }
            PositionInTriangulation::OutsideOfConvexHull(_)
            | PositionInTriangulation::NoTriangulation => None,
        };
        let Some(face) = located_face else {
            let Some(bins) = &bins else {
                return f64::NAN;
            };
            return nearest_value(
                bins.near(x, y)
                    .filter(|point| fallback.contains(point.x - x, point.y - y)),
                x,
                y,
            );
        };
        interpolate_in_cocircular_polygon(face, x, y)
    }))
}

impl Transform for PointGrid {
    fn identity(&self) -> String {
        format!("PointGrid {:?}", self.algorithm)
    }

    fn constraint(&self) -> Constraint {
        gridded_points_constraint()
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(out.with_window(
            out.bbox.expand(self.halo_pixels() * out.resolution),
            out.resolution,
        ))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(self.halo_pixels() * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.points()?;
        let points = input.points.points();
        let resolution = out.resolution;
        let band = match self.algorithm {
            GridAlgorithm::Nearest(search) => {
                let ellipse = MapEllipse::new(search, resolution);
                let reach = ellipse.reach();
                let bins = PointBins::new(points, reach);
                let square_search = search.angle_degrees == 0.0;
                // gdal_grid searches the square around the ellipse when the angle is 0 and the input has over 100 points
                let searched = |point: &Point3, x: f64, y: f64| {
                    if square_search {
                        point.x >= x - reach
                            && point.x <= x + reach
                            && point.y >= y - reach
                            && point.y <= y + reach
                    } else {
                        ellipse.contains(point.x - x, point.y - y)
                    }
                };
                grid_cells(out, |x, y| {
                    nearest_value(bins.near(x, y).filter(|point| searched(point, x, y)), x, y)
                })
            }
            GridAlgorithm::Average {
                search,
                minimum_points,
            } => {
                let ellipse = MapEllipse::new(search, resolution);
                let bins = PointBins::new(points, ellipse.reach());
                grid_cells(out, |x, y| {
                    let (sum, count) = bins
                        .near(x, y)
                        .filter(|point| ellipse.contains(point.x - x, point.y - y))
                        .fold((0.0, 0usize), |(sum, count), point| {
                            (sum + point.z, count + 1)
                        });
                    if count == 0 || count < minimum_points {
                        f64::NAN
                    } else {
                        sum / count as f64
                    }
                })
            }
            GridAlgorithm::InverseDistanceNearest {
                power,
                smoothing_pixels,
                radius_pixels,
                maximum_points,
                minimum_points,
            } => {
                // gdal_grid takes a point under this squared distance from a cell center as sitting on it
                const CELL_CENTER_HIT_SQUARED: f64 = 1e-13;
                let radius = radius_pixels * resolution;
                let smoothing = smoothing_pixels * resolution;
                let bins = PointBins::new(points, radius);
                grid_cells(out, |x, y| {
                    let mut neighbours: Vec<(f64, &Point3)> = bins
                        .near(x, y)
                        .filter_map(|point| {
                            let (offset_x, offset_y) = (point.x - x, point.y - y);
                            let distance_squared = offset_x * offset_x + offset_y * offset_y;
                            let smoothed = distance_squared + smoothing * smoothing;
                            let counted = distance_squared <= radius * radius
                                || smoothed < CELL_CENTER_HIT_SQUARED;
                            counted.then_some((smoothed, point))
                        })
                        .collect();
                    neighbours.sort_by(distance_order);
                    if let Some(&(smoothed, point)) = neighbours.first()
                        && smoothed < CELL_CENTER_HIT_SQUARED
                    {
                        return point.z;
                    }
                    let nearest = &neighbours[..neighbours.len().min(maximum_points)];
                    let (numerator, denominator) = nearest.iter().fold(
                        (0.0, 0.0),
                        |(numerator, denominator), (smoothed, point)| {
                            let inverse_weight = 1.0 / smoothed.powf(power / 2.0);
                            (
                                numerator + inverse_weight * point.z,
                                denominator + inverse_weight,
                            )
                        },
                    );
                    if nearest.len() < minimum_points || denominator == 0.0 {
                        f64::NAN
                    } else {
                        numerator / denominator
                    }
                })
            }
            GridAlgorithm::Linear { radius_pixels, .. } => linear_grid(points, out, radius_pixels)?,
        };
        Ok(single_band_chunk(out, band, input.crs.clone()))
    }
}
