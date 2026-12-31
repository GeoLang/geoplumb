use std::f64::consts::{FRAC_PI_2, FRAC_PI_4, PI, TAU};
use std::ops::Range;

use topoi_core::{Coord, Envelope, Ring};

use super::Error;
use super::organize_polygons::{NestingRing, polygon_nesting};
use super::shape::{Geometry, PathKind, Position, Shape, ShapeEnvelope, ShapeReader};
use super::table::ByteCursor;

const SEGMENT_ARC: usize = 1;
const SEGMENT_BEZIER: usize = 4;
const SEGMENT_ELLIPSE: usize = 5;
const ARC_EMPTY: u32 = 0x1;
const ARC_COUNTERCLOCKWISE: u32 = 0x8;
const ARC_LINE: u32 = 0x20;
const ARC_POINT: u32 = 0x40;
const ARC_DEFINED_INTERIOR_POINT: u32 = 0x80;
const ELLIPSE_CENTER_TO: u32 = 0x200;
const ELLIPSE_CENTER_FROM: u32 = 0x400;
const ELLIPSE_MINOR: u32 = 0x1000;
const ELLIPSE_COMPLETE: u32 = 0x2000;
// gdal's OGRGeometryFactory::GetDefaultArcStepSize when OGR_ARC_STEPSIZE is not set
const ARC_STEP_DEGREES: f64 = 4.0;

struct Ellipse {
    center: Coord,
    rotation_degrees: f64,
    semi_major: f64,
    minor_to_major_ratio: f64,
    minor: bool,
    complete: bool,
}

enum Segment {
    ArcThroughPoint(Coord),
    ArcAroundCenter {
        center: Coord,
        counterclockwise: bool,
    },
    Bezier {
        first_control: Coord,
        second_control: Coord,
    },
    Ellipse(Ellipse),
}

struct CurveSegment {
    start: usize,
    segment: Segment,
}

fn decode_segment(kind: usize, bytes: &[u8]) -> Result<Option<Segment>, String> {
    let mut cursor = ByteCursor::new(bytes, 0);
    let mut coord = || -> Result<Coord, String> { Ok(Coord::new(cursor.f64()?, cursor.f64()?)) };
    match kind {
        SEGMENT_ARC => {
            let point = coord()?;
            let bits = cursor.u32()?;
            // gdal's OGRCreateFromShapeBin skips arcs flagged empty, line or point unless they carry an interior point
            if bits & ARC_DEFINED_INTERIOR_POINT != 0 && bits & ARC_LINE == 0 {
                return Ok(Some(Segment::ArcThroughPoint(point)));
            }
            if bits & (ARC_EMPTY | ARC_LINE | ARC_POINT) != 0 {
                return Ok(None);
            }
            Ok(Some(Segment::ArcAroundCenter {
                center: point,
                counterclockwise: bits & ARC_COUNTERCLOCKWISE != 0,
            }))
        }
        SEGMENT_BEZIER => Ok(Some(Segment::Bezier {
            first_control: coord()?,
            second_control: coord()?,
        })),
        _ => {
            let center = coord()?;
            let rotation = cursor.f64()?;
            let semi_major = cursor.f64()?;
            let minor_to_major_ratio = cursor.f64()?;
            let bits = cursor.u32()?;
            // gdal's OGRCreateFromShapeBin skips ellipses given by their ends rather than their center
            if bits & (ELLIPSE_CENTER_TO | ELLIPSE_CENTER_FROM) != 0 {
                return Ok(None);
            }
            Ok(Some(Segment::Ellipse(Ellipse {
                center,
                rotation_degrees: rotation / PI * 180.0,
                semi_major,
                minor_to_major_ratio,
                minor: bits & ELLIPSE_MINOR != 0,
                complete: bits & ELLIPSE_COMPLETE != 0,
            })))
        }
    }
}

fn read_segments(
    reader: &mut ShapeReader,
    point_count: usize,
    curve_count: usize,
) -> Result<Vec<CurveSegment>, String> {
    let mut descriptors = Vec::with_capacity(curve_count.min(reader.cursor.remaining()));
    for _ in 0..curve_count {
        let start = reader.varuint32()?;
        let kind = reader.varuint32()?;
        let size = match kind {
            SEGMENT_ARC => 20,
            SEGMENT_BEZIER => 32,
            SEGMENT_ELLIPSE => 44,
            _ => return Err(format!("curve segment kind {kind} is not known")),
        };
        descriptors.push((start, kind, reader.cursor.take(size)?));
    }
    let mut segments: Vec<CurveSegment> = Vec::with_capacity(descriptors.len());
    for (start, kind, bytes) in descriptors {
        // gdal's OGRCreateFromShapeBin keeps the segments before the first one out of order or past the points
        let out_of_order = segments.last().is_some_and(|last| start <= last.start);
        if start >= point_count || out_of_order {
            break;
        }
        if let Some(segment) = decode_segment(kind, bytes)? {
            segments.push(CurveSegment { start, segment });
        }
    }
    Ok(segments)
}

struct ArcCircle {
    center_x: f64,
    center_y: f64,
    radius: f64,
    start_angle: f64,
    middle_angle: f64,
    end_angle: f64,
}

