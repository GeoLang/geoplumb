use std::collections::{BTreeSet, HashMap};
use std::path::Path;

use osmpbf::{BlobDecode, BlobReader, Element, RelMemberType};
use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{Coord, LineString, MultiLineString, MultiPolygon, Point, Polygon, Ring};

use super::vector::VecSrc;
use crate::caps::Crs;
use crate::error::{Error, Result};
use crate::window::Bbox;

impl VecSrc {
    pub fn from_osm(path: &Path, layer: OsmLayer) -> Result<Self> {
        let collection = read_osm(path)?.into_layer(layer);
        VecSrc::new(collection, Crs::wgs84())
            .map_err(|e| Error::Source(format!("{} layer {}: {e}", path.display(), layer.name())))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OsmLayer {
    Points,
    Lines,
    Multilinestrings,
    Multipolygons,
    OtherRelations,
}

impl OsmLayer {
    pub const ALL: [OsmLayer; 5] = [
        OsmLayer::Points,
        OsmLayer::Lines,
        OsmLayer::Multilinestrings,
        OsmLayer::Multipolygons,
        OsmLayer::OtherRelations,
    ];

    pub fn name(self) -> &'static str {
        match self {
            OsmLayer::Points => "points",
            OsmLayer::Lines => "lines",
            OsmLayer::Multilinestrings => "multilinestrings",
            OsmLayer::Multipolygons => "multipolygons",
            OsmLayer::OtherRelations => "other_relations",
        }
    }

    pub fn ogr_geometry_type(self) -> &'static str {
        match self {
            OsmLayer::Points => "Point",
            OsmLayer::Lines => "LineString",
            OsmLayer::Multilinestrings => "MultiLineString",
            OsmLayer::Multipolygons => "MultiPolygon",
            OsmLayer::OtherRelations => "GeometryCollection",
        }
    }

    fn attributes(self) -> &'static [&'static str] {
        // gdal's default osmconf.ini lists these attributes per layer
        match self {
            OsmLayer::Points => &[
                "name", "barrier", "highway", "ref", "address", "is_in", "place", "man_made",
            ],
            OsmLayer::Lines => &[
                "name",
                "highway",
                "waterway",
                "aerialway",
                "barrier",
                "man_made",
                "railway",
            ],
            OsmLayer::Multipolygons => &[
                "name",
                "type",
                "aeroway",
                "amenity",
                "admin_level",
                "barrier",
                "boundary",
                "building",
                "craft",
                "geological",
                "historic",
                "land_area",
                "landuse",
                "leisure",
                "man_made",
                "military",
                "natural",
                "office",
                "place",
                "shop",
                "sport",
                "tourism",
            ],
            OsmLayer::Multilinestrings | OsmLayer::OtherRelations => &["name", "type"],
        }
    }

    pub fn ogr_field_types(self) -> Vec<(&'static str, &'static str)> {
        let identifiers: &[&str] = match self {
            OsmLayer::Multipolygons => &["osm_id", "osm_way_id"],
            _ => &["osm_id"],
        };
        let computed: &[&str] = match self {
            OsmLayer::Lines => &["z_order"],
            _ => &[],
        };
        identifiers
            .iter()
            .chain(self.attributes())
            .map(|field| (*field, "String"))
            .chain(computed.iter().map(|field| (*field, "Integer")))
            .chain([("other_tags", "String")])
            .collect()
    }

    fn ignores(self, key: &str) -> bool {
        // gdal's default osmconf.ini ignores these keys in every layer
        const IGNORED_KEYS: [&str; 10] = [
            "created_by",
            "converted_by",
            "source",
            "time",
            "ele",
            "note",
            "todo",
            "openGeoDB:",
            "fixme",
            "FIXME",
        ];
        // gdal's AddInOtherOrAllTags also matches a key by its prefix through the first colon
        let prefix = key.find(':').map(|colon| &key[..=colon]);
        let ignored = |listed: &str| listed == key || Some(listed) == prefix;
        let area_ignored = !matches!(self, OsmLayer::Points | OsmLayer::Lines) && key == "area";
        area_ignored || IGNORED_KEYS.into_iter().any(ignored)
    }
}

