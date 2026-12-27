use std::collections::{BTreeMap, BTreeSet, HashSet};

use geoplumb::elements::TilesetContent;
use geoplumb::tile::XyzTile;
use geoplumb::{TimeInterval, VectorFeature, WindowReq};
use jung_mvt::{
    DEFAULT_EXTENT, MvtFeature, MvtGeometry, MvtLayer, MvtPolygon, MvtValue, encode_tile,
};
use serde_json::{Map, Value, json};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Polygon};

use crate::Layer;

// mvt renderers clip strokes at the tile edge unless features reach past it
const TILE_BUFFER: u32 = 64;

pub(crate) async fn tile_layer(
    layer: &Layer,
    tile: XyzTile,
    time: Option<TimeInterval>,
) -> geoplumb::Result<MvtLayer> {
    let bbox = tile.bbox();
    let buffered = bbox.expand(bbox.width() * f64::from(TILE_BUFFER) / f64::from(DEFAULT_EXTENT));
    let pulled = layer
        .engine
        .pull_for_tile(
            layer.node,
            WindowReq {
                bbox: buffered,
                resolution: tile.resolution(),
                time,
            },
        )
        .await?;
    let dissolved = pulled.into_vector()?.crop_to(&buffered).dissolve();
    Ok(MvtLayer {
        name: layer.info.name.clone(),
        extent: DEFAULT_EXTENT,
        features: dissolved.features.iter().flat_map(mvt_features).collect(),
    })
}

pub(crate) fn encoded_tile(mvt_layer: MvtLayer, tile: XyzTile) -> Vec<u8> {
    let bbox = tile.bbox();
    encode_tile(
        &[mvt_layer],
        [bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y],
    )
}

enum AttributeValues {
    Number { min: f64, max: f64, whole: bool },
    Boolean,
    // vector_layers have one type per field, so values of two types are a String
    Text,
}

impl AttributeValues {
    fn of(value: &MvtValue) -> AttributeValues {
        let number = |value: f64, whole: bool| AttributeValues::Number {
            min: value,
            max: value,
            whole,
        };
        match value {
            MvtValue::String(_) => AttributeValues::Text,
            MvtValue::Bool(_) => AttributeValues::Boolean,
            MvtValue::Float(value) => number(f64::from(*value), false),
            MvtValue::Double(value) => number(*value, false),
            MvtValue::Int(value) => number(*value as f64, true),
            MvtValue::UInt(value) => number(*value as f64, true),
        }
    }

    fn with(self, other: AttributeValues) -> AttributeValues {
        match (self, other) {
            (
                AttributeValues::Number { min, max, whole },
                AttributeValues::Number {
                    min: other_min,
                    max: other_max,
                    whole: other_whole,
                },
            ) => AttributeValues::Number {
                min: min.min(other_min),
                max: max.max(other_max),
                whole: whole && other_whole,
            },
            (AttributeValues::Boolean, AttributeValues::Boolean) => AttributeValues::Boolean,
            _ => AttributeValues::Text,
        }
    }
}

#[derive(Default)]
pub(crate) struct LayerStatistics {
    feature_ids: HashSet<u64>,
    geometry_types: BTreeSet<&'static str>,
    attributes: BTreeMap<String, AttributeValues>,
}

impl LayerStatistics {
    pub(crate) fn add(&mut self, mvt_layer: &MvtLayer) {
        for feature in &mvt_layer.features {
            self.feature_ids.extend(feature.id);
            self.geometry_types.insert(match &feature.geometry {
                MvtGeometry::Point(_) => "Point",
                MvtGeometry::LineString(_) => "LineString",
                MvtGeometry::Polygon(_) => "Polygon",
            });
            for (name, value) in &feature.properties {
                let values = AttributeValues::of(value);
                let merged = match self.attributes.remove(name) {
                    Some(earlier) => earlier.with(values),
                    None => values,
                };
                self.attributes.insert(name.clone(), merged);
            }
        }
    }

