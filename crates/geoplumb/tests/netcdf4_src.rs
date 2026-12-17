use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::get;
use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::stac::parse_rfc3339;
use geoplumb::elements::{NetcdfFile, NetcdfLayer, NetcdfSrc};
use geoplumb::{Bbox, RasterChunk, TimeInterval, WindowReq};
use hdf5_writer::{AttributeBuilder, DatasetBuilder, Hdf5Builder, WriteOptions};
use netcdf_reader::NcAttrValue;
use netcdf_writer::{NcFileBuilder, NcWriteFormat, NcWriteOptions};

const STEPS: usize = 3;
const LEVELS: usize = 2;
const ROWS: usize = 40;
const COLUMNS: usize = 48;
const PACKED_FILL: i16 = -999;

fn packed(step: usize, level: usize, row: usize, column: usize) -> i16 {
    if (row + column).is_multiple_of(17) {
        return PACKED_FILL;
    }
    (1000 * step + 100 * level + row * COLUMNS + column) as i16
}

fn stacked_netcdf4() -> Vec<u8> {
    let mut builder = NcFileBuilder::new();
    let time = builder.add_dimension("time", STEPS as u64).unwrap();
    let depth = builder.add_dimension("depth", LEVELS as u64).unwrap();
    let lat = builder.add_dimension("lat", ROWS as u64).unwrap();
    let lon = builder.add_dimension("lon", COLUMNS as u64).unwrap();
    let text = |value: &str| NcAttrValue::Chars(value.into());

    let time_variable = builder.add_variable::<f64>("time", &[time]).unwrap();
    builder
        .add_variable_attribute(time_variable, "units", text("days since 2024-01-01"))
        .unwrap();
    builder
        .write_variable(time_variable, &[0.0, 1.0, 2.0])
        .unwrap();
    let depth_variable = builder.add_variable::<f64>("depth", &[depth]).unwrap();
    builder
        .write_variable(depth_variable, &[0.0, 10.0])
        .unwrap();
    let lat_variable = builder.add_variable::<f64>("lat", &[lat]).unwrap();
    builder
        .add_variable_attribute(lat_variable, "units", text("degrees_north"))
        .unwrap();
    let lats: Vec<f64> = (0..ROWS).map(|row| -19.5 + row as f64).collect();
    builder.write_variable(lat_variable, &lats).unwrap();
    let lon_variable = builder.add_variable::<f64>("lon", &[lon]).unwrap();
    builder
        .add_variable_attribute(lon_variable, "units", text("degrees_east"))
        .unwrap();
    let lons: Vec<f64> = (0..COLUMNS).map(|column| 0.5 + column as f64).collect();
    builder.write_variable(lon_variable, &lons).unwrap();

    let sst = builder
        .add_variable::<i16>("sst", &[time, depth, lat, lon])
        .unwrap();
    builder
        .add_variable_attribute(sst, "scale_factor", NcAttrValue::Floats(vec![0.5]))
        .unwrap();
    builder
        .add_variable_attribute(sst, "add_offset", NcAttrValue::Floats(vec![-10.0]))
        .unwrap();
    builder.set_variable_fill_value(sst, PACKED_FILL).unwrap();
    builder
        .set_variable_chunking(sst, vec![1, 1, 16, 16])
        .unwrap();
    builder.set_variable_deflate(sst, Some(4), true).unwrap();
    let values: Vec<i16> = (0..STEPS)
        .flat_map(|step| {
            (0..LEVELS).flat_map(move |level| {
                (0..ROWS).flat_map(move |row| {
                    (0..COLUMNS).map(move |column| packed(step, level, row, column))
                })
            })
        })
        .collect();
    builder.write_variable(sst, &values).unwrap();
    let (_, bytes) = builder
        .to_vec(NcWriteOptions {
            format: NcWriteFormat::Nc4,
        })
        .unwrap();
    bytes
}