pub struct OsmFile {
    layers: Vec<FeatureCollection>,
    pub extent: Option<Bbox>,
}

impl OsmFile {
    pub fn layer(&self, layer: OsmLayer) -> &FeatureCollection {
        &self.layers[layer as usize]
    }

    pub fn into_layer(mut self, layer: OsmLayer) -> FeatureCollection {
        self.layers.swap_remove(layer as usize)
    }
}

type Tags = Vec<(String, String)>;

#[derive(Debug, Clone, Copy, PartialEq)]
struct LonLat {
    lon: i32,
    lat: i32,
}

impl LonLat {
    fn from_degrees(lon: f64, lat: f64) -> LonLat {
        // gdal's OSM driver stores way vertices as whole 1e-7 degrees
        let to_int = |degrees: f64| (degrees * 1.0e7 + 0.5).floor() as i32;
        LonLat {
            lon: to_int(lon),
            lat: to_int(lat),
        }
    }

    fn coord(self) -> Coord {
        Coord::new(f64::from(self.lon) / 1.0e7, f64::from(self.lat) / 1.0e7)
    }
}

struct OsmWay {
    id: i64,
    refs: Vec<i64>,
    tags: Tags,
}

struct Member {
    kind: RelMemberType,
    id: i64,
    role: String,
}

struct Relation {
    id: i64,
    members: Vec<Member>,
    tags: Tags,
}

#[derive(Default)]
struct OsmElements {
    extent: Option<Bbox>,
    nodes: Vec<(i64, LonLat)>,
    points: Vec<Feature>,
    ways: Vec<OsmWay>,
    relations: Vec<Relation>,
}

pub fn read_osm(path: &Path) -> Result<OsmFile> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let mut elements = read_elements(path).map_err(named)?;
    elements.nodes.sort_unstable_by_key(|(id, _)| *id);
    let mut layers = vec![
        FeatureCollection {
            features: std::mem::take(&mut elements.points),
        },
        FeatureCollection { features: vec![] },
        FeatureCollection { features: vec![] },
        FeatureCollection { features: vec![] },
        FeatureCollection { features: vec![] },
    ];
    let ways = index_ways(&elements, &mut layers[OsmLayer::Lines as usize].features);
    let mut standalone: BTreeSet<i64> = ways
        .iter()
        .filter(|(_, way)| way.is_area && !way.tags.is_empty())
        .map(|(id, _)| *id)
        .collect();
    for relation in &elements.relations {
        let Some((layer, feature)) = relation_feature(relation, &ways, &elements, &mut standalone)
        else {
            continue;
        };
        layers[layer as usize].features.push(feature);
    }
    for id in standalone {
        let way = &ways[&id];
        let ring = Ring::new(way.coords.iter().map(|vertex| vertex.coord()).collect());
        let geometry =
            FeatureGeometry::MultiPolygon(MultiPolygon::new(vec![Polygon::new(ring, vec![])]));
        layers[OsmLayer::Multipolygons as usize]
            .features
            .push(feature(
                OsmLayer::Multipolygons,
                "osm_way_id",
                id,
                &way.tags,
                geometry,
            ));
    }
    Ok(OsmFile {
        layers,
        extent: elements.extent,
    })
}

