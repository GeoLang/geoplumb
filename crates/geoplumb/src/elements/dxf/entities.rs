use std::f64::consts::PI;

use super::annotations::{translate_dimension, translate_leader, translate_multileader};
use super::blocks::Translator;
use super::curves::{BulgeVertex, Ellipse, Spline, bulge_line, close_bulges, end_after_start};
use super::feature::{Drawn, DxfFeature};
use super::geometry::{ObjectAxes, Shape, Vertex, close_ring, length, plus, scaled};
use super::groups::{Entity, Group, GroupCursor};
use super::hatch::translate_hatch;
use super::text::{plain_mtext, plain_text};

pub(super) fn translate_entity(
    translator: &mut Translator,
    entity: &Entity,
) -> Result<Vec<DxfFeature>, String> {
    let feature = match entity.kind.as_str() {
        "POINT" => point(translator, entity)?,
        "LINE" => line(translator, entity)?,
        "LWPOLYLINE" => {
            return Ok(lightweight_polyline(translator, entity)?
                .into_iter()
                .collect());
        }
        "POLYLINE" => return Ok(polyline(translator, entity)?.into_iter().collect()),
        "MLINE" => multiline(translator, entity)?,
        "CIRCLE" => circle(translator, entity)?,
        "ARC" => arc(translator, entity)?,
        "ELLIPSE" => ellipse(translator, entity)?,
        "SPLINE" | "HELIX" => spline(translator, entity)?,
        "TEXT" => text(translator, entity)?,
        "ATTDEF" => attribute_definition(translator, entity)?,
        "MTEXT" => mtext(translator, entity)?,
        "3DFACE" => face(translator, entity)?,
        "SOLID" | "TRACE" => solid(translator, entity)?,
        "HATCH" => translate_hatch(translator, entity)?,
        "WIPEOUT" => wipeout(translator, entity)?,
        "DIMENSION" => return translate_dimension(translator, entity),
        "LEADER" => return translate_leader(translator, entity),
        "MLEADER" | "MULTILEADER" => return translate_multileader(translator, entity),
        // a SEQEND with no list before it draws nothing
        "SEQEND" => return Ok(Vec::new()),
        kind => {
            translator.skip(kind.to_string());
            return Ok(Vec::new());
        }
    };
    Ok(vec![feature])
}

fn point(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut at = [0.0; 3];
    for group in &entity.groups {
        if let 10 | 20 | 30 = group.code {
            group.set_axis(&mut at)?;
        }
    }
    Ok(translator.feature(entity)?.with_shape(Shape::Point(at)))
}

fn line(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut ends = [[0.0; 3]; 2];
    for group in &entity.groups {
        if let 10 | 20 | 30 | 11 | 21 | 31 = group.code {
            group.set_axis(&mut ends[group.code as usize % 10])?;
        }
    }
    Ok(translator
        .feature(entity)?
        .with_shape(Shape::Line(ends.to_vec())))
}

const CLOSED: i64 = 1;
const CLOSED_ACROSS: i64 = 32;

fn lightweight_polyline(
    translator: &Translator,
    entity: &Entity,
) -> Result<Option<DxfFeature>, String> {
    let mut flags = 0;
    let mut elevation = 0.0;
    let mut declared_count = None;
    let mut vertices: Vec<BulgeVertex> = Vec::new();
    for group in &entity.groups {
        match group.code {
            10 => vertices.push(BulgeVertex {
                at: [group.real()?, 0.0, 0.0],
                bulge: 0.0,
            }),
            20 | 42 => {
                let vertex = vertices
                    .last_mut()
                    .ok_or_else(|| group.error("comes before the first vertex"))?;
                match group.code {
                    20 => vertex.at[1] = group.real()?,
                    _ => vertex.bulge = group.real()?,
                }
            }
            38 => elevation = group.real()?,
            70 => flags = group.integer()?,
            90 => declared_count = Some(group.count()?),
            _ => {}
        }
    }
    if let Some(declared) = declared_count.filter(|&declared| vertices.len() > declared) {
        return Err(entity.error(format_args!(
            "declares {declared} vertices and lists {}",
            vertices.len()
        )));
    }
    for vertex in &mut vertices {
        vertex.at[2] = elevation;
    }
    if flags & CLOSED != 0 {
        close_bulges(&mut vertices);
    }
    let shape = polyline_shape(&vertices);
    let feature = translator.feature(entity)?;
    Ok(shape.map(|shape| feature.with_object_shape(shape)))
}

