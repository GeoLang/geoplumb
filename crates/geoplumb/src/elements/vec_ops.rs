//! window-local vector to vector elements: property filter, schema map,
//! computed columns and boundary clip. each works fragment by fragment and never widens its
//! request, so chunked output equals whole-window output and none of them
//! needs a halo

use std::collections::{BTreeMap, HashMap};

use crate::caps::{CapsPattern, CapsSet, Constraint, VectorPattern};
use crate::chunk::{Chunk, VectorChunk, VectorFeature};
use crate::element::Transform;
use crate::error::{Error, Result};
use crate::spill::{Fnv1a, write_polygon};
use crate::window::WindowReq;
use serde_json::Value;
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{MultiPolygon, Polygon, clip_to_boundary};

fn vector_identity() -> Constraint {
    Constraint::Identity(CapsSet::one(CapsPattern::Vector(VectorPattern::default())))
}

/// the plan is identity and the grid is unchanged, so the input chunk covers
/// exactly `out` and the fragments need no re-clipping
fn same_window(out: &WindowReq, input: &VectorChunk, features: Vec<VectorFeature>) -> Chunk {
    Chunk::Vector(VectorChunk::new(
        features,
        out.bbox,
        out.resolution,
        input.crs.clone(),
    ))
}

/// keep the fragments whose property equals a value. strings, integers and
/// bools compare exactly, floats within an epsilon, and a missing property
/// or a type mismatch drops the feature
pub struct VecFilter {
    pub field: String,
    pub equals: Value,
}

impl VecFilter {
    pub fn new(field: impl Into<String>, equals: Value) -> Self {
        VecFilter {
            field: field.into(),
            equals,
        }
    }

    fn keeps(&self, properties: &HashMap<String, Value>) -> bool {
        match (properties.get(&self.field), &self.equals) {
            (Some(Value::String(a)), Value::String(b)) => a == b,
            (Some(Value::Bool(a)), Value::Bool(b)) => a == b,
            (Some(Value::Number(a)), Value::Number(b)) => match (a.as_i64(), b.as_i64()) {
                (Some(x), Some(y)) => x == y,
                (None, None) => match (a.as_f64(), b.as_f64()) {
                    (Some(x), Some(y)) => (x - y).abs() < f64::EPSILON,
                    _ => false,
                },
                _ => false,
            },
            _ => false,
        }
    }
}

impl Transform for VecFilter {
    fn identity(&self) -> String {
        format!("VecFilter field={:?} equals={}", self.field, self.equals)
    }

    fn constraint(&self) -> Constraint {
        vector_identity()
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.vector()?;
        let features = input
            .features
            .iter()
            .filter(|f| self.keeps(&f.properties))
            .cloned()
            .collect();
        Ok(same_window(out, input, features))
    }
}

/// property rewrite: drop first, then rename what survives, then add the
/// defaults a fragment does not already carry. geometry is untouched
#[derive(Default)]
pub struct VecSchema {
    pub rename: HashMap<String, String>,
    pub drop: Vec<String>,
    pub add: HashMap<String, Value>,
}

impl VecSchema {
    fn map(&self, properties: &HashMap<String, Value>) -> HashMap<String, Value> {
        let mut mapped: HashMap<String, Value> = properties
            .iter()
            .filter(|(k, _)| !self.drop.contains(k))
            .map(|(k, v)| {
                let key = self.rename.get(k).unwrap_or(k);
                (key.clone(), v.clone())
            })
            .collect();
        for (k, v) in &self.add {
            mapped.entry(k.clone()).or_insert_with(|| v.clone());
        }
        mapped
    }
}

impl Transform for VecSchema {
    fn identity(&self) -> String {
        let rename: BTreeMap<_, _> = self.rename.iter().collect();
        let add: BTreeMap<_, _> = self.add.iter().map(|(k, v)| (k, v.to_string())).collect();
        format!(
            "VecSchema rename={rename:?} drop={:?} add={add:?}",
            self.drop
        )
    }

