use std::collections::BTreeMap;
use std::io::Read;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use hdf5_reader::error::Error::DecompressionError;
use hdf5_reader::{DEFAULT_MAX_CHUNK_BYTES, FilterRegistry};
use netcdf_reader::unpack::SignParams;
use netcdf_reader::{
    BlockCacheStorage, NcAttrValue, NcFile, NcGroup, NcOpenOptions, NcSliceInfo, NcSliceInfoElem,
    NcType, NcVariable, RangeRequestStorage,
};
use projicio_core::iso19111::{self, CfAttributeValue};
use terrano_core::RangeRead;

use crate::caps::{Crs, Dtype, ValueKind};
use crate::elements::RemoteRange;
use crate::elements::cf_calendar::{CalendarDate, CfCalendar, ReferenceTime};
use crate::elements::square_grid::StoredRaster;
use crate::elements::stac::{format_rfc3339, parse_rfc3339};
use crate::elements::stored_grid::{
    CELL_TOLERANCE, DataVersion, FULL_TURN_DEGREES, GridArray, GridArraySrc, Packing, StoredBlocks,
    StoredGrid, north_up_extent,
};
use crate::elements::zarr::decode_zstd;
use crate::error::{Error, Result};
use crate::window::TimeInterval;

const GREGORIAN_START: &str = "1582-10-15T00:00:00Z";

// hdf5-reader reads metadata a few hundred bytes at a time, one http request each without this cache
const HTTP_BLOCK_BYTES: usize = 64 << 10;
const HTTP_BLOCK_COUNT: usize = 512;

pub enum NetcdfFile {
    Path(PathBuf),
    Url(String),
}

pub struct NetcdfLayer {
    pub variable: String,
    pub select: BTreeMap<String, usize>,
    pub crs: Option<Crs>,
    pub datetime: Option<TimeInterval>,
    pub value_kind: ValueKind,
}

pub type NetcdfSrc = GridArraySrc<NetcdfBlocks>;

pub struct NetcdfBlocks {
    file: NcFile,
    variable: String,
    signedness: Option<SignParams>,
}

pub(crate) struct TimeSteps {
    pub(crate) datetime: TimeInterval,
    pub(crate) instants_ms: Vec<Option<i64>>,
}

pub(crate) enum Axis {
    Latitude,
    Longitude,
    ProjectionX,
    ProjectionY,
    Time,
    Other,
}

fn open_options() -> NcOpenOptions {
    // hdf group assigns these ids in its list of registered filters
    const BZIP2_FILTER: u16 = 307;
    const ZSTD_FILTER: u16 = 32015;
    // hdf5-reader passes custom filters no size limit, and a fletcher32 checksum adds 4 bytes to a chunk
    const LARGEST_DECODED_BYTES: u64 = DEFAULT_MAX_CHUNK_BYTES as u64 + 4;
    let mut filters = FilterRegistry::new();
    filters.register(
        BZIP2_FILTER,
        Box::new(|_, encoded, _| {
            let mut decoded = Vec::new();
            bzip2_rs::DecoderReader::new(encoded)
                .take(LARGEST_DECODED_BYTES)
                .read_to_end(&mut decoded)
                .map_err(|e| DecompressionError(format!("bzip2 chunk: {e}")))?;
            Ok(decoded)
        }),
    );
    filters.register(
        ZSTD_FILTER,
        Box::new(|_, encoded, _| {
            decode_zstd(encoded, LARGEST_DECODED_BYTES).map_err(DecompressionError)
        }),
    );
    NcOpenOptions {
        filter_registry: Some(filters),
        ..NcOpenOptions::default()
    }
}

impl GridArraySrc<NetcdfBlocks> {
    // blocking, a url fetches metadata and coordinates here
    pub fn open(file: &NetcdfFile, layer: &NetcdfLayer) -> Result<NetcdfSrc> {
        NetcdfSrc::open_cells(file, layer)?.square_cells()
    }