fn polyline_shape(vertices: &[BulgeVertex]) -> Option<Shape> {
    match vertices {
        [] => None,
        // gdal gives a polyline of one vertex as a point
        [only] => Some(Shape::Point(only.at)),
        _ => Some(Shape::Line(bulge_line(vertices))),
    }
}

const POLYLINE_IN_SPACE: i64 = 8;
const POLYGON_MESH: i64 = 16;
const SPLINE_FRAME_VERTEX: i64 = 16;
const MESH_VERTEX: i64 = 64;
const FACE_RECORD: i64 = 128;

struct PolylineVertex {
    at: Vertex,
    bulge: f64,
    flags: i64,
    corners: [i64; 4],
}

fn polyline_vertex(entity: &Entity, elevation: f64) -> Result<PolylineVertex, String> {
    let mut vertex = PolylineVertex {
        at: [0.0, 0.0, elevation],
        bulge: 0.0,
        flags: 0,
        corners: [0; 4],
    };
    for group in &entity.groups {
        match group.code {
            10 | 20 | 30 => group.set_axis(&mut vertex.at)?,
            42 => vertex.bulge = group.real()?,
            70 => vertex.flags = group.integer()?,
            71..=74 => vertex.corners[group.code as usize - 71] = group.integer()?,
            _ => {}
        }
    }
    Ok(vertex)
}

fn polyline(translator: &Translator, entity: &Entity) -> Result<Option<DxfFeature>, String> {
    let mut flags = 0;
    let mut elevation = 0.0;
    let mut mesh = PolygonMesh::default();
    for group in &entity.groups {
        match group.code {
            30 => elevation = group.real()?,
            70 => flags = group.integer()?,
            71 => mesh.rows = group.count()?,
            72 => mesh.columns = group.count()?,
            73 => mesh.smooth_rows = group.count()?,
            74 => mesh.smooth_columns = group.count()?,
            _ => {}
        }
    }
    let vertices: Vec<PolylineVertex> = entity
        .children
        .iter()
        .map(|child| polyline_vertex(child, elevation))
        .collect::<Result<_, _>>()?;
    let feature = translator.feature(entity)?;
    let filled = DxfFeature {
        drawn: Drawn::Fill,
        ..feature.clone()
    };
    if flags & POLYGON_MESH != 0 {
        let faces = mesh.faces(&vertices, flags).map_err(|e| entity.error(e))?;
        return Ok(Some(filled.with_shape(Shape::from_faces(faces))));
    }
    let faces = polyface_faces(&vertices).map_err(|e| entity.error(e))?;
    if !faces.is_empty() {
        return Ok(Some(filled.with_shape(Shape::from_faces(faces))));
    }
    let mut drawn: Vec<BulgeVertex> = vertices
        .iter()
        .filter(|vertex| vertex.flags & SPLINE_FRAME_VERTEX == 0)
        .map(|vertex| BulgeVertex {
            at: vertex.at,
            bulge: vertex.bulge,
        })
        .collect();
    if flags & CLOSED != 0 {
        close_bulges(&mut drawn);
    }
    Ok(polyline_shape(&drawn).map(|shape| {
        if flags & POLYLINE_IN_SPACE != 0 {
            feature.with_shape(shape)
        } else {
            feature.with_object_shape(shape)
        }
    }))
}

