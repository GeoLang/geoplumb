//! self-describing chunks. a pull response carries its resolved grid rather
//! than trusting the request, since snapping may widen or align the window

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::Range;
#[cfg(any(feature = "wgpu", feature = "cuda"))]
use std::sync::Arc;

use crate::bands::{F64Cells, RasterBands, f64_cells, picked};
use crate::caps::{Crs, Domain};
#[cfg(feature = "cuda")]
use crate::cuda::CudaDevice;
use crate::error::{Error, Result};
#[cfg(feature = "wgpu")]
use crate::gpu::GpuContext;
use crate::window::Bbox;
use nubis_core::{Point3, PointCloud};
use terrano_core::{Raster, TypedBand};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
    clip_linestring_rect, clip_polygon_rect,
};

#[derive(Debug, Clone)]
pub struct RasterChunk {
    pub bands: RasterBands,
    pub bbox: Bbox,
    pub resolution: f64,
    pub crs: Crs,
}

/// points inside one tile window. resolution is the ladder level the points
/// were thinned for, the point analogue of pixel size
#[derive(Debug, Clone)]
pub struct PointChunk {
    pub points: PointCloud,
    pub bbox: Bbox,
    pub resolution: f64,
    pub crs: Crs,
}

/// one fragment of a source feature: the piece inside a tile window. `id`
/// is the source-assigned feature identity, shared by every fragment of
/// one feature, so a later dissolve can reassemble seam-split features
#[derive(Debug, Clone)]
pub struct VectorFeature {
    pub id: u64,
    pub geometry: FeatureGeometry,
    pub properties: HashMap<String, serde_json::Value>,
}

/// features clipped to one tile window, simplified for the ladder level.
/// resolution is the simplification tolerance the fragments were cut for
#[derive(Debug, Clone)]
pub struct VectorChunk {
    pub features: Vec<VectorFeature>,
    pub bbox: Bbox,
    pub resolution: f64,
    pub crs: Crs,
    byte_size: usize,
}

/// a georeferenced tensor over one tile window. `data` is contiguous CHW:
/// channel-major, and inside a channel row-major with rows growing down
/// from the top of the bbox, the raster order. its length is always
/// channels * width * height, both derived from the bbox and resolution
#[derive(Debug, Clone)]
pub struct TensorChunk {
    pub data: TensorData,
    pub channels: u16,
    pub bbox: Bbox,
    pub resolution: f64,
    pub crs: Crs,
}

#[derive(Debug, Clone)]
pub enum TensorData {
    System(Vec<f32>),
    #[cfg(feature = "wgpu")]
    Wgpu {
        buffer: wgpu::Buffer,
        context: Arc<GpuContext>,
    },
    #[cfg(feature = "cuda")]
    Cuda {
        values: Arc<cudarc::driver::CudaSlice<f32>>,
        device: Arc<CudaDevice>,
    },
}

#[cfg(any(feature = "wgpu", feature = "cuda"))]
pub(crate) struct WindowCopy {
    pub source_cols: usize,
    pub source_rows: usize,
    pub destination_cols: usize,
    pub destination_rows: usize,
    pub channels: usize,
    pub source_col0: usize,
    pub source_row0: usize,
    pub destination_col0: usize,
    pub destination_row0: usize,
    pub cols: usize,
    pub rows: usize,
}

#[derive(Debug, Clone)]
pub enum Chunk {
    Raster(RasterChunk),
    PointCloud(Box<PointChunk>),
    Vector(VectorChunk),
    Tensor(TensorChunk),
}

impl Chunk {
    pub fn raster(&self) -> Result<&RasterChunk> {
        match self {
            Chunk::Raster(r) => Ok(r),
            _ => Err(Error::Kind("raster")),
        }
    }

    pub fn into_raster(self) -> Result<RasterChunk> {
        match self {
            Chunk::Raster(r) => Ok(r),
            _ => Err(Error::Kind("raster")),
        }
    }

    pub fn points(&self) -> Result<&PointChunk> {
        match self {
            Chunk::PointCloud(p) => Ok(p),
            _ => Err(Error::Kind("point cloud")),
        }
    }

    pub fn into_points(self) -> Result<PointChunk> {
        match self {
            Chunk::PointCloud(p) => Ok(*p),
            _ => Err(Error::Kind("point cloud")),
        }
    }

    pub fn vector(&self) -> Result<&VectorChunk> {
        match self {
            Chunk::Vector(v) => Ok(v),
            _ => Err(Error::Kind("vector")),
        }
    }

