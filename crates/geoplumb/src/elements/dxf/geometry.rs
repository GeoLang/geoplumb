use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

use super::super::organize_polygons::RingVertex;

pub(super) type Vertex = [f64; 3];

pub(super) const WORLD_Z: Vertex = [0.0, 0.0, 1.0];

impl RingVertex for Vertex {
    fn xy(&self) -> Coord {
        Coord::new(self[0], self[1])
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum Shape {
    Point(Vertex),
    Line(Vec<Vertex>),
    Polygon(Vec<Vec<Vertex>>),
    MultiPoint(Vec<Vertex>),
    MultiLine(Vec<Vec<Vertex>>),
    MultiPolygon(Vec<Vec<Vec<Vertex>>>),
    Collection(Vec<Shape>),
}

impl Shape {
    pub(super) fn from_faces(faces: Vec<Vec<Vertex>>) -> Shape {
        Shape::MultiPolygon(faces.into_iter().map(|ring| vec![ring]).collect())
    }

    pub(super) fn merged(mut shapes: Vec<Shape>) -> Option<Shape> {
        // gdal's SimplifyBlockGeometry, except that it cuts a polygon inside another one out as a hole
        if shapes.len() < 2 {
            return shapes.pop();
        }
        if shapes.iter().all(|shape| matches!(shape, Shape::Point(_))) {
            return Some(Shape::MultiPoint(
                shapes
                    .into_iter()
                    .filter_map(|shape| match shape {
                        Shape::Point(vertex) => Some(vertex),
                        _ => None,
                    })
                    .collect(),
            ));
        }
        if shapes.iter().all(|shape| matches!(shape, Shape::Line(_))) {
            return Some(Shape::MultiLine(
                shapes
                    .into_iter()
                    .filter_map(|shape| match shape {
                        Shape::Line(line) => Some(line),
                        _ => None,
                    })
                    .collect(),
            ));
        }
        if shapes
            .iter()
            .all(|shape| matches!(shape, Shape::Polygon(_)))
        {
            return Some(Shape::MultiPolygon(
                shapes
                    .into_iter()
                    .filter_map(|shape| match shape {
                        Shape::Polygon(rings) => Some(rings),
                        _ => None,
                    })
                    .collect(),
            ));
        }
        Some(Shape::Collection(shapes))
    }

    pub(super) fn map_vertices(&mut self, change: &impl Fn(&mut Vertex)) {
        let change_lines = |lines: &mut Vec<Vec<Vertex>>| {
            lines.iter_mut().flatten().for_each(change);
        };
        match self {
            Shape::Point(vertex) => change(vertex),
            Shape::Line(line) | Shape::MultiPoint(line) => line.iter_mut().for_each(change),
            Shape::Polygon(lines) | Shape::MultiLine(lines) => change_lines(lines),
            Shape::MultiPolygon(polygons) => polygons.iter_mut().for_each(change_lines),
            Shape::Collection(shapes) => shapes
                .iter_mut()
                .for_each(|shape| shape.map_vertices(change)),
        }
    }

    fn lines(&self) -> Vec<&[Vertex]> {
        match self {
            Shape::Point(vertex) => vec![std::slice::from_ref(vertex)],
            Shape::Line(line) | Shape::MultiPoint(line) => vec![line],
            Shape::Polygon(lines) | Shape::MultiLine(lines) => {
                lines.iter().map(Vec::as_slice).collect()
            }
            Shape::MultiPolygon(polygons) => polygons.iter().flatten().map(Vec::as_slice).collect(),
            Shape::Collection(shapes) => shapes.iter().flat_map(Shape::lines).collect(),
        }
    }

    pub(super) fn vertex_count(&self) -> usize {
        self.lines().into_iter().map(<[Vertex]>::len).sum()
    }

    pub(super) fn is_finite(&self) -> bool {
        self.lines()
            .into_iter()
            .flatten()
            .flatten()
            .all(|part| part.is_finite())
    }

    pub(super) fn into_feature_geometry(self) -> Option<FeatureGeometry> {
        // a dxf leader or hatch can have no vertex at all, which gdal gives an empty geometry
        if self.vertex_count() == 0 {
            return None;
        }
        Some(match self {
            Shape::Point(vertex) => FeatureGeometry::Point(Point(vertex.xy())),
            Shape::Line(line) => FeatureGeometry::LineString(LineString::new(flat(&line))),
            Shape::Polygon(rings) => FeatureGeometry::Polygon(polygon(&rings)),
            Shape::MultiPoint(vertices) => FeatureGeometry::MultiPoint(MultiPoint::new(
                vertices.iter().map(|vertex| Point(vertex.xy())).collect(),
            )),
            Shape::MultiLine(lines) => FeatureGeometry::MultiLineString(MultiLineString::new(
                lines
                    .iter()
                    .map(|line| LineString::new(flat(line)))
                    .collect(),
            )),
            Shape::MultiPolygon(polygons) => FeatureGeometry::MultiPolygon(MultiPolygon::new(
                polygons.iter().map(|rings| polygon(rings)).collect(),
            )),
            Shape::Collection(shapes) => FeatureGeometry::GeometryCollection(
                shapes
                    .into_iter()
                    .filter_map(Shape::into_feature_geometry)
                    .collect(),
            ),
        })
    }
}

fn flat(line: &[Vertex]) -> Vec<Coord> {
    line.iter().map(RingVertex::xy).collect()
}

fn polygon(rings: &[Vec<Vertex>]) -> Polygon {
    let mut rings = rings.iter().map(|ring| Ring::new(flat(ring)));
    let exterior = rings
        .next()
        .expect("every dxf polygon is built from a ring");
    Polygon::new(exterior, rings.collect())
}

pub(super) fn close_ring(ring: &mut Vec<Vertex>) {
    if ring.first() != ring.last() {
        ring.push(ring[0]);
    }
}

pub(super) struct ObjectAxes {
    x: Vertex,
    y: Vertex,
    z: Vertex,
}

impl ObjectAxes {
    pub(super) fn from_extrusion(extrusion: Vertex) -> ObjectAxes {
        // the dxf reference's arbitrary axis algorithm, 1/64 is its cutoff
        let z = unit(extrusion);
        let near_world_z = z[0].abs() < 1.0 / 64.0 && z[1].abs() < 1.0 / 64.0;
        let x = unit(if near_world_z {
            cross([0.0, 1.0, 0.0], z)
        } else {
            cross(WORLD_Z, z)
        });
        ObjectAxes {
            x,
            y: unit(cross(z, x)),
            z,
        }
    }

    pub(super) fn to_world(&self, vertex: Vertex) -> Vertex {
        let [x, y, z] = vertex;
        [0, 1, 2].map(|axis| x * self.x[axis] + y * self.y[axis] + z * self.z[axis])
    }

    pub(super) fn to_object(&self, vertex: Vertex) -> Vertex {
        [self.x, self.y, self.z].map(|axis| dot(vertex, axis))
    }
}

fn unit(vector: Vertex) -> Vertex {
    let length = length(vector);
    vector.map(|part| part / length)
}

pub(super) fn length(vector: Vertex) -> f64 {
    dot(vector, vector).sqrt()
}

fn dot(a: Vertex, b: Vertex) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vertex, b: Vertex) -> Vertex {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

pub(super) fn plus(a: Vertex, b: Vertex) -> Vertex {
    [a[0] + b[0], a[1] + b[1], a[2] + b[2]]
}

pub(super) fn minus(a: Vertex, b: Vertex) -> Vertex {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

pub(super) fn scaled(vector: Vertex, factor: f64) -> Vertex {
    vector.map(|part| part * factor)
}

pub(super) fn plan_distance(a: Vertex, b: Vertex) -> f64 {
    ((b[0] - a[0]) * (b[0] - a[0]) + (b[1] - a[1]) * (b[1] - a[1])).sqrt()
}
