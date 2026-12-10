use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

use super::ogr_text::{gdal_atof, ogr_fast_atof};
use super::xml::Element;

// gdal's GMLHandler reads these elements, by their name without a namespace prefix, as geometries
pub(crate) const GEOMETRY_ELEMENTS: [&str; 28] = [
    "BoundingBox",
    "CompositeCurve",
    "CompositeSurface",
    "Shell",
    "Curve",
    "GeometryCollection",
    "LineString",
    "MultiCurve",
    "MultiGeometry",
    "MultiLineString",
    "MultiPoint",
    "MultiPolygon",
    "MultiSurface",
    "Point",
    "Polygon",
    "PolygonPatch",
    "PolyhedralSurface",
    "SimplePolygon",
    "SimpleRectangle",
    "SimpleTriangle",
    "SimpleMultiPoint",
    "Solid",
    "Surface",
    "Tin",
    "TopoCurve",
    "TopoSurface",
    "Triangle",
    "TriangulatedSurface",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GeometryType {
    Point,
    LineString,
    Polygon,
    MultiPoint,
    MultiLineString,
    MultiPolygon,
    GeometryCollection,
}

impl GeometryType {
    pub(crate) fn ogr_name(self) -> &'static str {
        match self {
            GeometryType::Point => "Point",
            GeometryType::LineString => "LineString",
            GeometryType::Polygon => "Polygon",
            GeometryType::MultiPoint => "MultiPoint",
            GeometryType::MultiLineString => "MultiLineString",
            GeometryType::MultiPolygon => "MultiPolygon",
            GeometryType::GeometryCollection => "GeometryCollection",
        }
    }

    fn is_collection(self) -> bool {
        matches!(
            self,
            GeometryType::MultiPoint
                | GeometryType::MultiLineString
                | GeometryType::MultiPolygon
                | GeometryType::GeometryCollection
        )
    }
}

#[derive(Debug, Clone)]
pub(crate) enum Geometry {
    Point(Option<Coord>),
    Line { coords: Vec<Coord>, ring: bool },
    Polygon(Vec<Vec<Coord>>),
    MultiPoint(Vec<Option<Coord>>),
    MultiLineString(Vec<Vec<Coord>>),
    MultiPolygon(Vec<Vec<Vec<Coord>>>),
    Collection(Vec<Geometry>),
}

impl Geometry {
    pub(crate) fn geometry_type(&self) -> GeometryType {
        match self {
            Geometry::Point(_) => GeometryType::Point,
            Geometry::Line { .. } => GeometryType::LineString,
            Geometry::Polygon(_) => GeometryType::Polygon,
            Geometry::MultiPoint(_) => GeometryType::MultiPoint,
            Geometry::MultiLineString(_) => GeometryType::MultiLineString,
            Geometry::MultiPolygon(_) => GeometryType::MultiPolygon,
            Geometry::Collection(_) => GeometryType::GeometryCollection,
        }
    }

    pub(crate) fn swap_xy(&mut self) {
        let swap = |coord: &mut Coord| std::mem::swap(&mut coord.x, &mut coord.y);
        match self {
            Geometry::Point(point) => point.iter_mut().for_each(swap),
            Geometry::Line { coords, .. } => coords.iter_mut().for_each(swap),
            Geometry::Polygon(rings) | Geometry::MultiLineString(rings) => {
                rings.iter_mut().flatten().for_each(swap)
            }
            Geometry::MultiPoint(points) => points.iter_mut().flatten().for_each(swap),
            Geometry::MultiPolygon(polygons) => {
                polygons.iter_mut().flatten().flatten().for_each(swap)
            }
            Geometry::Collection(members) => members.iter_mut().for_each(Geometry::swap_xy),
        }
    }