fn read_elements(path: &Path) -> std::result::Result<OsmElements, String> {
    let reader = BlobReader::from_path(path).map_err(|e| e.to_string())?;
    let mut elements = OsmElements::default();
    for blob in reader {
        let blob = blob.map_err(|e| e.to_string())?;
        let block = match blob.decode().map_err(|e| e.to_string())? {
            BlobDecode::OsmHeader(header) => {
                // gdal's OSM driver reports the header's bounding box as every layer's extent
                elements.extent = header
                    .bbox()
                    .map(|bbox| Bbox::new(bbox.left, bbox.bottom, bbox.right, bbox.top));
                continue;
            }
            BlobDecode::OsmData(block) => block,
            BlobDecode::Unknown(_) => continue,
        };
        let strings = block.raw_stringtable();
        for element in block.elements() {
            match element {
                Element::Node(node) => {
                    let tags = tags(
                        strings,
                        node.raw_tags().map(|(k, v)| (k as usize, v as usize)),
                    )?;
                    elements.add_node(node.id(), node.lon(), node.lat(), tags);
                }
                Element::DenseNode(node) => {
                    let tags = tags(
                        strings,
                        node.raw_tags().map(|(k, v)| (k as usize, v as usize)),
                    )?;
                    elements.add_node(node.id(), node.lon(), node.lat(), tags);
                }
                Element::Way(way) => elements.ways.push(OsmWay {
                    id: way.id(),
                    refs: way.refs().collect(),
                    tags: tags(
                        strings,
                        way.raw_tags().map(|(k, v)| (k as usize, v as usize)),
                    )?,
                }),
                Element::Relation(relation) => {
                    let members = relation
                        .members()
                        .map(|member| {
                            Ok(Member {
                                role: member.role().map_err(|e| e.to_string())?.to_string(),
                                kind: member.member_type,
                                id: member.member_id,
                            })
                        })
                        .collect::<std::result::Result<_, String>>()?;
                    elements.relations.push(Relation {
                        id: relation.id(),
                        members,
                        tags: tags(
                            strings,
                            relation.raw_tags().map(|(k, v)| (k as usize, v as usize)),
                        )?,
                    });
                }
            }
        }
    }
    Ok(elements)
}

fn tags(
    strings: &[Vec<u8>],
    indices: impl Iterator<Item = (usize, usize)>,
) -> std::result::Result<Tags, String> {
    let string = |index: usize| {
        let bytes = strings
            .get(index)
            .ok_or_else(|| format!("tag string {index} is past the block's string table"))?;
        String::from_utf8(bytes.clone()).map_err(|e| format!("tag string {index}: {e}"))
    };
    indices
        .map(|(key, value)| Ok((string(key)?, string(value)?)))
        .collect()
}

impl OsmElements {
    fn add_node(&mut self, id: i64, lon: f64, lat: f64, tags: Tags) {
        self.nodes.push((id, LonLat::from_degrees(lon, lat)));
        // gdal's default osmconf.ini lists these keys as insignificant for points
        const INSIGNIFICANT: [&str; 6] = [
            "created_by",
            "converted_by",
            "source",
            "time",
            "ele",
            "attribution",
        ];
        if tags
            .iter()
            .all(|(key, _)| INSIGNIFICANT.contains(&key.as_str()))
        {
            return;
        }
        let geometry = FeatureGeometry::Point(Point::new(lon, lat));
        self.points
            .push(feature(OsmLayer::Points, "osm_id", id, &tags, geometry));
    }

    fn node(&self, id: i64) -> Option<LonLat> {
        self.nodes
            .binary_search_by_key(&id, |(node, _)| *node)
            .ok()
            .map(|index| self.nodes[index].1)
    }
}

struct IndexedWay {
    is_area: bool,
    coords: Vec<LonLat>,
    tags: Tags,
}

fn closed_way_is_area(tags: &Tags) -> bool {
    // gdal's default osmconf.ini closed_ways_are_polygons
    const AREA_KEYS: [&str; 18] = [
        "aeroway",
        "amenity",
        "boundary",
        "building",
        "craft",
        "geological",
        "historic",
        "landuse",
        "leisure",
        "military",
        "natural",
        "office",
        "place",
        "shop",
        "sport",
        "tourism",
        "highway=platform",
        "public_transport=platform",
    ];
    let mut is_area = false;
    for (key, value) in tags {
        match (key.as_str(), value.as_str()) {
            ("area", "yes") => return true,
            ("area", "no") => return false,
            _ => {}
        }
        is_area |= AREA_KEYS.contains(&key.as_str())
            || AREA_KEYS.contains(&format!("{key}={value}").as_str());
    }
    is_area
}

