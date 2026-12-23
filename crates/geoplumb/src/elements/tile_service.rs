use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;

use futures::future::BoxFuture;
use terrano_core::{SampleGrid, TypedBand};

use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::RemoteRange;
use crate::elements::mbtiles::MbtilesTiles;
use crate::error::{Error, Result};
use crate::tile::{TILE_PX, WEB_MERCATOR_EXTENT};
use crate::window::{Bbox, GridSpec, MAX_LEVEL, WindowReq};

#[derive(Debug, Clone)]
pub(crate) struct TileMatrix {
    pub(crate) identifier: String,
    pub(crate) pixel_size: f64,
    pub(crate) left: f64,
    pub(crate) top: f64,
    pub(crate) tile_width: i64,
    pub(crate) tile_height: i64,
    pub(crate) tile_columns: Range<i64>,
    pub(crate) tile_rows: Range<i64>,
}

pub(crate) enum TileOrigin {
    UrlTemplate(String),
    Mbtiles(MbtilesTiles),
}

struct TileService {
    origin: TileOrigin,
    finest_first: Vec<TileMatrix>,
    extent: Bbox,
    crs: Crs,
    bands: u16,
}

pub struct TileServiceSrc {
    service: Arc<TileService>,
}

pub(crate) struct InterleavedImage {
    pub(crate) width: usize,
    pub(crate) height: usize,
    channels: usize,
    samples: Vec<u8>,
}

impl InterleavedImage {
    pub(crate) fn band_planes(&self, bands: u16) -> Vec<Vec<u8>> {
        let gray = self.channels <= 2;
        let has_alpha = self.channels.is_multiple_of(2);
        // gdal's wms driver fills bands from an image's channels by GetBandMapForExpand
        let source_channel = |band: usize| match band {
            3 => has_alpha.then_some(self.channels - 1),
            _ if gray => Some(0),
            _ => Some(band),
        };
        (0..usize::from(bands))
            .map(|band| match source_channel(band) {
                Some(channel) => self
                    .samples
                    .iter()
                    .skip(channel)
                    .step_by(self.channels)
                    .copied()
                    .collect(),
                None => vec![u8::MAX; self.width * self.height],
            })
            .collect()
    }
}

fn png_error(error: png::DecodingError) -> Error {
    Error::Source(format!("png: {error}"))
}

fn png_image(bytes: &[u8]) -> Result<InterleavedImage> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(png::Transformations::EXPAND);
    let mut reader = decoder.read_info().map_err(png_error)?;
    let buffer_size = reader
        .output_buffer_size()
        .ok_or_else(|| Error::Source("png is too large to decode".into()))?;
    let mut samples = vec![0; buffer_size];
    let frame = reader.next_frame(&mut samples).map_err(png_error)?;
    if frame.bit_depth != png::BitDepth::Eight {
        return Err(Error::Source(format!(
            "png of {:?} bit samples, tiles are read as 8 bit",
            frame.bit_depth
        )));
    }
    samples.truncate(frame.buffer_size());
    let mut channels = frame.color_type.samples();
    // gdal's PNG driver turns a trns chunk on a grey or rgb image into nodata, not an alpha band
    let stored_without_alpha = matches!(
        reader.info().color_type,
        png::ColorType::Grayscale | png::ColorType::Rgb
    );
    if stored_without_alpha && channels.is_multiple_of(2) {
        samples = samples
            .chunks_exact(channels)
            .flat_map(|pixel| pixel[..channels - 1].iter().copied())
            .collect();
        channels -= 1;
    }
    Ok(InterleavedImage {
        width: frame.width as usize,
        height: frame.height as usize,
        channels,
        samples,
    })
}

fn jpeg_error(error: turbojpeg::Error) -> Error {
    Error::Source(format!("jpeg: {error}"))
}

