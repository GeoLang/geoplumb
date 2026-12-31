use super::numbers::gdal_atof;
use super::table::{FieldKind, RowValue, Table};
use super::xml::{Element, parse_xml};
use super::{CoordinateResolution, GeodatabaseFiles};

#[derive(Debug, Clone, PartialEq)]
pub struct CatalogItem {
    pub name: String,
    pub path: String,
    pub uuid: String,
    pub type_uuid: String,
    pub definition: Option<String>,
    pub documentation: Option<String>,
}

pub(super) fn read_items(
    files: &impl GeodatabaseFiles,
    items_number: u64,
) -> Result<Vec<CatalogItem>, String> {
    let in_items = |message: String| format!("GDB_Items: {message}");
    let items = Table::open(files, items_number).map_err(in_items)?;
    let column = |name: &str, kind: FieldKind| items.field_index(name, kind).map_err(in_items);
    let name = column("Name", FieldKind::String)?;
    let item_path = column("Path", FieldKind::String)?;
    let uuid = column("UUID", FieldKind::GlobalId)?;
    let type_uuid = column("Type", FieldKind::Guid)?;
    let definition = column("Definition", FieldKind::Xml)?;
    let documentation = column("Documentation", FieldKind::Xml)?;
    let mut read = Vec::with_capacity(items.rows.len());
    for &(object_id, offset) in &items.rows {
        let mut values = items
            .row_values(offset)
            .map_err(|e| in_items(format!("row {object_id}: {e}")))?;
        let mut text = |index: usize| match std::mem::replace(&mut values[index], RowValue::Null) {
            RowValue::Text(text) => Some(text),
            _ => None,
        };
        let uuid = text(uuid).ok_or_else(|| in_items(format!("row {object_id} has no UUID")))?;
        read.push(CatalogItem {
            name: text(name).unwrap_or_default(),
            path: text(item_path).unwrap_or_default(),
            uuid,
            type_uuid: text(type_uuid).unwrap_or_default(),
            definition: text(definition),
            documentation: text(documentation),
        });
    }
    Ok(read)
}

pub(super) fn table_info(document: &Element) -> Option<&Element> {
    document
        .children
        .iter()
        .find(|info| matches!(info.name.as_str(), "DEFeatureClassInfo" | "DETableInfo"))
}

pub(super) fn parse_definition(item: &CatalogItem) -> Result<Option<Element>, String> {
    item.definition
        .as_deref()
        .map(|xml| parse_xml(xml).map_err(|e| format!("GDB_Items {}: {e}", item.name)))
        .transpose()
}

fn xml_true(text: &str) -> bool {
    // gdal's CPLTestBool reads these as true
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "true" | "yes" | "on" | "1"
    )
}

pub(super) struct TableDefinition {
    pub(super) time_in_utc: bool,
    pub(super) field_domains: Vec<(String, String)>,
    pub(super) shape_type: Option<String>,
    pub(super) has_z: bool,
    pub(super) has_m: bool,
    pub(super) resolution: CoordinateResolution,
}

pub(super) fn table_definition(info: &Element) -> TableDefinition {
    let flag = |name: &str| info.child(name).is_some_and(|flag| xml_true(&flag.text));
    // gdal's OpenFileGDB takes a field's domain from the GPFieldInfoEx of the same name
    let field_domains = info
        .child("GPFieldInfoExs")
        .into_iter()
        .flat_map(|fields| fields.children_named("GPFieldInfoEx"))
        .filter_map(|field| {
            let name = field.child("Name")?.text.clone();
            let domain = field.child("DomainName")?.text.clone();
            (!domain.is_empty()).then_some((name, domain))
        })
        .collect();
    // gdal's GDBGridSettingsToOGR takes each resolution as one over a positive scale
    let resolution = |scale: &str| {
        info.child("SpatialReference")?
            .child(scale)
            .map(|scale| gdal_atof(&scale.text))
            .filter(|&scale| scale > 0.0)
            .map(|scale| 1.0 / scale)
    };
    TableDefinition {
        time_in_utc: flag("IsTimeInUTC"),
        field_domains,
        shape_type: info
            .child("ShapeType")
            .filter(|_| info.child("ShapeFieldName").is_some())
            .map(|shape_type| shape_type.text.trim().to_string()),
        has_z: flag("HasZ"),
        has_m: flag("HasM"),
        resolution: CoordinateResolution {
            xy: resolution("XYScale"),
            z: resolution("ZScale"),
            m: resolution("MScale"),
        },
    }
}
