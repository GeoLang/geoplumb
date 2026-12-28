use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use terrano_core::{CogReader, RangeRead, RpcCoefficients};

use crate::elements::sensor_heights::{HeightLookup, SensorHeights};
use crate::elements::sensor_ortho::{LevelRatio, SensorGeometry, SensorModel};
use crate::elements::xml::{Element, parse_xml};
use crate::error::{Error, Result};

pub fn rpc_coefficients<R: RangeRead>(
    image: &Path,
    reader: &CogReader<R>,
) -> Result<Option<RpcCoefficients>> {
    if let Some(coefficients) = sidecar_rpc_coefficients(image)? {
        return Ok(Some(coefficients));
    }
    let coefficients = reader
        .rpc_coefficients()
        .map_err(|e| in_file(image, e.to_string()))?;
    Ok(coefficients.map(rounded_like_gdal_metadata))
}

pub(crate) fn in_file(path: &Path, message: String) -> Error {
    Error::Source(format!("{}: {message}", path.display()))
}

pub(crate) fn sidecar_rpc_coefficients(image: &Path) -> Result<Option<RpcCoefficients>> {
    let stem = image
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| in_file(image, "has no file name".to_string()))?;
    // gdal's DigitalGlobe reader comes first and reads the .RPB
    if let Some(rpb) = sibling(image, &format!("{stem}.RPB"))? {
        return sidecar_coefficients(&rpb, rpb_metadata).map(Some);
    }
    let xml = sibling(image, &format!("{stem}.XML"))?;
    let digital_globe_xml = match &xml {
        Some(xml) => starts_with_text(xml, "<isd>")?,
        None => false,
    };
    let imd = sibling(image, &format!("{stem}.IMD"))?.is_some();
    // gdal's DigitalGlobe reader takes an image with an .IMD or an <isd> XML beside it, and the readers of _rpc.txt never look
    if imd || digital_globe_xml {
        return match xml {
            Some(xml) => isd_coefficients(&xml),
            None => Ok(None),
        };
    }
    let Some(text) = sibling(image, &format!("{stem}_rpc.txt"))? else {
        return Ok(None);
    };
    sidecar_coefficients(&text, rpc_text_metadata).map(Some)
}

fn only_child_ignoring_case<'a>(
    element: &'a Element,
    name: &str,
) -> std::result::Result<&'a Element, String> {
    let mut named = element
        .children
        .iter()
        .filter(|child| child.name.eq_ignore_ascii_case(name));
    match (named.next(), named.next()) {
        (Some(child), None) => Ok(child),
        (None, _) => Err(format!("has no <{name}> in <{}>", element.name)),
        (Some(_), Some(_)) => Err(format!("has more than one <{name}> in <{}>", element.name)),
    }
}

fn isd_coefficients(xml: &Path) -> Result<Option<RpcCoefficients>> {
    let text = fs::read_to_string(xml).map_err(|e| in_file(xml, e.to_string()))?;
    let document = parse_xml(&text).map_err(|message| in_file(xml, message))?;
    // gdal's GDALMDReaderDigitalGlobe takes the first <RPB> under the root, and an XML without one gives no RPCs
    let Some(rpb) = document
        .children
        .first()
        .and_then(|root| root.descendant_ignoring_case("RPB"))
    else {
        return Ok(None);
    };
    isd_metadata(rpb)
        .and_then(|metadata| coefficients_from_metadata(&metadata))
        .map(Some)
        .map_err(|message| in_file(xml, message))
}

fn isd_metadata(rpb: &Element) -> std::result::Result<RpcMetadata, String> {
    let image = only_child_ignoring_case(rpb, "IMAGE")?;
    let field = |keyword: &str| {
        keyword
            .strip_prefix("IMAGE.")
            .expect("every .RPB keyword is under IMAGE")
            .to_string()
    };
    let mut metadata = RpcMetadata::new();
    let (singles, lists) = RPC_METADATA_NAMES.split_at(SINGLE_VALUE_NAMES);
    for &(name, keyword) in singles {
        match only_child_ignoring_case(image, &field(keyword)) {
            Ok(element) => {
                metadata.insert(name, element.text.clone());
            }
            Err(_) if is_error_estimate(name) => {}
            Err(message) => return Err(message),
        }
    }
    for &(name, keyword) in lists {
        let field = field(keyword);
        // gdal's LoadRPBXmlNode reads each coefficient list from <fieldList><field>
        let list = only_child_ignoring_case(image, &format!("{field}List"))?;
        metadata.insert(name, only_child_ignoring_case(list, &field)?.text.clone());
    }
    Ok(metadata)
}

fn sidecar_coefficients(
    path: &Path,
    metadata: fn(&str) -> std::result::Result<RpcMetadata, String>,
) -> Result<RpcCoefficients> {
    let text = fs::read_to_string(path).map_err(|e| in_file(path, e.to_string()))?;
    metadata(&text)
        .and_then(|metadata| coefficients_from_metadata(&metadata))
        .map_err(|message| in_file(path, message))
}

pub(crate) fn named_in_product(product: &Path, name: &str) -> Result<PathBuf> {
    let relative = PathBuf::from(name);
    // Path::join drops the directory of the product when the name starts with a slash
    let stays_inside = relative
        .components()
        .all(|part| matches!(part, Component::Normal(_) | Component::CurDir));
    if !stays_inside {
        return Err(in_file(
            product,
            format!("names {name}, outside its directory"),
        ));
    }
    Ok(product.parent().unwrap_or(Path::new(".")).join(relative))
}