fn jpeg_image(bytes: &[u8]) -> Result<InterleavedImage> {
    let image = turbojpeg::decompress(bytes, turbojpeg::PixelFormat::RGB).map_err(jpeg_error)?;
    let row_bytes = image.width * 3;
    let samples = image
        .pixels
        .chunks_exact(image.pitch)
        .flat_map(|row| row[..row_bytes].iter().copied())
        .collect();
    Ok(InterleavedImage {
        width: image.width,
        height: image.height,
        channels: 3,
        samples,
    })
}

#[cfg(not(feature = "webp"))]
fn webp_size(_bytes: &[u8]) -> Result<(usize, usize)> {
    Err(webp_is_not_built())
}

#[cfg(not(feature = "webp"))]
fn webp_image(_bytes: &[u8]) -> Result<InterleavedImage> {
    Err(webp_is_not_built())
}

#[cfg(not(feature = "webp"))]
fn webp_is_not_built() -> Error {
    Error::Source("this geoplumb is built without the webp feature, so it reads no webp".into())
}

#[cfg(feature = "webp")]
fn webp_size(bytes: &[u8]) -> Result<(usize, usize)> {
    let (mut width, mut height) = (0, 0);
    let found =
        unsafe { libwebp_sys::WebPGetInfo(bytes.as_ptr(), bytes.len(), &mut width, &mut height) };
    if found == 0 {
        return Err(Error::Source("libwebp reads no size from it".into()));
    }
    Ok((width as usize, height as usize))
}

#[cfg(feature = "webp")]
fn webp_image(bytes: &[u8]) -> Result<InterleavedImage> {
    let (mut width, mut height) = (0, 0);
    let decoded = unsafe {
        libwebp_sys::WebPDecodeRGBA(bytes.as_ptr(), bytes.len(), &mut width, &mut height)
    };
    if decoded.is_null() {
        return Err(Error::Source("libwebp decodes no image from it".into()));
    }
    let (width, height) = (width as usize, height as usize);
    // libwebp allocates the pixels, and only WebPFree may free them
    let samples = unsafe {
        let samples = std::slice::from_raw_parts(decoded, width * height * 4).to_vec();
        libwebp_sys::WebPFree(decoded.cast());
        samples
    };
    Ok(InterleavedImage {
        width,
        height,
        channels: 4,
        samples,
    })
}

enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

fn image_format(bytes: &[u8]) -> Result<ImageFormat> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Ok(ImageFormat::Png),
        [0xFF, 0xD8, 0xFF, ..] => Ok(ImageFormat::Jpeg),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Ok(ImageFormat::Webp),
        _ => {
            let start: String = String::from_utf8_lossy(&bytes[..bytes.len().min(300)]).into();
            Err(Error::Source(format!(
                "there is no png, jpeg or webp image in it, it starts {start:?}"
            )))
        }
    }
}

pub(crate) fn image_size(bytes: &[u8]) -> Result<(usize, usize)> {
    match image_format(bytes)? {
        ImageFormat::Png => {
            let decoder = png::Decoder::new(std::io::Cursor::new(bytes));
            let reader = decoder.read_info().map_err(png_error)?;
            let info = reader.info();
            Ok((info.width as usize, info.height as usize))
        }
        ImageFormat::Jpeg => {
            let header = turbojpeg::read_header(bytes).map_err(jpeg_error)?;
            Ok((header.width, header.height))
        }
        ImageFormat::Webp => webp_size(bytes),
    }
}

pub(crate) fn decoded_image(bytes: &[u8], expected: (usize, usize)) -> Result<InterleavedImage> {
    let (width, height) = image_size(bytes)?;
    if (width, height) != expected {
        return Err(Error::Source(format!(
            "the image is {width} x {height} pixels, not {} x {}",
            expected.0, expected.1
        )));
    }
    match image_format(bytes)? {
        ImageFormat::Png => png_image(bytes),
        ImageFormat::Jpeg => jpeg_image(bytes),
        ImageFormat::Webp => webp_image(bytes),
    }
}

