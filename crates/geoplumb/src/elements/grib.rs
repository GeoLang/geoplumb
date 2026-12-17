use std::fs::File;
use std::io::{BufReader, Read, Seek, SeekFrom};
use std::path::Path;

use grib::def::grib2::DataRepresentationTemplate;
use grib::def::grib2::template::param_set::{EarthShape, Grid, ScaledValue, SimplePacking};
use grib::{Grib2SubmessageDecoder, GridDefinition, GridDefinitionTemplateValues, SectionInfo};
use projicio_core::Coord3d;

use crate::caps::{Crs, ValueKind};
use crate::elements::RasterSrc;
use crate::elements::square_grid::StoredRaster;
use crate::elements::stored_grid::{FULL_TURN_DEGREES, StoredGrid, north_up_source};
use crate::error::{Error, Result};

impl RasterSrc {
    pub fn from_grib(
        path: impl AsRef<Path>,
        message: usize,
        value_kind: ValueKind,
    ) -> Result<RasterSrc> {
        RasterSrc::from_grib_cells(path, message, value_kind)?.square_cells()
    }

    pub fn from_grib_cells(
        path: impl AsRef<Path>,
        message: usize,
        value_kind: ValueKind,
    ) -> Result<StoredRaster<RasterSrc>> {
        let path = path.as_ref();
        let named = |detail: String| {
            Error::Source(format!("{} message {message}: {detail}", path.display()))
        };
        if message == 0 {
            return Err(named("messages count from 1".into()));
        }
        let field = read_field(path, message).map_err(named)?;
        north_up_source(&field.values, &field.grid, field.crs, value_kind)
    }
}

struct GribField {
    values: Vec<f64>,
    grid: StoredGrid,
    crs: Crs,
}

fn read_field(path: &Path, message: usize) -> core::result::Result<GribField, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let grib = grib::from_reader(BufReader::new(file)).map_err(|e| e.to_string())?;
    let mut sections = File::open(path).map_err(|e| e.to_string())?;
    let mut latest_bitmap: Option<(usize, &SectionInfo)> = None;
    for (field_index, ((message_index, _), submessage)) in grib.iter().enumerate() {
        let bitmap_indicator = submessage
            .section6()
            .map_err(|e| e.to_string())?
            .payload
            .bitmap_indicator
            .0;
        if bitmap_indicator == 0 {
            latest_bitmap = Some((message_index, submessage.6.body));
        }
        if field_index + 1 < message {
            continue;
        }
        // wmo code table 6.0: 254 reuses the bitmap an earlier field of the same message defined
        let bitmap = match (bitmap_indicator, latest_bitmap) {
            (254, Some((bitmap_message, bitmap))) if bitmap_message == message_index => bitmap,
            (254, _) => return Err("the field reuses a bitmap no earlier field defines".into()),
            _ => submessage.6.body,
        };
        let packed = PackedSections {
            points: submessage.grid_def().num_points() as usize,
            representation: read_section(&mut sections, submessage.5.body)?,
            bitmap: read_section(&mut sections, bitmap)?,
            data: read_section(&mut sections, submessage.7.body)?,
        };
        let (grid, crs) = grid_and_crs(submessage.grid_def())?;
        return Ok(GribField {
            values: decoded_values(packed)?,
            grid,
            crs,
        });
    }
    Err(format!("the file holds {} messages", grib.len()))
}

fn read_section(file: &mut File, section: &SectionInfo) -> core::result::Result<Vec<u8>, String> {
    let mut bytes = vec![0; section.size];
    file.seek(SeekFrom::Start(section.offset as u64))
        .and_then(|_| file.read_exact(&mut bytes))
        .map_err(|e| format!("section {}: {e}", section.num))?;
    Ok(bytes)
}

struct PackedSections {
    points: usize,
    representation: Vec<u8>,
    bitmap: Vec<u8>,
    data: Vec<u8>,
}

// grib sections start with a four byte length and a one byte section number
const SECTION_HEADER_BYTES: usize = 5;

