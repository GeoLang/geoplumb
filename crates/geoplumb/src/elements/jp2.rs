use std::ffi::{CStr, c_char, c_void};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, Once};

use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use grokj2k_sys::{
    _GRK_COLOR_SPACE_GRK_CLRSPC_CMYK, _GRK_COLOR_SPACE_GRK_CLRSPC_CUSTOM_CIE,
    _GRK_COLOR_SPACE_GRK_CLRSPC_DEFAULT_CIE, _GRK_COLOR_SPACE_GRK_CLRSPC_EYCC,
    _GRK_COLOR_SPACE_GRK_CLRSPC_SYCC, _grk_data_type_GRK_INT_16 as GRK_INT_16,
    _grk_data_type_GRK_INT_32 as GRK_INT_32, GRK_COLOR_SPACE, GRK_TILE_CACHE_NONE, grk_decompress,
    grk_decompress_get_image, grk_decompress_init, grk_decompress_parameters,
    grk_decompress_read_header, grk_decompress_schedule_swath_copy, grk_decompress_update,
    grk_decompress_wait, grk_decompress_wait_swath_copy, grk_header_info, grk_image,
    grk_image_comp, grk_initialize, grk_msg_handlers, grk_object, grk_object_unref,
    grk_palette_data, grk_set_msg_handlers, grk_stream_params, grk_swath_buffer, grk_wait_swath,
};
use rayon::prelude::*;
use terrano_core::{CogReader, Nodata, SampleFormat, TypedBand};

use crate::bands::{RasterBands, Sample};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{BatchSource, Source};
use crate::elements::cog::LevelSampling;
use crate::elements::file_stamp;
use crate::elements::pam::{read_pam, sidecar_path};
use crate::elements::square_grid::{SquarePixelGrid, square_pixel_grid};
use crate::elements::vrt::number;
use crate::elements::xml::{Element, parse_xml};
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Jp2Level {
    pub columns: usize,
    pub rows: usize,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Jp2Dataset {
    pub columns: usize,
    pub rows: usize,
    pub format: SampleFormat,
    pub bits: u8,
    pub nodata: Vec<Option<f64>>,
    pub crs: Crs,
    pub origin_x: f64,
    pub origin_y: f64,
    pub pixel_size: f64,
    pub lossy: bool,
    pub tile_columns: usize,
    pub tile_rows: usize,
    pub resolution_levels: u8,
    pub overviews: Vec<Jp2Level>,
    pub palette: Option<Vec<[u16; 3]>>,
}

// grok calls the error handler from its worker threads during an asynchronous decode
static GROK_ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());

unsafe extern "C" fn collect_grok_error(message: *const c_char, _client_data: *mut c_void) {
    let message = unsafe { CStr::from_ptr(message) }.to_string_lossy();
    GROK_ERRORS
        .lock()
        .unwrap()
        .push(message.trim_end().to_string());
}

unsafe extern "C" fn drop_grok_message(_message: *const c_char, _client_data: *mut c_void) {}

static INITIALIZE_GROK: Once = Once::new();

pub(crate) fn initialize_grok() {
    INITIALIZE_GROK.call_once(|| unsafe {
        // grok starts one decode worker per logical CPU for 0 threads
        grk_initialize(ptr::null(), 0, ptr::null_mut());
        // grok prints messages with no handler to the terminal, and grk_initialize replaces handlers set before it
        let mut handlers: grk_msg_handlers = std::mem::zeroed();
        handlers.info_callback = Some(drop_grok_message);
        handlers.debug_callback = Some(drop_grok_message);
        handlers.trace_callback = Some(drop_grok_message);
        handlers.warn_callback = Some(drop_grok_message);
        handlers.error_callback = Some(collect_grok_error);
        grk_set_msg_handlers(handlers);
    });
}

pub(crate) fn grok_failure(what: &str) -> String {
    let reasons = std::mem::take(&mut *GROK_ERRORS.lock().unwrap());
    match reasons.is_empty() {
        true => what.to_string(),
        false => format!("{what}: {}", reasons.join(", ")),
    }
}

struct Codec(*mut grk_object);

// grok codecs move between threads, as long as calls on one codec never overlap
unsafe impl Send for Codec {}

impl Drop for Codec {
    fn drop(&mut self) {
        unsafe { grk_object_unref(self.0) };
    }
}

pub(crate) fn file_stream(path: &Path) -> std::result::Result<grk_stream_params, String> {
    let path_text = path.to_str().ok_or("the path is not UTF-8")?;
    let mut stream: grk_stream_params = unsafe { std::mem::zeroed() };
    if path_text.len() >= stream.file.len() {
        return Err(format!(
            "the path is longer than Grok's limit of {} bytes",
            stream.file.len() - 1
        ));
    }
    for (slot, byte) in stream.file.iter_mut().zip(path_text.bytes()) {
        *slot = byte as c_char;
    }
    Ok(stream)
}

fn open_codec(path: &Path, header: &mut grk_header_info) -> std::result::Result<Codec, String> {
    open_stream(file_stream(path)?, header)
}

fn open_stream(
    mut stream: grk_stream_params,
    header: &mut grk_header_info,
) -> std::result::Result<Codec, String> {
    initialize_grok();
    let mut parameters: grk_decompress_parameters = unsafe { std::mem::zeroed() };
    let codec = unsafe { grk_decompress_init(&mut stream, &mut parameters) };
    if codec.is_null() {
        return Err(grok_failure("Grok cannot open the stream"));
    }
    let codec = Codec(codec);
    if !unsafe { grk_decompress_read_header(codec.0, header) } {
        return Err(grok_failure("Grok cannot read the JPEG 2000 header"));
    }
    Ok(codec)
}

