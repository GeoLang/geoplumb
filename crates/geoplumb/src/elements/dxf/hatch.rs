use std::f64::consts::PI;

use super::super::organize_polygons::organize_polygons;
use super::blocks::Translator;
use super::curves::{BulgeVertex, Ellipse, Spline, bulge_line, close_bulges, end_after_start};
use super::entities::spline_degree;
use super::feature::{Drawn, DxfFeature};
use super::geometry::{Shape, Vertex, plan_distance};
use super::groups::{Entity, GroupCursor};

pub(super) fn translate_hatch(
    translator: &Translator,
    entity: &Entity,
) -> Result<DxfFeature, String> {
    let mut elevation = 0.0;
    let mut pattern_name = None;
    let mut boundary: Vec<Vec<Vertex>> = Vec::new();
    let mut groups = GroupCursor::new(entity);
    while let Some(group) = groups.next() {
        match group.code {
            2 => pattern_name = Some(translator.decode(group)?),
            30 => elevation = group.real()?,
            91 => {
                for _ in 0..group.count()? {
                    let lines = boundary_path(&mut groups, elevation)?;
                    boundary.extend(lines.into_iter().filter(|line| line.len() >= 2));
                }
            }
            _ => {}
        }
    }
    let shape = match polygons_from_edges(&boundary) {
        Some(mut polygons) if polygons.len() == 1 => Shape::Polygon(polygons.remove(0)),
        Some(polygons) => Shape::MultiPolygon(polygons),
        // gdal gives a boundary that does not close as its lines
        None => Shape::MultiLine(boundary),
    };
    Ok(DxfFeature {
        drawn: Drawn::Fill,
        text: pattern_name,
        ..translator.feature(entity)?
    }
    .with_object_shape(shape))
}

fn boundary_path(groups: &mut GroupCursor, elevation: f64) -> Result<Vec<Vec<Vertex>>, String> {
    const POLYLINE_PATH: i64 = 2;
    let path_kind = groups.expect(92)?.integer()?;
    let lines = if path_kind & POLYLINE_PATH != 0 {
        vec![polyline_path(groups, elevation)?]
    } else {
        let edge_count = groups.expect(93)?.count()?;
        let mut edges = Vec::new();
        for _ in 0..edge_count {
            edges.push(boundary_edge(groups, elevation)?);
        }
        edges
    };
    if let Some(source_count) = groups.next_if(97) {
        for _ in 0..source_count.count()? {
            groups.expect(330)?;
        }
    }
    Ok(lines)
}

fn polyline_path(groups: &mut GroupCursor, elevation: f64) -> Result<Vec<Vertex>, String> {
    let mut is_closed = false;
    let vertex_count = loop {
        let group = groups.next_any()?;
        match group.code {
            72 => {}
            73 => is_closed = group.integer()? != 0,
            93 => break group.count()?,
            _ => return Err(group.error("stands before the vertices of a HATCH boundary")),
        }
    };
    let mut vertices = Vec::new();
    for _ in 0..vertex_count {
        let at = expect_point(groups, 10, elevation)?;
        let bulge = match groups.next_if(42) {
            Some(group) => group.real()?,
            None => 0.0,
        };
        vertices.push(BulgeVertex { at, bulge });
    }
    if is_closed {
        close_bulges(&mut vertices);
    }
    Ok(bulge_line(&vertices))
}

fn expect_point(groups: &mut GroupCursor, x_code: i32, elevation: f64) -> Result<Vertex, String> {
    let x = groups.expect(x_code)?.real()?;
    let y = groups.expect(x_code + 10)?.real()?;
    Ok([x, y, elevation])
}

fn boundary_edge(groups: &mut GroupCursor, elevation: f64) -> Result<Vec<Vertex>, String> {
    let edge_kind = groups.expect(72)?;
    match edge_kind.integer()? {
        1 => {
            let start = expect_point(groups, 10, elevation)?;
            let end = expect_point(groups, 11, elevation)?;
            Ok(vec![start, end])
        }
        2 => {
            let center = expect_point(groups, 10, elevation)?;
            let radius = groups.expect(40)?.real()?;
            let angles = EdgeAngles::read(groups)?;
            Ok(angles.arc_of(&Ellipse::circle(center, radius)))
        }
        3 => {
            let center = expect_point(groups, 10, elevation)?;
            let [x, y, _] = expect_point(groups, 11, 0.0)?;
            let ratio_group = groups.expect(40)?;
            let ratio = ratio_group.real()?;
            if ratio == 0.0 {
                return Err(ratio_group.error("leaves a HATCH ellipse without width"));
            }
            let angles = EdgeAngles::read(groups)?;
            let primary_radius = (x * x + y * y).sqrt();
            let ellipse = Ellipse {
                center,
                primary_radius,
                secondary_radius: primary_radius * ratio,
                clockwise_rotation: -y.atan2(x) * 180.0 / PI,
            };
            Ok(EdgeAngles {
                start: ellipse_parameter(angles.start, ratio),
                end: ellipse_parameter(angles.end, ratio),
            }
            .arc_of(&ellipse))
        }
        4 => spline_edge(groups, elevation),
        _ => Err(edge_kind.error("is not a HATCH edge type")),
    }
}