fn decoded_values(packed: PackedSections) -> core::result::Result<Vec<f64>, String> {
    // wmo section 5 octets 10 and 11 hold the template number
    let template_number = u16::from_be_bytes([packed.representation[9], packed.representation[10]]);
    if !matches!(template_number, 0 | 2 | 3 | 4 | 40 | 41 | 42 | 200) {
        return Err(format!(
            "packing template 5.{template_number} is not read, only 5.0, 5.2, 5.3, 5.4, 5.40, \
             5.41, 5.42 and 5.200"
        ));
    }
    let decoder = Grib2SubmessageDecoder::new(
        packed.points,
        packed.representation,
        packed.bitmap.clone(),
        packed.data.clone(),
    )
    .map_err(|e| e.to_string())?;
    let payload = &packed.data[SECTION_HEADER_BYTES..];
    let template = &decoder.section5().payload.template;
    let present = match template {
        DataRepresentationTemplate::_5_4(template) => ieee_values(payload, template.precision.0)?,
        DataRepresentationTemplate::_5_40(template) => match decoder.dispatch() {
            Ok(values) => return Ok(values.map(f64::from).collect()),
            Err(hayro) => grok_values(payload, &template.simple, &hayro.to_string())?,
        },
        _ => {
            let values = decoder.dispatch().map_err(|e| e.to_string())?;
            return Ok(values.map(f64::from).collect());
        }
    };
    spread_over_bitmap(present, &packed.bitmap, packed.points)
}

fn ieee_values(payload: &[u8], precision: u8) -> core::result::Result<Vec<f64>, String> {
    // wmo code table 5.7: 1 is big-endian f32, 2 big-endian f64
    match precision {
        1 => Ok(payload
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| f64::from(f32::from_be_bytes(*bytes)))
            .collect()),
        // gdal's degrib holds every grib value as f32, 64-bit ones included
        2 => Ok(payload
            .as_chunks::<8>()
            .0
            .iter()
            .map(|bytes| f64::from(f64::from_be_bytes(*bytes) as f32))
            .collect()),
        other => Err(format!(
            "IEEE precision {other} is not read, only 1 for 32 bits and 2 for 64 bits"
        )),
    }
}

#[cfg(feature = "jp2")]
fn grok_values(
    codestream: &[u8],
    packing: &SimplePacking,
    hayro: &str,
) -> core::result::Result<Vec<f64>, String> {
    let samples = crate::elements::jp2::decoded_codestream(codestream)
        .map_err(|grok| format!("hayro: {hayro}, Grok: {grok}"))?;
    // grib's simple packing in f32 as grib-rs computes it, which matches gdal bit for bit
    let binary_factor = 2_f32.powi(packing.exp.into());
    let decimal_factor = 10_f32.powi(-i32::from(packing.dec));
    Ok(samples
        .into_iter()
        .map(|sample| f64::from((packing.ref_val + sample as f32 * binary_factor) * decimal_factor))
        .collect())
}

#[cfg(not(feature = "jp2"))]
fn grok_values(
    _codestream: &[u8],
    _packing: &SimplePacking,
    hayro: &str,
) -> core::result::Result<Vec<f64>, String> {
    Err(format!(
        "{hayro}, and only a build with the jp2 feature decodes the JPEG 2000 field through Grok"
    ))
}

fn spread_over_bitmap(
    present: Vec<f64>,
    bitmap_section: &[u8],
    points: usize,
) -> core::result::Result<Vec<f64>, String> {
    if bitmap_section[SECTION_HEADER_BYTES] == 255 {
        return match present.len() == points {
            true => Ok(present),
            false => Err(format!("{} values for {points} grid points", present.len())),
        };
    }
    let flags = &bitmap_section[SECTION_HEADER_BYTES + 1..];
    let present_count: usize = flags.iter().map(|byte| byte.count_ones() as usize).sum();
    if flags.len() * 8 < points || present_count != present.len() {
        return Err(format!(
            "{} values for a bitmap of {present_count} present points",
            present.len()
        ));
    }
    let mut values = present.into_iter();
    Ok((0..points)
        .map(|point| match flags[point / 8] & (0x80 >> (point % 8)) {
            0 => f64::NAN,
            _ => values
                .next()
                .expect("the bitmap counts one value per set bit"),
        })
        .collect())
}

