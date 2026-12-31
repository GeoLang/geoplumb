use std::collections::BTreeMap;
use std::fmt;

use super::domains::{cpl_node, cpl_value};
use super::xml::{Element, parse_xml};
use super::{Geodatabase, GeodatabaseFiles};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cardinality {
    OneToOne,
    OneToMany,
    ManyToMany,
}

impl fmt::Display for Cardinality {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Cardinality::OneToOne => "one to one",
            Cardinality::OneToMany => "one to many",
            Cardinality::ManyToMany => "many to many",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelationshipType {
    Association,
    Composite,
}

impl fmt::Display for RelationshipType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            RelationshipType::Association => "association",
            RelationshipType::Composite => "composite",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RelatedTableType {
    Features,
    Media,
}

impl fmt::Display for RelatedTableType {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            RelatedTableType::Features => "features",
            RelatedTableType::Media => "media",
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Relationship {
    pub name: String,
    pub left_table_name: String,
    pub right_table_name: String,
    pub mapping_table_name: Option<String>,
    pub left_table_fields: Vec<String>,
    pub right_table_fields: Vec<String>,
    pub left_mapping_table_fields: Vec<String>,
    pub right_mapping_table_fields: Vec<String>,
    pub cardinality: Cardinality,
    pub relationship_type: RelationshipType,
    pub related_table_type: RelatedTableType,
    pub forward_path_label: String,
    pub backward_path_label: String,
}

// gdal's pszRelationshipTypeUUID
const RELATIONSHIP_TYPE_UUID: &str = "{b606a7e1-fa5b-439c-849c-6e9c2481537b}";

impl<Files: GeodatabaseFiles> Geodatabase<Files> {
    pub fn relationships(&self) -> Vec<Relationship> {
        // gdal keeps the relationships in a std::map, which sorts them by name and keeps the first of two with one name
        let mut relationships = BTreeMap::new();
        for item in &self.items {
            let Some(definition) = &item.definition else {
                continue;
            };
            let feature_dataset = definition.contains("DEFeatureDataset");
            if feature_dataset || item.type_uuid.to_ascii_lowercase() != RELATIONSHIP_TYPE_UUID {
                continue;
            }
            // gdal's OpenFileGDB leaves out a relationship ParseXMLRelationshipDef fails on
            if let Some(relationship) = relationship(definition) {
                relationships
                    .entry(relationship.name.clone())
                    .or_insert(relationship);
            }
        }
        relationships.into_values().collect()
    }
}

fn class_keys(keys: &Element) -> impl Iterator<Item = (String, String)> + '_ {
    // gdal's ParseXMLRelationshipDef reads a missing key name or role as an empty text
    keys.children
        .iter()
        .filter(|key| key.qualified_name == "RelationshipClassKey")
        .map(|key| {
            let field = cpl_value(key, "ObjectKeyName").unwrap_or("").to_string();
            let role = cpl_value(key, "KeyRole").unwrap_or("").to_ascii_lowercase();
            (field, role)
        })
}

fn relationship(definition: &str) -> Option<Relationship> {
    let document = parse_xml(definition).ok()?;
    let info = cpl_node(&document, "DERelationshipClassInfo")?;
    // gdal's ParseXMLRelationshipDef reads a missing optional element as an empty text
    let value = |path: &str| cpl_value(info, path).unwrap_or("");
    let name = value("Name").to_string();
    let left_table_name = cpl_value(info, "OriginClassNames.Name")?.to_string();
    let right_table_name = cpl_value(info, "DestinationClassNames.Name")?.to_string();
    let cardinality = match value("Cardinality").to_ascii_lowercase().as_str() {
        "esrirelcardinalityonetoone" => Cardinality::OneToOne,
        "esrirelcardinalityonetomany" => Cardinality::OneToMany,
        "esrirelcardinalitymanytomany" => Cardinality::ManyToMany,
        _ => return None,
    };
    let mut left_table_fields = Vec::new();
    let mut right_table_fields = Vec::new();
    let mut left_mapping_table_fields = Vec::new();
    let mut right_mapping_table_fields = Vec::new();
    for (field, role) in class_keys(cpl_node(info, "OriginClassKeys")?) {
        let fields = match role.as_str() {
            "esrirelkeyroleoriginprimary" => &mut left_table_fields,
            "esrirelkeyroleoriginforeign" if cardinality == Cardinality::ManyToMany => {
                &mut left_mapping_table_fields
            }
            "esrirelkeyroleoriginforeign" => &mut right_table_fields,
            _ => return None,
        };
        fields.push(field);
    }
    for (field, role) in cpl_node(info, "DestinationClassKeys")
        .into_iter()
        .flat_map(class_keys)
    {
        let fields = match role.as_str() {
            "esrirelkeyroledestinationprimary" => &mut right_table_fields,
            "esrirelkeyroledestinationforeign" => &mut right_mapping_table_fields,
            _ => return None,
        };
        fields.push(field);
    }
    let is_true = |path: &str| value(path).eq_ignore_ascii_case("true");
    Some(Relationship {
        mapping_table_name: (cardinality == Cardinality::ManyToMany).then(|| name.clone()),
        name,
        left_table_name,
        right_table_name,
        left_table_fields,
        right_table_fields,
        left_mapping_table_fields,
        right_mapping_table_fields,
        cardinality,
        relationship_type: if is_true("IsComposite") {
            RelationshipType::Composite
        } else {
            RelationshipType::Association
        },
        related_table_type: if is_true("IsAttachmentRelationship") {
            RelatedTableType::Media
        } else {
            RelatedTableType::Features
        },
        forward_path_label: value("ForwardPathLabel").to_string(),
        backward_path_label: value("BackwardPathLabel").to_string(),
    })
}
