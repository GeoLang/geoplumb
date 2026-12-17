use std::collections::BTreeMap;
use std::num::NonZeroU64;
use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::element::Source;
use geoplumb::elements::stac::parse_rfc3339;
use geoplumb::elements::{BandMath, ZarrLayer, ZarrSrc, ZarrStore};
use geoplumb::{Bbox, Crs, Engine, Graph, RasterChunk, TimeInterval, WindowReq};
use projicio_core::Coord3d;
use ruzstd::encoding::{CompressionLevel, compress_to_vec};
use serde_json::{Map, Value, json};
use zarrs::array::{
    Array, ArrayBuilder, ArrayMetadata, ArrayMetadataV2, FillValueMetadata, data_type,
};
use zarrs::filesystem::FilesystemStore;
use zarrs::metadata::v2::DataTypeMetadataV2;

fn object(value: Value) -> Map<String, Value> {
    value.as_object().expect("a json object").clone()
}

fn filesystem_store(dir: &Path) -> Arc<FilesystemStore> {
    Arc::new(FilesystemStore::new(dir).unwrap())
}

fn v3_coordinate(store: &Arc<FilesystemStore>, name: &str, values: Vec<f64>, attributes: Value) {
    let length = values.len() as u64;
    let array = ArrayBuilder::new(vec![length], vec![length], data_type::float64(), f64::NAN)
        .dimension_names(Some([name]))
        .attributes(object(attributes))
        .build(store.clone(), &format!("/{name}"))
        .unwrap();
    array.store_metadata().unwrap();
    array
        .store_array_subset(&array.subset_all(), values)
        .unwrap();
}

fn layer(array: &str) -> ZarrLayer {
    ZarrLayer {
        array: array.into(),
        x_coordinate: None,
        y_coordinate: None,
        select: BTreeMap::new(),
        crs: None,
        datetime: None,
        value_kind: ValueKind::Continuous,
    }
}