fn arc_circle(start: Coord, middle: Coord, end: Coord) -> Option<ArcCircle> {
    // gdal's OGRGeometryFactory::GetCurveParameters
    let (x0, y0, x1, y1, x2, y2) = (start.x, start.y, middle.x, middle.y, end.x, end.y);
    if [x0, y0, x1, y1, x2, y2].iter().any(|value| value.is_nan()) {
        return None;
    }
    if x0 == x2 && y0 == y2 {
        if x0 == x1 && y0 == y1 {
            return None;
        }
        let (center_x, center_y) = ((x0 + x1) / 2.0, (y0 + y1) / 2.0);
        let start_angle = (y0 - center_y).atan2(x0 - center_x);
        return Some(ArcCircle {
            center_x,
            center_y,
            radius: ((x0 - center_x) * (x0 - center_x) + (y0 - center_y) * (y0 - center_y)).sqrt(),
            start_angle,
            middle_angle: start_angle + PI,
            end_angle: start_angle + TAU,
        });
    }
    let scale = [x1 - x0, y1 - y0, x2 - x1, y2 - y1]
        .iter()
        .fold(0.0_f64, |scale, delta| scale.max(delta.abs()));
    let inverse_scale = 1.0 / scale;
    let (dx01, dy01) = ((x1 - x0) * inverse_scale, (y1 - y0) * inverse_scale);
    let (dx12, dy12) = ((x2 - x1) * inverse_scale, (y2 - y1) * inverse_scale);
    let determinant = dx01 * dy12 - dx12 * dy01;
    if determinant.abs() < 1.0e-8 || determinant.is_nan() {
        return None;
    }
    let first_chord = dx01 * ((x0 + x1) * inverse_scale) + dy01 * ((y0 + y1) * inverse_scale);
    let second_chord = dx12 * ((x1 + x2) * inverse_scale) + dy12 * ((y1 + y2) * inverse_scale);
    let center_x = 0.5 * scale * (first_chord * dy12 - second_chord * dy01) / determinant;
    let center_y = 0.5 * scale * (-first_chord * dx12 + second_chord * dx01) / determinant;
    let angle =
        |x: f64, y: f64| ((y - center_y) * inverse_scale).atan2((x - center_x) * inverse_scale);
    let start_angle = angle(x0, y0);
    let mut middle_angle = angle(x1, y1);
    let mut end_angle = angle(x2, y2);
    if determinant < 0.0 {
        if middle_angle > start_angle {
            middle_angle -= TAU;
        }
        if end_angle > middle_angle {
            end_angle -= TAU;
        }
    } else {
        if middle_angle < start_angle {
            middle_angle += TAU;
        }
        if end_angle < middle_angle {
            end_angle += TAU;
        }
    }
    Some(ArcCircle {
        center_x,
        center_y,
        radius: ((x0 - center_x) * (x0 - center_x) + (y0 - center_y) * (y0 - center_y)).sqrt(),
        start_angle,
        middle_angle,
        end_angle,
    })
}

pub(super) fn widen_for_arcs(points: &[Position], envelope: &mut ShapeEnvelope) {
    // ogr's OGRCircularString::IsValidFast leaves the envelope of a circular string with an even point count alone
    if points.len() < 3 || points.len().is_multiple_of(2) {
        return;
    }
    for arc in points.windows(3).step_by(2) {
        let Some(circle) = arc_circle(arc[0].xy(), arc[1].xy(), arc[2].xy()) else {
            continue;
        };
        if circle.start_angle.is_nan() || circle.end_angle.is_nan() {
            continue;
        }
        let start_quadrant = (circle.start_angle / FRAC_PI_2).floor() as i64;
        let end_quadrant = (circle.end_angle / FRAC_PI_2).floor() as i64;
        let first = start_quadrant.min(end_quadrant);
        let last = start_quadrant.max(end_quadrant);
        let right = circle.center_x + circle.radius;
        let top = circle.center_y + circle.radius;
        let left = circle.center_x - circle.radius;
        let bottom = circle.center_y - circle.radius;
        for quadrant in first + 1..=last {
            match quadrant.rem_euclid(4) {
                0 if envelope.max_x < right => envelope.max_x = right,
                1 if envelope.max_y < top => envelope.max_y = top,
                2 if left < envelope.min_x => envelope.min_x = left,
                // ogr's ExtendEnvelopeWithCircular compares the bottom of the circle with max y, not min y
                3 if bottom < envelope.max_y => envelope.min_y = bottom,
                3 => envelope.min_y = envelope.max_y,
                _ => {}
            }
        }
    }
}

fn hide_in_low_bits(value: u16, point: &mut Coord) {
    // gdal's OGRGF_SetHiddenValue overwrites the lowest byte of x and of y
    let with_low_byte = |number: f64, byte: u16| {
        f64::from_bits((number.to_bits() & !0xff) | u64::from(byte & 0xff))
    };
    point.x = with_low_byte(point.x, value);
    point.y = with_low_byte(point.y, value >> 8);
}

fn is_stroked_from_its_end(start: Coord, end: Coord) -> bool {
    // gdal's OGRGeometryFactory::curveToLineString strokes from the end with the larger x, then y, so both directions give the same points
    start.x < end.x || (start.x == end.x && start.y < end.y)
}

fn points_between_arc_ends(circle: &ArcCircle, segment_count: u32) -> Vec<Coord> {
    let step = (circle.end_angle - circle.start_angle) / f64::from(segment_count);
    let mut angle = circle.start_angle;
    (1..segment_count)
        .map(|_| {
            angle += step;
            Coord::new(
                circle.center_x + circle.radius * angle.cos(),
                circle.center_y + circle.radius * angle.sin(),
            )
        })
        .collect()
}

fn stroke_arc(start: Coord, middle: Coord, end: Coord) -> Vec<Coord> {
    if is_stroked_from_its_end(start, end) {
        let mut line = stroke_arc(end, middle, start);
        line.reverse();
        return line;
    }
    let Some(circle) = arc_circle(start, middle, end) else {
        return vec![start, middle, end];
    };
    let mut line = vec![start];
    // gdal's OGRGeometryFactoryStrokeArc in its stealth mode, which takes at least seven steps and an odd count
    let span = circle.end_angle - circle.start_angle;
    let step_count = (span / (ARC_STEP_DEGREES / 180.0 * PI)).abs() + 0.5;
    if step_count < f64::from(i32::MAX) {
        let step_count = match step_count as u32 {
            count if count < 7 => 7,
            count => 7 + 2 * (count - 7).div_ceil(2),
        };
        line.extend(points_between_arc_ends(&circle, step_count));
    }
    if line.len() > 6 {
        // gdal's curveToLineString hides the middle point's angle in the low bits of the stroked points
        let ratio = (circle.middle_angle - circle.start_angle) / span;
        let mut alpha_ratio = 0.5 + 4_294_967_294.0 * ratio;
        if alpha_ratio < 0.0 {
            alpha_ratio = -alpha_ratio;
        } else if alpha_ratio >= f64::from(u32::MAX) || alpha_ratio.is_nan() {
            alpha_ratio = f64::from(u32::MAX);
        }
        let alpha_ratio = alpha_ratio as u32;
        let (low, high) = ((alpha_ratio & 0xffff) as u16, (alpha_ratio >> 16) as u16);
        let count = line.len();
        for index in (1..count - 1).step_by(2) {
            let (first, second) = match index {
                1 => (low, high),
                _ if index == count - 2 => (high, low),
                _ => (0xffff, 0xffff),
            };
            hide_in_low_bits(first, &mut line[index]);
            hide_in_low_bits(second, &mut line[index + 1]);
        }
    }
    line.push(end);
    line
}

fn joined<T>(pieces: impl Iterator<Item = Vec<T>>) -> Vec<T> {
    // ogr's OGRCompoundCurve drops the first point of every curve after the first when it lists or strokes its points
    let mut joined = Vec::new();
    for (index, piece) in pieces.enumerate() {
        joined.extend(piece.into_iter().skip(usize::from(index > 0)));
    }
    joined
}