pub(crate) fn decoded_codestream(codestream: &[u8]) -> std::result::Result<Vec<i32>, String> {
    let mut stream: grk_stream_params = unsafe { std::mem::zeroed() };
    // grok only reads a decompression buffer
    stream.buf = codestream.as_ptr().cast_mut();
    stream.buf_len = codestream.len();
    let mut header: grk_header_info = unsafe { std::mem::zeroed() };
    let codec = open_stream(stream, &mut header)?;
    if !unsafe { grk_decompress(codec.0, ptr::null_mut()) } {
        return Err(grok_failure("Grok cannot decode the codestream"));
    }
    let image = codec_image(&codec)?;
    let [component] = image_components(image)? else {
        return Err(format!(
            "the codestream holds {} components",
            image.numcomps
        ));
    };
    if component.data.is_null() {
        return Err("Grok returned no samples".into());
    }
    let (columns, rows, stride) = (
        component.w as usize,
        component.h as usize,
        component.stride as usize,
    );
    let samples: Vec<i32> = match component.data_type {
        GRK_INT_32 => {
            let data =
                unsafe { std::slice::from_raw_parts(component.data.cast::<i32>(), stride * rows) };
            data.chunks(stride)
                .flat_map(|row| &row[..columns])
                .copied()
                .collect()
        }
        GRK_INT_16 => {
            let data =
                unsafe { std::slice::from_raw_parts(component.data.cast::<i16>(), stride * rows) };
            data.chunks(stride)
                .flat_map(|row| &row[..columns])
                .map(|&sample| i32::from(sample))
                .collect()
        }
        other => return Err(format!("Grok returned samples of data type {other}")),
    };
    Ok(samples)
}

fn codec_image(codec: &Codec) -> std::result::Result<&grk_image, String> {
    let image = unsafe { grk_decompress_get_image(codec.0) };
    // grok's image lasts until the codec is released
    unsafe { image.as_ref() }.ok_or_else(|| "Grok returned no image".to_string())
}

fn image_components(image: &grk_image) -> std::result::Result<&[grk_image_comp], String> {
    if image.comps.is_null() || image.numcomps == 0 {
        return Err("the image has no components".into());
    }
    Ok(unsafe { std::slice::from_raw_parts(image.comps, usize::from(image.numcomps)) })
}

fn unread_colour_space(colour_space: GRK_COLOR_SPACE) -> Option<&'static str> {
    match colour_space {
        _GRK_COLOR_SPACE_GRK_CLRSPC_SYCC => Some("sYCC"),
        _GRK_COLOR_SPACE_GRK_CLRSPC_EYCC => Some("eYCC"),
        _GRK_COLOR_SPACE_GRK_CLRSPC_CMYK => Some("CMYK"),
        _GRK_COLOR_SPACE_GRK_CLRSPC_DEFAULT_CIE | _GRK_COLOR_SPACE_GRK_CLRSPC_CUSTOM_CIE => {
            Some("CIE Lab")
        }
        _ => None,
    }
}

fn palette_colours(palette: &grk_palette_data) -> std::result::Result<Vec<[u16; 3]>, String> {
    let channels = usize::from(palette.num_channels);
    if channels == 0 || palette.channel_prec.is_null() || palette.channel_sign.is_null() {
        return Err("the palette has no channels".into());
    }
    let precisions = unsafe { std::slice::from_raw_parts(palette.channel_prec, channels) };
    let signs = unsafe { std::slice::from_raw_parts(palette.channel_sign, channels) };
    if !(3..=4).contains(&channels)
        || precisions.iter().any(|&bits| bits != 8)
        || signs.contains(&true)
    {
        return Err(format!(
            "a palette of {channels} channels of {precisions:?} bits is not read, only 3 or 4 unsigned 8 bit channels"
        ));
    }
    let entries = usize::from(palette.num_entries);
    let lut = unsafe { std::slice::from_raw_parts(palette.lut, entries * channels) };
    // tiff ColorMap entries, which Source::palette holds, run to 65535 and have no alpha
    Ok(lut
        .chunks_exact(channels)
        .map(|entry| [0, 1, 2].map(|channel| entry[channel] as u16 * 257))
        .collect())
}

struct Codestream {
    columns: usize,
    rows: usize,
    bands: usize,
    precision: u8,
    signed: bool,
    lossy: bool,
    tile_columns: usize,
    tile_rows: usize,
    resolution_levels: u8,
    geotiff: Option<Vec<u8>>,
    gml: Option<Vec<u8>>,
    palette: Option<Vec<[u16; 3]>>,
    codec: Codec,
}

fn read_codestream(path: &Path) -> std::result::Result<Codestream, String> {
    let mut header: grk_header_info = unsafe { std::mem::zeroed() };
    let codec = open_codec(path, &mut header)?;
    let image = codec_image(&codec)?;
    let components = image_components(image)?;
    if image.x0 != 0 || image.y0 != 0 {
        return Err(format!(
            "an image offset of {} by {} on the reference grid is not read",
            image.x0, image.y0
        ));
    }
    if let Some(name) = unread_colour_space(image.color_space) {
        return Err(format!("the {name} colour space is not read"));
    }
    if components.iter().any(|c| c.dx != 1 || c.dy != 1) {
        return Err("subsampled components are not read".into());
    }
    let first = &components[0];
    if components
        .iter()
        .any(|c| c.prec != first.prec || c.sgnd != first.sgnd)
    {
        return Err("components of different precision or sign are not read".into());
    }
    let meta = unsafe { image.meta.as_ref() };
    let palette = meta
        .and_then(|meta| unsafe { meta.color.palette.as_ref() })
        .map(palette_colours)
        .transpose()?;
    let geotiff = meta
        .filter(|meta| !meta.geotiff_buf.is_null() && meta.geotiff_len > 0)
        .map(|meta| {
            unsafe { std::slice::from_raw_parts(meta.geotiff_buf, meta.geotiff_len) }.to_vec()
        });
    // gdal's GMLJP2 reader takes the xml of the association box labelled gml.root-instance
    let gml = header.asocs[..header.num_asocs as usize]
        .iter()
        .find(|asoc| {
            !asoc.label.is_null()
                && unsafe { CStr::from_ptr(asoc.label) }.to_bytes() == b"gml.root-instance"
        })
        .filter(|asoc| !asoc.xml.is_null() && asoc.xml_len > 0)
        .map(|asoc| {
            unsafe { std::slice::from_raw_parts(asoc.xml, asoc.xml_len as usize) }.to_vec()
        });
    Ok(Codestream {
        columns: (image.x1 - image.x0) as usize,
        rows: (image.y1 - image.y0) as usize,
        bands: components.len(),
        precision: first.prec,
        signed: first.sgnd,
        lossy: header.irreversible,
        tile_columns: header.t_width as usize,
        tile_rows: header.t_height as usize,
        resolution_levels: header.numresolutions,
        geotiff,
        gml,
        palette,
        codec,
    })
}