async fn read(
    src: &ZarrSrc,
    bbox: Bbox,
    resolution: f64,
    time: Option<TimeInterval>,
) -> RasterChunk {
    let req = WindowReq {
        bbox,
        resolution,
        time,
    };
    src.read(&req).await.unwrap().into_raster().unwrap()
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

const FILL: f32 = -999.0;

fn sst_value(step: u64, row: u64, column: u64) -> f32 {
    match (step, row, column) {
        (1, 3, 2) => FILL,
        _ => (step * 100 + row * 10 + column) as f32,
    }
}

fn write_v3_time_series(dir: &Path, fill_attribute: Value) {
    // sst is time, lat and lon of 3 by 4 by 6 in chunks of 1 by 2 by 4, lat stored south to north
    let store = filesystem_store(dir);
    v3_coordinate(
        &store,
        "lat",
        vec![-1.5, -0.5, 0.5, 1.5],
        json!({"units": "degrees_north"}),
    );
    v3_coordinate(
        &store,
        "lon",
        vec![0.5, 1.5, 2.5, 3.5, 4.5, 5.5],
        json!({"units": "degrees_east"}),
    );
    let time = ArrayBuilder::new(vec![3], vec![3], data_type::int64(), 0i64)
        .dimension_names(Some(["time"]))
        .attributes(object(json!({
            "units": "hours since 2024-01-01 00:00:00",
            "calendar": "proleptic_gregorian"
        })))
        .build(store.clone(), "/time")
        .unwrap();
    time.store_metadata().unwrap();
    time.store_array_subset(&time.subset_all(), vec![0i64, 6, 12])
        .unwrap();

    let sst = ArrayBuilder::new(vec![3, 4, 6], vec![1, 2, 4], data_type::float32(), f32::NAN)
        .dimension_names(Some(["time", "lat", "lon"]))
        .attributes(object(json!({"_FillValue": fill_attribute})))
        .build(store.clone(), "/sst")
        .unwrap();
    sst.store_metadata().unwrap();
    let values: Vec<f32> = (0..3)
        .flat_map(|step| {
            (0..4).flat_map(move |row| (0..6).map(move |column| sst_value(step, row, column)))
        })
        .collect();
    sst.store_array_subset(&[0..3, 0..4, 0..6], values).unwrap();
}

#[tokio::test]
async fn v3_windows_and_time_steps_read_back_in_their_own_dtype() {
    let dir = tempfile::tempdir().unwrap();
    write_v3_time_series(dir.path(), json!(FILL));
    let mut sst = layer("sst");
    sst.datetime = Some(interval("2024-01-01T00:00:00Z", "2024-01-02T00:00:00Z"));
    let store = ZarrStore::Path(dir.path().to_path_buf());
    let src = ZarrSrc::open(&store, &sst).unwrap();
    assert!(src.time_varying());
    let start = parse_rfc3339("2024-01-01T00:00:00Z").unwrap();
    let hour = 3_600_000;
    assert_eq!(
        src.step_instants_ms(),
        &[start, start + 6 * hour, start + 12 * hour]
    );
    let grid = src.grid();
    assert_eq!(
        (grid.origin_x, grid.origin_y, grid.base_resolution),
        (0.0, 2.0, 1.0)
    );

    // north row first: lat 1.5 is stored row 3, lat 0.5 row 2
    let window = Bbox::new(1.0, 0.0, 4.0, 2.0);
    let last = read(&src, window, 1.0, None).await;
    assert_eq!(last.crs, Crs::wgs84());
    assert_eq!(Dtype::of(&last.bands.bands()[0]), Dtype::F32);
    assert_values(&last, &[231.0, 232.0, 233.0, 221.0, 222.0, 223.0]);

    let around_six = interval("2024-01-01T05:00:00Z", "2024-01-01T07:00:00Z");
    let middle = read(&src, window, 1.0, Some(around_six)).await;
    assert_values(&middle, &[131.0, f64::NAN, 133.0, 121.0, 122.0, 123.0]);

    let first = interval("2024-01-01T00:00:00Z", "2024-01-01T01:00:00Z");
    let coarse = read(&src, Bbox::new(0.0, -2.0, 4.0, 2.0), 2.0, Some(first)).await;
    assert_values(&coarse, &[25.5, 27.5, 5.5, 7.5]);

    let february = interval("2024-02-01T00:00:00Z", "2024-02-02T00:00:00Z");
    let empty = read(&src, window, 1.0, Some(february)).await;
    assert_values(&empty, &[f64::NAN; 6]);

    // a chunk only the south east window touches, so the north west window never reads it
    std::fs::write(dir.path().join("sst/c/2/0/1"), b"bad").unwrap();
    assert_values(
        &read(&src, window, 1.0, None).await,
        &[231.0, 232.0, 233.0, 221.0, 222.0, 223.0],
    );
    let south_east = WindowReq {
        bbox: Bbox::new(4.0, -2.0, 6.0, 0.0),
        resolution: 1.0,
        time: None,
    };
    assert!(src.read(&south_east).await.is_err());
}

#[tokio::test]
async fn xarray_base64_fill_value_masks_float_cells() {
    let dir = tempfile::tempdir().unwrap();
    // xarray writes a v3 float _FillValue as base64 of a little endian f64, this is -999
    write_v3_time_series(dir.path(), json!("AAAAAAA4j8A="));
    let mut sst = layer("sst");
    sst.datetime = Some(interval("2024-01-01T05:00:00Z", "2024-01-01T07:00:00Z"));
    let src = ZarrSrc::open(&ZarrStore::Path(dir.path().to_path_buf()), &sst).unwrap();
    let middle = read(&src, Bbox::new(1.0, 0.0, 4.0, 2.0), 1.0, None).await;
    assert_values(&middle, &[131.0, f64::NAN, 133.0, 121.0, 122.0, 123.0]);
}

#[tokio::test]
async fn a_fill_value_with_no_exact_float_masks_float_cells() {
    let dir = tempfile::tempdir().unwrap();
    let store = filesystem_store(dir.path());
    let latitudes = json!({"units": "degrees_north"});
    v3_coordinate(&store, "lat", vec![0.5, -0.5], latitudes);
    let longitudes = json!({"units": "degrees_east"});
    v3_coordinate(&store, "lon", vec![0.5, 1.5], longitudes);
    let sst = ArrayBuilder::new(vec![2, 2], vec![2, 2], data_type::float32(), f32::NAN)
        .dimension_names(Some(["lat", "lon"]))
        .attributes(object(json!({"_FillValue": -999.9, "missing_value": 1e20})))
        .build(store.clone(), "/sst")
        .unwrap();
    sst.store_metadata().unwrap();
    sst.store_array_subset(&sst.subset_all(), vec![1.5f32, -999.9, 1e20, 2.5])
        .unwrap();
    let store = ZarrStore::Path(dir.path().to_path_buf());
    let src = ZarrSrc::open(&store, &layer("sst")).unwrap();
    let chunk = read(&src, Bbox::new(0.0, -1.0, 2.0, 1.0), 1.0, None).await;
    assert_values(&chunk, &[1.5, f64::NAN, f64::NAN, 2.5]);
}

fn nonzero(values: &[u64]) -> Vec<NonZeroU64> {
    values
        .iter()
        .map(|&v| NonZeroU64::new(v).unwrap())
        .collect()
}

fn v2_array(
    store: &Arc<FilesystemStore>,
    path: &str,
    (shape, chunks): (Vec<u64>, Vec<u64>),
    dtype: &str,
    fill_value: FillValueMetadata,
    attributes: Value,
) -> Array<FilesystemStore> {
    let metadata = ArrayMetadataV2::new(
        shape,
        nonzero(&chunks),
        DataTypeMetadataV2::Simple(dtype.into()),
        fill_value,
        None,
        None,
    )
    .with_attributes(object(attributes));
    let array = Array::new_with_metadata(store.clone(), path, ArrayMetadata::V2(metadata)).unwrap();
    array.store_metadata().unwrap();
    array
}

const PACKED_FILL: i16 = -9999;

fn write_v2_levels(dir: &Path) {
    // t2m is level, y and x of 2 by 3 by 4 packed int16, rows stored north first
    let store = filesystem_store(dir);
    let x = v2_array(
        &store,
        "/x",
        (vec![4], vec![4]),
        "<f8",
        FillValueMetadata::Null,
        json!({"_ARRAY_DIMENSIONS": ["x"]}),
    );
    x.store_array_subset(&x.subset_all(), vec![500.0f64, 600.0, 700.0, 800.0])
        .unwrap();
    let y = v2_array(
        &store,
        "/y",
        (vec![3], vec![3]),
        "<f8",
        FillValueMetadata::Null,
        json!({"_ARRAY_DIMENSIONS": ["y"]}),
    );
    y.store_array_subset(&y.subset_all(), vec![300.0f64, 200.0, 100.0])
        .unwrap();
    let t2m = v2_array(
        &store,
        "/t2m",
        (vec![2, 3, 4], vec![1, 3, 2]),
        "<i2",
        FillValueMetadata::Number(serde_json::Number::from(PACKED_FILL)),
        json!({
            "_ARRAY_DIMENSIONS": ["level", "y", "x"],
            "scale_factor": 0.5,
            "add_offset": 10.0
        }),
    );
    let values: Vec<i16> = (0..2i16)
        .flat_map(|level| {
            (0..3i16).flat_map(move |row| {
                (0..4i16).map(move |column| match (level, row, column) {
                    (1, 0, 1) => PACKED_FILL,
                    _ => level * 1000 + row * 10 + column,
                })
            })
        })
        .collect();
    t2m.store_array_subset(&[0..2, 0..3, 0..4], values).unwrap();
}

#[tokio::test]
async fn v2_packed_values_unpack_and_mask_the_zarray_fill_value() {
    let dir = tempfile::tempdir().unwrap();
    write_v2_levels(dir.path());
    let store = ZarrStore::Path(dir.path().to_path_buf());

    let mut t2m = layer("t2m");
    t2m.select = BTreeMap::from([("level".to_string(), 1)]);
    let error = ZarrSrc::open(&store, &t2m)
        .err()
        .expect("x/y coordinates without a crs fail");
    assert!(error.to_string().contains("crs"), "{error}");

    t2m.crs = Some(Crs::from_epsg(32632).unwrap());
    t2m.select = BTreeMap::new();
    let error = ZarrSrc::open(&store, &t2m)
        .err()
        .expect("a level dimension without a select index fails");
    assert!(error.to_string().contains("level"), "{error}");

    t2m.select = BTreeMap::from([("level".to_string(), 1)]);
    let src = ZarrSrc::open(&store, &t2m).unwrap();
    assert!(!src.time_varying());
    let grid = src.grid();
    assert_eq!(
        (grid.origin_x, grid.origin_y, grid.base_resolution),
        (450.0, 350.0, 100.0)
    );
    let chunk = read(&src, Bbox::new(550.0, 150.0, 750.0, 350.0), 100.0, None).await;
    assert_eq!(chunk.crs, Crs::from_epsg(32632).unwrap());
    assert_eq!(Dtype::of(&chunk.bands.bands()[0]), Dtype::F64);
    let unpacked = |raw: f64| raw * 0.5 + 10.0;
    assert_values(
        &chunk,
        &[
            f64::NAN,
            unpacked(1002.0),
            unpacked(1011.0),
            unpacked(1012.0),
        ],
    );
}

fn write_v3_global(dir: &Path, longitudes: Vec<f64>) {
    // stored rows run south to north
    let store = filesystem_store(dir);
    let columns = longitudes.len() as u64;
    v3_coordinate(
        &store,
        "lat",
        vec![-45.0, 45.0],
        json!({"units": "degrees_north"}),
    );
    v3_coordinate(&store, "lon", longitudes, json!({"units": "degrees_east"}));
    let sst = ArrayBuilder::new(
        vec![2, columns],
        vec![2, columns],
        data_type::float64(),
        f64::NAN,
    )
    .dimension_names(Some(["lat", "lon"]))
    .build(store.clone(), "/sst")
    .unwrap();
    sst.store_metadata().unwrap();
    let values: Vec<f64> = (0..2)
        .flat_map(|row| (0..columns).map(move |column| (10 * row + column) as f64))
        .collect();
    sst.store_array_subset(&[0..2, 0..columns], values).unwrap();
}

#[tokio::test]
async fn longitudes_past_180_serve_west_of_the_antimeridian() {
    let dir = tempfile::tempdir().unwrap();
    write_v3_global(dir.path(), vec![45.0, 135.0, 225.0, 315.0]);
    let store = ZarrStore::Path(dir.path().to_path_buf());
    let src = ZarrSrc::open(&store, &layer("/sst")).unwrap();
    let chunk = read(&src, Bbox::new(-180.0, -90.0, 180.0, 90.0), 90.0, None).await;
    assert_eq!(Dtype::of(&chunk.bands.bands()[0]), Dtype::F64);
    // north row first, columns from -135 east: stored 225, 315, 45, 135
    assert_values(&chunk, &[12.0, 13.0, 10.0, 11.0, 2.0, 3.0, 0.0, 1.0]);
}

#[tokio::test]
async fn an_engine_pull_east_of_180_reads_the_wrapped_columns() {
    let dir = tempfile::tempdir().unwrap();
    let store = filesystem_store(dir.path());
    let columns = 1440;
    v3_coordinate(
        &store,
        "lat",
        vec![-0.125, 0.125],
        json!({"units": "degrees_north"}),
    );
    let longitudes = (0..columns).map(|column| -179.875 + 0.25 * column as f64);
    v3_coordinate(
        &store,
        "lon",
        longitudes.collect(),
        json!({"units": "degrees_east"}),
    );
    let sst = ArrayBuilder::new(
        vec![2, columns],
        vec![2, columns],
        data_type::float64(),
        f64::NAN,
    )
    .dimension_names(Some(["lat", "lon"]))
    .build(store.clone(), "/sst")
    .unwrap();
    sst.store_metadata().unwrap();
    let values: Vec<f64> = (0..2)
        .flat_map(|_| (0..columns).map(|column| column as f64))
        .collect();
    sst.store_array_subset(&[0..2, 0..columns], values).unwrap();
    let src = ZarrSrc::open(&ZarrStore::Path(dir.path().to_path_buf()), &layer("/sst")).unwrap();
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(src));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let req = WindowReq {
        bbox: Bbox::new(0.0, -0.25, 360.0, 0.25),
        resolution: 0.25,
        time: None,
    };
    let chunk = engine.pull(node, req).await.unwrap().into_raster().unwrap();
    // stored column 720 is the one at 0.125 east, past 180 the columns start again from the west
    let expected: Vec<f64> = (0..2)
        .flat_map(|_| (720..columns).chain(0..720).map(|column| column as f64))
        .collect();
    assert_values(&chunk, &expected);
}