fn grid_and_crs(definition: &GridDefinition) -> core::result::Result<(StoredGrid, Crs), String> {
    let number = definition.grid_tmpl_num();
    let unread = || {
        format!(
            "grid template 3.{number} is not read, only 3.0 regular lat/lon, 3.20 polar \
             stereographic, 3.30 Lambert conformal and 3.40 Gaussian"
        )
    };
    if !matches!(number, 0 | 20 | 30 | 40) {
        return Err(unread());
    }
    let template = GridDefinitionTemplateValues::try_from(definition).map_err(|e| e.to_string())?;
    match template {
        GridDefinitionTemplateValues::Template0(template) => {
            let grid = &template.lat_lon.grid;
            let unit = angle_unit(grid);
            let cell = CellSides {
                width: f64::from(template.lat_lon.i_direction_inc) * unit,
                height: f64::from(template.lat_lon.j_direction_inc) * unit,
            };
            let stored = lat_lon_grid(grid, cell, template.lat_lon.scanning_mode.0)?;
            Ok((stored, Crs::wgs84()))
        }
        GridDefinitionTemplateValues::Template40(template) => {
            let grid = &template.gaussian.grid;
            let unit = angle_unit(grid);
            let scanning_mode = template.gaussian.scanning_mode.0;
            let (west, east) = match scan_directions(scanning_mode)?.columns_run_west {
                true => (grid.last_point_lon, grid.first_point_lon),
                false => (grid.first_point_lon, grid.last_point_lon),
            };
            let longitude_span = match f64::from(east) * unit - f64::from(west) * unit {
                span if span < 0.0 => span + FULL_TURN_DEGREES,
                span => span,
            };
            let latitude_span = f64::from(grid.first_point_lat - grid.last_point_lat).abs() * unit;
            // gdal spaces gaussian columns and rows evenly from the first point to the last
            let cell = CellSides {
                width: longitude_span / f64::from(grid.ni - 1),
                height: latitude_span / f64::from(grid.nj - 1),
            };
            let stored = lat_lon_grid(grid, cell, scanning_mode)?;
            Ok((stored, Crs::wgs84()))
        }
        GridDefinitionTemplateValues::Template20(template) => {
            let standard_latitude = microdegrees(template.lad);
            let pole = match standard_latitude < 0.0 {
                true => -90,
                false => 90,
            };
            // gdal's SetPS takes the pole from the sign of LaD and leaves LoV in 0 to 360
            let projection = format!(
                "+proj=stere +lat_0={pole} +lat_ts={standard_latitude} +lon_0={} +x_0=0 +y_0=0",
                microdegrees(template.lov),
            );
            projected_grid(ProjectedGrid {
                projection,
                earth: &template.earth_shape,
                columns: template.ni,
                rows: template.nj,
                first_point_lat: template.first_point_lat,
                first_point_lon: template.first_point_lon,
                dx: template.dx,
                dy: template.dy,
                scanning_mode: template.scanning_mode.0,
            })
        }
        GridDefinitionTemplateValues::Template30(template) => {
            let projection = format!(
                "+proj=lcc +lat_1={} +lat_2={} +lat_0={} +lon_0={} +x_0=0 +y_0=0",
                microdegrees(template.latin1),
                microdegrees(template.latin2),
                microdegrees(template.lad),
                longitude_180(f64::from(template.lov) * 1e-6),
            );
            projected_grid(ProjectedGrid {
                projection,
                earth: &template.earth_shape,
                columns: template.ni,
                rows: template.nj,
                first_point_lat: template.first_point_lat,
                first_point_lon: template.first_point_lon,
                dx: template.dx,
                dy: template.dy,
                scanning_mode: template.scanning_mode.0,
            })
        }
        _ => Err(unread()),
    }
}

fn microdegrees(value: i32) -> f64 {
    f64::from(value) * 1e-6
}

fn longitude_180(longitude: f64) -> f64 {
    match longitude > 180.0 {
        true => longitude - 360.0,
        false => longitude,
    }
}

fn angle_unit(grid: &Grid) -> f64 {
    // wmo template 3.0 note 1: a basic angle of 0 or a missing subdivision count means microdegrees
    match (
        grid.initial_production_domain_basic_angle,
        grid.basic_angle_subdivisions,
    ) {
        (0, _) | (_, 0) | (u32::MAX, _) | (_, u32::MAX) => 1e-6,
        (angle, subdivisions) => f64::from(angle) / f64::from(subdivisions),
    }
}

struct CellSides {
    width: f64,
    height: f64,
}

struct ScanDirections {
    columns_run_west: bool,
    rows_run_north: bool,
}

fn scan_directions(scanning_mode: u8) -> core::result::Result<ScanDirections, String> {
    // wmo flag table 3.4: 0x80 rows run west, 0x40 rows stack north, the
    // lower bits are column-major, alternating and staggered layouts
    if scanning_mode & 0x3F != 0 {
        return Err(format!(
            "scanning mode {scanning_mode:08b} is not read, only the 0x80 and 0x40 flags"
        ));
    }
    Ok(ScanDirections {
        columns_run_west: scanning_mode & 0x80 != 0,
        rows_run_north: scanning_mode & 0x40 != 0,
    })
}