fn polyface_faces(vertices: &[PolylineVertex]) -> Result<Vec<Vec<Vertex>>, String> {
    let mut corners: Vec<Vertex> = Vec::new();
    let mut faces = Vec::new();
    for vertex in vertices {
        match vertex.flags & (MESH_VERTEX | FACE_RECORD) {
            FACE_RECORD => {}
            0 | MESH_VERTEX => continue,
            _ => {
                corners.push(vertex.at);
                continue;
            }
        }
        // a negative number hides the edge that starts at that corner
        let mut ring: Vec<Vertex> = Vec::new();
        for number in vertex.corners.iter().filter(|&&number| number != 0) {
            let corner = usize::try_from(number.unsigned_abs())
                .ok()
                .and_then(|number| corners.get(number - 1))
                .ok_or_else(|| {
                    format!(
                        "has a face at corner {number} and {} corners before it",
                        corners.len()
                    )
                })?;
            ring.push(*corner);
        }
        if let Some(&first) = ring.first() {
            ring.push(first);
            faces.push(ring);
        }
    }
    Ok(faces)
}

#[derive(Default)]
struct PolygonMesh {
    rows: usize,
    columns: usize,
    smooth_rows: usize,
    smooth_columns: usize,
}

impl PolygonMesh {
    fn faces(&self, vertices: &[PolylineVertex], flags: i64) -> Result<Vec<Vec<Vertex>>, String> {
        // a smoothed mesh lists its control vertices, then the smoothed ones
        let smoothed = vertices
            .iter()
            .any(|vertex| vertex.flags & SPLINE_FRAME_VERTEX != 0);
        let (rows, columns) = match smoothed {
            true => (self.smooth_rows, self.smooth_columns),
            false => (self.rows, self.columns),
        };
        let drawn: Vec<Vertex> = vertices
            .iter()
            .filter(|vertex| vertex.flags & SPLINE_FRAME_VERTEX == 0)
            .map(|vertex| vertex.at)
            .collect();
        if rows < 2 || columns < 2 || rows.checked_mul(columns) != Some(drawn.len()) {
            return Err(format!(
                "is a mesh of {rows} by {columns} vertices and lists {}",
                drawn.len()
            ));
        }
        let face_rows = rows - usize::from(flags & CLOSED == 0);
        let face_columns = columns - usize::from(flags & CLOSED_ACROSS == 0);
        let vertex = |row: usize, column: usize| drawn[row % rows * columns + column % columns];
        Ok((0..face_rows)
            .flat_map(|row| (0..face_columns).map(move |column| (row, column)))
            .map(|(row, column)| {
                vec![
                    vertex(row, column),
                    vertex(row, column + 1),
                    vertex(row + 1, column + 1),
                    vertex(row + 1, column),
                    vertex(row, column),
                ]
            })
            .collect())
    }
}

const MLINE_CLOSED: i64 = 2;
const FIRST_MLINE_VERTEX: i32 = 11;

fn multiline(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut flags = 0;
    let mut vertex_count = 0;
    let mut element_count = 0;
    let mut groups = GroupCursor::new(entity);
    while let Some(group) = groups.next_unless(FIRST_MLINE_VERTEX) {
        match group.code {
            71 => flags = group.integer()?,
            72 => vertex_count = group.count()?,
            73 => element_count = group.count()?,
            _ => {}
        }
    }
    let is_closed = flags & MLINE_CLOSED != 0;
    let mut finished: Vec<Vec<Vertex>> = Vec::new();
    let mut elements: Vec<MlineElement> = Vec::new();
    for vertex in 0..vertex_count {
        let corner = expect_vector(&mut groups, 11)?;
        let direction = expect_vector(&mut groups, 12)?;
        let miter = expect_vector(&mut groups, 13)?;
        for element in 0..element_count {
            let parameter_count = groups.expect(74)?.count()?;
            if elements.len() == element {
                elements.push(MlineElement::default());
            }
            let element = &mut elements[element];
            let mut start = [0.0; 3];
            for parameter in 0..parameter_count {
                let distance = groups.expect(41)?.real()?;
                if parameter == 0 {
                    start = plus(corner, scaled(miter, distance));
                    if vertex == 0 {
                        element.first = Some(start);
                    }
                    finished.extend(element.finish_at(start));
                    continue;
                }
                let end = plus(start, scaled(direction, distance));
                // odd parameters end a gap and even ones end a drawn piece
                match parameter % 2 {
                    0 => finished.extend(element.finish_at(end)),
                    _ => element.open = Some(end),
                }
            }
            for _ in 0..groups.expect(75)?.count()? {
                groups.expect(42)?;
            }
        }
    }
    if is_closed {
        for element in &mut elements {
            finished.extend(element.first.and_then(|first| element.finish_at(first)));
        }
    }
    Ok(translator
        .feature(entity)?
        .with_shape(Shape::MultiLine(finished)))
}

