use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::stac::parse_rfc3339;
use geoplumb::elements::{NetcdfFile, NetcdfLayer, NetcdfSrc, Reproject};
use geoplumb::tile::{XyzTile, render_tile_at};
use geoplumb::{Bbox, Crs, Engine, Graph, RasterChunk, TimeInterval, WindowReq};
use projicio_core::Coord3d;

enum Values {
    Short(Vec<i16>),
    Float(Vec<f32>),
    Double(Vec<f64>),
}

impl Values {
    fn nc_type(&self) -> u32 {
        match self {
            Values::Short(_) => 3,
            Values::Float(_) => 5,
            Values::Double(_) => 6,
        }
    }

    fn bytes(&self) -> Vec<u8> {
        match self {
            Values::Short(v) => v.iter().flat_map(|x| x.to_be_bytes()).collect(),
            Values::Float(v) => v.iter().flat_map(|x| x.to_be_bytes()).collect(),
            Values::Double(v) => v.iter().flat_map(|x| x.to_be_bytes()).collect(),
        }
    }
}

enum Attribute {
    Text(&'static str),
    Short(i16),
    Float(f32),
    Double(f64),
}

struct Variable {
    name: &'static str,
    dimensions: Vec<u32>,
    attributes: Vec<(&'static str, Attribute)>,
    values: Values,
}

fn put_name(out: &mut Vec<u8>, name: &str) {
    out.extend((name.len() as u32).to_be_bytes());
    out.extend(name.as_bytes());
    pad(out);
}

fn pad(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn classic_netcdf(
    dimensions: &[(&str, usize)],
    record_dimension: Option<u32>,
    variables: &[Variable],
) -> Vec<u8> {
    // the unlimited dimension's size in `dimensions` is the record count
    let record_count = record_dimension.map_or(0, |d| dimensions[d as usize].1);
    let is_record = |v: &Variable| {
        record_dimension.is_some() && v.dimensions.first() == record_dimension.as_ref()
    };
    let mut out = b"CDF\x01".to_vec();
    out.extend((record_count as u32).to_be_bytes());
    out.extend(10u32.to_be_bytes());
    out.extend((dimensions.len() as u32).to_be_bytes());
    for (index, (name, size)) in dimensions.iter().enumerate() {
        put_name(&mut out, name);
        let stored = if Some(index as u32) == record_dimension {
            0
        } else {
            *size
        };
        out.extend((stored as u32).to_be_bytes());
    }
    out.extend([0u8; 8]);
    out.extend(11u32.to_be_bytes());
    out.extend((variables.len() as u32).to_be_bytes());
    let mut begin_positions = Vec::new();
    for variable in variables {
        put_name(&mut out, variable.name);
        out.extend((variable.dimensions.len() as u32).to_be_bytes());
        for dimension in &variable.dimensions {
            out.extend(dimension.to_be_bytes());
        }
        match variable.attributes.len() {
            0 => out.extend([0u8; 8]),
            count => {
                out.extend(12u32.to_be_bytes());
                out.extend((count as u32).to_be_bytes());
            }
        }
        for (name, attribute) in &variable.attributes {
            put_name(&mut out, name);
            let (nc_type, count, bytes) = match attribute {
                Attribute::Text(text) => (2u32, text.len(), text.as_bytes().to_vec()),
                Attribute::Short(v) => (3, 1, v.to_be_bytes().to_vec()),
                Attribute::Float(v) => (5, 1, v.to_be_bytes().to_vec()),
                Attribute::Double(v) => (6, 1, v.to_be_bytes().to_vec()),
            };
            out.extend(nc_type.to_be_bytes());
            out.extend((count as u32).to_be_bytes());
            out.extend(bytes);
            pad(&mut out);
        }
        out.extend(variable.values.nc_type().to_be_bytes());
        out.extend(0u32.to_be_bytes());
        begin_positions.push(out.len());
        out.extend(0u32.to_be_bytes());
    }
    let mut begins = vec![0usize; variables.len()];
    for (index, variable) in variables.iter().enumerate() {
        if !is_record(variable) {
            begins[index] = out.len();
            out.extend(variable.values.bytes());
            pad(&mut out);
        }
    }
    let records: Vec<usize> = (0..variables.len())
        .filter(|i| is_record(&variables[*i]))
        .collect();
    let single = records.len() == 1;
    let record_start = out.len();
    let mut within_record = 0;
    for &index in &records {
        begins[index] = record_start + within_record;
        let slab = variables[index].values.bytes().len() / record_count;
        within_record += if single {
            slab
        } else {
            slab.next_multiple_of(4)
        };
    }
    for record in 0..record_count {
        for &index in &records {
            let bytes = variables[index].values.bytes();
            let slab = bytes.len() / record_count;
            out.extend(&bytes[record * slab..(record + 1) * slab]);
            if !single {
                pad(&mut out);
            }
        }
    }
    for (position, begin) in begin_positions.into_iter().zip(begins) {
        out[position..position + 4].copy_from_slice(&(begin as u32).to_be_bytes());
    }
    out
}

fn write(dir: &Path, bytes: &[u8]) -> PathBuf {
    let path = dir.join("fixture.nc");
    std::fs::write(&path, bytes).unwrap();
    path
}

fn coordinate(
    name: &'static str,
    dimension: u32,
    units: &'static str,
    values: Vec<f32>,
) -> Variable {
    Variable {
        name,
        dimensions: vec![dimension],
        attributes: vec![("units", Attribute::Text(units))],
        values: Values::Float(values),
    }
}

fn open_netcdf(
    path: impl AsRef<Path>,
    variable: &str,
    select: &BTreeMap<String, usize>,
    crs: Option<Crs>,
    datetime: Option<TimeInterval>,
) -> geoplumb::Result<NetcdfSrc> {
    NetcdfSrc::open(
        &NetcdfFile::Path(path.as_ref().to_path_buf()),
        &NetcdfLayer {
            variable: variable.into(),
            select: select.clone(),
            crs,
            datetime,
            value_kind: ValueKind::Continuous,
        },
    )
}

fn request(bbox: Bbox, resolution: f64, time: Option<TimeInterval>) -> WindowReq {
    WindowReq {
        bbox,
        resolution,
        time,
    }
}

async fn read(src: &NetcdfSrc, req: &WindowReq) -> RasterChunk {
    src.read(req).await.unwrap().into_raster().unwrap()
}

fn interval(start: &str, end: &str) -> TimeInterval {
    TimeInterval::new(parse_rfc3339(start).unwrap(), parse_rfc3339(end).unwrap())
}

fn assert_values(chunk: &RasterChunk, expected: &[f64]) {
    let actual = chunk.bands.bands()[0].to_raster().unwrap();
    let actual = actual.data();
    assert_eq!(actual.len(), expected.len());
    for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert!(
            (a.is_nan() && e.is_nan()) || (a - e).abs() < 1e-9,
            "pixel {i}: read {a}, expected {e}"
        );
    }
}

#[tokio::test]
async fn south_to_north_rows_flip_and_longitudes_past_180_rotate() {
    // stored rows run south to north, columns 45, 135, 225 and 315 east
    let stored: Vec<f32> = (0..2)
        .flat_map(|row| (0..4).map(move |column| (10 * row + column) as f32))
        .collect();
    let bytes = classic_netcdf(
        &[("lat", 2), ("lon", 4)],
        None,
        &[
            coordinate("lat", 0, "degrees_north", vec![-45.0, 45.0]),
            coordinate("lon", 1, "degrees_east", vec![45.0, 135.0, 225.0, 315.0]),
            Variable {
                name: "sst",
                dimensions: vec![0, 1],
                attributes: vec![],
                values: Values::Float(stored),
            },
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    let src = open_netcdf(
        write(dir.path(), &bytes),
        "sst",
        &BTreeMap::new(),
        None,
        None,
    )
    .unwrap();
    let grid = src.grid();
    assert_eq!(
        (grid.origin_x, grid.origin_y, grid.base_resolution),
        (-180.0, 90.0, 90.0)
    );
    assert!(!src.time_varying());
    let chunk = read(
        &src,
        &request(Bbox::new(-180.0, -90.0, 180.0, 90.0), 90.0, None),
    )
    .await;
    assert_eq!(chunk.crs, Crs::wgs84());
    // north row first, columns from -135 east: stored 225, 315, 45, 135
    assert_values(&chunk, &[12.0, 13.0, 10.0, 11.0, 2.0, 3.0, 0.0, 1.0]);
}

#[tokio::test]
async fn an_unsigned_attribute_reads_the_stored_bits_and_the_fill_as_unsigned() {
    let bytes = classic_netcdf(
        &[("lat", 2), ("lon", 2)],
        None,
        &[
            coordinate("lat", 0, "degrees_north", vec![45.0, 44.0]),
            coordinate("lon", 1, "degrees_east", vec![7.0, 8.0]),
            Variable {
                name: "classes",
                dimensions: vec![0, 1],
                attributes: vec![
                    ("_Unsigned", Attribute::Text("true")),
                    ("_FillValue", Attribute::Short(-2)),
                ],
                values: Values::Short(vec![1, i16::MIN, -1, -2]),
            },
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), &bytes);
    let src = open_netcdf(path, "classes", &BTreeMap::new(), None, None).unwrap();
    let chunk = read(&src, &request(Bbox::new(6.5, 43.5, 8.5, 45.5), 1.0, None)).await;
    assert_values(&chunk, &[1.0, 32768.0, 65535.0, f64::NAN]);
}

#[tokio::test]
async fn double_fill_attributes_mask_float_cells() {
    let bytes = classic_netcdf(
        &[("lat", 2), ("lon", 2)],
        None,
        &[
            coordinate("lat", 0, "degrees_north", vec![45.0, 44.0]),
            coordinate("lon", 1, "degrees_east", vec![7.0, 8.0]),
            Variable {
                name: "sst",
                dimensions: vec![0, 1],
                attributes: vec![
                    ("missing_value", Attribute::Double(1e20)),
                    ("_FillValue", Attribute::Double(-999.9)),
                ],
                values: Values::Float(vec![1.5, 1e20, -999.9, 2.5]),
            },
        ],
    );
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), &bytes);
    let src = open_netcdf(path, "sst", &BTreeMap::new(), None, None).unwrap();
    let chunk = read(&src, &request(Bbox::new(6.5, 43.5, 8.5, 45.5), 1.0, None)).await;
    assert_values(&chunk, &[1.5, f64::NAN, f64::NAN, 2.5]);
}

const PACKED_FILL: i16 = -32767;
const PACKED_MISSING: i16 = -1;

fn packed_time_series() -> Vec<u8> {
    // t2m's nine shorts per record pad to twenty bytes beside the time record variable
    let mut packed = Vec::new();
    for step in 0..3i16 {
        for cell in 0..9i16 {
            packed.push(match (step, cell) {
                (1, 4) => PACKED_FILL,
                (2, 8) => PACKED_MISSING,
                _ => step * 100 + cell,
            });
        }
    }
    classic_netcdf(
        &[("time", 3), ("lat", 3), ("lon", 3)],
        Some(0),
        &[
            coordinate("lat", 1, "degrees_north", vec![50.0, 40.0, 30.0]),
            coordinate("lon", 2, "degrees_east", vec![-10.0, 0.0, 10.0]),
            Variable {
                name: "time",
                dimensions: vec![0],
                attributes: vec![
                    ("units", Attribute::Text("hours since 2024-01-01 00:00:00")),
                    ("calendar", Attribute::Text("standard")),
                ],
                values: Values::Double(vec![0.0, 6.0, 12.0]),
            },
            Variable {
                name: "t2m",
                dimensions: vec![0, 1, 2],
                attributes: vec![
                    ("scale_factor", Attribute::Float(0.5)),
                    ("add_offset", Attribute::Float(100.0)),
                    ("_FillValue", Attribute::Short(PACKED_FILL)),
                    ("missing_value", Attribute::Short(PACKED_MISSING)),
                ],
                values: Values::Short(packed),
            },
        ],
    )
}

fn unpacked(step: i16) -> Vec<f64> {
    (0..9i16)
        .map(|cell| match (step, cell) {
            (1, 4) | (2, 8) => f64::NAN,
            _ => f64::from(step * 100 + cell) * 0.5 + 100.0,
        })
        .collect()
}

#[tokio::test]
async fn packed_time_steps_resolve_per_pull_interval() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), &packed_time_series());
    let day = interval("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z");
    let src = open_netcdf(&path, "t2m", &BTreeMap::new(), None, Some(day)).unwrap();
    assert!(src.time_varying());
    let hour = 3_600_000;
    let start = parse_rfc3339("2024-01-01T00:00:00Z").unwrap();
    assert_eq!(
        src.step_instants_ms(),
        &[start, start + 6 * hour, start + 12 * hour]
    );
    let bbox = Bbox::new(-15.0, 25.0, 15.0, 55.0);

    // the layer's own interval holds every step, the last one wins
    assert_values(&read(&src, &request(bbox, 10.0, None)).await, &unpacked(2));
    let around_six = interval("2024-01-01T05:00:00Z", "2024-01-01T07:00:00Z");
    assert_values(
        &read(&src, &request(bbox, 10.0, Some(around_six))).await,
        &unpacked(1),
    );
    let first_two = interval("2024-01-01T00:00:00Z", "2024-01-01T07:00:00Z");
    assert_values(
        &read(&src, &request(bbox, 10.0, Some(first_two))).await,
        &unpacked(1),
    );
    let first = interval("2024-01-01T00:00:00Z", "2024-01-01T06:00:00Z");
    assert_values(
        &read(&src, &request(bbox, 10.0, Some(first))).await,
        &unpacked(0),
    );
    let february = interval("2024-02-01T00:00:00Z", "2024-02-02T00:00:00Z");
    let empty = read(&src, &request(bbox, 10.0, Some(february))).await;
    assert_values(&empty, &[f64::NAN; 9]);
}