    // blocking, like open
    pub fn open_cells(file: &NetcdfFile, layer: &NetcdfLayer) -> Result<StoredRaster<NetcdfSrc>> {
        let variable_path = &layer.variable;
        let location = match file {
            NetcdfFile::Path(path) => path.display().to_string(),
            NetcdfFile::Url(url) => url.clone(),
        };
        let label = format!("{location} variable {variable_path}");
        let named = |detail: String| Error::Source(format!("{label}: {detail}"));
        let (netcdf, version, data_version) = match file {
            NetcdfFile::Path(path) => (
                NcFile::open_with_options(path, open_options())
                    .map_err(|e| named(e.to_string()))?,
                String::new(),
                DataVersion::FileStamp(path.clone()),
            ),
            NetcdfFile::Url(url) => {
                let range = RemoteRange::new(url.clone())?;
                let length = range.content_length()?;
                let version = range.version()?;
                let storage = RangeRequestStorage::new(length, move |offset, len| {
                    range
                        .read_range(offset, len as u64)
                        .map_err(|e| std::io::Error::other(e.to_string()).into())
                });
                let cached =
                    BlockCacheStorage::new(Arc::new(storage), HTTP_BLOCK_BYTES, HTTP_BLOCK_COUNT);
                let netcdf = NcFile::from_storage_with_options(Arc::new(cached), open_options())
                    .map_err(|e| named(e.to_string()))?;
                (netcdf, version, DataVersion::InIdentity)
            }
        };
        let root = netcdf.root_group().map_err(|e| named(e.to_string()))?;
        let target = netcdf
            .variable(variable_path)
            .map_err(|e| named(e.to_string()))?;
        if !matches!(
            target.dtype(),
            NcType::Byte
                | NcType::Short
                | NcType::Int
                | NcType::Float
                | NcType::Double
                | NcType::UByte
                | NcType::UShort
                | NcType::UInt
                | NcType::Int64
                | NcType::UInt64
        ) {
            return Err(named(format!(
                "holds {:?}, only integers and floats are read",
                target.dtype()
            )));
        }
        let group_path = variable_path
            .trim_matches('/')
            .rsplit_once('/')
            .map_or("", |(group, _)| group);
        let dimensions: Vec<&str> = target
            .dimensions()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        let sizes: Vec<usize> = target.shape().iter().map(|&size| size as usize).collect();
        let dimension_count = dimensions.len();
        if dimension_count < 2 {
            return Err(named(format!(
                "has {dimension_count} dimensions, a grid needs y and x"
            )));
        }
        let y_name = dimensions[dimension_count - 2];
        let x_name = dimensions[dimension_count - 1];
        let coordinate_of = |dimension: &str| {
            coordinate_variable(root, group_path, dimension)
                .ok_or_else(|| named(format!("dimension {dimension} has no coordinate variable")))
        };
        let (x_path, x_coordinate) = coordinate_of(x_name)?;
        let (y_path, y_coordinate) = coordinate_of(y_name)?;
        let x_is_longitude = match (
            variable_axis(x_coordinate).map_err(named)?,
            variable_axis(y_coordinate).map_err(named)?,
        ) {
            (Axis::Longitude, Axis::Latitude) => true,
            (Axis::ProjectionX, Axis::ProjectionY) => false,
            _ => {
                return Err(named(format!(
                    "the last two dimensions {y_name} and {x_name} are neither latitude and \
                     longitude nor projection y and x"
                )));
            }
        };
        let file_crs = match (&layer.crs, x_is_longitude) {
            (Some(_), _) => None,
            (None, true) => {
                variable_grid_mapping_crs(root, group_path, target, None).map_err(named)?
            }
            (None, false) => {
                // gdal passes importFromCF1 the units only when x and y agree, and importFromCF1 ignores any but these
                let read_units = [
                    "m",
                    "metre",
                    "meter",
                    "km",
                    "US_survey_foot",
                    "US_survey_feet",
                ];
                let units = match (
                    text_attribute(x_coordinate, "units").map_err(named)?,
                    text_attribute(y_coordinate, "units").map_err(named)?,
                ) {
                    (Some(x_units), Some(y_units))
                        if x_units.eq_ignore_ascii_case(&y_units)
                            && read_units.iter().any(|u| u.eq_ignore_ascii_case(&x_units)) =>
                    {
                        Some(x_units)
                    }
                    _ => None,
                };
                variable_grid_mapping_crs(root, group_path, target, units.as_deref())
                    .map_err(named)?
            }
        };
        let crs = match (layer.crs.clone().or(file_crs), x_is_longitude) {
            (Some(crs), _) => crs,
            (None, true) => Crs::wgs84(),
            (None, false) => {
                return Err(named(
                    "has no grid_mapping that gives the crs of its x/y projection coordinates, \
                     pass a crs"
                        .into(),
                ));
            }
        };
        if x_is_longitude && !crs.is_geographic().map_err(|e| named(e.to_string()))? {
            return Err(named(format!(
                "lat/lon coordinates need a geographic crs, not {crs}"
            )));
        }
        let values_of = |path: &str| -> Result<Vec<f64>> {
            Ok(netcdf
                .read_variable_as_f64(path)
                .map_err(|e| named(format!("coordinate {path}: {e}")))?
                .iter()
                .copied()
                .collect())
        };
        let x_values = values_of(&x_path)?;
        let y_values = values_of(&y_path)?;
        let stored =
            regular_grid(x_name, &x_values, y_name, &y_values, x_is_longitude).map_err(named)?;
        let extent = north_up_extent(&stored).map_err(|e| named(e.to_string()))?;

        let leading: Vec<String> = dimensions[..dimension_count - 2]
            .iter()
            .map(|name| name.to_string())
            .collect();
        let time_flags = leading
            .iter()
            .map(
                |dimension| match coordinate_variable(root, group_path, dimension) {
                    Some((_, coordinate)) => Ok(matches!(variable_axis(coordinate)?, Axis::Time)),
                    None => Ok(false),
                },
            )
            .collect::<core::result::Result<Vec<bool>, String>>()
            .map_err(named)?;
        let LeadingIndices {
            time_position,
            fixed_indices,
        } = leading_indices(
            &leading,
            &sizes[..dimension_count - 2],
            &time_flags,
            &layer.select,
        )
        .map_err(named)?;
        let time = match time_pairing(time_position, layer.datetime).map_err(named)? {
            None => None,
            Some((position, datetime)) => {
                let (path, coordinate) = coordinate_of(&leading[position])?;
                let instants_ms = time_instants(
                    coordinate.name(),
                    text_attribute(coordinate, "units")
                        .map_err(named)?
                        .as_deref(),
                    text_attribute(coordinate, "calendar")
                        .map_err(named)?
                        .as_deref(),
                    &values_of(&path)?,
                )
                .map_err(named)?;
                Some(time_steps(datetime, instants_ms).map_err(named)?)
            }
        };
        let signedness = SignParams::from_variable(target);
        let packing = Packing {
            scale_factor: single_number(target, "scale_factor").map_err(named)?,
            add_offset: single_number(target, "add_offset").map_err(named)?,
            missing_values: [
                number_attribute(target, "missing_value").map_err(named)?,
                single_number(target, "_FillValue")
                    .map_err(named)?
                    .into_iter()
                    .collect(),
            ]
            .concat()
            .into_iter()
            .map(|value| declared_value(signedness, value))
            .collect(),
        };
        let packing = match target.dtype() {
            NcType::Float => packing.with_missing_values_as_f32(),
            _ => packing,
        };
        let identity = format!(
            "NetcdfSrc file={location:?} version={version:?} variable={variable_path:?} \
             select={:?} crs={crs:?} value_kind={:?} datetime={:?} metadata={target:?}",
            layer.select, layer.value_kind, layer.datetime
        );
        let target_path = variable_path.clone();
        Ok(GridArraySrc::stored(
            GridArray {
                label,
                blocks: NetcdfBlocks {
                    file: netcdf,
                    variable: target_path,
                    signedness,
                },
                grid: stored,
                extent,
                crs,
                value_kind: layer.value_kind,
                dtype: Dtype::F64,
                packing,
                fixed_indices,
                time_position,
            },
            time,
            identity,
            data_version,
        ))
    }
}

