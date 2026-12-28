use std::collections::HashMap;

use geoplumb::elements::VecSrc;
use geoplumb::{Bbox, Crs};
use projicio_core::{Coord3d, Transform};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry, read_geojson};
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

use crate::config::WorkAreaConfig;

const MOST_CORNERS: usize = 100_000;
pub(super) const VALUE_PROPERTY: &str = "value";

// the coordinates of a geojson multipolygon, in longitude and latitude
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<Vec<Vec<[f64; 2]>>>")]
#[schemars(extend("x-pick" = "polygons"))]
pub(super) struct Outline(#[schemars(with = "Vec<Vec<Vec<[f64; 2]>>>")] pub(super) Shapes);

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct ValuedGeometry {
    value: f64,
    #[schemars(with = "serde_json::Map<String, Value>")]
    geometry: Value,
}

// geojson geometries in longitude and latitude, a later one lies over an earlier one
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(try_from = "Vec<ValuedGeometry>")]
#[schemars(extend("x-pick" = "features"))]
pub(super) struct ValuedShapes(#[schemars(with = "Vec<ValuedGeometry>")] pub(super) Shapes);

#[derive(Debug, Clone)]
pub(super) struct Shapes {
    features: Vec<Feature>,
}

impl TryFrom<Vec<Vec<Vec<[f64; 2]>>>> for Outline {
    type Error = String;

    fn try_from(polygons: Vec<Vec<Vec<[f64; 2]>>>) -> Result<Outline, String> {
        const FEWEST_POSITIONS: usize = 4;
        if polygons.iter().any(Vec::is_empty) {
            return Err("a polygon has no ring".to_string());
        }
        let is_open =
            |ring: &Vec<[f64; 2]>| ring.len() < FEWEST_POSITIONS || ring.first() != ring.last();
        if polygons.iter().flatten().any(is_open) {
            return Err(
                "a ring takes at least four positions, and the last one is the first again"
                    .to_string(),
            );
        }
        let ring = |positions: Vec<[f64; 2]>| {
            Ring::new(
                positions
                    .into_iter()
                    .map(|[x, y]| Coord::new(x, y))
                    .collect(),
            )
        };
        let features = polygons.into_iter().map(|rings| {
            let mut rings = rings.into_iter().map(ring);
            let exterior = rings.next().expect("every polygon has a ring");
            let polygon = Polygon::new(exterior, rings.collect());
            feature(FeatureGeometry::Polygon(polygon), HashMap::new())
        });
        Shapes::new(features.collect()).map(Outline)
    }
}

impl TryFrom<Vec<ValuedGeometry>> for ValuedShapes {
    type Error = String;

    fn try_from(shapes: Vec<ValuedGeometry>) -> Result<ValuedShapes, String> {
        let shapes = shapes
            .into_iter()
            .map(|ValuedGeometry { value, geometry }| (json!({ VALUE_PROPERTY: value }), geometry));
        Shapes::read(shapes).map(ValuedShapes)
    }
}

fn feature(geometry: FeatureGeometry, properties: HashMap<String, Value>) -> Feature {
    Feature {
        id: None,
        geometry: Some(geometry),
        properties,
    }
}

pub(super) fn lines_of(geometry: &FeatureGeometry) -> Vec<&[Coord]> {
    match geometry {
        FeatureGeometry::Point(point) => vec![std::slice::from_ref(&point.0)],
        FeatureGeometry::MultiPoint(points) => {
            let points = points.points().iter();
            points.map(|point| std::slice::from_ref(&point.0)).collect()
        }
        FeatureGeometry::LineString(line) => vec![line.coords()],
        FeatureGeometry::MultiLineString(lines) => {
            lines.linestrings().iter().map(LineString::coords).collect()
        }
        FeatureGeometry::Polygon(polygon) => rings_of(polygon).map(Ring::coords).collect(),
        FeatureGeometry::MultiPolygon(polygons) => {
            let rings = polygons.polygons().iter().flat_map(rings_of);
            rings.map(Ring::coords).collect()
        }
        FeatureGeometry::GeometryCollection(members) => members.iter().flat_map(lines_of).collect(),
    }
}

fn rings_of(polygon: &Polygon) -> impl Iterator<Item = &Ring> {
    std::iter::once(polygon.exterior()).chain(polygon.interiors())
}

fn side_degrees(ends: &[Coord]) -> f64 {
    (ends[1].x - ends[0].x).hypot(ends[1].y - ends[0].y)
}

struct ToCrs {
    transform: Transform,
    longest_side_degrees: f64,
}

impl ToCrs {
    fn place(&self, longitude: f64, latitude: f64) -> Result<Coord, String> {
        self.transform
            .convert(Coord3d::new(longitude, latitude, 0.0))
            .map(|point| Coord::new(point.x, point.y))
            .map_err(|e| format!("the position {longitude}, {latitude}: {e}"))
    }

    fn line(&self, positions: &[Coord]) -> Result<Vec<Coord>, String> {
        let mut places = Vec::with_capacity(positions.len());
        for ends in positions.windows(2) {
            let (from, to) = (ends[0], ends[1]);
            let pieces = (side_degrees(ends) / self.longest_side_degrees)
                .ceil()
                .max(1.0) as usize;
            for piece in 0..pieces {
                let along = piece as f64 / pieces as f64;
                places.push(self.place(
                    from.x + along * (to.x - from.x),
                    from.y + along * (to.y - from.y),
                )?);
            }
        }
        if let Some(end) = positions.last() {
            places.push(self.place(end.x, end.y)?);
        }
        Ok(places)
    }

    fn polygon(&self, polygon: &Polygon) -> Result<Polygon, String> {
        let ring = |ring: &Ring| self.line(ring.coords()).map(Ring::new);
        let holes = polygon.interiors().iter().map(ring);
        Ok(Polygon::new(
            ring(polygon.exterior())?,
            holes.collect::<Result<_, _>>()?,
        ))
    }

    fn geometry(&self, geometry: &FeatureGeometry) -> Result<FeatureGeometry, String> {
        let point = |point: &Point| self.place(point.0.x, point.0.y).map(Point);
        let line = |line: &LineString| self.line(line.coords()).map(LineString::new);
        Ok(match geometry {
            FeatureGeometry::Point(at) => FeatureGeometry::Point(point(at)?),
            FeatureGeometry::MultiPoint(points) => {
                let points = points.points().iter().map(point);
                FeatureGeometry::MultiPoint(MultiPoint::new(points.collect::<Result<_, _>>()?))
            }
            FeatureGeometry::LineString(of) => FeatureGeometry::LineString(line(of)?),
            FeatureGeometry::MultiLineString(lines) => {
                let lines = lines.linestrings().iter().map(line);
                let lines = lines.collect::<Result<_, _>>()?;
                FeatureGeometry::MultiLineString(MultiLineString::new(lines))
            }
            FeatureGeometry::Polygon(polygon) => FeatureGeometry::Polygon(self.polygon(polygon)?),
            FeatureGeometry::MultiPolygon(polygons) => {
                let polygons = polygons.polygons().iter().map(|of| self.polygon(of));
                let polygons = polygons.collect::<Result<_, _>>()?;
                FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons))
            }
            FeatureGeometry::GeometryCollection(members) => {
                let members = members.iter().map(|member| self.geometry(member));
                FeatureGeometry::GeometryCollection(members.collect::<Result<_, _>>()?)
            }
        })
    }
}