// a circle of radius 20,000 km needs this many segments to stay within 1 cm
const MAX_ARC_SEGMENTS: f64 = 100_000.0;

fn segments_within_offset(circle: &ArcCircle, max_offset: f64) -> Result<u32, String> {
    // a chord over the angle a lies at most radius * (1 - cos(a / 2)) from its arc
    let widest_step = 4.0 * (max_offset / (2.0 * circle.radius)).sqrt().min(1.0).asin();
    let span = (circle.end_angle - circle.start_angle).abs();
    // a ring of one arc and its chord needs a point between the arc's ends to have an area
    let count = (span / widest_step.min(FRAC_PI_4)).ceil().max(2.0);
    if count > MAX_ARC_SEGMENTS {
        return Err(format!(
            "an arc of radius {} needs {count} segments to stay within {max_offset}",
            circle.radius
        ));
    }
    Ok(count as u32)
}

fn straighten_arc(
    start: Position,
    middle: Position,
    end: Position,
    segment_count: &impl Fn(&ArcCircle) -> Result<u32, String>,
) -> Result<Vec<Position>, String> {
    if is_stroked_from_its_end(start.xy(), end.xy()) {
        let mut line = straighten_arc(end, middle, start, segment_count)?;
        line.reverse();
        return Ok(line);
    }
    let points = match arc_circle(start.xy(), middle.xy(), end.xy()) {
        Some(circle) => points_between_arc_ends(&circle, segment_count(&circle)?),
        None => vec![middle.xy()],
    };
    let drawn_segments = (points.len() + 1) as f64;
    // filegdb stores no z or m for the middle of an arc
    let between = |from: f64, to: f64, index: usize| {
        from + (to - from) * ((index + 1) as f64 / drawn_segments)
    };
    let mut line = vec![start];
    line.extend(points.iter().enumerate().map(|(index, point)| Position {
        x: point.x,
        y: point.y,
        z: between(start.z, end.z, index),
        m: between(start.m, end.m, index),
    }));
    line.push(end);
    Ok(line)
}

fn straight_path(
    curve: &Geometry,
    segment_count: &impl Fn(&ArcCircle) -> Result<u32, String>,
) -> Result<Vec<Position>, String> {
    match curve {
        Geometry::LineString(points) => Ok(points.clone()),
        Geometry::CircularString(points) if points.is_empty() => Ok(Vec::new()),
        Geometry::CircularString(points) if points.len() < 3 || points.len() % 2 == 0 => {
            Err(format!("a circular string has {} points", points.len()))
        }
        Geometry::CircularString(points) => Ok(joined(
            points
                .windows(3)
                .step_by(2)
                .map(|arc| straighten_arc(arc[0], arc[1], arc[2], segment_count))
                .collect::<Result<Vec<_>, _>>()?
                .into_iter(),
        )),
        Geometry::CompoundCurve(members) => {
            Ok(joined(straight_paths(members, segment_count)?.into_iter()))
        }
        other => Err(format!("a {} is not a curve", other.ogr_name())),
    }
}

fn straight_paths(
    curves: &[Geometry],
    segment_count: &impl Fn(&ArcCircle) -> Result<u32, String>,
) -> Result<Vec<Vec<Position>>, String> {
    curves
        .iter()
        .map(|curve| straight_path(curve, segment_count))
        .collect()
}

fn straightened(
    geometry: &Geometry,
    segment_count: &impl Fn(&ArcCircle) -> Result<u32, String>,
) -> Result<Option<Geometry>, String> {
    Ok(Some(match geometry {
        Geometry::CircularString(_) | Geometry::CompoundCurve(_) => {
            Geometry::LineString(straight_path(geometry, segment_count)?)
        }
        Geometry::CurvePolygon(rings) => Geometry::Polygon(straight_paths(rings, segment_count)?),
        Geometry::MultiCurve(curves) => {
            Geometry::MultiLineString(straight_paths(curves, segment_count)?)
        }
        Geometry::MultiSurface(surfaces) => Geometry::MultiPolygon(
            surfaces
                .iter()
                .map(|surface| match surface {
                    Geometry::Polygon(rings) => Ok(rings.clone()),
                    Geometry::CurvePolygon(rings) => straight_paths(rings, segment_count),
                    other => Err(format!("a {} is not a surface", other.ogr_name())),
                })
                .collect::<Result<_, _>>()?,
        ),
        Geometry::GeometryCollection(members) => {
            let straight = members
                .iter()
                .map(|member| straightened(member, segment_count))
                .collect::<Result<Vec<_>, _>>()?;
            if straight.iter().all(Option::is_none) {
                return Ok(None);
            }
            Geometry::GeometryCollection(
                straight
                    .into_iter()
                    .zip(members)
                    .map(|(straight, member)| straight.unwrap_or_else(|| member.clone()))
                    .collect(),
            )
        }
        Geometry::Point(_)
        | Geometry::LineString(_)
        | Geometry::Polygon(_)
        | Geometry::Triangle(_)
        | Geometry::MultiPoint(_)
        | Geometry::MultiLineString(_)
        | Geometry::MultiPolygon(_)
        | Geometry::Tin(_) => return Ok(None),
    }))
}

fn segments_of_default_step(circle: &ArcCircle) -> Result<u32, String> {
    let span = (circle.end_angle - circle.start_angle).abs().to_degrees();
    Ok((span / ARC_STEP_DEGREES).ceil().max(2.0) as u32)
}

impl Shape {
    fn with_straight_arcs(
        &self,
        segment_count: &impl Fn(&ArcCircle) -> Result<u32, String>,
    ) -> Result<Option<Shape>, Error> {
        let geometry = straightened(&self.geometry, segment_count).map_err(Error)?;
        Ok(geometry.map(|geometry| Shape { geometry, ..*self }))
    }

    pub fn straightened(&self, max_offset: f64) -> Result<Option<Shape>, Error> {
        if !(max_offset > 0.0 && max_offset.is_finite()) {
            return Err(Error(format!(
                "{max_offset} is not a distance arcs can be kept within"
            )));
        }
        self.with_straight_arcs(&|circle| segments_within_offset(circle, max_offset))
    }

    pub fn straightened_by_default_step(&self) -> Result<Option<Shape>, Error> {
        self.with_straight_arcs(&segments_of_default_step)
    }
}