trait SwathSample: Sample + Default {
    const PRECISION: u8;
    const SIGNED: bool;
}

impl SwathSample for u8 {
    const PRECISION: u8 = 8;
    const SIGNED: bool = false;
}

impl SwathSample for u16 {
    const PRECISION: u8 = 16;
    const SIGNED: bool = false;
}

impl SwathSample for i16 {
    const PRECISION: u8 = 16;
    const SIGNED: bool = true;
}

#[derive(Clone, PartialEq)]
struct PixelWindow {
    columns: Range<usize>,
    rows: Range<usize>,
}

impl PixelWindow {
    fn contains(&self, other: &PixelWindow) -> bool {
        self.columns.start <= other.columns.start
            && other.columns.end <= self.columns.end
            && self.rows.start <= other.rows.start
            && other.rows.end <= self.rows.end
    }

    fn swath(&self) -> grk_wait_swath {
        let mut swath: grk_wait_swath = unsafe { std::mem::zeroed() };
        swath.x0 = self.columns.start as u32;
        swath.y0 = self.rows.start as u32;
        swath.x1 = self.columns.end as u32;
        swath.y1 = self.rows.end as u32;
        swath
    }
}

fn copy_swath(codec: &Codec, swath: &grk_wait_swath, buffer: &mut grk_swath_buffer) {
    // grok keys a scheduled copy by the swath's first tile, so a second schedule before the wait replaces the first
    unsafe {
        grk_decompress_schedule_swath_copy(codec.0, swath, buffer);
        grk_decompress_wait_swath_copy(codec.0);
    }
}

#[derive(Clone, Copy)]
struct TileLayout {
    columns: usize,
    rows: usize,
    tile_columns: usize,
    tile_rows: usize,
}

impl TileLayout {
    fn single_tile(&self) -> bool {
        self.tile_columns == self.columns && self.tile_rows == self.rows
    }
}

struct Decode {
    window: PixelWindow,
    first_resident_row: usize,
    waited_through_row: usize,
}

#[derive(Default)]
struct LevelDecoder {
    codec: Option<Codec>,
    advised: Option<PixelWindow>,
    decode: Option<Decode>,
    cached: bool,
}

impl LevelDecoder {
    // jp2grok rebuilds a codec whose wait failed
    fn forget_failed_read(&mut self) {
        *self = LevelDecoder {
            advised: self.advised.take(),
            ..LevelDecoder::default()
        };
    }

    fn retarget(&mut self, path: &Path) -> std::result::Result<(), String> {
        let decode = self
            .decode
            .take()
            .expect("a cached decode ran on the codec");
        self.cached = false;
        let codec = self.codec.as_ref().expect("a decode runs on a codec");
        // grok has no cancel, a null swath wait decodes the rest of the window
        let joined = decode.waited_through_row >= decode.window.rows.end
            && unsafe { grk_decompress_wait(codec.0, ptr::null_mut()) };
        if !joined {
            let mut header: grk_header_info = unsafe { std::mem::zeroed() };
            self.codec = Some(open_codec(path, &mut header)?);
        }
        Ok(())
    }

    // a wait releases the tile rows above the one containing swath.y0, and the decoded rows above swath.y0 of a single tile
    fn wait_for_swath(
        &mut self,
        swath: &mut grk_wait_swath,
        tile_height: usize,
        single_tile: bool,
    ) -> std::result::Result<(), String> {
        let codec = self.codec.as_ref().expect("a decode runs on a codec");
        if !unsafe { grk_decompress_wait(codec.0, swath) } {
            return Err(grok_failure(&format!(
                "Grok cannot decode rows {} to {}",
                swath.y0, swath.y1
            )));
        }
        let decode = self.decode.as_mut().expect("a wait follows a decode");
        let resident_top = match single_tile {
            true => swath.y0 as usize,
            false => swath.y0 as usize / tile_height * tile_height,
        };
        decode.first_resident_row = decode.first_resident_row.max(resident_top);
        decode.waited_through_row = decode.waited_through_row.max(swath.y1 as usize);
        Ok(())
    }