impl Shapes {
    fn new(features: Vec<Feature>) -> Result<Shapes, String> {
        let shapes = Shapes { features };
        let corners = shapes.corners();
        if corners > MOST_CORNERS {
            return Err(format!(
                "the shapes have {corners} corners, and the most is {MOST_CORNERS}: simplify them or use fewer"
            ));
        }
        for Coord { x, y } in shapes.lines().flatten() {
            if !(x.abs() <= 180.0 && y.abs() <= 90.0) {
                return Err(format!(
                    "[{x}, {y}] is not a longitude from -180 to 180 and a latitude from -90 to 90"
                ));
            }
        }
        Ok(shapes)
    }

    // the properties and the geojson geometry of each
    pub(super) fn read(shapes: impl Iterator<Item = (Value, Value)>) -> Result<Shapes, String> {
        let features: Vec<Value> = shapes
            .map(|(properties, geometry)| {
                json!({ "type": "Feature", "properties": properties, "geometry": geometry })
            })
            .collect();
        let collection = json!({ "type": "FeatureCollection", "features": features });
        let read = read_geojson(&collection.to_string()).map_err(|e| e.to_string())?;
        if read
            .features
            .iter()
            .any(|feature| feature.geometry.is_none())
        {
            return Err("a feature has no geometry".to_string());
        }
        Shapes::new(read.features)
    }