#[test]
fn irregular_coordinates_fail_naming_the_coordinate() {
    let dir = tempfile::tempdir().unwrap();
    write_v3_global(dir.path(), vec![0.0, 1.0, 3.0]);
    let store = ZarrStore::Path(dir.path().to_path_buf());
    let error = ZarrSrc::open(&store, &layer("sst"))
        .err()
        .expect("irregular longitudes fail");
    let message = error.to_string();
    assert!(message.contains("/sst"), "{message}");
    assert!(
        message.contains("coordinate lon is not regularly spaced"),
        "{message}"
    );
}

#[tokio::test]
async fn zstd_chunks_decode_through_ruzstd() {
    let dir = tempfile::tempdir().unwrap();
    write_v3_global(dir.path(), vec![45.0, 135.0, 225.0, 315.0]);
    // zarr-python 3 compresses v3 chunks with zstd unless told otherwise
    let metadata_path = dir.path().join("sst/zarr.json");
    let mut metadata: Value =
        serde_json::from_slice(&std::fs::read(&metadata_path).unwrap()).unwrap();
    metadata["codecs"]
        .as_array_mut()
        .expect("a codec list")
        .push(json!({"name": "zstd", "configuration": {"level": 0, "checksum": false}}));
    std::fs::write(&metadata_path, serde_json::to_vec(&metadata).unwrap()).unwrap();
    let chunk_path = dir.path().join("sst/c/0/0");
    let raw = std::fs::read(&chunk_path).unwrap();
    let compressed = compress_to_vec(raw.as_slice(), CompressionLevel::Fastest);
    assert_ne!(compressed, raw);
    std::fs::write(&chunk_path, compressed).unwrap();

    let store = ZarrStore::Path(dir.path().to_path_buf());
    let src = ZarrSrc::open(&store, &layer("sst")).unwrap();
    let chunk = read(&src, Bbox::new(-180.0, -90.0, 180.0, 90.0), 90.0, None).await;
    assert_values(&chunk, &[12.0, 13.0, 10.0, 11.0, 2.0, 3.0, 0.0, 1.0]);
}

