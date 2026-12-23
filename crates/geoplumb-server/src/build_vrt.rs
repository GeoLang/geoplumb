use std::path::{Path, PathBuf};

use geoplumb::caps::Dtype;
use geoplumb::elements::cog::open_local_tiff;
use geoplumb::elements::{PixelRect, VrtBand, VrtDataset, VrtSource, nodata_number};
use geoplumb::{Bbox, Crs};
use terrano_core::{Nodata, SampleFormat};

use crate::export::parse_bbox;

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ResolutionStrategy {
    Highest,
    Lowest,
    Average,
}

pub struct BuildVrtQuery {
    pub resolution: Option<ResolutionStrategy>,
    pub pixel_size: Option<f64>,
    pub extent: Option<String>,
    pub source_nodata: Option<String>,
    pub vrt_nodata: Option<String>,
    pub separate: bool,
}

enum NodataChoice {
    FromFiles,
    Disabled,
    Values(Vec<String>),
}

impl NodataChoice {
    fn parse(text: Option<&str>, option: &str) -> Result<NodataChoice, String> {
        let Some(text) = text else {
            return Ok(NodataChoice::FromFiles);
        };
        if text.trim().eq_ignore_ascii_case("none") {
            return Ok(NodataChoice::Disabled);
        }
        let values = text
            .split(|character: char| character == ',' || character.is_whitespace())
            .filter(|part| !part.is_empty())
            .map(|part| {
                part.parse::<f64>()
                    .map(|_| part.to_string())
                    .map_err(|_| format!("{option} {part:?} is not a number"))
            })
            .collect::<Result<Vec<String>, String>>()?;
        if values.is_empty() {
            return Err(format!("{option} {text:?} names no value"));
        }
        Ok(NodataChoice::Values(values))
    }

    fn band(&self, band: usize, file: &InputFile) -> Result<Option<Nodata>, String> {
        match self {
            NodataChoice::FromFiles => Ok(file.nodata),
            NodataChoice::Disabled => Ok(None),
            // gdalbuildvrt gives the bands past the list the list's last value
            NodataChoice::Values(values) => values
                .get(band)
                .or(values.last())
                .map(|text| nodata_number(text, "nodata", file.format))
                .transpose(),
        }
    }
}

struct InputFile {
    path: PathBuf,
    columns: usize,
    rows: usize,
    origin_x: f64,
    origin_y: f64,
    pixel_size: f64,
    crs: Crs,
    bands: usize,
    format: SampleFormat,
    nodata: Option<Nodata>,
    masked: bool,
}

impl InputFile {
    fn open(path: &Path) -> Result<InputFile, String> {
        let in_file = |message: String| format!("{}: {message}", path.display());
        let (reader, _) = open_local_tiff(path).map_err(|e| in_file(e.to_string()))?;
        let meta = reader.meta().map_err(|e| in_file(e.to_string()))?;
        let base = &reader.levels()[0];
        if base.south_up() {
            return Err(in_file(
                "rows run from south to north, and a VRT source cannot reverse them".to_string(),
            ));
        }
        if meta.pixel_width != meta.pixel_height {
            return Err(in_file(format!(
                "pixels are {} by {}, and geoplumb writes square pixels",
                meta.pixel_width, meta.pixel_height
            )));
        }
        Ok(InputFile {
            path: std::path::absolute(path).map_err(|e| in_file(e.to_string()))?,
            columns: base.width,
            rows: base.height,
            origin_x: meta.origin_x,
            origin_y: meta.origin_y,
            pixel_size: meta.pixel_width,
            crs: Crs::from_geo_keys(&meta.geo_keys).map_err(|e| in_file(e.to_string()))?,
            bands: base.samples,
            format: base.sample_format(),
            nodata: base.nodata(),
            masked: base.masked(),
        })
    }

    fn right(&self) -> f64 {
        self.origin_x + self.columns as f64 * self.pixel_size
    }

    fn bottom(&self) -> f64 {
        self.origin_y + self.rows as f64 * -self.pixel_size
    }
}

fn vrt_pixel_size(files: &[InputFile], query: &BuildVrtQuery) -> Result<f64, String> {
    let sizes = files.iter().map(|file| file.pixel_size);
    match (query.pixel_size, query.resolution) {
        (Some(_), Some(_)) => Err("--tr sets the pixel size, so it takes no --resolution".into()),
        (Some(size), None) if size.is_finite() && size > 0.0 => Ok(size),
        (Some(size), None) => Err(format!("--tr {size} is not a positive pixel size")),
        (None, Some(ResolutionStrategy::Highest)) => Ok(sizes.fold(f64::INFINITY, f64::min)),
        (None, Some(ResolutionStrategy::Lowest)) => Ok(sizes.fold(0.0, f64::max)),
        // gdalbuildvrt keeps a running mean, file by file
        (None, Some(ResolutionStrategy::Average) | None) => {
            Ok(sizes.enumerate().fold(0.0, |mean, (index, size)| {
                mean + (size - mean) / (index + 1) as f64
            }))
        }
    }
}