#[derive(Default)]
struct MlineElement {
    first: Option<Vertex>,
    open: Option<Vertex>,
}

impl MlineElement {
    fn finish_at(&mut self, end: Vertex) -> Option<Vec<Vertex>> {
        self.open.take().map(|start| vec![start, end])
    }
}

fn expect_vector(groups: &mut GroupCursor, x_code: i32) -> Result<Vertex, String> {
    let mut vector = [0.0; 3];
    for code in [x_code, x_code + 10, x_code + 20] {
        groups.expect(code)?.set_axis(&mut vector)?;
    }
    Ok(vector)
}

fn circle(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut center = [0.0; 3];
    let mut radius = 0.0;
    let mut thickness = 0.0;
    for group in &entity.groups {
        match group.code {
            10 | 20 | 30 => group.set_axis(&mut center)?,
            39 => thickness = group.real()?,
            40 => radius = group.real()?,
            _ => {}
        }
    }
    let base = Ellipse::circle(center, radius).arc(0.0, 360.0);
    let shape = if thickness == 0.0 {
        Shape::Line(base)
    } else {
        cylinder(base, thickness)
    };
    Ok(translator.feature(entity)?.with_object_shape(shape))
}

fn cylinder(base: Vec<Vertex>, thickness: f64) -> Shape {
    // gdal's surface of two bases and two half walls
    let top: Vec<Vertex> = base
        .iter()
        .map(|vertex| plus(*vertex, [0.0, 0.0, thickness]))
        .collect();
    let half = base.len() / 2;
    let wall = |range: std::ops::Range<usize>| {
        let mut ring: Vec<Vertex> = base[range.clone()].iter().rev().copied().collect();
        ring.extend_from_slice(&top[range]);
        close_ring(&mut ring);
        ring
    };
    let walls = [wall(0..half + 1), wall(half..base.len())];
    Shape::from_faces([base, top].into_iter().chain(walls).collect())
}

fn arc(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut center = [0.0; 3];
    let mut radius = 0.0;
    let (mut start, mut end) = (0.0, 360.0);
    for group in &entity.groups {
        match group.code {
            10 | 20 | 30 => group.set_axis(&mut center)?,
            40 => radius = group.real()?,
            50 => start = group.real()?,
            51 => end = group.real()?,
            _ => {}
        }
    }
    let clockwise_end = end_after_start(-end, -start);
    let line = Ellipse::circle(center, radius).arc(-end, clockwise_end);
    Ok(translator
        .feature(entity)?
        .with_object_shape(Shape::Line(line)))
}

fn ellipse(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut center = [0.0; 3];
    let mut primary_axis = [0.0; 3];
    let mut ratio = 0.0;
    let (mut start, mut end) = (0.0, 2.0 * PI);
    for group in &entity.groups {
        match group.code {
            10 | 20 | 30 => group.set_axis(&mut center)?,
            11 | 21 | 31 => group.set_axis(&mut primary_axis)?,
            40 => ratio = group.real()?,
            41 => start = group.real()?,
            42 => end = group.real()?,
            _ => {}
        }
    }
    let feature = translator.feature(entity)?;
    // dxf gives the center and axis of an ellipse in world coordinates and turns it about the extrusion
    let axes = ObjectAxes::from_extrusion(feature.extrusion);
    let primary_axis = axes.to_object(primary_axis);
    let primary_radius = length(primary_axis);
    let clockwise_degrees = |radians: f64| -radians * 180.0 / PI;
    let clockwise_start = clockwise_degrees(end);
    let line = Ellipse {
        center: axes.to_object(center),
        primary_radius,
        secondary_radius: ratio * primary_radius,
        clockwise_rotation: clockwise_degrees(primary_axis[1].atan2(primary_axis[0])),
    }
    .arc(
        clockwise_start,
        end_after_start(clockwise_start, clockwise_degrees(start)),
    );
    Ok(feature.with_object_shape(Shape::Line(line)))
}