const BLOSC_ROWS: usize = 16;
const BLOSC_COLUMNS: usize = 32;
const BLOSC_EXTENT: Bbox = Bbox {
    min_x: 0.0,
    min_y: 0.0,
    max_x: BLOSC_COLUMNS as f64,
    max_y: BLOSC_ROWS as f64,
};

fn blosc_chunk(name: &str) -> Vec<u8> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/compressed_chunk_fixture");
    std::fs::read(fixture.join(format!("{name}.blosc"))).unwrap()
}

fn blosc_src(dir: &Path, metadata: (&str, Value), chunk_key: &str, chunk: &[u8]) -> ZarrSrc {
    let store = filesystem_store(dir);
    v3_coordinate(
        &store,
        "lat",
        (0..BLOSC_ROWS).map(|row| 15.5 - row as f64).collect(),
        json!({"units": "degrees_north"}),
    );
    v3_coordinate(
        &store,
        "lon",
        (0..BLOSC_COLUMNS)
            .map(|column| 0.5 + column as f64)
            .collect(),
        json!({"units": "degrees_east"}),
    );
    let chunk_path = dir.join("field").join(chunk_key);
    std::fs::create_dir_all(chunk_path.parent().unwrap()).unwrap();
    std::fs::write(chunk_path, chunk).unwrap();
    let (metadata_name, metadata) = metadata;
    std::fs::write(
        dir.join("field").join(metadata_name),
        serde_json::to_vec(&metadata).unwrap(),
    )
    .unwrap();
    let mut field = layer("field");
    field.x_coordinate = Some("lon".into());
    field.y_coordinate = Some("lat".into());
    ZarrSrc::open(&ZarrStore::Path(dir.to_path_buf()), &field).unwrap()
}