    fn read(
        &mut self,
        path: &Path,
        layout: TileLayout,
        reduce: u8,
        window: &PixelWindow,
        mut copy_tiles: impl FnMut(&Codec, &grk_wait_swath),
    ) -> std::result::Result<(), String> {
        let single_tile = layout.single_tile();
        let tile_height = layout.tile_rows.div_ceil(1 << reduce);
        if self.codec.is_none() {
            let mut header: grk_header_info = unsafe { std::mem::zeroed() };
            self.codec = Some(open_codec(path, &mut header)?);
        }
        if self.cached {
            let decode = self
                .decode
                .as_ref()
                .expect("a cached decode ran on the codec");
            let reusable =
                decode.window.contains(window) && window.rows.start >= decode.first_resident_row;
            if !reusable {
                self.retarget(path)?;
            }
        }
        if self.cached {
            let mut swath = window.swath();
            self.wait_for_swath(&mut swath, tile_height, single_tile)?;
            let codec = self.codec.as_ref().expect("a decode runs on a codec");
            copy_tiles(codec, &swath);
            return Ok(());
        }
        if self.decode.is_some() {
            self.retarget(path)?;
        }
        let level = PixelWindow {
            columns: 0..layout.columns.div_ceil(1 << reduce),
            rows: 0..layout.rows.div_ceil(1 << reduce),
        };
        // jp2grok compares the advised window with the full resolution image, so only level 0 decodes without a window
        let full_decompress = reduce == 0 && self.advised.as_ref() == Some(&level);
        let single_tile_strip = single_tile && window.columns == level.columns;
        let mut parameters: grk_decompress_parameters = unsafe { std::mem::zeroed() };
        parameters.asynchronous = true;
        parameters.simulate_synchronous = true;
        parameters.core.tile_cache_strategy = GRK_TILE_CACHE_NONE;
        // grok keeps a single tile's pixels in the composite image
        parameters.core.skip_allocate_composite = !single_tile;
        parameters.core.reduce = reduce;
        let decoded = match (full_decompress, &self.advised) {
            (true, _) => level,
            (false, None) if single_tile_strip => level,
            (false, None) => window.clone(),
            (false, Some(advised)) => advised.clone(),
        };
        if !full_decompress {
            parameters.dw_reduced = true;
            parameters.dw_x0 = decoded.columns.start as f64;
            parameters.dw_x1 = decoded.columns.end as f64;
            parameters.dw_y0 = decoded.rows.start as f64;
            parameters.dw_y1 = decoded.rows.end as f64;
        }
        let codec = self.codec.as_ref().expect("a decode runs on a codec");
        let started = unsafe {
            grk_decompress_update(&mut parameters, codec.0)
                && grk_decompress(codec.0, ptr::null_mut())
        };
        if !started {
            return Err(grok_failure(&format!(
                "Grok cannot decode columns {:?} and rows {:?} of resolution level {reduce}",
                decoded.columns, decoded.rows
            )));
        }
        self.decode = Some(Decode {
            window: decoded,
            first_resident_row: 0,
            waited_through_row: 0,
        });
        let swath_rows = match single_tile {
            true => window.rows.len(),
            // grok's scheduler holds back new tiles until earlier tile rows are released, so a multi-tile window is waited on row by row
            false => tile_height,
        };
        for top in window.rows.clone().step_by(swath_rows) {
            let mut swath = PixelWindow {
                columns: window.columns.clone(),
                rows: top..(top + swath_rows).min(window.rows.end),
            }
            .swath();
            self.wait_for_swath(&mut swath, tile_height, single_tile)?;
            let codec = self.codec.as_ref().expect("a decode runs on a codec");
            copy_tiles(codec, &swath);
        }
        self.cached = true;
        Ok(())
    }
}

fn sample_format(precision: u8, signed: bool) -> std::result::Result<SampleFormat, String> {
    // gdal's JP2OpenJPEG driver reads up to 8 bits as Byte, and up to 16 as Int16 or UInt16
    match (precision, signed) {
        (1..=8, false) => Ok(SampleFormat::U8),
        (9..=16, false) => Ok(SampleFormat::U16),
        (9..=16, true) => Ok(SampleFormat::I16),
        _ => Err(format!(
            "{} {precision} bit samples are not read",
            if signed { "signed" } else { "unsigned" }
        )),
    }
}

fn overview_levels(columns: usize, rows: usize, resolution_levels: u8) -> Vec<Jp2Level> {
    let mut levels = Vec::new();
    let (mut columns, mut rows) = (columns, rows);
    // gdal's JP2OpenJPEG driver stops at the first level 128 pixels or less on both sides
    while levels.len() + 1 < usize::from(resolution_levels) && (columns > 128 || rows > 128) {
        columns = columns.div_ceil(2);
        rows = rows.div_ceil(2);
        levels.push(Jp2Level { columns, rows });
    }
    levels
}

struct Georeferencing {
    crs: Crs,
    grid: SquarePixelGrid,
}

fn geojp2_georeferencing(geotiff: &[u8]) -> std::result::Result<Georeferencing, String> {
    let in_box = |message: String| format!("the GeoJP2 box: {message}");
    let reader = CogReader::open(geotiff).map_err(|e| in_box(e.to_string()))?;
    let meta = reader.meta().map_err(|e| in_box(e.to_string()))?;
    Ok(Georeferencing {
        crs: Crs::from_geo_keys(&meta.geo_keys).map_err(|e| in_box(e.to_string()))?,
        grid: square_pixel_grid([
            meta.origin_x,
            meta.pixel_width,
            0.0,
            meta.origin_y,
            0.0,
            -meta.pixel_height,
        ])
        .map_err(in_box)?,
    })
}

fn descendant<'a>(node: &'a Element, name: &str) -> Option<&'a Element> {
    node.children
        .iter()
        .find_map(|child| match child.name == name {
            true => Some(child),
            false => descendant(child, name),
        })
}

fn gml_numbers(node: &Element) -> std::result::Result<Vec<f64>, String> {
    node.text
        .split([' ', ','])
        .filter(|part| !part.is_empty())
        .map(|part| number(part, &node.name))
        .collect()
}

fn gml_crs(srs_name: &str) -> std::result::Result<(Crs, bool), String> {
    let lowercase = srs_name.to_ascii_lowercase();
    if lowercase.starts_with("epsg:") {
        return Ok((Crs::parse(srs_name).map_err(|e| e.to_string())?, false));
    }
    let is_urn = lowercase.starts_with("urn:") && lowercase.contains(":def:");
    let is_url = lowercase.starts_with("http://www.opengis.net/def/crs/");
    if !(is_urn || is_url) {
        return Err(format!("srsName {srs_name:?} is not read, only EPSG codes"));
    }
    if lowercase.ends_with("crs84") {
        return Ok((Crs::wgs84(), false));
    }
    if !lowercase.contains("epsg") {
        return Err(format!("srsName {srs_name:?} is not read, only EPSG codes"));
    }
    let code = srs_name.rsplit([':', '/']).next().unwrap_or(srs_name);
    let crs = Crs::parse(&format!("EPSG:{code}")).map_err(|e| e.to_string())?;
    // gdal reads a URN or URL crs in its EPSG axis order
    let northing_first = crs.lists_northing_first().map_err(|e| e.to_string())?;
    Ok((crs, northing_first))
}