pub(crate) fn gdal_true(text: &str) -> bool {
    // gdal's CPLTestBool
    !["no", "false", "off", "0"]
        .iter()
        .any(|word| text.eq_ignore_ascii_case(word))
}

pub(crate) fn url_with_parameter(url: &str, key: &str, value: Option<&str>) -> String {
    // gdal's CPLURLAddKVP
    let mut url = url.to_string();
    if !url.contains('?') {
        url.push('?');
    }
    let wanted = format!("{}=", key.to_ascii_lowercase());
    let lowered = url.to_ascii_lowercase();
    let found = lowered
        .match_indices(&wanted)
        .map(|(at, _)| at)
        .find(|&at| at > 0 && matches!(url.as_bytes()[at - 1], b'?' | b'&'));
    let Some(at) = found else {
        if let Some(value) = value {
            if !url.ends_with(['?', '&']) {
                url.push('&');
            }
            url += &format!("{key}={value}");
        }
        return url;
    };
    let mut rewritten = url[..at].to_string();
    if let Some(value) = value {
        rewritten += &format!("{key}={value}");
    }
    if let Some(next) = url[at..].find('&') {
        let rest = &url[at + next..];
        match rewritten.ends_with(['?', '&']) {
            true => rewritten += &rest[1..],
            false => rewritten += rest,
        }
    }
    rewritten
}

pub(crate) fn query_value<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    let (_, query) = url.split_once('?')?;
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| name.eq_ignore_ascii_case(key))
        .map(|(_, value)| value)
}

