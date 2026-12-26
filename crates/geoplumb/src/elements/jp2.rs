use std::fs::File;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use excalibur::api::{Info, Region, View};
use excalibur::codestream::TilePart;
use excalibur::decode::Image;
use excalibur::decode::geom::{self, CodingShape};
use excalibur::decode::t2::tile_coding;
use excalibur::jp2::{Colour, JBox, Jp2, Meta, Palette, Stream, is_jp2};
use excalibur::{Codestream, Document};
use futures::StreamExt;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use memmap2::Mmap;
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

pub(crate) const GEOJP2_UUID: [u8; 16] = [
    0xb1, 0x4b, 0xf8, 0xbd, 0x08, 0x3d, 0x4b, 0x43, 0xa5, 0xae, 0x8c, 0xd7, 0xd5, 0xa6, 0xce, 0x03,
];

pub(crate) fn on_rayon_threads<R: Send>(codec_call: impl FnOnce() -> R + Send) -> R {
    // excalibur starts one more thread per core when a call does not come from a rayon thread
    rayon::scope(|_| codec_call())
}

fn tile_part_count(codestream: &[u8]) -> usize {
    const START_OF_CODESTREAM_BYTES: usize = 2;
    const START_OF_TILE_PART: u16 = 0xff90;
    let mut marker_offset = START_OF_CODESTREAM_BYTES;
    let mut tile_parts = 0;
    while let Some(segment) = codestream.get(marker_offset..)
        && let Some(&[marker_high, marker_low, length_high, length_low]) = segment.first_chunk()
    {
        if u16::from_be_bytes([marker_high, marker_low]) != START_OF_TILE_PART {
            marker_offset += 2 + usize::from(u16::from_be_bytes([length_high, length_low]));
            continue;
        }
        tile_parts += 1;
        let tile_part_bytes = segment.get(6..10).map_or(0, |bytes| {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        });
        // tile-parts of length 0 run to the end of the codestream
        if tile_part_bytes == 0 {
            break;
        }
        marker_offset += tile_part_bytes as usize;
    }
    tile_parts
}

fn has_every_tile_part(codestream: &Codestream, bytes: &[u8]) -> bool {
    let declares_its_length = |part: &TilePart| bytes[part.offset + 6..part.offset + 10] != [0; 4];
    (0..codestream.siz.tile_count() as u32).all(|tile| {
        let parts: Vec<&TilePart> = codestream.parts(tile).collect();
        let declared_count = parts.iter().map(|part| usize::from(part.parts)).max();
        match codestream.has_eoc {
            true => declared_count.is_some_and(|count| count <= parts.len()),
            false => {
                declared_count == Some(parts.len()) && parts.into_iter().all(declares_its_length)
            }
        }
    })
}

// excalibur takes about 350 bytes for a code-block, so 1.5 GB at this limit
const MAX_TABLE_ENTRIES: u64 = 1 << 22;

fn table_entries(codestream: &Codestream, tile: u32) -> std::result::Result<u64, String> {
    let tile_rect = geom::tile_rect(&codestream.siz, tile);
    let mut entries = 0;
    for (index, component) in codestream.siz.components.iter().enumerate() {
        let (coding, levels) =
            tile_coding(codestream, tile, index as u16).map_err(|e| e.to_string())?;
        let resolutions = geom::shaped_resolutions(
            geom::tile_component_rect(tile_rect, component.dx, component.dy),
            &CodingShape {
                anchor: (0, 0),
                levels: &levels,
                precincts: &coding.precincts,
                xcb: u32::from(coding.block_width_exp),
                ycb: u32::from(coding.block_height_exp),
            },
        );
        for resolution in &resolutions {
            entries += u64::from(resolution.precinct_count());
            entries += resolution
                .bands
                .iter()
                .map(|band| {
                    let across = band.rect.width().div_ceil(1 << band.cb_w);
                    let down = band.rect.height().div_ceil(1 << band.cb_h);
                    u64::from(across) * u64::from(down)
                })
                .sum::<u64>();
        }
        if entries > MAX_TABLE_ENTRIES {
            break;
        }
    }
    Ok(entries)
}