fn daily_steps(units: &'static str, calendar: &'static str, days: &[f64]) -> Vec<u8> {
    let steps = days.len();
    classic_netcdf(
        &[("time", steps), ("lat", 2), ("lon", 2)],
        Some(0),
        &[
            coordinate("lat", 1, "degrees_north", vec![1.5, 0.5]),
            coordinate("lon", 2, "degrees_east", vec![0.5, 1.5]),
            Variable {
                name: "time",
                dimensions: vec![0],
                attributes: vec![
                    ("units", Attribute::Text(units)),
                    ("calendar", Attribute::Text(calendar)),
                ],
                values: Values::Double(days.to_vec()),
            },
            Variable {
                name: "t2m",
                dimensions: vec![0, 1, 2],
                attributes: vec![],
                values: Values::Double((0..steps).flat_map(|step| [step as f64; 4]).collect()),
            },
        ],
    )
}

fn open_daily(bytes: &[u8]) -> geoplumb::Result<(tempfile::TempDir, NetcdfSrc)> {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), bytes);
    let years = interval("1800-01-01T00:00:00Z", "2100-01-01T00:00:00Z");
    let src = open_netcdf(&path, "t2m", &BTreeMap::new(), None, Some(years))?;
    Ok((dir, src))
}

#[test]
fn calendars_date_their_steps_as_cftime_does() {
    // cftime 1.6.6.1 num2date gives these dates, and its change_calendar the gregorian ones for julian
    let cases: [(&str, &str, &[f64], &[&str]); 8] = [
        (
            "noleap",
            "days since 2000-02-27",
            &[1.0, 2.0, 367.0],
            &["2000-02-28", "2000-03-01", "2001-03-01"],
        ),
        (
            "365_day",
            "days since 1850-01-01",
            &[0.0, 54_809.0],
            &["1850-01-01", "2000-03-01"],
        ),
        (
            "360_day",
            "days since 2000-02-28",
            &[0.0, 1.0, 2.0, 3.0],
            &["2000-02-28", "2000-02-29", "2000-03-01"],
        ),
        (
            "360_day",
            "days since 2001-02-30",
            &[-2.0, -1.0, 0.0, 1.0, 301.0],
            &["2001-02-28", "2001-03-01", "2002-01-01"],
        ),
        (
            "all_leap",
            "days since 2001-02-28",
            &[0.0, 1.0, 2.0],
            &["2001-02-28", "2001-03-01"],
        ),
        (
            "366_day",
            "days since 2000-01-01",
            &[59.0, 60.0, 366.0],
            &["2000-02-29", "2000-03-01", "2001-01-01"],
        ),
        (
            "julian",
            "days since 1900-02-28",
            &[0.0, 1.0, 2.0],
            &["1900-03-12", "1900-03-13", "1900-03-14"],
        ),
        (
            "julian",
            "days since 0001-01-01",
            &[730_121.0],
            &["2000-01-01"],
        ),
    ];
    for (calendar, units, days, expected) in cases {
        let (_dir, src) = open_daily(&daily_steps(units, calendar, days)).unwrap();
        let expected: Vec<i64> = expected
            .iter()
            .map(|date| parse_rfc3339(&format!("{date}T00:00:00Z")).unwrap())
            .collect();
        assert_eq!(src.step_instants_ms(), expected, "{calendar} {units}");
    }
}