fn index_ways(elements: &OsmElements, lines: &mut Vec<Feature>) -> HashMap<i64, IndexedWay> {
    // gdal's OSM driver keeps these keys out of the tags it stores with an area way
    const UNSTORED_KEYS: [&str; 7] = [
        "area",
        "created_by",
        "converted_by",
        "note",
        "todo",
        "fixme",
        "FIXME",
    ];
    // gdal stores at most 255 tags with an area way, the count fits one byte
    const MAX_STORED_TAGS: usize = 255;
    let mut ways = HashMap::new();
    for way in &elements.ways {
        if way.refs.len() < 2 {
            continue;
        }
        let is_area = way.refs[0] == way.refs[way.refs.len() - 1] && closed_way_is_area(&way.tags);
        let refs = &way.refs[..way.refs.len() - usize::from(is_area)];
        // gdal's OSM driver drops the vertices whose node the file lacks
        let mut coords: Vec<LonLat> = refs.iter().filter_map(|id| elements.node(*id)).collect();
        if is_area && let Some(&start) = coords.first() {
            coords.push(start);
        }
        if coords.len() < 2 {
            continue;
        }
        if !is_area && !way.tags.is_empty() {
            let geometry = FeatureGeometry::LineString(LineString::new(
                coords.iter().map(|vertex| vertex.coord()).collect(),
            ));
            lines.push(feature(
                OsmLayer::Lines,
                "osm_id",
                way.id,
                &way.tags,
                geometry,
            ));
        }
        let tags = match is_area {
            true => way
                .tags
                .iter()
                .filter(|(key, _)| !UNSTORED_KEYS.contains(&key.as_str()))
                .take(MAX_STORED_TAGS)
                .cloned()
                .collect(),
            false => vec![],
        };
        ways.insert(
            way.id,
            IndexedWay {
                is_area,
                coords,
                tags,
            },
        );
    }
    ways
}

fn relation_feature(
    relation: &Relation,
    ways: &HashMap<i64, IndexedWay>,
    elements: &OsmElements,
    standalone: &mut BTreeSet<i64>,
) -> Option<(OsmLayer, Feature)> {
    let relation_type = relation
        .tags
        .iter()
        .find(|(key, _)| key == "type")
        .map(|(_, value)| value.as_str());
    let has_tags_besides_type = relation
        .tags
        .iter()
        .any(|(key, _)| key != "type" && key != "created_by");
    let way_members = || {
        relation
            .members
            .iter()
            .filter(|member| member.kind == RelMemberType::Way && member.role != "subarea")
    };
    let (layer, geometry, tags) = match relation_type {
        Some(kind @ ("multipolygon" | "boundary")) => {
            // gdal's OSM driver drops a multipolygon with a member way it has not indexed
            if way_members().any(|member| !ways.contains_key(&member.id)) {
                return None;
            }
            let mut outer_tags: Option<&Tags> = None;
            let mut rings = vec![];
            let mut edges = vec![];
            for member in way_members() {
                let way = &ways[&member.id];
                let is_outer = member.role == "outer";
                if is_outer && outer_tags.is_none() && !way.tags.is_empty() {
                    outer_tags = Some(&way.tags);
                }
                if way.coords.first() == way.coords.last() {
                    if is_outer {
                        standalone.remove(&member.id);
                    }
                    rings.push(way.coords.clone());
                } else {
                    edges.push(way.coords.clone());
                }
            }
            rings.extend(assemble_rings(edges));
            if rings.is_empty() {
                return None;
            }
            let rings = rings
                .into_iter()
                .map(|ring| ring.into_iter().map(LonLat::coord).collect())
                .collect();
            let polygons = organize_polygons(rings);
            // gdal takes the tags of a multipolygon tagged only with its type from its first tagged outer way
            let tags = match has_tags_besides_type {
                true => relation.tags.clone(),
                false => {
                    let mut tags = outer_tags.cloned().unwrap_or_default();
                    tags.push(("type".to_string(), kind.to_string()));
                    tags
                }
            };
            let geometry = FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons));
            (OsmLayer::Multipolygons, geometry, tags)
        }
        Some("multilinestring" | "route") => {
            let lines: Vec<LineString> = way_members()
                .filter_map(|member| ways.get(&member.id))
                .map(|way| {
                    LineString::new(way.coords.iter().map(|vertex| vertex.coord()).collect())
                })
                .collect();
            if lines.is_empty() {
                return None;
            }
            let geometry = FeatureGeometry::MultiLineString(MultiLineString::new(lines));
            (OsmLayer::Multilinestrings, geometry, relation.tags.clone())
        }
        _ => {
            let members: Vec<FeatureGeometry> = relation
                .members
                .iter()
                .filter_map(|member| match member.kind {
                    RelMemberType::Node => elements
                        .node(member.id)
                        .map(|vertex| FeatureGeometry::Point(Point(vertex.coord()))),
                    RelMemberType::Way if member.role != "subarea" => {
                        ways.get(&member.id).map(|way| {
                            let coords = way.coords.iter().map(|vertex| vertex.coord()).collect();
                            match way.is_area {
                                true => FeatureGeometry::Polygon(Polygon::new(
                                    Ring::new(coords),
                                    vec![],
                                )),
                                false => FeatureGeometry::LineString(LineString::new(coords)),
                            }
                        })
                    }
                    RelMemberType::Way | RelMemberType::Relation => None,
                })
                .collect();
            if members.is_empty() {
                return None;
            }
            let geometry = FeatureGeometry::GeometryCollection(members);
            (OsmLayer::OtherRelations, geometry, relation.tags.clone())
        }
    };
    Some((
        layer,
        feature(layer, "osm_id", relation.id, &tags, geometry),
    ))
}