    pub fn into_vector(self) -> Result<VectorChunk> {
        match self {
            Chunk::Vector(v) => Ok(v),
            _ => Err(Error::Kind("vector")),
        }
    }

    pub fn tensor(&self) -> Result<&TensorChunk> {
        match self {
            Chunk::Tensor(t) => Ok(t),
            _ => Err(Error::Kind("tensor")),
        }
    }

    pub fn into_tensor(self) -> Result<TensorChunk> {
        match self {
            Chunk::Tensor(t) => Ok(t),
            _ => Err(Error::Kind("tensor")),
        }
    }

    pub fn byte_size(&self) -> usize {
        match self {
            Chunk::Raster(r) => r.byte_size(),
            Chunk::PointCloud(p) => p.byte_size(),
            Chunk::Vector(v) => v.byte_size(),
            Chunk::Tensor(t) => t.byte_size(),
        }
    }
}

/// tile membership for points: x in [min, max), y in (min, max]. tiles step
/// down from the grid origin, so the top edge is the inclusive one. every
/// producer and consumer of point chunks must share this convention or
/// points on tile seams duplicate or vanish
pub fn tile_contains(bbox: &Bbox, x: f64, y: f64) -> bool {
    x >= bbox.min_x && x < bbox.max_x && y > bbox.min_y && y <= bbox.max_y
}

impl PointChunk {
    pub fn byte_size(&self) -> usize {
        self.points.len() * size_of::<Point3>()
    }

    /// keep the points inside `bbox` under the tile membership convention
    pub fn crop_to(&self, bbox: &Bbox) -> PointChunk {
        let kept: Vec<Point3> = self
            .points
            .points()
            .iter()
            .filter(|p| tile_contains(bbox, p.x, p.y))
            .copied()
            .collect();
        PointChunk {
            points: PointCloud::from_points(kept),
            bbox: *bbox,
            resolution: self.resolution,
            crs: self.crs.clone(),
        }
    }
}

impl VectorChunk {
    pub fn new(features: Vec<VectorFeature>, bbox: Bbox, resolution: f64, crs: Crs) -> VectorChunk {
        let byte_size = features
            .iter()
            .map(|f| {
                let coords = geometry_coord_count(&f.geometry);
                let props = serde_json::to_string(&f.properties).map_or(0, |s| s.len());
                16 + coords * 16 + props
            })
            .sum();
        VectorChunk {
            features,
            bbox,
            resolution,
            crs,
            byte_size,
        }
    }

    pub fn byte_size(&self) -> usize {
        self.byte_size
    }

    /// merge the fragments of each source feature back into one feature,
    /// the inverse of tile clipping. one feature per id, ordered by id,
    /// properties from the first fragment.
    ///
    /// this is a driver-side call, not a graph element: a transform computes
    /// one tile of its own grid at a time and only ever sees the fragments
    /// inside that tile, so no in-graph element can see two fragments of one
    /// feature. dissolve after an assembled pull instead
    pub fn dissolve(&self) -> VectorChunk {
        let mut groups: BTreeMap<u64, Vec<&VectorFeature>> = BTreeMap::new();
        for f in &self.features {
            groups.entry(f.id).or_default().push(f);
        }
        let features = groups
            .iter()
            .filter_map(|(id, group)| {
                let parts: Vec<&FeatureGeometry> = group.iter().map(|f| &f.geometry).collect();
                let geometry = merge_fragments(&parts)?;
                Some(VectorFeature {
                    id: *id,
                    geometry,
                    properties: group[0].properties.clone(),
                })
            })
            .collect();
        VectorChunk::new(features, self.bbox, self.resolution, self.crs.clone())
    }

    /// re-clip the fragments to a narrower window, dropping the ones that
    /// fall out. fragments keep their source order
    pub fn crop_to(&self, bbox: &Bbox) -> VectorChunk {
        let mut kept = Vec::new();
        for f in &self.features {
            for geometry in clip_geometry(&f.geometry, bbox) {
                kept.push(VectorFeature {
                    id: f.id,
                    geometry,
                    properties: f.properties.clone(),
                });
            }
        }
        VectorChunk::new(kept, *bbox, self.resolution, self.crs.clone())
    }
}