fn circular_segments_area(points: &[Position]) -> f64 {
    // gdal's OGRCircularString::get_AreaOfCurveSegments
    points
        .windows(3)
        .step_by(2)
        .filter_map(|arc| arc_circle(arc[0].xy(), arc[1].xy(), arc[2].xy()))
        .map(|circle| {
            let first = circle.middle_angle - circle.start_angle;
            let second = circle.end_angle - circle.middle_angle;
            0.5 * circle.radius
                * circle.radius
                * (first - first.sin() + second - second.sin()).abs()
        })
        .sum()
}

fn is_convex(points: &[Coord]) -> bool {
    // ogr's OGRCurve::IsConvex accepts only right turns between consecutive points
    points.windows(3).all(|turn| {
        let (p1, p2, p3) = (turn[0], turn[1], turn[2]);
        (p2.x - p1.x) * (p3.y - p2.y) - (p2.y - p1.y) * (p3.x - p2.x) <= 0.0
    })
}

struct Member {
    points: Vec<Position>,
    circular: bool,
}

impl Member {
    fn xy(&self) -> Vec<Coord> {
        self.points.iter().map(|point| point.xy()).collect()
    }

    fn stroked(&self) -> Vec<Coord> {
        match self.circular {
            true => joined(
                self.points
                    .windows(3)
                    .step_by(2)
                    .map(|arc| stroke_arc(arc[0].xy(), arc[1].xy(), arc[2].xy())),
            ),
            false => self.xy(),
        }
    }

    fn envelope(&self) -> Option<ShapeEnvelope> {
        let mut envelope = ShapeEnvelope::of_points(&self.points)?;
        if self.circular {
            widen_for_arcs(&self.points, &mut envelope);
        }
        Some(envelope)
    }

    fn geometry(self) -> Geometry {
        match self.circular {
            true => Geometry::CircularString(self.points),
            false => Geometry::LineString(self.points),
        }
    }
}

enum PartCurve {
    Line(Vec<Position>),
    Compound(Vec<Member>),
}

impl PartCurve {
    fn geometry(self) -> Geometry {
        match self {
            PartCurve::Line(points) => Geometry::LineString(points),
            PartCurve::Compound(members) => {
                Geometry::CompoundCurve(members.into_iter().map(Member::geometry).collect())
            }
        }
    }

    fn closed(&self) -> bool {
        // ogr's OGRCurve::get_IsClosed compares x, y and z
        let (first, last) = match self {
            PartCurve::Line(points) => (points.first(), points.last()),
            PartCurve::Compound(members) => (
                members.first().and_then(|member| member.points.first()),
                members.last().and_then(|member| member.points.last()),
            ),
        };
        match (first, last) {
            (Some(first), Some(last)) => (first.x, first.y, first.z) == (last.x, last.y, last.z),
            _ => false,
        }
    }

    fn point_count(&self) -> usize {
        // ogr's OGRCompoundCurve::getNumPoints counts each point two members share once
        match self {
            PartCurve::Line(points) => points.len(),
            PartCurve::Compound(members) => {
                members
                    .iter()
                    .map(|member| member.points.len())
                    .sum::<usize>()
                    - members.len().saturating_sub(1)
            }
        }
    }

    fn stroked(&self) -> Vec<Coord> {
        match self {
            PartCurve::Line(points) => points.iter().map(|point| point.xy()).collect(),
            PartCurve::Compound(members) => joined(members.iter().map(Member::stroked)),
        }
    }

    fn envelope(&self) -> Option<ShapeEnvelope> {
        match self {
            PartCurve::Line(points) => ShapeEnvelope::of_points(points),
            PartCurve::Compound(members) => members
                .iter()
                .filter_map(Member::envelope)
                .reduce(ShapeEnvelope::merge),
        }
    }

    fn area(&self, stroked: &[Coord]) -> f64 {
        let PartCurve::Compound(members) = self else {
            return Ring::new(stroked.to_vec()).area();
        };
        // ogr's OGRCompoundCurve::get_Area adds the circular segments to a convex ring's vertices and strokes any other ring
        let vertices = joined(members.iter().map(Member::xy));
        if !is_convex(&vertices) {
            return Ring::new(stroked.to_vec()).area();
        }
        let segments: f64 = members
            .iter()
            .filter(|member| member.circular)
            .map(|member| circular_segments_area(&member.points))
            .sum();
        Ring::new(vertices).area() + segments
    }
}

fn add_member(members: &mut Vec<Member>, mut member: Member) -> Result<(), String> {
    // ogr's OGRCompoundCurve::addCurveDirectly takes a curve whose start, or else end, lies within a relative 1e-14 of the previous end, and copies that end onto it
    let Some(&previous_end) = members.last().and_then(|previous| previous.points.last()) else {
        members.push(member);
        return Ok(());
    };
    let apart = |a: f64, b: f64| (a - b).abs() > 1e-14 * b.abs();
    let touches = |point: &Position| {
        !(apart(previous_end.x, point.x)
            || apart(previous_end.y, point.y)
            || apart(previous_end.z, point.z))
    };
    if !touches(&member.points[0]) {
        if !member.points.last().is_some_and(touches) {
            return Err("the curves of a part do not join".into());
        }
        member.points.reverse();
    }
    member.points[0] = previous_end;
    members.push(member);
    Ok(())
}

fn full_circle(first: Position, opposite: Coord, last: Position) -> Vec<Position> {
    // gdal's OGRShapeCreateCompoundCurve writes a circle as five points, since some programs reject three point circles
    let (center_x, center_y) = ((first.x + opposite.x) / 2.0, (first.y + opposite.y) / 2.0);
    let at = |x: f64, y: f64| Position {
        x,
        y,
        z: first.z,
        m: 0.0,
    };
    vec![
        first,
        at(
            center_x - (opposite.y - center_y),
            center_y + (first.x - center_x),
        ),
        at(opposite.x, opposite.y),
        at(
            center_x + (opposite.y - center_y),
            center_y - (first.x - center_x),
        ),
        last,
    ]
}

fn arc_around_center(
    first: Position,
    last: Position,
    center: Coord,
    counterclockwise: bool,
) -> Position {
    // gdal's OGRShapeCreateCompoundCurve takes the radius from the end point, and a rounded end point gives two polygons that share an arc different middles
    if is_stroked_from_its_end(first.xy(), last.xy()) {
        return Position {
            z: first.z,
            ..arc_around_center(last, first, center, !counterclockwise)
        };
    }
    let start_angle = (first.y - center.y).atan2(first.x - center.x);
    let (dx, dy) = (last.x - center.x, last.y - center.y);
    let mut end_angle = dy.atan2(dx);
    let radius = (dx * dx + dy * dy).sqrt();
    if counterclockwise && start_angle >= end_angle {
        end_angle += TAU;
    }
    if !counterclockwise && start_angle <= end_angle {
        end_angle -= TAU;
    }
    let middle_angle = (start_angle + end_angle) / 2.0;
    Position {
        x: center.x + radius * middle_angle.cos(),
        y: center.y + radius * middle_angle.sin(),
        z: first.z,
        m: 0.0,
    }
}