fn feature(
    layer: OsmLayer,
    id_field: &str,
    id: i64,
    tags: &Tags,
    geometry: FeatureGeometry,
) -> Feature {
    let mut properties: HashMap<String, Value> = layer
        .ogr_field_types()
        .into_iter()
        .map(|(field, _)| (field.to_string(), Value::Null))
        .collect();
    properties.insert(id_field.to_string(), Value::String(id.to_string()));
    let mut other_tags = String::new();
    for (key, value) in tags {
        if key != "osm_id" && properties.contains_key(key) {
            properties.insert(key.clone(), Value::String(value.clone()));
            continue;
        }
        if layer.ignores(key) {
            continue;
        }
        if !other_tags.is_empty() {
            other_tags.push(',');
        }
        other_tags.push_str(&format!("{}=>{}", hstore_string(key), hstore_string(value)));
    }
    if !other_tags.is_empty() {
        properties.insert("other_tags".to_string(), Value::String(other_tags));
    }
    if layer == OsmLayer::Lines {
        properties.insert(
            "z_order".to_string(),
            Value::from(z_order(&properties, tags)),
        );
    }
    Feature {
        geometry: Some(geometry),
        properties,
    }
}

fn hstore_string(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for character in text.chars() {
        if matches!(character, '"' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    quoted
}

fn z_order(properties: &HashMap<String, Value>, tags: &Tags) -> i32 {
    // gdal's OSM driver computes the z_order_sql of its default osmconf.ini in code
    let field = |name: &str| properties.get(name).and_then(Value::as_str);
    let tag = |name: &str| {
        tags.iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let mut z_order: i32 = match field("highway") {
        Some("minor" | "road" | "unclassified" | "residential") => 3,
        Some("tertiary_link" | "tertiary") => 4,
        Some("secondary_link" | "secondary") => 6,
        Some("primary_link" | "primary") => 7,
        Some("trunk_link" | "trunk") => 8,
        Some("motorway_link" | "motorway") => 9,
        _ => 0,
    };
    if matches!(tag("bridge"), Some("yes" | "true" | "1")) {
        z_order += 10;
    }
    if matches!(tag("tunnel"), Some("yes" | "true" | "1")) {
        z_order -= 10;
    }
    if field("railway").is_some() {
        z_order += 5;
    }
    if let Some(layer) = tag("layer") {
        z_order = z_order.wrapping_add(c_atoi(layer).wrapping_mul(10));
    }
    z_order
}

fn c_atoi(text: &str) -> i32 {
    // c's atoi skips leading white space, takes a sign and the digits after it, and gives 0 for no digits
    let text = text.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let magnitude = digits
        .bytes()
        .take_while(u8::is_ascii_digit)
        .fold(0i64, |sum, digit| {
            sum.saturating_mul(10)
                .saturating_add(i64::from(digit - b'0'))
        });
    // glibc's atoi is strtol cast to int
    (if negative { -magnitude } else { magnitude }) as i32
}

fn assemble_rings(mut edges: Vec<Vec<LonLat>>) -> Vec<Vec<LonLat>> {
    // gdal's OGRBuildPolygonFromEdges joins each loose end to the first edge that starts or ends there
    let mut rings = vec![];
    while !edges.is_empty() {
        let mut ring = edges.remove(0);
        while ring.first() != ring.last() {
            let end = ring[ring.len() - 1];
            let next = edges.iter().enumerate().find_map(|(index, edge)| {
                if edge[0] == end {
                    Some((index, false))
                } else if edge[edge.len() - 1] == end {
                    Some((index, true))
                } else {
                    None
                }
            });
            let Some((index, reverse)) = next else {
                break;
            };
            let mut edge = edges.remove(index);
            if reverse {
                edge.reverse();
            }
            ring.extend_from_slice(&edge[1..]);
        }
        if ring.len() >= 4 && ring.first() == ring.last() {
            rings.push(ring);
        }
    }
    rings
}

struct Envelope {
    min_x: f64,
    min_y: f64,
    max_x: f64,
    max_y: f64,
}

impl Envelope {
    fn of(ring: &[Coord]) -> Envelope {
        ring.iter().fold(
            Envelope {
                min_x: f64::INFINITY,
                min_y: f64::INFINITY,
                max_x: f64::NEG_INFINITY,
                max_y: f64::NEG_INFINITY,
            },
            |envelope, coord| Envelope {
                min_x: envelope.min_x.min(coord.x),
                min_y: envelope.min_y.min(coord.y),
                max_x: envelope.max_x.max(coord.x),
                max_y: envelope.max_y.max(coord.y),
            },
        )
    }

    fn contains(&self, other: &Envelope) -> bool {
        self.min_x <= other.min_x
            && self.min_y <= other.min_y
            && self.max_x >= other.max_x
            && self.max_y >= other.max_y
    }
}

fn organize_polygons(rings: Vec<Vec<Coord>>) -> Vec<Polygon> {
    // gdal's organizePolygons with METHOD=DEFAULT, the fast version without geos
    let ring_count = rings.len();
    // organizePolygons returns every ring as its own polygon when one has fewer than four points
    if ring_count == 1 || rings.iter().any(|ring| ring.len() < 4) {
        return rings
            .into_iter()
            .map(|ring| Polygon::new(Ring::new(ring), vec![]))
            .collect();
    }
    let areas: Vec<f64> = rings.iter().map(|ring| linear_area(ring)).collect();
    let envelopes: Vec<Envelope> = rings.iter().map(|ring| Envelope::of(ring)).collect();
    let mut by_area: Vec<usize> = (0..ring_count).collect();
    by_area.sort_by(|a, b| areas[*b].total_cmp(&areas[*a]));
    let mut top_level = vec![false; ring_count];
    let mut enclosing: Vec<Option<usize>> = vec![None; ring_count];
    top_level[by_area[0]] = true;
    for &ring in &by_area[1..] {
        let mut candidates: Vec<usize> = (0..ring_count)
            .filter(|&other| {
                other != ring
                    && areas[other] >= areas[ring]
                    && envelopes[other].contains(&envelopes[ring])
            })
            .collect();
        candidates.sort_by(|a, b| areas[*a].total_cmp(&areas[*b]));
        let container = candidates
            .into_iter()
            .find(|&other| ring_inside(&rings[ring], &rings[other]));
        match container {
            Some(other) if top_level[other] => enclosing[ring] = Some(other),
            _ => top_level[ring] = true,
        }
    }
    let mut holes: Vec<Vec<Ring>> = vec![vec![]; ring_count];
    let mut exteriors: Vec<Option<Ring>> = vec![None; ring_count];
    for (index, ring) in rings.into_iter().enumerate() {
        match enclosing[index] {
            Some(other) => holes[other].push(Ring::new(ring)),
            None => exteriors[index] = Some(Ring::new(ring)),
        }
    }
    exteriors
        .into_iter()
        .zip(holes)
        .filter_map(|(exterior, holes)| exterior.map(|exterior| Polygon::new(exterior, holes)))
        .collect()
}

fn linear_area(ring: &[Coord]) -> f64 {
    // gdal's OGRSimpleCurve::get_LinearArea
    let count = ring.len();
    let mut sum = ring[0].x * (ring[1].y - ring[count - 1].y);
    for index in 1..count - 1 {
        sum += ring[index].x * (ring[index + 1].y - ring[index - 1].y);
    }
    sum += ring[count - 1].x * (ring[0].y - ring[count - 2].y);
    0.5 * sum.abs()
}

fn ring_inside(ring: &[Coord], other: &[Coord]) -> bool {
    // gdal's organizePolygons walks the ring's vertices, then its segment midpoints, past those on the other's boundary
    let start = ring[0];
    if !point_on_ring_boundary(other, start) {
        return point_in_ring(other, start);
    }
    let mut vertices = ring.to_vec();
    vertices.dedup();
    let midpoints = vertices
        .windows(2)
        .map(|pair| Coord::new((pair[1].x + pair[0].x) / 2.0, (pair[1].y + pair[0].y) / 2.0));
    vertices[1..]
        .iter()
        .copied()
        .chain(midpoints)
        .find(|point| !point_on_ring_boundary(other, *point))
        .is_some_and(|point| point_in_ring(other, point))
}

fn point_in_ring(ring: &[Coord], point: Coord) -> bool {
    // gdal's OGRLinearRing::isPointInRing
    if ring.len() < 4 {
        return false;
    }
    let mut crossings = 0;
    let (mut previous_x, mut previous_y) = (ring[0].x - point.x, ring[0].y - point.y);
    for vertex in &ring[1..] {
        let (x1, y1) = (vertex.x - point.x, vertex.y - point.y);
        let (x2, y2) = (previous_x, previous_y);
        if (y1 > 0.0 && y2 <= 0.0) || (y2 > 0.0 && y1 <= 0.0) {
            let intersection = (x1 * y2 - x2 * y1) / (y2 - y1);
            if 0.0 < intersection {
                crossings += 1;
            }
        }
        (previous_x, previous_y) = (x1, y1);
    }
    crossings % 2 == 1
}

fn point_on_ring_boundary(ring: &[Coord], point: Coord) -> bool {
    // gdal's OGRLinearRing::isPointOnRingBoundary
    if ring.len() < 4 {
        return false;
    }
    let (mut previous_x, mut previous_y) = (point.x - ring[0].x, point.y - ring[0].y);
    for index in 1..ring.len() {
        let (dx1, dy1) = (point.x - ring[index].x, point.y - ring[index].y);
        let (dx2, dy2) = (previous_x, previous_y);
        if dx1 * dy2 - dx2 * dy1 == 0.0 && !(dx1 == dx2 && dy1 == dy2) {
            let segment_x = ring[index].x - ring[index - 1].x;
            let segment_y = ring[index].y - ring[index - 1].y;
            let projection = dx2 * segment_x + dy2 * segment_y;
            if projection >= 0.0 && projection <= segment_x * segment_x + segment_y * segment_y {
                return true;
            }
        }
        (previous_x, previous_y) = (dx1, dy1);
    }
    false
}