fn geometry_coord_count(geometry: &FeatureGeometry) -> usize {
    match geometry {
        FeatureGeometry::Point(_) => 1,
        FeatureGeometry::MultiPoint(mp) => mp.points().len(),
        FeatureGeometry::LineString(l) => l.coords().len(),
        FeatureGeometry::MultiLineString(mls) => {
            mls.linestrings().iter().map(|l| l.coords().len()).sum()
        }
        FeatureGeometry::Polygon(p) => polygon_coord_count(p),
        FeatureGeometry::MultiPolygon(mp) => mp.polygons().iter().map(polygon_coord_count).sum(),
        FeatureGeometry::GeometryCollection(members) => {
            members.iter().map(geometry_coord_count).sum()
        }
    }
}

fn polygon_coord_count(p: &Polygon) -> usize {
    p.exterior().coords().len()
        + p.interiors()
            .iter()
            .map(|r| r.coords().len())
            .sum::<usize>()
}

/// clip one geometry to a tile window. points and lines use the tile
/// membership convention, lines splitting into parts where they leave the
/// window and polygons into one multipolygon. multi geometries and
/// collections stay one fragment, holding whatever survived
pub fn clip_geometry(geometry: &FeatureGeometry, bbox: &Bbox) -> Vec<FeatureGeometry> {
    match geometry {
        FeatureGeometry::Point(p) => {
            if tile_contains(bbox, p.0.x, p.0.y) {
                vec![FeatureGeometry::Point(Point(p.0))]
            } else {
                Vec::new()
            }
        }
        FeatureGeometry::MultiPoint(mp) => {
            let kept: Vec<Point> = mp
                .points()
                .iter()
                .filter(|p| tile_contains(bbox, p.0.x, p.0.y))
                .copied()
                .collect();
            if kept.is_empty() {
                Vec::new()
            } else {
                vec![FeatureGeometry::MultiPoint(MultiPoint::new(kept))]
            }
        }
        FeatureGeometry::LineString(l) => clip_line_parts(l.coords(), bbox)
            .into_iter()
            .map(|part| FeatureGeometry::LineString(LineString::new(part)))
            .collect(),
        FeatureGeometry::MultiLineString(mls) => {
            let parts: Vec<LineString> = mls
                .linestrings()
                .iter()
                .flat_map(|l| clip_line_parts(l.coords(), bbox))
                .map(LineString::new)
                .collect();
            if parts.is_empty() {
                Vec::new()
            } else {
                vec![FeatureGeometry::MultiLineString(MultiLineString::new(
                    parts,
                ))]
            }
        }
        FeatureGeometry::Polygon(p) => polygonal(clip_polygon_to(p, bbox)).into_iter().collect(),
        FeatureGeometry::MultiPolygon(mp) => {
            let polys: Vec<Polygon> = mp
                .polygons()
                .iter()
                .flat_map(|p| clip_polygon_to(p, bbox))
                .collect();
            if polys.is_empty() {
                Vec::new()
            } else {
                vec![FeatureGeometry::MultiPolygon(MultiPolygon::new(polys))]
            }
        }
        FeatureGeometry::GeometryCollection(members) => {
            let kept: Vec<FeatureGeometry> = members
                .iter()
                .flat_map(|m| clip_geometry(m, bbox))
                .collect();
            if kept.is_empty() {
                Vec::new()
            } else {
                vec![FeatureGeometry::GeometryCollection(kept)]
            }
        }
    }
}

/// tile membership for lines, the half-open rule points already follow.
/// rect clipping is closed on all four sides, so a line lying exactly on a
/// seam survives in both neighbouring tiles: drop the segments that run
/// along an excluded edge, since the neighbour holds that edge as its
/// min_x or max_y and keeps them. parts of fewer than two coords carry no
/// length and go too
fn clip_line_parts(coords: &[Coord], bbox: &Bbox) -> Vec<Vec<Coord>> {
    let on_excluded_edge = |a: &Coord, b: &Coord| {
        (a.x == bbox.max_x && b.x == bbox.max_x) || (a.y == bbox.min_y && b.y == bbox.min_y)
    };
    let mut parts = Vec::new();
    for part in clip_linestring_rect(coords, bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y) {
        let mut run: Vec<Coord> = Vec::new();
        for segment in part.windows(2) {
            if on_excluded_edge(&segment[0], &segment[1]) {
                if run.len() >= 2 {
                    parts.push(std::mem::take(&mut run));
                }
                run.clear();
                continue;
            }
            if run.is_empty() {
                run.push(segment[0]);
            }
            run.push(segment[1]);
        }
        if run.len() >= 2 {
            parts.push(run);
        }
    }
    parts
}