    fn constraint(&self) -> Constraint {
        vector_identity()
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.vector()?;
        let features = input
            .features
            .iter()
            .map(|f| VectorFeature {
                id: f.id,
                geometry: f.geometry.clone(),
                properties: self.map(&f.properties),
            })
            .collect();
        Ok(same_window(out, input, features))
    }
}

#[derive(Clone, Copy, Debug)]
pub enum ArithmeticOperator {
    Multiply,
    Divide,
    Add,
    Subtract,
}

impl ArithmeticOperator {
    fn apply(self, value: f64, operand: f64) -> f64 {
        match self {
            ArithmeticOperator::Multiply => value * operand,
            ArithmeticOperator::Divide if operand == 0.0 => 0.0,
            ArithmeticOperator::Divide => value / operand,
            ArithmeticOperator::Add => value + operand,
            ArithmeticOperator::Subtract => value - operand,
        }
    }
}

#[derive(Debug)]
pub enum Expression {
    Area,
    Length,
    VertexCount,
    GeometryType,
    Property(String),
    Arithmetic {
        left: Box<Expression>,
        operator: ArithmeticOperator,
        operand: f64,
    },
    Literal(String),
}

fn arithmetic_left(text: &str) -> Expression {
    match Expression::parse(text) {
        left @ (Expression::Area | Expression::Length | Expression::VertexCount) => left,
        _ => Expression::Property(text.to_string()),
    }
}

fn arithmetic(text: &str) -> Option<Expression> {
    for (symbol, operator) in [
        ('*', ArithmeticOperator::Multiply),
        ('/', ArithmeticOperator::Divide),
        ('+', ArithmeticOperator::Add),
        ('-', ArithmeticOperator::Subtract),
    ] {
        if let Some(position) = text.rfind(symbol) {
            let operand = text[position + 1..].trim().parse().ok()?;
            return Some(Expression::Arithmetic {
                left: Box::new(arithmetic_left(text[..position].trim())),
                operator,
                operand,
            });
        }
    }
    None
}

fn json_number(value: f64) -> Result<Value> {
    serde_json::Number::from_f64(value)
        .map(Value::Number)
        .ok_or_else(|| Error::Expression(format!("{value} has no json number")))
}

fn polygon_vertex_count(polygon: &Polygon) -> usize {
    polygon.exterior().coords().len()
        + polygon
            .interiors()
            .iter()
            .map(|ring| ring.coords().len())
            .sum::<usize>()
}

fn vertex_count(geometry: &FeatureGeometry) -> usize {
    match geometry {
        FeatureGeometry::Point(_) => 1,
        FeatureGeometry::LineString(line) => line.coords().len(),
        FeatureGeometry::Polygon(polygon) => polygon_vertex_count(polygon),
        FeatureGeometry::MultiPoint(points) => points.points().len(),
        FeatureGeometry::MultiLineString(lines) => lines
            .linestrings()
            .iter()
            .map(|line| line.coords().len())
            .sum(),
        FeatureGeometry::MultiPolygon(polygons) => {
            polygons.polygons().iter().map(polygon_vertex_count).sum()
        }
        FeatureGeometry::GeometryCollection(_) => 0,
    }
}

fn geometry_type(geometry: &FeatureGeometry) -> &'static str {
    match geometry {
        FeatureGeometry::Point(_) => "Point",
        FeatureGeometry::LineString(_) => "LineString",
        FeatureGeometry::Polygon(_) => "Polygon",
        FeatureGeometry::MultiPoint(_) => "MultiPoint",
        FeatureGeometry::MultiLineString(_) => "MultiLineString",
        FeatureGeometry::MultiPolygon(_) => "MultiPolygon",
        FeatureGeometry::GeometryCollection(_) => "Unknown",
    }
}

impl Expression {
    pub fn parse(text: &str) -> Expression {
        let text = text.trim();
        match text {
            "$area" => Expression::Area,
            "$length" => Expression::Length,
            "$num_vertices" => Expression::VertexCount,
            "$geom_type" => Expression::GeometryType,
            _ => match text.strip_prefix("$prop.") {
                Some(field) => Expression::Property(field.to_string()),
                None => arithmetic(text).unwrap_or_else(|| Expression::Literal(text.to_string())),
            },
        }
    }