#[tokio::test]
async fn a_360_day_step_on_february_30_is_in_no_interval() {
    // steps 0 to 3 are february 28, 29 and 30 and march 1
    let (_dir, src) = open_daily(&daily_steps(
        "days since 2001-02-28",
        "360_day",
        &[0.0, 1.0, 2.0, 3.0],
    ))
    .unwrap();
    let bbox = Bbox::new(0.0, 0.0, 2.0, 2.0);
    for (start, end, step) in [
        ("2001-02-28T00:00:00Z", "2001-03-01T00:00:00Z", 0.0),
        ("2001-03-01T00:00:00Z", "2001-03-02T00:00:00Z", 3.0),
        ("2001-03-02T00:00:00Z", "2001-03-03T00:00:00Z", f64::NAN),
    ] {
        let chunk = read(&src, &request(bbox, 1.0, Some(interval(start, end)))).await;
        assert_values(&chunk, &[step; 4]);
    }
}

#[test]
fn time_axes_without_a_gregorian_date_or_a_valid_reference_fail() {
    for (calendar, units, days, message) in [
        (
            "noleap",
            "days since 2000-02-29",
            0.0,
            "start on a date that is not in the calendar",
        ),
        (
            "360_day",
            "days since 2000-01-31",
            0.0,
            "start on a date that is not in the calendar",
        ),
        (
            "julian",
            "days since 0000-01-01",
            0.0,
            "start on a date that is not in the calendar",
        ),
        (
            "360_day",
            "days since 2001-02-30",
            0.0,
            "has no time steps on dates the gregorian calendar has",
        ),
        (
            "noleap",
            "days since 2001-01-01",
            9.969_209_968_386_869e36,
            "time coordinate holds",
        ),
        (
            "none",
            "days since 2001-01-01",
            0.0,
            "time calendar none is not read",
        ),
    ] {
        let error = open_daily(&daily_steps(units, calendar, &[days]))
            .err()
            .expect("the time axis fails");
        assert!(error.to_string().contains(message), "{calendar}: {error}");
    }
}