fn declared_value(signedness: Option<SignParams>, stored: f64) -> f64 {
    // netcdf's _Unsigned attribute says how the bits of a stored integer are read
    signedness.map_or(stored, |signedness| signedness.reinterpret(stored))
}

impl StoredBlocks for NetcdfBlocks {
    fn read_block(&self, subset: &[Range<usize>]) -> core::result::Result<Vec<f64>, String> {
        let selection = NcSliceInfo {
            selections: subset
                .iter()
                .map(|range| NcSliceInfoElem::Slice {
                    start: range.start as u64,
                    end: range.end as u64,
                    step: 1,
                })
                .collect(),
        };
        let values = self
            .file
            .read_variable_slice_as_f64(&self.variable, &selection)
            .map_err(|e| e.to_string())?;
        Ok(values
            .iter()
            .map(|&value| declared_value(self.signedness, value))
            .collect())
    }
}

pub(crate) fn step_in(instants_ms: &[Option<i64>], interval: TimeInterval) -> Option<usize> {
    instants_ms
        .iter()
        .enumerate()
        .filter_map(|(step, instant)| Some(((*instant)?, step)))
        .filter(|(instant, _)| (interval.start_ms..interval.end_ms).contains(instant))
        .max()
        .map(|(_, step)| step)
}