fn lat_lon_grid(
    grid: &Grid,
    cell: CellSides,
    scanning_mode: u8,
) -> core::result::Result<StoredGrid, String> {
    let unit = angle_unit(grid);
    let directions = scan_directions(scanning_mode)?;
    Ok(StoredGrid {
        columns: grid.ni as usize,
        rows: grid.nj as usize,
        cell_width: cell.width,
        cell_height: cell.height,
        first_column_x: f64::from(grid.first_point_lon) * unit,
        first_row_y: f64::from(grid.first_point_lat) * unit,
        columns_run_west: directions.columns_run_west,
        rows_run_north: directions.rows_run_north,
        longitude_turn: Some(FULL_TURN_DEGREES),
    })
}

struct ProjectedGrid<'a> {
    projection: String,
    earth: &'a EarthShape,
    columns: u32,
    rows: u32,
    first_point_lat: i32,
    first_point_lon: u32,
    dx: u32,
    dy: u32,
    scanning_mode: u8,
}

fn projected_grid(grid: ProjectedGrid) -> core::result::Result<(StoredGrid, Crs), String> {
    let earth = earth_parameters(grid.earth)?;
    let crs = Crs::parse(&format!("{} {earth} +units=m +no_defs", grid.projection))
        .map_err(|e| e.to_string())?;
    let geographic =
        Crs::parse(&format!("+proj=longlat {earth} +no_defs")).map_err(|e| e.to_string())?;
    let transform =
        projicio_core::Transform::new(&geographic.transform_input(), &crs.transform_input())
            .map_err(|e| e.to_string())?;
    // gdal projects the first grid point to place the grid
    let first_point = transform
        .convert(Coord3d::new(
            longitude_180(f64::from(grid.first_point_lon) * 1e-6),
            microdegrees(grid.first_point_lat),
            0.0,
        ))
        .map_err(|e| format!("the first grid point does not project: {e}"))?;
    let directions = scan_directions(grid.scanning_mode)?;
    let stored = StoredGrid {
        columns: grid.columns as usize,
        rows: grid.rows as usize,
        // wmo templates 3.20 and 3.30 give Dx and Dy in millimetres
        cell_width: f64::from(grid.dx) / 1000.0,
        cell_height: f64::from(grid.dy) / 1000.0,
        first_column_x: first_point.x,
        first_row_y: first_point.y,
        columns_run_west: directions.columns_run_west,
        rows_run_north: directions.rows_run_north,
        longitude_turn: None,
    };
    Ok((stored, crs))
}

fn earth_parameters(earth: &EarthShape) -> core::result::Result<String, String> {
    // wmo code table 3.2, with the radii gdal's degrib takes for each shape
    let (major, minor) = match earth.shape.0 {
        0 => (6_367_470.0, 6_367_470.0),
        6 => (6_371_229.0, 6_371_229.0),
        8 => (6_371_200.0, 6_371_200.0),
        2 => (6_378_160.0, 6_356_775.0),
        4 => return Ok("+ellps=GRS80".into()),
        5 => return Ok("+datum=WGS84".into()),
        1 => {
            let radius = given_axis(&earth.spherical_earth_radius)?;
            (radius, radius)
        }
        3 | 7 => (
            given_axis(&earth.major_axis)?,
            given_axis(&earth.minor_axis)?,
        ),
        other => {
            return Err(format!(
                "shape of the earth {other} is not in code table 3.2"
            ));
        }
    };
    match major == minor {
        true => Ok(format!("+R={major}")),
        false => Ok(format!("+a={major} +b={minor}")),
    }
}

fn given_axis(axis: &ScaledValue<u8, u32>) -> core::result::Result<f64, String> {
    if axis.scale_factor == u8::MAX || axis.scaled_value == u32::MAX {
        return Err("the shape of the earth gives no radius".into());
    }
    let length = f64::from(axis.scaled_value) / 10_f64.powi(i32::from(axis.scale_factor));
    // degrib reads an axis shorter than 6400 as kilometres, whatever unit the shape names
    Ok(match length < 6400.0 {
        true => length * 1000.0,
        false => length,
    })
}