fn spline(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut declared_count = None;
    let mut fit_point_count = 0;
    let mut degree = None;
    let mut control_points: Vec<Vertex> = Vec::new();
    let mut knots = Vec::new();
    let mut weights = Vec::new();
    // the groups of a HELIX after this marker reuse the codes of its spline
    let spline_groups = entity
        .groups
        .iter()
        .take_while(|group| group.code != 100 || group.keyword() != "ACDBHELIX");
    for group in spline_groups {
        match group.code {
            10 => control_points.push([group.real()?, 0.0, 0.0]),
            20 | 30 => group.set_axis(
                control_points
                    .last_mut()
                    .ok_or_else(|| group.error("comes before the first control point"))?,
            )?,
            11 => fit_point_count += 1,
            // some programs write a first knot just under zero where the rest start at zero
            40 => knots.push(match group.real()? {
                knot if (-1e-10..0.0).contains(&knot) => 0.0,
                knot => knot,
            }),
            41 => weights.push(group.real()?),
            71 => degree = Some(spline_degree(group)?),
            73 => declared_count = Some(group.count()?),
            _ => {}
        }
    }
    if control_points.is_empty() && fit_point_count > 0 {
        return Err(
            entity.error("has fit points and no control points, which geoplumb does not read")
        );
    }
    if let Some(declared) = declared_count.filter(|&declared| declared != control_points.len()) {
        return Err(entity.error(format_args!(
            "declares {declared} control points and lists {}",
            control_points.len()
        )));
    }
    let line = Spline {
        degree: degree.ok_or_else(|| entity.error("has no degree"))?,
        control_points,
        knots,
        weights,
    }
    .line()
    .map_err(|problem| entity.error(format_args!("is not drawn: {problem}")))?;
    Ok(translator.feature(entity)?.with_shape(Shape::Line(line)))
}

pub(super) fn spline_degree(group: &Group) -> Result<usize, String> {
    // gdal's limit
    const MAX_DEGREE: usize = 100;
    let degree = group.count()?;
    if degree > MAX_DEGREE {
        return Err(group.error(&format!("is past the largest degree of {MAX_DEGREE}")));
    }
    Ok(degree)
}

struct TextEntity {
    feature: DxfFeature,
    is_constant: bool,
    has_tag: bool,
}

fn text_entity(translator: &Translator, entity: &Entity) -> Result<TextEntity, String> {
    let mut at = [0.0; 3];
    let mut text = String::new();
    let mut flags = 0;
    let mut has_tag = false;
    for group in &entity.groups {
        match group.code {
            1 => text += &translator.decode(group)?,
            2 => has_tag = !group.value.is_empty(),
            10 | 20 | 30 => group.set_axis(&mut at)?,
            70 => flags = group.integer()?,
            _ => {}
        }
    }
    let feature = DxfFeature {
        drawn: Drawn::Text,
        text: Some(plain_text(&text)),
        ..translator.feature(entity)?
    }
    .with_object_shape(Shape::Point(at));
    Ok(TextEntity {
        feature,
        // bit 1 of an attribute's flags hides it and bit 2 makes it constant
        is_constant: flags & 3 == 2,
        has_tag,
    })
}

fn text(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    Ok(text_entity(translator, entity)?.feature)
}

fn attribute_definition(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let definition = text_entity(translator, entity)?;
    Ok(DxfFeature {
        is_attribute_definition: definition.has_tag && !definition.is_constant,
        ..definition.feature
    })
}

pub(super) fn translate_attribute(
    translator: &Translator,
    entity: &Entity,
) -> Result<Option<DxfFeature>, String> {
    let attribute = text_entity(translator, entity)?;
    // the block draws the text of a constant attribute already
    Ok((!attribute.is_constant).then_some(attribute.feature))
}