fn bezier_step_count(
    start: Coord,
    first_control: Coord,
    second_control: Coord,
    end: Coord,
) -> usize {
    let (x0, y0, x1, y1) = (start.x, start.y, first_control.x, first_control.y);
    let (x2, y2, x3, y3) = (second_control.x, second_control.y, end.x, end.y);
    let mut start_angle = (y1 - y0).atan2(x1 - x0);
    let mut end_angle = (y3 - y2).atan2(x3 - x2);
    if start_angle + PI < end_angle {
        start_angle += TAU;
    } else if end_angle + PI < start_angle {
        end_angle += TAU;
    }
    let step = ARC_STEP_DEGREES / 180.0 * PI;
    let start_tangent = (x1 - x0) * (x1 - x0) + (y1 - y0) * (y1 - y0);
    let end_tangent = (x3 - x2) * (x3 - x2) + (y3 - y2) * (y3 - y2);
    let length = (x3 - x0) * (x3 - x0) + (y3 - y0) * (y3 - y0);
    if length < 1e-9 {
        return 1;
    }
    // gdal's OGRShapeCreateCompoundCurve takes more steps for a larger turn and for longer tangents
    let turn = ((end_angle - start_angle).abs() / step).max(2.0);
    let stretch = (5.0 * (start_tangent + end_tangent) / length).max(1.0);
    (turn * stretch).ceil().min(1000.0) as usize
}

fn bezier(
    first: Position,
    first_control: Coord,
    second_control: Coord,
    last: Position,
) -> Vec<Position> {
    let steps = bezier_step_count(first.xy(), first_control, second_control, last.xy());
    let mut points = Vec::with_capacity(steps + 1);
    points.push(first);
    for index in 1..steps {
        let t = index as f64 / steps as f64;
        let at = |p0: f64, p1: f64, p2: f64, p3: f64| {
            (1.0 - t) * (1.0 - t) * (1.0 - t) * p0
                + 3.0 * (1.0 - t) * (1.0 - t) * t * p1
                + 3.0 * (1.0 - t) * t * t * p2
                + t * t * t * p3
        };
        points.push(Position {
            x: at(first.x, first_control.x, second_control.x, last.x),
            y: at(first.y, first_control.y, second_control.y, last.y),
            z: 0.0,
            m: 0.0,
        });
    }
    points.push(last);
    points
}

fn angle_on_ellipse(
    point: Position,
    ellipse: &Ellipse,
    rotation_degrees: f64,
    semi_minor: f64,
) -> f64 {
    // gdal's GetAngleOnEllipse
    if ellipse.semi_major == 0.0 || semi_minor == 0.0 {
        return 0.0;
    }
    let rotation = rotation_degrees * PI / 180.0;
    let (dx, dy) = (point.x - ellipse.center.x, point.y - ellipse.center.y);
    let cosine = (rotation.cos() * dx - rotation.sin() * dy) / ellipse.semi_major;
    let sine = (rotation.sin() * dx + rotation.cos() * dy) / semi_minor;
    let angle = sine.atan2(cosine) / PI * 180.0;
    match angle < -180.0 {
        true => angle + 360.0,
        false => angle,
    }
}

fn ellipse_arc(first: Position, ellipse: &Ellipse, last: Position) -> Vec<Position> {
    let semi_minor = ellipse.semi_major * ellipse.minor_to_major_ratio;
    // gdal's OGRShapeCreateCompoundCurve flips the rotation and angles, since approximateArcAngles turns clockwise
    let rotation_degrees = -ellipse.rotation_degrees;
    let from = -angle_on_ellipse(first, ellipse, rotation_degrees, semi_minor);
    let mut to = -angle_on_ellipse(last, ellipse, rotation_degrees, semi_minor);
    if ellipse.complete {
        to = from + 360.0;
    } else if ellipse.minor && to > from + 180.0 {
        to -= 360.0;
    } else if ellipse.minor && to < from - 180.0 {
        to += 360.0;
    } else if !ellipse.minor && to > from && to < from + 180.0 {
        to -= 360.0;
    } else if !ellipse.minor && to < from && to > from - 180.0 {
        to += 360.0;
    }
    // gdal's OGRGeometryFactory::approximateArcAngles
    let full_circle = (to - from).abs() == 360.0;
    let (from, to) = (-from, -to);
    let vertex_count = 2.max(((to - from).abs() / ARC_STEP_DEGREES).ceil() as i32 + 1);
    let slice = (to - from) / f64::from(vertex_count - 1);
    let computed_count = vertex_count - i32::from(full_circle);
    let rotation = rotation_degrees * PI / 180.0;
    let mut points: Vec<Position> = (0..computed_count)
        .map(|index| {
            let angle = (from + f64::from(index) * slice) * PI / 180.0;
            let along_major = angle.cos() * ellipse.semi_major;
            let along_minor = angle.sin() * semi_minor;
            Position {
                x: ellipse.center.x + along_major * rotation.cos() + along_minor * rotation.sin(),
                y: ellipse.center.y - along_major * rotation.sin() + along_minor * rotation.cos(),
                z: first.z,
                m: 0.0,
            }
        })
        .collect();
    if full_circle {
        points.push(points[0]);
    }
    let end = points.len() - 1;
    points[0] = first;
    points[end] = last;
    points
}

