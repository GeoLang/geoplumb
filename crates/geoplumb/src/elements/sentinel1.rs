use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use terrano_core::TypedBand;

use crate::bands::narrowed;
use crate::caps::Dtype;
use crate::elements::dimap::{parsed_document, text_at};
use crate::elements::file_stamp;
use crate::elements::range_doppler::{
    GridPoint, GroundRangeRecord, RangeDopplerAnnotation, RangeDopplerGeometry, StateVector,
};
use crate::elements::rpc::in_file;
use crate::elements::scene_image::{LevelSize, SceneImage};
use crate::elements::sensor_ortho::{LevelRatio, OpenedScene, Radiometry, SceneWindow};
use crate::elements::sentinel1_files::{ANNOTATION, CALIBRATION, ProductDirectory, ProductText};
use crate::elements::stac::parse_rfc3339;
use crate::elements::xml::Element;
use crate::error::{Error, Result};

pub use crate::elements::sentinel1_files::ProductLocation;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Polarisation {
    Vv,
    Vh,
    Hh,
    Hv,
}

impl Polarisation {
    const ALL: [Polarisation; 4] = [
        Polarisation::Vv,
        Polarisation::Vh,
        Polarisation::Hh,
        Polarisation::Hv,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Polarisation::Vv => "VV",
            Polarisation::Vh => "VH",
            Polarisation::Hh => "HH",
            Polarisation::Hv => "HV",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backscatter {
    Sigma0,
    Beta0,
    Gamma0,
}

impl Backscatter {
    fn table_name(self) -> &'static str {
        match self {
            Backscatter::Sigma0 => "sigmaNought",
            Backscatter::Beta0 => "betaNought",
            Backscatter::Gamma0 => "gamma",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sentinel1Bands {
    pub polarisations: Vec<Polarisation>,
    pub backscatter: Backscatter,
    pub remove_noise: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sentinel1Scene {
    pub location: ProductLocation,
    pub bands: Sentinel1Bands,
    pub orbit: Option<PathBuf>,
}

#[derive(Debug)]
pub struct Sentinel1Product {
    pub processor_version: String,
    pub polarisations: Vec<Polarisation>,
    pub mode: String,
    pub pass: String,
    pub first_line_time: String,
    pub noise_removed: bool,
    pub pixel_metres: f64,
}

fn software_version<'a>(element: &'a Element, software: &str) -> Option<&'a str> {
    if element.name == "software" && element.attribute("name") == Some(software) {
        return element.attribute("version");
    }
    element
        .children
        .iter()
        .find_map(|child| software_version(child, software))
}

pub(crate) fn parsed<T: FromStr>(element: &Element, file: &Path, name: &str) -> Result<T> {
    let text = text_at(element, file, name)?;
    text.parse()
        .map_err(|_| in_file(file, format!("has {name} {text:?}, which is no number")))
}

pub(crate) fn finite(element: &Element, file: &Path, name: &str) -> Result<f64> {
    let value: f64 = parsed(element, file, name)?;
    match value.is_finite() {
        true => Ok(value),
        false => Err(in_file(file, format!("has {name} {value}"))),
    }
}

fn numbers(element: &Element, file: &Path, name: &str) -> Result<Vec<f64>> {
    text_at(element, file, name)?
        .split_whitespace()
        .map(|text| {
            text.parse()
                .ok()
                .filter(|value: &f64| value.is_finite())
                .ok_or_else(|| in_file(file, format!("has {name} {text:?}, which is no number")))
        })
        .collect()
}

fn flag(element: &Element, file: &Path, name: &str) -> Result<bool> {
    parsed(element, file, name)
}

fn microseconds(file: &Path, text: &str) -> Result<i64> {
    let no_time = || in_file(file, format!("has time {text:?}"));
    let (whole, fraction) = text.split_once('.').unwrap_or((text, "0"));
    if fraction.is_empty() || fraction.len() > 6 {
        return Err(no_time());
    }
    let milliseconds = parse_rfc3339(&format!("{whole}Z")).map_err(|_| no_time())?;
    let fraction: u32 = format!("{fraction:0<6}").parse().map_err(|_| no_time())?;
    Ok(milliseconds * 1000 + i64::from(fraction))
}

struct ProductClock<'a> {
    file: &'a Path,
    first_line: i64,
}

impl ProductClock<'_> {
    fn seconds(&self, element: &Element, name: &str) -> Result<f64> {
        let time = microseconds(self.file, text_at(element, self.file, name)?)?;
        Ok((time - self.first_line) as f64 / 1e6)
    }
}

fn list_items<'a>(
    root: &'a Element,
    file: &Path,
    path: &str,
    item: &'a str,
) -> Result<impl Iterator<Item = &'a Element>> {
    root.path_ignoring_case(path)
        .map(|list| list.children_named(item))
        .ok_or_else(|| in_file(file, format!("has no {path}")))
}

pub(crate) struct Annotation {
    mission: String,
    size: LevelSize,
    first_line: i64,
    noise_removed: bool,
    pub(crate) geometry: RangeDopplerAnnotation,
}

const HALF_LIGHT_SPEED: f64 = 299_792_458.0 / 2.0;

fn vector(element: &Element, file: &Path, name: &str) -> Result<[f64; 3]> {
    let axis = |axis: &str| finite(element, file, &format!("{name}.{axis}"));
    Ok([axis("x")?, axis("y")?, axis("z")?])
}