fn axis_names_put_east_first(grid: &Element) -> bool {
    let names: Vec<String> = grid
        .children_named("axisName")
        .map(|axis| axis.text.trim().to_ascii_uppercase())
        .collect();
    match names.as_slice() {
        [first, second, ..] => {
            (first.starts_with("EAST") || first.starts_with("LONG"))
                && (second.starts_with("NORTH") || second.starts_with("LAT"))
        }
        _ => false,
    }
}

fn gml_georeferencing(xml: &[u8]) -> std::result::Result<Georeferencing, String> {
    let in_box = |message: &str| format!("the GMLJP2 box: {message}");
    // gdal trims the nul bytes some writers end a GMLJP2 box with
    let text = std::str::from_utf8(xml)
        .map_err(|_| in_box("the xml is not UTF-8"))?
        .trim_end_matches('\0');
    let document = parse_xml(text).map_err(|e| in_box(&e))?;
    let grid = descendant(&document, "RectifiedGrid").ok_or_else(|| in_box("no RectifiedGrid"))?;
    let point = grid
        .child("origin")
        .and_then(|origin| origin.child("Point"))
        .ok_or_else(|| in_box("the RectifiedGrid has no origin Point"))?;
    let origin = point
        .child("pos")
        .or_else(|| point.child("coordinates"))
        .ok_or_else(|| in_box("the origin Point has no pos"))
        .and_then(|pos| gml_numbers(pos).map_err(|e| in_box(&e)))?;
    let offsets = grid
        .children_named("offsetVector")
        .take(2)
        .map(gml_numbers)
        .collect::<std::result::Result<Vec<_>, String>>()
        .map_err(|e| in_box(&e))?;
    let ([x, y, ..], [first, second]) = (origin.as_slice(), offsets.as_slice()) else {
        return Err(in_box(
            "the RectifiedGrid has no two coordinate origin and two offsetVectors",
        ));
    };
    let ([first_x, first_y, ..], [second_x, second_y, ..]) = (first.as_slice(), second.as_slice())
    else {
        return Err(in_box("an offsetVector has fewer than two numbers"));
    };
    let srs_name = point
        .attribute("srsName")
        .or_else(|| {
            document
                .child("FeatureCollection")
                .and_then(|collection| collection.child("boundedBy"))
                .and_then(|bounded| bounded.child("Envelope"))
                .and_then(|envelope| envelope.attribute("srsName"))
        })
        .or_else(|| grid.attribute("srsName"))
        .ok_or_else(|| in_box("no srsName"))?;
    let (crs, northing_first) = gml_crs(srs_name).map_err(|e| in_box(&e))?;
    // gml origins are the centre of the top left pixel
    let mut geotransform = [
        x - first_x * 0.5 - second_x * 0.5,
        *first_x,
        *second_x,
        y - first_y * 0.5 - second_y * 0.5,
        *first_y,
        *second_y,
    ];
    if northing_first && !axis_names_put_east_first(grid) {
        geotransform.swap(0, 3);
        geotransform.swap(1, 4);
        geotransform.swap(2, 5);
    }
    Ok(Georeferencing {
        crs,
        grid: square_pixel_grid(geotransform).map_err(|e| in_box(&e))?,
    })
}

fn internal_georeferencing(codestream: &Codestream) -> std::result::Result<Georeferencing, String> {
    // gdal's JP2 drivers take the GeoJP2 box before the GMLJP2 box
    match (&codestream.geotiff, &codestream.gml) {
        (Some(geotiff), _) => geojp2_georeferencing(geotiff),
        (None, Some(gml)) => gml_georeferencing(gml),
        (None, None) => Err(
            "there is no GeoJP2 or GMLJP2 box, and no SRS and GeoTransform in an .aux.xml".into(),
        ),
    }
}

fn read_dataset(path: &Path) -> std::result::Result<(Jp2Dataset, Codec), String> {
    let codestream = read_codestream(path)?;
    let format = sample_format(codestream.precision, codestream.signed)?;
    let pam = read_pam(path, codestream.bands, format)?;
    // gdal's PAM georeferencing in the .aux.xml comes before the file's own
    let pam_grid = pam
        .geotransform
        .map(square_pixel_grid)
        .transpose()
        .map_err(|e| format!("the .aux.xml: {e}"))?;
    let (crs, grid) = match (pam.crs, pam_grid) {
        (Some(crs), Some(grid)) => (crs, grid),
        (crs, grid) => {
            let internal = internal_georeferencing(&codestream)?;
            (crs.unwrap_or(internal.crs), grid.unwrap_or(internal.grid))
        }
    };
    // gdal reads no lower resolutions of a paletted file
    let overviews = match codestream.palette {
        Some(_) => Vec::new(),
        None => overview_levels(
            codestream.columns,
            codestream.rows,
            codestream.resolution_levels,
        ),
    };
    let dataset = Jp2Dataset {
        columns: codestream.columns,
        rows: codestream.rows,
        format,
        bits: codestream.precision,
        nodata: pam
            .nodata
            .into_iter()
            .map(|nodata| nodata.and_then(Nodata::f64))
            .collect(),
        crs,
        origin_x: grid.origin_x,
        origin_y: grid.origin_y,
        pixel_size: grid.pixel_size,
        lossy: codestream.lossy,
        tile_columns: codestream.tile_columns,
        tile_rows: codestream.tile_rows,
        resolution_levels: codestream.resolution_levels,
        overviews,
        palette: codestream.palette,
    };
    Ok((dataset, codestream.codec))
}