fn v3_blosc_metadata(codec_name: &str) -> (&'static str, Value) {
    let metadata = json!({
        "zarr_format": 3,
        "node_type": "array",
        "shape": [BLOSC_ROWS, BLOSC_COLUMNS],
        "data_type": "float32",
        "chunk_grid": {
            "name": "regular",
            "configuration": {"chunk_shape": [BLOSC_ROWS, BLOSC_COLUMNS]}
        },
        "chunk_key_encoding": {"name": "default"},
        "fill_value": 0.0,
        "codecs": [
            {"name": "bytes", "configuration": {"endian": "little"}},
            {"name": codec_name, "configuration": {"cname": "lz4", "clevel": 5, "shuffle": "shuffle", "typesize": 4, "blocksize": 0}}
        ]
    });
    ("zarr.json", metadata)
}

fn v2_blosc_metadata() -> (&'static str, Value) {
    let metadata = json!({
        "zarr_format": 2,
        "shape": [BLOSC_ROWS, BLOSC_COLUMNS],
        "chunks": [BLOSC_ROWS, BLOSC_COLUMNS],
        "dtype": "<f4",
        "compressor": {"id": "blosc", "cname": "lz4", "clevel": 5, "shuffle": 1, "blocksize": 0},
        "fill_value": null,
        "order": "C",
        "filters": null
    });
    (".zarray", metadata)
}