fn clip_polygon_to(p: &Polygon, bbox: &Bbox) -> Vec<Polygon> {
    let coords = p.exterior().coords();
    // gdal keeps polygons with no area, and sutherland-hodgman clipping leaves them no ring
    if p.exterior().area() == 0.0 {
        return match coords.first() {
            Some(first) if tile_contains(bbox, first.x, first.y) => vec![p.clone()],
            _ => Vec::new(),
        };
    }
    let inside = |c: &Coord| {
        (bbox.min_x..=bbox.max_x).contains(&c.x) && (bbox.min_y..=bbox.max_y).contains(&c.y)
    };
    if coords.iter().all(inside) {
        return vec![p.clone()];
    }
    // sutherland-hodgman leaves a zero-area ring along the window edge for a polygon that only touches it
    let enclosing = |source: &[Coord]| {
        let mut coords = clip_polygon_rect(source, bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y);
        let source_closed = source.len() > 1 && source.first() == source.last();
        // sutherland-hodgman leaves a ring open when its first vertex is cut away, and geopackage and geojson rings repeat it
        if let Some(&first) = coords.first()
            && source_closed
            && coords.last() != Some(&first)
        {
            coords.push(first);
        }
        let ring = Ring::new(coords);
        (ring.area() > 0.0).then_some(ring)
    };
    let Some(exterior) = enclosing(coords) else {
        return Vec::new();
    };
    let holes = p
        .interiors()
        .iter()
        .filter_map(|h| enclosing(h.coords()))
        .collect();
    // sutherland-hodgman joins the pieces of a concave polygon by edges along the window, which a union takes out
    let pieces = topoi_core::union_keeping_collinear_vertices(
        &Polygon::new(exterior, holes),
        &[] as &[Polygon],
    );
    pieces.polygons().to_vec()
}

fn polygonal(mut polygons: Vec<Polygon>) -> Option<FeatureGeometry> {
    match polygons.len() {
        0 => None,
        1 => polygons.pop().map(FeatureGeometry::Polygon),
        _ => Some(FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons))),
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Class {
    Point,
    Line,
    Polygon,
    Collection,
}

fn class(geometry: &FeatureGeometry) -> Class {
    match geometry {
        FeatureGeometry::Point(_) | FeatureGeometry::MultiPoint(_) => Class::Point,
        FeatureGeometry::LineString(_) | FeatureGeometry::MultiLineString(_) => Class::Line,
        FeatureGeometry::Polygon(_) | FeatureGeometry::MultiPolygon(_) => Class::Polygon,
        FeatureGeometry::GeometryCollection(_) => Class::Collection,
    }
}

/// merge one feature's fragments. a lone fragment passes through untouched,
/// so an unsplit feature comes back exactly as it went in
fn merge_fragments(parts: &[&FeatureGeometry]) -> Option<FeatureGeometry> {
    match parts {
        [] => None,
        [single] => Some((*single).clone()),
        _ => merge_class(parts),
    }
}

fn merge_class(parts: &[&FeatureGeometry]) -> Option<FeatureGeometry> {
    match class(parts.first()?) {
        Class::Polygon => merge_polygonal(parts),
        Class::Line => merge_lineal(parts),
        Class::Point => merge_puntal(parts),
        Class::Collection => merge_collection(parts),
    }
}

fn merge_polygonal(parts: &[&FeatureGeometry]) -> Option<FeatureGeometry> {
    let mut polys: Vec<Polygon> = Vec::new();
    for part in parts {
        match part {
            FeatureGeometry::Polygon(p) => polys.push(p.clone()),
            FeatureGeometry::MultiPolygon(mp) => polys.extend(mp.polygons().iter().cloned()),
            _ => {}
        }
    }
    // i_overlay snaps each call's input to an integer grid sized to that call's bounds
    let merged = topoi_core::union(&polys, &[] as &[Polygon]);
    polygonal(merged.polygons().to_vec())
}

fn merge_lineal(parts: &[&FeatureGeometry]) -> Option<FeatureGeometry> {
    let mut pieces: Vec<Vec<Coord>> = Vec::new();
    for part in parts {
        match part {
            FeatureGeometry::LineString(l) => pieces.push(l.coords().to_vec()),
            FeatureGeometry::MultiLineString(mls) => {
                pieces.extend(mls.linestrings().iter().map(|l| l.coords().to_vec()))
            }
            _ => {}
        }
    }
    let stitched = stitch(pieces);
    match stitched.len() {
        0 => None,
        1 => Some(FeatureGeometry::LineString(LineString::new(
            stitched.into_iter().next().expect("one piece"),
        ))),
        _ => Some(FeatureGeometry::MultiLineString(MultiLineString::new(
            stitched.into_iter().map(LineString::new).collect(),
        ))),
    }
}

