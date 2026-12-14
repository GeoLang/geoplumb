use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

use terrano_core::{CogReader, RangeRead, RpcCoefficients};

use crate::error::{Error, Result};

pub fn rpc_coefficients<R: RangeRead>(
    image: &Path,
    reader: &CogReader<R>,
) -> Result<RpcCoefficients> {
    if let Some(coefficients) = sidecar_rpc_coefficients(image)? {
        return Ok(coefficients);
    }
    let coefficients = reader
        .rpc_coefficients()
        .map_err(|e| in_file(image, e.to_string()))?
        .ok_or_else(|| {
            in_file(
                image,
                "has no .RPB, no _rpc.txt and no RPCCoefficientTag".to_string(),
            )
        })?;
    Ok(rounded_like_gdal_metadata(coefficients))
}

fn in_file(path: &Path, message: String) -> Error {
    Error::Source(format!("{}: {message}", path.display()))
}

fn sidecar_rpc_coefficients(image: &Path) -> Result<Option<RpcCoefficients>> {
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
    if let (Some(xml), true) = (&xml, digital_globe_xml) {
        return Err(in_file(
            xml,
            "is a DigitalGlobe <isd>, whose RPB node gdal reads as the image's RPCs, and geoplumb reads no RPCs from it"
                .to_string(),
        ));
    }
    // gdal's DigitalGlobe reader takes an image with an .IMD beside it, and the readers of _rpc.txt never look
    if sibling(image, &format!("{stem}.IMD"))?.is_some() {
        return Ok(None);
    }
    let Some(text) = sibling(image, &format!("{stem}_rpc.txt"))? else {
        return Ok(None);
    };
    sidecar_coefficients(&text, rpc_text_metadata).map(Some)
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

fn sibling(image: &Path, name: &str) -> Result<Option<PathBuf>> {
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

type RpcMetadata = HashMap<&'static str, String>;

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

fn coefficients_from_metadata(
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

fn fifteen_significant_digits(value: f64) -> f64 {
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

pub trait RpcHeights {
    fn height(&self, longitude: f64, latitude: f64) -> Option<f64>;

    fn height_at_dem_edge(&self, longitude: f64, latitude: f64) -> Option<f64>;

    fn reads_dem(&self) -> bool;
}

pub struct ConstantHeight {
    pub height: f64,
}

impl RpcHeights for ConstantHeight {
    fn height(&self, _longitude: f64, _latitude: f64) -> Option<f64> {
        Some(self.height)
    }

    fn height_at_dem_edge(&self, _longitude: f64, _latitude: f64) -> Option<f64> {
        None
    }

    fn reads_dem(&self) -> bool {
        false
    }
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
    pub fn new(coefficients: RpcCoefficients, heights: &impl RpcHeights) -> Result<Self> {
        // gdal starts from the middle of the RPC's MIN_LONG to MAX_LAT bounds when they are set, and no source geoplumb reads sets them
        let (longitude, latitude) = (coefficients.longitude_offset, coefficients.latitude_offset);
        let reference_height = heights.height(longitude, latitude).unwrap_or(0.0);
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

    pub fn pixel_line(
        &self,
        longitude: f64,
        latitude: f64,
        heights: &impl RpcHeights,
    ) -> Option<(f64, f64)> {
        let height = heights.height(longitude, latitude)?;
        Some(pixel_line(&self.coefficients, longitude, latitude, height))
    }

    pub fn longitude_latitude(
        &self,
        pixel: f64,
        line: f64,
        heights: &impl RpcHeights,
    ) -> Option<(f64, f64)> {
        let geotransform = &self.pixel_line_to_longitude_latitude;
        let mut longitude = geotransform[0] + geotransform[1] * pixel + geotransform[2] * line;
        let mut latitude = geotransform[3] + geotransform[4] * pixel + geotransform[5] * line;
        let reads_dem = heights.reads_dem();
        // gdal's RPCInverseTransformPoint gives up after 20 iterations over a DEM and 10 over a constant height
        let iterations = if reads_dem { 20 } else { 10 };
        let mut last_longitude = 0.0;
        let mut last_latitude = 0.0;
        let mut last_pixel_error = 0.0;
        let mut last_line_error = 0.0;
        let mut last_error_valid = false;
        let mut iterations_below_two_pixels = 0;
        for iteration in 0..iterations {
            let height = match heights.height(longitude, latitude) {
                Some(height) => height,
                None if iteration == 0 => heights
                    .height_at_dem_edge(longitude, latitude)
                    .unwrap_or(self.reference_height),
                None => return None,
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
                return Some((longitude, latitude));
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
        None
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

fn inverted_geotransform(geotransform: &[f64; 6]) -> Option<[f64; 6]> {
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

struct KeywordText<'a> {
    text: &'a [u8],
    next: usize,
    keywords: Vec<(String, String)>,
}

// gdal's CPLKeywordParser stops at this group depth
const KEYWORD_GROUP_DEPTH_LIMIT: usize = 100;

impl<'a> KeywordText<'a> {
    fn parse(text: &'a str) -> std::result::Result<Self, String> {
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

    fn get(&self, path: &str) -> Option<&str> {
        self.keywords
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(path))
            .map(|(_, value)| value.as_str())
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
        let heights = ConstantHeight { height: 100.0 };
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
            let found = model.longitude_latitude(pixel, line, &heights).unwrap();
            assert_eq!(found, longitude_latitude);
            assert_eq!(model.pixel_line(found.0, found.1, &heights).unwrap(), back);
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
    fn an_rpb_beside_the_image_comes_before_its_rpc_text() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("scene.tif");
        fs::write(directory.path().join("scene.rpb"), MD_DG_RPB).unwrap();
        fs::write(directory.path().join("scene_RPC.TXT"), "LINE_OFF: 1\n").unwrap();
        let rpc = sidecar_rpc_coefficients(&image).unwrap().unwrap();
        assert_eq!(rpc.line_offset, 812.0);
    }

    #[test]
    fn tag_values_round_as_printf_15g_rounds() {
        assert_eq!(
            fifteen_significant_digits(0.123_456_789_012_345_67),
            0.123_456_789_012_346
        );
    }
}