#[test]
fn a_time_dimension_needs_a_datetime() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), &packed_time_series());
    let error = open_netcdf(&path, "t2m", &BTreeMap::new(), None, None)
        .err()
        .expect("open without datetime fails");
    assert!(error.to_string().contains("datetime"), "{error}");
}

fn levelled() -> Vec<u8> {
    let values: Vec<f32> = (0..2)
        .flat_map(|level| (0..4).map(move |cell| (level * 10 + cell) as f32))
        .collect();
    classic_netcdf(
        &[("level", 2), ("lat", 2), ("lon", 2)],
        None,
        &[
            coordinate("level", 0, "hPa", vec![850.0, 500.0]),
            coordinate("lat", 1, "degrees_north", vec![1.0, 0.0]),
            coordinate("lon", 2, "degrees_east", vec![0.0, 1.0]),
            Variable {
                name: "u",
                dimensions: vec![0, 1, 2],
                attributes: vec![],
                values: Values::Float(values),
            },
        ],
    )
}

#[tokio::test]
async fn an_extra_dimension_needs_a_select_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), &levelled());
    let error = open_netcdf(&path, "u", &BTreeMap::new(), None, None)
        .err()
        .expect("open without select fails");
    assert!(error.to_string().contains("level"), "{error}");

    let select = BTreeMap::from([("level".to_string(), 1)]);
    let src = open_netcdf(&path, "u", &select, None, None).unwrap();
    let chunk = read(&src, &request(Bbox::new(-0.5, -0.5, 1.5, 1.5), 1.0, None)).await;
    assert_values(&chunk, &[10.0, 11.0, 12.0, 13.0]);
}