/// join pieces whose endpoints meet. adjacent tiles solve the same
/// Liang-Barsky ratio for a seam crossing, so the two seam vertices start
/// out identical, but re-clipping rebuilds a kept endpoint as start plus
/// (end - start) and that can land an ulp away, hence the ulp-scale match
fn stitch(pieces: Vec<Vec<Coord>>) -> Vec<Vec<Coord>> {
    let mut pieces = PiecesByEnd::new(pieces);
    let mut out: Vec<Vec<Coord>> = Vec::new();
    while let Some(piece) = pieces.take_first() {
        let (Some(mut first), Some(mut last)) = (piece.first().copied(), piece.last().copied())
        else {
            continue;
        };
        let mut joined = VecDeque::from([piece]);
        loop {
            if let Some(next) = pieces.take_with_end(PieceEnd::First, last) {
                last = next[next.len() - 1];
                joined.push_back(next);
            } else if let Some(previous) = pieces.take_with_end(PieceEnd::Last, first) {
                first = previous[0];
                joined.push_front(previous);
            // terrano can link a contour backwards through a cell whose value equals the level
            } else if let Some(mut next) = pieces.take_with_end(PieceEnd::Last, last) {
                next.reverse();
                last = next[next.len() - 1];
                joined.push_back(next);
            } else if let Some(mut previous) = pieces.take_with_end(PieceEnd::First, first) {
                previous.reverse();
                first = previous[0];
                joined.push_front(previous);
            } else {
                break;
            }
        }
        let mut joined = joined.into_iter();
        let mut line = joined.next().expect("the first piece");
        for piece in joined {
            line.extend_from_slice(&piece[1..]);
        }
        out.push(line);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum PieceEnd {
    First,
    Last,
}

struct PiecesByEnd {
    pieces: Vec<Option<Vec<Coord>>>,
    next: usize,
    by_square: HashMap<(PieceEnd, i64, i64), Vec<usize>>,
    square_side: f64,
}

impl PiecesByEnd {
    fn new(pieces: Vec<Vec<Coord>>) -> PiecesByEnd {
        let ends = || {
            pieces.iter().enumerate().flat_map(|(index, piece)| {
                let first = piece.first().map(|end| (PieceEnd::First, index, *end));
                let last = piece.last().map(|end| (PieceEnd::Last, index, *end));
                first.into_iter().chain(last)
            })
        };
        let largest = ends()
            .map(|(_, _, end)| end.x.abs().max(end.y.abs()))
            .fold(1.0, f64::max);
        let square_side = 4.0 * SAME_COORD_TOLERANCE * largest;
        let mut by_square: HashMap<(PieceEnd, i64, i64), Vec<usize>> = HashMap::new();
        for (which, index, end) in ends() {
            let square = (
                which,
                (end.x / square_side).floor() as i64,
                (end.y / square_side).floor() as i64,
            );
            by_square.entry(square).or_default().push(index);
        }
        PiecesByEnd {
            pieces: pieces.into_iter().map(Some).collect(),
            next: 0,
            by_square,
            square_side,
        }
    }

    fn take_first(&mut self) -> Option<Vec<Coord>> {
        while self.next < self.pieces.len() {
            self.next += 1;
            if let Some(piece) = self.pieces[self.next - 1].take() {
                return Some(piece);
            }
        }
        None
    }

    fn take_with_end(&mut self, which: PieceEnd, at: Coord) -> Option<Vec<Coord>> {
        let squares = |value: f64| {
            let square = |value: f64| (value / self.square_side).floor() as i64;
            // two ends that are the same can lie on both sides of a square's edge
            let tolerance = self.square_side / 4.0;
            square(value - tolerance)..=square(value + tolerance)
        };
        let meets = |index: usize| {
            self.pieces[index].as_ref().is_some_and(|piece| {
                let end = match which {
                    PieceEnd::First => piece[0],
                    PieceEnd::Last => piece[piece.len() - 1],
                };
                same_coord(end.x, at.x) && same_coord(end.y, at.y)
            })
        };
        let earliest = squares(at.x)
            .flat_map(|column| squares(at.y).map(move |row| (which, column, row)))
            .filter_map(|square| self.by_square.get(&square))
            .flatten()
            .copied()
            .filter(|index| meets(*index))
            .min()?;
        self.pieces[earliest].take()
    }
}

const SAME_COORD_TOLERANCE: f64 = 8.0 * f64::EPSILON;

fn same_coord(a: f64, b: f64) -> bool {
    (a - b).abs() <= SAME_COORD_TOLERANCE * a.abs().max(b.abs()).max(1.0)
}

/// tile membership gives each point to exactly one tile, so members concat
/// without dedupe
fn merge_puntal(parts: &[&FeatureGeometry]) -> Option<FeatureGeometry> {
    let mut points: Vec<Point> = Vec::new();
    for part in parts {
        match part {
            FeatureGeometry::Point(p) => points.push(*p),
            FeatureGeometry::MultiPoint(mp) => points.extend(mp.points()),
            _ => {}
        }
    }
    match points.len() {
        0 => None,
        1 => Some(FeatureGeometry::Point(points[0])),
        _ => Some(FeatureGeometry::MultiPoint(MultiPoint::new(points))),
    }
}

/// collection fragments merge classwise: every member of every fragment
/// joins the bucket for its geometry class, buckets keep first-seen order
fn merge_collection(parts: &[&FeatureGeometry]) -> Option<FeatureGeometry> {
    let mut buckets: Vec<(Class, Vec<&FeatureGeometry>)> = Vec::new();
    for part in parts {
        let members: &[FeatureGeometry] = match part {
            FeatureGeometry::GeometryCollection(m) => m,
            other => std::slice::from_ref(*other),
        };
        for m in members {
            let c = class(m);
            match buckets.iter_mut().find(|(bc, _)| *bc == c) {
                Some((_, bucket)) => bucket.push(m),
                None => buckets.push((c, vec![m])),
            }
        }
    }
    let merged: Vec<FeatureGeometry> = buckets
        .iter()
        .filter_map(|(_, bucket)| merge_class(bucket))
        .collect();
    (!merged.is_empty()).then_some(FeatureGeometry::GeometryCollection(merged))
}

pub(crate) struct ValidPixels {
    pub(crate) pixels: Vec<usize>,
    pub(crate) values_by_pixel: Vec<f64>,
}

struct CellWindow {
    columns: Range<usize>,
    rows: Range<usize>,
}

pub(crate) struct CellsWithin<'a> {
    cells: F64Cells<'a>,
    bands: &'a RasterBands,
    inside: CellWindow,
}

impl CellsWithin<'_> {
    pub(crate) fn width(&self) -> usize {
        self.bands.width()
    }

    pub(crate) fn height(&self) -> usize {
        self.bands.height()
    }

    pub(crate) fn value(&self, column: usize, row: usize) -> Option<f64> {
        let index = row * self.width() + column;
        // integer bands with no nodata value are 0 outside the extent
        let inside = self.inside.columns.contains(&column) && self.inside.rows.contains(&row);
        (inside && !self.bands.is_masked_at(index))
            .then(|| self.cells.value(index))
            .flatten()
    }

    fn are_the_whole_band(&self) -> bool {
        self.inside.columns.len() == self.width()
            && self.inside.rows.len() == self.height()
            && self.bands.mask().is_none()
    }
}