    pub(crate) fn force_to(self, layer_type: Option<GeometryType>) -> Geometry {
        // ogr's forceTo, which the GML layer applies to fit each geometry to the layer's type
        if layer_type != Some(GeometryType::GeometryCollection) {
            return self;
        }
        match self {
            Geometry::MultiPoint(points) => {
                Geometry::Collection(points.into_iter().map(Geometry::Point).collect())
            }
            Geometry::MultiLineString(lines) => Geometry::Collection(
                lines
                    .into_iter()
                    .map(|coords| Geometry::Line {
                        coords,
                        ring: false,
                    })
                    .collect(),
            ),
            Geometry::MultiPolygon(polygons) => {
                Geometry::Collection(polygons.into_iter().map(Geometry::Polygon).collect())
            }
            collection @ Geometry::Collection(_) => collection,
            single => Geometry::Collection(vec![single]),
        }
    }

    pub(crate) fn into_feature_geometry(self) -> Option<FeatureGeometry> {
        // topoi has no empty geometry, so empty geometries become none and empty parts are left out
        let polygon = |rings: Vec<Vec<Coord>>| {
            let mut rings = rings.into_iter().map(Ring::new);
            let exterior = rings.next().filter(|ring| !ring.coords().is_empty())?;
            Some(Polygon::new(exterior, rings.collect()))
        };
        match self {
            Geometry::Point(point) => point.map(|coord| FeatureGeometry::Point(Point(coord))),
            Geometry::Line { coords, .. } => {
                (!coords.is_empty()).then(|| FeatureGeometry::LineString(LineString::new(coords)))
            }
            Geometry::Polygon(rings) => polygon(rings).map(FeatureGeometry::Polygon),
            Geometry::MultiPoint(points) => {
                let points: Vec<Point> = points.into_iter().flatten().map(Point).collect();
                (!points.is_empty()).then(|| FeatureGeometry::MultiPoint(MultiPoint::new(points)))
            }
            Geometry::MultiLineString(lines) => {
                let lines: Vec<LineString> = lines
                    .into_iter()
                    .filter(|line| !line.is_empty())
                    .map(LineString::new)
                    .collect();
                (!lines.is_empty())
                    .then(|| FeatureGeometry::MultiLineString(MultiLineString::new(lines)))
            }
            Geometry::MultiPolygon(polygons) => {
                let polygons: Vec<Polygon> = polygons.into_iter().filter_map(polygon).collect();
                (!polygons.is_empty())
                    .then(|| FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons)))
            }
            Geometry::Collection(members) => {
                let members: Vec<FeatureGeometry> = members
                    .into_iter()
                    .filter_map(Geometry::into_feature_geometry)
                    .collect();
                (!members.is_empty()).then_some(FeatureGeometry::GeometryCollection(members))
            }
        }
    }
}

pub(crate) fn merge_geometry_types(
    main: Option<GeometryType>,
    extra: GeometryType,
) -> Option<GeometryType> {
    // ogr's OGRMergeGeometryTypesEx as the GML reader calls it, for the types the reader builds
    let main = main?;
    if main == extra {
        return Some(main);
    }
    match (main, extra) {
        (GeometryType::GeometryCollection, other) | (other, GeometryType::GeometryCollection)
            if other.is_collection() =>
        {
            Some(GeometryType::GeometryCollection)
        }
        _ => None,
    }
}

pub(crate) struct GeometryReader<'a> {
    pub(crate) srs_dimension_if_missing: Option<i64>,
    pub(crate) axis_count: &'a dyn Fn(&str) -> Option<usize>,
    pub(crate) has_z: bool,
}

fn bare_name_is(element: &Element, name: &str) -> bool {
    element.name.eq_ignore_ascii_case(name)
}

fn bare_child<'e>(element: &'e Element, name: &str) -> Option<&'e Element> {
    element
        .children
        .iter()
        .find(|child| bare_name_is(child, name))
}

fn element_text(element: &Element) -> Option<&str> {
    // gdal's handler drops leading whitespace and keeps no text node for whitespace alone
    let text = element.text.trim_start_matches([' ', '\n', '\r', '\t']);
    (!text.is_empty()).then_some(text)
}

fn coordinate_tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(['\n', '\r', '\t', ' ', ','])
        .filter(|token| !token.is_empty())
}

fn c_atoi(text: &str) -> i64 {
    super::ogr_text::gdal_atoll(text).clamp(i64::from(i32::MIN), i64::from(i32::MAX))
}

const MAX_RECURSION: usize = 32;