fn global_grid(first_lon: f32, marked_column: usize) -> Vec<u8> {
    let lons: Vec<f32> = (0..360).map(|i| first_lon + i as f32).collect();
    let lats: Vec<f32> = (0..21).map(|i| 10.0 - i as f32).collect();
    let values: Vec<f32> = lats
        .iter()
        .flat_map(|_| (0..360).map(|column| if column == marked_column { 100.0 } else { 0.0 }))
        .collect();
    classic_netcdf(
        &[("lat", 21), ("lon", 360)],
        None,
        &[
            coordinate("lat", 0, "degrees_north", lats),
            coordinate("lon", 1, "degrees_east", lons),
            Variable {
                name: "u",
                dimensions: vec![0, 1],
                attributes: vec![],
                values: Values::Float(values),
            },
        ],
    )
}

#[tokio::test]
async fn a_cell_centred_on_180_serves_both_sides_of_the_antimeridian() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), &global_grid(0.0, 180));
    let src = open_netcdf(&path, "u", &BTreeMap::new(), None, None).unwrap();
    // the cell centred on 180 sits at both ends, so the raster spans -180.5 to 180.5
    assert_eq!(src.grid().origin_x, -180.5);
    let row = read(
        &src,
        &request(Bbox::new(-180.5, -0.5, 180.5, 0.5), 1.0, None),
    )
    .await;
    let values = row.bands.bands()[0].to_raster().unwrap();
    let values = values.data();
    assert_eq!(values.len(), 361);
    assert_eq!((values[0], values[360]), (100.0, 100.0));

    let mut graph = Graph::new();
    let source = graph.add_source(Box::new(src));
    let mercator = graph.add_transform(source, Box::new(Reproject::new(Crs::web_mercator())));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    // zoom 8 tiles 255 and 0 touch 180 from the west and -180 from the east
    let pixel_size = 360.0 / 256.0 / 256.0;
    for (x, lon) in [(255u32, 179.98f64), (0, -179.98)] {
        let tile = render_tile_at(&engine, mercator, XyzTile { z: 8, x, y: 127 }, None)
            .await
            .unwrap();
        let tile_west = -180.0 + f64::from(x) * 256.0 * pixel_size;
        let column = ((lon - tile_west) / pixel_size) as usize;
        let value = tile.bands.bands()[0].to_raster().unwrap().data()[128 * 256 + column];
        assert!(
            value > 90.0,
            "lon {lon}: served {value}, the 180 cell holds 100"
        );
    }
}

