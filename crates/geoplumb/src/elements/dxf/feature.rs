use std::collections::HashMap;

use serde_json::Value;
use topoi_core::geojson::Feature;

use super::geometry::{ObjectAxes, Shape, Vertex, WORLD_Z, length, plus};
use super::groups::{Entity, Group};
use super::text::TextDecoder;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Drawn {
    Line,
    Fill,
    Text,
}

#[derive(Debug, Clone)]
pub(super) struct DxfFeature {
    pub layer: Option<String>,
    pub paper_space: bool,
    pub sub_classes: Option<String>,
    pub linetype: Option<String>,
    pub entity_handle: Option<String>,
    pub text: Option<String>,
    pub shape: Option<Shape>,
    pub drawn: Drawn,
    pub extrusion: Vertex,
    pub is_attribute_definition: bool,
    pub insert: Option<Box<BlockInsert>>,
}

#[derive(Debug, Clone)]
pub(super) struct BlockInsert {
    pub block_key: String,
    pub placement: Placement,
    pub attributes: Vec<DxfFeature>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Placement {
    pub insertion_point: Vertex,
    pub scale: Vertex,
    pub rotation: f64,
}

impl Default for Placement {
    fn default() -> Self {
        Placement {
            insertion_point: [0.0; 3],
            scale: [1.0; 3],
            rotation: 0.0,
        }
    }
}

impl Placement {
    pub(super) fn place(&self, axes: &ObjectAxes, base_point: Vertex, shape: &mut Shape) {
        let (sine, cosine) = self.rotation.sin_cos();
        let offset = axes.to_world(self.insertion_point);
        shape.map_vertices(&|vertex| {
            let [x, y, z] =
                [0, 1, 2].map(|axis| (vertex[axis] - base_point[axis]) * self.scale[axis]);
            let turned = [x * cosine - y * sine, x * sine + y * cosine, z];
            *vertex = plus(axes.to_world(turned), offset);
        });
    }
}

impl DxfFeature {
    pub(super) fn from_entity(entity: &Entity, decoder: &TextDecoder) -> Result<Self, String> {
        let decoded = |group: &Group| {
            decoder
                .decode(&group.value)
                .map_err(|problem| group.error(&problem))
        };
        let mut feature = DxfFeature {
            layer: None,
            paper_space: false,
            sub_classes: None,
            linetype: None,
            entity_handle: None,
            text: None,
            shape: None,
            drawn: Drawn::Line,
            extrusion: WORLD_Z,
            is_attribute_definition: false,
            insert: None,
        };
        for group in &entity.groups {
            match group.code {
                5 => feature.entity_handle = Some(decoded(group)?),
                6 => feature.linetype = Some(decoded(group)?),
                8 => feature.layer = Some(decoded(group)?),
                67 => feature.paper_space |= group.integer()? != 0,
                100 => {
                    let name = decoded(group)?;
                    feature.sub_classes = Some(match feature.sub_classes {
                        Some(names) if !names.is_empty() => format!("{names}:{name}"),
                        _ => name,
                    });
                }
                210 | 220 | 230 => group.set_axis(&mut feature.extrusion)?,
                _ => {}
            }
        }
        if length(feature.extrusion) == 0.0 {
            return Err(entity.error("has an extrusion direction of zero length"));
        }
        Ok(feature)
    }

    pub(super) fn with_shape(self, shape: Shape) -> Self {
        DxfFeature {
            shape: Some(shape),
            ..self
        }
    }

    pub(super) fn with_object_shape(self, mut shape: Shape) -> Self {
        let axes = ObjectAxes::from_extrusion(self.extrusion);
        shape.map_vertices(&|vertex| *vertex = axes.to_world(*vertex));
        self.with_shape(shape)
    }

    pub(super) fn inherit_from(&mut self, owner: &DxfFeature) {
        // entities on layer 0 of a block take the layer of the insert
        let is_empty = |text: &Option<String>| text.as_deref().unwrap_or_default().is_empty();
        if self.layer.as_deref() == Some("0") && !is_empty(&owner.layer) {
            self.layer.clone_from(&owner.layer);
        }
        // gdal resolves a ByBlock line type only on features it gives a pen style
        let by_block = self
            .linetype
            .as_deref()
            .is_some_and(|name| name.eq_ignore_ascii_case("ByBlock"));
        if self.drawn == Drawn::Line && by_block && !is_empty(&owner.linetype) {
            self.linetype.clone_from(&owner.linetype);
        }
        if !is_empty(&owner.entity_handle) {
            self.entity_handle.clone_from(&owner.entity_handle);
        }
        self.paper_space |= owner.paper_space;
    }

    pub(super) fn byte_size(&self) -> usize {
        let texts = [
            &self.layer,
            &self.sub_classes,
            &self.linetype,
            &self.entity_handle,
            &self.text,
        ];
        let text_bytes: usize = texts.into_iter().flatten().map(String::len).sum();
        let vertices = self.shape.as_ref().map_or(0, Shape::vertex_count);
        size_of::<DxfFeature>() + text_bytes + vertices * size_of::<Vertex>()
    }

    pub(super) fn into_feature(self, id: u64) -> Feature {
        let texts = [
            ("Layer", self.layer),
            ("SubClasses", self.sub_classes),
            ("Linetype", self.linetype),
            ("EntityHandle", self.entity_handle),
            ("Text", self.text),
        ];
        let mut properties: HashMap<String, Value> = texts
            .into_iter()
            .map(|(name, text)| (name.to_string(), text.map_or(Value::Null, Value::String)))
            .collect();
        // gdal sets PaperSpace to 1 in paper space and leaves it null in model space
        let paper_space = match self.paper_space {
            true => Value::Bool(true),
            false => Value::Null,
        };
        properties.insert("PaperSpace".to_string(), paper_space);
        Feature {
            id: Some(id.into()),
            geometry: self.shape.and_then(Shape::into_feature_geometry),
            properties,
        }
    }
}

pub(super) const OGR_FIELD_TYPES: [(&str, &str); 6] = [
    ("Layer", "String"),
    ("PaperSpace", "Integer(Boolean)"),
    ("SubClasses", "String"),
    ("Linetype", "String"),
    ("EntityHandle", "String"),
    ("Text", "String"),
];