fn part_curve(
    positions: &[Position],
    part: Range<usize>,
    segments: &[CurveSegment],
    next_segment: &mut usize,
) -> Result<PartCurve, String> {
    // gdal's OGRShapeCreateCompoundCurve ignores a curve that fails to join for some segment kinds and fails the shape for others
    let linear = |points: &[Position]| Member {
        points: points.to_vec(),
        circular: false,
    };
    let circular = |points: Vec<Position>| Member {
        points,
        circular: true,
    };
    let mut members = Vec::new();
    let mut has_circular_arcs = false;
    let mut last_point = part.start;
    while let Some(CurveSegment { start, segment }) = segments.get(*next_segment) {
        let start = *start;
        if start >= part.end {
            break;
        }
        *next_segment += 1;
        if start < part.start {
            continue;
        }
        if start > last_point {
            let _ = add_member(&mut members, linear(&positions[last_point..=start]));
        }
        let end = start + 1;
        last_point = end;
        if end >= part.end {
            continue;
        }
        let (first, last) = (positions[start], positions[end]);
        match segment {
            Segment::ArcThroughPoint(interior) if (first.x, first.y) == (last.x, last.y) => {
                if (first.x, first.y) != (interior.x, interior.y) {
                    has_circular_arcs = true;
                    let _ = add_member(&mut members, circular(full_circle(first, *interior, last)));
                }
            }
            Segment::ArcThroughPoint(interior) => {
                has_circular_arcs = true;
                let interior = Position {
                    x: interior.x,
                    y: interior.y,
                    z: first.z,
                    m: 0.0,
                };
                add_member(&mut members, circular(vec![first, interior, last]))?;
            }
            Segment::ArcAroundCenter {
                center,
                counterclockwise,
            } => {
                has_circular_arcs = true;
                let interior = arc_around_center(first, last, *center, *counterclockwise);
                let _ = add_member(&mut members, circular(vec![first, interior, last]));
            }
            Segment::Bezier {
                first_control,
                second_control,
            } => {
                let points = bezier(first, *first_control, *second_control, last);
                add_member(&mut members, linear(&points))?;
            }
            Segment::Ellipse(ellipse) => {
                let _ = add_member(&mut members, linear(&ellipse_arc(first, ellipse, last)));
            }
        }
    }
    if last_point + 1 < part.end {
        add_member(&mut members, linear(&positions[last_point..part.end]))?;
    }
    if !has_circular_arcs {
        // ogr's OGR_G_ForceTo makes a compound curve without circular arcs one line
        let points = joined(members.into_iter().map(|member| member.points));
        return Ok(PartCurve::Line(points));
    }
    Ok(PartCurve::Compound(members))
}

fn curve_polygons(rings: Vec<PartCurve>) -> Geometry {
    // TODO: gdal 3.13's organizePolygons also splits a self-touching line ring of a curve polygon
    // gdal's organizePolygons drops a ring whose stroked form is not closed
    let rings: Vec<PartCurve> = rings.into_iter().filter(PartCurve::closed).collect();
    if rings.is_empty() {
        return Geometry::MultiPolygon(Vec::new());
    }
    let nesting_rings: Vec<NestingRing> = rings
        .iter()
        .map(|ring| {
            let coords = ring.stroked();
            let envelope = ring.envelope().expect("closed rings hold points");
            NestingRing {
                area: ring.area(&coords),
                envelope: Some(Envelope::new(
                    envelope.min_x,
                    envelope.min_y,
                    envelope.max_x,
                    envelope.max_y,
                )),
                point_count: ring.point_count(),
                coords,
            }
        })
        .collect();
    let nesting = polygon_nesting(&nesting_rings);
    let mut rings: Vec<Option<PartCurve>> = rings.into_iter().map(Some).collect();
    let mut take = |ring: usize| {
        rings[ring]
            .take()
            .expect("each ring is placed once")
            .geometry()
    };
    Geometry::MultiSurface(
        nesting
            .into_iter()
            .map(|(exterior, holes)| {
                Geometry::CurvePolygon(
                    std::iter::once(take(exterior))
                        .chain(holes.into_iter().map(&mut take))
                        .collect(),
                )
            })
            .collect(),
    )
}