impl Jp2Dataset {
    pub fn read(path: &Path) -> Result<Jp2Dataset> {
        read_dataset(path)
            .map(|(dataset, _codec)| dataset)
            .map_err(|message| Error::Source(format!("{}: {message}", path.display())))
    }

    pub fn bands(&self) -> usize {
        self.nodata.len()
    }

    fn layout(&self) -> TileLayout {
        TileLayout {
            columns: self.columns,
            rows: self.rows,
            tile_columns: self.tile_columns,
            tile_rows: self.tile_rows,
        }
    }

    fn levels(&self) -> impl Iterator<Item = Jp2Level> + '_ {
        let base = Jp2Level {
            columns: self.columns,
            rows: self.rows,
        };
        std::iter::once(base).chain(self.overviews.iter().copied())
    }
}

struct LevelGrid {
    reduce: u8,
    level: Jp2Level,
    pixel_width: f64,
    pixel_height: f64,
}

fn level_for(dataset: &Jp2Dataset, resolution: f64) -> LevelGrid {
    let grids = dataset
        .levels()
        .enumerate()
        .map(|(reduce, level)| LevelGrid {
            reduce: reduce as u8,
            level,
            // gdal sizes an overview's pixels by the ratio of the image's size to the overview's
            pixel_width: dataset.pixel_size * dataset.columns as f64 / level.columns as f64,
            pixel_height: dataset.pixel_size * dataset.rows as f64 / level.rows as f64,
        });
    // the coarsest level as fine as the pull, as CogReader::select_level picks
    grids
        .filter(|grid| grid.reduce == 0 || grid.pixel_width <= resolution * (1.0 + 1e-9))
        .last()
        .expect("level 0 passes the filter")
}

struct Jp2File {
    path: PathBuf,
    dataset: Jp2Dataset,
    dtypes: Vec<Dtype>,
    decoders: Vec<Mutex<LevelDecoder>>,
}

fn level_sampling(dataset: &Jp2Dataset, grid: &LevelGrid, req: &WindowReq) -> LevelSampling {
    LevelSampling::new(
        req,
        (dataset.origin_x, dataset.origin_y),
        (grid.pixel_width, grid.pixel_height),
        (grid.level.columns, grid.level.rows),
    )
}

fn read_window(sampling: &LevelSampling) -> PixelWindow {
    PixelWindow {
        columns: sampling.columns.read_start
            ..sampling.columns.read_start + sampling.columns.read_len,
        rows: sampling.rows.read_start..sampling.rows.read_start + sampling.rows.read_len,
    }
}

fn window_is_output(sampling: &LevelSampling) -> bool {
    [&sampling.columns, &sampling.rows].iter().all(|axis| {
        axis.level_pixels.len() == axis.read_len
            && axis
                .level_pixels
                .iter()
                .enumerate()
                .all(|(index, pixels)| pixels.as_slice() == [(index, 1)])
    })
}

fn copy_window_swath<T: SwathSample>(
    codec: &Codec,
    swath: &grk_wait_swath,
    window: &PixelWindow,
    bands: &mut [Vec<T>],
) {
    let sample_bytes = size_of::<T>();
    let width = window.columns.len();
    let plane = width * window.rows.len();
    for (band, samples) in bands.iter_mut().enumerate() {
        let mut component = band as i32 + 1;
        let mut buffer = grk_swath_buffer {
            data: samples.as_mut_ptr().cast(),
            prec: T::PRECISION,
            sgnd: T::SIGNED,
            numcomps: 1,
            pixel_space: sample_bytes as i64,
            line_space: (width * sample_bytes) as i64,
            band_space: (plane * sample_bytes) as i64,
            band_map: &mut component,
            promote_alpha: -1,
            x0: window.columns.start as u32,
            y0: window.rows.start as u32,
            x1: window.columns.end as u32,
            y1: window.rows.end as u32,
        };
        copy_swath(codec, swath, &mut buffer);
    }
}