#[tokio::test]
async fn a_global_grid_with_edges_on_180_keeps_its_columns() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), &global_grid(0.5, 179));
    let src = open_netcdf(&path, "u", &BTreeMap::new(), None, None).unwrap();
    assert_eq!(src.grid().origin_x, -180.0);
    let row = read(
        &src,
        &request(Bbox::new(-180.0, -0.5, 180.0, 0.5), 1.0, None),
    )
    .await;
    let values = row.bands.bands()[0].to_raster().unwrap();
    let values = values.data();
    assert_eq!(values.len(), 360);
    assert_eq!((values[0], values[359]), (0.0, 100.0));
}

const UTM_32N_WKT: &str = r#"PROJCS["WGS 84 / UTM zone 32N",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],AUTHORITY["EPSG","32632"]]"#;

fn transverse_mercator_attributes() -> Vec<(&'static str, Attribute)> {
    // no epsg code has central meridian 9.5 and false easting 400000
    vec![
        ("grid_mapping_name", Attribute::Text("transverse_mercator")),
        ("longitude_of_central_meridian", Attribute::Double(9.5)),
        ("latitude_of_projection_origin", Attribute::Double(0.0)),
        ("scale_factor_at_central_meridian", Attribute::Float(0.9996)),
        ("false_easting", Attribute::Double(400_000.0)),
        ("false_northing", Attribute::Double(0.0)),
        ("semi_major_axis", Attribute::Double(6_378_137.0)),
        ("inverse_flattening", Attribute::Double(298.257223563)),
    ]
}