pub(crate) fn coordinate_axis(
    name: &str,
    standard_name: Option<&str>,
    units: Option<&str>,
) -> Axis {
    if let Some(axis) = standard_name.and_then(|standard_name| match standard_name {
        "latitude" => Some(Axis::Latitude),
        "longitude" => Some(Axis::Longitude),
        "projection_x_coordinate" => Some(Axis::ProjectionX),
        "projection_y_coordinate" => Some(Axis::ProjectionY),
        "time" => Some(Axis::Time),
        _ => None,
    }) {
        return axis;
    }
    if let Some(units) = units {
        // cf conventions section 4.1 lists these spellings
        match units {
            "degrees_north" | "degree_north" | "degree_N" | "degrees_N" | "degreeN"
            | "degreesN" => return Axis::Latitude,
            "degrees_east" | "degree_east" | "degree_E" | "degrees_E" | "degreeE" | "degreesE" => {
                return Axis::Longitude;
            }
            _ if units.contains(" since ") => return Axis::Time,
            _ => {}
        }
    }
    match name.to_ascii_lowercase().as_str() {
        "lat" | "latitude" => Axis::Latitude,
        "lon" | "longitude" => Axis::Longitude,
        "x" => Axis::ProjectionX,
        "y" => Axis::ProjectionY,
        _ => Axis::Other,
    }
}

pub(crate) fn regular_grid(
    x_name: &str,
    x_values: &[f64],
    y_name: &str,
    y_values: &[f64],
    x_is_longitude: bool,
) -> core::result::Result<StoredGrid, String> {
    let (first_column_x, column_step) = regular_axis(x_name, x_values)?;
    let (first_row_y, row_step) = regular_axis(y_name, y_values)?;
    let (cell_width, row_height) = (column_step.abs(), row_step.abs());
    let longest_side = x_values.len().max(y_values.len()) as f64;
    let square = (cell_width - row_height).abs() * longest_side <= CELL_TOLERANCE * cell_width;
    Ok(StoredGrid {
        columns: x_values.len(),
        rows: y_values.len(),
        cell_width,
        cell_height: if square { cell_width } else { row_height },
        first_column_x,
        first_row_y,
        columns_run_west: column_step < 0.0,
        rows_run_north: row_step > 0.0,
        longitude_turn: x_is_longitude.then_some(FULL_TURN_DEGREES),
    })
}

pub(crate) struct LeadingIndices {
    pub(crate) time_position: Option<usize>,
    pub(crate) fixed_indices: Vec<usize>,
}