pub(super) fn curve_geometry(
    reader: &mut ShapeReader,
    kind: PathKind,
    positions: &[Position],
    part_sizes: &[usize],
    curve_count: usize,
) -> Result<Geometry, String> {
    // gdal's OGRCreateFromShapeBin refuses shapes of more than 50 million points or 10 million parts
    if positions.len() > 50_000_000 || part_sizes.len() > 10_000_000 {
        return Err(format!(
            "{} points in {} parts are more than gdal reads",
            positions.len(),
            part_sizes.len()
        ));
    }
    let segments = read_segments(reader, positions.len(), curve_count)?;
    // gdal's OGRCreateFromShapeBin reads a shape whose curve segments it all skipped as a linear shape
    if segments.is_empty() {
        return Err("the shape has no curve segment gdal reads".into());
    }
    let mut next_segment = 0;
    let mut part_start = 0;
    let mut parts = Vec::with_capacity(part_sizes.len());
    for &size in part_sizes {
        let part = part_start..part_start + size;
        parts.push(part_curve(positions, part, &segments, &mut next_segment)?);
        part_start += size;
    }
    let single = parts.len() == 1;
    match kind {
        // gdal's OpenFileGDB layer wraps a single line in a multilinestring and a single compound curve in a multicurve
        PathKind::Line => Ok(match parts.pop() {
            Some(PartCurve::Line(points)) if single => Geometry::MultiLineString(vec![points]),
            last => Geometry::MultiCurve(
                parts
                    .into_iter()
                    .chain(last)
                    .map(PartCurve::geometry)
                    .collect(),
            ),
        }),
        PathKind::Polygon => {
            // ogr's OGRCurvePolygon::checkRing rejects a line ring of fewer than four points
            let short_line =
                |part: &PartCurve| matches!(part, PartCurve::Line(points) if points.len() < 4);
            if parts.iter().any(short_line) {
                return Err("a ring of the shape has fewer than four points".into());
            }
            if !single {
                return Ok(curve_polygons(parts));
            }
            // gdal's OpenFileGDB layer wraps a single curve polygon in a multisurface
            let ring = parts.pop().expect("the shape has one part").geometry();
            Ok(Geometry::MultiSurface(vec![Geometry::CurvePolygon(vec![
                ring,
            ])]))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::f64::consts::FRAC_1_SQRT_2;

    use super::super::shape::decode;
    use super::super::table::GeometryField;
    use super::*;

    fn varuint(mut value: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (value & 0x7f) as u8;
            value >>= 7;
            if value == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    fn varint(value: i64, out: &mut Vec<u8>) {
        // filegdb varints keep the sign in bit 6 of the first byte and 6 value bits beside it
        let magnitude = value.unsigned_abs();
        let sign = if value < 0 { 0x40 } else { 0 };
        let first = (magnitude & 0x3f) as u8 | sign;
        match magnitude >> 6 {
            0 => out.push(first),
            rest => {
                out.push(first | 0x80);
                varuint(rest, out);
            }
        }
    }

    fn grid() -> GeometryField {
        GeometryField {
            wkt: String::new(),
            x_origin: 0.0,
            y_origin: 0.0,
            xy_scale: 1000.0,
            z_origin: 0.0,
            z_scale: 1.0,
            m_origin: 0.0,
            m_scale: 1.0,
            extent: [0.0; 4],
        }
    }

    fn curved_line(start: (f64, f64), end: (f64, f64), kind: u64, descriptor: &[u8]) -> Geometry {
        let mut shape = Vec::new();
        // a general polyline with the curve flag
        varuint(50 | 0x2000_0000, &mut shape);
        for count in [2, 1, 1, 0, 0, 0, 0] {
            varuint(count, &mut shape);
        }
        let stored = |value: f64| (value * 1000.0) as i64;
        varint(stored(start.0), &mut shape);
        varint(stored(start.1), &mut shape);
        varint(stored(end.0) - stored(start.0), &mut shape);
        varint(stored(end.1) - stored(start.1), &mut shape);
        varuint(0, &mut shape);
        varuint(kind, &mut shape);
        shape.extend(descriptor);
        decode(&shape, &grid()).unwrap().unwrap().geometry
    }

    fn descriptor(numbers: &[f64], bits: Option<u32>) -> Vec<u8> {
        let mut bytes: Vec<u8> = numbers
            .iter()
            .flat_map(|number| number.to_le_bytes())
            .collect();
        bytes.extend(bits.map(u32::to_le_bytes).into_iter().flatten());
        bytes
    }

    fn single_line(geometry: Geometry) -> Vec<Position> {
        let Geometry::MultiLineString(mut lines) = geometry else {
            panic!("expected one line, got {geometry:?}");
        };
        assert_eq!(lines.len(), 1);
        lines.remove(0)
    }

    fn xy(position: Position) -> (f64, f64) {
        (position.x, position.y)
    }

    #[test]
    fn strokes_a_bezier_with_the_step_count_of_gdal() {
        let controls = descriptor(&[1.0, 2.0, 2.0, 2.0], None);
        let line = single_line(curved_line((0.0, 0.0), (3.0, 0.0), 4, &controls));
        // gdal's heuristic gives ceil(max(2, 126.87 degrees of turn / 4) * max(1, 5 * 10 / 9)) = 177 steps
        assert_eq!(line.len(), 178);
        assert_eq!(xy(line[0]), (0.0, 0.0));
        assert_eq!(xy(line[177]), (3.0, 0.0));
        // step 59 of 177 is a third of the way, where the cubic is at (1, 4 / 3)
        assert!((line[59].x - 1.0).abs() < 1e-12 && (line[59].y - 4.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn strokes_the_minor_arc_of_a_rotated_ellipse() {
        // a semi-major axis of 2 turned a quarter turn counterclockwise onto the y axis, and a semi-minor axis of 1
        let ellipse = descriptor(&[0.0, 0.0, FRAC_PI_2, 2.0, 0.5], Some(ELLIPSE_MINOR));
        let line = single_line(curved_line((0.0, 2.0), (-1.0, 0.0), 5, &ellipse));
        // approximateArcAngles takes ceil(90 / 4) + 1 points for a quarter of the ellipse
        assert_eq!(line.len(), 24);
        assert_eq!(xy(line[0]), (0.0, 2.0));
        assert_eq!(xy(line[23]), (-1.0, 0.0));
        for point in &line {
            assert!(
                point.x <= 1e-12 && point.y >= -1e-12,
                "{point:?} leaves the quarter"
            );
            assert!((point.x * point.x + point.y * point.y / 4.0 - 1.0).abs() < 1e-12);
        }
    }

    #[test]
    fn strokes_the_major_arc_of_an_ellipse() {
        let ellipse = descriptor(&[0.0, 0.0, 0.0, 2.0, 0.5], Some(0));
        let line = single_line(curved_line((2.0, 0.0), (0.0, 1.0), 5, &ellipse));
        // three quarters of the ellipse, clockwise through the bottom, in ceil(270 / 4) + 1 points
        assert_eq!(line.len(), 69);
        assert_eq!(xy(line[0]), (2.0, 0.0));
        assert_eq!(xy(line[68]), (0.0, 1.0));
        assert!(line[1].y < 0.0);
        assert!(line.iter().any(|point| point.x < -1.99));
    }

    #[test]
    fn reads_an_arc_given_by_its_center_in_either_direction() {
        let arc = |bits: u32| {
            let center = descriptor(&[0.0, 0.0], Some(bits));
            let Geometry::MultiCurve(curves) = curved_line((1.0, 0.0), (0.0, 1.0), 1, &center)
            else {
                panic!("a curved line reads as a multicurve");
            };
            let [Geometry::CompoundCurve(members)] = curves.as_slice() else {
                panic!("expected one compound curve, got {curves:?}");
            };
            let [Geometry::CircularString(points)] = members.as_slice() else {
                panic!("expected one circular string, got {members:?}");
            };
            assert_eq!((xy(points[0]), xy(points[2])), ((1.0, 0.0), (0.0, 1.0)));
            xy(points[1])
        };
        let (x, y) = arc(ARC_COUNTERCLOCKWISE);
        assert!((x - FRAC_1_SQRT_2).abs() < 1e-15 && (y - FRAC_1_SQRT_2).abs() < 1e-15);
        let (x, y) = arc(0);
        assert!((x + FRAC_1_SQRT_2).abs() < 1e-15 && (y + FRAC_1_SQRT_2).abs() < 1e-15);
    }

    #[test]
    fn reads_a_shape_whose_only_arc_is_flagged_a_line_as_straight() {
        let arc = descriptor(&[1.0, 1.0], Some(ARC_DEFINED_INTERIOR_POINT | ARC_LINE));
        let line = single_line(curved_line((0.0, 0.0), (2.0, 0.0), 1, &arc));
        assert_eq!(
            line.into_iter().map(xy).collect::<Vec<_>>(),
            [(0.0, 0.0), (2.0, 0.0)]
        );
    }

    fn at(x: f64, y: f64) -> Position {
        Position {
            x,
            y,
            z: 0.0,
            m: 0.0,
        }
    }

    fn straight_line(points: Vec<Position>, max_offset: f64) -> Vec<Position> {
        let shape = Shape {
            geometry: Geometry::CircularString(points),
            has_z: true,
            has_m: true,
        };
        let straight = shape.straightened(max_offset).unwrap().unwrap();
        assert!(straight.has_z && straight.has_m);
        let Geometry::LineString(line) = straight.geometry else {
            panic!("expected a line, got {straight:?}");
        };
        line
    }

    fn widest_offset(line: &[Position], center: Coord, radius: f64) -> f64 {
        line.windows(2)
            .map(|chord| {
                let (x, y) = (
                    (chord[0].x + chord[1].x) / 2.0,
                    (chord[0].y + chord[1].y) / 2.0,
                );
                radius - (x - center.x).hypot(y - center.y)
            })
            .fold(0.0, f64::max)
    }

    #[test]
    fn straightens_an_arc_within_the_offset_and_keeps_its_ends() {
        for radius in [5.0, 50.0, 300.0, 20_000.0] {
            let center = Coord::new(500_000.0, 5_150_000.0);
            let on_circle = |degrees: f64, z: f64, m: f64| Position {
                x: center.x + radius * degrees.to_radians().cos(),
                y: center.y + radius * degrees.to_radians().sin(),
                z,
                m,
            };
            let (start, end) = (on_circle(10.0, 4.0, 100.0), on_circle(100.0, 8.0, 0.0));
            let line = straight_line(vec![start, on_circle(40.0, 4.0, 0.0), end], 0.01);
            assert_eq!((line[0], line[line.len() - 1]), (start, end));
            let widest = widest_offset(&line, center, radius);
            assert!(widest <= 0.01, "{widest} at radius {radius}");
            assert!(widest > 0.008, "{widest} at radius {radius}");
            for (index, point) in line.iter().enumerate() {
                let fraction = index as f64 / (line.len() - 1) as f64;
                assert!((point.z - (4.0 + 4.0 * fraction)).abs() < 1e-9, "{point:?}");
                assert!(
                    (point.m - 100.0 * (1.0 - fraction)).abs() < 1e-9,
                    "{point:?}"
                );
            }
        }
    }

    #[test]
    fn an_arc_two_polygons_share_gets_the_same_points_in_both_directions() {
        // both ends are rounded to the millimetre, so they lie at unequal distances from the center
        let (one, other) = ((1012.345, 2048.211), (931.007, 2071.92));
        let center = [951.3333, 2010.7777];
        let stored = |start, end, bits| {
            let geometry = curved_line(start, end, 1, &descriptor(&center, Some(bits)));
            let shape = Shape {
                geometry,
                has_z: false,
                has_m: false,
            };
            single_line(shape.straightened(0.01).unwrap().unwrap().geometry)
        };
        let forward = stored(one, other, ARC_COUNTERCLOCKWISE);
        let mut backward = stored(other, one, 0);
        backward.reverse();
        assert!(forward.len() > 10);
        assert_eq!(forward, backward);
    }

    #[test]
    fn straightens_arcs_that_are_closed_flat_tiny_or_not_arcs() {
        let circle = straight_line(vec![at(10.0, 0.0), at(-10.0, 0.0), at(10.0, 0.0)], 0.01);
        assert_eq!(circle[0], circle[circle.len() - 1]);
        assert!(widest_offset(&circle, Coord::new(0.0, 0.0), 10.0) <= 0.01);
        assert!(circle.len() < 100, "{} points", circle.len());

        // a circle smaller than the offset still has eight sides
        let tiny = straight_line(vec![at(1e-3, 0.0), at(-1e-3, 0.0), at(1e-3, 0.0)], 0.01);
        assert_eq!(tiny.len(), 9);

        let flat = straight_line(vec![at(0.0, 0.0), at(50.0, 1e-5), at(100.0, 0.0)], 0.01);
        assert_eq!(flat.len(), 3);
        assert!((flat[1].x - 50.0).abs() < 1e-3 && (flat[1].y - 1e-5).abs() < 1e-7);

        let collinear = vec![at(0.0, 0.0), at(30.0, 30.0), at(100.0, 100.0)];
        assert_eq!(straight_line(collinear.clone(), 0.01), collinear);
        let repeated = vec![at(7.0, 7.0); 3];
        assert_eq!(straight_line(repeated.clone(), 0.01), repeated);
        let not_a_number = straight_line(vec![at(0.0, 0.0), at(f64::NAN, 1.0), at(2.0, 0.0)], 0.01);
        assert_eq!(not_a_number.len(), 3);
    }

    #[test]
    fn refuses_an_offset_no_arc_can_be_kept_within() {
        let arc = Shape {
            geometry: Geometry::CircularString(vec![at(0.0, 0.0), at(1.0, 1.0), at(2.0, 0.0)]),
            has_z: false,
            has_m: false,
        };
        for max_offset in [0.0, -1.0, f64::NAN, f64::INFINITY, 1e-30] {
            assert!(arc.straightened(max_offset).is_err(), "{max_offset}");
        }
    }

    #[test]
    fn straightens_every_kind_of_curve_and_leaves_straight_shapes() {
        let arc = || Geometry::CircularString(vec![at(0.0, 0.0), at(1.0, 1.0), at(2.0, 0.0)]);
        let chord = || Geometry::LineString(vec![at(2.0, 0.0), at(0.0, 0.0)]);
        let half_disc =
            || Geometry::CurvePolygon(vec![Geometry::CompoundCurve(vec![arc(), chord()])]);
        let square = vec![vec![
            at(5.0, 0.0),
            at(5.0, 1.0),
            at(6.0, 1.0),
            at(6.0, 0.0),
            at(5.0, 0.0),
        ]];
        let straight = |geometry| {
            let shape = Shape {
                geometry,
                has_z: false,
                has_m: false,
            };
            shape
                .straightened(10.0)
                .unwrap()
                .map(|shape| shape.geometry)
        };
        // the offset is wider than the arc, so 45 degrees is the widest step
        let Some(Geometry::LineString(line)) = straight(arc()) else {
            panic!("a circular string becomes a line");
        };
        assert_eq!(line.len(), 5);
        let mut ring = line.clone();
        ring.push(at(0.0, 0.0));
        assert_eq!(
            straight(Geometry::MultiCurve(vec![arc(), chord()])),
            Some(Geometry::MultiLineString(vec![
                line,
                vec![at(2.0, 0.0), at(0.0, 0.0)]
            ]))
        );
        assert_eq!(
            straight(half_disc()),
            Some(Geometry::Polygon(vec![ring.clone()]))
        );
        let surfaces = vec![half_disc(), Geometry::Polygon(square.clone())];
        assert_eq!(
            straight(Geometry::MultiSurface(surfaces)),
            Some(Geometry::MultiPolygon(vec![
                vec![ring.clone()],
                square.clone()
            ]))
        );
        let collection = vec![Geometry::Polygon(square.clone()), half_disc()];
        assert_eq!(
            straight(Geometry::GeometryCollection(collection)),
            Some(Geometry::GeometryCollection(vec![
                Geometry::Polygon(square.clone()),
                Geometry::Polygon(vec![ring])
            ]))
        );
        assert_eq!(straight(Geometry::Polygon(square)), None);
        assert_eq!(straight(chord()), None);
    }
}
