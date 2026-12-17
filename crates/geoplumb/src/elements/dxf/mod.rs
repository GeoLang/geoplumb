mod annotations;
mod blocks;
mod curves;
mod dimension_style;
mod entities;
mod feature;
mod geometry;
mod groups;
mod hatch;
mod text;

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use topoi_core::geojson::FeatureCollection;

use self::blocks::{Block, Definitions, Translator, block_key};
use self::dimension_style::DimensionStyle;
use self::feature::OGR_FIELD_TYPES;
use self::groups::{Entity, EntityReader};
use self::text::TextDecoder;
use super::vector::{OgrLayer, VecSrc, geometries_extent};
use crate::caps::Crs;
use crate::error::{Error, Result};

pub struct DxfDrawing {
    pub layer: OgrLayer,
    pub skipped_entities: BTreeMap<String, usize>,
}

pub fn read_dxf(path: &Path) -> Result<DxfDrawing> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let bytes = std::fs::read(path).map_err(|e| named(e.to_string()))?;
    parse_dxf(&bytes).map_err(named)
}

impl DxfDrawing {
    pub fn skipped_text(&self) -> Option<String> {
        let counts: Vec<String> = self
            .skipped_entities
            .iter()
            .map(|(kind, count)| format!("{count} {kind}"))
            .collect();
        (!counts.is_empty()).then(|| counts.join(", "))
    }
}

impl VecSrc {
    pub fn from_dxf(drawing: DxfDrawing, crs: Crs) -> Result<Self> {
        VecSrc::new(drawing.layer.collection, crs)
    }
}

fn parse_dxf(bytes: &[u8]) -> std::result::Result<DxfDrawing, String> {
    let mut entities = EntityReader::new(bytes)?;
    let mut translator = read_definitions(&mut entities)?;
    let mut features = Vec::new();
    loop {
        let entity = entities
            .next_entity()?
            .ok_or("the file ends inside its ENTITIES section")?;
        if matches!(entity.kind.as_str(), "ENDSEC" | "EOF") {
            break;
        }
        for feature in translator.top_level_features(&entity)? {
            if feature
                .shape
                .as_ref()
                .is_some_and(|shape| !shape.is_finite())
            {
                return Err(entity.error("draws coordinates that are not finite numbers"));
            }
            features.push(feature.into_feature(features.len() as u64));
        }
    }
    let extent = geometries_extent(
        features
            .iter()
            .filter_map(|feature| feature.geometry.as_ref()),
    );
    Ok(DxfDrawing {
        layer: OgrLayer {
            collection: FeatureCollection { features },
            crs: None,
            ogr_geometry_type: "Geometry",
            ogr_field_types: OGR_FIELD_TYPES
                .map(|(name, field_type)| (name.to_string(), field_type))
                .to_vec(),
            extent,
        },
        skipped_entities: translator.skipped,
    })
}

fn read_definitions<'a>(
    entities: &mut EntityReader<'a>,
) -> std::result::Result<Translator<'a>, String> {
    let mut header: HashMap<String, String> = HashMap::new();
    let mut definitions = Definitions::default();
    let mut section = String::new();
    let mut open_block: Option<(String, Block)> = None;
    while let Some(entity) = entities.next_entity()? {
        if matches!(
            entity.kind.as_str(),
            "SECTION" | "ENDSEC" | "BLOCK" | "ENDBLK"
        ) && let Some((key, block)) = open_block.take()
        {
            add_block(&mut definitions.blocks, key, block)?;
        }
        match (section.as_str(), entity.kind.as_str()) {
            // some programs end a section without starting the next one, or end the header before its last variables
            (_, "SECTION" | "ENDSEC") => {
                for pair in entity.groups.windows(2).filter(|pair| pair[0].code == 9) {
                    header.insert(pair[0].keyword(), pair[1].keyword());
                }
                section = match entity.groups.first() {
                    Some(name) if name.code == 2 => name.keyword(),
                    _ => String::new(),
                };
                if section == "ENTITIES" {
                    let variable = |name: &str, default: &str| {
                        header.get(name).map_or(default, String::as_str).to_string()
                    };
                    // gdal's defaults for a file without these variables
                    let decoder = TextDecoder::new(
                        &variable("$ACADVER", ""),
                        &variable("$DWGCODEPAGE", "ANSI_1252"),
                    );
                    return Ok(Translator::new(definitions, decoder));
                }
            }
            ("TABLES", "DIMSTYLE") => {
                if let Some(name) = entity.groups.iter().find(|group| group.code == 2) {
                    definitions
                        .dimension_styles
                        .insert(name.value.to_vec(), DimensionStyle::from_record(&entity)?);
                }
            }
            ("BLOCKS", "BLOCK") => open_block = Some(start_block(&entity, &mut definitions)?),
            ("BLOCKS", _) => {
                if let Some((_, block)) = &mut open_block {
                    block.entities.push(entity);
                }
            }
            _ => {}
        }
    }
    Err("the file has no ENTITIES section".to_string())
}

fn start_block<'a>(
    entity: &Entity,
    definitions: &mut Definitions,
) -> std::result::Result<(String, Block<'a>), String> {
    let mut key = String::new();
    let mut base_point = [0.0; 3];
    for group in &entity.groups {
        match group.code {
            2 => key = block_key(&group.value),
            10 | 20 | 30 => group.set_axis(&mut base_point)?,
            _ => {}
        }
    }
    if let Some(handle) = entity.groups.iter().rfind(|group| group.code == 330) {
        definitions
            .block_keys_by_handle
            .insert(handle.value.to_vec(), key.clone());
    }
    let block = Block {
        base_point,
        entities: Vec::new(),
    };
    Ok((key, block))
}

fn add_block<'a>(
    blocks: &mut HashMap<String, Block<'a>>,
    key: String,
    block: Block<'a>,
) -> std::result::Result<(), String> {
    let existing_is_drawn = blocks
        .get(&key)
        .map(|existing| !existing.entities.is_empty());
    match existing_is_drawn {
        Some(true) if !block.entities.is_empty() => {
            return Err(format!("the file defines block {key} twice"));
        }
        Some(true) => {}
        _ => {
            blocks.insert(key, block);
        }
    }
    Ok(())
}
