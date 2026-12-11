use std::ffi::{CStr, c_char, c_void};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, Once};

use futures::future::BoxFuture;
use grokj2k_sys::{
    _GRK_COLOR_SPACE_GRK_CLRSPC_CMYK, _GRK_COLOR_SPACE_GRK_CLRSPC_CUSTOM_CIE,
    _GRK_COLOR_SPACE_GRK_CLRSPC_DEFAULT_CIE, _GRK_COLOR_SPACE_GRK_CLRSPC_EYCC,
    _GRK_COLOR_SPACE_GRK_CLRSPC_SYCC, GRK_COLOR_SPACE, GRK_TILE_CACHE_NONE, grk_decompress,
    grk_decompress_get_image, grk_decompress_init, grk_decompress_parameters,
    grk_decompress_read_header, grk_decompress_schedule_swath_copy, grk_decompress_update,
    grk_decompress_wait, grk_decompress_wait_swath_copy, grk_header_info, grk_image,
    grk_image_comp, grk_initialize, grk_msg_handlers, grk_object, grk_object_unref,
    grk_palette_data, grk_set_msg_handlers, grk_stream_params, grk_swath_buffer, grk_wait_swath,
};
use terrano_core::{CogReader, SampleFormat, TypedBand};

use crate::bands::{RasterBands, Sample};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::cog::LevelSampling;
use crate::elements::file_stamp;
use crate::elements::vrt::{SquarePixelGrid, geotransform_numbers, number, square_pixel_grid};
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