pub(crate) fn u8_bands(
    planes: Vec<Vec<u8>>,
    columns: usize,
    cell_size: f64,
) -> Result<RasterBands> {
    let rows = planes.first().map_or(0, |plane| plane.len() / columns);
    let bands = planes
        .into_iter()
        .map(|values| {
            Ok(TypedBand::U8 {
                samples: SampleGrid::new(columns, rows, cell_size, values)?,
                nodata: None,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    RasterBands::new(bands)
}

pub(crate) fn image_constraint(
    crs: &Crs,
    bands: u16,
    base_resolution: f64,
    chunk_px: u32,
) -> Constraint {
    let pattern = |chunk_px| {
        CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(Dtype::U8 { nodata: None })),
            bands: SetField::one(bands),
            crs: SetField::one(crs.clone()),
            resolution: ResRange::at_least(base_resolution),
            chunk_px,
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            masked: SetField::one(false),
        })
    };
    // chunks the size of the service's tiles or blocks fetch each image once
    Constraint::Produces(CapsSet {
        alternatives: vec![pattern(SetField::one(chunk_px)), pattern(SetField::Any)],
    })
}

pub(crate) fn web_mercator_matrix(zoom: u8, tile_px: usize) -> TileMatrix {
    let tiles = 1i64 << zoom;
    TileMatrix {
        identifier: zoom.to_string(),
        pixel_size: 2.0 * WEB_MERCATOR_EXTENT / (tiles * tile_px as i64) as f64,
        left: -WEB_MERCATOR_EXTENT,
        top: WEB_MERCATOR_EXTENT,
        tile_width: tile_px as i64,
        tile_height: tile_px as i64,
        tile_columns: 0..tiles,
        tile_rows: 0..tiles,
    }
}

impl TileServiceSrc {
    pub(crate) fn new(
        origin: TileOrigin,
        finest_first: Vec<TileMatrix>,
        extent: Bbox,
        crs: Crs,
        bands: u16,
    ) -> Result<Self> {
        if finest_first.is_empty() {
            return Err(Error::Source("there is no tile matrix".into()));
        }
        if !(3..=4).contains(&bands) {
            return Err(Error::Source(format!(
                "image tiles give 3 or 4 bands, rgb or rgba, not {bands}"
            )));
        }
        Ok(TileServiceSrc {
            service: Arc::new(TileService {
                origin,
                finest_first,
                extent,
                crs,
                bands,
            }),
        })
    }

    pub fn xyz(url_template: &str, max_zoom: u8, bands: u16) -> Result<Self> {
        let names_row = url_template.contains("{y}") || url_template.contains("{-y}");
        if !url_template.contains("{z}") || !url_template.contains("{x}") || !names_row {
            return Err(Error::Source(format!(
                "xyz url {url_template} names no {{z}}, {{x}} and {{y}} or {{-y}}"
            )));
        }
        if i16::from(max_zoom) > i16::from(MAX_LEVEL) {
            return Err(Error::Source(format!(
                "max_zoom {max_zoom} is past {MAX_LEVEL}, the coarsest level of the resolution ladder"
            )));
        }
        let finest_first = (0..=max_zoom)
            .rev()
            .map(|zoom| web_mercator_matrix(zoom, TILE_PX))
            .collect();
        let url_template = url_template
            .replace("{z}", "{TileMatrix}")
            .replace("{x}", "{TileCol}")
            .replace("{y}", "{TileRow}");
        let world = Bbox::new(
            -WEB_MERCATOR_EXTENT,
            -WEB_MERCATOR_EXTENT,
            WEB_MERCATOR_EXTENT,
            WEB_MERCATOR_EXTENT,
        );
        TileServiceSrc::new(
            TileOrigin::UrlTemplate(url_template),
            finest_first,
            world,
            Crs::web_mercator(),
            bands,
        )
    }
}

fn tile_url(url_template: &str, matrix: &TileMatrix, column: i64, row: i64) -> String {
    let row_from_south = matrix.tile_rows.end - 1 - row;
    url_template
        .replace("{TileMatrix}", &matrix.identifier)
        .replace("{TileCol}", &column.to_string())
        .replace("{TileRow}", &row.to_string())
        .replace("{-y}", &row_from_south.to_string())
}

impl TileService {
    fn tile_planes(
        &self,
        matrix: &TileMatrix,
        column: i64,
        row: i64,
    ) -> Result<Option<Vec<Vec<u8>>>> {
        let (name, bytes) = match &self.origin {
            TileOrigin::UrlTemplate(url_template) => {
                let url = tile_url(url_template, matrix, column, row);
                let bytes = RemoteRange::new(&url)
                    .and_then(|range| Ok(range.read_object(u64::MAX)?))
                    .map_err(|e| Error::Source(format!("{url}: {e}")))?;
                (url, bytes)
            }
            TileOrigin::Mbtiles(tiles) => {
                let name = format!(
                    "{}: tile {}/{column}/{row}",
                    tiles.path.display(),
                    matrix.identifier
                );
                let bytes = tiles
                    .tile(matrix, column, row)
                    .map_err(|e| Error::Source(format!("{name}: {e}")))?;
                (name, bytes.map(Arc::new))
            }
        };
        // gdal's WMTS driver fills a tile answered 204 or 404 with zeros, as its MBTiles driver does one without a row
        let Some(bytes) = bytes.filter(|bytes| !bytes.is_empty()) else {
            return Ok(None);
        };
        let size = (matrix.tile_width as usize, matrix.tile_height as usize);
        let image =
            decoded_image(&bytes, size).map_err(|e| Error::Source(format!("{name}: {e}")))?;
        Ok(Some(image.band_planes(self.bands)))
    }

    fn read_chunk(&self, req: &WindowReq) -> Result<RasterChunk> {
        // gdal's WMTS driver gives a pixel centre on a coarse matrix's pixel edge the value of the pixel right of or below it
        const HALF_PIXEL_TIE: f64 = 1e-6;
        // capabilities round scale denominators, so matrix pixel sizes miss the powers of two by a little
        let matrix = self
            .finest_first
            .iter()
            .rev()
            .find(|matrix| matrix.pixel_size <= req.resolution * (1.0 + 1e-6))
            .expect("pulls are never finer than the finest tile matrix");
        let columns = (req.bbox.width() / req.resolution).round() as usize;
        let rows = (req.bbox.height() / req.resolution).round() as usize;
        let column_pixels: Vec<Option<(i64, usize)>> = (0..columns)
            .map(|column| {
                let x = req.bbox.min_x + (column as f64 + 0.5) * req.resolution;
                if x < self.extent.min_x || x >= self.extent.max_x {
                    return None;
                }
                let pixel = ((x - matrix.left) / matrix.pixel_size + HALF_PIXEL_TIE).floor() as i64;
                let tile = pixel.div_euclid(matrix.tile_width);
                let inside = pixel.rem_euclid(matrix.tile_width) as usize;
                matrix
                    .tile_columns
                    .contains(&tile)
                    .then_some((tile, inside))
            })
            .collect();
        let row_pixels: Vec<Option<(i64, usize)>> = (0..rows)
            .map(|row| {
                let y = req.bbox.max_y - (row as f64 + 0.5) * req.resolution;
                if y <= self.extent.min_y || y > self.extent.max_y {
                    return None;
                }
                let pixel = ((matrix.top - y) / matrix.pixel_size + HALF_PIXEL_TIE).floor() as i64;
                let tile = pixel.div_euclid(matrix.tile_height);
                let inside = pixel.rem_euclid(matrix.tile_height) as usize;
                matrix.tile_rows.contains(&tile).then_some((tile, inside))
            })
            .collect();
        let tile_columns: BTreeSet<i64> = column_pixels.iter().flatten().map(|p| p.0).collect();
        let tile_rows: BTreeSet<i64> = row_pixels.iter().flatten().map(|p| p.0).collect();
        let mut tiles = BTreeMap::new();
        for &row in &tile_rows {
            for &column in &tile_columns {
                tiles.insert((row, column), self.tile_planes(matrix, column, row)?);
            }
        }
        let tile_width = matrix.tile_width as usize;
        let planes = (0..usize::from(self.bands))
            .map(|band| {
                let mut values = vec![0; columns * rows];
                for (row, row_pixel) in row_pixels.iter().enumerate() {
                    let Some((tile_row, y)) = row_pixel else {
                        continue;
                    };
                    for (column, column_pixel) in column_pixels.iter().enumerate() {
                        let Some((tile_column, x)) = column_pixel else {
                            continue;
                        };
                        if let Some(planes) = &tiles[&(*tile_row, *tile_column)] {
                            values[row * columns + column] = planes[band][y * tile_width + x];
                        }
                    }
                }
                values
            })
            .collect();
        Ok(RasterChunk {
            bands: u8_bands(planes, columns, req.resolution)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs: self.crs.clone(),
        })
    }
}

impl Source for TileServiceSrc {
    fn identity(&self) -> String {
        let service = &self.service;
        let origin = match &service.origin {
            TileOrigin::UrlTemplate(url_template) => format!("url={url_template}"),
            TileOrigin::Mbtiles(tiles) => format!("mbtiles={}", tiles.file_version),
        };
        format!(
            "TileServiceSrc {origin} matrices={:?} extent={:?} crs={:?} bands={}",
            service.finest_first, service.extent, service.crs, service.bands
        )
    }

    fn identity_names_data_version(&self) -> bool {
        matches!(self.service.origin, TileOrigin::Mbtiles(_))
    }

    fn constraint(&self) -> Constraint {
        let finest = &self.service.finest_first[0];
        image_constraint(
            &self.service.crs,
            self.service.bands,
            finest.pixel_size,
            finest.tile_width as u32,
        )
    }

    fn grid(&self) -> GridSpec {
        let finest = &self.service.finest_first[0];
        GridSpec {
            origin_x: self.service.extent.min_x,
            origin_y: self.service.extent.max_y,
            base_resolution: finest.pixel_size,
            chunk_px: finest.tile_width as u32,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.service.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let service = self.service.clone();
        let req = *req;
        Box::pin(async move {
            crate::engine::offload(move || service.read_chunk(&req).map(Chunk::Raster)).await
        })
    }
}