pub(crate) fn leading_indices(
    leading: &[String],
    sizes: &[usize],
    time_flags: &[bool],
    select: &BTreeMap<String, usize>,
) -> core::result::Result<LeadingIndices, String> {
    let mut time_position = None;
    let mut fixed_indices = vec![0usize; leading.len()];
    for (position, dimension) in leading.iter().enumerate() {
        if time_flags[position] {
            if time_position.is_some() {
                return Err("has two time dimensions".into());
            }
            time_position = Some(position);
            continue;
        }
        let index = *select.get(dimension).ok_or_else(|| {
            format!(
                "has a {dimension} dimension of size {}, name an index for it in select",
                sizes[position]
            )
        })?;
        if index >= sizes[position] {
            return Err(format!(
                "select {dimension} = {index} is past the dimension's size {}",
                sizes[position]
            ));
        }
        fixed_indices[position] = index;
    }
    for name in select.keys() {
        let selectable = leading
            .iter()
            .enumerate()
            .any(|(position, dimension)| dimension == name && time_position != Some(position));
        if !selectable {
            return Err(format!(
                "select names {name}, which is not a dimension besides time, y and x"
            ));
        }
    }
    Ok(LeadingIndices {
        time_position,
        fixed_indices,
    })
}

pub(crate) fn time_pairing(
    time_position: Option<usize>,
    datetime: Option<TimeInterval>,
) -> core::result::Result<Option<(usize, TimeInterval)>, String> {
    match (time_position, datetime) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err("has no time dimension for the layer's datetime".into()),
        (Some(_), None) => {
            Err("has a time dimension, the layer needs datetime = \"start/end\"".into())
        }
        (Some(position), Some(datetime)) => Ok(Some((position, datetime))),
    }
}

pub(crate) fn time_steps(
    datetime: TimeInterval,
    instants_ms: Vec<Option<i64>>,
) -> core::result::Result<TimeSteps, String> {
    let dated: Vec<i64> = instants_ms.iter().copied().flatten().collect();
    let (Some(first), Some(last)) = (dated.first(), dated.last()) else {
        return Err("has no time steps on dates the gregorian calendar has".into());
    };
    if step_in(&instants_ms, datetime).is_none() {
        return Err(format!(
            "datetime {} holds no time step, the file runs {} to {}",
            datetime.to_stac_datetime(),
            format_rfc3339(*first),
            format_rfc3339(*last)
        ));
    }
    Ok(TimeSteps {
        datetime,
        instants_ms,
    })
}

fn regular_axis(name: &str, values: &[f64]) -> core::result::Result<(f64, f64), String> {
    if values.len() < 2 {
        return Err(format!("coordinate {name} has {} values", values.len()));
    }
    let first = values[0];
    let step = (values[values.len() - 1] - first) / (values.len() - 1) as f64;
    if !step.is_finite() || step == 0.0 {
        return Err(format!("coordinate {name} has no spacing"));
    }
    let irregular = values
        .iter()
        .enumerate()
        .any(|(i, v)| (v - (first + i as f64 * step)).abs() > CELL_TOLERANCE * step.abs());
    if irregular {
        return Err(format!("coordinate {name} is not regularly spaced"));
    }
    Ok((first, step))
}

pub(crate) fn time_instants(
    name: &str,
    units: Option<&str>,
    calendar: Option<&str>,
    values: &[f64],
) -> core::result::Result<Vec<Option<i64>>, String> {
    let units = units.ok_or_else(|| format!("time coordinate {name} has no units"))?;
    let (unit_ms, reference) = parse_time_units(units)?;
    let calendar = CfCalendar::from_attribute(calendar)?;
    if !calendar.has_date(reference.date) {
        return Err(format!(
            "time units {units:?} start on a date that is not in the calendar"
        ));
    }
    const LARGEST_ELAPSED_MS: f64 = (i64::MAX / 2) as f64;
    if let Some(bad) = values
        .iter()
        .find(|v| !v.is_finite() || (*v * unit_ms).abs() > LARGEST_ELAPSED_MS)
    {
        return Err(format!("time coordinate holds {bad}"));
    }
    let instants: Vec<Option<i64>> = values
        .iter()
        .map(|v| calendar.gregorian_instant_ms(reference, (v * unit_ms).round() as i64))
        .collect();
    let gregorian_start = parse_rfc3339(GREGORIAN_START).map_err(|e| e.to_string())?;
    let reaches_julian_dates = instants
        .iter()
        .chain([&calendar.gregorian_instant_ms(reference, 0)])
        .flatten()
        .any(|instant| *instant < gregorian_start);
    if matches!(calendar, CfCalendar::Standard) && reaches_julian_dates {
        return Err(format!(
            "time units {units:?} reach before {GREGORIAN_START}, where the standard calendar is julian"
        ));
    }
    Ok(instants)
}