fn read_typed_batch<T: SwathSample>(
    file: &Jp2File,
    reqs: &[WindowReq],
    value_kinds: &BandKinds,
    send: &mut impl FnMut(usize, Result<Chunk>),
) {
    let dataset = &file.dataset;
    let grid = level_for(dataset, reqs[0].resolution);
    let samplings: Vec<LevelSampling> = reqs
        .iter()
        .map(|req| level_sampling(dataset, &grid, req))
        .collect();
    let chunk = |index: usize, window: &PixelWindow, samples: Vec<Vec<T>>| {
        let sampling = &samplings[index];
        let window_is_output = window_is_output(sampling);
        let bands = samples
            .into_iter()
            .zip(&dataset.nodata)
            .enumerate()
            .map(|(band, (samples, nodata))| {
                let (width, height) = (window.columns.len(), window.rows.len());
                let nodata = nodata.map(T::saturate);
                match window_is_output {
                    true => Ok(T::build(
                        width,
                        height,
                        reqs[index].resolution,
                        samples,
                        nodata,
                    )),
                    false => sampling.output_band(
                        &T::build(width, height, grid.pixel_width, samples, nodata),
                        value_kinds.band(band),
                    ),
                }
            })
            .collect::<Result<_>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: reqs[index].bbox,
            resolution: reqs[index].resolution,
            crs: dataset.crs.clone(),
        }))
    };
    let mut indices = Vec::new();
    let mut parts = Vec::new();
    for (index, sampling) in samplings.iter().enumerate() {
        let window = read_window(sampling);
        if window.columns.is_empty() || window.rows.is_empty() {
            send(
                index,
                chunk(index, &window, vec![Vec::new(); dataset.bands()]),
            );
            continue;
        }
        indices.push(index);
        parts.push(window);
    }
    if parts.is_empty() {
        return;
    }
    let window = PixelWindow {
        columns: parts.iter().map(|p| p.columns.start).min().unwrap_or(0)
            ..parts.iter().map(|p| p.columns.end).max().unwrap_or(0),
        rows: parts.iter().map(|p| p.rows.start).min().unwrap_or(0)
            ..parts.iter().map(|p| p.rows.end).max().unwrap_or(0),
    };
    let width = window.columns.len();
    let plane = width * window.rows.len();
    let mut window_bands: Vec<Vec<T>> = vec![vec![T::default(); plane]; dataset.bands()];
    let mut sent = vec![false; reqs.len()];
    let mut unfinished: Vec<bool> = vec![true; parts.len()];
    let copy_tiles = |codec: &Codec, swath: &grk_wait_swath| {
        copy_window_swath(codec, swath, &window, &mut window_bands);
        let mut finishing: Vec<usize> = (0..parts.len())
            .filter(|&index| unfinished[index] && parts[index].rows.end <= swath.y1 as usize)
            .collect();
        // the part covering the whole window takes its buffer, so it finishes after the parts copied out of it
        finishing.sort_by_key(|&index| parts[index] == window);
        for position in finishing {
            let part = &parts[position];
            unfinished[position] = false;
            let samples = match *part == window {
                true => std::mem::take(&mut window_bands),
                false => window_bands
                    .par_iter()
                    .map(|samples| {
                        let column = part.columns.start - window.columns.start;
                        let mut part_samples =
                            Vec::with_capacity(part.columns.len() * part.rows.len());
                        for row in part.rows.clone() {
                            let from = (row - window.rows.start) * width + column;
                            part_samples
                                .extend_from_slice(&samples[from..from + part.columns.len()]);
                        }
                        part_samples
                    })
                    .collect(),
            };
            let index = indices[position];
            sent[index] = true;
            send(index, chunk(index, part, samples));
        }
    };
    let mut decoder = file.decoders[usize::from(grid.reduce)].lock().unwrap();
    let read = decoder.read(
        &file.path,
        dataset.layout(),
        grid.reduce,
        &window,
        copy_tiles,
    );
    let Err(message) = read else {
        return;
    };
    decoder.forget_failed_read();
    let error = format!("{}: {message}", file.path.display());
    for index in indices.into_iter().filter(|index| !sent[*index]) {
        send(index, Err(Error::Source(error.clone())));
    }
}

fn read_batch(
    file: &Jp2File,
    reqs: &[WindowReq],
    value_kinds: &BandKinds,
    mut send: impl FnMut(usize, Result<Chunk>),
) {
    match file.dataset.format {
        SampleFormat::U8 => read_typed_batch::<u8>(file, reqs, value_kinds, &mut send),
        SampleFormat::U16 => read_typed_batch::<u16>(file, reqs, value_kinds, &mut send),
        SampleFormat::I16 => read_typed_batch::<i16>(file, reqs, value_kinds, &mut send),
        other => unreachable!("sample_format reads no {other:?} samples"),
    }
}

fn level_decoders(codec: Codec, overviews: usize) -> Vec<Mutex<LevelDecoder>> {
    // jp2grok decodes full resolution reads on the codec that read the header
    std::iter::once(LevelDecoder {
        codec: Some(codec),
        ..LevelDecoder::default()
    })
    .chain((0..overviews).map(|_| LevelDecoder::default()))
    .map(Mutex::new)
    .collect()
}

pub(crate) struct Jp2Tile {
    path: PathBuf,
    layout: TileLayout,
    format: SampleFormat,
    bands: usize,
    levels: Vec<Jp2Level>,
    decoders: Vec<Mutex<LevelDecoder>>,
}

impl Jp2Tile {
    pub(crate) fn open(path: &Path) -> Result<Jp2Tile> {
        let in_file = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let codestream = read_codestream(path).map_err(in_file)?;
        if codestream.palette.is_some() {
            return Err(in_file(
                "has a palette, and a scene tile reads no palette".to_string(),
            ));
        }
        let format = sample_format(codestream.precision, codestream.signed).map_err(in_file)?;
        let base = Jp2Level {
            columns: codestream.columns,
            rows: codestream.rows,
        };
        let levels: Vec<Jp2Level> = std::iter::once(base)
            .chain(overview_levels(
                codestream.columns,
                codestream.rows,
                codestream.resolution_levels,
            ))
            .collect();
        let decoders = level_decoders(codestream.codec, levels.len() - 1);
        Ok(Jp2Tile {
            path: path.to_path_buf(),
            layout: TileLayout {
                columns: codestream.columns,
                rows: codestream.rows,
                tile_columns: codestream.tile_columns,
                tile_rows: codestream.tile_rows,
            },
            format,
            bands: codestream.bands,
            levels,
            decoders,
        })
    }

    pub(crate) fn format(&self) -> SampleFormat {
        self.format
    }

    pub(crate) fn bands(&self) -> usize {
        self.bands
    }

    pub(crate) fn levels(&self) -> &[Jp2Level] {
        &self.levels
    }

    pub(crate) fn read_window(
        &self,
        level: usize,
        (first_column, first_row): (usize, usize),
        (columns, rows): (usize, usize),
        nodata: Option<f64>,
    ) -> Result<Vec<TypedBand>> {
        let window = PixelWindow {
            columns: first_column..first_column + columns,
            rows: first_row..first_row + rows,
        };
        match self.format {
            SampleFormat::U8 => self.typed_window::<u8>(level, &window, nodata),
            SampleFormat::U16 => self.typed_window::<u16>(level, &window, nodata),
            SampleFormat::I16 => self.typed_window::<i16>(level, &window, nodata),
            other => unreachable!("sample_format reads no {other:?} samples"),
        }
    }