fn with_grid_mapping(
    mut variables: Vec<Variable>,
    data_variable: usize,
    grid_mapping: Vec<(&'static str, Attribute)>,
) -> Vec<Variable> {
    variables[data_variable]
        .attributes
        .push(("grid_mapping", Attribute::Text("crs")));
    variables.push(Variable {
        name: "crs",
        dimensions: vec![],
        attributes: grid_mapping,
        values: Values::Short(vec![0]),
    });
    variables
}

fn projected_variables() -> Vec<Variable> {
    // two by two 100 m cells whose south west corner is x 400000, y 0
    vec![
        coordinate("y", 0, "m", vec![150.0, 50.0]),
        coordinate("x", 1, "m", vec![400_050.0, 400_150.0]),
        Variable {
            name: "t",
            dimensions: vec![0, 1],
            attributes: vec![],
            values: Values::Float(vec![1.0, 2.0, 3.0, 4.0]),
        },
    ]
}

fn projected_grid(variables: Vec<Variable>) -> Vec<u8> {
    classic_netcdf(&[("y", 2), ("x", 2)], None, &variables)
}

fn open_t(path: &Path, crs: Option<Crs>) -> geoplumb::Result<NetcdfSrc> {
    open_netcdf(path, "t", &BTreeMap::new(), crs, None)
}

async fn read_projected(src: &NetcdfSrc) -> RasterChunk {
    read(
        src,
        &request(Bbox::new(400_000.0, 0.0, 400_200.0, 200.0), 100.0, None),
    )
    .await
}

fn lon_lat(crs: &Crs, x: f64, y: f64) -> (f64, f64) {
    let to_lon_lat = projicio_core::Transform::new(&crs.transform_input(), "EPSG:4326").unwrap();
    let Coord3d { x: lon, y: lat, .. } = to_lon_lat.convert(Coord3d::new(x, y, 0.0)).unwrap();
    (lon, lat)
}

#[tokio::test]
async fn cf_grid_mapping_attributes_give_a_crs_without_a_code() {
    let dir = tempfile::tempdir().unwrap();
    let variables = with_grid_mapping(projected_variables(), 2, transverse_mercator_attributes());
    let path = write(dir.path(), &projected_grid(variables));
    let src = open_t(&path, None).unwrap();
    let chunk = read_projected(&src).await;
    assert_eq!(chunk.crs.epsg(), None);
    assert!(!chunk.crs.is_geographic().unwrap());
    let (lon, lat) = lon_lat(&chunk.crs, 400_000.0, 0.0);
    assert!(
        (lon - 9.5).abs() < 1e-9 && lat.abs() < 1e-9,
        "the false origin projects to {lon} {lat}"
    );
    assert_values(&chunk, &[1.0, 2.0, 3.0, 4.0]);
}

#[tokio::test]
async fn a_grid_mapping_crs_wkt_with_an_authority_gives_its_code() {
    let dir = tempfile::tempdir().unwrap();
    let variables = with_grid_mapping(
        projected_variables(),
        2,
        vec![("crs_wkt", Attribute::Text(UTM_32N_WKT))],
    );
    let path = write(dir.path(), &projected_grid(variables));
    let chunk = read_projected(&open_t(&path, None).unwrap()).await;
    assert_eq!(chunk.crs.epsg(), Some(32632));
    assert_eq!(chunk.crs, Crs::from_epsg(32632).unwrap());
}

#[tokio::test]
async fn the_layer_crs_wins_over_the_grid_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let variables = with_grid_mapping(projected_variables(), 2, transverse_mercator_attributes());
    let path = write(dir.path(), &projected_grid(variables));
    let src = open_t(&path, Some(Crs::from_epsg(32632).unwrap())).unwrap();
    let chunk = read_projected(&src).await;
    assert_eq!(chunk.crs, Crs::from_epsg(32632).unwrap());
}

#[test]
fn projection_coordinates_without_a_grid_mapping_or_a_crs_fail() {
    let dir = tempfile::tempdir().unwrap();
    let path = write(dir.path(), &projected_grid(projected_variables()));
    let error = open_t(&path, None)
        .err()
        .expect("x/y coordinates with no crs fail");
    let message = error.to_string();
    assert!(message.contains("fixture.nc"), "{message}");
    assert!(message.contains("pass a crs"), "{message}");
}

#[tokio::test]
async fn a_latitude_longitude_grid_mapping_gives_its_datum() {
    let dir = tempfile::tempdir().unwrap();
    // the GRS 1980 authalic sphere, which no epsg geographic crs is
    let variables = with_grid_mapping(
        vec![
            coordinate("lat", 0, "degrees_north", vec![1.0, 0.0]),
            coordinate("lon", 1, "degrees_east", vec![0.0, 1.0]),
            Variable {
                name: "u",
                dimensions: vec![0, 1],
                attributes: vec![],
                values: Values::Float(vec![1.0, 2.0, 3.0, 4.0]),
            },
        ],
        2,
        vec![
            ("grid_mapping_name", Attribute::Text("latitude_longitude")),
            ("semi_major_axis", Attribute::Double(6_371_007.0)),
        ],
    );
    let bytes = classic_netcdf(&[("lat", 2), ("lon", 2)], None, &variables);
    let path = write(dir.path(), &bytes);
    let open = |crs: Option<Crs>| open_netcdf(&path, "u", &BTreeMap::new(), crs, None);
    let src = open(None).unwrap();
    let chunk = read(&src, &request(Bbox::new(-0.5, -0.5, 1.5, 1.5), 1.0, None)).await;
    assert_eq!(chunk.crs.epsg(), None);
    assert!(chunk.crs.is_geographic().unwrap());
    assert!(
        chunk.crs.definition().contains("6371007"),
        "{}",
        chunk.crs.definition()
    );

    let error = open(Some(Crs::from_epsg(32632).unwrap()))
        .err()
        .expect("a projected crs on lat/lon coordinates fails");
    assert!(error.to_string().contains("geographic"), "{error}");
}

