use std::fs;
use std::path::{Component, Path, PathBuf};

use terrano_core::RpcCoefficients;

use crate::elements::reflectance::dimap_reflectance_scales;
use crate::elements::rpc::{
    RpcMetadata, coefficients_from_metadata, fifteen_significant_digits, in_file, sibling,
};
use crate::elements::scene_image::{ImageFile, LevelSize, SceneImage, SceneTile};
use crate::elements::sensor_ortho::OpenedScene;
use crate::elements::xml::{Element, parse_xml};
use crate::error::Result;

// gdal's GDALMDReaderPleiades names these four profiles as sensor products
const SENSOR_PROFILES: [&str; 4] = ["PHR_SENSOR", "S6_SENSOR", "S7_SENSOR", "PNEO_SENSOR"];

pub(crate) fn parsed_document(path: &Path) -> Result<Element> {
    let text = fs::read_to_string(path).map_err(|e| in_file(path, e.to_string()))?;
    root_element(path, &text)
}

pub(crate) fn root_element(path: &Path, text: &str) -> Result<Element> {
    let mut document = parse_xml(text).map_err(|message| in_file(path, message))?;
    match document.children.is_empty() {
        true => Err(in_file(path, "has no root element".to_string())),
        false => Ok(document.children.swap_remove(0)),
    }
}

pub(crate) fn text_at<'a>(element: &'a Element, file: &Path, path: &str) -> Result<&'a str> {
    element
        .path_ignoring_case(path)
        .map(|found| found.text.trim())
        .ok_or_else(|| in_file(file, format!("has no {path}")))
}

fn count_at(element: &Element, file: &Path, path: &str) -> Result<usize> {
    let text = text_at(element, file, path)?;
    match text.parse() {
        Ok(count) if count > 0 => Ok(count),
        _ => Err(in_file(
            file,
            format!("has {path} {text:?}, which is no count"),
        )),
    }
}

fn attribute_count(element: &Element, file: &Path, name: &str) -> Result<usize> {
    let text = element
        .attribute(name)
        .ok_or_else(|| in_file(file, format!("has a <{}> with no {name}", element.name)))?;
    match text.trim().parse() {
        Ok(count) if count > 0 => Ok(count),
        _ => Err(in_file(
            file,
            format!("has {name} {text:?}, which is no count"),
        )),
    }
}

fn beside(dim: &Path, href: &str) -> Result<PathBuf> {
    let relative = PathBuf::from(href);
    if relative
        .components()
        .any(|part| part == Component::ParentDir)
    {
        return Err(in_file(dim, format!("names {href}, outside its directory")));
    }
    let joined = dim.parent().unwrap_or(Path::new(".")).join(&relative);
    let name = joined
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| in_file(dim, format!("names {href}, which has no file name")))?;
    // gdal's CPLFormCIFilenameSafe finds the file whatever the case of its name
    sibling(&joined, name)?.ok_or_else(|| in_file(dim, format!("names {href}, which is missing")))
}

fn rpc_file(dim: &Path, document: &Element) -> Result<PathBuf> {
    let models = document
        .path_ignoring_case("Geoposition.Geoposition_Models")
        .ok_or_else(|| in_file(dim, "has no Geoposition.Geoposition_Models".to_string()))?;
    let href = models
        .children
        .iter()
        .filter(|model| model.name.eq_ignore_ascii_case("Rational_Function_Model"))
        .flat_map(|model| &model.children)
        .find(|component| {
            component
                .child_ignoring_case("COMPONENT_TITLE")
                .is_some_and(|title| title.text.trim() == "RPC Model")
        })
        .and_then(|component| component.child_ignoring_case("COMPONENT_PATH"))
        .and_then(|path| path.attribute("href"))
        .filter(|href| !href.is_empty())
        .ok_or_else(|| in_file(dim, "has no RPC Model component".to_string()))?;
    beside(dim, href)
}