fn check_table_sizes(codestream: &Codestream) -> std::result::Result<(), String> {
    let tiles = codestream.siz.tile_count() as u32;
    let across = codestream.siz.tiles_across();
    // excalibur holds the tables of a row of tiles at a time
    for first_tile in (0..tiles).step_by(across as usize) {
        let mut entries = 0;
        for tile in first_tile..first_tile + across {
            entries += table_entries(codestream, tile)?;
            if entries > MAX_TABLE_ENTRIES {
                return Err(format!(
                    "a row of tiles has over {MAX_TABLE_ENTRIES} precincts and code-blocks"
                ));
            }
        }
    }
    Ok(())
}

fn parse_codestream(bytes: &[u8]) -> std::result::Result<Document, String> {
    // excalibur takes about 600 bytes for each tile-part, and empty ones are 14 bytes in the file
    const MAX_TILE_PARTS: usize = 1 << 18;
    let tile_parts = tile_part_count(bytes);
    if tile_parts > MAX_TILE_PARTS {
        return Err(format!(
            "the codestream has {tile_parts} tile-parts, more than {MAX_TILE_PARTS}"
        ));
    }
    let codestream = Codestream::parse_strict(bytes).map_err(|e| e.to_string())?;
    // excalibur decodes tiles and tile-parts the file does not have as zeros, with no error
    let has_every_tile = codestream.tiles_seen() as u64 == codestream.siz.tile_count();
    if !has_every_tile || !has_every_tile_part(&codestream, bytes) {
        return Err("the codestream is cut short, some of its tiles are missing".into());
    }
    check_table_sizes(&codestream)?;
    Ok(Document {
        jp2: None,
        codestream,
        codestream_offset: 0,
        assembled: None,
    })
}

pub(crate) fn decoded_codestream(
    codestream: &[u8],
    expected_samples: usize,
) -> std::result::Result<Vec<i32>, String> {
    let document = parse_codestream(codestream)?;
    let info = document.info();
    let samples = u64::from(info.width) * u64::from(info.height);
    if info.components.len() != 1 || samples != expected_samples as u64 {
        return Err(format!(
            "the codestream has {} components of {samples} samples for {expected_samples} values",
            info.components.len()
        ));
    }
    let mut image = on_rayon_threads(|| document.decode(codestream)).map_err(|e| e.to_string())?;
    Ok(image.components.remove(0).data)
}

fn unread_colour_space(colour: &Colour) -> Option<&'static str> {
    let Colour::Enumerated { space, .. } = colour else {
        return None;
    };
    // EnumCS values of ISO 15444-1 and 15444-2
    match space {
        12 => Some("CMYK"),
        14 => Some("CIE Lab"),
        18 => Some("sYCC"),
        24 => Some("eYCC"),
        _ => None,
    }
}

fn palette_colours(palette: &Palette) -> std::result::Result<Vec<[u16; 3]>, String> {
    let channels = palette.columns.len();
    if !(3..=4).contains(&channels)
        || palette
            .columns
            .iter()
            .any(|depth| depth.bits != 8 || depth.signed)
    {
        let depths: Vec<u8> = palette.columns.iter().map(|depth| depth.bits).collect();
        return Err(format!(
            "a palette of {channels} channels of {depths:?} bits is not read, only 3 or 4 unsigned 8 bit channels"
        ));
    }
    // tiff ColorMap entries, which Source::palette holds, run to 65535 and have no alpha
    Ok((0..usize::from(palette.entries))
        .map(|entry| [0, 1, 2].map(|channel| palette.values[channel][entry] as u16 * 257))
        .collect())
}

