use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use projicio_core::iso19111::{WktDialect, WktLayout};
use terrano_core::{CogLevel, CogReader, Nodata, Raster, SampleFormat, TypedBand};

use crate::bands::{NearestSource, RasterBands, absent_band, overlaid, saturated};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, GDAL_TYPE_NAMES,
    RasterPattern, ResRange, SetField, ValueKind, gdal_type, gdal_type_name,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::cog::{
    LevelSampling, image_file_version, in_stored_row_order, open_local_tiff,
};
use crate::elements::file_stamp;
use crate::elements::square_grid::{StoredRaster, served_grid};
use crate::elements::translate::{BandTranslation, LinearScale, translated_band};
use crate::elements::xml::{Element, parse_xml};
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PixelRect {
    pub column: f64,
    pub row: f64,
    pub columns: f64,
    pub rows: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VrtSource {
    pub path: PathBuf,
    pub band: usize,
    pub source_rect: PixelRect,
    pub destination_rect: PixelRect,
    pub uses_mask: bool,
    pub nodata: Option<Nodata>,
    pub scale: Option<LinearScale>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VrtBand {
    pub format: SampleFormat,
    pub nodata: Option<Nodata>,
    pub sources: Vec<VrtSource>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct VrtDataset {
    pub columns: usize,
    pub rows: usize,
    pub crs: Crs,
    pub geotransform: [f64; 6],
    pub bands: Vec<VrtBand>,
}

fn format_of_gdal_type(name: &str) -> std::result::Result<SampleFormat, String> {
    gdal_type(name).ok_or_else(|| {
        let names = GDAL_TYPE_NAMES.map(|(_, name)| name).join(", ");
        format!("dataType {name} is not read, only {names}")
    })
}

pub(crate) fn number(text: &str, what: &str) -> std::result::Result<f64, String> {
    text.trim()
        .parse()
        .map_err(|_| format!("{what} {text:?} is not a number"))
}

pub fn nodata_number(
    text: &str,
    what: &str,
    format: SampleFormat,
) -> std::result::Result<Nodata, String> {
    match format {
        SampleFormat::I64 | SampleFormat::U64 => Nodata::parse(format, text)
            .ok_or_else(|| format!("{what} {text:?} is not an {}", gdal_type_name(format))),
        _ => number(text, what).map(Nodata::F64),
    }
}

fn child_nodata(
    node: &Element,
    tag: &str,
    format: SampleFormat,
) -> std::result::Result<Option<Nodata>, String> {
    node.child(tag)
        .map(|found| nodata_number(&found.text, tag, format))
        .transpose()
}

fn child_number(node: &Element, tag: &str) -> std::result::Result<Option<f64>, String> {
    node.child(tag)
        .map(|found| number(&found.text, tag))
        .transpose()
}

fn child_flag(node: &Element, tag: &str) -> bool {
    // gdal's CPLTestBool reads every text but these as true
    node.child(tag).is_some_and(|found| {
        !["no", "false", "off", "0"]
            .iter()
            .any(|text| found.text.trim().eq_ignore_ascii_case(text))
    })
}

fn attribute_number(node: &Element, name: &str) -> std::result::Result<f64, String> {
    let text = node
        .attribute(name)
        .ok_or_else(|| format!("{} has no {name} attribute", node.name))?;
    number(text, name)
}

fn size_attribute(node: &Element, name: &str) -> std::result::Result<usize, String> {
    let text = node
        .attribute(name)
        .ok_or_else(|| format!("VRTDataset has no {name} attribute"))?;
    match text.trim().parse::<usize>() {
        Ok(size) if size > 0 => Ok(size),
        _ => Err(format!("{name} {text:?} is not a positive whole number")),
    }
}

fn pixel_rect(source: &Element, tag: &str) -> std::result::Result<PixelRect, String> {
    let rect = source.child(tag).ok_or_else(|| {
        format!(
            "a {} has no {tag}, geoplumb reads sources that place themselves",
            source.name
        )
    })?;
    let rect = PixelRect {
        column: attribute_number(rect, "xOff")?,
        row: attribute_number(rect, "yOff")?,
        columns: attribute_number(rect, "xSize")?,
        rows: attribute_number(rect, "ySize")?,
    };
    if !(rect.columns > 0.0 && rect.rows > 0.0) {
        return Err(format!("{tag} {rect:?} has no pixels"));
    }
    Ok(rect)
}

fn copies_whole_pixels(source: &PixelRect, destination: &PixelRect) -> bool {
    source.columns == destination.columns
        && source.rows == destination.rows
        && [
            source.column,
            source.row,
            destination.column,
            destination.row,
        ]
        .iter()
        .all(|offset| offset.fract() == 0.0)
}

fn parse_source(
    node: &Element,
    vrt_directory: &Path,
    band_format: SampleFormat,
    complex: bool,
) -> std::result::Result<VrtSource, String> {
    let file = node
        .child("SourceFilename")
        .ok_or("a source has no SourceFilename")?;
    let name = file.text.as_str();
    if name.is_empty() {
        return Err("a SourceFilename is empty".into());
    }
    let path = match file.attribute("relativeToVRT") {
        Some("1") => vrt_directory.join(name),
        _ => PathBuf::from(name),
    };
    let band = match node.child("SourceBand").map(|band| band.text.as_str()) {
        None => 1,
        Some(text) => match text.trim().parse::<usize>() {
            Ok(band) if band > 0 => band,
            _ => {
                return Err(format!(
                    "SourceBand {text:?} is not read, only band numbers from 1"
                ));
            }
        },
    };
    let source_rect = pixel_rect(node, "SrcRect")?;
    let destination_rect = pixel_rect(node, "DstRect")?;
    let resampling = node.attribute("resampling").unwrap_or("nearest");
    if !resampling.eq_ignore_ascii_case("nearest")
        && !copies_whole_pixels(&source_rect, &destination_rect)
    {
        return Err(format!(
            "{} resamples with {resampling}, and geoplumb resamples a source only by nearest neighbour",
            path.display()
        ));
    }
    if !complex {
        return Ok(VrtSource {
            path,
            band,
            source_rect,
            destination_rect,
            uses_mask: false,
            nodata: None,
            scale: None,
        });
    }
    let refused = ["LUT", "Exponent", "ColorTableComponent"];
    if let Some(tag) = refused.into_iter().find(|tag| node.child(tag).is_some()) {
        return Err(format!(
            "a ComplexSource with {tag} is not read, only NODATA, ScaleOffset, ScaleRatio and UseMaskBand"
        ));
    }
    let offset = child_number(node, "ScaleOffset")?;
    let ratio = child_number(node, "ScaleRatio")?;
    let scale = (offset.is_some() || ratio.is_some()).then(|| LinearScale {
        multiply: ratio.unwrap_or(1.0),
        add: offset.unwrap_or(0.0),
    });
    Ok(VrtSource {
        path,
        band,
        source_rect,
        destination_rect,
        uses_mask: child_flag(node, "UseMaskBand"),
        nodata: child_nodata(node, "NODATA", band_format)?,
        scale,
    })
}

fn parse_band(node: &Element, vrt_directory: &Path) -> std::result::Result<VrtBand, String> {
    if let Some(subclass) = node.attribute("subClass") {
        return Err(format!(
            "a {subclass} band is not read, only a plain VRTRasterBand"
        ));
    }
    let data_type = node
        .attribute("dataType")
        .ok_or("a VRTRasterBand has no dataType")?;
    let format = format_of_gdal_type(data_type)?;
    let mut sources = Vec::new();
    for element in &node.children {
        match element.name.as_str() {
            "SimpleSource" => sources.push(parse_source(element, vrt_directory, format, false)?),
            "ComplexSource" => sources.push(parse_source(element, vrt_directory, format, true)?),
            "MaskBand" => return Err("mask bands are not read".into()),
            name if name.ends_with("Source") => {
                return Err(format!(
                    "a {name} is not read, only SimpleSource and ComplexSource"
                ));
            }
            _ => {}
        }
    }
    Ok(VrtBand {
        format,
        nodata: child_nodata(node, "NoDataValue", format)?,
        sources,
    })
}

pub(crate) fn geotransform_numbers(text: &str) -> std::result::Result<[f64; 6], String> {
    let numbers = text
        .split(',')
        .map(|part| number(part, "GeoTransform"))
        .collect::<std::result::Result<Vec<f64>, String>>()?;
    numbers
        .try_into()
        .map_err(|_| format!("GeoTransform {text:?} is not six numbers"))
}

fn parse_dataset(text: &str, vrt_directory: &Path) -> std::result::Result<VrtDataset, String> {
    let document = parse_xml(text)?;
    let root = document
        .children
        .first()
        .ok_or("the file holds no element")?;
    if root.name != "VRTDataset" {
        return Err(format!("the root element is {}, not VRTDataset", root.name));
    }
    if let Some(subclass) = root.attribute("subClass") {
        return Err(format!("a {subclass} is not read, only a plain VRTDataset"));
    }
    if root.child("MaskBand").is_some() {
        return Err("mask bands are not read".into());
    }
    let srs = root
        .child("SRS")
        .map(|srs| srs.text.as_str())
        .ok_or("the VRT has no SRS")?;
    let crs = Crs::parse(srs).map_err(|e| e.to_string())?;
    let geotransform_text = root
        .child("GeoTransform")
        .map(|geotransform| geotransform.text.as_str())
        .ok_or("the VRT has no GeoTransform")?;
    let geotransform = geotransform_numbers(geotransform_text)?;
    let bands: Vec<VrtBand> = root
        .children_named("VRTRasterBand")
        .map(|node| parse_band(node, vrt_directory))
        .collect::<std::result::Result<_, String>>()?;
    if bands.is_empty() {
        return Err("the VRT has no VRTRasterBand".into());
    }
    Ok(VrtDataset {
        columns: size_attribute(root, "rasterXSize")?,
        rows: size_attribute(root, "rasterYSize")?,
        crs,
        geotransform,
        bands,
    })
}

fn escaped(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn rect_number(value: f64) -> f64 {
    // gdal writes SrcRect and DstRect with printf %.15g
    format!("{value:.14e}")
        .parse()
        .expect("rust reads back the exponent form it writes")
}

fn rect_xml(tag: &str, rect: &PixelRect) -> String {
    format!(
        "      <{tag} xOff=\"{}\" yOff=\"{}\" xSize=\"{}\" ySize=\"{}\" />\n",
        rect_number(rect.column),
        rect_number(rect.row),
        rect_number(rect.columns),
        rect_number(rect.rows)
    )
}

fn source_xml(source: &VrtSource, vrt_directory: &Path) -> Result<String> {
    let (relative, path) = match source.path.strip_prefix(vrt_directory) {
        Ok(inside) => ("1", inside),
        Err(_) => ("0", source.path.as_path()),
    };
    let path = path
        .to_str()
        .ok_or_else(|| Error::Write(format!("{} is not valid unicode", source.path.display())))?;
    let element = match source.uses_mask || source.nodata.is_some() || source.scale.is_some() {
        true => "ComplexSource",
        false => "SimpleSource",
    };
    let mut xml = format!(
        "    <{element}>\n      <SourceFilename relativeToVRT=\"{relative}\">{}</SourceFilename>\n      <SourceBand>{}</SourceBand>\n",
        escaped(path),
        source.band
    );
    xml += &rect_xml("SrcRect", &source.source_rect);
    xml += &rect_xml("DstRect", &source.destination_rect);
    if source.uses_mask {
        xml += "      <UseMaskBand>true</UseMaskBand>\n";
    }
    if let Some(nodata) = source.nodata {
        xml += &format!("      <NODATA>{}</NODATA>\n", nodata);
    }
    if let Some(scale) = source.scale {
        xml += &format!(
            "      <ScaleOffset>{}</ScaleOffset>\n      <ScaleRatio>{}</ScaleRatio>\n",
            scale.add, scale.multiply
        );
    }
    Ok(xml + &format!("    </{element}>\n"))
}

impl VrtDataset {
    pub fn read(path: &Path) -> Result<VrtDataset> {
        let in_file = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let text = std::fs::read_to_string(path).map_err(|e| in_file(e.to_string()))?;
        let directory = path.parent().unwrap_or(Path::new(""));
        parse_dataset(&text, directory).map_err(in_file)
    }

    pub fn to_xml(&self, vrt_directory: &Path) -> Result<String> {
        let wkt = self
            .crs
            .projicio()?
            .to_wkt_with_axes(WktDialect::Wkt1Gdal, WktLayout::SingleLine)
            .map_err(|e| Error::Write(format!("no well-known text for {}: {e}", self.crs)))?;
        let mut xml = format!(
            "<VRTDataset rasterXSize=\"{}\" rasterYSize=\"{}\">\n  <SRS>{}</SRS>\n  <GeoTransform>{}</GeoTransform>\n",
            self.columns,
            self.rows,
            escaped(&wkt),
            self.geotransform
                .map(|number| number.to_string())
                .join(", ")
        );
        for (index, band) in self.bands.iter().enumerate() {
            xml += &format!(
                "  <VRTRasterBand dataType=\"{}\" band=\"{}\">\n",
                gdal_type_name(band.format),
                index + 1
            );
            if let Some(nodata) = band.nodata {
                xml += &format!("    <NoDataValue>{}</NoDataValue>\n", nodata);
            }
            for source in &band.sources {
                xml += &source_xml(source, vrt_directory)?;
            }
            xml += "  </VRTRasterBand>\n";
        }
        Ok(xml + "</VRTDataset>\n")
    }
}

struct SourceAxis {
    source_offset: f64,
    source_size: f64,
    destination_offset: f64,
    destination_size: f64,
    source_pixels: usize,
}

impl SourceAxis {
    fn enlargement(&self) -> f64 {
        self.destination_size / self.source_size
    }

    fn file_offset(&self) -> f64 {
        self.destination_offset - self.source_offset * self.enlargement()
    }

    fn at_level(&self, level_pixels: usize, composite_decimation: usize) -> SourceAxis {
        let source_decimation = self.source_pixels as f64 / level_pixels as f64;
        let composite_decimation = composite_decimation as f64;
        SourceAxis {
            source_offset: self.source_offset / source_decimation,
            source_size: self.source_size / source_decimation,
            destination_offset: self.destination_offset / composite_decimation,
            destination_size: self.destination_size / composite_decimation,
            source_pixels: level_pixels,
        }
    }

    fn covered(&self) -> Range<i64> {
        let start = self.source_offset.max(0.0);
        let end = (self.source_offset + self.source_size).min(self.source_pixels as f64);
        if end <= start {
            return 0..0;
        }
        let destination = |source: f64| {
            (source - self.source_offset) / self.source_size * self.destination_size
                + self.destination_offset
        };
        // gdal's GetSrcDstWindow fills every destination pixel the source reaches into by more than a thousandth
        let first = (destination(start) + 1e-3).floor() as i64;
        let last = (destination(end) - 1e-3).ceil() as i64;
        first..last
    }

    fn source_pixel(&self, pixel: usize) -> usize {
        let scale = self.source_size / self.destination_size;
        // gdal's nearest neighbour RasterIO adds 1e-10 to the source position of each pixel centre
        let at =
            self.source_offset + (pixel as f64 + 0.5 - self.destination_offset) * scale + 1e-10;
        at.floor().clamp(0.0, (self.source_pixels - 1) as f64) as usize
    }

    fn window_pixels(&self, start: usize, count: usize) -> Vec<Option<usize>> {
        let covered = self.covered();
        (start..start + count)
            .map(|pixel| {
                covered
                    .contains(&(pixel as i64))
                    .then(|| self.source_pixel(pixel))
            })
            .collect()
    }
}

fn pixel_span(pixels: &[Option<usize>]) -> Option<Range<usize>> {
    let first = pixels.iter().flatten().min()?;
    let last = pixels.iter().flatten().max()?;
    Some(*first..last + 1)
}

pub(crate) fn are_real_equal(a: f64, b: f64) -> bool {
    a == b || (a - b).abs() < f64::from(f32::EPSILON) * (a + b).abs() * 2.0
}

fn are_real_equal_single(a: f32, b: f32) -> bool {
    a == b || (a - b).abs() < f32::EPSILON * (a + b).abs() * 2.0
}

pub(crate) fn masked_by_nodata(
    value: f64,
    nodata: f64,
    source: SampleFormat,
    band: SampleFormat,
    scaled: bool,
) -> bool {
    use SampleFormat::*;
    if nodata.is_nan() {
        return value.is_nan();
    }
    // gdal's VRTComplexSource compares byte and 16 bit sources it does not scale exactly, in their own type
    if !scaled && matches!(source, U8 | I16 | U16) {
        return value == nodata;
    }
    // gdal's VRTComplexSource works in float64 only for these types, else in float32, with ARE_REAL_EQUAL
    match matches!(band, I32 | U32 | F64) || matches!(source, I32 | U32) {
        true => are_real_equal(value, nodata),
        false => are_real_equal_single(value as f32, nodata as f32),
    }
}

struct StoredWindow {
    bands: Vec<Vec<f64>>,
    valid: Option<Vec<bool>>,
}

struct SourceFile {
    path: PathBuf,
    reader: CogReader<File>,
    format: SampleFormat,
    columns: usize,
    rows: usize,
    bands: usize,
    nodata: Option<Nodata>,
    masked: bool,
}

impl SourceFile {
    fn open(path: &Path) -> Result<SourceFile> {
        let in_file = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let (reader, _) = open_local_tiff(path).map_err(|e| in_file(e.to_string()))?;
        // a vrt's SrcRect counts rows in the file
        let reader = in_stored_row_order(reader);
        let base = &reader.levels()[0];
        let layout = |level: &CogLevel| (level.sample_format(), level.samples);
        if let Some(overview) = reader
            .levels()
            .iter()
            .find(|&level| layout(level) != layout(base))
        {
            return Err(in_file(format!(
                "an overview has {} bands of {}, and the file has {} of {}",
                overview.samples,
                gdal_type_name(overview.sample_format()),
                base.samples,
                gdal_type_name(base.sample_format())
            )));
        }
        Ok(SourceFile {
            path: path.to_path_buf(),
            format: base.sample_format(),
            columns: base.width,
            rows: base.height,
            bands: base.samples,
            nodata: base.nodata(),
            masked: base.masked(),
            reader,
        })
    }

    fn stored_window(&self, window: &SourceWindow) -> Result<StoredWindow> {
        if self.masked {
            let masked = self.reader.read_window_masked(
                window.level,
                window.column_span.start,
                window.row_span.start,
                window.column_span.len(),
                window.row_span.len(),
            )?;
            let bands = masked.bands.iter();
            return Ok(StoredWindow {
                bands: bands
                    .map(|band| Ok(self.with_nodata_stored(band.to_raster()?.into_owned())))
                    .collect::<Result<_>>()?,
                valid: Some(masked.valid),
            });
        }
        let window = self.reader.read_window_bands(
            window.level,
            window.column_span.start,
            window.row_span.start,
            window.column_span.len(),
            window.row_span.len(),
        )?;
        let bands = window.into_bands().into_iter();
        Ok(StoredWindow {
            bands: bands.map(|band| self.with_nodata_stored(band)).collect(),
            valid: None,
        })
    }

    fn with_nodata_stored(&self, band: Raster) -> Vec<f64> {
        let mut values = band.into_data();
        // terrano reads the file's nodata cells as nan, where gdal's vrt reads the value stored
        if let Some(nodata) = self.nodata.and_then(Nodata::f64) {
            for value in values.iter_mut().filter(|value| value.is_nan()) {
                *value = nodata;
            }
        }
        values
    }
}

struct PlacedSource {
    file: usize,
    band: usize,
    columns: SourceAxis,
    rows: SourceAxis,
    nodata: Option<Nodata>,
    reads_overviews: bool,
    translation: BandTranslation,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct SourceWindow {
    file: usize,
    level: usize,
    column_span: Range<usize>,
    row_span: Range<usize>,
}

struct SampledSource {
    window: SourceWindow,
    columns: Vec<Option<usize>>,
    rows: Vec<Option<usize>>,
}

struct CompositeWindow {
    requested_decimation: f64,
    decimation: usize,
    pixel_size: f64,
    column: usize,
    row: usize,
    columns: usize,
    rows: usize,
}

struct CompositeBand {
    dtype: Dtype,
    nodata: Option<Nodata>,
    sources: Vec<PlacedSource>,
}

struct VrtRaster {
    files: Vec<SourceFile>,
    bands: Vec<CompositeBand>,
    columns: usize,
    rows: usize,
    origin_x: f64,
    origin_y: f64,
    pixel_size: f64,
}

// nearest neighbour moves an overview pixel by up to half a composite cell, an eighth of the pixel at 4 cells
const MOST_CELLS_PER_OVERVIEW_PIXEL_SIDE: usize = 4;

impl VrtRaster {
    fn source_level(&self, source: &PlacedSource, requested_decimation: f64) -> usize {
        let file = &self.files[source.file];
        if !source.reads_overviews {
            return 0;
        }
        let enlargement = source.columns.enlargement().max(source.rows.enlargement());
        file.reader
            .select_level(requested_decimation / enlargement.max(1.0))
    }

    fn composite_decimation(&self, requested_decimation: f64) -> usize {
        let source_decimations = self
            .bands
            .iter()
            .flat_map(|band| &band.sources)
            .map(|source| {
                let level = self.source_level(source, requested_decimation);
                let level = &self.files[source.file].reader.levels()[level];
                let columns = level.pixel_width * source.columns.enlargement().min(1.0);
                let rows = level.pixel_height * source.rows.enlargement().min(1.0);
                columns.min(rows)
            });
        let finest = source_decimations.fold(requested_decimation, f64::min);
        let finest = finest.round().max(1.0) as usize;
        let on_file_corners = |decimation: usize| {
            self.bands
                .iter()
                .flat_map(|band| &band.sources)
                .all(|source| {
                    [&source.columns, &source.rows]
                        .iter()
                        .all(|axis| (axis.file_offset() / decimation as f64).fract() == 0.0)
                })
        };
        let least = finest.div_ceil(MOST_CELLS_PER_OVERVIEW_PIXEL_SIDE);
        (least..=finest)
            .rev()
            .filter(|&decimation| finest.is_multiple_of(decimation))
            .find(|&decimation| on_file_corners(decimation))
            .unwrap_or(least)
    }

    fn sampled_source(
        &self,
        source: &PlacedSource,
        composite: &CompositeWindow,
    ) -> Option<SampledSource> {
        let level = self.source_level(source, composite.requested_decimation);
        let stored = &self.files[source.file].reader.levels()[level];
        let columns = source
            .columns
            .at_level(stored.width, composite.decimation)
            .window_pixels(composite.column, composite.columns);
        let rows = source
            .rows
            .at_level(stored.height, composite.decimation)
            .window_pixels(composite.row, composite.rows);
        Some(SampledSource {
            window: SourceWindow {
                file: source.file,
                level,
                column_span: pixel_span(&columns)?,
                row_span: pixel_span(&rows)?,
            },
            columns,
            rows,
        })
    }

    fn composite_band(
        &self,
        band: &CompositeBand,
        composite: &CompositeWindow,
        source_windows: &mut HashMap<SourceWindow, StoredWindow>,
    ) -> Result<TypedBand> {
        let format = band.dtype.format();
        // gdal fills a vrt band with its nodata value, or zero without one, before the sources
        let band_nodata = band.nodata.and_then(Nodata::f64);
        let mut values = vec![band_nodata.unwrap_or(0.0); composite.columns * composite.rows];
        for source in &band.sources {
            let file = &self.files[source.file];
            let Some(sampled) = self.sampled_source(source, composite) else {
                continue;
            };
            let SourceWindow {
                column_span,
                row_span,
                ..
            } = &sampled.window;
            let window = match source_windows.entry(sampled.window.clone()) {
                Entry::Occupied(entry) => entry.into_mut(),
                Entry::Vacant(entry) => entry.insert(file.stored_window(&sampled.window)?),
            };
            let stored = &window.bands[source.band];
            let stored_band = saturated(
                Dtype::from_format(file.format, None::<f64>)?,
                column_span.len(),
                row_span.len(),
                composite.pixel_size,
                stored.to_vec(),
            )?;
            let translated = translated_band(&stored_band, &source.translation)?
                .to_raster()?
                .into_owned();
            let source_nodata = source.nodata.and_then(Nodata::f64);
            let scaled = source.translation.scale.is_some();
            for (out_row, source_row) in sampled.rows.iter().enumerate() {
                let Some(source_row) = source_row else {
                    continue;
                };
                for (out_column, source_column) in sampled.columns.iter().enumerate() {
                    let Some(source_column) = source_column else {
                        continue;
                    };
                    let at = (source_row - row_span.start) * column_span.len()
                        + (source_column - column_span.start);
                    let masked = window.valid.as_ref().is_some_and(|valid| !valid[at])
                        || source_nodata.is_some_and(|nodata| {
                            masked_by_nodata(stored[at], nodata, file.format, format, scaled)
                        });
                    if !masked {
                        values[out_row * composite.columns + out_column] = translated.data()[at];
                    }
                }
            }
        }
        // geoplumb marks absent float cells with nan
        if let (true, Some(nodata)) = (format.is_float(), band_nodata) {
            for value in values.iter_mut().filter(|value| **value == nodata) {
                *value = f64::NAN;
            }
        }
        saturated(
            band.dtype,
            composite.columns,
            composite.rows,
            composite.pixel_size,
            values,
        )
    }

    fn copied_band(&self, band: &CompositeBand, composite: &CompositeWindow) -> Result<TypedBand> {
        let mut copied = absent_band(
            band.dtype,
            composite.columns,
            composite.rows,
            composite.pixel_size,
        );
        for source in &band.sources {
            let Some(sampled) = self.sampled_source(source, composite) else {
                continue;
            };
            let SourceWindow {
                level,
                column_span,
                row_span,
                ..
            } = sampled.window;
            let window = self.files[source.file].reader.read_window_typed(
                level,
                column_span.start,
                row_span.start,
                column_span.len(),
                row_span.len(),
            )?;
            let in_window = |pixels: Vec<Option<usize>>, start: usize| {
                let pixels = pixels.into_iter();
                pixels
                    .map(|pixel| pixel.map(|pixel| pixel - start))
                    .collect()
            };
            copied = overlaid(
                &copied,
                &NearestSource {
                    band: &window[source.band],
                    nodata: source.nodata,
                    columns: in_window(sampled.columns, column_span.start),
                    rows: in_window(sampled.rows, row_span.start),
                },
            );
        }
        Ok(copied)
    }

    fn window(&self, composite: &CompositeWindow) -> Result<Vec<TypedBand>> {
        let mut source_windows = HashMap::new();
        self.bands
            .iter()
            .map(|band| match band.dtype.fits_f64() {
                true => self.composite_band(band, composite, &mut source_windows),
                false => self.copied_band(band, composite),
            })
            .collect()
    }
}

pub struct VrtSrc {
    raster: Arc<VrtRaster>,
    crs: Crs,
    value_kinds: BandKinds,
    identity: String,
}

impl VrtSrc {
    pub fn open(path: &Path, value_kinds: impl Into<BandKinds>) -> Result<VrtSrc> {
        VrtSrc::open_cells(path, value_kinds)?.square_cells()
    }

    pub fn open_cells(
        path: &Path,
        value_kinds: impl Into<BandKinds>,
    ) -> Result<StoredRaster<VrtSrc>> {
        let dataset = VrtDataset::read(path)?;
        let value_kinds = value_kinds.into();
        if !value_kinds.fits(dataset.bands.len()) {
            return Err(Error::Source(format!(
                "{value_kinds:?} does not fit a vrt of {} bands",
                dataset.bands.len()
            )));
        }
        let mut files: Vec<SourceFile> = Vec::new();
        let mut bands = Vec::with_capacity(dataset.bands.len());
        for (index, band) in dataset.bands.iter().enumerate() {
            let averages = value_kinds.band(index) == ValueKind::Continuous;
            let mut sources = Vec::with_capacity(band.sources.len());
            for source in &band.sources {
                let file = match files.iter().position(|file| file.path == source.path) {
                    Some(index) => index,
                    None => {
                        files.push(SourceFile::open(&source.path)?);
                        files.len() - 1
                    }
                };
                let opened = &files[file];
                if source.band > opened.bands {
                    return Err(Error::Source(format!(
                        "{}: the vrt reads band {} of a file with {}",
                        source.path.display(),
                        source.band,
                        opened.bands
                    )));
                }
                if source.uses_mask && !opened.masked {
                    return Err(Error::Source(format!(
                        "{}: the vrt reads the mask of a file without one",
                        source.path.display()
                    )));
                }
                let copy_only = !(band.format.fits_f64() && opened.format.fits_f64());
                if copy_only
                    && (opened.format != band.format || source.scale.is_some() || opened.masked)
                {
                    return Err(Error::Source(format!(
                        "{}: a vrt copies {} cells into an {} band only unscaled, from a file of \
                         the same type without a mask",
                        source.path.display(),
                        gdal_type_name(opened.format),
                        gdal_type_name(band.format)
                    )));
                }
                let (from, to) = (&source.source_rect, &source.destination_rect);
                sources.push(PlacedSource {
                    file,
                    band: source.band - 1,
                    columns: SourceAxis {
                        source_offset: from.column,
                        source_size: from.columns,
                        destination_offset: to.column,
                        destination_size: to.columns,
                        source_pixels: opened.columns,
                    },
                    rows: SourceAxis {
                        source_offset: from.row,
                        source_size: from.rows,
                        destination_offset: to.row,
                        destination_size: to.rows,
                        source_pixels: opened.rows,
                    },
                    nodata: source.nodata,
                    // overviews are often averages, which blend class codes and nodata values only the vrt declares
                    reads_overviews: averages
                        && source
                            .nodata
                            .or(band.nodata)
                            .is_none_or(|nodata| opened.nodata == Some(nodata)),
                    translation: BandTranslation {
                        source: 0,
                        scale: source.scale,
                        output: Dtype::from_format(band.format, None::<f64>)?,
                    },
                });
            }
            bands.push(CompositeBand {
                dtype: Dtype::from_format(band.format, band.nodata)?,
                nodata: band.nodata,
                sources,
            });
        }
        let mut identity = format!(
            "VrtSrc {} {} value_kinds={value_kinds:?}",
            path.display(),
            file_stamp(path)
        );
        for file in &files {
            identity += &format!(" source={}", image_file_version(&file.path));
        }
        let grid = served_grid(dataset.geotransform);
        let cells = VrtSrc {
            raster: Arc::new(VrtRaster {
                files,
                bands,
                columns: dataset.columns,
                rows: dataset.rows,
                origin_x: grid.origin_x,
                origin_y: grid.origin_y,
                pixel_size: grid.pixel_size,
            }),
            crs: dataset.crs,
            value_kinds,
            identity,
        };
        Ok(StoredRaster {
            cells,
            geotransform: dataset.geotransform,
        })
    }
}

fn read_chunk(
    raster: &VrtRaster,
    req: &WindowReq,
    value_kinds: &BandKinds,
    crs: Crs,
) -> Result<RasterChunk> {
    let requested_decimation = req.resolution / raster.pixel_size;
    let decimation = raster.composite_decimation(requested_decimation);
    let pixel_size = raster.pixel_size * decimation as f64;
    let sampling = LevelSampling::new(
        req,
        (raster.origin_x, raster.origin_y),
        (pixel_size, pixel_size),
        (
            raster.columns.div_ceil(decimation),
            raster.rows.div_ceil(decimation),
        ),
    );
    let window = raster.window(&CompositeWindow {
        requested_decimation,
        decimation,
        pixel_size,
        column: sampling.columns.read_start,
        row: sampling.rows.read_start,
        columns: sampling.columns.read_len,
        rows: sampling.rows.read_len,
    })?;
    let bands = window
        .iter()
        .enumerate()
        .map(|(index, band)| sampling.output_band(band, value_kinds.band(index)))
        .collect::<Result<_>>()?;
    Ok(RasterChunk {
        bands: RasterBands::new(bands)?,
        bbox: req.bbox,
        resolution: req.resolution,
        crs,
    })
}

impl Source for VrtSrc {
    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn constraint(&self) -> Constraint {
        let dtypes = self.raster.bands.iter().map(|band| band.dtype).collect();
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from_bands(dtypes)),
            bands: SetField::one(self.raster.bands.len() as u16),
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.raster.pixel_size),
            chunk_px: SetField::Any,
            value_kinds: SetField::one(self.value_kinds.clone()),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.raster.origin_x,
            origin_y: self.raster.origin_y,
            base_resolution: self.raster.pixel_size,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        let raster = &self.raster;
        Some(Bbox::new(
            raster.origin_x,
            raster.origin_y - raster.rows as f64 * raster.pixel_size,
            raster.origin_x + raster.columns as f64 * raster.pixel_size,
            raster.origin_y,
        ))
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let raster = Arc::clone(&self.raster);
        let req = *req;
        let value_kinds = self.value_kinds.clone();
        let crs = self.crs.clone();
        Box::pin(async move {
            crate::engine::offload(move || {
                read_chunk(&raster, &req, &value_kinds, crs).map(Chunk::Raster)
            })
            .await
        })
    }
}