fn rpc_coefficients(rpc: &Path) -> Result<RpcCoefficients> {
    let document = parsed_document(rpc)?;
    let model = document
        .descendant_ignoring_case("Global_RFM")
        .or_else(|| document.descendant_ignoring_case("Rational_Function_Model"))
        .ok_or_else(|| {
            in_file(
                rpc,
                "has no Global_RFM and no Rational_Function_Model".to_string(),
            )
        })?;
    let mut metadata = RpcMetadata::new();
    for name in [
        "LINE_OFF",
        "SAMP_OFF",
        "LAT_OFF",
        "LONG_OFF",
        "HEIGHT_OFF",
        "LINE_SCALE",
        "SAMP_SCALE",
        "LAT_SCALE",
        "LONG_SCALE",
        "HEIGHT_SCALE",
    ] {
        let value = text_at(model, rpc, &format!("RFM_Validity.{name}"))?;
        metadata.insert(name, value.to_string());
    }
    for name in [
        "LINE_NUM_COEFF",
        "LINE_DEN_COEFF",
        "SAMP_NUM_COEFF",
        "SAMP_DEN_COEFF",
    ] {
        let values = (1..=20)
            .map(|index| {
                let field = format!("{name}_{index}");
                // gdal's LoadRPCXmlFile reads Inverse_Model first and GroundtoImage_Values for each missing value
                text_at(model, rpc, &format!("Inverse_Model.{field}"))
                    .or_else(|_| text_at(model, rpc, &format!("GroundtoImage_Values.{field}")))
            })
            .collect::<Result<Vec<&str>>>()?;
        metadata.insert(name, values.join(" "));
    }
    let coefficients =
        coefficients_from_metadata(&metadata).map_err(|message| in_file(rpc, message))?;
    // gdal's LoadRPCXmlFile moves the corner pixel of PHR and SPOT RPCs from 1,1 to 0,0, and PNEO's is 0,0 already
    let profile = document
        .path_ignoring_case("Metadata_Identification.METADATA_PROFILE")
        .map_or("PHR_SENSOR", |profile| profile.text.trim());
    let corner = match profile.eq_ignore_ascii_case("PNEO_SENSOR") {
        true => 0.0,
        false => 1.0,
    };
    Ok(RpcCoefficients {
        line_offset: fifteen_significant_digits(coefficients.line_offset - corner),
        sample_offset: fifteen_significant_digits(coefficients.sample_offset - corner),
        ..coefficients
    })
}

fn center_height(dim: &Path, document: &Element) -> Result<Option<f64>> {
    // gdal's LoadRPCXmlFile reads HEIGHT_DEFAULT only under a Dimap_Document root
    if !document.name.eq_ignore_ascii_case("Dimap_Document") {
        return Ok(None);
    }
    let Some(height) = document.path_ignoring_case("Dataset_Content.Dataset_Extent.Center.H")
    else {
        return Ok(None);
    };
    let text = height.text.trim();
    text.parse()
        .map(Some)
        .map_err(|_| in_file(dim, format!("has Center.H {text:?}, which is no number")))
}

struct TileEntry {
    part: usize,
    row: usize,
    column: usize,
    path: PathBuf,
}

fn tile_entries(dim: &Path, document: &Element) -> Result<Vec<TileEntry>> {
    let access = document
        .path_ignoring_case("Raster_Data.Data_Access")
        .ok_or_else(|| in_file(dim, "has no Raster_Data.Data_Access".to_string()))?;
    let first = access
        .children
        .iter()
        .position(|child| child.name.eq_ignore_ascii_case("Data_Files"))
        .ok_or_else(|| in_file(dim, "has no Raster_Data.Data_Access.Data_Files".to_string()))?;
    let mut entries = Vec::new();
    // gdal's DIMAPDataset reads Data_Files and every element after it, one part each
    for (part, files) in access.children[first..].iter().enumerate() {
        for file in files
            .children
            .iter()
            .filter(|file| file.name == "Data_File")
        {
            let href = file
                .child_ignoring_case("DATA_FILE_PATH")
                .and_then(|path| path.attribute("href"))
                .ok_or_else(|| {
                    in_file(dim, "has a Data_File with no DATA_FILE_PATH".to_string())
                })?;
            entries.push(TileEntry {
                part,
                row: attribute_count(file, dim, "tile_R")?,
                column: attribute_count(file, dim, "tile_C")?,
                path: beside(dim, href)?,
            });
        }
    }
    match entries.is_empty() {
        true => Err(in_file(dim, "lists no Data_File".to_string())),
        false => Ok(entries),
    }
}