impl Annotation {
    pub(crate) fn read(text: &ProductText) -> Result<Annotation> {
        let root = text.root_named("product")?;
        let file = &text.location;
        let product_type = text_at(&root, file, "adsHeader.productType")?;
        if product_type != "GRD" {
            return Err(in_file(
                file,
                format!("is a {product_type} product, and sentinel1 reads GRD"),
            ));
        }
        let information = "imageAnnotation.imageInformation";
        let processing = "imageAnnotation.processingInformation";
        if !flag(
            &root,
            file,
            &format!("{processing}.bistaticDelayCorrectionApplied"),
        )? {
            return Err(in_file(
                file,
                "has bistaticDelayCorrectionApplied false, and its line times are not corrected here"
                    .to_string(),
            ));
        }
        let first_line_time = text_at(
            &root,
            file,
            &format!("{information}.productFirstLineUtcTime"),
        )?;
        let clock = ProductClock {
            file,
            first_line: microseconds(file, first_line_time)?,
        };
        let state_vectors = list_items(&root, file, "generalAnnotation.orbitList", "orbit")?
            .map(|orbit| {
                let frame = text_at(orbit, file, "frame")?;
                if frame != "Earth Fixed" {
                    return Err(in_file(file, format!("has orbit frame {frame:?}")));
                }
                Ok(StateVector {
                    seconds: clock.seconds(orbit, "time")?,
                    position: vector(orbit, file, "position")?,
                    velocity: vector(orbit, file, "velocity")?,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let ground_range_records = list_items(
            &root,
            file,
            "coordinateConversion.coordinateConversionList",
            "coordinateConversion",
        )?
        .map(|record| {
            Ok(GroundRangeRecord {
                seconds: clock.seconds(record, "azimuthTime")?,
                slant_range_origin: finite(record, file, "sr0")?,
                ground_range_origin: finite(record, file, "gr0")?,
                coefficients: numbers(record, file, "srgrCoefficients")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
        let grid = list_items(
            &root,
            file,
            "geolocationGrid.geolocationGridPointList",
            "geolocationGridPoint",
        )?
        .map(|point| {
            Ok(GridPoint {
                seconds: clock.seconds(point, "azimuthTime")?,
                slant_range: finite(point, file, "slantRangeTime")? * HALF_LIGHT_SPEED,
                line: finite(point, file, "line")?,
                pixel: finite(point, file, "pixel")?,
                longitude: finite(point, file, "longitude")?,
                latitude: finite(point, file, "latitude")?,
                height: finite(point, file, "height")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
        Ok(Annotation {
            mission: text_at(&root, file, "adsHeader.missionId")?.to_string(),
            size: LevelSize {
                width: parsed(&root, file, &format!("{information}.numberOfSamples"))?,
                height: parsed(&root, file, &format!("{information}.numberOfLines"))?,
            },
            first_line: clock.first_line,
            noise_removed: flag(
                &root,
                file,
                &format!("{processing}.thermalNoiseCorrectionPerformed"),
            )?,
            geometry: RangeDopplerAnnotation {
                state_vectors,
                ground_range_records,
                grid,
                line_interval: finite(&root, file, &format!("{information}.azimuthTimeInterval"))?,
                pixel_spacing: finite(&root, file, &format!("{information}.rangePixelSpacing"))?,
            },
        })
    }
}

fn orbit_file_vectors(file: &Path, annotation: &Annotation) -> Result<Vec<StateVector>> {
    let root = parsed_document(file)?;
    let mission = annotation.mission.replacen('S', "Sentinel-", 1);
    for (name, expected) in [
        ("Fixed_Header.Mission", mission.as_str()),
        ("Variable_Header.Ref_Frame", "EARTH_FIXED"),
        ("Variable_Header.Time_Reference", "UTC"),
    ] {
        let found = text_at(&root, file, &format!("Earth_Explorer_Header.{name}"))?;
        if found != expected {
            return Err(in_file(
                file,
                format!("has {name} {found:?}, and the product needs {expected:?}"),
            ));
        }
    }
    let vectors: Vec<&Element> =
        list_items(&root, file, "Data_Block.List_of_OSVs", "OSV")?.collect();
    let seconds = vectors
        .iter()
        .map(|vector| {
            let text = text_at(vector, file, "UTC")?;
            let time = text
                .strip_prefix("UTC=")
                .ok_or_else(|| in_file(file, format!("has UTC {text:?}")))?;
            Ok((microseconds(file, time)? - annotation.first_line) as f64 / 1e6)
        })
        .collect::<Result<Vec<f64>>>()?;
    let annotated = &annotation.geometry.state_vectors;
    let (Some(first), Some(last)) = (annotated.first(), annotated.last()) else {
        return Err(in_file(
            file,
            "replaces the orbit of an annotation with no state vectors".to_string(),
        ));
    };
    let after_first = seconds.partition_point(|&time| time <= first.seconds);
    let after_last = seconds.partition_point(|&time| time < last.seconds);
    if after_first == 0 || after_last == seconds.len() {
        return Err(in_file(
            file,
            "does not cover the time of the product's annotated orbit".to_string(),
        ));
    }
    (after_first - 1..=after_last)
        .map(|index| {
            let vector = vectors[index];
            let quality = text_at(vector, file, "Quality")?;
            if quality != "NOMINAL" {
                return Err(in_file(
                    file,
                    format!(
                        "has a {quality} state vector at {}",
                        text_at(vector, file, "UTC")?
                    ),
                ));
            }
            let number = |name: &str| finite(vector, file, name);
            Ok(StateVector {
                seconds: seconds[index],
                position: [number("X")?, number("Y")?, number("Z")?],
                velocity: [number("VX")?, number("VY")?, number("VZ")?],
            })
        })
        .collect()
}

struct Segment {
    first: usize,
    weight: f64,
}

fn segment(positions: &[f64], at: f64) -> Segment {
    // idl's interpol, in esa's denoising note, continues the end segments past the first and last position
    let first = positions
        .partition_point(|&position| position <= at)
        .saturating_sub(1)
        .min(positions.len().saturating_sub(2));
    let weight = match positions.get(first + 1) {
        Some(next) => (at - positions[first]) / (next - positions[first]),
        None => 0.0,
    };
    Segment { first, weight }
}

fn interpolated(values: &[f64], segment: &Segment) -> f64 {
    let first = values[segment.first];
    match values.get(segment.first + 1) {
        Some(next) => first + (next - first) * segment.weight,
        None => first,
    }
}

#[derive(Debug, Clone, PartialEq)]
struct Samples {
    positions: Vec<f64>,
    values: Vec<f64>,
}

impl Samples {
    fn read(element: &Element, file: &Path, positions: &str, values: &str) -> Result<Samples> {
        let samples = Samples {
            positions: numbers(element, file, positions)?,
            values: numbers(element, file, values)?,
        };
        let (position_count, value_count) = (samples.positions.len(), samples.values.len());
        if position_count != value_count || position_count == 0 {
            return Err(in_file(
                file,
                format!(
                    "has {value_count} {values} values at {position_count} {positions} positions"
                ),
            ));
        }
        if !increases(&samples.positions) {
            return Err(in_file(
                file,
                format!("has {positions} positions that do not increase"),
            ));
        }
        Ok(samples)
    }

    fn at(&self, position: f64) -> f64 {
        interpolated(&self.values, &segment(&self.positions, position))
    }
}

fn increases(positions: &[f64]) -> bool {
    positions.windows(2).all(|pair| pair[0] < pair[1])
}

#[derive(Debug)]
struct Table {
    lines: Vec<f64>,
    samples: Vec<Samples>,
}

struct TableColumns {
    lines: Vec<f64>,
    values: Vec<Vec<f64>>,
}

impl Table {
    fn new(file: &Path, rows: Vec<(f64, Samples)>) -> Result<Table> {
        let (lines, samples): (Vec<f64>, Vec<Samples>) = rows.into_iter().unzip();
        if lines.is_empty() || !increases(&lines) {
            return Err(in_file(
                file,
                "has no table lines, or lines that do not increase".to_string(),
            ));
        }
        Ok(Table { lines, samples })
    }

    fn at_columns(&self, columns: &[f64]) -> TableColumns {
        TableColumns {
            lines: self.lines.clone(),
            values: self
                .samples
                .iter()
                .map(|samples| columns.iter().map(|&column| samples.at(column)).collect())
                .collect(),
        }
    }
}

impl TableColumns {
    fn line(&self, line: f64) -> impl Iterator<Item = f64> {
        let segment = segment(&self.lines, line);
        let first = &self.values[segment.first];
        let next = self.values.get(segment.first + 1).unwrap_or(first);
        first
            .iter()
            .zip(next)
            .map(move |(first, next)| first + (next - first) * segment.weight)
    }
}

fn calibration_table(text: &ProductText, backscatter: Backscatter) -> Result<Table> {
    let root = text.root_named("calibration")?;
    let file = &text.location;
    let vectors = list_items(&root, file, "calibrationVectorList", "calibrationVector")?
        .map(|vector| {
            Ok((
                finite(vector, file, "line")?,
                Samples::read(vector, file, "pixel", backscatter.table_name())?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Table::new(file, vectors)
}

#[derive(Debug)]
struct NoiseBlock {
    lines: Range<f64>,
    pixels: Range<f64>,
    range_noise_by_seconds: Table,
    azimuth_noise: Samples,
}

fn noise_blocks(text: &ProductText, annotation: &Annotation) -> Result<Vec<NoiseBlock>> {
    let root = text.root_named("noise")?;
    let file = &text.location;
    let clock = ProductClock {
        file,
        first_line: annotation.first_line,
    };
    let range_vectors = list_items(&root, file, "noiseRangeVectorList", "noiseRangeVector")?
        .map(|vector| {
            Ok((
                // esa's denoising note: line numbers before ipf 3.71 are shifted, and azimuthTime is always valid
                clock.seconds(vector, "azimuthTime")?,
                Samples::read(vector, file, "pixel", "noiseRangeLut")?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let last_line = (annotation.size.height - 1) as f64;
    let last_pixel = (annotation.size.width - 1) as f64;
    // stripmap products have one block and no azimuth vectors
    let azimuth_vectors: Vec<&Element> = root
        .path_ignoring_case("noiseAzimuthVectorList")
        .map(|list| list.children_named("noiseAzimuthVector").collect())
        .unwrap_or_default();
    if azimuth_vectors.is_empty() {
        return Ok(vec![NoiseBlock {
            lines: 0.0..last_line,
            pixels: 0.0..last_pixel,
            range_noise_by_seconds: Table::new(file, range_vectors)?,
            azimuth_noise: Samples {
                positions: vec![0.0],
                values: vec![1.0],
            },
        }]);
    }
    azimuth_vectors
        .into_iter()
        .map(|vector| {
            let bound = |name: &str| finite(vector, file, name);
            let lines = bound("firstAzimuthLine")?..bound("lastAzimuthLine")?;
            let pixels = bound("firstRangeSample")?..bound("lastRangeSample")?;
            Ok(NoiseBlock {
                range_noise_by_seconds: Table::new(
                    file,
                    block_range_vectors(
                        &range_vectors,
                        &lines,
                        &pixels,
                        annotation.geometry.line_interval,
                    ),
                )?,
                azimuth_noise: Samples::read(vector, file, "line", "noiseAzimuthLut")?,
                lines,
                pixels,
            })
        })
        .collect()
}

fn block_range_vectors(
    vectors: &[(f64, Samples)],
    lines: &Range<f64>,
    pixels: &Range<f64>,
    line_interval: f64,
) -> Vec<(f64, Samples)> {
    // range noise jumps at a subswath edge, so each block interpolates between its own pixels
    let in_block: Vec<(f64, Samples)> = vectors
        .iter()
        .filter_map(|(seconds, samples)| {
            let (positions, values): (Vec<f64>, Vec<f64>) = samples
                .positions
                .iter()
                .zip(&samples.values)
                .filter(|(position, _)| (pixels.start..=pixels.end).contains(position))
                .unzip();
            (!positions.is_empty()).then_some((*seconds, Samples { positions, values }))
        })
        .collect();
    // times are rounded to a microsecond
    let start = (lines.start - 0.5) * line_interval;
    let end = (lines.end + 0.5) * line_interval;
    let (during, around): (Vec<_>, Vec<_>) = in_block
        .into_iter()
        .partition(|(seconds, _)| (start..=end).contains(seconds));
    if !during.is_empty() {
        return during;
    }
    // esa's denoising note takes the nearest vector of the subswath for a block shorter than their spacing
    let center = (start + end) / 2.0;
    let has_noise = |samples: &Samples| samples.values.iter().any(|&value| value != 0.0);
    around
        .into_iter()
        .filter(|(_, samples)| has_noise(samples))
        .min_by(|(a, _), (b, _)| (a - center).abs().total_cmp(&(b - center).abs()))
        .into_iter()
        .collect()
}

struct BandCalibration {
    table: Table,
    noise_blocks: Option<Vec<NoiseBlock>>,
}

struct Sentinel1Radiometry {
    identity: String,
    line_interval: f64,
    bands: Vec<BandCalibration>,
}

struct ScenePositions {
    lines: Vec<f64>,
    pixels: Vec<f64>,
}

impl ScenePositions {
    fn new(window: &SceneWindow, ratio: LevelRatio) -> ScenePositions {
        // annotated coordinates are at pixel centers
        let at_base = |first: usize, count: usize, ratio: f64| {
            (first..first + count)
                .map(|index| (index as f64 + 0.5) / ratio - 0.5)
                .collect()
        };
        ScenePositions {
            lines: at_base(window.first_row, window.rows, ratio.row),
            pixels: at_base(window.first_column, window.columns, ratio.column),
        }
    }
}

fn noise_powers(blocks: &[NoiseBlock], positions: &ScenePositions, line_interval: f64) -> Vec<f64> {
    let columns = positions.pixels.len();
    let mut noise = vec![0.0; columns * positions.lines.len()];
    let inside = |positions: &[f64], range: &Range<f64>| {
        let first = positions.partition_point(|position| position.round() < range.start);
        let end = positions.partition_point(|position| position.round() <= range.end);
        first..end
    };
    for block in blocks {
        let block_columns = inside(&positions.pixels, &block.pixels);
        let block_rows = inside(&positions.lines, &block.lines);
        if block_columns.is_empty() || block_rows.is_empty() {
            continue;
        }
        let range_noise = block
            .range_noise_by_seconds
            .at_columns(&positions.pixels[block_columns.clone()]);
        for row in block_rows {
            let line = positions.lines[row];
            let azimuth_noise = block.azimuth_noise.at(line);
            let row_noise = &mut noise[row * columns..][block_columns.clone()];
            for (noise, range_noise) in row_noise
                .iter_mut()
                .zip(range_noise.line(line * line_interval))
            {
                *noise = range_noise * azimuth_noise;
            }
        }
    }
    noise
}

impl BandCalibration {
    fn backscatter(
        &self,
        amplitudes: &[f64],
        positions: &ScenePositions,
        line_interval: f64,
    ) -> Vec<f64> {
        let columns = positions.pixels.len();
        let table = self.table.at_columns(&positions.pixels);
        let mut values: Vec<f64> = amplitudes
            .chunks_exact(columns)
            .zip(&positions.lines)
            .flat_map(|(row, &line)| {
                row.iter()
                    .zip(table.line(line))
                    .map(|(amplitude, scale)| (amplitude / scale).powi(2))
            })
            .collect();
        let Some(blocks) = &self.noise_blocks else {
            return values;
        };
        let noise = noise_powers(blocks, positions, line_interval);
        let rows = values
            .chunks_exact_mut(columns)
            .zip(noise.chunks_exact(columns))
            .zip(&positions.lines);
        for ((row, noise), &line) in rows {
            for ((value, noise), scale) in row.iter_mut().zip(noise).zip(table.line(line)) {
                // esa writes 0 where a noise value is missing
                *value = match *noise == 0.0 {
                    true => f64::NAN,
                    false => *value - noise / (scale * scale),
                };
            }
        }
        values
    }
}

impl Radiometry for Sentinel1Radiometry {
    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn calibrated(
        &self,
        bands: &[TypedBand],
        window: &SceneWindow,
        ratio: LevelRatio,
    ) -> Result<Vec<TypedBand>> {
        let positions = ScenePositions::new(window, ratio);
        bands
            .iter()
            .zip(&self.bands)
            .map(|(band, calibration)| {
                let values = calibration.backscatter(
                    band.to_raster()?.data(),
                    &positions,
                    self.line_interval,
                );
                narrowed(Dtype::F32, window.columns, window.rows, 1.0, values)
            })
            .collect()
    }
}

fn product_summary(directory: &ProductDirectory) -> Result<Sentinel1Product> {
    let manifest = &directory.manifest.location;
    let document = directory.manifest.root()?;
    let processor_version = software_version(&document, "Sentinel-1 IPF").ok_or_else(|| {
        in_file(
            manifest,
            "is no Sentinel-1 product, it has no Sentinel-1 IPF version".to_string(),
        )
    })?;
    // an slc product has one annotation file for each subswath
    if let Some(product_type) = document.descendant_ignoring_case("productType")
        && product_type.text.trim() != "GRD"
    {
        return Err(in_file(
            manifest,
            format!(
                "is of type {}, and only GRD products are read",
                product_type.text.trim()
            ),
        ));
    }
    let version_parts: Option<(u32, u32)> = processor_version
        .split_once('.')
        .and_then(|(major, minor)| Some((major.parse().ok()?, minor.parse().ok()?)));
    match version_parts {
        // esa's note on no value pixels: the ipf writes 0 along the edges from 2.90, and small values before
        Some(version) if version >= (2, 90) => {}
        Some(_) => {
            return Err(in_file(
                manifest,
                format!(
                    "was made by IPF {processor_version}, whose image edges have nonzero noise, and only products from IPF 2.90, of March 2018, or later are read"
                ),
            ));
        }
        None => {
            return Err(in_file(
                manifest,
                format!("has Sentinel-1 IPF version {processor_version:?}"),
            ));
        }
    }
    let mut polarisations = Vec::new();
    for polarisation in Polarisation::ALL {
        if directory
            .polarisation_file(ANNOTATION, "", &["xml"], polarisation)?
            .is_some()
        {
            polarisations.push(polarisation);
        }
    }
    let first = *polarisations.first().ok_or_else(|| {
        directory.error(
            ANNOTATION,
            "has no xml file named for a polarisation".to_string(),
        )
    })?;
    let annotation = directory.xml(ANNOTATION, "", first)?;
    let file = &annotation.location;
    let root = annotation.root_named("product")?;
    let text = |path: &str| text_at(&root, file, path).map(str::to_string);
    let pixel_metres = finite(
        &root,
        file,
        "imageAnnotation.imageInformation.rangePixelSpacing",
    )?;
    if pixel_metres <= 0.0 {
        return Err(in_file(
            file,
            format!("has rangePixelSpacing {pixel_metres}"),
        ));
    }
    Ok(Sentinel1Product {
        processor_version: processor_version.to_string(),
        polarisations,
        mode: text("adsHeader.mode")?,
        pass: text("generalAnnotation.productInformation.pass")?,
        first_line_time: text("imageAnnotation.imageInformation.productFirstLineUtcTime")?,
        noise_removed: flag(
            &root,
            file,
            "imageAnnotation.processingInformation.thermalNoiseCorrectionPerformed",
        )?,
        pixel_metres,
    })
}

impl Sentinel1Product {
    pub fn open(location: &ProductLocation) -> Result<Sentinel1Product> {
        product_summary(&ProductDirectory::open(location)?)
    }
}

pub(crate) fn sentinel1_scene(options: &Sentinel1Scene) -> Result<OpenedScene> {
    let wanted = &options.bands;
    let in_product = |message: String| Error::Source(format!("{}: {message}", options.location));
    let directory = ProductDirectory::open(&options.location)?;
    let product = product_summary(&directory)?;
    let mut scene: Option<Annotation> = None;
    let mut versions = Vec::new();
    let mut files = Vec::new();
    let mut bands = Vec::new();
    for &polarisation in &wanted.polarisations {
        if !product.polarisations.contains(&polarisation) {
            let present: Vec<&str> = product.polarisations.iter().map(|p| p.name()).collect();
            return Err(in_product(format!(
                "has {}, and no {}",
                present.join(" and "),
                polarisation.name()
            )));
        }
        let annotation_text = directory.xml(ANNOTATION, "", polarisation)?;
        let calibration_text = directory.xml(CALIBRATION, "calibration-", polarisation)?;
        let annotation = Annotation::read(&annotation_text)?;
        let noise_text = match wanted.remove_noise && !annotation.noise_removed {
            true => Some(directory.xml(CALIBRATION, "noise-", polarisation)?),
            false => None,
        };
        versions.extend(
            [&annotation_text, &calibration_text]
                .into_iter()
                .chain(&noise_text)
                .map(|text| format!("{:?} {}", text.location, text.version)),
        );
        bands.push(BandCalibration {
            table: calibration_table(&calibration_text, wanted.backscatter)?,
            noise_blocks: noise_text
                .map(|text| noise_blocks(&text, &annotation))
                .transpose()?,
        });
        let file = directory.image(polarisation)?;
        let size = file.levels()[0];
        if size != annotation.size {
            return Err(file.error(format!(
                "is {} by {} pixels, and its annotation has {} by {}",
                size.width, size.height, annotation.size.width, annotation.size.height
            )));
        }
        files.push(file);
        match &scene {
            None => scene = Some(annotation),
            Some(first)
                if first.first_line == annotation.first_line
                    && first.geometry == annotation.geometry => {}
            Some(_) => {
                return Err(in_file(
                    &annotation_text.location,
                    format!(
                        "has another orbit or image geometry than the annotation of {}",
                        wanted.polarisations[0].name()
                    ),
                ));
            }
        }
    }
    let mut scene = scene
        .ok_or_else(|| Error::Source("sentinel1 needs at least one polarisation".to_string()))?;
    if let Some(orbit) = &options.orbit {
        versions.push(format!("{orbit:?} {}", file_stamp(orbit)));
        scene.geometry.state_vectors = orbit_file_vectors(orbit, &scene)?;
    }
    let identity = format!("{versions:?}");
    let line_interval = scene.geometry.line_interval;
    let geometry =
        RangeDopplerGeometry::new(scene.geometry, identity.clone()).map_err(in_product)?;
    Ok(OpenedScene {
        image: SceneImage::one_file_per_band(files)?,
        geometry: Box::new(Arc::new(geometry)),
        radiometry: Some(Box::new(Sentinel1Radiometry {
            identity: format!("{identity} {wanted:?}"),
            line_interval,
            bands,
        })),
        center_height: None,
        // esa writes 0 for pixels without a value
        band_nodata: Some(0.0),
        dem_near_output_resolution: true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bands::RasterBands;
    use crate::caps::{Crs, ValueKind};
    use crate::chunk::RasterChunk;
    use crate::element::{Source, Transform};
    use crate::elements::RasterSrc;
    use crate::elements::raw_scene::RawScene;
    use crate::elements::sensor_heights::{DemInterpolation, DemOptions, SensorHeights};
    use crate::elements::sensor_ortho::{
        SceneGrid, SceneProduct, SensorGeometry, SensorOrtho, SensorSceneOptions, SensorSource,
    };
    use crate::resample::Kernel;
    use crate::window::{Bbox, WindowReq};
    use futures::executor::block_on;
    use std::fs;
    use terrano_core::{BandedRaster, Raster};

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/sentinel1_fixture")
            .join(name)
    }

    fn fixture_text(name: &str) -> ProductText {
        ProductText::read(&fixture(name)).unwrap()
    }

    fn assert_close(found: &[f64], expected: &[f64]) {
        assert_eq!(found.len(), expected.len());
        for (found, expected) in found.iter().zip(expected) {
            assert!(
                (found - expected).abs() <= 1e-6 * expected.abs(),
                "{found}, expected {expected}"
            );
        }
    }

    #[test]
    fn calibration_is_annotated_at_nodes_and_linear_between_them() {
        let file = fixture_text("annotation/calibration/calibration-iw-vv.xml");
        for (backscatter, expected) in [
            (Backscatter::Sigma0, [662.136, 662.0, 557.3541]),
            (Backscatter::Beta0, [474.0, 474.0, 474.0]),
            (Backscatter::Gamma0, [613.5789, 613.4079, 463.1664]),
        ] {
            let table = calibration_table(&file, backscatter).unwrap();
            let columns = table.at_columns(&[0.0, 20.0, 26269.0]);
            for line in [0.0, 1000.0] {
                assert_close(&columns.line(line).collect::<Vec<_>>(), &expected);
            }
        }
    }

    #[test]
    fn noise_is_interpolated_inside_its_subswath() {
        let annotation = Annotation::read(&fixture_text("annotation/iw-vv.xml")).unwrap();
        let file = fixture_text("annotation/calibration/noise-iw-vv.xml");
        let blocks = noise_blocks(&file, &annotation).unwrap();
        assert_eq!(blocks.len(), 3);
        let positions = ScenePositions {
            lines: vec![0.0, 5.0],
            pixels: vec![0.0, 20.0, 8852.0, 8853.0, 25810.0],
        };
        let noise = noise_powers(&blocks, &positions, annotation.geometry.line_interval);
        // line 0: 2598.827, (2598.827 + 2564.492) / 2 and 2099.232 times IW1's 1.11355, 1517.177 times IW2's 1.010684
        assert_close(
            &noise[..5],
            &[2893.9238, 2874.8070, 2337.5998, 1533.3865, 0.0],
        );
        // line 5: 2598.827 + 19.906 * 5 * 0.0014985402 s / 0.999526 s, times (1.11355 + 1.110733) / 2
        assert_close(&noise[5..6], &[2890.4295]);
        assert_eq!(noise[9], 0.0);
    }

    fn edited_orbit(from: &str, to: &str) -> tempfile::NamedTempFile {
        let text = fs::read_to_string(fixture("orbit.EOF")).unwrap();
        assert!(text.contains(from), "{from}");
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), text.replace(from, to)).unwrap();
        file
    }

    #[test]
    fn an_orbit_file_gives_its_state_vectors_and_moves_the_image_by_centimetres() {
        let annotation = || Annotation::read(&fixture_text("annotation/iw-vv.xml")).unwrap();
        let vectors = orbit_file_vectors(&fixture("orbit.EOF"), &annotation()).unwrap();
        // the annotated orbit goes from 17:22:38.940637 to 17:25:08.940637, and the first line is at 17:23:40.368618
        assert_eq!(vectors.len(), 17);
        assert_eq!(vectors[0].seconds, -68.368618);
        assert_eq!(vectors[16].seconds, 91.631382);
        assert_eq!(
            vectors[7].position,
            [5031355.087790, 108034.410823, 4964870.234356]
        );
        assert_eq!(
            vectors[7].velocity,
            [-5133.142522, -1979.273470, 5231.326504]
        );

        let pixel_line = |state_vectors: Vec<StateVector>| {
            let geometry = RangeDopplerAnnotation {
                state_vectors,
                ..annotation().geometry
            };
            let geometry = Arc::new(RangeDopplerGeometry::new(geometry, String::new()).unwrap());
            let heights = SensorHeights::Constant(500.0);
            let ratio = LevelRatio {
                column: 1.0,
                row: 1.0,
            };
            let model = geometry.level_model(ratio, &heights).unwrap();
            model.pixel_line(7.3, 46.4, &heights).unwrap().unwrap()
        };
        let annotated = pixel_line(annotation().geometry.state_vectors);
        let precise = pixel_line(vectors);
        // pixels are 10 m apart
        let moved = 10.0 * (precise.0 - annotated.0).hypot(precise.1 - annotated.1);
        assert!(moved > 0.001 && moved < 1.0, "{moved} m");
    }

    #[test]
    fn a_scene_with_an_orbit_file_is_placed_by_its_state_vectors() {
        let directory = tempfile::tempdir().unwrap();
        small_product(directory.path(), |text| text);
        let extent = |orbit: Option<PathBuf>| {
            let mut options = scene_options(directory.path(), sigma0(&[Polarisation::Vv]));
            let SceneProduct::Sentinel1(scene) = &mut options.product else {
                unreachable!()
            };
            scene.orbit = orbit;
            let source = SensorSource::open(options, Some(500.0)).unwrap();
            source.extent().unwrap()
        };
        let moved = (extent(Some(fixture("orbit.EOF"))).min_x - extent(None).min_x).abs();
        assert!(moved > 0.001 && moved < 1.0, "{moved} m");
    }

    #[test]
    fn orbit_files_that_do_not_fit_the_product_are_refused() {
        let annotation = Annotation::read(&fixture_text("annotation/iw-vv.xml")).unwrap();
        for (from, to, expected) in [
            ("Sentinel-1A<", "Sentinel-1C<", "Sentinel-1C"),
            ("EARTH_FIXED", "MEAN_OF_DATE", "MEAN_OF_DATE"),
            ("=2025-10-25T17:25:", "=2025-10-25T17:24:", "does not cover"),
            ("NOMINAL", "DEGRADED", "DEGRADED state vector at UTC=2025"),
        ] {
            let file = edited_orbit(from, to);
            let error = orbit_file_vectors(file.path(), &annotation).unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    fn amplitude_tiff(columns: usize, rows: usize, amplitude: u16) -> Vec<u8> {
        let band = narrowed(
            Dtype::U16 { nodata: Some(0) },
            columns,
            rows,
            1.0,
            (0..columns * rows)
                .map(|index| match index {
                    0 => f64::NAN,
                    _ => f64::from(amplitude),
                })
                .collect(),
        )
        .unwrap();
        let chunk = RasterChunk {
            bands: RasterBands::new(vec![band]).unwrap(),
            bbox: Bbox::new(0.0, 0.0, columns as f64, rows as f64),
            resolution: 1.0,
            crs: Crs::web_mercator(),
        };
        crate::encode::geotiff(&chunk, None).unwrap()
    }

    // the fixture's annotation over an image of its first 64 by 48 pixels
    fn small_product(directory: &Path, edit: impl Fn(String) -> String) {
        for name in [
            "manifest.safe",
            "annotation/iw-vv.xml",
            "annotation/calibration/calibration-iw-vv.xml",
            "annotation/calibration/noise-iw-vv.xml",
        ] {
            let text = fs::read_to_string(fixture(name))
                .unwrap()
                .replace(
                    "<numberOfSamples>26270</numberOfSamples>",
                    "<numberOfSamples>64</numberOfSamples>",
                )
                .replace(
                    "<numberOfLines>16682</numberOfLines>",
                    "<numberOfLines>48</numberOfLines>",
                );
            for polarisation in ["-vv.", "-vh."] {
                let path = directory.join(name.replace("-vv.", polarisation));
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, edit(text.clone())).unwrap();
            }
        }
        fs::create_dir(directory.join("measurement")).unwrap();
        for (name, amplitude) in [("iw-vv.tiff", 1000), ("iw-vh.tiff", 500)] {
            let path = directory.join("measurement").join(name);
            fs::write(path, amplitude_tiff(64, 48, amplitude)).unwrap();
        }
    }

    fn sigma0(polarisations: &[Polarisation]) -> Sentinel1Bands {
        Sentinel1Bands {
            polarisations: polarisations.to_vec(),
            backscatter: Backscatter::Sigma0,
            remove_noise: true,
        }
    }

    fn scene_options(directory: &Path, bands: Sentinel1Bands) -> SensorSceneOptions {
        SensorSceneOptions {
            product: SceneProduct::Sentinel1(Sentinel1Scene {
                location: ProductLocation::Directory(directory.to_path_buf()),
                bands,
                orbit: None,
            }),
            value_kinds: ValueKind::Continuous.into(),
            nodata: None,
            continuous_kernel: Kernel::Bilinear,
            toa_reflectance: false,
            crs: Crs::from_epsg(32631).unwrap(),
            grid: SceneGrid::Suggested,
        }
    }

    fn middle(extent: Bbox, resolution: f64) -> WindowReq {
        let x = (extent.min_x + extent.max_x) / 2.0;
        let y = (extent.min_y + extent.max_y) / 2.0;
        WindowReq {
            bbox: Bbox::new(x, y, x + 4.0 * resolution, y + 4.0 * resolution),
            resolution,
            time: None,
        }
    }

    #[test]
    fn bands_are_the_polarisations_in_order_with_their_noise_removed() {
        let directory = tempfile::tempdir().unwrap();
        small_product(directory.path(), |text| text);
        let bands = |bands: Sentinel1Bands| -> Vec<Vec<f64>> {
            let source = SensorSource::open(scene_options(directory.path(), bands), None).unwrap();
            let request = middle(source.extent().unwrap(), source.grid().base_resolution);
            let chunk = block_on(source.read(&request)).unwrap();
            let raster = chunk.raster().unwrap();
            raster
                .bands
                .bands()
                .iter()
                .map(|band| band.to_raster().unwrap().data().to_vec())
                .collect()
        };
        // near pixel 32 and line 24 the sigma0 table is 661.92 and the noise 2571.3 times 1.107, which each vary by under 1% in the image
        let assert_near = |values: &[f64], expected: f64| {
            assert!(
                values
                    .iter()
                    .all(|value| (value - expected).abs() < 1e-3 * expected),
                "{values:?}, expected {expected}"
            );
        };
        let with_noise = |amplitude: f64| (amplitude / 661.92).powi(2);
        let without_noise = |amplitude: f64| (amplitude * amplitude - 2846.4) / 661.92_f64.powi(2);
        let found = bands(sigma0(&[Polarisation::Vh, Polarisation::Vv]));
        assert_near(&found[0], without_noise(500.0));
        assert_near(&found[1], without_noise(1000.0));
        let found = bands(Sentinel1Bands {
            remove_noise: false,
            ..sigma0(&[Polarisation::Vh])
        });
        assert_near(&found[0], with_noise(500.0));
    }

    #[test]
    fn a_raw_scene_of_two_polarisations_has_colours_and_the_lowest_annotated_ground() {
        let directory = tempfile::tempdir().unwrap();
        small_product(directory.path(), |text| text);
        let scene = |polarisations: &[Polarisation]| {
            let options = scene_options(directory.path(), sigma0(polarisations));
            RawScene::open(&options.product).unwrap()
        };
        assert_eq!(scene(&[Polarisation::Vv]).colour_bands(), None);
        let both = scene(&[Polarisation::Vv, Polarisation::Vh]);
        assert_eq!(both.colour_bands(), Some([0, 1, 0]));

        let annotation = Annotation::read(&fixture_text("annotation/iw-vv.xml")).unwrap();
        let heights = annotation.geometry.grid.iter().map(|point| point.height);
        let expected = heights.fold(f64::INFINITY, f64::min);
        assert_eq!(both.lowest_listed_height(), Some(expected));
    }

    #[test]
    fn products_that_cannot_be_calibrated_are_refused() {
        let vv = [Polarisation::Vv];
        let edits: [(&str, &str, &[Polarisation], &str); 9] = [
            ("version=\"004.00\"", "version=\"002.84\"", &vv, "002.84"),
            ("<productType>GRD<", "<productType>SLC<", &vv, "SLC"),
            (
                "<metadataSection>",
                "<metadataSection><productType>SLC</productType>",
                &vv,
                "manifest.safe: is of type SLC, and only GRD",
            ),
            (
                "\"Sentinel-1 IPF\"",
                "\"Sentinel-2 processor\"",
                &vv,
                "manifest.safe: is no Sentinel-1 product",
            ),
            ("<numberOfLines>48<", "<numberOfLines>49<", &vv, "64 by 48"),
            (
                "<bistaticDelayCorrectionApplied>true<",
                "<bistaticDelayCorrectionApplied>false<",
                &vv,
                "bistaticDelayCorrectionApplied",
            ),
            ("", "", &[Polarisation::Hh], "no HH"),
            (
                "<rangePixelSpacing>1.000000e+01<",
                "<rangePixelSpacing>0<",
                &vv,
                "has rangePixelSpacing 0",
            ),
            ("<product>", "<rfi>", &vv, "iw-vv.xml: is a <rfi> file"),
        ];
        for (from, to, polarisations, expected) in edits {
            let directory = tempfile::tempdir().unwrap();
            small_product(directory.path(), |text| {
                let text = text.replace(from, to);
                match from {
                    "<product>" => text.replace("</product>", "</rfi>"),
                    _ => text,
                }
            });
            let error =
                SensorSource::open(scene_options(directory.path(), sigma0(polarisations)), None)
                    .err()
                    .unwrap()
                    .to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[test]
    fn a_zoomed_out_tile_reads_a_zoomed_out_dem() {
        let directory = tempfile::tempdir().unwrap();
        small_product(directory.path(), |text| text);
        let cell = 1.0 / 3600.0;
        let heights = Raster::from_vec(720, 720, vec![700.0; 720 * 720], cell, f64::NAN).unwrap();
        let dem = RasterSrc::new(
            BandedRaster::new(vec![heights]).unwrap(),
            5.7,
            45.5,
            Crs::wgs84(),
            ValueKind::Continuous,
        );
        let ortho = SensorOrtho::open(
            scene_options(directory.path(), sigma0(&[Polarisation::Vv])),
            &dem,
            &Crs::parse_projicio("EPSG:4979").unwrap(),
            DemOptions {
                interpolation: DemInterpolation::Bilinear,
                missing_value: Some(0.0),
                height: 0.0,
                height_scale: 1.0,
            },
        )
        .unwrap();
        let (grid, extent) = ortho.output_grid(&dem.grid(), dem.extent()).unwrap();
        // glo-30's 1 arcsecond is 22 m of longitude at 45.4 degrees north
        for (level, dem_level) in [(0, 0), (1, 0), (2, 0), (3, 1), (5, 3)] {
            let resolution = grid.resolution_at(level);
            let request = middle(extent.unwrap(), resolution);
            let planned = ortho.plan(&request).unwrap();
            let metres = planned.resolution * 111_320.0 * 45.42_f64.to_radians().cos();
            assert_eq!(
                planned.resolution,
                dem.grid().resolution_at(dem_level),
                "{metres} m cells for {resolution} m pixels"
            );
            let pulled = block_on(dem.read(&planned)).unwrap();
            let chunk = ortho.compute(&request, &pulled).unwrap();
            let band = chunk
                .raster()
                .unwrap()
                .bands
                .band(0)
                .unwrap()
                .to_raster()
                .unwrap();
            let first = band.data()[12];
            assert!(
                (first - 2.27).abs() < 0.02,
                "level {level}: {:?}",
                band.data()
            );
        }
    }
}