fn mtext(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut at = [0.0; 3];
    let mut text = Vec::new();
    let mut text_group = None;
    for group in &entity.groups {
        match group.code {
            10 | 20 | 30 => group.set_axis(&mut at)?,
            // dxf cuts a long text into chunks of 250 bytes, which can cut an escape or a character in two
            1 | 3 => {
                text.extend_from_slice(&group.value);
                text_group = Some(group);
            }
            _ => {}
        }
    }
    let plain = match text_group {
        Some(group) => plain_mtext(&translator.decode(&Group {
            code: group.code,
            value: text.into(),
            position: group.position,
        })?),
        None => String::new(),
    };
    Ok(DxfFeature {
        drawn: Drawn::Text,
        text: Some(plain.strip_suffix('\n').unwrap_or(&plain).to_string()),
        // dxf gives the insertion point of an MTEXT in world coordinates
        ..translator.feature(entity)?.with_shape(Shape::Point(at))
    })
}

fn corners(entity: &Entity) -> Result<[Vertex; 4], String> {
    let mut corners = [[0.0; 3]; 4];
    let mut has_fourth = false;
    for group in &entity.groups {
        if let 10..=13 | 20..=23 | 30..=33 = group.code {
            let corner = group.code as usize % 10;
            group.set_axis(&mut corners[corner])?;
            has_fourth |= corner == 3;
        }
    }
    // dxf repeats the third corner as the fourth one of a triangle, and some programs leave the fourth out
    if !has_fourth {
        corners[3] = corners[2];
    }
    Ok(corners)
}

fn face(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let mut ring = corners(entity)?.to_vec();
    if ring[3] == ring[2] {
        ring.pop();
    }
    close_ring(&mut ring);
    Ok(translator
        .feature(entity)?
        .with_object_shape(Shape::Polygon(vec![ring])))
}

fn solid(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    let [first, second, third, fourth] = corners(entity)?;
    let mut distinct = vec![first, second, third, fourth];
    distinct.sort_by(|a, b| a[0].total_cmp(&b[0]).then(a[1].total_cmp(&b[1])));
    distinct.dedup();
    let feature = translator.feature(entity)?;
    Ok(match distinct.as_slice() {
        [only] => feature.with_object_shape(Shape::Point(*only)),
        [_, _] => feature.with_object_shape(Shape::Line(distinct)),
        _ => {
            // dxf orders the corners of a SOLID like the letter Z
            let mut ring = vec![first, second, fourth, third];
            ring.dedup();
            close_ring(&mut ring);
            DxfFeature {
                drawn: Drawn::Fill,
                ..feature.with_object_shape(Shape::Polygon(vec![ring]))
            }
        }
    })
}

fn wipeout(translator: &Translator, entity: &Entity) -> Result<DxfFeature, String> {
    const RECTANGLE: i64 = 1;
    let mut insertion_point = [0.0; 3];
    let mut pixel_right = [0.0; 3];
    let mut pixel_up = [0.0; 3];
    let mut height = 1.0;
    let mut boundary_kind = 0;
    let mut boundary: Vec<[f64; 2]> = Vec::new();
    for group in &entity.groups {
        match group.code {
            10 | 20 | 30 => group.set_axis(&mut insertion_point)?,
            11 | 21 | 31 => group.set_axis(&mut pixel_right)?,
            12 | 22 | 32 => group.set_axis(&mut pixel_up)?,
            23 => height = group.real()?,
            71 => boundary_kind = group.integer()?,
            14 => boundary.push([group.real()?, 0.0]),
            24 => {
                boundary
                    .last_mut()
                    .ok_or_else(|| group.error("comes before the first vertex"))?[1] =
                    group.real()?;
            }
            _ => {}
        }
    }
    if boundary_kind == RECTANGLE
        && let [[left, top], [right, bottom]] = boundary[..]
    {
        boundary = vec![[left, top], [right, top], [right, bottom], [left, bottom]];
    }
    if boundary.len() < 3 {
        return Err(entity.error(format_args!(
            "has a boundary of {} vertices",
            boundary.len()
        )));
    }
    // image pixels run down from the top left corner, with whole numbers at their centers
    let mut ring: Vec<Vertex> = boundary
        .iter()
        .map(|[x, y]| {
            let across = scaled(pixel_right, x + 0.5);
            let up = scaled(pixel_up, height - 0.5 - y);
            plus(insertion_point, plus(across, up))
        })
        .collect();
    close_ring(&mut ring);
    Ok(translator
        .feature(entity)?
        .with_shape(Shape::Polygon(vec![ring])))
}