fn union_extent(files: &[InputFile]) -> Bbox {
    files.iter().skip(1).fold(
        Bbox::new(
            files[0].origin_x,
            files[0].bottom(),
            files[0].right(),
            files[0].origin_y,
        ),
        |extent, file| {
            Bbox::new(
                extent.min_x.min(file.origin_x),
                extent.min_y.min(file.bottom()),
                extent.max_x.max(file.right()),
                extent.max_y.max(file.origin_y),
            )
        },
    )
}

fn placement(
    file: &InputFile,
    pixel_size: f64,
    extent: &Bbox,
    (columns, rows): (usize, usize),
) -> Option<(PixelRect, PixelRect)> {
    // the arithmetic of gdalbuildvrt's GetSrcDstWin, so the rectangles come out the same doubles
    if file.right() <= extent.min_x
        || file.origin_x >= extent.max_x
        || file.bottom() >= extent.max_y
        || file.origin_y <= extent.min_y
    {
        return None;
    }
    let (mut source, mut destination) = (
        PixelRect {
            column: 0.0,
            row: 0.0,
            columns: file.columns as f64,
            rows: file.rows as f64,
        },
        PixelRect {
            column: 0.0,
            row: 0.0,
            columns: 0.0,
            rows: 0.0,
        },
    );
    match file.origin_x < extent.min_x {
        true => source.column = (extent.min_x - file.origin_x) / file.pixel_size,
        false => destination.column = (file.origin_x - extent.min_x) / pixel_size,
    }
    match extent.max_y < file.origin_y {
        true => source.row = (file.origin_y - extent.max_y) / file.pixel_size,
        false => destination.row = (extent.max_y - file.origin_y) / pixel_size,
    }
    source.columns -= source.column;
    source.rows -= source.row;
    let ratio = file.pixel_size / pixel_size;
    destination.columns = source.columns * ratio;
    destination.rows = source.rows * ratio;
    if destination.column + destination.columns > columns as f64 {
        destination.columns = columns as f64 - destination.column;
        source.columns = destination.columns / ratio;
    }
    if destination.row + destination.rows > rows as f64 {
        destination.rows = rows as f64 - destination.row;
        source.rows = destination.rows / ratio;
    }
    let sizes = [
        source.columns,
        source.rows,
        destination.columns,
        destination.rows,
    ];
    sizes
        .iter()
        .all(|&size| size > 0.0)
        .then_some((source, destination))
}

fn checked_nodata(format: SampleFormat, nodata: Option<Nodata>) -> Result<Option<Nodata>, String> {
    Dtype::from_format(format, nodata).map_err(|e| e.to_string())?;
    Ok(nodata)
}