fn labelled_xml<'a>(boxes: &'a [JBox], bytes: &[u8], label: &[u8]) -> Option<&'a JBox> {
    boxes.iter().find_map(|parent| {
        let is_labelled = parent
            .find(b"lbl ")
            .is_some_and(|label_box| bytes[label_box.payload.clone()] == *label);
        parent
            .find(b"xml ")
            .filter(|_| is_labelled)
            .or_else(|| labelled_xml(&parent.children, bytes, label))
    })
}

struct Jp2Reader {
    path: PathBuf,
    bytes: Mmap,
    boxes: Option<Jp2>,
    codestream: Range<usize>,
    document: Document,
    info: Info,
    palette: Option<Vec<[u16; 3]>>,
}

impl Jp2Reader {
    fn open(path: &Path) -> std::result::Result<Jp2Reader, String> {
        let file = File::open(path).map_err(|e| e.to_string())?;
        // excalibur before 4ef3cbe drops 2 MiB of an io::Source at once, and linux 7.0 and 7.1 can then give wrong pixels
        let bytes = unsafe { Mmap::map(&file) }.map_err(|e| e.to_string())?;
        let boxes = is_jp2(&bytes)
            .then(|| Jp2::parse(&bytes))
            .transpose()
            .map_err(|e| e.to_string())?;
        let codestream = match boxes.as_ref().map(|boxes| boxes.codestreams.first()) {
            None => 0..bytes.len(),
            Some(Some(Stream::Box(codestream))) => codestream.clone(),
            Some(Some(_)) => return Err("a codestream in fragments is not read".into()),
            Some(None) => return Err("there is no codestream box".into()),
        };
        let document = parse_codestream(&bytes[codestream.clone()])?;
        let info = document.info();
        if info.x0 != 0 || info.y0 != 0 {
            return Err(format!(
                "an image offset of {} by {} on the reference grid is not read",
                info.x0, info.y0
            ));
        }
        let mut palette = None;
        if let Some(boxes) = &boxes {
            if let Some(name) = boxes.colours.first().and_then(unread_colour_space) {
                return Err(format!("the {name} colour space is not read"));
            }
            palette = boxes.codestream_headers[0]
                .palette
                .as_deref()
                .map(palette_colours)
                .transpose()?;
        }
        if info.components.iter().any(|c| c.dx != 1 || c.dy != 1) {
            return Err("subsampled components are not read".into());
        }
        let first = &info.components[0];
        if info
            .components
            .iter()
            .any(|c| c.precision != first.precision || c.signed != first.signed)
        {
            return Err("components of different precision or sign are not read".into());
        }
        Ok(Jp2Reader {
            path: path.to_path_buf(),
            bytes,
            boxes,
            codestream,
            document,
            info,
            palette,
        })
    }

    fn columns(&self) -> usize {
        self.info.width as usize
    }

    fn rows(&self) -> usize {
        self.info.height as usize
    }

    fn bands(&self) -> usize {
        self.info.components.len()
    }

    fn resolution_levels(&self) -> u8 {
        self.info.levels + 1
    }

    fn sample_format(&self) -> std::result::Result<SampleFormat, String> {
        let first = &self.info.components[0];
        sample_format(first.precision, first.signed)
    }

    fn geotiff(&self) -> Option<&[u8]> {
        self.boxes
            .as_ref()?
            .metadata
            .iter()
            .find_map(|item| match item {
                Meta::Uuid {
                    id: GEOJP2_UUID,
                    data,
                } => Some(&self.bytes[data.clone()]),
                _ => None,
            })
    }

    fn gml(&self) -> Option<&[u8]> {
        let boxes = &self.boxes.as_ref()?.boxes;
        // gdal's GMLJP2 reader takes the xml of the association box labelled gml.root-instance
        let xml = labelled_xml(boxes, &self.bytes, b"gml.root-instance")?;
        Some(&self.bytes[xml.payload.clone()])
    }