fn initialize_grok() {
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

fn grok_failure(what: &str) -> String {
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

fn open_codec(path: &Path, header: &mut grk_header_info) -> std::result::Result<Codec, String> {
    initialize_grok();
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
    let mut parameters: grk_decompress_parameters = unsafe { std::mem::zeroed() };
    let codec = unsafe { grk_decompress_init(&mut stream, &mut parameters) };
    if codec.is_null() {
        return Err(grok_failure("Grok cannot open the file"));
    }
    let codec = Codec(codec);
    if !unsafe { grk_decompress_read_header(codec.0, header) } {
        return Err(grok_failure("Grok cannot read the JPEG 2000 header"));
    }
    Ok(codec)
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

struct GrokWindow {
    reduce: u8,
    columns: Range<usize>,
    rows: Range<usize>,
}

fn decode_window<T: SwathSample>(
    codec: &Codec,
    dataset: &Jp2Dataset,
    window: &GrokWindow,
) -> std::result::Result<Vec<T>, String> {
    let GrokWindow {
        reduce,
        columns,
        rows,
    } = window;
    let failure = || {
        grok_failure(&format!(
            "Grok cannot decode columns {columns:?} and rows {rows:?} of resolution level {reduce}"
        ))
    };
    let mut parameters: grk_decompress_parameters = unsafe { std::mem::zeroed() };
    parameters.asynchronous = true;
    parameters.simulate_synchronous = true;
    parameters.core.tile_cache_strategy = GRK_TILE_CACHE_NONE;
    // grok keeps a single tile's pixels in the composite image
    parameters.core.skip_allocate_composite = !dataset.single_tile();
    parameters.core.reduce = *reduce;
    parameters.dw_reduced = true;
    parameters.dw_x0 = columns.start as f64;
    parameters.dw_x1 = columns.end as f64;
    parameters.dw_y0 = rows.start as f64;
    parameters.dw_y1 = rows.end as f64;
    if !unsafe { grk_decompress_update(&mut parameters, codec.0) } {
        return Err(failure());
    }
    if !unsafe { grk_decompress(codec.0, ptr::null_mut()) } {
        return Err(failure());
    }
    let (width, height) = (columns.len(), rows.len());
    let mut samples = vec![T::default(); dataset.bands() * width * height];
    let sample_bytes = size_of::<T>();
    let mut buffer = grk_swath_buffer {
        data: samples.as_mut_ptr().cast(),
        prec: T::PRECISION,
        sgnd: T::SIGNED,
        numcomps: dataset.bands() as u16,
        pixel_space: sample_bytes as i64,
        line_space: (width * sample_bytes) as i64,
        band_space: (width * height * sample_bytes) as i64,
        band_map: ptr::null_mut(),
        promote_alpha: -1,
        x0: columns.start as u32,
        y0: rows.start as u32,
        x1: columns.end as u32,
        y1: rows.end as u32,
    };
    let tile_rows = dataset.tile_rows.div_ceil(1 << reduce);
    for top in rows.clone().step_by(tile_rows) {
        let mut swath: grk_wait_swath = unsafe { std::mem::zeroed() };
        swath.x0 = columns.start as u32;
        swath.y0 = top as u32;
        swath.x1 = columns.end as u32;
        swath.y1 = (top + tile_rows).min(rows.end) as u32;
        // grok releases the tile rows above a waited swath, so each row is copied before the next wait
        if !unsafe { grk_decompress_wait(codec.0, &mut swath) } {
            return Err(failure());
        }
        unsafe {
            grk_decompress_schedule_swath_copy(codec.0, &swath, &mut buffer);
            grk_decompress_wait_swath_copy(codec.0);
        }
    }
    // grok joins a decode's workers on a null wait, which a codec needs before its next grk_decompress_update
    if !unsafe { grk_decompress_wait(codec.0, ptr::null_mut()) } {
        return Err(failure());
    }
    Ok(samples)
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
    let meta = reader.meta();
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

fn pam_path(path: &Path) -> PathBuf {
    let mut pam = path.as_os_str().to_owned();
    pam.push(".aux.xml");
    PathBuf::from(pam)
}

struct PamDataset {
    crs: Option<Crs>,
    grid: Option<SquarePixelGrid>,
    nodata: Vec<Option<f64>>,
}

fn read_pam(path: &Path, bands: usize) -> std::result::Result<PamDataset, String> {
    let pam = pam_path(path);
    let text = match std::fs::read_to_string(&pam) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PamDataset {
                crs: None,
                grid: None,
                nodata: vec![None; bands],
            });
        }
        Err(e) => return Err(format!("{}: {e}", pam.display())),
    };
    let in_pam = |message: String| format!("{}: {message}", pam.display());
    let document = parse_xml(&text).map_err(in_pam)?;
    let root = document
        .child("PAMDataset")
        .ok_or_else(|| in_pam("the root element is not PAMDataset".into()))?;
    let crs = root
        .child("SRS")
        .map(|srs| Crs::parse(&srs.text))
        .transpose()
        .map_err(|e| in_pam(e.to_string()))?;
    let grid = root
        .child("GeoTransform")
        .map(|geotransform| geotransform_numbers(&geotransform.text).and_then(square_pixel_grid))
        .transpose()
        .map_err(in_pam)?;
    let mut nodata = vec![None; bands];
    for band in root.children_named("PAMRasterBand") {
        let index = band
            .attribute("band")
            .and_then(|text| text.trim().parse::<usize>().ok())
            .filter(|index| (1..=bands).contains(index))
            .ok_or_else(|| in_pam(format!("a PAMRasterBand is not one of bands 1 to {bands}")))?;
        nodata[index - 1] = band
            .child("NoDataValue")
            .map(|value| number(&value.text, "NoDataValue"))
            .transpose()
            .map_err(in_pam)?;
    }
    Ok(PamDataset { crs, grid, nodata })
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
    let pam = read_pam(path, codestream.bands)?;
    // gdal's PAM georeferencing in the .aux.xml comes before the file's own
    let (crs, grid) = match (pam.crs, pam.grid) {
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
        nodata: pam.nodata,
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

    fn single_tile(&self) -> bool {
        self.tile_columns == self.columns && self.tile_rows == self.rows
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
    idle_codecs_by_level: Vec<Mutex<Vec<Codec>>>,
}

fn window_bands<T: SwathSample>(
    file: &Jp2File,
    window: &GrokWindow,
    cell_size: f64,
) -> std::result::Result<Vec<TypedBand>, String> {
    let plane = window.columns.len() * window.rows.len();
    let samples = match plane {
        0 => Vec::new(),
        _ => {
            let idle_codecs = &file.idle_codecs_by_level[usize::from(window.reduce)];
            let idle = idle_codecs.lock().unwrap().pop();
            let codec = match idle {
                Some(codec) => codec,
                None => {
                    let mut header: grk_header_info = unsafe { std::mem::zeroed() };
                    open_codec(&file.path, &mut header)?
                }
            };
            let samples = decode_window::<T>(&codec, &file.dataset, window)?;
            idle_codecs.lock().unwrap().push(codec);
            samples
        }
    };
    Ok(file
        .dataset
        .nodata
        .iter()
        .enumerate()
        .map(|(band, nodata)| {
            T::build(
                window.columns.len(),
                window.rows.len(),
                cell_size,
                samples[band * plane..(band + 1) * plane].to_vec(),
                nodata.map(T::saturate),
            )
        })
        .collect())
}

fn read_chunk(file: &Jp2File, req: &WindowReq, value_kinds: &BandKinds) -> Result<RasterChunk> {
    let dataset = &file.dataset;
    let grid = level_for(dataset, req.resolution);
    let sampling = LevelSampling::new(
        req,
        (dataset.origin_x, dataset.origin_y),
        (grid.pixel_width, grid.pixel_height),
        (grid.level.columns, grid.level.rows),
    );
    let window = GrokWindow {
        reduce: grid.reduce,
        columns: sampling.columns.read_start
            ..sampling.columns.read_start + sampling.columns.read_len,
        rows: sampling.rows.read_start..sampling.rows.read_start + sampling.rows.read_len,
    };
    let window_bands = match dataset.format {
        SampleFormat::U8 => window_bands::<u8>(file, &window, grid.pixel_width),
        SampleFormat::U16 => window_bands::<u16>(file, &window, grid.pixel_width),
        SampleFormat::I16 => window_bands::<i16>(file, &window, grid.pixel_width),
        other => unreachable!("sample_format reads no {other:?} samples"),
    }
    .map_err(|message| Error::Source(format!("{}: {message}", file.path.display())))?;
    let bands = window_bands
        .iter()
        .enumerate()
        .map(|(index, band)| sampling.output_band(band, value_kinds.band(index)))
        .collect();
    Ok(RasterChunk {
        bands: RasterBands::new(bands)?,
        bbox: req.bbox,
        resolution: req.resolution,
        crs: dataset.crs.clone(),
    })
}

fn tile_chunks(dataset: &Jp2Dataset) -> bool {
    // jp2grok reads a single tile in strips of 1024 rows, which a square chunk cannot match
    dataset.tile_columns == dataset.tile_rows && !dataset.single_tile()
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
            file_stamp(&pam_path(path))
        );
        // jp2grok decodes full resolution reads on the codec that read the header
        let idle_codecs_by_level = std::iter::once(vec![codec])
            .chain(dataset.overviews.iter().map(|_| Vec::new()))
            .map(Mutex::new)
            .collect();
        Ok(Jp2Src {
            file: Arc::new(Jp2File {
                path: path.to_path_buf(),
                dataset,
                dtypes,
                idle_codecs_by_level,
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
            crate::engine::offload(move || read_chunk(&file, &req, &value_kinds).map(Chunk::Raster))
                .await
        })
    }
}
