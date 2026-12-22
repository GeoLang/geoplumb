mod dat;
mod geometry;
mod map;

use std::path::Path;

use topoi_core::geojson::{Feature, FeatureCollection};

use self::dat::DatFile;
use self::map::MapFile;
use super::super::ogr_text::is_c_space;
use super::super::vector::OgrLayer;
use super::coordsys::crs_from_projection_info;
use super::fields::{MapInfoField, MapInfoFieldType, TextEncoding, charset_encoding};
use super::objects::ordered_bounds;
use super::{atoi, existing_file_with_extension, split_lines, starts_with_word, tokens};

pub(super) fn read_tab(path: &Path) -> Result<OgrLayer, String> {
    // gdal's TABFile::Open looks for an upper case .DAT beside a path ending in upper case .TAB
    let upper_case = path.extension().is_some_and(|extension| extension == "TAB");
    let sibling_extension = |extension: &str| match upper_case {
        true => extension.to_ascii_uppercase(),
        false => extension.to_string(),
    };
    let tab_path = existing_file_with_extension(path, &sibling_extension("tab"))
        .ok_or("no .tab file to open")?;
    let tab_bytes = read_file(&tab_path)?;
    let lines: Vec<&[u8]> = split_lines(&tab_bytes)
        .into_iter()
        .map(|line| {
            let skipped = line.iter().take_while(|&&byte| is_c_space(byte)).count();
            &line[skipped..]
        })
        .collect();
    check_table_kind(&lines)?;
    let encoding = charset_encoding(&first_pass_charset(&lines)?);

    let dat_path = existing_file_with_extension(&tab_path, &sibling_extension("dat"))
        .ok_or("no .dat file beside the .tab")?;
    let dat = DatFile::parse(read_file(&dat_path)?, dat_path.display().to_string())?;
    let fields = parse_fields(&lines, &dat, encoding)?;

    // gdal's TABFile::Open picks the case of the .map and .id extensions from the .dat it found
    let dat_upper_case = dat_path
        .extension()
        .is_some_and(|extension| extension == "DAT");
    let map_extension = if dat_upper_case { "MAP" } else { "map" };
    let map = match existing_file_with_extension(&dat_path, map_extension) {
        Some(map_path) => Some(open_map(&map_path)?),
        None => None,
    };

    let features = read_features(&dat, map.as_ref(), &fields, encoding)?;
    let ogr_geometry_type = map.as_ref().map_or("None", MapFile::ogr_geometry_type);
    let spatial_map = map.as_ref().filter(|_| ogr_geometry_type != "None");
    let crs = match spatial_map {
        Some(map) => crs_from_projection_info(&map.header.projection)?,
        None => None,
    };
    Ok(OgrLayer {
        collection: FeatureCollection { features },
        crs,
        ogr_geometry_type,
        ogr_field_types: fields
            .iter()
            .map(|field| (field.name.clone(), field.field_type.ogr_name()))
            .collect(),
        // gdal's TABFile::IGetExtent reads the extent from the .map header
        extent: spatial_map.map(|map| {
            let [min_x, min_y, max_x, max_y] = map.header.bounds;
            ordered_bounds(
                map.header.coordinate(min_x, min_y),
                map.header.coordinate(max_x, max_y),
            )
        }),
    })
}

fn read_file(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))
}

fn open_map(map_path: &Path) -> Result<MapFile, String> {
    let id_extension = match map_path
        .extension()
        .is_some_and(|extension| extension == "MAP")
    {
        true => "ID",
        false => "id",
    };
    let id_path = existing_file_with_extension(map_path, id_extension)
        .ok_or_else(|| format!("{}: no .id file beside the .map", map_path.display()))?;
    MapFile::parse(
        read_file(map_path)?,
        map_path.display().to_string(),
        read_file(&id_path)?,
        id_path.display().to_string(),
    )
}

fn check_table_kind(lines: &[&[u8]]) -> Result<(), String> {
    // gdal's IMapInfoFile::SmartOpen tells a table from a view or a seamless table by these line prefixes
    let starting = |prefix: &str| lines.iter().any(|line| starts_with_word(line, prefix));
    if starting("create view") {
        return Err("the .tab defines a view table, which geoplumb does not read".to_string());
    }
    if !starting("Fields") {
        let declared_type = lines
            .iter()
            .map(|line| tokens(line, b" \t(),;"))
            .find(|words| words.len() >= 2 && words[0].eq_ignore_ascii_case(b"Type"))
            .map_or("an unknown".to_string(), |words| {
                format!("a {}", String::from_utf8_lossy(&words[1]))
            });
        return Err(format!(
            "the .tab has no Fields line, it describes {declared_type} table rather than a native vector table"
        ));
    }
    if starting("\"\\IsSeamless\" = \"TRUE\"") {
        return Err("the .tab is a seamless table, which geoplumb does not read".to_string());
    }
    Ok(())
}