    pub(crate) fn tileset_content(
        &self,
        layer: &str,
        min_zoom: u8,
        max_zoom: u8,
    ) -> TilesetContent {
        let fields: Map<String, Value> = self
            .attributes
            .iter()
            .map(|(name, values)| {
                let field_type = match values {
                    AttributeValues::Number { .. } => "Number",
                    AttributeValues::Boolean => "Boolean",
                    AttributeValues::Text => "String",
                };
                (name.clone(), json!(field_type))
            })
            .collect();
        let attributes: Vec<Value> = self
            .attributes
            .iter()
            .map(|(name, values)| match values {
                // gdal reads a Number field as an integer where min and max have no decimal point
                AttributeValues::Number { min, max, whole } => match whole {
                    true => json!({"attribute": name, "type": "number", "min": *min as i64, "max": *max as i64}),
                    false => json!({"attribute": name, "type": "number", "min": min, "max": max}),
                },
                AttributeValues::Boolean => json!({"attribute": name, "type": "boolean"}),
                AttributeValues::Text => json!({"attribute": name, "type": "string"}),
            })
            .collect();
        let mut layer_statistics = json!({
            "layer": layer,
            "count": self.feature_ids.len(),
            "attributeCount": attributes.len(),
            "attributes": attributes,
        });
        // tilestats have one geometry type for a layer
        if let [geometry_type] = Vec::from_iter(&self.geometry_types)[..] {
            layer_statistics["geometry"] = json!(geometry_type);
        }
        TilesetContent::Mvt {
            vector_layers: json!([{
                "id": layer,
                "fields": fields,
                "minzoom": min_zoom,
                "maxzoom": max_zoom,
            }]),
            tilestats: json!({"layerCount": 1, "layers": [layer_statistics]}),
        }
    }
}

#[derive(Default)]
struct MvtParts {
    points: Vec<[f64; 2]>,
    lines: Vec<Vec<[f64; 2]>>,
    polygons: Vec<MvtPolygon>,
}

fn mvt_features(feature: &VectorFeature) -> Vec<MvtFeature> {
    let mut parts = MvtParts::default();
    collect_parts(&feature.geometry, &mut parts);
    let properties: BTreeMap<String, MvtValue> = feature
        .properties
        .iter()
        .filter_map(|(key, value)| Some((key.clone(), mvt_value(value)?)))
        .collect();
    // mvt has no geometry collection type
    [
        (!parts.points.is_empty()).then_some(MvtGeometry::Point(parts.points)),
        (!parts.lines.is_empty()).then_some(MvtGeometry::LineString(parts.lines)),
        (!parts.polygons.is_empty()).then_some(MvtGeometry::Polygon(parts.polygons)),
    ]
    .into_iter()
    .flatten()
    .map(|geometry| MvtFeature {
        id: Some(feature.id),
        geometry,
        properties: properties.clone(),
    })
    .collect()
}

fn collect_parts(geometry: &FeatureGeometry, parts: &mut MvtParts) {
    match geometry {
        FeatureGeometry::Point(point) => parts.points.push([point.0.x, point.0.y]),
        FeatureGeometry::MultiPoint(multi) => parts
            .points
            .extend(multi.points().iter().map(|point| [point.0.x, point.0.y])),
        FeatureGeometry::LineString(line) => parts.lines.push(path(line.coords())),
        FeatureGeometry::MultiLineString(multi) => parts
            .lines
            .extend(multi.linestrings().iter().map(|line| path(line.coords()))),
        FeatureGeometry::Polygon(polygon) => parts.polygons.push(mvt_polygon(polygon)),
        FeatureGeometry::MultiPolygon(multi) => parts
            .polygons
            .extend(multi.polygons().iter().map(mvt_polygon)),
        FeatureGeometry::GeometryCollection(members) => {
            for member in members {
                collect_parts(member, parts);
            }
        }
    }
}

fn path(coords: &[Coord]) -> Vec<[f64; 2]> {
    coords.iter().map(|coord| [coord.x, coord.y]).collect()
}

fn mvt_polygon(polygon: &Polygon) -> MvtPolygon {
    MvtPolygon {
        exterior: path(polygon.exterior().coords()),
        holes: polygon
            .interiors()
            .iter()
            .map(|ring| path(ring.coords()))
            .collect(),
    }
}

fn mvt_value(value: &serde_json::Value) -> Option<MvtValue> {
    match value {
        serde_json::Value::String(text) => Some(MvtValue::String(text.clone())),
        serde_json::Value::Bool(flag) => Some(MvtValue::Bool(*flag)),
        serde_json::Value::Number(number) => number
            .as_i64()
            .map(MvtValue::Int)
            .or_else(|| number.as_u64().map(MvtValue::UInt))
            .or_else(|| number.as_f64().map(MvtValue::Double)),
        // mvt has no null value
        serde_json::Value::Null => None,
        // mvt values are scalars, tippecanoe writes arrays and objects as json text
        serde_json::Value::Array(_) | serde_json::Value::Object(_) => {
            Some(MvtValue::String(value.to_string()))
        }
    }
}