#[tokio::test]
async fn blosc_chunks_from_c_blosc_read_in_v3_and_v2_arrays() {
    let expected: Vec<f64> = (0..BLOSC_ROWS)
        .flat_map(|row| (0..BLOSC_COLUMNS).map(move |column| (row * 100 + column) as f64))
        .collect();
    for name in [
        "lz4-shuffle",
        "lz4hc-bitshuffle",
        "blosclz-shuffle",
        "zlib-noshuffle",
        "zstd-bitshuffle",
        "stored",
    ] {
        for (metadata, chunk_key) in [
            (v3_blosc_metadata("blosc"), "c/0/0"),
            (v3_blosc_metadata("numcodecs.blosc"), "c/0/0"),
            (v2_blosc_metadata(), "0.0"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let src = blosc_src(dir.path(), metadata, chunk_key, &blosc_chunk(name));
            assert_values(&read(&src, BLOSC_EXTENT, 1.0, None).await, &expected);
        }
    }
}

#[tokio::test]
async fn damaged_blosc_chunks_fail_the_pull() {
    let chunk = blosc_chunk("lz4-shuffle");
    let mut oversized = chunk.clone();
    oversized[4..8].copy_from_slice(&2_000_000_000u32.to_le_bytes());
    let mut undersized = blosc_chunk("stored");
    undersized[4..8].copy_from_slice(&1024u32.to_le_bytes());
    let cases = [
        (undersized, "1024"),
        (chunk[..chunk.len() / 2].to_vec(), "blosc chunk is damaged"),
        (chunk[..10].to_vec(), "blosc chunk is damaged"),
        (oversized, "2000000000 bytes in its header"),
    ];
    for (damaged, message) in cases {
        let dir = tempfile::tempdir().unwrap();
        let src = blosc_src(dir.path(), v3_blosc_metadata("blosc"), "c/0/0", &damaged);
        let request = WindowReq {
            bbox: BLOSC_EXTENT,
            resolution: 1.0,
            time: None,
        };
        let error = src.read(&request).await.expect_err("a damaged chunk");
        assert!(error.to_string().contains(message), "{error}");
    }
}

const PROJECTED_WINDOW: Bbox = Bbox {
    min_x: 400_000.0,
    min_y: 0.0,
    max_x: 400_200.0,
    max_y: 200.0,
};

fn transverse_mercator_attributes() -> Value {
    // no epsg code has central meridian 9.5 and false easting 400000
    json!({
        "grid_mapping_name": "transverse_mercator",
        "longitude_of_central_meridian": 9.5,
        "latitude_of_projection_origin": 0.0,
        "scale_factor_at_central_meridian": 0.9996,
        "false_easting": 400000.0,
        "false_northing": 0.0,
        "semi_major_axis": 6378137.0,
        "inverse_flattening": 298.257223563
    })
}

fn write_v3_projected(dir: &Path, grid_mapping: Option<Value>) {
    // two by two 100 m cells whose south west corner is x 400000, y 0
    let store = filesystem_store(dir);
    v3_coordinate(
        &store,
        "x",
        vec![400_050.0, 400_150.0],
        json!({"units": "m"}),
    );
    v3_coordinate(&store, "y", vec![150.0, 50.0], json!({"units": "m"}));
    let attributes = match grid_mapping {
        Some(_) => json!({"grid_mapping": "crs"}),
        None => json!({}),
    };
    let t = ArrayBuilder::new(vec![2, 2], vec![2, 2], data_type::float64(), f64::NAN)
        .dimension_names(Some(["y", "x"]))
        .attributes(object(attributes))
        .build(store.clone(), "/t")
        .unwrap();
    t.store_metadata().unwrap();
    t.store_array_subset(&t.subset_all(), vec![1.0f64, 2.0, 3.0, 4.0])
        .unwrap();
    if let Some(grid_mapping) = grid_mapping {
        let crs = ArrayBuilder::new(vec![1], vec![1], data_type::int64(), 0i64)
            .attributes(object(grid_mapping))
            .build(store.clone(), "/crs")
            .unwrap();
        crs.store_metadata().unwrap();
    }
}

fn lon_lat(crs: &Crs, x: f64, y: f64) -> (f64, f64) {
    let to_lon_lat = projicio_core::Transform::new(&crs.transform_input(), "EPSG:4326").unwrap();
    let Coord3d { x: lon, y: lat, .. } = to_lon_lat.convert(Coord3d::new(x, y, 0.0)).unwrap();
    (lon, lat)
}

#[tokio::test]
async fn v3_grid_mapping_attributes_give_a_crs_without_a_code() {
    let dir = tempfile::tempdir().unwrap();
    write_v3_projected(dir.path(), Some(transverse_mercator_attributes()));
    let store = ZarrStore::Path(dir.path().to_path_buf());
    let src = ZarrSrc::open(&store, &layer("t")).unwrap();
    let chunk = read(&src, PROJECTED_WINDOW, 100.0, None).await;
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
async fn the_layer_crs_wins_over_the_grid_mapping() {
    let dir = tempfile::tempdir().unwrap();
    write_v3_projected(dir.path(), Some(transverse_mercator_attributes()));
    let store = ZarrStore::Path(dir.path().to_path_buf());
    let mut t = layer("t");
    t.crs = Some(Crs::from_epsg(32632).unwrap());
    let chunk = read(
        &ZarrSrc::open(&store, &t).unwrap(),
        PROJECTED_WINDOW,
        100.0,
        None,
    )
    .await;
    assert_eq!(chunk.crs, Crs::from_epsg(32632).unwrap());
}

#[test]
fn projection_coordinates_without_a_grid_mapping_or_a_crs_fail() {
    let dir = tempfile::tempdir().unwrap();
    write_v3_projected(dir.path(), None);
    let store = ZarrStore::Path(dir.path().to_path_buf());
    let error = ZarrSrc::open(&store, &layer("t"))
        .err()
        .expect("x/y coordinates with no crs fail");
    let message = error.to_string();
    assert!(
        message.contains(&dir.path().display().to_string()),
        "{message}"
    );
    assert!(message.contains("pass a crs"), "{message}");
}

#[tokio::test]
async fn a_v2_grid_mapping_crs_wkt_with_an_authority_gives_its_code() {
    let dir = tempfile::tempdir().unwrap();
    let store = filesystem_store(dir.path());
    let x = v2_array(
        &store,
        "/x",
        (vec![2], vec![2]),
        "<f8",
        FillValueMetadata::Null,
        json!({"_ARRAY_DIMENSIONS": ["x"]}),
    );
    x.store_array_subset(&x.subset_all(), vec![400_050.0f64, 400_150.0])
        .unwrap();
    let y = v2_array(
        &store,
        "/y",
        (vec![2], vec![2]),
        "<f8",
        FillValueMetadata::Null,
        json!({"_ARRAY_DIMENSIONS": ["y"]}),
    );
    y.store_array_subset(&y.subset_all(), vec![150.0f64, 50.0])
        .unwrap();
    let t = v2_array(
        &store,
        "/t",
        (vec![2, 2], vec![2, 2]),
        "<f8",
        FillValueMetadata::Null,
        json!({"_ARRAY_DIMENSIONS": ["y", "x"], "grid_mapping": "crs"}),
    );
    t.store_array_subset(&t.subset_all(), vec![1.0f64, 2.0, 3.0, 4.0])
        .unwrap();
    v2_array(
        &store,
        "/crs",
        (vec![1], vec![1]),
        "<i8",
        FillValueMetadata::Null,
        json!({"crs_wkt": UTM_32N_WKT, "spatial_ref": UTM_32N_WKT}),
    );
    let src = ZarrSrc::open(&ZarrStore::Path(dir.path().to_path_buf()), &layer("t")).unwrap();
    let chunk = read(&src, PROJECTED_WINDOW, 100.0, None).await;
    assert_eq!(chunk.crs.epsg(), Some(32632));
    assert_eq!(chunk.crs, Crs::from_epsg(32632).unwrap());
}

const UTM_32N_WKT: &str = r#"PROJCS["WGS 84 / UTM zone 32N",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",0],PARAMETER["central_meridian",9],PARAMETER["scale_factor",0.9996],PARAMETER["false_easting",500000],PARAMETER["false_northing",0],UNIT["metre",1,AUTHORITY["EPSG","9001"]],AXIS["Easting",EAST],AXIS["Northing",NORTH],AUTHORITY["EPSG","32632"]]"#;

#[tokio::test]
async fn cells_wider_than_high_read_on_a_square_grid() {
    let dir = tempfile::tempdir().unwrap();
    let store = filesystem_store(dir.path());
    v3_coordinate(
        &store,
        "lat",
        (0..8).map(|row| 50.0 - f64::from(row)).collect(),
        json!({"units": "degrees_north"}),
    );
    v3_coordinate(
        &store,
        "lon",
        (0..4)
            .map(|column| 10.0 + 2.0 * f64::from(column))
            .collect(),
        json!({"units": "degrees_east"}),
    );
    let array = ArrayBuilder::new(vec![8, 4], vec![3, 3], data_type::float32(), f32::NAN)
        .dimension_names(Some(["lat", "lon"]))
        .build(store, "/t")
        .unwrap();
    array.store_metadata().unwrap();
    let values: Vec<f32> = (0..32).map(|cell| cell as f32).collect();
    array.store_array_subset(&[0..8, 0..4], values).unwrap();

    let stored = ZarrSrc::open_cells(
        &ZarrStore::Path(dir.path().to_path_buf()),
        &ZarrLayer {
            value_kind: ValueKind::Categorical,
            ..layer("t")
        },
    )
    .unwrap();
    assert_eq!(stored.geotransform, [9.0, 2.0, 0.0, 50.5, 0.0, -1.0]);
    let source = stored.on_square_grid().unwrap();
    let resolution = source.grid().base_resolution;
    // 8 by 8 degrees over 4 by 8 cells
    assert!((resolution - 128f64.sqrt() / 80f64.sqrt()).abs() < 1e-12);
    let extent = source.extent().unwrap();
    let request = WindowReq {
        bbox: extent,
        resolution,
        time: None,
    };
    let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
    let band = chunk.bands.bands()[0].to_raster().unwrap();
    let (columns, rows) = (band.width(), band.height());
    assert_eq!((columns, rows), (6, 6));
    for (index, value) in band.data().iter().enumerate() {
        let lon = extent.min_x + ((index % columns) as f64 + 0.5) * resolution;
        let lat = extent.max_y - ((index / columns) as f64 + 0.5) * resolution;
        let (column, row) = (((lon - 9.0) / 2.0) as usize, (50.5 - lat) as usize);
        assert_eq!(*value, (row * 4 + column) as f64, "({lon}, {lat})");
    }
}

#[tokio::test]
async fn cells_rewritten_in_a_store_are_read_again_by_the_next_engine() {
    let dir = tempfile::tempdir().unwrap();
    let disk = tempfile::tempdir().unwrap();
    let store = filesystem_store(dir.path());
    v3_coordinate(
        &store,
        "lat",
        vec![1.5, 0.5],
        json!({"units": "degrees_north"}),
    );
    v3_coordinate(
        &store,
        "lon",
        vec![0.5, 1.5],
        json!({"units": "degrees_east"}),
    );
    let array = ArrayBuilder::new(vec![2, 2], vec![2, 2], data_type::float64(), f64::NAN)
        .dimension_names(Some(["lat", "lon"]))
        .build(store, "/t")
        .unwrap();
    array.store_metadata().unwrap();
    for values in [[1.0f64, 2.0, 3.0, 4.0], [5.0, 6.0, 7.0, 8.0]] {
        array
            .store_array_subset(&array.subset_all(), values.to_vec())
            .unwrap();
        let location = ZarrStore::Path(dir.path().to_path_buf());
        let mut graph = Graph::new();
        let cells = graph.add_source(Box::new(ZarrSrc::open(&location, &layer("t")).unwrap()));
        let tenfold = graph.add_transform(cells, Box::new(BandMath::new("b0 * 10").unwrap()));
        let engine = Engine::with_disk_cache(graph, 64 << 20, disk.path(), 64 << 20).unwrap();
        let request = WindowReq {
            bbox: Bbox::new(0.0, 0.0, 2.0, 2.0),
            resolution: 1.0,
            time: None,
        };
        let chunk = engine.pull(tenfold, request).await.unwrap();
        assert_values(&chunk.into_raster().unwrap(), &values.map(|v| v * 10.0));
    }
}