fn parse_time_units(units: &str) -> core::result::Result<(f64, ReferenceTime), String> {
    let invalid = || format!("time units {units:?} are not \"<unit> since <date> <time>\"");
    let (unit, reference) = units.split_once(" since ").ok_or_else(invalid)?;
    let unit_ms = match unit.trim().to_ascii_lowercase().as_str() {
        "days" | "day" | "d" => 86_400_000.0,
        "hours" | "hour" | "hr" | "h" => 3_600_000.0,
        "minutes" | "minute" | "min" => 60_000.0,
        "seconds" | "second" | "sec" | "s" => 1_000.0,
        other => {
            return Err(format!(
                "time unit {other:?} is not days, hours, minutes or seconds"
            ));
        }
    };
    let mut parts = reference.split([' ', 'T']).filter(|part| !part.is_empty());
    let date = parts.next().ok_or_else(invalid)?;
    let time = parts.next().unwrap_or("00:00:00");
    let zone = parts.next();
    if parts.next().is_some()
        || !matches!(zone, None | Some("Z" | "UTC" | "GMT" | "+00:00" | "+0:00"))
    {
        return Err(invalid());
    }
    let time = time.strip_suffix('Z').unwrap_or(time);
    let number = |text: &str| match !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
        true => text.parse::<u32>().ok(),
        false => None,
    };
    let mut date_parts = date.split('-').map(number);
    let mut time_parts = time.split(':');
    let (year, month, day) = match (
        date_parts.next(),
        date_parts.next(),
        date_parts.next(),
        date_parts.next(),
    ) {
        (Some(Some(y)), Some(Some(m)), Some(Some(d)), None) => (y, m, d),
        _ => return Err(invalid()),
    };
    let hour = time_parts.next().and_then(number).ok_or_else(invalid)?;
    let minute = time_parts.next().and_then(number).ok_or_else(invalid)?;
    let seconds = time_parts.next().unwrap_or("0");
    if time_parts.next().is_some() {
        return Err(invalid());
    }
    let (whole_seconds, fraction) = seconds.split_once('.').unwrap_or((seconds, ""));
    let whole_seconds = number(whole_seconds).ok_or_else(invalid)?;
    let fraction = match fraction {
        "" => String::new(),
        digits if number(digits).is_some() => format!(".{digits}"),
        _ => return Err(invalid()),
    };
    if year > 9999 {
        return Err(invalid());
    }
    let first_day_rfc3339 =
        format!("1970-01-01T{hour:02}:{minute:02}:{whole_seconds:02}{fraction}Z");
    let reference = ReferenceTime {
        date: CalendarDate {
            year: i64::from(year),
            month: i64::from(month),
            day: i64::from(day),
        },
        ms_of_day: parse_rfc3339(&first_day_rfc3339).map_err(|_| invalid())?,
    };
    Ok((unit_ms, reference))
}

pub(crate) fn grid_mapping_crs(
    name: &str,
    attributes: &BTreeMap<String, CfAttributeValue>,
    projection_coordinate_units: Option<&str>,
) -> core::result::Result<Option<Crs>, String> {
    let named = |detail: String| format!("grid mapping {name}: {detail}");
    let crs = match iso19111::Crs::from_cf_grid_mapping(attributes, projection_coordinate_units) {
        Ok(crs) => crs,
        // gdal's netcdf and zarr drivers keep no crs when importFromCF1 or importFromWkt fails
        Err(
            projicio_core::Error::InvalidCfGridMapping(_) | projicio_core::Error::InvalidWkt(_),
        ) => {
            return Ok(None);
        }
        Err(e) => return Err(named(e.to_string())),
    };
    Crs::from_projicio(&crs)
        .map(Some)
        .map_err(|e| named(e.to_string()))
}