impl RasterChunk {
    fn cells_overlapping(&self, extent: &Bbox) -> CellWindow {
        let overlapping = |low: f64, high: f64, cells: usize| {
            // edges a rounding error past a cell edge do not reach the next cell
            const EDGE_TOLERANCE_CELLS: f64 = 1e-6;
            let first = (low / self.resolution + EDGE_TOLERANCE_CELLS)
                .floor()
                .max(0.0) as usize;
            let end = (high / self.resolution - EDGE_TOLERANCE_CELLS)
                .ceil()
                .max(0.0) as usize;
            first.min(cells)..end.min(cells).max(first.min(cells))
        };
        CellWindow {
            columns: overlapping(
                extent.min_x - self.bbox.min_x,
                extent.max_x - self.bbox.min_x,
                self.width(),
            ),
            rows: overlapping(
                self.bbox.max_y - extent.max_y,
                self.bbox.max_y - extent.min_y,
                self.height(),
            ),
        }
    }

    fn typed_band(&self, band: usize) -> Result<&TypedBand> {
        self.bands
            .band(band)
            .ok_or(Error::Kind("raster with a band"))
    }

    pub(crate) fn cells_within(
        &self,
        band: usize,
        extent: Option<Bbox>,
    ) -> Result<CellsWithin<'_>> {
        Ok(CellsWithin {
            cells: f64_cells(self.typed_band(band)?)?,
            bands: &self.bands,
            inside: match extent {
                Some(extent) => self.cells_overlapping(&extent),
                None => CellWindow {
                    columns: 0..self.width(),
                    rows: 0..self.height(),
                },
            },
        })
    }

    pub(crate) fn band_within(&self, band: usize, extent: Option<Bbox>) -> Result<Cow<'_, Raster>> {
        let cells = self.cells_within(band, extent)?;
        let typed_band = self.typed_band(band)?;
        if cells.are_the_whole_band() {
            return Ok(typed_band.to_raster()?);
        }
        let (width, height) = (self.width(), self.height());
        let values = (0..height)
            .flat_map(|row| (0..width).map(move |column| (column, row)))
            .map(|(column, row)| cells.value(column, row).unwrap_or(f64::NAN))
            .collect();
        Ok(Cow::Owned(Raster::from_vec(
            width,
            height,
            values,
            typed_band.cell_size(),
            f64::NAN,
        )?))
    }

    pub fn cropped_to_extent(&self, extent: Option<Bbox>) -> Cow<'_, RasterChunk> {
        let Some(extent) = extent else {
            return Cow::Borrowed(self);
        };
        let CellWindow { columns, rows } = self.cells_overlapping(&extent);
        if columns.len() == self.width() && rows.len() == self.height() {
            return Cow::Borrowed(self);
        }
        let x = |column: usize| self.bbox.min_x + column as f64 * self.resolution;
        let y = |row: usize| self.bbox.max_y - row as f64 * self.resolution;
        Cow::Owned(self.crop_to(&Bbox::new(
            x(columns.start),
            y(rows.end),
            x(columns.end),
            y(rows.start),
        )))
    }

    pub fn width(&self) -> usize {
        self.bands.width()
    }

    pub fn height(&self) -> usize {
        self.bands.height()
    }

    pub fn byte_size(&self) -> usize {
        self.bands.byte_size()
    }

    pub(crate) fn valid_pixels(&self) -> Result<ValidPixels> {
        let bands: Vec<_> = self
            .bands
            .bands()
            .iter()
            .map(f64_cells)
            .collect::<Result<_>>()?;
        let mut valid = ValidPixels {
            pixels: Vec::new(),
            values_by_pixel: Vec::new(),
        };
        for pixel in 0..self.width() * self.height() {
            if self.bands.is_masked_at(pixel) {
                continue;
            }
            let first_value = valid.values_by_pixel.len();
            valid
                .values_by_pixel
                .extend(bands.iter().map_while(|band| band.finite_value(pixel)));
            if valid.values_by_pixel.len() == first_value + bands.len() {
                valid.pixels.push(pixel);
            } else {
                valid.values_by_pixel.truncate(first_value);
            }
        }
        Ok(valid)
    }

    pub fn crop_to(&self, bbox: &Bbox) -> RasterChunk {
        let res = self.resolution;
        let col0 = ((bbox.min_x - self.bbox.min_x) / res).round().max(0.0) as usize;
        let row0 = ((self.bbox.max_y - bbox.max_y) / res).round().max(0.0) as usize;
        let cols = (bbox.width() / res).round() as usize;
        let rows = (bbox.height() / res).round() as usize;
        let cols = cols.min(self.width().saturating_sub(col0));
        let rows = rows.min(self.height().saturating_sub(row0));
        let width = self.width();
        let cropped = |band| {
            picked(band, cols, rows, res, |index| {
                Some((row0 + index / cols) * width + col0 + index % cols)
            })
        };
        let bands = self.bands.bands().iter().map(cropped).collect();
        let bands = match self.bands.mask() {
            Some(mask) => RasterBands::with_mask(bands, cropped(mask)),
            None => RasterBands::new(bands),
        };
        RasterChunk {
            bands: bands.expect("uniform crop"),
            bbox: Bbox {
                min_x: self.bbox.min_x + col0 as f64 * res,
                max_y: self.bbox.max_y - row0 as f64 * res,
                max_x: self.bbox.min_x + (col0 + cols) as f64 * res,
                min_y: self.bbox.max_y - (row0 + rows) as f64 * res,
            },
            resolution: res,
            crs: self.crs.clone(),
        }
    }
}