struct EdgeAngles {
    start: f64,
    end: f64,
}

impl EdgeAngles {
    fn read(groups: &mut GroupCursor) -> Result<EdgeAngles, String> {
        let start = groups.expect(50)?.real()?;
        let end = end_after_start(start, groups.expect(51)?.real()?);
        let counterclockwise = match groups.next_if(73) {
            Some(group) => group.integer()? != 0,
            None => false,
        };
        Ok(match counterclockwise {
            true => EdgeAngles {
                start: -start,
                end: -end,
            },
            false => EdgeAngles { start, end },
        })
    }

    fn arc_of(&self, ellipse: &Ellipse) -> Vec<Vertex> {
        ellipse.arc(self.start, self.end)
    }
}

fn ellipse_parameter(degrees: f64, ratio: f64) -> f64 {
    // a HATCH stores the direction of an ellipse point from the center, and this is its eccentric angle
    let quarter_turn = match (degrees % 180.0).abs() == 90.0 {
        true if degrees.is_sign_negative() => 180.0,
        true => -180.0,
        false => 0.0,
    };
    let tangent = (degrees * PI / 180.0).tan() / ratio;
    180.0 * (degrees / 180.0).round() + quarter_turn + tangent.atan() * 180.0 / PI
}

fn spline_edge(groups: &mut GroupCursor, elevation: f64) -> Result<Vec<Vertex>, String> {
    let degree_group = groups.expect(94)?;
    let degree = spline_degree(degree_group)?;
    groups.expect(73)?;
    groups.expect(74)?;
    let knot_count = groups.expect(95)?.count()?;
    let control_point_count = groups.expect(96)?.count()?;
    let mut knots = Vec::new();
    for _ in 0..knot_count {
        knots.push(groups.expect(40)?.real()?);
    }
    let mut control_points = Vec::new();
    let mut weights = Vec::new();
    for _ in 0..control_point_count {
        control_points.push(expect_point(groups, 10, elevation)?);
        if let Some(weight) = groups.next_if(42) {
            weights.push(weight.real()?);
        }
    }
    // releases before autocad 2010 write no fit point count, and a 97 there counts the path's source objects
    let has_fit_points = groups.peek_code() == Some(97)
        && matches!(groups.code_after_next(), Some(11 | 12 | 13 | 72 | 97));
    if has_fit_points {
        groups.expect(97)?;
        while let Some(11 | 21 | 12 | 22 | 13 | 23) = groups.peek_code() {
            groups.next();
        }
    }
    Spline {
        degree,
        control_points,
        knots,
        weights,
    }
    .line()
    .map_err(|problem| {
        format!(
            "{}: a HATCH edge is not drawn: {problem}",
            degree_group.position
        )
    })
}

fn polygons_from_edges(edges: &[Vec<Vertex>]) -> Option<Vec<Vec<Vec<Vertex>>>> {
    // gdal's OGRBuildPolygonFromEdges with the tolerance of its hatch reader
    let vertices = || edges.iter().flatten();
    let span = |axis: usize| {
        let values = || vertices().map(|vertex| vertex[axis]);
        values().fold(f64::NEG_INFINITY, f64::max) - values().fold(f64::INFINITY, f64::min)
    };
    let tolerance = span(0).max(span(1)) * 1e-7;
    let mut unused: Vec<&Vec<Vertex>> = edges.iter().rev().collect();
    let mut rings = Vec::new();
    while let Some(first) = unused.pop() {
        let mut ring = first.clone();
        while gap(&ring) > 0.0 {
            let Some(next) = nearest_edge(&unused, ring[ring.len() - 1], tolerance) else {
                break;
            };
            let edge = unused.remove(next.index);
            let mut addition: Vec<Vertex> = edge.clone();
            if next.reversed {
                addition.reverse();
            }
            ring.extend(addition.into_iter().skip(1));
        }
        if gap(&ring) > tolerance {
            return None;
        }
        let last = ring.len() - 1;
        ring[last] = ring[0];
        rings.push(ring);
    }
    Some(organize_polygons(rings))
}

fn gap(line: &[Vertex]) -> f64 {
    plan_distance(line[0], line[line.len() - 1])
}

struct NextEdge {
    index: usize,
    reversed: bool,
}

fn nearest_edge(unused: &[&Vec<Vertex>], end: Vertex, tolerance: f64) -> Option<NextEdge> {
    let mut nearest = None;
    let mut best = tolerance;
    for (index, edge) in unused.iter().enumerate().rev() {
        for (reversed, vertex) in [(false, edge[0]), (true, edge[edge.len() - 1])] {
            let distance = plan_distance(vertex, end);
            if distance < best || (distance == 0.0 && nearest.is_none()) {
                best = distance;
                nearest = Some(NextEdge { index, reversed });
            }
        }
        if best == 0.0 && nearest.is_some() {
            break;
        }
    }
    nearest
}