#[tokio::test]
async fn a_grid_mapping_without_a_grid_mapping_name_leaves_lat_lon_on_wgs84() {
    let dir = tempfile::tempdir().unwrap();
    // gdal's importFromCF1 fails on it and the netcdf driver goes on without a crs
    let variables = with_grid_mapping(
        vec![
            coordinate("lat", 0, "degrees_north", vec![1.0, 0.0]),
            coordinate("lon", 1, "degrees_east", vec![0.0, 1.0]),
            Variable {
                name: "u",
                dimensions: vec![0, 1],
                attributes: vec![],
                values: Values::Float(vec![1.0, 2.0, 3.0, 4.0]),
            },
        ],
        2,
        vec![("semi_major_axis", Attribute::Double(6_371_007.0))],
    );
    let path = write(
        dir.path(),
        &classic_netcdf(&[("lat", 2), ("lon", 2)], None, &variables),
    );
    let src = open_netcdf(&path, "u", &BTreeMap::new(), None, None).unwrap();
    let chunk = read(&src, &request(Bbox::new(-0.5, -0.5, 1.5, 1.5), 1.0, None)).await;
    assert_eq!(chunk.crs, Crs::wgs84());
}

#[tokio::test]
async fn a_global_grid_of_wide_cells_reads_across_the_antimeridian() {
    // 2.5 by 2 degree cells, the marked column is centred on 178.75 east
    let lons: Vec<f32> = (0..144).map(|i| 1.25 + i as f32 * 2.5).collect();
    let lats: Vec<f32> = (0..21).map(|i| 20.0 - i as f32 * 2.0).collect();
    let values: Vec<f32> = lats
        .iter()
        .flat_map(|_| (0..144).map(|column| if column == 71 { 100.0 } else { 0.0 }))
        .collect();
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        dir.path(),
        &classic_netcdf(
            &[("lat", 21), ("lon", 144)],
            None,
            &[
                coordinate("lat", 0, "degrees_north", lats),
                coordinate("lon", 1, "degrees_east", lons),
                Variable {
                    name: "u",
                    dimensions: vec![0, 1],
                    attributes: vec![],
                    values: Values::Float(values),
                },
            ],
        ),
    );
    let layer = NetcdfLayer {
        variable: "u".into(),
        select: BTreeMap::new(),
        crs: None,
        datetime: None,
        value_kind: ValueKind::Categorical,
    };
    let stored = NetcdfSrc::open_cells(&NetcdfFile::Path(path), &layer).unwrap();
    assert_eq!(stored.geotransform, [-180.0, 2.5, 0.0, 21.0, 0.0, -2.0]);
    let source = stored.on_square_grid().unwrap();
    let grid = source.grid();
    // gdalwarp -tr square: the diagonal in degrees over the diagonal in cells
    let resolution = 360f64.hypot(42.0) / 144f64.hypot(21.0);
    assert!((grid.base_resolution - resolution).abs() < 1e-12);
    let columns = (360.0 / resolution).round() as usize + 4;
    let west = -180.0 - 2.0 * resolution;
    let row = request(
        Bbox::new(
            west,
            21.0 - 5.0 * resolution,
            west + columns as f64 * resolution,
            21.0 - 4.0 * resolution,
        ),
        resolution,
        None,
    );
    let chunk = source.read(&row).await.unwrap().into_raster().unwrap();
    let band = chunk.bands.bands()[0].to_raster().unwrap();
    assert_eq!(band.data().len(), columns);
    for (column, value) in band.data().iter().enumerate() {
        let lon = west + (column as f64 + 0.5) * resolution;
        // the two pixels west of -180 read the columns at the east end
        let turned = (lon + 180.0).rem_euclid(360.0) - 180.0;
        let want = if (177.5..180.0).contains(&turned) {
            100.0
        } else {
            0.0
        };
        assert_eq!(*value, want, "longitude {lon}");
    }
}
