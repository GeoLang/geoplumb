use std::collections::{BTreeMap, HashMap};
use std::f64::consts::PI;
use std::rc::Rc;

use super::dimension_style::DimensionStyle;
use super::entities::{translate_attribute, translate_entity};
use super::feature::{BlockInsert, Drawn, DxfFeature, Placement};
use super::geometry::{ObjectAxes, Shape, Vertex, plus};
use super::groups::{Entity, Group};
use super::text::TextDecoder;

// gdal's limit on blocks inside blocks
const MAX_BLOCK_DEPTH: usize = 128;
// blocks inside blocks multiply, so a file of a few kilobytes can expand past any memory
const MAX_INSERTED_BYTES: usize = 2 << 30;

pub(super) struct Block<'a> {
    pub base_point: Vertex,
    pub entities: Vec<Entity<'a>>,
}

pub(super) fn block_key(name: &[u8]) -> String {
    // autocad matches block names without regard to case
    name.trim_ascii()
        .to_ascii_uppercase()
        .iter()
        .map(|&byte| char::from(byte))
        .collect()
}

#[derive(Clone)]
pub(super) struct BlockContent {
    pub base_point: Vertex,
    pub features: Rc<Vec<DxfFeature>>,
    expanded_bytes: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum InsertMode {
    MergedShapes,
    SeparateFeatures,
}

#[derive(Default)]
pub(super) struct Definitions<'a> {
    pub dimension_styles: HashMap<Vec<u8>, DimensionStyle>,
    pub block_keys_by_handle: HashMap<Vec<u8>, String>,
    pub blocks: HashMap<String, Block<'a>>,
}

pub(super) struct Translator<'a> {
    pub definitions: Definitions<'a>,
    pub skipped: BTreeMap<String, usize>,
    decoder: TextDecoder,
    contents: HashMap<String, BlockContent>,
    open_blocks: Vec<String>,
    inserted_bytes: usize,
}

impl<'a> Translator<'a> {
    pub(super) fn new(definitions: Definitions<'a>, decoder: TextDecoder) -> Self {
        Translator {
            definitions,
            skipped: BTreeMap::new(),
            decoder,
            contents: HashMap::new(),
            open_blocks: Vec::new(),
            inserted_bytes: 0,
        }
    }

    pub(super) fn decode(&self, group: &Group) -> Result<String, String> {
        self.decoder
            .decode(&group.value)
            .map_err(|problem| group.error(&problem))
    }

    pub(super) fn feature(&self, entity: &Entity) -> Result<DxfFeature, String> {
        DxfFeature::from_entity(entity, &self.decoder)
    }

    pub(super) fn skip(&mut self, what: String) {
        *self.skipped.entry(what).or_default() += 1;
    }

    fn skip_missing(&mut self, key: &str) {
        self.skip(format!("INSERT of the missing block {key}"));
    }

    pub(super) fn top_level_features(
        &mut self,
        entity: &Entity,
    ) -> Result<Vec<DxfFeature>, String> {
        if entity.kind != "INSERT" {
            return translate_entity(self, entity);
        }
        let mut features = Vec::new();
        for mut cell in self.insert_cells(entity)? {
            let insert = cell.insert.take().expect("an insert cell has its block");
            features.extend(self.insert_block(
                &insert.block_key,
                insert.placement,
                cell,
                InsertMode::MergedShapes,
            )?);
            features.extend(insert.attributes);
        }
        Ok(features)
    }

    pub(super) fn content(&mut self, key: &str) -> Result<Option<BlockContent>, String> {
        if let Some(content) = self.contents.get(key) {
            return Ok(Some(content.clone()));
        }
        if self.open_blocks.iter().any(|open| open == key) {
            return Err(format!(
                "block {key} is inserted inside itself, through {}",
                self.open_blocks.join(", ")
            ));
        }
        if self.open_blocks.len() >= MAX_BLOCK_DEPTH {
            return Err(format!(
                "block {key} is inserted more than {MAX_BLOCK_DEPTH} blocks deep"
            ));
        }
        let Some(block) = self.definitions.blocks.remove(key) else {
            return Ok(None);
        };
        self.open_blocks.push(key.to_string());
        let mut features = Vec::new();
        for entity in &block.entities {
            features.extend(match entity.kind.as_str() {
                "INSERT" => self.insert_cells(entity)?,
                _ => translate_entity(self, entity)?,
            });
        }
        let mut expanded_bytes: usize = 0;
        for feature in &features {
            expanded_bytes = expanded_bytes.saturating_add(feature.byte_size());
            let Some(insert) = &feature.insert else {
                continue;
            };
            match self.content(&insert.block_key)? {
                Some(inner) => {
                    expanded_bytes = expanded_bytes.saturating_add(inner.expanded_bytes);
                }
                None => self.skip_missing(&insert.block_key),
            }
        }
        self.open_blocks.pop();
        let content = BlockContent {
            base_point: block.base_point,
            features: Rc::new(features),
            expanded_bytes,
        };
        self.contents.insert(key.to_string(), content.clone());
        Ok(Some(content))
    }

