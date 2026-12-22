use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::elements::reflectance::digital_globe_reflectance_scales;
use crate::elements::rpc::{KeywordText, in_file, sibling, sidecar_rpc_coefficients};
use crate::elements::scene_image::{LevelSize, SceneImage, SceneTile, TileReader};
use crate::elements::sensor_ortho::OpenedScene;
use crate::elements::xml::parse_xml;
use crate::error::Result;

fn keyword_count(keywords: &KeywordText, file: &Path, name: &str) -> Result<usize> {
    let value = keywords
        .get(name)
        .ok_or_else(|| in_file(file, format!("has no {name}")))?;
    value
        .trim()
        .parse()
        .map_err(|_| in_file(file, format!("has {name} {value:?}, which is no count")))
}

fn image_size(til: &Path, stem: &str) -> Result<LevelSize> {
    // gdal's TILDataset takes the image size from the .IMD, or from the IMD node of an <isd> XML
    if let Some(imd) = sibling(til, &format!("{stem}.IMD"))? {
        let text = fs::read_to_string(&imd).map_err(|e| in_file(&imd, e.to_string()))?;
        let keywords = KeywordText::parse(&text).map_err(|message| in_file(&imd, message))?;
        return Ok(LevelSize {
            width: keyword_count(&keywords, &imd, "numColumns")?,
            height: keyword_count(&keywords, &imd, "numRows")?,
        });
    }
    let xml = sibling(til, &format!("{stem}.XML"))?.ok_or_else(|| {
        in_file(
            til,
            format!("has no {stem}.IMD and no {stem}.XML beside it, which give the image size"),
        )
    })?;
    let text = fs::read_to_string(&xml).map_err(|e| in_file(&xml, e.to_string()))?;
    let document = parse_xml(&text).map_err(|message| in_file(&xml, message))?;
    let imd = document
        .children
        .first()
        .and_then(|root| root.descendant_ignoring_case("IMD"))
        .ok_or_else(|| in_file(&xml, "has no <IMD>".to_string()))?;
    let count = |name: &str| -> Result<usize> {
        let value = imd
            .child_ignoring_case(name)
            .ok_or_else(|| in_file(&xml, format!("has no <{name}> in <IMD>")))?;
        value.text.trim().parse().map_err(|_| {
            in_file(
                &xml,
                format!("has <{name}> {:?}, which is no count", value.text),
            )
        })
    };
    Ok(LevelSize {
        width: count("NUMCOLUMNS")?,
        height: count("NUMROWS")?,
    })
}

pub(crate) fn til_scene(til: &Path, toa_reflectance: bool) -> Result<OpenedScene> {
    let stem = til
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| in_file(til, "has no file name".to_string()))?;
    let text = fs::read_to_string(til).map_err(|e| in_file(til, e.to_string()))?;
    let keywords = KeywordText::parse(&text).map_err(|message| in_file(til, message))?;
    let size = image_size(til, stem)?;
    let coefficients = sidecar_rpc_coefficients(til)?.ok_or_else(|| {
        in_file(
            til,
            format!("has no {stem}.RPB and no <isd> {stem}.XML with an RPB node beside it"),
        )
    })?;
    let directory = til.parent().unwrap_or(Path::new("."));
    let tile_count = keyword_count(&keywords, til, "numTiles")?;
    let tiles = (1..=tile_count)
        .map(|index| {
            let key = |name: &str| format!("TILE_{index}.{name}");
            let filename = keywords
                .get(&key("filename"))
                .ok_or_else(|| in_file(til, format!("has no {}", key("filename"))))?
                .trim_matches('"');
            let relative = PathBuf::from(filename);
            if relative
                .components()
                .any(|part| part == Component::ParentDir)
            {
                return Err(in_file(
                    til,
                    format!("names tile {filename}, outside its directory"),
                ));
            }
            let path = directory.join(relative);
            let reader = TileReader::open(&path)?;
            let offset = |name: &str| keyword_count(&keywords, til, &key(name));
            let (column, row) = (offset("ULColOffset")?, offset("ULRowOffset")?);
            // gdal's TILDataset takes the lower right offsets as the last pixel of the tile
            let (last_column, last_row) = (offset("LRColOffset")?, offset("LRRowOffset")?);
            if last_column < column || last_row < row {
                return Err(in_file(
                    til,
                    format!("has tile {index} end before it starts"),
                ));
            }
            if column >= size.width || row >= size.height {
                return Err(in_file(
                    til,
                    format!(
                        "places tile {index} outside its {} by {} image",
                        size.width, size.height
                    ),
                ));
            }
            Ok(SceneTile {
                path,
                reader,
                column,
                row,
                columns: (last_column - column + 1).min(size.width - column),
                rows: (last_row - row + 1).min(size.height - row),
                first_band: 0,
            })
        })
        .collect::<Result<Vec<SceneTile>>>()?;
    let first = tiles
        .first()
        .ok_or_else(|| in_file(til, "has numTiles 0".to_string()))?;
    let bands = u16::try_from(first.bands())
        .map_err(|_| in_file(&first.path, format!("has {} bands", first.bands())))?;
    Ok(OpenedScene {
        image: SceneImage::mosaic(size, bands, tiles)?,
        geometry: Box::new(coefficients),
        radiometry: match toa_reflectance {
            true => Some(Box::new(digital_globe_reflectance_scales(
                til,
                usize::from(bands),
            )?)),
            false => None,
        },
        center_height: None,
        band_nodata: None,
        dem_near_output_resolution: false,
    })
}