pub(crate) fn dimap_scene(dim: &Path, toa_reflectance: bool) -> Result<OpenedScene> {
    let document = parsed_document(dim)?;
    if !["Dimap_Document", "PHR_DIMAP_Document"]
        .iter()
        .any(|root| document.name.eq_ignore_ascii_case(root))
    {
        return Err(in_file(
            dim,
            format!("has root <{}>, and is no DIMAP document", document.name),
        ));
    }
    let version = document
        .path_ignoring_case("Metadata_Identification.METADATA_FORMAT")
        .and_then(|format| format.attribute("version"))
        .and_then(|version| version.trim().parse::<f64>().ok())
        .unwrap_or(1.0);
    if version < 2.0 {
        return Err(in_file(
            dim,
            format!("is DIMAP {version}, and geoplumb reads DIMAP v2"),
        ));
    }
    if document.child_ignoring_case("Raster_Data").is_none() {
        return Err(in_file(
            dim,
            "has no Raster_Data, as a volume file, and a dimap layer opens a product's DIM_*.XML"
                .to_string(),
        ));
    }
    let profile = text_at(&document, dim, "Metadata_Identification.METADATA_PROFILE")?;
    if !SENSOR_PROFILES
        .iter()
        .any(|sensor| profile.eq_ignore_ascii_case(sensor))
    {
        return Err(in_file(
            dim,
            format!(
                "is a {profile} product, and a dimap layer reads the sensor profiles {SENSOR_PROFILES:?}"
            ),
        ));
    }
    let dimensions = document
        .path_ignoring_case("Raster_Data.Raster_Dimensions")
        .ok_or_else(|| in_file(dim, "has no Raster_Data.Raster_Dimensions".to_string()))?;
    let size = LevelSize {
        width: count_at(dimensions, dim, "NCOLS")?,
        height: count_at(dimensions, dim, "NROWS")?,
    };
    let bands = count_at(dimensions, dim, "NBANDS")?;
    let tiling = dimensions.path_ignoring_case("Tile_Set.Regular_Tiling");
    for overlap in ["OVERLAP_ROW", "OVERLAP_COL"] {
        let overlapping = tiling
            .and_then(|tiling| tiling.child_ignoring_case(overlap))
            .is_some_and(|value| {
                value
                    .text
                    .trim()
                    .parse::<i64>()
                    .is_ok_and(|count| count > 0)
            });
        if overlapping {
            return Err(in_file(
                dim,
                format!("has a positive {overlap}, and geoplumb reads tiles that do not overlap"),
            ));
        }
    }
    let spectral_processing = document
        .path_ignoring_case("Processing_Information.Product_Settings.SPECTRAL_PROCESSING")
        .map_or("", |value| value.text.trim());
    // gdal's DIMAPDataset reads MS-FS and PMS-FS products as an RGB file and a NED file per tile
    let two_files_per_tile = matches!(spectral_processing, "MS-FS" | "PMS-FS");
    let entries = tile_entries(dim, &document)?;
    let tile_size = match tiling.and_then(|tiling| tiling.child_ignoring_case("NTILES_SIZE")) {
        Some(tile_size) => Some(LevelSize {
            width: attribute_count(tile_size, dim, "ncols")?,
            height: attribute_count(tile_size, dim, "nrows")?,
        }),
        None => None,
    };
    let one_tile = entries
        .iter()
        .all(|entry| entry.row == 1 && entry.column == 1);
    let tiles = entries
        .into_iter()
        .map(|entry| {
            let file = ImageFile::open(&entry.path)?;
            let tile_size = match (tile_size, one_tile) {
                (Some(tile_size), _) => tile_size,
                (None, true) => size,
                (None, false) => {
                    return Err(in_file(dim, "has several tiles and no NTILES_SIZE".to_string()));
                }
            };
            let column = (entry.column - 1) * tile_size.width;
            let row = (entry.row - 1) * tile_size.height;
            if column >= size.width || row >= size.height {
                return Err(in_file(
                    dim,
                    format!(
                        "places tile R{}C{} outside its {} by {} image",
                        entry.row, entry.column, size.width, size.height
                    ),
                ));
            }
            let tile_bands = file.bands();
            let first_band = match (two_files_per_tile, entry.part) {
                (false, 0) if tile_bands == bands => 0,
                (true, 0) if tile_bands == 3 && bands == 6 => 0,
                (true, 1) if tile_bands == 3 && bands == 6 => 3,
                _ => {
                    return Err(file.error(format!(
                        "has {tile_bands} bands in part {} of a {spectral_processing} product of {bands}",
                        entry.part + 1
                    )));
                }
            };
            Ok(SceneTile {
                file,
                column,
                row,
                columns: tile_size.width.min(size.width - column),
                rows: tile_size.height.min(size.height - row),
                first_band,
            })
        })
        .collect::<Result<Vec<SceneTile>>>()?;
    let bands = u16::try_from(bands).map_err(|_| in_file(dim, format!("has {bands} bands")))?;
    Ok(OpenedScene {
        image: SceneImage::mosaic(size, bands, tiles)?,
        geometry: Box::new(rpc_coefficients(&rpc_file(dim, &document)?)?),
        radiometry: match toa_reflectance {
            true => Some(Box::new(dimap_reflectance_scales(dim, usize::from(bands))?)),
            false => None,
        },
        center_height: center_height(dim, &document)?,
        band_nodata: None,
        dem_near_output_resolution: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rpc_xml(profile: &str) -> String {
        let mut validity = String::new();
        for (name, value) in [
            ("LINE_OFF", "812"),
            ("SAMP_OFF", "850.5"),
            ("LAT_OFF", "41.8791"),
            ("LONG_OFF", "12.5798"),
            ("HEIGHT_OFF", "95"),
            ("LINE_SCALE", "938"),
            ("SAMP_SCALE", "1152"),
            ("LAT_SCALE", "0.015"),
            ("LONG_SCALE", "0.0225"),
            ("HEIGHT_SCALE", "501"),
        ] {
            validity.push_str(&format!("<{name}>{value}</{name}>"));
        }
        let mut inverse = String::new();
        for name in [
            "LINE_NUM_COEFF",
            "LINE_DEN_COEFF",
            "SAMP_NUM_COEFF",
            "SAMP_DEN_COEFF",
        ] {
            for index in 1..=20 {
                inverse.push_str(&format!("<{name}_{index}>{index}</{name}_{index}>"));
            }
        }
        format!(
            "<?xml version=\"1.0\"?><Dimap_Document><Metadata_Identification>\
             <METADATA_PROFILE>{profile}</METADATA_PROFILE></Metadata_Identification>\
             <Rational_Function_Model><Global_RFM><Inverse_Model>{inverse}</Inverse_Model>\
             <RFM_Validity>{validity}</RFM_Validity></Global_RFM></Rational_Function_Model>\
             </Dimap_Document>"
        )
    }

    #[test]
    fn rpc_offsets_move_to_the_corner_pixel_except_under_pneo() {
        let directory = tempfile::tempdir().unwrap();
        let rpc = directory.path().join("RPC_x.XML");
        // gdal 3.13.3's gdalinfo on gdal's dimap2 single_component product with these values in RPC_foo.XML
        for (profile, line_offset, sample_offset) in [
            ("PHR_SENSOR", 811.0, 849.5),
            ("S6_SENSOR", 811.0, 849.5),
            ("PNEO_SENSOR", 812.0, 850.5),
            ("OTHER_PROFILE", 811.0, 849.5),
        ] {
            fs::write(&rpc, rpc_xml(profile)).unwrap();
            let coefficients = rpc_coefficients(&rpc).unwrap();
            assert_eq!(
                (coefficients.line_offset, coefficients.sample_offset),
                (line_offset, sample_offset),
                "{profile}"
            );
            assert_eq!(coefficients.error_bias, -1.0);
            assert_eq!(coefficients.line_numerator[19], 20.0);
        }
    }

    #[test]
    fn the_default_height_is_the_dim_center_height_under_dimap_document_only() {
        let dim = Path::new("DIM_x.XML");
        let center = "<Dataset_Content><Dataset_Extent><Center><H>123.45</H></Center>\
                      </Dataset_Extent></Dataset_Content>";
        let document = |root: &str| {
            parse_xml(&format!("<{root}>{center}</{root}>"))
                .unwrap()
                .children
                .remove(0)
        };
        assert_eq!(
            center_height(dim, &document("Dimap_Document")).unwrap(),
            Some(123.45)
        );
        assert_eq!(
            center_height(dim, &document("PHR_DIMAP_Document")).unwrap(),
            None
        );
    }
}