fn layer(variable: &str, select: &[(&str, usize)], datetime: Option<TimeInterval>) -> NetcdfLayer {
    NetcdfLayer {
        variable: variable.into(),
        select: select
            .iter()
            .map(|(name, index)| (name.to_string(), *index))
            .collect::<BTreeMap<String, usize>>(),
        crs: None,
        datetime,
        value_kind: ValueKind::Continuous,
    }
}

fn day(start: &str, end: &str) -> TimeInterval {
    TimeInterval::new(parse_rfc3339(start).unwrap(), parse_rfc3339(end).unwrap())
}

async fn read(src: &NetcdfSrc, bbox: Bbox, time: Option<TimeInterval>) -> RasterChunk {
    src.read(&WindowReq {
        bbox,
        resolution: 1.0,
        time,
    })
    .await
    .unwrap()
    .into_raster()
    .unwrap()
}

fn values(chunk: &RasterChunk) -> Vec<f64> {
    chunk.bands.bands()[0].to_raster().unwrap().data().to_vec()
}

fn unpacked(step: usize, level: usize, row: usize, column: usize) -> f64 {
    match packed(step, level, row, column) {
        PACKED_FILL => f64::NAN,
        raw => f64::from(raw) * 0.5 - 10.0,
    }
}

fn assert_same(actual: &[f64], expected: &[f64]) {
    assert_eq!(actual.len(), expected.len());
    for (cell, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert!(
            (a.is_nan() && e.is_nan()) || a == e,
            "cell {cell}: read {a}, expected {e}"
        );
    }
}

#[tokio::test]
async fn a_netcdf4_window_reads_its_step_and_selected_level_across_chunks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("stack.nc");
    std::fs::write(&path, stacked_netcdf4()).unwrap();
    let src = NetcdfSrc::open(
        &NetcdfFile::Path(path),
        &layer(
            "sst",
            &[("depth", 1)],
            Some(day("2024-01-01T00:00:00Z", "2024-01-04T00:00:00Z")),
        ),
    )
    .unwrap();
    assert_eq!(src.extent(), Some(Bbox::new(0.0, -20.0, 48.0, 20.0)));
    let window = Bbox::new(10.0, -5.0, 30.0, 5.0);
    let second_day = day("2024-01-02T00:00:00Z", "2024-01-03T00:00:00Z");
    let chunk = read(&src, window, Some(second_day)).await;
    let expected: Vec<f64> = (0..10)
        .flat_map(|north_row| (10..30).map(move |column| unpacked(1, 1, 24 - north_row, column)))
        .collect();
    assert_same(&values(&chunk), &expected);
    assert!(expected.iter().any(|value| value.is_nan()));
}

#[derive(Clone)]
struct Served {
    bytes: Arc<Vec<u8>>,
    ranged_bytes: Arc<AtomicUsize>,
}

async fn range_handler(State(served): State<Served>, headers: HeaderMap) -> (StatusCode, Vec<u8>) {
    let bytes = &served.bytes;
    let Some(range) = headers.get(header::RANGE) else {
        return (StatusCode::OK, bytes.as_slice().to_vec());
    };
    let spec = range.to_str().unwrap().trim_start_matches("bytes=");
    let (first, last) = spec.split_once('-').unwrap();
    let (first, last): (usize, usize) = (first.parse().unwrap(), last.parse().unwrap());
    let body = bytes[first..=last.min(bytes.len() - 1)].to_vec();
    served.ranged_bytes.fetch_add(body.len(), Ordering::SeqCst);
    (StatusCode::PARTIAL_CONTENT, body)
}

async fn serve(bytes: Arc<Vec<u8>>) -> (Served, String) {
    let served = Served {
        bytes,
        ranged_bytes: Arc::new(AtomicUsize::new(0)),
    };
    let app = axum::Router::new()
        .route("/file.nc", get(range_handler))
        .with_state(served.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (served, format!("http://{address}/file.nc"))
}

const WIDE: usize = 512;

fn wide_values() -> Vec<f64> {
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    (0..WIDE * WIDE)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            (state >> 11) as f64
        })
        .collect()
}