impl TensorChunk {
    pub fn width(&self) -> usize {
        (self.bbox.width() / self.resolution).round() as usize
    }

    pub fn height(&self) -> usize {
        (self.bbox.height() / self.resolution).round() as usize
    }

    pub fn byte_size(&self) -> usize {
        match &self.data {
            TensorData::System(values) => values.len() * size_of::<f32>(),
            #[cfg(feature = "wgpu")]
            TensorData::Wgpu { buffer, .. } => buffer.size() as usize,
            #[cfg(feature = "cuda")]
            TensorData::Cuda { values, .. } => values.num_bytes(),
        }
    }

    pub fn domain(&self) -> Domain {
        match &self.data {
            TensorData::System(_) => Domain::System,
            #[cfg(feature = "wgpu")]
            TensorData::Wgpu { .. } => Domain::Wgpu,
            #[cfg(feature = "cuda")]
            TensorData::Cuda { .. } => Domain::Cuda,
        }
    }

    pub fn system(&self) -> &[f32] {
        match &self.data {
            TensorData::System(values) => values,
            #[cfg(feature = "wgpu")]
            TensorData::Wgpu { .. } => {
                panic!("expected a system tensor, negotiation guarantees the domain")
            }
            #[cfg(feature = "cuda")]
            TensorData::Cuda { .. } => {
                panic!("expected a system tensor, negotiation guarantees the domain")
            }
        }
    }