    pub fn reads_geometry(&self) -> bool {
        match self {
            Expression::Area
            | Expression::Length
            | Expression::VertexCount
            | Expression::GeometryType => true,
            Expression::Arithmetic { left, .. } => left.reads_geometry(),
            Expression::Property(_) | Expression::Literal(_) => false,
        }
    }

    pub fn evaluate(
        &self,
        geometry: &FeatureGeometry,
        properties: &HashMap<String, Value>,
    ) -> Result<Value> {
        match self {
            Expression::Area => json_number(match geometry {
                FeatureGeometry::Polygon(polygon) => polygon.area(),
                FeatureGeometry::MultiPolygon(polygons) => polygons.area(),
                _ => 0.0,
            }),
            Expression::Length => json_number(match geometry {
                FeatureGeometry::LineString(line) => line.length(),
                FeatureGeometry::MultiLineString(lines) => lines.length(),
                _ => 0.0,
            }),
            Expression::VertexCount => Ok(vertex_count(geometry).into()),
            Expression::GeometryType => Ok(geometry_type(geometry).into()),
            Expression::Property(field) => {
                Ok(properties.get(field).cloned().unwrap_or(Value::Null))
            }
            Expression::Arithmetic {
                left,
                operator,
                operand,
            } => match left.evaluate(geometry, properties)?.as_f64() {
                Some(value) => json_number(operator.apply(value, *operand)),
                None => Ok(Value::Null),
            },
            Expression::Literal(text) => Ok(text.as_str().into()),
        }
    }
}

pub struct VecExpression {
    columns: Vec<(String, Expression)>,
}

impl VecExpression {
    pub fn new(mut columns: Vec<(String, Expression)>) -> Result<Self> {
        if let Some((column, expression)) = columns.iter().find(|(_, e)| e.reads_geometry()) {
            return Err(Error::Expression(format!(
                "column '{column}' is {expression:?}, which measures the whole feature and a \
                 fragment holds only part of it"
            )));
        }
        columns.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(VecExpression { columns })
    }
}

impl Transform for VecExpression {
    fn identity(&self) -> String {
        format!("VecExpression columns={:?}", self.columns)
    }

    fn constraint(&self) -> Constraint {
        vector_identity()
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.vector()?;
        let features = input
            .features
            .iter()
            .map(|f| {
                let mut properties = f.properties.clone();
                for (column, expression) in &self.columns {
                    properties.insert(
                        column.clone(),
                        expression.evaluate(&f.geometry, &f.properties)?,
                    );
                }
                Ok(VectorFeature {
                    id: f.id,
                    geometry: f.geometry.clone(),
                    properties,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(same_window(out, input, features))
    }
}

/// intersect every fragment with a static boundary, the cut itself topoi's
/// `clip_to_boundary`. the result is a subset of the fragment, so tile
/// splitting commutes with the clip and no halo is needed. fragments
/// reduced to nothing are dropped
pub struct VecClip {
    pub boundary: MultiPolygon,
}

impl Transform for VecClip {
    fn identity(&self) -> String {
        let mut digest = Fnv1a::new();
        for polygon in self.boundary.polygons() {
            write_polygon(&mut digest, polygon).expect("hashing never fails");
        }
        format!(
            "VecClip polygons={} boundary={:016x}",
            self.boundary.polygons().len(),
            digest.finish()
        )
    }

    fn constraint(&self) -> Constraint {
        vector_identity()
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.vector()?;
        let features = input
            .features
            .iter()
            .filter_map(|f| {
                clip_to_boundary(&f.geometry, &self.boundary).map(|geometry| VectorFeature {
                    id: f.id,
                    geometry,
                    properties: f.properties.clone(),
                })
            })
            .collect();
        Ok(same_window(out, input, features))
    }
}