fn wide_netcdf4() -> Vec<u8> {
    let mut builder = NcFileBuilder::new();
    let lat = builder.add_dimension("lat", WIDE as u64).unwrap();
    let lon = builder.add_dimension("lon", WIDE as u64).unwrap();
    let centres: Vec<f64> = (0..WIDE).map(|index| index as f64 * 0.25 + 0.125).collect();
    for (name, dimension, units) in [("lat", lat, "degrees_north"), ("lon", lon, "degrees_east")] {
        let variable = builder.add_variable::<f64>(name, &[dimension]).unwrap();
        builder
            .add_variable_attribute(variable, "units", NcAttrValue::Chars(units.into()))
            .unwrap();
        builder.write_variable(variable, &centres).unwrap();
    }
    let field = builder.add_variable::<f64>("field", &[lat, lon]).unwrap();
    builder.set_variable_chunking(field, vec![64, 64]).unwrap();
    builder.set_variable_deflate(field, Some(1), false).unwrap();
    builder.write_variable(field, &wide_values()).unwrap();
    let (_, bytes) = builder
        .to_vec(NcWriteOptions {
            format: NcWriteFormat::Nc4,
        })
        .unwrap();
    bytes
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pull_over_http_fetches_only_the_chunks_its_window_touches() {
    let bytes = Arc::new(wide_netcdf4());
    let (served, url) = serve(bytes.clone()).await;
    let src = tokio::task::spawn_blocking(move || {
        NetcdfSrc::open(&NetcdfFile::Url(url), &layer("field", &[], None))
    })
    .await
    .unwrap()
    .unwrap();
    let after_open = served.ranged_bytes.load(Ordering::SeqCst);
    let chunk_window = Bbox::new(32.0, 96.0, 48.0, 112.0);
    let chunk = src
        .read(&WindowReq {
            bbox: chunk_window,
            resolution: 0.25,
            time: None,
        })
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    let window_bytes = served.ranged_bytes.load(Ordering::SeqCst) - after_open;
    assert!(
        window_bytes * 8 < bytes.len(),
        "a one-chunk window fetched {window_bytes} of {} bytes",
        bytes.len()
    );
    let stored = wide_values();
    let expected: Vec<f64> = (0..64)
        .flat_map(|north_row| (128..192).map(move |column| (447 - north_row) * WIDE + column))
        .map(|cell| stored[cell])
        .collect();
    assert_same(&values(&chunk), &expected);

    let whole = Bbox::new(0.0, 0.0, 128.0, 128.0);
    src.read(&WindowReq {
        bbox: whole,
        resolution: 0.25,
        time: None,
    })
    .await
    .unwrap();
    let all_bytes = served.ranged_bytes.load(Ordering::SeqCst) - after_open;
    assert!(
        all_bytes * 10 > bytes.len() * 9,
        "the whole grid fetched only {all_bytes} of {} bytes",
        bytes.len()
    );
}

fn dimension_scale(name: &str, values: &[f64], units: &str) -> DatasetBuilder {
    DatasetBuilder::typed::<f64>(name, vec![values.len() as u64])
        .data(values)
        .unwrap()
        .attribute(AttributeBuilder::fixed_string("CLASS", "DIMENSION_SCALE"))
        .attribute(AttributeBuilder::fixed_string("NAME", name))
        .attribute(AttributeBuilder::fixed_string("units", units))
        .attribute(AttributeBuilder::object_reference_list(
            "REFERENCE_LIST",
            vec![(
                "temperature".into(),
                match name {
                    "y" => 0,
                    _ => 1,
                },
            )],
        ))
}

#[tokio::test]
async fn a_plain_hdf5_dataset_with_dimension_scales_reads_like_netcdf4() {
    let ys = [52.5, 51.5, 50.5];
    let xs = [4.5, 5.5, 6.5, 7.5];
    let temperature: Vec<f32> = (0..12).map(|cell| cell as f32 * 1.5).collect();
    let bytes = Hdf5Builder::new()
        .dataset(dimension_scale("y", &ys, "degrees_north"))
        .dataset(dimension_scale("x", &xs, "degrees_east"))
        .dataset(
            DatasetBuilder::typed::<f32>("temperature", vec![3, 4])
                .data(&temperature)
                .unwrap()
                .chunked(vec![2, 2])
                .attribute(AttributeBuilder::vlen_object_references(
                    "DIMENSION_LIST",
                    vec![vec!["y".into()], vec!["x".into()]],
                )),
        )
        .into_plan()
        .unwrap()
        .encode(WriteOptions::default())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.h5");
    std::fs::write(&path, bytes).unwrap();
    let src = NetcdfSrc::open(&NetcdfFile::Path(path), &layer("temperature", &[], None)).unwrap();
    assert_eq!(src.extent(), Some(Bbox::new(4.0, 50.0, 8.0, 53.0)));
    let chunk = read(&src, Bbox::new(4.0, 50.0, 8.0, 53.0), None).await;
    let expected: Vec<f64> = temperature.iter().map(|&value| f64::from(value)).collect();
    assert_same(&values(&chunk), &expected);
}

#[test]
fn a_plain_hdf5_dataset_without_dimension_scales_fails_naming_the_dimension() {
    let bytes = Hdf5Builder::new()
        .dataset(
            DatasetBuilder::typed::<f32>("temperature", vec![3, 4])
                .data(&[0.0f32; 12])
                .unwrap(),
        )
        .into_plan()
        .unwrap()
        .encode(WriteOptions::default())
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.h5");
    std::fs::write(&path, bytes).unwrap();
    let error = NetcdfSrc::open(&NetcdfFile::Path(path), &layer("temperature", &[], None))
        .err()
        .expect("a dataset without coordinates has no grid");
    assert!(
        error.to_string().contains("has no coordinate variable"),
        "{error}"
    );
}

fn compressed_fixture(codec: &str) -> Vec<u8> {
    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/compressed_chunk_fixture");
    std::fs::read(fixture.join(format!("{codec}.nc"))).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn zstd_and_bzip2_chunks_from_netcdf_c_read_from_a_path_and_a_url() {
    let expected: Vec<f64> = (0..16)
        .flat_map(|row| (0..32).map(move |column| f64::from(row * 100 + column)))
        .collect();
    for codec in ["zstd", "bzip2"] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("field.nc");
        let bytes = compressed_fixture(codec);
        std::fs::write(&path, &bytes).unwrap();
        let (_, url) = serve(Arc::new(bytes)).await;
        for file in [NetcdfFile::Path(path), NetcdfFile::Url(url)] {
            let src = tokio::task::spawn_blocking(move || {
                NetcdfSrc::open(&file, &layer("field", &[], None))
            })
            .await
            .unwrap()
            .unwrap();
            let chunk = read(&src, Bbox::new(0.0, 0.0, 32.0, 16.0), None).await;
            assert_same(&values(&chunk), &expected);
        }
    }
}

#[tokio::test]
async fn damaged_zstd_and_bzip2_chunks_fail_the_pull_naming_the_codec() {
    for (codec, stream_start) in [("zstd", [0x28, 0xb5, 0x2f, 0xfd]), ("bzip2", *b"BZh4")] {
        let mut bytes = compressed_fixture(codec);
        let start = bytes
            .windows(4)
            .position(|window| window == stream_start)
            .expect("a compressed chunk");
        bytes[start + 4..start + 40].fill(0xff);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("field.nc");
        std::fs::write(&path, bytes).unwrap();
        let src = NetcdfSrc::open(&NetcdfFile::Path(path), &layer("field", &[], None)).unwrap();
        let request = WindowReq {
            bbox: Bbox::new(0.0, 0.0, 32.0, 16.0),
            resolution: 1.0,
            time: None,
        };
        let error = src.read(&request).await.expect_err("a damaged chunk");
        assert!(
            error.to_string().contains(&format!("{codec} chunk")),
            "{error}"
        );
    }
}