    fn insert_cells(&mut self, entity: &Entity) -> Result<Vec<DxfFeature>, String> {
        let mut block_key_text = String::new();
        let mut placement = Placement::default();
        let (mut columns, mut rows) = (1, 1);
        let (mut column_spacing, mut row_spacing) = (0.0, 0.0);
        for group in &entity.groups {
            match group.code {
                2 => block_key_text = block_key(&group.value),
                10 | 20 | 30 => group.set_axis(&mut placement.insertion_point)?,
                41 => placement.scale[0] = group.real()?,
                42 => placement.scale[1] = group.real()?,
                43 => placement.scale[2] = group.real()?,
                44 => column_spacing = group.real()?,
                45 => row_spacing = group.real()?,
                50 => placement.rotation = group.real()? * PI / 180.0,
                // autocad takes a count of 0 as 1
                70 => columns = group.count()?.max(1),
                71 => rows = group.count()?.max(1),
                _ => {}
            }
        }
        let template = self.feature(entity)?;
        let axes = ObjectAxes::from_extrusion(template.extrusion);
        let mut attributes = Vec::new();
        for child in &entity.children {
            attributes.extend(translate_attribute(self, child)?);
        }
        let attribute_bytes: usize = attributes.iter().map(DxfFeature::byte_size).sum();
        let cell_bytes = template.byte_size() + attribute_bytes;
        self.charge(
            cell_bytes.saturating_mul(rows).saturating_mul(columns),
            &block_key_text,
        )?;
        let (sine, cosine) = placement.rotation.sin_cos();
        let mut cells = Vec::new();
        for row in 0..rows {
            for column in 0..columns {
                let along = column as f64 * column_spacing;
                let up = row as f64 * row_spacing;
                let offset = [along * cosine - up * sine, along * sine + up * cosine, 0.0];
                let world_offset = axes.to_world(offset);
                let mut attributes = attributes.clone();
                for shape in attributes
                    .iter_mut()
                    .filter_map(|attribute| attribute.shape.as_mut())
                {
                    shape.map_vertices(&|vertex| *vertex = plus(*vertex, world_offset));
                }
                cells.push(DxfFeature {
                    insert: Some(Box::new(BlockInsert {
                        block_key: block_key_text.clone(),
                        placement: Placement {
                            insertion_point: plus(placement.insertion_point, offset),
                            ..placement
                        },
                        attributes,
                    })),
                    ..template.clone()
                });
            }
        }
        Ok(cells)
    }

    pub(super) fn insert_block(
        &mut self,
        key: &str,
        placement: Placement,
        owner: DxfFeature,
        mode: InsertMode,
    ) -> Result<Vec<DxfFeature>, String> {
        let Some(content) = self.content(key)? else {
            self.skip_missing(key);
            return Ok(Vec::new());
        };
        self.charge(content.expanded_bytes, key)?;
        Ok(self.placed(&content, placement, owner, mode))
    }

    fn placed(
        &self,
        content: &BlockContent,
        placement: Placement,
        owner: DxfFeature,
        mode: InsertMode,
    ) -> Vec<DxfFeature> {
        let axes = ObjectAxes::from_extrusion(owner.extrusion);
        let mut shapes = Vec::new();
        let mut separate = Vec::new();
        for feature in content.features.iter() {
            if feature.is_attribute_definition {
                continue;
            }
            let mut nested = feature.clone();
            let parts = match nested.insert.take() {
                Some(insert) => {
                    nested.paper_space |= owner.paper_space;
                    let inner = self.contents.get(&insert.block_key);
                    let mut parts = inner.map_or_else(Vec::new, |inner| {
                        self.placed(inner, insert.placement, nested, mode)
                    });
                    parts.extend(insert.attributes);
                    parts
                }
                None => vec![nested],
            };
            for mut part in parts {
                if let Some(shape) = &mut part.shape {
                    placement.place(&axes, content.base_point, shape);
                }
                let merges = mode == InsertMode::MergedShapes && part.drawn != Drawn::Text;
                match part.shape.take_if(|_| merges) {
                    Some(shape) => shapes.push(shape),
                    None => {
                        part.inherit_from(&owner);
                        separate.push(part);
                    }
                }
            }
        }
        let merged = Shape::merged(shapes).map(|shape| owner.with_shape(shape));
        merged.into_iter().chain(separate).collect()
    }

    fn charge(&mut self, bytes: usize, key: &str) -> Result<(), String> {
        self.inserted_bytes = self.inserted_bytes.saturating_add(bytes);
        if self.inserted_bytes > MAX_INSERTED_BYTES {
            return Err(format!(
                "inserting the file's blocks takes more than {} GiB, at block {key}",
                MAX_INSERTED_BYTES >> 30
            ));
        }
        Ok(())
    }
}