    fn decode_parts<T: DecodedSample>(
        &self,
        reduce: u8,
        parts: &[PixelWindow],
        finished: &mut (dyn FnMut(usize, Vec<Vec<T>>) + Send),
    ) -> std::result::Result<(), String> {
        let window = bounding_window(parts);
        let full_resolution = |pixels: &Range<usize>, size: usize| {
            let start = pixels.start << reduce;
            (
                start as u32,
                ((pixels.end << reduce).min(size) - start) as u32,
            )
        };
        let (x, width) = full_resolution(&window.columns, self.columns());
        let (y, height) = full_resolution(&window.rows, self.rows());
        let view = View {
            reduce: u32::from(reduce),
            layers: None,
            region: Some(Region {
                x,
                y,
                width,
                height,
            }),
        };
        let mut samples: Vec<Vec<Vec<T>>> = vec![vec![Vec::new(); self.bands()]; parts.len()];
        let mut decoded_rows = window.rows.start;
        let mut copy_rows = |stripe: &mut Image| {
            let stripe_width = stripe.components[0].width as usize;
            let stripe_start = decoded_rows;
            decoded_rows += stripe.components[0].height as usize;
            for (index, part) in parts.iter().enumerate() {
                let rows = part.rows.start.max(stripe_start)..part.rows.end.min(decoded_rows);
                if rows.is_empty() {
                    continue;
                }
                let first_column = part.columns.start - window.columns.start;
                for (band, component) in samples[index].iter_mut().zip(&stripe.components) {
                    if band.is_empty() {
                        band.reserve_exact(part.columns.len() * part.rows.len());
                    }
                    for row in rows.clone() {
                        let from = (row - stripe_start) * stripe_width + first_column;
                        let row_samples = &component.data[from..from + part.columns.len()];
                        band.extend(row_samples.iter().map(|&sample| T::from_decoded(sample)));
                    }
                }
                if rows.end == part.rows.end {
                    finished(index, std::mem::take(&mut samples[index]));
                }
            }
            Ok(())
        };
        let codestream = &self.bytes[self.codestream.clone()];
        let skipped_damage = on_rayon_threads(|| {
            self.document
                .decode_view_stripes(codestream, &view, &mut copy_rows)
        });
        match skipped_damage.map(|damage| damage.into_iter().next()) {
            Ok(None) => Ok(()),
            Ok(Some(error)) | Err(error) => Err(format!(
                "columns {:?} and rows {:?} of resolution level {reduce}: {error}",
                window.columns, window.rows
            )),
        }
    }
}

trait DecodedSample: Sample {
    fn from_decoded(sample: i32) -> Self;
}

macro_rules! decoded_sample {
    ($($sample:ty),*) => {$(
        impl DecodedSample for $sample {
            fn from_decoded(sample: i32) -> Self {
                // excalibur clamps samples to the precision of their component
                sample as $sample
            }
        }
    )*};
}

decoded_sample!(u8, u16, i16);

#[derive(Clone)]
struct PixelWindow {
    columns: Range<usize>,
    rows: Range<usize>,
}