#[derive(Clone, Copy)]
struct Context<'s> {
    level: usize,
    srs_dimension: i64,
    srs_name: Option<&'s str>,
}

enum Coordinates {
    Points(Vec<(Coord, bool)>),
    Empty,
}

fn single_char_attribute(element: &Element, name: &str) -> Result<Option<char>, String> {
    let Some(value) = element.qualified_attribute(name) else {
        return Ok(None);
    };
    let mut characters = value.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) if !character.is_ascii_digit() => Ok(Some(character)),
        _ => Err(format!("Wrong value for {name} attribute")),
    }
}

fn atof_with_decimal(text: &str, decimal: char) -> f64 {
    if decimal == '.' {
        return ogr_fast_atof(text);
    }
    let number: String = text
        .chars()
        .take_while(|character| {
            character.is_ascii_digit()
                || matches!(character, '+' | '-' | 'e' | 'E')
                || *character == decimal
        })
        .map(|character| if character == decimal { '.' } else { character })
        .collect();
    gdal_atof(&number)
}

fn parse_coordinates_element(coordinates: &Element) -> Result<Coordinates, String> {
    let decimal = single_char_attribute(coordinates, "decimal")?.unwrap_or('.');
    let cs_attribute = single_char_attribute(coordinates, "cs")?;
    let mut cs = cs_attribute.unwrap_or(',');
    let mut ts = single_char_attribute(coordinates, "ts")?.unwrap_or(' ');
    let Some(text) = element_text(coordinates) else {
        return Ok(Coordinates::Empty);
    };
    let text = text.trim_start_matches(|character: char| {
        character.is_ascii_whitespace() || character == '\u{b}'
    });
    let is_space =
        |character: char| matches!(character, ' ' | '\t' | '\n' | '\r' | '\u{b}' | '\u{c}');
    let mut rest = text;
    let mut points = Vec::new();
    while !rest.is_empty() {
        let x = atof_with_decimal(rest, decimal);
        let end = rest
            .find(|character: char| character == cs || is_space(character))
            .ok_or("Corrupt <coordinates> value.")?;
        let separator = rest[end..]
            .chars()
            .next()
            .expect("find stopped on a character");
        if cs == ',' && cs_attribute.is_none() && is_space(separator) {
            // gdal reads tuples separated by commas and coordinates by spaces, found in the wild, this way
            cs = ' ';
            ts = ',';
        }
        rest = &rest[end + separator.len_utf8()..];
        let y = atof_with_decimal(rest, decimal);
        let stop = |character: char| character == cs || character == ts || is_space(character);
        rest = &rest[rest.find(stop).unwrap_or(rest.len())..];
        let mut three_dimensional = false;
        if let Some(after) = rest.strip_prefix(cs) {
            rest = after;
            three_dimensional = true;
            rest = &rest[rest.find(stop).unwrap_or(rest.len())..];
        }
        if let Some(after) = rest.strip_prefix(ts) {
            rest = after;
        }
        rest = rest.trim_start_matches(is_space);
        points.push((Coord::new(x, y), three_dimensional));
    }
    Ok(Coordinates::Points(points))
}

