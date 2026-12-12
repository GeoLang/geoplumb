use std::collections::{BTreeMap, BTreeSet};

use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, Envelope, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

use super::curves::{curve_geometry, widen_for_arcs};
use super::table::{ByteCursor, GeometryField};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Position {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub m: f64,
}

impl Position {
    pub(super) fn xy(self) -> Coord {
        Coord::new(self.x, self.y)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Geometry {
    Point(Position),
    LineString(Vec<Position>),
    CircularString(Vec<Position>),
    CompoundCurve(Vec<Geometry>),
    Polygon(Vec<Vec<Position>>),
    CurvePolygon(Vec<Geometry>),
    Triangle(Vec<Position>),
    MultiPoint(Vec<Position>),
    MultiLineString(Vec<Vec<Position>>),
    MultiCurve(Vec<Geometry>),
    MultiPolygon(Vec<Vec<Vec<Position>>>),
    MultiSurface(Vec<Geometry>),
    Tin(Vec<Vec<Position>>),
    GeometryCollection(Vec<Geometry>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Shape {
    pub geometry: Geometry,
    pub has_z: bool,
    pub has_m: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ShapeEnvelope {
    pub min_x: f64,
    pub max_x: f64,
    pub min_y: f64,
    pub max_y: f64,
    pub min_z: f64,
    pub max_z: f64,
}

impl ShapeEnvelope {
    pub(super) fn of_points(points: &[Position]) -> Option<ShapeEnvelope> {
        // ogr's OGRSimpleCurve::getEnvelope starts at the first point and moves a bound only on a strict comparison
        let (first, rest) = points.split_first()?;
        let mut envelope = ShapeEnvelope {
            min_x: first.x,
            max_x: first.x,
            min_y: first.y,
            max_y: first.y,
            min_z: first.z,
            max_z: first.z,
        };
        for point in rest {
            if envelope.max_x < point.x {
                envelope.max_x = point.x;
            }
            if envelope.max_y < point.y {
                envelope.max_y = point.y;
            }
            if envelope.min_x > point.x {
                envelope.min_x = point.x;
            }
            if envelope.min_y > point.y {
                envelope.min_y = point.y;
            }
            if envelope.min_z > point.z {
                envelope.min_z = point.z;
            }
            if envelope.max_z < point.z {
                envelope.max_z = point.z;
            }
        }
        Some(envelope)
    }

    pub(super) fn merge(self, other: ShapeEnvelope) -> ShapeEnvelope {
        // ogr's OGREnvelope3D::Merge keeps the first value unless the second compares strictly beyond it
        let lesser = |a: f64, b: f64| if a < b { a } else { b };
        let greater = |a: f64, b: f64| if a > b { a } else { b };
        ShapeEnvelope {
            min_x: lesser(self.min_x, other.min_x),
            max_x: greater(self.max_x, other.max_x),
            min_y: lesser(self.min_y, other.min_y),
            max_y: greater(self.max_y, other.max_y),
            min_z: lesser(self.min_z, other.min_z),
            max_z: greater(self.max_z, other.max_z),
        }
    }
}

fn merged(envelopes: impl Iterator<Item = Option<ShapeEnvelope>>) -> Option<ShapeEnvelope> {
    // ogr's collections merge the envelopes of their members that are not empty
    envelopes.flatten().reduce(ShapeEnvelope::merge)
}

impl Geometry {
    fn envelope(&self) -> Option<ShapeEnvelope> {
        match self {
            // ogr's OGRPoint is empty when x or y is NaN
            Geometry::Point(point) if point.x.is_nan() || point.y.is_nan() => None,
            Geometry::Point(point) => ShapeEnvelope::of_points(std::slice::from_ref(point)),
            Geometry::LineString(points) | Geometry::Triangle(points) => {
                ShapeEnvelope::of_points(points)
            }
            Geometry::CircularString(points) => {
                let mut envelope = ShapeEnvelope::of_points(points)?;
                widen_for_arcs(points, &mut envelope);
                Some(envelope)
            }
            Geometry::MultiPoint(points) => merged(
                points
                    .iter()
                    .map(|point| Geometry::Point(*point).envelope()),
            ),
            Geometry::Polygon(rings) | Geometry::MultiLineString(rings) | Geometry::Tin(rings) => {
                merged(rings.iter().map(|ring| ShapeEnvelope::of_points(ring)))
            }
            Geometry::MultiPolygon(polygons) => merged(
                polygons
                    .iter()
                    .flatten()
                    .map(|ring| ShapeEnvelope::of_points(ring)),
            ),
            Geometry::CompoundCurve(members)
            | Geometry::CurvePolygon(members)
            | Geometry::MultiCurve(members)
            | Geometry::MultiSurface(members)
            | Geometry::GeometryCollection(members) => {
                merged(members.iter().map(Geometry::envelope))
            }
        }
    }

    fn iso_type_code(&self) -> u32 {
        match self {
            Geometry::Point(_) => 1,
            Geometry::LineString(_) => 2,
            Geometry::Polygon(_) => 3,
            Geometry::MultiPoint(_) => 4,
            Geometry::MultiLineString(_) => 5,
            Geometry::MultiPolygon(_) => 6,
            Geometry::GeometryCollection(_) => 7,
            Geometry::CircularString(_) => 8,
            Geometry::CompoundCurve(_) => 9,
            Geometry::CurvePolygon(_) => 10,
            Geometry::MultiCurve(_) => 11,
            Geometry::MultiSurface(_) => 12,
            Geometry::Tin(_) => 16,
            Geometry::Triangle(_) => 17,
        }
    }

    pub fn ogr_name(&self) -> &'static str {
        match self {
            Geometry::Point(_) => "Point",
            Geometry::LineString(_) => "Line String",
            Geometry::Polygon(_) => "Polygon",
            Geometry::MultiPoint(_) => "Multi Point",
            Geometry::MultiLineString(_) => "Multi Line String",
            Geometry::MultiPolygon(_) => "Multi Polygon",
            Geometry::GeometryCollection(_) => "Geometry Collection",
            Geometry::CircularString(_) => "Circular String",
            Geometry::CompoundCurve(_) => "Compound Curve",
            Geometry::CurvePolygon(_) => "Curve Polygon",
            Geometry::MultiCurve(_) => "Multi Curve",
            Geometry::MultiSurface(_) => "Multi Surface",
            Geometry::Tin(_) => "TIN",
            Geometry::Triangle(_) => "Triangle",
        }
    }

    fn positions_mut(&mut self, apply: &mut impl FnMut(&mut Position)) {
        let mut each = |positions: &mut Vec<Position>| positions.iter_mut().for_each(&mut *apply);
        match self {
            Geometry::Point(position) => apply(position),
            Geometry::LineString(positions)
            | Geometry::CircularString(positions)
            | Geometry::Triangle(positions)
            | Geometry::MultiPoint(positions) => each(positions),
            Geometry::Polygon(rings) | Geometry::MultiLineString(rings) | Geometry::Tin(rings) => {
                rings.iter_mut().for_each(each)
            }
            Geometry::MultiPolygon(polygons) => polygons.iter_mut().flatten().for_each(each),
            Geometry::CompoundCurve(members)
            | Geometry::CurvePolygon(members)
            | Geometry::MultiCurve(members)
            | Geometry::MultiSurface(members)
            | Geometry::GeometryCollection(members) => {
                for member in members {
                    member.positions_mut(apply);
                }
            }
        }
    }
}

pub(super) fn dimension_prefix(has_z: bool, has_m: bool) -> &'static str {
    // gdal's OGRGeometryTypeToName puts these before the type name
    match (has_z, has_m) {
        (false, false) => "",
        (true, false) => "3D ",
        (false, true) => "Measured ",
        (true, true) => "3D Measured ",
    }
}

impl Shape {
    pub fn ogr_name(&self) -> String {
        format!(
            "{}{}",
            dimension_prefix(self.has_z, self.has_m),
            self.geometry.ogr_name()
        )
    }

    pub fn envelope(&self) -> Option<ShapeEnvelope> {
        self.geometry.envelope()
    }

    pub fn map_positions(&mut self, mut apply: impl FnMut(&mut Position)) {
        self.geometry.positions_mut(&mut apply);
    }

    pub fn to_iso_wkb(&self) -> Vec<u8> {
        let mut out = Vec::new();
        self.write_wkb(&self.geometry, &mut out);
        out
    }

    fn type_header(&self, geometry: &Geometry, out: &mut Vec<u8>) {
        let dimensions = 1000 * u32::from(self.has_z) + 2000 * u32::from(self.has_m);
        out.push(1);
        out.extend((geometry.iso_type_code() + dimensions).to_le_bytes());
    }

    fn write_position(&self, position: Position, out: &mut Vec<u8>) {
        out.extend(position.x.to_le_bytes());
        out.extend(position.y.to_le_bytes());
        if self.has_z {
            out.extend(position.z.to_le_bytes());
        }
        if self.has_m {
            out.extend(position.m.to_le_bytes());
        }
    }

    fn write_positions(&self, positions: &[Position], out: &mut Vec<u8>) {
        out.extend((positions.len() as u32).to_le_bytes());
        for &position in positions {
            self.write_position(position, out);
        }
    }

    fn write_rings(&self, rings: &[Vec<Position>], out: &mut Vec<u8>) {
        out.extend((rings.len() as u32).to_le_bytes());
        for ring in rings {
            self.write_positions(ring, out);
        }
    }

    fn write_wkb(&self, geometry: &Geometry, out: &mut Vec<u8>) {
        self.type_header(geometry, out);
        match geometry {
            Geometry::Point(position) => self.write_position(*position, out),
            Geometry::LineString(positions) | Geometry::CircularString(positions) => {
                self.write_positions(positions, out)
            }
            Geometry::Polygon(rings) => self.write_rings(rings, out),
            Geometry::Triangle(ring) => self.write_rings(std::slice::from_ref(ring), out),
            Geometry::MultiPoint(positions) => {
                out.extend((positions.len() as u32).to_le_bytes());
                for &position in positions {
                    self.write_wkb(&Geometry::Point(position), out);
                }
            }
            Geometry::MultiLineString(lines) => {
                out.extend((lines.len() as u32).to_le_bytes());
                for line in lines {
                    self.type_header(&Geometry::LineString(Vec::new()), out);
                    self.write_positions(line, out);
                }
            }
            Geometry::MultiPolygon(polygons) => {
                out.extend((polygons.len() as u32).to_le_bytes());
                for rings in polygons {
                    self.type_header(&Geometry::Polygon(Vec::new()), out);
                    self.write_rings(rings, out);
                }
            }
            Geometry::Tin(triangles) => {
                out.extend((triangles.len() as u32).to_le_bytes());
                for ring in triangles {
                    self.type_header(&Geometry::Triangle(Vec::new()), out);
                    self.write_rings(std::slice::from_ref(ring), out);
                }
            }
            Geometry::CompoundCurve(members)
            | Geometry::CurvePolygon(members)
            | Geometry::MultiCurve(members)
            | Geometry::MultiSurface(members)
            | Geometry::GeometryCollection(members) => {
                out.extend((members.len() as u32).to_le_bytes());
                for member in members {
                    self.write_wkb(member, out);
                }
            }
        }
    }
}

// shapefile shape types, with the general types of esri's extended shape buffer at 50 to 54
const NULL_SHAPE: u64 = 0;
const POINT: u64 = 1;
const POINT_M: u64 = 21;
const POINT_ZM: u64 = 11;
const POINT_Z: u64 = 9;
const MULTIPOINT: u64 = 8;
const MULTIPOINT_M: u64 = 28;
const MULTIPOINT_ZM: u64 = 18;
const MULTIPOINT_Z: u64 = 20;
const POLYLINE: u64 = 3;
const POLYLINE_M: u64 = 23;
const POLYLINE_ZM: u64 = 13;
const POLYLINE_Z: u64 = 10;
const POLYGON: u64 = 5;
const POLYGON_M: u64 = 25;
const POLYGON_ZM: u64 = 15;
const POLYGON_Z: u64 = 19;
const MULTIPATCH_M: u64 = 31;
const MULTIPATCH: u64 = 32;
const GENERAL_POLYLINE: u64 = 50;
const GENERAL_POLYGON: u64 = 51;
const GENERAL_POINT: u64 = 52;
const GENERAL_MULTIPATCH: u64 = 54;
const Z_FLAG: u64 = 0x8000_0000;
const M_FLAG: u64 = 0x4000_0000;
const CURVE_FLAG: u64 = 0x2000_0000;

pub(super) struct ShapeReader<'a> {
    pub(super) cursor: ByteCursor<'a>,
    pub(super) grid: &'a GeometryField,
}

fn sanitize_scale(scale: f64) -> f64 {
    // gdal's SanitizeScale turns a zero scale into the smallest positive double
    if scale == 0.0 {
        f64::MIN_POSITIVE
    } else {
        scale
    }
}

impl ShapeReader<'_> {
    pub(super) fn varuint32(&mut self) -> Result<usize, String> {
        let value = self.cursor.varuint()?;
        u32::try_from(value)
            .map(|value| value as usize)
            .map_err(|_| format!("{value} does not fit the 32 bits a shape count has"))
    }

    pub(super) fn xy(
        &mut self,
        count: usize,
        dx: &mut i64,
        dy: &mut i64,
    ) -> Result<Vec<Position>, String> {
        let mut positions = Vec::with_capacity(count.min(self.cursor.remaining()));
        for _ in 0..count {
            *dx = dx.wrapping_add(self.cursor.varint()?);
            *dy = dy.wrapping_add(self.cursor.varint()?);
            positions.push(Position {
                x: *dx as f64 / self.grid.xy_scale + self.grid.x_origin,
                y: *dy as f64 / self.grid.xy_scale + self.grid.y_origin,
                z: 0.0,
                m: 0.0,
            });
        }
        Ok(positions)
    }

    pub(super) fn z(&mut self, positions: &mut [Position], dz: &mut i64) -> Result<(), String> {
        let scale = sanitize_scale(self.grid.z_scale);
        for position in positions {
            *dz = dz.wrapping_add(self.cursor.varint()?);
            position.z = *dz as f64 / scale + self.grid.z_origin;
        }
        Ok(())
    }

    pub(super) fn m(&mut self, positions: &mut [Position], dm: &mut i64) -> Result<(), String> {
        let scale = sanitize_scale(self.grid.m_scale);
        for position in positions {
            *dm = dm.wrapping_add(self.cursor.varint()?);
            position.m = *dm as f64 / scale + self.grid.m_origin;
        }
        Ok(())
    }

    fn part_sizes(&mut self, multipatch: bool, curved: bool) -> Result<PartSizes, String> {
        // gdal's ReadPartDefs
        let point_count = self.varuint32()?;
        if point_count == 0 {
            return Ok(PartSizes::default());
        }
        if multipatch {
            self.cursor.varuint()?;
        }
        let part_count = self.varuint32()?;
        let curve_count = match curved {
            true => self.varuint32()?,
            false => 0,
        };
        if part_count == 0 {
            return Ok(PartSizes {
                point_count,
                sizes: Vec::new(),
                curve_count,
            });
        }
        for _ in 0..4 {
            self.cursor.varuint()?;
        }
        let mut sizes = Vec::with_capacity(part_count.min(self.cursor.remaining()));
        for _ in 1..part_count {
            sizes.push(self.varuint32()?);
        }
        let listed: usize = sizes.iter().sum();
        let last = point_count
            .checked_sub(listed)
            .ok_or_else(|| format!("its parts list {listed} points of {point_count}"))?;
        sizes.push(last);
        if sizes.contains(&0) {
            return Err("a part of the shape has no points".into());
        }
        Ok(PartSizes {
            point_count,
            sizes,
            curve_count,
        })
    }
}

#[derive(Default)]
struct PartSizes {
    point_count: usize,
    sizes: Vec<usize>,
    curve_count: usize,
}

fn split_parts(positions: Vec<Position>, sizes: &[usize]) -> Vec<Vec<Position>> {
    let mut positions = positions.into_iter();
    sizes
        .iter()
        .map(|&size| positions.by_ref().take(size).collect())
        .collect()
}

pub(super) fn decode(shape: &[u8], grid: &GeometryField) -> Result<Option<Shape>, String> {
    let mut reader = ShapeReader {
        cursor: ByteCursor::new(shape, 0),
        grid,
    };
    let shape_type = reader.cursor.varuint()?;
    let mut has_z = shape_type & Z_FLAG != 0;
    let mut has_m = shape_type & M_FLAG != 0;
    let base_type = shape_type & 0xff;
    match base_type {
        NULL_SHAPE => Ok(None),
        POINT | POINT_M | POINT_ZM | POINT_Z | GENERAL_POINT => {
            has_z |= matches!(base_type, POINT_ZM | POINT_Z);
            has_m |= matches!(shape_type, POINT_M | POINT_ZM);
            let mut coordinate = |origin: f64, scale: f64| -> Result<f64, String> {
                // filegdb writes an absent ordinate as 0, which gdal reads as NaN
                Ok(match reader.cursor.varuint()? {
                    0 => f64::NAN,
                    stored => (stored - 1) as f64 / scale + origin,
                })
            };
            let x = coordinate(grid.x_origin, grid.xy_scale)?;
            let y = coordinate(grid.y_origin, grid.xy_scale)?;
            let z = match has_z {
                true => coordinate(grid.z_origin, sanitize_scale(grid.z_scale))?,
                false => 0.0,
            };
            let m = match has_m {
                true => coordinate(grid.m_origin, sanitize_scale(grid.m_scale))?,
                false => 0.0,
            };
            Ok(Some(Shape {
                geometry: Geometry::Point(Position { x, y, z, m }),
                has_z,
                has_m,
            }))
        }
        MULTIPOINT | MULTIPOINT_M | MULTIPOINT_ZM | MULTIPOINT_Z => {
            has_z |= matches!(base_type, MULTIPOINT_ZM | MULTIPOINT_Z);
            has_m |= matches!(shape_type, MULTIPOINT_M | MULTIPOINT_ZM);
            let point_count = reader.varuint32()?;
            if point_count == 0 {
                return Ok(Some(Shape {
                    geometry: Geometry::MultiPoint(Vec::new()),
                    has_z,
                    has_m,
                }));
            }
            for _ in 0..4 {
                reader.cursor.varuint()?;
            }
            let (mut dx, mut dy) = (0, 0);
            let mut positions = reader.xy(point_count, &mut dx, &mut dy)?;
            if has_z {
                reader.z(&mut positions, &mut 0)?;
            }
            // gdal reads an m array only when as many bytes as points remain, since filegdb marks absent m with one byte
            has_m &= reader.cursor.remaining() >= point_count;
            if has_m {
                reader.m(&mut positions, &mut 0)?;
            }
            Ok(Some(Shape {
                geometry: Geometry::MultiPoint(positions),
                has_z,
                has_m,
            }))
        }
        POLYLINE | POLYLINE_M | POLYLINE_ZM | POLYLINE_Z | GENERAL_POLYLINE => {
            has_z |= matches!(base_type, POLYLINE_ZM | POLYLINE_Z);
            has_m |= matches!(shape_type, POLYLINE_M | POLYLINE_ZM);
            path_shape(&mut reader, shape_type, has_z, has_m, PathKind::Line).map(Some)
        }
        POLYGON | POLYGON_M | POLYGON_ZM | POLYGON_Z | GENERAL_POLYGON => {
            has_z |= matches!(base_type, POLYGON_ZM | POLYGON_Z);
            has_m |= matches!(shape_type, POLYGON_M | POLYGON_ZM);
            path_shape(&mut reader, shape_type, has_z, has_m, PathKind::Polygon).map(Some)
        }
        MULTIPATCH_M | MULTIPATCH | GENERAL_MULTIPATCH => {
            has_z |= base_type != GENERAL_MULTIPATCH;
            multipatch(&mut reader, has_z).map(Some)
        }
        _ => Err(format!("shape type {shape_type} is not known")),
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum PathKind {
    Line,
    Polygon,
}

fn path_shape(
    reader: &mut ShapeReader,
    shape_type: u64,
    has_z: bool,
    has_m: bool,
    kind: PathKind,
) -> Result<Shape, String> {
    let parts = reader.part_sizes(false, shape_type & CURVE_FLAG != 0)?;
    let empty = |geometry| Shape {
        geometry,
        has_z,
        has_m,
    };
    if parts.point_count == 0 || parts.sizes.is_empty() {
        return Ok(empty(match kind {
            PathKind::Line => Geometry::MultiLineString(Vec::new()),
            PathKind::Polygon => Geometry::MultiPolygon(Vec::new()),
        }));
    }
    let (mut dx, mut dy) = (0, 0);
    let mut positions = reader.xy(parts.point_count, &mut dx, &mut dy)?;
    if has_z {
        reader.z(&mut positions, &mut 0)?;
    }
    if parts.curve_count > 0 {
        // gdal's CreateCurveGeometry reads one byte of 66 as the mark of absent m values
        let mut curved_m = has_m;
        if has_m && reader.cursor.bytes.get(reader.cursor.at) == Some(&66) {
            reader.cursor.u8()?;
            curved_m = false;
        } else if has_m {
            reader.m(&mut positions, &mut 0)?;
        }
        let at = reader.cursor.at;
        // gdal reads the shape without its curves when the curve segments do not parse
        if let Ok(geometry) =
            curve_geometry(reader, kind, &positions, &parts.sizes, parts.curve_count)
        {
            return Ok(Shape {
                geometry,
                has_z,
                has_m: curved_m,
            });
        }
        reader.cursor.at = at;
        return Ok(linear_shape(
            kind,
            split_parts(positions, &parts.sizes),
            has_z,
            curved_m,
        ));
    }
    let mut parts_with_m = has_m;
    if has_m {
        let mut dm = 0;
        let mut start = 0;
        for &size in &parts.sizes {
            // gdal drops m from every part when the bytes left cannot hold one part's m values
            if reader.cursor.remaining() < size {
                parts_with_m = false;
                break;
            }
            reader.m(&mut positions[start..start + size], &mut dm)?;
            start += size;
        }
    }
    Ok(linear_shape(
        kind,
        split_parts(positions, &parts.sizes),
        has_z,
        parts_with_m,
    ))
}

fn linear_shape(kind: PathKind, parts: Vec<Vec<Position>>, has_z: bool, has_m: bool) -> Shape {
    // gdal's OpenFileGDB driver returns every line as a multilinestring and every polygon as a multipolygon
    let geometry = match kind {
        PathKind::Line => Geometry::MultiLineString(parts),
        PathKind::Polygon => Geometry::MultiPolygon(organize_polygons(parts)),
    };
    Shape {
        geometry,
        has_z,
        has_m,
    }
}

const TRIANGLE_STRIP: usize = 0;
const TRIANGLE_FAN: usize = 1;
const OUTER_RING: usize = 2;
const INNER_RING: usize = 3;
const FIRST_RING: usize = 4;
const RING: usize = 5;
const TRIANGLES: usize = 6;

fn multipatch(reader: &mut ShapeReader, has_z: bool) -> Result<Shape, String> {
    // gdal's OGRCreateFromMultiPatch makes every multipatch 3d, with z 0 when the shape has none
    let parts = reader.part_sizes(true, false)?;
    if parts.point_count == 0 || parts.sizes.is_empty() {
        return Ok(Shape {
            geometry: Geometry::MultiPolygon(Vec::new()),
            has_z: true,
            has_m: false,
        });
    }
    let mut part_types = Vec::with_capacity(parts.sizes.len());
    for _ in &parts.sizes {
        part_types.push(reader.varuint32()?);
    }
    let (mut dx, mut dy) = (0, 0);
    let mut positions = reader.xy(parts.point_count, &mut dx, &mut dy)?;
    if has_z {
        reader.z(&mut positions, &mut 0)?;
    }
    let parts: Vec<(usize, Vec<Position>)> = part_types
        .into_iter()
        .zip(split_parts(positions, &parts.sizes))
        .collect();
    let geometry = match tin_of_triangle_rings(&parts) {
        Some(triangles) => Geometry::Tin(triangles),
        None => multipatch_parts(parts),
    };
    Ok(Shape {
        geometry,
        has_z: true,
        has_m: false,
    })
}

type Edge = [u64; 6];

fn edge(first: Position, second: Position) -> Edge {
    // gdal's RegisterEdge orders an edge's two ends by x, then y, then z
    let key = |p: Position| (p.x, p.y, p.z);
    let (low, high) = match key(first).partial_cmp(&key(second)) {
        Some(std::cmp::Ordering::Greater) => (second, first),
        _ => (first, second),
    };
    // adding zero turns -0.0 into 0.0, which gdal's map of doubles treats as equal
    [low.x, low.y, low.z, high.x, high.y, high.z].map(|value| (value + 0.0).to_bits())
}

fn tin_of_triangle_rings(parts: &[(usize, Vec<Position>)]) -> Option<Vec<Vec<Position>>> {
    // gdal's OGRCreateFromMultiPatch reads closed outer rings of three corners, sharing edges, as one tin
    if parts.len() < 2 {
        return None;
    }
    let mut owners: BTreeMap<Edge, (usize, Option<usize>)> = BTreeMap::new();
    let mut duplicated = BTreeSet::new();
    for (index, (part_type, ring)) in parts.iter().enumerate() {
        let corners_known = ring.len() == 4
            && ring[..3]
                .iter()
                .all(|p| !p.x.is_nan() && !p.y.is_nan() && !p.z.is_nan());
        let closed = ring.len() == 4
            && (ring[0].x, ring[0].y, ring[0].z) == (ring[3].x, ring[3].y, ring[3].z);
        if *part_type != OUTER_RING || !corners_known || !closed {
            return None;
        }
        let repeats_previous = index > 0 && {
            let previous = &parts[index - 1].1;
            (0..3).all(|corner| {
                let (a, b) = (ring[corner], previous[corner]);
                (a.x, a.y, a.z) == (b.x, b.y, b.z)
            })
        };
        if repeats_previous {
            duplicated.insert(index);
            continue;
        }
        for corner in 0..3 {
            match owners.entry(edge(ring[corner], ring[corner + 1])) {
                std::collections::btree_map::Entry::Vacant(slot) => {
                    slot.insert((index, None));
                }
                std::collections::btree_map::Entry::Occupied(mut slot) => {
                    let pair = slot.get_mut();
                    if pair.1.is_some() {
                        return None;
                    }
                    pair.1 = Some(index);
                }
            }
        }
    }
    let mut visited = BTreeSet::new();
    let mut to_visit = BTreeSet::from([0]);
    while let Some(index) = to_visit.pop_first() {
        visited.insert(index);
        let ring = &parts[index].1;
        for corner in 0..3 {
            let (first, second) = owners[&edge(ring[corner], ring[corner + 1])];
            let other = match first == index {
                true => second,
                false => Some(first),
            };
            if let Some(other) = other.filter(|other| !visited.contains(other)) {
                to_visit.insert(other);
            }
        }
    }
    if visited.len() != parts.len() - duplicated.len() {
        return None;
    }
    Some(
        parts
            .iter()
            .enumerate()
            .filter(|(index, _)| !duplicated.contains(index))
            .map(|(_, (_, ring))| triangle(ring[0], ring[1], ring[2]))
            .collect(),
    )
}

fn triangle(a: Position, b: Position, c: Position) -> Vec<Position> {
    vec![a, b, c, a]
}

fn close_ring(mut ring: Vec<Position>) -> Vec<Position> {
    // gdal's OGRLinearRing::closeRings compares x, y and z
    if let (Some(&first), Some(&last)) = (ring.first(), ring.last())
        && (first.x, first.y, first.z) != (last.x, last.y, last.z)
    {
        ring.push(first);
    }
    ring
}

fn multipatch_parts(parts: Vec<(usize, Vec<Position>)>) -> Geometry {
    // gdal's OGRCreateFromMultiPatchPart, the polygons gathered into one multipolygon added last
    let mut collection = Vec::new();
    let mut polygons: Option<Vec<Vec<Vec<Position>>>> = None;
    let mut last_polygon: Option<Vec<Vec<Position>>> = None;
    for (part_type, points) in parts {
        let flush = |polygons: &mut Option<Vec<Vec<Vec<Position>>>>,
                     last_polygon: &mut Option<Vec<Vec<Position>>>| {
            if let (Some(polygons), Some(polygon)) = (polygons.as_mut(), last_polygon.take()) {
                polygons.push(polygon);
            }
        };
        match part_type & 0xf {
            TRIANGLE_STRIP | TRIANGLE_FAN | TRIANGLES => {
                flush(&mut polygons, &mut last_polygon);
                let corners: Vec<[usize; 3]> = match part_type & 0xf {
                    TRIANGLE_STRIP => (0..points.len().saturating_sub(2))
                        .map(|i| [i, i + 1, i + 2])
                        .collect(),
                    TRIANGLE_FAN => (0..points.len().saturating_sub(2))
                        .map(|i| [0, i + 1, i + 2])
                        .collect(),
                    _ => (0..points.len().saturating_sub(2))
                        .step_by(3)
                        .map(|i| [i, i + 1, i + 2])
                        .collect(),
                };
                collection.push(Geometry::Tin(
                    corners
                        .into_iter()
                        .map(|[a, b, c]| triangle(points[a], points[b], points[c]))
                        .collect(),
                ));
            }
            OUTER_RING | INNER_RING | FIRST_RING | RING => {
                let starts_polygon = matches!(part_type & 0xf, OUTER_RING | FIRST_RING);
                let polygons = polygons.get_or_insert_with(Vec::new);
                if starts_polygon && let Some(polygon) = last_polygon.take() {
                    polygons.push(polygon);
                }
                last_polygon
                    .get_or_insert_with(Vec::new)
                    .push(close_ring(points));
            }
            // gdal skips a part type it does not know
            _ => {}
        }
    }
    if let (Some(polygons), Some(polygon)) = (polygons.as_mut(), last_polygon) {
        polygons.push(polygon);
    }
    if let Some(polygons) = polygons {
        collection.push(Geometry::MultiPolygon(polygons));
    }
    match collection.len() {
        1 => collection.pop().expect("the collection holds one geometry"),
        _ => Geometry::GeometryCollection(collection),
    }
}

pub(super) fn feature_geometry(shape: Shape) -> Result<Option<FeatureGeometry>, String> {
    let xy = |positions: Vec<Position>| positions.into_iter().map(Position::xy).collect();
    Ok(Some(match shape.geometry {
        Geometry::Point(position) if position.x.is_nan() || position.y.is_nan() => return Ok(None),
        Geometry::Point(position) => FeatureGeometry::Point(Point(position.xy())),
        Geometry::MultiPoint(positions) if positions.is_empty() => return Ok(None),
        Geometry::MultiPoint(positions) => FeatureGeometry::MultiPoint(MultiPoint::new(
            positions.into_iter().map(|p| Point(p.xy())).collect(),
        )),
        Geometry::MultiLineString(lines) if lines.is_empty() => return Ok(None),
        Geometry::MultiLineString(lines) => FeatureGeometry::MultiLineString(MultiLineString::new(
            lines.into_iter().map(|l| LineString::new(xy(l))).collect(),
        )),
        Geometry::MultiPolygon(polygons) if polygons.is_empty() => return Ok(None),
        Geometry::MultiPolygon(polygons) => FeatureGeometry::MultiPolygon(MultiPolygon::new(
            polygons
                .into_iter()
                .map(|rings| {
                    let mut rings = rings.into_iter().map(|ring| Ring::new(xy(ring)));
                    let exterior = rings
                        .next()
                        .expect("organize_polygons gives each polygon a ring");
                    Polygon::new(exterior, rings.collect())
                })
                .collect(),
        )),
        other => {
            return Err(format!(
                "a {} has no 2d feature form",
                other.ogr_name().to_lowercase()
            ));
        }
    }))
}

fn point_in_ring(ring: &[Coord], point: Coord) -> bool {
    // gdal's OGRLinearRing::isPointInRing, a crossing count that leaves points on the boundary undecided
    if ring.len() < 4 {
        return false;
    }
    let mut crossings = 0;
    for pair in ring.windows(2) {
        let (x1, y1) = (pair[1].x - point.x, pair[1].y - point.y);
        let (x2, y2) = (pair[0].x - point.x, pair[0].y - point.y);
        if ((y1 > 0.0) && (y2 <= 0.0)) || ((y2 > 0.0) && (y1 <= 0.0)) {
            let intersection = (x1 * y2 - x2 * y1) / (y2 - y1);
            if intersection > 0.0 {
                crossings += 1;
            }
        }
    }
    crossings % 2 == 1
}

fn point_on_ring_boundary(ring: &[Coord], point: Coord) -> bool {
    // gdal's OGRLinearRing::isPointOnRingBoundary, an exact collinearity test
    if ring.len() < 4 {
        return false;
    }
    ring.windows(2).any(|pair| {
        let (dx1, dy1) = (point.x - pair[1].x, point.y - pair[1].y);
        let (dx2, dy2) = (point.x - pair[0].x, point.y - pair[0].y);
        if dx1 * dy2 - dx2 * dy1 != 0.0 || (dx1 == dx2 && dy1 == dy2) {
            return false;
        }
        let (dx_segment, dy_segment) = (pair[1].x - pair[0].x, pair[1].y - pair[0].y);
        let along = dx2 * dx_segment + dy2 * dy_segment;
        along >= 0.0 && along <= dx_segment * dx_segment + dy_segment * dy_segment
    })
}

fn inside_at_first_probe_off_boundary(
    outer: &[Coord],
    mut probes: impl Iterator<Item = Coord>,
) -> Option<bool> {
    probes
        .find(|&probe| !point_on_ring_boundary(outer, probe))
        .map(|probe| point_in_ring(outer, probe))
}

fn ring_inside(inner: &[Coord], outer: &[Coord]) -> bool {
    // gdal's organizePolygons tries the next vertex, then segment middles, while a probe lies on the outer ring
    if !point_on_ring_boundary(outer, inner[0]) {
        return point_in_ring(outer, inner[0]);
    }
    let vertices = inner
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .map(|pair| pair[1]);
    if let Some(inside) = inside_at_first_probe_off_boundary(outer, vertices) {
        return inside;
    }
    let middles = inner
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .map(|pair| Coord::new((pair[0].x + pair[1].x) / 2.0, (pair[0].y + pair[1].y) / 2.0));
    // gdal's organizePolygons leaves a ring whose every probe lies on the other ring outside it
    inner.len() > 2 && inside_at_first_probe_off_boundary(outer, middles) == Some(true)
}

fn envelope_contains(outer: &Envelope, inner: &Envelope) -> bool {
    outer.min_x <= inner.min_x
        && outer.min_y <= inner.min_y
        && outer.max_x >= inner.max_x
        && outer.max_y >= inner.max_y
}

pub(super) struct NestingRing {
    pub(super) coords: Vec<Coord>,
    pub(super) envelope: Envelope,
    pub(super) area: f64,
}

pub(super) fn polygon_nesting(rings: &[NestingRing]) -> Vec<(usize, Vec<usize>)> {
    // gdal's organizePolygons nests rings by containment, since some files wind exterior rings counterclockwise
    let mut by_area: Vec<usize> = (0..rings.len()).collect();
    by_area.sort_by(|&a, &b| rings[b].area.total_cmp(&rings[a].area));
    // gdal's organizePolygons tries the rings at least as large from the smallest up, equal areas in the first order
    let mut ascending = by_area.clone();
    ascending.sort_by(|&a, &b| rings[a].area.total_cmp(&rings[b].area));
    let mut enclosing: Vec<Option<usize>> = vec![None; rings.len()];
    let mut top_level = vec![true; rings.len()];
    for &ring in by_area.iter().skip(1) {
        let start = ascending.partition_point(|&other| rings[other].area < rings[ring].area);
        let container = ascending[start..].iter().copied().find(|&larger| {
            larger != ring
                && envelope_contains(&rings[larger].envelope, &rings[ring].envelope)
                && ring_inside(&rings[ring].coords, &rings[larger].coords)
        });
        // gdal's organizePolygons makes a ring inside a hole an island of its own
        if let Some(larger) = container.filter(|&larger| top_level[larger]) {
            top_level[ring] = false;
            enclosing[ring] = Some(larger);
        }
    }
    let mut holes: Vec<Vec<usize>> = vec![Vec::new(); rings.len()];
    let mut exteriors = Vec::new();
    for (ring, outer) in enclosing.into_iter().enumerate() {
        match outer {
            Some(outer) => holes[outer].push(ring),
            None => exteriors.push(ring),
        }
    }
    exteriors
        .into_iter()
        .map(|ring| (ring, std::mem::take(&mut holes[ring])))
        .collect()
}

fn organize_polygons(rings: Vec<Vec<Position>>) -> Vec<Vec<Vec<Position>>> {
    let nesting_rings: Vec<NestingRing> = rings
        .iter()
        .map(|ring| {
            let coords: Vec<Coord> = ring.iter().map(|p| p.xy()).collect();
            NestingRing {
                envelope: Envelope::from_coords(&coords).expect("shape parts hold points"),
                area: Ring::new(coords.clone()).area(),
                coords,
            }
        })
        .collect();
    let nesting = polygon_nesting(&nesting_rings);
    let mut rings: Vec<Option<Vec<Position>>> = rings.into_iter().map(Some).collect();
    let mut take = |ring: usize| rings[ring].take().expect("each ring is placed once");
    nesting
        .into_iter()
        .map(|(exterior, holes)| {
            std::iter::once(take(exterior))
                .chain(holes.into_iter().map(&mut take))
                .collect()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn position(x: f64, y: f64, z: f64) -> Position {
        Position { x, y, z, m: 0.0 }
    }

    #[test]
    fn an_arc_widens_the_envelope_past_its_three_points() {
        // the arc runs counterclockwise around the origin at radius 5, through the rightmost and topmost points of the circle
        let arc = Geometry::CircularString(vec![
            position(4.0, -3.0, 1.0),
            position(3.0, 4.0, 5.0),
            position(-3.0, 4.0, 2.0),
        ]);
        let shape = Shape {
            geometry: Geometry::MultiCurve(vec![arc]),
            has_z: true,
            has_m: false,
        };
        // ogr's GetEnvelope3D of CIRCULARSTRING Z (4 -3 1,3 4 5,-3 4 2)
        let expected = ShapeEnvelope {
            min_x: -3.0,
            max_x: 5.0,
            min_y: -3.0,
            max_y: 5.0,
            min_z: 1.0,
            max_z: 5.0,
        };
        assert_eq!(shape.envelope(), Some(expected));
    }

    #[test]
    fn an_empty_geometry_has_no_envelope() {
        let shape = Shape {
            geometry: Geometry::MultiSurface(vec![Geometry::CurvePolygon(Vec::new())]),
            has_z: false,
            has_m: false,
        };
        assert_eq!(shape.envelope(), None);
    }
}