fn bounding_window(parts: &[PixelWindow]) -> PixelWindow {
    let bounds = |axis: fn(&PixelWindow) -> &Range<usize>| {
        let start = parts.iter().map(|part| axis(part).start).min();
        let end = parts.iter().map(|part| axis(part).end).max();
        start.expect("a decode has a part")..end.expect("a decode has a part")
    };
    PixelWindow {
        columns: bounds(|part| &part.columns),
        rows: bounds(|part| &part.rows),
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

fn internal_georeferencing(reader: &Jp2Reader) -> std::result::Result<Georeferencing, String> {
    // gdal's JP2 drivers take the GeoJP2 box before the GMLJP2 box
    match (reader.geotiff(), reader.gml()) {
        (Some(geotiff), _) => geojp2_georeferencing(geotiff),
        (None, Some(gml)) => gml_georeferencing(gml),
        (None, None) => Err(
            "there is no GeoJP2 or GMLJP2 box, and no SRS and GeoTransform in an .aux.xml".into(),
        ),
    }
}

fn read_dataset(reader: &Jp2Reader) -> std::result::Result<Jp2Dataset, String> {
    let format = reader.sample_format()?;
    let pam = read_pam(&reader.path, reader.bands(), format)?;
    // gdal's PAM georeferencing in the .aux.xml comes before the file's own
    let pam_grid = pam
        .geotransform
        .map(square_pixel_grid)
        .transpose()
        .map_err(|e| format!("the .aux.xml: {e}"))?;
    let (crs, grid) = match (pam.crs, pam_grid) {
        (Some(crs), Some(grid)) => (crs, grid),
        (crs, grid) => {
            let internal = internal_georeferencing(reader)?;
            (crs.unwrap_or(internal.crs), grid.unwrap_or(internal.grid))
        }
    };
    // gdal reads no lower resolutions of a paletted file
    let overviews = match reader.palette {
        Some(_) => Vec::new(),
        None => overview_levels(reader.columns(), reader.rows(), reader.resolution_levels()),
    };
    Ok(Jp2Dataset {
        columns: reader.columns(),
        rows: reader.rows(),
        format,
        bits: reader.info.components[0].precision,
        nodata: pam
            .nodata
            .into_iter()
            .map(|nodata| nodata.and_then(Nodata::f64))
            .collect(),
        crs,
        origin_x: grid.origin_x,
        origin_y: grid.origin_y,
        pixel_size: grid.pixel_size,
        lossy: !reader.info.reversible,
        tile_columns: reader.info.tile_width as usize,
        tile_rows: reader.info.tile_height as usize,
        resolution_levels: reader.resolution_levels(),
        overviews,
        palette: reader.palette.clone(),
    })
}

fn open_dataset(path: &Path) -> Result<(Jp2Reader, Jp2Dataset)> {
    Jp2Reader::open(path)
        .and_then(|reader| {
            let dataset = read_dataset(&reader)?;
            Ok((reader, dataset))
        })
        .map_err(|message| Error::Source(format!("{}: {message}", path.display())))
}

impl Jp2Dataset {
    pub fn read(path: &Path) -> Result<Jp2Dataset> {
        open_dataset(path).map(|(_reader, dataset)| dataset)
    }

    pub fn bands(&self) -> usize {
        self.nodata.len()
    }

    fn levels(&self) -> Vec<Jp2Level> {
        let base = Jp2Level {
            columns: self.columns,
            rows: self.rows,
        };
        std::iter::once(base)
            .chain(self.overviews.iter().copied())
            .collect()
    }
}

pub(crate) struct LevelGrid {
    pub(crate) reduce: u8,
    pub(crate) level: Jp2Level,
    pub(crate) pixel_width: f64,
    pub(crate) pixel_height: f64,
}

pub(crate) fn level_for(levels: &[Jp2Level], pixel_size: f64, resolution: f64) -> LevelGrid {
    let base = levels[0];
    let mut grids = levels.iter().enumerate().map(|(reduce, &level)| LevelGrid {
        reduce: reduce as u8,
        level,
        // gdal sizes an overview's pixels by the ratio of the image's size to the overview's
        pixel_width: pixel_size * base.columns as f64 / level.columns as f64,
        pixel_height: pixel_size * base.rows as f64 / level.rows as f64,
    });
    // the coarsest level as fine as the pull, as CogReader::select_level picks
    grids
        .rfind(|grid| grid.reduce == 0 || grid.pixel_width <= resolution * (1.0 + 1e-9))
        .expect("level 0 passes the filter")
}

struct Jp2File {
    reader: Jp2Reader,
    dataset: Jp2Dataset,
    dtypes: Vec<Dtype>,
}

impl LevelGrid {
    pub(crate) fn sampling(&self, origin: (f64, f64), req: &WindowReq) -> LevelSampling {
        LevelSampling::new(
            req,
            origin,
            (self.pixel_width, self.pixel_height),
            (self.level.columns, self.level.rows),
        )
    }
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

fn read_typed_batch<T: DecodedSample>(
    file: &Jp2File,
    reqs: &[WindowReq],
    value_kinds: &BandKinds,
    send: &mut (impl FnMut(usize, Result<Chunk>) + Send),
) {
    let dataset = &file.dataset;
    let grid = level_for(&dataset.levels(), dataset.pixel_size, reqs[0].resolution);
    let samplings: Vec<LevelSampling> = reqs
        .iter()
        .map(|req| grid.sampling((dataset.origin_x, dataset.origin_y), req))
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
    let mut sent = vec![false; parts.len()];
    let mut finished = |position: usize, samples: Vec<Vec<T>>| {
        sent[position] = true;
        let index = indices[position];
        send(index, chunk(index, &parts[position], samples));
    };
    let decoded = file.reader.decode_parts(grid.reduce, &parts, &mut finished);
    let Err(message) = decoded else {
        return;
    };
    let error = format!("{}: {message}", file.reader.path.display());
    for (index, _) in indices.iter().zip(&sent).filter(|(_, sent)| !**sent) {
        send(*index, Err(Error::Source(error.clone())));
    }
}

fn read_batch(
    file: &Jp2File,
    reqs: &[WindowReq],
    value_kinds: &BandKinds,
    mut send: impl FnMut(usize, Result<Chunk>) + Send,
) {
    match file.dataset.format {
        SampleFormat::U8 => read_typed_batch::<u8>(file, reqs, value_kinds, &mut send),
        SampleFormat::U16 => read_typed_batch::<u16>(file, reqs, value_kinds, &mut send),
        SampleFormat::I16 => read_typed_batch::<i16>(file, reqs, value_kinds, &mut send),
        other => unreachable!("sample_format reads no {other:?} samples"),
    }
}

pub(crate) struct Jp2Tile {
    reader: Jp2Reader,
    format: SampleFormat,
    levels: Vec<Jp2Level>,
}

impl Jp2Tile {
    pub(crate) fn open(path: &Path) -> Result<Jp2Tile> {
        let in_file = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let reader = Jp2Reader::open(path).map_err(in_file)?;
        if reader.palette.is_some() {
            return Err(in_file(
                "has a palette, and a scene tile reads no palette".to_string(),
            ));
        }
        let format = reader.sample_format().map_err(in_file)?;
        let base = Jp2Level {
            columns: reader.columns(),
            rows: reader.rows(),
        };
        let overviews = overview_levels(base.columns, base.rows, reader.resolution_levels());
        Ok(Jp2Tile {
            reader,
            format,
            levels: std::iter::once(base).chain(overviews).collect(),
        })
    }

    pub(crate) fn format(&self) -> SampleFormat {
        self.format
    }

    pub(crate) fn bands(&self) -> usize {
        self.reader.bands()
    }

    pub(crate) fn levels(&self) -> &[Jp2Level] {
        &self.levels
    }

    pub(crate) fn chunk_layout(&self) -> Option<ChunkLayout> {
        let info = &self.reader.info;
        chunk_layout((info.tile_width, info.tile_height), &self.levels)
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
            SampleFormat::U8 => self.typed_window::<u8>(level, window, nodata),
            SampleFormat::U16 => self.typed_window::<u16>(level, window, nodata),
            SampleFormat::I16 => self.typed_window::<i16>(level, window, nodata),
            other => unreachable!("sample_format reads no {other:?} samples"),
        }
    }

    fn typed_window<T: DecodedSample>(
        &self,
        level: usize,
        window: PixelWindow,
        nodata: Option<f64>,
    ) -> Result<Vec<TypedBand>> {
        let (columns, rows) = (window.columns.len(), window.rows.len());
        let nodata = nodata.map(T::saturate);
        let mut bands = Vec::new();
        self.reader
            .decode_parts::<T>(level as u8, &[window], &mut |_, samples| {
                bands = samples
                    .into_iter()
                    .map(|samples| T::build(columns, rows, 1.0, samples, nodata))
                    .collect();
            })
            .map_err(|message| {
                Error::Source(format!("{}: {message}", self.reader.path.display()))
            })?;
        Ok(bands)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ChunkLayout {
    pub(crate) chunk_px: u32,
    pub(crate) chunk_px_halving_levels: u8,
}

fn chunk_layout((tile_width, tile_height): (u32, u32), levels: &[Jp2Level]) -> Option<ChunkLayout> {
    let base = levels[0];
    let single_tile = tile_width as usize >= base.columns && tile_height as usize >= base.rows;
    (tile_width == tile_height && !single_tile).then_some(ChunkLayout {
        chunk_px: tile_width,
        chunk_px_halving_levels: levels.len() as u8 - 1,
    })
}

const UNTILED_CHUNKS: ChunkLayout = ChunkLayout {
    chunk_px: 256,
    chunk_px_halving_levels: 0,
};

pub(crate) fn chunked_constraint(
    layout: Option<ChunkLayout>,
    pattern: impl Fn(SetField<u32>) -> RasterPattern,
) -> Constraint {
    // excalibur parses the packet headers of a whole tile for every read that touches it
    let tile_sized = layout.map(|layout| SetField::one(layout.chunk_px));
    Constraint::Produces(CapsSet {
        alternatives: tile_sized
            .into_iter()
            .chain([SetField::Any])
            .map(|chunk_px| CapsPattern::Raster(pattern(chunk_px)))
            .collect(),
    })
}

pub(crate) fn chunked_grid(
    layout: Option<ChunkLayout>,
    (origin_x, origin_y): (f64, f64),
    pixel_size: f64,
) -> GridSpec {
    let layout = layout.unwrap_or(UNTILED_CHUNKS);
    GridSpec {
        origin_x,
        origin_y,
        base_resolution: pixel_size,
        chunk_px: layout.chunk_px,
        chunk_px_halving_levels: layout.chunk_px_halving_levels,
    }
}

pub struct Jp2Src {
    file: Arc<Jp2File>,
    value_kinds: BandKinds,
    identity: String,
}

impl Jp2Src {
    pub fn open(path: &Path, value_kinds: impl Into<BandKinds>) -> Result<Jp2Src> {
        let (reader, dataset) = open_dataset(path)?;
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
        Ok(Jp2Src {
            file: Arc::new(Jp2File {
                reader,
                dataset,
                dtypes,
            }),
            value_kinds,
            identity,
        })
    }

    fn chunk_layout(&self) -> Option<ChunkLayout> {
        let dataset = &self.file.dataset;
        let tile_size = (dataset.tile_columns as u32, dataset.tile_rows as u32);
        chunk_layout(tile_size, &dataset.levels())
    }
}

impl Source for Jp2Src {
    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn constraint(&self) -> Constraint {
        let dataset = &self.file.dataset;
        chunked_constraint(self.chunk_layout(), |chunk_px| RasterPattern {
            dtypes: SetField::one(BandDtypes::from_bands(self.file.dtypes.clone())),
            bands: SetField::one(dataset.bands() as u16),
            crs: SetField::one(dataset.crs.clone()),
            resolution: ResRange::at_least(dataset.pixel_size),
            chunk_px,
            value_kinds: SetField::one(self.value_kinds.clone()),
            masked: SetField::one(false),
        })
    }

    fn grid(&self) -> GridSpec {
        let dataset = &self.file.dataset;
        let origin = (dataset.origin_x, dataset.origin_y);
        chunked_grid(self.chunk_layout(), origin, dataset.pixel_size)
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
}