pub fn build_vrt(files: &[PathBuf], output: &Path, query: BuildVrtQuery) -> Result<(), String> {
    let inputs = files
        .iter()
        .map(|path| InputFile::open(path))
        .collect::<Result<Vec<_>, String>>()?;
    let first = inputs.first().ok_or("a vrt needs at least one file")?;
    for input in &inputs[1..] {
        if input.crs != first.crs {
            return Err(format!(
                "{} is in {} and {} in {}, and a vrt mosaics files in one crs",
                input.path.display(),
                input.crs,
                first.path.display(),
                first.crs
            ));
        }
        if !query.separate && (input.bands, input.format) != (first.bands, first.format) {
            return Err(format!(
                "{} has {} {} bands and {} has {} {}, and a mosaic takes files of one band count and sample format",
                input.path.display(),
                input.bands,
                input.format.name(),
                first.path.display(),
                first.bands,
                first.format.name()
            ));
        }
    }
    let pixel_size = vrt_pixel_size(&inputs, &query)?;
    let extent = match &query.extent {
        Some(text) => parse_bbox(text).map_err(|e| format!("--te: {e}"))?,
        None => union_extent(&inputs),
    };
    // gdalbuildvrt rounds the size to whole pixels
    let size = (
        (0.5 + (extent.max_x - extent.min_x) / pixel_size) as usize,
        (0.5 + (extent.max_y - extent.min_y) / pixel_size) as usize,
    );
    if size.0 == 0 || size.1 == 0 {
        return Err(format!(
            "the extent at pixel size {pixel_size} is {} x {} pixels",
            size.0, size.1
        ));
    }
    // gdalbuildvrt takes -srcnodata as -vrtnodata when -vrtnodata is not given
    let vrt_nodata_text = query
        .vrt_nodata
        .as_deref()
        .or(query.source_nodata.as_deref());
    let vrt_nodata = NodataChoice::parse(vrt_nodata_text, "--vrtnodata")?;
    let source_nodata = NodataChoice::parse(query.source_nodata.as_deref(), "--srcnodata")?;
    let placed: Vec<(&InputFile, PixelRect, PixelRect)> = inputs
        .iter()
        .filter_map(|input| {
            placement(input, pixel_size, &extent, size)
                .map(|(source, destination)| (input, source, destination))
        })
        .collect();
    if placed.is_empty() {
        return Err("no file reaches into --te".into());
    }
    let source =
        |input: &InputFile, band: usize, rects: (PixelRect, PixelRect), nodata| VrtSource {
            path: input.path.clone(),
            band: band + 1,
            source_rect: rects.0,
            destination_rect: rects.1,
            uses_mask: input.masked,
            nodata,
            scale: None,
        };
    let bands = match query.separate {
        true => placed
            .iter()
            .flat_map(|&(input, from, to)| {
                (0..input.bands).map(move |band| (input, band, from, to))
            })
            .enumerate()
            .map(|(index, (input, band, from, to))| {
                Ok(VrtBand {
                    format: input.format,
                    nodata: checked_nodata(input.format, vrt_nodata.band(index, input)?)?,
                    sources: vec![source(
                        input,
                        band,
                        (from, to),
                        source_nodata.band(index, input)?,
                    )],
                })
            })
            .collect::<Result<Vec<_>, String>>()?,
        false => (0..first.bands)
            .map(|band| {
                Ok(VrtBand {
                    format: first.format,
                    nodata: checked_nodata(first.format, vrt_nodata.band(band, first)?)?,
                    sources: placed
                        .iter()
                        .map(|&(input, from, to)| {
                            let nodata = source_nodata.band(band, input)?;
                            Ok(source(input, band, (from, to), nodata))
                        })
                        .collect::<Result<_, String>>()?,
                })
            })
            .collect::<Result<Vec<_>, String>>()?,
    };
    let dataset = VrtDataset {
        columns: size.0,
        rows: size.1,
        crs: first.crs.clone(),
        geotransform: [
            extent.min_x,
            pixel_size,
            0.0,
            extent.max_y,
            0.0,
            -pixel_size,
        ],
        bands,
    };
    let absolute_output =
        std::path::absolute(output).map_err(|e| format!("{}: {e}", output.display()))?;
    let directory = absolute_output
        .parent()
        .ok_or_else(|| format!("{} has no directory", output.display()))?;
    let xml = dataset.to_xml(directory).map_err(|e| e.to_string())?;
    std::fs::write(output, xml).map_err(|e| format!("{}: {e}", output.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use terrano_core::{
        BandedRaster, GeoKeyDirectory, GeoTiffMetadata, Raster, write_geotiff_bands,
    };

    fn write_u8_tiff(path: &Path, value: f64) {
        let meta = GeoTiffMetadata {
            origin_x: 0.0,
            origin_y: 4.0,
            pixel_width: 1.0,
            pixel_height: 1.0,
            geo_keys: GeoKeyDirectory::geographic(4326),
        };
        let raster = Raster::from_vec(4, 4, vec![value; 16], 1.0, f64::NAN).unwrap();
        let bands = BandedRaster::new(vec![raster]).unwrap();
        let mut bytes = Vec::new();
        write_geotiff_bands(&bands, &meta, SampleFormat::U8, &mut bytes).unwrap();
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn a_vrt_uses_the_mask_of_the_files_that_have_one() {
        let directory = tempfile::tempdir().unwrap();
        let in_directory = |name: &str| directory.path().join(name);
        write_u8_tiff(&in_directory("plain.tif"), 1.0);
        write_u8_tiff(&in_directory("masked.tif"), 2.0);
        write_u8_tiff(&in_directory("masked.tif.msk"), 255.0);
        let output = in_directory("out.vrt");
        let query = BuildVrtQuery {
            resolution: None,
            pixel_size: None,
            extent: None,
            source_nodata: None,
            vrt_nodata: None,
            separate: false,
        };
        let files = [in_directory("plain.tif"), in_directory("masked.tif")];
        build_vrt(&files, &output, query).unwrap();
        let xml = std::fs::read_to_string(&output).unwrap();
        assert_eq!(xml.matches("<UseMaskBand>true</UseMaskBand>").count(), 1);
        let dataset = VrtDataset::read(&output).unwrap();
        let sources = dataset.bands[0].sources.iter();
        let uses_mask: Vec<bool> = sources.map(|source| source.uses_mask).collect();
        assert_eq!(uses_mask, [false, true]);
    }

    #[test]
    fn a_south_up_file_is_refused() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../geoplumb/tests/vrt_fixture/south_up.tif");
        let refusal = InputFile::open(&file).err().expect("a refusal");
        assert!(refusal.contains("from south to north"), "{refusal}");
    }
}