    fn typed_window<T: SwathSample>(
        &self,
        level: usize,
        window: &PixelWindow,
        nodata: Option<f64>,
    ) -> Result<Vec<TypedBand>> {
        let (columns, rows) = (window.columns.len(), window.rows.len());
        let mut bands: Vec<Vec<T>> = vec![vec![T::default(); columns * rows]; self.bands];
        let mut decoder = self.decoders[level].lock().unwrap();
        let read = decoder.read(
            &self.path,
            self.layout,
            level as u8,
            window,
            |codec, swath| copy_window_swath(codec, swath, window, &mut bands),
        );
        if let Err(message) = read {
            decoder.forget_failed_read();
            return Err(Error::Source(format!("{}: {message}", self.path.display())));
        }
        let nodata = nodata.map(T::saturate);
        Ok(bands
            .into_iter()
            .map(|samples| T::build(columns, rows, 1.0, samples, nodata))
            .collect())
    }
}

fn tile_chunks(dataset: &Jp2Dataset) -> bool {
    // jp2grok reads a single tile in strips of 1024 rows, which a square chunk cannot match
    dataset.tile_columns == dataset.tile_rows && !dataset.layout().single_tile()
}

pub struct Jp2Src {
    file: Arc<Jp2File>,
    value_kinds: BandKinds,
    identity: String,
}

impl Jp2Src {
    pub fn open(path: &Path, value_kinds: impl Into<BandKinds>) -> Result<Jp2Src> {
        let (dataset, codec) = read_dataset(path)
            .map_err(|message| Error::Source(format!("{}: {message}", path.display())))?;
        let value_kinds = value_kinds.into();
        if !value_kinds.fits(dataset.bands()) {
            return Err(Error::Source(format!(
                "{value_kinds:?} does not fit a JPEG 2000 file of {} bands",
                dataset.bands()
            )));
        }
        let dtypes = dataset
            .nodata
            .iter()
            .map(|nodata| Dtype::from_format(dataset.format, *nodata))
            .collect::<Result<Vec<Dtype>>>()?;
        let identity = format!(
            "Jp2Src {} {} aux {} value_kinds={value_kinds:?}",
            path.display(),
            file_stamp(path),
            file_stamp(&sidecar_path(path, ".aux.xml"))
        );
        let decoders = level_decoders(codec, dataset.overviews.len());
        Ok(Jp2Src {
            file: Arc::new(Jp2File {
                path: path.to_path_buf(),
                dataset,
                dtypes,
                decoders,
            }),
            value_kinds,
            identity,
        })
    }
}

impl Source for Jp2Src {
    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn constraint(&self) -> Constraint {
        let dataset = &self.file.dataset;
        let pattern = |chunk_px| {
            CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(BandDtypes::from_bands(self.file.dtypes.clone())),
                bands: SetField::one(dataset.bands() as u16),
                crs: SetField::one(dataset.crs.clone()),
                resolution: ResRange::at_least(dataset.pixel_size),
                chunk_px,
                value_kinds: SetField::one(self.value_kinds.clone()),
                masked: SetField::one(false),
            })
        };
        if !tile_chunks(dataset) {
            return Constraint::Produces(CapsSet::one(pattern(SetField::Any)));
        }
        // chunks smaller than the file's tiles decode the same tile again for every chunk inside it
        Constraint::Produces(CapsSet {
            alternatives: vec![
                pattern(SetField::one(dataset.tile_columns as u32)),
                pattern(SetField::Any),
            ],
        })
    }

    fn grid(&self) -> GridSpec {
        let dataset = &self.file.dataset;
        let (chunk_px, chunk_px_halving_levels) = match tile_chunks(dataset) {
            // jp2grok's overview datasets use blocks of the tile size divided by 2 to the level, rounded up
            true => (dataset.tile_columns as u32, dataset.overviews.len() as u8),
            false => (256, 0),
        };
        GridSpec {
            origin_x: dataset.origin_x,
            origin_y: dataset.origin_y,
            base_resolution: dataset.pixel_size,
            chunk_px,
            chunk_px_halving_levels,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        let dataset = &self.file.dataset;
        Some(Bbox::new(
            dataset.origin_x,
            dataset.origin_y - dataset.rows as f64 * dataset.pixel_size,
            dataset.origin_x + dataset.columns as f64 * dataset.pixel_size,
            dataset.origin_y,
        ))
    }

    fn palette(&self) -> Option<Vec<[u16; 3]>> {
        self.file.dataset.palette.clone()
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let file = Arc::clone(&self.file);
        let req = *req;
        let value_kinds = self.value_kinds.clone();
        Box::pin(async move {
            crate::engine::offload(move || {
                let mut chunk = None;
                read_batch(&file, &[req], &value_kinds, |_, read| chunk = Some(read));
                chunk.expect("a batch read sends every chunk")
            })
            .await
        })
    }

    fn batch_reader(&self) -> Option<&dyn BatchSource> {
        Some(self)
    }
}

impl BatchSource for Jp2Src {
    fn read_batch(&self, reqs: Vec<WindowReq>) -> BoxStream<'static, (usize, Result<Chunk>)> {
        let file = Arc::clone(&self.file);
        let value_kinds = self.value_kinds.clone();
        let (sender, receiver) = futures::channel::mpsc::unbounded();
        let reading = crate::engine::offload(move || {
            // a dropped pull stops listening, and the read runs on to the end of its window
            read_batch(&file, &reqs, &value_kinds, |index, chunk| {
                let _ = sender.unbounded_send((index, chunk));
            });
        });
        let finished = futures::stream::once(reading).filter_map(|()| futures::future::ready(None));
        Box::pin(futures::stream::select(receiver, finished))
    }

    fn advise_read(&self, window: Option<&WindowReq>) {
        let dataset = &self.file.dataset;
        let Some(req) = window else {
            for decoder in &self.file.decoders {
                decoder.lock().unwrap().advised = None;
            }
            return;
        };
        let grid = level_for(dataset, req.resolution);
        let advised = read_window(&level_sampling(dataset, &grid, req));
        let mut decoder = self.file.decoders[usize::from(grid.reduce)].lock().unwrap();
        decoder.advised = Some(advised);
        decoder.cached = false;
    }
}