fn first_pass_charset(lines: &[&[u8]]) -> Result<Vec<u8>, String> {
    // gdal's TABFile::ParseTABFileFirstPass
    let mut charset = b"Neutral".to_vec();
    let mut inside_table_definition = false;
    let mut found_fields = false;
    let mut field_count = 0;
    for (line_index, line) in lines.iter().enumerate() {
        let words = tokens(line, b" \t(),;");
        let [first, second, ..] = words.as_slice() else {
            continue;
        };
        let is = |word: &[u8], keyword: &str| word.eq_ignore_ascii_case(keyword.as_bytes());
        let in_definition = inside_table_definition && !found_fields;
        if is(first, "!version") {
            if atoi(second) == 100 {
                inside_table_definition = true;
                charset = b"Neutral".to_vec();
            }
        } else if is(first, "!charset") {
            charset = second.clone();
        } else if is(first, "Definition") && is(second, "Table") {
            inside_table_definition = true;
        } else if in_definition && (is(first, "Type") || is(first, "FORMAT:")) {
            if is(second, "DBF") {
                return Err(
                    "the .tab keeps its data in a .dbf (Type DBF), which geoplumb does not read"
                        .to_string(),
                );
            }
            if !(is(second, "NATIVE") || is(second, "LINKED")) {
                return Err(format!(
                    "unsupported table type '{}'",
                    String::from_utf8_lossy(second)
                ));
            }
        } else if in_definition && (is(first, "Fields") || is(first, "FIELDS:")) {
            found_fields = true;
            field_count = atoi(second);
            check_field_count(field_count, line_index, lines.len())?;
            inside_table_definition = false;
        }
    }
    if field_count == 0 {
        return Err("the .tab has no table field definition".to_string());
    }
    Ok(charset)
}

fn check_field_count(field_count: i32, line_index: usize, line_count: usize) -> Result<(), String> {
    let fits = usize::try_from(field_count).is_ok_and(|count| line_index + count < line_count);
    if !(1..=2048).contains(&field_count) || !fits {
        return Err(format!(
            "invalid number of fields ({field_count}) at line {}",
            line_index + 1
        ));
    }
    Ok(())
}

fn parse_fields(
    lines: &[&[u8]],
    dat: &DatFile,
    encoding: &TextEncoding,
) -> Result<Vec<MapInfoField>, String> {
    // gdal's TABFile::ParseTABFileFields reads the field count after the first line starting with Fields
    let (fields_line, line) = lines
        .iter()
        .enumerate()
        .find(|(_, line)| starts_with_word(line, "Fields") && line.len() >= 7)
        .ok_or("the .tab has no table field definition")?;
    let field_count = atoi(&line[7..]);
    check_field_count(field_count, fields_line, lines.len())?;
    let mut fields = Vec::new();
    for (index, line) in lines[fields_line + 1..]
        .iter()
        .take(field_count as usize)
        .enumerate()
    {
        let words = tokens(line, b" \t(),;");
        let failed = || {
            format!(
                "failed to parse the field definition at line {}",
                fields_line + index + 2
            )
        };
        let field_type = MapInfoFieldType::from_tokens(&words).ok_or_else(failed)?;
        let width = |position: usize| atoi(&words[position]);
        let (width, precision) = match field_type {
            MapInfoFieldType::Char => (width(2), 0),
            MapInfoFieldType::Decimal => (width(2), width(3)),
            _ => (0, 0),
        };
        dat.check_field(index, field_type, width, precision)
            .map_err(|mismatch| format!("{}: {mismatch}", failed()))?;
        fields.push(MapInfoField {
            name: encoding.decode(&words[0]),
            field_type,
        });
    }
    Ok(fields)
}

fn read_features(
    dat: &DatFile,
    map: Option<&MapFile>,
    fields: &[MapInfoField],
    encoding: &TextEncoding,
) -> Result<Vec<Feature>, String> {
    // gdal's TABFile::GetNextFeatureId walks the record numbers, skipping deleted records without an object
    let mut features = Vec::new();
    for feature_id in 1..=dat.record_count {
        let object = match map {
            Some(map) => map.object(feature_id)?,
            None => None,
        };
        let record = dat.record(feature_id)?;
        if record.deleted && object.is_none() {
            continue;
        }
        if record.deleted {
            return Err(format!(
                "feature {feature_id} has a .map object but its .dat record is deleted"
            ));
        }
        let properties = record.properties(fields, encoding)?;
        let geometry = match (map, object) {
            (Some(map), Some(object)) => geometry::read_geometry(map, object)
                .map_err(|e| format!("feature {feature_id}: {e}"))?,
            _ => None,
        };
        features.push(Feature {
            id: Some(u64::from(feature_id.unsigned_abs()).into()),
            geometry,
            properties,
        });
    }
    Ok(features)
}