    #[cfg(feature = "wgpu")]
    pub(crate) fn wgpu(&self) -> (&wgpu::Buffer, &Arc<GpuContext>) {
        match &self.data {
            TensorData::Wgpu { buffer, context } => (buffer, context),
            _ => panic!("expected a wgpu tensor, negotiation guarantees the domain"),
        }
    }

    #[cfg(feature = "cuda")]
    pub(crate) fn cuda(&self) -> (&cudarc::driver::CudaSlice<f32>, &Arc<CudaDevice>) {
        match &self.data {
            TensorData::Cuda { values, device } => (values, device),
            _ => panic!("expected a cuda tensor, negotiation guarantees the domain"),
        }
    }

    /// the row-major plane of one channel
    pub fn channel(&self, c: usize) -> &[f32] {
        let plane = self.width() * self.height();
        &self.system()[c * plane..(c + 1) * plane]
    }

    /// crop to a bbox that must lie on this chunk's pixel grid
    pub fn crop_to(&self, bbox: &Bbox) -> Result<TensorChunk> {
        let res = self.resolution;
        let (width, height) = (self.width(), self.height());
        let col0 = ((bbox.min_x - self.bbox.min_x) / res).round().max(0.0) as usize;
        let row0 = ((self.bbox.max_y - bbox.max_y) / res).round().max(0.0) as usize;
        let cols = ((bbox.width() / res).round() as usize).min(width.saturating_sub(col0));
        let rows = ((bbox.height() / res).round() as usize).min(height.saturating_sub(row0));
        let channels = self.channels as usize;
        #[cfg(any(feature = "wgpu", feature = "cuda"))]
        let copy = WindowCopy {
            source_cols: width,
            source_rows: height,
            destination_cols: cols,
            destination_rows: rows,
            channels,
            source_col0: col0,
            source_row0: row0,
            destination_col0: 0,
            destination_row0: 0,
            cols,
            rows,
        };
        let data = match &self.data {
            TensorData::System(values) => {
                let mut data = Vec::with_capacity(channels * cols * rows);
                for c in 0..channels {
                    let plane = c * width * height;
                    for r in 0..rows {
                        let src = plane + (row0 + r) * width + col0;
                        data.extend_from_slice(&values[src..src + cols]);
                    }
                }
                TensorData::System(data)
            }
            #[cfg(feature = "wgpu")]
            TensorData::Wgpu { buffer, context } => {
                let cropped = context.nan_buffer(channels * cols * rows)?;
                context.copy_window(buffer, &cropped, &copy)?;
                TensorData::Wgpu {
                    buffer: cropped,
                    context: context.clone(),
                }
            }
            #[cfg(feature = "cuda")]
            TensorData::Cuda { values, device } => {
                let mut cropped = device.filled_buffer(channels * cols * rows, f32::NAN)?;
                device.copy_window(values, &mut cropped, &copy)?;
                TensorData::Cuda {
                    values: Arc::new(cropped),
                    device: device.clone(),
                }
            }
        };
        Ok(TensorChunk {
            data,
            channels: self.channels,
            bbox: Bbox {
                min_x: self.bbox.min_x + col0 as f64 * res,
                max_y: self.bbox.max_y - row0 as f64 * res,
                max_x: self.bbox.min_x + (col0 + cols) as f64 * res,
                min_y: self.bbox.max_y - (row0 + rows) as f64 * res,
            },
            resolution: res,
            crs: self.crs.clone(),
        })
    }
}