fn coordinate_variable<'a>(
    root: &'a NcGroup,
    group_path: &str,
    dimension: &str,
) -> Option<(String, &'a NcVariable)> {
    // netcdf-4 lets a variable use a dimension, and its coordinate variable, from any enclosing group
    let mut path = group_path;
    loop {
        if let Some(coordinate) = root.group(path)?.coordinate_variable(dimension) {
            let coordinate_path = match path {
                "" => dimension.to_string(),
                _ => format!("{path}/{dimension}"),
            };
            return Some((coordinate_path, coordinate));
        }
        if path.is_empty() {
            return None;
        }
        path = path.rsplit_once('/').map_or("", |(parent, _)| parent);
    }
}

fn variable_axis(coordinate: &NcVariable) -> core::result::Result<Axis, String> {
    Ok(coordinate_axis(
        coordinate.name(),
        text_attribute(coordinate, "standard_name")?.as_deref(),
        text_attribute(coordinate, "units")?.as_deref(),
    ))
}

fn variable_grid_mapping_crs(
    root: &NcGroup,
    group_path: &str,
    variable: &NcVariable,
    projection_coordinate_units: Option<&str>,
) -> core::result::Result<Option<Crs>, String> {
    let Some(name) = text_attribute(variable, "grid_mapping")? else {
        return Ok(None);
    };
    // gdal's NCDFResolveVar finds no variable and SetProjectionFromVar goes on without a crs
    let Some(grid_mapping) = root
        .group(group_path)
        .and_then(|group| group.variable(&name))
        .or_else(|| root.variable(&name))
    else {
        return Ok(None);
    };
    let attributes: BTreeMap<String, CfAttributeValue> = grid_mapping
        .attributes()
        .iter()
        .filter_map(|attribute| {
            Some((
                attribute.name.clone(),
                cf_attribute_value(&attribute.value)?,
            ))
        })
        .collect();
    grid_mapping_crs(&name, &attributes, projection_coordinate_units)
}

fn cf_attribute_value(value: &NcAttrValue) -> Option<CfAttributeValue> {
    // gdal's NCDFGetAttr1 prints a float attribute with %.8g and a double with %.16g, and importFromCF1 reads that text
    let printed = |value: f64, significant_digits: usize| -> f64 {
        format!("{:.*e}", significant_digits - 1, value)
            .parse()
            .expect("rust parses the exponent form it prints")
    };
    let numbers = match value {
        NcAttrValue::Floats(values) => values.iter().map(|&v| printed(f64::from(v), 8)).collect(),
        NcAttrValue::Doubles(values) => values.iter().map(|&v| printed(v, 16)).collect(),
        other => match other.as_string() {
            Some(text) => return Some(CfAttributeValue::Text(text)),
            None => other.as_f64_vec()?,
        },
    };
    Some(CfAttributeValue::Numbers(numbers))
}

fn text_attribute(
    variable: &NcVariable,
    name: &str,
) -> core::result::Result<Option<String>, String> {
    match variable.attribute(name) {
        None => Ok(None),
        Some(attribute) => attribute
            .value
            .as_string()
            .map(Some)
            .ok_or_else(|| format!("{} attribute {name} is not text", variable.name())),
    }
}

fn number_attribute(variable: &NcVariable, name: &str) -> core::result::Result<Vec<f64>, String> {
    match variable.attribute(name) {
        None => Ok(Vec::new()),
        Some(attribute) => attribute
            .value
            .as_f64_vec()
            .ok_or_else(|| format!("{} attribute {name} is not a number", variable.name())),
    }
}

fn single_number(variable: &NcVariable, name: &str) -> core::result::Result<Option<f64>, String> {
    match number_attribute(variable, name)?.as_slice() {
        [] => Ok(None),
        [value] => Ok(Some(*value)),
        values => Err(format!(
            "attribute {name} of {} holds {} values, CF packing takes one",
            variable.name(),
            values.len()
        )),
    }
}