impl GeometryReader<'_> {
    pub(crate) fn read(&mut self, element: &Element) -> Result<Geometry, String> {
        self.geometry(
            element,
            Context {
                level: 0,
                srs_dimension: 0,
                srs_name: None,
            },
        )
    }

    fn parse_coordinates(
        &mut self,
        element: &Element,
        context: Context<'_>,
    ) -> Result<Coordinates, String> {
        if let Some(coordinates) = bare_child(element, "coordinates") {
            return parse_coordinates_element(coordinates);
        }
        let mut points = Vec::new();
        for child in &element.children {
            if bare_name_is(child, "pointProperty") {
                for point in child.children.iter().filter(|point| {
                    bare_name_is(point, "Point") || bare_name_is(point, "ElevatedPoint")
                }) {
                    // gdal skips a point property whose point does not parse as one coordinate
                    if let Ok(Coordinates::Points(found)) = self.parse_coordinates(point, context)
                        && found.len() == 1
                    {
                        points.extend(found);
                    }
                }
                continue;
            }
            if !bare_name_is(child, "pos") {
                continue;
            }
            let Some(text) = element_text(child) else {
                return Ok(Coordinates::Empty);
            };
            let tokens: Vec<&str> = coordinate_tokens(text).take(3).collect();
            if tokens.len() < 2 {
                return Err(format!(
                    "Did not get 2+ values in <gml:pos>{text}</gml:pos> tuple."
                ));
            }
            points.push((
                Coord::new(ogr_fast_atof(tokens[0]), ogr_fast_atof(tokens[1])),
                tokens.len() == 3,
            ));
        }
        if !points.is_empty() {
            return Ok(Coordinates::Points(points));
        }
        if let Some(pos_list) = bare_child(element, "posList") {
            let dimension = pos_list
                .qualified_attribute("srsDimension")
                .map(c_atoi)
                .or(self.srs_dimension_if_missing)
                .or_else(|| element.qualified_attribute("srsDimension").map(c_atoi))
                .or((context.srs_dimension != 0).then_some(context.srs_dimension))
                .unwrap_or(2);
            if dimension != 2 && dimension != 3 {
                return Err(format!("srsDimension = {dimension} not supported"));
            }
            let Some(text) = element_text(pos_list) else {
                return Ok(Coordinates::Empty);
            };
            let tokens: Vec<&str> = coordinate_tokens(text).collect();
            let dimension = dimension as usize;
            if tokens.is_empty() || !tokens.len().is_multiple_of(dimension) {
                return Err(format!(
                    "Did not get at least {dimension} values or invalid number of set of coordinates \
                     <gml:posList>{text}</gml:posList>"
                ));
            }
            return Ok(Coordinates::Points(
                tokens
                    .chunks(dimension)
                    .map(|tuple| {
                        (
                            Coord::new(ogr_fast_atof(tuple[0]), ogr_fast_atof(tuple[1])),
                            dimension == 3,
                        )
                    })
                    .collect(),
            ));
        }
        for coord in element
            .children
            .iter()
            .filter(|child| bare_name_is(child, "coord"))
        {
            let value = |name: &str| bare_child(coord, name).map(element_text);
            let (Some(Some(x)), Some(Some(y))) = (value("X"), value("Y")) else {
                return Err("Corrupt <coord> element, missing <X> or <Y> element?".to_string());
            };
            let z = match value("Z") {
                Some(None) => {
                    return Err("Corrupt <coord> element, missing <X> or <Y> element?".to_string());
                }
                Some(Some(_)) => true,
                None => false,
            };
            points.push((Coord::new(ogr_fast_atof(x), ogr_fast_atof(y)), z));
        }
        if points.is_empty() {
            return Err(format!("<{}> has no coordinates", element.qualified_name));
        }
        Ok(Coordinates::Points(points))
    }

    fn coords(&mut self, element: &Element, context: Context<'_>) -> Result<Vec<Coord>, String> {
        Ok(match self.parse_coordinates(element, context)? {
            Coordinates::Empty => Vec::new(),
            Coordinates::Points(points) => {
                self.has_z |= points
                    .iter()
                    .any(|(_, three_dimensional)| *three_dimensional);
                points.into_iter().map(|(coord, _)| coord).collect()
            }
        })
    }

    fn curve(
        &mut self,
        element: &Element,
        context: Context<'_>,
        what: &str,
    ) -> Result<Vec<Coord>, String> {
        match self.geometry(element, context)? {
            Geometry::Line { coords, .. } => Ok(coords),
            other => Err(format!(
                "{what}: got a {} geometry instead of a curve",
                other.geometry_type().ogr_name()
            )),
        }
    }

    fn ring(
        &mut self,
        element: &Element,
        context: Context<'_>,
        what: &str,
    ) -> Result<Vec<Coord>, String> {
        // ogr's CastToLinearRing refuses an open line
        match self.geometry(element, context)? {
            Geometry::Line { coords, ring: true } => Ok(coords),
            Geometry::Line {
                coords,
                ring: false,
            } => {
                if coords.len() < 2 || coords.first() != coords.last() {
                    return Err("Cannot convert non-closed linestring to linearring".to_string());
                }
                Ok(coords)
            }
            other => Err(format!(
                "{what}: got a {} geometry instead of a ring",
                other.geometry_type().ogr_name()
            )),
        }
    }

    fn polygon(
        &mut self,
        element: &Element,
        context: Context<'_>,
    ) -> Result<Vec<Vec<Coord>>, String> {
        let exterior = bare_child(element, "outerBoundaryIs")
            .or_else(|| bare_child(element, "exterior"))
            .and_then(|boundary| boundary.children.first());
        let Some(exterior) = exterior else {
            return Ok(Vec::new());
        };
        let mut rings = vec![self.ring(exterior, context, "exterior ring")?];
        for boundary in element.children.iter().filter(|child| {
            bare_name_is(child, "innerBoundaryIs") || bare_name_is(child, "interior")
        }) {
            let ring = boundary.children.first().ok_or("Invalid interior ring")?;
            rings.push(self.ring(ring, context, "interior ring")?);
        }
        Ok(rings)
    }

    fn join(curves: Vec<Vec<Coord>>) -> Result<Vec<Coord>, String> {
        // ogr's OGRCompoundCurve joins curves whose ends meet within a relative 1e-14
        let mut joined: Vec<Coord> = Vec::new();
        for (index, curve) in curves.into_iter().enumerate() {
            if index == 0 {
                joined = curve;
                continue;
            }
            let (Some(end), Some(start)) = (joined.last(), curve.first()) else {
                return Err("Non contiguous curves".to_string());
            };
            let apart = |a: f64, b: f64| (a - b).abs() > a.abs() * 1e-14;
            if apart(end.x, start.x) || apart(end.y, start.y) {
                return Err("Non contiguous curves".to_string());
            }
            joined.extend_from_slice(&curve[1..]);
        }
        Ok(joined)
    }

    fn member_curves(
        &mut self,
        element: &Element,
        context: Context<'_>,
        what: &str,
    ) -> Result<Vec<Vec<Coord>>, String> {
        let mut curves = Vec::new();
        for child in &element.children {
            if bare_name_is(child, "curveMember") {
                if let Some(curve) = child.children.first() {
                    curves.push(self.curve(curve, context, what)?);
                }
            } else if bare_name_is(child, "curveMembers") {
                for curve in &child.children {
                    curves.push(self.curve(curve, context, what)?);
                }
            }
        }
        Ok(curves)
    }

    fn polygons_of_member(member: Geometry, what: &str) -> Result<Vec<Vec<Vec<Coord>>>, String> {
        match member {
            Geometry::Polygon(rings) => Ok(vec![rings]),
            Geometry::MultiPolygon(polygons) => Ok(polygons),
            other => Err(format!(
                "Got {} geometry as {what}.",
                other.geometry_type().ogr_name()
            )),
        }
    }

    fn geometry(&mut self, element: &Element, context: Context<'_>) -> Result<Geometry, String> {
        let mut context = context;
        if let Some(dimension) = element.qualified_attribute("srsDimension") {
            context.srs_dimension = c_atoi(dimension);
        }
        let own_srs_name;
        if context.srs_name.is_none() {
            own_srs_name = element.qualified_attribute("srsName").map(str::to_string);
            if let Some(name) = &own_srs_name {
                if context.srs_dimension == 0
                    && let Some(count) = (self.axis_count)(name)
                {
                    context.srs_dimension = count as i64;
                }
                context.srs_name = Some(name.as_str());
            }
        }
        if context.level == MAX_RECURSION {
            return Err(format!(
                "Too many recursion levels ({MAX_RECURSION}) while parsing GML geometry."
            ));
        }
        let child_context = Context {
            level: context.level + 1,
            ..context
        };
        let name = element.name.to_ascii_lowercase();
        match name.as_str() {
            "polygon" | "polygonpatch" | "rectangle" => {
                self.polygon(element, child_context).map(Geometry::Polygon)
            }
            "linearring" => Ok(Geometry::Line {
                coords: self.coords(element, context)?,
                ring: true,
            }),
            "ring" => {
                let curves = self.member_curves(element, child_context, "Ring")?;
                let coords = Self::join(curves)?;
                if coords.len() < 2 || coords.first() != coords.last() {
                    return Err("Non-closed ring".to_string());
                }
                Ok(Geometry::Line { coords, ring: true })
            }
            "linestring" | "linestringsegment" | "geodesic" | "geodesicstring" => {
                Ok(Geometry::Line {
                    coords: self.coords(element, context)?,
                    ring: false,
                })
            }
            "pointtype" | "point" | "connectionpoint" => {
                let coords = self.coords(element, context)?;
                if coords.len() > 1 {
                    return Err("More than one coordinate for <Point> element.".to_string());
                }
                Ok(Geometry::Point(coords.first().copied()))
            }
            "boxtype" | "box" => {
                let coords = self.coords(element, context)?;
                if coords.len() < 2 {
                    return Err("a Box needs two corners".to_string());
                }
                let (low, high) = (coords[0], coords[1]);
                Ok(Geometry::Polygon(vec![vec![
                    low,
                    Coord::new(high.x, low.y),
                    high,
                    Coord::new(low.x, high.y),
                    low,
                ]]))
            }
            "envelope" | "boundingbox" => {
                let corner = |name: &str| -> Option<Vec<f64>> {
                    let text = element_text(bare_child(element, name)?)?;
                    let values: Vec<f64> = text
                        .split(' ')
                        .filter(|token| !token.is_empty())
                        .map(gdal_atof)
                        .collect();
                    (values.len() >= 2).then_some(values)
                };
                let (Some(low), Some(high)) = (corner("lowerCorner"), corner("upperCorner")) else {
                    return Err(
                        "an Envelope needs a lowerCorner and an upperCorner of two numbers"
                            .to_string(),
                    );
                };
                Ok(Geometry::Polygon(vec![vec![
                    Coord::new(low[0], low[1]),
                    Coord::new(high[0], low[1]),
                    Coord::new(high[0], high[1]),
                    Coord::new(low[0], high[1]),
                    Coord::new(low[0], low[1]),
                ]]))
            }
            "multipolygon" | "multisurface" | "shell" | "compositesurface" => {
                let mut polygons = Vec::new();
                for child in &element.children {
                    if bare_name_is(child, "polygonMember") || bare_name_is(child, "surfaceMember")
                    {
                        if let Some(surface) = child.children.first() {
                            let member = self.geometry(surface, child_context)?;
                            polygons.extend(Self::polygons_of_member(member, &child.name)?);
                        }
                    } else if bare_name_is(child, "surfaceMembers") {
                        for surface in child.children.iter().filter(|surface| {
                            [
                                "Surface",
                                "Polygon",
                                "PolygonPatch",
                                "Shell",
                                "CompositeSurface",
                            ]
                            .iter()
                            .any(|name| bare_name_is(surface, name))
                        }) {
                            let member = self.geometry(surface, child_context)?;
                            polygons.extend(Self::polygons_of_member(member, &surface.name)?);
                        }
                    }
                }
                Ok(Geometry::MultiPolygon(polygons))
            }
            "multipoint" => {
                let mut points = Vec::new();
                for child in &element.children {
                    let members: Vec<&Element> = if bare_name_is(child, "pointMember") {
                        child.children.first().into_iter().collect()
                    } else if bare_name_is(child, "pointMembers") {
                        child
                            .children
                            .iter()
                            .filter(|point| bare_name_is(point, "Point"))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    for member in members {
                        match self.geometry(member, child_context)? {
                            Geometry::Point(point) => points.push(point),
                            other => {
                                return Err(format!(
                                    "MultiPoint: Got {} geometry as pointMember instead of POINT",
                                    other.geometry_type().ogr_name()
                                ));
                            }
                        }
                    }
                }
                Ok(Geometry::MultiPoint(points))
            }
            "multilinestring" => {
                let mut lines = Vec::new();
                for child in element
                    .children
                    .iter()
                    .filter(|child| bare_name_is(child, "lineStringMember"))
                {
                    let line = child.children.first().ok_or(
                        "MultiLineString: Got NULL geometry as Member instead of LINESTRING.",
                    )?;
                    lines.push(self.curve(line, child_context, "MultiLineString")?);
                }
                Ok(Geometry::MultiLineString(lines))
            }
            "multicurve" => Ok(Geometry::MultiLineString(self.member_curves(
                element,
                child_context,
                "MultiCurve",
            )?)),
            "compositecurve" => {
                let curves = self.member_curves(element, child_context, "CompositeCurve")?;
                Ok(Geometry::Line {
                    coords: Self::join(curves)?,
                    ring: false,
                })
            }
            "curve" => {
                let segments = bare_child(element, "segments")
                    .ok_or("GML3 Curve geometry lacks segments element.")?;
                let coords = self.curve(segments, child_context, "Curve")?;
                Ok(Geometry::Line {
                    coords,
                    ring: false,
                })
            }
            "segments" => {
                let curves = element
                    .children
                    .iter()
                    .map(|segment| self.curve(segment, child_context, "segments"))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(Geometry::Line {
                    coords: Self::join(curves)?,
                    ring: false,
                })
            }
            "multigeometry" | "geometrycollection" => {
                let mut members = Vec::new();
                for child in &element.children {
                    if bare_name_is(child, "geometryMember") {
                        if let Some(member) = child.children.first() {
                            members.push(self.geometry(member, child_context)?);
                        }
                    } else if bare_name_is(child, "geometryMembers") {
                        for member in &child.children {
                            members.push(self.geometry(member, child_context)?);
                        }
                    }
                }
                Ok(Geometry::Collection(members))
            }
            "surface" => {
                let first_patch = bare_child(element, "patches")
                    .or_else(|| bare_child(element, "polygonPatches"))
                    .or_else(|| bare_child(element, "trianglePatches"))
                    .and_then(|patches| patches.children.first().map(|first| (patches, first)));
                let Some((patches, _)) = first_patch else {
                    return Ok(Geometry::Polygon(Vec::new()));
                };
                let mut polygons = Vec::new();
                for patch in &patches.children {
                    if bare_name_is(patch, "PolygonPatch") || bare_name_is(patch, "Rectangle") {
                        polygons.push(self.polygon(patch, child_context)?);
                    } else if bare_name_is(patch, "Triangle") {
                        return Err("Triangle patches are not read".to_string());
                    }
                }
                match polygons.len() {
                    0 => Err("a Surface holds no PolygonPatch".to_string()),
                    1 => Ok(Geometry::Polygon(polygons.remove(0))),
                    _ => Ok(Geometry::MultiPolygon(polygons)),
                }
            }
            "orientablecurve" => {
                let base = bare_child(element, "baseCurve")
                    .and_then(|base| base.children.first())
                    .ok_or("Missing <baseCurve> for OrientableCurve.")?;
                let mut coords = self.curve(base, child_context, "OrientableCurve")?;
                let positive = element
                    .attributes
                    .iter()
                    .find(|(key, _)| key.eq_ignore_ascii_case("orientation"))
                    .is_none_or(|(_, value)| value == "+");
                if !positive {
                    coords.reverse();
                }
                Ok(Geometry::Line {
                    coords,
                    ring: false,
                })
            }
            "orientablesurface" => {
                let base = bare_child(element, "baseSurface")
                    .and_then(|base| base.children.first())
                    .ok_or("Missing <baseSurface> for OrientableSurface.")?;
                self.geometry(base, child_context)
            }
            "simplepolygon" | "simplerectangle" => {
                let mut coords = self.coords(element, context)?;
                if let (Some(first), Some(last)) = (coords.first().copied(), coords.last())
                    && first != *last
                {
                    coords.push(first);
                }
                Ok(Geometry::Polygon(vec![coords]))
            }
            "simplemultipoint" => Ok(Geometry::MultiPoint(
                self.coords(element, context)?
                    .into_iter()
                    .map(Some)
                    .collect(),
            )),
            "arc"
            | "arcstring"
            | "circle"
            | "arcbybulge"
            | "arcbycenterpoint"
            | "circlebycenterpoint" => Err(format!(
                "<{}> is a circular arc, and arcs are not read",
                element.qualified_name
            )),
            _ => Err(format!(
                "<{}> geometries are not read",
                element.qualified_name
            )),
        }
    }
}