pub(crate) fn sibling(image: &Path, name: &str) -> Result<Option<PathBuf>> {
    let directory = match image.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let entries = fs::read_dir(directory).map_err(|e| in_file(directory, e.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|e| in_file(directory, e.to_string()))?;
        // gdal matches sidecar names against the directory listing without regard to case
        if entry
            .file_name()
            .to_str()
            .is_some_and(|file_name| file_name.eq_ignore_ascii_case(name))
        {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

fn starts_with_text(path: &Path, text: &str) -> Result<bool> {
    // gdal's GDALCheckFileHeader searches the first 256 bytes
    let mut head = Vec::with_capacity(256);
    File::open(path)
        .and_then(|file| file.take(256).read_to_end(&mut head))
        .map_err(|e| in_file(path, e.to_string()))?;
    Ok(head
        .windows(text.len())
        .any(|window| window == text.as_bytes()))
}

// gdal's RPC metadata names in GDALLoadRPBFile's order, each with its .RPB keyword
const RPC_METADATA_NAMES: [(&str, &str); 16] = [
    ("ERR_BIAS", "IMAGE.errBias"),
    ("ERR_RAND", "IMAGE.errRand"),
    ("LINE_OFF", "IMAGE.lineOffset"),
    ("SAMP_OFF", "IMAGE.sampOffset"),
    ("LAT_OFF", "IMAGE.latOffset"),
    ("LONG_OFF", "IMAGE.longOffset"),
    ("HEIGHT_OFF", "IMAGE.heightOffset"),
    ("LINE_SCALE", "IMAGE.lineScale"),
    ("SAMP_SCALE", "IMAGE.sampScale"),
    ("LAT_SCALE", "IMAGE.latScale"),
    ("LONG_SCALE", "IMAGE.longScale"),
    ("HEIGHT_SCALE", "IMAGE.heightScale"),
    ("LINE_NUM_COEFF", "IMAGE.lineNumCoef"),
    ("LINE_DEN_COEFF", "IMAGE.lineDenCoef"),
    ("SAMP_NUM_COEFF", "IMAGE.sampNumCoef"),
    ("SAMP_DEN_COEFF", "IMAGE.sampDenCoef"),
];

const SINGLE_VALUE_NAMES: usize = 12;

fn is_error_estimate(name: &str) -> bool {
    matches!(name, "ERR_BIAS" | "ERR_RAND")
}

pub(crate) type RpcMetadata = HashMap<&'static str, String>;

fn rpb_metadata(text: &str) -> std::result::Result<RpcMetadata, String> {
    let keywords = KeywordText::parse(text)?;
    let mut metadata = RpcMetadata::new();
    for (name, keyword) in RPC_METADATA_NAMES {
        let Some(value) = keywords.get(keyword) else {
            if is_error_estimate(name) {
                continue;
            }
            return Err(format!("has no {keyword}"));
        };
        // gdal's GDALLoadRPBFile turns the commas and line ends of a list into spaces and drops its parentheses
        let value = match value.contains(',') {
            false => value.to_string(),
            true => value
                .chars()
                .filter(|c| !matches!(c, '(' | ')'))
                .map(|c| match c {
                    ',' | '\n' | '\r' => ' ',
                    other => other,
                })
                .collect(),
        };
        metadata.insert(name, value);
    }
    Ok(metadata)
}

fn rpc_text_metadata(text: &str) -> std::result::Result<RpcMetadata, String> {
    // gdal's CSLFetchNameValue takes the first line whose name matches without regard to case, before a = or :
    let value_of = |name: &str| {
        text.lines().find_map(|line| {
            let rest = line.get(name.len()..)?;
            let named = line[..name.len()].eq_ignore_ascii_case(name);
            let value = rest.strip_prefix('=').or_else(|| rest.strip_prefix(':'));
            named
                .then_some(value)
                .flatten()
                .map(|value| value.trim_start_matches([' ', '\t']).to_string())
        })
    };
    let mut metadata = RpcMetadata::new();
    let (singles, lists) = RPC_METADATA_NAMES.split_at(SINGLE_VALUE_NAMES);
    for &(name, _) in singles {
        match value_of(name) {
            Some(value) => {
                metadata.insert(name, value);
            }
            None if is_error_estimate(name) => {}
            None => return Err(format!("has no {name}")),
        }
    }
    for &(name, _) in lists {
        let values = (1..=20)
            .map(|index| {
                value_of(&format!("{name}_{index}")).ok_or(format!("has no {name}_{index}"))
            })
            .collect::<std::result::Result<Vec<_>, String>>()?;
        metadata.insert(name, values.join(" "));
    }
    Ok(metadata)
}

pub(crate) fn coefficients_from_metadata(
    metadata: &RpcMetadata,
) -> std::result::Result<RpcCoefficients, String> {
    let single = |name: &str| -> std::result::Result<f64, String> {
        let Some(value) = metadata.get(name) else {
            // gdal's GDALExtractRPCInfoV2 gives a missing error estimate -1
            return Ok(-1.0);
        };
        // gdal's CPLAtofM reads the number at the start of the value, so units after it are skipped
        let number = value.split_whitespace().next().unwrap_or_default();
        number
            .parse()
            .map_err(|_| format!("has {name} {value:?}, which starts with no number"))
    };
    let twenty = |name: &str| -> std::result::Result<[f64; 20], String> {
        let values = metadata[name]
            .split([' ', ','])
            .filter(|token| !token.is_empty())
            .map(|token| {
                token
                    .parse()
                    .map_err(|_| format!("has {name} value {token:?}, which is no number"))
            })
            .collect::<std::result::Result<Vec<f64>, String>>()?;
        <[f64; 20]>::try_from(values)
            .map_err(|values| format!("has {} {name} values, and an RPC has 20", values.len()))
    };
    Ok(RpcCoefficients {
        error_bias: single("ERR_BIAS")?,
        error_random: single("ERR_RAND")?,
        line_offset: single("LINE_OFF")?,
        sample_offset: single("SAMP_OFF")?,
        latitude_offset: single("LAT_OFF")?,
        longitude_offset: single("LONG_OFF")?,
        height_offset: single("HEIGHT_OFF")?,
        line_scale: single("LINE_SCALE")?,
        sample_scale: single("SAMP_SCALE")?,
        latitude_scale: single("LAT_SCALE")?,
        longitude_scale: single("LONG_SCALE")?,
        height_scale: single("HEIGHT_SCALE")?,
        line_numerator: twenty("LINE_NUM_COEFF")?,
        line_denominator: twenty("LINE_DEN_COEFF")?,
        sample_numerator: twenty("SAMP_NUM_COEFF")?,
        sample_denominator: twenty("SAMP_DEN_COEFF")?,
    })
}

pub(crate) fn fifteen_significant_digits(value: f64) -> f64 {
    format!("{value:.14e}")
        .parse()
        .expect("rust parses its own exponent format")
}

fn rounded_like_gdal_metadata(coefficients: RpcCoefficients) -> RpcCoefficients {
    // gdal's TIFFRPCTagToRPCMetadata prints each tag value with %.15g and parses the text back
    let round = fifteen_significant_digits;
    let round_all = |values: [f64; 20]| values.map(round);
    RpcCoefficients {
        error_bias: round(coefficients.error_bias),
        error_random: round(coefficients.error_random),
        line_offset: round(coefficients.line_offset),
        sample_offset: round(coefficients.sample_offset),
        latitude_offset: round(coefficients.latitude_offset),
        longitude_offset: round(coefficients.longitude_offset),
        height_offset: round(coefficients.height_offset),
        line_scale: round(coefficients.line_scale),
        sample_scale: round(coefficients.sample_scale),
        latitude_scale: round(coefficients.latitude_scale),
        longitude_scale: round(coefficients.longitude_scale),
        height_scale: round(coefficients.height_scale),
        line_numerator: round_all(coefficients.line_numerator),
        line_denominator: round_all(coefficients.line_denominator),
        sample_numerator: round_all(coefficients.sample_numerator),
        sample_denominator: round_all(coefficients.sample_denominator),
    }
}

pub(crate) fn apply_geotransform(geotransform: &[f64; 6], x: f64, y: f64) -> (f64, f64) {
    (
        geotransform[0] + x * geotransform[1] + y * geotransform[2],
        geotransform[3] + x * geotransform[4] + y * geotransform[5],
    )
}

fn whole_line_latitude(points: &[(f64, f64)]) -> Option<f64> {
    // gdal's GDALRPCTransform reads the DEM a row at a time for 10 or more points on one latitude
    let latitude = points.first()?.1;
    let one_latitude = points
        .iter()
        .all(|&(_, point_latitude)| point_latitude == latitude);
    (points.len() >= 10 && one_latitude).then_some(latitude)
}

pub struct RpcModel {
    coefficients: RpcCoefficients,
    pixel_line_to_longitude_latitude: [f64; 6],
    reference_height: f64,
}

// gdal's DEFAULT_PIX_ERR_THRESHOLD, which gdalwarp keeps
const INVERSE_PIXEL_ERROR: f64 = 0.1;

// gdal's GDALCreateRPCTransformerV2 step from the reference point, in degrees
const REFERENCE_STEP: f64 = 0.0001;

impl RpcModel {
    pub fn new(coefficients: RpcCoefficients, heights: &SensorHeights) -> Result<Self> {
        // gdal starts from the middle of the RPC's MIN_LONG to MAX_LAT bounds when they are set, and no source geoplumb reads sets them
        let (longitude, latitude) = (coefficients.longitude_offset, coefficients.latitude_offset);
        let reference_height = heights.height(longitude, latitude)?.unwrap_or(0.0);
        let (pixel, line) = pixel_line(&coefficients, longitude, latitude, reference_height);
        let (east_pixel, east_line) = pixel_line(
            &coefficients,
            longitude + REFERENCE_STEP,
            latitude,
            reference_height,
        );
        let (north_pixel, north_line) = pixel_line(
            &coefficients,
            longitude,
            latitude + REFERENCE_STEP,
            reference_height,
        );
        let pixel_per_longitude = (east_pixel - pixel) / REFERENCE_STEP;
        let line_per_longitude = (east_line - line) / REFERENCE_STEP;
        let pixel_per_latitude = (north_pixel - pixel) / REFERENCE_STEP;
        let line_per_latitude = (north_line - line) / REFERENCE_STEP;
        let longitude_latitude_to_pixel_line = [
            pixel - pixel_per_longitude * longitude - pixel_per_latitude * latitude,
            pixel_per_longitude,
            pixel_per_latitude,
            line - line_per_longitude * longitude - line_per_latitude * latitude,
            line_per_longitude,
            line_per_latitude,
        ];
        let pixel_line_to_longitude_latitude = inverted_geotransform(
            &longitude_latitude_to_pixel_line,
        )
        .ok_or_else(|| {
            Error::Source(format!(
                "the RPC maps longitude and latitude near {longitude}, {latitude} to pixels and lines along one direction"
            ))
        })?;
        Ok(RpcModel {
            coefficients,
            pixel_line_to_longitude_latitude,
            reference_height,
        })
    }
}

impl SensorModel for RpcModel {
    fn pixel_lines(
        &self,
        points: &[(f64, f64)],
        heights: &SensorHeights,
    ) -> Result<Vec<Option<(f64, f64)>>> {
        if let SensorHeights::Dem { dem, cells } = heights
            && let Some(latitude) = whole_line_latitude(points)
            && dem.whole_line_fits(points, latitude)
        {
            return points
                .iter()
                .map(|&(longitude, latitude)| {
                    let height = dem.whole_line_height(*cells, longitude, latitude)?;
                    Ok(height
                        .map(|height| pixel_line(&self.coefficients, longitude, latitude, height)))
                })
                .collect();
        }
        points
            .iter()
            .map(|&(longitude, latitude)| {
                let height = heights.height(longitude, latitude)?;
                Ok(
                    height
                        .map(|height| pixel_line(&self.coefficients, longitude, latitude, height)),
                )
            })
            .collect()
    }

    fn longitude_latitude(
        &self,
        pixel: f64,
        line: f64,
        heights: &SensorHeights,
    ) -> Result<Option<(f64, f64)>> {
        let geotransform = &self.pixel_line_to_longitude_latitude;
        let (mut longitude, mut latitude) = apply_geotransform(geotransform, pixel, line);
        let reads_dem = matches!(heights, SensorHeights::Dem { .. });
        // gdal's RPCInverseTransformPoint gives up after 20 iterations over a DEM and 10 over a constant height
        let iterations = if reads_dem { 20 } else { 10 };
        let mut last_longitude = 0.0;
        let mut last_latitude = 0.0;
        let mut last_pixel_error = 0.0;
        let mut last_line_error = 0.0;
        let mut last_error_valid = false;
        let mut iterations_below_two_pixels = 0;
        for iteration in 0..iterations {
            let height = match heights {
                SensorHeights::Constant(height) => *height,
                SensorHeights::Dem { dem, cells } => {
                    match dem.lookup(*cells, longitude, latitude)? {
                        HeightLookup::Found(height) => height,
                        HeightLookup::Missed {
                            dem_pixel,
                            dem_line,
                        } if iteration == 0 => dem
                            .edge_height(*cells, dem_pixel, dem_line)?
                            .unwrap_or(self.reference_height),
                        HeightLookup::Missed { .. } => return Ok(None),
                    }
                }
            };
            let (back_pixel, back_line) =
                pixel_line(&self.coefficients, longitude, latitude, height);
            let pixel_error = back_pixel - pixel;
            let line_error = back_line - line;
            // c++'s std::max returns its first argument when either is NaN
            let error = match pixel_error.abs() < line_error.abs() {
                true => line_error.abs(),
                false => pixel_error.abs(),
            };
            if error < INVERSE_PIXEL_ERROR {
                return Ok(Some((longitude, latitude)));
            }
            let oscillates = reads_dem
                && last_error_valid
                && pixel_error * last_pixel_error < 0.0
                && line_error * last_line_error < 0.0;
            if oscillates {
                longitude = (pixel_error.abs() * last_longitude
                    + last_pixel_error.abs() * longitude)
                    / (pixel_error.abs() + last_pixel_error.abs());
                latitude = (line_error.abs() * last_latitude + last_line_error.abs() * latitude)
                    / (line_error.abs() + last_line_error.abs());
                last_error_valid = false;
                iterations_below_two_pixels = 0;
                continue;
            }
            let boost = match reads_dem && iterations_below_two_pixels >= 5 && error < 2.0 {
                true => 10.0,
                false => 1.0,
            };
            iterations_below_two_pixels = match error < 2.0 {
                true => iterations_below_two_pixels + 1,
                false => 0,
            };
            let next_longitude = longitude
                - (pixel_error * geotransform[1] * boost)
                - (line_error * geotransform[2] * boost);
            let next_latitude = latitude
                - (pixel_error * geotransform[4] * boost)
                - (line_error * geotransform[5] * boost);
            last_longitude = longitude;
            last_latitude = latitude;
            longitude = next_longitude;
            latitude = next_latitude;
            last_pixel_error = pixel_error;
            last_line_error = line_error;
            last_error_valid = true;
        }
        Ok(None)
    }
}

impl SensorGeometry for RpcCoefficients {
    fn identity(&self) -> String {
        format!("{self:?}")
    }

    fn scene_point(&self) -> (f64, f64) {
        (self.longitude_offset, self.latitude_offset)
    }

    fn lowest_and_highest_ground(&self) -> (f64, f64) {
        let (middle, half) = (self.height_offset, self.height_scale.abs());
        (middle - half, middle + half)
    }

    fn level_model(
        &self,
        ratio: LevelRatio,
        heights: &SensorHeights,
    ) -> Result<Box<dyn SensorModel>> {
        // gdal's GDALOverviewDataset rescales the RPC offsets about pixel corners
        let level_coefficients = RpcCoefficients {
            line_offset: (self.line_offset + 0.5) * ratio.row - 0.5,
            line_scale: self.line_scale * ratio.row,
            sample_offset: (self.sample_offset + 0.5) * ratio.column - 0.5,
            sample_scale: self.sample_scale * ratio.column,
            ..self.clone()
        };
        Ok(Box::new(RpcModel::new(level_coefficients, heights)?))
    }
}

fn pixel_line(
    coefficients: &RpcCoefficients,
    longitude: f64,
    latitude: f64,
    height: f64,
) -> (f64, f64) {
    let mut longitude_difference = longitude - coefficients.longitude_offset;
    // gdal's RPCTransformPoint brings longitudes across the antimeridian back beside the offset
    if longitude_difference < -270.0 {
        longitude_difference += 360.0;
    } else if longitude_difference > 270.0 {
        longitude_difference -= 360.0;
    }
    let x = longitude_difference / coefficients.longitude_scale;
    let y = (latitude - coefficients.latitude_offset) / coefficients.latitude_scale;
    let z = (height - coefficients.height_offset) / coefficients.height_scale;
    let terms = [
        1.0,
        x,
        y,
        z,
        x * y,
        x * z,
        y * z,
        x * x,
        y * y,
        z * z,
        x * y * z,
        x * x * x,
        x * y * y,
        x * z * z,
        x * x * y,
        y * y * y,
        y * z * z,
        x * x * z,
        y * y * z,
        z * z * z,
    ];
    let sample = polynomial(&terms, &coefficients.sample_numerator)
        / polynomial(&terms, &coefficients.sample_denominator);
    let line = polynomial(&terms, &coefficients.line_numerator)
        / polynomial(&terms, &coefficients.line_denominator);
    // RPCs put 0, 0 at the center of the first pixel, and gdal at its corner
    (
        sample * coefficients.sample_scale + coefficients.sample_offset + 0.5,
        line * coefficients.line_scale + coefficients.line_offset + 0.5,
    )
}

fn polynomial(terms: &[f64; 20], coefficients: &[f64; 20]) -> f64 {
    // gdal sums the even and the odd terms apart, in its sse2 build and its plain one
    let mut even = 0.0;
    let mut odd = 0.0;
    for index in (0..20).step_by(2) {
        even += terms[index] * coefficients[index];
        odd += terms[index + 1] * coefficients[index + 1];
    }
    even + odd
}

pub(crate) fn inverted_geotransform(geotransform: &[f64; 6]) -> Option<[f64; 6]> {
    let [
        x_origin,
        x_per_column,
        x_per_row,
        y_origin,
        y_per_column,
        y_per_row,
    ] = *geotransform;
    // gdal's GDALInvGeoTransform inverts a geotransform without rotation term by term
    if x_per_row == 0.0 && y_per_column == 0.0 && x_per_column != 0.0 && y_per_row != 0.0 {
        return Some([
            -x_origin / x_per_column,
            1.0 / x_per_column,
            0.0,
            -y_origin / y_per_row,
            0.0,
            1.0 / y_per_row,
        ]);
    }
    let determinant = x_per_column * y_per_row - x_per_row * y_per_column;
    let magnitude = x_per_column
        .abs()
        .max(x_per_row.abs())
        .max(y_per_column.abs().max(y_per_row.abs()));
    if determinant.abs() <= 1e-10 * magnitude * magnitude {
        return None;
    }
    let inverse_determinant = 1.0 / determinant;
    Some([
        (x_per_row * y_origin - x_origin * y_per_row) * inverse_determinant,
        y_per_row * inverse_determinant,
        -x_per_row * inverse_determinant,
        (-x_per_column * y_origin + x_origin * y_per_column) * inverse_determinant,
        -y_per_column * inverse_determinant,
        x_per_column * inverse_determinant,
    ])
}

pub(crate) struct KeywordText<'a> {
    text: &'a [u8],
    next: usize,
    keywords: Vec<(String, String)>,
}

// gdal's CPLKeywordParser stops at this group depth
const KEYWORD_GROUP_DEPTH_LIMIT: usize = 100;

impl<'a> KeywordText<'a> {
    pub(crate) fn parse(text: &'a str) -> std::result::Result<Self, String> {
        let mut parsed = KeywordText {
            text: text.as_bytes(),
            next: 0,
            keywords: Vec::new(),
        };
        parsed
            .read_group("", 0)
            .ok_or_else(|| "is no keyword file gdal's CPLKeywordParser reads".to_string())?;
        Ok(parsed)
    }

    pub(crate) fn get(&self, path: &str) -> Option<&str> {
        self.keywords
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(path))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.keywords.iter().map(|(name, _)| name.as_str())
    }

    fn peek(&self) -> u8 {
        self.text.get(self.next).copied().unwrap_or(0)
    }

    fn read_group(&mut self, prefix: &str, depth: usize) -> Option<()> {
        if depth == KEYWORD_GROUP_DEPTH_LIMIT {
            return None;
        }
        loop {
            let (name, value) = self.read_pair()?;
            if name.eq_ignore_ascii_case("BEGIN_GROUP") || name.eq_ignore_ascii_case("GROUP") {
                self.read_group(&format!("{prefix}{value}."), depth + 1)?;
            } else if name
                .get(..3)
                .is_some_and(|start| start.eq_ignore_ascii_case("END"))
            {
                return Some(());
            } else {
                let path = format!("{prefix}{name}");
                // gdal's CSLSetNameValue replaces a name already set, without regard to case
                match self
                    .keywords
                    .iter_mut()
                    .find(|(known, _)| known.eq_ignore_ascii_case(&path))
                {
                    Some(known) => known.1 = value,
                    None => self.keywords.push((path, value)),
                }
            }
        }
    }

    fn read_pair(&mut self) -> Option<(String, String)> {
        let name = self.read_word()?;
        self.skip_white();
        if name.eq_ignore_ascii_case("END") {
            return Some((name, String::new()));
        }
        if self.peek() != b'=' {
            // isis3 writes nothing after its end group and end object keywords
            let ends =
                name.eq_ignore_ascii_case("End_Group") || name.eq_ignore_ascii_case("End_Object");
            return ends.then_some((name, String::new()));
        }
        self.next += 1;
        self.skip_white();
        let mut value = String::new();
        if self.peek() == b'(' {
            let mut depth = 0;
            let mut last = self.next;
            while let Some(word) = self.read_word() {
                if last == self.next {
                    break;
                }
                self.skip_white();
                last = self.next;
                value.push_str(&word);
                let mut in_quote = false;
                let mut closed = false;
                for byte in word.bytes() {
                    match byte {
                        b'"' => in_quote = !in_quote,
                        b'(' if !in_quote => depth += 1,
                        b')' if !in_quote => {
                            depth -= 1;
                            if depth == 0 {
                                closed = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if closed {
                    break;
                }
            }
        } else if let Some(line_value) = self.unquoted_line_value() {
            value = line_value;
            return Some((name, value));
        } else {
            value = self.read_word()?;
        }
        self.skip_white();
        if self.peek() != b'<' {
            return Some((name, value));
        }
        value.push(' ');
        while let Some(word) = self.read_word() {
            self.skip_white();
            value.push_str(&word);
            if word.ends_with('>') {
                break;
            }
        }
        Some((name, value))
    }

    fn unquoted_line_value(&mut self) -> Option<String> {
        // gdal reads `key = value with spaces;` to the line end, as older gdal wrote .IMD values without quotes
        let rest = &self.text[self.next..];
        let line_feed = rest.iter().position(|&byte| byte == b'\n')?;
        let line = String::from_utf8_lossy(&rest[..line_feed]).into_owned();
        let semicolon = line.find(';')?;
        let carriage_return = line.find('\r');
        let ends_after_semicolon = match carriage_return {
            Some(position) => position + 1 == line.len() && semicolon + 1 == position,
            None => semicolon + 1 == line.len(),
        };
        let quoted = line.starts_with('\'') || line.starts_with('"');
        let bracketed = line.contains('<') && line.contains('>');
        if !ends_after_semicolon || quoted || bracketed {
            return None;
        }
        self.next += line_feed;
        Some(line[..semicolon].trim_end_matches(' ').to_string())
    }

    fn read_word(&mut self) -> Option<String> {
        self.skip_white();
        if matches!(self.peek(), 0 | b'=') {
            return None;
        }
        let start = self.next;
        while !matches!(self.peek(), 0 | b'=' | b';') && !is_c_space(self.peek()) {
            let quote = self.peek();
            self.next += 1;
            if matches!(quote, b'"' | b'\'') {
                while self.peek() != quote {
                    if self.peek() == 0 {
                        return None;
                    }
                    self.next += 1;
                }
                self.next += 1;
            }
        }
        let word = String::from_utf8_lossy(&self.text[start..self.next]).into_owned();
        if self.peek() == b';' {
            self.next += 1;
        }
        Some(word)
    }

    fn skip_white(&mut self) {
        loop {
            let rest = &self.text[self.next..];
            match rest {
                [byte, ..] if is_c_space(*byte) => self.next += 1,
                [b'/', b'*', ..] => match rest[2..].windows(2).position(|pair| pair == b"*/") {
                    Some(end) => self.next += 2 + end + 2,
                    None => {
                        self.next = self.text.len();
                        return;
                    }
                },
                [b'#', ..] => {
                    let line_end = rest
                        .iter()
                        .position(|&byte| matches!(byte, b'\n' | b'\r'))
                        .unwrap_or(rest.len());
                    self.next += line_end;
                }
                _ => return,
            }
        }
    }
}

fn is_c_space(byte: u8) -> bool {
    // c's isspace also takes the vertical tab, which rust's is_ascii_whitespace leaves out
    byte.is_ascii_whitespace() || byte == 0x0b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Crs;
    use crate::caps::ValueKind;
    use crate::chunk::Chunk;
    use crate::element::{Source, Transform};
    use crate::elements::RasterSrc;
    use crate::elements::reproject::suggested_warp_output;
    use crate::elements::sensor_heights::{
        Dem, DemCells, DemGrid, DemInterpolation, DemOptions, DemWindow, SourceDemCells,
    };
    use crate::elements::sensor_ortho::{
        SceneGrid, SceneProduct, SensorImagePixels, SensorOrtho, SensorSceneOptions, SensorSource,
    };
    use crate::resample::Kernel;
    use crate::window::{Bbox, WindowReq};
    use crate::{Engine, Graph};
    use futures::executor::block_on;
    use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
    use std::ops::Range;
    use std::sync::Arc;
    use terrano_core::{BandedRaster, CogParams, Raster, TypedBand};

    const MD_DG_RPB: &str = include_str!("../../tests/rpc_fixture/md_dg.RPB");

    fn md_dg() -> RpcCoefficients {
        coefficients_from_metadata(&rpb_metadata(MD_DG_RPB).unwrap()).unwrap()
    }

    #[test]
    fn rpb_files_read_as_gdal_reads_them() {
        // gdalinfo -json on an image beside gdal's md_dg.RPB
        let rpc = md_dg();
        assert_eq!((rpc.line_offset, rpc.sample_offset), (812.0, 850.0));
        assert_eq!(
            (rpc.latitude_offset, rpc.longitude_offset),
            (41.8791, 12.5798)
        );
        assert_eq!((rpc.height_offset, rpc.height_scale), (95.0, 501.0));
        assert_eq!(rpc.error_bias, 1.49);
        assert_eq!(rpc.line_numerator[..2], [-6.181087e-3, 3.510113e-2]);
        assert_eq!(rpc.sample_denominator[19], 0.0);
    }

    #[test]
    fn the_model_transforms_as_gdal_does_at_a_constant_height() {
        // gdal 3.13.3 Transformer with METHOD=RPC and RPC_HEIGHT=100 on an image beside md_dg.RPB
        let heights = SensorHeights::Constant(100.0);
        let model = RpcModel::new(md_dg(), &heights).unwrap();
        let cases = [
            (
                (0.5, 0.5),
                (12.56301968319009, 41.89035081723098),
                (0.5000080113762806, 0.49997018098747503),
            ),
            (
                (100.0, 200.0),
                (12.565046052043085, 41.887519124744685),
                (100.00000056055376, 199.9999828714059),
            ),
            (
                (1600.25, 1500.75),
                (12.594655873902557, 41.869400219459905),
                (1600.2499952323287, 1500.7500200082172),
            ),
        ];
        for ((pixel, line), longitude_latitude, back) in cases {
            let found = model
                .longitude_latitude(pixel, line, &heights)
                .unwrap()
                .unwrap();
            assert_eq!(found, longitude_latitude);
            let found_back = model.pixel_line(found.0, found.1, &heights).unwrap();
            assert_eq!(found_back, Some(back));
        }
    }

    const GDAL_RPC: &str = include_str!("../../tests/rpc_fixture/gdal_rpc.json");

    fn number(value: &serde_json::Value) -> f64 {
        value.as_str().unwrap().parse().unwrap()
    }

    fn pair(value: &serde_json::Value) -> Option<(f64, f64)> {
        let pair = value.as_array()?;
        Some((number(&pair[0]), number(&pair[1])))
    }

    fn synthetic_dem_cell(column: usize, row: usize, nodata: f64) -> f64 {
        let in_block = |columns: Range<usize>, rows: Range<usize>| {
            columns.contains(&column) && rows.contains(&row)
        };
        let nodata_cell = matches!((column, row), (10, 10) | (11, 10) | (30, 20))
            || in_block(44..48, 4..8)
            || in_block(40..42, 30..32);
        if nodata_cell {
            return nodata;
        }
        50.0 + 4.0 * column as f64 + 2.5 * row as f64 + ((7 * column + 3 * row) % 11) as f64 * 0.5
    }

    fn fixture_dem_source(fixture: &serde_json::Value, name: &str) -> RasterSrc {
        let nodata = number(&fixture["nodata"]);
        let dem_fixture = &fixture["dems"][name];
        let columns = dem_fixture["columns"].as_u64().unwrap() as usize;
        let rows = dem_fixture["rows"].as_u64().unwrap() as usize;
        let geotransform: Vec<f64> = dem_fixture["geotransform"]
            .as_array()
            .unwrap()
            .iter()
            .map(number)
            .collect();
        let values = (0..rows)
            .flat_map(|row| (0..columns).map(move |column| synthetic_dem_cell(column, row, nodata)))
            .collect();
        let band = Raster::from_vec(columns, rows, values, geotransform[1], nodata).unwrap();
        let epsg = dem_fixture["epsg"].as_u64().unwrap() as u32;
        RasterSrc::new(
            BandedRaster::new(vec![band]).unwrap(),
            geotransform[0],
            geotransform[3],
            Crs::from_epsg(epsg).unwrap(),
            ValueKind::Continuous,
        )
    }

    fn fixture_dem(fixture: &serde_json::Value, case: &serde_json::Value) -> (Dem, RasterSrc) {
        let name = case["dem"].as_str().unwrap();
        let source = fixture_dem_source(fixture, name);
        let interpolation = match case["interpolation"].as_str().unwrap() {
            "near" => DemInterpolation::Near,
            "bilinear" => DemInterpolation::Bilinear,
            "cubic" => DemInterpolation::Cubic,
            other => panic!("the fixture names interpolation {other}"),
        };
        let options = DemOptions {
            interpolation,
            missing_value: case["missing_value"]
                .as_str()
                .map(|value| value.parse().unwrap()),
            height: number(&fixture["height"]),
            height_scale: number(&fixture["height_scale"]),
        };
        let crs = match case["dem_crs"].as_str() {
            Some(dem_crs) => Crs::parse_projicio(dem_crs).unwrap(),
            None => {
                let epsg = fixture["dems"][name]["epsg"].as_u64().unwrap() as u32;
                create_coordinate_reference_system(epsg).unwrap()
            }
        };
        let grid = DemGrid::of_source(&source).unwrap();
        let dem = Dem::new(grid, &crs, options, md_dg().scene_point()).unwrap();
        (dem, source)
    }

    #[test]
    fn source_dem_cells_read_every_cell_of_a_dem_wider_than_a_chunk() {
        let fixture: serde_json::Value = serde_json::from_str(GDAL_RPC).unwrap();
        let source = fixture_dem_source(&fixture, "world");
        assert!(source.grid().chunk_px < 360);
        let cells = SourceDemCells::new(&source).unwrap();
        let nodata = number(&fixture["nodata"]);
        for row in 0..180 {
            for column in 0..360 {
                let expected = match synthetic_dem_cell(column, row, nodata) {
                    value if value == nodata => f64::NAN,
                    value => value,
                };
                let found = cells.cell(column, row).unwrap();
                assert!(
                    found == expected || (found.is_nan() && expected.is_nan()),
                    "column {column}, row {row}: {found}, expected {expected}"
                );
            }
        }
    }

    #[test]
    fn dem_heights_match_gdal() {
        // a 30 by 26 cell window of proj-data's EGM2008 grid, cut with gdal_translate -srcwin 4608 1142 30 26
        projicio_core::horizontal_shift_grid::register_from_directory(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture"),
            "us_nga_egm08_25.tif",
        )
        .unwrap();
        // gdal 3.13.3's Transformer over the same synthetic DEMs
        let fixture: serde_json::Value = serde_json::from_str(GDAL_RPC).unwrap();
        let mut mismatches = Vec::new();
        for case in fixture["cases"].as_array().unwrap() {
            let (dem, source) = fixture_dem(&fixture, case);
            let cells = SourceDemCells::new(&source).unwrap();
            let heights = SensorHeights::Dem {
                dem: &dem,
                cells: &cells,
            };
            let model = RpcModel::new(md_dg(), &heights).unwrap();
            let points: Vec<(f64, f64)> = case["points"]
                .as_array()
                .unwrap()
                .iter()
                .map(|point| pair(point).unwrap())
                .collect();
            let expected: Vec<Option<(f64, f64)>> = case["expected"]
                .as_array()
                .unwrap()
                .iter()
                .map(pair)
                .collect();
            let found: Vec<Option<(f64, f64)>> = match case["direction"].as_str().unwrap() {
                "forward" => points
                    .iter()
                    .map(|&(longitude, latitude)| {
                        model.pixel_line(longitude, latitude, &heights).unwrap()
                    })
                    .collect(),
                "forward_row" => model.pixel_lines(&points, &heights).unwrap(),
                "inverse" => points
                    .iter()
                    .map(|&(pixel, line)| model.longitude_latitude(pixel, line, &heights).unwrap())
                    .collect(),
                other => panic!("the fixture names direction {other}"),
            };
            // projicio and PROJ give UTM coordinates and geoid heights a few ulps apart, which moves heights over a DEM read through a transform
            let reads_through_transform = case["dem"] == "utm" || case["dem_crs"].is_string();
            let tolerance = if reads_through_transform { 1e-9 } else { 0.0 };
            let agrees =
                |found: Option<(f64, f64)>, expected: Option<(f64, f64)>| match (found, expected) {
                    (Some(found), Some(expected)) => {
                        (found.0 - expected.0).abs() <= tolerance
                            && (found.1 - expected.1).abs() <= tolerance
                    }
                    (found, expected) => found == expected,
                };
            for ((point, found), expected) in points.iter().zip(found).zip(expected) {
                if !agrees(found, expected) {
                    mismatches.push(format!(
                        "{} {} {} {} {} at {point:?}: {found:?}, gdal {expected:?}",
                        case["dem"],
                        case["dem_crs"],
                        case["interpolation"],
                        case["missing_value"],
                        case["direction"]
                    ));
                }
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    fn window_past_the_dem(source: &RasterSrc) -> DemWindow {
        let grid = DemGrid::of_source(source).unwrap();
        let extent = source.extent().unwrap();
        let resolution = grid.geotransform[1];
        let request = WindowReq {
            bbox: Bbox::new(
                extent.min_x - 3.0 * resolution,
                extent.min_y - resolution,
                extent.max_x + 2.0 * resolution,
                extent.max_y + 2.0 * resolution,
            ),
            resolution,
            time: None,
        };
        let chunk = block_on(source.read(&request)).unwrap();
        DemWindow::from_chunk(chunk.raster().unwrap(), &grid).unwrap()
    }

    #[test]
    fn the_suggested_grid_over_the_model_matches_gdal() {
        // gdal 3.13.3's SuggestedWarpOutput over a Transformer with METHOD=RPC, on an image beside md_dg.RPB
        let fixture: serde_json::Value = serde_json::from_str(GDAL_RPC).unwrap();
        let image_columns = fixture["image_columns"].as_f64().unwrap();
        let image_rows = fixture["image_rows"].as_f64().unwrap();
        let mut mismatches = Vec::new();
        for case in fixture["grids"].as_array().unwrap() {
            let dem = case["dem"].is_string().then(|| {
                let (dem, source) = fixture_dem(&fixture, case);
                (dem, window_past_the_dem(&source))
            });
            let heights = match &dem {
                Some((dem, cells)) => SensorHeights::Dem { dem, cells },
                None => SensorHeights::Constant(number(&fixture["height"])),
            };
            let model = RpcModel::new(md_dg(), &heights).unwrap();
            let crs = Crs::parse(case["crs"].as_str().unwrap()).unwrap();
            let transform = |from: &Crs, to: &Crs| {
                projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
                    .unwrap()
            };
            let pixels = SensorImagePixels {
                model: &model,
                heights: &heights,
                wgs84_to_output: &transform(&Crs::wgs84(), &crs),
                output_to_wgs84: &transform(&crs, &Crs::wgs84()),
            };
            let found = suggested_warp_output(&pixels, image_columns, image_rows).unwrap();
            // utm coordinates go through libm's trig, whose last bit differs between glibc and macos
            let utm = case["crs"] != "EPSG:4326" || case["dem"] == "utm";
            let (coordinate_tolerance, resolution_tolerance) = match utm {
                true => (1e-9, 1e-13),
                false => (0.0, 0.0),
            };
            let resolution = number(&case["resolution"]);
            let counts = |length: f64| (length / found.resolution + 0.5) as u64;
            let within =
                |found: f64, key: &str| (found - number(&case[key])).abs() <= coordinate_tolerance;
            let agrees = within(found.extent.min_x, "min_x")
                && within(found.extent.max_y, "max_y")
                && (found.resolution - resolution).abs() <= resolution_tolerance * resolution
                && counts(found.extent.width()) == case["columns"].as_u64().unwrap()
                && counts(found.extent.height()) == case["rows"].as_u64().unwrap();
            if !agrees {
                mismatches.push(format!(
                    "{} {}: min_x {} max_y {} resolution {} {} x {} pixels, gdal {case}",
                    case["dem"],
                    case["crs"],
                    found.extent.min_x,
                    found.extent.max_y,
                    found.resolution,
                    counts(found.extent.width()),
                    counts(found.extent.height())
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    fn orthorectified_windows_match_gdalwarp() {
        // windows of gdal 3.13.3's gdalwarp -rpc -et 0 over the whole of rpc_scene.tif beside md_dg.RPB, which has overviews at 3 and 9
        let fixture: serde_json::Value = serde_json::from_str(GDAL_RPC).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        fs::copy(
            fixtures.join("md_dg.RPB"),
            directory.path().join("scene.RPB"),
        )
        .unwrap();
        let mut mismatches = Vec::new();
        for warp in fixture["warps"].as_array().unwrap() {
            let bounds: Vec<f64> = warp["bounds"]
                .as_array()
                .unwrap()
                .iter()
                .map(number)
                .collect();
            let out = WindowReq {
                bbox: Bbox::new(bounds[0], bounds[1], bounds[2], bounds[3]),
                resolution: number(&warp["resolution"]),
                time: None,
            };
            let (value_kind, continuous_kernel) = match warp["resampling"].as_str().unwrap() {
                "near" => (ValueKind::Categorical, Kernel::Bilinear),
                "bilinear" => (ValueKind::Continuous, Kernel::Bilinear),
                "cubic" => (ValueKind::Continuous, Kernel::Cubic),
                other => panic!("{other}"),
            };
            let file = SensorSceneOptions {
                product: SceneProduct::GeoTiff(scene.clone()),
                value_kinds: value_kind.into(),
                nodata: None,
                continuous_kernel,
                toa_reflectance: false,
                crs: Crs::parse(warp["crs"].as_str().unwrap()).unwrap(),
                grid: SceneGrid::Suggested,
            };
            let chunk = match warp["dem"].as_str() {
                None => {
                    let source =
                        SensorSource::open(file, Some(number(&fixture["height"]))).unwrap();
                    block_on(source.read(&out)).unwrap()
                }
                Some(_) => {
                    let (dem, dem_source) = fixture_dem(&fixture, warp);
                    let dem_crs = create_coordinate_reference_system(4326).unwrap();
                    let ortho =
                        SensorOrtho::open(file, &dem_source, &dem_crs, dem.options).unwrap();
                    let pulled = block_on(dem_source.read(&ortho.plan(&out).unwrap())).unwrap();
                    ortho.compute(&out, &pulled).unwrap()
                }
            };
            let found = chunk
                .raster()
                .unwrap()
                .bands
                .band(0)
                .unwrap()
                .to_raster()
                .unwrap();
            let expected: Vec<f64> = warp["values"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_f64().unwrap())
                .collect();
            let differing = found
                .data()
                .iter()
                .zip(&expected)
                .filter(|(found, expected)| found != expected)
                .count();
            if differing > 0 {
                mismatches.push(format!(
                    "{} {} {}: {differing} of {} pixels differ, first row {:?}, gdal {:?}",
                    warp["dem"],
                    warp["crs"],
                    warp["resampling"],
                    expected.len(),
                    &found.data()[..12],
                    &expected[..12]
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    fn a_product_names_no_file_outside_its_directory() {
        let product = Path::new("/scenes/one/DIM_x.XML");
        let named = |name: &str| named_in_product(product, name);
        assert_eq!(
            named("./IMG/x_R1C1.TIF").unwrap(),
            Path::new("/scenes/one/IMG/x_R1C1.TIF")
        );
        for name in ["../two/x.TIF", "IMG/../../two/x.TIF", "/scenes/two/x.TIF"] {
            let error = named(name).unwrap_err().to_string();
            assert!(error.contains("outside its directory"), "{error}");
        }
    }

    #[test]
    fn a_large_window_of_a_scene_without_overviews_has_the_cells_of_small_ones() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let (columns, rows) = (1700, 1624);
        let band = |shift: usize| {
            let values = (0..columns * rows)
                .map(|index| ((index % columns * 3 + index / columns * 5 + shift) % 251) as f64)
                .collect();
            Raster::from_vec(columns, rows, values, 1.0, f64::NAN).unwrap()
        };
        let image = BandedRaster::new(vec![band(1), band(90)]).unwrap();
        let params = CogParams {
            overview_levels: 0,
            ..CogParams::default()
        };
        let mut file = File::create(&scene).unwrap();
        terrano_core::write_cog_bands(&image, &params, &mut file).unwrap();
        fs::write(directory.path().join("scene.RPB"), MD_DG_RPB).unwrap();
        let options = SensorSceneOptions {
            product: SceneProduct::GeoTiff(scene),
            value_kinds: ValueKind::Continuous.into(),
            nodata: Some(0.0),
            continuous_kernel: Kernel::Cubic,
            toa_reflectance: false,
            crs: Crs::wgs84(),
            grid: SceneGrid::Suggested,
        };
        let source = SensorSource::open(options, Some(100.0)).unwrap();
        assert_eq!(source.image().levels().len(), 1);
        let (grid, extent) = (source.grid(), source.extent().unwrap());
        let resolution = grid.base_resolution * 256.0;
        let window = |column: usize, row: usize, side: usize| WindowReq {
            bbox: Bbox::new(
                extent.min_x + column as f64 * resolution,
                extent.max_y - (row + side) as f64 * resolution,
                extent.min_x + (column + side) as f64 * resolution,
                extent.max_y - row as f64 * resolution,
            ),
            resolution,
            time: None,
        };
        let values = |window: WindowReq| -> Vec<Vec<f64>> {
            let chunk = block_on(source.read(&window)).unwrap();
            let bands = chunk.into_raster().unwrap().bands;
            let values = |band: &TypedBand| band.to_raster().unwrap().data().to_vec();
            bands.bands().iter().map(values).collect()
        };
        const SIDE: usize = 6;
        let whole = values(window(0, 0, SIDE));
        for (index, (first, second)) in whole[0].iter().zip(&whole[1]).enumerate() {
            let cell = values(window(index % SIDE, index / SIDE, 1));
            // the place of a pixel in its window is rounded in the last bit
            for (found, expected) in [(*first, cell[0][0]), (*second, cell[1][0])] {
                let is_same =
                    (found - expected).abs() < 1e-9 || found.is_nan() && expected.is_nan();
                assert!(is_same, "{index}: {found} {expected}");
            }
        }
        assert!(whole[0].iter().any(|value| *value > 0.0));
    }

    #[test]
    fn a_scene_larger_than_its_terrain_has_values_where_the_terrain_is() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        fs::write(directory.path().join("scene.RPB"), MD_DG_RPB).unwrap();
        let options = |grid: SceneGrid| SensorSceneOptions {
            product: SceneProduct::GeoTiff(scene.clone()),
            value_kinds: ValueKind::Categorical.into(),
            nodata: Some(0.0),
            continuous_kernel: Kernel::Bilinear,
            toa_reflectance: false,
            crs: Crs::wgs84(),
            grid,
        };
        const CELL: f64 = 0.001;
        const HEIGHT: f64 = 100.0;
        let heights = Raster::from_vec(20, 20, vec![HEIGHT; 400], CELL, f64::NAN).unwrap();
        let (west, north) = (12.56, 41.89);
        let terrain: Arc<dyn Source> = Arc::new(RasterSrc::new(
            BandedRaster::new(vec![heights]).unwrap(),
            west,
            north,
            Crs::wgs84(),
            ValueKind::Continuous,
        ));
        let over_terrain = |grid: SceneGrid| {
            let dem_crs = create_coordinate_reference_system(4979).unwrap();
            let dem_options = DemOptions {
                interpolation: DemInterpolation::Bilinear,
                missing_value: None,
                height: 0.0,
                height_scale: 1.0,
            };
            SensorOrtho::open(options(grid), terrain.as_ref(), &dem_crs, dem_options)
        };
        let extent = Bbox::new(west, north - 20.0 * CELL, west + 20.0 * CELL, north);
        let resolution = CELL / 50.0;
        let grid = SceneGrid::Within { extent, resolution };
        let ortho = over_terrain(grid).unwrap();
        // a chunk reads at most 4 cells of the terrain along a pixel
        for (pixel, terrain_cell) in [
            (1.0, CELL),
            (3.9, CELL),
            (4.1, 2.0 * CELL),
            (64.5, 32.0 * CELL),
        ] {
            let coarse = WindowReq {
                bbox: extent,
                resolution: pixel * CELL,
                time: None,
            };
            let read = ortho.plan(&coarse).unwrap().resolution;
            assert!((read - terrain_cell).abs() < 1e-9, "{pixel}: {read}");
        }
        let covered = ortho.output_grid(&terrain.grid(), None).unwrap().1.unwrap();
        for (found, expected) in [
            (covered.min_x, extent.min_x),
            (covered.min_y, extent.min_y),
            (covered.max_x, extent.max_x),
            (covered.max_y, extent.max_y),
        ] {
            assert!((found - expected).abs() < 1.01 * resolution, "{covered:?}");
        }
        let level = SensorSource::open(options(grid), Some(HEIGHT)).unwrap();
        // the east half of the window is past the terrain
        let edge = west + 20.0 * CELL;
        let out = WindowReq {
            bbox: Bbox::new(edge - CELL, 41.8791, edge + CELL, 41.8791 + CELL),
            resolution,
            time: None,
        };
        let pulled = block_on(terrain.read(&ortho.plan(&out).unwrap())).unwrap();
        let values = |chunk: Chunk| {
            let bands = chunk.into_raster().unwrap().bands;
            bands.band(0).unwrap().to_raster().unwrap().into_owned()
        };
        let found = values(ortho.compute(&out, &pulled).unwrap());
        let expected = values(block_on(level.read(&out)).unwrap());
        let columns = (out.bbox.width() / out.resolution).round() as usize;
        let mut compared = 0;
        for (index, (found, expected)) in found.data().iter().zip(expected.data()).enumerate() {
            // the scene has pixels of 0, its nodata value
            let expected = match index % columns < columns / 2 {
                true => *expected,
                false => f64::NAN,
            };
            assert_eq!(
                found.to_bits(),
                expected.to_bits(),
                "{index}: {found} {expected}"
            );
            compared += usize::from(!expected.is_nan());
        }
        assert!(compared > columns, "{compared}");
    }

    #[test]
    fn a_scene_across_180_degrees_reads_the_dem_beside_it() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        let moved = MD_DG_RPB.replace("12.5798", "180.0");
        assert_ne!(moved, MD_DG_RPB);
        fs::write(directory.path().join("scene.RPB"), moved).unwrap();
        let heights = Raster::from_vec(360, 180, vec![100.0; 360 * 180], 1.0, f64::NAN).unwrap();
        let world: Arc<dyn Source> = Arc::new(RasterSrc::new(
            BandedRaster::new(vec![heights]).unwrap(),
            -180.0,
            90.0,
            Crs::wgs84(),
            ValueKind::Continuous,
        ));
        let options = || SensorSceneOptions {
            product: SceneProduct::GeoTiff(scene.clone()),
            value_kinds: ValueKind::Continuous.into(),
            nodata: None,
            continuous_kernel: Kernel::Bilinear,
            toa_reflectance: false,
            crs: Crs::from_epsg(32660).unwrap(),
            grid: SceneGrid::Suggested,
        };
        let source = SensorSource::open(options(), Some(100.0)).unwrap();
        let ortho = SensorOrtho::open(
            options(),
            world.as_ref(),
            &create_coordinate_reference_system(4326).unwrap(),
            DemOptions {
                interpolation: DemInterpolation::Bilinear,
                missing_value: None,
                height: 0.0,
                height_scale: 1.0,
            },
        )
        .unwrap();
        let extent = source.extent().unwrap();
        let resolution = source.grid().base_resolution;
        let (x, y) = (
            (extent.min_x + extent.max_x) / 2.0,
            (extent.min_y + extent.max_y) / 2.0,
        );
        let middle = WindowReq {
            bbox: Bbox::new(x, y, x, y).expand(100.0 * resolution),
            resolution,
            time: None,
        };
        let planned = ortho.plan_windows(&middle).unwrap();
        assert_eq!(planned.len(), 2, "{planned:?}");
        for window in &planned {
            assert!(window.bbox.width() < 10.0, "{planned:?}");
        }

        let mut graph = Graph::new();
        let dem = graph.add_shared_source(world.clone());
        let over_dem = graph.add_transform(dem, Box::new(ortho));
        let at_100_metres = graph.add_source(Box::new(source));
        let engine = Engine::new(graph, 64 << 20).unwrap();
        let pulled = |node| {
            let chunk = block_on(engine.pull(node, middle)).unwrap();
            let band = chunk.raster().unwrap().bands.band(0).unwrap();
            band.to_raster().unwrap().data().to_vec()
        };
        let expected = pulled(at_100_metres);
        assert!(expected.iter().any(|&value| value > 0.0));
        assert_eq!(pulled(over_dem), expected);
    }

    #[test]
    fn a_window_past_the_last_overview_equals_its_part_of_a_larger_one() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        fs::copy(
            fixtures.join("md_dg.RPB"),
            directory.path().join("scene.RPB"),
        )
        .unwrap();
        for continuous_kernel in [Kernel::Bilinear, Kernel::Cubic] {
            let file = SensorSceneOptions {
                product: SceneProduct::GeoTiff(scene.clone()),
                value_kinds: ValueKind::Continuous.into(),
                nodata: None,
                continuous_kernel,
                toa_reflectance: false,
                crs: Crs::wgs84(),
                grid: SceneGrid::Suggested,
            };
            let source = SensorSource::open(file, Some(0.0)).unwrap();
            // rpc_scene.tif's last overview is at 9
            let resolution = source.grid().base_resolution * 64.0;
            let extent = source.extent().unwrap();
            let (left, top) = (
                extent.min_x + 8.0 * resolution,
                extent.max_y - 8.0 * resolution,
            );
            let values = |first: usize, size: usize| {
                let min_x = left + first as f64 * resolution;
                let max_y = top - first as f64 * resolution;
                let length = size as f64 * resolution;
                let out = WindowReq {
                    bbox: Bbox::new(min_x, max_y - length, min_x + length, max_y),
                    resolution,
                    time: None,
                };
                let chunk = block_on(source.read(&out)).unwrap();
                let band = chunk
                    .raster()
                    .unwrap()
                    .bands
                    .band(0)
                    .unwrap()
                    .to_raster()
                    .unwrap();
                band.data().to_vec()
            };
            let larger = values(0, 8);
            let part: Vec<f64> = (2..6)
                .flat_map(|row| larger[row * 8 + 2..row * 8 + 6].to_vec())
                .collect();
            assert!(part.iter().all(|value| *value > 0.0), "{part:?}");
            assert_eq!(values(2, 4), part, "{continuous_kernel:?}");
        }
    }

    #[test]
    fn rpc_text_files_skip_units_after_values() {
        let mut text = "LINE_OFF: 16201.00 pixels\r\nSAMP_OFF: 15184.00 pixels\nLAT_OFF: +39.1366 degrees\nLONG_OFF: -084.4997 degrees\nHEIGHT_OFF: 243.000 meters\nLINE_SCALE: 16202.00 pixels\nSAMP_SCALE: 15185.00 pixels\nLAT_SCALE: 0.1259 degrees\nLONG_SCALE: 0.1729 degrees\nHEIGHT_SCALE: 500.000 meters\n".to_string();
        for name in [
            "LINE_NUM_COEFF",
            "LINE_DEN_COEFF",
            "SAMP_NUM_COEFF",
            "SAMP_DEN_COEFF",
        ] {
            for index in 1..=20 {
                text.push_str(&format!("{name}_{index}: {}\n", index as f64 / 100.0));
            }
        }
        let rpc = coefficients_from_metadata(&rpc_text_metadata(&text).unwrap()).unwrap();
        assert_eq!((rpc.line_offset, rpc.height_offset), (16201.0, 243.0));
        assert_eq!(rpc.error_bias, -1.0);
        assert_eq!(rpc.line_numerator[0], 0.01);
        assert_eq!(rpc.line_numerator[9], 0.1);
        assert_eq!(rpc.sample_denominator[19], 0.2);
    }

    #[test]
    fn a_scene_or_rpb_rewritten_in_place_has_another_identity() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let rpb = directory.path().join("scene.RPB");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        fs::write(&rpb, MD_DG_RPB).unwrap();
        let identity = || {
            let file = SensorSceneOptions {
                product: SceneProduct::GeoTiff(scene.clone()),
                value_kinds: ValueKind::Continuous.into(),
                nodata: None,
                continuous_kernel: Kernel::Bilinear,
                toa_reflectance: false,
                crs: Crs::wgs84(),
                grid: SceneGrid::Suggested,
            };
            SensorSource::open(file, Some(0.0)).unwrap().identity()
        };
        let first = identity();
        assert_eq!(identity(), first);

        let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let file = File::options().write(true).open(&scene).unwrap();
        file.set_modified(an_hour_ago).unwrap();
        let rewritten_scene = identity();
        assert_ne!(rewritten_scene, first);

        let shifted = MD_DG_RPB.replace("lineOffset = 812;", "lineOffset = 813;");
        assert_ne!(shifted, MD_DG_RPB);
        fs::write(&rpb, shifted).unwrap();
        assert_ne!(identity(), rewritten_scene);
    }

    #[test]
    fn an_rpb_beside_the_image_comes_before_its_rpc_text() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("scene.tif");
        fs::write(directory.path().join("scene.rpb"), MD_DG_RPB).unwrap();
        fs::write(directory.path().join("scene_RPC.TXT"), "LINE_OFF: 1\n").unwrap();
        let rpc = sidecar_rpc_coefficients(&image).unwrap().unwrap();
        assert_eq!(rpc.line_offset, 812.0);
    }

    #[test]
    fn an_isd_xml_beside_the_image_gives_its_rpb_node_over_rpc_text() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("scene.tif");
        fs::write(
            directory.path().join("scene.XML"),
            include_str!("../../tests/rpc_fixture/md_dg_2.XML"),
        )
        .unwrap();
        fs::write(directory.path().join("scene_rpc.txt"), "LINE_OFF: 1\n").unwrap();
        let rpc = sidecar_rpc_coefficients(&image).unwrap().unwrap();
        // gdal 3.13.3's gdalinfo on gdal's md_dg_2.tif beside md_dg_2.XML
        assert_eq!((rpc.error_bias, rpc.error_random), (1.49, 0.58));
        assert_eq!((rpc.line_offset, rpc.sample_offset), (812.0, 850.0));
        assert_eq!(
            (rpc.latitude_offset, rpc.longitude_offset),
            (41.8791, 12.5798)
        );
        assert_eq!((rpc.line_scale, rpc.height_scale), (938.0, 501.0));
        assert_eq!(rpc.line_numerator[0], -6.181087e-3);
        assert_eq!(rpc.line_numerator[19], -9.876_127e-8);
    }

    #[test]
    fn tag_values_round_as_printf_15g_rounds() {
        assert_eq!(
            fifteen_significant_digits(0.123_456_789_012_345_67),
            0.123_456_789_012_346
        );
    }
}