    // in longitude and latitude
    pub(super) fn geometries(&self) -> impl Iterator<Item = &FeatureGeometry> {
        self.features.iter().filter_map(|of| of.geometry.as_ref())
    }

    // of each shape, read gave every one the property
    pub(super) fn texts<'a>(&'a self, property: &'a str) -> impl Iterator<Item = &'a str> {
        let properties = self.features.iter().map(|of| &of.properties[property]);
        properties.map(|value| value.as_str().expect("the property is a text"))
    }

    pub(super) fn geometries_in(&self, crs: &Crs) -> Result<Vec<FeatureGeometry>, String> {
        let to_crs = self.to_crs(crs)?;
        self.geometries().map(|of| to_crs.geometry(of)).collect()
    }

    fn lines(&self) -> impl Iterator<Item = &[Coord]> {
        self.geometries().flat_map(lines_of)
    }

    pub(super) fn corners(&self) -> usize {
        self.lines().map(<[Coord]>::len).sum()
    }

    fn to_crs(&self, crs: &Crs) -> Result<ToCrs, String> {
        // sides are straight in longitude and latitude, and 0.01 degrees of one bend by centimetres in another crs
        const LONGEST_SIDE_DEGREES: f64 = 0.01;
        let sides = self.lines().flat_map(|line| line.windows(2));
        let degrees_of_sides: f64 = sides.map(side_degrees).sum();
        Ok(ToCrs {
            transform: Transform::new(&Crs::wgs84().transform_input(), &crs.transform_input())
                .map_err(|e| e.to_string())?,
            longest_side_degrees: LONGEST_SIDE_DEGREES.max(degrees_of_sides / MOST_CORNERS as f64),
        })
    }

    pub(super) fn extent_in(&self, crs: &Crs) -> Result<Bbox, String> {
        let to_crs = self.to_crs(crs)?;
        let mut extent = Bbox {
            min_x: f64::INFINITY,
            min_y: f64::INFINITY,
            max_x: f64::NEG_INFINITY,
            max_y: f64::NEG_INFINITY,
        };
        for line in self.lines() {
            for Coord { x, y } in to_crs.line(line)? {
                extent = extent.union(&Bbox::new(x, y, x, y));
            }
        }
        Ok(extent)
    }

    // with the cells of the work area, which every corner of a shape is kept for
    pub(super) fn source(&self, work_area: &WorkAreaConfig) -> Result<VecSrc, String> {
        let to_crs = self.to_crs(&work_area.crs.0)?;
        let features = self
            .features
            .iter()
            .filter_map(|of| Some((of.geometry.as_ref()?, &of.properties)))
            .map(|(geometry, properties)| {
                Ok(feature(to_crs.geometry(geometry)?, properties.clone()))
            })
            .collect::<Result<_, String>>()?;
        let [west, _, _, north] = work_area.region;
        VecSrc::new(FeatureCollection { features }, work_area.crs.0.clone())
            .map(|source| source.on_grid(west, north, work_area.resolution))
            .map_err(|e| e.to_string())
    }
}
